//! The Teams WebRTC redirection backend running two real webrtc-rs peers on the loopback interface.
//!
//! Each peer is one `WebRtcBackend` driven the way the in-session Teams client drives it: the test plays both sessions,
//! relaying descriptions and ICE candidates between them through RPC calls, and reads the responses and events the
//! backends send back over their dynamic channels.

#![expect(clippy::panic, reason = "the helpers fail the test on messages it does not expect")]

use core::net::SocketAddr;
use core::time::Duration;
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use ironrdp_dvc::pdu::{DrdynvcClientPdu, DrdynvcDataPdu};
use ironrdp_dvc::{DvcChannelListener as _, DvcClientProcessor};
use ironrdp_teamsredir::serde_json::{Map, Value, json};
use ironrdp_teamsredir::webrtc::{
    ObjectRef, RpcEvent, RpcOutcome, RpcRequest, RpcResponse, SessionInfo, WebRtcHandler as _, event, method,
    object_type, session_info,
};
use ironrdp_teamsredir_native::webrtc::{
    ElementGeometry, ElementState, SessionRect, VideoFrame, VideoGeometry, VideoRenderer, WebRtcBackend,
    WebRtcListener, WebRtcOptions,
};

const CHANNEL_ID: u32 = 7;
const TIMEOUT: Duration = Duration::from_secs(20);

/// The runtime the backends the tests create run on, as the backends of one listener share one.
static RUNTIME: LazyLock<tokio::runtime::Runtime> =
    LazyLock::new(|| tokio::runtime::Runtime::new().expect("build the WebRTC runtime"));

/// A backend that answers on [`CHANNEL_ID`] through `sender`.
fn backend(sender: ironrdp_teamsredir_native::ChannelSender, options: WebRtcOptions) -> WebRtcBackend {
    WebRtcBackend::new(CHANNEL_ID, sender, Arc::new(options), RUNTIME.handle().clone())
}

#[derive(Debug)]
enum Message {
    Response(RpcResponse),
    Event(RpcEvent),
}

/// One side of the call: a backend and what it sent the session.
struct Endpoint {
    backend: WebRtcBackend,
    messages: Receiver<Message>,
    /// Events read while waiting for something else.
    pending_events: VecDeque<RpcEvent>,
    next_call_id: u64,
}

impl Endpoint {
    fn new() -> Self {
        let (messages_tx, messages) = channel();
        let options = WebRtcOptions {
            bind_addresses: vec![SocketAddr::from(([127, 0, 0, 1], 0))],
            ..WebRtcOptions::default()
        };
        let backend = backend(channel_sender(messages_tx), options);
        Self {
            backend,
            messages,
            pending_events: VecDeque::new(),
            next_call_id: 1,
        }
    }

    /// Calls a method and returns its result, waiting for the response if the call completes later.
    fn call(&mut self, object_type: &str, object_id: u64, name: &str, args: Vec<Value>) -> Map<String, Value> {
        let call_id = self.next_call_id;
        self.next_call_id += 1;
        let request = RpcRequest {
            call_id,
            target: ObjectRef::new(object_type, object_id),
            name: name.to_owned(),
            args,
            other: Map::new(),
        };
        match self.backend.call(&request) {
            RpcOutcome::Success(result) => result,
            RpcOutcome::Failure { hr, error_details } => panic!("{name} failed with {hr:#x}: {error_details:?}"),
            RpcOutcome::Pending => {
                let response = self.response(call_id);
                assert_eq!(response.name, name);
                assert_eq!(response.target.object_type, object_type);
                assert!(
                    0 <= response.hr,
                    "{name} failed with {:#x}: {:?}",
                    response.hr,
                    response.error_details
                );
                response.result.expect("successful responses carry a result")
            }
        }
    }

    fn receive(&self, deadline: Instant) -> Message {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.messages
            .recv_timeout(remaining)
            .expect("the backend answers in time")
    }

