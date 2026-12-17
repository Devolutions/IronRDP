//! DirectStream graphics in the client: the DsGfx channel driven with server PDUs, and a media channel registry
//! standing in for the DirectStream transport.
//!
//! The PDU bytes follow `crates/ironrdp-directstream/PROTOCOL.md`, which records the Windows App 2.0.1747.0 client.

use core::sync::atomic::{AtomicU8, Ordering};
use core::time::Duration;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ironrdp_client::dsgfx::{DirectStreamGraphicsChannel, STREAM_TIMEOUT_DISCONNECT_REASON, SourceDecoders};
use ironrdp_client::h264::H264DecoderFactory;
use ironrdp_directstream::media::{MediaChannels, PixelFormat, VideoFrame};
use ironrdp_directstream::rtp::{AccessUnit, MAX_ACCESS_UNIT};
use ironrdp_directstream::srtp::{DtlsSide, SrtpProfile, SrtpSender};
use ironrdp_directstream_tokio::{DatagramTransport as _, VideoStream, spawn_video_receiver};

use ironrdp_dvc::DvcProcessor as _;
use ironrdp_egfx::decode::{DecodedFrame, DecoderResult, H264Decoder};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use crate::directstream::{DEADLINE, associated_pair, identity};

const CHANNEL_ID: u32 = 3;
const MEDIA_CHANNEL: &str = "applicationsharing-video";
const STREAM: [u8; 16] = [0x5A; 16];
const OTHER_STREAM: [u8; 16] = [0x6B; 16];
const IMAGE_WIDTH: u16 = 64;
const IMAGE_HEIGHT: u16 = 48;

struct Harness {
    channel: DirectStreamGraphicsChannel,
    media: Arc<Mutex<MediaChannels>>,
}

impl Harness {
    /// An opened channel whose transport offers the default media channel, after the server confirmed `caps`.
    fn with_confirmation(caps: &[u8]) -> Self {
        let media = Arc::new(Mutex::new(MediaChannels::new()));
        media.lock().unwrap().channel_available(MEDIA_CHANNEL);
        let mut channel = DirectStreamGraphicsChannel::new(Arc::clone(&media), vec![MEDIA_CHANNEL.to_owned()]);
        let advertisement = channel.start(CHANNEL_ID).expect("start channel");
        assert_eq!(advertisement.len(), 1, "the client advertises its capabilities");
        let mut harness = Self { channel, media };
        harness.process(caps);
        harness
    }

    /// An opened channel after a capability confirmation of `version` with no data.
    fn confirmed(version: u8) -> Self {
        Self::with_confirmation(&caps_confirm(version))
    }

    /// With multi-monitor support, after a virtual desktop update as large as the image, so a stream's position
    /// is a position in the image.
    fn on_desktop() -> Self {
        Self::confirmed(3)
    }

    /// Creates and starts `stream` at (`x`, `y`) with a `cx` by `cy` size, then sizes the virtual desktop to the image.
    fn show(&mut self, stream: [u8; 16], x: i32, y: i32, cx: i32, cy: i32) {
        self.process(&stream_create(stream));
        self.process(&stream_start(stream, x, y, cx, cy));
        self.process(&virtual_desktop_update(
            0,
            0,
            i32::from(IMAGE_WIDTH),
            i32::from(IMAGE_HEIGHT),
        ));
    }

    fn process(&mut self, payload: &[u8]) {
        let replies = self.channel.process(CHANNEL_ID, payload).expect("process PDU");
        assert!(replies.is_empty(), "the client answers no server PDU");
    }

    fn media_open(&self) -> bool {
        self.media.lock().unwrap().is_open(MEDIA_CHANNEL)
    }

    /// Hands a picture to the media channel as the DirectStream transport does; returns whether a sink took it.
    fn deliver(&self, frame: VideoFrame) -> bool {
        self.media.lock().unwrap().deliver(MEDIA_CHANNEL, frame)
    }

    /// Hands a picture of the RTP source `ssrc` to the media channel.
    fn deliver_from(&self, ssrc: u32, frame: VideoFrame) -> bool {
        self.media.lock().unwrap().deliver_from(MEDIA_CHANNEL, ssrc, frame)
    }

    fn updates(&self) -> Vec<(ExclusiveRectangle, Vec<u8>)> {
        self.channel.take_updates(IMAGE_WIDTH, IMAGE_HEIGHT)
    }
}

