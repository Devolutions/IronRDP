//! Client processor for the multimedia redirection channel.
//!
//! The processor answers the server's handshake and media remoting bookkeeping itself, and hands playback,
//! overlay placement, media frames and WebRTC messages to an [`MmrHandler`].
//! The handler answers through an [`Outbox`]; outside of a channel callback, [`MmrClient::send`] encodes the same
//! requests.
//! See [`PROTOCOL.md`] for the client behavior this follows.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-mmr/PROTOCOL.md#client-behavior

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use ironrdp_core::{decode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, warn};

use crate::CHANNEL_NAME;
use crate::frame::{FrameDecoder, FramePrefix, MAX_MESSAGE_SIZE, MAX_PREFIX_LEN};
use crate::msg::{
    Capabilities, Control, ControlPayload, ControlType, ExtendedPipelineStatistics, LayerGroupParameters, MessageType,
    MmrMessage, SinkInitParams, SinkTracingParams,
};
use crate::pb::Message as _;
use crate::remoting::{
    AudioDecoderConfig, BufferingState, DemuxerStreamReadUntil, DemuxerStreamReadUntilCallback, INVALID_HANDLE,
    MediaFrame, RpcMessage, RpcProc, RpcValue, Size, TimeUpdate, VideoDecoderConfig,
};
use crate::webrtc::WebRtcControl;

/// Most media sources the processor keeps.
///
/// No message removes a source or a renderer, so past this a new source replaces the one created longest ago, with
/// its renderers.
pub const MAX_SOURCES: usize = 64;

/// Most renderers each source keeps; past it a new renderer replaces the source's one created longest ago.
pub const MAX_RENDERERS_PER_SOURCE: usize = 8;

/// Default number of frames requested per read: Windows App's batch before it knows the frame duration.
pub const DEFAULT_READ_BATCH: u32 = 5;

/// Number of frames Windows App requests per read: one second of frames, between 5 and 50.
///
/// `last_frame_duration_usec` is the duration of the last frame received on the stream, if any.
pub fn read_batch_size(last_frame_duration_usec: Option<i64>) -> u32 {
    match last_frame_duration_usec {
        Some(duration) if 0 < duration => {
            let frames = 1_000_000 / duration;
            u32::try_from(frames.clamp(5, 50)).unwrap_or(DEFAULT_READ_BATCH)
        }
        _ => DEFAULT_READ_BATCH,
    }
}

/// A renderer: the media source it belongs to and the handle the server gave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RendererId {
    pub source_id: u32,
    /// Remote handle from `RPC_ACQUIRE_RENDERER`; Windows App uses it as its local handle as well.
    pub handle: i32,
}

/// Kind of demuxer stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    Audio,
    Video,
}

/// Something the client sends on the handler's behalf.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientRequest {
    /// Asks the server for `count` more frames of a stream (`RPC_DS_READUNTIL`).
    ///
    /// The processor turns this into the cumulative count the protocol carries.
    ReadUntil {
        renderer: RendererId,
        stream: StreamKind,
        count: u32,
    },
    /// Current playback position (`RPC_RC_ONTIMEUPDATE`).
    TimeUpdate { renderer: RendererId, time_usec: i64 },
    /// `RPC_RC_ONBUFFERINGSTATECHANGE`.
    BufferingState {
        renderer: RendererId,
        state: BufferingState,
    },
    /// Playback reached the end (`RPC_RC_ONENDED`).
    Ended { renderer: RendererId },
    /// Playback failed: `ON_SINK_ERROR` with the status, then `RPC_RC_ONERROR`.
    Error { renderer: RendererId, status: i32 },
    /// Video size (`RPC_RC_ONVIDEONATURALSIZECHANGE`).
    NaturalSize { renderer: RendererId, size: Size },
    /// A seek completed (`RPC_RC_ONSEEKED`).
    Seeked { renderer: RendererId },
    /// Playback statistics (`ON_SINK_EXTENDED_STATS`).
    Statistics {
        renderer: RendererId,
        statistics: ExtendedPipelineStatistics,
    },
    /// WebRTC message for an object.
    WebRtc { object_id: u32, control: WebRtcControl },
}

