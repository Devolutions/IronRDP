use ironrdp_graphics::dwt_extrapolate;
use proptest::prelude::*;
use rstest::rstest;

const TILE_SIDE: usize = 64;
const TILE_LEN: usize = TILE_SIDE * TILE_SIDE;

fn tile_from(sample: fn(usize, usize) -> i16) -> Vec<i16> {
    (0..TILE_LEN).map(|i| sample(i / TILE_SIDE, i % TILE_SIDE)).collect()
}

/// Runs `transform` on a copy of `input`, with the scratch buffer it needs.
fn transformed(transform: fn(&mut [i16], &mut [i16]), input: &[i16]) -> Vec<i16> {
    let mut buffer = input.to_vec();
    let mut temp = vec![0; TILE_LEN];
    transform(&mut buffer, &mut temp);
    buffer
}

/// Tiles and coefficient sets drawn three ways: The whole `i16` range, whole numbers from -256 to 255 (a band around
/// the range colour conversion produces), and only the values where a sum or difference changes sign, changes parity,
/// or leaves the `i16` range.
fn samples() -> impl Strategy<Value = Vec<i16>> {
    prop_oneof![
        proptest::collection::vec(any::<i16>(), TILE_LEN),
        proptest::collection::vec(-256i16..=255, TILE_LEN),
        proptest::collection::vec(
            prop_oneof![
                Just(i16::MIN),
                Just(i16::MIN + 1),
                Just(-2),
                Just(-1),
                Just(0),
                Just(1),
                Just(2),
                Just(i16::MAX - 1),
                Just(i16::MAX),
            ],
            TILE_LEN,
        ),
    ]
}

// oracle: reference Devolutions/IronRDP@f98f51e82d73:crates/ironrdp-graphics/src/dwt_extrapolate.rs (the scalar forward
// transform, kept in `scalar` below)
proptest! {
    #[test]
    fn forward_matches_the_scalar_transform(tile in samples()) {
        prop_assert_eq!(
            transformed(dwt_extrapolate::encode, &tile),
            transformed(scalar::encode, &tile)
        );
    }
}

// oracle: reference `scalar` below, the scalar inverse transform of
// Devolutions/IronRDP@f98f51e82d73:crates/ironrdp-graphics/src/dwt_extrapolate.rs with its narrowing made saturating
// oracle: mutant wrapping that narrowing again, which a_coarsely_quantized_tile_corner_saturates_instead_of_wrapping in
// crates/ironrdp-testsuite-core/tests/graphics/progressive.rs catches (saturating is a choice of this decoder for the
// i16 headroom at 12.4, which no spec decides)
proptest! {
    #[test]
    fn inverse_matches_the_scalar_transform(coefficients in samples()) {
        prop_assert_eq!(
            transformed(dwt_extrapolate::decode, &coefficients),
            transformed(scalar::decode, &coefficients)
        );
    }
}

fn checkerboard(row: usize, col: usize) -> i16 {
    if (row + col).is_multiple_of(2) {
        i16::MIN
    } else {
        i16::MAX
    }
}

fn row_stripes(row: usize, _col: usize) -> i16 {
    if row.is_multiple_of(2) { i16::MIN } else { i16::MAX }
}

fn column_stripes(_row: usize, col: usize) -> i16 {
    if col.is_multiple_of(2) { i16::MIN } else { i16::MAX }
}

fn odd_negatives(row: usize, col: usize) -> i16 {
    if (row + col).is_multiple_of(2) { -1 } else { -2 }
}

fn bright_last_row_and_column(row: usize, col: usize) -> i16 {
    if row == TILE_SIDE - 1 || col == TILE_SIDE - 1 {
        i16::MAX
    } else {
        i16::MIN
    }
}

