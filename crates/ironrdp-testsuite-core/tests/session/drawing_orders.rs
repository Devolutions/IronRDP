//! Rendering of MS-RDPEGDI drawing orders by `ActiveStage`.
//!
//! Each test feeds fast-path Orders updates built field by field from the specification and
//! checks the framebuffer pixels.

use ironrdp_core::encode_vec;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_pdu::Action;
use ironrdp_pdu::fast_path::{EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::rdp::capability_sets::WindowSupportLevel;
use ironrdp_pdu::window::{WindowOrder, WindowOrderBody, WindowingOrder};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput, DrawingOrdersConfig};
use ironrdp_svc::StaticChannelSet;
use proptest::prelude::*;

const SIZE: u16 = 64;
const BLACK: [u8; 4] = [0, 0, 0, 0xFF];
const RED: [u8; 4] = [0xFF, 0, 0, 0xFF];
const GREEN: [u8; 4] = [0, 0xFF, 0, 0xFF];
const BLUE: [u8; 4] = [0, 0, 0xFF, 0xFF];
const WHITE: [u8; 4] = [0xFF; 4];

fn stage(color_depth: Option<u32>) -> (ActiveStage, DecodedImage) {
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
    stage.set_drawing_orders(color_depth.map(|color_depth| DrawingOrdersConfig { color_depth }));
    let mut image = DecodedImage::new(PixelFormat::RgbA32, SIZE, SIZE);
    if color_depth.is_some() {
        // Start from opaque black.
        draw(&mut stage, &mut image, 1, &opaque_rect(0, 0, SIZE, SIZE, [0, 0, 0]));
    }
    (stage, image)
}

/// Wraps orders in a fast-path Orders update frame.
fn orders_frame(count: u16, orders: &[u8]) -> Vec<u8> {
    let mut data = count.to_le_bytes().to_vec();
    data.extend_from_slice(orders);
    let update = encode_vec(&FastPathUpdatePdu {
        fragmentation: Fragmentation::Single,
        update_code: UpdateCode::Orders,
        compression_flags: None,
        compression_type: None,
        data: &data,
    })
    .unwrap();
    let mut frame = encode_vec(&FastPathHeader::new(EncryptionFlags::empty(), update.len())).unwrap();
    frame.extend_from_slice(&update);
    frame
}

fn draw(stage: &mut ActiveStage, image: &mut DecodedImage, count: u16, orders: &[u8]) -> Vec<ActiveStageOutput> {
    stage
        .process(image, Action::FastPath, &orders_frame(count, orders), None)
        .unwrap()
}

fn pixel(image: &DecodedImage, x: usize, y: usize) -> [u8; 4] {
    let at = (y * usize::from(SIZE) + x) * 4;
    image.data()[at..at + 4].try_into().unwrap()
}

fn i16_bytes(value: u16) -> [u8; 2] {
    value.to_le_bytes()
}

/// An OpaqueRect order with every field present and a type change.
fn opaque_rect(left: u16, top: u16, width: u16, height: u16, [r, g, b]: [u8; 3]) -> Vec<u8> {
    let mut order = vec![0x09, 0x0a, 0x7f];
    for value in [left, top, width, height] {
        order.extend_from_slice(&i16_bytes(value));
    }
    order.extend_from_slice(&[r, g, b]);
    order
}

/// Wraps a secondary order body in its header.
fn secondary_order(order_type: u8, extra_flags: u16, body: &[u8]) -> Vec<u8> {
    let order_length = i16::try_from(body.len()).unwrap() - 7;
    let mut bytes = vec![0x03];
    bytes.extend_from_slice(&order_length.to_le_bytes());
    bytes.extend_from_slice(&extra_flags.to_le_bytes());
    bytes.push(order_type);
    bytes.extend_from_slice(body);
    bytes
}

fn graphics_update(outputs: &[ActiveStageOutput]) -> Option<&InclusiveRectangle> {
    outputs.iter().find_map(|output| match output {
        ActiveStageOutput::GraphicsUpdate(region) => Some(region),
        _ => None,
    })
}