fn header(pdu_length: u8, cmd_id: u8) -> Vec<u8> {
    vec![
        pdu_length, 0x00, 0x00, 0x00, // pduLength
        cmd_id, 0x00, 0x00, 0x00, // cmdId
    ]
}

fn caps_confirm(version: u8) -> Vec<u8> {
    let mut pdu = header(20, 2);
    pdu.extend_from_slice(b"CAPS"); // signature 0x53504143
    pdu.extend_from_slice(&[version, 0x00, 0x00, 0x00]); // version
    pdu.extend_from_slice(&[12, 0x00, 0x00, 0x00]); // length
    pdu
}

/// A version 5 confirmation carrying stream timeouts.
fn caps_confirm_timeouts(initial_timeout_ms: u32, grace_period_ms: u32, report: u32) -> Vec<u8> {
    let mut pdu = header(32, 2);
    pdu.extend_from_slice(b"CAPS"); // signature 0x53504143
    pdu.extend_from_slice(&[5, 0x00, 0x00, 0x00]); // version
    pdu.extend_from_slice(&[24, 0x00, 0x00, 0x00]); // length
    pdu.extend_from_slice(&initial_timeout_ms.to_le_bytes()); // InitialTimeout
    pdu.extend_from_slice(&grace_period_ms.to_le_bytes()); // DisconnectGracePeriod
    pdu.extend_from_slice(&report.to_le_bytes()); // report flag
    pdu
}

fn le32(value: i32) -> [u8; 4] {
    value.to_le_bytes()
}

/// A stream create PDU without a channel name, so the stream uses the default media channel.
fn stream_create(stream: [u8; 16]) -> Vec<u8> {
    let mut pdu = header(52, 3);
    pdu.extend_from_slice(&stream); // StreamId
    pdu.extend_from_slice(&le32(1)); // SurfaceId
    pdu.extend_from_slice(&le32(0)); // Size.cx
    pdu.extend_from_slice(&le32(0)); // Size.cy
    pdu.extend_from_slice(&[0; 16]); // Rect
    pdu
}

/// A stream start placing the stream at (`x`, `y`) with a `cx` by `cy` size.
fn stream_start(stream: [u8; 16], x: i32, y: i32, cx: i32, cy: i32) -> Vec<u8> {
    let mut pdu = header(48, 4);
    pdu.extend_from_slice(&stream); // StreamId
    pdu.extend_from_slice(&le32(cx)); // Size.cx
    pdu.extend_from_slice(&le32(cy)); // Size.cy
    pdu.extend_from_slice(&le32(x)); // Rect.Origin.x
    pdu.extend_from_slice(&le32(y)); // Rect.Origin.y
    pdu.extend_from_slice(&le32(cx)); // Rect.Size.cx
    pdu.extend_from_slice(&le32(cy)); // Rect.Size.cy
    pdu
}

fn stream_stop(stream: [u8; 16]) -> Vec<u8> {
    let mut pdu = header(24, 5);
    pdu.extend_from_slice(&stream); // StreamId
    pdu
}

fn stream_destroy(stream: [u8; 16]) -> Vec<u8> {
    let mut pdu = header(24, 6);
    pdu.extend_from_slice(&stream); // StreamId
    pdu
}

fn virtual_desktop_update(x: i32, y: i32, cx: i32, cy: i32) -> Vec<u8> {
    let mut pdu = header(24, 7);
    pdu.extend_from_slice(&le32(x)); // Rect.Origin.x
    pdu.extend_from_slice(&le32(y)); // Rect.Origin.y
    pdu.extend_from_slice(&le32(cx)); // Rect.Size.cx
    pdu.extend_from_slice(&le32(cy)); // Rect.Size.cy
    pdu
}

/// A `width` by `height` RGBA picture whose pixel at (x, y) is `[x, y, 0x80, 0xFF]`.
fn gradient(width: u8, height: u8) -> VideoFrame {
    let data = (0..height)
        .flat_map(|y| (0..width).flat_map(move |x| [x, y, 0x80, 0xFF]))
        .collect();
    VideoFrame {
        width: u32::from(width),
        height: u32::from(height),
        stride: u32::from(width) * 4,
        format: PixelFormat::Rgba32,
        timestamp: 0,
        data,
    }
}

