//! Native media playback for TSMF video redirection.

use core::time::Duration;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Instant;

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_mmr::client::{ClientRequest, MmrHandler as _, Outbox, RendererId, StreamKind};
use ironrdp_mmr::frame::FramePrefix;
use ironrdp_mmr::msg::{Control, ControlType, LayerGroupParameters, MmrMessage};
use ironrdp_mmr::remoting::{
    AudioCodec as MmrAudioCodec, AudioDecoderConfig, DecoderBuffer, DemuxerStreamInitializeCallback,
    DemuxerStreamReadUntilCallback, MediaFrame, ReadUntilStatus, Rect as MmrRect, RendererFlushUntil,
    RendererInitialize, RpcMessage, RpcProc, RpcValue, Size, VideoCodec as MmrVideoCodec, VideoDecoderConfig,
};
use ironrdp_mmr::webrtc::{WebRtcControl, WebRtcMethod, WebRtcObjectType};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_rdpev::pdu::{
    AudioSupport, GeometryInfo, Guid, NormalizedRect, PlatformCapability, SampleExtensions, ServerDataMessage,
    ServerPdu, TsAmMediaType, TsMmDataSample, TsRect, WindowFlags,
};
use ironrdp_rdpev::{ClientCapabilities, TsmfClient, TsmfSession};
use ironrdp_rdpev_native::clock::{MediaClock, TICKS_PER_SECOND};
use ironrdp_rdpev_native::engine::{
    AudioCodec, AudioFormat, AudioOutput, AudioOutputFactory, Decoded, Decoder, DecoderBackend, EngineEvent,
    MAX_QUEUED_PACKET_BYTES, MEDIATYPE_AUDIO, MEDIATYPE_VIDEO, MediaEngine, Packet, PcmBlock, SampleAck, TrackFormat,
    TrackKind, VideoCodec, VideoFormat,
};
use ironrdp_rdpev_native::mmr::MAX_PLACEMENTS;
use ironrdp_rdpev_native::picture::{Picture, PixelLayout, Placement, RawPicture, Rect, compose};
use ironrdp_rdpev_native::tsmf::tsmf_handler;
use proptest::prelude::*;

// oracle: spec ITU-R BT.601 (limited range: Y 16 is black and Y 235 white, with neutral chroma at 128)
#[test]
fn limited_range_luma_maps_to_black_and_white() {
    // A 2x2 NV12 picture: the top row black, the bottom row white, chroma neutral.
    let data = [16, 16, 235, 235, 128, 128];
    let picture = RawPicture {
        layout: PixelLayout::Nv12,
        width: 2,
        height: 2,
        stride: 2,
        data: &data,
    };
    let black = [0, 0, 0, 0xFF];
    let white = [0xFF, 0xFF, 0xFF, 0xFF];
    assert_eq!(
        picture.to_rgba().expect("complete picture"),
        [black, black, white, white].concat()
    );
}

// oracle: reference Microsoft Learn "Uncompressed RGB Video Subtypes" (RGB32 stores blue, green, red, unused)
#[test]
fn bgrx_pictures_are_swizzled_to_rgba() {
    let data = [1, 2, 3, 0];
    let picture = RawPicture {
        layout: PixelLayout::Bgrx,
        width: 1,
        height: 1,
        stride: 4,
        data: &data,
    };
    assert_eq!(picture.to_rgba().expect("complete picture"), [3, 2, 1, 0xFF]);
}

/// A 2x2 picture of four distinct colors, red and green on top, blue and white below.
fn quadrants(time: i64) -> Picture {
    Picture {
        time,
        width: 2,
        height: 2,
        rgba: [RED, GREEN, BLUE, WHITE].concat(),
    }
}

const RED: [u8; 4] = [0xFF, 0, 0, 0xFF];
const GREEN: [u8; 4] = [0, 0xFF, 0, 0xFF];
const BLUE: [u8; 4] = [0, 0, 0xFF, 0xFF];
const WHITE: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

// oracle: spec MS-RDPEV §2.2.11 (the video fills the window the geometry gives)
#[test]
fn a_picture_is_scaled_to_fill_its_window() {
    let placement = Placement {
        window: Rect {
            left: 10,
            top: 20,
            right: 14,
            bottom: 24,
        },
        visible: None,
    };
    let updates = compose(&quadrants(0), NormalizedRect::FULL, &placement, 100, 100);
    let rows = [
        [RED, RED, GREEN, GREEN].concat(),
        [RED, RED, GREEN, GREEN].concat(),
        [BLUE, BLUE, WHITE, WHITE].concat(),
        [BLUE, BLUE, WHITE, WHITE].concat(),
    ];
    assert_eq!(updates, [(rect(10, 20, 14, 24), rows.concat())]);
}

