use ironrdp_graphics::dwt_extrapolate::band_layout;
use ironrdp_graphics::progressive::{
    COEFFICIENTS_PER_COMPONENT, TileState, decode_first_pass, eight_samples_to_rgba, encode_first_pass, rgba_to_ycbcr,
    samples_to_fixed_point, ycbcr_to_rgb,
};
use ironrdp_pdu::codecs::rfx::EntropyAlgorithm;
use ironrdp_pdu::codecs::rfx::progressive::ComponentCodecQuant;
use proptest::prelude::*;

use super::dwt::ENCODED_DWT;

/// Real-valued lifting of [MS-RDPRFX] Figure 6 for one pass.
/// The first reduce-extrapolate pass, which takes 64 samples, first gets a 65th sample, 2 * IC64 - IC63, as
/// [MS-RDPEGFX] [3.2.8.1.2.2] extrapolates it.
/// A pass with equal halves, the original transform's, mirrors the sample before the last one instead.
///
/// [MS-RDPRFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/
/// [3.2.8.1.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f6cbf151-d83e-4f7a-a290-809e376f7722
fn real_lift(input: &[f64], low: usize, high: usize) -> (Vec<f64>, Vec<f64>) {
    let mut x = input.to_vec();
    if high + 1 < low {
        x.push(2.0 * input[input.len() - 1] - input[input.len() - 2]);
    } else if low == high {
        x.push(input[input.len() - 2]);
    }
    let h: Vec<f64> = (0..x.len() / 2)
        .map(|i| (x[2 * i + 1] - (x[2 * i] + x[2 * i + 2]) / 2.0) / 2.0)
        .collect();
    let l = (0..low)
        .map(|i| x[2 * i] + (h[i.saturating_sub(1)] + h[i.min(h.len() - 1)]) / 2.0)
        .collect();
    (l, h[..high].to_vec())
}

/// The low-pass length, high-pass length and start of each level of the reduce-extrapolate transform, from
/// [`band_layout`].
fn reduce_extrapolate_levels() -> [(usize, usize, usize); 3] {
    let bands = band_layout();
    core::array::from_fn(|level| {
        let hl = bands[3 * level];
        (hl.height, hl.width, hl.offset)
    })
}

/// The same for the original transform of MS-RDPRFX section [3.1.8.1], Encoding, whose bands are square halves of
/// their block: 64 samples split 32 and 32 at 0, then 32 split 16 and 16 at 3072, then 16 split 8 and 8 at 3840.
///
/// [3.1.8.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/2e35cbc5-dba2-4105-bd80-9c931da6ef96
const ORIGINAL_LEVELS: [(usize, usize, usize); 3] = [(32, 32, 0), (16, 16, 3072), (8, 8, 3840)];

/// The three-level reduce-extrapolate forward DWT in real arithmetic, in the band order of [`band_layout`].
fn real_reduce_extrapolate_dwt(tile: &[i16; 4096]) -> Vec<f64> {
    real_dwt(tile, &reduce_extrapolate_levels())
}

