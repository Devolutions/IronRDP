use ironrdp_graphics::dwt_extrapolate::band_layout;
use ironrdp_graphics::progressive::{decode_first_pass, encode_first_pass};
use ironrdp_pdu::codecs::rfx::progressive::ComponentCodecQuant;

/// Real-valued lifting of MS-RDPRFX Figure 6 for one reduce-extrapolate pass.
/// A 64-sample input first gets a 65th sample, 2 * IC64 - IC63, as MS-RDPEGFX 3.2.8.1.2.2 extrapolates it.
fn real_lift(input: &[f64], low: usize, high: usize) -> (Vec<f64>, Vec<f64>) {
    let mut x = input.to_vec();
    if low > high + 1 {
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
    // oracle: spec MS-RDPRFX §3.1.8.1.4, MS-RDPRFX §4.2.4.3, MS-RDPEGFX §3.2.8.1.2.2 and MS-RDPRFX §3.1.8.1.5 (Figure 6
    // with its floors taken at 1/16, the 12.4 precision §4.2.4.3 gives RDP 8.1, the 65th sample extrapolated, and a
    // scale of 1/2 that doubles each coefficient before it's rounded).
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

#[test]
fn a_full_contrast_tile_corner_encodes_to_the_nearest_whole_coefficients() {
    // oracle: reference real_reduce_extrapolate_dwt (MS-RDPRFX §3.1.8.1.4 Figure 6 in exact arithmetic on the bands of
    // MS-RDPEGFX §3.2.8.1.2.2, which derives H32 the same way; no coefficient of this tile falls on a half, so a scale
    // of 1 leaves the nearest whole number).
    //
    // With 127 in the corner sample and the one diagonal to it and -128 in the two beside it, the level-1 corner of the
    // transform is 4 * 127 + 2 * 128 + 2 * 128 + 127 = 1147, nine times the sample range, which an i16 carrying five
    // fractional bits can't hold.
    let mut corner = [0i16; 4096];
    for (index, sample) in [
        (62 * 64 + 62, 127),
        (62 * 64 + 63, -128),
        (63 * 64 + 62, -128),
        (63 * 64 + 63, 127),
    ] {
        corner[index] = sample;
    }

    let mut work = corner;
    let mut encoded = vec![0u8; 65536];
    let length = encode_first_pass(
        &mut work,
        &mut encoded,
        &uniform_quant(6),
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

    let reference = real_reduce_extrapolate_dwt(&corner);
    for (index, (coefficient, exact)) in coefficients.iter().zip(&reference).enumerate() {
        let error = (f64::from(*coefficient) - exact).abs();
        assert!(
            error < 0.5,
            "coefficient {index}: got {coefficient}, the exact transform gives {exact}"
        );
    }
}
