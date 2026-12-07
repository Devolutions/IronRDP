use ironrdp_graphics::dwt_extrapolate::band_layout;
use ironrdp_graphics::progressive::{
    TileState, decode_first_pass, encode_first_pass, rgba_to_ycbcr, samples_to_fixed_point,
};
use ironrdp_pdu::codecs::rfx::progressive::ComponentCodecQuant;

use super::dwt::ENCODED_DWT;

/// Real-valued lifting of [MS-RDPRFX] Figure 6 for one reduce-extrapolate pass.
/// A 64-sample input first gets a 65th sample, 2 * IC64 - IC63, as [MS-RDPEGFX] [3.2.8.1.2.2] extrapolates it.
///
/// [MS-RDPRFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/
/// [3.2.8.1.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f6cbf151-d83e-4f7a-a290-809e376f7722
fn real_lift(input: &[f64], low: usize, high: usize) -> (Vec<f64>, Vec<f64>) {
    let mut x = input.to_vec();
    if high + 1 < low {
        x.push(2.0 * input[input.len() - 1] - input[input.len() - 2]);
    }
    let h: Vec<f64> = (0..x.len() / 2)
        .map(|i| (x[2 * i + 1] - (x[2 * i] + x[2 * i + 2]) / 2.0) / 2.0)
        .collect();
    let l = (0..low)
        .map(|i| x[2 * i] + (h[i.saturating_sub(1)] + h[i.min(h.len() - 1)]) / 2.0)
        .collect();
    (l, h[..high].to_vec())
}

/// The three-level reduce-extrapolate forward DWT in real arithmetic, in the band order of [`band_layout`].
#[expect(clippy::similar_names, reason = "hl, lh, hh and ll are the sub-band names")]
fn real_reduce_extrapolate_dwt(tile: &[i16; 4096]) -> Vec<f64> {
    let mut out: Vec<f64> = tile.iter().map(|&sample| f64::from(sample)).collect();
    let bands = band_layout();
    for level in 0..3 {
        let hl = bands[3 * level];
        let (low, high, start) = (hl.height, hl.width, hl.offset);
        let size = low + high;
        let block = out[start..start + size * size].to_vec();

        let mut l_rows = vec![vec![0.0; size]; low];
        let mut h_rows = vec![vec![0.0; size]; high];
        for column in 0..size {
            let samples: Vec<f64> = (0..size).map(|row| block[row * size + column]).collect();
            let (l, h) = real_lift(&samples, low, high);
            for (row, value) in l.into_iter().enumerate() {
                l_rows[row][column] = value;
            }
            for (row, value) in h.into_iter().enumerate() {
                h_rows[row][column] = value;
            }
        }

        let (mut hl_band, mut lh_band, mut hh_band, mut ll_band) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for row in &l_rows {
            let (l, h) = real_lift(row, low, high);
            ll_band.extend(l);
            hl_band.extend(h);
        }
        for row in &h_rows {
            let (l, h) = real_lift(row, low, high);
            lh_band.extend(l);
            hh_band.extend(h);
        }
        out.splice(
            start..start + size * size,
            hl_band.into_iter().chain(lh_band).chain(hh_band).chain(ll_band),
        );
    }
    out
}

const TILE_RGBA_LEN: usize = 64 * 64 * 4;

fn le_i16_values(bytes: &[u8]) -> impl Iterator<Item = i16> + '_ {
    bytes.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
}

/// Real-valued inverse lifting of MS-RDPRFX Figure 14 for one reduce-extrapolate pass.
/// The last pass first gets a zero 32nd high-pass value and drops the 65th sample it then makes, as MS-RDPEGFX
/// 3.3.8.2.2 describes.
fn real_unlift(low: &[f64], high: &[f64]) -> Vec<f64> {
    let mut h = high.to_vec();
    if low.len() > high.len() + 1 {
        h.push(0.0);
    }
    let last = h.len() - 1;
    let even: Vec<f64> = (0..low.len())
        .map(|n| low[n] - (h[n.saturating_sub(1)] + h[n.min(last)]) / 2.0)
        .collect();
    let mut x = Vec::with_capacity(2 * low.len());
    for (n, &sample) in even.iter().enumerate() {
        x.push(sample);
        if let Some(&next) = even.get(n + 1) {
            x.push(2.0 * h[n] + (sample + next) / 2.0);
        }
    }
    x.truncate(low.len() + high.len());
    x
}

