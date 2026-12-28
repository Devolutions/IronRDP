use ironrdp_core::{DecodeErrorKind, ReadCursor};
use ironrdp_graphics::clearcodec::{ClearCodecDecoder, ClearCodecEncoder};
use ironrdp_pdu::codecs::clearcodec::{
    ClearCodecBitmapStream, FLAG_CACHE_RESET, FLAG_GLYPH_HIT, FLAG_GLYPH_INDEX, RgbRunSegment, encode_residual_layer,
};

use rstest::rstest;

// ============================================================================
// Helpers
// ============================================================================

/// Build a residual-only ClearCodec stream (no bands, no subcodec).
fn make_residual_stream(seq: u8, flags: u8, glyph_index: Option<u16>, residual: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    data.push(flags);
    data.push(seq);
    if let Some(idx) = glyph_index {
        data.extend_from_slice(&idx.to_le_bytes());
    }
    let residual_len = u32::try_from(residual.len()).unwrap();
    data.extend_from_slice(&residual_len.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes()); // bands
    data.extend_from_slice(&0u32.to_le_bytes()); // subcodec
    data.extend_from_slice(residual);
    data
}

/// Build a solid-color residual payload for width*height pixels.
fn make_solid_residual(b: u8, g: u8, r: u8, pixel_count: u32) -> Vec<u8> {
    encode_residual_layer(&[RgbRunSegment {
        blue: b,
        green: g,
        red: r,
        run_length: pixel_count,
    }])
}

/// Build BGRA pixel data for a solid color.
fn solid_bgra(b: u8, g: u8, r: u8, pixel_count: usize) -> Vec<u8> {
    (0..pixel_count).flat_map(|_| [b, g, r, 0xFF]).collect()
}

// ============================================================================
// Codec Round-Trip (encode -> decode, pixel-perfect)
// ============================================================================

#[test]
fn round_trip_1x1_single_pixel() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let bgra = solid_bgra(0x00, 0x00, 0x00, 1);
    let wire = enc.encode(&bgra, 1, 1);
    let result = dec.decode(&wire, 1, 1).unwrap();
    assert_eq!(result, bgra);
}

#[test]
fn round_trip_4x4_solid_color() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let bgra = solid_bgra(0x00, 0x00, 0xFF, 16);
    let wire = enc.encode(&bgra, 4, 4);
    let result = dec.decode(&wire, 4, 4).unwrap();
    assert_eq!(result, bgra);
}

#[test]
fn round_trip_checkerboard_alternating_pixels() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let mut bgra = Vec::with_capacity(16 * 4);
    for i in 0..16 {
        if i % 2 == 0 {
            bgra.extend_from_slice(&[0x00, 0x00, 0x00, 0xFF]);
        } else {
            bgra.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        }
    }
    let wire = enc.encode(&bgra, 4, 4);
    let result = dec.decode(&wire, 4, 4).unwrap();
    assert_eq!(result, bgra);
}

#[test]
fn round_trip_8x1_all_unique_colors() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let bgra: Vec<u8> = (0..8u8).flat_map(|i| [i * 30, i * 20, i * 10, 0xFF]).collect();
    let wire = enc.encode(&bgra, 8, 1);
    let result = dec.decode(&wire, 8, 1).unwrap();
    assert_eq!(result, bgra);
}

#[test]
fn round_trip_100x100_triggers_medium_run_encoding() {
    // 10,000 pixels requires factor2 (u16) encoding tier in residual layer
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let bgra = solid_bgra(0x42, 0x84, 0xC6, 10_000);
    let wire = enc.encode(&bgra, 100, 100);
    let result = dec.decode(&wire, 100, 100).unwrap();
    assert_eq!(result, bgra);
}

#[test]
fn round_trip_asymmetric_1x1000() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let bgra = solid_bgra(0xAB, 0xCD, 0xEF, 1000);
    let wire = enc.encode(&bgra, 1, 1000);
    let result = dec.decode(&wire, 1, 1000).unwrap();
    assert_eq!(result, bgra);
}

#[test]
fn round_trip_asymmetric_1000x1() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let bgra = solid_bgra(0x11, 0x22, 0x33, 1000);
    let wire = enc.encode(&bgra, 1000, 1);
    let result = dec.decode(&wire, 1000, 1).unwrap();
    assert_eq!(result, bgra);
}

