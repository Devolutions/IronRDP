use core::num::{NonZeroU16, NonZeroUsize};

use ironrdp_core::{ReadCursor, decode, decode_cursor};
use ironrdp_pdu::codecs::rfx::{Block, CodecChannel, OperatingMode};
use ironrdp_pdu::rdp::capability_sets::{CmdFlags, EntropyBits, LargePointerSupportFlags};
use ironrdp_pdu::surface_commands::SurfaceCommand;
use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayUpdate, PixelFormat, RemoteFxCodec, UpdateEncoder, UpdateEncoderCodecs,
};
use proptest::prelude::*;

const SIZE: DesktopSize = DesktopSize { width: 64, height: 64 };

/// What one encoded frame's RemoteFX message sequence says about its mode.
#[derive(Debug, PartialEq)]
struct Frame {
    /// The TS_RFX_CONTEXT flags and TS_RFX_CHANNELS size, when the frame carries the complete encode headers.
    headers: Option<(OperatingMode, (i16, i16))>,
    frame_index: u32,
}

/// An encode header message, in the order it appears before TS_RFX_FRAME_BEGIN.
#[derive(Debug, PartialEq)]
enum Header {
    Sync,
    CodecVersions,
    Channels(Vec<(i16, i16)>),
    Context(OperatingMode),
}

/// Checks a frame's encode headers against MS-RDPRFX [3.1.8.3.1] and returns its mode and channel size.
///
/// TS_RFX_SYNC comes first, followed by TS_RFX_CHANNELS, TS_RFX_CODEC_VERSIONS and TS_RFX_CONTEXT in any order.
///
/// [3.1.8.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/028ed301-385c-4b17-84ec-0a158a22c1b2
fn read_headers(headers: &[Header]) -> Option<(OperatingMode, (i16, i16))> {
    let (first, rest) = headers.split_first()?;
    assert_eq!(
        *first,
        Header::Sync,
        "the encode headers must start with TS_RFX_SYNC: {headers:?}"
    );
    assert_eq!(
        rest.len(),
        3,
        "the encode headers must hold each message once: {headers:?}"
    );
    assert!(
        rest.contains(&Header::CodecVersions),
        "missing TS_RFX_CODEC_VERSIONS: {headers:?}"
    );
    let mode = rest.iter().find_map(|header| match header {
        Header::Context(flags) => Some(*flags),
        _ => None,
    });
    let channel = rest.iter().find_map(|header| match header {
        Header::Channels(channels) => channels.first().copied(),
        _ => None,
    });
    Some((
        mode.expect("missing TS_RFX_CONTEXT"),
        channel.expect("missing TS_RFX_CHANNELS"),
    ))
}

fn bitmap(fill: u8) -> BitmapUpdate {
    BitmapUpdate {
        x: 0,
        y: 0,
        width: NonZeroU16::new(SIZE.width).unwrap(),
        height: NonZeroU16::new(SIZE.height).unwrap(),
        format: PixelFormat::BgrX32,
        data: vec![fill; usize::from(SIZE.width) * usize::from(SIZE.height) * 4].into(),
        stride: NonZeroUsize::new(usize::from(SIZE.width) * 4).unwrap(),
    }
}

fn encoder(codec: RemoteFxCodec, codec_id: u8, mode: OperatingMode) -> UpdateEncoder {
    let mut codecs = UpdateEncoderCodecs::new();
    codecs.set_remotefx_codec(Some((EntropyBits::Rlgr3, codec_id, codec, mode)));
    UpdateEncoder::new(
        SIZE,
        CmdFlags::SET_SURFACE_BITS | CmdFlags::STREAM_SURFACE_BITS,
        codecs,
        16 * 1024 * 1024,
        0,
        0,
        LargePointerSupportFlags::empty(),
    )
    .unwrap()
}

/// Encodes a bitmap and reads back the frame's encode headers and index.
async fn next_frame(encoder: &mut UpdateEncoder, fill: u8) -> Frame {
    let fragmenter = encoder
        .update(DisplayUpdate::Bitmap(bitmap(fill)))
        .next()
        .await
        .unwrap()
        .unwrap();
    let data = super::update_data(fragmenter);
    let stream = match decode::<SurfaceCommand<'_>>(&data).unwrap() {
        SurfaceCommand::SetSurfaceBits(pdu) | SurfaceCommand::StreamSurfaceBits(pdu) => pdu,
        SurfaceCommand::FrameMarker(_) => panic!("expected a surface bits command"),
    };
    let mut cursor = ReadCursor::new(stream.extended_bitmap_data.data);
    let mut headers = Vec::new();
    let mut frame_index = None;
    while !cursor.is_empty() {
        let header = match decode_cursor::<Block<'_>>(&mut cursor).unwrap() {
            Block::Sync(_) => Header::Sync,
            Block::CodecVersions(_) => Header::CodecVersions,
            Block::Channels(channels) => Header::Channels(channels.0.iter().map(|c| (c.width, c.height)).collect()),
            Block::CodecChannel(CodecChannel::Context(context)) => Header::Context(context.flags),
            Block::CodecChannel(CodecChannel::FrameBegin(begin)) => {
                assert_eq!(frame_index, None, "one TS_RFX_FRAME_BEGIN per frame");
                frame_index = Some(begin.index);
                continue;
            }
            _ => continue,
        };
        assert_eq!(frame_index, None, "{header:?} must precede TS_RFX_FRAME_BEGIN");
        headers.push(header);
    }
    Frame {
        headers: read_headers(&headers),
        frame_index: frame_index.expect("a TS_RFX_FRAME_BEGIN"),
    }
}