// oracle: reference `scalar` below, the scalar forward and inverse transforms of
// Devolutions/IronRDP@f98f51e82d73:crates/ironrdp-graphics/src/dwt_extrapolate.rs, the inverse with its narrowing made
// saturating
// oracle: mutant wrapping that narrowing again, which a_coarsely_quantized_tile_corner_saturates_instead_of_wrapping in
// crates/ironrdp-testsuite-core/tests/graphics/progressive.rs catches (saturating is a choice of this decoder for the
// i16 headroom at 12.4, which no spec decides)
//
// Each pattern is a tile for the forward transform and a coefficient set for the inverse one.
#[rstest]
#[case::all_min(|_, _| i16::MIN)]
#[case::all_max(|_, _| i16::MAX)]
#[case::all_minus_one(|_, _| -1)]
#[case::checkerboard(checkerboard)]
#[case::inverted_checkerboard(|row, col| checkerboard(row + 1, col))]
#[case::row_stripes(row_stripes)]
#[case::column_stripes(column_stripes)]
#[case::odd_negatives(odd_negatives)]
#[case::bright_last_row_and_column(bright_last_row_and_column)]
fn matches_the_scalar_transform_on_extreme_input(#[case] sample: fn(usize, usize) -> i16) {
    let input = tile_from(sample);

    assert_eq!(
        transformed(dwt_extrapolate::encode, &input),
        transformed(scalar::encode, &input),
        "forward transform"
    );
    assert_eq!(
        transformed(dwt_extrapolate::decode, &input),
        transformed(scalar::decode, &input),
        "inverse transform"
    );
}

/// The scalar reduce-extrapolate transform as it stood at Devolutions/IronRDP@f98f51e82d73, one sample at a time in
/// `i32`, kept as the reference model for the vectorized one.
/// Its inverse narrows by saturating at the `i16` limits instead of wrapping, as the decoder does.
mod scalar {
    pub(super) fn decode(buffer: &mut [i16], temp: &mut [i16]) {
        decode_block(&mut buffer[3807..], temp, 9, 8);
        decode_block(&mut buffer[3007..], temp, 17, 16);
        decode_block(buffer, temp, 33, 31);
    }

    pub(super) fn encode(buffer: &mut [i16], temp: &mut [i16]) {
        encode_block(buffer, temp, 33, 31);
        encode_block(&mut buffer[3007..], temp, 17, 16);
        encode_block(&mut buffer[3807..], temp, 9, 8);
    }

    /// Inverse DWT for one decomposition level.
    ///
    /// `n_l` and `n_h` are the low-pass and high-pass band counts.
    /// Buffer contains `[HL, LH, HH, LL]` contiguously.
    #[expect(clippy::similar_names, reason = "hl/lh/hh/ll are standard DWT subband names")]
    fn decode_block(buffer: &mut [i16], temp: &mut [i16], n_l: usize, n_h: usize) {
        let dst_w = n_l + n_h;

        // Subband offsets within this block's buffer region.
        let hl_off = 0;
        let lh_off = n_h * n_l;
        let hh_off = lh_off + n_l * n_h;
        let ll_off = hh_off + n_h * n_h;

        // Temp: L half (n_l rows x dst_w cols) then H half (n_h rows x dst_w cols).
        let l_off = 0;
        let h_off = n_l * dst_w;

        // Horizontal inverse: (LL + HL) -> L rows.
        for row in 0..n_l {
            let ll_start = ll_off + row * n_l;
            let hl_start = hl_off + row * n_h;
            let l_start = l_off + row * dst_w;
            idwt_row(
                &buffer[ll_start..ll_start + n_l],
                &buffer[hl_start..hl_start + n_h],
                &mut temp[l_start..l_start + dst_w],
            );
        }

        // Horizontal inverse: (LH + HH) -> H rows.
        for row in 0..n_h {
            let lh_start = lh_off + row * n_l;
            let hh_start = hh_off + row * n_h;
            let h_start = h_off + row * dst_w;
            idwt_row(
                &buffer[lh_start..lh_start + n_l],
                &buffer[hh_start..hh_start + n_h],
                &mut temp[h_start..h_start + dst_w],
            );
        }

        // Vertical inverse: (L + H) -> reconstructed columns in buffer.
        for col in 0..dst_w {
            idwt_col(temp, l_off + col, h_off + col, dst_w, buffer, col, dst_w, n_l, n_h);
        }
    }