#[test]
fn round_trip_at_glyph_cache_boundary_1024_pixels() {
    // 32x32 = 1024 pixels: maximum size eligible for glyph caching
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let bgra = solid_bgra(0x80, 0x80, 0x80, 1024);
    let wire = enc.encode(&bgra, 32, 32);
    let result = dec.decode(&wire, 32, 32).unwrap();
    assert_eq!(result, bgra);
}

#[test]
fn round_trip_over_glyph_threshold_no_caching() {
    // 33x32 = 1056 pixels: too large for glyph caching
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let bgra = solid_bgra(0x80, 0x80, 0x80, 1056);
    let wire = enc.encode(&bgra, 33, 32);
    let result = dec.decode(&wire, 33, 32).unwrap();
    assert_eq!(result, bgra);
}

#[test]
fn round_trip_two_color_stripe() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let mut bgra = Vec::new();
    for _ in 0..50 {
        bgra.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF]);
    }
    for _ in 0..50 {
        bgra.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF]);
    }
    let wire = enc.encode(&bgra, 100, 1);
    let result = dec.decode(&wire, 100, 1).unwrap();
    assert_eq!(result, bgra);
}

// ============================================================================
// Adversarial Input (no panic, no hang, correct errors)
// ============================================================================

#[test]
fn adversarial_residual_max_run_length_completes_quickly() {
    // run_length = u32::MAX in a 1x1 surface: must not spin for 4B iterations
    let mut dec = ClearCodecDecoder::new();
    let residual = [0xFF, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
    let stream = make_residual_stream(0, 0, None, &residual);
    let result = dec.decode(&stream, 1, 1).unwrap();
    assert_eq!(result.len(), 4);
    assert_eq!(&result[..3], &[0xFF, 0x00, 0x00]); // BGR written correctly
}

#[test]
fn adversarial_residual_zero_run_produces_empty_output() {
    let mut dec = ClearCodecDecoder::new();
    let residual = [0xFF, 0x00, 0x00, 0x00]; // run = 0
    let stream = make_residual_stream(0, 0, None, &residual);
    let result = dec.decode(&stream, 1, 1).unwrap();
    assert_eq!(result, vec![0; 4]); // output stays zeroed
}

#[test]
fn adversarial_glyph_hit_for_uncached_index() {
    let mut dec = ClearCodecDecoder::new();
    let mut data = vec![FLAG_GLYPH_INDEX | FLAG_GLYPH_HIT, 0x00];
    data.extend_from_slice(&42u16.to_le_bytes());
    assert!(dec.decode(&data, 1, 1).is_err());
}

#[test]
fn adversarial_glyph_hit_without_glyph_index_flag() {
    let mut dec = ClearCodecDecoder::new();
    let data = [FLAG_GLYPH_HIT, 0x00];
    assert!(dec.decode(&data, 1, 1).is_err());
}

#[test]
fn adversarial_glyph_index_out_of_spec_range() {
    let mut dec = ClearCodecDecoder::new();
    // glyphIndex = 4000 (spec requires 0-3999)
    let residual = make_solid_residual(0, 0, 0, 1);
    let stream = make_residual_stream(0, FLAG_GLYPH_INDEX, Some(4000), &residual);
    assert!(dec.decode(&stream, 1, 1).is_err());
}

#[test]
fn adversarial_glyph_index_max_u16() {
    let mut dec = ClearCodecDecoder::new();
    let residual = make_solid_residual(0, 0, 0, 1);
    let stream = make_residual_stream(0, FLAG_GLYPH_INDEX, Some(u16::MAX), &residual);
    assert!(dec.decode(&stream, 1, 1).is_err());
}

#[test]
fn adversarial_composite_byte_count_overflow() {
    let mut data = vec![0x00, 0x00]; // flags, seq
    // residualByteCount + bandsByteCount overflows usize
    data.extend_from_slice(&0xFFFFFFFFu32.to_le_bytes());
    data.extend_from_slice(&1u32.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    let mut cursor = ReadCursor::new(&data);
    assert!(ClearCodecBitmapStream::decode(&mut cursor).is_err());
}

#[test]
fn adversarial_sequence_number_wraps_at_256() {
    let mut dec = ClearCodecDecoder::new();
    // Drive sequence through 0..255 and back to 0 (wrapping)
    for seq in 0..=255u8 {
        let residual = make_solid_residual(0, 0, 0, 1);
        let stream = make_residual_stream(seq, 0, None, &residual);
        dec.decode(&stream, 1, 1).unwrap();
    }
    // Wrap back to 0
    let residual = make_solid_residual(0, 0, 0, 1);
    let stream = make_residual_stream(0, 0, None, &residual);
    dec.decode(&stream, 1, 1).unwrap();
}

#[test]
fn adversarial_stream_truncated_to_1_byte() {
    let data = [0x00];
    let mut cursor = ReadCursor::new(&data);
    assert!(ClearCodecBitmapStream::decode(&mut cursor).is_err());
}

#[test]
fn adversarial_stream_empty() {
    let data = [];
    let mut cursor = ReadCursor::new(&data);
    assert!(ClearCodecBitmapStream::decode(&mut cursor).is_err());
}

// ============================================================================
// Cache State Management
// ============================================================================

#[test]
fn glyph_cache_store_then_hit() {
    let mut dec = ClearCodecDecoder::new();
    let bgra = solid_bgra(0xFF, 0x00, 0x00, 1);

    // Frame 1: store glyph at index 42
    let residual = make_solid_residual(0xFF, 0x00, 0x00, 1);
    let stream1 = make_residual_stream(0, FLAG_GLYPH_INDEX, Some(42), &residual);
    let p1 = dec.decode(&stream1, 1, 1).unwrap();
    assert_eq!(p1, bgra);

    // Frame 2: glyph hit at index 42
    let mut stream2 = vec![FLAG_GLYPH_INDEX | FLAG_GLYPH_HIT, 0x01];
    stream2.extend_from_slice(&42u16.to_le_bytes());
    let p2 = dec.decode(&stream2, 1, 1).unwrap();
    assert_eq!(p2, bgra);
}

/// MS-RDPEGFX 4.1.1.5 stores a glyph as a dimensionless linear pixel stream, so the destination
/// rectangle supplies the shape. A glyph cached at one shape may be hit at any other shape of the
/// same area.
#[test]
fn glyph_hit_accepts_a_different_shape_of_the_same_area() {
    let mut dec = ClearCodecDecoder::new();

    // Cache 16 pixels as 2x8.
    let residual = make_solid_residual(0x00, 0xFF, 0x00, 16);
    let stream1 = make_residual_stream(0, FLAG_GLYPH_INDEX, Some(7), &residual);
    let stored = dec.decode(&stream1, 2, 8).unwrap();
    assert_eq!(stored, solid_bgra(0x00, 0xFF, 0x00, 16));

    // Hit the same entry as 4x4.
    let mut stream2 = vec![FLAG_GLYPH_INDEX | FLAG_GLYPH_HIT, 0x01];
    stream2.extend_from_slice(&7u16.to_le_bytes());
    let hit = dec.decode(&stream2, 4, 4).unwrap();
    assert_eq!(hit, stored, "the pixel stream is shape-independent");
}

#[test]
fn glyph_hit_rejects_a_different_area() {
    let mut dec = ClearCodecDecoder::new();

    // Cache 16 pixels as 2x8.
    let residual = make_solid_residual(0x00, 0x00, 0xFF, 16);
    let stream1 = make_residual_stream(0, FLAG_GLYPH_INDEX, Some(9), &residual);
    dec.decode(&stream1, 2, 8).unwrap();

    // 4x8 is 32 pixels, so this is not a reshape of the cached glyph.
    let mut stream2 = vec![FLAG_GLYPH_INDEX | FLAG_GLYPH_HIT, 0x01];
    stream2.extend_from_slice(&9u16.to_le_bytes());
    assert!(dec.decode(&stream2, 4, 8).is_err());
}

#[test]
fn glyph_cache_overwrite_at_same_index() {
    let mut dec = ClearCodecDecoder::new();

    // Store red at index 0
    let red_residual = make_solid_residual(0x00, 0x00, 0xFF, 1);
    let stream1 = make_residual_stream(0, FLAG_GLYPH_INDEX, Some(0), &red_residual);
    dec.decode(&stream1, 1, 1).unwrap();

    // Overwrite with blue at index 0
    let blue_residual = make_solid_residual(0xFF, 0x00, 0x00, 1);
    let stream2 = make_residual_stream(1, FLAG_GLYPH_INDEX, Some(0), &blue_residual);
    dec.decode(&stream2, 1, 1).unwrap();

    // Hit should return blue
    let mut stream3 = vec![FLAG_GLYPH_INDEX | FLAG_GLYPH_HIT, 0x02];
    stream3.extend_from_slice(&0u16.to_le_bytes());
    let result = dec.decode(&stream3, 1, 1).unwrap();
    assert_eq!(result[0], 0xFF); // blue channel
}

#[test]
fn cache_reset_does_not_panic() {
    let mut dec = ClearCodecDecoder::new();
    let residual = make_solid_residual(0, 0, 0, 1);
    let stream1 = make_residual_stream(0, 0, None, &residual);
    dec.decode(&stream1, 1, 1).unwrap();

    let stream2 = [FLAG_CACHE_RESET, 0x01];
    let _ = dec.decode(&stream2, 0, 0);
}

#[test]
fn encoder_glyph_hit_produces_smaller_output() {
    let mut enc = ClearCodecEncoder::new();
    let bgra = solid_bgra(0xAA, 0xBB, 0xCC, 1);

    let first = enc.encode(&bgra, 1, 1);
    let second = enc.encode(&bgra, 1, 1); // should be glyph hit

    assert!(second.len() < first.len(), "glyph hit should be smaller");
}

#[test]
fn encoder_glyph_miss_after_content_change() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let red = solid_bgra(0x00, 0x00, 0xFF, 1);
    let blue = solid_bgra(0xFF, 0x00, 0x00, 1);

    let first = enc.encode(&red, 1, 1);
    let second = enc.encode(&blue, 1, 1); // different content, full encode

    // Verify both are full encodes (not glyph hits) by checking they
    // contain a composite header (minimum 14 bytes: flags + seq + 3*u32)
    assert!(second.len() >= 14, "changed content should produce a full encode");

    // Verify they decode to the correct distinct colors
    let decoded_red = dec.decode(&first, 1, 1).unwrap();
    let decoded_blue = dec.decode(&second, 1, 1).unwrap();
    assert_eq!(decoded_red, red);
    assert_eq!(decoded_blue, blue);
}

#[test]
fn encoder_sequence_numbers_increment_correctly() {
    let mut enc = ClearCodecEncoder::new();
    let bgra = solid_bgra(0, 0, 0, 1);

    let e1 = enc.encode(&bgra, 1, 1);
    let e2 = enc.encode(&bgra, 1, 1); // glyph hit
    let e3 = enc.encode(&solid_bgra(0xFF, 0xFF, 0xFF, 1), 1, 1); // different

    assert_eq!(e1[1], 0); // seq byte at offset 1
    assert_eq!(e2[1], 1);
    assert_eq!(e3[1], 2);
}

#[test]
fn encoder_cache_reset_round_trips() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let reset = enc.encode_cache_reset();
    let _ = dec.decode(&reset, 0, 0);
}

