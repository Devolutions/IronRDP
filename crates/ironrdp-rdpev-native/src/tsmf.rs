//! [`MediaHandler`] for TSMF video redirection ([MS-RDPEV]).
//!
//! [MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_rdpev::MediaHandler;
use ironrdp_rdpev::pdu::{
    GeometryInfo, Guid, NormalizedRect, PlatformCookie, SampleExtensions, TsAmMediaType, TsMmDataSample, TsRect,
    WindowFlags,
};
use tracing::debug;

use crate::clock::MediaTime;
use crate::engine::{EngineEvent, MediaEngine, Packet, SampleAck, TrackFormat};
use crate::picture::{Placement, Rect, SourceRect};

/// Stream volume that stands for full volume.
///
/// [MS-RDPEV] 2.2.5.6.1 does not give the range; FreeRDP, like this handler, treats 10000 as full volume.
///
/// [MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
pub const FULL_VOLUME: u32 = 10_000;

/// Plays TSMF presentations with a [`MediaEngine`].
///
/// Create it with [`tsmf_handler`], which also returns the [`TsmfPlayer`] the session loop polls.
#[derive(Debug)]
pub struct TsmfMediaHandler {
    engine: Arc<Mutex<MediaEngine<Guid>>>,
    /// The playback start offset of each presentation's latest start, which relative timestamps count from.
    segment_starts: BTreeMap<Guid, MediaTime>,
}

/// The session loop's side of a [`TsmfMediaHandler`].
#[derive(Debug, Clone)]
pub struct TsmfPlayer {
    engine: Arc<Mutex<MediaEngine<Guid>>>,
}

/// Something the client sends to the server, from [`TsmfPlayer::poll`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TsmfEvent {
    /// Acknowledge a played sample with [`ironrdp_rdpev::TsmfSession::playback_ack`].
    Ack {
        presentation_id: Guid,
        stream_id: u32,
        throttle_duration: u64,
        data_len: u64,
    },
    /// Report that a stream played to its end, with [`ironrdp_rdpev::TsmfSession::client_event`].
    EndOfStream { presentation_id: Guid, stream_id: u32 },
}

/// What [`TsmfPlayer::poll`] returns.
#[derive(Debug, Default)]
pub struct TsmfPoll {
    /// Desktop regions to repaint, with their tightly packed RGBA rows.
    pub updates: Vec<(ExclusiveRectangle, Vec<u8>)>,
    pub events: Vec<TsmfEvent>,
}

/// Creates a handler on `engine` and the player that polls it.
pub fn tsmf_handler(engine: MediaEngine<Guid>) -> (TsmfMediaHandler, TsmfPlayer) {
    let engine = Arc::new(Mutex::new(engine));
    (
        TsmfMediaHandler {
            engine: Arc::clone(&engine),
            segment_starts: BTreeMap::new(),
        },
        TsmfPlayer { engine },
    )
}

fn lock(engine: &Mutex<MediaEngine<Guid>>) -> MutexGuard<'_, MediaEngine<Guid>> {
    engine.lock().unwrap_or_else(PoisonError::into_inner)
}

impl TsmfPlayer {
    /// Shows the pictures that are due and returns the messages to send.
    pub fn poll(&self, now: Instant, desktop_width: u16, desktop_height: u16) -> TsmfPoll {
        let poll = lock(&self.engine).poll(now, desktop_width, desktop_height);
        let events = poll
            .events
            .into_iter()
            .filter_map(|event| match event {
                EngineEvent::Ack { key, stream, ack } => Some(TsmfEvent::Ack {
                    presentation_id: key,
                    stream_id: stream,
                    throttle_duration: ack.throttle_duration,
                    data_len: ack.data_len,
                }),
                EngineEvent::StreamEnded { key, stream } => Some(TsmfEvent::EndOfStream {
                    presentation_id: key,
                    stream_id: stream,
                }),
                EngineEvent::NaturalSize { .. } | EngineEvent::DecoderFailed { .. } => None,
            })
            .collect();
        TsmfPoll {
            updates: poll.updates,
            events,
        }
    }

    /// Returns when [`Self::poll`] is due next.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        lock(&self.engine).next_deadline(now)
    }
}

/// Converts a geometry update to a placement, or `None` when the window was deleted.
///
/// The visible rectangles are relative to the video window, and their union is the visible region ([MS-RDPEV]
/// 2.2.5.5.2), so a window without visible rectangles shows nothing.
///
/// [MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
// UNTESTED: whether the visible rectangles are relative to the window or to its client area was not checked against
// a server; FreeRDP treats them as relative to the window, as this does.
pub fn placement(geometry: &GeometryInfo, visible_rects: &[TsRect]) -> Option<Placement> {
    if geometry.video_window_state.contains(WindowFlags::DELETED) {
        return None;
    }
    let to_i32 = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
    let (left, top) = (to_i32(geometry.left), to_i32(geometry.top));
    let window = Rect {
        left,
        top,
        right: left.saturating_add(to_i32(geometry.width)),
        bottom: top.saturating_add(to_i32(geometry.height)),
    };
    let visible = visible_rects
        .iter()
        .map(|rect| Rect {
            left: left.saturating_add(to_i32(rect.left)),
            top: top.saturating_add(to_i32(rect.top)),
            right: left.saturating_add(to_i32(rect.right)),
            bottom: top.saturating_add(to_i32(rect.bottom)),
        })
        .collect();
    Some(Placement {
        window,
        visible: Some(visible),
    })
}

