//! WebRTC redirection channel, the media path that the Teams client in the session drives remotely.
//!
//! The in-session Teams client mirrors the browser WebRTC API: it creates peer connections, media streams, tracks, and
//! video elements as remote objects and calls their methods over this channel, and the endpoint runs the WebRTC stack
//! and the media devices locally.
//! The crate decodes the calls and encodes the responses and events; the integrator's [`WebRtcHandler`] runs the
//! WebRTC stack.
//! See [`PROTOCOL.md`] for the message shapes and the client behavior.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-teamsredir/PROTOCOL.md#webrtc-redirection

use alloc::borrow::ToOwned as _;
use alloc::boxed::Box;
use alloc::string::{String, ToString as _};
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, decode, impl_as_any, invalid_field_err,
};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err, pdu_other_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use serde_json::{Map, Value};
use tracing::{debug, trace, warn};

use crate::json::{ObjectWriter, dvc_text_message, encode_text, parse_object, read_text, wrong_type};

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "com.microsoft.rdc.dvc.webrtc.1";

/// Success.
pub const S_OK: i32 = 0;
/// Unspecified failure.
pub const E_FAIL: i32 = 0x8000_4005u32.cast_signed();
/// An argument is missing or malformed.
pub const E_INVALIDARG: i32 = 0x8007_0057u32.cast_signed();
/// `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)`, which Windows App returns for an unknown object type.
pub const E_NOT_SUPPORTED: i32 = 0x8007_0032u32.cast_signed();

/// Remote object types a request can target.
pub mod object_type {
    pub const RTC_PEER_CONNECTION: &str = "RTCPeerConnection";
    pub const RTC_DATA_CHANNEL: &str = "RTCDataChannel";
    pub const RTC_RTP_TRANSCEIVER: &str = "RTCRtpTransceiver";
    pub const RTC_RTP_SENDER: &str = "RTCRtpSender";
    pub const RTC_RTP_RECEIVER: &str = "RTCRtpReceiver";
    pub const RTC_DTMF_SENDER: &str = "RTCDTMFSender";
    pub const MEDIA_STREAM: &str = "MediaStream";
    pub const MEDIA_STREAM_TRACK: &str = "MediaStreamTrack";
    pub const MEDIA_ELEMENT: &str = "MediaElement";
    pub const MEDIA_DEVICES: &str = "MediaDevices";
    pub const SCREEN_CAPTURE_SOURCE: &str = "ScreenCaptureSource";
    pub const AUDIO_CONTEXT: &str = "AudioContext";
    pub const AUDIO_NODE: &str = "AudioNode";
    pub const HID_MANAGER: &str = "HidManager";
    pub const HID_DEVICE: &str = "HidDevice";
    pub const CONTROL_INJECTOR: &str = "ControlInjector";
    /// The redirector itself, always addressed with object ID 0.
    pub const RD_WEBRTC_REDIRECTOR: &str = "RDWebRTCRedirector";

    /// Every object type Windows App dispatches; requests for any other type fail with
    /// [`E_NOT_SUPPORTED`](super::E_NOT_SUPPORTED).
    pub const ALL: &[&str] = &[
        RTC_PEER_CONNECTION,
        RTC_DATA_CHANNEL,
        RTC_RTP_TRANSCEIVER,
        RTC_RTP_SENDER,
        RTC_RTP_RECEIVER,
        RTC_DTMF_SENDER,
        MEDIA_STREAM,
        MEDIA_STREAM_TRACK,
        MEDIA_ELEMENT,
        MEDIA_DEVICES,
        SCREEN_CAPTURE_SOURCE,
        AUDIO_CONTEXT,
        AUDIO_NODE,
        HID_MANAGER,
        HID_DEVICE,
        CONTROL_INJECTOR,
        RD_WEBRTC_REDIRECTOR,
    ];
}