async fn frames(codec: RemoteFxCodec, codec_id: u8, mode: OperatingMode) -> Vec<Frame> {
    let mut encoder = encoder(codec, codec_id, mode);
    let mut frames = Vec::new();
    for fill in [0x20, 0x80, 0xe0] {
        frames.push(next_frame(&mut encoder, fill).await);
    }
    frames
}

// oracle: spec MS-RDPRFX §2.2.1.1.1.1.1 (CODEC_MODE unset: the codec MUST operate in video mode), §3.1.8.3.1 (video
// mode sends the encode headers at the start of the stream), §3.1.1 (FrameIndex starts at 0 and grows by 1 per frame)
#[tokio::test]
async fn remotefx_streams_in_video_mode() {
    assert_eq!(
        frames(RemoteFxCodec::RemoteFx, 3, OperatingMode::empty()).await,
        [
            Frame {
                headers: Some((OperatingMode::empty(), (64, 64))),
                frame_index: 0,
            },
            Frame {
                headers: None,
                frame_index: 1,
            },
            Frame {
                headers: None,
                frame_index: 2,
            },
        ]
    );
}

// oracle: spec MS-RDPRFX §3.1.1 (FrameIndex counts every frame of the encoding session, so a resize does not restart it)
// oracle: mutant (no spec sentence requires the encode headers again after a resize; the resend keeps the schedule
// the encoder already had before RemoteFX followed the client's mode)
// mutant: the headers not sent after a resize, sent with the old size, or the frame index restarted at 0
#[tokio::test]
async fn video_mode_sends_the_encode_headers_again_after_a_resize() {
    let mut encoder = encoder(RemoteFxCodec::RemoteFx, 3, OperatingMode::empty());
    let first = next_frame(&mut encoder, 0x20).await;
    let second = next_frame(&mut encoder, 0x80).await;
    encoder.set_desktop_size(DesktopSize { width: 128, height: 96 });
    let resized = next_frame(&mut encoder, 0xe0).await;
    let after = next_frame(&mut encoder, 0x40).await;
    assert_eq!(
        [first, second, resized, after],
        [
            Frame {
                headers: Some((OperatingMode::empty(), (64, 64))),
                frame_index: 0,
            },
            Frame {
                headers: None,
                frame_index: 1,
            },
            Frame {
                headers: Some((OperatingMode::empty(), (128, 96))),
                frame_index: 2,
            },
            Frame {
                headers: None,
                frame_index: 3,
            },
        ]
    );
}

/// One step of a video-mode stream: a frame of the given fill, or a resize.
#[derive(Debug, Clone)]
enum Step {
    Frame(u8),
    Resize(u16, u16),
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    proptest::collection::vec(
        prop_oneof![
            3 => any::<u8>().prop_map(Step::Frame),
            1 => (64u16..=256, 64u16..=256).prop_map(|(width, height)| Step::Resize(width, height)),
        ],
        1..16,
    )
}

fn channel_size(size: DesktopSize) -> (i16, i16) {
    (i16::try_from(size.width).unwrap(), i16::try_from(size.height).unwrap())
}

// oracle: spec MS-RDPRFX §3.1.8.3.1 (video mode sends the encode headers at the start of the stream), §3.1.1 (FrameIndex
// starts at 0 and grows by 1 per frame over the encoding session)
// oracle: mutant (the encode headers again on the first frame after any number of resizes, with the latest size, as in
// video_mode_sends_the_encode_headers_again_after_a_resize)
// mutant: the headers on a frame with no resize before it, missing after a resize, sent with an earlier size, or the
// frame index restarted
#[test]
fn video_mode_sends_the_encode_headers_only_at_the_start_and_after_a_resize() {
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    proptest!(ProptestConfig::with_cases(64), |(steps in steps())| {
        let mut encoder = encoder(RemoteFxCodec::RemoteFx, 3, OperatingMode::empty());
        let mut size = SIZE;
        let mut headers_due = true;
        let mut frame_index = 0;
        for step in steps {
            match step {
                Step::Resize(width, height) => {
                    size = DesktopSize { width, height };
                    encoder.set_desktop_size(size);
                    headers_due = true;
                }
                Step::Frame(fill) => {
                    let frame = runtime.block_on(next_frame(&mut encoder, fill));
                    let headers = headers_due.then(|| (OperatingMode::empty(), channel_size(size)));
                    prop_assert_eq!(frame, Frame { headers, frame_index });
                    headers_due = false;
                    frame_index += 1;
                }
            }
        }
    });
}

// oracle: spec MS-RDPRFX §2.2.2.2.4 (CODEC_MODE: image mode), §3.1.8.3.1 (in image mode the encode headers MUST
// always precede an encoded frame: TS_RFX_SYNC first, then TS_RFX_CHANNELS, TS_RFX_CODEC_VERSIONS and TS_RFX_CONTEXT
// in any order). §2.2.2.3.1 has image mode ignore the frame index, so its value is not checked.
// mutant: a header dropped, TS_RFX_SYNC moved, or TS_RFX_CONTEXT written after TS_RFX_FRAME_BEGIN
#[tokio::test]
async fn image_remotefx_repeats_the_encode_headers_in_image_mode() {
    let headers: Vec<_> = frames(RemoteFxCodec::ImageRemoteFx, 5, OperatingMode::IMAGE_MODE)
        .await
        .into_iter()
        .map(|frame| frame.headers)
        .collect();
    assert_eq!(headers, [Some((OperatingMode::IMAGE_MODE, (64, 64))); 3]);
}