/// The three-level forward DWT in real arithmetic, with the levels of [`reduce_extrapolate_levels`] or
/// [`ORIGINAL_LEVELS`].
#[expect(clippy::similar_names, reason = "hl, lh, hh and ll are the sub-band names")]
fn real_dwt(tile: &[i16; 4096], levels: &[(usize, usize, usize); 3]) -> Vec<f64> {
    let mut out: Vec<f64> = tile.iter().map(|&sample| f64::from(sample)).collect();
    for &(low, high, start) in levels {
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

const TILE_RGBA_LEN: usize = 64 * 64 /* pixels */ * 4 /* bytes per pixel */;

/// Real-valued inverse lifting of [MS-RDPRFX] Figure 14 for one pass.
/// The last reduce-extrapolate pass, with 33 low-pass and 31 high-pass values, first gets a zero 32nd high-pass value
/// and drops the 65th sample it then makes, as [MS-RDPEGFX] 3.3.8.2.2 describes.
/// A pass with equal halves mirrors the last even sample for the last odd one.
///
/// [MS-RDPRFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/62495a4a-a495-46ea-b459-5cde04c44549
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
fn real_unlift(low: &[f64], high: &[f64]) -> Vec<f64> {
    let mut h = high.to_vec();
    if high.len() + 1 < low.len() {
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
        } else if low.len() == high.len() {
            x.push(2.0 * h[n] + sample);
        }
    }
    x.truncate(low.len() + high.len());
    x
}

/// The three-level reduce-extrapolate inverse DWT in real arithmetic, from coefficients in the band order of
/// [`band_layout`] to a 64x64 tile.
fn real_reduce_extrapolate_idwt(coefficients: &[f64]) -> Vec<f64> {
    real_idwt(coefficients, &reduce_extrapolate_levels())
}

/// The three-level inverse DWT in real arithmetic, with the levels of [`reduce_extrapolate_levels`] or
/// [`ORIGINAL_LEVELS`].
#[expect(clippy::similar_names, reason = "hl, lh, hh and ll are the sub-band names")]
fn real_idwt(coefficients: &[f64], levels: &[(usize, usize, usize); 3]) -> Vec<f64> {
    let mut buffer = coefficients.to_vec();
    for &(low, high, start) in levels.iter().rev() {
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
    // The sub-bands come from the 11.5 dump, which ENCODED_DWT holds.
    // Every 12.4 sub-band value the document gives is half its 11.5 one, so both carry the same whole coefficients.
    let reconstructed = include_bytes!("../../test_data/graphics/rfx_sample/y_reconstructed_12_4.bin");

    let mut tile = TileState::new();
    for (coefficient, dumped) in tile.components[0].coefficients_mut().iter_mut().zip(ENCODED_DWT) {
        *coefficient = dumped / 32;
    }

    let mut pixels = [0u8; TILE_RGBA_LEN];
    tile.reconstruct_to_rgba(&mut pixels);

    let reconstructed = reconstructed
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]));
    for (index, (pixel, sample)) in pixels.chunks_exact(4).zip(reconstructed).enumerate() {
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
    tile.components[0].coefficients_mut()[ll3.offset + 4 * ll3.width + 4] = i16::try_from(PEAK).unwrap();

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
    // oracle: spec MS-RDPRFX §3.1.8.1.5 (a quantization factor of 6 scales by 1)
    //
    // At a scale of 1 each coefficient and each pixel is rounded once, which costs at most a level on them.
    // That holds on these two tiles only, and no bound is claimed for other tiles.
    //
    // MS-RDPEGFX §3.2.8.1.2.2 lets the extrapolated 65th coefficient lie outside the pixel range.
    // With 127 in the corner sample and the one diagonal to it and -128 in the two beside it, the level-1 corner of the
    // transform is 4 * 127 + 2 * 128 + 2 * 128 + 127 = 1147, nine times the sample range, which an i16 carrying five
    // fractional bits can't hold, so this guards the 12.4 precision on both sides.
    // decode_first_pass already dequantizes and reconstruct_to_rgba dequantizes again, which changes nothing only
    // because every factor here is 6.
    let checkerboard: [i16; 4096] =
        core::array::from_fn(|index| if (index / 64 + index % 64) % 2 == 0 { 127 } else { -128 });

    for (name, samples) in [("checkerboard", checkerboard), ("corner", full_contrast_corner())] {
        let encoded = encode_reduce_extrapolate(&samples, &uniform_quant(6));

        let mut tile = TileState::new();
        tile.use_reduce_extrapolate = true;
        *tile.components[0].coefficients_mut() = decode_reduce_extrapolate(&encoded, &uniform_quant(6));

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
        tile.components[0].coefficients_mut()[index] = coefficient;
    }

    let mut pixels = [0u8; TILE_RGBA_LEN];
    tile.reconstruct_to_rgba(&mut pixels);

    let dequantized: Vec<f64> = tile.components[0]
        .coefficients()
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

// The worst tiles a search found for the original DWT inverse at factors 14 and 15 on every band, a bit per sample: A
// set bit is 127 and a clear bit -128, the first sample in the top bit of the first word.
#[rustfmt::skip]
const WORST_Q14: [u64; 64] = [
    0x731a65221f36839d, 0xcc3cc0e13e09575b, 0xade1873de3a8e493, 0x2ea26c7cc0fa6245,
    0xc2d3f8dcea0ff063, 0x8fe4d8cceee499f9, 0xc90ad51f1b2b1719, 0x2a8c0b6be4b07ab5,
    0xde321d66b665b32f, 0xb410726aaf363126, 0xedd0e46078b02ed1, 0x9dd7bfc77b0e097a,
    0xc6597b734fbd7db8, 0xe36e53ee7e645f30, 0xf91235c718c0b8ec, 0xfe3805fa258515d1,
    0x574d3c053875ebe8, 0x2a7d5e7a64ba1af9, 0x7d89c9c7babba9d5, 0x36c94c6f2ebe9d61,
    0xfd5f1cd1fa41bc53, 0xcfb3fbbebe0ed7be, 0x3c8697b36bc8791e, 0xe678a458215706d3,
    0x09df1e2662b7b55d, 0x7494d28ac98ec87c, 0x7c3746fbcdccf771, 0xba00eebc14b6fc9d,
    0xb5d579b27c58741e, 0x5f49f18d6743a13e, 0x7965b1c4b9dd5d7f, 0x173c7f2c69280b2a,
    0x719b2ce9d99ba12f, 0xd112ed9c10f5382f, 0xede884751599b2c3, 0x6d105f740b34e772,
    0xdb83347b4b1d8b0b, 0x483b2354d730564a, 0x13ef4dfe4de31d7e, 0x337acda8b97e7b70,
    0x01a2227f9d2a21d4, 0xc6d895b4d426bb3c, 0x97ebafb44f7c6c0f, 0x09e0863cd3f937b6,
    0x9cb91c7d33aeeb49, 0xd47ff8427e4647b3, 0x32bbf4f9edd7515f, 0x2347f4fabc403eaf,
    0x93b6bd9b50c16415, 0x9bf98d7955e5cbd7, 0xcae6eb1ae4a2ffff, 0x5064fb6a1619967f,
    0xb748ae7ee2be3e0b, 0x37c9179d2353e60a, 0x396072a008f25a26, 0x620530ff2fe3dc39,
    0x3db92673d5c3e4db, 0x43309ba18710d6ed, 0xfba6726b69aec60b, 0x2cc43e761b7abaf0,
    0xdde02d299c4a1a06, 0xfccf0fbf163c3c14, 0xef30b0d2f421a9e8, 0xbd9e4adb62bce731,
];
#[rustfmt::skip]
const WORST_Q15: [u64; 64] = [
    0x51fc8ee3b1b9dfcf, 0x2a1e0baaf218479d, 0x0a7283f9878cd422, 0x8aad3ac2135db07e,
    0xc6ac58483b118fc9, 0x48181dd5f263f1a3, 0x62c43fa2ab0d0fe1, 0x15a3da8452376981,
    0x8380d241485bcb41, 0x73cbcbc4eacb58b1, 0x0c7d0d00fa93e178, 0x030e1e23ee57286a,
    0x9c7e2a3dd8c78b5a, 0x983e1f393a0d0bbf, 0xf83e1adb2d658acb, 0x783e0f6c8a4c3a2b,
    0x583e0c672dbe887b, 0x3c3e085c5f358365, 0x561e3bb8c2c40fe2, 0x881c1cba8fd89b70,
    0x2c3c5871ee92d07a, 0x401d03eee80099e8, 0xcb3d591ba7b88410, 0x7df0ccd960cdf64b,
    0x23e1e531f947584a, 0x27c199d40e25e5e9, 0x7ebfdedb700db4e4, 0x11cb43499ad7169b,
    0x062c39d6249b6fdc, 0x5d7bf517899c4995, 0x5456342e34a051ab, 0x5a529073887b3be4,
    0x4a93909e4458b04b, 0x968130b9388b5532, 0xb93a8d2046c4512b, 0x45b56adf67d0a8b7,
    0xf88f4b95d8127f93, 0x00953759b38d4a59, 0xef4f34f04f3b5c94, 0x0a302d2ef37f50bf,
    0x9f6311081460eefe, 0x8d9bf211087240bd, 0x07d8e3ed2c186ac1, 0xc766705ed5a71bee,
    0xddf709f68b7f1fd8, 0x507832991e90cf6d, 0x40b0c8dcf12dd95c, 0x9ecded73909f4da9,
    0x873b51429172e525, 0x1db035108c46545e, 0xfe2152b2df34b58c, 0xc20a40642094e35e,
    0xad340101104b99e2, 0x96ad1ec8ad08906d, 0xefe2cf7c6beee8fc, 0x9dfd28df6d2f0440,
    0x9d5aa58db628761a, 0x89bc3708e49aecd2, 0x8fac90427db5f12e, 0x09318c1b9e09c69d,
    0x7f3eeb6a2933703a, 0xe54d941a81c9a767, 0x4fe2d6158d779431, 0xcd47fdd3826a876d,
];

#[test]
fn the_original_dwt_inverse_doesnt_wrap_on_the_worst_tiles_a_search_found() {
    // oracle: reference real_idwt on ORIGINAL_LEVELS (MS-RDPRFX 3.1.8.2.4 Figure 14 in exact arithmetic).
    //
    // The original DWT inverse wraps its stores, so at 12.4 it relies on every value fitting an i16.
    // That's bounded, not tested, up to factor 13 on every band, and factors 14 and 15 are the largest MS-RDPEGFX
    // 2.2.4.2.1.5.2 allows.
    // A hill climb over full-contrast tiles found the two tiles above as the worst for each, and this keeps what it
    // found.
    // Their reconstructed tiles reach 960 and 768 levels, where an i16 holds 2047 levels at 12.4.
    // A wrapping store would put a pixel off by far more than the one level this test allows.
    for (factor, rows) in [(14u8, &WORST_Q14), (15, &WORST_Q15)] {
        let tile: [i16; 4096] = core::array::from_fn(|index| {
            if (rows[index / 64] >> (63 - index % 64)) & 1 == 1 {
                127
            } else {
                -128
            }
        });
        let transform = real_dwt(&tile, &ORIGINAL_LEVELS);
        let round_trip = real_idwt(&transform, &ORIGINAL_LEVELS);
        for (sample, rebuilt) in tile.iter().zip(&round_trip) {
            assert!(
                (f64::from(*sample) - rebuilt).abs() < 1e-9,
                "factor {factor}: the reference round trip is off"
            );
        }

        let step = f64::from(1u32 << (factor - 6));
        let mut state = TileState::new();
        state.base_quant[0] = uniform_quant(factor);
        let mut dequantized = vec![0.0; 4096];
        for (index, coefficient) in transform.iter().enumerate() {
            let quantized = (coefficient / step + 0.5).floor();
            #[expect(
                clippy::as_conversions,
                clippy::cast_possible_truncation,
                reason = "the quantized value is a whole number whose magnitude is far below i16::MAX"
            )]
            let stored = quantized as i16;
            state.components[0].coefficients_mut()[index] = stored;
            dequantized[index] = quantized * step;
        }
        let exact = real_idwt(&dequantized, &ORIGINAL_LEVELS);
        let peak = exact.iter().fold(0.0f64, |peak, value| peak.max(value.abs()));
        assert!(
            700.0 <= peak,
            "factor {factor}: the tile reaches only {peak} levels, so it no longer tests the inverse"
        );

        let mut pixels = [0u8; TILE_RGBA_LEN];
        state.reconstruct_to_rgba(&mut pixels);
        for (index, (pixel, sample)) in pixels.chunks_exact(4).zip(&exact).enumerate() {
            let expected = (sample + 128.0).clamp(0.0, 255.0);
            for channel in &pixel[..3] {
                let error = (f64::from(*channel) - expected).abs();
                assert!(
                    error <= 1.0,
                    "factor {factor} sample {index}: got {channel}, exact arithmetic gives {expected}"
                );
            }
        }
    }
}

