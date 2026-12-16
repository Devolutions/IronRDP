//! Local and remote media tracks, and the codecs the stack negotiates.
//!
//! The stack negotiates Opus audio and H.264 video, the codecs the media devices produce and the platform decodes.
//! A local track starts its capture device when a sender first uses it and writes each captured frame to every sender
//! that uses it; a remote track hands its frames to the video elements and audio playout of the streams it belongs to.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Instant;

use ironrdp_teamsredir::serde_json::{Map, Value, json};
use rtc::media::Sample;
use rtc::media::io::sample_builder::SampleBuilder;
use rtc::media_stream::MediaStreamTrack;
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use tokio::sync::mpsc;
use tracing::{debug, trace, warn};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{MediaEngine, PeerConnection};
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit, RtpSender, RtpTransceiver};

use super::media::{AudioPlayout, CaptureGuard, DeviceKind, EncodedFrame, FrameSink, VideoConstraints, VideoDecoder};
use super::{CallError, CallResult, Shared, json as args};

const MIME_TYPE_OPUS: &str = "audio/opus";
const MIME_TYPE_H264: &str = "video/H264";

/// Codecs the stack negotiates, in order of preference.
fn codecs() -> Vec<(RtpCodecKind, RTCRtpCodecParameters)> {
    let video_feedback = || {
        [("goog-remb", ""), ("ccm", "fir"), ("nack", ""), ("nack", "pli")]
            .into_iter()
            .map(|(typ, parameter)| RTCPFeedback {
                typ: typ.to_owned(),
                parameter: parameter.to_owned(),
            })
            .collect::<Vec<_>>()
    };
    let h264 = |payload_type: u8, profile_level_id: &str| RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: format!(
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile_level_id}"
            ),
            rtcp_feedback: video_feedback(),
        },
        payload_type,
    };
    vec![
        (
            RtpCodecKind::Audio,
            RTCRtpCodecParameters {
                rtp_codec: opus_codec(),
                payload_type: 111,
            },
        ),
        // Constrained Baseline, which the Media Foundation encoder produces and every endpoint decodes.
        (RtpCodecKind::Video, h264(102, "42e01f")),
        (RtpCodecKind::Video, h264(106, "640c1f")),
    ]
}

fn opus_codec() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_OPUS.to_owned(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
        rtcp_feedback: Vec::new(),
    }
}

/// The codec a local track of `kind` sends.
fn send_codec(kind: RtpCodecKind) -> RTCRtpCodec {
    match kind {
        RtpCodecKind::Video => codecs()
            .into_iter()
            .find(|(codec_kind, _)| *codec_kind == RtpCodecKind::Video)
            .map(|(_, codec)| codec.rtp_codec)
            .unwrap_or_default(),
        _ => opus_codec(),
    }
}

pub(super) fn register_codecs(media_engine: &mut MediaEngine) -> Result<(), CallError> {
    for (kind, codec) in codecs() {
        media_engine.register_codec(codec, kind)?;
    }
    Ok(())
}

/// The result of `createPeerConnection`: what the stack sends and receives, as W3C `RTCRtpCapabilities`.
///
/// UNTESTED: the shape of the capabilities was not recovered; this follows `RTCRtpSender.getCapabilities`.
pub(super) fn capabilities() -> Map<String, Value> {
    let of_kind = |kind: RtpCodecKind| {
        let codecs: Vec<Value> = codecs()
            .into_iter()
            .filter(|(codec_kind, _)| *codec_kind == kind)
            .map(|(_, codec)| {
                json!({
                    "mimeType": codec.rtp_codec.mime_type,
                    "clockRate": codec.rtp_codec.clock_rate,
                    "channels": codec.rtp_codec.channels,
                    "sdpFmtpLine": codec.rtp_codec.sdp_fmtp_line,
                })
            })
            .collect();
        json!({ "codecs": codecs, "headerExtensions": [] })
    };
    let both = json!({ "audio": of_kind(RtpCodecKind::Audio), "video": of_kind(RtpCodecKind::Video) });
    let mut result = Map::new();
    result.insert("sendCapabilities".to_owned(), both.clone());
    result.insert("recvCapabilities".to_owned(), both);
    result
}