/// A one-pixel RGBA picture of `pixel`.
fn dot(pixel: [u8; 4]) -> VideoFrame {
    VideoFrame {
        width: 1,
        height: 1,
        stride: 4,
        format: PixelFormat::Rgba32,
        timestamp: 0,
        data: pixel.to_vec(),
    }
}

fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

/// The RGBA pixel at (`x`, `y`) of an update `width` pixels wide.
fn pixel_at(rgba: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
    let at = (y * width + x) * 4;
    [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream start and update rect, which opens the media channel with a sink at stream start once DirectStream reported it available
#[test]
fn stream_start_opens_the_offered_media_channel() {
    let mut harness = Harness::confirmed(2);
    harness.process(&stream_create(STREAM));
    assert!(!harness.media_open(), "a stream create alone opens nothing");

    harness.process(&stream_start(STREAM, 10, 20, 2, 2));

    assert!(harness.media_open());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream start and update rect, which places the stream at Rect.Origin with Size, and the test's own picture, which must arrive unchanged
#[test]
fn delivered_picture_is_painted_at_the_stream_rectangle() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, 10, 20, 2, 2);
    let picture = gradient(2, 2);

    assert!(harness.deliver(picture.clone()));

    assert_eq!(harness.updates(), [(rect(10, 20, 12, 22), picture.data)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Virtual desktop update, which moves streams to their position minus the new origin and starts them
#[test]
fn virtual_desktop_origin_moves_the_painted_picture() {
    let mut harness = Harness::confirmed(3);
    harness.process(&stream_create(STREAM));
    harness.process(&stream_start(STREAM, 110, 120, 2, 2));
    assert!(
        !harness.media_open(),
        "with multi-monitor support the stream waits for the virtual desktop"
    );

    harness.process(&virtual_desktop_update(
        100,
        100,
        i32::from(IMAGE_WIDTH),
        i32::from(IMAGE_HEIGHT),
    ));
    let picture = gradient(2, 2);
    assert!(harness.deliver(picture.clone()));

    assert_eq!(harness.updates(), [(rect(10, 20, 12, 22), picture.data)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Virtual desktop update, which resizes the output to Rect.Size, here half the image, so the output is stretched over the image
#[test]
fn virtual_desktop_size_scales_the_streams_to_the_image() {
    let mut harness = Harness::confirmed(3);
    harness.process(&stream_create(STREAM));
    harness.process(&stream_start(STREAM, 16, 12, 1, 1));

    harness.process(&virtual_desktop_update(
        0,
        0,
        i32::from(IMAGE_WIDTH / 2),
        i32::from(IMAGE_HEIGHT / 2),
    ));
    assert!(harness.deliver(dot([0x10, 0x20, 0x30, 0xFF])));

    assert_eq!(
        harness.updates(),
        [(rect(32, 24, 34, 26), [0x10, 0x20, 0x30, 0xFF].repeat(4))]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream start and update rect, which without multi-monitor support resizes the output to the stream Size, so the stream covers the image
#[test]
fn stream_start_without_multi_monitor_support_sizes_the_output() {
    let mut harness = Harness::confirmed(2);
    harness.process(&stream_create(STREAM));
    harness.process(&stream_start(STREAM, 0, 0, 2, 2));

    assert!(harness.deliver(gradient(2, 2)));

    let updates = harness.updates();
    assert_eq!(updates.len(), 1);
    let (area, rgba) = &updates[0];
    assert_eq!(*area, rect(0, 0, IMAGE_WIDTH, IMAGE_HEIGHT));
    let width = usize::from(IMAGE_WIDTH);
    assert_eq!(pixel_at(rgba, width, 0, 0), [0, 0, 0x80, 0xFF]);
    assert_eq!(pixel_at(rgba, width, width - 1, 0), [1, 0, 0x80, 0xFF]);
    assert_eq!(
        pixel_at(rgba, width, width - 1, usize::from(IMAGE_HEIGHT) - 1),
        [1, 1, 0x80, 0xFF]
    );
}

// oracle: reference crates/ironrdp-egfx/src/decode.rs H264Decoder::decode, whose pictures may exceed the destination by macroblock padding that the caller crops
#[test]
fn padded_picture_is_cropped_to_the_stream_size() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, 4, 4, 2, 1);

    assert!(harness.deliver(gradient(16, 16)));

    assert_eq!(
        harness.updates(),
        [(rect(4, 4, 6, 5), vec![0, 0, 0x80, 0xFF, 1, 0, 0x80, 0xFF])]
    );
}

// oracle: mutant destination pixels mapped one to one instead of scaled
#[test]
fn smaller_picture_is_scaled_up_to_the_stream_size() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, 0, 0, 4, 2);

    assert!(harness.deliver(gradient(2, 1)));

    let left = [0, 0, 0x80, 0xFF];
    let right = [1, 0, 0x80, 0xFF];
    let row = [left, left, right, right].concat();
    assert_eq!(harness.updates(), [(rect(0, 0, 4, 2), [row.clone(), row].concat())]);
}

// oracle: mutant destination pixels mapped one to one instead of scaled
#[test]
fn larger_picture_is_scaled_down_to_the_stream_size() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, 0, 0, 2, 1);

    assert!(harness.deliver(gradient(4, 2)));

    assert_eq!(
        harness.updates(),
        [(rect(0, 0, 2, 1), vec![0, 0, 0x80, 0xFF, 2, 0, 0x80, 0xFF])]
    );
}

// oracle: mutant dropping a whole picture that only overlaps the image edge
#[test]
fn picture_overlapping_the_image_edge_is_clipped_to_it() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, -1, i32::from(IMAGE_HEIGHT) - 1, 2, 2);

    assert!(harness.deliver(gradient(2, 2)));

    assert_eq!(
        harness.updates(),
        [(rect(0, IMAGE_HEIGHT - 1, 1, IMAGE_HEIGHT), vec![1, 0, 0x80, 0xFF])]
    );
}

// oracle: mutant Bgrx32 pixels painted without swapping blue and red
#[test]
fn bgrx_picture_is_painted_as_rgba() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, 0, 0, 1, 1);

    assert!(harness.deliver(VideoFrame {
        width: 1,
        height: 1,
        stride: 4,
        format: PixelFormat::Bgrx32,
        timestamp: 0,
        data: vec![0x01, 0x02, 0x03, 0x00],
    }));

    assert_eq!(harness.updates(), [(rect(0, 0, 1, 1), vec![0x03, 0x02, 0x01, 0xFF])]);
}