/// The three-level reduce-extrapolate inverse DWT in real arithmetic, from coefficients in the band order of
/// [`band_layout`] to a 64x64 tile.
#[expect(clippy::similar_names, reason = "hl, lh, hh and ll are the sub-band names")]
fn real_reduce_extrapolate_idwt(coefficients: &[f64]) -> Vec<f64> {
    let mut buffer = coefficients.to_vec();
    let bands = band_layout();
    for level in (0..3).rev() {
        let hl = bands[3 * level];
        let (low, high, start) = (hl.height, hl.width, hl.offset);
        let size = low + high;
        let block = &buffer[start..start + size * size];
        let (hl_band, rest) = block.split_at(low * high);
        let (lh_band, rest) = rest.split_at(high * low);
        let (hh_band, ll_band) = rest.split_at(high * high);

        let l_rows: Vec<Vec<f64>> = ll_band
            .chunks_exact(low)
            .zip(hl_band.chunks_exact(high))
            .map(|(l, h)| real_unlift(l, h))
            .collect();
        let h_rows: Vec<Vec<f64>> = lh_band
            .chunks_exact(low)
            .zip(hh_band.chunks_exact(high))
            .map(|(l, h)| real_unlift(l, h))
            .collect();

        let mut tile = vec![0.0; size * size];
        for column in 0..size {
            let l: Vec<f64> = l_rows.iter().map(|row| row[column]).collect();
            let h: Vec<f64> = h_rows.iter().map(|row| row[column]).collect();
            for (row, value) in real_unlift(&l, &h).into_iter().enumerate() {
                tile[row * size + column] = value;
            }
        }
        buffer.splice(start..start + size * size, tile);
    }
    buffer
}

const fn uniform_quant(value: u8) -> ComponentCodecQuant {
    ComponentCodecQuant {
        ll3: value,
        hl3: value,
        lh3: value,
        hh3: value,
        hl2: value,
        lh2: value,
        hh2: value,
        hl1: value,
        lh1: value,
        hh1: value,
    }
}

#[test]
fn the_reduce_extrapolate_forward_transform_keeps_the_halves_of_its_lifting_steps() {
    // oracle: spec MS-RDPRFX §3.1.8.1.4 (the lifting steps of Figure 6, with their floors taken at 1/16)
    // oracle: spec MS-RDPRFX §4.2.4.3 (12.4 fixed point, the precision it gives RDP 8.1)
    // oracle: spec MS-RDPEGFX §3.2.8.1.2.2 (the 65th sample, extrapolated)
    // oracle: spec MS-RDPRFX §3.1.8.1.5 (a scale of 1/2 doubles each coefficient before it's rounded)
    //
    // Every value the lifting steps compute on this tile, the inner averages included, is a multiple of 1/16, so the
    // floors drop nothing and the values below are exact, as MS-RDPEGFX §3.2.8.1.2.2 derives H32 with exact weights.
    // Every row is 0, 1, 0, 1 and so on, so the vertical passes change nothing and each level is one row.
    // Level 1: H = (1 - 0) / 2 = 1/2 at all 31 places, and L is 1/2 thirty-one times, then 0 + (1/2 + 0) / 2 = 1/4,
    // then the extrapolated 2 * 1 - 0 = 2.
    // Level 2: H is 0 but for the last, (1/4 - (1/2 + 2) / 2) / 2 = -1/2, and L is 1/2 fifteen times, then
    // 1/2 - 1/4 = 1/4, then 2 - 1/2 = 3/2.
    // Level 3: H is 0 but for the last, (1/4 - (1/2 + 3/2) / 2) / 2 = -3/8, and L is 1/2 seven times, then
    // 1/2 - 3/16 = 5/16, then 3/2 - 3/8 = 9/8.
    // Doubled, no value is a half, so HL1 is 1, the last column of HL2 and of HL3 is -1, and every row of LL3 is seven
    // 1s, then 1 (from 5/8) and 2 (from 9/4).
    // Decoding at a scale of 1 reads the quantized values back unchanged.
    let mut tile = [0i16; 4096];
    for (index, sample) in tile.iter_mut().enumerate() {
        *sample = i16::from(index % 2 == 1);
    }

    let mut encoded = [0u8; 8192];
    let length = encode_first_pass(
        &mut tile,
        &mut encoded,
        &uniform_quant(5),
        &ComponentCodecQuant::LOSSLESS,
        true,
    )
    .unwrap();

    let mut coefficients = [0i16; 4096];
    let mut sign = [0i8; 4096];
    decode_first_pass(
        &encoded[..length],
        &uniform_quant(6),
        &ComponentCodecQuant::LOSSLESS,
        true,
        &mut coefficients,
        &mut sign,
    )
    .unwrap();

    let bands = band_layout();
    let (hl1, hl2, hl3, ll3) = (bands[0], bands[3], bands[6], bands[9]);

    let mut expected = [0i16; 4096];
    expected[hl1.offset..hl1.offset + hl1.count()].fill(1);
    for band in [hl2, hl3] {
        for row in expected[band.offset..band.offset + band.count()].chunks_exact_mut(band.width) {
            row[band.width - 1] = -1;
        }
    }
    for row in expected[ll3.offset..ll3.offset + ll3.count()].chunks_exact_mut(ll3.width) {
        row.copy_from_slice(&[1, 1, 1, 1, 1, 1, 1, 1, 2]);
    }

    assert_eq!(coefficients, expected);
}