/// Reads the codecs of `setCodecPreferences`, keeping those the stack supports.
pub(super) fn codec_preferences(codecs_value: &Value) -> Vec<RTCRtpCodecParameters> {
    let supported = codecs();
    codecs_value
        .as_array()
        .map(|preferred| {
            preferred
                .iter()
                .filter_map(Value::as_object)
                .filter_map(|preferred| {
                    let mime_type = args::member_str(preferred, "mimeType")?;
                    let clock_rate = args::member_u32(preferred, "clockRate");
                    let fmtp = args::member_str(preferred, "sdpFmtpLine");
                    supported
                        .iter()
                        .find(|(_, codec)| {
                            codec.rtp_codec.mime_type.eq_ignore_ascii_case(mime_type)
                                && clock_rate.is_none_or(|rate| rate == codec.rtp_codec.clock_rate)
                                && fmtp.is_none_or(|fmtp| fmtp == codec.rtp_codec.sdp_fmtp_line)
                        })
                        .map(|(_, codec)| codec.clone())
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn direction(direction: &str) -> Result<RTCRtpTransceiverDirection, CallError> {
    match RTCRtpTransceiverDirection::from(direction) {
        RTCRtpTransceiverDirection::Unspecified => Err(CallError::invalid("unknown transceiver direction")),
        direction => Ok(direction),
    }
}

fn kind(kind: &str) -> Option<RtpCodecKind> {
    match kind {
        "audio" => Some(RtpCodecKind::Audio),
        "video" => Some(RtpCodecKind::Video),
        _ => None,
    }
}

fn kind_name(kind: RtpCodecKind) -> &'static str {
    match kind {
        RtpCodecKind::Video => "video",
        _ => "audio",
    }
}

/// A session object that is a media track.
pub(super) enum TrackEntry {
    Local(Arc<LocalTrack>),
    Remote(Arc<RemoteTrack>),
}

impl TrackEntry {
    pub(super) fn stop(&self) {
        match self {
            Self::Local(track) => track.stop(),
            Self::Remote(track) => track.stopped.store(true, Ordering::Release),
        }
    }
}

/// A track captured from a local device.
pub(super) struct LocalTrack {
    kind: RtpCodecKind,
    id: String,
    label: String,
    device_id: Option<String>,
    constraints: VideoConstraints,
    enabled: AtomicBool,
    stopped: AtomicBool,
    outputs: Mutex<Vec<Arc<Output>>>,
    capture: Mutex<Option<CaptureGuard>>,
}

impl LocalTrack {
    /// A live, enabled track that sends to no sender and has not started its capture device.
    fn new(
        kind: RtpCodecKind,
        id: String,
        label: String,
        device_id: Option<String>,
        constraints: VideoConstraints,
    ) -> Self {
        Self {
            kind,
            id,
            label,
            device_id,
            constraints,
            enabled: AtomicBool::new(true),
            stopped: AtomicBool::new(false),
            outputs: Mutex::new(Vec::new()),
            capture: Mutex::new(None),
        }
    }

    fn outputs(&self) -> MutexGuard<'_, Vec<Arc<Output>>> {
        self.outputs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        *self.capture.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.outputs().clear();
    }

    fn description(&self, object_id: u64) -> Value {
        json!({
            "rpcObjectId": object_id,
            "id": self.id,
            "kind": kind_name(self.kind),
            "label": self.label,
            "enabled": self.enabled.load(Ordering::Acquire),
            "readyState": if self.stopped.load(Ordering::Acquire) { "ended" } else { "live" },
        })
    }
}

/// One sender a local track writes to.
struct Output {
    track: Arc<TrackLocalStaticSample>,
    sender: Arc<dyn RtpSender>,
    ssrc: u32,
    mime_type: String,
    payload_type: Mutex<Option<u8>>,
}

impl Output {
    async fn write(&self, frame: &EncodedFrame) {
        let Some(payload_type) = self.payload_type().await else {
            trace!("Dropping a captured frame before its sender negotiated a codec");
            return;
        };
        let sample = Sample {
            data: bytes::Bytes::from(frame.data.clone()),
            duration: frame.duration,
            ..Sample::new(Instant::now())
        };
        if let Err(error) = self.track.write_sample(self.ssrc, payload_type, &sample, &[]).await {
            trace!(%error, "Unable to send a captured frame");
        }
    }

    /// The payload type negotiated for the sender's codec, once negotiation has happened.
    async fn payload_type(&self) -> Option<u8> {
        if let Some(payload_type) = *self.payload_type.lock().unwrap_or_else(PoisonError::into_inner) {
            return Some(payload_type);
        }
        let parameters = self.sender.get_parameters().await.ok()?;
        let payload_type = parameters
            .rtp_parameters
            .codecs
            .iter()
            .find(|codec| codec.rtp_codec.mime_type.eq_ignore_ascii_case(&self.mime_type))
            .map(|codec| codec.payload_type)?;
        *self.payload_type.lock().unwrap_or_else(PoisonError::into_inner) = Some(payload_type);
        Some(payload_type)
    }
}

/// A track received from the remote peer.
pub(super) struct RemoteTrack {
    stopped: AtomicBool,
}

/// Creates the local tracks a `createMediaStream` call captures, returning their object IDs and descriptions.
pub(super) fn create_capture_tracks(shared: &Shared, call_args: &Map<String, Value>) -> Vec<(u64, Value)> {
    let constraints = call_args
        .get("constraints")
        .and_then(Value::as_object)
        .unwrap_or(call_args);
    let devices = shared.options.media.devices();
    let mut created = Vec::new();
    for (track_kind, device_kind, constraint) in [
        (RtpCodecKind::Audio, DeviceKind::AudioInput, constraints.get("audio")),
        (RtpCodecKind::Video, DeviceKind::VideoInput, constraints.get("video")),
    ] {
        let Some(constraint) = constraint.filter(|constraint| !matches!(constraint, Value::Bool(false) | Value::Null))
        else {
            continue;
        };
        // As `getUserMedia` does, a kind without devices yields no track.
        if !devices.iter().any(|device| device.kind == device_kind) {
            debug!(kind = device_kind.as_str(), "No capture device for a requested track");
            continue;
        }
        let constraint = constraint.as_object().cloned().unwrap_or_default();
        let mut objects = shared.objects();
        let object_id = objects.allocate();
        let track = Arc::new(LocalTrack::new(
            track_kind,
            format!("{}-{object_id}", kind_name(track_kind)),
            String::new(),
            device_id(&constraint),
            video_constraints(&constraint),
        ));
        created.push((object_id, track.description(object_id)));
        objects.tracks.insert(object_id, TrackEntry::Local(track));
    }
    created
}

/// Creates the local track of a `createMediaStreamTrack` call, returning its description.
pub(super) fn create_track(
    shared: &Shared,
    object_id: u64,
    call_args: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let track_kind = kind(args::member_str(call_args, "kind")?)?;
    let track = Arc::new(LocalTrack::new(
        track_kind,
        args::member_str(call_args, "id")
            .map_or_else(|| format!("{}-{object_id}", kind_name(track_kind)), str::to_owned),
        args::member_str(call_args, "label").unwrap_or_default().to_owned(),
        device_id(call_args),
        video_constraints(call_args),
    ));
    let description = track.description(object_id).as_object().cloned();
    shared.objects().tracks.insert(object_id, TrackEntry::Local(track));
    description
}

/// The device a constraint selects: `deviceId` or `sourceId`, as a string or as `{exact}` or `{ideal}`.
fn device_id(constraint: &Map<String, Value>) -> Option<String> {
    let mandatory = constraint.get("mandatory").and_then(Value::as_object);
    ["deviceId", "sourceId"]
        .iter()
        .find_map(|key| {
            constraint
                .get(*key)
                .or_else(|| mandatory.and_then(|mandatory| mandatory.get(*key)))
        })
        .and_then(|value| match value {
            Value::String(device) => Some(device.clone()),
            Value::Object(object) => args::member_str(object, "exact")
                .or_else(|| args::member_str(object, "ideal"))
                .map(str::to_owned),
            _ => None,
        })
        .filter(|device| !device.is_empty() && device != "default")
}

/// The `video.mandatory` limits of a constraint.
fn video_constraints(constraint: &Map<String, Value>) -> VideoConstraints {
    let mandatory = constraint
        .get("mandatory")
        .and_then(Value::as_object)
        .unwrap_or(constraint);
    VideoConstraints {
        max_width: args::member_u32(mandatory, "maxWidth"),
        max_height: args::member_u32(mandatory, "maxHeight"),
        max_frame_rate: args::member_u32(mandatory, "maxFrameRate"),
    }
}

pub(super) fn set_enabled(shared: &Shared, object_id: u64, enabled: bool) {
    if let Some(TrackEntry::Local(track)) = shared.objects().tracks.get(&object_id) {
        track.enabled.store(enabled, Ordering::Release);
    }
}

pub(super) fn stop_track(shared: &Shared, object_id: u64) {
    if let Some(track) = shared.objects().tracks.get(&object_id) {
        track.stop();
    }
}

fn local_track(shared: &Shared, object_id: u64) -> Result<Arc<LocalTrack>, CallError> {
    match shared.objects().tracks.get(&object_id) {
        Some(TrackEntry::Local(track)) => Ok(Arc::clone(track)),
        Some(TrackEntry::Remote(_)) => Err(CallError::invalid("a remote track cannot be sent")),
        None => Err(CallError::invalid("unknown track")),
    }
}

/// A new RTP track carrying `track`'s media, with its own SSRC and the codec it sends.
fn sample_track(
    track: &LocalTrack,
    stream_names: &[String],
) -> Result<(Arc<TrackLocalStaticSample>, u32, RTCRtpCodec), CallError> {
    let ssrc = new_ssrc();
    let codec = send_codec(track.kind);
    let stream_id = stream_names.first().cloned().unwrap_or_else(|| track.id.clone());
    let media = MediaStreamTrack::new(
        stream_id,
        track.id.clone(),
        track.label.clone(),
        track.kind,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..RTCRtpCodingParameters::default()
            },
            codec: codec.clone(),
            ..RTCRtpEncodingParameters::default()
        }],
    );
    Ok((
        Arc::new(TrackLocalStaticSample::new(Instant::now(), media)?),
        ssrc,
        codec,
    ))
}