// oracle: spec ITU-T H.264 §E.2.1, whose default without colour description is ITU-R BT.601 limited range: Y 235 is white, Y 16 black, Y 126 grey 128, and Y 81, Cb 90, Cr 240 is red; NV12 interleaves Cb, Cr after the luma plane
#[test]
fn nv12_picture_is_converted_to_rgba() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, 0, 0, 4, 2);

    assert!(harness.deliver(VideoFrame {
        width: 4,
        height: 2,
        stride: 6,
        format: PixelFormat::Nv12,
        timestamp: 0,
        data: vec![
            235, 16, 81, 81, 0, 0, // luma row 0, with 2 bytes of row padding
            126, 126, 81, 81, 0, 0, // luma row 1
            128, 128, 90, 240, 0, 0, // Cb, Cr of the left and right 2 by 2 blocks
        ],
    }));

    let updates = harness.updates();
    assert_eq!(updates.len(), 1);
    let (area, rgba) = &updates[0];
    assert_eq!(*area, rect(0, 0, 4, 2));
    assert_eq!(pixel_at(rgba, 4, 0, 0), [255, 255, 255, 255]);
    assert_eq!(pixel_at(rgba, 4, 1, 0), [0, 0, 0, 255]);
    assert_eq!(pixel_at(rgba, 4, 0, 1), [128, 128, 128, 255]);
    for (x, y) in [(2, 0), (3, 0), (2, 1), (3, 1)] {
        let [red, green, blue, alpha] = pixel_at(rgba, 4, x, y);
        assert!(
            254 <= red && green <= 1 && blue <= 1 && alpha == 255,
            "red at ({x}, {y})"
        );
    }
}