    fn response(&mut self, call_id: u64) -> RpcResponse {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.receive(deadline) {
                Message::Response(response) => {
                    assert_eq!(response.call_id, call_id, "responses come in call order");
                    return response;
                }
                Message::Event(event) => self.pending_events.push_back(event),
            }
        }
    }

    /// Takes every event received so far.
    fn drain_events(&mut self) -> Vec<RpcEvent> {
        while let Ok(message) = self.messages.try_recv() {
            match message {
                Message::Event(event) => self.pending_events.push_back(event),
                Message::Response(response) => panic!("unexpected response {response:?}"),
            }
        }
        self.pending_events.drain(..).collect()
    }

    /// Waits for an event, keeping the others for later.
    fn event(&mut self, matches: impl Fn(&RpcEvent) -> bool) -> RpcEvent {
        if let Some(position) = self.pending_events.iter().position(&matches) {
            return self.pending_events.remove(position).expect("position is in range");
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.receive(deadline) {
                Message::Event(event) if matches(&event) => return event,
                Message::Event(event) => self.pending_events.push_back(event),
                Message::Response(response) => panic!("unexpected response {response:?}"),
            }
        }
    }
}

/// A channel sender that decodes the DRDYNVC data PDUs the backend sends on [`CHANNEL_ID`], reassembling split messages.
fn channel_sender(messages: Sender<Message>) -> ironrdp_teamsredir_native::ChannelSender {
    channels_sender(&[CHANNEL_ID], messages)
}

/// A channel sender that decodes the DRDYNVC data PDUs the backends send on `channel_ids`, reassembling split messages.
fn channels_sender(channel_ids: &'static [u32], messages: Sender<Message>) -> ironrdp_teamsredir_native::ChannelSender {
    let partial = std::sync::Mutex::new(None::<(usize, Vec<u8>)>);
    Arc::new(move |channel_id, _open, svc_messages| {
        assert!(channel_ids.contains(&channel_id), "unexpected channel {channel_id}");
        let mut partial = partial.lock().expect("lock");
        for message in svc_messages {
            let unframed = message.encode_unframed_pdu().expect("encode DRDYNVC PDU");
            let pdu: DrdynvcClientPdu = ironrdp_core::decode(&unframed).expect("decode DRDYNVC PDU");
            let DrdynvcClientPdu::Data(data) = pdu else {
                panic!("expected DRDYNVC data");
            };
            assert_eq!(data.channel_id(), channel_id);
            let complete = match data {
                DrdynvcDataPdu::DataFirst(first) => {
                    let total = usize::try_from(first.length()).expect("length fits");
                    *partial = Some((total, first.data().to_vec()));
                    None
                }
                DrdynvcDataPdu::Data(data) => match partial.as_mut() {
                    Some((total, buffer)) => {
                        buffer.extend_from_slice(data.data());
                        (buffer.len() >= *total).then(|| partial.take().expect("partial message").1)
                    }
                    None => Some(data.data().to_vec()),
                },
                other => panic!("unexpected DRDYNVC PDU {other:?}"),
            };
            if let Some(payload) = complete {
                let text: Value = serde_json::from_slice(payload.strip_suffix(&[0]).expect("NUL-terminated message"))
                    .expect("JSON message");
                let decoded = if text.get("rpcEventName").is_some() {
                    Message::Event(ironrdp_core::decode(&payload).expect("decode event"))
                } else {
                    Message::Response(ironrdp_core::decode(&payload).expect("decode response"))
                };
                let _ = messages.send(decoded);
            }
        }
        Ok(())
    })
}

fn object_id(value: &Value) -> u64 {
    value.as_u64().expect("object IDs are numbers")
}

fn is_event(event: &RpcEvent, object_type: &str, name: &str) -> bool {
    event.target.object_type == object_type && event.name == name
}

/// Relays the ICE candidates `from` gathered so far to `to`.
fn relay_candidates(from: &mut Endpoint, from_peer: u64, to: &mut Endpoint, to_peer: u64) -> bool {
    let mut relayed = false;
    for candidate_event in from.drain_events() {
        if candidate_event.target.object_id == from_peer && candidate_event.name == event::ICE_CANDIDATE {
            let candidate = candidate_event
                .args
                .get("candidate")
                .cloned()
                .expect("candidate member");
            to.call(
                object_type::RTC_PEER_CONNECTION,
                to_peer,
                method::ADD_ICE_CANDIDATE,
                vec![json!({ "candidate": candidate })],
            );
            relayed = true;
        } else {
            from.pending_events.push_back(candidate_event);
        }
    }
    relayed
}