/// Where the coefficients of each sub-band are, in the order of [`band_layout`].
fn band_ranges(use_reduce_extrapolate: bool) -> Vec<core::ops::Range<usize>> {
    let levels = if use_reduce_extrapolate {
        reduce_extrapolate_levels()
    } else {
        ORIGINAL_LEVELS
    };
    let mut start = 0;
    let lengths = levels
        .iter()
        .flat_map(|&(low, high, _)| [high * low, low * high, high * high])
        .chain([levels[2].0 * levels[2].0]);
    lengths
        .map(|length| {
            start += length;
            start - length..start
        })
        .collect()
}

// oracle: spec MS-RDPEGFX §3.3.8.2.1.1 (DecDwtQ is the wire value times two to the BitPos of its band, after the
// differences in LL3 are summed up)
#[test]
fn a_first_pass_scales_each_band_by_its_bit_position_and_captures_the_signs() {
    let bit_positions = ComponentCodecQuant {
        hl1: 1,
        lh1: 2,
        hh1: 3,
        hl2: 4,
        lh2: 5,
        hh2: 6,
        hl3: 7,
        lh3: 8,
        hh3: 9,
        ll3: 10,
    };

    for use_reduce_extrapolate in [false, true] {
        let mut wire = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut expected = [0i16; COEFFICIENTS_PER_COMPONENT];
        let bands = band_ranges(use_reduce_extrapolate);
        for (band, shift) in bands[..9].iter().zip(1..) {
            let last = band.end - 1;
            (wire[band.start], expected[band.start]) = (5, 5 << shift);
            (wire[last], expected[last]) = (-7, -7 << shift);
        }
        // 32 << 10 is one past the largest i16.
        let ll3 = bands[9].start;
        wire[ll3..ll3 + 5].copy_from_slice(&[3, 0, -4, 1, 32]);
        expected[ll3..ll3 + 4].copy_from_slice(&[3 << 10, 3 << 10, -1 << 10, 0]);
        expected[ll3 + 4..].fill(i16::MAX);

        let mut encoded = vec![0; 1 << 15];
        let len = ironrdp_graphics::rlgr::encode(EntropyAlgorithm::Rlgr1, &wire, &mut encoded).unwrap();
        let mut tile = TileState::new();
        tile.decode_first(
            [&encoded[..len]; 3],
            [&bit_positions; 3],
            [bit_positions; 3],
            [0; 3],
            0,
            use_reduce_extrapolate,
        )
        .unwrap();

        for component in &tile.components {
            assert_eq!(component.coefficients(), &expected);
            assert_eq!(
                component.sign(),
                expected.map(|value| i8::try_from(value.signum()).unwrap())
            );
        }
    }
}