/// Method names of the requests that set up and negotiate a call.
///
/// `PROTOCOL.md` lists every method of every object type.
pub mod method {
    /// `RDWebRTCRedirector` handshake; answered by the `sessioninfo` event instead of a response.
    pub const SET_VERSION_INFO: &str = "setVersionInfo";
    pub const CREATE_PEER_CONNECTION: &str = "createPeerConnection";
    pub const CREATE_OFFER: &str = "createOffer";
    pub const CREATE_ANSWER: &str = "createAnswer";
    pub const SET_LOCAL_DESCRIPTION: &str = "setLocalDescription";
    pub const SET_REMOTE_DESCRIPTION: &str = "setRemoteDescription";
    pub const ADD_ICE_CANDIDATE: &str = "addIceCandidate";
    pub const ADD_TRACK: &str = "addTrack";
    pub const REMOVE_TRACK: &str = "removeTrack";
    pub const ADD_TRANSCEIVER: &str = "addTransceiver";
    pub const CREATE_DATA_CHANNEL: &str = "createDataChannel";
    pub const GET_STATS: &str = "getStats";
    pub const CLOSE: &str = "close";
    pub const CREATE_MEDIA_STREAM: &str = "createMediaStream";
    pub const CREATE_MEDIA_STREAM_TRACK: &str = "createMediaStreamTrack";
    pub const CREATE_MEDIA_ELEMENT: &str = "createMediaElement";
    /// `MediaElement` visibility and placement, see [`VisibilityChange`](super::VisibilityChange).
    pub const NOTIFY_VISIBILITY_CHANGED: &str = "notifyVisibilityChanged";
    pub const ENUMERATE_DEVICES: &str = "enumerateDevices";
    /// `RDWebRTCRedirector` notification whose arguments Windows App does not read.
    pub const NOTIFY_CLIP_RECT_CHANGED: &str = "notifyClipRectChanged";
}

/// Kinds of media element, the first argument of `createMediaElement`.
pub mod media_element {
    /// A video element, which the session places through geometry tracking; any other kind carries no picture.
    pub const VIDEO: &str = "video";
}

/// Event names the client raises.
pub mod event {
    /// `RDWebRTCRedirector` session information, the answer to `setVersionInfo`.
    pub const SESSION_INFO: &str = "sessioninfo";
    pub const ICE_CANDIDATE: &str = "icecandidate";
    pub const NEGOTIATION_NEEDED: &str = "negotiationneeded";
    pub const SIGNALING_STATE_CHANGE: &str = "signalingstatechange";
    pub const ICE_CONNECTION_STATE_CHANGE: &str = "iceconnectionstatechange";
    pub const CONNECTION_STATE_CHANGE: &str = "connectionstatechange";
    pub const ICE_GATHERING_STATE_CHANGE: &str = "icegatheringstatechange";
    pub const TRACK: &str = "track";
    pub const DATA_CHANNEL: &str = "datachannel";
    pub const DEVICE_CHANGE: &str = "devicechange";
}

/// Member names of the `version` and `features` objects of the `sessioninfo` event.
pub mod session_info {
    pub const CLIENT_OS_NAME: &str = "clientOSName";
    pub const CLIENT_OS_VERSION_DETAIL: &str = "clientOSVersionDetail";
    pub const CLIENT_OS: &str = "clientOS";
    pub const CLIENT_PLATFORM: &str = "clientPlatform";
    pub const CLIENT_OS_PRODUCT_SKU: &str = "clientOSProductSKU";
    pub const CLIENT_APP_NAME: &str = "clientAppName";
    pub const CLIENT_APP_VERSION: &str = "clientAppVersion";
    pub const WEBRTC: &str = "webRTC";
    pub const WEBRTC_REDIRECTOR: &str = "webRTCRedirector";
    pub const OOB_CLIENT: &str = "oobClient";

    /// Feature value for an enabled feature.
    pub const ENABLED: &str = "enabled";
    /// Feature value for a disabled feature.
    pub const DISABLED: &str = "disabled";
    /// `clipRectMode` value when the client clips video windows to a region.
    pub const CLIP_REGION: &str = "clipRegion";