// oracle: mutant guard against rendering drawing orders the client did not advertise
#[test]
fn orders_are_not_drawn_unless_enabled() {
    let (mut stage, mut image) = stage(None);
    let outputs = draw(&mut stage, &mut image, 1, &opaque_rect(0, 0, 4, 4, [0xFF, 0, 0]));
    assert!(graphics_update(&outputs).is_none());
    assert_eq!(pixel(&image, 0, 0), [0, 0, 0, 0]);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.5 (OpaqueRect fills nLeftRect, nTopRect, nWidth and nHeight)
#[test]
fn opaque_rect_fills_and_reports_damage() {
    let (mut stage, mut image) = stage(Some(32));
    let outputs = draw(&mut stage, &mut image, 1, &opaque_rect(10, 20, 30, 40, [0xFF, 0, 0]));
    assert_eq!(
        graphics_update(&outputs),
        Some(&InclusiveRectangle {
            left: 10,
            top: 20,
            right: 39,
            bottom: 59,
        })
    );
    assert_eq!(pixel(&image, 10, 20), RED);
    assert_eq!(pixel(&image, 39, 59), RED);
    assert_eq!(pixel(&image, 9, 20), BLACK);
    assert_eq!(pixel(&image, 40, 59), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2 (TS_BOUNDS: the bounding rectangle clips the order); reference
// FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/gdi/gdi.c gdi_set_bounds (right and bottom are inclusive)
#[test]
fn order_bounds_clip_drawing() {
    let (mut stage, mut image) = stage(Some(32));
    let mut order = opaque_rect(0, 0, 8, 8, [0, 0xFF, 0]);
    // TS_BOUNDS with absolute bounds (2, 2) to (3, 3), inserted after the field flags.
    order[0] |= 0x04;
    order.splice(3..3, [0x0f, 2, 0, 2, 0, 3, 0, 3, 0]);
    draw(&mut stage, &mut image, 1, &order);
    assert_eq!(pixel(&image, 2, 2), GREEN);
    assert_eq!(pixel(&image, 3, 3), GREEN);
    assert_eq!(pixel(&image, 1, 1), BLACK);
    assert_eq!(pixel(&image, 4, 4), BLACK);
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/gdi/gdi.c (gdi_decode_color reads TS_COLOR as a packed
// RGB565 value at 16 bpp); MS-RDPEGDI §2.2.2.2.1.1.1.8 describes red, green and blue bytes instead
#[test]
fn colors_follow_the_session_color_depth() {
    let (mut stage, mut image) = stage(Some(16));
    // RGB565 0xF800 is pure red.
    draw(&mut stage, &mut image, 1, &opaque_rect(0, 0, 1, 1, [0x00, 0xF8, 0x00]));
    let [r, g, b, a] = pixel(&image, 0, 0);
    assert!(0xF8 <= r, "red {r:#x}");
    assert_eq!((g, b, a), (0, 0, 0xFF));
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.3 (Cache Bitmap Revision 2, bottom-up rows) and §2.2.2.2.1.1.2.9 (MemBlt)
#[test]
fn cached_bitmap_is_drawn_by_mem_blt() {
    let (mut stage, mut image) = stage(Some(32));
    // Cache Bitmap Revision 2: cache 0, 32 bpp, CBR2_HEIGHT_SAME_AS_WIDTH; bottom row first, BGRX.
    #[rustfmt::skip]
    let body = [
        0x02, 0x10, 0x01, // width 2, bitmapLength 16, cacheIndex 1
        0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00, 0x00, // bottom row: blue, green
        0x00, 0x00, 0xff, 0x00, 0xff, 0xff, 0xff, 0x00, // top row: red, white
    ];
    let mut orders = secondary_order(0x04, (6 << 3) | (0x01 << 7), &body);
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x0d, 0xff, 0x01, // MemBlt, fields 1 to 9
        0x00, 0x00, // cacheId
        10, 0, 10, 0, 2, 0, 2, 0, // left, top, width, height
        0xcc, 0, 0, 0, 0, // SRCCOPY, nXSrc, nYSrc
        0x01, 0x00, // cacheIndex
    ]);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), RED);
    assert_eq!(pixel(&image, 11, 10), WHITE);
    assert_eq!(pixel(&image, 10, 11), BLUE);
    assert_eq!(pixel(&image, 11, 11), GREEN);
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/gdi/gdi.c (gdi_memblt passes nYSrc unchanged as a row of
// the top-down bitmap); MS-RDPEGDI §2.2.2.2.1.1.2.9 counts the same row from the bottom of a bottom-up bitmap
#[test]
fn mem_blt_source_rows_count_from_the_top() {
    let (mut stage, mut image) = stage(Some(32));
    // The 2x2 bitmap of cached_bitmap_is_drawn_by_mem_blt: red and white on top, blue and green below.
    #[rustfmt::skip]
    let body = [
        0x02, 0x10, 0x01,
        0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00, 0x00,
        0x00, 0x00, 0xff, 0x00, 0xff, 0xff, 0xff, 0x00,
    ];
    let mut orders = secondary_order(0x04, (6 << 3) | (0x01 << 7), &body);
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x0d, 0xff, 0x01, // MemBlt, fields 1 to 9
        0x00, 0x00, // cacheId
        10, 0, 10, 0, 1, 0, 1, 0, // left, top, width, height
        0xcc, 1, 0, 1, 0, // SRCCOPY, nXSrc, nYSrc
        0x01, 0x00, // cacheIndex
    ]);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), GREEN);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.7 (ScrBlt copies a screen area); mutant guard against reading pixels the
// copy already overwrote
#[test]
fn scr_blt_copies_overlapping_areas_from_the_original_pixels() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = opaque_rect(0, 0, 1, 4, [0xFF, 0, 0]);
    // ScrBlt one pixel to the right over the source.
    orders.extend_from_slice(&[0x09, 0x02, 0x7f, 1, 0, 0, 0, 4, 0, 4, 0, 0xcc, 0, 0, 0, 0]);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 0, 0), RED);
    assert_eq!(pixel(&image, 1, 0), RED);
    assert_eq!(pixel(&image, 2, 0), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.3 (BS_HATCHED, HS_HORIZONTAL); reference
// FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/gdi/gdi.c (GDI_BS_HATCHED_PATTERNS) and libfreerdp/codec/color.c
// (freerdp_image_copy_from_monochrome: clear bits take the foreground color)
#[test]
fn hatched_pat_blt_uses_fore_color_for_clear_bits() {
    let (mut stage, mut image) = stage(Some(32));
    #[rustfmt::skip]
    let order = [
        0x09, 0x01, 0xff, 0x07, // PatBlt, fields 1 to 11
        0, 0, 0, 0, 8, 0, 8, 0, 0xf0, // rectangle, PATCOPY
        0xff, 0xff, 0xff, // BackColor
        0xff, 0x00, 0x00, // ForeColor
        0, 0, 0x02, 0x00, // origin, BS_HATCHED, HS_HORIZONTAL
    ];
    draw(&mut stage, &mut image, 1, &order);
    assert_eq!(pixel(&image, 0, 3), RED);
    assert_eq!(pixel(&image, 7, 3), RED);
    assert_eq!(pixel(&image, 0, 0), WHITE);
    assert_eq!(pixel(&image, 7, 4), WHITE);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.11 (LineTo, R2_COPYPEN); reference Win32 LineTo (draws up to, but not
// including, the end point)
#[test]
fn line_to_excludes_its_end_point() {
    let (mut stage, mut image) = stage(Some(32));
    #[rustfmt::skip]
    let order = [
        0x09, 0x09, 0x5e, 0x02, // LineTo, fields 2, 3, 4, 5, 7, 10
        0, 0, 30, 0, 5, 0, 30, 0, // start (0, 30), end (5, 30)
        0x0d, // R2_COPYPEN
        0xff, 0x00, 0x00, // PenColor
    ];
    draw(&mut stage, &mut image, 1, &order);
    assert_eq!(pixel(&image, 0, 30), RED);
    assert_eq!(pixel(&image, 4, 30), RED);
    assert_eq!(pixel(&image, 5, 30), BLACK);
    assert_eq!(pixel(&image, 0, 31), BLACK);
}

/// Cache Glyph Revision 1: glyph 5 of cache 0, 8x2, top row 0xF0 and bottom row 0x0F.
fn cache_glyph() -> Vec<u8> {
    #[rustfmt::skip]
    let body = [
        0x00, 0x01, // cacheId, cGlyphs
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x02, 0x00, // cacheIndex, x, y, cx, cy
        0xf0, 0x0f, 0x00, 0x00,
    ];
    secondary_order(0x03, 0, &body)
}

/// A GlyphIndex order with white text on a blue opaque rectangle, with
/// SO_CHAR_INC_EQUAL_BM_BASE so the glyphs carry no position deltas.
fn glyph_index(bk_right: u16, op_right: u16, data: &[u8]) -> Vec<u8> {
    glyph_index_with(0x20, 0, [20, 20, bk_right, 21], [20, 20, op_right, 21], data)
}

/// A GlyphIndex order drawing white text at (20, 20), with a blue opaque rectangle.
fn glyph_index_with(fl_accel: u8, f_op_redundant: u8, background: [u16; 4], opaque: [u16; 4], data: &[u8]) -> Vec<u8> {
    let mut order = vec![0x09, 0x1b, 0xff, 0x3f, 0x38]; // fields 1-14, 20-22
    order.extend_from_slice(&[0x00, fl_accel, 0x00, f_op_redundant]); // cacheId, flAccel, ulCharInc, fOpRedundant
    order.extend_from_slice(&[0xff, 0xff, 0xff, 0x00, 0x00, 0xff]); // BackColor, ForeColor
    for value in background.into_iter().chain(opaque).chain([20, 20]) {
        order.extend_from_slice(&i16_bytes(value));
    }
    order.push(u8::try_from(data.len()).unwrap());
    order.extend_from_slice(data);
    order
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.5 (Cache Glyph Revision 1) and §2.2.2.2.1.1.2.13 (GlyphIndex: glyph indices,
// ADD fragment 0xFF and USE fragment 0xFE, SO_CHAR_INC_EQUAL_BM_BASE)
#[test]
fn glyph_index_draws_text_and_reuses_fragments() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_glyph();
    // Two glyphs, then store both as fragment 0.
    orders.extend_from_slice(&glyph_index(59, 59, &[5, 5, 0xff, 0x00, 0x02]));
    draw(&mut stage, &mut image, 2, &orders);

    assert_eq!(pixel(&image, 20, 20), WHITE);
    assert_eq!(pixel(&image, 24, 20), BLUE);
    assert_eq!(pixel(&image, 24, 21), WHITE);
    assert_eq!(pixel(&image, 28, 20), WHITE);
    assert_eq!(pixel(&image, 36, 20), BLUE);
    assert_eq!(pixel(&image, 60, 20), BLACK);

    // Only X (40) and the data change: use fragment 0.
    let order = [0x01, 0x00, 0x00, 0x28, 40, 0, 0x02, 0xfe, 0x00];
    draw(&mut stage, &mut image, 1, &order);
    assert_eq!(pixel(&image, 40, 20), WHITE);
    assert_eq!(pixel(&image, 44, 20), BLUE);
    assert_eq!(pixel(&image, 48, 20), WHITE);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.13 (GlyphIndex: glyphs are drawn within BkLeft to BkRight in BackColor, "The
// text color", and the opaque rectangle is filled with ForeColor, "Color of the opaque rectangle")
#[test]
fn glyphs_are_clipped_to_the_background_rectangle() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_glyph();
    orders.extend_from_slice(&glyph_index(29, 35, &[5, 5]));
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 28, 20), WHITE);
    // Glyph pixel outside the background rectangle, inside the opaque one.
    assert_eq!(pixel(&image, 30, 20), BLUE);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.13 (fOpRedundant: the text background is transparent); reference
// FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/gdi/graphics.c (gdi_Glyph_BeginDraw fills nothing when fOpRedundant is set)
#[test]
fn redundant_opaque_rectangle_leaves_the_background_transparent() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_glyph();
    orders.extend_from_slice(&glyph_index_with(0x20, 1, [20, 20, 59, 21], [0; 4], &[5]));
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 20, 20), WHITE);
    assert_eq!(pixel(&image, 24, 20), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.13 (glyph distances: 0x80 and an unsigned little-endian 16-bit value)
#[test]
fn glyph_distances_are_unsigned() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_glyph();
    // SO_HORIZONTAL: the first glyph moves 2 pixels, the second 65535 pixels, past the screen.
    orders.extend_from_slice(&glyph_index_with(
        0x03,
        0,
        [20, 20, 59, 21],
        [0; 4],
        &[5, 2, 5, 0x80, 0xff, 0xff],
    ));
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 22, 20), WHITE);
    // Read as signed, the second glyph would start at x = 21.
    assert_eq!(pixel(&image, 21, 20), BLACK);
    assert_eq!(pixel(&image, 26, 20), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.13 (SO_VERTICAL text runs top to bottom, and each glyph delta is the distance
// to the next glyph); reference FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/cache/glyph.c (update_glyph_offset adds the delta to y
// for SO_VERTICAL text)
#[test]
fn vertical_text_deltas_move_down() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_glyph();
    // SO_VERTICAL: the first glyph stays at (20, 20), the second starts 3 pixels below it.
    orders.extend_from_slice(&glyph_index_with(0x04, 0, [20, 20, 59, 40], [0; 4], &[5, 0, 5, 3]));
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 20, 20), WHITE);
    assert_eq!(pixel(&image, 24, 21), WHITE);
    assert_eq!(pixel(&image, 20, 23), WHITE);
    assert_eq!(pixel(&image, 24, 24), WHITE);
    // Laid out horizontally, the second glyph would cover (24, 20).
    assert_eq!(pixel(&image, 24, 20), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.13 (SO_REVERSED: horizontal text runs right to left)
#[test]
fn reversed_text_advances_left() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_glyph();
    // SO_HORIZONTAL, SO_REVERSED and SO_CHAR_INC_EQUAL_BM_BASE: the second glyph starts 8 pixels to the left.
    orders.extend_from_slice(&glyph_index_with(0x2b, 0, [10, 20, 59, 21], [0; 4], &[5, 5]));
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 20, 20), WHITE);
    assert_eq!(pixel(&image, 12, 20), WHITE);
    assert_eq!(pixel(&image, 28, 20), BLACK);
}
// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.18 (Polyline) and §2.2.2.2.1.1.1.4 (Delta-Encoded Points: zero bits, one-byte
// deltas); reference Win32 Polyline (the last point is not drawn)
#[test]
fn polyline_draws_connected_segments() {
    let (mut stage, mut image) = stage(Some(32));
    #[rustfmt::skip]
    let order = [
        0x09, 0x16, 0x77, // Polyline, fields 1, 2, 3, 5, 6, 7
        10, 0, 40, 0, // start (10, 40)
        0x0d, // R2_COPYPEN
        0xff, 0x00, 0x00, // PenColor
        2, // NumDeltaEntries
        3, 0x60, 0x05, 0x05, // cbData, zero bits (y of the first point, x of the second), deltas (+5, 0), (0, +5)
    ];
    draw(&mut stage, &mut image, 1, &order);
    assert_eq!(pixel(&image, 10, 40), RED);
    assert_eq!(pixel(&image, 15, 40), RED);
    assert_eq!(pixel(&image, 15, 44), RED);
    assert_eq!(pixel(&image, 15, 45), BLACK);
    assert_eq!(pixel(&image, 16, 40), BLACK);
    assert_eq!(pixel(&image, 10, 41), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.14 (FastIndex: opBottom -32768 takes the opaque rectangle sides flagged in
// opTop from the background rectangle; glyph indices as in GlyphIndex)
#[test]
fn fast_index_draws_cached_glyphs() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_glyph();
    let mut order = vec![0x09, 0x13, 0xff, 0x7f, 0x00]; // FastIndex, fields 1 to 15, cacheId
    order.extend_from_slice(&[0x00, 0x20]); // ulCharInc, SO_CHAR_INC_EQUAL_BM_BASE
    order.extend_from_slice(&[0xff, 0xff, 0xff, 0x00, 0x00, 0xff]); // BackColor (text), ForeColor (opaque)
    for value in [20, 20, 59, 21, 0, 0x000f, 0, 0x8000, 20, 20] {
        order.extend_from_slice(&i16_bytes(value));
    }
    order.extend_from_slice(&[2, 5, 5]); // two glyphs
    orders.extend_from_slice(&order);
    draw(&mut stage, &mut image, 2, &orders);

    assert_eq!(pixel(&image, 20, 20), WHITE);
    assert_eq!(pixel(&image, 24, 20), BLUE);
    assert_eq!(pixel(&image, 24, 21), WHITE);
    assert_eq!(pixel(&image, 28, 20), WHITE);
    assert_eq!(pixel(&image, 36, 20), BLUE);
    assert_eq!(pixel(&image, 59, 21), BLUE);
    assert_eq!(pixel(&image, 60, 20), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.15 (FastGlyph: the glyph in the data field is cached at cacheIndex, and a data
// field of only cacheIndex draws the cached glyph)
#[test]
fn fast_glyph_caches_and_reuses_its_glyph() {
    let (mut stage, mut image) = stage(Some(32));
    let mut order = vec![0x09, 0x18, 0xff, 0x7f, 0x00]; // FastGlyph, fields 1 to 15, cacheId
    order.extend_from_slice(&[0x00, 0x20]); // ulCharInc, SO_CHAR_INC_EQUAL_BM_BASE
    order.extend_from_slice(&[0xff, 0xff, 0xff, 0x00, 0x00, 0xff]); // BackColor (text), ForeColor (opaque)
    for value in [20, 20, 59, 21, 20, 20, 59, 21, 20, 20] {
        order.extend_from_slice(&i16_bytes(value));
    }
    // cacheIndex 7, x 0, y 0, cx 8, cy 2, then the 8x2 bitmap.
    order.extend_from_slice(&[7, 7, 0, 0, 8, 2, 0xf0, 0x0f]);
    draw(&mut stage, &mut image, 1, &order);
    assert_eq!(pixel(&image, 20, 20), WHITE);
    assert_eq!(pixel(&image, 24, 20), BLUE);
    assert_eq!(pixel(&image, 24, 21), WHITE);
    assert_eq!(pixel(&image, 28, 20), BLUE);

    // Only X (40) and the data change: draw glyph 7 from the cache.
    let order = [0x01, 0x00, 0x50, 40, 0, 1, 7];
    draw(&mut stage, &mut image, 1, &order);
    assert_eq!(pixel(&image, 40, 20), WHITE);
    assert_eq!(pixel(&image, 44, 20), BLUE);
    assert_eq!(pixel(&image, 44, 21), WHITE);
}

/// A Cache Brush order storing a `width` x `height` 24 bpp brush at index 3: red and green halves on the top four rows,
/// blue on the others.
fn cache_color_brush(width: u8, height: u8) -> Vec<u8> {
    let mut body = vec![0x03, 0x05, width, height, 0x00, 0x00]; // cacheIndex, BMF_24BPP, cx, cy, style, iBytes
    // Rows are sent bottom row first, pixels as blue, green, red.
    for y in (0..usize::from(height)).rev() {
        for x in 0..usize::from(width) {
            let pixel = match (y < 4, x < 4) {
                (true, true) => [0x00, 0x00, 0xff],
                (true, false) => [0x00, 0xff, 0x00],
                (false, _) => [0xff, 0x00, 0x00],
            };
            body.extend_from_slice(&pixel);
        }
    }
    body[5] = u8::try_from(body.len() - 6).unwrap_or(0);
    secondary_order(0x07, 0, &body)
}

/// A 16x16 PatBlt at (0, 0) with cached brush 3, a color brush (BS_CACHED with BMF_24BPP).
#[rustfmt::skip]
const PAT_BLT_CACHED_BRUSH: [u8; 23] = [
    0x09, 0x01, 0xff, 0x07, // PatBlt, fields 1 to 11
    0, 0, 0, 0, 16, 0, 16, 0, 0xf0, // rectangle, PATCOPY
    0, 0, 0, 0, 0, 0, // BackColor, ForeColor
    0, 0, 0x85, 0x03, // origin, BS_CACHED | BMF_24BPP, cache index
];

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.7 (Cache Brush: brushData rows bottom row first) and §2.2.2.2.1.1.2.3 (BS_CACHED
// brushes take the cache index from BrushHatch); the 8x8 brush tiles the destination
#[test]
fn cached_color_brush_tiles_the_pat_blt() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_color_brush(8, 8);
    orders.extend_from_slice(&PAT_BLT_CACHED_BRUSH);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 0, 0), RED);
    assert_eq!(pixel(&image, 4, 3), GREEN);
    assert_eq!(pixel(&image, 3, 4), BLUE);
    assert_eq!(pixel(&image, 8, 0), RED);
    assert_eq!(pixel(&image, 12, 11), GREEN);
    assert_eq!(pixel(&image, 15, 15), BLUE);
    assert_eq!(pixel(&image, 16, 0), BLACK);
}

// oracle: spec MS-RDPBCGR §2.2.7.1.7 (BRUSH_COLOR_8x8: brushes are limited to 8 by 8 pixels); mutant guard against
// drawing the first 64 pixels of a larger brush as if it were 8x8
#[test]
fn color_brushes_larger_than_eight_by_eight_are_not_drawn() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_color_brush(8, 9);
    orders.extend_from_slice(&PAT_BLT_CACHED_BRUSH);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 0, 0), BLACK);
    assert_eq!(pixel(&image, 3, 4), BLACK);
}