// ============================================================================
// Compression Quality
// ============================================================================

#[test]
fn solid_color_compresses_below_30_bytes() {
    let mut enc = ClearCodecEncoder::new();
    let bgra = solid_bgra(0x42, 0x84, 0xC6, 10_000);
    let wire = enc.encode(&bgra, 100, 100);
    // 10,000 pixels = 40,000 bytes raw. Solid color: header + 1 run segment.
    assert!(
        wire.len() < 30,
        "solid 100x100 should compress to <30 bytes, got {}",
        wire.len()
    );
}

#[test]
fn unique_pixels_do_not_expand_beyond_raw() {
    let mut enc = ClearCodecEncoder::new();
    let bgra: Vec<u8> = (0..100u8)
        .flat_map(|i| [i, i.wrapping_mul(2), i.wrapping_mul(3), 0xFF])
        .collect();
    let wire = enc.encode(&bgra, 100, 1);
    // Worst case: each pixel is unique, 1 segment per pixel.
    // Should not be larger than raw + header overhead.
    assert!(wire.len() < bgra.len() + 50);
}

// ============================================================================
// Multi-Frame Session Simulation
// ============================================================================

#[test]
fn session_10_frames_mixed_colors() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();

    let colors: Vec<(u8, u8, u8)> = vec![
        (0, 0, 0),
        (0xFF, 0, 0),
        (0, 0xFF, 0),
        (0, 0, 0xFF),
        (0xFF, 0xFF, 0),
        (0xFF, 0, 0xFF),
        (0, 0xFF, 0xFF),
        (0x80, 0x80, 0x80),
        (0xFF, 0xFF, 0xFF),
        (0, 0, 0),
    ];

    for (b, g, r) in &colors {
        let bgra = solid_bgra(*b, *g, *r, 4);
        let wire = enc.encode(&bgra, 2, 2);
        let result = dec.decode(&wire, 2, 2).unwrap();
        assert_eq!(result, bgra);
    }
}

