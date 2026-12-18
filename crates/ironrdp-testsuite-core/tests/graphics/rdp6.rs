use ironrdp_graphics::rdp6::{
    BitmapDecodeError, BitmapEncodeError, BitmapStreamDecoder, BitmapStreamEncoder, RgbAChannels, RgbChannels,
    RleEncodeError,
};
use proptest::prelude::*;
use rstest::rstest;

/// A body too short for the declared bitmap is rejected before the output buffer grows.
#[rstest]
// RLE, alpha plane present, ARGB, followed by a two-byte body.
#[case::rle(&[0x10, 0x00, 0x00])]
// No RLE, no alpha plane, ARGB, followed by a one-byte body and the padding byte.
#[case::raw(&[0x20, 0x00, 0x00])]
fn short_body_is_rejected_before_allocating(#[case] stream: &[u8]) {
    let mut output = Vec::new();

    let result = BitmapStreamDecoder::default().decode_bitmap_stream_to_rgb24(stream, &mut output, 4096, 4096);

    assert!(matches!(result, Err(BitmapDecodeError::InvalidUncompressedDataSize)));
    assert_eq!(output.capacity(), 0);
}

// oracle: mutant reserving RGBA pixels before rejecting an incomplete body.
#[rstest]
#[case::rle(&[0x10, 0x00, 0x00])]
#[case::raw(&[0x20, 0x00, 0x00])]
fn short_rgba_body_is_rejected_before_allocating(#[case] stream: &[u8]) {
    let mut output = Vec::new();
    let result = BitmapStreamDecoder::default().decode_bitmap_stream_to_rgba32(stream, &mut output, 4096, 4096);
    assert!(matches!(result, Err(BitmapDecodeError::InvalidUncompressedDataSize)));
    assert_eq!(output.capacity(), 0);
}

// oracle: property round-trip of the RGB samples in a lossless ARGB stream.
// The fourth output byte is always opaque, regardless of input opacity.
proptest! {
    #[test]
    fn rgba_preserves_the_color_samples_of_encoded_bitmaps(
        (width, height, source) in (1usize..=64, 1usize..=16).prop_flat_map(|(width, height)| {
            (Just(width), Just(height), proptest::collection::vec(any::<u8>(), width * height * 4))
        })
    ) {
        let mut expected = source.clone();
        for pixel in expected.chunks_exact_mut(4) {
            pixel[3] = 0xff;
        }
        let mut encoder = BitmapStreamEncoder::new(width, height);
        let mut decoder = BitmapStreamDecoder::default();
        let mut wire = vec![0; 2 + 2 * source.len()];
        for rle in [false, true] {
            for alpha in [false, true] {
                let size = if alpha {
                    encoder.encode_bitmap_alpha::<RgbAChannels>(&source, &mut wire, rle)
                } else {
                    encoder.encode_bitmap::<RgbAChannels>(&source, &mut wire, rle)
                }.expect("room for a control byte per sample plus framing");
                let mut actual = Vec::new();
                decoder.decode_bitmap_stream_to_rgba32(&wire[..size], &mut actual, width, height).unwrap();
                prop_assert_eq!(&actual, &expected, "rle={}, alpha={}", rle, alpha);
            }
        }
    }
}

#[rstest]
#[case::plane_size(&[0x30, 0xF2], usize::MAX, 2)]
#[case::plane_size_wrapping_to_zero(&[0x20, 0x00], usize::MAX / 2 + 1, 2)]
#[case::planes_total(&[0x30, 0xF2], usize::MAX / 2, 1)]
#[case::planes_total_with_alpha(&[0x00, 0x00], usize::MAX / 4 + 1, 1)]
fn bitmap_size_overflowing_usize_is_rejected(#[case] stream: &[u8], #[case] width: usize, #[case] height: usize) {
    let mut output = Vec::new();

    let result = BitmapStreamDecoder::default().decode_bitmap_stream_to_rgb24(stream, &mut output, width, height);

    assert!(matches!(result, Err(BitmapDecodeError::InvalidUncompressedDataSize)));
}

