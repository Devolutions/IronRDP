//! [`MmrHandler`] for Azure Virtual Desktop multimedia redirection.
//!
//! The server runs the browser's media remoting renderer: it creates a renderer per `<video>` or `<audio>` element,
//! describes its audio and video streams, and sends their demuxed frames when the client asks for them.
//! This handler plays them with a [`MediaEngine`] and answers with the playback position, the video size, buffering
//! state changes and the end of playback.
//! WebRTC redirection is not supported: the capabilities do not advertise it, and requests are answered with an
//! error.

use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use ironrdp_mmr::client::{
    ClientRequest, MAX_RENDERERS_PER_SOURCE, MAX_SOURCES, MmrHandler, Outbox, RendererId, StreamKind, read_batch_size,
};
use ironrdp_mmr::msg::{Capabilities, LayerGroupParameters, SinkInitParams};
use ironrdp_mmr::remoting::{
    AudioCodec as MmrAudioCodec, AudioDecoderConfig, BufferingState, DemuxerStreamReadUntilCallback, MediaFrame,
    ReadUntilStatus, Size, VideoCodec as MmrVideoCodec, VideoDecoderConfig,
};
use ironrdp_mmr::webrtc::{WebRtcControl, WebRtcMethod};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use tracing::{debug, warn};

use crate::clock::{MediaTime, TICKS_PER_SECOND};
use crate::engine::{
    AudioCodec, AudioFormat, EngineEvent, MediaEngine, Packet, StreamId, TrackFormat, VideoCodec, VideoFormat,
};
use crate::picture::{Placement, Rect};

/// Plugin version Windows App reports; the server may require a minimum version.
pub const CLIENT_VERSION: &str = "1.0.2610.26004";

/// Most layer groups, and most renderer mappings, the handler keeps: one for each renderer the processor keeps.
///
/// The server picks their ids, so past this a new one is ignored until the server removes one.
pub const MAX_PLACEMENTS: usize = MAX_SOURCES * MAX_RENDERERS_PER_SOURCE;

/// How often the playback position is reported while playing.
const TIME_UPDATE_INTERVAL: Duration = Duration::from_millis(250);

/// How much media is requested ahead of the playback position.
const READ_AHEAD: MediaTime = TICKS_PER_SECOND;

/// Status of the error answer to a WebRTC request: `E_NOTIMPL`.
const E_NOTIMPL: i32 = i32::from_ne_bytes(0x8000_4001u32.to_ne_bytes());

/// Status of a playback error: `E_FAIL`.
const E_FAIL: i32 = i32::from_ne_bytes(0x8000_4005u32.to_ne_bytes());

const AUDIO_STREAM: StreamId = 0;
const VIDEO_STREAM: StreamId = 1;

/// Plays multimedia redirection renderers with a [`MediaEngine`].
///
/// Create it with [`MmrHandlers::handler`] or [`mmr_handler`], which also return the [`MmrPlayer`] the session loop
/// polls.
/// Clones share their renderers, mappings and layer groups, so each opening of the channel needs a handler of its own.
#[derive(Debug, Clone)]
pub struct MmrMediaHandler {
    state: Arc<Mutex<State>>,
}

/// The session loop's side of an [`MmrMediaHandler`].
#[derive(Debug, Clone)]
pub struct MmrPlayer {
    state: Arc<Mutex<State>>,
}

/// What [`MmrPlayer::poll`] returns.
#[derive(Debug, Default)]
pub struct MmrPoll {
    /// Desktop regions to repaint, with their tightly packed RGBA rows.
    pub updates: Vec<(ExclusiveRectangle, Vec<u8>)>,
    /// Requests to send with [`ironrdp_mmr::client::MmrClient::send`].
    pub requests: Vec<ClientRequest>,
}

/// The audio and video codecs an engine plays.
type Codecs = (Vec<MmrAudioCodec>, Vec<MmrVideoCodec>);

/// Creates the handler of each opening of the multimedia redirection channel.
///
/// Each handler has its own renderers, mappings and layer groups, as Windows App gives each connection of the channel
/// its own message handler, so closing one channel leaves the others playing.
/// The handlers share the client names, and the codecs found at the first `SINK_INIT`, since checking them can start a
/// decoder for each.
/// Every handler's engine comes from the one factory, so the codecs found for one opening hold for the others.
#[derive(Clone)]
pub struct MmrHandlers {
    app: (String, String),
    engine: Arc<dyn Fn() -> MediaEngine<RendererId> + Send + Sync>,
    codecs: Arc<Mutex<Option<Codecs>>>,
}