#[test]
fn session_repeated_frames_hit_glyph_cache() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();
    let bgra = solid_bgra(0xDE, 0xAD, 0xBE, 4);

    let wire1 = enc.encode(&bgra, 2, 2);
    let len1 = wire1.len();
    dec.decode(&wire1, 2, 2).unwrap();

    // Subsequent encodes should be glyph hits (smaller)
    for _ in 0..5 {
        let wire = enc.encode(&bgra, 2, 2);
        assert!(wire.len() < len1, "repeated frame should use glyph cache");
        let result = dec.decode(&wire, 2, 2).unwrap();
        assert_eq!(result, bgra);
    }
}

#[test]
fn session_encoder_decoder_stay_synchronized_across_50_frames() {
    let mut enc = ClearCodecEncoder::new();
    let mut dec = ClearCodecDecoder::new();

    for i in 0u8..50 {
        let bgra = solid_bgra(i, i.wrapping_mul(3), i.wrapping_mul(7), 9);
        let wire = enc.encode(&bgra, 3, 3);
        let result = dec.decode(&wire, 3, 3).unwrap();
        assert_eq!(result, bgra, "mismatch at frame {i}");
    }
}

// ============================================================================
// Bands Layer Compositing (integration through decoder)
// ============================================================================

/// Build a 4x4 stream: an optional residual, then one band over column 1, rows 0-3, with the given background and V-bar.
fn make_one_band_stream(residual: &[u8], bkg_bgr: [u8; 3], vbar: &[u8]) -> Vec<u8> {
    make_band(0..=3, residual, bkg_bgr, vbar)
}