    /// 1D inverse DWT on a contiguous row.
    ///
    /// Reconstructs `n_l + n_h` output samples from `n_l` low-pass and `n_h` high-pass coefficients.
    fn idwt_row(low: &[i16], high: &[i16], dst: &mut [i16]) {
        let n_l = low.len();
        let n_h = high.len();

        let mut h0 = i32::from(high[0]);
        let mut x0 = saturate(i32::from(low[0]) - h0);
        let mut x2 = x0;

        let mut di = 0;

        for j in 0..n_h - 1 {
            let h1 = i32::from(high[j + 1]);
            let l_val = i32::from(low[j + 1]);
            x2 = saturate(l_val - (h0 + h1) / 2);
            let x1 = saturate((i32::from(x0) + i32::from(x2)) / 2 + 2 * h0);
            dst[di] = x0;
            dst[di + 1] = x1;
            di += 2;
            x0 = x2;
            h0 = h1;
        }

        if n_l <= n_h + 1 {
            if n_l <= n_h {
                dst[di] = x2;
                dst[di + 1] = saturate(i32::from(x2) + 2 * h0);
            } else {
                let x_new = saturate(i32::from(low[n_h]) - h0);
                dst[di] = x2;
                dst[di + 1] = saturate((i32::from(x_new) + i32::from(x2)) / 2 + 2 * h0);
                dst[di + 2] = x_new;
            }
        } else {
            let x_new = saturate(i32::from(low[n_h]) - h0 / 2);
            dst[di] = x2;
            dst[di + 1] = saturate((i32::from(x_new) + i32::from(x2)) / 2 + 2 * h0);
            dst[di + 2] = x_new;
            dst[di + 3] = saturate((i32::from(x_new) + i32::from(low[n_h + 1])) / 2);
        }
    }

    /// 1D inverse DWT on a strided column.
    ///
    /// Reads from `src` and writes to `dst`, each with its own stride.
    #[expect(clippy::too_many_arguments)]
    fn idwt_col(
        src: &[i16],
        l_start: usize,
        h_start: usize,
        src_stride: usize,
        dst: &mut [i16],
        d_start: usize,
        dst_stride: usize,
        n_l: usize,
        n_h: usize,
    ) {
        let l = |i: usize| i32::from(src[l_start + i * src_stride]);
        let h = |i: usize| i32::from(src[h_start + i * src_stride]);

        let mut h0 = h(0);
        let mut x0 = saturate(l(0) - h0);
        let mut x2 = x0;

        let mut d = d_start;

        for j in 0..n_h - 1 {
            let h1 = h(j + 1);
            x2 = saturate(l(j + 1) - (h0 + h1) / 2);
            let x1 = saturate((i32::from(x0) + i32::from(x2)) / 2 + 2 * h0);
            dst[d] = x0;
            d += dst_stride;
            dst[d] = x1;
            d += dst_stride;
            x0 = x2;
            h0 = h1;
        }

        if n_l <= n_h + 1 {
            if n_l <= n_h {
                dst[d] = x2;
                d += dst_stride;
                dst[d] = saturate(i32::from(x2) + 2 * h0);
            } else {
                let x_new = saturate(l(n_h) - h0);
                dst[d] = x2;
                d += dst_stride;
                dst[d] = saturate((i32::from(x_new) + i32::from(x2)) / 2 + 2 * h0);
                d += dst_stride;
                dst[d] = x_new;
            }
        } else {
            let x_new = saturate(l(n_h) - h0 / 2);
            dst[d] = x2;
            d += dst_stride;
            dst[d] = saturate((i32::from(x_new) + i32::from(x2)) / 2 + 2 * h0);
            d += dst_stride;
            dst[d] = x_new;
            d += dst_stride;
            dst[d] = saturate((i32::from(x_new) + l(n_h + 1)) / 2);
        }
    }

    /// Forward DWT for one decomposition level.
    #[expect(clippy::similar_names, reason = "hl/lh/hh/ll are standard DWT subband names")]
    fn encode_block(buffer: &mut [i16], temp: &mut [i16], n_l: usize, n_h: usize) {
        let src_w = n_l + n_h;

        let hl_off = 0;
        let lh_off = n_h * n_l;
        let hh_off = lh_off + n_l * n_h;
        let ll_off = hh_off + n_h * n_h;

        let l_off = 0;
        let h_off = n_l * src_w;

        // Forward vertical: Split columns into L (n_l rows) and H (n_h rows) in temp.
        for col in 0..src_w {
            dwt_col(buffer, col, src_w, temp, l_off + col, h_off + col, src_w, n_l, n_h);
        }

        // Forward horizontal on L rows: Produce LL and HL subbands.
        // It reads from temp, the vertical output, and writes directly to scattered buffer locations.
        for row in 0..n_l {
            let l_start = l_off + row * src_w;
            dwt_row_scattered(
                &temp[l_start..l_start + src_w],
                buffer,
                ll_off + row * n_l,
                hl_off + row * n_h,
                n_l,
                n_h,
            );
        }

        // Forward horizontal on H rows: Produce LH and HH subbands.
        for row in 0..n_h {
            let h_start = h_off + row * src_w;
            dwt_row_scattered(
                &temp[h_start..h_start + src_w],
                buffer,
                lh_off + row * n_l,
                hh_off + row * n_h,
                n_l,
                n_h,
            );
        }
    }