    pub const CLIP_RECT_MODE: &str = "clipRectMode";
    pub const SCREENSHARE: &str = "screenshare";
    pub const MULTIMONITOR_SCREENSHARE: &str = "multimonitorscreenshare";
    pub const APPSHARE: &str = "appshare";
    pub const APPSHARE_CLIENT_SUPPORT: &str = "appshareClientSupport";
    pub const GIVE_CONTROL: &str = "givecontrol";
    pub const GIVE_CONTROL_V2: &str = "givecontrolv2";
    pub const MICROPHONE: &str = "microphone";
    pub const HID: &str = "hid";
    pub const DATA_CHANNEL: &str = "datachannel";
    pub const UNIFIED_PLAN: &str = "unifiedplan";
    pub const E911_INFO: &str = "e911info";
    pub const SHARE_SYSTEM_AUDIO: &str = "sharesystemaudio";
    pub const SECONDARY_RINGER: &str = "secondaryringer";
    pub const MIRROR_MYSELF_VIDEO: &str = "mirrormyselfvideo";
    pub const BACKGROUND_EFFECTS: &str = "backgroundeffects";
    pub const MAX_SIMULCAST_LAYERS: &str = "maxSimulcastLayers";
    pub const MAX_OUTGOING_RESOLUTION: &str = "maxOutgoingResolution";
}

/// A remote object: its type and the ID the in-session client assigned to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectRef {
    pub object_type: String,
    /// Zero addresses the type itself, as in constructor calls and redirector calls.
    pub object_id: u64,
}

impl ObjectRef {
    pub fn new(object_type: impl Into<String>, object_id: u64) -> Self {
        Self {
            object_type: object_type.into(),
            object_id,
        }
    }
}

/// Server to client: a method call on a remote object.
///
/// Envelope members are converted as Windows App converts them: an ID written as a fraction, a boolean or a string of
/// digits reads as an integer, and a member that is missing or that Windows App does not convert takes its default:
/// a zero ID, an empty name, no arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcRequest {
    /// Zero means the caller expects no response.
    pub call_id: u64,
    pub target: ObjectRef,
    pub name: String,
    /// `rpcArgs`, the positional arguments.
    pub args: Vec<Value>,
    /// Top-level members outside the envelope, such as the `session` and `features` objects of `setVersionInfo`.
    pub other: Map<String, Value>,
}

impl RpcRequest {
    const NAME: &'static str = "WEBRTC_RPC_REQUEST";

    fn to_json(&self) -> String {
        let mut writer = ObjectWriter::new();
        writer
            .unsigned("rpcCallId", self.call_id)
            .string("rpcObjectType", &self.target.object_type)
            .unsigned("rpcObjectId", self.target.object_id)
            .string("rpcName", &self.name)
            .value("rpcArgs", &Value::Array(self.args.clone()))
            .members(&self.other);
        writer.finish()
    }
}

impl Encode for RpcRequest {
    /// Encodes the request without a NUL terminator, which the client does not require.
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        encode_text(dst, &self.to_json(), false)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    /// Serializes the request to measure it.
    fn size(&self) -> usize {
        self.to_json().len()
    }
}

impl<'de> Decode<'de> for RpcRequest {
    /// Decodes one request, with or without a trailing NUL terminator.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let text = read_text(src, Self::NAME)?;
        let mut object = parse_object(src, text, Self::NAME)?;
        let call_id = take_u64(&mut object, Self::NAME, "rpcCallId");
        let object_type = take_string(&mut object, Self::NAME, "rpcObjectType");
        let object_id = take_u64(&mut object, Self::NAME, "rpcObjectId");
        let name = take_string(&mut object, Self::NAME, "rpcName");
        let args = match object.remove("rpcArgs") {
            None => Vec::new(),
            Some(Value::Array(args)) => args,
            Some(value) => {
                trace!(
                    context = Self::NAME,
                    member = "rpcArgs",
                    %value,
                    "Reading a member of the wrong JSON type as its default"
                );
                Vec::new()
            }
        };
        Ok(Self {
            call_id,
            target: ObjectRef { object_type, object_id },
            name,
            args,
            other: object,
        })
    }
}