/// Starts writing `track`'s frames to `sender` with `codec`, the one [`sample_track`] chose, starting its capture device
/// if needed.
fn add_output(
    shared: &Arc<Shared>,
    track: &Arc<LocalTrack>,
    sample: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    codec: RTCRtpCodec,
    sender: Arc<dyn RtpSender>,
) {
    track.outputs().push(Arc::new(Output {
        track: sample,
        sender,
        ssrc,
        mime_type: codec.mime_type,
        payload_type: Mutex::new(None),
    }));
    ensure_capture(shared, track);
}

/// Adds `track_id` to `peer` with `addTrack` semantics, returning the sender.
pub(super) async fn attach_local_track(
    shared: &Arc<Shared>,
    peer: &Arc<dyn PeerConnection>,
    track_id: u64,
    stream_names: &[String],
) -> Result<Arc<dyn RtpSender>, CallError> {
    let track = local_track(shared, track_id)?;
    let (sample, ssrc, codec) = sample_track(&track, stream_names)?;
    let sender = peer.add_track(as_track_local(&sample)).await?;
    add_output(shared, &track, sample, ssrc, codec, Arc::clone(&sender));
    Ok(sender)
}

/// Stops writing `track_id`'s frames to `sender`.
pub(super) fn detach_local_track(shared: &Shared, track_id: u64, sender: &Arc<dyn RtpSender>) {
    if let Ok(track) = local_track(shared, track_id) {
        track
            .outputs()
            .retain(|output| !core::ptr::addr_eq(Arc::as_ptr(&output.sender), Arc::as_ptr(sender)));
    }
}

