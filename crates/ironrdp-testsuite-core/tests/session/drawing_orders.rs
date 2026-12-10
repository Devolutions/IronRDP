//! Rendering of MS-RDPEGDI drawing orders by `ActiveStage`.
//!
//! Each test feeds fast-path Orders updates built field by field from the specification and
//! checks the framebuffer pixels.

use ironrdp_core::encode_vec;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::Action;
use ironrdp_pdu::fast_path::{EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::rdp::capability_sets::WindowSupportLevel;
use ironrdp_pdu::window::{WindowOrder, WindowOrderBody, WindowingOrder};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput, DrawingOrdersConfig};
use ironrdp_svc::StaticChannelSet;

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

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2 (TS_BOUNDS: the bounding rectangle clips the order); reference FreeRDP
// libfreerdp/gdi/gdi.c gdi_set_bounds (right and bottom are inclusive)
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

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.1.8 (TS_COLOR holds an RGB565 value at 16 bpp)
#[test]
fn colors_follow_the_session_color_depth() {
    let (mut stage, mut image) = stage(Some(16));
    // RGB565 0xF800 is pure red.
    draw(&mut stage, &mut image, 1, &opaque_rect(0, 0, 1, 1, [0x00, 0xF8, 0x00]));
    let [r, g, b, a] = pixel(&image, 0, 0);
    assert!(r >= 0xF8, "red {r:#x}");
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

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.3 (BS_HATCHED, HS_HORIZONTAL); reference FreeRDP libfreerdp/gdi/gdi.c
// (GDI_BS_HATCHED_PATTERNS: clear bits take the foreground color)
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

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.13 (GlyphIndex: glyphs are drawn within BkLeft to BkRight, the opaque
// rectangle is filled with BackColor)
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

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.13 (fOpRedundant: the text background is transparent); reference FreeRDP
// libfreerdp/gdi/graphics.c (gdi_Glyph_BeginDraw fills nothing when fOpRedundant is set)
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

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.13 (SO_VERTICAL: the text runs top to bottom)
#[test]
fn vertical_text_advances_down() {
    let (mut stage, mut image) = stage(Some(32));
    let mut orders = cache_glyph();
    // SO_VERTICAL and SO_CHAR_INC_EQUAL_BM_BASE: each 8x2 glyph advances by its height.
    orders.extend_from_slice(&glyph_index_with(0x25, 0, [20, 20, 59, 40], [0; 4], &[5, 5]));
    draw(&mut stage, &mut image, 2, &orders);
    assert_eq!(pixel(&image, 20, 22), WHITE);
    assert_eq!(pixel(&image, 24, 23), WHITE);
    assert_eq!(pixel(&image, 28, 20), BLACK);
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

    #[rustfmt::skip]
    let mem_blt = [
        0x09, 0x0d, 0xff, 0x01,
        0xff, 0x00, // cacheId: offscreen bitmap
        8, 0, 8, 0, 4, 0, 4, 0, 0xcc, 0, 0, 0, 0,
        0x03, 0x00, // offscreen bitmap 3
    ];
    draw(&mut stage, &mut image, 1, &mem_blt);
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

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.7 (ScrBlt: the source is the screen); reference FreeRDP
// libfreerdp/gdi/gdi.c (gdi_scrblt reads gdi->primary while drawing on an offscreen bitmap)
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

// oracle: reference FreeRDP libfreerdp/cache/bitmap.c (update_gdi_cache_bitmap_v2 decodes a 16 bpp bitmap as 15 bpp
// in a 15 bpp session)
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
