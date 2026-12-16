//! WebRTC redirection backed by the [webrtc-rs] stack.
//!
//! [`WebRtcBackend`] implements [`WebRtcHandler`]: it keeps the remote objects the session creates in a table keyed by
//! their object IDs, maps their methods onto webrtc-rs peer connections, data channels, transceivers, and tracks, and
//! raises their events.
//! Signaling crosses the channel, and media and ICE traffic leave the endpoint directly through the sockets the stack
//! binds.
//! Calls run in the order they arrive on a runtime the [`WebRtcListener`] shares between the channel instances it
//! creates, and each answers the session when it completes.
//!
//! [webrtc-rs]: https://webrtc.rs

use core::net::SocketAddr;
use core::pin::Pin;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use ironrdp_dvc::{DvcChannelListener, DvcClientProcessor};
use ironrdp_teamsredir::serde_json::{self, Map, Value, json};
use ironrdp_teamsredir::webrtc::{
    E_FAIL, E_INVALIDARG, ObjectRef, RpcEvent, RpcOutcome, RpcRequest, SessionInfo, VisibilityChange, WebRtcClient,
    WebRtcHandler, event, media_element, method, object_type, session_info,
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::{debug, info, trace, warn};
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceConnectionState,
    RTCIceGatheringState, RTCPeerConnectionIceEvent, RTCPeerConnectionState, RTCSessionDescription, RTCSignalingState,
    Registry, StatsSelector, register_default_interceptors,
};
use webrtc::rtp_transceiver::{RtpReceiver, RtpSender, RtpTransceiver};

use crate::{ChannelOutput, ChannelSender, ClientIdentity};

mod geometry;
mod json;
mod media;
#[cfg(feature = "audio")]
mod native;
mod track;

use geometry::MappingListener;
pub use geometry::VideoGeometry;
pub use media::{
    AudioPlayout, CaptureGuard, DeviceKind, ElementGeometry, ElementState, EncodedFrame, FrameSink, MediaDeviceInfo,
    MediaPlatform, NoMedia, ObjectFit, SessionRect, VideoConstraints, VideoDecoder, VideoFrame, VideoRenderer,
};
#[cfg(feature = "audio")]
pub use native::{NativeMedia, VideoDecoderFactory};

/// HRESULT for a method the backend does not implement.
pub const E_NOTIMPL: i32 = 0x8000_4001u32.cast_signed();

/// First object ID the client assigns to the objects it creates, such as the receivers, tracks, and streams of a
/// `track` event.
///
/// UNTESTED: the session numbers its own objects from 1 upwards; client IDs start far above them so that the two never
/// collide, and stay below 2^53 so that they survive the session's conversion to doubles.
const CLIENT_OBJECT_ID_BASE: u64 = 1 << 32;

/// Settings of the WebRTC redirection backend.
#[derive(Clone)]
pub struct WebRtcOptions {
    pub identity: ClientIdentity,
    /// Size of the endpoint display, reported in `sessioninfo`.
    pub display_width: u32,
    pub display_height: u32,
    /// `session.endpointId` of `sessioninfo`.
    pub endpoint_id: String,
    /// The connection's activity GUID in braced form, reported as `session.activityId`.
    pub activity_id: String,
    /// Largest outgoing video height, reported as `maxOutgoingResolution`.
    pub max_outgoing_resolution: u32,
    /// Local addresses the stack binds its UDP sockets to.
    pub bind_addresses: Vec<SocketAddr>,
    /// Local media devices and codecs.
    pub media: Arc<dyn MediaPlatform>,
    /// Where remote video goes; without one, video elements show nothing.
    pub renderer: Option<Arc<dyn VideoRenderer>>,
    /// The geometry of the session's mappings, which places video elements; without it, elements carry no geometry
    /// and the client reports clip regions as `disabled`.
    pub geometry: Option<VideoGeometry>,
}

impl Default for WebRtcOptions {
    fn default() -> Self {
        Self {
            identity: ClientIdentity::default(),
            display_width: 1920,
            display_height: 1080,
            endpoint_id: String::new(),
            activity_id: String::new(),
            max_outgoing_resolution: 720,
            bind_addresses: vec![SocketAddr::from(([0, 0, 0, 0], 0))],
            media: Arc::new(NoMedia),
            renderer: None,
            geometry: None,
        }
    }
}

impl core::fmt::Debug for WebRtcOptions {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebRtcOptions")
            .field("identity", &self.identity)
            .field("display_width", &self.display_width)
            .field("display_height", &self.display_height)
            .field("bind_addresses", &self.bind_addresses)
            .field("renderer", &self.renderer.is_some())
            .field("geometry", &self.geometry.is_some())
            .finish_non_exhaustive()
    }
}

/// Creates a [`WebRtcClient`] backed by a new [`WebRtcBackend`] for every channel the session opens.
pub struct WebRtcListener {
    sender: ChannelSender,
    options: Arc<WebRtcOptions>,
    /// Runs the calls of every backend the listener creates; built with the first one, and shut down with the listener.
    ///
    /// Shut down without blocking, because the session drops the listener from its own runtime.
    ///
    /// UNTESTED: dropping the listener stops the calls and tasks of every backend it created, including the peer
    /// connections a backend left open.
    runtime: Option<tokio::runtime::Runtime>,
}

impl WebRtcListener {
    pub fn new(sender: ChannelSender, options: WebRtcOptions) -> Self {
        Self {
            sender,
            options: Arc::new(options),
            runtime: None,
        }
    }

    /// The runtime the backends share, built on first use.
    fn runtime(&mut self) -> std::io::Result<tokio::runtime::Handle> {
        if let Some(runtime) = &self.runtime {
            return Ok(runtime.handle().clone());
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("teams-webrtc")
            .enable_all()
            .build()?;
        let handle = runtime.handle().clone();
        self.runtime = Some(runtime);
        Ok(handle)
    }
}

impl Drop for WebRtcListener {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl core::fmt::Debug for WebRtcListener {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebRtcListener")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl DvcChannelListener for WebRtcListener {
    fn channel_name(&self) -> &str {
        ironrdp_teamsredir::webrtc::CHANNEL_NAME
    }

    fn create(&mut self, channel_id: u32) -> Option<Box<dyn DvcClientProcessor>> {
        let runtime = match self.runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                warn!(%error, "Unable to start the WebRTC redirection runtime");
                return None;
            }
        };
        let backend = WebRtcBackend::new(channel_id, Arc::clone(&self.sender), Arc::clone(&self.options), runtime);
        let output = backend.shared.output.clone();
        Some(output.bind(Box::new(WebRtcClient::new(Box::new(backend)))))
    }
}

/// A failed call: its HRESULT and diagnostic text.
#[derive(Debug)]
pub(crate) struct CallError {
    hr: i32,
    details: String,
}