/// The coefficients of a component, most of which are zeros, as in a real tile.
fn sparse_component() -> impl Strategy<Value = Vec<u8>> {
    let value = prop_oneof![-2..=2i16, -40..=40i16, -i16::MAX..=i16::MAX];
    let position = 0..COEFFICIENTS_PER_COMPONENT;
    prop_oneof![Just(0..1), Just(1..60), Just(700..6000)]
        .prop_flat_map(move |count| proptest::collection::vec((position.clone(), value.clone()), count))
        .prop_map(|nonzero| {
            let mut wire = [0i16; COEFFICIENTS_PER_COMPONENT];
            for (position, value) in nonzero {
                wire[position] = value;
            }
            let mut encoded = vec![0; 1 << 16];
            let len = ironrdp_graphics::rlgr::encode(EntropyAlgorithm::Rlgr1, &wire, &mut encoded).unwrap();
            encoded.truncate(len);
            encoded
        })
}

proptest! {
    // oracle: mutant that skips a row or column holding a nonzero coefficient
    #[test]
    fn leaving_zeros_out_of_the_reconstruction_does_not_change_the_pixels(
        [y, cb, cr] in proptest::array::uniform3(sparse_component()),
        [ll3, hl3, lh3, hh3, hl2, lh2, hh2, hl1, lh1, hh1] in proptest::array::uniform10(0..16u8),
        use_reduce_extrapolate: bool,
    ) {
        let base_quant = ComponentCodecQuant { ll3, hl3, lh3, hh3, hl2, lh2, hh2, hl1, lh1, hh1 };
        let mut tile = TileState::new();
        tile.decode_first(
            [&y, &cb, &cr],
            [&base_quant; 3],
            [ComponentCodecQuant::LOSSLESS; 3],
            [0; 3],
            0,
            use_reduce_extrapolate,
        )
        .unwrap();
        let mut pixels = vec![0; 64 * 64 * 4];
        tile.reconstruct_to_rgba(&mut pixels);

        // Any coefficient counts as a nonzero one once it was handed out.
        for component in &mut tile.components {
            component.coefficients_mut();
        }
        let mut expected = vec![0; 64 * 64 * 4];
        tile.reconstruct_to_rgba(&mut expected);
        prop_assert!(pixels == expected);
    }
}