impl ClientRequest {
    /// The renderer the request is about, if any.
    pub fn renderer(&self) -> Option<RendererId> {
        match self {
            Self::ReadUntil { renderer, .. }
            | Self::TimeUpdate { renderer, .. }
            | Self::BufferingState { renderer, .. }
            | Self::Ended { renderer }
            | Self::Error { renderer, .. }
            | Self::NaturalSize { renderer, .. }
            | Self::Seeked { renderer }
            | Self::Statistics { renderer, .. } => Some(*renderer),
            Self::WebRtc { .. } => None,
        }
    }
}

/// Requests a handler queues while it handles a channel callback.
#[derive(Debug, Default)]
pub struct Outbox {
    requests: Vec<ClientRequest>,
}

impl Outbox {
    pub fn push(&mut self, request: ClientRequest) {
        self.requests.push(request);
    }

    /// Returns the requests queued so far, in order.
    pub fn requests(&self) -> &[ClientRequest] {
        &self.requests
    }
}

/// Local media player, overlay and WebRTC stack.
///
/// The processor calls it from the session loop, so it must return promptly.
pub trait MmrHandler: Send {
    /// The server started the session (`SINK_INIT`); returns the capabilities sent back in `SINK_INIT_CB`.
    fn sink_init(&mut self, host_version: Option<i64>, params: Option<&SinkInitParams>) -> Capabilities;

    /// The server created a media source (`SOURCE_INIT`).
    fn source_created(&mut self, _source_id: u32) {}

    /// The server bound a renderer to a layer group (`SET_RENDERER_MAPPING`).
    fn renderer_mapping(&mut self, _source_id: Option<u32>, _renderer_id: u32, _mapping_id: Option<i64>) {}

    /// The server placed a layer group: the overlay that shows a renderer's video (`CONFIGURE_LAYER_GROUP`).
    fn configure_layer_group(
        &mut self,
        _source_id: Option<u32>,
        _mapping_id: Option<i64>,
        _params: &LayerGroupParameters,
    ) {
    }

    /// The server removed a layer group (`DESTROY_LAYER_GROUP`).
    fn destroy_layer_group(&mut self, _mapping_id: Option<i64>) {}

    /// The server created a renderer for a source (`RPC_ACQUIRE_RENDERER`).
    fn renderer_created(&mut self, _renderer: RendererId) {}

    /// The processor forgot a renderer to stay within [`MAX_SOURCES`] and [`MAX_RENDERERS_PER_SOURCE`].
    ///
    /// Messages for it are ignored from now on, so whatever plays it can go.
    fn renderer_released(&mut self, _renderer: RendererId) {}

    /// The server initializes the renderer (`RPC_R_INITIALIZE`), whose streams report before
    /// [`Self::initialize_renderer`].
    ///
    /// Nothing the renderer played so far is reported any more.
    fn initialization_started(&mut self, _renderer: RendererId) {}

    /// Every stream of the renderer reported its configuration; returns whether the local renderer is ready.
    ///
    /// The processor sends the result in `RPC_R_INITIALIZE_CALLBACK`.
    fn initialize_renderer(
        &mut self,
        renderer: RendererId,
        audio: Option<&AudioDecoderConfig>,
        video: Option<&VideoDecoderConfig>,
        out: &mut Outbox,
    ) -> bool;

    /// `RPC_R_FLUSHUNTIL`: drop the buffered frames when either count is given, or only pause otherwise.
    ///
    /// The processor answers once this returns, only when either count is given.
    fn flush(&mut self, _renderer: RendererId, _audio_count: Option<u32>, _video_count: Option<u32>) {}

    /// Start playing, from `time_usec` when given (`RPC_R_STARTPLAYINGFROM`).
    fn start_playing_from(&mut self, _renderer: RendererId, _time_usec: Option<i64>, _out: &mut Outbox) {}

    /// `RPC_R_SETPLAYBACKRATE`; a rate of 0 pauses.
    fn set_playback_rate(&mut self, _renderer: RendererId, _rate: f64, _out: &mut Outbox) {}

    /// `RPC_R_SETVOLUME`.
    fn set_volume(&mut self, _renderer: RendererId, _volume: f64) {}

