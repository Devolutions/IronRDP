#![no_main]

//! Renders fuzzed MS-RDPEGDI Orders updates with an `ActiveStage`, so bitmap decoding, glyph layout, shape filling, the
//! Save Bitmap and raster operations see hostile input, and not only the order decoder.
//!
//! The first byte selects the session color depth.
//! The rest is a sequence of updates, each a little-endian 16-bit length followed by the update data, so cached
//! bitmaps, glyphs, brushes and offscreen bitmaps carry over from one update to the next.

use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::Action;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStageBuilder, DrawingOrdersConfig};
use ironrdp_svc::StaticChannelSet;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&selector, mut rest)) = data.split_first() else {
        return;
    };
    let color_depth = [8, 15, 16, 24, 32][usize::from(selector % 5)];

    let mut stage = ActiveStageBuilder {
        static_channels: StaticChannelSet::new(),
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        rdp_security: None,
    }
    .build();
    stage.set_drawing_orders(Some(DrawingOrdersConfig { color_depth }));
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);

    while let [low, high, tail @ ..] = rest {
        let length = usize::from(u16::from_le_bytes([*low, *high])).min(tail.len()).min(0x7FF0);
        let (update, next) = tail.split_at(length);
        rest = next;
        // A fast-path PDU carrying a single, uncompressed Orders update: fpOutputHeader, two-byte length,
        // updateHeader, size.
        let frame = {
            let size = u16::try_from(update.len()).expect("the update length is checked");
            let [high, low] = ((size + 6) | 0x8000).to_be_bytes();
            let mut frame = vec![0x00, high, low, 0x00];
            frame.extend_from_slice(&size.to_le_bytes());
            frame.extend_from_slice(update);
            frame
        };
        // A decode error ends the session in a client; keep going to reach more renderer states.
        let _ = stage.process(&mut image, Action::FastPath, &frame, None);
    }
});