/// Adds a transceiver for a local track, or for a media kind.
pub(super) async fn add_transceiver(
    shared: &Arc<Shared>,
    peer: &Arc<dyn PeerConnection>,
    track_id: Option<u64>,
    kind_name: Option<&str>,
    direction_name: &str,
    stream_names: &[String],
) -> Result<Arc<dyn RtpTransceiver>, CallError> {
    let init = RTCRtpTransceiverInit {
        direction: direction(direction_name)?,
        streams: stream_names.to_vec(),
        send_encodings: Vec::new(),
    };
    if let Some(track_id) = track_id {
        let track = local_track(shared, track_id)?;
        let (sample, ssrc, codec) = sample_track(&track, stream_names)?;
        let transceiver = peer
            .add_transceiver_from_track(as_track_local(&sample), Some(init))
            .await?;
        if let Some(sender) = transceiver.sender().await? {
            add_output(shared, &track, sample, ssrc, codec, sender);
        }
        return Ok(transceiver);
    }
    let kind = kind_name
        .and_then(kind)
        .ok_or_else(|| CallError::invalid("addTransceiver needs a track or a kind"))?;
    Ok(peer.add_transceiver_from_kind(kind, Some(init)).await?)
}

/// Makes `sender` send `new_track`, or nothing.
///
/// UNTESTED: the current track keeps feeding the sender until the new one replaces it, so a failed replacement leaves
/// the sender as it was.
pub(super) async fn replace_track(
    shared: &Arc<Shared>,
    peer: &Arc<dyn PeerConnection>,
    sender: Option<Arc<dyn RtpSender>>,
    current_track: Option<u64>,
    new_track: Option<u64>,
) -> Result<Option<Arc<dyn RtpSender>>, CallError> {
    let Some(new_track) = new_track else {
        // The sender stays negotiated and sends nothing until a track replaces this one.
        if let (Some(sender), Some(current_track)) = (&sender, current_track) {
            detach_local_track(shared, current_track, sender);
        }
        return Ok(sender);
    };
    let track = local_track(shared, new_track)?;
    let (sample, ssrc, codec) = sample_track(&track, &[])?;
    let sender = match sender {
        Some(sender) => {
            sender.replace_track(as_track_local(&sample)).await?;
            if let Some(current_track) = current_track {
                detach_local_track(shared, current_track, &sender);
            }
            sender
        }
        None => peer.add_track(as_track_local(&sample)).await?,
    };
    add_output(shared, &track, sample, ssrc, codec, Arc::clone(&sender));
    Ok(Some(sender))
}