    /// `RPC_R_SETLOOP`.
    fn set_loop(&mut self, _renderer: RendererId, _enabled: bool) {}

    /// A media frame arrived for a stream.
    fn media_frame(&mut self, renderer: RendererId, stream: StreamKind, frame: MediaFrame, out: &mut Outbox);

    /// The server answered a read (`RPC_DS_READUNTIL_CALLBACK`).
    fn read_until_callback(
        &mut self,
        _renderer: RendererId,
        _stream: StreamKind,
        _callback: &DemuxerStreamReadUntilCallback,
        _out: &mut Outbox,
    ) {
    }

    /// A WebRTC message arrived for an object.
    fn webrtc(&mut self, _object_id: Option<u32>, _control: WebRtcControl, _out: &mut Outbox) {}

    /// The channel closed; every source and renderer is gone.
    fn channel_closed(&mut self) {}
}

#[derive(Debug)]
struct Demuxer {
    kind: StreamKind,
    /// Remote handle from `RendererInitialize`; IronRDP also uses it as the local handle.
    handle: i32,
    /// Value of the `stream` field on this stream's media frames.
    stream_id: u32,
    initialized: bool,
    audio_config: Option<AudioDecoderConfig>,
    video_config: Option<VideoDecoderConfig>,
    /// Frames requested so far, counting from the total the server last reported sending.
    requested: u32,
}

#[derive(Debug)]
struct Renderer {
    demuxers: Vec<Demuxer>,
    /// Waiting for the streams' `RPC_DS_INITIALIZE_CALLBACK`.
    initializing: bool,
    /// The latest initialization succeeded, so playback requests go to the handler.
    initialized: bool,
    /// When the renderer was created, in [`MmrClient::creations`].
    created: u64,
}

#[derive(Debug)]
struct Source {
    renderers: BTreeMap<i32, Renderer>,
    /// When the source was created, in [`MmrClient::creations`].
    created: u64,
}

/// Client processor for `com.microsoft.rdc.dvc.mmr.1`.
pub struct MmrClient {
    handler: Box<dyn MmrHandler>,
    channel_id: Option<u32>,
    decoder: FrameDecoder,
    /// Set when the byte stream lost its framing; the rest of the channel's data is dropped.
    broken: bool,
    stream_is_demuxer_handle: bool,
    sources: BTreeMap<u32, Source>,
    /// Sources and renderers created so far, which orders them by age.
    creations: u64,
}

impl core::fmt::Debug for MmrClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MmrClient")
            .field("channel_id", &self.channel_id)
            .field("broken", &self.broken)
            .field("stream_is_demuxer_handle", &self.stream_is_demuxer_handle)
            .field("sources", &self.sources)
            .finish_non_exhaustive()
    }
}

impl MmrClient {
    pub fn new(handler: Box<dyn MmrHandler>) -> Self {
        Self {
            handler,
            channel_id: None,
            decoder: FrameDecoder::new(),
            broken: false,
            stream_is_demuxer_handle: false,
            sources: BTreeMap::new(),
            creations: 0,
        }
    }

    /// Returns the dynamic channel the processor runs on, or `None` while the channel is closed.
    pub fn channel_id(&self) -> Option<u32> {
        self.channel_id
    }

    /// Encodes requests made outside of a channel callback, for the channel [`Self::channel_id`] returns.
    ///
    /// Returns no messages while the channel is closed.
    pub fn send(&mut self, requests: Vec<ClientRequest>) -> PduResult<Vec<SvcMessage>> {
        let Some(channel_id) = self.channel_id else {
            return Ok(Vec::new());
        };
        let mut messages = Vec::new();
        for request in requests {
            self.encode_request(request, &mut messages);
        }
        encode_dvc_messages(channel_id, frame_all(messages), ChannelFlags::empty()).map_err(|error| encode_err!(error))
    }

