//! Drawing orders ([MS-RDPEGDI] 2.2.2).
//!
//! The wire vectors are laid out field by field from the specification.
//!
//! [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi

use ironrdp_core::{ReadCursor, encode_vec};
use ironrdp_pdu::orders::{
    AltSecOrder, BITMAP_CACHE_WAITING_LIST_INDEX, Bounds, CacheBitmapV2, CreateOffscreenBitmap, DeltaPoint,
    DeltaRectangle, DrawingOrder, FrameMarkerAction, Glyph, MemBlt, OpaqueRect, OrderDecoder, PrimaryOrder,
    SecondaryOrder,
};
use ironrdp_pdu::window::{WindowOrder, WindowOrderBody, WindowingOrder};
use rstest::rstest;

fn decode_one(decoder: &mut OrderDecoder, bytes: &[u8]) -> DrawingOrder {
    let mut src = ReadCursor::new(bytes);
    let order = decoder.decode_order(&mut src).unwrap();
    assert!(src.eof(), "{} trailing bytes", src.len());
    order
}

fn primary(order: DrawingOrder) -> (Option<Bounds>, PrimaryOrder) {
    match order {
        DrawingOrder::Primary { bounds, order } => (bounds, order),
        other => panic!("expected a primary order, got {other:?}"),
    }
}

fn secondary(order: DrawingOrder) -> SecondaryOrder {
    match order {
        DrawingOrder::Secondary(order) => order,
        other => panic!("expected a secondary order, got {other:?}"),
    }
}