impl CallError {
    pub(crate) fn new(hr: i32, details: impl Into<String>) -> Self {
        Self {
            hr,
            details: details.into(),
        }
    }

    fn invalid(details: impl Into<String>) -> Self {
        Self::new(E_INVALIDARG, details)
    }
}

impl From<webrtc::error::Error> for CallError {
    fn from(error: webrtc::error::Error) -> Self {
        Self::new(E_FAIL, error.to_string())
    }
}

type CallResult = Result<Map<String, Value>, CallError>;
type Job = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Remote objects, by object ID.
#[derive(Default)]
struct Objects {
    peers: HashMap<u64, Arc<dyn PeerConnection>>,
    data_channels: HashMap<u64, DataChannelEntry>,
    transceivers: HashMap<u64, Arc<dyn RtpTransceiver>>,
    senders: HashMap<u64, SenderEntry>,
    receivers: HashMap<u64, Arc<dyn RtpReceiver>>,
    streams: HashMap<u64, StreamEntry>,
    tracks: HashMap<u64, track::TrackEntry>,
    elements: HashMap<u64, ElementEntry>,
    next_id: u64,
}

impl Objects {
    fn allocate(&mut self) -> u64 {
        self.next_id = self.next_id.max(CLIENT_OBJECT_ID_BASE) + 1;
        self.next_id
    }

    /// Finds the stream with this ID, creating it under a client object ID when it is new.
    fn stream_for(&mut self, stream_id: &str) -> u64 {
        if let Some((object_id, _)) = self.streams.iter().find(|(_, stream)| stream.id == stream_id) {
            return *object_id;
        }
        let object_id = self.allocate();
        self.streams.insert(
            object_id,
            StreamEntry {
                id: stream_id.to_owned(),
                tracks: Vec::new(),
            },
        );
        object_id
    }
}

struct DataChannelEntry {
    channel: Arc<dyn DataChannel>,
    /// Sends in the order the session made them, without holding up other calls.
    sends: mpsc::UnboundedSender<Outgoing>,
}

enum Outgoing {
    Text(String),
    Binary(Vec<u8>),
}

struct SenderEntry {
    peer: u64,
    sender: Option<Arc<dyn RtpSender>>,
    /// The local track the sender sends.
    track: Option<u64>,
}

struct StreamEntry {
    id: String,
    tracks: Vec<u64>,
}

#[derive(Default)]
struct ElementEntry {
    /// Created as a `video` element, the only kind whose `notifyVisibilityChanged` binds a geometry mapping.
    video: bool,
    muted: bool,
    sink_id: Option<String>,
    state: ElementState,
}

/// What the backend's tasks share.
struct Shared {
    output: ChannelOutput,
    options: Arc<WebRtcOptions>,
    objects: Mutex<Objects>,
    runtime: tokio::runtime::Handle,
    /// The backend's own tasks on the shared runtime, aborted when its channel closes or when this drops.
    tasks: Mutex<JoinSet<()>>,
}

impl Shared {
    fn objects(&self) -> MutexGuard<'_, Objects> {
        self.objects.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tasks(&self) -> MutexGuard<'_, JoinSet<()>> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `task` on the shared runtime until it ends or the backend's channel closes.
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.tasks();
        // Forgets the tasks that already ended.
        while tasks.try_join_next().is_some() {}
        tasks.spawn_on(task, &self.runtime);
    }

    fn event(&self, target: ObjectRef, name: &str, args: Map<String, Value>) {
        self.output.send(RpcEvent::new(target, name, args).into_dvc_message());
    }

    fn peer(&self, id: u64) -> Result<Arc<dyn PeerConnection>, CallError> {
        self.objects()
            .peers
            .get(&id)
            .cloned()
            .ok_or_else(|| CallError::invalid("unknown peer connection"))
    }

    /// Tells the renderer about an element whose state changed.
    fn element_changed(&self, element_id: u64) {
        let Some(renderer) = &self.options.renderer else {
            return;
        };
        let state = self
            .objects()
            .elements
            .get(&element_id)
            .map(|element| element.state.clone());
        let Some(mut state) = state else {
            return;
        };
        state.geometry = state
            .render_hint_id
            .zip(self.options.geometry.as_ref())
            .and_then(|(mapping_id, geometry)| geometry.get(mapping_id));
        renderer.element_changed(element_id, &state);
    }
}

impl MappingListener for Shared {
    fn mapping_changed(&self, mapping_id: u64) {
        let bound: Vec<u64> = self
            .objects()
            .elements
            .iter()
            .filter(|(_, element)| element.state.render_hint_id == Some(mapping_id))
            .map(|(element_id, _)| *element_id)
            .collect();
        for element_id in bound {
            self.element_changed(element_id);
        }
    }
}

/// [`WebRtcHandler`] running webrtc-rs.
pub struct WebRtcBackend {
    shared: Arc<Shared>,
    /// The calls waiting to run, in order; dropping it ends the task that runs them once they have run.
    jobs: mpsc::UnboundedSender<Job>,
}

impl core::fmt::Debug for WebRtcBackend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebRtcBackend")
            .field("output", &self.shared.output)
            .finish_non_exhaustive()
    }
}

impl WebRtcBackend {
    /// Starts a backend whose asynchronous answers go to the dynamic channel `channel_id` through `sender`, and whose
    /// calls run on `runtime`.
    ///
    /// UNTESTED: closing the channel closes the backend's peer connections, which ends the tasks webrtc-rs runs for
    /// them on `runtime`, and aborts the backend's own tasks; with a runtime that outlives the backend, nothing else
    /// stops them, so check both when adding a task or an object that owns one.
    pub fn new(
        channel_id: u32,
        sender: ChannelSender,
        options: Arc<WebRtcOptions>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let shared = Arc::new(Shared {
            output: ChannelOutput::new(channel_id, sender),
            options,
            objects: Mutex::new(Objects::default()),
            runtime,
            tasks: Mutex::new(JoinSet::new()),
        });
        if let Some(geometry) = &shared.options.geometry {
            let listener: Arc<dyn MappingListener> = Arc::<Shared>::clone(&shared);
            geometry.register(Arc::downgrade(&listener));
        }
        let (jobs, mut queue) = mpsc::unbounded_channel::<Job>();
        // Not one of the backend's tasks: it outlives the closing of the channel to run the jobs queued before it.
        shared.runtime.spawn(async move {
            while let Some(job) = queue.recv().await {
                job.await;
            }
        });
        Self { shared, jobs }
    }

    /// Runs `operation` after the calls before it, then answers `request` with its outcome.
    fn defer(&self, request: &RpcRequest, operation: impl Future<Output = CallResult> + Send + 'static) -> RpcOutcome {
        let request = request.clone();
        let output = self.shared.output.clone();
        let job: Job = Box::pin(async move {
            let outcome = match operation.await {
                Ok(result) => RpcOutcome::Success(result),
                Err(error) => {
                    debug!(name = %request.name, hr = error.hr, details = %error.details, "WebRTC call failed");
                    failure(error.hr, truncate(error.details))
                }
            };
            if request.call_id != 0 {
                if let Some(response) = outcome.into_response(&request) {
                    output.send(response.into_dvc_message());
                }
            }
        });
        if self.jobs.send(job).is_err() {
            return failure(E_FAIL, "the WebRTC runtime stopped");
        }
        RpcOutcome::Pending
    }