    fn encode_request(&mut self, request: ClientRequest, out: &mut Vec<MmrMessage>) {
        match request {
            ClientRequest::ReadUntil {
                renderer,
                stream,
                count,
            } => {
                let Some(demuxer) = self.demuxer_mut(renderer, stream) else {
                    warn!(?renderer, ?stream, "Ignoring a read for an unknown stream");
                    return;
                };
                demuxer.requested = demuxer.requested.saturating_add(count);
                let rpc = RpcMessage::new(
                    demuxer.handle,
                    RpcProc::DS_READUNTIL,
                    Some(RpcValue::DemuxerStreamReadUntil(DemuxerStreamReadUntil {
                        callback_handle: Some(demuxer.handle),
                        count: Some(demuxer.requested),
                    })),
                );
                out.push(MmrMessage::cast_rpc(renderer.source_id, rpc));
            }
            ClientRequest::TimeUpdate { renderer, time_usec } => {
                let value = RpcValue::TimeUpdate(TimeUpdate {
                    time_usec: Some(time_usec),
                    max_time_usec: Some(time_usec),
                });
                out.push(renderer_rpc(renderer, RpcProc::RC_ONTIMEUPDATE, Some(value)));
            }
            ClientRequest::BufferingState { renderer, state } => {
                let value = RpcValue::BufferingStateChange(Some(state));
                out.push(renderer_rpc(renderer, RpcProc::RC_ONBUFFERINGSTATECHANGE, Some(value)));
            }
            ClientRequest::Ended { renderer } => out.push(renderer_rpc(renderer, RpcProc::RC_ONENDED, None)),
            ClientRequest::Error { renderer, status } => {
                let mut control = Control::new(ControlType::ON_SINK_ERROR);
                control.status = Some(status);
                out.push(MmrMessage {
                    id: Some(renderer.source_id),
                    ..MmrMessage::control(control)
                });
                out.push(renderer_rpc(renderer, RpcProc::RC_ONERROR, None));
            }
            ClientRequest::NaturalSize { renderer, size } => {
                let value = RpcValue::NaturalSize(size);
                out.push(renderer_rpc(
                    renderer,
                    RpcProc::RC_ONVIDEONATURALSIZECHANGE,
                    Some(value),
                ));
            }
            ClientRequest::Seeked { renderer } => out.push(renderer_rpc(renderer, RpcProc::RC_ONSEEKED, None)),
            ClientRequest::Statistics { renderer, statistics } => {
                let mut control = Control::new(ControlType::ON_SINK_EXTENDED_STATS);
                control.payload = Some(ControlPayload::ExtendedStatistics(statistics));
                out.push(MmrMessage {
                    id: Some(renderer.source_id),
                    ..MmrMessage::control(control)
                });
            }
            ClientRequest::WebRtc { object_id, control } => out.push(MmrMessage::webrtc(object_id, control)),
        }
    }

    fn demuxer_mut(&mut self, renderer: RendererId, stream: StreamKind) -> Option<&mut Demuxer> {
        renderer_mut(&mut self.sources, renderer)?
            .demuxers
            .iter_mut()
            .find(|d| d.kind == stream)
    }

    /// Returns a source, creating it, and releasing the source created longest ago when there are too many.
    fn source_entry(&mut self, source_id: u32) -> &mut Source {
        if !self.sources.contains_key(&source_id) {
            if MAX_SOURCES <= self.sources.len() {
                let oldest = self
                    .sources
                    .iter()
                    .min_by_key(|(_, source)| source.created)
                    .map(|(id, _)| *id);
                if let Some((oldest_id, oldest)) = oldest.and_then(|id| self.sources.remove_entry(&id)) {
                    debug!(source_id = oldest_id, "Releasing the oldest MMR source");
                    for handle in oldest.renderers.into_keys() {
                        self.handler.renderer_released(RendererId {
                            source_id: oldest_id,
                            handle,
                        });
                    }
                }
            }
            self.creations += 1;
        }
        let created = self.creations;
        self.sources.entry(source_id).or_insert_with(|| Source {
            renderers: BTreeMap::new(),
            created,
        })
    }