/// Adds receive-only transceivers for the `offerToReceiveAudio` and `offerToReceiveVideo` offer options, which Unified
/// Plan replaces with transceivers.
pub(super) async fn ensure_receivers(
    peer: &Arc<dyn PeerConnection>,
    receive_audio: bool,
    receive_video: bool,
) -> Result<(), CallError> {
    for (wanted, kind) in [
        (receive_audio, RtpCodecKind::Audio),
        (receive_video, RtpCodecKind::Video),
    ] {
        if !wanted {
            continue;
        }
        let mut present = false;
        for receiver in peer.get_receivers().await {
            present |= receiver.track().kind().await == kind;
        }
        if !present {
            let init = RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                streams: Vec::new(),
                send_encodings: Vec::new(),
            };
            peer.add_transceiver_from_kind(kind, Some(init)).await?;
        }
    }
    Ok(())
}

/// Applies `setParameters`: the encodings' `active`, `maxBitrate`, `maxFramerate`, and `scaleResolutionDownBy`.
pub(super) async fn set_parameters(
    sender: &Arc<dyn RtpSender>,
    parameters: &Map<String, Value>,
) -> Result<(), CallError> {
    let mut current = sender.get_parameters().await?;
    if let Some(encodings) = parameters.get("encodings").and_then(Value::as_array) {
        for (encoding, requested) in current
            .encodings
            .iter_mut()
            .zip(encodings.iter().filter_map(Value::as_object))
        {
            if let Some(active) = args::member_bool(requested, "active") {
                encoding.active = active;
            }
            if let Some(max_bitrate) = args::member_u32(requested, "maxBitrate") {
                encoding.max_bitrate = max_bitrate;
            }
            if let Some(max_framerate) = requested.get("maxFramerate").and_then(Value::as_f64) {
                encoding.max_framerate = Some(max_framerate);
            }
            if let Some(scale) = requested.get("scaleResolutionDownBy").and_then(Value::as_f64) {
                encoding.scale_resolution_down_by = Some(scale);
            }
        }
    }
    sender.set_parameters(current, None).await?;
    Ok(())
}