fn make_band(rows: core::ops::RangeInclusive<u16>, residual: &[u8], bkg_bgr: [u8; 3], vbar: &[u8]) -> Vec<u8> {
    let mut bands_data = Vec::new();
    bands_data.extend_from_slice(&1u16.to_le_bytes()); // x_start
    bands_data.extend_from_slice(&1u16.to_le_bytes()); // x_end
    bands_data.extend_from_slice(&rows.start().to_le_bytes());
    bands_data.extend_from_slice(&rows.end().to_le_bytes());
    bands_data.extend_from_slice(&bkg_bgr);
    bands_data.extend_from_slice(vbar);

    let mut stream = Vec::new();
    stream.push(0x00); // flags
    stream.push(0x00); // seq
    stream.extend_from_slice(&u32::try_from(residual.len()).unwrap().to_le_bytes());
    stream.extend_from_slice(&u32::try_from(bands_data.len()).unwrap().to_le_bytes());
    stream.extend_from_slice(&0u32.to_le_bytes()); // subcodecByteCount
    stream.extend_from_slice(residual);
    stream.extend_from_slice(&bands_data);
    stream
}

/// The blue, green and red bytes of the pixel at (x, y) in a BGRA buffer.
fn bgr_at(pixels: &[u8], width: usize, x: usize, y: usize) -> [u8; 3] {
    let offset = (y * width + x) * 4;
    pixels[offset..offset + 3].try_into().unwrap()
}

// oracle: spec MS-RDPEGFX §2.2.4.1.1.2.1.1.3 (rows below shortVBarYOn and from shortVBarYOff take the band background).
#[test]
fn decode_stream_with_bands_layer_short_vbar_cache_miss() {
    let mut dec = ClearCodecDecoder::new();

    // ShortCacheMiss with yOn 1 and yOff 3 (bits 7:0 and 13:8): red pixels at rows 1 and 2.
    let mut vbar = ((3u16 << 8) | 1).to_le_bytes().to_vec();
    vbar.extend_from_slice(&[0x00, 0x00, 0xFF, 0x00, 0x00, 0xFF]);
    let stream = make_one_band_stream(&[], [0x00, 0x00, 0x00], &vbar);

    let pixels = dec.decode(&stream, 4, 4).unwrap();
    assert_eq!(pixels.len(), 4 * 4 * 4);

    assert_eq!(bgr_at(&pixels, 4, 1, 0), [0x00, 0x00, 0x00], "background at (1,0)");
    assert_eq!(
        bgr_at(&pixels, 4, 1, 1),
        [0x00, 0x00, 0xFF],
        "short V-bar pixel at (1,1)"
    );
    assert_eq!(
        bgr_at(&pixels, 4, 1, 2),
        [0x00, 0x00, 0xFF],
        "short V-bar pixel at (1,2)"
    );
    assert_eq!(bgr_at(&pixels, 4, 1, 3), [0x00, 0x00, 0x00], "background at (1,3)");
}