/// Converts a TSMF sample to an engine packet, on the timeline of the presentation's clock.
///
/// `segment_start` is the playback start offset of the presentation's latest start: a sample with relative timestamps
/// counts from it, while absolute timestamps are already on the clock's timeline ([MS-RDPEV] 2.2.8).
///
/// [MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
pub fn packet(sample: TsMmDataSample, segment_start: MediaTime) -> Packet {
    let extensions = sample.sample_extensions;
    let has_time = !extensions.contains(SampleExtensions::HAS_NO_TIMESTAMPS);
    let base = if extensions.contains(SampleExtensions::RELATIVE_TIMESTAMPS)
        && !extensions.contains(SampleExtensions::ABSOLUTE_TIMESTAMPS)
    {
        segment_start
    } else {
        0
    };
    Packet {
        time: has_time.then(|| base.saturating_add(sample.start_time)),
        duration: has_time.then(|| sample.end_time.saturating_sub(sample.start_time)),
        key_frame: sample.sample_extensions.contains(SampleExtensions::CLEANPOINT),
        data: sample.data,
    }
}

impl MediaHandler for TsmfMediaHandler {
    fn is_format_supported(&mut self, platform: PlatformCookie, media_type: &TsAmMediaType) -> bool {
        let supported =
            platform == PlatformCookie::MF && lock(&self.engine).supports(&TrackFormat::DirectShow(media_type.clone()));
        debug!(?platform, sub_type = %media_type.sub_type, supported, "TSMF format check");
        supported
    }

    fn new_presentation(&mut self, presentation_id: Guid, _platform_cookie: PlatformCookie) -> bool {
        lock(&self.engine).open(presentation_id);
        true
    }

    fn add_stream(&mut self, presentation_id: Guid, stream_id: u32, media_type: &TsAmMediaType) -> bool {
        lock(&self.engine).add_stream(presentation_id, stream_id, TrackFormat::DirectShow(media_type.clone()))
    }

    fn remove_stream(&mut self, presentation_id: Guid, stream_id: u32) {
        lock(&self.engine).remove_stream(presentation_id, stream_id);
    }

    fn shutdown_presentation(&mut self, presentation_id: Guid) {
        self.segment_starts.remove(&presentation_id);
        lock(&self.engine).close(presentation_id);
    }

    fn playback_started(&mut self, presentation_id: Guid, playback_start_offset: u64, is_seek: bool) {
        debug!(%presentation_id, playback_start_offset, is_seek, "TSMF playback started");
        let offset = i64::try_from(playback_start_offset).unwrap_or(i64::MAX);
        // Relative timestamps restart from zero at each start, a seek included.
        self.segment_starts.insert(presentation_id, offset);
        lock(&self.engine).start(presentation_id, Some(offset), Instant::now());
    }

    fn playback_paused(&mut self, presentation_id: Guid) {
        lock(&self.engine).pause(presentation_id, Instant::now());
    }

    fn playback_restarted(&mut self, presentation_id: Guid) {
        lock(&self.engine).start(presentation_id, None, Instant::now());
    }

    fn playback_stopped(&mut self, presentation_id: Guid) {
        let mut engine = lock(&self.engine);
        engine.pause(presentation_id, Instant::now());
        engine.flush(presentation_id, None);
    }

    fn playback_rate_changed(&mut self, presentation_id: Guid, rate: f32) {
        lock(&self.engine).set_rate(presentation_id, f64::from(rate), Instant::now());
    }

    fn sample(&mut self, presentation_id: Guid, stream_id: u32, sample: TsMmDataSample) {
        let ack = SampleAck {
            throttle_duration: sample.throttle_duration,
            data_len: u64::try_from(sample.data.len()).unwrap_or(u64::MAX),
        };
        let segment_start = self.segment_starts.get(&presentation_id).copied().unwrap_or(0);
        lock(&self.engine).push(presentation_id, stream_id, packet(sample, segment_start), Some(ack));
    }

    fn flush(&mut self, presentation_id: Guid, stream_id: u32) {
        lock(&self.engine).flush(presentation_id, Some(stream_id));
    }

    fn end_of_stream(&mut self, presentation_id: Guid, stream_id: u32) {
        lock(&self.engine).end_of_stream(presentation_id, stream_id);
    }

    fn update_geometry(&mut self, presentation_id: Guid, geometry: &GeometryInfo, visible_rects: &[TsRect]) {
        lock(&self.engine).set_placement(presentation_id, placement(geometry, visible_rects));
    }

    fn set_source_video_rect(&mut self, presentation_id: Guid, rect: NormalizedRect) {
        let source = SourceRect {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        };
        lock(&self.engine).set_source_rect(presentation_id, source);
    }

    fn stream_volume(&mut self, presentation_id: Guid, volume: u32, muted: bool) {
        #[expect(clippy::as_conversions, reason = "the volume is clamped to 0..=10000 first")]
        #[expect(clippy::cast_precision_loss, reason = "10000 is exact in f32")]
        let level = volume.min(FULL_VOLUME) as f32 / FULL_VOLUME as f32;
        lock(&self.engine).set_volume(presentation_id, level, muted);
    }
}