/// A tile with 127 in the corner sample and the one diagonal to it and -128 in the two beside it, whose level-1 corner
/// of the reduce-extrapolate transform is 4 * 127 + 2 * 128 + 2 * 128 + 127 = 1147, nine times the sample range.
fn full_contrast_corner() -> [i16; 4096] {
    let mut corner = [0i16; 4096];
    for (index, sample) in [
        (62 * 64 + 62, 127),
        (62 * 64 + 63, -128),
        (63 * 64 + 62, -128),
        (63 * 64 + 63, 127),
    ] {
        corner[index] = sample;
    }
    corner
}

/// Encodes `tile` as a first pass in reduce-extrapolate mode with `base_quant`.
fn encode_reduce_extrapolate(tile: &[i16; 4096], base_quant: &ComponentCodecQuant) -> Vec<u8> {
    let mut work = *tile;
    let mut encoded = vec![0u8; 65536];
    let length = encode_first_pass(
        &mut work,
        &mut encoded,
        base_quant,
        &ComponentCodecQuant::LOSSLESS,
        true,
    )
    .unwrap();
    encoded.truncate(length);
    encoded
}

/// Decodes a first pass in reduce-extrapolate mode with `base_quant`.
fn decode_reduce_extrapolate(encoded: &[u8], base_quant: &ComponentCodecQuant) -> [i16; 4096] {
    let mut coefficients = [0i16; 4096];
    let mut sign = [0i8; 4096];
    decode_first_pass(
        encoded,
        base_quant,
        &ComponentCodecQuant::LOSSLESS,
        true,
        &mut coefficients,
        &mut sign,
    )
    .unwrap();
    coefficients
}

fn assert_nearest_whole(coefficients: &[i16; 4096], reference: &[f64]) {
    for (index, (coefficient, exact)) in coefficients.iter().zip(reference).enumerate() {
        let error = (f64::from(*coefficient) - exact).abs();
        assert!(
            error < 0.5,
            "coefficient {index}: got {coefficient}, the exact transform gives {exact}"
        );
    }
}

#[test]
fn a_full_contrast_tile_corner_encodes_to_the_nearest_whole_coefficients() {
    // oracle: reference real_reduce_extrapolate_dwt (MS-RDPRFX §3.1.8.1.4 Figure 6 in exact arithmetic on the bands of
    // MS-RDPEGFX §3.2.8.1.2.2, which derives H32 the same way; no coefficient of this tile falls on a half, so a scale
    // of 1 leaves the nearest whole number).
    //
    // The level-1 corner of the transform is nine times the sample range, which an i16 carrying five fractional bits
    // can't hold.
    let corner = full_contrast_corner();

    let encoded = encode_reduce_extrapolate(&corner, &uniform_quant(6));
    let coefficients = decode_reduce_extrapolate(&encoded, &uniform_quant(6));

    assert_nearest_whole(&coefficients, &real_reduce_extrapolate_dwt(&corner));
}

// oracle: mutant shifting a sample before it is clamped, which drops the high bits of one outside -2048..=2047 and
// wraps the level-1 corner of the transform at 12.4.
#[test]
fn a_sample_outside_the_level_shifted_range_saturates_before_it_is_shifted() {
    let mut samples = [227, 2048, -300, -4096, 128, -128, 0];

    samples_to_fixed_point(&mut samples);

    assert_eq!(samples, [2048, 2048, -2048, -2048, 2048, -2048, 0]);
}