// oracle: reference FreeRDP/FreeRDP@65bcca1913a2:libfreerdp/codec/clear.c (clear_decompress_bands_data fills an empty VBAR_CACHE_HIT entry with zero bytes through resize_vbar_entry).
#[test]
fn vbar_cache_hit_on_empty_entry_draws_zero_pixels() {
    let mut dec = ClearCodecDecoder::new();
    let white = make_solid_residual(0xFF, 0xFF, 0xFF, 16);
    let stream = make_one_band_stream(&white, [0x00, 0x00, 0xFF], &(0x8000u16 | 7).to_le_bytes());

    let pixels = dec.decode(&stream, 4, 4).unwrap();

    for y in 0..4 {
        assert_eq!(bgr_at(&pixels, 4, 1, y), [0x00, 0x00, 0x00], "column 1, row {y}");
        assert_eq!(bgr_at(&pixels, 4, 0, y), [0xFF, 0xFF, 0xFF], "column 0, row {y}");
        assert_eq!(bgr_at(&pixels, 4, 2, y), [0xFF, 0xFF, 0xFF], "column 2, row {y}");
    }
}

// oracle: reference FreeRDP/FreeRDP@65bcca1913a2:libfreerdp/codec/clear.c (clear_decompress_bands_data takes the pixel count of an empty SHORT_VBAR_CACHE_HIT entry as zero and fills the column with the band background).
#[test]
fn short_vbar_cache_hit_on_empty_entry_draws_band_background() {
    let mut dec = ClearCodecDecoder::new();
    let white = make_solid_residual(0xFF, 0xFF, 0xFF, 16);
    let mut vbar = (0x4000u16 | 9).to_le_bytes().to_vec();
    vbar.push(1); // yOn
    let stream = make_one_band_stream(&white, [0x00, 0x00, 0xFF], &vbar);

    let pixels = dec.decode(&stream, 4, 4).unwrap();

    for y in 0..4 {
        assert_eq!(bgr_at(&pixels, 4, 1, y), [0x00, 0x00, 0xFF], "column 1, row {y}");
        assert_eq!(bgr_at(&pixels, 4, 3, y), [0xFF, 0xFF, 0xFF], "column 3, row {y}");
    }
}

// oracle: mutant guard against dropping the yOn bound on a short V-bar cache hit, which FreeRDP clamps but IronRDP rejects.
#[rstest]
#[case::visible(4)]
#[case::clipped_in_x(1)]
fn short_vbar_cache_hit_on_empty_entry_still_checks_y_on(#[case] width: u16) {
    let mut dec = ClearCodecDecoder::new();
    let mut vbar = (0x4000u16 | 9).to_le_bytes().to_vec();
    vbar.push(5); // yOn past the 4-row band
    let stream = make_one_band_stream(&[], [0x00, 0x00, 0xFF], &vbar);

    let error = dec
        .decode(&stream, width, 4)
        .expect_err("yOn past the band should fail");

    // oracle: mutant guard against rejecting the stream for a reason other than the yOn bound.
    assert!(
        matches!(
            error.kind(),
            DecodeErrorKind::InvalidField {
                field: "shortVBarYOn",
                ..
            }
        ),
        "expected the yOn bound error, got {:?}",
        error.kind()
    );
}

#[test]
fn adversarial_large_dimensions_rejected() {
    // 65535x65535 would allocate ~17GB. The decoder should reject it.
    let mut dec = ClearCodecDecoder::new();
    let residual = make_solid_residual(0, 0, 0, 1);
    let stream = make_residual_stream(0, 0, None, &residual);
    assert!(dec.decode(&stream, u16::MAX, u16::MAX).is_err());
}

#[test]
fn large_but_reasonable_dimensions_accepted() {
    // 1920x1080 = 2,073,600 pixels should work fine
    let mut dec = ClearCodecDecoder::new();
    let residual = make_solid_residual(0x42, 0x42, 0x42, 1920 * 1080);
    let stream = make_residual_stream(0, 0, None, &residual);
    let result = dec.decode(&stream, 1920, 1080).unwrap();
    assert_eq!(result.len(), 1920 * 1080 * 4);
    // Spot-check first pixel
    assert_eq!(&result[..4], &[0x42, 0x42, 0x42, 0xFF]);
}