    fn handle_message(&mut self, message: MmrMessage, out: &mut Vec<MmrMessage>, outbox: &mut Outbox) {
        match message.message_type {
            Some(MessageType::MSRDC_RPC) => match message.control {
                Some(control) => self.handle_control(message.id, control, out),
                None => warn!("Ignoring a control message without a control body"),
            },
            Some(MessageType::CAST_RPC) => match (message.id, message.rpc) {
                (Some(source_id), Some(rpc)) => self.handle_rpc(source_id, rpc, out, outbox),
                _ => warn!("Ignoring a media remoting message without a source id or RPC"),
            },
            Some(MessageType::MSRDC_DATA) => self.handle_data(message.id, message.stream, message.data, outbox),
            Some(MessageType::MSRDC_WEBRTC_RPC) => match message.webrtc {
                Some(control) => self.handler.webrtc(message.id, control, outbox),
                None => warn!("Ignoring a WebRTC message without a WebRTC body"),
            },
            other => debug!(?other, "Ignoring a message of unknown type"),
        }
    }

    fn handle_control(&mut self, source_id: Option<u32>, control: Control, out: &mut Vec<MmrMessage>) {
        let value = match control.payload {
            Some(ControlPayload::Value(v)) => Some(v),
            _ => None,
        };
        match control.control_type {
            Some(ControlType::SINK_INIT) => {
                debug!(host_version = ?value, sink_init = ?control.sink_init, "MMR sink init");
                self.stream_is_demuxer_handle = control
                    .sink_init
                    .and_then(|p| p.stream_is_demuxer_handle)
                    .unwrap_or(false);
                let capabilities = self.handler.sink_init(value, control.sink_init.as_ref());
                let mut reply = Control::new(ControlType::SINK_INIT_CB);
                reply.status = Some(0);
                reply.payload = Some(ControlPayload::Capabilities(capabilities));
                out.push(MmrMessage::control(reply));
            }
            Some(ControlType::SOURCE_INIT) => match source_id {
                Some(source_id) => {
                    debug!(source_id, "MMR source created");
                    self.source_entry(source_id);
                    self.handler.source_created(source_id);
                }
                None => warn!("Ignoring SOURCE_INIT without a source id"),
            },
            Some(ControlType::SET_RENDERER_MAPPING) => {
                // Windows App keeps the low 32 bits of the renderer id.
                let renderer_id = control
                    .target
                    .map(|v| u32::try_from(v & 0xFFFF_FFFF).unwrap_or_default());
                match renderer_id {
                    Some(renderer_id) => self.handler.renderer_mapping(source_id, renderer_id, value),
                    None => warn!("Ignoring SET_RENDERER_MAPPING without a renderer id"),
                }
            }
            Some(ControlType::CONFIGURE_LAYER_GROUP) => match &control.payload {
                Some(ControlPayload::LayerGroup(params)) => {
                    self.handler.configure_layer_group(source_id, control.target, params)
                }
                _ => warn!("Ignoring CONFIGURE_LAYER_GROUP without layer group parameters"),
            },
            Some(ControlType::DESTROY_LAYER_GROUP) => self.handler.destroy_layer_group(control.target),
            Some(ControlType::SINK_START_FULL_TRACING) => debug!("MMR tracing started"),
            Some(ControlType::SINK_STOP_FULL_TRACING) => {
                // IronRDP keeps no trace log, so the answer is one empty, final chunk.
                let mut reply = Control::new(ControlType::SINK_STOP_FULL_TRACING_RESULT);
                reply.payload = Some(ControlPayload::Tracing(SinkTracingParams {
                    log: Some(String::new()),
                    last: Some(true),
                }));
                out.push(MmrMessage::control(reply));
            }
            other => {
                // UNTESTED: SINK_INIT_DOUBLE_HOP and other control types are logged and ignored.
                debug!(?other, "Ignoring MMR control message");
            }
        }
    }