/// The `getParameters` result.
pub(super) async fn get_parameters(sender: &Arc<dyn RtpSender>) -> CallResult {
    let parameters = sender.get_parameters().await?;
    let encodings: Vec<Value> = parameters
        .encodings
        .iter()
        .map(|encoding| {
            json!({
                "active": encoding.active,
                "rid": encoding.rtp_coding_parameters.rid,
                "maxBitrate": encoding.max_bitrate,
                "maxFramerate": encoding.max_framerate,
                "scaleResolutionDownBy": encoding.scale_resolution_down_by,
            })
        })
        .collect();
    let codecs: Vec<Value> = parameters
        .rtp_parameters
        .codecs
        .iter()
        .map(|codec| {
            json!({
                "payloadType": codec.payload_type,
                "mimeType": codec.rtp_codec.mime_type,
                "clockRate": codec.rtp_codec.clock_rate,
                "channels": codec.rtp_codec.channels,
                "sdpFmtpLine": codec.rtp_codec.sdp_fmtp_line,
            })
        })
        .collect();
    let header_extensions: Vec<Value> = parameters
        .rtp_parameters
        .header_extensions
        .iter()
        .map(|extension| json!({ "uri": extension.uri, "id": extension.id, "encrypted": extension.encrypted }))
        .collect();
    Ok(json!({
        "transactionId": parameters.transaction_id,
        "encodings": encodings,
        "codecs": codecs,
        "headerExtensions": header_extensions,
        "rtcp": {
            "cname": parameters.rtp_parameters.rtcp.cname,
            "reducedSize": parameters.rtp_parameters.rtcp.reduced_size,
        },
    })
    .as_object()
    .cloned()
    .unwrap_or_default())
}