fn altsec(order: DrawingOrder) -> AltSecOrder {
    match order {
        DrawingOrder::AltSec(order) => order,
        other => panic!("expected an alternate secondary order, got {other:?}"),
    }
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

#[rustfmt::skip]
const OPAQUE_RECT: [u8; 14] = [
    0x09, // controlFlags: TS_STANDARD | TS_TYPE_CHANGE
    0x0a, // orderType: OpaqueRect
    0x7f, // fieldFlags: fields 1 to 7
    0x0a, 0x00, 0x14, 0x00, 0x1e, 0x00, 0x28, 0x00, // left 10, top 20, width 30, height 40
    0x11, 0x22, 0x33, // red, green, blue
];

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2 (field flags and TS_DELTA_COORDINATES; absent fields keep their previous value)
// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.5 (seven fields: RedOrPaletteIndex, Green and Blue are one byte each, fields 5 to 7)
#[test]
fn opaque_rect_absolute_then_delta() {
    let mut decoder = OrderDecoder::new();
    let (bounds, order) = primary(decode_one(&mut decoder, &OPAQUE_RECT));
    assert_eq!(bounds, None);
    assert_eq!(
        order,
        PrimaryOrder::OpaqueRect(OpaqueRect {
            left: 10,
            top: 20,
            width: 30,
            height: 40,
            color: 0x0033_2211,
        })
    );

    // TS_DELTA_COORDINATES with left and top only: +5 and -2; other fields keep their values.
    let (_, order) = primary(decode_one(&mut decoder, &[0x11, 0x03, 0x05, 0xfe]));
    assert_eq!(
        order,
        PrimaryOrder::OpaqueRect(OpaqueRect {
            left: 15,
            top: 18,
            width: 30,
            height: 40,
            color: 0x0033_2211,
        })
    );

    // A new blue component only.
    let (_, order) = primary(decode_one(&mut decoder, &[0x01, 0x40, 0x99]));
    let PrimaryOrder::OpaqueRect(rect) = order else {
        panic!("expected OpaqueRect")
    };
    assert_eq!(rect.color, 0x0099_2211);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2 (TS_BOUNDS, TS_ZERO_BOUNDS_DELTAS and the bounds field flags)
#[test]
fn bounds_are_kept_between_orders() {
    let mut decoder = OrderDecoder::new();
    decode_one(&mut decoder, &OPAQUE_RECT);

    #[rustfmt::skip]
    let with_bounds = [
        0x45, // TS_STANDARD | TS_BOUNDS | TS_ZERO_FIELD_BYTE_BIT0
        0x0f, // all four absolute bounds
        0x01, 0x00, 0x02, 0x00, 0x64, 0x00, 0xc8, 0x00,
    ];
    let expected = Bounds {
        left: 1,
        top: 2,
        right: 100,
        bottom: 200,
    };
    let (bounds, _) = primary(decode_one(&mut decoder, &with_bounds));
    assert_eq!(bounds, Some(expected));

    // TS_ZERO_BOUNDS_DELTAS reuses the previous bounds.
    let (bounds, _) = primary(decode_one(&mut decoder, &[0x65]));
    assert_eq!(bounds, Some(expected));

    // Delta right bound (-10).
    let (bounds, _) = primary(decode_one(&mut decoder, &[0x45, 0x40, 0xf6]));
    assert_eq!(bounds, Some(Bounds { right: 90, ..expected }));

    // Without TS_BOUNDS no clipping applies.
    let (bounds, _) = primary(decode_one(&mut decoder, &[0x41]));
    assert_eq!(bounds, None);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.9 (MemBlt fields; cacheId holds the color table index in its high byte)
#[test]
fn mem_blt() {
    #[rustfmt::skip]
    let bytes = [
        0x09, 0x0d, // TS_STANDARD | TS_TYPE_CHANGE, MemBlt
        0xff, 0x01, // fields 1 to 9
        0x02, 0x01, // cacheId: color table 1, bitmap cache 2
        0x04, 0x00, 0x08, 0x00, 0x10, 0x00, 0x10, 0x00, // left, top, width, height
        0xcc, // SRCCOPY
        0x01, 0x00, 0x02, 0x00, // nXSrc, nYSrc
        0x05, 0x00, // cacheIndex
    ];
    let (_, order) = primary(decode_one(&mut OrderDecoder::new(), &bytes));
    let expected = MemBlt {
        cache_id: 0x0102,
        left: 4,
        top: 8,
        width: 16,
        height: 16,
        rop: 0xcc,
        src_x: 1,
        src_y: 2,
        cache_index: 5,
    };
    assert_eq!(expected.bitmap_cache_id(), 2);
    assert_eq!(expected.color_table_index(), 1);
    assert_eq!(order, PrimaryOrder::MemBlt(expected));
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.6 and §2.2.2.2.1.1.1.5 (a zero bit keeps the previous component unchanged)
#[test]
fn multi_opaque_rect_delta_rectangles() {
    #[rustfmt::skip]
    let bytes = [
        0x09, 0x12, // MultiOpaqueRect
        0xf0, 0x01, // fields 5 to 9
        0x01, 0x02, 0x03, // red, green, blue
        0x02, // numRectangles
        0x07, 0x00, // cbData
        0x03, // zero bits: second rectangle reuses width and height
        0x0a, 0x14, 0x05, 0x06, // left 10, top 20, width 5, height 6
        0x0a, 0x7f, // left +10, top -1
    ];
    let (_, order) = primary(decode_one(&mut OrderDecoder::new(), &bytes));
    let PrimaryOrder::MultiOpaqueRect(order) = order else {
        panic!("expected MultiOpaqueRect")
    };
    assert_eq!(order.color, 0x0003_0201);
    assert_eq!(
        order.rectangles,
        [
            DeltaRectangle {
                left: 10,
                top: 20,
                width: 5,
                height: 6
            },
            DeltaRectangle {
                left: 20,
                top: 19,
                width: 5,
                height: 6
            },
        ]
    );
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.1.5 (at most 45 rectangles can be encoded)
#[test]
fn multi_opaque_rect_rejects_too_many_rectangles() {
    let bytes = [0x09, 0x12, 0x80, 0x01, 46, 0x00, 0x00];
    let mut src = ReadCursor::new(&bytes);
    OrderDecoder::new().decode_order(&mut src).unwrap_err();
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/orders.c (update_read_multi_opaque_rect_order keeps a smaller numRectangles without new entries) and libfreerdp/gdi/gdi.c (gdi_multi_opaque_rect draws the first numRectangles entries)
#[test]
fn multi_opaque_rect_smaller_count_keeps_the_first_rectangles() {
    let mut decoder = OrderDecoder::new();
    #[rustfmt::skip]
    decode_one(&mut decoder, &[
        0x09, 0x12, // MultiOpaqueRect
        0x80, 0x01, // fields 8 and 9
        0x02, // numRectangles
        0x07, 0x00, // cbData
        0x03, // zero bits: second rectangle reuses width and height
        0x0a, 0x14, 0x05, 0x06, // left 10, top 20, width 5, height 6
        0x0a, 0x7f, // left +10, top -1
    ]);

    // Field 8 alone: numRectangles 1, no CodedDeltaEntries.
    let (_, order) = primary(decode_one(&mut decoder, &[0x01, 0x80, 0x00, 0x01]));
    let PrimaryOrder::MultiOpaqueRect(order) = order else {
        panic!("expected MultiOpaqueRect")
    };
    assert_eq!(order.num_rectangles, 1);
    assert_eq!(
        order.rectangles,
        [DeltaRectangle {
            left: 10,
            top: 20,
            width: 5,
            height: 6
        }]
    );
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.18 (seven fields: BrushCacheEntry is field 4, PenColor field 5) and §2.2.2.2.1.1.1.4
#[test]
fn polyline_delta_points() {
    #[rustfmt::skip]
    let bytes = [
        0x09, 0x16, // Polyline
        0x77, // fields 1, 2, 3, 5, 6, 7
        0x64, 0x00, 0x32, 0x00, // xStart 100, yStart 50
        0x0d, // R2_COPYPEN
        0xff, 0x00, 0x00, // PenColor
        0x02, // NumDeltaEntries
        0x05, // cbData
        0x10, // zero bits: second point has no y
        0x05, 0x7d, // +5, -3
        0x81, 0x00, // +256
    ];
    let (_, order) = primary(decode_one(&mut OrderDecoder::new(), &bytes));
    let PrimaryOrder::Polyline(order) = order else {
        panic!("expected Polyline")
    };
    assert_eq!((order.start_x, order.start_y, order.rop2), (100, 50, 0x0d));
    assert_eq!(order.points, [DeltaPoint { x: 5, y: -3 }, DeltaPoint { x: 256, y: 0 }]);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.13 (BkLeft to Y are 16-bit signed integers, not Coord Fields)
#[test]
fn glyph_index_fields_ignore_delta_coordinates() {
    #[rustfmt::skip]
    let bytes = [
        0x19, 0x1b, // TS_STANDARD | TS_TYPE_CHANGE | TS_DELTA_COORDINATES, GlyphIndex
        0xff, 0x03, 0x38, // fields 1 to 10, 20, 21, 22
        0x01, 0x03, 0x00, 0x00, // cacheId, flAccel, ulCharInc, fOpRedundant
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, // BackColor, ForeColor
        0x0a, 0x00, 0x14, 0x00, 0x1e, 0x00, 0x28, 0x00, // BkLeft, BkTop, BkRight, BkBottom
        0x0c, 0x00, 0x22, 0x00, // X, Y
        0x03, 0x00, 0x05, 0x01, // cbData, data
    ];
    let (_, order) = primary(decode_one(&mut OrderDecoder::new(), &bytes));
    let PrimaryOrder::GlyphIndex(order) = order else {
        panic!("expected GlyphIndex")
    };
    assert_eq!((order.cache_id, order.fl_accel), (1, 3));
    assert_eq!((order.back_color, order.fore_color), (0x0003_0201, 0x0006_0504));
    assert_eq!(
        (order.bk_left, order.bk_top, order.bk_right, order.bk_bottom),
        (10, 20, 30, 40)
    );
    assert_eq!((order.x, order.y), (12, 34));
    assert_eq!(order.data, [0x00, 0x05, 0x01]);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.15 and §2.2.2.2.1.2.6.1 (glyph data, aj padded to four bytes, optional Unicode character)
#[test]
fn fast_glyph_with_glyph_data() {
    #[rustfmt::skip]
    let bytes = [
        0x09, 0x18, // FastGlyph
        0x01, 0x70, // fields 1, 13, 14, 15
        0x03, // cacheId
        0x64, 0x00, 0xc8, 0x00, // X 100, Y 200
        0x0b, // cbData
        0x09, 0x00, 0x42, 0x08, 0x02, // cacheIndex 9, x 0, y -2, cx 8, cy 2
        0xaa, 0x55, 0x00, 0x00, // aj, padded to four bytes
        0x41, 0x00, // optional Unicode character
    ];
    let (_, order) = primary(decode_one(&mut OrderDecoder::new(), &bytes));
    let PrimaryOrder::FastGlyph(order) = order else {
        panic!("expected FastGlyph")
    };
    assert_eq!((order.cache_id, order.x, order.y), (3, 100, 200));
    let data = order.glyph.unwrap();
    assert_eq!(data.cache_index, 9);
    assert_eq!(
        data.glyph,
        Some(Glyph {
            x: 0,
            y: -2,
            cx: 8,
            cy: 2,
            bitmap: vec![0xaa, 0x55],
        })
    );
}

// oracle: spec MS-RDPEGDI §4.1.15 (annotated FastGlyph dump)
#[test]
fn fast_glyph_matches_spec_example() {
    #[rustfmt::skip]
    let bytes = [
        0x0d, 0x18, 0xfb, 0x7e, 0x0f, 0x8b, 0x00, 0xb1, 0x00, 0x2c, 0x04, 0xbd, 0x00, 0x06, 0x00, 0x03,
        0xff, 0xff, 0x00, 0x8b, 0x00, 0xb1, 0x00, 0x93, 0x00, 0xbe, 0x00, 0x0d, 0x00, 0xfe, 0x7f, 0x00,
        0x80, 0x00, 0x80, 0xbb, 0x00, 0x13, 0x00, 0x01, 0x4a, 0x06, 0x0a, 0x80, 0x80, 0x80, 0xb8, 0xc4,
        0x84, 0x84, 0x84, 0x84, 0x84, 0x00, 0x00, 0x68, 0x00,
    ];
    let (_, order) = primary(decode_one(&mut OrderDecoder::new(), &bytes));
    let PrimaryOrder::FastGlyph(order) = order else {
        panic!("expected FastGlyph")
    };
    assert_eq!((order.cache_id, order.fl_accel, order.ul_char_inc), (6, 0x03, 0));
    assert_eq!((order.x, order.y), (-32768, 187));
    let data = order.glyph.unwrap();
    assert_eq!(data.cache_index, 0);
    assert_eq!(
        data.glyph,
        Some(Glyph {
            x: 1,
            y: -10,
            cx: 6,
            cy: 10,
            bitmap: vec![0x80, 0x80, 0x80, 0xb8, 0xc4, 0x84, 0x84, 0x84, 0x84, 0x84],
        })
    );
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.6.1 (cx and cy have no lower bound; the bitmap is then empty)
#[test]
fn fast_glyph_with_an_empty_bitmap() {
    #[rustfmt::skip]
    let bytes = [
        0x09, 0x18, // FastGlyph
        0x01, 0x70, // fields 1, 13, 14, 15
        0x03, // cacheId
        0x64, 0x00, 0xc8, 0x00, // X 100, Y 200
        0x05, // cbData
        0x09, 0x00, 0x00, 0x00, 0x00, // cacheIndex 9, x 0, y 0, cx 0, cy 0
    ];
    let (_, order) = primary(decode_one(&mut OrderDecoder::new(), &bytes));
    let PrimaryOrder::FastGlyph(order) = order else {
        panic!("expected FastGlyph")
    };
    let glyph = order.glyph.unwrap().glyph.unwrap();
    assert_eq!((glyph.cx, glyph.cy), (0, 0));
    assert!(glyph.bitmap.is_empty());
}

// oracle: spec MS-RDPEGDI §4.1.16 (annotated PolygonSC dump: NumDeltaEntries 54 and 54 delta points in 208 bytes)
#[test]
fn polygon_sc_matches_spec_example() {
    #[rustfmt::skip]
    let bytes = [
        0x0d, 0x14, 0x7f, 0x43, 0xae, 0x00, 0xb2, 0x00, 0x5c, 0x36, 0x02, 0x0d, 0x03, 0x0d, 0x01, 0x20,
        0xba, 0x00, 0x36, 0xd0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x80, 0xc0, 0x76, 0x80, 0xb5, 0x4a, 0x80, 0x9f, 0xff, 0xa1, 0x80, 0x81, 0xff, 0x7d,
        0x80, 0x5d, 0xff, 0x5f, 0x33, 0xff, 0x4c, 0x08, 0xff, 0x3f, 0x5c, 0xff, 0x3e, 0xff, 0xb1, 0xff,
        0x46, 0xff, 0x8a, 0xff, 0x59, 0xff, 0x6b, 0xff, 0x73, 0xff, 0x52, 0xff, 0x96, 0xff, 0x42, 0xff,
        0xbe, 0xff, 0x3e, 0x69, 0xff, 0x41, 0x15, 0xff, 0x51, 0x80, 0x40, 0xff, 0x68, 0x80, 0x69, 0xff,
        0x87, 0x80, 0x8b, 0xff, 0xad, 0x80, 0xa7, 0x58, 0x80, 0xb9, 0x03, 0x80, 0xc2, 0x2f, 0x80, 0xc1,
        0x80, 0x59, 0x80, 0xb5, 0x80, 0x7e, 0x80, 0xa1, 0x80, 0x9d, 0x80, 0x85, 0x80, 0xb1, 0x80, 0x60,
        0x80, 0xc0, 0x38, 0x80, 0xc3, 0x0c, 0x80, 0xbb, 0x60, 0x80, 0xab, 0xff, 0xb5, 0x80, 0x91, 0xff,
        0x8e, 0x80, 0x70, 0xff, 0x6e, 0x80, 0x49, 0xff, 0x54, 0x1e, 0xff, 0x44, 0x71, 0xff, 0x3d, 0x46,
        0xff, 0x41, 0xff, 0x9d, 0xff, 0x4f, 0xff, 0x7a, 0xff, 0x65, 0xff, 0x5d, 0xff, 0x83, 0xff, 0x49,
        0xff, 0xaa, 0xff, 0x3f, 0x53, 0xff, 0x3e, 0x7f, 0xff, 0x49, 0x2b, 0xff, 0x5b, 0x80, 0x55, 0xff,
        0x76, 0x80, 0x7b, 0xff, 0x9a, 0x80, 0x99, 0x41, 0x80, 0xb1, 0x6e, 0x80, 0xbf, 0x19, 0x80, 0xc3,
        0x80, 0x45, 0x80, 0xbc, 0x80, 0x6c, 0x80, 0xad, 0x80, 0x8e, 0x80, 0x94, 0x80, 0xa8, 0x80, 0x73,
        0x81, 0x7d, 0x80, 0x6f,
    ];
    let (_, order) = primary(decode_one(&mut OrderDecoder::new(), &bytes));
    let PrimaryOrder::PolygonSc(order) = order else {
        panic!("expected PolygonSC")
    };
    assert_eq!((order.start_x, order.start_y), (566, 781));
    assert_eq!(
        (order.rop2, order.fill_mode, order.brush_color),
        (0x0d, 0x01, 0x00_ba_20)
    );
    assert_eq!(order.num_points, 54);
    assert_eq!(order.points.len(), 54);
    assert_eq!(order.points[0], DeltaPoint { x: 192, y: -10 });
    assert_eq!(order.points[1], DeltaPoint { x: 181, y: -54 });
    assert_eq!(order.points[52], DeltaPoint { x: 168, y: 115 });
    assert_eq!(order.points[53], DeltaPoint { x: 381, y: 111 });
}

// oracle: spec MS-RDPEGDI §4.1.3 (annotated PatBlt dump, with BrushOrgX and BrushOrgY added)
// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2.3 (BrushOrgX and BrushOrgY are signed 8-bit integers)
#[test]
fn pat_blt_brush_origin_is_signed() {
    #[rustfmt::skip]
    let bytes = [
        0x09, 0x01, // controlFlags: TS_STANDARD | TS_TYPE_CHANGE, orderType: PatBlt
        0xff, 0x03, // fieldFlags: fields 1 to 10
        0x1a, 0x00, 0xc3, 0x01, 0x0d, 0x00, 0x0d, 0x00, // left 26, top 451, width 13, height 13
        0xf0, // bRop
        0xff, 0xff, 0x00, // BackColor
        0x5b, 0xef, 0x00, // ForeColor
        0xff, // BrushOrgX: -1
        0xf9, // BrushOrgY: -7
        0x81, // BrushStyle: BMF_1BPP | TS_CACHED_BRUSH
    ];
    let (_, order) = primary(decode_one(&mut OrderDecoder::new(), &bytes));
    let PrimaryOrder::PatBlt(order) = order else {
        panic!("expected PatBlt")
    };
    assert_eq!((order.left, order.top, order.width, order.height), (26, 451, 13, 13));
    assert_eq!((order.brush.org_x, order.brush.org_y), (-1, -7));
    assert_eq!(order.brush.style, 0x81);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2 (0x05 is not an orderType, and a primary order has no length to skip it by)
#[test]
fn unknown_primary_order_is_an_error() {
    let mut src = ReadCursor::new(&[0x09, 0x05, 0x00]);
    OrderDecoder::new().decode_order(&mut src).unwrap_err();
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.4 and §2.2.2.2.1.2.4.1 (256 Color Quads of blue, green, red and a pad byte)
#[test]
fn cache_color_table() {
    let mut body = vec![0x02, 0x00, 0x01];
    for index in 0..=255u8 {
        body.extend_from_slice(&[index, 0x10, 0x20, 0x00]); // blue, green, red, pad
    }
    let order = secondary(decode_one(&mut OrderDecoder::new(), &secondary_order(0x01, 0, &body)));
    let SecondaryOrder::CacheColorTable(table) = order else {
        panic!("expected CacheColorTable")
    };
    assert_eq!(table.cache_index, 2);
    assert_eq!(table.colors.len(), 256);
    assert_eq!(table.colors[7], [0x20, 0x10, 7]);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.5 and §2.2.2.2.1.2.5.1
#[test]
fn cache_glyph_revision_1() {
    #[rustfmt::skip]
    let body = [
        0x07, 0x01, // cacheId, cGlyphs
        0x03, 0x00, 0xff, 0xff, 0x02, 0x00, 0x09, 0x00, 0x02, 0x00, // cacheIndex 3, x -1, y 2, cx 9, cy 2
        0x80, 0x80, 0x00, 0x80, // aj: two rows of two bytes
    ];
    let order = secondary(decode_one(&mut OrderDecoder::new(), &secondary_order(0x03, 0, &body)));
    let SecondaryOrder::CacheGlyph(cache) = order else {
        panic!("expected CacheGlyph")
    };
    assert_eq!(cache.cache_id, 7);
    assert_eq!(cache.glyphs.len(), 1);
    assert_eq!(cache.glyphs[0].cache_index, 3);
    assert_eq!(
        cache.glyphs[0].glyph,
        Glyph {
            x: -1,
            y: 2,
            cx: 9,
            cy: 2,
            bitmap: vec![0x80, 0x80, 0x00, 0x80],
        }
    );
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.6 and §2.2.2.2.1.2.6.1 (GLYPH_ORDER_REV2, cGlyphs and cacheId in extraFlags)
#[test]
fn cache_glyph_revision_2() {
    #[rustfmt::skip]
    let body = [
        0x04, 0x43, 0x05, 0x08, 0x03, // cacheIndex 4, x -3, y 5, cx 8, cy 3
        0x01, 0x02, 0x03, 0x00, // aj, padded to four bytes
    ];
    // extraFlags: cacheId 2, GLYPH_ORDER_REV2, one glyph.
    let bytes = secondary_order(0x03, 0x0122, &body);
    let order = secondary(decode_one(&mut OrderDecoder::new(), &bytes));
    let SecondaryOrder::CacheGlyph(cache) = order else {
        panic!("expected CacheGlyph")
    };
    assert_eq!(cache.cache_id, 2);
    assert_eq!(cache.glyphs[0].cache_index, 4);
    assert_eq!(
        cache.glyphs[0].glyph,
        Glyph {
            x: -3,
            y: 5,
            cx: 8,
            cy: 3,
            bitmap: vec![0x01, 0x02, 0x03],
        }
    );
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.7 (mono rows are encoded bottom row first)
#[test]
fn cache_brush_monochrome_rows_are_reversed() {
    let body = [0x01, 0x01, 0x08, 0x08, 0x00, 0x08, 1, 2, 3, 4, 5, 6, 7, 8];
    let order = secondary(decode_one(&mut OrderDecoder::new(), &secondary_order(0x07, 0, &body)));
    let SecondaryOrder::CacheBrush(brush) = order else {
        panic!("expected CacheBrush")
    };
    assert_eq!((brush.cache_index, brush.bpp), (1, 1));
    assert_eq!(brush.data, [8, 7, 6, 5, 4, 3, 2, 1]);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.7 and §2.2.2.2.1.2.7.1 (iBytes 20 means a compressed 8 bpp brush)
#[test]
fn cache_brush_compressed_8bpp() {
    let mut body = vec![0x05, 0x03, 0x08, 0x08, 0x00, 20];
    // The first row sent is the bottom row: indices 0, 1, 2, 3, 0, 1, 2, 3.
    body.extend_from_slice(&[0x1b, 0x1b]);
    body.extend_from_slice(&[0; 14]);
    body.extend_from_slice(&[10, 20, 30, 40]); // palette
    let order = secondary(decode_one(&mut OrderDecoder::new(), &secondary_order(0x07, 0, &body)));
    let SecondaryOrder::CacheBrush(brush) = order else {
        panic!("expected CacheBrush")
    };
    assert_eq!(brush.bpp, 8);
    assert_eq!(brush.data.len(), 64);
    assert!(brush.data[..56].iter().all(|&pixel| pixel == 10));
    assert_eq!(brush.data[56..], [10, 20, 30, 40, 10, 20, 30, 40]);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.3, §2.2.2.2.1.2.1.2 and §2.2.2.2.1.2.1.4 (CBR2_HEIGHT_SAME_AS_WIDTH and the variable-length encodings)
#[test]
fn cache_bitmap_v2_uncompressed() {
    // extraFlags: cacheId 1, 16 bpp, CBR2_HEIGHT_SAME_AS_WIDTH.
    let extra_flags = 0x0001 | (4 << 3) | (0x01 << 7);
    #[rustfmt::skip]
    let body = [
        0x02, // bitmapWidth 2 (height is the same)
        0x08, // bitmapLength 8
        0x81, 0x2c, // cacheIndex 300
        1, 2, 3, 4, 5, 6, 7, 8,
    ];
    let order = secondary(decode_one(
        &mut OrderDecoder::new(),
        &secondary_order(0x04, extra_flags, &body),
    ));
    assert_eq!(
        order,
        SecondaryOrder::CacheBitmapV2(CacheBitmapV2 {
            compressed: false,
            cache_id: 1,
            bpp: 16,
            key: None,
            width: 2,
            height: 2,
            cache_index: 300,
            data: vec![1, 2, 3, 4, 5, 6, 7, 8],
        })
    );
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.3 (with CBR2_DO_NOT_CACHE, cacheIndex is BITMAPCACHE_WAITING_LIST_INDEX)
#[test]
fn cache_bitmap_v2_do_not_cache() {
    // extraFlags: cacheId 0, 8 bpp, CBR2_HEIGHT_SAME_AS_WIDTH | CBR2_DO_NOT_CACHE.
    let extra_flags = (3 << 3) | ((0x01 | 0x10) << 7);
    let body = [0x01, 0x01, 0x00, 0xaa];
    let order = secondary(decode_one(
        &mut OrderDecoder::new(),
        &secondary_order(0x04, extra_flags, &body),
    ));
    let SecondaryOrder::CacheBitmapV2(bitmap) = order else {
        panic!("expected CacheBitmapV2")
    };
    assert_eq!(bitmap.cache_index, BITMAP_CACHE_WAITING_LIST_INDEX);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.8
// oracle: spec MS-RDPBCGR §2.2.9.2.1.1 (TS_BITMAP_DATA_EX)
#[test]
fn cache_bitmap_v3() {
    #[rustfmt::skip]
    let body = [
        0x07, 0x00, // cacheIndex
        0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22, // key1, key2
        0x20, 0x00, 0x00, 0x00, // bpp 32, reserved, reserved, codecID none
        0x01, 0x00, 0x01, 0x00, // width, height
        0x04, 0x00, 0x00, 0x00, // length
        0x01, 0x02, 0x03, 0xff,
    ];
    // extraFlags: cacheId 2, 32 bpp.
    let bytes = secondary_order(0x08, 0x0002 | (6 << 3), &body);
    let order = secondary(decode_one(&mut OrderDecoder::new(), &bytes));
    let SecondaryOrder::CacheBitmapV3(bitmap) = order else {
        panic!("expected CacheBitmapV3")
    };
    assert_eq!((bitmap.cache_id, bitmap.bpp, bitmap.cache_index), (2, 32, 7));
    assert_eq!(bitmap.key, (0x1111_1111, 0x2222_2222));
    assert_eq!((bitmap.bitmap.width, bitmap.bitmap.height), (1, 1));
    assert_eq!(bitmap.bitmap.data, [0x01, 0x02, 0x03, 0xff]);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.8 and MS-RDPBCGR §2.2.9.2.1.1 (EX_COMPRESSED_BITMAP_HEADER_PRESENT: the 24-byte
// exBitmapDataHeader precedes bitmapData, whose size bitmapDataLength gives)
#[test]
fn cache_bitmap_v3_skips_the_extended_bitmap_header() {
    #[rustfmt::skip]
    let body = [
        0x07, 0x00, // cacheIndex
        0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22, // key1, key2
        0x20, 0x01, 0x00, 0x00, // bpp 32, EX_COMPRESSED_BITMAP_HEADER_PRESENT, reserved, codecID none
        0x01, 0x00, 0x01, 0x00, // width, height
        0x04, 0x00, 0x00, 0x00, // bitmapDataLength
        0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, // highUniqueId, lowUniqueId
        0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, // tmMilliseconds
        0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, // tmSeconds
        0x01, 0x02, 0x03, 0xff,
    ];
    let bytes = secondary_order(0x08, 0x0002 | (6 << 3), &body);
    let order = secondary(decode_one(&mut OrderDecoder::new(), &bytes));
    let SecondaryOrder::CacheBitmapV3(bitmap) = order else {
        panic!("expected CacheBitmapV3")
    };
    assert_eq!(bitmap.bitmap.data, [0x01, 0x02, 0x03, 0xff]);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.1.1 (orderLength is the order size minus 13)
#[test]
fn unknown_secondary_order_is_skipped_by_length() {
    let mut bytes = secondary_order(0x06, 0, &[0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00]);
    bytes.extend_from_slice(&[0x02, 0x05, 0x00]); // SwitchSurface follows
    let mut decoder = OrderDecoder::new();
    let mut src = ReadCursor::new(&bytes);
    assert_eq!(
        decoder.decode_order(&mut src).unwrap(),
        DrawingOrder::Secondary(SecondaryOrder::Unknown { order_type: 6 })
    );
    assert_eq!(
        decoder.decode_order(&mut src).unwrap(),
        DrawingOrder::AltSec(AltSecOrder::SwitchSurface { bitmap_id: 5 })
    );
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.1.1 (an orderLength of -16 puts the end of the order inside its header)
#[test]
fn negative_secondary_order_length_is_an_error() {
    let bytes = [0x03, 0xf0, 0xff, 0x00, 0x00, 0x00];
    let mut src = ReadCursor::new(&bytes);
    OrderDecoder::new().decode_order(&mut src).unwrap_err();
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.3.2 and §2.2.2.2.1.3.2.1
#[test]
fn create_offscreen_bitmap_with_delete_list() {
    #[rustfmt::skip]
    let bytes = [
        0x06, // TS_ALTSEC_CREATE_OFFSCR_BITMAP << 2 | TS_SECONDARY
        0x05, 0x80, // id 5, deleteList present
        0x40, 0x00, 0x20, 0x00, // cx 64, cy 32
        0x02, 0x00, 0x01, 0x00, 0x02, 0x00, // two indices
    ];
    assert_eq!(
        altsec(decode_one(&mut OrderDecoder::new(), &bytes)),
        AltSecOrder::CreateOffscreenBitmap(CreateOffscreenBitmap {
            id: 5,
            cx: 64,
            cy: 32,
            delete_list: vec![1, 2],
        })
    );
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.3.7 (action 0x00000000 is TS_FRAME_START, 0x00000001 TS_FRAME_END)
#[rstest]
#[case::begin(0x00, FrameMarkerAction::Begin)]
#[case::end(0x01, FrameMarkerAction::End)]
fn frame_marker_action(#[case] action: u8, #[case] expected: FrameMarkerAction) {
    assert_eq!(
        altsec(decode_one(&mut OrderDecoder::new(), &[0x36, action, 0x00, 0x00, 0x00])),
        AltSecOrder::FrameMarker(expected)
    );
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.3.1.1 (the class of an alternate secondary order MUST contain only TS_SECONDARY)
#[rstest]
#[case::switch_surface(&[0x00, 0x05, 0x00])]
#[case::frame_marker(&[0x34, 0x01, 0x00, 0x00, 0x00])]
fn altsec_order_without_ts_secondary_is_an_error(#[case] bytes: &[u8]) {
    let mut src = ReadCursor::new(bytes);
    OrderDecoder::new().decode_order(&mut src).unwrap_err();
}

// oracle: spec MS-RDPEGDI §4.3.3 (annotated Create NineGrid Bitmap dump: 23 bytes after the header)
#[test]
fn create_nine_grid_bitmap_is_skipped_whole() {
    #[rustfmt::skip]
    let update = [
        // Create NineGrid Bitmap, from the specification's example.
        0x12, 0x20, 0x41, 0x00, 0x08, 0x00, 0xab, 0x01, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x00,
        0x07, 0x00, 0x02, 0x00, 0x01, 0x00, 0x00, 0x00,
        // Frame Marker: end.
        0x36, 0x01, 0x00, 0x00, 0x00,
    ];
    let mut decoder = OrderDecoder::new();
    let mut src = ReadCursor::new(&update);
    assert_eq!(
        altsec(decoder.decode_order(&mut src).unwrap()),
        AltSecOrder::Skipped { order_type: 4 }
    );
    assert_eq!(
        altsec(decoder.decode_order(&mut src).unwrap()),
        AltSecOrder::FrameMarker(FrameMarkerAction::End)
    );
    assert!(src.eof(), "{} trailing bytes", src.len());
}

// oracle: spec MS-RDPEGDI §4.3.4 (annotated Stream Bitmap First dump: a 378-byte block after BitmapSize and BitmapBlockSize)
#[test]
fn stream_bitmap_first_is_skipped_whole() {
    // The header bytes of the specification's example; the dump elides the compressed block.
    let mut update = vec![
        0x0a, 0x07, 0x20, 0x01, 0x00, 0x04, 0x00, 0x1e, 0x00, 0x7a, 0x01, 0x00, 0x00, 0x7a, 0x01,
    ];
    update.extend_from_slice(&[0x5a; 378]);
    update.extend_from_slice(&[0x36, 0x01, 0x00, 0x00, 0x00]); // Frame Marker: end.

    let mut decoder = OrderDecoder::new();
    let mut src = ReadCursor::new(&update);
    assert_eq!(
        altsec(decoder.decode_order(&mut src).unwrap()),
        AltSecOrder::Skipped { order_type: 2 }
    );
    assert_eq!(
        altsec(decoder.decode_order(&mut src).unwrap()),
        AltSecOrder::FrameMarker(FrameMarkerAction::End)
    );
    assert!(src.eof(), "{} trailing bytes", src.len());
}

// oracle: spec MS-RDPEGDI §4.3.5 (annotated Stream Bitmap Next dump: a 4,096-byte block)
#[test]
fn stream_bitmap_next_is_skipped_whole() {
    // The header bytes of the specification's example; the dump elides most of the block.
    let mut update = vec![0x0e, 0x02, 0x01, 0x00, 0x00, 0x10];
    update.extend_from_slice(&[0xa5; 4096]);
    update.extend_from_slice(&[0x36, 0x01, 0x00, 0x00, 0x00]); // Frame Marker: end.

    let mut decoder = OrderDecoder::new();
    let mut src = ReadCursor::new(&update);
    assert_eq!(
        altsec(decoder.decode_order(&mut src).unwrap()),
        AltSecOrder::Skipped { order_type: 3 }
    );
    assert_eq!(
        altsec(decoder.decode_order(&mut src).unwrap()),
        AltSecOrder::FrameMarker(FrameMarkerAction::End)
    );
    assert!(src.eof(), "{} trailing bytes", src.len());
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.3.1.1 (0x0E is not an orderType, and alternate secondary orders have no length to skip them by)
#[test]
fn unknown_altsec_order_is_an_error() {
    let mut src = ReadCursor::new(&[0x3a, 0x00]);
    OrderDecoder::new().decode_order(&mut src).unwrap_err();
}

// oracle: spec MS-RDPERP §2.2.1.3 (a windowing order is an alternate secondary order of type TS_ALTSEC_WINDOW, so its controlFlags byte is 0x2E)
#[test]
fn windowing_orders_are_decoded() {
    let window = WindowingOrder::Window(WindowOrder {
        window_id: 1,
        is_new: false,
        body: WindowOrderBody::Deleted,
    });
    let bytes = encode_vec(&window).unwrap();
    assert_eq!(bytes[0], 0x2e);
    assert_eq!(
        altsec(decode_one(&mut OrderDecoder::new(), &bytes)),
        AltSecOrder::Window(window)
    );
}

// oracle: spec MS-RDPEGDI §2.2.2.1 and §2.2.2.2 (the two Orders update headers)
#[test]
fn slow_and_fast_path_updates() {
    let mut orders = OPAQUE_RECT.to_vec();
    orders.extend_from_slice(&[0x02, 0x05, 0x00]);

    let mut slow_path = vec![0x00, 0x00, 0x02, 0x00, 0x00, 0x00];
    slow_path.extend_from_slice(&orders);
    let decoded = OrderDecoder::new()
        .decode_slow_path_update(&mut ReadCursor::new(&slow_path))
        .unwrap();
    assert_eq!(decoded.len(), 2);

    let mut fast_path = vec![0x02, 0x00];
    fast_path.extend_from_slice(&orders);
    let decoded = OrderDecoder::new()
        .decode_fast_path_update(&mut ReadCursor::new(&fast_path))
        .unwrap();
    assert_eq!(decoded.len(), 2);
    assert!(matches!(
        decoded[1],
        DrawingOrder::AltSec(AltSecOrder::SwitchSurface { bitmap_id: 5 })
    ));
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2 (both TS_BOUND_XXX and TS_BOUND_DELTA_XXX present: the TS_BOUND_XXX flag is ignored)
#[test]
fn bounds_delta_flag_takes_precedence() {
    #[rustfmt::skip]
    let bytes = [
        0x0d, 0x0a, // TS_STANDARD | TS_BOUNDS | TS_TYPE_CHANGE, OpaqueRect
        0x00, // no fields
        0x11, // TS_BOUND_LEFT | TS_BOUND_DELTA_LEFT
        0x05, // left +5, one byte
    ];
    let (bounds, _) = primary(decode_one(&mut OrderDecoder::new(), &bytes));
    assert_eq!(bounds.map(|bounds| bounds.left), Some(5));
}

// oracle: mutant guard against a decoder used after an error decoding against partly updated state
#[test]
fn decoder_fails_after_an_error_until_reset() {
    let mut decoder = OrderDecoder::new();
    decoder.decode_order(&mut ReadCursor::new(&[0x09, 0x05])).unwrap_err();
    decoder.decode_order(&mut ReadCursor::new(&OPAQUE_RECT)).unwrap_err();

    decoder.reset();
    decode_one(&mut decoder, &OPAQUE_RECT);
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2 (the initial orderType is TS_ENC_PATBLT_ORDER)
#[test]
fn reset_forgets_the_order_type() {
    let mut decoder = OrderDecoder::new();
    decode_one(&mut decoder, &OPAQUE_RECT);
    decoder.reset();
    // Without a type change the order is a PatBlt again: one rop byte (field 5).
    let (_, order) = primary(decode_one(&mut decoder, &[0x01, 0x10, 0x00, 0xf0]));
    assert!(matches!(order, PrimaryOrder::PatBlt(ref p) if p.rop == 0xf0));
}