// oracle: mutant painting the untouched zero-filled pixels opaque along with the band.
#[test]
fn only_the_painted_pixels_are_opaque() {
    let mut decoder = ClearCodecDecoder::new();
    let band = make_band(1..=1, &[], [1, 2, 3], &[0, 0]);
    let pixels = decoder.decode(&band, 3, 3).unwrap();
    let mut expected = [0; 3 * 3 * 4];
    expected[16..20].copy_from_slice(&[1, 2, 3, 255]);
    assert_eq!(pixels, expected);
}

// oracle: mutant skipping cache insertion when the destination is clipped in x or y.
// Both subsequent hits reference the first miss, at index zero.
#[rstest]
#[case::clipped_in_x(1, 4, 0..=3)]
#[case::clipped_in_y(2, 2, 2..=5)]
fn clipped_column_can_be_reused_from_both_caches(
    #[case] width: u16,
    #[case] height: u16,
    #[case] rows: core::ops::RangeInclusive<u16>,
) {
    let mut decoder = ClearCodecDecoder::new();
    let residual = make_solid_residual(10, 11, 12, 4);
    let miss = make_band(rows, &residual, [1, 2, 3], &[1, 2, 4, 5, 6]);
    assert_eq!(
        decoder.decode(&miss, width, height).unwrap(),
        [10, 11, 12, 255].repeat(4)
    );

    let full = make_one_band_stream(&[], [7, 8, 9], &[0, 0x80]);
    let pixels = decoder.decode(&full, 2, 4).unwrap();
    assert_eq!(bgr_at(&pixels, 2, 1, 0), [1, 2, 3]);
    assert_eq!(bgr_at(&pixels, 2, 1, 1), [4, 5, 6]);

    // A short hit reuses only the foreground at a new yOn.
    let short = make_one_band_stream(&[], [7, 8, 9], &[0, 0x40, 2]);
    let pixels = decoder.decode(&short, 2, 4).unwrap();
    assert_eq!(bgr_at(&pixels, 2, 1, 1), [7, 8, 9]);
    assert_eq!(bgr_at(&pixels, 2, 1, 2), [4, 5, 6]);
}

proptest::proptest! {
    // oracle: mutant clipping the cache entry together with the destination
    // or letting the cached column paint outside its band.
    #[test]
    fn band_clip_affects_only_visible_writes(
        width in 1u16..=5,
        height in 1u16..=64,
        top in 0u16..=32,
        span in 1u8..=52,
    ) {
        let mut decoder = ClearCodecDecoder::new();
        let bottom = top + u16::from(span) - 1;
        let residual = make_solid_residual(10, 11, 12, u32::from(width) * u32::from(height));
        let miss = make_band(top..=bottom, &residual, [1, 2, 3], &[span - 1, span, 4, 5, 6]);
        let pixels = decoder.decode(&miss, width, height).unwrap();
        for y in 0..height {
            for x in 0..width {
                let expected = match (x, y) {
                    (1, row) if row == bottom => [4, 5, 6],
                    (1, row) if (top..bottom).contains(&row) => [1, 2, 3],
                    _ => [10, 11, 12],
                };
                proptest::prop_assert_eq!(bgr_at(&pixels, usize::from(width), usize::from(x), usize::from(y)), expected);
            }
        }

        // A subsequent full-height hit always recovers the last foreground
        // pixel, even when neither its row nor its column fit the first image.
        let hit = make_band(0..=u16::from(span - 1), &[], [7, 8, 9], &[0, 0x80]);
        let full = decoder.decode(&hit, 2, u16::from(span)).unwrap();
        proptest::prop_assert_eq!(bgr_at(&full, 2, 1, usize::from(span - 1)), [4, 5, 6]);
    }
}

// oracle: spec MS-RDPEGFX §2.2.4.1.1.2.1 (CLEARCODEC_BAND, yEnd is the inclusive last row).
// Rows two and three below the two-row band must retain the residual color.
#[test]
fn full_column_hit_stops_at_the_current_band_bottom() {
    let mut decoder = ClearCodecDecoder::new();
    let miss = make_one_band_stream(&[], [1, 2, 3], &[0, 0]);
    decoder.decode(&miss, 2, 4).unwrap();
    let residual = make_solid_residual(7, 8, 9, 8);
    let hit = make_band(0..=1, &residual, [0; 3], &[0, 0x80]);
    let pixels = decoder.decode(&hit, 2, 4).unwrap();
    assert_eq!(bgr_at(&pixels, 2, 1, 1), [1, 2, 3]);
    assert_eq!(bgr_at(&pixels, 2, 1, 2), [7, 8, 9]);
    assert_eq!(bgr_at(&pixels, 2, 1, 3), [7, 8, 9]);
}