/// Starts the capture device of `track` once, and writes its frames to the track's outputs.
fn ensure_capture(shared: &Arc<Shared>, track: &Arc<LocalTrack>) {
    let mut capture = track.capture.lock().unwrap_or_else(PoisonError::into_inner);
    if capture.is_some() || track.stopped.load(Ordering::Acquire) {
        return;
    }
    // A short queue: a frame that waits longer than a few frame times is worth less than a fresh one.
    let (frames, mut queue) = mpsc::channel::<EncodedFrame>(16);
    let sink: FrameSink = Box::new(move |frame| {
        if frames.try_send(frame).is_err() {
            trace!("Dropping a captured frame because sending fell behind");
        }
    });
    let platform = &shared.options.media;
    let device = track.device_id.as_deref();
    let guard = match track.kind {
        RtpCodecKind::Video => platform.open_camera(device, track.constraints, sink),
        _ => platform.open_microphone(device, sink),
    };
    let Some(guard) = guard else {
        warn!(
            kind = kind_name(track.kind),
            "No capture device for a local track; it sends nothing"
        );
        return;
    };
    *capture = Some(guard);
    debug!(kind = kind_name(track.kind), device = ?track.device_id, "Started capturing a local track");

    let track = Arc::downgrade(track);
    shared.spawn(async move {
        while let Some(frame) = queue.recv().await {
            let Some(track) = track.upgrade() else {
                return;
            };
            if !track.enabled.load(Ordering::Acquire) {
                continue;
            }
            let outputs = track.outputs().clone();
            for output in outputs {
                output.write(&frame).await;
            }
        }
    });
}

