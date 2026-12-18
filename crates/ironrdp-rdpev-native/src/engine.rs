//! Media engine shared by the TSMF and multimedia redirection handlers.
//!
//! The engine keeps one renderer per presentation, with one stream per audio or video track.
//! Each stream decodes on a worker thread of its own, through a [`DecoderBackend`]: video pictures wait for their
//! presentation time and are composed over the desktop by [`MediaEngine::poll`], and audio is handed to an
//! [`AudioOutput`] shortly before its presentation time.
//! The renderer's [`MediaClock`] drives both.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::Instant;

use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_rdpev::pdu::{Guid, NormalizedRect, TsAmMediaType};
use tracing::{debug, trace, warn};

use crate::clock::{MediaClock, MediaTime, TICKS_PER_SECOND};
use crate::picture::{Picture, Placement, compose};

/// Identifies a stream within its renderer.
pub type StreamId = u32;

/// How far ahead of the clock a decoded sample is acknowledged, which bounds how much the server sends ahead.
///
/// A sample is acknowledged only once its stream's worker took it, so a decoder slower than real time slows the
/// server down too.
pub const ACK_LEAD: MediaTime = TICKS_PER_SECOND;

/// Compressed bytes a stream holds before its worker takes them; a sample past it is dropped and acknowledged, and a
/// video stream then waits for its next key frame.
pub const MAX_QUEUED_PACKET_BYTES: usize = 16 * 1024 * 1024;

/// How far ahead of the clock decoded audio goes to the output, to cover its buffering.
pub const AUDIO_LEAD: MediaTime = TICKS_PER_SECOND / 10;

/// Decoded pictures kept waiting for their time; a video worker decodes no further until one is shown.
const MAX_QUEUED_PICTURES: usize = 32;

/// Decoded pictures past which the oldest are dropped, for decoders that return several pictures at once and for
/// inline decoding, which cannot wait.
const MAX_HELD_PICTURES: usize = 2 * MAX_QUEUED_PICTURES;

/// How long a worker waits for a command before it hands out due audio again.
const WORKER_TICK: Duration = Duration::from_millis(10);

/// How often a running renderer is polled.
const RUNNING_POLL_INTERVAL: Duration = Duration::from_millis(15);

/// How often a paused renderer is polled.
const PAUSED_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// `MEDIATYPE_Video`.
pub const MEDIATYPE_VIDEO: Guid = Guid([
    0x76, 0x69, 0x64, 0x73, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
]);

/// `MEDIATYPE_Audio`.
pub const MEDIATYPE_AUDIO: Guid = Guid([
    0x61, 0x75, 0x64, 0x73, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
]);

/// Whether a track carries audio or video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrackKind {
    Audio,
    Video,
}

/// Returns whether a track of `media_type` carries audio or video, or `None` for another DirectShow major type.
pub fn track_kind(media_type: &TsAmMediaType) -> Option<TrackKind> {
    match media_type.major_type {
        MEDIATYPE_VIDEO => Some(TrackKind::Video),
        MEDIATYPE_AUDIO => Some(TrackKind::Audio),
        _ => None,
    }
}

/// Video codecs of the browser media pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    Hevc,
    Vp8,
    Vp9,
    Av1,
    Mpeg2,
    Mpeg4,
    Vc1,
}

/// Audio codecs of the browser media pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    Aac,
    Mp3,
    Opus,
    Flac,
    Vorbis,
    Ac3,
    Eac3,
    Alac,
    /// Interleaved signed 16-bit little-endian samples, which the engine plays without a decoder.
    PcmS16,
}

/// A video track's format, as a browser describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFormat {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    /// Codec configuration, such as the `avcC` record of H.264.
    pub extra_data: Vec<u8>,
}

/// An audio track's format, as a browser describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFormat {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u16,
    /// Codec configuration, such as the `AudioSpecificConfig` of AAC.
    pub extra_data: Vec<u8>,
}

/// The format of a track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackFormat {
    /// A DirectShow media type, as TSMF carries it.
    DirectShow(TsAmMediaType),
    /// A browser video configuration, as multimedia redirection carries it.
    Video(VideoFormat),
    /// A browser audio configuration, as multimedia redirection carries it.
    Audio(AudioFormat),
}

impl TrackFormat {
    /// Returns whether the track carries audio or video, or `None` for another DirectShow major type.
    pub fn kind(&self) -> Option<TrackKind> {
        match self {
            Self::DirectShow(media_type) => track_kind(media_type),
            Self::Video(_) => Some(TrackKind::Video),
            Self::Audio(_) => Some(TrackKind::Audio),
        }
    }