/// Client to server: the outcome of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcResponse {
    /// Never zero: requests with call ID zero get no response.
    pub call_id: u64,
    pub target: ObjectRef,
    pub name: String,
    /// HRESULT of the call; negative on failure.
    pub hr: i32,
    /// `result`, the method's return value, such as `{"desc":{"type":"offer","sdp":"..."}}` for `createOffer`.
    pub result: Option<Map<String, Value>>,
    /// `errorDetails`, a diagnostic text Windows App adds to failures.
    pub error_details: Option<String>,
}

impl RpcResponse {
    const NAME: &'static str = "WEBRTC_RPC_RESPONSE";

    /// Creates a successful response to `request`.
    pub fn success(request: &RpcRequest, result: Map<String, Value>) -> Self {
        Self {
            call_id: request.call_id,
            target: request.target.clone(),
            name: request.name.clone(),
            hr: S_OK,
            result: Some(result),
            error_details: None,
        }
    }

    /// Creates a failed response to `request`.
    pub fn failure(request: &RpcRequest, hr: i32, error_details: Option<String>) -> Self {
        Self {
            call_id: request.call_id,
            target: request.target.clone(),
            name: request.name.clone(),
            hr,
            result: None,
            error_details,
        }
    }

    fn to_json(&self) -> String {
        let mut writer = ObjectWriter::new();
        writer.string("rpcObjectType", &self.target.object_type);
        // Windows App omits a zero object ID from responses.
        if self.target.object_id != 0 {
            writer.unsigned("rpcObjectId", self.target.object_id);
        }
        writer
            .string("rpcName", &self.name)
            .unsigned("rpcCallId", self.call_id)
            .signed("hr", i64::from(self.hr));
        if let Some(result) = &self.result {
            writer.object("result", result);
        }
        if let Some(error_details) = &self.error_details {
            writer.string("errorDetails", error_details);
        }
        writer.finish()
    }

    /// Serializes the response once for sending on the channel.
    pub fn into_dvc_message(self) -> DvcMessage {
        dvc_text_message(Self::NAME, self.to_json(), true)
    }
}

impl Encode for RpcResponse {
    /// Encodes the response followed by the NUL terminator Windows App sends.
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        encode_text(dst, &self.to_json(), true)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    /// Serializes the response to measure it; [`Self::into_dvc_message`] serializes it once for sending.
    fn size(&self) -> usize {
        self.to_json().len() + 1 /* NUL terminator */
    }
}

impl<'de> Decode<'de> for RpcResponse {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let text = read_text(src, Self::NAME)?;
        let mut object = parse_object(src, text, Self::NAME)?;
        let call_id = take_u64(&mut object, Self::NAME, "rpcCallId");
        let object_type = take_string(&mut object, Self::NAME, "rpcObjectType");
        let object_id = take_u64(&mut object, Self::NAME, "rpcObjectId");
        let name = take_string(&mut object, Self::NAME, "rpcName");
        let hr = take_hresult(src, &mut object, Self::NAME)?;
        let result = match object.remove("result") {
            None => None,
            Some(Value::Object(result)) => Some(result),
            Some(_) => return Err(wrong_type(src, Self::NAME, "result")),
        };
        let error_details = match object.remove("errorDetails") {
            None => None,
            Some(Value::String(details)) => Some(details),
            Some(_) => return Err(wrong_type(src, Self::NAME, "errorDetails")),
        };
        Ok(Self {
            call_id,
            target: ObjectRef { object_type, object_id },
            name,
            hr,
            result,
            error_details,
        })
    }
}

/// Client to server: an event raised by a remote object, such as a gathered ICE candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcEvent {
    pub target: ObjectRef,
    pub name: String,
    pub hr: i32,
    /// `rpcEventArgs`.
    pub args: Map<String, Value>,
}

impl RpcEvent {
    const NAME: &'static str = "WEBRTC_RPC_EVENT";