// oracle: spec MS-RDPRFX §3.1.8.1.3 (Color Conversion, RGB to YCbCr, level-shifted to -128..=127, which rgba_to_ycbcr's
// rounding lets Cb and Cr exceed by one), checked over every 24-bit colour.
// The debug_assert in encode_first_pass and the 9 * 128 * 16 bound of the 12.4 transform rest on this range.
#[test]
fn colour_conversion_stays_within_the_range_the_reduce_extrapolate_transform_assumes() {
    let mut pixels = vec![255u8; 64 * 64 * 4];
    let (mut y, mut cb, mut cr) = ([0i16; 4096], [0i16; 4096], [0i16; 4096]);

    for tile in 0..4096u32 {
        for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
            let rgb = tile * 4096 + u32::try_from(index).unwrap();
            pixel[..3].copy_from_slice(&rgb.to_be_bytes()[1..]);
        }

        rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

        for (name, component) in [("Y", &y), ("Cb", &cb), ("Cr", &cr)] {
            assert!(
                component.iter().all(|sample| (-128..=128).contains(sample)),
                "{name} leaves -128..=128 in tile {tile}"
            );
        }
    }
}

// oracle: reference real_reduce_extrapolate_dwt (read back at scale 1, the wire values are the exact transform times 64
// to within a quarter of a whole coefficient at the original scale, and decoded with the same table, which divides
// the 64 back out, they are the nearest whole coefficients)
// oracle: spec MS-RDPEGFX §2.2.4.2.1.5.2 (a quantization value may be 0)
// oracle: spec MS-RDPRFX §3.1.8.1.5 (a value of 0 scales each coefficient by 2^6)
#[test]
fn a_full_contrast_tile_corner_at_the_finest_quantization_doesnt_saturate() {
    let corner = full_contrast_corner();
    let reference = real_reduce_extrapolate_dwt(&corner);

    let encoded = encode_reduce_extrapolate(&corner, &uniform_quant(0));

    let wire_values = decode_reduce_extrapolate(&encoded, &uniform_quant(6));
    for (index, (coefficient, exact)) in wire_values.iter().zip(&reference).enumerate() {
        assert!(
            *coefficient != i16::MAX && *coefficient != i16::MIN,
            "coefficient {index} saturated"
        );
        let error = (f64::from(*coefficient) - exact * 64.0).abs();
        assert!(
            error < 16.0,
            "coefficient {index}: got {coefficient}, the exact transform times 64 gives {}",
            exact * 64.0
        );
    }

    assert_nearest_whole(&decode_reduce_extrapolate(&encoded, &uniform_quant(0)), &reference);
}

// oracle: reference real_reduce_extrapolate_dwt (the transform is linear, so the absolute responses of the 4096 unit
// impulses sum, for each coefficient, to the most it can reach with samples in -128..=128, at the sign pattern of its
// responses; no other tile can go further)
// oracle: spec MS-RDPRFX §3.1.8.1.5 (a value of 0 scales each coefficient by 2^6, where the 12.4 transform carries 2^4)
#[test]
fn no_tile_in_range_can_saturate_the_finest_quantization() {
    let mut reach = vec![0.0f64; 4096];
    for position in 0..4096 {
        let impulse: [i16; 4096] = core::array::from_fn(|index| i16::from(index == position));
        for (total, response) in reach.iter_mut().zip(real_reduce_extrapolate_dwt(&impulse)) {
            *total += response.abs();
        }
    }
    let largest = reach.iter().copied().fold(0.0, f64::max);

    // Stored at the finest quantization a coefficient is 64 times what it is at whole precision.
    let stored = largest * 128.0 * 64.0;
    assert!(largest < 3.6, "a coefficient reaches {largest} times the sample range");
    assert!(
        stored < f64::from(i16::MAX) - 1024.0,
        "a coefficient reaches {stored} at the finest quantization"
    );

    // The production transform floors at 1/16 in its lifting steps and the real one doesn't, so run the encoder itself
    // on the tile that reaches the most, -128 where the response of the largest coefficient is negative and 128
    // elsewhere, and on its negation, instead of arguing that the difference is small.
    let (worst, _) = reach.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap();
    let tile: [i16; 4096] = core::array::from_fn(|position| {
        let impulse: [i16; 4096] = core::array::from_fn(|index| i16::from(index == position));
        if real_reduce_extrapolate_dwt(&impulse)[worst] < 0.0 {
            -128
        } else {
            128
        }
    });
    for (name, samples) in [("tile", tile), ("negation", tile.map(|sample| -sample))] {
        let encoded = encode_reduce_extrapolate(&samples, &uniform_quant(0));
        let wire_values = decode_reduce_extrapolate(&encoded, &uniform_quant(6));
        let exact = real_reduce_extrapolate_dwt(&samples);
        for (index, (wire, reference)) in wire_values.iter().zip(&exact).enumerate() {
            assert!(
                *wire != i16::MAX && *wire != i16::MIN,
                "{name}: coefficient {index} is clipped"
            );
            // The floors cost a few units of the 1/64 scale, well under this bound.
            let error = (f64::from(*wire) - reference * 64.0).abs();
            assert!(
                error < 16.0,
                "{name}: coefficient {index} is {wire}, the exact transform times 64 gives {}",
                reference * 64.0
            );
        }
        assert!(
            stored - 16.0 < f64::from(wire_values[worst].unsigned_abs()),
            "{name}: the largest coefficient reaches only {}",
            wire_values[worst]
        );
    }
}