    /// Returns the format the engine plays without a decoder from the backend: 16-bit PCM with a sample rate and at
    /// least one channel.
    fn builtin_pcm(&self) -> Option<&AudioFormat> {
        match self {
            Self::Audio(
                format @ AudioFormat {
                    codec: AudioCodec::PcmS16,
                    sample_rate: 1..,
                    channels: 1..,
                    ..
                },
            ) => Some(format),
            _ => None,
        }
    }
}

/// A compressed sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    /// Presentation time, if the sample has one.
    pub time: Option<MediaTime>,
    pub duration: Option<MediaTime>,
    pub key_frame: bool,
    pub data: Vec<u8>,
}

/// Decoded audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmBlock {
    /// Presentation time of the first frame, if known.
    pub time: Option<MediaTime>,
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved samples.
    pub samples: Vec<i16>,
}

/// Output of a decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded {
    Picture(Picture),
    Audio(PcmBlock),
}

/// A decoder for one track.
///
/// It is created, used and dropped on the stream's worker thread, or on the engine's thread with inline decoding.
pub trait Decoder: Send {
    /// Decodes a sample and appends whatever output is ready.
    fn decode(&mut self, packet: &Packet, out: &mut Vec<Decoded>);

    /// Drops the decoder's buffered state, for a seek.
    fn flush(&mut self);

    /// Appends the output still buffered at the end of the stream.
    fn drain(&mut self, out: &mut Vec<Decoded>) {
        let _ = out;
    }
}

/// Creates decoders.
pub trait DecoderBackend: Send + Sync {
    /// Returns whether a decoder for `format` can be created.
    fn supports(&self, format: &TrackFormat) -> bool;

    /// Returns whether a decoder can be created for each of `formats`, in order.
    ///
    /// A backend whose checks share costly setup checks them all at once.
    fn supports_all(&self, formats: &[TrackFormat]) -> Vec<bool> {
        formats.iter().map(|format| self.supports(format)).collect()
    }

    /// Creates a decoder for `format`, on the thread that will use it.
    fn create(&self, format: &TrackFormat) -> Option<Box<dyn Decoder>>;
}

/// Plays decoded audio.
///
/// It is created, used and dropped on the stream's worker thread, or on the engine's thread with inline decoding.
pub trait AudioOutput: Send {
    /// Queues audio for playback right away.
    fn play(&mut self, block: &PcmBlock);

    /// Sets the volume from 0 (silent) to 1 (full).
    fn set_volume(&mut self, volume: f32);

    /// Drops the queued audio.
    fn flush(&mut self);
}

/// Creates the audio output of an audio stream.
pub type AudioOutputFactory = Arc<dyn Fn() -> Box<dyn AudioOutput> + Send + Sync>;

/// Acknowledgment data of a TSMF sample, returned once the sample is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleAck {
    pub throttle_duration: u64,
    pub data_len: u64,
}

/// Something the engine reports from [`MediaEngine::poll`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent<K> {
    /// A sample is due or was flushed, and can be acknowledged.
    Ack { key: K, stream: StreamId, ack: SampleAck },
    /// Every sample of a stream that ended was played.
    StreamEnded { key: K, stream: StreamId },
    /// The size of the pictures shown changed, or became known.
    NaturalSize { key: K, width: u32, height: u32 },
    /// A stream's decoder could not be created, so the stream plays nothing.
    DecoderFailed { key: K, stream: StreamId },
}

/// What [`MediaEngine::poll`] returns.
#[derive(Debug)]
pub struct EnginePoll<K> {
    /// Desktop regions to repaint, with their tightly packed RGBA rows.
    pub updates: Vec<(ExclusiveRectangle, Vec<u8>)>,
    pub events: Vec<EngineEvent<K>>,
}

/// The media engine.
///
/// `K` identifies renderers, such as a TSMF presentation ID.
pub struct MediaEngine<K> {
    backend: Arc<dyn DecoderBackend>,
    /// Creates the output of each audio stream, or `None` when audio streams are refused.
    audio_output: Option<AudioOutputFactory>,
    threaded: bool,
    renderers: BTreeMap<K, Renderer>,
}

impl<K> core::fmt::Debug for MediaEngine<K> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MediaEngine")
            .field("renderers", &self.renderers.len())
            .finish_non_exhaustive()
    }
}

impl<K: Ord + Copy + core::fmt::Debug> MediaEngine<K> {
    /// Creates an engine that decodes on a worker thread per stream and refuses audio streams.
    pub fn new(backend: Arc<dyn DecoderBackend>) -> Self {
        Self {
            backend,
            audio_output: None,
            threaded: true,
            renderers: BTreeMap::new(),
        }
    }

    /// Plays audio streams on the outputs `audio_output` creates, one per stream.
    #[must_use]
    pub fn with_audio(mut self, audio_output: AudioOutputFactory) -> Self {
        self.audio_output = Some(audio_output);
        self
    }