    fn handle_rpc(&mut self, source_id: u32, rpc: RpcMessage, out: &mut Vec<MmrMessage>, outbox: &mut Outbox) {
        let Some(proc) = rpc.proc else {
            warn!(source_id, "Ignoring a media remoting RPC without a procedure");
            return;
        };
        let handle = rpc.handle.unwrap_or(INVALID_HANDLE);
        match proc {
            RpcProc::ACQUIRE_RENDERER => {
                let Some(RpcValue::Integer(remote)) = rpc.value else {
                    warn!(source_id, "Ignoring RPC_ACQUIRE_RENDERER without a renderer handle");
                    return;
                };
                let renderer = RendererId {
                    source_id,
                    handle: remote,
                };
                self.creations += 1;
                let created = self.creations;
                let source = self.source_entry(source_id);
                let oldest =
                    if !source.renderers.contains_key(&remote) && MAX_RENDERERS_PER_SOURCE <= source.renderers.len() {
                        source
                            .renderers
                            .iter()
                            .min_by_key(|(_, renderer)| renderer.created)
                            .map(|(handle, _)| *handle)
                    } else {
                        None
                    };
                if let Some(handle) = oldest {
                    source.renderers.remove(&handle);
                }
                // A handle the source already has gets a new renderer in place of the old one.
                source.renderers.insert(
                    remote,
                    Renderer {
                        demuxers: Vec::new(),
                        initializing: false,
                        initialized: false,
                        created,
                    },
                );
                if let Some(handle) = oldest {
                    debug!(source_id, handle, "Releasing the source's oldest MMR renderer");
                    self.handler.renderer_released(RendererId { source_id, handle });
                }
                self.handler.renderer_created(renderer);
                let reply = RpcMessage::new(remote, RpcProc::ACQUIRE_RENDERER_DONE, Some(RpcValue::Integer(remote)));
                out.push(MmrMessage::cast_rpc(source_id, reply));
            }
            RpcProc::ACQUIRE_CDM => debug!(source_id, "Ignoring RPC_ACQUIRE_CDM: encrypted media is not supported"),
            RpcProc::DS_INITIALIZE_CALLBACK | RpcProc::DS_READUNTIL_CALLBACK => {
                self.handle_demuxer_rpc(source_id, handle, proc, rpc.value, out, outbox)
            }
            RpcProc(1000..=1006) => {
                self.handle_renderer_rpc(RendererId { source_id, handle }, proc, rpc.value, out, outbox)
            }
            other => debug!(source_id, ?other, "Ignoring media remoting RPC"),
        }
    }

    fn handle_renderer_rpc(
        &mut self,
        renderer: RendererId,
        proc: RpcProc,
        value: Option<RpcValue>,
        out: &mut Vec<MmrMessage>,
        outbox: &mut Outbox,
    ) {
        let stream_is_demuxer_handle = self.stream_is_demuxer_handle;
        let Some(state) = renderer_mut(&mut self.sources, renderer) else {
            debug!(?renderer, ?proc, "Ignoring an RPC for an unknown renderer");
            return;
        };
        match proc {
            RpcProc::R_INITIALIZE => {
                let Some(RpcValue::RendererInitialize(init)) = value else {
                    warn!(?renderer, "Ignoring RPC_R_INITIALIZE without arguments");
                    return;
                };
                self.handler.initialization_started(renderer);
                state.demuxers.clear();
                let streams = [
                    (StreamKind::Audio, init.audio_demuxer_handle),
                    (StreamKind::Video, init.video_demuxer_handle),
                ];
                for (kind, handle) in streams {
                    let Some(handle) = handle.filter(|h| *h != INVALID_HANDLE) else {
                        continue;
                    };
                    let stream_id = if stream_is_demuxer_handle {
                        u32::from_ne_bytes(handle.to_ne_bytes())
                    } else {
                        u32::try_from(state.demuxers.len()).unwrap_or(u32::MAX)
                    };
                    state.demuxers.push(Demuxer {
                        kind,
                        handle,
                        stream_id,
                        initialized: false,
                        audio_config: None,
                        video_config: None,
                        requested: 0,
                    });
                    // IronRDP uses the remote demuxer handle as its local handle.
                    let rpc = RpcMessage::new(handle, RpcProc::DS_INITIALIZE, Some(RpcValue::Integer(handle)));
                    out.push(MmrMessage::cast_rpc(renderer.source_id, rpc));
                }
                state.initializing = true;
                state.initialized = false;
                self.check_init_completion(renderer, out, outbox);
            }
            RpcProc::R_FLUSHUNTIL
            | RpcProc::R_STARTPLAYINGFROM
            | RpcProc::R_SETPLAYBACKRATE
            | RpcProc::R_SETVOLUME
            | RpcProc::R_SETLOOP
                if !state.initialized =>
            {
                // Windows App has no local renderer to pass them to, and answers nothing.
                debug!(
                    ?renderer,
                    ?proc,
                    "Ignoring a playback RPC for a renderer not initialized"
                );
            }
            RpcProc::R_FLUSHUNTIL => {
                let flush = match value {
                    Some(RpcValue::RendererFlushUntil(flush)) => flush,
                    _ => Default::default(),
                };
                self.handler.flush(renderer, flush.audio_count, flush.video_count);
                // Windows App answers only a flush that carries a count.
                if flush.audio_count.is_some() || flush.video_count.is_some() {
                    out.push(renderer_rpc(renderer, RpcProc::R_FLUSHUNTIL_CALLBACK, None));
                }
            }
            RpcProc::R_STARTPLAYINGFROM => {
                let time = match value {
                    Some(RpcValue::Integer64(time)) => time,
                    _ => -1,
                };
                let time = (time != -1).then_some(time);
                self.handler.start_playing_from(renderer, time, outbox);
            }
            RpcProc::R_SETPLAYBACKRATE => match value {
                Some(RpcValue::Double(rate)) => self.handler.set_playback_rate(renderer, rate, outbox),
                _ => warn!(?renderer, "Ignoring RPC_R_SETPLAYBACKRATE without a rate"),
            },
            RpcProc::R_SETVOLUME => match value {
                Some(RpcValue::Double(volume)) => self.handler.set_volume(renderer, volume),
                _ => warn!(?renderer, "Ignoring RPC_R_SETVOLUME without a volume"),
            },
            RpcProc::R_SETLOOP => match value {
                Some(RpcValue::Boolean(enabled)) => self.handler.set_loop(renderer, enabled),
                _ => warn!(?renderer, "Ignoring RPC_R_SETLOOP without a flag"),
            },
            other => debug!(?renderer, ?other, "Ignoring renderer RPC"),
        }
    }