    /// Creates a successful event.
    pub fn new(target: ObjectRef, name: impl Into<String>, args: Map<String, Value>) -> Self {
        Self {
            target,
            name: name.into(),
            hr: S_OK,
            args,
        }
    }

    fn to_json(&self) -> String {
        let mut target = ObjectWriter::new();
        target.string("rpcObjectType", &self.target.object_type);
        // Windows App omits a zero object ID from event targets.
        if self.target.object_id != 0 {
            target.unsigned("rpcObjectId", self.target.object_id);
        }
        let mut writer = ObjectWriter::new();
        writer
            .nested("rpcEventTarget", target)
            .string("rpcEventName", &self.name)
            .signed("hr", i64::from(self.hr))
            .object("rpcEventArgs", &self.args);
        writer.finish()
    }

    /// Serializes the event once for sending on the channel.
    pub fn into_dvc_message(self) -> DvcMessage {
        dvc_text_message(Self::NAME, self.to_json(), true)
    }
}

impl Encode for RpcEvent {
    /// Encodes the event followed by the NUL terminator Windows App sends.
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        encode_text(dst, &self.to_json(), true)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    /// Serializes the event to measure it; [`Self::into_dvc_message`] serializes it once for sending.
    fn size(&self) -> usize {
        self.to_json().len() + 1 /* NUL terminator */
    }
}

impl<'de> Decode<'de> for RpcEvent {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let text = read_text(src, Self::NAME)?;
        let mut object = parse_object(src, text, Self::NAME)?;
        let mut target = match object.remove("rpcEventTarget") {
            Some(Value::Object(target)) => target,
            _ => return Err(wrong_type(src, Self::NAME, "rpcEventTarget")),
        };
        let object_type = take_string(&mut target, Self::NAME, "rpcObjectType");
        let object_id = take_u64(&mut target, Self::NAME, "rpcObjectId");
        let name = take_string(&mut object, Self::NAME, "rpcEventName");
        let hr = take_hresult(src, &mut object, Self::NAME)?;
        let args = match object.remove("rpcEventArgs") {
            None => Map::new(),
            Some(Value::Object(args)) => args,
            Some(_) => return Err(wrong_type(src, Self::NAME, "rpcEventArgs")),
        };
        Ok(Self {
            target: ObjectRef { object_type, object_id },
            name,
            hr,
            args,
        })
    }
}

/// Session information the client reports in its `sessioninfo` event, the answer to `setVersionInfo`.
///
/// The [`session_info`] module names the members of `version` and `features`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub display_width: u32,
    pub display_height: u32,
    /// `version`: client OS and application identification, and the WebRTC and redirector versions.
    pub version: Map<String, Value>,
    /// `session.vdiMode`: 1 in a RemoteApp session, 0 in a full desktop.
    pub vdi_mode: u32,
    /// `session.endpointId`.
    pub endpoint_id: String,
    /// `session.activityId`, the connection's activity GUID in braced form.
    pub activity_id: String,
    /// `features`: `"enabled"` or `"disabled"` for each feature, and the call constraints as numbers.
    pub features: Map<String, Value>,
}

impl SessionInfo {
    /// Builds the `sessioninfo` event, which targets the redirector object.
    pub fn into_event(self) -> RpcEvent {
        let mut display = Map::new();
        display.insert("width".to_owned(), Value::from(self.display_width));
        display.insert("height".to_owned(), Value::from(self.display_height));
        let mut session = Map::new();
        session.insert("vdiMode".to_owned(), Value::from(self.vdi_mode));
        session.insert("endpointId".to_owned(), Value::String(self.endpoint_id));
        session.insert("activityId".to_owned(), Value::String(self.activity_id));

        let mut args = Map::new();
        args.insert("display".to_owned(), Value::Object(display));
        args.insert("version".to_owned(), Value::Object(self.version));
        args.insert("session".to_owned(), Value::Object(session));
        args.insert("features".to_owned(), Value::Object(self.features));
        RpcEvent::new(
            ObjectRef::new(object_type::RD_WEBRTC_REDIRECTOR, 0),
            event::SESSION_INFO,
            args,
        )
    }
}