/// Checks that eight samples converted together have the colors of [`ycbcr_to_rgb`].
fn check_eight_samples(y: [i16; 8], cb: [i16; 8], cr: [i16; 8]) {
    let pixels = eight_samples_to_rgba(y, cb, cr);
    for (i, pixel) in pixels.chunks_exact(4).enumerate() {
        let [r, g, b] = ycbcr_to_rgb(y[i], cb[i], cr[i]);
        assert_eq!(pixel, [r, g, b, 0xFF], "y={} cb={} cr={}", y[i], cb[i], cr[i]);
    }
}

// oracle: mutant whose 16-bit arithmetic overflows or rounds unlike the wide one, or whose lanes affect each other
#[test]
fn samples_convert_eight_at_a_time_as_they_do_one_at_a_time() {
    // Both sides of the limits of the 16-bit arithmetic, of the color range and of zero.
    let edges = [
        i16::MIN,
        -8193,
        -8192,
        -8191,
        -2057,
        -2056,
        -2049,
        -2048,
        -17,
        -16,
        -9,
        -8,
        -1,
        0,
        1,
        7,
        8,
        15,
        16,
        2023,
        2024,
        2047,
        2048,
        8190,
        8191,
        8192,
        i16::MAX,
    ];
    for y in edges {
        for cb in edges {
            for cr in edges {
                check_eight_samples([y; 8], [cb; 8], [cr; 8]);
                // One sample outside the limits must not disturb its neighbours.
                check_eight_samples(
                    [0, 1, 2, y, 4, 5, 6, 7],
                    [cb, 9, 9, 9, 9, 9, 9, 9],
                    [5, 5, 5, 5, 5, 5, 5, cr],
                );
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]

    // oracle: mutant whose 16-bit arithmetic rounds or carries unlike the wide one
    #[test]
    fn random_samples_convert_eight_at_a_time_as_they_do_one_at_a_time(
        samples in proptest::array::uniform3(proptest::array::uniform8(any::<i16>())),
        shift in 0..9u32,
    ) {
        let [y, cb, cr] = samples.map(|samples| samples.map(|sample| sample >> shift));
        check_eight_samples(y, cb, cr);
    }
}