/// Draws a `width` x `height` 32 bpp red bitmap at (0, 0) through a Cache Bitmap Revision 1 order and a MemBlt.
fn draw_revision_1_bitmap(width: u8, height: u8) -> DecodedImage {
    let (mut stage, mut image) = stage(Some(32));
    let data = [0x00, 0x00, 0xff, 0x00].repeat(usize::from(width) * usize::from(height));
    // cacheId, pad, width, height, bpp, bitmapLength, cacheIndex
    let mut body = vec![0x00, 0x00, width, height, 32];
    body.extend_from_slice(&u16::try_from(data.len()).unwrap().to_le_bytes());
    body.extend_from_slice(&[0x01, 0x00]);
    body.extend_from_slice(&data);
    let mut orders = secondary_order(0x00, 0, &body);
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x0d, 0xff, 0x01,
        0x00, 0x00,
        0, 0, 0, 0, width, 0, height, 0, 0xcc, 0, 0, 0, 0,
        0x01, 0x00,
    ]);
    draw(&mut stage, &mut image, 2, &orders);
    image
}

// oracle: mutant guard against reading truncated padded rows as tightly packed ones, which would shift pad bytes into
// pixels; MS-RDPEGDI §2.2.2.2.1.2.2 (Cache Bitmap Revision 1 carries bitmapLength bytes of bitmap data)
#[test]
fn truncated_padded_bitmaps_are_not_cached() {
    let (mut stage, mut image) = stage(Some(32));
    // A 3x3 8 bpp bitmap needs 4 + 4 + 3 bytes padded or exactly 9 tightly packed; 10 bytes is neither.
    #[rustfmt::skip]
    let body = [
        0x00, 0x00, 3, 3, 8, 10, 0, 0x01, 0x00, // cacheId, pad, width, height, bpp, bitmapLength, cacheIndex
        249, 249, 249, 0, 249, 249, 249, 0, 249, 249,
    ];
    let mut orders = secondary_order(0x00, 0, &body);
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x0d, 0xff, 0x01,
        0x00, 0x00,
        0, 0, 0, 0, 3, 0, 3, 0, 0xcc, 0, 0, 0, 0,
        0x01, 0x00,
    ]);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 0, 0), BLACK);
    assert_eq!(pixel(&image, 2, 2), BLACK);
}

// oracle: spec MS-RDPEGDI §3.1.1.1.1 (each bitmap cache holds bitmaps of its tile size, 16x16 pixels for cache 0);
// mutant guard against storing Revision 1 bitmaps of any size
#[test]
fn revision_1_bitmaps_larger_than_their_cache_cell_are_not_cached() {
    let image = draw_revision_1_bitmap(16, 16);
    assert_eq!(pixel(&image, 15, 15), RED);

    let image = draw_revision_1_bitmap(17, 16);
    assert_eq!(pixel(&image, 0, 0), BLACK);
}

// oracle: spec MS-RDPBCGR §2.2.9.1.1.3.1.2.4 (REGULAR_COLOR_IMAGE 0x4 and REGULAR_COLOR_RUN 0x3 orders, run length in
// the low five bits) and §2.2.9.1.1.3.1.2.2 (the bitmap is stored bottom scanline first)
#[test]
fn rle_cached_bitmap_is_drawn_bottom_row_first() {
    #[rustfmt::skip]
    let rle = [
        0x82, 0x00, 0x00, 0xff, 0x00, 0xff, 0x00, // REGULAR_COLOR_IMAGE of 2: red, green (bottom row)
        0x62, 0xff, 0x00, 0x00, // REGULAR_COLOR_RUN of 2: blue (top row)
    ];
    let screen = draw_cached_bitmap(2, 2, 5, true, &rle);
    let at = |x: usize, y: usize| -> [u8; 4] {
        let at = (y * usize::from(SIZE) + x) * 4;
        screen[at..at + 4].try_into().unwrap()
    };
    assert_eq!(at(0, 0), BLUE);
    assert_eq!(at(1, 0), BLUE);
    assert_eq!(at(0, 1), RED);
    assert_eq!(at(1, 1), GREEN);
    assert_eq!(at(2, 1), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.3.2 (Create Offscreen Bitmap), §2.2.2.2.1.3.3 (Switch Surface) and
// §2.2.2.2.1.1.2.9 (MemBlt from TS_BITMAPCACHE_SCREEN_ID)
#[test]
fn offscreen_bitmap_is_drawn_then_copied_to_the_screen() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = vec![
        0x06, 0x03, 0x00, 0x04, 0x00, 0x04, 0x00, // CreateOffscreenBitmap 3, 4x4
        0x02, 0x03, 0x00, // SwitchSurface 3
    ];
    orders.extend_from_slice(&opaque_rect(0, 0, 4, 4, [0, 0xFF, 0]));
    orders.extend_from_slice(&[0x02, 0xff, 0xff]); // SwitchSurface screen
    let outputs = draw(&mut stage, &mut image, 4, &orders);
    assert!(
        graphics_update(&outputs).is_none(),
        "offscreen drawing changed the screen"
    );
    assert_eq!(pixel(&image, 0, 0), BLACK);

    mem_blt_offscreen_to_screen(&mut stage, &mut image);
    assert_eq!(pixel(&image, 8, 8), GREEN);
    assert_eq!(pixel(&image, 11, 11), GREEN);
    assert_eq!(pixel(&image, 12, 12), BLACK);
}

/// Draws offscreen bitmap 3 at (8, 8) on the screen.
fn mem_blt_offscreen_to_screen(stage: &mut ActiveStage, image: &mut DecodedImage) {
    #[rustfmt::skip]
    let mem_blt = [
        0x09, 0x0d, 0xff, 0x01,
        0xff, 0x00, // cacheId: offscreen bitmap
        8, 0, 8, 0, 4, 0, 4, 0, 0xcc, 0, 0, 0, 0,
        0x03, 0x00, // offscreen bitmap 3
    ];
    draw(stage, image, 1, &mem_blt);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.7 (ScrBlt: the source is the screen); reference
// FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/gdi/gdi.c (gdi_scrblt reads gdi->primary while drawing on an offscreen bitmap)
#[test]
fn scr_blt_onto_an_offscreen_bitmap_reads_the_screen() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = opaque_rect(0, 0, 1, 1, [0xFF, 0, 0]);
    orders.extend_from_slice(&[
        0x06, 0x03, 0x00, 0x04, 0x00, 0x04, 0x00, // CreateOffscreenBitmap 3, 4x4
        0x02, 0x03, 0x00, // SwitchSurface 3
    ]);
    // ScrBlt (0, 0) to (0, 0), 1x1.
    orders.extend_from_slice(&[0x09, 0x02, 0x7f, 0, 0, 0, 0, 1, 0, 1, 0, 0xcc, 0, 0, 0, 0]);
    orders.extend_from_slice(&[0x02, 0xff, 0xff]); // SwitchSurface screen
    draw(&mut stage, &mut image, 5, &orders);

    mem_blt_offscreen_to_screen(&mut stage, &mut image);
    assert_eq!(pixel(&image, 8, 8), RED);
    assert_eq!(pixel(&image, 9, 8), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.10 (Mem3Blt combines the source with the brush), ternary operation 0xC0
// (MERGECOPY, source AND pattern); mutant guard against dropping the brush when the source is the target itself
#[test]
fn mem3_blt_from_the_target_bitmap_keeps_its_brush() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = vec![
        0x06, 0x03, 0x00, 0x04, 0x00, 0x04, 0x00, // CreateOffscreenBitmap 3, 4x4
        0x02, 0x03, 0x00, // SwitchSurface 3
    ];
    orders.extend_from_slice(&opaque_rect(0, 0, 1, 1, [0xFF, 0xFF, 0xFF]));
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x0e, 0xff, 0x83, 0x00, // Mem3Blt, fields 1 to 10 and 16
        0xff, 0x00, // cacheId: offscreen bitmap
        1, 0, 0, 0, 1, 0, 1, 0, // left 1, top 0, 1x1
        0xc0, 0, 0, 0, 0, // MERGECOPY, nXSrc, nYSrc
        0x00, 0x00, 0x00, // BackColor
        0xff, 0x00, 0x00, // ForeColor: the solid brush
        0x03, 0x00, // offscreen bitmap 3
    ]);
    orders.extend_from_slice(&[0x02, 0xff, 0xff]); // SwitchSurface screen
    draw(&mut stage, &mut image, 5, &orders);

    mem_blt_offscreen_to_screen(&mut stage, &mut image);
    assert_eq!(pixel(&image, 8, 8), WHITE);
    assert_eq!(pixel(&image, 9, 8), RED);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.3 (CBR2_DO_NOT_CACHE places the bitmap in the last cache entry) and
// §2.2.2.2.1.1.2.9 (MemBlt cacheIndex BITMAPCACHE_WAITING_LIST_INDEX)
#[test]
fn waiting_list_bitmap_is_drawn_by_mem_blt() {
    let (mut stage, mut image) = stage(Some(32));
    // Cache Bitmap Revision 2: cache 1, 32 bpp, CBR2_HEIGHT_SAME_AS_WIDTH and CBR2_DO_NOT_CACHE.
    let body = [0x01, 0x04, 0x00, 0x00, 0x00, 0xff, 0x00]; // width 1, bitmapLength 4, cacheIndex 0, red
    let mut orders = secondary_order(0x04, 1 | (6 << 3) | (0x11 << 7), &body);
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x0d, 0xff, 0x01, // MemBlt, fields 1 to 9
        0x01, 0x00, // cacheId
        10, 0, 10, 0, 1, 0, 1, 0, // left, top, width, height
        0xcc, 0, 0, 0, 0, // SRCCOPY, nXSrc, nYSrc
        0xff, 0x7f, // BITMAPCACHE_WAITING_LIST_INDEX
    ]);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), RED);
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/cache/bitmap.c (update_gdi_cache_bitmap_v2 decodes a 16 bpp
// bitmap as 15 bpp in a 15 bpp session)
#[test]
fn sixteen_bpp_bitmap_in_a_fifteen_bpp_session_is_rgb555() {
    let (mut stage, mut image) = stage(Some(15));
    // Cache Bitmap Revision 2: cache 0, 16 bpp, CBR2_HEIGHT_SAME_AS_WIDTH; 0x7C00 is red in RGB555.
    let body = [0x01, 0x02, 0x01, 0x00, 0x7c]; // width 1, bitmapLength 2, cacheIndex 1
    let mut orders = secondary_order(0x04, (4 << 3) | (0x01 << 7), &body);
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x0d, 0xff, 0x01,
        0x00, 0x00,
        10, 0, 10, 0, 1, 0, 1, 0,
        0xcc, 0, 0, 0, 0,
        0x01, 0x00,
    ]);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), RED);
}

// oracle: spec MS-RDPERP §2.2.1.3 (windowing orders share the Orders update with drawing orders)
#[test]
fn windowing_orders_are_forwarded_alongside_drawing_orders() {
    let (mut stage, mut image) = stage(Some(32));
    stage.set_window_support_level(Some(WindowSupportLevel::Supported));
    let window = WindowingOrder::Window(WindowOrder {
        window_id: 7,
        is_new: false,
        body: WindowOrderBody::Deleted,
    });
    let mut orders = opaque_rect(0, 0, 1, 1, [0xFF, 0, 0]);
    orders.extend_from_slice(&encode_vec(&window).unwrap());
    let outputs = draw(&mut stage, &mut image, 2, &orders);
    assert!(outputs.iter().any(|output| matches!(
        output,
        ActiveStageOutput::WindowingOrders(orders) if orders == core::slice::from_ref(&window)
    )));
    assert_eq!(pixel(&image, 0, 0), RED);
}

// oracle: mutant guard against forwarding windowing orders, or failing the update, when Window List support was not
// negotiated, while the drawing orders beside them are still drawn
#[test]
fn windowing_orders_are_dropped_without_window_support() {
    let (mut stage, mut image) = stage(Some(32));
    let window = WindowingOrder::Window(WindowOrder {
        window_id: 7,
        is_new: false,
        body: WindowOrderBody::Deleted,
    });
    let mut orders = opaque_rect(0, 0, 1, 1, [0xFF, 0, 0]);
    orders.extend_from_slice(&encode_vec(&window).unwrap());
    let outputs = draw(&mut stage, &mut image, 2, &orders);
    assert!(
        !outputs
            .iter()
            .any(|output| matches!(output, ActiveStageOutput::WindowingOrders(_)))
    );
    assert_eq!(pixel(&image, 0, 0), RED);
}