// oracle: spec W3C WebRTC 1.0 §6.2 (a message sent on a data channel arrives on the remote peer's channel of the same label)
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Events (the event and member names)
#[test]
fn data_channel_message_crosses_two_loopback_peers() {
    let mut offerer = Endpoint::new();
    let mut answerer = Endpoint::new();

    // The session assigns the IDs of the objects it creates.
    let offer_peer = 1;
    let answer_peer = 1;
    for (endpoint, peer) in [(&mut offerer, offer_peer), (&mut answerer, answer_peer)] {
        endpoint.call(
            object_type::RTC_PEER_CONNECTION,
            peer,
            method::CREATE_PEER_CONNECTION,
            vec![json!({})],
        );
    }

    let created = offerer.call(
        object_type::RTC_PEER_CONNECTION,
        offer_peer,
        method::CREATE_DATA_CHANNEL,
        vec![json!("chat"), json!({ "ordered": true, "dataChannelRpcObjectId": 10 })],
    );
    let description = created.get("datachannel").expect("data channel description");
    assert_eq!(description["label"], "chat");
    let offer_channel = object_id(&description["rpcObjectId"]);
    assert_eq!(offer_channel, 10);

    let offer = offerer.call(
        object_type::RTC_PEER_CONNECTION,
        offer_peer,
        method::CREATE_OFFER,
        vec![json!({})],
    );
    let offer = offer.get("desc").cloned().expect("offer description");
    assert_eq!(offer["type"], "offer");
    assert!(offer["sdp"].as_str().expect("SDP text").contains("m=application"));
    offerer.call(
        object_type::RTC_PEER_CONNECTION,
        offer_peer,
        method::SET_LOCAL_DESCRIPTION,
        vec![offer.clone()],
    );

    answerer.call(
        object_type::RTC_PEER_CONNECTION,
        answer_peer,
        method::SET_REMOTE_DESCRIPTION,
        vec![offer],
    );
    let answer = answerer.call(
        object_type::RTC_PEER_CONNECTION,
        answer_peer,
        method::CREATE_ANSWER,
        vec![],
    );
    let answer = answer.get("desc").cloned().expect("answer description");
    assert_eq!(answer["type"], "answer");
    answerer.call(
        object_type::RTC_PEER_CONNECTION,
        answer_peer,
        method::SET_LOCAL_DESCRIPTION,
        vec![answer.clone()],
    );
    offerer.call(
        object_type::RTC_PEER_CONNECTION,
        offer_peer,
        method::SET_REMOTE_DESCRIPTION,
        vec![answer],
    );

    // Trickle ICE until the answerer learns about the data channel.
    let deadline = Instant::now() + TIMEOUT;
    let answer_channel = loop {
        relay_candidates(&mut offerer, offer_peer, &mut answerer, answer_peer);
        relay_candidates(&mut answerer, answer_peer, &mut offerer, offer_peer);
        if let Some(position) = answerer
            .pending_events
            .iter()
            .position(|event| is_event(event, object_type::RTC_PEER_CONNECTION, event::DATA_CHANNEL))
        {
            let announced = answerer.pending_events.remove(position).expect("position is in range");
            let description = announced.args.get("datachannel").expect("data channel description");
            assert_eq!(description["label"], "chat");
            break object_id(&description["rpcObjectId"]);
        }
        assert!(Instant::now() < deadline, "the answerer never saw the data channel");
        std::thread::sleep(Duration::from_millis(20));
    };

    offerer.event(|event| {
        is_event(event, object_type::RTC_DATA_CHANNEL, "state")
            && event.target.object_id == offer_channel
            && event.args.get("state") == Some(&json!("open"))
    });

    offerer.call(
        object_type::RTC_DATA_CHANNEL,
        offer_channel,
        "send",
        vec![json!({ "data": "hello from the offerer" })],
    );
    let received = answerer.event(|event| {
        is_event(event, object_type::RTC_DATA_CHANNEL, "message") && event.target.object_id == answer_channel
    });
    assert_eq!(received.args.get("data"), Some(&json!("hello from the offerer")));

    answerer.call(
        object_type::RTC_DATA_CHANNEL,
        answer_channel,
        "send",
        vec![json!({ "base64MessageData": "AAEC/w==" })],
    );
    let received = offerer.event(|event| {
        is_event(event, object_type::RTC_DATA_CHANNEL, "message") && event.target.object_id == offer_channel
    });
    assert_eq!(received.args.get("base64MessageData"), Some(&json!("AAEC/w==")));

    let connected = offerer.event(|event| {
        is_event(event, object_type::RTC_PEER_CONNECTION, event::CONNECTION_STATE_CHANGE)
            && event.args.get("state") == Some(&json!("connected"))
    });
    assert_eq!(connected.target.object_id, offer_peer);

    offerer.call(object_type::RTC_PEER_CONNECTION, offer_peer, method::CLOSE, vec![]);
    answerer.call(object_type::RTC_PEER_CONNECTION, answer_peer, method::CLOSE, vec![]);
}