    /// 1D forward DWT: Reads from `input` and writes low-pass to `out[low_off..]` and high-pass to `out[high_off..]`.
    /// This avoids needing two separate mutable slice borrows.
    fn dwt_row_scattered(input: &[i16], out: &mut [i16], low_off: usize, high_off: usize, n_l: usize, n_h: usize) {
        // Predict step: Compute high-pass from odd samples.
        for i in 0..n_h {
            let x0 = i32::from(input[2 * i]);
            let x1 = i32::from(input[2 * i + 1]);
            let x2 = i32::from(input[2 * i + 2]);
            out[high_off + i] = t((x1 - (x0 + x2) / 2) / 2);
        }

        // Update step: Compute low-pass from even samples and high-pass.
        out[low_off] = t(i32::from(input[0]) + i32::from(out[high_off]));
        for i in 1..n_h {
            let h_prev = i32::from(out[high_off + i - 1]);
            let h_curr = i32::from(out[high_off + i]);
            out[low_off + i] = t(i32::from(input[2 * i]) + (h_prev + h_curr) / 2);
        }

        if n_l <= n_h + 1 {
            let h_last = i32::from(out[high_off + n_h - 1]);
            out[low_off + n_h] = t(i32::from(input[2 * n_h]) + h_last);
        } else {
            let h_last = i32::from(out[high_off + n_h - 1]);
            out[low_off + n_h] = t(i32::from(input[2 * n_h]) + h_last / 2);
            out[low_off + n_h + 1] = t(2 * i32::from(input[n_l + n_h - 1]) - i32::from(input[n_l + n_h - 2]));
        }
    }

    /// 1D forward DWT on a strided column.
    ///
    /// Reads from `src` at stride `s_stride` and writes low-pass to `dst[l_start..]` and high-pass to `dst[h_start..]`
    /// at stride `d_stride`.
    #[expect(clippy::too_many_arguments)]
    fn dwt_col(
        src: &[i16],
        s_start: usize,
        s_stride: usize,
        dst: &mut [i16],
        l_start: usize,
        h_start: usize,
        d_stride: usize,
        n_l: usize,
        n_h: usize,
    ) {
        let x = |i: usize| i32::from(src[s_start + i * s_stride]);

        // Predict: Compute high-pass.
        for i in 0..n_h {
            dst[h_start + i * d_stride] = t((x(2 * i + 1) - (x(2 * i) + x(2 * i + 2)) / 2) / 2);
        }

        // Update: Compute low-pass, reading the high-pass values written just above.
        dst[l_start] = t(x(0) + i32::from(dst[h_start]));

        for i in 1..n_h {
            let h_prev = i32::from(dst[h_start + (i - 1) * d_stride]);
            let h_curr = i32::from(dst[h_start + i * d_stride]);
            dst[l_start + i * d_stride] = t(x(2 * i) + (h_prev + h_curr) / 2);
        }

        if n_l <= n_h + 1 {
            let h_last = i32::from(dst[h_start + (n_h - 1) * d_stride]);
            dst[l_start + n_h * d_stride] = t(x(2 * n_h) + h_last);
        } else {
            let n = n_l + n_h;
            let h_last = i32::from(dst[h_start + (n_h - 1) * d_stride]);
            dst[l_start + n_h * d_stride] = t(x(2 * n_h) + h_last / 2);
            dst[l_start + (n_h + 1) * d_stride] = t(2 * x(n - 1) - x(n - 2));
        }
    }

    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "the scalar transform truncates to 16 bits by design"
    )]
    fn t(value: i32) -> i16 {
        value as i16
    }

    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "the value is clamped to the i16 range first"
    )]
    fn saturate(value: i32) -> i16 {
        value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
    }
}