    /// The ID of the object a constructor creates: the target's ID, the `rpcObjectId` argument, or a new client ID.
    ///
    /// UNTESTED: where Windows App reads the new object's ID was not recovered; the first two forms cover a session
    /// that assigns it, and the result of the call returns a client-assigned one.
    fn new_object_id(&self, request: &RpcRequest, args: &Map<String, Value>) -> (u64, bool) {
        if request.target.object_id != 0 {
            return (request.target.object_id, false);
        }
        if let Some(object_id) = json::member_id(args, "rpcObjectId") {
            return (object_id, false);
        }
        (self.shared.objects().allocate(), true)
    }

    fn dispatch(&mut self, request: &RpcRequest) -> RpcOutcome {
        let args = json::named_args(request);
        match request.target.object_type.as_str() {
            object_type::RTC_PEER_CONNECTION => self.peer_connection(request, &args),
            object_type::RTC_DATA_CHANNEL => self.data_channel(request, &args),
            object_type::RTC_RTP_TRANSCEIVER => self.transceiver(request, &args),
            object_type::RTC_RTP_SENDER => self.sender(request, &args),
            object_type::RTC_RTP_RECEIVER => self.receiver(request),
            object_type::MEDIA_STREAM => self.media_stream(request, &args),
            object_type::MEDIA_STREAM_TRACK => self.media_stream_track(request, &args),
            object_type::MEDIA_ELEMENT => self.media_element(request, &args),
            object_type::MEDIA_DEVICES => self.media_devices(request),
            object_type::RD_WEBRTC_REDIRECTOR => redirector(request),
            object_type::AUDIO_CONTEXT | object_type::AUDIO_NODE => {
                // Sharing system audio is disabled in `sessioninfo`, so the audio graph carries nothing.
                RpcOutcome::Success(Map::new())
            }
            // Screen sharing, HID devices, and remote control are disabled in `sessioninfo`.
            object_type::SCREEN_CAPTURE_SOURCE
            | object_type::HID_MANAGER
            | object_type::HID_DEVICE
            | object_type::CONTROL_INJECTOR
            | object_type::RTC_DTMF_SENDER => not_supported(request),
            _ => not_supported(request),
        }
    }

    fn peer_connection(&mut self, request: &RpcRequest, args: &Map<String, Value>) -> RpcOutcome {
        let peer_id = request.target.object_id;
        let shared = Arc::clone(&self.shared);
        match request.name.as_str() {
            method::CREATE_PEER_CONNECTION => {
                let config = requested_configuration(request);
                let (peer_id, assigned) = self.new_object_id(request, &Map::new());
                self.defer(request, async move {
                    let peer = Box::pin(build_peer_connection(&shared, peer_id, config)).await?;
                    shared.objects().peers.insert(peer_id, peer);
                    let mut result = track::capabilities();
                    if assigned {
                        result.insert("rpcObjectId".to_owned(), Value::from(peer_id));
                    }
                    Ok(result)
                })
            }
            method::CREATE_OFFER => {
                let ice_restart = json::member_bool(args, "iceRestart").unwrap_or(false);
                let receive_audio = json::member_bool(args, "offerToReceiveAudio").unwrap_or(false);
                let receive_video = json::member_bool(args, "offerToReceiveVideo").unwrap_or(false);
                self.defer(request, async move {
                    let peer = shared.peer(peer_id)?;
                    track::ensure_receivers(&peer, receive_audio, receive_video).await?;
                    let options = rtc::peer_connection::configuration::RTCOfferOptions { ice_restart };
                    let offer = peer.create_offer(Some(options)).await?;
                    Ok(description_result(&offer))
                })
            }
            method::CREATE_ANSWER => self.defer(request, async move {
                let peer = shared.peer(peer_id)?;
                let answer = peer.create_answer(None).await?;
                Ok(description_result(&answer))
            }),
            method::SET_LOCAL_DESCRIPTION | method::SET_REMOTE_DESCRIPTION => {
                let description = session_description(args);
                let local = request.name == method::SET_LOCAL_DESCRIPTION;
                self.defer(request, async move {
                    let peer = shared.peer(peer_id)?;
                    let description = match description {
                        Some(description) => description?,
                        // An empty local description means the one just created, as in the browser API.
                        None if local => peer
                            .local_description()
                            .await
                            .ok_or_else(|| CallError::invalid("no session description"))?,
                        None => return Err(CallError::invalid("no session description")),
                    };
                    if local {
                        peer.set_local_description(description).await?;
                    } else {
                        peer.set_remote_description(description).await?;
                    }
                    Ok(Map::new())
                })
            }
            method::ADD_ICE_CANDIDATE => {
                let candidate = args
                    .get("candidate")
                    .and_then(Value::as_object)
                    .map_or_else(|| json::ice_candidate_init(args), json::ice_candidate_init);
                self.defer(request, async move {
                    let peer = shared.peer(peer_id)?;
                    if candidate.candidate.is_empty() {
                        // An empty candidate marks the end of the remote candidates.
                        return Ok(Map::new());
                    }
                    peer.add_ice_candidate(candidate).await?;
                    Ok(Map::new())
                })
            }
            "setConfiguration" => {
                let config = requested_configuration(request);
                self.defer(request, async move {
                    shared.peer(peer_id)?.set_configuration(config).await?;
                    Ok(Map::new())
                })
            }
            method::CLOSE => self.defer(request, async move {
                let peer = shared.objects().peers.remove(&peer_id);
                if let Some(peer) = peer {
                    peer.close().await?;
                }
                shared.objects().senders.retain(|_, sender| sender.peer != peer_id);
                Ok(Map::new())
            }),
            method::CREATE_DATA_CHANNEL => {
                let label = request
                    .args
                    .first()
                    .and_then(Value::as_str)
                    .or_else(|| json::member_str(args, "label"))
                    .unwrap_or_default()
                    .to_owned();
                let init = data_channel_init(args);
                let (channel_id, _) = match json::member_id(args, "dataChannelRpcObjectId") {
                    Some(channel_id) => (channel_id, false),
                    None => (self.shared.objects().allocate(), true),
                };
                self.defer(request, async move {
                    let peer = shared.peer(peer_id)?;
                    let channel = peer.create_data_channel(&label, Some(init)).await?;
                    let description = data_channel_description(channel_id, &channel).await;
                    track_data_channel(&shared, channel_id, channel);
                    Ok(json::object_with("datachannel", description))
                })
            }
            method::ADD_TRACK => {
                let track_id = json::member_id(args, "trackRpcObjectId");
                let sender_id = json::member_id(args, "senderRpcObjectId");
                let stream_ids = stream_object_ids(args.get("streamRpcObjectIds"));
                self.defer(request, async move {
                    let track_id = track_id.ok_or_else(|| CallError::invalid("no track"))?;
                    let sender_id = sender_id.unwrap_or_else(|| shared.objects().allocate());
                    let peer = shared.peer(peer_id)?;
                    let stream_names = stream_names(&shared, &stream_ids);
                    let sender = track::attach_local_track(&shared, &peer, track_id, &stream_names).await?;
                    shared.objects().senders.insert(
                        sender_id,
                        SenderEntry {
                            peer: peer_id,
                            sender: Some(sender),
                            track: Some(track_id),
                        },
                    );
                    Ok(json::object_with("senderRpcObjectId", Value::from(sender_id)))
                })
            }
            method::REMOVE_TRACK => {
                let sender_id = json::member_id(args, "senderRpcObjectId");
                self.defer(request, async move {
                    let sender_id = sender_id.ok_or_else(|| CallError::invalid("no sender"))?;
                    let (sender, track) = {
                        let objects = shared.objects();
                        let entry = objects
                            .senders
                            .get(&sender_id)
                            .ok_or_else(|| CallError::invalid("unknown sender"))?;
                        (entry.sender.clone(), entry.track)
                    };
                    if let Some(sender) = sender {
                        if let Some(track) = track {
                            track::detach_local_track(&shared, track, &sender);
                        }
                        shared.peer(peer_id)?.remove_track(&sender).await?;
                    }
                    Ok(Map::new())
                })
            }
            method::ADD_TRANSCEIVER => {
                let ids = (
                    json::member_id(args, "transceiverRpcObjectId"),
                    json::member_id(args, "senderRpcObjectId"),
                    json::member_id(args, "receiverRpcObjectId"),
                );
                let track_id = json::member_id(args, "trackRpcObjectId");
                let kind = json::member_str(args, "kind").map(str::to_owned);
                let direction = json::member_str(args, "direction").unwrap_or("sendrecv").to_owned();
                let stream_ids = stream_object_ids(args.get("streams"));
                self.defer(request, async move {
                    let peer = shared.peer(peer_id)?;
                    let stream_names = stream_names(&shared, &stream_ids);
                    let transceiver =
                        track::add_transceiver(&shared, &peer, track_id, kind.as_deref(), &direction, &stream_names)
                            .await?;
                    register_transceiver(&shared, peer_id, ids, track_id, &transceiver).await
                })
            }
            method::GET_STATS => self.defer(request, async move {
                let peer = shared.peer(peer_id)?;
                let report = peer.get_stats(std::time::Instant::now(), StatsSelector::None).await;
                Ok(stats_result(&report))
            }),
            _ => not_supported(request),
        }
    }