    fn handle_demuxer_rpc(
        &mut self,
        source_id: u32,
        handle: i32,
        proc: RpcProc,
        value: Option<RpcValue>,
        out: &mut Vec<MmrMessage>,
        outbox: &mut Outbox,
    ) {
        let found = self.sources.get_mut(&source_id).and_then(|source| {
            source.renderers.iter_mut().find_map(|(renderer_handle, renderer)| {
                let demuxer = renderer.demuxers.iter_mut().find(|d| d.handle == handle)?;
                Some((*renderer_handle, demuxer))
            })
        });
        let Some((renderer_handle, demuxer)) = found else {
            warn!(
                source_id,
                handle,
                ?proc,
                "Ignoring an RPC for an unknown demuxer stream"
            );
            return;
        };
        let renderer = RendererId {
            source_id,
            handle: renderer_handle,
        };
        let kind = demuxer.kind;
        match (proc, value) {
            (RpcProc::DS_INITIALIZE_CALLBACK, Some(RpcValue::DemuxerStreamInitializeCallback(callback))) => {
                demuxer.initialized = true;
                demuxer.audio_config = callback.audio_decoder_config;
                demuxer.video_config = callback.video_decoder_config;
                self.check_init_completion(renderer, out, outbox);
            }
            (RpcProc::DS_READUNTIL_CALLBACK, Some(RpcValue::DemuxerStreamReadUntilCallback(callback))) => {
                // A read can end early, on a configuration change or an abort, so the next one counts from the
                // frames the server actually sent.
                if let Some(count) = callback.count {
                    demuxer.requested = count;
                }
                self.handler.read_until_callback(renderer, kind, &callback, outbox);
            }
            (proc, _) => warn!(?renderer, ?proc, "Ignoring a demuxer stream RPC without arguments"),
        }
    }

    /// Calls the handler and answers `RPC_R_INITIALIZE` once every stream reported its configuration.
    fn check_init_completion(&mut self, renderer: RendererId, out: &mut Vec<MmrMessage>, outbox: &mut Outbox) {
        let Some(state) = renderer_mut(&mut self.sources, renderer) else {
            return;
        };
        if !(state.initializing && state.demuxers.iter().all(|d| d.initialized)) {
            return;
        }
        state.initializing = false;
        let audio = state
            .demuxers
            .iter()
            .find(|d| d.kind == StreamKind::Audio)
            .and_then(|d| d.audio_config.as_ref());
        let video = state
            .demuxers
            .iter()
            .find(|d| d.kind == StreamKind::Video)
            .and_then(|d| d.video_config.as_ref());
        let success = self.handler.initialize_renderer(renderer, audio, video, outbox);
        state.initialized = success;
        out.push(renderer_rpc(
            renderer,
            RpcProc::R_INITIALIZE_CALLBACK,
            Some(RpcValue::Boolean(success)),
        ));
    }