// oracle: mutant guard against drawing over the software pointer, or copying it: drawing erases the pointer, draws,
// redraws the pointer on top and reports the area it covers
#[test]
fn orders_draw_under_the_software_pointer() {
    let mut stage = ActiveStageBuilder {
        static_channels: StaticChannelSet::new(),
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: true,
        rdp_security: None,
    }
    .build();
    stage.set_drawing_orders(Some(DrawingOrdersConfig { color_depth: 32 }));
    let mut image = DecodedImage::new(PixelFormat::RgbA32, SIZE, SIZE);
    draw(&mut stage, &mut image, 1, &opaque_rect(0, 0, SIZE, SIZE, [0, 0, 0]));
    // An opaque white 1x1 pointer at (10, 10).
    image
        .update_pointer(std::sync::Arc::new(DecodedPointer {
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            bitmap_data: vec![0xff; 4],
        }))
        .unwrap();
    image.move_pointer(10, 10).unwrap();
    assert_eq!(pixel(&image, 10, 10), WHITE);

    let mut orders = opaque_rect(8, 8, 4, 4, [0xFF, 0, 0]);
    // ScrBlt, fields 1 to 7: copy (8, 8, 4, 4) to (30, 30).
    orders.extend_from_slice(&[0x09, 0x02, 0x7f, 30, 0, 30, 0, 4, 0, 4, 0, 0xcc, 8, 0, 8, 0]);
    let outputs = draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), WHITE);
    assert_eq!(pixel(&image, 11, 11), RED);
    assert_eq!(pixel(&image, 32, 32), RED);
    let damage = graphics_update(&outputs).unwrap();
    assert!(damage.left <= 8 && damage.top <= 8 && 33 <= damage.right && 33 <= damage.bottom);
}

// oracle: mutant guard against ending the session, or drawing, when a MemBlt names an empty cache entry
#[test]
fn missing_cache_entries_are_skipped() {
    let (mut stage, mut image) = stage(Some(32));
    #[rustfmt::skip]
    let mem_blt = [
        0x09, 0x0d, 0xff, 0x01, 0x01, 0x00,
        0, 0, 0, 0, 4, 0, 4, 0, 0xcc, 0, 0, 0, 0, 0x09, 0x00,
    ];
    let outputs = draw(&mut stage, &mut image, 1, &mem_blt);
    assert!(graphics_update(&outputs).is_none());
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.1.7 (DSTINVERT 0x55, PATINVERT 0x5A and the generic ternary operation 0x96)
#[test]
fn raster_operations_combine_pattern_and_destination() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = opaque_rect(0, 0, 3, 1, [0xF0, 0xCC, 0xAA]);
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        // DstBlt DSTINVERT over the first pixel.
        0x09, 0x00, 0x1f, 0, 0, 0, 0, 1, 0, 1, 0, 0x55,
        // PatBlt PATINVERT with a solid brush over the second pixel.
        0x09, 0x01, 0x5f, 0x00, 1, 0, 0, 0, 1, 0, 1, 0, 0x5a, 0x0f, 0x0f, 0x0f,
        // PatBlt with the generic operation 0x96 (P ^ S ^ D, no source) over the third pixel.
        0x01, 0x11, 0x00, 2, 0, 0x96,
    ]);
    draw(&mut stage, &mut image, 4, &orders);
    assert_eq!(pixel(&image, 0, 0), [0x0F, 0x33, 0x55, 0xFF]);
    assert_eq!(pixel(&image, 1, 0), [0xFF, 0xC3, 0xA5, 0xFF]);
    assert_eq!(pixel(&image, 2, 0), [0xFF, 0xC3, 0xA5, 0xFF]);
}

/// The destination rectangle (2, 2, 11, 11) of a multi-rectangle order, followed by its other fields.
const MULTI_DESTINATION: [u8; 8] = [2, 0, 2, 0, 11, 0, 11, 0];

/// `nDeltaEntries` and the CodedDeltaList of two rectangles inside [`MULTI_DESTINATION`]: (2, 2, 3, 3), then
/// (10, 10, 3, 3), whose left and top are deltas from the first and whose width and height repeat it.
const TWO_DELTA_RECTANGLES: [u8; 10] = [2, 7, 0, 0x03, 2, 2, 3, 3, 8, 8];

/// Checks that the two rectangles of [`TWO_DELTA_RECTANGLES`] were drawn with `first` and `second` at their top-left
/// pixel and `inner` two pixels in, and that the rest of [`MULTI_DESTINATION`] was not drawn.
fn assert_two_rectangles(image: &DecodedImage, [first, inner]: [[u8; 4]; 2], second: [u8; 4]) {
    assert_eq!(pixel(image, 2, 2), first);
    assert_eq!(pixel(image, 4, 4), inner);
    assert_eq!(pixel(image, 10, 10), second);
    assert_eq!(pixel(image, 5, 5), BLACK);
    assert_eq!(pixel(image, 6, 2), BLACK);
    assert_eq!(pixel(image, 13, 10), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.6 (MultiOpaqueRect: the color in three single-byte fields) and §2.2.2.2.1.1.1.5
// (Delta-Encoded Rectangles: zero bits, deltas from the previous rectangle); reference
// FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/gdi/gdi.c (gdi_multi_opaque_rect fills each delta rectangle)
#[test]
fn multi_opaque_rect_fills_each_delta_rectangle() {
    let (mut stage, mut image) = stage(Some(32));
    let mut order = vec![0x09, 0x12, 0xff, 0x01]; // MultiOpaqueRect, fields 1 to 9
    order.extend_from_slice(&MULTI_DESTINATION);
    order.extend_from_slice(&[0xff, 0x00, 0x00]); // RedOrPaletteIndex, Green, Blue
    order.extend_from_slice(&TWO_DELTA_RECTANGLES);
    draw(&mut stage, &mut image, 1, &order);
    assert_two_rectangles(&image, [RED, RED], RED);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.2 (MultiDstBlt: the delta rectangles bound the destination) and
// §2.2.2.2.1.1.1.7 (WHITENESS 0xFF)
#[test]
fn multi_dst_blt_draws_each_delta_rectangle() {
    let (mut stage, mut image) = stage(Some(32));
    let mut order = vec![0x09, 0x0f, 0x7f]; // MultiDstBlt, fields 1 to 7
    order.extend_from_slice(&MULTI_DESTINATION);
    order.push(0xff); // WHITENESS
    order.extend_from_slice(&TWO_DELTA_RECTANGLES);
    draw(&mut stage, &mut image, 1, &order);
    assert_two_rectangles(&image, [WHITE, WHITE], WHITE);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.4 (MultiPatBlt) and §2.2.2.2.1.1.2.3 (BS_PATTERN: BrushHatch holds the bottom
// row and BrushExtra rows 6 to 0); reference FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/gdi/gdi.c (BS_PATTERN brushes go
// through freerdp_image_copy_from_monochrome, so set bits take the background color)
#[test]
fn multi_pat_blt_fills_each_delta_rectangle_with_a_pattern_brush() {
    let (mut stage, mut image) = stage(Some(32));
    let mut order = vec![0x09, 0x10, 0xff, 0x3f]; // MultiPatBlt, fields 1 to 14
    order.extend_from_slice(&MULTI_DESTINATION);
    order.push(0xf0); // PATCOPY
    order.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x00, 0x00]); // BackColor, ForeColor
    // Origin, BS_PATTERN, then rows 7 down to 0: the left half of rows 0 to 3 is set.
    order.extend_from_slice(&[0, 0, 0x03, 0x00, 0x00, 0x00, 0x00, 0xf0, 0xf0, 0xf0, 0xf0]);
    order.extend_from_slice(&TWO_DELTA_RECTANGLES);
    draw(&mut stage, &mut image, 1, &order);
    // (2, 2) and (10, 10) are set pattern bits, (4, 4) a clear one.
    assert_two_rectangles(&image, [WHITE, RED], WHITE);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.8 (MultiScrBlt: nXSrc and nYSrc locate the source of the destination
// rectangle, and the delta rectangles bound it)
#[test]
fn multi_scr_blt_copies_into_each_delta_rectangle() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = opaque_rect(30, 30, 3, 3, [0xff, 0, 0]);
    orders.extend_from_slice(&opaque_rect(38, 38, 3, 3, [0, 0xff, 0]));
    // MultiScrBlt, fields 1 to 9, SRCCOPY from (30, 30).
    orders.extend_from_slice(&[0x09, 0x11, 0xff, 0x01]);
    orders.extend_from_slice(&MULTI_DESTINATION);
    orders.extend_from_slice(&[0xcc, 30, 0, 30, 0]);
    orders.extend_from_slice(&TWO_DELTA_RECTANGLES);
    draw(&mut stage, &mut image, 3, &orders);
    assert_two_rectangles(&image, [RED, RED], GREEN);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.7 (Cache Brush: BMF_1BPP brushData holds 8 rows, bottom row first) and
// §2.2.2.2.1.1.2.3 (TS_CACHED_BRUSH with BMF_1BPP in the low nibble); reference FreeRDP/FreeRDP@16a7c2ec2fd0
// libfreerdp/gdi/gdi.c (cached monochrome brushes are drawn as BS_PATTERN ones: set bits take the background color)
#[test]
fn cached_monochrome_brush_tiles_the_pat_blt() {
    let (mut stage, mut image) = stage(Some(32));
    // Brush 2: the left half of rows 0 to 3 is set, sent bottom row first.
    let mut orders = secondary_order(
        0x07,
        0,
        &[
            0x02, 0x01, 8, 8, 0x00, 8, 0x00, 0x00, 0x00, 0x00, 0xf0, 0xf0, 0xf0, 0xf0,
        ],
    );
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x01, 0xff, 0x07, // PatBlt, fields 1 to 11
        0, 0, 0, 0, 16, 0, 16, 0, 0xf0, // rectangle, PATCOPY
        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, // BackColor, ForeColor
        0, 0, 0x81, 0x02, // origin, BS_CACHED | BMF_1BPP, cache index
    ]);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 0, 0), WHITE);
    assert_eq!(pixel(&image, 4, 0), RED);
    assert_eq!(pixel(&image, 0, 4), RED);
    assert_eq!(pixel(&image, 8, 3), WHITE);
    assert_eq!(pixel(&image, 12, 11), RED);
    assert_eq!(pixel(&image, 16, 0), BLACK);
}

/// A Cache Color Table order storing, at `cache_index`, a table that maps 249 to green and 252 to white.
fn cache_color_table(cache_index: u8) -> Vec<u8> {
    let mut body = vec![cache_index];
    body.extend_from_slice(&256u16.to_le_bytes());
    let mut quads = [0u8; 256 * 4];
    // TS_COLOR_QUAD: blue, green, red, pad.
    quads[249 * 4..249 * 4 + 3].copy_from_slice(&[0x00, 0xff, 0x00]);
    quads[252 * 4..252 * 4 + 3].copy_from_slice(&[0xff, 0xff, 0xff]);
    body.extend_from_slice(&quads);
    secondary_order(0x01, 0, &body)
}

/// A Cache Bitmap Revision 2 order storing a 2x1 8 bpp bitmap of palette indices 249 and 252 at cache 0, index 1,
/// then a MemBlt drawing it at (10, 10) with `color_table`.
fn cached_8_bpp_bitmap_drawn_with(color_table: u8) -> Vec<u8> {
    // cache 0, 8 bpp (BMF_8BPP 3); width 2, height 1, bitmapLength 4, cacheIndex 1; the row is padded to 4 bytes.
    let mut orders = secondary_order(0x04, 3 << 3, &[0x02, 0x01, 0x04, 0x01, 249, 252, 0, 0]);
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x0d, 0xff, 0x01, // MemBlt, fields 1 to 9
        0x00, color_table, // cacheId: the bitmap cache in the low byte, the color table in the high byte
        10, 0, 10, 0, 2, 0, 1, 0, // left, top, width, height
        0xcc, 0, 0, 0, 0, // SRCCOPY, nXSrc, nYSrc
        0x01, 0x00, // cacheIndex
    ]);
    orders
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.4 (Cache Color Table stores TS_COLOR_QUAD entries at cacheIndex) and
// §2.2.2.2.1.1.2.9 (the high byte of the MemBlt cacheId selects the color table)
#[test]
fn mem_blt_draws_an_8_bpp_bitmap_with_the_cached_color_table() {
    let (mut stage, mut image) = stage(Some(8));
    let mut orders = cache_color_table(1);
    orders.extend_from_slice(&cached_8_bpp_bitmap_drawn_with(1));
    draw(&mut stage, &mut image, 3, &orders);
    assert_eq!(pixel(&image, 10, 10), GREEN);
    assert_eq!(pixel(&image, 11, 10), WHITE);
}

