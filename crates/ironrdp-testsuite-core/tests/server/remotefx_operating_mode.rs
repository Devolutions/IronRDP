use core::num::{NonZeroU16, NonZeroUsize};

use ironrdp_core::{ReadCursor, decode, decode_cursor};
use ironrdp_pdu::codecs::rfx::{Block, CodecChannel, OperatingMode};
use ironrdp_pdu::rdp::capability_sets::{CmdFlags, EntropyBits, LargePointerSupportFlags};
use ironrdp_pdu::surface_commands::SurfaceCommand;
use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayUpdate, PixelFormat, RemoteFxCodec, UpdateEncoder, UpdateEncoderCodecs,
};

const SIZE: DesktopSize = DesktopSize { width: 64, height: 64 };

/// What one encoded frame's RemoteFX message sequence says about its mode.
#[derive(Debug, PartialEq)]
struct Frame {
    /// The TS_RFX_CONTEXT flags, when the frame carries the encode headers.
    context: Option<OperatingMode>,
    frame_index: u32,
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

/// Encodes three bitmaps with `codec` and reads back each frame's headers and index.
async fn frames(codec: RemoteFxCodec, codec_id: u8) -> Vec<Frame> {
    let mut codecs = UpdateEncoderCodecs::new();
    codecs.set_remotefx_codec(Some((EntropyBits::Rlgr3, codec_id, codec)));
    let mut encoder = UpdateEncoder::new(
        SIZE,
        CmdFlags::SET_SURFACE_BITS | CmdFlags::STREAM_SURFACE_BITS,
        codecs,
        16 * 1024 * 1024,
        0,
        0,
        LargePointerSupportFlags::empty(),
    )
    .unwrap();
    let mut frames = Vec::new();
    for fill in [0x20, 0x80, 0xe0] {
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
        let mut frame = Frame {
            context: None,
            frame_index: u32::MAX,
        };
        while !cursor.is_empty() {
            match decode_cursor::<Block<'_>>(&mut cursor).unwrap() {
                Block::CodecChannel(CodecChannel::Context(context)) => frame.context = Some(context.flags),
                Block::CodecChannel(CodecChannel::FrameBegin(begin)) => frame.frame_index = begin.index,
                _ => {}
            }
        }
        frames.push(frame);
    }
    frames
}

// oracle: spec MS-RDPRFX §2.2.1.1.1.1.1 (CODEC_MODE unset: the codec MUST operate in video mode), §3.1.8.3.1 (video mode sends the encode headers at the start of the stream), §3.2.1.1 (FrameIndex starts at 0 and grows by 1 per frame)
#[tokio::test]
async fn remotefx_streams_in_video_mode() {
    assert_eq!(
        frames(RemoteFxCodec::RemoteFx, 3).await,
        [
            Frame {
                context: Some(OperatingMode::empty()),
                frame_index: 0,
            },
            Frame {
                context: None,
                frame_index: 1,
            },
            Frame {
                context: None,
                frame_index: 2,
            },
        ]
    );
}

// oracle: spec MS-RDPRFX §2.2.2.2.4 (CODEC_MODE: image mode), §3.1.8.3.1 (in image mode the encode headers MUST always precede an encoded frame)
#[tokio::test]
async fn image_remotefx_repeats_the_encode_headers_in_image_mode() {
    let image = || Frame {
        context: Some(OperatingMode::IMAGE_MODE),
        frame_index: 0,
    };
    assert_eq!(
        frames(RemoteFxCodec::ImageRemoteFx, 5).await,
        [image(), image(), image()]
    );
}