    fn handle_data(&mut self, source_id: Option<u32>, stream: Option<u32>, data: Option<Vec<u8>>, outbox: &mut Outbox) {
        let (Some(source_id), Some(stream), Some(data)) = (source_id, stream, data) else {
            warn!("Ignoring a media frame without a source, stream or data");
            return;
        };
        let found = self.sources.get(&source_id).and_then(|source| {
            source.renderers.iter().find_map(|(handle, renderer)| {
                let demuxer = renderer.demuxers.iter().find(|d| d.stream_id == stream)?;
                Some((*handle, demuxer.kind))
            })
        });
        let Some((handle, kind)) = found else {
            debug!(source_id, stream, "Ignoring a media frame for an unknown stream");
            return;
        };
        match decode::<MediaFrame>(&data) {
            Ok(frame) => self
                .handler
                .media_frame(RendererId { source_id, handle }, kind, frame, outbox),
            Err(error) => warn!(%error, source_id, stream, "Ignoring a malformed media frame"),
        }
    }
}

fn renderer_mut(sources: &mut BTreeMap<u32, Source>, renderer: RendererId) -> Option<&mut Renderer> {
    sources
        .get_mut(&renderer.source_id)?
        .renderers
        .get_mut(&renderer.handle)
}

fn renderer_rpc(renderer: RendererId, proc: RpcProc, value: Option<RpcValue>) -> MmrMessage {
    MmrMessage::cast_rpc(renderer.source_id, RpcMessage::new(renderer.handle, proc, value))
}

/// Turns messages into channel writes: each message is preceded by its length prefix, written separately.
fn frame_all(messages: Vec<MmrMessage>) -> Vec<DvcMessage> {
    let mut framed: Vec<DvcMessage> = Vec::with_capacity(messages.len() * 2);
    for message in messages {
        let length = u32::try_from(message.encoded_len()).unwrap_or(u32::MAX);
        framed.push(Box::new(FramePrefix { length }));
        framed.push(Box::new(message));
    }
    framed
}

impl_as_any!(MmrClient);

impl DvcProcessor for MmrClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    /// Bounds each channel write before DRDYNVC reassembles it: the largest message the decoder accepts, with its
    /// length prefix.
    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_PREFIX_LEN + MAX_MESSAGE_SIZE)
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.channel_id = Some(channel_id);
        self.decoder.clear();
        self.broken = false;
        self.stream_is_demuxer_handle = false;
        self.sources.clear();
        debug!(channel_id, "Multimedia redirection channel started");
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        if self.broken {
            return Ok(Vec::new());
        }
        self.decoder.push(payload);
        let mut out = Vec::new();
        let mut outbox = Outbox::default();
        loop {
            let bytes = match self.decoder.next_message() {
                Ok(Some(bytes)) => bytes,
                Ok(None) => break,
                Err(error) => {
                    // The stream position is lost, so this processor drops the rest of the channel's data.
                    warn!(%error, "Multimedia redirection stream lost its framing");
                    self.decoder.clear();
                    self.broken = true;
                    break;
                }
            };
            match MmrMessage::decode_bytes(&bytes) {
                Ok(message) => self.handle_message(message, &mut out, &mut outbox),
                Err(error) => warn!(%error, "Ignoring malformed multimedia redirection message"),
            }
            for request in core::mem::take(&mut outbox.requests) {
                self.encode_request(request, &mut out);
            }
        }
        Ok(frame_all(out))
    }

    fn close(&mut self, _channel_id: u32) {
        self.channel_id = None;
        self.decoder.clear();
        self.sources.clear();
        self.handler.channel_closed();
        debug!("Multimedia redirection channel closed");
    }
}

impl DvcClientProcessor for MmrClient {}