// oracle: mutant guard against using a color table the server never sent; the session palette starts as the
// Windows default palette (249 is red, 252 blue), which the renderer falls back to
#[test]
fn mem_blt_uses_the_session_palette_without_a_cached_color_table() {
    let (mut stage, mut image) = stage(Some(8));
    let mut orders = cache_color_table(1);
    orders.extend_from_slice(&cached_8_bpp_bitmap_drawn_with(2));
    draw(&mut stage, &mut image, 3, &orders);
    assert_eq!(pixel(&image, 10, 10), RED);
    assert_eq!(pixel(&image, 11, 10), BLUE);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.4 (cacheIndex "MUST be in the range 0 to 5"); mutant guard against storing
// tables past the six-entry cache
#[test]
fn color_tables_outside_the_cache_are_ignored() {
    let (mut stage, mut image) = stage(Some(8));
    let mut orders = cache_color_table(6);
    orders.extend_from_slice(&cached_8_bpp_bitmap_drawn_with(6));
    draw(&mut stage, &mut image, 3, &orders);
    assert_eq!(pixel(&image, 10, 10), RED);
}

/// Wraps orders in a slow-path Orders update (TS_UPDATE_ORDERS_PDU_DATA) frame.
fn slow_path_orders_frame(count: u16, orders: &[u8]) -> Vec<u8> {
    use std::borrow::Cow;

    use ironrdp_pdu::mcs::SendDataIndication;
    use ironrdp_pdu::rdp::client_info::CompressionType;
    use ironrdp_pdu::rdp::headers::{
        CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
    };
    use ironrdp_pdu::x224::X224;

    // updateType UPDATETYPE_ORDERS, pad2OctetsA, numberOrders, pad2OctetsB.
    let mut update = vec![0x00, 0x00, 0x00, 0x00];
    update.extend_from_slice(&count.to_le_bytes());
    update.extend_from_slice(&[0x00, 0x00]);
    update.extend_from_slice(orders);
    let header = ShareControlHeader {
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: ShareDataPdu::Update(update),
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: CompressionType::K8,
        }),
        pdu_source: 1002,
        share_id: 1,
    };
    encode_vec(&X224(SendDataIndication {
        initiator_id: 1002,
        channel_id: 1003,
        user_data: Cow::Owned(encode_vec(&header).unwrap()),
    }))
    .unwrap()
}

// oracle: spec MS-RDPEGDI §2.2.2.1 (slow-path Orders update) and MS-RDPERP §2.2.1.3 (windowing orders share the Orders
// update with drawing orders)
#[test]
fn slow_path_orders_are_drawn_and_forward_windowing_orders() {
    let (mut stage, mut image) = stage(Some(32));
    stage.set_window_support_level(Some(WindowSupportLevel::Supported));
    let window = WindowingOrder::Window(WindowOrder {
        window_id: 7,
        is_new: false,
        body: WindowOrderBody::Deleted,
    });
    let mut orders = opaque_rect(0, 0, 1, 1, [0xFF, 0, 0]);
    orders.extend_from_slice(&encode_vec(&window).unwrap());
    let outputs = stage
        .process(&mut image, Action::X224, &slow_path_orders_frame(2, &orders), None)
        .unwrap();
    assert!(outputs.iter().any(|output| matches!(
        output,
        ActiveStageOutput::WindowingOrders(orders) if orders == core::slice::from_ref(&window)
    )));
    assert!(graphics_update(&outputs).is_some());
    assert_eq!(pixel(&image, 0, 0), RED);
}

/// A Cache Bitmap Revision 2 order storing a 1x1 32 bpp `[r, g, b]` bitmap in entry 1 of cache 0.
fn cache_one_pixel([r, g, b]: [u8; 3]) -> Vec<u8> {
    secondary_order(0x04, (6 << 3) | (0x01 << 7), &[0x01, 0x04, 0x01, b, g, r, 0x00])
}

/// A MemBlt order copying entry 1 of bitmap cache 0, 1x1, to (10, 10).
#[rustfmt::skip]
const MEM_BLT_ONE_PIXEL: [u8; 21] = [
    0x09, 0x0d, 0xff, 0x01,
    0x00, 0x00, // cacheId
    10, 0, 10, 0, 1, 0, 1, 0, 0xcc, 0, 0, 0, 0,
    0x01, 0x00, // cacheIndex
];

// oracle: spec MS-RDPBCGR §1.3.1.3 (Deactivation-Reactivation Sequence: capabilities, and so the caches, are negotiated
// again); mutant guard against keeping the renderer and its caches across reactivation
#[test]
fn reactivation_stops_drawing_orders_and_empties_the_caches() {
    let (mut stage, mut image) = stage(Some(32));
    draw(&mut stage, &mut image, 1, &cache_one_pixel([0xFF, 0, 0]));

    assert!(stage.reactivate(1003, 1002, 1, false, false, 1600));
    draw(&mut stage, &mut image, 1, &opaque_rect(0, 0, 1, 1, [0, 0xFF, 0]));
    assert_eq!(pixel(&image, 0, 0), BLACK);

    stage.set_drawing_orders(Some(DrawingOrdersConfig { color_depth: 32 }));
    draw(&mut stage, &mut image, 1, &MEM_BLT_ONE_PIXEL);
    assert_eq!(pixel(&image, 10, 10), BLACK);
    draw(&mut stage, &mut image, 1, &opaque_rect(0, 0, 1, 1, [0, 0xFF, 0]));
    assert_eq!(pixel(&image, 0, 0), GREEN);
}

/// Encodes a value as a Four-Byte Unsigned Encoding of at most two bytes ([MS-RDPEGDI] 2.2.2.2.1.2.1.4).
fn four_byte_unsigned(value: usize) -> Vec<u8> {
    let value = u16::try_from(value).unwrap();
    if value < 0x40 {
        vec![u8::try_from(value).unwrap()]
    } else {
        let [low, high] = value.to_le_bytes();
        assert!(high < 0x40);
        vec![0x40 | high, low]
    }
}

/// Encodes a value as a Two-Byte Unsigned Encoding ([MS-RDPEGDI] 2.2.2.2.1.2.1.2).
fn two_byte_unsigned(value: u16) -> Vec<u8> {
    let [low, high] = value.to_le_bytes();
    if value < 0x80 {
        vec![low]
    } else {
        vec![0x80 | high, low]
    }
}

/// Draws a `width` x `height` bitmap at (0, 0) through a Cache Bitmap Revision 2 order and a MemBlt, and returns the
/// screen.
fn draw_cached_bitmap(width: u8, height: u8, bpp_id: u16, compressed: bool, data: &[u8]) -> Vec<u8> {
    let (mut stage, mut image) = stage(Some(32));
    // CBR2_NO_BITMAP_COMPRESSION_HDR, so compressed data follows the order fields directly.
    let flags = if compressed { 0x08 } else { 0x00 };
    let mut body = vec![width, height];
    body.extend_from_slice(&four_byte_unsigned(data.len()));
    body.push(0x01); // cacheIndex
    body.extend_from_slice(data);
    let mut orders = secondary_order(
        if compressed { 0x05 } else { 0x04 },
        (bpp_id << 3) | (flags << 7),
        &body,
    );
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x0d, 0xff, 0x01,
        0x00, 0x00,
        0, 0, 0, 0, width, 0, height, 0, 0xcc, 0, 0, 0, 0,
        0x01, 0x00,
    ]);
    draw(&mut stage, &mut image, 2, &orders);
    image.data().to_vec()
}

proptest! {
    // oracle: property round-trip; generated pixels encoded uncompressed (MS-RDPEGDI 2.2.2.2.1.2.3, bottom row first),
    // as interleaved RLE (MS-RDPBCGR 2.2.9.1.1.3.1.2.4, REGULAR_COLOR_IMAGE runs) and as RDP 6.0 planar (MS-RDPEGDI
    // 2.2.2.5.1) all decode, through the renderer, back to the generated pixels
    #[test]
    fn compressed_cached_bitmaps_draw_like_uncompressed_ones(
        (width, height, pixels) in (1u8..=8, 1u8..=8).prop_flat_map(|(width, height)| {
            let count = usize::from(width) * usize::from(height);
            (Just(width), Just(height), proptest::collection::vec(any::<[u8; 3]>(), count))
        }),
        planar_rle in any::<bool>(),
    ) {
        use ironrdp_graphics::rdp6::{BitmapStreamEncoder, RgbChannels};

        // Every encoding stores the bottom row first, so generated pixel i lands on row height - 1 - i / width.
        let bgr: Vec<u8> = pixels.iter().flat_map(|&[r, g, b]| [b, g, r]).collect();
        let uncompressed = draw_cached_bitmap(width, height, 5, false, &bgr);
        for (i, &[r, g, b]) in pixels.iter().enumerate() {
            let x = i % usize::from(width);
            let y = usize::from(height) - 1 - i / usize::from(width);
            let at = (y * usize::from(SIZE) + x) * 4;
            prop_assert_eq!(&uncompressed[at..at + 4], &[r, g, b, 0xFF][..], "pixel ({}, {})", x, y);
        }
        let mut rle = Vec::new();
        for run in bgr.chunks(31 * 3) {
            rle.push(0x80 | u8::try_from(run.len() / 3).unwrap()); // REGULAR_COLOR_IMAGE
            rle.extend_from_slice(run);
        }
        prop_assert_eq!(&draw_cached_bitmap(width, height, 5, true, &rle), &uncompressed);

        let rgb: Vec<u8> = pixels.iter().flatten().copied().collect();
        let mut planar = vec![0; rgb.len() * 2 + 64];
        let length = BitmapStreamEncoder::new(usize::from(width), usize::from(height))
            .encode_bitmap::<RgbChannels>(&rgb, &mut planar, planar_rle)
            .unwrap();
        planar.truncate(length);
        prop_assert_eq!(
            draw_cached_bitmap(width, height, 6, true, &planar),
            uncompressed
        );
    }
}

/// A drawing order whose fields are all present, with arbitrary values a server controls.
fn arbitrary_order() -> impl Strategy<Value = Vec<u8>> {
    let small_index = prop_oneof![0u16..4, any::<u16>()];
    let bitmap_cache_id = prop_oneof![0u8..4, Just(0xFF), any::<u8>()];
    let primary = |header: &'static [u8], len: usize| {
        proptest::collection::vec(any::<u8>(), len).prop_map(move |fields| [header, &fields].concat())
    };
    prop_oneof![
        primary(&[0x09, 0x00, 0x1f], 9),            // DstBlt
        primary(&[0x09, 0x01, 0xff, 0x0f], 26),     // PatBlt
        primary(&[0x09, 0x02, 0x7f], 13),           // ScrBlt
        primary(&[0x09, 0x09, 0xff, 0x03], 19),     // LineTo
        primary(&[0x09, 0x0a, 0x7f], 11),           // OpaqueRect
        primary(&[0x0d, 0x0a, 0x7f, 0x0f], 8 + 11), // OpaqueRect with absolute bounds
        (
            bitmap_cache_id.clone(),
            small_index.clone(),
            proptest::collection::vec(any::<u8>(), 13)
        )
            .prop_map(|(cache_id, index, fields)| {
                // MemBlt
                [
                    &[0x09, 0x0d, 0xff, 0x01, cache_id, 0][..],
                    &fields,
                    &index.to_le_bytes(),
                ]
                .concat()
            }),
        (
            bitmap_cache_id,
            small_index.clone(),
            proptest::collection::vec(any::<u8>(), 30)
        )
            .prop_map(|(cache_id, index, fields)| {
                // Mem3Blt
                [
                    &[0x09, 0x0e, 0xff, 0xff, 0x00, cache_id, 0][..],
                    &fields,
                    &index.to_le_bytes(),
                ]
                .concat()
            }),
        (
            prop_oneof![0u8..2, 0u8..12],
            any::<u8>(),
            proptest::collection::vec(any::<u8>(), 39),
            proptest::collection::vec(prop_oneof![0u8..4, any::<u8>()], 0..32)
        )
            .prop_map(|(cache_id, fl_accel, fields, data)| {
                // GlyphIndex, glyph data included
                let length = u8::try_from(data.len()).unwrap();
                [
                    &[0x09, 0x1b, 0xff, 0xff, 0x3f, cache_id, fl_accel][..],
                    &fields,
                    &[length],
                    &data,
                ]
                .concat()
            }),
        prop_oneof![Just(0xFFFF), 0u16..4, any::<u16>()].prop_map(|id| {
            // SwitchSurface
            [&[0x02][..], &id.to_le_bytes()].concat()
        }),
        (0u16..4, 0u16..=2048, 0u16..=64).prop_map(|(id, cx, cy)| {
            // CreateOffscreenBitmap, without a delete list
            [&[0x06][..], &id.to_le_bytes(), &cx.to_le_bytes(), &cy.to_le_bytes()].concat()
        }),
        (
            prop_oneof![0u8..2, 0u8..11],
            prop_oneof![0u16..4, 0u16..300],
            any::<i16>(),
            any::<i16>(),
            0u16..=16,
            0u16..=16
        )
            .prop_flat_map(|(cache_id, index, x, y, cx, cy)| {
                let bitmap = (usize::from(cx).div_ceil(8) * usize::from(cy)).next_multiple_of(4);
                proptest::collection::vec(any::<u8>(), bitmap).prop_map(move |bitmap| {
                    // Cache Glyph Revision 1
                    let mut body = vec![cache_id, 1];
                    for value in [index, x.cast_unsigned(), y.cast_unsigned(), cx, cy] {
                        body.extend_from_slice(&value.to_le_bytes());
                    }
                    body.extend_from_slice(&bitmap);
                    secondary_order(0x03, 0, &body)
                })
            }),
        (
            0u16..4,
            prop_oneof![Just(3u16), Just(4), Just(5), Just(6)],
            any::<bool>(),
            1u8..=8,
            1u8..=8,
            small_index,
            proptest::collection::vec(any::<u8>(), 0..300)
        )
            .prop_map(|(cache_id, bpp_id, do_not_cache, width, height, index, data)| {
                // Cache Bitmap Revision 2, uncompressed
                let flags = if do_not_cache { 0x10 } else { 0x00 };
                let mut body = vec![width, height];
                body.extend_from_slice(&four_byte_unsigned(data.len()));
                body.extend_from_slice(&two_byte_unsigned(index & 0x7FFF));
                body.extend_from_slice(&data);
                secondary_order(0x04, cache_id | (bpp_id << 3) | (flags << 7), &body)
            }),
        (
            any::<(u16, u16)>(),
            any::<u8>(),
            prop_oneof![1u8..=2, any::<u8>()],
            any::<[u8; 3]>(),
            proptest::collection::vec(any::<(i8, i8)>().prop_map(|(x, y)| (x / 2, y / 2)), 1..12)
        )
            .prop_map(|(start, rop2, fill_mode, color, deltas)| {
                // PolygonSC
                polygon_sc(start, rop2, fill_mode, color, &deltas)
            }),
        (
            any::<[u8; 4]>(),
            any::<[u8; 19]>(),
            proptest::collection::vec(any::<(i8, i8)>().prop_map(|(x, y)| (x / 2, y / 2)), 1..12)
        )
            .prop_map(|(start, fields, deltas)| {
                // PolygonCB
                let count = u8::try_from(deltas.len()).unwrap();
                [
                    &[0x09, 0x15, 0xff, 0x1f][..],
                    &start,
                    &fields,
                    &[count],
                    &coded_delta_list(&deltas),
                ]
                .concat()
            }),
        (any::<[u8; 8]>(), any::<u8>(), 0u8..=3, any::<[u8; 3]>()).prop_map(|(bounds, rop2, fill_mode, color)| {
            // EllipseSC
            [&[0x09, 0x19, 0x7f][..], &bounds, &[rop2, fill_mode], &color].concat()
        }),
        primary(&[0x09, 0x1a, 0xff, 0x1f], 27), // EllipseCB
        (
            prop_oneof![0u32..20_000, any::<u32>()],
            any::<[u16; 4]>(),
            prop_oneof![0u8..=1, any::<u8>()]
        )
            .prop_map(|(position, bounds, operation)| save_bitmap(position, bounds, operation)),
        (
            prop_oneof![Just(0u8), Just(1), Just(3)],
            prop_oneof![Just(8u8), Just(16), Just(24), Just(32)],
            (1u16..=8, 1u16..=8),
            proptest::collection::vec(any::<u8>(), 0..300)
        )
            .prop_map(|(codec_id, bpp, size, data)| cache_bitmap_v3(codec_id, bpp, size, &[], &data)),
    ]
}