/// The arguments of `MediaElement.notifyVisibilityChanged`: whether the session shows the element, and which geometry
/// mapping places it.
///
/// The session reports where a video element is through [MS-RDPEGT] geometry tracking rather than over this channel:
/// `renderHintId` names the mapping whose geometry updates carry the element's rectangle in session desktop pixels and
/// its visible region.
/// Windows App reads `renderHintId` only for elements created with the [`media_element::VIDEO`] kind.
/// See [`PROTOCOL.md`] for the evidence.
///
/// [MS-RDPEGT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegt/
/// [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-teamsredir/PROTOCOL.md#video-element-placement
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibilityChange {
    /// `rpcArgs[0]`, a boolean, converted as Windows App's `GetBoolValue` does: a string is true when it is `1` or
    /// `true` in any case, and a number when it is not zero.
    /// `None` when it is missing, null, an array or an object, which Windows App reads as false.
    pub visible: Option<bool>,
    /// `rpcArgs[1]`, the geometry mapping ID written as a decimal string; `None` when it is missing, not a string of
    /// decimal digits, or zero, which Windows App treats as no mapping.
    pub render_hint_id: Option<u64>,
}

impl VisibilityChange {
    /// Reads the positional arguments of a `notifyVisibilityChanged` request.
    ///
    /// UNTESTED: Windows App parses `renderHintId` with `wcstoull`, which also accepts leading white space, a sign,
    /// and trailing garbage; this reads only a string made of decimal digits.
    pub fn from_args(args: &[Value]) -> Self {
        let visible = match args.first() {
            Some(Value::Bool(visible)) => Some(*visible),
            Some(Value::String(text)) => Some(text == "1" || text.eq_ignore_ascii_case("true")),
            Some(Value::Number(number)) => number.as_f64().map(|number| number != 0.0),
            Some(Value::Null | Value::Array(_) | Value::Object(_)) | None => None,
        };
        let render_hint_id = args
            .get(1)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|text| text.parse::<u64>().ok())
            .filter(|id| *id != 0);
        Self {
            visible,
            render_hint_id,
        }
    }

    /// The positional arguments the session sends for this change.
    pub fn to_args(&self) -> Vec<Value> {
        let mut args = vec![self.visible.map_or(Value::Null, Value::Bool)];
        if let Some(render_hint_id) = self.render_hint_id {
            args.push(Value::String(render_hint_id.to_string()));
        }
        args
    }
}

/// How the handler completed a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcOutcome {
    /// The call succeeded with this `result` object.
    Success(Map<String, Value>),
    /// The call failed.
    Failure { hr: i32, error_details: Option<String> },
    /// The call completes asynchronously; the integrator later sends the response through
    /// [`WebRtcClient::send_response`].
    Pending,
}

impl RpcOutcome {
    /// The response that answers `request` with this outcome, or `None` while the call is still pending or when
    /// `request` has call ID 0, which takes no response.
    pub fn into_response(self, request: &RpcRequest) -> Option<RpcResponse> {
        if request.call_id == 0 {
            // A request without a call ID is a notification, which the session sends routinely.
            if !matches!(self, Self::Pending) {
                trace!(name = %request.name, "Dropping the response to a request without a call ID");
            }
            return None;
        }
        match self {
            Self::Success(result) => Some(RpcResponse::success(request, result)),
            Self::Failure { hr, error_details } => Some(RpcResponse::failure(request, hr, error_details)),
            Self::Pending => None,
        }
    }
}

/// The WebRTC stack and media devices behind the channel.
///
/// The processor calls these methods from the session loop, so they must return promptly; long operations such as
/// `createOffer` return [`RpcOutcome::Pending`] and respond later.
pub trait WebRtcHandler: Send {
    /// The server opened the redirector with `setVersionInfo`; returns the session information to report.
    ///
    /// `request.other` carries the server's `session` and `features` objects.
    fn session_info(&mut self, request: &RpcRequest) -> SessionInfo;