impl core::fmt::Debug for MmrHandlers {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MmrHandlers")
            .field("app", &self.app)
            .field("codecs", &self.codecs)
            .finish_non_exhaustive()
    }
}

impl MmrHandlers {
    /// `client` names the client application and its version in the capabilities, and `engine` creates the engine of
    /// each opening.
    ///
    /// Audio codecs are advertised only when the engines have an audio output.
    pub fn new(client: (String, String), engine: impl Fn() -> MediaEngine<RendererId> + Send + Sync + 'static) -> Self {
        Self {
            app: client,
            engine: Arc::new(engine),
            codecs: Arc::default(),
        }
    }

    /// Creates the handler of an opening of the channel on a new engine, and the player that polls it.
    pub fn handler(&self) -> (MmrMediaHandler, MmrPlayer) {
        handler(self.app.clone(), (self.engine)(), Arc::clone(&self.codecs))
    }
}

/// Creates a handler on `engine` and the player that polls it, for a single opening of the channel.
///
/// `client` names the client application and its version in the capabilities.
/// Audio codecs are advertised only when the engine has an audio output.
/// Each handler checks the codecs at its own `SINK_INIT`; for a channel that opens more than once, [`MmrHandlers`]
/// checks them once for every opening.
pub fn mmr_handler(engine: MediaEngine<RendererId>, client: (String, String)) -> (MmrMediaHandler, MmrPlayer) {
    handler(client, engine, Arc::default())
}

fn handler(
    app: (String, String),
    engine: MediaEngine<RendererId>,
    codecs: Arc<Mutex<Option<Codecs>>>,
) -> (MmrMediaHandler, MmrPlayer) {
    let state = Arc::new(Mutex::new(State {
        engine,
        app,
        acquired: BTreeSet::new(),
        renderers: BTreeMap::new(),
        layer_groups: BTreeMap::new(),
        mappings: BTreeMap::new(),
        unscoped_mappings: BTreeMap::new(),
        codecs,
        replaced: BTreeSet::new(),
    }));
    (
        MmrMediaHandler {
            state: Arc::clone(&state),
        },
        MmrPlayer { state },
    )
}

impl MmrPlayer {
    /// Shows the pictures that are due and returns the requests to send.
    pub fn poll(&self, now: Instant, desktop_width: u16, desktop_height: u16) -> MmrPoll {
        let mut state = lock(&self.state);
        let poll = state.engine.poll(now, desktop_width, desktop_height);
        let mut requests = Vec::new();
        for event in poll.events {
            match event {
                EngineEvent::NaturalSize { key, width, height } => requests.push(ClientRequest::NaturalSize {
                    renderer: key,
                    size: Size {
                        width: i32::try_from(width).ok(),
                        height: i32::try_from(height).ok(),
                    },
                }),
                EngineEvent::StreamEnded { key, stream } => {
                    // A stream that gets more frames after its end ends again, and is still counted once.
                    if let Some(renderer) = state.renderers.get_mut(&key)
                        && !renderer.ended_streams.contains(&stream)
                    {
                        renderer.ended_streams.push(stream);
                    }
                }
                EngineEvent::DecoderFailed { key, .. } => {
                    requests.push(ClientRequest::Error {
                        renderer: key,
                        status: E_FAIL,
                    });
                }
                EngineEvent::Ack { .. } => {}
            }
        }
        let State { engine, renderers, .. } = &mut *state;
        for (id, renderer) in renderers.iter_mut() {
            renderer.poll(*id, engine, now, &mut requests);
        }
        MmrPoll {
            updates: poll.updates,
            requests,
        }
    }

