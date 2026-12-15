//! Native media playback for TSMF video redirection.

use core::time::Duration;
use std::sync::Arc;
use std::time::Instant;

use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_rdpev::pdu::{GeometryInfo, TsRect, WindowFlags};
use ironrdp_rdpev_native::clock::{MediaClock, TICKS_PER_SECOND};
use ironrdp_rdpev_native::engine::{
    AudioOutput, AudioOutputFactory, Decoded, Decoder, DecoderBackend, EngineEvent, MediaEngine, Packet, PcmBlock,
    SampleAck, TrackFormat, VideoCodec, VideoFormat,
};
use ironrdp_rdpev_native::h264::{parse_avcc, to_annex_b};
use ironrdp_rdpev_native::picture::{Picture, PixelLayout, Placement, RawPicture, Rect, SourceRect, compose};

// oracle: spec ITU-T H.264 §B.1.1 (start code prefix 0x000001 before each NAL unit)
#[test]
fn length_prefixed_nal_units_become_annex_b() {
    let sample = [
        0, 0, 0, 2, 0x65, 0xAA, // 2-byte IDR slice
        0, 0, 0, 1, 0x06, // 1-byte SEI
    ];
    let mut out = Vec::new();
    assert!(to_annex_b(&sample, 4, &mut out));
    assert_eq!(out, [0, 0, 0, 1, 0x65, 0xAA, 0, 0, 0, 1, 0x06]);
}

// oracle: spec ITU-T H.264 §B.1.1 (start code prefix 0x000001 before each NAL unit)
#[test]
fn a_nal_length_past_the_sample_is_rejected() {
    let mut out = Vec::new();
    assert!(!to_annex_b(&[0, 0, 0, 5, 0x65], 4, &mut out));
}

// oracle: spec ISO/IEC 14496-15 §5.3.3.1 (AVCDecoderConfigurationRecord)
#[test]
fn an_avcc_record_gives_the_length_size_and_parameter_sets() {
    let record = [
        1,    // configurationVersion
        0x64, // AVCProfileIndication (High)
        0x00, // profile_compatibility
        0x1F, // AVCLevelIndication
        0xFD, // reserved (6 bits) | lengthSizeMinusOne = 1
        0xE1, // reserved (3 bits) | numOfSequenceParameterSets = 1
        0, 3, 0x67, 0x64, 0x1F, // sequenceParameterSetLength = 3, SPS
        1,    // numOfPictureParameterSets
        0, 2, 0x68, 0xEE, // pictureParameterSetLength = 2, PPS
    ];
    let config = parse_avcc(&record).expect("valid record");
    assert_eq!(config.nal_length_size, 2);
    assert_eq!(
        config.parameter_sets,
        [0, 0, 0, 1, 0x67, 0x64, 0x1F, 0, 0, 0, 1, 0x68, 0xEE]
    );
}

// oracle: spec ISO/IEC 14496-15 §5.3.3.1 (lengthSizeMinusOne is 0, 1 or 3)
#[test]
fn an_avcc_record_with_three_byte_lengths_is_rejected() {
    let record = [1, 0x64, 0x00, 0x1F, 0xFE, 0xE0, 0];
    assert_eq!(parse_avcc(&record), None);
}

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
    let updates = compose(&quadrants(0), SourceRect::FULL, &placement, 100, 100);
    let rows = [
        [RED, RED, GREEN, GREEN].concat(),
        [RED, RED, GREEN, GREEN].concat(),
        [BLUE, BLUE, WHITE, WHITE].concat(),
        [BLUE, BLUE, WHITE, WHITE].concat(),
    ];
    assert_eq!(updates, [(rect(10, 20, 14, 24), rows.concat())]);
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
    let updates = compose(&quadrants(0), SourceRect::FULL, &placement, 10, 1);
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

struct SolidBackend;

impl DecoderBackend for SolidBackend {
    fn supports(&self, format: &TrackFormat) -> bool {
        matches!(format, TrackFormat::Video(_))
    }

    fn create(&self, _format: &TrackFormat) -> Option<Box<dyn Decoder>> {
        Some(Box::new(SolidDecoder))
    }
}

struct SilentOutput;

impl AudioOutput for SilentOutput {
    fn play(&mut self, _block: &PcmBlock) {}

    fn set_volume(&mut self, _volume: f32) {}

    fn flush(&mut self) {}
}

const PRESENTATION: u32 = 1;
const VIDEO: u32 = 7;

fn video_engine() -> MediaEngine<u32> {
    let audio: AudioOutputFactory = Arc::new(|| -> Box<dyn AudioOutput> { Box::new(SilentOutput) });
    let mut engine = MediaEngine::new(Arc::new(SolidBackend), audio).with_inline_decoding();
    engine.open(PRESENTATION);
    let format = TrackFormat::Video(VideoFormat {
        codec: VideoCodec::H264,
        width: 2,
        height: 2,
        extra_data: Vec::new(),
    });
    assert!(engine.add_stream(PRESENTATION, VIDEO, format));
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

    let ended = |events: Vec<EngineEvent<u32>>| {
        events
            .iter()
            .filter(|event| matches!(event, EngineEvent::StreamEnded { .. }))
            .count()
    };
    assert_eq!(ended(engine.poll(start, 10, 10).events), 0);
    assert_eq!(ended(engine.poll(start + Duration::from_secs(1), 10, 10).events), 1);
    assert_eq!(ended(engine.poll(start + Duration::from_secs(2), 10, 10).events), 0);
}