// oracle: mutant a picture whose buffer is shorter than its size read past the buffer
#[test]
fn a_picture_shorter_than_its_size_shows_nothing() {
    let mut picture = quadrants(0);
    picture.rgba.truncate(picture.rgba.len() - 4);
    let placement = Placement {
        window: Rect {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
        visible: None,
    };

    assert!(compose(&picture, NormalizedRect::FULL, &placement, 100, 100).is_empty());
}

// oracle: spec MS-RDPEV §2.2.5.5.2 (only the visible rectangles of the video window are drawn)
#[test]
fn a_picture_is_clipped_to_the_visible_rectangles_and_the_desktop() {
    let placement = Placement {
        window: Rect {
            left: 0,
            top: 0,
            right: 2,
            bottom: 2,
        },
        visible: Some(vec![Rect {
            left: 1,
            top: 0,
            right: 5,
            bottom: 1,
        }]),
    };
    // The visible rectangle runs past the window; the desktop is one pixel high.
    let updates = compose(&quadrants(0), NormalizedRect::FULL, &placement, 10, 1);
    assert_eq!(updates, [(rect(1, 0, 2, 1), GREEN.to_vec())]);
}

// oracle: reference FreeRDP channels/tsmf/client (MS-RDPEV §2.2.11 gives the window origin in screen coordinates; the
// visible rectangles are relative to the window)
#[test]
fn visible_rectangles_are_offset_by_the_window_origin() {
    let geometry = GeometryInfo {
        video_window_id: 1,
        video_window_state: WindowFlags::NEW,
        width: 320,
        height: 240,
        left: 100,
        top: 50,
        reserved: 0,
        client_left: 100,
        client_top: 50,
        padding: None,
    };
    let visible = [TsRect {
        top: 10,
        left: 20,
        bottom: 30,
        right: 40,
    }];
    let placement = ironrdp_rdpev_native::tsmf::placement(&geometry, &visible).expect("window exists");
    assert_eq!(
        placement,
        Placement {
            window: Rect {
                left: 100,
                top: 50,
                right: 420,
                bottom: 290,
            },
            visible: Some(vec![Rect {
                left: 120,
                top: 60,
                right: 140,
                bottom: 80,
            }]),
        }
    );
}

// oracle: spec MS-RDPEV §2.2.5.5.2 (the union of the pVisibleRect rectangles is the visible region)
#[test]
fn a_window_without_visible_rectangles_shows_nothing() {
    let geometry = GeometryInfo {
        video_window_id: 1,
        video_window_state: WindowFlags::VISRGN,
        width: 320,
        height: 240,
        left: 0,
        top: 0,
        reserved: 0,
        client_left: 0,
        client_top: 0,
        padding: None,
    };

    let placement = ironrdp_rdpev_native::tsmf::placement(&geometry, &[]).expect("window exists");

    assert_eq!(placement.visible, Some(Vec::new()));
}

// oracle: spec MS-RDPEV §2.2.8 (relative time stamps count from the presentation's start and restart at 0 after a seek; absolute ones come from the reference clock)
#[rstest::rstest]
#[case::relative(SampleExtensions::RELATIVE_TIMESTAMPS, 1_100)]
#[case::absolute(SampleExtensions::ABSOLUTE_TIMESTAMPS, 100)]
#[case::untagged(SampleExtensions(0), 100)]
fn relative_time_stamps_count_from_the_latest_start(#[case] extensions: SampleExtensions, #[case] time: i64) {
    let sample = TsMmDataSample {
        start_time: 100,
        end_time: 150,
        throttle_duration: 0,
        sample_flags: 0,
        sample_extensions: extensions,
        data: Vec::new(),
    };

    let packet = ironrdp_rdpev_native::tsmf::packet(sample, 1_000);

    assert_eq!(packet.time, Some(time));
    assert_eq!(packet.duration, Some(50));
}

// oracle: spec MS-RDPEV §2.2.12 (TS_WNDFLAG_DELETED: the window was destroyed)
#[test]
fn a_deleted_window_hides_the_video() {
    let geometry = GeometryInfo {
        video_window_id: 1,
        video_window_state: WindowFlags::DELETED,
        width: 320,
        height: 240,
        left: 0,
        top: 0,
        reserved: 0,
        client_left: 0,
        client_top: 0,
        padding: None,
    };
    assert_eq!(ironrdp_rdpev_native::tsmf::placement(&geometry, &[]), None);
}

// oracle: spec MS-RDPEV §2.2.8 (sample times are in 100-nanosecond units; the rate scales playback)
#[test]
fn the_clock_advances_in_100_ns_units_at_the_playback_rate() {
    let start = Instant::now();
    let mut clock = MediaClock::new();
    clock.start(Some(5 * TICKS_PER_SECOND), start);
    assert_eq!(clock.time(start + Duration::from_secs(1)), 6 * TICKS_PER_SECOND);

    clock.set_rate(2.0, start + Duration::from_secs(1));
    assert_eq!(clock.time(start + Duration::from_secs(2)), 8 * TICKS_PER_SECOND);

    clock.pause(start + Duration::from_secs(2));
    assert_eq!(clock.time(start + Duration::from_secs(10)), 8 * TICKS_PER_SECOND);
}

/// Decodes every packet to a 2x2 picture filled with the packet's four bytes.
struct SolidDecoder;

impl Decoder for SolidDecoder {
    fn decode(&mut self, packet: &Packet, out: &mut Vec<Decoded>) {
        out.push(Decoded::Picture(Picture {
            time: packet.time.unwrap_or(0),
            width: 2,
            height: 2,
            rgba: packet.data.repeat(4),
        }));
    }

    fn flush(&mut self) {}
}

/// Plays a sample's bytes as interleaved signed 16-bit little-endian mono samples at 48 kHz.
struct PcmDecoder;

impl Decoder for PcmDecoder {
    fn decode(&mut self, packet: &Packet, out: &mut Vec<Decoded>) {
        out.push(Decoded::Audio(PcmBlock {
            time: packet.time,
            sample_rate: 48_000,
            channels: 1,
            samples: packet
                .data
                .chunks_exact(2)
                .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
                .collect(),
        }));
    }

    fn flush(&mut self) {}
}

/// Decodes video samples into solid pictures and audio samples as PCM.
struct SolidBackend;

impl DecoderBackend for SolidBackend {
    fn supports(&self, format: &TrackFormat) -> bool {
        format.kind().is_some()
    }

    fn create(&self, format: &TrackFormat) -> Option<Box<dyn Decoder>> {
        match format.kind()? {
            TrackKind::Video => Some(Box::new(SolidDecoder)),
            TrackKind::Audio => Some(Box::new(PcmDecoder)),
        }
    }
}

/// A DirectShow media type of the major type `major`, with no format block.
fn media_type(major: Guid) -> TsAmMediaType {
    TsAmMediaType {
        major_type: major,
        sub_type: Guid([0; 16]),
        fixed_size_samples: 0,
        temporal_compression: 0,
        sample_size: 0,
        format_type: Guid([0; 16]),
        format: Vec::new(),
    }
}

fn video_format() -> TrackFormat {
    TrackFormat::DirectShow(media_type(MEDIATYPE_VIDEO))
}

fn audio_format() -> TrackFormat {
    TrackFormat::DirectShow(media_type(MEDIATYPE_AUDIO))
}

struct SilentOutput;

impl AudioOutput for SilentOutput {
    fn play(&mut self, _block: &PcmBlock) {}

    fn set_volume(&mut self, _volume: f32) {}

    fn flush(&mut self) {}
}

const PRESENTATION: Guid = Guid([1; 16]);
const VIDEO: u32 = 7;

fn video_engine() -> MediaEngine<Guid> {
    let audio: AudioOutputFactory = Arc::new(|| -> Box<dyn AudioOutput> { Box::new(SilentOutput) });
    let mut engine = MediaEngine::new(Arc::new(SolidBackend))
        .with_audio(audio)
        .with_inline_decoding();
    engine.open(PRESENTATION);
    assert!(engine.add_stream(PRESENTATION, VIDEO, video_format()));
    engine.set_placement(
        PRESENTATION,
        Some(Placement {
            window: Rect {
                left: 0,
                top: 0,
                right: 1,
                bottom: 1,
            },
            visible: None,
        }),
    );
    engine
}

fn frame(seconds: i64, color: [u8; 4], ack: Option<SampleAck>) -> (Packet, Option<SampleAck>) {
    (
        Packet {
            time: Some(seconds * TICKS_PER_SECOND),
            duration: Some(TICKS_PER_SECOND),
            key_frame: true,
            data: color.to_vec(),
        },
        ack,
    )
}

fn shown(updates: &[(ExclusiveRectangle, Vec<u8>)]) -> Option<&[u8]> {
    updates.last().map(|(_, data)| data.as_slice())
}

// oracle: spec MS-RDPEV §2.2.8 (a sample is presented at its start time)
#[test]
fn a_picture_shows_at_its_presentation_time() {
    let start = Instant::now();
    let mut engine = video_engine();
    for (packet, ack) in [frame(0, RED, None), frame(1, GREEN, None)] {
        engine.push(PRESENTATION, VIDEO, packet, ack);
    }
    engine.start(PRESENTATION, Some(0), start);

    assert_eq!(shown(&engine.poll(start, 10, 10).updates), Some(RED.as_slice()));
    assert_eq!(
        shown(&engine.poll(start + Duration::from_millis(500), 10, 10).updates),
        None
    );
    assert_eq!(
        shown(&engine.poll(start + Duration::from_secs(1), 10, 10).updates),
        Some(GREEN.as_slice())
    );
}

// oracle: spec MS-RDPEV §2.2.4.1 (the client acknowledges each sample with PLAYBACK_ACK)
#[test]
fn every_sample_is_acknowledged_once() {
    let start = Instant::now();
    let mut engine = video_engine();
    let acks = [10, 20, 30].map(|data_len| SampleAck {
        throttle_duration: 1,
        data_len,
    });
    for (seconds, ack) in [0, 2, 4].into_iter().zip(acks) {
        let (packet, ack) = frame(seconds, RED, Some(ack));
        engine.push(PRESENTATION, VIDEO, packet, ack);
    }
    engine.start(PRESENTATION, Some(0), start);

    let mut reported = Vec::new();
    for second in 0..=6 {
        for event in engine.poll(start + Duration::from_secs(second), 10, 10).events {
            if let EngineEvent::Ack { key, stream, ack } = event {
                assert_eq!((key, stream), (PRESENTATION, VIDEO));
                reported.push(ack);
            }
        }
    }
    assert_eq!(reported, acks);
}

// oracle: spec MS-RDPEV §2.2.14 (TSMM_CLIENT_EVENT_ENDOFSTREAM once the stream finished playing)
#[test]
fn the_end_of_a_stream_is_reported_once_its_last_sample_played() {
    let start = Instant::now();
    let mut engine = video_engine();
    let (packet, ack) = frame(0, RED, None);
    engine.push(PRESENTATION, VIDEO, packet, ack);
    engine.end_of_stream(PRESENTATION, VIDEO);
    engine.start(PRESENTATION, Some(0), start);

    let ended = |events: Vec<EngineEvent<Guid>>| {
        events
            .iter()
            .filter(|event| matches!(event, EngineEvent::StreamEnded { .. }))
            .count()
    };
    assert_eq!(ended(engine.poll(start, 10, 10).events), 0);
    assert_eq!(ended(engine.poll(start + Duration::from_secs(1), 10, 10).events), 1);
    assert_eq!(ended(engine.poll(start + Duration::from_secs(2), 10, 10).events), 0);
}

// oracle: mutant a sample dropped for overflowing the queue still pushing back the end of its stream
#[test]
fn a_dropped_sample_does_not_delay_the_end_of_its_stream() {
    let start = Instant::now();
    let mut engine = video_engine();
    let (packet, ack) = frame(0, RED, None);
    engine.push(PRESENTATION, VIDEO, packet, ack);
    let (mut late, ack) = frame(30, RED, None);
    late.data = vec![0; MAX_QUEUED_PACKET_BYTES + 1];
    engine.push(PRESENTATION, VIDEO, late, ack);
    engine.end_of_stream(PRESENTATION, VIDEO);
    engine.start(PRESENTATION, Some(0), start);

    let ended = engine
        .poll(start + Duration::from_secs(1), 10, 10)
        .events
        .iter()
        .any(|event| matches!(event, EngineEvent::StreamEnded { .. }));

    assert!(ended);
}

/// Decodes nothing.
struct NoDecoders;

impl DecoderBackend for NoDecoders {
    fn supports(&self, _format: &TrackFormat) -> bool {
        false
    }

    fn create(&self, _format: &TrackFormat) -> Option<Box<dyn Decoder>> {
        None
    }
}

// oracle: spec MS-RDPEV §2.2.14 (the client events are end of stream, stop completed, start completed and monitor changed, so a size change or a decoder failure has none)
#[test]
fn engine_events_without_a_tsmf_message_queue_nothing() {
    const CONTROL_CHANNEL: u32 = 3;
    let (handler, player) = tsmf_handler(MediaEngine::new(Arc::new(NoDecoders)));
    let session = TsmfSession::new(
        Box::new(handler),
        ClientCapabilities::new(PlatformCapability::MF, AudioSupport::NO_DEVICE),
    );
    // The presentation's control channel, which carries the notifications of streams without a channel.
    let mut control = TsmfClient::new(session.clone());
    control.start(CONTROL_CHANNEL).unwrap();
    let bind = ServerPdu::ServerData {
        message_id: 0,
        message: ServerDataMessage::SetChannelParams {
            presentation_id: PRESENTATION,
            stream_id: 0,
        },
    };
    control.process(CONTROL_CHANNEL, &encode_vec(&bind).unwrap()).unwrap();

    let queued = ironrdp_client::__test_queue_tsmf_events(
        session.clone(),
        player.clone(),
        vec![
            EngineEvent::NaturalSize {
                key: PRESENTATION,
                width: 640,
                height: 480,
            },
            EngineEvent::DecoderFailed {
                key: PRESENTATION,
                stream: VIDEO,
            },
        ],
    );
    assert!(queued.is_empty());

    // The presentation can be notified: the end of a stream is.
    let queued = ironrdp_client::__test_queue_tsmf_events(
        session,
        player,
        vec![EngineEvent::StreamEnded {
            key: PRESENTATION,
            stream: VIDEO,
        }],
    );
    assert!(!queued.is_empty());
}

/// How long a test waits for a media worker thread.
const WORKER_WAIT: Duration = Duration::from_secs(10);

fn full_window() -> Option<Placement> {
    Some(Placement {
        window: Rect {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        },
        visible: None,
    })
}

fn threaded_video_engine(backend: Arc<dyn DecoderBackend>) -> MediaEngine<Guid> {
    let audio: AudioOutputFactory = Arc::new(|| -> Box<dyn AudioOutput> { Box::new(SilentOutput) });
    let mut engine = MediaEngine::new(backend).with_audio(audio);
    engine.open(PRESENTATION);
    assert!(engine.add_stream(PRESENTATION, VIDEO, video_format()));
    engine.set_placement(PRESENTATION, full_window());
    engine
}

/// Polls until `found` returns something, or panics after [`WORKER_WAIT`].
fn poll_until<T>(
    engine: &mut MediaEngine<Guid>,
    now: Instant,
    mut found: impl FnMut(&ironrdp_rdpev_native::engine::EnginePoll<Guid>) -> Option<T>,
) -> T {
    let deadline = Instant::now() + WORKER_WAIT;
    loop {
        if let Some(value) = found(&engine.poll(now, 10, 10)) {
            return value;
        }
        assert!(Instant::now() < deadline, "the worker did not get there in time");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A [`SolidDecoder`] that reports each sample it starts on, then waits to be released before decoding it.
struct GatedDecoder {
    entered: mpsc::Sender<()>,
    release: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl Decoder for GatedDecoder {
    fn decode(&mut self, packet: &Packet, out: &mut Vec<Decoded>) {
        let _ = self.entered.send(());
        let _ = self.release.lock().unwrap().recv_timeout(WORKER_WAIT);
        SolidDecoder.decode(packet, out);
    }

    fn flush(&mut self) {}
}

struct GatedBackend {
    entered: mpsc::Sender<()>,
    release: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl DecoderBackend for GatedBackend {
    fn supports(&self, format: &TrackFormat) -> bool {
        format.kind() == Some(TrackKind::Video)
    }

    fn create(&self, _format: &TrackFormat) -> Option<Box<dyn Decoder>> {
        Some(Box::new(GatedDecoder {
            entered: self.entered.clone(),
            release: Arc::clone(&self.release),
        }))
    }
}

/// A threaded engine whose decoder the test holds, with the receiver of its starts and the sender that releases it.
fn gated_engine() -> (MediaEngine<Guid>, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, started) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let backend = GatedBackend {
        entered,
        release: Arc::new(Mutex::new(released)),
    };
    (threaded_video_engine(Arc::new(backend)), started, release)
}

// oracle: mutant a picture decoded from a sample pushed before a flush published once the flush cleared the queue, which shows a frame from before a seek
#[test]
fn a_picture_decoded_across_a_flush_is_not_shown() {
    let (mut engine, started, release) = gated_engine();
    let (packet, _) = frame(0, RED, None);
    engine.push(PRESENTATION, VIDEO, packet, None);
    started.recv_timeout(WORKER_WAIT).expect("decoding the first sample");

    engine.flush(PRESENTATION, Some(VIDEO));
    release.send(()).unwrap();
    let (packet, _) = frame(0, GREEN, None);
    engine.push(PRESENTATION, VIDEO, packet, None);
    started.recv_timeout(WORKER_WAIT).expect("decoding the second sample");
    release.send(()).unwrap();

    // The clock is paused, so the first queued picture is the one shown.
    let shown_first = poll_until(&mut engine, Instant::now(), |poll| {
        shown(&poll.updates).map(<[u8]>::to_vec)
    });
    assert_eq!(shown_first, GREEN);
}

/// A [`GatedDecoder`] that reports when it is dropped, which its worker does once it handled every command it got.
struct DropReportingDecoder {
    gated: GatedDecoder,
    dropped: mpsc::Sender<()>,
}

impl Decoder for DropReportingDecoder {
    fn decode(&mut self, packet: &Packet, out: &mut Vec<Decoded>) {
        self.gated.decode(packet, out);
    }

    fn flush(&mut self) {}
}

impl Drop for DropReportingDecoder {
    fn drop(&mut self) {
        let _ = self.dropped.send(());
    }
}

/// Creates the decoder it was given for the first stream, and a [`SolidDecoder`] for the streams after it.
struct FirstDecoderBackend(Mutex<Option<Box<dyn Decoder>>>);

impl DecoderBackend for FirstDecoderBackend {
    fn supports(&self, format: &TrackFormat) -> bool {
        format.kind() == Some(TrackKind::Video)
    }

    fn create(&self, _format: &TrackFormat) -> Option<Box<dyn Decoder>> {
        Some(self.0.lock().unwrap().take().unwrap_or_else(|| Box::new(SolidDecoder)))
    }
}

// oracle: mutant a picture the worker of a removed video stream decodes afterwards published, which shows it before the pictures of the stream added in its place
#[test]
fn a_picture_decoded_after_its_stream_was_removed_is_not_shown() {
    let (entered, started) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (dropped, worker_ended) = mpsc::channel();
    let first = DropReportingDecoder {
        gated: GatedDecoder {
            entered,
            release: Arc::new(Mutex::new(released)),
        },
        dropped,
    };
    let mut engine = threaded_video_engine(Arc::new(FirstDecoderBackend(Mutex::new(Some(Box::new(first))))));
    let (packet, _) = frame(0, RED, None);
    engine.push(PRESENTATION, VIDEO, packet, None);
    started.recv_timeout(WORKER_WAIT).expect("decoding the first sample");

    engine.remove_stream(PRESENTATION, VIDEO);
    release.send(()).unwrap();
    worker_ended
        .recv_timeout(WORKER_WAIT)
        .expect("the removed stream's worker ended");
    assert!(engine.add_stream(PRESENTATION, VIDEO, video_format()));
    let (packet, _) = frame(0, GREEN, None);
    engine.push(PRESENTATION, VIDEO, packet, None);

    // The clock is paused, so the first queued picture is the one shown.
    let shown_first = poll_until(&mut engine, Instant::now(), |poll| {
        shown(&poll.updates).map(<[u8]>::to_vec)
    });
    assert_eq!(shown_first, GREEN);
}

/// Decodes H.264 with a [`GatedDecoder`], and any other video codec at once, reporting each sample it decodes.
struct SwitchingBackend {
    gated: GatedBackend,
    decoded: mpsc::Sender<()>,
}

/// A [`SolidDecoder`] that reports each sample it decoded.
struct ReportingDecoder {
    decoded: mpsc::Sender<()>,
}

impl Decoder for ReportingDecoder {
    fn decode(&mut self, packet: &Packet, out: &mut Vec<Decoded>) {
        SolidDecoder.decode(packet, out);
        let _ = self.decoded.send(());
    }

    fn flush(&mut self) {}
}

impl DecoderBackend for SwitchingBackend {
    fn supports(&self, format: &TrackFormat) -> bool {
        format.kind() == Some(TrackKind::Video)
    }

    fn create(&self, format: &TrackFormat) -> Option<Box<dyn Decoder>> {
        match format {
            TrackFormat::Video(VideoFormat {
                codec: VideoCodec::H264,
                ..
            }) => self.gated.create(format),
            _ => Some(Box::new(ReportingDecoder {
                decoded: self.decoded.clone(),
            })),
        }
    }
}

fn browser_video(codec: VideoCodec) -> TrackFormat {
    TrackFormat::Video(VideoFormat {
        codec,
        width: 2,
        height: 2,
        extra_data: Vec::new(),
    })
}

// oracle: reference Chromium media/filters/decoder_stream.cc (on kConfigChanged the old decoder is drained with an end of stream buffer, and its frames are output, before the decoder is reinitialized)
#[test]
fn pictures_from_before_a_format_change_show_before_the_ones_after_it() {
    let (entered, started) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (decoded, decoded_new) = mpsc::channel();
    let backend = SwitchingBackend {
        gated: GatedBackend {
            entered,
            release: Arc::new(Mutex::new(released)),
        },
        decoded,
    };
    let mut engine = MediaEngine::new(Arc::new(backend));
    engine.open(PRESENTATION);
    assert!(engine.add_stream(PRESENTATION, VIDEO, browser_video(VideoCodec::H264)));
    engine.set_placement(PRESENTATION, full_window());
    let (packet, _) = frame(0, RED, None);
    engine.push(PRESENTATION, VIDEO, packet, None);
    started.recv_timeout(WORKER_WAIT).expect("decoding the first sample");

    assert!(engine.reconfigure_stream(PRESENTATION, VIDEO, browser_video(VideoCodec::Vp9)));
    let (packet, _) = frame(1, GREEN, None);
    engine.push(PRESENTATION, VIDEO, packet, None);
    // Gives a decoder of the new format the time to overtake the old one, which it must not.
    let _ = decoded_new.recv_timeout(Duration::from_millis(200));
    release.send(()).unwrap();

    // The clock is paused, so the first queued picture is the one shown.
    let shown_first = poll_until(&mut engine, Instant::now(), |poll| {
        shown(&poll.updates).map(<[u8]>::to_vec)
    });
    assert_eq!(shown_first, RED);
}

// oracle: spec MS-RDPEV §3.3.5.2.2 (TSMM_CLIENT_EVENT_ENDOFSTREAM once the stream processes the end of stream marker in its sample queue)
#[test]
fn the_end_of_a_stream_waits_for_its_decoder() {
    let start = Instant::now();
    let (mut engine, started, release) = gated_engine();
    let (packet, _) = frame(0, RED, None);
    engine.push(PRESENTATION, VIDEO, packet, None);
    engine.end_of_stream(PRESENTATION, VIDEO);
    engine.start(PRESENTATION, Some(0), start);
    started.recv_timeout(WORKER_WAIT).expect("decoding the sample");
    let ended = |poll: &ironrdp_rdpev_native::engine::EnginePoll<Guid>| {
        poll.events
            .iter()
            .any(|event| matches!(event, EngineEvent::StreamEnded { .. }))
            .then_some(())
    };

    // The sample's time passed, but the decoder still holds it.
    assert_eq!(ended(&engine.poll(start + Duration::from_secs(2), 10, 10)), None);

    release.send(()).unwrap();
    poll_until(&mut engine, start + Duration::from_secs(2), ended);
}

// oracle: mutant the opening pictures of a preroll dropped to make room for later ones, or samples acknowledged before the worker took them
#[test]
fn a_preroll_keeps_its_first_pictures_and_holds_back_the_rest() {
    const FRAMES: u8 = 60;
    let mut engine = threaded_video_engine(Arc::new(SolidBackend));
    let ack = SampleAck {
        throttle_duration: 1,
        data_len: 4,
    };
    for index in 0..FRAMES {
        let packet = Packet {
            time: Some(i64::from(index) * TICKS_PER_SECOND / i64::from(FRAMES)),
            duration: Some(TICKS_PER_SECOND / i64::from(FRAMES)),
            key_frame: true,
            data: vec![index, 0, 0, 0xFF],
        };
        engine.push(PRESENTATION, VIDEO, packet, Some(ack));
    }

    // Every sample is due within the acknowledgment lead, so the acknowledgments count the samples the worker took:
    // the paused clock shows the first picture, and 32 more wait in the queue.
    let now = Instant::now();
    let mut acknowledged = 0;
    let mut first_shown = None;
    let mut count = |poll: &ironrdp_rdpev_native::engine::EnginePoll<Guid>| {
        acknowledged += poll
            .events
            .iter()
            .filter(|event| matches!(event, EngineEvent::Ack { .. }))
            .count();
        if first_shown.is_none() {
            first_shown = shown(&poll.updates).map(<[u8]>::to_vec);
        }
        (33 <= acknowledged).then_some(())
    };
    poll_until(&mut engine, now, &mut count);
    thread::sleep(Duration::from_millis(100));
    let _ = count(&engine.poll(now, 10, 10));

    assert_eq!(acknowledged, 33, "the worker decoded past the queue");
    assert_eq!(first_shown, Some(vec![0, 0, 0, 0xFF]));
}

// oracle: mutant compressed samples queued past the limit, or a video stream decoding a sample that depends on a dropped one
#[test]
fn a_sample_past_the_queue_limit_is_dropped_until_the_next_key_frame() {
    let start = Instant::now();
    let mut engine = video_engine();
    engine.start(PRESENTATION, Some(0), start);
    let ack = |data_len| {
        Some(SampleAck {
            throttle_duration: 1,
            data_len,
        })
    };
    let later = |key_frame, data: Vec<u8>| Packet {
        time: Some(100 * TICKS_PER_SECOND),
        duration: Some(TICKS_PER_SECOND),
        key_frame,
        data,
    };
    let acked = |engine: &mut MediaEngine<Guid>| {
        engine
            .poll(start, 10, 10)
            .events
            .into_iter()
            .filter_map(|event| match event {
                EngineEvent::Ack { ack, .. } => Some(ack.data_len),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    engine.push(
        PRESENTATION,
        VIDEO,
        later(true, vec![0; MAX_QUEUED_PACKET_BYTES + 1]),
        ack(1),
    );
    engine.push(PRESENTATION, VIDEO, later(false, RED.to_vec()), ack(2));
    engine.push(PRESENTATION, VIDEO, later(true, GREEN.to_vec()), ack(3));

    // The dropped samples are acknowledged now; the key frame waits for its time.
    assert_eq!(acked(&mut engine), [1, 2]);
}

/// Records the audio it is given.
struct RecordingOutput(Arc<Mutex<Vec<PcmBlock>>>);

impl AudioOutput for RecordingOutput {
    fn play(&mut self, block: &PcmBlock) {
        self.0.lock().unwrap().push(block.clone());
    }

    fn set_volume(&mut self, _volume: f32) {}

    fn flush(&mut self) {}
}

// oracle: mutant audio played at its own speed while the clock runs at another rate, which drifts from the video
#[rstest::rstest]
#[case::normal(1.0, 1)]
#[case::double(2.0, 0)]
fn audio_plays_only_at_the_normal_rate(#[case] rate: f64, #[case] blocks: usize) {
    const AUDIO: u32 = 3;
    let start = Instant::now();
    let played = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&played);
    let audio: AudioOutputFactory =
        Arc::new(move || -> Box<dyn AudioOutput> { Box::new(RecordingOutput(Arc::clone(&recorded))) });
    let mut engine = MediaEngine::new(Arc::new(SolidBackend))
        .with_audio(audio)
        .with_inline_decoding();
    engine.open(PRESENTATION);
    assert!(engine.add_stream(PRESENTATION, AUDIO, audio_format()));
    engine.start(PRESENTATION, Some(0), start);
    engine.set_rate(PRESENTATION, rate, start);

    let packet = Packet {
        time: Some(0),
        duration: Some(TICKS_PER_SECOND / 100),
        key_frame: true,
        data: vec![0; 960],
    };
    engine.push(PRESENTATION, AUDIO, packet, None);
    engine.poll(start, 10, 10);

    assert_eq!(played.lock().unwrap().len(), blocks);
}

// oracle: spec MS-RDPEV §2.2.15 (MMREDIR_CAPABILITY_AUDIO_NO_DEVICE: audio playback is not supported)
#[test]
fn an_engine_without_audio_refuses_audio_streams() {
    let mut engine = MediaEngine::new(Arc::new(SolidBackend));
    engine.open(PRESENTATION);

    assert!(!engine.supports(&audio_format()));
    assert!(!engine.add_stream(PRESENTATION, 3, audio_format()));
    assert!(engine.add_stream(PRESENTATION, VIDEO, video_format()));
}

// oracle: reference Chromium media/base/renderer_client.h (OnVideoNaturalSizeChange is called when the natural size changes)
#[test]
fn the_picture_size_is_reported_when_it_becomes_known() {
    let start = Instant::now();
    let mut engine = video_engine();
    for (packet, ack) in [frame(0, RED, None), frame(1, GREEN, None)] {
        engine.push(PRESENTATION, VIDEO, packet, ack);
    }
    engine.start(PRESENTATION, Some(0), start);

    let mut sizes = Vec::new();
    for second in 0..=2 {
        for event in engine.poll(start + Duration::from_secs(second), 10, 10).events {
            if let EngineEvent::NaturalSize { key, width, height } = event {
                sizes.push((key, width, height));
            }
        }
    }

    // Both pictures are 2x2, so the second one changes nothing.
    assert_eq!(sizes, [(PRESENTATION, 2, 2)]);
}

/// Claims to decode video, but cannot create a decoder.
struct FailingBackend;

impl DecoderBackend for FailingBackend {
    fn supports(&self, format: &TrackFormat) -> bool {
        format.kind() == Some(TrackKind::Video)
    }

    fn create(&self, _format: &TrackFormat) -> Option<Box<dyn Decoder>> {
        None
    }
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Playback (on a failure, the client reports an error)
#[test]
fn a_decoder_that_cannot_be_created_is_reported_once() {
    let start = Instant::now();
    let mut engine = MediaEngine::new(Arc::new(FailingBackend)).with_inline_decoding();
    engine.open(PRESENTATION);
    assert!(engine.add_stream(PRESENTATION, VIDEO, video_format()));
    for (packet, ack) in [frame(0, RED, None), frame(1, GREEN, None)] {
        engine.push(PRESENTATION, VIDEO, packet, ack);
    }
    engine.start(PRESENTATION, Some(0), start);

    let failures = (0..=2)
        .flat_map(|second| engine.poll(start + Duration::from_secs(second), 10, 10).events)
        .filter(|event| matches!(event, EngineEvent::DecoderFailed { .. }))
        .count();

    // oracle: mutant a decoder failure reported again by every poll
    assert_eq!(failures, 1);
}

/// Decodes browser H.264 video into solid pictures, and nothing else.
struct H264Backend;

impl DecoderBackend for H264Backend {
    fn supports(&self, format: &TrackFormat) -> bool {
        matches!(
            format,
            TrackFormat::Video(VideoFormat {
                codec: VideoCodec::H264,
                ..
            })
        )
    }

    fn create(&self, format: &TrackFormat) -> Option<Box<dyn Decoder>> {
        let decoder: Box<dyn Decoder> = Box::new(SolidDecoder);
        self.supports(format).then_some(decoder)
    }
}

// oracle: reference Chromium media/base/sample_format.h (kSampleFormatS16: interleaved signed 16-bit samples)
#[test]
fn signed_16_bit_pcm_plays_without_a_backend_decoder() {
    let start = Instant::now();
    let played = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&played);
    let audio: AudioOutputFactory =
        Arc::new(move || -> Box<dyn AudioOutput> { Box::new(RecordingOutput(Arc::clone(&recorded))) });
    let mut engine = MediaEngine::new(Arc::new(H264Backend))
        .with_audio(audio)
        .with_inline_decoding();
    engine.open(PRESENTATION);
    let pcm = TrackFormat::Audio(AudioFormat {
        codec: AudioCodec::PcmS16,
        sample_rate: 44_100,
        channels: 2,
        extra_data: Vec::new(),
    });
    assert!(engine.add_stream(PRESENTATION, 3, pcm));
    engine.start(PRESENTATION, Some(0), start);

    let packet = Packet {
        time: Some(0),
        duration: Some(TICKS_PER_SECOND / 100),
        key_frame: true,
        data: vec![0x01, 0x00, 0xFF, 0xFF],
    };
    engine.push(PRESENTATION, 3, packet, None);
    engine.poll(start, 10, 10);

    assert_eq!(
        *played.lock().unwrap(),
        [PcmBlock {
            time: Some(0),
            sample_rate: 44_100,
            channels: 2,
            samples: vec![1, -1],
        }]
    );
}

// oracle: reference Chromium media/base/sample_format.h (kSampleFormatS16 = 2) and media/base/channel_layout.h
// (CHANNEL_LAYOUT_MONO = 2, CHANNEL_LAYOUT_5_1 = 10)
#[test]
fn browser_audio_configurations_map_to_engine_formats() {
    let pcm = AudioDecoderConfig {
        codec: Some(MmrAudioCodec::PCM),
        sample_format: Some(2),
        channel_layout: Some(2),
        samples_per_second: Some(44_100),
        ..AudioDecoderConfig::default()
    };
    assert_eq!(
        ironrdp_rdpev_native::mmr::audio_format(&pcm),
        Some(TrackFormat::Audio(AudioFormat {
            codec: AudioCodec::PcmS16,
            sample_rate: 44_100,
            channels: 1,
            extra_data: Vec::new(),
        }))
    );

    let aac = AudioDecoderConfig {
        codec: Some(MmrAudioCodec::AAC),
        channel_layout: Some(10),
        samples_per_second: Some(48_000),
        extra_data: Some(vec![0x11, 0x90]),
        ..AudioDecoderConfig::default()
    };
    assert_eq!(
        ironrdp_rdpev_native::mmr::audio_format(&aac),
        Some(TrackFormat::Audio(AudioFormat {
            codec: AudioCodec::Aac,
            sample_rate: 48_000,
            channels: 6,
            extra_data: vec![0x11, 0x90],
        }))
    );
}

// oracle: reference Chromium media/base/video_decoder_config.h (the coded size is the size of the decoded frames)
#[test]
fn browser_video_configurations_map_to_engine_formats() {
    let config = VideoDecoderConfig {
        codec: Some(MmrVideoCodec::H264),
        coded_size: Some(Size {
            width: Some(1920),
            height: Some(1088),
        }),
        natural_size: Some(Size {
            width: Some(1920),
            height: Some(1080),
        }),
        extra_data: Some(vec![1, 0x64]),
        ..VideoDecoderConfig::default()
    };
    assert_eq!(
        ironrdp_rdpev_native::mmr::video_format(&config),
        Some(TrackFormat::Video(VideoFormat {
            codec: VideoCodec::H264,
            width: 1920,
            height: 1088,
            extra_data: vec![1, 0x64],
        }))
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §MsRdcCapabilities (the capabilities list the codecs the platform decodes)
#[rstest::rstest]
#[case::with_audio(true, &[MmrAudioCodec::PCM])]
#[case::without_audio(false, &[])]
fn capabilities_list_the_codecs_the_engine_plays(#[case] with_audio: bool, #[case] audio_codecs: &[MmrAudioCodec]) {
    let engine = MediaEngine::new(Arc::new(H264Backend));
    let engine = if with_audio {
        engine.with_audio(Arc::new(|| -> Box<dyn AudioOutput> { Box::new(SilentOutput) }))
    } else {
        engine
    };
    let (mut handler, _player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));

    let capabilities = handler.sink_init(None, None);

    assert_eq!(capabilities.audio_codecs, audio_codecs);
    assert_eq!(capabilities.video_codecs, [MmrVideoCodec::H264]);
}

/// An [`H264Backend`] that counts the format checks it is asked for.
struct CountingBackend {
    checks: Arc<Mutex<usize>>,
}

impl DecoderBackend for CountingBackend {
    fn supports(&self, format: &TrackFormat) -> bool {
        *self.checks.lock().unwrap() += 1;
        H264Backend.supports(format)
    }

    fn supports_all(&self, formats: &[TrackFormat]) -> Vec<bool> {
        *self.checks.lock().unwrap() += 1;
        formats.iter().map(|format| H264Backend.supports(format)).collect()
    }

    fn create(&self, format: &TrackFormat) -> Option<Box<dyn Decoder>> {
        H264Backend.create(format)
    }
}

// oracle: mutant codecs checked again at each SINK_INIT, or checked with the backend one format at a time
#[test]
fn the_codecs_are_checked_once_for_every_session_start() {
    let checks = Arc::new(Mutex::new(0));
    let engine = MediaEngine::new(Arc::new(CountingBackend {
        checks: Arc::clone(&checks),
    }));
    let (mut handler, _player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));

    let first = handler.sink_init(None, None);
    let second = handler.sink_init(None, None);

    assert_eq!(*checks.lock().unwrap(), 1);
    assert_eq!(first.video_codecs, [MmrVideoCodec::H264]);
    assert_eq!(second.video_codecs, first.video_codecs);
}

// oracle: mutant codecs checked again for each opening of the channel
#[test]
fn the_codecs_are_checked_once_for_every_opening_of_the_channel() {
    let checks = Arc::new(Mutex::new(0));
    let backend: Arc<dyn DecoderBackend> = Arc::new(CountingBackend {
        checks: Arc::clone(&checks),
    });
    let handlers = ironrdp_rdpev_native::mmr::MmrHandlers::new(("IronRDP".to_owned(), "1.0".to_owned()), move || {
        MediaEngine::new(Arc::clone(&backend))
    });
    let (mut first_opening, mut second_opening) = (handlers.handler().0, handlers.handler().0);

    let first = first_opening.sink_init(None, None);
    let second = second_opening.sink_init(None, None);

    assert_eq!(*checks.lock().unwrap(), 1);
    assert_eq!(first.video_codecs, [MmrVideoCodec::H264]);
    assert_eq!(second.video_codecs, first.video_codecs);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Playback (RPC_R_STARTPLAYINGFROM carries the start time and RPC_RC_ONTIMEUPDATE the position, both in microseconds)
#[test]
fn playback_started_from_a_time_reports_positions_from_that_time() {
    const RENDERER: RendererId = RendererId {
        source_id: 7,
        handle: 5,
    };
    let engine = MediaEngine::new(Arc::new(H264Backend)).with_inline_decoding();
    let (mut handler, player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));
    let mut out = Outbox::default();
    let video = VideoDecoderConfig {
        codec: Some(MmrVideoCodec::H264),
        coded_size: Some(Size {
            width: Some(2),
            height: Some(2),
        }),
        ..VideoDecoderConfig::default()
    };
    handler.renderer_created(RENDERER);
    assert!(handler.initialize_renderer(RENDERER, None, Some(&video), &mut out));

    handler.set_playback_rate(RENDERER, 1.0, &mut out);
    let started = Instant::now();
    handler.start_playing_from(RENDERER, Some(2_000_000), &mut out);
    let polled = Instant::now();
    let poll = player.poll(polled, 10, 10);

    let position = poll.requests.iter().find_map(|request| match request {
        ClientRequest::TimeUpdate { time_usec, .. } => Some(*time_usec),
        _ => None,
    });
    // The clock starts between `started` and `polled`, so it ran for at most the time between them.
    let elapsed = i64::try_from((polled - started).as_micros()).unwrap();
    assert!(
        position.is_some_and(|time_usec| 2_000_000 <= time_usec && time_usec <= 2_000_000 + elapsed),
        "{position:?} after {elapsed} us"
    );
}

/// A 2x2 browser H.264 configuration, which [`H264Backend`] decodes.
fn h264_config() -> VideoDecoderConfig {
    VideoDecoderConfig {
        codec: Some(MmrVideoCodec::H264),
        coded_size: Some(Size {
            width: Some(2),
            height: Some(2),
        }),
        ..VideoDecoderConfig::default()
    }
}

/// A multimedia redirection handler on an inline [`H264Backend`] engine, with a video renderer for each of
/// `renderers` that holds one key frame of its color at time 0.
fn mmr_video_renderers(
    renderers: &[(RendererId, [u8; 4])],
) -> (
    ironrdp_rdpev_native::mmr::MmrMediaHandler,
    ironrdp_rdpev_native::mmr::MmrPlayer,
) {
    let engine = MediaEngine::new(Arc::new(H264Backend)).with_inline_decoding();
    let (mut handler, player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));
    let mut out = Outbox::default();
    for (renderer, color) in renderers {
        handler.renderer_created(*renderer);
        assert!(handler.initialize_renderer(*renderer, None, Some(&h264_config()), &mut out));
        let frame = MediaFrame {
            version: 0,
            buffer: DecoderBuffer {
                timestamp_usec: Some(0),
                duration_usec: Some(40_000),
                is_key_frame: Some(true),
                ..DecoderBuffer::default()
            },
            data: color.to_vec(),
        };
        handler.media_frame(*renderer, StreamKind::Video, frame, &mut out);
    }
    (handler, player)
}

/// Layer group parameters placing an overlay of `width` by `height` pixels at `x`, `y`.
fn layer_group(x: i32, y: i32, width: i32, height: i32) -> LayerGroupParameters {
    LayerGroupParameters {
        rect: Some(MmrRect {
            x: Some(x),
            y: Some(y),
            width: Some(width),
            height: Some(height),
        }),
        ..LayerGroupParameters::default()
    }
}

/// The left edge and first pixel of each update, ordered by left edge.
fn placed(updates: &[(ExclusiveRectangle, Vec<u8>)]) -> Vec<(u16, Vec<u8>)> {
    let mut placed: Vec<_> = updates
        .iter()
        .map(|(rect, data)| (rect.left, data[..4].to_vec()))
        .collect();
    placed.sort();
    placed
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §MsRdcMmrRpcMessage (media messages are routed to the source their id names, so each source has its own renderer handles)
#[test]
fn renderers_of_two_sources_with_the_same_handle_keep_their_own_overlays() {
    let first = RendererId {
        source_id: 7,
        handle: 5,
    };
    let second = RendererId {
        source_id: 8,
        handle: 5,
    };
    let (mut handler, player) = mmr_video_renderers(&[(first, RED), (second, GREEN)]);

    handler.renderer_mapping(Some(7), 5, Some(100));
    handler.renderer_mapping(Some(8), 5, Some(200));
    handler.configure_layer_group(Some(7), Some(100), &layer_group(0, 0, 2, 2));
    handler.configure_layer_group(Some(8), Some(200), &layer_group(4, 0, 2, 2));
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(placed(&poll.updates), [(0, RED.to_vec()), (4, GREEN.to_vec())]);
}

// oracle: mutant a SET_RENDERER_MAPPING without a source ID placing no renderer
#[test]
fn a_mapping_without_a_source_places_the_renderer_with_that_handle() {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let (mut handler, player) = mmr_video_renderers(&[(renderer, RED)]);

    handler.renderer_mapping(None, 5, Some(100));
    handler.configure_layer_group(None, Some(100), &layer_group(4, 0, 2, 2));
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(placed(&poll.updates), [(4, RED.to_vec())]);
}

// oracle: mutant a layer group past MAX_PLACEMENTS kept, or an existing layer group no longer moved once the limit is reached
#[test]
fn a_new_layer_group_past_the_limit_is_ignored() {
    let ignored = RendererId {
        source_id: 7,
        handle: 5,
    };
    let moved = RendererId {
        source_id: 8,
        handle: 5,
    };
    let (mut handler, player) = mmr_video_renderers(&[(ignored, RED), (moved, GREEN)]);
    handler.renderer_mapping(Some(7), 5, Some(-1));
    handler.renderer_mapping(Some(8), 5, Some(0));
    for mapping in 0..MAX_PLACEMENTS {
        handler.configure_layer_group(None, Some(i64::try_from(mapping).unwrap()), &layer_group(8, 8, 2, 2));
    }

    handler.configure_layer_group(None, Some(-1), &layer_group(0, 0, 2, 2));
    handler.configure_layer_group(None, Some(0), &layer_group(4, 0, 2, 2));
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(placed(&poll.updates), [(4, GREEN.to_vec())]);
}

// oracle: mutant a renderer mapping, with or without a source, past MAX_PLACEMENTS kept, or an existing mapping no longer changed once the limit is reached
#[test]
fn a_new_renderer_mapping_past_the_limit_is_ignored() {
    let ignored = RendererId {
        source_id: 7,
        handle: 5,
    };
    let remapped = RendererId {
        source_id: 8,
        handle: 5,
    };
    let (mut handler, player) = mmr_video_renderers(&[(ignored, RED), (remapped, GREEN)]);
    handler.renderer_mapping(Some(8), 5, Some(1));
    for handle in 1..MAX_PLACEMENTS {
        handler.renderer_mapping(Some(9), u32::try_from(handle).unwrap(), Some(1));
    }

    handler.renderer_mapping(Some(7), 5, Some(2));
    handler.renderer_mapping(None, 5, Some(2));
    handler.renderer_mapping(Some(8), 5, Some(2));
    handler.configure_layer_group(None, Some(2), &layer_group(4, 0, 2, 2));
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(placed(&poll.updates), [(4, GREEN.to_vec())]);
}

// oracle: mutant a released renderer kept playing, polled for, or placed by its mapping once the server reuses its handle
#[test]
fn a_released_renderer_plays_nothing_and_loses_its_mapping() {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let (mut handler, player) = mmr_video_renderers(&[(renderer, RED)]);
    handler.renderer_mapping(Some(7), 5, Some(100));
    handler.configure_layer_group(Some(7), Some(100), &layer_group(0, 0, 2, 2));
    // The read completed, so a renderer still polled would ask for the next frames.
    let mut out = Outbox::default();
    handler.read_until_callback(
        renderer,
        StreamKind::Video,
        &DemuxerStreamReadUntilCallback {
            status: Some(ReadUntilStatus::OK),
            ..DemuxerStreamReadUntilCallback::default()
        },
        &mut out,
    );

    handler.renderer_released(renderer);
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(placed(&poll.updates), []);
    assert_eq!(poll.requests, []);

    handler.renderer_created(renderer);
    assert!(handler.initialize_renderer(renderer, None, Some(&h264_config()), &mut out));
    let frame = MediaFrame {
        version: 0,
        buffer: DecoderBuffer {
            timestamp_usec: Some(0),
            is_key_frame: Some(true),
            ..DecoderBuffer::default()
        },
        data: GREEN.to_vec(),
    };
    handler.media_frame(renderer, StreamKind::Video, frame, &mut out);
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(placed(&poll.updates), []);
}

// oracle: mutant the mapping without a source kept after the last renderer with its handle is released, or dropped while another source's renderer still has the handle
#[test]
fn a_mapping_without_a_source_ends_with_the_last_renderer_of_its_handle() {
    let first = RendererId {
        source_id: 7,
        handle: 5,
    };
    let second = RendererId {
        source_id: 8,
        handle: 5,
    };
    let (mut handler, player) = mmr_video_renderers(&[(first, RED), (second, GREEN)]);
    handler.renderer_mapping(None, 5, Some(100));
    handler.configure_layer_group(None, Some(100), &layer_group(4, 0, 2, 2));

    handler.renderer_released(first);
    // Moving the layer group places the remaining renderer again through the mapping.
    handler.configure_layer_group(None, Some(100), &layer_group(6, 0, 2, 2));
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(placed(&poll.updates), [(6, GREEN.to_vec())]);

    handler.renderer_released(second);
    handler.renderer_created(second);
    let mut out = Outbox::default();
    assert!(handler.initialize_renderer(second, None, Some(&h264_config()), &mut out));
    let frame = MediaFrame {
        version: 0,
        buffer: DecoderBuffer {
            timestamp_usec: Some(0),
            is_key_frame: Some(true),
            ..DecoderBuffer::default()
        },
        data: GREEN.to_vec(),
    };
    handler.media_frame(second, StreamKind::Video, frame, &mut out);
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(placed(&poll.updates), []);
}

// Before the fix, a renderer acquired again under the handle of a playing renderer kept the old renderer's running clock, so it reported playback positions before it started.
// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (an RPC_ACQUIRE_RENDERER for a handle the source already has replaces its renderer message handler with one that has no local renderer until its RPC_R_INITIALIZE)
#[test]
fn a_renderer_acquired_in_place_of_a_playing_one_reports_nothing_before_it_starts() {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let (mut handler, player) = mmr_video_renderers(&[(renderer, RED)]);
    let mut out = Outbox::default();
    handler.set_playback_rate(renderer, 1.0, &mut out);
    handler.start_playing_from(renderer, None, &mut out);

    handler.renderer_created(renderer);
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(poll.requests, []);
}

// Before the fix, an initialization without audio left the audio stream of the renderer's previous initialization playing.
// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (each RPC_R_INITIALIZE drops the renderer's demuxer streams and hands the new local renderer only the new ones)
#[test]
fn an_initialization_without_audio_stops_the_previous_audio() {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let heard = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&heard);
    let engine = MediaEngine::new(Arc::new(H264Backend))
        .with_audio(Arc::new(move || -> Box<dyn AudioOutput> {
            Box::new(RecordingOutput(Arc::clone(&recorded)))
        }))
        .with_inline_decoding();
    let (mut handler, player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));
    let mut out = Outbox::default();
    let pcm = AudioDecoderConfig {
        codec: Some(MmrAudioCodec::PCM),
        sample_format: Some(2),
        channel_layout: Some(2),
        samples_per_second: Some(48_000),
        ..AudioDecoderConfig::default()
    };
    handler.renderer_created(renderer);
    assert!(handler.initialize_renderer(renderer, Some(&pcm), Some(&h264_config()), &mut out));
    let frame = MediaFrame {
        version: 0,
        buffer: DecoderBuffer {
            timestamp_usec: Some(0),
            ..DecoderBuffer::default()
        },
        data: vec![0x01, 0x00],
    };
    handler.media_frame(renderer, StreamKind::Audio, frame, &mut out);

    assert!(handler.initialize_renderer(renderer, None, Some(&h264_config()), &mut out));
    handler.set_playback_rate(renderer, 1.0, &mut out);
    handler.start_playing_from(renderer, Some(0), &mut out);
    player.poll(Instant::now(), 10, 10);

    assert_eq!(*heard.lock().unwrap(), []);
}

// Before the fix, a renderer initialized again without a flush reported no end for the streams of the new initialization, since the end of the previous one's was already sent.
// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (each RPC_R_INITIALIZE replaces the local renderer, which keeps nothing of the previous one's ended streams)
#[test]
fn a_renderer_initialized_again_reports_the_end_of_its_new_streams() {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let engine = MediaEngine::new(Arc::new(H264Backend)).with_inline_decoding();
    let (mut handler, player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));
    let mut out = Outbox::default();
    let mut play_to_the_end = |handler: &mut ironrdp_rdpev_native::mmr::MmrMediaHandler, polls: [Instant; 2]| {
        assert!(handler.initialize_renderer(renderer, None, Some(&h264_config()), &mut out));
        for buffer in [
            DecoderBuffer {
                timestamp_usec: Some(0),
                duration_usec: Some(40_000),
                is_key_frame: Some(true),
                ..DecoderBuffer::default()
            },
            DecoderBuffer {
                is_eos: Some(true),
                ..DecoderBuffer::default()
            },
        ] {
            let frame = MediaFrame {
                version: 0,
                buffer,
                data: RED.to_vec(),
            };
            handler.media_frame(renderer, StreamKind::Video, frame, &mut out);
        }
        handler.set_playback_rate(renderer, 1.0, &mut out);
        handler.start_playing_from(renderer, Some(0), &mut out);
        polls
            .into_iter()
            .flat_map(|now| player.poll(now, 10, 10).requests)
            .filter(|request| matches!(request, ClientRequest::Ended { .. }))
            .count()
    };
    handler.renderer_created(renderer);
    let start = Instant::now();

    let first = play_to_the_end(&mut handler, [start, start + Duration::from_secs(1)]);
    let second = play_to_the_end(
        &mut handler,
        [start + Duration::from_secs(2), start + Duration::from_secs(3)],
    );

    assert_eq!((first, second), (1, 1));
}

// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (each RPC_R_INITIALIZE plays on a new local renderer, paused at time 0, and the handler applies no earlier start to it)
#[test]
fn a_renderer_initialized_again_stays_at_zero_until_started() {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let engine = MediaEngine::new(Arc::new(H264Backend)).with_inline_decoding();
    let (mut handler, player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));
    let mut out = Outbox::default();
    let time_updates = |requests: Vec<ClientRequest>| -> Vec<i64> {
        requests
            .into_iter()
            .filter_map(|request| match request {
                ClientRequest::TimeUpdate { time_usec, .. } => Some(time_usec),
                _ => None,
            })
            .collect()
    };
    handler.renderer_created(renderer);
    assert!(handler.initialize_renderer(renderer, None, Some(&h264_config()), &mut out));
    handler.set_playback_rate(renderer, 1.0, &mut out);
    handler.start_playing_from(renderer, Some(5_000_000), &mut out);
    let first_poll = Instant::now();
    assert_eq!(time_updates(player.poll(first_poll, 10, 10).requests).len(), 1);

    assert!(handler.initialize_renderer(renderer, None, Some(&h264_config()), &mut out));
    let before_start = time_updates(player.poll(first_poll + Duration::from_secs(1), 10, 10).requests);
    let started = Instant::now();
    handler.start_playing_from(renderer, None, &mut out);
    let polled = Instant::now();
    let after_start = time_updates(player.poll(polled, 10, 10).requests);

    // The clock starts between `started` and `polled`, so it ran for at most the time between them.
    let elapsed = i64::try_from((polled - started).as_micros()).unwrap();
    assert_eq!(before_start, Vec::<i64>::new());
    assert!(
        matches!(after_start[..], [time_usec] if 0 <= time_usec && time_usec <= elapsed),
        "{after_start:?} after {elapsed} us"
    );
}

// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (each RPC_R_INITIALIZE plays on a new media engine at its default rate, and the handler applies no earlier rate to it)
#[test]
fn a_renderer_initialized_again_plays_at_rate_one_until_the_server_sets_another() {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let engine = MediaEngine::new(Arc::new(H264Backend)).with_inline_decoding();
    let (mut handler, player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));
    let mut out = Outbox::default();
    handler.renderer_created(renderer);
    assert!(handler.initialize_renderer(renderer, None, Some(&h264_config()), &mut out));
    handler.set_playback_rate(renderer, 2.0, &mut out);
    handler.start_playing_from(renderer, Some(0), &mut out);

    assert!(handler.initialize_renderer(renderer, None, Some(&h264_config()), &mut out));
    let started = Instant::now();
    handler.start_playing_from(renderer, Some(0), &mut out);
    let after = Instant::now();
    let position = player
        .poll(started + Duration::from_secs(1), 10, 10)
        .requests
        .into_iter()
        .find_map(|request| match request {
            ClientRequest::TimeUpdate { time_usec, .. } => Some(time_usec),
            _ => None,
        });

    // The clock starts between `started` and `after`, so a second later it ran for a second, less at most the time
    // between them, rounded up to the microsecond the position is truncated to.
    let late = i64::try_from((after - started).as_micros()).unwrap() + 1;
    assert!(
        position.is_some_and(|time_usec| 1_000_000 - late <= time_usec && time_usec <= 1_000_000),
        "{position:?}, started up to {late} us late"
    );
}

/// An audio output that records the volumes it is given.
struct VolumeOutput(Arc<Mutex<Vec<f32>>>);

impl AudioOutput for VolumeOutput {
    fn play(&mut self, _block: &PcmBlock) {}

    fn set_volume(&mut self, volume: f32) {
        self.0.lock().unwrap().push(volume);
    }

    fn flush(&mut self) {}
}

// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (each RPC_R_INITIALIZE plays on a new media engine at its default volume, and the handler applies no earlier volume to it)
#[test]
fn a_renderer_initialized_again_plays_its_audio_at_full_volume() {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let volumes = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&volumes);
    let engine = MediaEngine::new(Arc::new(H264Backend))
        .with_audio(Arc::new(move || -> Box<dyn AudioOutput> {
            Box::new(VolumeOutput(Arc::clone(&recorded)))
        }))
        .with_inline_decoding();
    let (mut handler, player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));
    let mut out = Outbox::default();
    let pcm = AudioDecoderConfig {
        codec: Some(MmrAudioCodec::PCM),
        sample_format: Some(2),
        channel_layout: Some(2),
        samples_per_second: Some(48_000),
        ..AudioDecoderConfig::default()
    };
    handler.renderer_created(renderer);
    assert!(handler.initialize_renderer(renderer, Some(&pcm), None, &mut out));
    handler.set_volume(renderer, 0.25);

    assert!(handler.initialize_renderer(renderer, Some(&pcm), None, &mut out));
    let frame = MediaFrame {
        version: 0,
        buffer: DecoderBuffer {
            timestamp_usec: Some(0),
            ..DecoderBuffer::default()
        },
        data: vec![0x01, 0x00, 0x02, 0x00],
    };
    handler.media_frame(renderer, StreamKind::Audio, frame, &mut out);
    handler.start_playing_from(renderer, Some(0), &mut out);
    player.poll(Instant::now(), 10, 10);

    assert_eq!(*volumes.lock().unwrap(), [1.0]);
}