    /// Returns when [`Self::poll`] is due next.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        lock(&self.state).engine.next_deadline(now)
    }

    /// Returns the renderers the server acquired or initialized again, or the processor released, since the last call.
    ///
    /// Windows App detaches such a renderer's previous local renderer from its callbacks at once, so the requests that
    /// earlier polls returned for it and that have not been sent yet must be dropped.
    pub fn take_replaced(&self) -> BTreeSet<RendererId> {
        core::mem::take(&mut lock(&self.state).replaced)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
struct State {
    engine: MediaEngine<RendererId>,
    app: (String, String),
    /// The renderers the processor keeps, including those whose initialization failed, which the server can initialize
    /// again.
    acquired: BTreeSet<RendererId>,
    renderers: BTreeMap<RendererId, RendererState>,
    /// Overlay rectangles by mapping ID.
    layer_groups: BTreeMap<i64, Rect>,
    /// Mapping ID of each renderer, from a `SET_RENDERER_MAPPING` that names its source.
    mappings: BTreeMap<RendererId, i64>,
    /// Mapping ID by renderer handle, from a `SET_RENDERER_MAPPING` without a source ID.
    ///
    /// It places the renderers of every source with that handle that have no mapping of their own.
    unscoped_mappings: BTreeMap<i32, i64>,
    /// The audio and video codecs the engine plays, shared by the handlers of every opening of the channel.
    codecs: Arc<Mutex<Option<Codecs>>>,
    /// The renderers acquired or initialized again, or released, since [`MmrPlayer::take_replaced`] last ran.
    replaced: BTreeSet<RendererId>,
}

impl State {
    fn apply_placements(&mut self) {
        for id in self.renderers.keys() {
            let placement = self
                .mappings
                .get(id)
                .or_else(|| self.unscoped_mappings.get(&id.handle))
                .and_then(|mapping| self.layer_groups.get(mapping))
                .map(|window| Placement {
                    window: *window,
                    visible: None,
                });
            self.engine.set_placement(*id, placement);
        }
    }
}

#[derive(Debug)]
struct RendererState {
    streams: Vec<StreamState>,
    /// Windows App plays each initialization on a new Media Foundation media engine, which plays at rate 1 until the
    /// server sets another.
    rate: f64,
    started: bool,
    /// A flush happened since the last start, so the next start completes a seek.
    seeking: bool,
    ended_streams: Vec<StreamId>,
    ended_sent: bool,
    last_time_update: Option<Instant>,
}

#[derive(Debug)]
struct StreamState {
    id: StreamId,
    kind: StreamKind,
    read_pending: bool,
    end_of_stream: bool,
    last_frame_duration_usec: Option<i64>,
}

impl RendererState {
    fn poll(
        &mut self,
        id: RendererId,
        engine: &mut MediaEngine<RendererId>,
        now: Instant,
        out: &mut Vec<ClientRequest>,
    ) {
        let position = engine.position(id, now).unwrap_or(0);
        self.request_reads(id, engine, position, out);
        if engine.is_running(id)
            && self
                .last_time_update
                .is_none_or(|last| TIME_UPDATE_INTERVAL <= now - last)
        {
            self.last_time_update = Some(now);
            out.push(ClientRequest::TimeUpdate {
                renderer: id,
                time_usec: position / 10,
            });
        }
        if !self.ended_sent
            && !self.streams.is_empty()
            && self
                .streams
                .iter()
                .all(|stream| self.ended_streams.contains(&stream.id))
        {
            self.ended_sent = true;
            debug!(?id, "Media playback ended");
            out.push(ClientRequest::Ended { renderer: id });
        }
    }

    /// Asks for more frames on each stream that holds less than a second ahead of `position`.
    fn request_reads(
        &mut self,
        id: RendererId,
        engine: &MediaEngine<RendererId>,
        position: MediaTime,
        out: &mut Vec<ClientRequest>,
    ) {
        for stream in self
            .streams
            .iter_mut()
            .filter(|stream| !stream.read_pending && !stream.end_of_stream)
        {
            let buffered = engine.buffered_until(id, stream.id);
            if buffered.is_some_and(|until| position.saturating_add(READ_AHEAD) <= until) {
                continue;
            }
            stream.read_pending = true;
            out.push(ClientRequest::ReadUntil {
                renderer: id,
                stream: stream.kind,
                count: read_batch_size(stream.last_frame_duration_usec),
            });
        }
    }

    fn stream_mut(&mut self, kind: StreamKind) -> Option<&mut StreamState> {
        self.streams.iter_mut().find(|stream| stream.kind == kind)
    }

    /// Applies the clock state after a start or rate change.
    fn apply_clock(&self, id: RendererId, engine: &mut MediaEngine<RendererId>, now: Instant) {
        if self.started && 0.0 < self.rate {
            engine.set_rate(id, self.rate, now);
            if !engine.is_running(id) {
                engine.start(id, None, now);
            }
        } else {
            engine.pause(id, now);
        }
    }
}

impl Default for RendererState {
    fn default() -> Self {
        Self {
            streams: Vec::new(),
            rate: 1.0,
            started: false,
            seeking: false,
            ended_streams: Vec::new(),
            ended_sent: false,
            last_time_update: None,
        }
    }
}

fn stream_id(kind: StreamKind) -> StreamId {
    match kind {
        StreamKind::Audio => AUDIO_STREAM,
        StreamKind::Video => VIDEO_STREAM,
    }
}

/// Converts a browser audio configuration to a track format, or `None` for a codec the engine does not know.
pub fn audio_format(config: &AudioDecoderConfig) -> Option<TrackFormat> {
    /// Chromium's `kSampleFormatS16`.
    const SAMPLE_FORMAT_S16: i32 = 2;
    let codec = match config.codec? {
        MmrAudioCodec::AAC => AudioCodec::Aac,
        MmrAudioCodec::MP3 => AudioCodec::Mp3,
        MmrAudioCodec::OPUS => AudioCodec::Opus,
        MmrAudioCodec::FLAC => AudioCodec::Flac,
        MmrAudioCodec::VORBIS => AudioCodec::Vorbis,
        MmrAudioCodec::AC3 => AudioCodec::Ac3,
        MmrAudioCodec::EAC3 => AudioCodec::Eac3,
        MmrAudioCodec::ALAC => AudioCodec::Alac,
        MmrAudioCodec::PCM if config.sample_format == Some(SAMPLE_FORMAT_S16) => AudioCodec::PcmS16,
        _ => return None,
    };
    Some(TrackFormat::Audio(AudioFormat {
        codec,
        sample_rate: config
            .samples_per_second
            .and_then(|rate| u32::try_from(rate).ok())
            .unwrap_or(48_000),
        // The number of channels of a Chromium `ChannelLayout`, defaulting to stereo for layouts this does not list.
        channels: match config.channel_layout {
            // CHANNEL_LAYOUT_MONO
            Some(2) => 1,
            // CHANNEL_LAYOUT_2_1, CHANNEL_LAYOUT_SURROUND
            Some(4 | 5) => 3,
            // CHANNEL_LAYOUT_4_0, CHANNEL_LAYOUT_2_2, CHANNEL_LAYOUT_QUAD
            Some(6..=8) => 4,
            // CHANNEL_LAYOUT_5_0, CHANNEL_LAYOUT_5_0_BACK
            Some(9 | 11) => 5,
            // CHANNEL_LAYOUT_5_1, CHANNEL_LAYOUT_5_1_BACK
            Some(10 | 12) => 6,
            // CHANNEL_LAYOUT_7_0
            Some(13) => 7,
            // CHANNEL_LAYOUT_7_1
            Some(14) => 8,
            _ => 2,
        },
        extra_data: config.extra_data.clone().unwrap_or_default(),
    }))
}

/// Converts a browser video configuration to a track format, or `None` for a codec the engine does not know.
pub fn video_format(config: &VideoDecoderConfig) -> Option<TrackFormat> {
    let codec = match config.codec? {
        MmrVideoCodec::H264 => VideoCodec::H264,
        MmrVideoCodec::HEVC => VideoCodec::Hevc,
        MmrVideoCodec::VP8 => VideoCodec::Vp8,
        MmrVideoCodec::VP9 => VideoCodec::Vp9,
        MmrVideoCodec::AV1 => VideoCodec::Av1,
        MmrVideoCodec::MPEG2 => VideoCodec::Mpeg2,
        MmrVideoCodec::MPEG4 => VideoCodec::Mpeg4,
        MmrVideoCodec::VC1 => VideoCodec::Vc1,
        _ => return None,
    };
    let size = config.coded_size.or(config.natural_size).unwrap_or_default();
    let dimension = |value: Option<i32>| value.and_then(|value| u32::try_from(value).ok()).unwrap_or(0);
    Some(TrackFormat::Video(VideoFormat {
        codec,
        width: dimension(size.width),
        height: dimension(size.height),
        extra_data: config.extra_data.clone().unwrap_or_default(),
    }))
}

/// Returns the error answer to a WebRTC request that has an answer, or `None` for a notification.
///
/// The answer carries the request's object type and field 2, the method's callback, and `E_NOTIMPL`.
// UNTESTED: how the session's extension reacts to the error answers was not observed.
pub fn webrtc_unsupported_answer(request: &WebRtcControl) -> Option<WebRtcControl> {
    let callback = match request.method? {
        // GET_USER_MEDIA, ENUMERATE_DEVICES
        WebRtcMethod::MediaDevices(method @ (2 | 4)) => WebRtcMethod::MediaDevices(method + 1),
        // PLAY, SET_SINK_ID
        WebRtcMethod::MediaElement(method @ (1 | 5)) => WebRtcMethod::MediaElement(method + 1),
        // CREATE_OFFER, CREATE_ANSWER, ADD_ICE_CANDIDATE, ADD_TRACK, GET_STATS, GET_CSRCS, GET_SSRCS, SET_PARAMETERS,
        // ADD_TRANSCEIVER
        WebRtcMethod::PeerConnection(method @ (4 | 6 | 13 | 16 | 20 | 22 | 24 | 27 | 31)) => {
            WebRtcMethod::PeerConnection(method + 1)
        }
        // MEDIA_STREAM_TRACK_APPLY_CONSTRAINTS
        WebRtcMethod::MediaStreamTrack(method @ 5) => WebRtcMethod::MediaStreamTrack(method + 1),
        // CONNECT, DISCONNECT, SET_GAIN, SET_ANALYSER_PROPERTIES and the GET_*_DATA requests
        WebRtcMethod::AudioNode(method @ (1 | 3 | 5 | 7 | 9 | 11 | 13 | 15)) => WebRtcMethod::AudioNode(method + 1),
        _ => return None,
    };
    Some(WebRtcControl {
        object_type: request.object_type,
        field_2: request.field_2,
        status: Some(E_NOTIMPL),
        method: Some(callback),
        payload: None,
        field_26: None,
    })
}

impl MmrHandler for MmrMediaHandler {
    fn sink_init(&mut self, host_version: Option<i64>, params: Option<&SinkInitParams>) -> Capabilities {
        debug!(?host_version, ?params, "Multimedia redirection started");
        let state = lock(&self.state);
        let mut codecs = lock(&state.codecs);
        let (audio_codecs, video_codecs) = match &*codecs {
            Some(codecs) => codecs.clone(),
            None => {
                let audio = (1..=17).map(MmrAudioCodec).filter_map(|codec| {
                    let config = AudioDecoderConfig {
                        codec: Some(codec),
                        sample_format: Some(2),
                        samples_per_second: Some(44_100),
                        channel_layout: Some(3),
                        // AAC-LC, 44.1 kHz, stereo.
                        extra_data: (codec == MmrAudioCodec::AAC).then(|| vec![0x12, 0x10]),
                        ..Default::default()
                    };
                    Some((codec, audio_format(&config)?))
                });
                let video = (1..=10).map(MmrVideoCodec).filter_map(|codec| {
                    let config = VideoDecoderConfig {
                        codec: Some(codec),
                        coded_size: Some(Size {
                            width: Some(1280),
                            height: Some(720),
                        }),
                        ..Default::default()
                    };
                    Some((codec, video_format(&config)?))
                });
                let (audio_codecs, audio_formats): (Vec<_>, Vec<_>) = audio.unzip();
                let (video_codecs, video_formats): (Vec<_>, Vec<_>) = video.unzip();
                // One check for all the formats, so that a backend can share its setup between them.
                let formats = [audio_formats, video_formats].concat();
                let mut supported = state.engine.supports_all(&formats).into_iter();
                let audio_codecs = audio_codecs
                    .into_iter()
                    .zip(supported.by_ref())
                    .filter_map(|(codec, supported)| supported.then_some(codec))
                    .collect::<Vec<_>>();
                let video_codecs = video_codecs
                    .into_iter()
                    .zip(supported)
                    .filter_map(|(codec, supported)| supported.then_some(codec))
                    .collect::<Vec<_>>();
                *codecs = Some((audio_codecs.clone(), video_codecs.clone()));
                (audio_codecs, video_codecs)
            }
        };
        drop(codecs);
        debug!(?audio_codecs, ?video_codecs, "Multimedia redirection codecs");
        Capabilities {
            audio_codecs,
            video_codecs,
            client_version: Some(CLIENT_VERSION.to_owned()),
            occlusion_version: Some(0),
            field_10: Some(1),
            webrtc_all_sites: Some(false),
            os_name: Some(std::env::consts::OS.to_owned()),
            app_name: Some(state.app.0.clone()),
            app_version: Some(state.app.1.clone()),
            double_hop: Some(false),
            field_20: Some(true),
            ..Default::default()
        }
    }

    fn renderer_mapping(&mut self, source_id: Option<u32>, renderer_id: u32, mapping_id: Option<i64>) {
        let mut state = lock(&self.state);
        let handle = i32::from_ne_bytes(renderer_id.to_ne_bytes());
        let full = MAX_PLACEMENTS <= state.mappings.len() + state.unscoped_mappings.len();
        // Renderer handles are scoped by source, so two sources can map the same handle to different layer groups.
        match (source_id, mapping_id) {
            (Some(source_id), Some(mapping)) => {
                let renderer = RendererId { source_id, handle };
                if full && !state.mappings.contains_key(&renderer) {
                    warn!(?renderer, mapping, "Ignoring a renderer mapping past the limit");
                    return;
                }
                state.mappings.insert(renderer, mapping);
            }
            (Some(source_id), None) => {
                state.mappings.remove(&RendererId { source_id, handle });
            }
            (None, Some(mapping)) => {
                if full && !state.unscoped_mappings.contains_key(&handle) {
                    warn!(handle, mapping, "Ignoring a renderer mapping past the limit");
                    return;
                }
                state.unscoped_mappings.insert(handle, mapping);
            }
            (None, None) => {
                state.unscoped_mappings.remove(&handle);
            }
        }
        state.apply_placements();
    }

    fn configure_layer_group(
        &mut self,
        _source_id: Option<u32>,
        mapping_id: Option<i64>,
        params: &LayerGroupParameters,
    ) {
        let (Some(mapping), Some(rect)) = (mapping_id, params.rect) else {
            return;
        };
        let (left, top) = (rect.x.unwrap_or(0), rect.y.unwrap_or(0));
        let window = Rect {
            left,
            top,
            right: left.saturating_add(rect.width.unwrap_or(0)),
            bottom: top.saturating_add(rect.height.unwrap_or(0)),
        };
        let mut state = lock(&self.state);
        if MAX_PLACEMENTS <= state.layer_groups.len() && !state.layer_groups.contains_key(&mapping) {
            warn!(mapping, "Ignoring a layer group past the limit");
            return;
        }
        state.layer_groups.insert(mapping, window);
        state.apply_placements();
    }

    fn destroy_layer_group(&mut self, mapping_id: Option<i64>) {
        let Some(mapping) = mapping_id else {
            return;
        };
        let mut state = lock(&self.state);
        state.layer_groups.remove(&mapping);
        state.apply_placements();
    }

    fn renderer_created(&mut self, renderer: RendererId) {
        let mut state = lock(&self.state);
        // A handle the source already has gets a new renderer, so nothing of the one it replaces keeps playing.
        state.engine.close(renderer);
        state.engine.open(renderer);
        if !state.acquired.insert(renderer) {
            // Windows App replaces the renderer's message handler, which detaches the previous one from its callbacks.
            state.replaced.insert(renderer);
        }
        state.renderers.insert(renderer, RendererState::default());
    }

    fn renderer_released(&mut self, renderer: RendererId) {
        let mut state = lock(&self.state);
        state.replaced.insert(renderer);
        state.engine.close(renderer);
        state.acquired.remove(&renderer);
        state.renderers.remove(&renderer);
        state.mappings.remove(&renderer);
        // A mapping without a source places every renderer with the handle, so it stays while another source's renderer
        // still has that handle, even one whose initialization failed.
        if !state.acquired.iter().any(|id| id.handle == renderer.handle) {
            state.unscoped_mappings.remove(&renderer.handle);
        }
    }

    fn initialization_started(&mut self, renderer: RendererId) {
        let mut state = lock(&self.state);
        // Windows App detaches the previous local renderer from its callbacks and replaces it with a new one at once, so
        // nothing of what played reaches the server until the new one reports.
        state.replaced.insert(renderer);
        state.engine.close(renderer);
        state.engine.open(renderer);
        state.renderers.insert(renderer, RendererState::default());
    }

    fn initialize_renderer(
        &mut self,
        renderer: RendererId,
        audio: Option<&AudioDecoderConfig>,
        video: Option<&VideoDecoderConfig>,
        out: &mut Outbox,
    ) -> bool {
        let mut state = lock(&self.state);
        let State { engine, renderers, .. } = &mut *state;
        // Windows App plays each initialization on a new local renderer, which keeps nothing of the previous one's clock,
        // rate, volume or ended streams.
        // The processor has already done this in `initialization_started`; it is repeated for a handler driven without
        // the processor, which calls only this method.
        engine.close(renderer);
        engine.open(renderer);
        let renderer_state = renderers.entry(renderer).or_default();
        *renderer_state = RendererState::default();
        let tracks = [
            (StreamKind::Audio, audio.map(audio_format)),
            (StreamKind::Video, video.map(video_format)),
        ];
        for (kind, format) in tracks {
            let Some(format) = format else {
                continue;
            };
            let added = match format {
                Some(format) => engine.add_stream(renderer, stream_id(kind), format),
                None => false,
            };
            if !added {
                // The server learns that the renderer failed, so nothing of it is left to play or to read for.
                warn!(?renderer, ?kind, "No decoder for the media stream");
                engine.close(renderer);
                renderers.remove(&renderer);
                return false;
            }
            renderer_state.streams.push(StreamState {
                id: stream_id(kind),
                kind,
                read_pending: false,
                end_of_stream: false,
                last_frame_duration_usec: None,
            });
        }
        if let Some(size) = video.and_then(|video| video.natural_size) {
            out.push(ClientRequest::NaturalSize { renderer, size });
        }
        let mut requests = Vec::new();
        renderer_state.request_reads(renderer, engine, 0, &mut requests);
        for request in requests {
            out.push(request);
        }
        state.apply_placements();
        true
    }

    fn flush(&mut self, renderer: RendererId, audio_count: Option<u32>, video_count: Option<u32>) {
        let mut state = lock(&self.state);
        let State { engine, renderers, .. } = &mut *state;
        engine.pause(renderer, Instant::now());
        if audio_count.is_none() && video_count.is_none() {
            // Windows App only pauses its local renderer for a flush without a count, so the frames it holds stay.
            if let Some(renderer_state) = renderers.get_mut(&renderer) {
                renderer_state.started = false;
            }
            return;
        }
        engine.flush(renderer, None);
        if let Some(renderer_state) = renderers.get_mut(&renderer) {
            renderer_state.started = false;
            renderer_state.seeking = true;
            renderer_state.ended_sent = false;
            renderer_state.ended_streams.clear();
            for stream in &mut renderer_state.streams {
                stream.read_pending = false;
                stream.end_of_stream = false;
            }
        }
    }

    fn start_playing_from(&mut self, renderer: RendererId, time_usec: Option<i64>, out: &mut Outbox) {
        let now = Instant::now();
        let mut state = lock(&self.state);
        let State { engine, renderers, .. } = &mut *state;
        let Some(renderer_state) = renderers.get_mut(&renderer) else {
            return;
        };
        if let Some(time) = time_usec {
            engine.seek(renderer, time.saturating_mul(10), now);
        }
        renderer_state.started = true;
        renderer_state.apply_clock(renderer, engine, now);
        // UNTESTED: Chromium waits for enough data before it lets playback advance; it is reported at once, and the
        // clock waits for nothing, so the first frames may arrive late.
        out.push(ClientRequest::BufferingState {
            renderer,
            state: BufferingState::HAVE_ENOUGH,
        });
        if core::mem::take(&mut renderer_state.seeking) {
            out.push(ClientRequest::Seeked { renderer });
        }
    }

    fn set_playback_rate(&mut self, renderer: RendererId, rate: f64, _out: &mut Outbox) {
        let mut state = lock(&self.state);
        let State { engine, renderers, .. } = &mut *state;
        if let Some(renderer_state) = renderers.get_mut(&renderer) {
            renderer_state.rate = rate;
            renderer_state.apply_clock(renderer, engine, Instant::now());
        }
    }

    fn set_volume(&mut self, renderer: RendererId, volume: f64) {
        #[expect(
            clippy::as_conversions,
            reason = "the volume is clamped to 0..=1, and float casts saturate"
        )]
        #[expect(clippy::cast_possible_truncation, reason = "f32 precision is enough for a volume")]
        let volume = volume.clamp(0.0, 1.0) as f32;
        lock(&self.state).engine.set_volume(renderer, volume, false);
    }

    fn set_loop(&mut self, renderer: RendererId, enabled: bool) {
        // Looping is driven by the server, which seeks back to the start.
        debug!(?renderer, enabled, "Media loop setting");
    }

    fn media_frame(&mut self, renderer: RendererId, stream: StreamKind, frame: MediaFrame, _out: &mut Outbox) {
        let mut state = lock(&self.state);
        let State { engine, renderers, .. } = &mut *state;
        let Some(stream_state) = renderers
            .get_mut(&renderer)
            .and_then(|renderer| renderer.stream_mut(stream))
        else {
            return;
        };
        if frame.buffer.is_eos == Some(true) {
            stream_state.end_of_stream = true;
            engine.end_of_stream(renderer, stream_id(stream));
            return;
        }
        if let Some(duration) = frame.buffer.duration_usec.filter(|duration| 0 < *duration) {
            stream_state.last_frame_duration_usec = Some(duration);
        }
        let packet = Packet {
            time: frame.buffer.timestamp_usec.map(|time| time.saturating_mul(10)),
            duration: frame.buffer.duration_usec.map(|duration| duration.saturating_mul(10)),
            key_frame: frame.buffer.is_key_frame.unwrap_or(false),
            data: frame.data,
        };
        engine.push(renderer, stream_id(stream), packet, None);
    }

    fn read_until_callback(
        &mut self,
        renderer: RendererId,
        stream: StreamKind,
        callback: &DemuxerStreamReadUntilCallback,
        out: &mut Outbox,
    ) {
        let mut state = lock(&self.state);
        let State { engine, renderers, .. } = &mut *state;
        let Some(renderer_state) = renderers.get_mut(&renderer) else {
            return;
        };
        let Some(stream_state) = renderer_state.stream_mut(stream) else {
            return;
        };
        stream_state.read_pending = false;
        match callback.status {
            Some(ReadUntilStatus::CONFIG_CHANGED) => {
                let format = match stream {
                    StreamKind::Audio => callback.audio_decoder_config.as_ref().and_then(audio_format),
                    StreamKind::Video => callback.video_decoder_config.as_ref().and_then(video_format),
                };
                if format.is_some_and(|format| engine.reconfigure_stream(renderer, stream_id(stream), format)) {
                    debug!(?renderer, ?stream, "Media stream configuration changed");
                } else {
                    warn!(?renderer, ?stream, "Unsupported media stream configuration change");
                    out.push(ClientRequest::Error {
                        renderer,
                        status: E_FAIL,
                    });
                }
            }
            Some(ReadUntilStatus::ERROR) => {
                // No more frames will come, so the browser has to learn that playback failed.
                warn!(?renderer, ?stream, "The server failed to read media frames");
                stream_state.end_of_stream = true;
                out.push(ClientRequest::Error {
                    renderer,
                    status: E_FAIL,
                });
            }
            _ => {}
        }
    }

    fn webrtc(&mut self, object_id: Option<u32>, control: WebRtcControl, out: &mut Outbox) {
        debug!(?object_id, method = ?control.method, "Answering a WebRTC request as unsupported");
        if let (Some(object_id), Some(answer)) = (object_id, webrtc_unsupported_answer(&control)) {
            out.push(ClientRequest::WebRtc {
                object_id,
                control: answer,
            });
        }
    }

    fn channel_closed(&mut self) {
        let mut state = lock(&self.state);
        state.engine.clear();
        state.acquired.clear();
        state.renderers.clear();
        state.layer_groups.clear();
        state.mappings.clear();
        state.unscoped_mappings.clear();
    }
}