    /// Decodes on the calling thread instead, as each call delivers a sample; audio is released by [`Self::poll`].
    #[must_use]
    pub fn with_inline_decoding(mut self) -> Self {
        self.threaded = false;
        self
    }

    /// Returns whether a stream of `format` can be played.
    pub fn supports(&self, format: &TrackFormat) -> bool {
        self.decide(format).unwrap_or_else(|| self.backend.supports(format))
    }

    /// Returns whether a stream of each of `formats` can be played, in order, checking them with the backend at once.
    pub fn supports_all(&self, formats: &[TrackFormat]) -> Vec<bool> {
        let decided = formats.iter().map(|format| self.decide(format)).collect::<Vec<_>>();
        let undecided = formats
            .iter()
            .zip(&decided)
            .filter(|(_, decided)| decided.is_none())
            .map(|(format, _)| format.clone())
            .collect::<Vec<_>>();
        let mut checked = self.backend.supports_all(&undecided).into_iter();
        decided
            .into_iter()
            .map(|decided| decided.unwrap_or_else(|| checked.next().unwrap_or(false)))
            .collect()
    }

    /// Returns whether a stream of `format` can be played when the engine decides it without the backend: a format
    /// of no known kind, audio without an output, or PCM the engine plays itself.
    fn decide(&self, format: &TrackFormat) -> Option<bool> {
        match format.kind() {
            None => Some(false),
            Some(TrackKind::Audio) if self.audio_output.is_none() => Some(false),
            Some(_) => format.builtin_pcm().map(|_| true),
        }
    }

    /// Opens a renderer; an open one is left as it is.
    pub fn open(&mut self, key: K) {
        self.renderers.entry(key).or_insert_with(Renderer::new);
    }

    /// Closes a renderer and stops its streams.
    pub fn close(&mut self, key: K) {
        if self.renderers.remove(&key).is_some() {
            debug!(?key, "Closed a media renderer");
        }
    }

    /// Closes every renderer.
    pub fn clear(&mut self) {
        self.renderers.clear();
    }

    /// Adds a stream and starts its decoder, returning whether its format can be played.
    ///
    /// A stream with the same ID is replaced.
    pub fn add_stream(&mut self, key: K, stream: StreamId, format: TrackFormat) -> bool {
        let Some(kind) = format.kind() else {
            return false;
        };
        if !self.supports(&format) {
            debug!(?key, stream, ?format, "No decoder for a media stream");
            return false;
        }
        let Some(renderer) = self.renderers.get_mut(&key) else {
            return false;
        };
        let progress = Arc::new(StreamProgress::default());
        let core = WorkerCore {
            kind,
            format,
            backend: Arc::clone(&self.backend),
            decoder: None,
            decoder_failed: false,
            audio_factory: self.audio_output.clone(),
            audio: None,
            pending_audio: VecDeque::new(),
            pictures: Arc::clone(&renderer.pictures),
            flush_generation: Arc::clone(&renderer.flush_generation),
            clock: Arc::clone(&renderer.clock),
            progress: Arc::clone(&progress),
            ends_pending: 0,
            volume: renderer.effective_volume(),
        };
        let worker = if self.threaded {
            match Worker::spawn(core) {
                Some(worker) => worker,
                None => return false,
            }
        } else {
            Worker::Inline(Box::new(core))
        };
        renderer.streams.insert(
            stream,
            Stream {
                kind,
                worker,
                progress,
                pushed: 0,
                ends_sent: 0,
                awaiting_key_frame: false,
                acks: VecDeque::new(),
                end_time: None,
                end_of_stream: false,
                ended_reported: false,
                failures_reported: 0,
            },
        );
        true
    }

    /// Switches a stream to another format under the same ID, and returns whether the new format can be played.
    ///
    /// The samples queued before the switch are still decoded in the old format, and play before the ones after it.
    /// A stream whose new format cannot be played is removed, and one whose new format is of another kind is replaced.
    pub fn reconfigure_stream(&mut self, key: K, stream: StreamId, format: TrackFormat) -> bool {
        let supported = self.supports(&format);
        let Some(renderer) = self.renderers.get_mut(&key) else {
            return false;
        };
        if let Some(existing) = renderer.streams.get_mut(&stream)
            && supported
            && format.kind() == Some(existing.kind)
        {
            // The worker switches decoders in order, so the pictures of the old format all come before the new ones.
            existing.worker.send(Command::Reconfigure(format));
            return true;
        }
        self.remove_stream(key, stream);
        supported && self.add_stream(key, stream, format)
    }