// oracle: mutant NV12 size check that ignores the chroma plane
#[test]
fn truncated_nv12_picture_is_dropped() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, 0, 0, 2, 2);

    assert!(harness.deliver(VideoFrame {
        width: 2,
        height: 2,
        stride: 2,
        format: PixelFormat::Nv12,
        timestamp: 0,
        data: vec![16; 5],
    }));

    assert!(harness.updates().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §How a stream gets its video, where a stream stop keeps the media channel open with the stream's sink and only stops presenting its pictures, and a later stream start presents them again; mutant stream stop closes the media channel; mutant stopped stream keeps painting the pictures of its sink; mutant restarted stream does not take its own media channel back
#[test]
fn stream_stop_keeps_the_media_channel_and_hides_the_pictures_until_the_next_start() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, 0, 0, 2, 2);

    harness.process(&stream_stop(STREAM));

    assert!(harness.media_open(), "a stopped stream keeps its media channel open");
    assert!(
        harness.deliver(gradient(2, 2)),
        "the stopped stream's sink still receives pictures"
    );
    assert!(harness.updates().is_empty(), "a stopped stream shows no picture");

    harness.process(&stream_start(STREAM, 0, 0, 2, 2));
    let picture = gradient(2, 2);
    assert!(harness.deliver(picture.clone()));
    assert_eq!(harness.updates(), [(rect(0, 0, 2, 2), picture.data)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream stop and stream destroy, which forgets the stream and releases its receiver
#[test]
fn stream_destroy_closes_the_media_channel_and_forgets_the_stream() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, 0, 0, 2, 2);

    harness.process(&stream_destroy(STREAM));

    assert!(!harness.media_open());
    harness.process(&stream_start(STREAM, 0, 0, 2, 2));
    assert!(
        !harness.media_open(),
        "a stream start for a destroyed stream is ignored"
    );
}