    fn data_channel(&mut self, request: &RpcRequest, args: &Map<String, Value>) -> RpcOutcome {
        let channel_id = request.target.object_id;
        match request.name.as_str() {
            "send" => {
                let payload = if let Some(text) = json::member_str(args, "data") {
                    Outgoing::Text(text.to_owned())
                } else if let Some(encoded) = json::member_str(args, "base64MessageData") {
                    use base64::Engine as _;
                    match base64::engine::general_purpose::STANDARD.decode(encoded) {
                        Ok(data) => Outgoing::Binary(data),
                        Err(_) => return failure(E_INVALIDARG, "base64MessageData is not valid base64"),
                    }
                } else {
                    return failure(E_INVALIDARG, "no data to send");
                };
                let objects = self.shared.objects();
                let Some(entry) = objects.data_channels.get(&channel_id) else {
                    return failure(E_INVALIDARG, "unknown data channel");
                };
                // Data channel sends complete when queued, as `RTCDataChannel.send` does.
                match entry.sends.send(payload) {
                    Ok(()) => RpcOutcome::Success(Map::new()),
                    Err(_) => failure(E_FAIL, "the data channel is closed"),
                }
            }
            method::CLOSE => {
                let shared = Arc::clone(&self.shared);
                self.defer(request, async move {
                    let entry = shared.objects().data_channels.remove(&channel_id);
                    if let Some(entry) = entry {
                        entry.channel.close().await?;
                    }
                    Ok(Map::new())
                })
            }
            _ => not_supported(request),
        }
    }