/// What a handler keeps, for checking its bookkeeping against the processor's; not a supported API.
#[cfg(feature = "__test")]
#[doc(hidden)]
pub mod __test {
    use std::collections::BTreeMap;
    use std::time::Instant;

    use ironrdp_mmr::client::RendererId;

    use super::{MmrMediaHandler, lock};
    use crate::clock::MediaTime;
    use crate::engine::StreamId;

    /// A renderer the handler plays.
    #[derive(Debug)]
    pub struct KeptRenderer {
        /// The streams it reads frames for.
        pub streams: Vec<StreamId>,
        /// The streams whose end the engine reported since the last flush.
        pub ended: Vec<StreamId>,
        /// Whether the server started playback.
        pub started: bool,
        /// The playback rate the server set.
        pub rate: f64,
        /// The engine's clock position, and whether it runs.
        pub clock: Option<(MediaTime, bool)>,
        /// The engine's volume, and whether it is muted.
        pub volume: Option<(f32, bool)>,
    }

    /// What a handler keeps.
    #[derive(Debug)]
    pub struct Kept {
        /// The renderers the processor keeps, as the handler knows them.
        pub acquired: Vec<RendererId>,
        pub renderers: BTreeMap<RendererId, KeptRenderer>,
        /// The renderers its engine has open, with the IDs of their streams.
        pub engine: BTreeMap<RendererId, Vec<StreamId>>,
        /// Mapping IDs of the layer groups.
        pub layer_groups: Vec<i64>,
        /// Renderers mapped by a `SET_RENDERER_MAPPING` that names their source.
        pub mappings: Vec<RendererId>,
        /// Renderer handles mapped by a `SET_RENDERER_MAPPING` without a source.
        pub unscoped_mappings: Vec<i32>,
    }

    pub fn kept(handler: &MmrMediaHandler) -> Kept {
        let state = lock(&handler.state);
        Kept {
            acquired: state.acquired.iter().copied().collect(),
            renderers: state
                .renderers
                .iter()
                .map(|(id, renderer)| {
                    let kept = KeptRenderer {
                        streams: renderer.streams.iter().map(|stream| stream.id).collect(),
                        ended: renderer.ended_streams.clone(),
                        started: renderer.started,
                        rate: renderer.rate,
                        clock: state
                            .engine
                            .position(*id, Instant::now())
                            .map(|position| (position, state.engine.is_running(*id))),
                        volume: state.engine.volume(*id),
                    };
                    (*id, kept)
                })
                .collect(),
            engine: state.engine.streams(),
            layer_groups: state.layer_groups.keys().copied().collect(),
            mappings: state.mappings.keys().copied().collect(),
            unscoped_mappings: state.unscoped_mappings.keys().copied().collect(),
        }
    }
}