    /// Removes a stream and stops its worker.
    ///
    /// The pictures of a removed video stream are dropped, including any its worker is still decoding.
    pub fn remove_stream(&mut self, key: K, stream: StreamId) {
        let Some(renderer) = self.renderers.get_mut(&key) else {
            return;
        };
        if renderer
            .streams
            .remove(&stream)
            .is_some_and(|removed| removed.kind == TrackKind::Video)
        {
            // The worker keeps handling the commands it already received, so its pictures are invalidated as a flush
            // invalidates the pictures from before a seek.
            let mut pictures = lock(&renderer.pictures);
            renderer.flush_generation.fetch_add(1, Ordering::AcqRel);
            pictures.clear();
        }
    }

    /// Queues a sample for decoding; `ack` is reported once the sample is decoded and due.
    ///
    /// A sample that would take the stream past [`MAX_QUEUED_PACKET_BYTES`] is dropped and acknowledged by the next
    /// poll, and a video stream then drops samples until its next key frame.
    pub fn push(&mut self, key: K, stream: StreamId, packet: Packet, ack: Option<SampleAck>) {
        let Some(renderer) = self.renderers.get_mut(&key) else {
            return;
        };
        let generation = renderer.flush_generation.load(Ordering::Acquire);
        let id = stream;
        let Some(stream) = renderer.streams.get_mut(&id) else {
            return;
        };
        stream.end_of_stream = false;
        stream.ended_reported = false;

        let size = packet.data.len();
        let queued = stream.progress.queued_bytes.load(Ordering::Acquire);
        let overflow = MAX_QUEUED_PACKET_BYTES < queued.saturating_add(size);
        let is_video = stream.kind == TrackKind::Video;
        if overflow || (is_video && stream.awaiting_key_frame && !packet.key_frame) {
            if overflow {
                warn!(
                    ?key,
                    stream = id,
                    queued,
                    "Media decoding fell behind; dropping a sample"
                );
                stream.awaiting_key_frame = is_video;
            }
            if let Some(ack) = ack {
                renderer.released_acks.push((id, ack));
            }
            return;
        }
        if packet.key_frame {
            stream.awaiting_key_frame = false;
        }
        // Only a queued sample extends the stream; one dropped above never plays.
        if let Some(time) = packet.time {
            let end = time.saturating_add(packet.duration.unwrap_or(0));
            stream.end_time = Some(stream.end_time.map_or(end, |last| last.max(end)));
        }

        stream.progress.queued_bytes.fetch_add(size, Ordering::AcqRel);
        let sequence = stream.pushed;
        stream.pushed += 1;
        if let Some(ack) = ack {
            stream.acks.push_back((sequence, packet.time, ack));
        }
        stream.worker.send(Command::Packet { packet, generation });
    }

    /// Marks the end of a stream's samples until it is flushed or receives more.
    pub fn end_of_stream(&mut self, key: K, stream: StreamId) {
        if let Some(stream) = self
            .renderers
            .get_mut(&key)
            .and_then(|renderer| renderer.streams.get_mut(&stream))
        {
            stream.end_of_stream = true;
            stream.ends_sent += 1;
            stream.worker.send(Command::EndOfStream);
        }
    }

    /// Drops the queued samples of one stream, or of every stream of the renderer.
    ///
    /// Pending acknowledgments are reported by the next poll, so that the server does not wait for them.
    pub fn flush(&mut self, key: K, stream: Option<StreamId>) {
        let Some(renderer) = self.renderers.get_mut(&key) else {
            return;
        };
        let mut video_flushed = false;
        for (id, flushed) in renderer
            .streams
            .iter_mut()
            .filter(|(id, _)| stream.is_none_or(|stream| **id == stream))
        {
            // UNTESTED: whether the server expects acknowledgments for flushed samples was not observed; they are
            // reported so that its throttling never waits for samples that will not play.
            renderer
                .released_acks
                .extend(flushed.acks.drain(..).map(|(_, _, ack)| (*id, ack)));
            flushed.end_time = None;
            flushed.awaiting_key_frame = false;
            flushed.end_of_stream = false;
            flushed.ended_reported = false;
            flushed.worker.send(Command::Flush);
            video_flushed |= flushed.kind == TrackKind::Video;
        }
        if video_flushed {
            // Under the pictures lock, so that a worker still decoding a sample from before the flush cannot publish
            // its picture once the queue is cleared.
            let mut pictures = lock(&renderer.pictures);
            renderer.flush_generation.fetch_add(1, Ordering::AcqRel);
            pictures.clear();
        }
    }

    /// Starts or resumes playback, from `position` when given.
    pub fn start(&mut self, key: K, position: Option<MediaTime>, now: Instant) {
        if let Some(renderer) = self.renderers.get_mut(&key) {
            lock(&renderer.clock).start(position, now);
            if position.is_some() {
                renderer.current = None;
            }
        }
    }