#[test]
fn a_tile_is_reconstructed_within_a_level_of_the_sample_decoder() {
    // oracle: spec MS-RDPRFX §4.2.4.3 (the sample tile's dequantized sub-bands, whose 11.5 dump ENCODED_DWT holds, and
    // their 12.4 reconstruction in §4.2.4.3.3.7, the precision RDP 8.1 decodes at; with zero Cb and Cr every channel
    // is the Y sample plus 128, §3.1.8.2.5).
    //
    // The sub-bands come from the 11.5 dump because the 12.4 dump of LH2 lists only 248 of its 256 values; every 12.4
    // value the document gives is half its 11.5 one, so both carry the same whole coefficients.
    let reconstructed = include_bytes!("../../test_data/graphics/rfx_sample/y_reconstructed_12_4.bin");

    let mut tile = TileState::new();
    for (coefficient, dumped) in tile.coefficients[0].iter_mut().zip(ENCODED_DWT) {
        *coefficient = dumped / 32;
    }

    let mut pixels = [0u8; TILE_RGBA_LEN];
    tile.reconstruct_to_rgba(&mut pixels);

    for (index, (pixel, sample)) in pixels.chunks_exact(4).zip(le_i16_values(reconstructed)).enumerate() {
        let expected = (i32::from(sample) + 128 * 16).clamp(0, 255 * 16);
        for channel in &pixel[..3] {
            let error = (i32::from(*channel) * 16 - expected).abs();
            // Rounding to a whole level costs up to 8, and the document's inverse rounds its lifting steps differently
            // from this decoder's, which costs one more.
            assert!(
                error <= 9,
                "sample {index}: got {channel}, the document has {expected}/16"
            );
        }
    }
}

#[test]
fn a_reduce_extrapolate_tile_keeps_the_halves_of_the_inverse_dwt() {
    // oracle: spec MS-RDPEGFX §3.3.8.2.2 and MS-RDPRFX §3.1.8.2.4 (with every high-pass coefficient zero, Figure 14
    // leaves each even sample at its low-pass value and puts each odd sample midway between its neighbours, so
    // over three levels one LL3 coefficient spreads into a tent which falls to zero 8 pixels away).
    const PEAK: i32 = 10;
    const CENTRE: i32 = 32;

    let ll3 = band_layout()[9];
    let mut tile = TileState::new();
    tile.use_reduce_extrapolate = true;
    tile.coefficients[0][ll3.offset + 4 * ll3.width + 4] = i16::try_from(PEAK).unwrap();

    let mut pixels = [0u8; TILE_RGBA_LEN];
    tile.reconstruct_to_rgba(&mut pixels);

    for (index, pixel) in pixels.chunks_exact(4).enumerate() {
        let row = i32::try_from(index / 64).unwrap();
        let column = i32::try_from(index % 64).unwrap();
        let weight = (8 - (row - CENTRE).abs()).max(0) * (8 - (column - CENTRE).abs()).max(0);
        // The tent is PEAK * weight / 64 above the gray of a zero sample.
        let expected = 128 * 64 + PEAK * weight;
        for channel in &pixel[..3] {
            let error = (i32::from(*channel) * 64 - expected).abs();
            // Rounding to a whole level costs up to 32.
            assert!(
                error <= 32,
                "row {row} column {column}: got {channel}, expected {expected}/64"
            );
        }
    }
}