// The shortest body each bitmap can have: every scan line of every plane is a single segment
// repeating zero, either 47 times (controlByte 0xF2) or 24 times (controlByte 0x81).
const RLE_ARGB_47X2: &[u8] = &[0x30, 0xF2, 0xF2, 0xF2, 0xF2, 0xF2, 0xF2];
const RLE_ALPHA_ARGB_47X2: &[u8] = &[0x10, 0xF2, 0xF2, 0xF2, 0xF2, 0xF2, 0xF2, 0xF2, 0xF2];
// Color loss level 1 with chroma subsampling: the two chroma planes are 24x2.
const RLE_SUBSAMPLED_AYCOCG_47X3: &[u8] = &[0x39, 0xF2, 0xF2, 0xF2, 0x81, 0x81, 0x81, 0x81];

#[rstest]
#[case::argb(RLE_ARGB_47X2, 47, 2)]
#[case::alpha_argb(RLE_ALPHA_ARGB_47X2, 47, 2)]
#[case::subsampled_aycocg(RLE_SUBSAMPLED_AYCOCG_47X3, 47, 3)]
fn rle_body_of_minimum_size_decodes(#[case] stream: &[u8], #[case] width: usize, #[case] height: usize) {
    let mut output = Vec::new();

    BitmapStreamDecoder::default()
        .decode_bitmap_stream_to_rgb24(stream, &mut output, width, height)
        .expect("a body of one segment per scan line is complete");

    assert_eq!(output, vec![0; width * height * 3]);
}

#[rstest]
#[case::argb(RLE_ARGB_47X2, 47, 2)]
#[case::alpha_argb(RLE_ALPHA_ARGB_47X2, 47, 2)]
#[case::subsampled_aycocg(RLE_SUBSAMPLED_AYCOCG_47X3, 47, 3)]
fn rle_body_one_byte_below_minimum_size_is_rejected(
    #[case] stream: &[u8],
    #[case] width: usize,
    #[case] height: usize,
) {
    let mut output = Vec::new();

    let result = BitmapStreamDecoder::default().decode_bitmap_stream_to_rgb24(
        &stream[..stream.len() - 1],
        &mut output,
        width,
        height,
    );

    assert!(matches!(result, Err(BitmapDecodeError::InvalidUncompressedDataSize)));
}

fn assert_rle_rgb24_round_trip(rgb: &[u8], width: usize, height: usize) {
    let mut wire = vec![0; 2 + 2 * rgb.len()];
    let written = BitmapStreamEncoder::new(width, height)
        .encode_bitmap::<RgbChannels>(rgb, &mut wire, true)
        .expect("destination buffer holds worst-case RLE output");

    let mut decoded = Vec::new();
    BitmapStreamDecoder::default()
        .decode_bitmap_stream_to_rgb24(&wire[..written], &mut decoded, width, height)
        .expect("encoded RLE bitmap must decode");

    assert_eq!(decoded, rgb);
}

fn structured_rgb24_strategy() -> impl Strategy<Value = (usize, usize, Vec<u8>)> {
    (1usize..=96, 1usize..=16).prop_flat_map(|(width, height)| {
        // Build rows from short and long runs, occasionally repeating the previous row.
        let chunk = prop_oneof![
            3 => (any::<[u8; 3]>(), 1usize..=8),
            2 => (any::<[u8; 3]>(), 9usize..=64),
        ];
        let row = proptest::collection::vec(chunk, 1..=width.min(32)).prop_map(move |chunks| {
            let mut pixels = Vec::with_capacity(width * 3);
            for (px, len) in chunks {
                let take = len.min((width * 3 - pixels.len()) / 3);
                for _ in 0..take {
                    pixels.extend_from_slice(&px);
                }
            }
            pixels.resize(width * 3, 0);
            pixels
        });
        let rows = proptest::collection::vec((any::<bool>(), row), height);
        (Just(width), Just(height), rows).prop_map(|(width, height, rows)| {
            let mut rgb = Vec::with_capacity(width * height * 3);
            let mut prev: Option<Vec<u8>> = None;
            for (repeat_prev, row) in rows {
                let current = match (repeat_prev, &prev) {
                    (true, Some(previous)) => previous.clone(),
                    _ => row,
                };
                rgb.extend_from_slice(&current);
                prev = Some(current);
            }
            (width, height, rgb)
        })
    })
}