// Before the fix, a mapping without a source was dropped with the last initialized renderer of its handle while a renderer whose initialization failed still had the handle, so that renderer, once initialized again, was not placed.
// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Overlay (mapping creation does not look at the renderer's initialization, so a renderer whose initialization failed is placed once initialized again)
#[test]
fn a_mapping_without_a_source_stays_for_a_renderer_whose_initialization_failed() {
    let failed = RendererId {
        source_id: 7,
        handle: 5,
    };
    let other = RendererId {
        source_id: 8,
        handle: 5,
    };
    let (mut handler, player) = mmr_video_renderers(&[(other, GREEN)]);
    let mut out = Outbox::default();
    let vp9 = VideoDecoderConfig {
        codec: Some(MmrVideoCodec::VP9),
        ..h264_config()
    };
    handler.renderer_created(failed);
    assert!(!handler.initialize_renderer(failed, None, Some(&vp9), &mut out));
    handler.renderer_mapping(None, 5, Some(100));
    handler.configure_layer_group(None, Some(100), &layer_group(4, 0, 2, 2));

    handler.renderer_released(other);
    assert!(handler.initialize_renderer(failed, None, Some(&h264_config()), &mut out));
    let frame = MediaFrame {
        version: 0,
        buffer: DecoderBuffer {
            timestamp_usec: Some(0),
            is_key_frame: Some(true),
            ..DecoderBuffer::default()
        },
        data: RED.to_vec(),
    };
    handler.media_frame(failed, StreamKind::Video, frame, &mut out);
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(placed(&poll.updates), [(4, RED.to_vec())]);
}