#[test]
fn a_full_contrast_tile_corner_survives_the_reduce_extrapolate_round_trip() {
    // oracle: property round-trip (at a scale of 1 the coefficients and the pixels are each rounded once, which costs
    // at most a level on these tiles).
    //
    // MS-RDPEGFX §3.2.8.1.2.2 lets the extrapolated 65th coefficient lie outside the pixel range.
    // With 127 in the corner sample and the one diagonal to it and -128 in the two beside it, the level-1 corner of the
    // transform is 4 * 127 + 2 * 128 + 2 * 128 + 127 = 1147, nine times the sample range, which an i16 carrying five
    // fractional bits can't hold, so this guards the 12.4 precision on both sides.
    // decode_first_pass already dequantizes and reconstruct_to_rgba dequantizes again, which changes nothing only
    // because every factor here is 6.
    let checkerboard: [i16; 4096] =
        core::array::from_fn(|index| if (index / 64 + index % 64) % 2 == 0 { 127 } else { -128 });
    let mut corner = [0i16; 4096];
    for (index, sample) in [
        (62 * 64 + 62, 127),
        (62 * 64 + 63, -128),
        (63 * 64 + 62, -128),
        (63 * 64 + 63, 127),
    ] {
        corner[index] = sample;
    }

    for (name, samples) in [("checkerboard", checkerboard), ("corner", corner)] {
        let mut work = samples;
        let mut encoded = vec![0u8; 65536];
        let length = encode_first_pass(
            &mut work,
            &mut encoded,
            &uniform_quant(6),
            &ComponentCodecQuant::LOSSLESS,
            true,
        )
        .unwrap();

        let mut tile = TileState::new();
        tile.use_reduce_extrapolate = true;
        let mut sign = [0i8; 4096];
        decode_first_pass(
            &encoded[..length],
            &uniform_quant(6),
            &ComponentCodecQuant::LOSSLESS,
            true,
            &mut tile.coefficients[0],
            &mut sign,
        )
        .unwrap();

        let mut pixels = [0u8; TILE_RGBA_LEN];
        tile.reconstruct_to_rgba(&mut pixels);

        for (index, (pixel, sample)) in pixels.chunks_exact(4).zip(samples).enumerate() {
            let expected = i32::from(sample) + 128;
            for channel in &pixel[..3] {
                let error = (i32::from(*channel) - expected).abs();
                assert!(error <= 1, "{name} sample {index}: got {channel}, expected {expected}");
            }
        }
    }
}

#[test]
fn a_coarsely_quantized_tile_corner_saturates_instead_of_wrapping() {
    // oracle: reference real_reduce_extrapolate_idwt (MS-RDPRFX §3.1.8.2.4 Figure 14 in exact arithmetic on the bands
    // of MS-RDPEGFX §3.3.8.2.2; every coefficient here dequantizes to a multiple of 512, so the exact tile is in whole
    // levels and the decoder has to show it).
    //
    // These are the nine coefficients IronRDP's encoder writes for one full-contrast tile at factor 15 on every band,
    // the largest MS-RDPEGFX §2.2.4.2.1.5.2 allows: Three in HL1's extrapolated row, two in LH1's extrapolated column,
    // the last of HL2, LH2 and HH2, and the LL3 corner.
    // The inverse stores 2048 levels at the level-1 corner, 32768 at 12.4 and one past an i16, so a wrapping decoder
    // shows pixel (62, 63) at 255 and (63, 63) at 0 instead of 32 and 255.
    let mut tile = TileState::new();
    tile.use_reduce_extrapolate = true;
    tile.base_quant[0] = uniform_quant(15);
    for (index, coefficient) in [
        (992, 1),
        (993, 1),
        (1000, -1),
        (1088, -1),
        (1187, -1),
        (3278, -1),
        (3550, -1),
        (3806, 1),
        (4095, 1),
    ] {
        tile.coefficients[0][index] = coefficient;
    }

    let mut pixels = [0u8; TILE_RGBA_LEN];
    tile.reconstruct_to_rgba(&mut pixels);

    let dequantized: Vec<f64> = tile.coefficients[0]
        .iter()
        .map(|&coefficient| f64::from(coefficient) * 512.0)
        .collect();
    let exact = real_reduce_extrapolate_idwt(&dequantized);
    for (index, (pixel, sample)) in pixels.chunks_exact(4).zip(exact).enumerate() {
        let expected = (sample + 128.0).clamp(0.0, 255.0);
        for channel in &pixel[..3] {
            let error = (f64::from(*channel) - expected).abs();
            assert!(
                error < 0.5,
                "sample {index}: got {channel}, exact arithmetic gives {expected}"
            );
        }
    }
}