    /// Runs a method call on a remote object of a known type.
    fn call(&mut self, request: &RpcRequest) -> RpcOutcome;

    /// Returns the events raised since the last call, which the processor sends after the response.
    fn take_events(&mut self) -> Vec<RpcEvent> {
        Vec::new()
    }

    /// The channel closed; every remote object is gone.
    fn channel_closed(&mut self) {}
}

/// Client processor for `com.microsoft.rdc.dvc.webrtc.1`.
pub struct WebRtcClient {
    handler: Box<dyn WebRtcHandler>,
    channel_id: Option<u32>,
}

impl core::fmt::Debug for WebRtcClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebRtcClient")
            .field("channel_id", &self.channel_id)
            .finish_non_exhaustive()
    }
}

impl WebRtcClient {
    pub fn new(handler: Box<dyn WebRtcHandler>) -> Self {
        Self {
            handler,
            channel_id: None,
        }
    }

    /// Encodes the response to a request the handler left pending.
    pub fn send_response(&self, response: RpcResponse) -> PduResult<Vec<SvcMessage>> {
        // UNTESTED: a response for call ID 0 is refused.
        if response.call_id == 0 {
            return Err(pdu_other_err!(
                "WebRtcClient::send_response",
                "a request with call ID 0 takes no response"
            ));
        }
        self.send(response.into_dvc_message())
    }

    /// Encodes an event the WebRTC stack raised outside of a call, such as a gathered ICE candidate.
    pub fn send_event(&self, event: RpcEvent) -> PduResult<Vec<SvcMessage>> {
        self.send(event.into_dvc_message())
    }

    fn send(&self, message: DvcMessage) -> PduResult<Vec<SvcMessage>> {
        let Some(channel_id) = self.channel_id else {
            return Err(pdu_other_err!("WebRtcClient::send", "WebRTC channel is not open"));
        };
        encode_dvc_messages(channel_id, vec![message], ChannelFlags::empty()).map_err(|error| encode_err!(error))
    }

    fn dispatch(&mut self, request: &RpcRequest) -> Option<RpcResponse> {
        if !object_type::ALL.contains(&request.target.object_type.as_str()) {
            warn!(object_type = %request.target.object_type, "Rejecting a call on an unknown WebRTC object type");
            return Some(RpcResponse::failure(request, E_NOT_SUPPORTED, None));
        }
        self.handler.call(request).into_response(request)
    }
}

impl_as_any!(WebRtcClient);

impl DvcProcessor for WebRtcClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    /// Opens the channel; the client speaks first only when the server calls.
    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.channel_id = Some(channel_id);
        debug!(channel_id, "WebRTC redirection channel started");
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let request: RpcRequest = match decode(payload) {
            Ok(request) => request,
            Err(error) => {
                warn!(%error, "Ignoring malformed WebRTC request");
                return Ok(Vec::new());
            }
        };
        debug!(
            call_id = request.call_id,
            object_type = %request.target.object_type,
            object_id = request.target.object_id,
            name = %request.name,
            "WebRTC request"
        );

        let mut replies: Vec<DvcMessage> = Vec::new();
        if request.target.object_type == object_type::RD_WEBRTC_REDIRECTOR && request.name == method::SET_VERSION_INFO {
            // Windows App answers the handshake with the sessioninfo event and no response.
            replies.push(self.handler.session_info(&request).into_event().into_dvc_message());
        } else if let Some(response) = self.dispatch(&request) {
            replies.push(response.into_dvc_message());
        }
        for event in self.handler.take_events() {
            replies.push(event.into_dvc_message());
        }
        Ok(replies)
    }

    fn close(&mut self, _channel_id: u32) {
        // UNTESTED: closing forgets the channel and notifies the handler.
        self.channel_id = None;
        self.handler.channel_closed();
        debug!("WebRTC redirection channel closed");
    }
}

impl DvcClientProcessor for WebRtcClient {}