// oracle: property round-trip of RLE-encoded RGB24 planes across generated widths, heights, runs, and repeated rows.
proptest! {
    #[test]
    fn rle_structured_planes_round_trip((width, height, rgb) in structured_rgb24_strategy()) {
        assert_rle_rgb24_round_trip(&rgb, width, height);
    }
}

// oracle: property round-trip of identical adjacent rows across the fast-path threshold (width 4) and long-run boundaries.
#[rstest]
#[case::width_1(1)]
#[case::width_2(2)]
#[case::width_3(3)]
#[case::width_4(4)]
#[case::width_16(16)]
#[case::width_17(17)]
#[case::width_18(18)]
#[case::width_19(19)]
#[case::width_20(20)]
#[case::width_48(48)]
#[case::width_64(64)]
fn rle_identical_adjacent_rows_round_trip(#[case] width: usize) {
    let row_a: Vec<u8> = (0..width)
        .flat_map(|x| {
            let base = u8::try_from((x * 13) % 256).expect("value fits in u8");
            [base, base.wrapping_add(73), 255u8.wrapping_sub(base)]
        })
        .collect();
    let row_b: Vec<u8> = (0..width)
        .flat_map(|x| {
            let base = u8::try_from((x * 29 + 128) % 256).expect("value fits in u8");
            [base, base.wrapping_sub(1), base.wrapping_add(127)]
        })
        .collect();

    // Repeat row_a twice, switch to row_b, then repeat row_b to verify row-buffer swapping after both branches.
    let mut rgb = Vec::with_capacity(row_a.len() * 5);
    rgb.extend_from_slice(&row_a);
    rgb.extend_from_slice(&row_a);
    rgb.extend_from_slice(&row_a);
    rgb.extend_from_slice(&row_b);
    rgb.extend_from_slice(&row_b);

    assert_rle_rgb24_round_trip(&rgb, width, 5);
}

// oracle: spec MS-RDPEGDI §2.2.2.5.1.2
#[rstest]
// Width 3 is below the 4-byte minimum run threshold, so three zero deltas stay raw (control 0x30).
#[case::width_3(&[1, 2, 3], &[0x30, 1, 2, 3, 0x30, 0x00, 0x00, 0x00])]
// Width 4 hits the minimum run threshold: one zero byte plus a run of 3 (control 0x13).
#[case::width_4(&[1, 2, 3, 4], &[0x40, 1, 2, 3, 4, 0x13, 0x00])]
// Width 48 splits 47 zero repeats into 1+15 (0x1F, 0x00) and special long-run 32 (0x02).
#[case::width_48(&[0xAA; 48], &[0x1F, 0xAA, 0x02, 0x1F, 0x00, 0x02])]
// Width 64 splits 63 zero repeats into 1+15 (0x1F, 0x00), special long-run 47 (0xF2), and raw 1 (0x10, 0x00).
#[case::width_64(&[0x55; 64], &[0x1F, 0x55, 0xF2, 0x10, 0x55, 0x1F, 0x00, 0xF2, 0x10, 0x00])]
// Width 67 splits 66 zero repeats into 1+15 (0x1F, 0x00), special long-run 47 (0xF2), and 1+3 (0x13, 0x00).
#[case::width_67(&[0x33; 67], &[0x1F, 0x33, 0xF2, 0x13, 0x33, 0x1F, 0x00, 0xF2, 0x13, 0x00])]
fn rle_identical_adjacent_rows_wire_bytes(#[case] row: &[u8], #[case] expected_plane: &[u8]) {
    let plane: Vec<u8> = row.iter().chain(row).copied().collect();
    let mut wire = vec![0; 1 + expected_plane.len() * 3 + 16];
    let written = BitmapStreamEncoder::new(row.len(), 2)
        .encode_channels_stream(
            (plane.iter().copied(), plane.iter().copied(), plane.iter().copied()),
            &mut wire,
            true,
        )
        .expect("destination buffer holds encoded planes");

    // Format header 0x30: ARGB (cll=0), RLE enabled (0x10), no alpha plane (0x20).
    let mut expected = Vec::with_capacity(1 + expected_plane.len() * 3);
    expected.push(0x30);
    expected.extend_from_slice(expected_plane);
    expected.extend_from_slice(expected_plane);
    expected.extend_from_slice(expected_plane);

    assert_eq!(&wire[..written], expected.as_slice());
}