// oracle: reference FreeRDP/FreeRDP@65bcca1913a2:libfreerdp/codec/clear.c,
// resize_vbar_entry preserves rows when count changes within the allocated size.
#[test]
fn a_shorter_hit_preserves_the_cached_tail_for_a_later_full_height_hit() {
    let mut decoder = ClearCodecDecoder::new();
    let miss = make_one_band_stream(&[], [1, 2, 3], &[0, 0]);
    decoder.decode(&miss, 2, 4).unwrap();
    let residual = make_solid_residual(7, 8, 9, 8);
    let shorter = make_band(0..=1, &residual, [0; 3], &[0, 0x80]);
    decoder.decode(&shorter, 2, 4).unwrap();
    let full_height = make_one_band_stream(&residual, [0; 3], &[0, 0x80]);
    let pixels = decoder.decode(&full_height, 2, 4).unwrap();
    assert_eq!(bgr_at(&pixels, 2, 1, 2), [1, 2, 3]);
    assert_eq!(bgr_at(&pixels, 2, 1, 3), [1, 2, 3]);
}

// oracle: reference FreeRDP/FreeRDP@65bcca1913a2:libfreerdp/codec/clear.c,
// resize_vbar_entry zero-fills rows when a full V-bar grows.
#[test]
fn full_column_in_a_taller_band_paints_the_extra_rows_black() {
    let mut decoder = ClearCodecDecoder::new();
    let miss = make_band(0..=1, &[], [1, 2, 3], &[0, 0]);
    decoder.decode(&miss, 2, 4).unwrap();
    let residual = make_solid_residual(7, 8, 9, 8);
    let hit = make_one_band_stream(&residual, [4, 5, 6], &[0, 0x80]);
    let pixels = decoder.decode(&hit, 2, 4).unwrap();
    assert_eq!(bgr_at(&pixels, 2, 1, 1), [1, 2, 3]);
    assert_eq!(bgr_at(&pixels, 2, 1, 2), [0, 0, 0]);
    assert_eq!(&pixels[28..], [0, 0, 0, 255]);
}

// oracle: spec MS-RDPEGFX §2.2.4.1.1.1.1
#[rstest]
#[case::longest_in_one_byte(0xFE, &[0xFE])]
#[case::shortest_in_two_bytes(0xFF, &[0xFF, 0xFF, 0x00])]
#[case::longest_in_two_bytes(0xFFFE, &[0xFF, 0xFE, 0xFF])]
#[case::shortest_in_four_bytes(0xFFFF, &[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00])]
fn run_length_takes_the_shortest_form(#[case] run_length: u32, #[case] expected: &[u8]) {
    let residual = make_solid_residual(0x11, 0x22, 0x33, run_length);
    assert_eq!(residual[..3], [0x11, 0x22, 0x33]);
    assert_eq!(&residual[3..], expected);
}

#[test]
fn glyph_index_starts_over_after_the_last_one() {
    let glyph = |number: u16| {
        let [low, high] = number.to_le_bytes();
        solid_bgra(low, high, 0, 4)
    };
    let mut enc = ClearCodecEncoder::new();
    for number in 0..4001 {
        let wire = enc.encode(&glyph(number), 2, 2);
        let index = u16::from_le_bytes([wire[2], wire[3]]);
        // oracle: spec MS-RDPEGFX §2.2.4.1 (glyphIndex MUST be in the range 0 to 3,999).
        assert!(index <= 3999);
        // oracle: mutant that doesn't store every small bitmap, or not in the order of the indices.
        assert_eq!(wire[0], FLAG_GLYPH_INDEX);
        assert_eq!(index, number % 4000);
    }

    // Glyph 4000 has replaced glyph 0, and glyph 1 is still there.
    // oracle: mutant that still finds a glyph that has been replaced, or replaces another one than the oldest.
    assert_eq!(enc.encode(&glyph(4000), 2, 2)[2..], [0x00, 0x00]);
    assert_eq!(enc.encode(&glyph(1), 2, 2)[2..], [0x01, 0x00]);
    assert_eq!(enc.encode(&glyph(0), 2, 2)[0], FLAG_GLYPH_INDEX);
}