    fn transceiver(&mut self, request: &RpcRequest, args: &Map<String, Value>) -> RpcOutcome {
        let transceiver_id = request.target.object_id;
        let shared = Arc::clone(&self.shared);
        // Looked up when the operation runs, after every operation queued before it.
        let transceiver = move || {
            shared
                .objects()
                .transceivers
                .get(&transceiver_id)
                .cloned()
                .ok_or_else(|| CallError::invalid("unknown transceiver"))
        };
        match request.name.as_str() {
            "setDirection" => {
                let direction = json::member_str(args, "direction")
                    .or_else(|| request.args.first().and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_owned();
                self.defer(request, async move {
                    let transceiver = transceiver()?;
                    if direction == "stopped" {
                        transceiver.stop().await?;
                    } else {
                        let direction = track::direction(&direction)?;
                        transceiver.set_direction(direction).await?;
                    }
                    Ok(Map::new())
                })
            }
            "setCodecPreferences" => {
                let codecs = args.get("codecs").cloned().unwrap_or(Value::Array(Vec::new()));
                self.defer(request, async move {
                    let codecs = track::codec_preferences(&codecs);
                    transceiver()?.set_codec_preferences(codecs).await?;
                    Ok(Map::new())
                })
            }
            _ => not_supported(request),
        }
    }

    fn sender(&mut self, request: &RpcRequest, args: &Map<String, Value>) -> RpcOutcome {
        let sender_id = request.target.object_id;
        if !self.shared.objects().senders.contains_key(&sender_id) {
            return failure(E_INVALIDARG, "unknown sender");
        }
        let shared = Arc::clone(&self.shared);
        // Looked up when the operation runs, after every operation queued before it, such as a `replaceTrack`.
        let entry = move |shared: &Shared| {
            shared
                .objects()
                .senders
                .get(&sender_id)
                .map(|entry| (entry.peer, entry.sender.clone(), entry.track))
                .ok_or_else(|| CallError::invalid("unknown sender"))
        };
        let sender = move |shared: &Shared| entry(shared).map(|(_, sender, _)| sender);
        match request.name.as_str() {
            "replaceTrack" => {
                let track_id = json::member_id(args, "trackRpcObjectId");
                self.defer(request, async move {
                    let (peer_id, sender, current_track) = entry(&shared)?;
                    let peer = shared.peer(peer_id)?;
                    let sender = track::replace_track(&shared, &peer, sender, current_track, track_id).await?;
                    if let Some(entry) = shared.objects().senders.get_mut(&sender_id) {
                        entry.sender = sender;
                        entry.track = track_id;
                    }
                    Ok(Map::new())
                })
            }
            "setStreams" => {
                let names: Vec<String> = args
                    .get("streams")
                    .and_then(Value::as_array)
                    .map(|streams| {
                        streams
                            .iter()
                            .filter_map(|stream| stream.get("id").and_then(Value::as_str))
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                self.defer(request, async move {
                    if let Some(sender) = sender(&shared)? {
                        sender.set_streams(names).await?;
                    }
                    Ok(Map::new())
                })
            }
            "setParameters" => {
                let parameters = args.clone();
                self.defer(request, async move {
                    let sender = sender(&shared)?.ok_or_else(|| CallError::invalid("the sender has no track"))?;
                    track::set_parameters(&sender, &parameters).await?;
                    Ok(Map::new())
                })
            }
            "getParameters" => self.defer(request, async move {
                let sender = sender(&shared)?.ok_or_else(|| CallError::invalid("the sender has no track"))?;
                track::get_parameters(&sender).await
            }),
            method::GET_STATS => self.defer(request, async move {
                let sender = sender(&shared)?.ok_or_else(|| CallError::invalid("the sender has no track"))?;
                let report = sender.get_stats(std::time::Instant::now()).await?;
                Ok(stats_result(&report))
            }),
            _ => not_supported(request),
        }
    }

    fn receiver(&mut self, request: &RpcRequest) -> RpcOutcome {
        let receiver_id = request.target.object_id;
        let shared = Arc::clone(&self.shared);
        match request.name.as_str() {
            method::GET_STATS => self.defer(request, async move {
                // Looked up when the call runs, after every operation queued before it.
                let receiver = shared.objects().receivers.get(&receiver_id).cloned();
                let receiver = receiver.ok_or_else(|| CallError::invalid("unknown receiver"))?;
                let report = receiver.get_stats(std::time::Instant::now()).await?;
                Ok(stats_result(&report))
            }),
            _ => not_supported(request),
        }
    }

    fn media_stream(&mut self, request: &RpcRequest, args: &Map<String, Value>) -> RpcOutcome {
        match request.name.as_str() {
            method::CREATE_MEDIA_STREAM => {
                let (stream_object_id, _) = self.new_object_id(request, args);
                let stream_id =
                    json::member_str(args, "id").map_or_else(|| format!("stream-{stream_object_id}"), str::to_owned);
                let tracks = track::create_capture_tracks(&self.shared, args);
                let mut objects = self.shared.objects();
                objects.streams.insert(
                    stream_object_id,
                    StreamEntry {
                        id: stream_id.clone(),
                        tracks: tracks.iter().map(|(object_id, _)| *object_id).collect(),
                    },
                );
                let tracks: Vec<Value> = tracks.into_iter().map(|(_, description)| description).collect();
                RpcOutcome::Success(
                    json!({ "rpcObjectId": stream_object_id, "id": stream_id, "tracks": tracks })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                )
            }
            _ => not_supported(request),
        }
    }

    fn media_stream_track(&mut self, request: &RpcRequest, args: &Map<String, Value>) -> RpcOutcome {
        let track_id = request.target.object_id;
        match request.name.as_str() {
            method::CREATE_MEDIA_STREAM_TRACK => {
                let (track_id, _) = self.new_object_id(request, args);
                match track::create_track(&self.shared, track_id, args) {
                    Some(description) => RpcOutcome::Success(description),
                    None => failure(E_INVALIDARG, "unknown track kind"),
                }
            }
            "stop" => {
                track::stop_track(&self.shared, track_id);
                RpcOutcome::Success(Map::new())
            }
            "onEnabledAttributeChanged" => {
                let enabled = json::member_bool(args, "enabled")
                    .or_else(|| request.args.first().and_then(Value::as_bool))
                    .unwrap_or(true);
                track::set_enabled(&self.shared, track_id, enabled);
                RpcOutcome::Success(Map::new())
            }
            // Constraints apply when a capture starts; application sharing is disabled in `sessioninfo`.
            "applyConstraints" | "notifyHostSessionAppShareOcclusions" | "notifyHostSessionAppShareWindowClosed" => {
                RpcOutcome::Success(Map::new())
            }
            _ => not_supported(request),
        }
    }

    fn media_element(&mut self, request: &RpcRequest, args: &Map<String, Value>) -> RpcOutcome {
        let element_id = request.target.object_id;
        match request.name.as_str() {
            "createMediaElement" => {
                let (element_id, assigned) = self.new_object_id(request, args);
                let state = ElementState {
                    visible: true,
                    ..ElementState::default()
                };
                let video = request.args.first().and_then(Value::as_str) == Some(media_element::VIDEO);
                self.shared.objects().elements.insert(
                    element_id,
                    ElementEntry {
                        video,
                        state,
                        ..ElementEntry::default()
                    },
                );
                self.shared.element_changed(element_id);
                let mut result = Map::new();
                if assigned {
                    result.insert("rpcObjectId".to_owned(), Value::from(element_id));
                }
                RpcOutcome::Success(result)
            }
            "setAttribute" => {
                // The attribute comes as a name and a value, or as an object of attributes.
                let attributes = match (request.args.first(), request.args.get(1)) {
                    (Some(Value::String(name)), value) => {
                        json::object_with(name, value.cloned().unwrap_or(Value::Null))
                    }
                    _ => args.clone(),
                };
                {
                    let mut objects = self.shared.objects();
                    let stream = attributes
                        .get("srcObject")
                        .map(|source| source.get("rpcObjectId").and_then(json::id));
                    let Some(element) = objects.elements.get_mut(&element_id) else {
                        return failure(E_INVALIDARG, "unknown media element");
                    };
                    if let Some(stream) = stream {
                        element.state.stream = stream;
                    }
                    if let Some(muted) = json::member_bool(&attributes, "muted") {
                        element.muted = muted;
                    }
                    if let Some(autoplay) = json::member_bool(&attributes, "autoplay") {
                        element.state.playing |= autoplay;
                    }
                    if let Some(video_id) = attributes.get("data-vdi_videoid") {
                        element.state.video_id = video_id
                            .as_str()
                            .map(str::to_owned)
                            .or_else(|| json::id(video_id).map(|id| id.to_string()));
                    }
                }
                self.shared.element_changed(element_id);
                RpcOutcome::Success(Map::new())
            }
            "play"
            | "pause"
            | "notifyVisibilityChanged"
            | "notifyObjectFitChanged"
            | "notifyTransformChanged"
            | "setSinkId" => {
                let first = request.args.first();
                {
                    let mut objects = self.shared.objects();
                    let Some(element) = objects.elements.get_mut(&element_id) else {
                        return failure(E_INVALIDARG, "unknown media element");
                    };
                    match request.name.as_str() {
                        "play" => element.state.playing = true,
                        "pause" => element.state.playing = false,
                        "notifyVisibilityChanged" => {
                            let change = VisibilityChange::from_args(&request.args);
                            element.state.visible = change
                                .visible
                                .or_else(|| json::member_bool(args, "visible"))
                                .unwrap_or(true);
                            // Windows App binds the mapping on every call to a video element, so a call without one
                            // unbinds it.
                            if element.video {
                                element.state.render_hint_id = change.render_hint_id;
                            }
                        }
                        "notifyObjectFitChanged" => {
                            let fit = json::member_str(args, "objectFit").or_else(|| first.and_then(Value::as_str));
                            element.state.object_fit = match fit {
                                Some("fill") => ObjectFit::Fill,
                                Some("cover") => ObjectFit::Cover,
                                _ => ObjectFit::Contain,
                            };
                        }
                        "notifyTransformChanged" => {
                            let transform =
                                json::member_str(args, "transform").or_else(|| first.and_then(Value::as_str));
                            element.state.mirrored =
                                transform.is_some_and(|transform| transform.contains("scaleX(-1)"));
                        }
                        _ => {
                            element.sink_id = json::member_str(args, "sinkId")
                                .or_else(|| first.and_then(Value::as_str))
                                .filter(|sink| !sink.is_empty() && *sink != "default")
                                .map(str::to_owned);
                        }
                    }
                }
                self.shared.element_changed(element_id);
                RpcOutcome::Success(Map::new())
            }
            "shutdown" => {
                self.shared.objects().elements.remove(&element_id);
                if let Some(renderer) = &self.shared.options.renderer {
                    renderer.element_removed(element_id);
                }
                RpcOutcome::Success(Map::new())
            }
            _ => not_supported(request),
        }
    }

    fn media_devices(&mut self, request: &RpcRequest) -> RpcOutcome {
        match request.name.as_str() {
            method::ENUMERATE_DEVICES => {
                let devices: Vec<Value> = self
                    .shared
                    .options
                    .media
                    .devices()
                    .into_iter()
                    .map(|device| {
                        json!({
                            "deviceId": device.device_id,
                            "kind": device.kind.as_str(),
                            "label": device.label,
                            "groupId": "",
                        })
                    })
                    .collect();
                RpcOutcome::Success(json::object_with("devices", Value::Array(devices)))
            }
            // Screen sharing is disabled in `sessioninfo`, so there are no screens or windows to offer.
            "getScreensAsync" => RpcOutcome::Success(json::object_with("screens", Value::Array(Vec::new()))),
            "getWindowsAsync" => RpcOutcome::Success(json::object_with("windows", Value::Array(Vec::new()))),
            "notifyWindowsSourcesFromHost" | "setScreenSharePanelId" => RpcOutcome::Success(Map::new()),
            _ => not_supported(request),
        }
    }

    /// Builds the `sessioninfo` event.
    fn build_session_info(&self, request: &RpcRequest) -> SessionInfo {
        let options = &self.shared.options;
        let remote_app = request
            .other
            .get("session")
            .and_then(|session| session.get("remoteApp"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut version = Map::new();
        let mut put = |key: &str, value: Value| {
            version.insert(key.to_owned(), value);
        };
        put(session_info::CLIENT_OS_NAME, Value::from(crate::os_name()));
        put(
            session_info::CLIENT_OS_VERSION_DETAIL,
            Value::from(options.identity.os_version.as_str()),
        );
        put(session_info::CLIENT_OS, Value::from(crate::os_name()));
        put(session_info::CLIENT_PLATFORM, Value::from(std::env::consts::ARCH));
        put(session_info::CLIENT_OS_PRODUCT_SKU, Value::from(0));
        put(
            session_info::CLIENT_APP_NAME,
            Value::from(options.identity.app_name.as_str()),
        );
        put(
            session_info::CLIENT_APP_VERSION,
            Value::from(options.identity.app_version.as_str()),
        );
        put(session_info::WEBRTC, Value::from(WEBRTC_STACK_VERSION));
        put(session_info::WEBRTC_REDIRECTOR, Value::from(env!("CARGO_PKG_VERSION")));

        let devices = options.media.devices();
        let has = |kind: DeviceKind| devices.iter().any(|device| device.kind == kind);
        let flag = |enabled: bool| {
            Value::from(if enabled {
                session_info::ENABLED
            } else {
                session_info::DISABLED
            })
        };
        let mut features = Map::new();
        // Elements are drawn clipped to the visible region of their geometry mapping, as in Windows App, when the
        // integrator tracks geometry and shows video.
        // UNTESTED: what the session changes when the client reports `disabled` was not recovered.
        let clips = options.geometry.is_some() && options.renderer.is_some();
        features.insert(
            session_info::CLIP_RECT_MODE.to_owned(),
            Value::from(if clips {
                session_info::CLIP_REGION
            } else {
                session_info::DISABLED
            }),
        );
        for (feature, enabled) in [
            (session_info::SCREENSHARE, false),
            (session_info::MULTIMONITOR_SCREENSHARE, false),
            (session_info::APPSHARE, false),
            (session_info::APPSHARE_CLIENT_SUPPORT, false),
            (session_info::GIVE_CONTROL, false),
            (session_info::GIVE_CONTROL_V2, false),
            (session_info::MICROPHONE, has(DeviceKind::AudioInput)),
            (session_info::HID, false),
            (session_info::DATA_CHANNEL, true),
            (session_info::UNIFIED_PLAN, true),
            (session_info::E911_INFO, false),
            (session_info::SHARE_SYSTEM_AUDIO, false),
            (session_info::SECONDARY_RINGER, false),
            (session_info::MIRROR_MYSELF_VIDEO, options.renderer.is_some()),
            (session_info::BACKGROUND_EFFECTS, false),
        ] {
            features.insert(feature.to_owned(), flag(enabled));
        }
        features.insert(session_info::MAX_SIMULCAST_LAYERS.to_owned(), Value::from(1));
        features.insert(
            session_info::MAX_OUTGOING_RESOLUTION.to_owned(),
            Value::from(options.max_outgoing_resolution),
        );

        SessionInfo {
            display_width: options.display_width,
            display_height: options.display_height,
            version,
            vdi_mode: u32::from(remote_app),
            endpoint_id: options.endpoint_id.clone(),
            activity_id: options.activity_id.clone(),
            features,
        }
    }
}

/// `webRTC` member of the `sessioninfo` event's `version`.
const WEBRTC_STACK_VERSION: &str = "webrtc-rs 0.21.3";

impl WebRtcHandler for WebRtcBackend {
    fn session_info(&mut self, request: &RpcRequest) -> SessionInfo {
        info!("Teams WebRTC redirection session started");
        self.build_session_info(request)
    }

    fn call(&mut self, request: &RpcRequest) -> RpcOutcome {
        self.dispatch(request)
    }

    fn channel_closed(&mut self) {
        let objects = core::mem::take(&mut *self.shared.objects());
        if let Some(renderer) = &self.shared.options.renderer {
            for element_id in objects.elements.keys() {
                renderer.element_removed(*element_id);
            }
        }
        for track in objects.tracks.values() {
            track.stop();
        }
        let mut peers: Vec<_> = objects.peers.into_values().collect();
        let shared = Arc::clone(&self.shared);
        // Queued after the calls that came before the closing, so that it also closes the peer connections they create.
        let _ = self.jobs.send(Box::pin(async move {
            peers.extend(core::mem::take(&mut shared.objects().peers).into_values());
            for peer in peers {
                if let Err(error) = peer.close().await {
                    debug!(%error, "Unable to close a peer connection");
                }
            }
            shared.tasks().abort_all();
        }));
    }
}

impl Drop for WebRtcBackend {
    fn drop(&mut self) {
        self.channel_closed();
    }
}

/// The `RTCConfiguration` of `createPeerConnection` and `setConfiguration`, their first argument.
fn requested_configuration(request: &RpcRequest) -> webrtc::peer_connection::RTCConfiguration {
    request
        .args
        .first()
        .and_then(Value::as_object)
        .map(json::rtc_configuration)
        .unwrap_or_default()
}

/// Builds a peer connection whose events go to the session as events of the object `peer_id`.
async fn build_peer_connection(
    shared: &Arc<Shared>,
    peer_id: u64,
    config: webrtc::peer_connection::RTCConfiguration,
) -> Result<Arc<dyn PeerConnection>, CallError> {
    let mut media_engine = MediaEngine::default();
    track::register_codecs(&mut media_engine)?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
    let builder = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_handler(Arc::new(PeerEvents {
            peer_id,
            shared: Arc::downgrade(shared),
        }))
        .with_udp_addrs(shared.options.bind_addresses.clone());
    let peer = Box::pin(builder.build()).await?;
    Ok(Arc::new(peer))
}

/// Raises the events of one peer connection.
struct PeerEvents {
    peer_id: u64,
    shared: Weak<Shared>,
}

impl PeerEvents {
    fn raise(&self, name: &str, args: Map<String, Value>) {
        if let Some(shared) = self.shared.upgrade() {
            shared.event(
                ObjectRef::new(object_type::RTC_PEER_CONNECTION, self.peer_id),
                name,
                args,
            );
        }
    }
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for PeerEvents {
    async fn on_negotiation_needed(&self) {
        self.raise(event::NEGOTIATION_NEEDED, Map::new());
    }

    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        self.raise(
            event::ICE_CANDIDATE,
            json::object_with("candidate", json::ice_candidate_event(&event.candidate)),
        );
    }

    async fn on_signaling_state_change(&self, state: RTCSignalingState) {
        self.raise(event::SIGNALING_STATE_CHANGE, json::state_args(&state.to_string()));
    }

    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        self.raise(event::ICE_CONNECTION_STATE_CHANGE, json::state_args(&state.to_string()));
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        self.raise(event::ICE_GATHERING_STATE_CHANGE, json::state_args(&state.to_string()));
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        self.raise(event::CONNECTION_STATE_CHANGE, json::state_args(&state.to_string()));
    }

    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let channel_id = shared.objects().allocate();
        let description = data_channel_description(channel_id, &channel).await;
        // Registered first, so that the session can send as soon as it learns about the channel.
        track_data_channel(&shared, channel_id, channel);
        self.raise(event::DATA_CHANNEL, json::object_with("datachannel", description));
    }

    async fn on_track(&self, remote: Arc<dyn webrtc::media_stream::track_remote::TrackRemote>) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let Some(args) = track::remote_track_added(&shared, self.peer_id, remote).await else {
            return;
        };
        self.raise(event::TRACK, args);
    }
}

/// Registers a data channel, raises its events, and sends what the session queues on it.
fn track_data_channel(shared: &Arc<Shared>, channel_id: u64, channel: Arc<dyn DataChannel>) {
    let (sends, mut queue) = mpsc::unbounded_channel::<Outgoing>();
    shared.objects().data_channels.insert(
        channel_id,
        DataChannelEntry {
            channel: Arc::clone(&channel),
            sends,
        },
    );

    let sender = Arc::clone(&channel);
    shared.spawn(async move {
        while let Some(payload) = queue.recv().await {
            let result = match payload {
                Outgoing::Text(text) => sender.send_text(&text).await,
                Outgoing::Binary(data) => sender.send(bytes::BytesMut::from(data.as_slice())).await,
            };
            if let Err(error) = result {
                debug!(%error, "Unable to send on a data channel");
            }
        }
    });

    let events = Arc::downgrade(shared);
    shared.spawn(async move {
        let target = ObjectRef::new(object_type::RTC_DATA_CHANNEL, channel_id);
        while let Some(channel_event) = channel.poll().await {
            let Some(shared) = events.upgrade() else {
                return;
            };
            // UNTESTED: the arguments of the `message` and `state` events were not recovered; they mirror the
            // arguments of `send` and of the peer connection's state events.
            let (name, args) = match channel_event {
                DataChannelEvent::OnOpen => ("state", json::state_args("open")),
                DataChannelEvent::OnClosing => ("state", json::state_args("closing")),
                DataChannelEvent::OnClose => ("state", json::state_args("closed")),
                DataChannelEvent::OnMessage(message) if message.is_string => (
                    "message",
                    json::object_with("data", Value::from(String::from_utf8_lossy(&message.data).into_owned())),
                ),
                DataChannelEvent::OnMessage(message) => {
                    use base64::Engine as _;
                    let encoded = base64::engine::general_purpose::STANDARD.encode(&message.data);
                    ("message", json::object_with("base64MessageData", Value::from(encoded)))
                }
                _ => continue,
            };
            shared.event(target.clone(), name, args);
        }
        trace!(channel_id, "Data channel events ended");
    });
}

/// Describes a data channel the way the `datachannel` event does.
async fn data_channel_description(channel_id: u64, channel: &Arc<dyn DataChannel>) -> Value {
    json!({
        "rpcObjectId": channel_id,
        "label": channel.label().await.unwrap_or_default(),
        "id": channel.id(),
        "negotiated": channel.negotiated().await.unwrap_or(false),
        "ordered": channel.ordered().await.unwrap_or(true),
        "maxPacketLifeTime": channel.max_packet_life_time().await.ok().flatten(),
        "maxRetransmits": channel.max_retransmits().await.ok().flatten(),
        "protocol": channel.protocol().await.unwrap_or_default(),
        "state": channel.ready_state().await.map(|state| state.to_string()).unwrap_or_default(),
    })
}

/// Reads an `RTCDataChannelInit` dictionary.
fn data_channel_init(args: &Map<String, Value>) -> RTCDataChannelInit {
    let negotiated = json::member_bool(args, "negotiated").unwrap_or(false);
    RTCDataChannelInit {
        ordered: json::member_bool(args, "ordered").unwrap_or(true),
        max_packet_life_time: json::member_u32(args, "maxPacketLifeTime").and_then(|value| u16::try_from(value).ok()),
        max_retransmits: json::member_u32(args, "maxRetransmits").and_then(|value| u16::try_from(value).ok()),
        protocol: json::member_str(args, "protocol").unwrap_or_default().to_owned(),
        negotiated: if negotiated {
            json::member_u32(args, "id").and_then(|value| u16::try_from(value).ok())
        } else {
            None
        },
    }
}

/// Reads the `{type, sdp}` description of `setLocalDescription` and `setRemoteDescription`.
fn session_description(args: &Map<String, Value>) -> Option<Result<RTCSessionDescription, CallError>> {
    let sdp = json::member_str(args, "sdp")?.to_owned();
    let description = match json::member_str(args, "type") {
        Some("offer") => RTCSessionDescription::offer(sdp),
        Some("answer") => RTCSessionDescription::answer(sdp),
        Some("pranswer") => RTCSessionDescription::pranswer(sdp),
        Some("rollback") => RTCSessionDescription::rollback(Some(sdp)),
        _ => return Some(Err(CallError::invalid("unknown session description type"))),
    };
    Some(description.map_err(CallError::from))
}

fn description_result(description: &RTCSessionDescription) -> Map<String, Value> {
    json::object_with(
        "desc",
        json!({ "type": description.sdp_type.to_string(), "sdp": description.sdp }),
    )
}

/// The object IDs of `streamRpcObjectIds`, or of the `rpcObjectId` members of `streams`.
fn stream_object_ids(value: Option<&Value>) -> Vec<u64> {
    value
        .and_then(Value::as_array)
        .map(|streams| {
            streams
                .iter()
                .filter_map(|stream| json::id(stream).or_else(|| stream.get("rpcObjectId").and_then(json::id)))
                .collect()
        })
        .unwrap_or_default()
}

/// The stream IDs of the given stream objects.
fn stream_names(shared: &Shared, stream_ids: &[u64]) -> Vec<String> {
    let objects = shared.objects();
    stream_ids
        .iter()
        .filter_map(|stream_id| objects.streams.get(stream_id).map(|stream| stream.id.clone()))
        .collect()
}

/// Registers the transceiver, sender, and receiver of `addTransceiver` under the IDs the session chose.
async fn register_transceiver(
    shared: &Arc<Shared>,
    peer_id: u64,
    (transceiver_id, sender_id, receiver_id): (Option<u64>, Option<u64>, Option<u64>),
    track_id: Option<u64>,
    transceiver: &Arc<dyn RtpTransceiver>,
) -> CallResult {
    let sender = transceiver.sender().await?;
    let receiver = transceiver.receiver().await?;
    let mid = transceiver.mid().await?;
    let mut objects = shared.objects();
    let transceiver_id = transceiver_id.unwrap_or_else(|| objects.allocate());
    let sender_id = sender_id.unwrap_or_else(|| objects.allocate());
    let receiver_id = receiver_id.unwrap_or_else(|| objects.allocate());
    objects.transceivers.insert(transceiver_id, Arc::clone(transceiver));
    objects.senders.insert(
        sender_id,
        SenderEntry {
            peer: peer_id,
            sender,
            track: track_id,
        },
    );
    if let Some(receiver) = receiver {
        objects.receivers.insert(receiver_id, receiver);
    }
    Ok(json!({
        "transceiverRpcObjectId": transceiver_id,
        "senderRpcObjectId": sender_id,
        "receiverRpcObjectId": receiver_id,
        "mid": mid,
    })
    .as_object()
    .cloned()
    .unwrap_or_default())
}

/// The `getStats` result: `stats`, an array of W3C stats dictionaries.
///
/// UNTESTED: the result shape Windows App returns was not recovered.
fn stats_result(report: &webrtc::peer_connection::RTCStatsReport) -> Map<String, Value> {
    use webrtc::peer_connection::RTCStatsReportEntry as Entry;

    let stats: Vec<Value> = report
        .iter()
        .filter_map(|entry| {
            let value = match entry {
                Entry::PeerConnection(stats) => serde_json::to_value(stats),
                Entry::Transport(stats) => serde_json::to_value(stats),
                Entry::IceCandidatePair(stats) => serde_json::to_value(stats),
                Entry::LocalCandidate(stats) | Entry::RemoteCandidate(stats) => serde_json::to_value(stats),
                Entry::Certificate(stats) => serde_json::to_value(stats),
                Entry::Codec(stats) => serde_json::to_value(stats),
                Entry::DataChannel(stats) => serde_json::to_value(stats),
                Entry::InboundRtp(stats) => serde_json::to_value(stats),
                Entry::OutboundRtp(stats) => serde_json::to_value(stats),
                Entry::RemoteInboundRtp(stats) => serde_json::to_value(stats),
                Entry::RemoteOutboundRtp(stats) => serde_json::to_value(stats),
                Entry::AudioSource(stats) => serde_json::to_value(stats),
                Entry::VideoSource(stats) => serde_json::to_value(stats),
                Entry::AudioPlayout(stats) => serde_json::to_value(stats),
                _ => return None,
            };
            value.ok()
        })
        .collect();
    json::object_with("stats", Value::Array(stats))
}

/// Answers the redirector's own methods.
fn redirector(request: &RpcRequest) -> RpcOutcome {
    match request.name.as_str() {
        // Windows App reads no argument of `notifyClipRectChanged`: clip regions arrive through geometry tracking.
        // The rest are notifications and diagnostics the endpoint has no use for.
        "notifyClipRectChanged"
        | "pauseNotifyAudio"
        | "setTeamsAppVolume"
        | "processHotkeyInput"
        | "sendBRBLogs"
        | "setTeamsCallInfo" => RpcOutcome::Success(Map::new()),
        "getE911Info" => RpcOutcome::Success(Map::new()),
        // The secondary ringer and background effects are disabled in `sessioninfo`.
        "playNotifyAudio" | "EnableEffects" | "DisableEffects" => not_supported(request),
        _ => not_supported(request),
    }
}

fn not_supported(request: &RpcRequest) -> RpcOutcome {
    debug!(
        object_type = %request.target.object_type,
        name = %request.name,
        "Declining an unsupported WebRTC call"
    );
    failure(E_NOTIMPL, format!("{} is not supported", request.name))
}

fn failure(hr: i32, details: impl Into<String>) -> RpcOutcome {
    RpcOutcome::Failure {
        hr,
        error_details: Some(details.into()),
    }
}

/// Truncates diagnostic text to the 255 characters Windows App keeps.
fn truncate(mut details: String) -> String {
    if let Some((index, _)) = details.char_indices().nth(255) {
        details.truncate(index);
    }
    details
}