    pub fn pause(&mut self, key: K, now: Instant) {
        if let Some(renderer) = self.renderers.get(&key) {
            lock(&renderer.clock).pause(now);
        }
    }

    /// Moves the clock to `position` without changing whether it runs.
    pub fn seek(&mut self, key: K, position: MediaTime, now: Instant) {
        if let Some(renderer) = self.renderers.get_mut(&key) {
            lock(&renderer.clock).seek(position, now);
            renderer.current = None;
        }
    }

    /// Returns the renderer's media time at `now`.
    pub fn position(&self, key: K, now: Instant) -> Option<MediaTime> {
        Some(lock(&self.renderers.get(&key)?.clock).time(now))
    }

    /// Returns whether the renderer's clock runs.
    pub fn is_running(&self, key: K) -> bool {
        self.renderers
            .get(&key)
            .is_some_and(|renderer| lock(&renderer.clock).is_running())
    }

    /// Returns the end time of the latest sample queued on a stream since it was last flushed.
    pub fn buffered_until(&self, key: K, stream: StreamId) -> Option<MediaTime> {
        self.renderers.get(&key)?.streams.get(&stream)?.end_time
    }

    /// Changes the playback rate; a rate that is not positive pauses.
    ///
    /// Audio is not played at a rate other than 1, as the engine does not stretch it.
    pub fn set_rate(&mut self, key: K, rate: f64, now: Instant) {
        if let Some(renderer) = self.renderers.get(&key) {
            lock(&renderer.clock).set_rate(rate, now);
        }
    }

    /// Sets the volume, from 0 to 1, and whether the audio is muted.
    pub fn set_volume(&mut self, key: K, volume: f32, muted: bool) {
        if let Some(renderer) = self.renderers.get_mut(&key) {
            renderer.volume = if volume.is_finite() {
                volume.clamp(0.0, 1.0)
            } else {
                1.0
            };
            renderer.muted = muted;
            let effective = renderer.effective_volume();
            for stream in renderer
                .streams
                .values_mut()
                .filter(|stream| stream.kind == TrackKind::Audio)
            {
                stream.worker.send(Command::Volume(effective));
            }
        }
    }

    /// Places the video, or hides it with `None`.
    pub fn set_placement(&mut self, key: K, placement: Option<Placement>) {
        if let Some(renderer) = self.renderers.get_mut(&key) {
            if renderer.placement != placement {
                renderer.placement = placement;
                renderer.recompose = true;
            }
        }
    }

    /// Shows only part of the picture.
    pub fn set_source_rect(&mut self, key: K, source: NormalizedRect) {
        if let Some(renderer) = self.renderers.get_mut(&key) {
            renderer.source = source;
            renderer.recompose = true;
        }
    }

    /// Shows the pictures that are due, releases due audio and acknowledgments, and reports what changed.
    pub fn poll(&mut self, now: Instant, desktop_width: u16, desktop_height: u16) -> EnginePoll<K> {
        let mut poll = EnginePoll {
            updates: Vec::new(),
            events: Vec::new(),
        };
        for (key, renderer) in self.renderers.iter_mut() {
            renderer.poll(*key, now, desktop_width, desktop_height, &mut poll);
        }
        poll
    }