proptest! {
    // oracle: mutant guard against reporting damage outside the screen, or panicking, for orders a hostile server
    // controls: arbitrary coordinates, cache identifiers, indices, glyph data, shapes, saved bitmaps and offscreen
    // bitmaps; the drawing_orders_render fuzz target covers crashes more widely but does not check the damage
    #[test]
    fn arbitrary_orders_stay_on_the_screen(
        color_depth in prop_oneof![Just(8u32), Just(15), Just(16), Just(24), Just(32)],
        orders in proptest::collection::vec(arbitrary_order(), 1..24),
    ) {
        let (mut stage, mut image) = stage(Some(color_depth));
        for order in &orders {
            // Each order goes in its own update, so an order the decoder rejects does not hide the others.
            let Ok(outputs) = stage.process(&mut image, Action::FastPath, &orders_frame(1, order), None) else {
                continue;
            };
            if let Some(region) = graphics_update(&outputs) {
                prop_assert!(region.left <= region.right && region.right < SIZE, "{region:?}");
                prop_assert!(region.top <= region.bottom && region.bottom < SIZE, "{region:?}");
            }
        }
    }
}

/// Encodes points as a CodedDeltaList ([MS-RDPEGDI] 2.2.2.2.1.1.1.4 Delta-Encoded Points): the cbData byte, the zero
/// bits, then a one-byte delta for each nonzero coordinate.
fn coded_delta_list(deltas: &[(i8, i8)]) -> Vec<u8> {
    let mut zero_bits = vec![0u8; deltas.len().div_ceil(4)];
    let mut values = Vec::new();
    for (index, &(x, y)) in deltas.iter().enumerate() {
        for (bit, value) in [(0x80u8, x), (0x40, y)] {
            assert!((-64..64).contains(&value), "one-byte deltas hold 7 bits");
            if value == 0 {
                zero_bits[index / 4] |= bit >> (2 * (index % 4));
            } else {
                values.push(value.cast_unsigned() & 0x7F);
            }
        }
    }
    let mut list = vec![u8::try_from(zero_bits.len() + values.len()).unwrap()];
    list.extend_from_slice(&zero_bits);
    list.extend_from_slice(&values);
    list
}

/// A PolygonSC order with every field present and a type change.
fn polygon_sc(start: (u16, u16), rop2: u8, fill_mode: u8, [r, g, b]: [u8; 3], deltas: &[(i8, i8)]) -> Vec<u8> {
    let mut order = vec![0x09, 0x14, 0x7f];
    order.extend_from_slice(&i16_bytes(start.0));
    order.extend_from_slice(&i16_bytes(start.1));
    order.extend_from_slice(&[rop2, fill_mode, r, g, b, u8::try_from(deltas.len()).unwrap()]);
    order.extend_from_slice(&coded_delta_list(deltas));
    order
}

/// Adds absolute TS_BOUNDS to a primary order whose field flags take `field_bytes` bytes.
fn with_bounds(mut order: Vec<u8>, field_bytes: usize, [left, top, right, bottom]: [u16; 4]) -> Vec<u8> {
    order[0] |= 0x04;
    let mut bounds = vec![0x0f];
    for value in [left, top, right, bottom] {
        bounds.extend_from_slice(&i16_bytes(value));
    }
    order.splice(2 + field_bytes..2 + field_bytes, bounds);
    order
}

const R2_COPYPEN: u8 = 0x0d;
const ALTERNATE: u8 = 0x01;
const WINDING: u8 = 0x02;