/// Registers a track the remote peer added and starts delivering its media, returning the `track` event arguments.
pub(super) async fn remote_track_added(
    shared: &Arc<Shared>,
    peer_id: u64,
    remote: Arc<dyn TrackRemote>,
) -> Option<Map<String, Value>> {
    let track_kind = remote.kind().await;
    let track_name = remote.track_id().await;
    let stream_name = remote.stream_id().await;
    let peer = shared.peer(peer_id).ok()?;
    let receiver = peer
        .get_receivers()
        .await
        .into_iter()
        .find(|receiver| core::ptr::addr_eq(Arc::as_ptr(receiver.track()), Arc::as_ptr(&remote)));

    let (receiver_id, track_id, stream_id) = {
        let mut objects = shared.objects();
        let receiver_id = match &receiver {
            Some(receiver) => {
                let known = objects
                    .receivers
                    .iter()
                    .find(|(_, known)| core::ptr::addr_eq(Arc::as_ptr(*known), Arc::as_ptr(receiver)))
                    .map(|(receiver_id, _)| *receiver_id);
                known.unwrap_or_else(|| {
                    let receiver_id = objects.allocate();
                    objects.receivers.insert(receiver_id, Arc::clone(receiver));
                    receiver_id
                })
            }
            None => objects.allocate(),
        };
        let track_id = objects.allocate();
        let stream_id = objects.stream_for(&stream_name);
        if let Some(stream) = objects.streams.get_mut(&stream_id) {
            stream.tracks.push(track_id);
        }
        let track = Arc::new(RemoteTrack {
            stopped: AtomicBool::new(false),
        });
        objects.tracks.insert(track_id, TrackEntry::Remote(Arc::clone(&track)));
        (receiver_id, track_id, stream_id)
    };
    debug!(kind = kind_name(track_kind), track_id, stream = %stream_name, "Remote track added");

    shared.spawn(deliver_remote_media(
        Arc::downgrade(shared),
        track_id,
        track_kind,
        remote,
    ));

    Some(
        json!({
            "receiver": { "rpcObjectId": receiver_id, "id": track_name, "kind": kind_name(track_kind) },
            "track": args::object_name(track_id, &track_name),
            "stream": args::object_name(stream_id, &stream_name),
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    )
}

/// The playing elements showing the stream of a track: the object IDs of the video elements, which draw its pictures,
/// whether one of the elements is not muted, and the audio output device of the first such element.
///
/// UNTESTED: only video elements receive pictures, as only they draw them in a browser.
fn consumers(shared: &Shared, track_id: u64) -> (Vec<u64>, bool, Option<String>) {
    let objects = shared.objects();
    let mut elements = Vec::new();
    let mut audible = false;
    let mut sink_id = None;
    for (element_id, element) in &objects.elements {
        let shows_track = element
            .state
            .stream
            .and_then(|stream| objects.streams.get(&stream))
            .is_some_and(|stream| stream.tracks.contains(&track_id));
        if shows_track && element.state.playing {
            // An audio element has no place on the desktop, so it gets no pictures.
            if element.video {
                elements.push(*element_id);
            }
            if !element.muted {
                audible = true;
                sink_id = sink_id.or_else(|| element.sink_id.clone());
            }
        }
    }
    (elements, audible, sink_id)
}

/// Plays a remote audio track, or decodes and renders a remote video track, while elements show it.
///
/// UNTESTED: remote audio plays only through a playing, unmuted media element showing its stream, as in a browser;
/// the Teams client in the session attaches remote audio to such an element.
/// UNTESTED: the playout reopens on the element's new audio output device when its `sinkId` changes.
/// UNTESTED: video is decoded even while no element plays it, so the decoder keeps its reference pictures and a
/// paused element resumes without waiting for the next key frame.
async fn deliver_remote_media(
    shared: Weak<Shared>,
    track_id: u64,
    track_kind: RtpCodecKind,
    remote: Arc<dyn TrackRemote>,
) {
    // The playout, with the device it was opened for.
    let mut playout: Option<(Option<String>, Box<dyn AudioPlayout>)> = None;
    let mut decoder: Option<Box<dyn VideoDecoder>> = None;
    let mut decoder_unavailable = false;
    let mut builder = SampleBuilder::new(256, H264Packet::default(), 90_000);

    while let Some(track_event) = remote.poll().await {
        let packet = match track_event {
            TrackRemoteEvent::OnRtpPacket(packet) => packet,
            TrackRemoteEvent::OnEnded => break,
            _ => continue,
        };
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let stopped = match shared.objects().tracks.get(&track_id) {
            Some(TrackEntry::Remote(track)) => track.stopped.load(Ordering::Acquire),
            _ => true,
        };
        if stopped {
            break;
        }
        let (elements, audible, sink_id) = consumers(&shared, track_id);

        if track_kind == RtpCodecKind::Audio {
            if !audible {
                continue;
            }
            // `setSinkId` moves the sound to another device, the default one included.
            if playout.as_ref().is_some_and(|(device, _)| *device != sink_id) {
                playout = None;
            }
            if playout.is_none() {
                playout = shared
                    .options
                    .media
                    .open_speaker(sink_id.as_deref())
                    .map(|opened| (sink_id, opened));
            }
            if let Some((_, playout)) = playout.as_mut() {
                playout.play_opus(&packet.payload);
            }
            continue;
        }

        let Some(renderer) = shared.options.renderer.as_ref() else {
            continue;
        };
        builder.push(Instant::now(), packet);
        while let Some(sample) = builder.pop(Instant::now()) {
            // Every sample is decoded, even while no element shows the track, so that the decoder keeps the parameter
            // sets and reference pictures the pictures shown later depend on.
            if decoder.is_none() && !decoder_unavailable {
                decoder = shared.options.media.video_decoder();
                decoder_unavailable = decoder.is_none();
                if decoder_unavailable {
                    warn!("No H.264 decoder; remote video is not shown");
                }
            }
            let Some(frame) = decoder.as_mut().and_then(|decoder| decoder.decode(&sample.data)) else {
                continue;
            };
            for element_id in &elements {
                renderer.frame(*element_id, frame.clone());
            }
        }
    }
    trace!(track_id, "Remote track ended");
}

/// A synchronization source identifier, unique among the tracks of this process.
fn new_ssrc() -> u32 {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    // Spread successive counter values over the whole range with the golden ratio multiplier.
    nanos ^ COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E37_79B9)
}

/// The sample track as the stack's track type.
fn as_track_local(sample: &Arc<TrackLocalStaticSample>) -> Arc<dyn TrackLocal> {
    Arc::<TrackLocalStaticSample>::clone(sample)
}