/// Removes `member` from `object` and reads it as an unsigned integer the way Windows App's
/// `GetNumberValueAsInteger` does, or 0 when it is missing or of a JSON type that Windows App does not convert.
///
/// A number truncates toward zero, and a negative one wraps to its two's complement, as the MSVC `double` to
/// `unsigned __int64` conversion does: `7.9` reads as 7, `-0.5` as 0, and `-1` as `u64::MAX`.
/// A number below -2^63 or from 2^64 up reads as `0x8000_0000_0000_0000`.
/// A boolean reads as 1 or 0.
/// A string reads as the decimal digits it starts with, as `swscanf` with `%I64u` reads them, so `"12abc"` reads as
/// 12; a string that does not start with a digit reads as 0.
///
/// Windows App holds every number as a double, while an integer written without a fraction or exponent is read here
/// exactly, so the two can differ beyond 2^53.
/// How Windows App rounds such an integer to a double was not recovered.
/// How `swscanf` reads leading white space, a sign or digits beyond 64 bits was not recovered either, and those
/// strings read as 0; see [Not recovered].
///
/// [Not recovered]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-teamsredir/PROTOCOL.md#not-recovered
fn take_u64(object: &mut Map<String, Value>, context: &'static str, member: &'static str) -> u64 {
    const OUT_OF_RANGE: u64 = 0x8000_0000_0000_0000;
    // These are 2^63 and 2^64, whose bits are a zero mantissa under the biased exponents 1023 + 63 and 1023 + 64.
    // Clippy's `lossy_float_literal` refuses their decimal literals, although both are exact.
    const TWO_POW_63: f64 = f64::from_bits(1086 << 52);
    const TWO_POW_64: f64 = f64::from_bits(1087 << 52);

    let Some(value) = object.remove(member) else {
        return 0;
    };
    match &value {
        Value::Number(number) => {
            if let Some(integer) = number.as_u64() {
                return integer;
            }
            if let Some(integer) = number.as_i64() {
                return integer.cast_unsigned();
            }
            if let Some(number) = number.as_f64() {
                // A JSON text cannot write a NaN or an infinity, which Windows App reads as the default.
                if (0.0..TWO_POW_64).contains(&number) {
                    #[expect(
                        clippy::as_conversions,
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "the number is in [0, 2^64), where the cast truncates toward zero"
                    )]
                    return number as u64;
                }
                if (-TWO_POW_63..0.0).contains(&number) {
                    #[expect(
                        clippy::as_conversions,
                        clippy::cast_possible_truncation,
                        reason = "the number is in [-2^63, 0), where the cast truncates toward zero"
                    )]
                    return (number as i64).cast_unsigned();
                }
                if number.is_finite() {
                    return OUT_OF_RANGE;
                }
            }
        }
        Value::Bool(boolean) => return u64::from(*boolean),
        Value::String(text) => {
            if let Some(integer) = text
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|digits| digits.parse::<u64>().ok())
            {
                return integer;
            }
        }
        Value::Null | Value::Array(_) | Value::Object(_) => {}
    }
    trace!(context, member, %value, "Reading a member Windows App does not convert as its default");
    0
}

/// Removes `member` from `object` and reads it as a string, or an empty string when it is missing or of another JSON
/// type.
fn take_string(object: &mut Map<String, Value>, context: &'static str, member: &'static str) -> String {
    match object.remove(member) {
        None => String::new(),
        Some(Value::String(text)) => text,
        Some(value) => {
            trace!(context, member, %value, "Reading a member of the wrong JSON type as its default");
            String::new()
        }
    }
}

fn take_hresult(src: &ReadCursor<'_>, object: &mut Map<String, Value>, context: &'static str) -> DecodeResult<i32> {
    match object.remove("hr") {
        None => Ok(S_OK),
        Some(value) => value
            .as_i64()
            .and_then(|hr| i32::try_from(hr).ok())
            .ok_or_else(|| invalid_field_err!(context, "hr", "HRESULT is not a 32-bit signed integer", in: src)),
    }
}