    /// Returns when the engine needs to be polled next, or `None` when no renderer is open.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let running = self
            .renderers
            .values()
            .any(|renderer| lock(&renderer.clock).is_running());
        match (running, self.renderers.is_empty()) {
            (true, _) => now.checked_add(RUNNING_POLL_INTERVAL),
            (false, false) => now.checked_add(PAUSED_POLL_INTERVAL),
            (false, true) => None,
        }
    }

    /// Returns the open renderers, with the IDs of their streams.
    #[cfg(all(feature = "mmr", feature = "__test"))]
    pub(crate) fn streams(&self) -> BTreeMap<K, Vec<StreamId>> {
        self.renderers
            .iter()
            .map(|(key, renderer)| (*key, renderer.streams.keys().copied().collect()))
            .collect()
    }

    /// Returns a renderer's volume and whether it is muted.
    #[cfg(all(feature = "mmr", feature = "__test"))]
    pub(crate) fn volume(&self, key: K) -> Option<(f32, bool)> {
        let renderer = self.renderers.get(&key)?;
        Some((renderer.volume, renderer.muted))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Renderer {
    clock: Arc<Mutex<MediaClock>>,
    streams: BTreeMap<StreamId, Stream>,
    /// Decoded pictures in presentation order, filled by the video workers.
    pictures: Arc<Mutex<VecDeque<Picture>>>,
    /// Raised by each flush or removal of a video stream.
    ///
    /// INVARIANT: raised only under the `pictures` lock, so a picture decoded from a sample pushed before a flush or
    /// removal is never published after it.
    flush_generation: Arc<AtomicU64>,
    current: Option<Picture>,
    /// Size of the latest picture shown, as last reported.
    natural_size: Option<(u32, u32)>,
    recompose: bool,
    placement: Option<Placement>,
    source: NormalizedRect,
    volume: f32,
    muted: bool,
    /// Acknowledgments of flushed or dropped samples, by stream.
    released_acks: Vec<(StreamId, SampleAck)>,
}

impl Renderer {
    fn new() -> Self {
        Self {
            clock: Arc::new(Mutex::new(MediaClock::new())),
            streams: BTreeMap::new(),
            pictures: Arc::new(Mutex::new(VecDeque::new())),
            flush_generation: Arc::new(AtomicU64::new(0)),
            current: None,
            natural_size: None,
            recompose: false,
            placement: None,
            source: NormalizedRect::FULL,
            volume: 1.0,
            muted: false,
            released_acks: Vec::new(),
        }
    }

    fn effective_volume(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }

    fn poll<K: Copy>(
        &mut self,
        key: K,
        now: Instant,
        desktop_width: u16,
        desktop_height: u16,
        poll: &mut EnginePoll<K>,
    ) {
        let (media_now, running) = {
            let clock = lock(&self.clock);
            (clock.time(now), clock.is_running())
        };

        for stream in self.streams.values_mut() {
            stream.worker.tick(now);
        }

        // Pictures: the latest one that is due, or the first one while nothing is shown yet.
        {
            let mut pictures = lock(&self.pictures);
            let mut due = None;
            while pictures
                .front()
                .is_some_and(|picture| picture.time <= media_now || (self.current.is_none() && due.is_none()))
            {
                due = pictures.pop_front();
                if !running {
                    break;
                }
            }
            if let Some(due) = due {
                if self.natural_size != Some((due.width, due.height)) {
                    self.natural_size = Some((due.width, due.height));
                    poll.events.push(EngineEvent::NaturalSize {
                        key,
                        width: due.width,
                        height: due.height,
                    });
                }
                self.current = Some(due);
                self.recompose = true;
            }
        }
        if self.recompose {
            if let (Some(picture), Some(placement)) = (&self.current, &self.placement) {
                poll.updates
                    .extend(compose(picture, self.source, placement, desktop_width, desktop_height));
                self.recompose = false;
            } else if self.current.is_some() {
                trace!("Video placement is not known yet");
            }
        }

        for (stream, ack) in self.released_acks.drain(..) {
            poll.events.push(EngineEvent::Ack { key, stream, ack });
        }
        let pictures_shown = lock(&self.pictures).is_empty();
        for (id, stream) in self.streams.iter_mut() {
            let processed = stream.progress.processed.load(Ordering::Acquire);
            while stream.acks.front().is_some_and(|(sequence, time, _)| {
                *sequence < processed && time.is_none_or(|time| time <= media_now.saturating_add(ACK_LEAD))
            }) {
                let (_, _, ack) = stream.acks.pop_front().expect("checked above");
                poll.events.push(EngineEvent::Ack { key, stream: *id, ack });
            }
            // The worker drained the decoder and handed out the audio, and the pictures were shown.
            let drained = stream.ends_sent <= stream.progress.ends_done.load(Ordering::Acquire)
                && (stream.kind != TrackKind::Video || pictures_shown);
            if stream.end_of_stream
                && !stream.ended_reported
                && drained
                && stream.acks.is_empty()
                && stream.end_time.is_none_or(|end| end <= media_now)
            {
                stream.ended_reported = true;
                poll.events.push(EngineEvent::StreamEnded { key, stream: *id });
            }
            let failures = stream.progress.failures.load(Ordering::Acquire);
            if stream.failures_reported < failures {
                stream.failures_reported = failures;
                poll.events.push(EngineEvent::DecoderFailed { key, stream: *id });
            }
        }
    }
}

struct Stream {
    kind: TrackKind,
    worker: Worker,
    progress: Arc<StreamProgress>,
    /// Samples sent to the worker.
    pushed: u64,
    /// End-of-stream markers sent to the worker.
    ends_sent: u64,
    /// Whether samples are dropped until the next key frame, after decoding fell behind.
    awaiting_key_frame: bool,
    /// Acknowledgments of queued samples, by sequence number and presentation time.
    acks: VecDeque<(u64, Option<MediaTime>, SampleAck)>,
    end_time: Option<MediaTime>,
    end_of_stream: bool,
    ended_reported: bool,
    /// Decoder creation failures already reported.
    failures_reported: u64,
}

/// How far a stream's worker got, as the engine reads it.
#[derive(Default)]
struct StreamProgress {
    /// Compressed bytes sent to the worker and not taken yet.
    queued_bytes: AtomicUsize,
    /// Samples the worker took, decoded or not.
    processed: AtomicU64,
    /// End-of-stream markers whose output the worker drained and handed out.
    ends_done: AtomicU64,
    /// Times creating a decoder failed; each failure drops the stream's samples until its format changes.
    failures: AtomicU64,
}

enum Command {
    /// A sample, with the renderer's flush generation when it was pushed.
    Packet {
        packet: Packet,
        generation: u64,
    },
    EndOfStream,
    Flush,
    Volume(f32),
    /// Decodes the samples that follow in another format of the same kind.
    Reconfigure(TrackFormat),
}

enum Worker {
    Inline(Box<WorkerCore>),
    Thread(mpsc::Sender<Command>),
}

impl Worker {
    fn spawn(core: WorkerCore) -> Option<Self> {
        let (sender, receiver) = mpsc::channel();
        let name = match core.kind {
            TrackKind::Audio => "media-audio",
            TrackKind::Video => "media-video",
        };
        let spawned = thread::Builder::new().name(name.to_owned()).spawn(move || {
            let mut core = core;
            // Commands received and not handled yet, while the decoded pictures wait to be shown.
            let mut backlog = VecDeque::new();
            loop {
                match receiver.recv_timeout(WORKER_TICK) {
                    Ok(command) => backlog.push_back(command),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
                backlog.extend(receiver.try_iter());
                core.run(&mut backlog);
                core.tick(Instant::now());
            }
        });
        match spawned {
            // The thread ends on its own once the sender is dropped; it is not joined, so that a decoder that hangs
            // cannot stall the session.
            Ok(_) => Some(Self::Thread(sender)),
            Err(error) => {
                warn!(%error, "Failed to spawn a media worker thread");
                None
            }
        }
    }

    fn send(&mut self, command: Command) {
        match self {
            Self::Inline(core) => core.handle(command),
            Self::Thread(sender) => {
                let _ = sender.send(command);
            }
        }
    }

    fn tick(&mut self, now: Instant) {
        if let Self::Inline(core) = self {
            core.tick(now);
        }
    }
}

/// Decoding and audio output of one stream.
struct WorkerCore {
    kind: TrackKind,
    format: TrackFormat,
    backend: Arc<dyn DecoderBackend>,
    /// Created on the first sample, on the thread that uses it.
    decoder: Option<Box<dyn Decoder>>,
    /// Creating a decoder for `format` failed, so its samples are dropped.
    decoder_failed: bool,
    /// INVARIANT: `Some` for an audio stream, as the engine refuses audio streams without it.
    audio_factory: Option<AudioOutputFactory>,
    audio: Option<Box<dyn AudioOutput>>,
    pending_audio: VecDeque<PcmBlock>,
    pictures: Arc<Mutex<VecDeque<Picture>>>,
    flush_generation: Arc<AtomicU64>,
    clock: Arc<Mutex<MediaClock>>,
    progress: Arc<StreamProgress>,
    /// End-of-stream markers drained whose audio is still pending.
    ends_pending: u64,
    volume: f32,
}

impl WorkerCore {
    fn decoder(&mut self) -> Option<&mut Box<dyn Decoder>> {
        if self.decoder.is_none() && !self.decoder_failed {
            let decoder: Option<Box<dyn Decoder>> = match self.format.builtin_pcm() {
                Some(format) => Some(Box::new(PcmDecoder {
                    sample_rate: format.sample_rate,
                    channels: format.channels,
                })),
                None => self.backend.create(&self.format),
            };
            match decoder {
                Some(decoder) => self.decoder = Some(decoder),
                None => {
                    warn!(format = ?self.format, "Failed to create a media decoder");
                    self.decoder_failed = true;
                    self.progress.failures.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
        self.decoder.as_mut()
    }

    /// Handles the backlog in order, as far as the decoded pictures leave room.
    fn run(&mut self, backlog: &mut VecDeque<Command>) {
        // A flush makes the samples queued before it moot.
        if let Some(last_flush) = backlog.iter().rposition(|command| matches!(command, Command::Flush)) {
            for command in backlog.drain(..last_flush) {
                match command {
                    Command::Packet { packet, .. } => self.taken(&packet),
                    Command::EndOfStream => {
                        self.progress.ends_done.fetch_add(1, Ordering::AcqRel);
                    }
                    Command::Volume(volume) => self.handle(Command::Volume(volume)),
                    Command::Reconfigure(format) => {
                        // The flush drops what the old decoder holds, so it is not drained.
                        self.decoder = None;
                        self.decoder_failed = false;
                        self.format = format;
                    }
                    Command::Flush => {}
                }
            }
        }
        while let Some(command) = backlog.front() {
            // A video stream waits while the pictures waiting to be shown fill the queue.
            let full = self.kind == TrackKind::Video && MAX_QUEUED_PICTURES <= lock(&self.pictures).len();
            if matches!(
                command,
                Command::Packet { .. } | Command::EndOfStream | Command::Reconfigure(_)
            ) && full
            {
                break;
            }
            if let Some(command) = backlog.pop_front() {
                self.handle(command);
            }
        }
    }

    /// Records that the worker took a sample.
    fn taken(&self, packet: &Packet) {
        self.progress
            .queued_bytes
            .fetch_sub(packet.data.len(), Ordering::AcqRel);
        self.progress.processed.fetch_add(1, Ordering::AcqRel);
    }

    /// Reports the drained end-of-stream markers once their audio was handed out.
    fn settle_ends(&mut self) {
        if 0 < self.ends_pending && self.pending_audio.is_empty() {
            self.progress.ends_done.fetch_add(self.ends_pending, Ordering::AcqRel);
            self.ends_pending = 0;
        }
    }

    fn handle(&mut self, command: Command) {
        let mut decoded = Vec::new();
        let mut generation = self.flush_generation.load(Ordering::Acquire);
        match command {
            Command::Packet {
                packet,
                generation: pushed_in,
            } => {
                generation = pushed_in;
                if let Some(decoder) = self.decoder() {
                    decoder.decode(&packet, &mut decoded);
                }
                self.taken(&packet);
            }
            Command::EndOfStream => {
                if let Some(decoder) = self.decoder.as_mut() {
                    decoder.drain(&mut decoded);
                }
                self.ends_pending += 1;
            }
            Command::Flush => {
                if let Some(decoder) = self.decoder.as_mut() {
                    decoder.flush();
                }
                self.pending_audio.clear();
                if let Some(audio) = self.audio.as_mut() {
                    audio.flush();
                }
            }
            Command::Volume(volume) => {
                self.volume = volume;
                if let Some(audio) = self.audio.as_mut() {
                    audio.set_volume(volume);
                }
            }
            Command::Reconfigure(format) => {
                // The output the old decoder still holds plays before that of the new format.
                if let Some(decoder) = self.decoder.as_mut() {
                    decoder.drain(&mut decoded);
                }
                self.decoder = None;
                self.decoder_failed = false;
                self.format = format;
            }
        }
        for output in decoded {
            match output {
                Decoded::Picture(picture) if self.kind == TrackKind::Video => {
                    let mut pictures = lock(&self.pictures);
                    if self.flush_generation.load(Ordering::Acquire) != generation {
                        trace!("Dropping a picture decoded from before a flush");
                        continue;
                    }
                    // Decoders return pictures in presentation order.
                    pictures.push_back(picture);
                    while MAX_HELD_PICTURES < pictures.len() {
                        pictures.pop_front();
                    }
                }
                Decoded::Audio(block) if self.kind == TrackKind::Audio => self.pending_audio.push_back(block),
                _ => {}
            }
        }
        self.settle_ends();
    }

    /// Hands the audio that is almost due to the output.
    fn tick(&mut self, now: Instant) {
        if self.pending_audio.is_empty() {
            return;
        }
        let (media_now, running, rate) = {
            let clock = lock(&self.clock);
            (clock.time(now), clock.is_running(), clock.rate())
        };
        if !running {
            return;
        }
        let normal_rate = (rate - 1.0).abs() < f64::EPSILON;
        while self.pending_audio.front().is_some_and(|block| {
            block
                .time
                .is_none_or(|time| time <= media_now.saturating_add(AUDIO_LEAD))
        }) {
            let block = self.pending_audio.pop_front().expect("checked above");
            if block
                .time
                .is_some_and(|time| time < media_now.saturating_sub(AUDIO_LEAD))
            {
                trace!("Dropping late audio");
                continue;
            }
            // Played as is at another rate, the audio would drift from the clock.
            if !normal_rate {
                trace!(rate, "Dropping audio at a playback rate other than 1");
                continue;
            }
            if self.audio.is_none()
                && let Some(factory) = &self.audio_factory
            {
                let mut audio = factory();
                audio.set_volume(self.volume);
                self.audio = Some(audio);
            }
            if let Some(audio) = self.audio.as_mut() {
                audio.play(&block);
            }
        }
        self.settle_ends();
    }
}

/// Plays interleaved signed 16-bit little-endian samples as they are.
struct PcmDecoder {
    sample_rate: u32,
    channels: u16,
}

impl Decoder for PcmDecoder {
    fn decode(&mut self, packet: &Packet, out: &mut Vec<Decoded>) {
        out.push(Decoded::Audio(PcmBlock {
            time: packet.time,
            sample_rate: self.sample_rate,
            channels: self.channels,
            samples: packet
                .data
                .chunks_exact(2)
                .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
                .collect(),
        }));
    }

    fn flush(&mut self) {}
}