// oracle: property round-trip of scanline run-slicing boundaries and long-run remainder encoding.
#[rstest]
#[case::runs_of_2_3_4_and_trailing_raw(&[7, 7, 1, 8, 8, 8, 2, 9, 9, 9, 9, 3, 4, 4, 4])]
#[case::trailing_run_of_4(&[1, 2, 3, 9, 9, 9, 9])]
#[case::back_to_back_runs(&[1, 1, 1, 1, 2, 2, 2, 2, 2, 3, 3, 3, 3])]
#[case::raw_over_15_before_run(&[
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 42, 42, 42, 42, 42,
])]
#[case::long_run_remainder_1(&[5; 17])]
#[case::long_run_remainder_2(&[5; 18])]
#[case::long_run_remainder_3(&[5; 19])]
#[case::long_run_remainder_4(&[5; 20])]
#[case::long_run_63(&[5; 63])]
#[case::long_run_64(&[5; 64])]
fn rle_scanline_run_slicing_round_trip(#[case] plane: &[u8]) {
    let rgb: Vec<u8> = plane
        .iter()
        .flat_map(|&v| [v, v.wrapping_add(1), 255u8.wrapping_sub(v)])
        .collect();

    assert_rle_rgb24_round_trip(&rgb, plane.len(), 1);
}

// oracle: property round-trip covering all 256 signed delta values (MS-RDPEGDI 3.1.9.2.1), including wrapping subtraction.
#[test]
fn rle_signed_delta_wraparound_round_trip() {
    let width = 256;
    let baseline: Vec<u8> = (0..width)
        .flat_map(|x| {
            let v = u8::try_from(x).expect("x is in 0..256");
            [0, 200, v]
        })
        .collect();

    let mut rgb = Vec::with_capacity(baseline.len() * 3);
    // Row 0: baseline values.
    rgb.extend_from_slice(&baseline);
    // Row 1: every delta 0..=255 from 0, from 200 (wrapping across 0/255), and negated from x.
    for x in 0..width {
        let v = u8::try_from(x).expect("x is in 0..256");
        rgb.extend_from_slice(&[v, 200u8.wrapping_add(v), 0u8.wrapping_sub(v)]);
    }
    // Row 2: reverse deltas back to the row 0 baseline.
    rgb.extend_from_slice(&baseline);

    assert_rle_rgb24_round_trip(&rgb, width, 3);
}

// oracle: mutant accepting a truncated first or subsequent scanline instead of returning NotEnoughBytes.
#[rstest]
#[case::partial_first_scanline(8, 1, 5)]
#[case::partial_second_scanline(8, 2, 10)]
fn rle_truncated_scanline_is_rejected(#[case] width: usize, #[case] height: usize, #[case] count: usize) {
    let mut wire = vec![0; 64];
    let samples = 0..u8::try_from(count).expect("count fits in u8");
    let result = BitmapStreamEncoder::new(width, height).encode_channels_stream(
        (samples.clone(), samples.clone(), samples),
        &mut wire,
        true,
    );

    assert!(matches!(
        result,
        Err(BitmapEncodeError::Rle(RleEncodeError::NotEnoughBytes))
    ));
}