/// A multimedia redirection message from the server, with its length prefix.
fn mmr_write(message: &MmrMessage) -> Vec<u8> {
    let encoded = encode_vec(message).unwrap();
    let length = u32::try_from(encoded.len()).unwrap();
    let mut write = encode_vec(&FramePrefix { length }).unwrap();
    write.extend_from_slice(&encoded);
    write
}

// oracle: mutant an opening's channel left in the set after it closes; an opening's channel not added when it starts; each opening keeps a set of its own
#[test]
fn the_session_loop_sees_every_open_multimedia_redirection_channel() {
    let mut channels = ironrdp_client::__test_mmr_channels(Arc::new(H264Backend));
    let (mut first, _) = channels();
    let (mut second, _) = channels();
    let open = |channel: &dyn ironrdp_dvc::DvcProcessor| {
        ironrdp_client::__test_mmr_open_channels(channel).expect("an MMR channel")
    };

    first.start(3).unwrap();
    second.start(5).unwrap();
    assert_eq!(open(&*first), [3, 5]);
    assert_eq!(open(&*second), [3, 5]);

    first.close(3);
    assert_eq!(open(&*second), [5]);

    first.start(7).unwrap();
    second.close(5);
    assert_eq!(open(&*second), [7]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Loading (each connection of the channel gets its own message handler)
// Before the fix, closing one opening of the multimedia redirection channel released the renderers of another, as all the openings shared one handler.
#[test]
fn closing_one_multimedia_redirection_channel_leaves_another_playing() {
    const SOURCE: u32 = 7;
    const RENDERER: RendererId = RendererId {
        source_id: SOURCE,
        handle: 5,
    };
    const DEMUXER: i32 = 9;
    let renderer_rpc = |proc, value| {
        mmr_write(&MmrMessage::cast_rpc(
            SOURCE,
            RpcMessage::new(RENDERER.handle, proc, Some(value)),
        ))
    };
    let mut channels = ironrdp_client::__test_mmr_channels(Arc::new(H264Backend));
    let (mut first, player) = channels();
    let (mut second, _) = channels();
    for (channel_id, channel) in [(1, &mut first), (2, &mut second)] {
        channel.start(channel_id).unwrap();
        let writes = [
            mmr_write(&MmrMessage::control(Control::new(ControlType::SINK_INIT))),
            mmr_write(&MmrMessage {
                id: Some(SOURCE),
                ..MmrMessage::control(Control::new(ControlType::SOURCE_INIT))
            }),
            renderer_rpc(RpcProc::ACQUIRE_RENDERER, RpcValue::Integer(RENDERER.handle)),
            renderer_rpc(
                RpcProc::R_INITIALIZE,
                RpcValue::RendererInitialize(RendererInitialize {
                    client_handle: Some(1),
                    audio_demuxer_handle: Some(-1),
                    video_demuxer_handle: Some(DEMUXER),
                    callback_handle: Some(2),
                }),
            ),
            mmr_write(&MmrMessage::cast_rpc(
                SOURCE,
                RpcMessage::new(
                    DEMUXER,
                    RpcProc::DS_INITIALIZE_CALLBACK,
                    Some(RpcValue::DemuxerStreamInitializeCallback(
                        DemuxerStreamInitializeCallback {
                            stream_type: Some(2),
                            audio_decoder_config: None,
                            video_decoder_config: Some(h264_config()),
                        },
                    )),
                ),
            )),
        ];
        for write in writes {
            channel.process(channel_id, &write).unwrap();
        }
    }
    first
        .process(1, &renderer_rpc(RpcProc::R_SETPLAYBACKRATE, RpcValue::Double(1.0)))
        .unwrap();
    first
        .process(1, &renderer_rpc(RpcProc::R_STARTPLAYINGFROM, RpcValue::Integer64(0)))
        .unwrap();

    second.close(2);
    let poll = player.poll(Instant::now(), 10, 10);

    assert!(
        poll.requests
            .iter()
            .any(|request| matches!(request, ClientRequest::TimeUpdate { renderer, .. } if *renderer == RENDERER)),
        "{:?}",
        poll.requests
    );
}

// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (without a local renderer, the renderer's message handler drops RPC_R_FLUSHUNTIL, RPC_R_STARTPLAYINGFROM, RPC_R_SETPLAYBACKRATE, RPC_R_SETVOLUME and RPC_R_SETLOOP and sends nothing)
#[rstest::rstest]
#[case::never_initialized(None)]
#[case::failed_to_initialize(Some(VideoDecoderConfig { codec: Some(MmrVideoCodec::VP9), ..h264_config() }))]
fn a_renderer_without_a_local_renderer_answers_no_playback_request(#[case] initialization: Option<VideoDecoderConfig>) {
    const SOURCE: u32 = 7;
    const RENDERER: RendererId = RendererId {
        source_id: SOURCE,
        handle: 5,
    };
    const DEMUXER: i32 = 9;
    let renderer_rpc = |proc, value| {
        mmr_write(&MmrMessage::cast_rpc(
            SOURCE,
            RpcMessage::new(RENDERER.handle, proc, Some(value)),
        ))
    };
    let (mut channel, player) = ironrdp_client::__test_mmr_channels(Arc::new(H264Backend))();
    channel.start(1).unwrap();
    let mut setup = vec![
        mmr_write(&MmrMessage::control(Control::new(ControlType::SINK_INIT))),
        mmr_write(&MmrMessage {
            id: Some(SOURCE),
            ..MmrMessage::control(Control::new(ControlType::SOURCE_INIT))
        }),
        renderer_rpc(RpcProc::ACQUIRE_RENDERER, RpcValue::Integer(RENDERER.handle)),
    ];
    if let Some(video) = initialization {
        setup.push(renderer_rpc(
            RpcProc::R_INITIALIZE,
            RpcValue::RendererInitialize(RendererInitialize {
                client_handle: Some(1),
                audio_demuxer_handle: Some(-1),
                video_demuxer_handle: Some(DEMUXER),
                callback_handle: Some(2),
            }),
        ));
        setup.push(mmr_write(&MmrMessage::cast_rpc(
            SOURCE,
            RpcMessage::new(
                DEMUXER,
                RpcProc::DS_INITIALIZE_CALLBACK,
                Some(RpcValue::DemuxerStreamInitializeCallback(
                    DemuxerStreamInitializeCallback {
                        stream_type: Some(2),
                        audio_decoder_config: None,
                        video_decoder_config: Some(video),
                    },
                )),
            ),
        )));
    }
    for write in setup {
        channel.process(1, &write).unwrap();
    }

    let answers: Vec<usize> = [
        renderer_rpc(
            RpcProc::R_FLUSHUNTIL,
            RpcValue::RendererFlushUntil(RendererFlushUntil {
                audio_count: Some(0),
                video_count: Some(0),
                callback_handle: Some(2),
            }),
        ),
        renderer_rpc(RpcProc::R_SETPLAYBACKRATE, RpcValue::Double(1.0)),
        renderer_rpc(RpcProc::R_SETVOLUME, RpcValue::Double(0.5)),
        renderer_rpc(RpcProc::R_SETLOOP, RpcValue::Boolean(true)),
        renderer_rpc(RpcProc::R_STARTPLAYINGFROM, RpcValue::Integer64(0)),
    ]
    .iter()
    .map(|write| channel.process(1, write).unwrap().len())
    .collect();
    let polled = player.poll(Instant::now(), 10, 10).requests;

    assert_eq!(answers, [0; 5]);
    assert!(polled.is_empty(), "{polled:?}");
}

/// A message to renderer 5 of source 7.
fn renderer_write(proc: RpcProc, value: RpcValue) -> Vec<u8> {
    mmr_write(&MmrMessage::cast_rpc(7, RpcMessage::new(5, proc, Some(value))))
}

/// The messages that open source 7 and acquire its renderer 5.
fn acquire_writes() -> [Vec<u8>; 3] {
    [
        mmr_write(&MmrMessage::control(Control::new(ControlType::SINK_INIT))),
        mmr_write(&MmrMessage {
            id: Some(7),
            ..MmrMessage::control(Control::new(ControlType::SOURCE_INIT))
        }),
        renderer_write(RpcProc::ACQUIRE_RENDERER, RpcValue::Integer(5)),
    ]
}

/// The `RPC_R_INITIALIZE` of renderer 5 of source 7 with H.264 video from demuxer 9, and the demuxer's answer.
fn initialize_writes() -> [Vec<u8>; 2] {
    [
        renderer_write(
            RpcProc::R_INITIALIZE,
            RpcValue::RendererInitialize(RendererInitialize {
                client_handle: Some(1),
                audio_demuxer_handle: Some(-1),
                video_demuxer_handle: Some(9),
                callback_handle: Some(2),
            }),
        ),
        mmr_write(&MmrMessage::cast_rpc(
            7,
            RpcMessage::new(
                9,
                RpcProc::DS_INITIALIZE_CALLBACK,
                Some(RpcValue::DemuxerStreamInitializeCallback(
                    DemuxerStreamInitializeCallback {
                        stream_type: Some(2),
                        audio_decoder_config: None,
                        video_decoder_config: Some(h264_config()),
                    },
                )),
            ),
        )),
    ]
}

// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Playback (RPC_R_FLUSHUNTIL is answered with RPC_R_FLUSHUNTIL_CALLBACK only when it carries an audio or a video count)
#[rstest::rstest]
#[case::no_count(None, None, 0)]
#[case::audio_count(Some(0), None, 1)]
#[case::video_count(None, Some(0), 1)]
fn a_flush_is_answered_only_when_it_carries_a_count(
    #[case] audio_count: Option<u32>,
    #[case] video_count: Option<u32>,
    #[case] answers: usize,
) {
    let (mut channel, _player) = ironrdp_client::__test_mmr_channels(Arc::new(H264Backend))();
    channel.start(1).unwrap();
    for write in acquire_writes().into_iter().chain(initialize_writes()) {
        channel.process(1, &write).unwrap();
    }

    let flush = renderer_write(
        RpcProc::R_FLUSHUNTIL,
        RpcValue::RendererFlushUntil(RendererFlushUntil {
            audio_count,
            video_count,
            callback_handle: Some(2),
        }),
    );
    let written = channel.process(1, &flush).unwrap();

    // Each message goes out as its length prefix, then the message.
    assert_eq!(written.len(), 2 * answers);
}

// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Playback (a flush without a count only pauses the local renderer, while one with a count also drops the frames it holds)
#[rstest::rstest]
#[case::no_count(None, vec![(0, RED.to_vec())])]
#[case::video_count(Some(0), vec![])]
fn a_flush_drops_the_frames_held_only_when_it_carries_a_count(
    #[case] video_count: Option<u32>,
    #[case] shown: Vec<(u16, Vec<u8>)>,
) {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let (mut handler, player) = mmr_video_renderers(&[(renderer, RED)]);
    handler.renderer_mapping(Some(7), 5, Some(100));
    handler.configure_layer_group(Some(7), Some(100), &layer_group(0, 0, 2, 2));

    handler.flush(renderer, None, video_count);
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(placed(&poll.updates), shown);
}

// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (RPC_R_INITIALIZE detaches the previous local renderer from its callbacks at once)
#[test]
fn a_renderer_initialized_again_reports_nothing_until_its_streams_report() {
    let (mut channel, player) = ironrdp_client::__test_mmr_channels(Arc::new(H264Backend))();
    channel.start(1).unwrap();
    let [initialize, stream_initialized] = initialize_writes();
    for write in acquire_writes()
        .into_iter()
        .chain([initialize.clone(), stream_initialized])
    {
        channel.process(1, &write).unwrap();
    }
    channel
        .process(1, &renderer_write(RpcProc::R_SETPLAYBACKRATE, RpcValue::Double(1.0)))
        .unwrap();
    channel
        .process(1, &renderer_write(RpcProc::R_STARTPLAYINGFROM, RpcValue::Integer64(0)))
        .unwrap();
    let started_at = Instant::now();
    let playing = player.poll(started_at, 10, 10).requests;
    assert!(
        playing
            .iter()
            .any(|request| matches!(request, ClientRequest::TimeUpdate { .. })),
        "{playing:?}"
    );

    channel.process(1, &initialize).unwrap();
    let initializing = player.poll(started_at + Duration::from_secs(1), 10, 10).requests;

    assert!(initializing.is_empty(), "{initializing:?}");
}

// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (RPC_R_INITIALIZE detaches the previous local renderer from its callbacks at once, so nothing it reported before reaches the server after it)
// oracle: mutant reports waiting for a batch kept when their renderer initializes again
#[test]
fn reports_waiting_for_a_batch_are_dropped_when_their_renderer_initializes_again() {
    let (mut channel, _player) = ironrdp_client::__test_mmr_channels(Arc::new(H264Backend))();
    channel.start(1).unwrap();
    let [sink_init, source_init, acquire] = acquire_writes();
    // The client's answer to SINK_INIT stands for another message holding the iteration's batch.
    let answer = channel.process(1, &sink_init).unwrap();
    let [initialize, stream_initialized] = initialize_writes();
    for write in [source_init, acquire, initialize.clone(), stream_initialized] {
        channel.process(1, &write).unwrap();
    }
    for write in [
        renderer_write(RpcProc::R_SETPLAYBACKRATE, RpcValue::Double(1.0)),
        renderer_write(RpcProc::R_STARTPLAYINGFROM, RpcValue::Integer64(0)),
    ] {
        channel.process(1, &write).unwrap();
    }
    let busy = ironrdp_dvc::encode_dvc_messages(1, answer, ironrdp_svc::ChannelFlags::empty()).unwrap();
    let mut batch = Some(ironrdp_dvc::DvcMessageBatch::try_new(1, busy).unwrap());
    let now = Instant::now();
    // The playing renderer's position waits behind the other batch.
    assert_eq!(
        ironrdp_client::__test_mmr_present(&mut *channel, now, &mut batch),
        Some(false)
    );

    channel.process(1, &initialize).unwrap();
    let mut free = None;
    let installed = ironrdp_client::__test_mmr_present(&mut *channel, now, &mut free);

    assert_eq!(installed, Some(false));
    assert!(free.is_none());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Playback (on a failure, the client reports an error)
#[test]
fn a_failed_read_is_reported_as_a_playback_error() {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let (mut handler, _player) = mmr_video_renderers(&[(renderer, RED)]);
    let mut out = Outbox::default();

    handler.read_until_callback(
        renderer,
        StreamKind::Video,
        &DemuxerStreamReadUntilCallback {
            status: Some(ReadUntilStatus::ERROR),
            ..DemuxerStreamReadUntilCallback::default()
        },
        &mut out,
    );

    assert!(
        matches!(out.requests(), [ClientRequest::Error { renderer: reported, .. }] if *reported == renderer),
        "{:?}",
        out.requests()
    );
}

// oracle: mutant a renderer that failed to initialize keeping the streams added before the failure, and asking for their frames
#[test]
fn a_renderer_that_fails_to_initialize_keeps_no_stream() {
    let renderer = RendererId {
        source_id: 7,
        handle: 5,
    };
    let engine = MediaEngine::new(Arc::new(H264Backend))
        .with_audio(Arc::new(|| -> Box<dyn AudioOutput> { Box::new(SilentOutput) }))
        .with_inline_decoding();
    let (mut handler, player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));
    let mut out = Outbox::default();
    let pcm = AudioDecoderConfig {
        codec: Some(MmrAudioCodec::PCM),
        sample_format: Some(2),
        channel_layout: Some(2),
        samples_per_second: Some(48_000),
        ..AudioDecoderConfig::default()
    };
    let vp9 = VideoDecoderConfig {
        codec: Some(MmrVideoCodec::VP9),
        ..h264_config()
    };
    handler.renderer_created(renderer);

    assert!(!handler.initialize_renderer(renderer, Some(&pcm), Some(&vp9), &mut out));
    let poll = player.poll(Instant::now(), 10, 10);

    assert_eq!(out.requests(), []);
    assert_eq!(poll.requests, []);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §WebRTC redirection (CREATE_OFFER is answered by CREATE_OFFER_CB, field 2 is echoed unchanged in the answer, and a negative status is an error)
#[test]
fn a_webrtc_request_is_answered_with_an_error_for_its_object() {
    let engine = MediaEngine::new(Arc::new(H264Backend)).with_inline_decoding();
    let (mut handler, _player) =
        ironrdp_rdpev_native::mmr::mmr_handler(engine, ("IronRDP".to_owned(), "1.0".to_owned()));
    let mut out = Outbox::default();
    let request = WebRtcControl {
        object_type: Some(WebRtcObjectType(2)),
        field_2: Some(9),
        status: None,
        method: Some(WebRtcMethod::PeerConnection(4)),
        payload: None,
        field_26: None,
    };

    handler.webrtc(Some(4), request, &mut out);

    let [ClientRequest::WebRtc { object_id, control }] = out.requests() else {
        panic!("expected one WebRTC answer, got {:?}", out.requests());
    };
    assert_eq!(*object_id, 4);
    assert_eq!(control.object_type, Some(WebRtcObjectType(2)));
    assert_eq!(control.field_2, Some(9));
    assert_eq!(control.method, Some(WebRtcMethod::PeerConnection(5)));
    assert!(control.status.is_some_and(|status| status < 0), "{:?}", control.status);
}

fn arb_layout() -> impl Strategy<Value = PixelLayout> {
    prop_oneof![
        Just(PixelLayout::Nv12),
        Just(PixelLayout::Yv12),
        Just(PixelLayout::I420),
        Just(PixelLayout::Yuy2),
        Just(PixelLayout::Bgrx),
    ]
}

fn arb_rect() -> impl Strategy<Value = Rect> {
    (-8i32..24, -8i32..24, 0i32..16, 0i32..16).prop_map(|(left, top, width, height)| Rect {
        left,
        top,
        right: left + width,
        bottom: top + height,
    })
}

proptest! {
    // oracle: property every composed update is a part of the window inside the desktop, with four bytes per pixel, and a fully visible window is covered exactly where it meets the desktop
    #[test]
    fn composed_updates_lie_in_the_window_and_the_desktop(
        width in 1u32..6,
        height in 1u32..6,
        window in arb_rect(),
        visible in proptest::option::of(proptest::collection::vec(arb_rect(), 0..4)),
        desktop_width in 1u16..24,
        desktop_height in 1u16..24,
    ) {
        let pixels = usize::try_from(width * height).unwrap();
        let picture = Picture { time: 0, width, height, rgba: vec![0x80; pixels * 4] };
        let fully_visible = visible.is_none();
        let placement = Placement { window, visible };

        let updates = compose(&picture, NormalizedRect::FULL, &placement, desktop_width, desktop_height);

        let mut covered = 0;
        for (update, data) in &updates {
            let area = usize::from(update.right - update.left) * usize::from(update.bottom - update.top);
            prop_assert_eq!(data.len(), area * 4);
            prop_assert!(window.left <= i32::from(update.left) && i32::from(update.right) <= window.right);
            prop_assert!(window.top <= i32::from(update.top) && i32::from(update.bottom) <= window.bottom);
            prop_assert!(update.right <= desktop_width && update.bottom <= desktop_height);
            covered += area;
        }
        if fully_visible {
            let extent = |low: i32, high: i32, limit: u16| {
                usize::try_from(high.min(i32::from(limit)) - low.max(0)).unwrap_or(0)
            };
            let expected = extent(window.left, window.right, desktop_width) * extent(window.top, window.bottom, desktop_height);
            prop_assert_eq!(covered, expected);
        }
    }

    // oracle: property a picture whose data holds its layout converts to four bytes per pixel
    #[test]
    fn converted_pictures_have_four_bytes_per_pixel(
        layout in arb_layout(),
        width in 1usize..9,
        height in 1usize..9,
        padding in 0usize..4,
    ) {
        // Four bytes per pixel is the widest row of any layout, and twice the luma plane holds every chroma plane.
        let stride = width * 4 + padding;
        let data = vec![0x80; stride * height * 2];
        let picture = RawPicture { layout, width, height, stride, data: &data };

        let rgba = picture.to_rgba();

        prop_assert_eq!(rgba.map(|rgba| rgba.len()), Some(width * height * 4));
    }
}