/// The triangle (10, 10), (18, 10), (10, 18).
const TRIANGLE: [(i8, i8); 2] = [(8, 0), (-8, 8)];

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.16 (PolygonSC: a polygon from xStart, yStart through the delta-encoded points,
// filled with BrushColor); reference Win32 GDI filled shapes (a pixel is filled when its center is inside, so the
// right and bottom edges are left out); the expected pixels are hand-derived: the hypotenuse crosses row y at
// x = 27.5 - y, so the row's last pixel is 26 - y
#[test]
fn polygon_sc_fills_the_pixels_whose_centers_are_inside() {
    let (mut stage, mut image) = stage(Some(32));
    draw(
        &mut stage,
        &mut image,
        1,
        &polygon_sc((10, 10), R2_COPYPEN, ALTERNATE, [0xFF, 0, 0], &TRIANGLE),
    );
    assert_eq!(pixel(&image, 10, 10), RED);
    assert_eq!(pixel(&image, 16, 10), RED);
    assert_eq!(pixel(&image, 17, 10), BLACK);
    assert_eq!(pixel(&image, 13, 13), RED);
    assert_eq!(pixel(&image, 14, 13), BLACK);
    assert_eq!(pixel(&image, 10, 16), RED);
    assert_eq!(pixel(&image, 10, 17), BLACK);
    assert_eq!(pixel(&image, 9, 10), BLACK);
    assert_eq!(pixel(&image, 10, 9), BLACK);
}

/// A 12x12 square from (20, 20) and, inside it, a 6x6 square wound the same way, as one closed path.
const NESTED_SQUARES: [(i8, i8); 9] = [
    (12, 0),
    (0, 12),
    (-12, 0),
    (0, -12),
    (3, 3),
    (6, 0),
    (0, 6),
    (-6, 0),
    (0, -6),
];

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.1.9 (ALTERNATE: a point is inside when a ray from it crosses the outline an odd
// number of times; the inner square is crossed twice)
#[test]
fn alternate_fill_leaves_doubly_wound_areas_empty() {
    let (mut stage, mut image) = stage(Some(32));
    draw(
        &mut stage,
        &mut image,
        1,
        &polygon_sc((20, 20), R2_COPYPEN, ALTERNATE, [0xFF, 0, 0], &NESTED_SQUARES),
    );
    assert_eq!(pixel(&image, 21, 26), RED);
    assert_eq!(pixel(&image, 26, 26), BLACK);
    assert_eq!(pixel(&image, 30, 30), RED);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.1.9 (WINDING: a point is inside when the windings of the outline a ray from it
// crosses do not cancel out; both squares wind the same way)
#[test]
fn winding_fill_fills_doubly_wound_areas() {
    let (mut stage, mut image) = stage(Some(32));
    draw(
        &mut stage,
        &mut image,
        1,
        &polygon_sc((20, 20), R2_COPYPEN, WINDING, [0xFF, 0, 0], &NESTED_SQUARES),
    );
    assert_eq!(pixel(&image, 21, 26), RED);
    assert_eq!(pixel(&image, 26, 26), RED);
    assert_eq!(pixel(&image, 30, 30), RED);
    assert_eq!(pixel(&image, 32, 26), BLACK);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.1.6 (R2_XORPEN 0x07 is DPx: red XOR yellow is green, and the pixels the polygon
// does not cover keep their color)
#[test]
fn polygon_combines_its_color_with_the_destination_through_its_rop2() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = opaque_rect(10, 10, 20, 20, [0xFF, 0, 0]);
    orders.extend_from_slice(&polygon_sc((10, 10), 0x07, ALTERNATE, [0xFF, 0xFF, 0], &TRIANGLE));
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), GREEN);
    assert_eq!(pixel(&image, 13, 13), GREEN);
    assert_eq!(pixel(&image, 14, 13), RED);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2 (TS_BOUNDS: the bounding rectangle, right and bottom inclusive, clips the
// order)
#[test]
fn polygon_is_clipped_by_the_order_bounds() {
    let (mut stage, mut image) = stage(Some(32));
    let order = with_bounds(
        polygon_sc((10, 10), R2_COPYPEN, ALTERNATE, [0xFF, 0, 0], &TRIANGLE),
        1,
        [12, 11, 13, 12],
    );
    let outputs = draw(&mut stage, &mut image, 1, &order);
    assert_eq!(
        graphics_update(&outputs),
        Some(&InclusiveRectangle {
            left: 12,
            top: 11,
            right: 13,
            bottom: 12,
        })
    );
    assert_eq!(pixel(&image, 12, 11), RED);
    assert_eq!(pixel(&image, 13, 12), RED);
    assert_eq!(pixel(&image, 11, 11), BLACK);
    assert_eq!(pixel(&image, 14, 11), BLACK);
    assert_eq!(pixel(&image, 12, 10), BLACK);
    assert_eq!(pixel(&image, 12, 13), BLACK);
}

/// A PolygonCB order with every field present and a BS_HATCHED HS_HORIZONTAL brush whose origin is (0, 0): row 3 of
/// every 8 takes the foreground color, red, and the others the background color, white.
fn polygon_cb_hatched(start: (u16, u16), rop2: u8, deltas: &[(i8, i8)]) -> Vec<u8> {
    let mut order = vec![0x09, 0x15, 0xff, 0x1f];
    order.extend_from_slice(&i16_bytes(start.0));
    order.extend_from_slice(&i16_bytes(start.1));
    order.extend_from_slice(&[rop2, ALTERNATE]);
    order.extend_from_slice(&[0xff, 0xff, 0xff]); // BackColor
    order.extend_from_slice(&[0xff, 0x00, 0x00]); // ForeColor
    order.extend_from_slice(&[0, 0, 0x02, 0x00]); // BrushOrgX, BrushOrgY, BS_HATCHED, HS_HORIZONTAL
    order.extend_from_slice(&[0; 7]); // BrushExtra
    order.push(u8::try_from(deltas.len()).unwrap());
    order.extend_from_slice(&coded_delta_list(deltas));
    order
}

/// An 8x8 square.
const SQUARE: [(i8, i8); 3] = [(8, 0), (0, 8), (-8, 0)];

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.17 (PolygonCB: the brush fills the polygon, and the high bit of bRop2 selects
// the background mode of hatched brushes); reference FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/core/orders.c
// (update_read_polygon_cb_order: a set high bit is BACKMODE_TRANSPARENT)
#[test]
fn polygon_cb_background_mode_follows_the_high_bit_of_its_rop2() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = polygon_cb_hatched((0, 0), R2_COPYPEN, &SQUARE);
    orders.extend_from_slice(&polygon_cb_hatched((16, 0), 0x80 | R2_COPYPEN, &SQUARE));
    draw(&mut stage, &mut image, 2, &orders);
    // Opaque: the background rows take the background color.
    assert_eq!(pixel(&image, 0, 3), RED);
    assert_eq!(pixel(&image, 7, 3), RED);
    assert_eq!(pixel(&image, 0, 0), WHITE);
    assert_eq!(pixel(&image, 7, 7), WHITE);
    assert_eq!(pixel(&image, 8, 3), BLACK);
    // Transparent: the background rows are left as they were.
    assert_eq!(pixel(&image, 16, 3), RED);
    assert_eq!(pixel(&image, 23, 3), RED);
    assert_eq!(pixel(&image, 16, 0), BLACK);
    assert_eq!(pixel(&image, 23, 7), BLACK);
}

const NO_FILL: u8 = 0x00;

/// An EllipseSC order with every field present and a type change, R2_COPYPEN.
fn ellipse_sc(bounds: [u16; 4], fill_mode: u8, color: [u8; 3]) -> Vec<u8> {
    ellipse_sc_with_rop2(bounds, R2_COPYPEN, fill_mode, color)
}

/// An EllipseSC order with every field present and a type change.
fn ellipse_sc_with_rop2([left, top, right, bottom]: [u16; 4], rop2: u8, fill_mode: u8, [r, g, b]: [u8; 3]) -> Vec<u8> {
    let mut order = vec![0x09, 0x19, 0x7f];
    for value in [left, top, right, bottom] {
        order.extend_from_slice(&i16_bytes(value));
    }
    order.extend_from_slice(&[rop2, fill_mode, r, g, b]);
    order
}

const R2_XORPEN: u8 = 0x07;

/// The inclusive rectangle of an ellipse 11 pixels wide and 7 high, centered on (15, 13).
const ELLIPSE_BOUNDS: [u16; 4] = [10, 10, 20, 16];

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.19 (EllipseSC: the ellipse is inscribed in the inclusive rectangle, and NOFILL
// draws only its outline); the ellipse touches each side of its rectangle at the side's middle pixel
#[test]
fn ellipse_outline_touches_its_rectangle_and_leaves_the_inside() {
    let (mut stage, mut image) = stage(Some(32));
    let outputs = draw(
        &mut stage,
        &mut image,
        1,
        &ellipse_sc(ELLIPSE_BOUNDS, NO_FILL, [0xFF, 0, 0]),
    );
    assert_eq!(
        graphics_update(&outputs),
        Some(&InclusiveRectangle {
            left: 10,
            top: 10,
            right: 20,
            bottom: 16,
        })
    );
    for (x, y) in [(10, 13), (20, 13), (15, 10), (15, 16)] {
        assert_eq!(pixel(&image, x, y), RED, "({x}, {y})");
    }
    for (x, y) in [(15, 13), (11, 13), (15, 11), (10, 10), (20, 16)] {
        assert_eq!(pixel(&image, x, y), BLACK, "({x}, {y})");
    }
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.19 (EllipseSC: NOFILL draws the outline through bRop2) and MS-RDPEGDI
// §2.2.2.2.1.1.1.6 (R2_XORPEN); on black, XOR leaves the same pixels as a copy only if no pixel is painted twice
#[test]
fn ellipse_outline_paints_each_pixel_once() {
    let mut images = [R2_COPYPEN, R2_XORPEN].map(|rop2| {
        let (mut stage, mut image) = stage(Some(32));
        draw(
            &mut stage,
            &mut image,
            1,
            &ellipse_sc_with_rop2(ELLIPSE_BOUNDS, rop2, NO_FILL, [0xFF, 0, 0]),
        );
        image
    });
    let [copy, xor] = &mut images;
    assert_eq!(pixel(copy, 10, 13), RED);
    assert!(copy.data() == xor.data(), "XOR painted some outline pixel twice");
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.19 (EllipseSC: ALTERNATE fills the ellipse inscribed in the inclusive
// rectangle); the corners of the rectangle are outside the ellipse
#[test]
fn filled_ellipse_covers_its_inside() {
    let (mut stage, mut image) = stage(Some(32));
    draw(
        &mut stage,
        &mut image,
        1,
        &ellipse_sc(ELLIPSE_BOUNDS, ALTERNATE, [0xFF, 0, 0]),
    );
    for (x, y) in [(10, 13), (20, 13), (15, 10), (15, 16), (15, 13), (11, 13), (15, 11)] {
        assert_eq!(pixel(&image, x, y), RED, "({x}, {y})");
    }
    for (x, y) in [
        (10, 10),
        (20, 10),
        (10, 16),
        (20, 16),
        (9, 13),
        (21, 13),
        (15, 9),
        (15, 17),
    ] {
        assert_eq!(pixel(&image, x, y), BLACK, "({x}, {y})");
    }
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.19 (EllipseSC) and §2.2.2.2.1.1.2 (TS_BOUNDS clips the order): the rows of a
// filled ellipse above the bounds are left as they were
#[test]
fn filled_ellipse_is_clipped_by_the_top_of_its_bounds() {
    let (mut stage, mut image) = stage(Some(32));
    let order = with_bounds(ellipse_sc(ELLIPSE_BOUNDS, ALTERNATE, [0xFF, 0, 0]), 1, [0, 13, 63, 63]);
    draw(&mut stage, &mut image, 1, &order);
    for (x, y) in [(10, 13), (15, 13), (20, 13), (15, 16)] {
        assert_eq!(pixel(&image, x, y), RED, "({x}, {y})");
    }
    for (x, y) in [(15, 10), (15, 11), (15, 12)] {
        assert_eq!(pixel(&image, x, y), BLACK, "({x}, {y})");
    }
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.20 (EllipseCB: a BS_SOLID brush fills with ForeColor, as for PatBlt) and
// §2.2.2.2.1.1.2 (TS_BOUNDS clips the order)
#[test]
fn ellipse_cb_fills_with_its_brush_within_the_bounds() {
    let (mut stage, mut image) = stage(Some(32));
    let mut order = vec![0x09, 0x1a, 0xff, 0x1f];
    for value in ELLIPSE_BOUNDS {
        order.extend_from_slice(&i16_bytes(value));
    }
    order.extend_from_slice(&[R2_COPYPEN, WINDING]);
    order.extend_from_slice(&[0xff, 0x00, 0x00]); // BackColor
    order.extend_from_slice(&[0x00, 0xff, 0x00]); // ForeColor
    order.extend_from_slice(&[0, 0, 0x00, 0x00]); // BrushOrgX, BrushOrgY, BS_SOLID, BrushHatch
    order.extend_from_slice(&[0; 7]); // BrushExtra
    let order = with_bounds(order, 2, [0, 0, 15, 63]);
    draw(&mut stage, &mut image, 1, &order);
    assert_eq!(pixel(&image, 10, 13), GREEN);
    assert_eq!(pixel(&image, 15, 13), GREEN);
    assert_eq!(pixel(&image, 16, 13), BLACK);
    assert_eq!(pixel(&image, 20, 13), BLACK);
}

/// An EllipseCB order with every field present and the brush of [`polygon_cb_hatched`]: row 3 of every 8 takes the
/// foreground color, red, and the others the background color, white.
fn ellipse_cb_hatched([left, top, right, bottom]: [u16; 4], rop2: u8) -> Vec<u8> {
    let mut order = vec![0x09, 0x1a, 0xff, 0x1f];
    for value in [left, top, right, bottom] {
        order.extend_from_slice(&i16_bytes(value));
    }
    order.extend_from_slice(&[rop2, ALTERNATE]);
    order.extend_from_slice(&[0xff, 0xff, 0xff]); // BackColor
    order.extend_from_slice(&[0xff, 0x00, 0x00]); // ForeColor
    order.extend_from_slice(&[0, 0, 0x02, 0x00]); // BrushOrgX, BrushOrgY, BS_HATCHED, HS_HORIZONTAL
    order.extend_from_slice(&[0; 7]); // BrushExtra
    order
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.20 (EllipseCB: the high bit of bRop2 selects the TRANSPARENT or OPAQUE
// background mode, and the low 5 bits the ROP2 operation)
#[test]
fn ellipse_cb_background_mode_follows_the_high_bit_of_its_rop2() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = ellipse_cb_hatched([0, 0, 15, 15], R2_COPYPEN);
    orders.extend_from_slice(&ellipse_cb_hatched([16, 0, 31, 15], 0x80 | R2_COPYPEN));
    draw(&mut stage, &mut image, 2, &orders);
    // Opaque: the background rows take the background color.
    assert_eq!(pixel(&image, 8, 3), RED);
    assert_eq!(pixel(&image, 8, 7), WHITE);
    // Transparent: the background rows are left as they were.
    assert_eq!(pixel(&image, 24, 3), RED);
    assert_eq!(pixel(&image, 24, 7), BLACK);
}

/// A SaveBitmap order with every field present and a type change.
fn save_bitmap(position: u32, [left, top, right, bottom]: [u16; 4], operation: u8) -> Vec<u8> {
    let mut order = vec![0x09, 0x0b, 0x3f];
    order.extend_from_slice(&position.to_le_bytes());
    for value in [left, top, right, bottom] {
        order.extend_from_slice(&i16_bytes(value));
    }
    order.push(operation);
    order
}

const SV_SAVEBITS: u8 = 0x00;
const SV_RESTOREBITS: u8 = 0x01;

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.12 (SaveBitmap: SV_SAVEBITS stores the inclusive rectangle at
// SavedBitmapPosition, and SV_RESTOREBITS draws back what was stored there)
#[test]
fn save_bitmap_restores_what_it_saved() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = opaque_rect(4, 4, 1, 3, [0xFF, 0, 0]);
    orders.extend_from_slice(&opaque_rect(5, 4, 2, 3, [0, 0xFF, 0]));
    orders.extend_from_slice(&save_bitmap(0, [4, 4, 6, 6], SV_SAVEBITS));
    orders.extend_from_slice(&opaque_rect(0, 0, 16, 16, [0, 0, 0xFF]));
    draw(&mut stage, &mut image, 4, &orders);
    assert_eq!(pixel(&image, 4, 4), BLUE);

    let outputs = draw(&mut stage, &mut image, 1, &save_bitmap(0, [4, 4, 6, 6], SV_RESTOREBITS));
    assert_eq!(
        graphics_update(&outputs),
        Some(&InclusiveRectangle {
            left: 4,
            top: 4,
            right: 6,
            bottom: 6,
        })
    );
    assert_eq!(pixel(&image, 4, 4), RED);
    assert_eq!(pixel(&image, 4, 6), RED);
    assert_eq!(pixel(&image, 5, 4), GREEN);
    assert_eq!(pixel(&image, 6, 6), GREEN);
    assert_eq!(pixel(&image, 7, 4), BLUE);
    assert_eq!(pixel(&image, 4, 7), BLUE);
}

/// Saves a 3x40 rectangle at (0, 0) whose top 20 rows are red and bottom 20 rows green, at `position`, then covers the
/// screen in blue.
fn save_two_strips(stage: &mut ActiveStage, image: &mut DecodedImage, position: u32) {
    let mut orders = opaque_rect(0, 0, 3, 20, [0xFF, 0, 0]);
    orders.extend_from_slice(&opaque_rect(0, 20, 3, 20, [0, 0xFF, 0]));
    orders.extend_from_slice(&save_bitmap(position, [0, 0, 2, 39], SV_SAVEBITS));
    orders.extend_from_slice(&opaque_rect(0, 0, SIZE, SIZE, [0, 0, 0xFF]));
    draw(stage, image, 4, &orders);
}

// oracle: spec MS-RDPEGDI §4.5 (Save Bitmap Example: the rectangle is cut into strips of desktopSaveYGranularity rows,
// 20 as advertised, stored side by side from the position)
#[test]
fn save_bitmap_stores_strips_side_by_side() {
    let (mut stage, mut image) = stage(Some(32));
    save_two_strips(&mut stage, &mut image, 0);
    // A 6x20 rectangle at the same position covers both strips.
    draw(
        &mut stage,
        &mut image,
        1,
        &save_bitmap(0, [10, 0, 15, 19], SV_RESTOREBITS),
    );
    assert_eq!(pixel(&image, 10, 0), RED);
    assert_eq!(pixel(&image, 12, 19), RED);
    assert_eq!(pixel(&image, 13, 0), GREEN);
    assert_eq!(pixel(&image, 15, 19), GREEN);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.12 (Y = [SavedBitmapPosition / (480 * YGranularity)] * YGranularity, and
// X = [SavedBitmapPosition - (Y * 480)] / YGranularity) and §4.5 (a strip that does not fit in the 480 pixels of a band
// continues at the start of the next band)
#[test]
fn save_bitmap_continues_strips_on_the_next_band() {
    let (mut stage, mut image) = stage(Some(32));
    // X = 477 in the first band: the first strip fills its last 3 columns, and the second starts the next band.
    save_two_strips(&mut stage, &mut image, 477 * 20);
    // Y = 20, X = 0.
    draw(
        &mut stage,
        &mut image,
        1,
        &save_bitmap(480 * 20, [10, 0, 12, 19], SV_RESTOREBITS),
    );
    assert_eq!(pixel(&image, 10, 0), GREEN);
    assert_eq!(pixel(&image, 12, 19), GREEN);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2 (TS_BOUNDS clips the order); mutant guard against restoring outside the bounds
#[test]
fn save_bitmap_restores_within_the_order_bounds() {
    let (mut stage, mut image) = stage(Some(32));
    save_two_strips(&mut stage, &mut image, 0);
    let order = with_bounds(save_bitmap(0, [0, 0, 2, 39], SV_RESTOREBITS), 1, [0, 0, 1, 63]);
    draw(&mut stage, &mut image, 1, &order);
    assert_eq!(pixel(&image, 1, 0), RED);
    assert_eq!(pixel(&image, 1, 39), GREEN);
    assert_eq!(pixel(&image, 2, 0), BLUE);
}

// oracle: mutant guard against clipping a save to the order bounds, which MS-RDPEGDI §2.2.2.2.1.1.2 applies to what an
// order renders: a save renders nothing, so the whole rectangle is saved
#[test]
fn save_bitmap_saves_the_whole_rectangle_whatever_the_bounds() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = opaque_rect(0, 0, 3, 3, [0xFF, 0, 0]);
    orders.extend_from_slice(&with_bounds(save_bitmap(0, [0, 0, 2, 2], SV_SAVEBITS), 1, [0, 0, 0, 0]));
    orders.extend_from_slice(&opaque_rect(0, 0, 16, 16, [0, 0, 0xFF]));
    orders.extend_from_slice(&save_bitmap(0, [0, 0, 2, 2], SV_RESTOREBITS));
    draw(&mut stage, &mut image, 4, &orders);
    assert_eq!(pixel(&image, 0, 0), RED);
    assert_eq!(pixel(&image, 2, 2), RED);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.12 (SaveBitmap saves and restores "a rectangle of the screen image")
#[test]
fn save_bitmap_works_on_the_screen_while_an_offscreen_bitmap_is_the_target() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = opaque_rect(0, 0, 1, 1, [0xFF, 0, 0]);
    orders.extend_from_slice(&[
        0x06, 0x03, 0x00, 0x04, 0x00, 0x04, 0x00, // CreateOffscreenBitmap 3, 4x4
        0x02, 0x03, 0x00, // SwitchSurface 3
    ]);
    orders.extend_from_slice(&save_bitmap(0, [0, 0, 0, 0], SV_SAVEBITS));
    orders.extend_from_slice(&opaque_rect(0, 0, 4, 4, [0, 0xFF, 0]));
    orders.extend_from_slice(&[0x02, 0xff, 0xff]); // SwitchSurface screen
    orders.extend_from_slice(&opaque_rect(0, 0, 1, 1, [0, 0, 0xFF]));
    orders.extend_from_slice(&[0x02, 0x03, 0x00]); // SwitchSurface 3
    orders.extend_from_slice(&save_bitmap(0, [0, 0, 0, 0], SV_RESTOREBITS));
    orders.extend_from_slice(&[0x02, 0xff, 0xff]); // SwitchSurface screen
    draw(&mut stage, &mut image, 10, &orders);
    assert_eq!(pixel(&image, 0, 0), RED, "the screen pixel was saved and restored");

    mem_blt_offscreen_to_screen(&mut stage, &mut image);
    assert_eq!(pixel(&image, 8, 8), GREEN, "the offscreen bitmap was left alone");
}

// The marker sits outside `proptest!`, where clippy rejects non-ASCII text.
// oracle: property round-trip (MS-RDPEGDI §2.2.2.2.1.1.2.12: SV_RESTOREBITS draws back what SV_SAVEBITS stored at the
// same SavedBitmapPosition), for rectangles of one to three strips anywhere in the first 20 bands
proptest! {
    #[test]
    fn save_bitmap_round_trips_any_rectangle(
        (left, width) in (0u16..SIZE).prop_flat_map(|left| (Just(left), 1..=(SIZE - left).min(24))),
        (top, height) in (0u16..SIZE).prop_flat_map(|top| (Just(top), 1..=(SIZE - top).min(60))),
        band in 0u32..20,
        column in 0u32..480,
        inner in (0u16..SIZE, 0u16..SIZE),
    ) {
        let (mut stage, mut image) = stage(Some(32));
        // A green square in a red rectangle, so a shifted or flipped restore does not match.
        let mut orders = opaque_rect(left, top, width, height, [0xFF, 0, 0]);
        orders.extend_from_slice(&opaque_rect(inner.0, inner.1, 4, 4, [0, 0xFF, 0]));
        let position = band * 20 * 480 + column * 20;
        let rect = [left, top, left + width - 1, top + height - 1];
        orders.extend_from_slice(&save_bitmap(position, rect, SV_SAVEBITS));
        orders.extend_from_slice(&opaque_rect(0, 0, SIZE, SIZE, [0, 0, 0xFF]));
        orders.extend_from_slice(&save_bitmap(position, rect, SV_RESTOREBITS));
        draw(&mut stage, &mut image, 5, &orders);
        for y in top..top + height {
            for x in left..left + width {
                let green = (inner.0..inner.0 + 4).contains(&x) && (inner.1..inner.1 + 4).contains(&y);
                let expected = if green { GREEN } else { RED };
                prop_assert_eq!(pixel(&image, usize::from(x), usize::from(y)), expected, "({}, {})", x, y);
            }
        }
    }
}

// oracle: mutant guard against ending the session, or drawing, when a SaveBitmap restores before anything was saved
#[test]
fn save_bitmap_restore_without_a_save_draws_nothing() {
    let (mut stage, mut image) = stage(Some(32));
    let outputs = draw(&mut stage, &mut image, 1, &save_bitmap(0, [0, 0, 3, 3], SV_RESTOREBITS));
    assert!(graphics_update(&outputs).is_none());
    assert_eq!(pixel(&image, 0, 0), BLACK);
}

/// A Cache Bitmap Revision 3 order storing a `width` x `height` bitmap in entry 1 of cache 0, with `header` as its
/// exBitmapDataHeader unless it is empty.
fn cache_bitmap_v3(codec_id: u8, bpp: u8, size: (u16, u16), header: &[u8], data: &[u8]) -> Vec<u8> {
    cache_bitmap_v3_with_flags(0, codec_id, bpp, size, header, data)
}

/// [`cache_bitmap_v3`] with `flags` in the high bits of extraFlags, such as CBR3_DO_NOT_CACHE.
fn cache_bitmap_v3_with_flags(
    flags: u16,
    codec_id: u8,
    bpp: u8,
    (width, height): (u16, u16),
    header: &[u8],
    data: &[u8],
) -> Vec<u8> {
    let mut body = vec![0x01, 0x00]; // cacheIndex
    body.extend_from_slice(&[0; 8]); // key1, key2
    body.extend_from_slice(&[bpp, u8::from(!header.is_empty()), 0x00, codec_id]);
    body.extend_from_slice(&width.to_le_bytes());
    body.extend_from_slice(&height.to_le_bytes());
    body.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
    body.extend_from_slice(header);
    body.extend_from_slice(data);
    // extraFlags: cache 0, CBR23_32BPP.
    secondary_order(0x08, (6 << 3) | (flags << 7), &body)
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.8 (CBR3_DO_NOT_CACHE: the bitmap goes to the last cache entry) and
// §2.2.2.2.1.1.2.9 (MemBlt cacheIndex BITMAPCACHE_WAITING_LIST_INDEX)
#[test]
fn waiting_list_revision_3_bitmap_is_drawn_by_mem_blt() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_bitmap_v3_with_flags(0x10, 0, 32, (1, 1), &[], &[0x00, 0x00, 0xff, 0x00]);
    #[rustfmt::skip]
    orders.extend_from_slice(&[
        0x09, 0x0d, 0xff, 0x01, // MemBlt, fields 1 to 9
        0x00, 0x00, // cacheId
        10, 0, 10, 0, 1, 0, 1, 0, // left, top, width, height
        0xcc, 0, 0, 0, 0, // SRCCOPY, nXSrc, nYSrc
        0xff, 0x7f, // BITMAPCACHE_WAITING_LIST_INDEX
    ]);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), RED);
}

/// A MemBlt order copying entry 1 of bitmap cache 0, 1x2, to (10, 10).
#[rustfmt::skip]
const MEM_BLT_ONE_BY_TWO: [u8; 21] = [
    0x09, 0x0d, 0xff, 0x01,
    0x00, 0x00, // cacheId
    10, 0, 10, 0, 1, 0, 2, 0, 0xcc, 0, 0, 0, 0,
    0x01, 0x00, // cacheIndex
];

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.8 (Cache Bitmap Revision 3) and MS-RDPBCGR §2.2.9.2.1.1 (codecID 0: the bitmap
// data is not encoded); reference FreeRDP/FreeRDP@16a7c2ec2fd0 libfreerdp/gdi/graphics.c (gdi_Bitmap_Decompress
// copies an uncompressed bitmap with FREERDP_FLIP_VERTICAL: bottom row first)
#[test]
fn uncompressed_revision_3_bitmap_is_drawn_by_mem_blt() {
    let (mut stage, mut image) = stage(Some(32));
    // BGRX, bottom row first: green, then red.
    let mut orders = cache_bitmap_v3(0, 32, (1, 2), &[], &[0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00]);
    orders.extend_from_slice(&MEM_BLT_ONE_BY_TWO);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), RED);
    assert_eq!(pixel(&image, 10, 11), GREEN);
}

// oracle: spec MS-RDPBCGR §2.2.9.2.1.1 (EX_COMPRESSED_BITMAP_HEADER_PRESENT: the 24-byte exBitmapDataHeader precedes
// bitmapData, whose length bitmapDataLength gives)
#[test]
fn revision_3_bitmap_after_an_extended_header_is_drawn() {
    let (mut stage, mut image) = stage(Some(32));
    let header = [0xAA; 24];
    let mut orders = cache_bitmap_v3(
        0,
        32,
        (1, 2),
        &header,
        &[0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00],
    );
    orders.extend_from_slice(&MEM_BLT_ONE_BY_TWO);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), RED);
    assert_eq!(pixel(&image, 10, 11), GREEN);
}

// oracle: spec MS-RDPNSC §2.2.2 (raw planes, color loss level 1) and MS-RDPEGDI §3.1.9.1.2 (Y 100, Co 10, Cg 0 is red
// 110, green 100, blue 90; Y 50, Co 0, Cg 0 is gray 50); reference FreeRDP/FreeRDP@16a7c2ec2fd0
// libfreerdp/gdi/graphics.c gdi_Bitmap_Decompress (an NSCodec cache bitmap is decoded with FREERDP_FLIP_VERTICAL, so
// its planes hold the bottom row first)
#[test]
fn nscodec_revision_3_bitmap_is_drawn_by_mem_blt() {
    let (mut stage, mut image) = stage(Some(32));
    let mut stream = Vec::new();
    // Bottom row first: gray, then red.
    let planes: [&[u8]; 3] = [&[50, 100], &[0, 10], &[0, 0]];
    for plane in [planes[0], planes[1], planes[2], &[]] {
        stream.extend_from_slice(&u32::try_from(plane.len()).unwrap().to_le_bytes());
    }
    stream.extend_from_slice(&[1, 0, 0, 0]); // ColorLossLevel 1, no chroma subsampling
    for plane in planes {
        stream.extend_from_slice(plane);
    }
    let mut orders = cache_bitmap_v3(1, 32, (1, 2), &[], &stream);
    orders.extend_from_slice(&MEM_BLT_ONE_BY_TWO);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), [110, 100, 90, 0xFF]);
    assert_eq!(pixel(&image, 10, 11), [50, 50, 50, 0xFF]);
}

// oracle: mutant guard against caching a Revision 3 bitmap encoded with a codec the session does not decode, such as
// RemoteFX (3), as if it were uncompressed
#[test]
fn revision_3_bitmap_with_an_unsupported_codec_is_not_cached() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_bitmap_v3(3, 32, (1, 2), &[], &[0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00]);
    orders.extend_from_slice(&MEM_BLT_ONE_BY_TWO);
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 10, 10), BLACK);
}