/// Creates and starts `STREAM` at (0, 0) and then presents `OTHER_STREAM` at (10, 10), both on the default media channel
/// and one pixel large, and sizes the virtual desktop to the image.
///
/// Only `STREAM` runs: `OTHER_STREAM` is refused its start, because `STREAM` already opened the media channel.
fn show_two_streams_on_one_media_channel(harness: &mut Harness) {
    harness.process(&stream_create(STREAM));
    harness.process(&stream_start(STREAM, 0, 0, 1, 1));
    harness.process(&stream_create(OTHER_STREAM));
    harness.process(&stream_start(OTHER_STREAM, 10, 10, 1, 1));
    harness.process(&virtual_desktop_update(
        0,
        0,
        i32::from(IMAGE_WIDTH),
        i32::from(IMAGE_HEIGHT),
    ));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §How a stream gets its video, where one sink receives every picture of a media channel whatever its RTP source, and a second stream on the open channel fails to start; mutant pictures routed to streams by RTP source; mutant a later stream on the open channel starts and shows its pictures
#[test]
fn every_rtp_source_of_a_media_channel_feeds_the_stream_that_opened_it() {
    let mut harness = Harness::on_desktop();
    show_two_streams_on_one_media_channel(&mut harness);
    let red = [0xFF, 0, 0, 0xFF];
    let blue = [0, 0, 0xFF, 0xFF];

    assert!(harness.deliver_from(7, dot(red)));
    assert_eq!(harness.updates(), [(rect(0, 0, 1, 1), red.to_vec())]);
    assert!(harness.deliver_from(9, dot(blue)));
    assert_eq!(
        harness.updates(),
        [(rect(0, 0, 1, 1), blue.to_vec())],
        "another source replaces the picture of the same stream"
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §How a stream gets its video, where a stopped stream keeps its media channel, so another stream on it still fails to start, and destroying the stream closes the channel; mutant stream stop hands the media channel to another stream; mutant stream destroy keeps the media channel open
#[test]
fn media_channel_stays_with_its_stream_until_the_stream_is_destroyed() {
    let mut harness = Harness::on_desktop();
    show_two_streams_on_one_media_channel(&mut harness);

    harness.process(&stream_stop(STREAM));
    harness.process(&stream_start(OTHER_STREAM, 10, 10, 1, 1));
    assert!(harness.media_open());
    assert!(harness.deliver_from(9, dot([1, 2, 3, 0xFF])));
    assert!(
        harness.updates().is_empty(),
        "the stream that did not open the channel shows nothing"
    );

    harness.process(&stream_destroy(STREAM));
    assert!(!harness.media_open());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream timeouts, which disconnects with code 527 when a stream created more than InitialTimeout ago has no picture
#[test]
fn stream_without_a_picture_in_time_ends_the_session_with_reason_527() {
    let mut harness = Harness::with_confirmation(&caps_confirm_timeouts(1_000, 0, 0));
    harness.process(&stream_create(STREAM));
    let created = Instant::now();

    assert_eq!(harness.channel.check_timeouts(Instant::now()), Ok(()));
    let error = harness
        .channel
        .check_timeouts(created + Duration::from_millis(1_000))
        .expect_err("timed out");

    assert_eq!(error.stream_id.0, STREAM);
    assert_eq!(error.initial_timeout_ms, 1_000);
    assert_eq!(error.disconnect_reason(), 527);
    assert_eq!(STREAM_TIMEOUT_DISCONNECT_REASON, 527);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §How a stream gets its video, where nothing on the failing start of a second stream on an open media channel cancels its initial timeout, so with stream timeouts negotiated the session ends with code 527 (inferred there, not traced)
// oracle: mutant a refused stream start clears the stream's initial timeout
#[test]
fn a_stream_refused_its_media_channel_still_times_out() {
    let mut harness = Harness::with_confirmation(&caps_confirm_timeouts(1_000, 0, 0));
    show_two_streams_on_one_media_channel(&mut harness);
    let shown = Instant::now();
    assert!(harness.deliver(dot([0, 0, 0, 0xFF])));

    let error = harness
        .channel
        .check_timeouts(shown + Duration::from_millis(1_000))
        .expect_err("the refused stream times out");

    assert_eq!(error.stream_id.0, OTHER_STREAM);
    assert_eq!(error.disconnect_reason(), 527);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream timeouts, which runs the initial timeout only until the stream's first decoded frame
#[test]
fn first_picture_cancels_the_stream_timeout() {
    let mut harness = Harness::with_confirmation(&caps_confirm_timeouts(1_000, 0, 0));
    harness.process(&stream_create(STREAM));
    assert!(harness.channel.next_deadline().is_some());
    harness.process(&stream_start(STREAM, 0, 0, 1, 1));
    harness.process(&virtual_desktop_update(
        0,
        0,
        i32::from(IMAGE_WIDTH),
        i32::from(IMAGE_HEIGHT),
    ));

    assert!(harness.deliver(dot([0, 0, 0, 0xFF])));

    assert_eq!(harness.channel.next_deadline(), None);
    assert_eq!(
        harness.channel.check_timeouts(Instant::now() + Duration::from_secs(60)),
        Ok(())
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream stop and stream destroy, which cancels the stream's initial timeout
#[test]
fn stream_stop_cancels_the_stream_timeout() {
    let mut harness = Harness::with_confirmation(&caps_confirm_timeouts(1_000, 0, 0));
    harness.process(&stream_create(STREAM));

    harness.process(&stream_stop(STREAM));

    assert_eq!(
        harness.channel.check_timeouts(Instant::now() + Duration::from_secs(60)),
        Ok(())
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream timeouts, which with the report flag waits DisconnectGracePeriod after the timeout before disconnecting
#[test]
fn report_flag_delays_the_disconnect_by_the_grace_period() {
    let mut harness = Harness::with_confirmation(&caps_confirm_timeouts(1_000, 2_000, 1));
    harness.process(&stream_create(STREAM));
    let created = Instant::now();

    assert_eq!(
        harness.channel.check_timeouts(created + Duration::from_millis(1_500)),
        Ok(())
    );
    let error = harness
        .channel
        .check_timeouts(created + Duration::from_millis(3_000))
        .expect_err("timed out after the grace period");

    assert_eq!(error.stream_id.0, STREAM);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Caps confirm, where versions below 5 negotiate no stream timeouts
#[test]
fn stream_timeouts_need_capability_version_5() {
    let mut harness = Harness::confirmed(4);
    harness.process(&stream_create(STREAM));

    assert_eq!(harness.channel.next_deadline(), None);
    assert_eq!(
        harness.channel.check_timeouts(Instant::now() + Duration::from_secs(60)),
        Ok(())
    );
}

/// A decoder whose every picture is one pixel holding its own number.
struct NumberedDecoder(u8);

impl H264Decoder for NumberedDecoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Ok(DecodedFrame::new(vec![self.0, 0, 0, 0xFF], 1, 1))
    }
}

fn access_unit(ssrc: u32) -> AccessUnit {
    AccessUnit {
        timestamp: 0,
        data: vec![0, 0, 0, 1, 0x65],
        is_keyframe: true,
        ssrc,
    }
}

// oracle: spec RFC 3550 §3, where each SSRC is an independent stream whose pictures one decoder state must not mix with another's
#[test]
fn each_rtp_source_decodes_with_a_decoder_of_its_own() {
    let created = Arc::new(AtomicU8::new(1));
    let factory = {
        let created = Arc::clone(&created);
        H264DecoderFactory::new(move || {
            let number = created.fetch_add(1, Ordering::SeqCst);
            let decoder: Box<dyn H264Decoder> = Box::new(NumberedDecoder(number));
            Some(decoder)
        })
    };
    let mut decoders = SourceDecoders::new(factory, Box::new(NumberedDecoder(0)));

    let first = decoders.decode(&access_unit(7)).expect("first source picture");
    assert_eq!(first.data, [0, 0, 0, 0xFF]);

    let started = Instant::now();
    let second = loop {
        if let Some(picture) = decoders.decode(&access_unit(9)) {
            break picture;
        }
        assert!(started.elapsed() < DEADLINE, "second decoder in time");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(second.data, [1, 0, 0, 0xFF]);
    assert_eq!(
        decoders.decode(&access_unit(7)).expect("first source picture").data,
        [0, 0, 0, 0xFF]
    );
}

/// A decoder recording the first byte of each access unit it decodes.
struct RecordingDecoder(Arc<Mutex<Vec<u8>>>);

impl H264Decoder for RecordingDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        self.0.lock().unwrap().push(data[0]);
        Ok(DecodedFrame::new(vec![0, 0, 0, 0xFF], 1, 1))
    }
}

// oracle: mutant source decoders bounding the access units kept for a starting decoder by count only
#[test]
fn starting_decoder_keeps_a_bounded_number_of_bytes() {
    let first_bytes = Arc::new(Mutex::new(Vec::new()));
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Arc::new(Mutex::new(released));
    let factory = {
        let first_bytes = Arc::clone(&first_bytes);
        H264DecoderFactory::new(move || {
            // The decoder of the second source starts only once the test releases it.
            released.lock().unwrap().recv().expect("release");
            let decoder: Box<dyn H264Decoder> = Box::new(RecordingDecoder(Arc::clone(&first_bytes)));
            Some(decoder)
        })
    };
    let mut decoders = SourceDecoders::new(factory, Box::new(NumberedDecoder(0)));
    let unit = |first_byte: u8, len: usize| AccessUnit {
        timestamp: 0,
        data: vec![first_byte; len],
        is_keyframe: false,
        ssrc: 9,
    };
    assert!(
        decoders.decode(&access_unit(7)).is_some(),
        "the first source takes the ready decoder"
    );

    // Five of the largest access units while the decoder starts: more than the bytes kept, though fewer than the
    // units kept.
    for number in 1..=5 {
        assert!(decoders.decode(&unit(number, MAX_ACCESS_UNIT)).is_none());
    }
    release.send(()).expect("release");
    let started = Instant::now();
    while decoders.decode(&unit(0xEE, 1)).is_none() {
        assert!(started.elapsed() < DEADLINE, "decoder in time");
        std::thread::sleep(Duration::from_millis(5));
    }

    let large: Vec<u8> = first_bytes
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|byte| *byte != 0xEE)
        .collect();
    assert_eq!(large, [5], "the units before the overflow were dropped");
}

// oracle: spec RFC 6184 §5.6, a single NAL unit packet carrying the access unit, and reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream start and update rect for where the picture goes
#[tokio::test]
async fn srtp_video_is_painted_through_the_dsgfx_channel() {
    let (client, host, host_socket) = associated_pair(&identity(), &identity()).await;
    let keys = host.srtp_keys().expect("SRTP keys").clone();
    let profile = SrtpProfile::from_id(keys.profile).expect("implemented profile");
    let media = Arc::new(Mutex::new(MediaChannels::new()));
    // The "decoder" turns the three payload bytes after the start code and NAL header into one opaque pixel.
    let decoder = Box::new(|unit: &AccessUnit| {
        let rgb = unit.data.get(5..8)?;
        Some(VideoFrame {
            width: 1,
            height: 1,
            stride: 4,
            format: PixelFormat::Rgba32,
            timestamp: 0,
            data: vec![rgb[0], rgb[1], rgb[2], 0xFF],
        })
    });
    let stream = VideoStream {
        channel: MEDIA_CHANNEL.to_owned(),
        payload_types: vec![122],
    };
    let receiver = spawn_video_receiver(&client, stream, Arc::clone(&media), decoder).expect("receiver");
    let mut harness = Harness {
        channel: DirectStreamGraphicsChannel::new(Arc::clone(&media), vec![MEDIA_CHANNEL.to_owned()]),
        media,
    };
    harness.channel.start(CHANNEL_ID).expect("start channel");
    harness.process(&caps_confirm(3));
    harness.show(STREAM, 7, 9, 1, 1);
    let frame_ready = harness.channel.frame_ready();

    let mut sender = SrtpSender::with_profile(profile, &keys.material, DtlsSide::Server).expect("sender");
    let mut packet = vec![
        0x80,       // V=2
        0x80 | 122, // M=1, PT=122
        0x00,
        0x01, // sequence number
        0x00,
        0x00,
        0x0B,
        0xB8, // timestamp
        0x00,
        0x00,
        0x00,
        0x07, // SSRC
    ];
    packet.extend_from_slice(&[0x65, 0xAA, 0xBB, 0xCC]); // IDR slice NAL unit
    let protected = sender.protect(&packet).expect("protect");
    host_socket.send(&protected).await.expect("inject SRTP");

    tokio::time::timeout(DEADLINE, frame_ready.notified())
        .await
        .expect("picture in time");
    assert_eq!(harness.updates(), [(rect(7, 9, 8, 10), vec![0xAA, 0xBB, 0xCC, 0xFF])]);
    receiver.abort();
    drop(host);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Media channel availability, where DirectStream's report of an available media channel lets the stream on it start, and §Stream stop and stream destroy, which releases the stream's receiver
#[test]
fn reopened_channel_restarts_streams_on_the_offered_media_channel() {
    let mut harness = Harness::confirmed(2);
    harness.process(&stream_create(STREAM));
    harness.process(&stream_start(STREAM, 0, 0, 2, 2));

    harness.channel.close(CHANNEL_ID);
    assert!(!harness.media_open());

    harness.channel.start(CHANNEL_ID).expect("restart channel");
    harness.process(&caps_confirm(2));
    harness.process(&stream_create(STREAM));
    harness.process(&stream_start(STREAM, 0, 0, 2, 2));
    assert!(harness.media_open());
}

// oracle: mutant painting that consumes a stream's only picture, so a moved stream or a resized image stays unpainted
// until another picture arrives
#[test]
fn moved_stream_and_resized_image_repaint_the_last_picture() {
    let mut harness = Harness::on_desktop();
    harness.show(STREAM, 10, 20, 2, 2);
    let picture = gradient(2, 2);
    assert!(harness.deliver(picture.clone()));
    assert_eq!(harness.updates(), [(rect(10, 20, 12, 22), picture.data.clone())]);
    assert!(
        harness.updates().is_empty(),
        "a painted picture is not painted again while nothing changed"
    );

    harness.process(&stream_start(STREAM, 30, 5, 2, 2));
    assert_eq!(harness.updates(), [(rect(30, 5, 32, 7), picture.data)]);

    // The output keeps its size, so it is stretched over an image twice as large.
    let updates = harness.channel.take_updates(2 * IMAGE_WIDTH, 2 * IMAGE_HEIGHT);
    assert_eq!(updates.len(), 1);
    let (area, rgba) = &updates[0];
    assert_eq!(*area, rect(60, 10, 64, 14));
    assert_eq!(pixel_at(rgba, 4, 0, 0), [0, 0, 0x80, 0xFF]);
    assert_eq!(pixel_at(rgba, 4, 3, 3), [1, 1, 0x80, 0xFF]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Media channel availability, where DirectStream's report of an available media channel marks a stream on it, and §Stream start and update rect, which opens the media channel at stream start once it is available
#[test]
fn stream_created_after_the_last_one_was_destroyed_opens_the_offered_media_channel() {
    let mut harness = Harness::confirmed(2);
    harness.process(&stream_create(STREAM));
    harness.process(&stream_start(STREAM, 0, 0, 2, 2));
    assert!(harness.media_open());
    harness.process(&stream_destroy(STREAM));
    assert!(!harness.media_open());

    harness.process(&stream_create(OTHER_STREAM));
    harness.process(&stream_start(OTHER_STREAM, 0, 0, 2, 2));

    assert!(harness.media_open());
}