fn session_info(endpoint: &mut Endpoint) -> SessionInfo {
    let request = RpcRequest {
        call_id: 1,
        target: ObjectRef::new(object_type::RD_WEBRTC_REDIRECTOR, 0),
        name: method::SET_VERSION_INFO.to_owned(),
        args: Vec::new(),
        other: Map::new(),
    };
    endpoint.backend.session_info(&request)
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Handshake (the member names of features and version, and the type of each value)
#[test]
fn session_info_carries_the_members_windows_app_reports() {
    let info = session_info(&mut Endpoint::new());

    for feature in [
        "screenshare",
        "multimonitorscreenshare",
        "appshare",
        "appshareClientSupport",
        "givecontrol",
        "givecontrolv2",
        "microphone",
        "hid",
        "datachannel",
        "unifiedplan",
        "e911info",
        "sharesystemaudio",
        "secondaryringer",
        "mirrormyselfvideo",
        "backgroundeffects",
    ] {
        let value = info.features.get(feature).and_then(Value::as_str);
        assert!(matches!(value, Some("enabled" | "disabled")), "{feature}: {value:?}");
    }
    let clip_rect_mode = info.features.get("clipRectMode").and_then(Value::as_str);
    assert!(
        matches!(clip_rect_mode, Some("clipRegion" | "disabled")),
        "{clip_rect_mode:?}"
    );
    for number in ["maxSimulcastLayers", "maxOutgoingResolution"] {
        assert!(info.features.get(number).is_some_and(Value::is_number), "{number}");
    }
    for member in ["clientAppName", "webRTC"] {
        assert!(info.version.get(member).is_some_and(Value::is_string), "{member}");
    }
}

// oracle: mutant HID reported as enabled, maxOutgoingResolution defaulting to 1080 instead of 720, the client app name not IronRDP
#[test]
fn session_info_reports_what_the_backend_supports() {
    let mut endpoint = Endpoint::new();
    let info = session_info(&mut endpoint);
    let feature = |name: &str| info.features.get(name).cloned();
    assert_eq!(feature(session_info::DATA_CHANNEL), Some(json!(session_info::ENABLED)));
    assert_eq!(feature(session_info::UNIFIED_PLAN), Some(json!(session_info::ENABLED)));
    // No media platform: no microphone, and no renderer to mirror a self view.
    assert_eq!(feature(session_info::MICROPHONE), Some(json!(session_info::DISABLED)));
    assert_eq!(
        feature(session_info::MIRROR_MYSELF_VIDEO),
        Some(json!(session_info::DISABLED))
    );
    for disabled in [
        session_info::SCREENSHARE,
        session_info::APPSHARE,
        session_info::GIVE_CONTROL,
        session_info::HID,
        session_info::SHARE_SYSTEM_AUDIO,
        session_info::BACKGROUND_EFFECTS,
    ] {
        assert_eq!(feature(disabled), Some(json!(session_info::DISABLED)), "{disabled}");
    }
    assert_eq!(feature(session_info::MAX_OUTGOING_RESOLUTION), Some(json!(720)));
    assert_eq!(info.version.get(session_info::CLIENT_APP_NAME), Some(&json!("IronRDP")));
    assert!(endpoint.drain_events().is_empty());
}

// oracle: mutant enumerateDevices listing a device that the media platform does not report
#[test]
fn devices_are_empty_without_a_media_platform() {
    let mut endpoint = Endpoint::new();
    let devices = endpoint.call(object_type::MEDIA_DEVICES, 0, method::ENUMERATE_DEVICES, vec![]);
    assert_eq!(
        devices.values().next().and_then(Value::as_array).map(Vec::len),
        Some(0),
        "{devices:?}"
    );
    assert!(endpoint.drain_events().is_empty());
}

/// The element states a backend hands its renderer.
#[derive(Default)]
struct RecordedElements(std::sync::Mutex<Vec<(u64, ElementState)>>);

impl RecordedElements {
    /// The last state the renderer received for an element.
    fn last(&self, element_id: u64) -> ElementState {
        self.0
            .lock()
            .expect("lock")
            .iter()
            .rev()
            .find(|(id, _)| *id == element_id)
            .map(|(_, state)| state.clone())
            .expect("the element was reported")
    }

    fn count(&self) -> usize {
        self.0.lock().expect("lock").len()
    }
}

impl VideoRenderer for RecordedElements {
    fn frame(&self, _element_id: u64, _frame: VideoFrame) {}

    fn element_changed(&self, element_id: u64, state: &ElementState) {
        self.0.lock().expect("lock").push((element_id, state.clone()));
    }

    fn element_removed(&self, _element_id: u64) {}
}

/// A backend that shows video through `renderer` and places it with `geometry`.
fn placing_backend(geometry: &VideoGeometry, renderer: &Arc<RecordedElements>) -> (WebRtcBackend, Receiver<Message>) {
    let (messages_tx, messages) = channel();
    let renderer: Arc<dyn VideoRenderer> = Arc::<RecordedElements>::clone(renderer);
    let options = WebRtcOptions {
        bind_addresses: vec![SocketAddr::from(([127, 0, 0, 1], 0))],
        renderer: Some(renderer),
        geometry: Some(geometry.clone()),
        ..WebRtcOptions::default()
    };
    (backend(channel_sender(messages_tx), options), messages)
}

/// Calls a method on the media element that completes at once, failing the test if it fails.
fn call_element(backend: &mut WebRtcBackend, name: &str, args: Vec<Value>) {
    call_now(backend, object_type::MEDIA_ELEMENT, ELEMENT_ID, name, args);
}

/// Calls a method that completes at once, failing the test if it fails.
fn call_now(backend: &mut WebRtcBackend, object_type: &str, object_id: u64, name: &str, args: Vec<Value>) {
    let request = RpcRequest {
        call_id: 1,
        target: ObjectRef::new(object_type, object_id),
        name: name.to_owned(),
        args,
        other: Map::new(),
    };
    match backend.call(&request) {
        RpcOutcome::Success(_) => {}
        RpcOutcome::Failure { hr, error_details } => panic!("{name} failed with {hr:#x}: {error_details:?}"),
        RpcOutcome::Pending => panic!("{name} completes at once"),
    }
}

fn geometry(left: i32, top: i32, right: i32, bottom: i32) -> ElementGeometry {
    let rect = SessionRect::new(left, top, right, bottom);
    ElementGeometry {
        rect,
        visible: vec![rect],
    }
}

const ELEMENT_ID: u64 = 4;

// oracle: reference MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Video element placement (a video element is drawn where the mapping its renderHintId names places it, as the mapping changes)
#[test]
fn video_element_takes_the_geometry_of_the_mapping_it_names() {
    let tracked = VideoGeometry::new();
    let renderer = Arc::new(RecordedElements::default());
    let (mut backend, _messages) = placing_backend(&tracked, &renderer);
    // The geometry may arrive before the call that binds the element.
    tracked.update(77, Some(geometry(10, 20, 330, 200)));
    tracked.update(78, Some(geometry(0, 0, 10, 10)));

    call_element(&mut backend, method::CREATE_MEDIA_ELEMENT, vec![json!("video")]);
    call_element(
        &mut backend,
        method::NOTIFY_VISIBILITY_CHANGED,
        vec![json!(true), json!("77")],
    );
    let bound = renderer.last(ELEMENT_ID);
    assert_eq!(bound.render_hint_id, Some(77));
    assert_eq!(bound.geometry, Some(geometry(10, 20, 330, 200)));

    tracked.update(77, Some(geometry(40, 50, 200, 140)));
    assert_eq!(renderer.last(ELEMENT_ID).geometry, Some(geometry(40, 50, 200, 140)));

    tracked.update(77, None);
    assert_eq!(renderer.last(ELEMENT_ID).geometry, None);
}

// oracle: contract crates/ironrdp-teamsredir/PROTOCOL.md §Framing (IronRDP converts only the envelope IDs and the arguments of notifyVisibilityChanged, so an argument member of another JSON type reads as its default)
#[test]
fn other_argument_members_of_another_type_read_as_their_default() {
    let tracked = VideoGeometry::new();
    let renderer = Arc::new(RecordedElements::default());
    let (mut backend, _messages) = placing_backend(&tracked, &renderer);
    call_element(&mut backend, method::CREATE_MEDIA_ELEMENT, vec![json!("video")]);

    call_element(&mut backend, "setAttribute", vec![json!("autoplay"), json!(1)]);
    assert!(!renderer.last(ELEMENT_ID).playing, "a number is not converted");
    call_element(&mut backend, "setAttribute", vec![json!({"autoplay": "true"})]);
    assert!(!renderer.last(ELEMENT_ID).playing, "a string is not converted");

    call_element(&mut backend, "setAttribute", vec![json!("autoplay"), json!(true)]);
    assert!(renderer.last(ELEMENT_ID).playing, "a boolean is read");
}

// oracle: reference MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Video element placement (renderHintId is read only for elements created with the video kind)
#[test]
fn only_video_elements_bind_a_mapping() {
    let tracked = VideoGeometry::new();
    tracked.update(77, Some(geometry(10, 20, 330, 200)));
    let renderer = Arc::new(RecordedElements::default());
    let (mut backend, _messages) = placing_backend(&tracked, &renderer);

    call_element(&mut backend, method::CREATE_MEDIA_ELEMENT, vec![json!("audio")]);
    call_element(
        &mut backend,
        method::NOTIFY_VISIBILITY_CHANGED,
        vec![json!(true), json!("77")],
    );

    let state = renderer.last(ELEMENT_ID);
    assert_eq!(state.render_hint_id, None);
    assert_eq!(state.geometry, None);
}

// oracle: reference MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Video element placement (renderHintId is read on every call, and a missing one means no mapping)
#[test]
fn visibility_change_without_a_mapping_unbinds_the_element() {
    let tracked = VideoGeometry::new();
    tracked.update(77, Some(geometry(10, 20, 330, 200)));
    let renderer = Arc::new(RecordedElements::default());
    let (mut backend, _messages) = placing_backend(&tracked, &renderer);
    call_element(&mut backend, method::CREATE_MEDIA_ELEMENT, vec![json!("video")]);
    call_element(
        &mut backend,
        method::NOTIFY_VISIBILITY_CHANGED,
        vec![json!(true), json!("77")],
    );

    call_element(&mut backend, method::NOTIFY_VISIBILITY_CHANGED, vec![json!(false)]);

    let state = renderer.last(ELEMENT_ID);
    assert!(!state.visible);
    assert_eq!(state.render_hint_id, None);
    assert_eq!(state.geometry, None);
    // A later change of the mapping no longer reaches the element.
    let reports = renderer.count();
    tracked.update(77, Some(geometry(0, 0, 50, 50)));
    assert_eq!(renderer.count(), reports);
}

// oracle: reference MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Video element placement (rpcArgs[0] is read with GetBoolValue, whose default is false)
#[test]
fn visibility_change_without_a_readable_flag_hides_the_element() {
    let tracked = VideoGeometry::new();
    let renderer = Arc::new(RecordedElements::default());
    let (mut backend, _messages) = placing_backend(&tracked, &renderer);
    call_element(&mut backend, method::CREATE_MEDIA_ELEMENT, vec![json!("video")]);
    call_element(&mut backend, method::NOTIFY_VISIBILITY_CHANGED, vec![json!(true)]);
    assert!(renderer.last(ELEMENT_ID).visible);

    call_element(&mut backend, method::NOTIFY_VISIBILITY_CHANGED, vec![json!(null)]);
    assert!(!renderer.last(ELEMENT_ID).visible);

    // An object reads as no flag, even one with a `visible` member.
    call_element(&mut backend, method::NOTIFY_VISIBILITY_CHANGED, vec![json!(true)]);
    call_element(
        &mut backend,
        method::NOTIFY_VISIBILITY_CHANGED,
        vec![json!({"visible": true})],
    );
    assert!(!renderer.last(ELEMENT_ID).visible);
}

// oracle: reference MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Video element placement (clipRectMode is clipRegion, and notifyClipRectChanged completes without its arguments being read)
#[test]
fn placing_backend_reports_clip_regions_and_accepts_clip_notifications() {
    let renderer = Arc::new(RecordedElements::default());
    let (mut backend, _messages) = placing_backend(&VideoGeometry::new(), &renderer);
    let request = RpcRequest {
        call_id: 1,
        target: ObjectRef::new(object_type::RD_WEBRTC_REDIRECTOR, 0),
        name: method::SET_VERSION_INFO.to_owned(),
        args: Vec::new(),
        other: Map::new(),
    };

    let info = backend.session_info(&request);

    assert_eq!(
        info.features.get(session_info::CLIP_RECT_MODE),
        Some(&json!(session_info::CLIP_REGION))
    );
    call_now(
        &mut backend,
        object_type::RD_WEBRTC_REDIRECTOR,
        0,
        method::NOTIFY_CLIP_RECT_CHANGED,
        vec![json!({"left": 1, "top": 2, "right": 3, "bottom": 4})],
    );
}

/// Calls `createPeerConnection` on a channel instance and returns whether the call succeeded.
fn creates_a_peer_connection(
    processor: &mut dyn DvcClientProcessor,
    channel_id: u32,
    call_id: u64,
    messages: &Receiver<Message>,
) -> bool {
    let request = RpcRequest {
        call_id,
        target: ObjectRef::new(object_type::RTC_PEER_CONNECTION, 0),
        name: method::CREATE_PEER_CONNECTION.to_owned(),
        args: Vec::new(),
        other: Map::new(),
    };
    let payload = ironrdp_core::encode_vec(&request).expect("encode the request");
    let replies = processor.process(channel_id, &payload).expect("process the request");
    if !replies.is_empty() {
        // The call completed at once, which only a failure does.
        return false;
    }
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match messages.recv_timeout(remaining) {
            Ok(Message::Response(response)) if response.call_id == call_id => return 0 <= response.hr,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

// oracle: mutant a listener that stops the runtime of one channel instance when it creates another
#[test]
fn closing_one_channel_instance_leaves_the_others_answering() {
    const FIRST: u32 = 7;
    const SECOND: u32 = 8;
    let (messages_tx, messages) = channel();
    let options = WebRtcOptions {
        bind_addresses: vec![SocketAddr::from(([127, 0, 0, 1], 0))],
        ..WebRtcOptions::default()
    };
    let mut listener = WebRtcListener::new(channels_sender(&[FIRST, SECOND], messages_tx), options);
    let mut first = listener.create(FIRST).expect("create the first channel instance");
    let mut second = listener.create(SECOND).expect("create the second channel instance");
    first.start(FIRST).expect("start the first channel instance");
    second.start(SECOND).expect("start the second channel instance");

    assert!(creates_a_peer_connection(first.as_mut(), FIRST, 1, &messages));
    assert!(creates_a_peer_connection(second.as_mut(), SECOND, 2, &messages));

    first.close(FIRST);
    drop(first);

    assert!(creates_a_peer_connection(second.as_mut(), SECOND, 3, &messages));
}
