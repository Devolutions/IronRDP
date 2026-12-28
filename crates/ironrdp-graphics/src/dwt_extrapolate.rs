//! Reduce-extrapolate variant of the LeGall 5/3 DWT for progressive RFX.
//!
//! When `RFX_DWT_REDUCE_EXTRAPOLATE` (0x01) is set in the progressive context,
//! the DWT uses boundary extrapolation instead of symmetric extension. This
//! produces asymmetric subbands that avoid wraparound artifacts at tile edges.
//!
//! The method is specified in [MS-RDPEGFX] section [3.2.8.1.2.2], Reduce-Extrapolate Method.
//!
//! For a 64x64 tile with 3-level decomposition:
//!
//!   Level 1: HL1(31x33), LH1(33x31), HH1(31x31) — LL1(33x33) feeds level 2
//!   Level 2: HL2(16x17), LH2(17x16), HH2(16x16) — LL2(17x17) feeds level 3
//!   Level 3: HL3(8x9), LH3(9x8), HH3(8x8), LL3(9x9)
//!
//! Buffer layout (4096 coefficients total):
//!   [HL1:1023][LH1:1023][HH1:961][HL2:272][LH2:272][HH2:256][HL3:72][LH3:72][HH3:64][LL3:81]
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/
//! [3.2.8.1.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f6cbf151-d83e-4f7a-a290-809e376f7722

use wide::{i16x8, i32x8};

use crate::coefficient_set::CoefficientSet;
use crate::dwt::{floor_avg, vld, vst};

/// Subband position and dimensions within the coefficient buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BandInfo {
    /// Width (columns) of the subband.
    pub width: usize,
    /// Height (rows) of the subband.
    pub height: usize,
    /// Starting index in the linearized coefficient array.
    pub offset: usize,
}

impl BandInfo {
    /// Total number of coefficients in this subband.
    pub const fn count(&self) -> usize {
        self.width * self.height
    }
}

/// Low-pass output count for the reduce-extrapolate split.
///
/// For even N: `N/2 + 1` (extrapolated sample).
/// For odd N: `(N + 1) / 2` (standard ceiling division).
fn low_count(n: usize) -> usize {
    // Even: (64+2)/2=33. Odd: (33+2)/2=17, (17+2)/2=9.
    (n + 2) / 2
}

/// High-pass output count: remainder after low-pass.
fn high_count(n: usize) -> usize {
    n - low_count(n)
}

/// Band layout for the reduce-extrapolate 3-level DWT on a 64x64 tile.
///
/// Returns 10 subbands in buffer order:
/// `[HL1, LH1, HH1, HL2, LH2, HH2, HL3, LH3, HH3, LL3]`
///
/// Band indices match `ComponentCodecQuant::for_band()`:
///   0=HL1, 1=LH1, 2=HH1, 3=HL2, 4=LH2, 5=HH2, 6=HL3, 7=LH3, 8=HH3, 9=LL3
pub fn band_layout() -> [BandInfo; 10] {
    let (lw1, hw1) = (low_count(64), high_count(64)); // (33, 31)
    let (lw2, hw2) = (low_count(lw1), high_count(lw1)); // (17, 16)
    let (lw3, hw3) = (low_count(lw2), high_count(lw2)); // (9, 8)

    // Vertical dimensions are the same (square tile)
    let (lh1, hh1) = (lw1, hw1);
    let (lh2, hh2) = (lw2, hw2);
    let (lh3, hh3) = (lw3, hw3);

    let mut off = 0;
    let mut b = |w: usize, h: usize| {
        let info = BandInfo {
            width: w,
            height: h,
            offset: off,
        };
        off += w * h;
        info
    };

    [
        b(hw1, lh1), // HL1: 31x33 = 1023
        b(lw1, hh1), // LH1: 33x31 = 1023
        b(hw1, hh1), // HH1: 31x31 = 961
        b(hw2, lh2), // HL2: 16x17 = 272
        b(lw2, hh2), // LH2: 17x16 = 272
        b(hw2, hh2), // HH2: 16x16 = 256
        b(hw3, lh3), // HL3: 8x9  = 72
        b(lw3, hh3), // LH3: 9x8  = 72
        b(hw3, hh3), // HH3: 8x8  = 64
        b(lw3, lh3), // LL3: 9x9  = 81
    ]
}

/// Inverse 3-level reduce-extrapolate DWT (coefficients to 64x64 tile).
///
/// Reconstructs the tile in-place in `buffer`. Both slices must have at least
/// 4096 elements.
/// Every value it stores saturates at the `i16` limits instead of wrapping: The Progressive decoder runs it on 12.4
/// fixed-point samples, where a tile quantized with factor 15 on every band can reach past them at a band corner.
///
/// # Panics
///
/// Panics if either slice has fewer than 4096 elements.
pub fn decode(buffer: &mut [i16], temp: &mut [i16]) {
    decode_occupied(buffer, &CoefficientSet::ALL, temp);
}

/// Like [`decode`], leaving out the high-pass rows without a coefficient in `occupied`.
///
/// Every coefficient outside `occupied` must be zero.
pub(crate) fn decode_occupied(buffer: &mut [i16], occupied: &CoefficientSet, temp: &mut [i16]) {
    assert!(buffer.len() >= 4096, "buffer must hold 4096 coefficients");
    assert!(temp.len() >= 4096, "temp must hold 4096 elements");

    // Inner-to-outer: level 3 first (smallest subbands), then 2, then 1
    decode_block::<9, 8>(buffer, 3807, occupied, temp);
    decode_block::<17, 16>(buffer, 3007, occupied, temp);
    decode_block::<33, 31>(buffer, 0, occupied, temp);
}

/// Forward 3-level reduce-extrapolate DWT (64x64 tile to coefficients).
///
/// Transforms the tile in-place in `buffer`. Both slices must have at least
/// 4096 elements.
///
/// # Panics
///
/// Panics if either slice has fewer than 4096 elements.
pub fn encode(buffer: &mut [i16], temp: &mut [i16]) {
    assert!(buffer.len() >= 4096, "buffer must hold 4096 coefficients");
    assert!(temp.len() >= 4096, "temp must hold 4096 elements");

    // Outer-to-inner: level 1 first (full tile), then 2, then 3
    encode_block::<33, 31>(buffer, temp);
    encode_block::<17, 16>(&mut buffer[3007..], temp);
    encode_block::<9, 8>(&mut buffer[3807..], temp);
}

// ---------------------------------------------------------------------------
// Lifting steps
// ---------------------------------------------------------------------------

/// Lanes in one vector: The vertical passes transform this many adjacent columns at a time.
const LANES: usize = 8;

/// Length of the scratch rows of the horizontal passes.
///
/// A row of a 64x64 tile holds 32 samples of each parity, and its low-pass band adds the extrapolated 33rd.
/// The 8-lane loops read up to 7 samples past the last one they need.
const ROW_SCRATCH: usize = 40;

/// `(a + b) / 2` rounded toward zero, computed without widening.
#[inline]
fn average(a: i16x8, b: i16x8) -> i16x8 {
    let floor = floor_avg(a, b);
    // Rounding toward zero is one above the floor when the sum is negative and odd.
    floor + ((floor >> 15) & (a ^ b) & i16x8::ONE)
}

/// `(a - b) / 2` rounded toward zero, computed without widening.
#[inline]
fn halved_difference(a: i16x8, b: i16x8) -> i16x8 {
    let odd = (a ^ b) & i16x8::ONE;
    // Halving each operand first keeps the difference in range, and an odd `b` under an even `a` borrows one.
    let floor = (a >> 1) - (b >> 1) - (odd & b);
    // Rounding toward zero is one above the floor when the difference is negative and odd.
    floor + ((floor >> 15) & odd)
}

/// Forward predict step: The high-pass sample at odd sample `x1`, between even samples `x0` and `x2`.
#[inline]
fn predict(x0: i16x8, x1: i16x8, x2: i16x8) -> i16x8 {
    halved_difference(x1, average(x0, x2))
}

/// Forward update step: The low-pass sample at even sample `x`, between high-pass samples `h_prev` and `h_next`.
#[inline]
fn update(x: i16x8, h_prev: i16x8, h_next: i16x8) -> i16x8 {
    x + average(h_prev, h_next)
}

/// Inverse of [`update`]: The even sample under low-pass sample `l`, saturating at the `i16` limits.
#[inline]
fn inverse_update(l: i16x8, h_prev: i16x8, h_next: i16x8) -> i16x8 {
    l.saturating_sub(average(h_prev, h_next))
}

/// Inverse of [`predict`]: The odd sample under high-pass sample `h`, between even samples `x0` and `x2`.
/// Adding `h` twice saturates exactly where `average(x0, x2) + 2 * h` leaves the `i16` range.
#[inline]
fn inverse_predict(h: i16x8, x0: i16x8, x2: i16x8) -> i16x8 {
    h.saturating_add(h.saturating_add(average(x0, x2)))
}

/// Lanes that [`samples_of_parity`] keeps to take the even samples.
const EVEN_LANES: i16x8 = i16x8::new([1, 0, 1, 0, 1, 0, 1, 0]);

/// Lanes that [`samples_of_parity`] keeps to take the odd samples.
const ODD_LANES: i16x8 = i16x8::new([0, 1, 0, 1, 0, 1, 0, 1]);

/// The samples of one parity among the 16 in `first` and `second`, in order.
///
/// The multiply-add sums each sample of the parity with zero times its neighbour, so it's exact.
/// The pack can't saturate because every sum is an `i16`.
#[inline]
fn samples_of_parity(first: i16x8, second: i16x8, parity: i16x8) -> i16x8 {
    let (low, high) = (first.dot(parity).to_array(), second.dot(parity).to_array());
    i16x8::from_i32x8_saturate(i32x8::new([
        low[0], low[1], low[2], low[3], high[0], high[1], high[2], high[3],
    ]))
}

/// First columns of the 8-column blocks that cover `width` columns.
///
/// A width that isn't a multiple of 8 ends with a block that overlaps the one before it.
/// The vertical passes read one buffer and write the other, so the overlap recomputes the same values.
fn column_blocks(width: usize) -> impl Iterator<Item = usize> {
    debug_assert!(LANES <= width);

    (0..=width - LANES)
        .step_by(LANES)
        .chain((!width.is_multiple_of(LANES)).then_some(width - LANES))
}

// ---------------------------------------------------------------------------
// Inverse (decode) implementation
// ---------------------------------------------------------------------------

/// Inverse DWT for one decomposition level.
///
/// `N_L` and `N_H` are the low-pass and high-pass band counts.
/// Buffer contains `[HL, LH, HH, LL]` contiguously from `offset` on.
/// `occupied` tells which rows of the high-pass bands hold a nonzero coefficient.
fn decode_block<const N_L: usize, const N_H: usize>(
    buffer: &mut [i16],
    offset: usize,
    occupied: &CoefficientSet,
    temp: &mut [i16],
) {
    let dst_w = N_L + N_H;
    let buffer = &mut buffer[offset..];
    // Whether each H row of temp holds anything.
    // One that doesn't is not written either.
    let mut high_rows = [false; N_H];

    {
        let row_occupied =
            |band: usize, width: usize, row: usize| occupied.intersects(offset + band + row * width, width);

        let (hl, rest) = buffer.split_at(N_H * N_L);
        let (lh, rest) = rest.split_at(N_L * N_H);
        let (hh, ll) = rest.split_at(N_H * N_H);

        // Temp: L half (N_L rows x dst_w cols) then H half (N_H rows x dst_w cols).
        let (l_rows, h_rows) = temp.split_at_mut(N_L * dst_w);

        // Horizontal inverse: (LL + HL) -> L rows.
        let bands = ll.chunks_exact(N_L).zip(hl.chunks_exact(N_H));
        for (row, ((low, high), dst)) in bands.zip(l_rows.chunks_exact_mut(dst_w)).enumerate() {
            idwt_row::<N_L, N_H>(low, row_occupied(0, N_H, row).then_some(high), dst);
        }

        // Horizontal inverse: (LH + HH) -> H rows.
        let bands = lh.chunks_exact(N_L).zip(hh.chunks_exact(N_H));
        for (row, ((low, high), dst)) in bands.zip(h_rows.chunks_exact_mut(dst_w)).enumerate() {
            let high = row_occupied(2 * N_H * N_L, N_H, row).then_some(high);
            high_rows[row] = high.is_some() || row_occupied(N_H * N_L, N_L, row);
            if high_rows[row] {
                idwt_row::<N_L, N_H>(low, high, dst);
            }
        }
    }

    // Vertical inverse: (L + H) -> reconstructed columns in buffer
    for col in column_blocks(dst_w) {
        idwt_columns::<N_L, N_H>(temp, &high_rows, buffer, col);
    }
}

/// Checks, when a row pass is compiled for a pair of band sizes, that the 8-lane loops can handle the pair.
///
/// The low-pass band holds one or two samples more than the high-pass band, as in the 33 and 31, 17 and 16, and 9 and 8
/// splits of a 64-sample tile.
const fn check_row_layout<const N_L: usize, const N_H: usize>() {
    assert!(
        N_L == N_H + 1 || N_L == N_H + 2,
        "the low-pass band holds one or two samples more than the high-pass band"
    );
    assert!(
        N_H + 1 + LANES <= ROW_SCRATCH,
        "the 8-lane loops stay inside the scratch rows"
    );
}

/// 1D inverse DWT on a contiguous row.
///
/// Reconstructs `N_L + N_H` output samples from `N_L` low-pass and `N_H` high-pass coefficients.
/// The high-pass ones are all zeros when `high` is `None`.
fn idwt_row<const N_L: usize, const N_H: usize>(low: &[i16], high: Option<&[i16]>, dst: &mut [i16]) {
    const { check_row_layout::<N_L, N_H>() };
    debug_assert_eq!(dst.len(), N_L + N_H);

    let mut low_padded = [0i16; ROW_SCRATCH];
    low_padded[..N_L].copy_from_slice(low);

    let Some(high) = high else {
        // The even samples are the low-pass ones, and each odd sample is the average of its neighbours.
        let mut odd = [0i16; ROW_SCRATCH];
        for i in (0..dst.len() / 2).step_by(LANES) {
            vst(&mut odd, i, average(vld(&low_padded, i), vld(&low_padded, i + 1)));
        }
        interleave(&low_padded, &odd, dst);
        return;
    };

    // `shifted[i + 1]` is high-pass sample `i`, so both neighbours of an even sample load contiguously.
    let mut shifted = [0i16; ROW_SCRATCH];
    shifted[0] = high[0];
    shifted[1..=N_H].copy_from_slice(high);
    // Past the end, a split with one extra low-pass sample mirrors the last high-pass sample.
    // A split with two takes zero, which averages to half of the last one.
    shifted[N_H + 1] = if N_L == N_H + 1 { shifted[N_H] } else { 0 };

    let mut even = [0i16; ROW_SCRATCH];
    let mut i = 0;
    while i <= N_H {
        let x = inverse_update(vld(&low_padded, i), vld(&shifted, i), vld(&shifted, i + 1));
        vst(&mut even, i, x);
        i += LANES;
    }
    if N_L == N_H + 2 {
        // The extrapolated low-pass sample stands in for the even sample past the end.
        // Its high-pass sample is the zero stored above, so the last odd sample is the average of its neighbours.
        even[N_H + 1] = low_padded[N_H + 1];
    }

    let odd_count = dst.len() / 2;
    let mut odd = [0i16; ROW_SCRATCH];
    let mut i = 0;
    while i < odd_count {
        let x = inverse_predict(vld(&shifted, i + 1), vld(&even, i), vld(&even, i + 1));
        vst(&mut odd, i, x);
        i += LANES;
    }

    interleave(&even, &odd, dst);
}

/// Fills `dst` with samples of `even` and `odd` in turn, starting with an even one.
#[inline]
fn interleave(even: &[i16; ROW_SCRATCH], odd: &[i16; ROW_SCRATCH], dst: &mut [i16]) {
    let dst_len = dst.len();

    // UNTESTED: The interleave must compile to vector unpacks, because one store per sample makes the inverse transform
    // about 40 percent slower.
    // It does only while the loop runs over arrays of 16 samples: Over `chunks_exact` slices, the same loop extracts
    // one lane at a time.
    // When changing it, check that the generated code still interleaves with unpacks (`punpcklwd` on x86).
    #[expect(
        clippy::incompatible_msrv,
        reason = "slice::as_chunks is available in the pinned Rust 1.94 toolchain"
    )]
    let ((chunks, tail), halves) = (
        dst.as_chunks_mut::<16>(),
        even.as_chunks::<LANES>().0.iter().zip(odd.as_chunks::<LANES>().0),
    );
    for (chunk, (even_half, odd_half)) in chunks.iter_mut().zip(halves) {
        *chunk = core::array::from_fn(|i| {
            if i.is_multiple_of(2) {
                even_half[i / 2]
            } else {
                odd_half[i / 2]
            }
        });
    }
    let done = chunks.len() * LANES;
    let mut pairs = tail.chunks_exact_mut(2);
    for (pair, (even_sample, odd_sample)) in pairs.by_ref().zip(even[done..].iter().zip(&odd[done..])) {
        pair[0] = *even_sample;
        pair[1] = *odd_sample;
    }
    if let [last] = pairs.into_remainder() {
        *last = even[dst_len / 2];
    }
}

/// 1D inverse DWT on 8 adjacent columns, the first of them at `col`.
///
/// `src` holds `N_L` low-pass rows followed by `N_H` high-pass rows, and `dst` receives the `N_L + N_H` reconstructed
/// rows.
/// A high-pass row counts as zeros, whatever `src` holds there, unless it is `occupied`.
fn idwt_columns<const N_L: usize, const N_H: usize>(src: &[i16], occupied: &[bool; N_H], dst: &mut [i16], col: usize) {
    let stride = N_L + N_H;
    let src = &src[..stride * stride];
    let dst = &mut dst[..stride * stride];
    let low = |i: usize| vld(src, i * stride + col);
    // Past the end, a split with one extra low-pass row mirrors the last high-pass row.
    // A split with two takes zero, which averages to half of the last one.
    let is_occupied = |i: usize| {
        if i < N_H {
            occupied[i]
        } else {
            N_L == N_H + 1 && occupied[N_H - 1]
        }
    };
    let high = |i: usize| {
        if is_occupied(i) {
            vld(src, (N_L + i.min(N_H - 1)) * stride + col)
        } else {
            i16x8::ZERO
        }
    };

    let mut h_prev = high(0);
    let mut even_prev = inverse_update(low(0), h_prev, h_prev);
    vst(dst, col, even_prev);

    for i in 1..=N_H {
        let h = high(i);
        let (odd, even) = if is_occupied(i - 1) || is_occupied(i) {
            let even = inverse_update(low(i), h_prev, h);
            (inverse_predict(h_prev, even_prev, even), even)
        } else {
            // Without high-pass samples, the odd row is the average of its neighbours.
            (average(even_prev, low(i)), low(i))
        };
        vst(dst, (2 * i - 1) * stride + col, odd);
        vst(dst, 2 * i * stride + col, even);
        h_prev = h;
        even_prev = even;
    }

    if N_L == N_H + 2 {
        // The extrapolated low-pass row stands in for the even row past the end, and its high-pass row is zero.
        let odd = inverse_predict(i16x8::ZERO, even_prev, low(N_H + 1));
        vst(dst, (2 * N_H + 1) * stride + col, odd);
    }
}

// ---------------------------------------------------------------------------
// Forward (encode) implementation
// ---------------------------------------------------------------------------

/// Forward DWT for one decomposition level.
///
/// `N_L` and `N_H` are the low-pass and high-pass band counts.
fn encode_block<const N_L: usize, const N_H: usize>(buffer: &mut [i16], temp: &mut [i16]) {
    let src_w = N_L + N_H;

    // Forward vertical: Split columns into L (N_L rows) and H (N_H rows) in temp.
    for col in column_blocks(src_w) {
        dwt_columns::<N_L, N_H>(buffer, temp, col);
    }

    let (hl, rest) = buffer.split_at_mut(N_H * N_L);
    let (lh, rest) = rest.split_at_mut(N_L * N_H);
    let (hh, ll) = rest.split_at_mut(N_H * N_H);
    let (l_rows, h_rows) = temp.split_at(N_L * src_w);

    // Forward horizontal on L rows: produce LL and HL subbands.
    let bands = ll.chunks_exact_mut(N_L).zip(hl.chunks_exact_mut(N_H));
    for ((low, high), input) in bands.zip(l_rows.chunks_exact(src_w)) {
        dwt_row::<N_L, N_H>(input, low, high);
    }

    // Forward horizontal on H rows: produce LH and HH subbands
    let bands = lh.chunks_exact_mut(N_L).zip(hh.chunks_exact_mut(N_H));
    for ((low, high), input) in bands.zip(h_rows.chunks_exact(src_w)) {
        dwt_row::<N_L, N_H>(input, low, high);
    }
}

/// 1D forward DWT on a contiguous row: Splits `input` into `low` and `high`.
fn dwt_row<const N_L: usize, const N_H: usize>(input: &[i16], low: &mut [i16], high: &mut [i16]) {
    const { check_row_layout::<N_L, N_H>() };
    let n = N_L + N_H;
    let input = &input[..n];

    // Even and odd samples are split apart so that each lifting step loads its operands contiguously.
    // UNTESTED: The split must stay in vector registers, because a split written sample by sample compiles to one load
    // per sample and makes the forward transform about 20 percent slower.
    // When changing it, check that the generated code still splits with a multiply-add and a pack (`pmaddwd` and
    // `packssdw` on x86).
    let mut even = [0i16; ROW_SCRATCH];
    let mut odd = [0i16; ROW_SCRATCH];
    for (k, chunk) in input.chunks_exact(16).enumerate() {
        let (first, second) = (vld(chunk, 0), vld(chunk, LANES));
        vst(&mut even, k * LANES, samples_of_parity(first, second, EVEN_LANES));
        vst(&mut odd, k * LANES, samples_of_parity(first, second, ODD_LANES));
    }
    let done = n / 16 * LANES;
    let pairs = input[2 * done..].chunks_exact(2);
    if let [last] = pairs.remainder() {
        even[n / 2] = *last;
    }
    for (pair, (even_sample, odd_sample)) in pairs.zip(even[done..].iter_mut().zip(&mut odd[done..])) {
        *even_sample = pair[0];
        *odd_sample = pair[1];
    }

    // Predict: `shifted[i + 1]` is high-pass sample `i`, so the update step loads both neighbours contiguously.
    let mut shifted = [0i16; ROW_SCRATCH];
    let mut i = 0;
    while i < N_H {
        let h = predict(vld(&even, i), vld(&odd, i), vld(&even, i + 1));
        vst(&mut shifted, i + 1, h);
        i += LANES;
    }
    shifted[0] = shifted[1];
    // Past the end, a split with one extra low-pass sample mirrors the last high-pass sample.
    // A split with two takes zero, which averages to half of the last one.
    shifted[N_H + 1] = if N_L == N_H + 1 { shifted[N_H] } else { 0 };
    high.copy_from_slice(&shifted[1..=N_H]);

    // Update: The low-pass samples from the even samples and their high-pass neighbours.
    let mut updated = [0i16; ROW_SCRATCH];
    let mut i = 0;
    while i <= N_H {
        let l = update(vld(&even, i), vld(&shifted, i), vld(&shifted, i + 1));
        vst(&mut updated, i, l);
        i += LANES;
    }
    if N_L == N_H + 2 {
        // The extra low-pass sample extrapolates the row one step past its last sample.
        updated[N_H + 1] = input[n - 1].wrapping_mul(2).wrapping_sub(input[n - 2]);
    }
    low.copy_from_slice(&updated[..N_L]);
}

/// 1D forward DWT on 8 adjacent columns, the first of them at `col`.
///
/// `src` holds `N_L + N_H` rows, and `dst` receives `N_L` low-pass rows followed by `N_H` high-pass rows.
fn dwt_columns<const N_L: usize, const N_H: usize>(src: &[i16], dst: &mut [i16], col: usize) {
    let stride = N_L + N_H;
    let src = &src[..stride * stride];
    let dst = &mut dst[..stride * stride];
    let x = |i: usize| vld(src, i * stride + col);

    let mut h_prev = i16x8::ZERO;
    for i in 0..N_H {
        let h = predict(x(2 * i), x(2 * i + 1), x(2 * i + 2));
        // The first high-pass row has no row before it and mirrors itself.
        let h_before = if i == 0 { h } else { h_prev };
        vst(dst, (N_L + i) * stride + col, h);
        vst(dst, i * stride + col, update(x(2 * i), h_before, h));
        h_prev = h;
    }

    // Past the end, a split with one extra low-pass row mirrors the last high-pass row.
    // A split with two takes zero, which averages to half of the last one.
    let past_last = if N_L == N_H + 1 { h_prev } else { i16x8::ZERO };
    vst(dst, N_H * stride + col, update(x(2 * N_H), h_prev, past_last));

    if N_L == N_H + 2 {
        // The extra low-pass row extrapolates the columns one step past their last row.
        let extrapolated = (x(stride - 1) << 1) - x(stride - 2);
        vst(dst, (N_H + 1) * stride + col, extrapolated);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
mod tests {
    use super::*;

    #[test]
    fn band_dimensions_match_spec() {
        let bands = band_layout();

        // Verify dimensions from MS-RDPEGFX spec
        assert_eq!((bands[0].width, bands[0].height), (31, 33), "HL1");
        assert_eq!((bands[1].width, bands[1].height), (33, 31), "LH1");
        assert_eq!((bands[2].width, bands[2].height), (31, 31), "HH1");
        assert_eq!((bands[3].width, bands[3].height), (16, 17), "HL2");
        assert_eq!((bands[4].width, bands[4].height), (17, 16), "LH2");
        assert_eq!((bands[5].width, bands[5].height), (16, 16), "HH2");
        assert_eq!((bands[6].width, bands[6].height), (8, 9), "HL3");
        assert_eq!((bands[7].width, bands[7].height), (9, 8), "LH3");
        assert_eq!((bands[8].width, bands[8].height), (8, 8), "HH3");
        assert_eq!((bands[9].width, bands[9].height), (9, 9), "LL3");
    }

    #[test]
    fn band_offsets_match_freerdp() {
        let bands = band_layout();

        assert_eq!(bands[0].offset, 0, "HL1");
        assert_eq!(bands[1].offset, 1023, "LH1");
        assert_eq!(bands[2].offset, 2046, "HH1");
        assert_eq!(bands[3].offset, 3007, "HL2");
        assert_eq!(bands[4].offset, 3279, "LH2");
        assert_eq!(bands[5].offset, 3551, "HH2");
        assert_eq!(bands[6].offset, 3807, "HL3");
        assert_eq!(bands[7].offset, 3879, "LH3");
        assert_eq!(bands[8].offset, 3951, "HH3");
        assert_eq!(bands[9].offset, 4015, "LL3");
    }

    #[test]
    fn band_total_is_4096() {
        let bands = band_layout();
        let total: usize = bands.iter().map(|b| b.count()).sum();
        assert_eq!(total, 4096);
    }

    #[test]
    fn low_high_counts() {
        assert_eq!(low_count(64), 33);
        assert_eq!(high_count(64), 31);
        assert_eq!(low_count(33), 17);
        assert_eq!(high_count(33), 16);
        assert_eq!(low_count(17), 9);
        assert_eq!(high_count(17), 8);
    }

    #[test]
    fn decode_all_zeros() {
        let mut buffer = vec![0i16; 4096];
        let mut temp = vec![0i16; 4096];
        decode(&mut buffer, &mut temp);
        // All-zero coefficients should produce all-zero output
        assert!(buffer.iter().all(|&v| v == 0));
    }

    #[test]
    fn encode_all_zeros() {
        let mut buffer = vec![0i16; 4096];
        let mut temp = vec![0i16; 4096];
        encode(&mut buffer, &mut temp);
        assert!(buffer.iter().all(|&v| v == 0));
    }

    #[test]
    fn round_trip_identity() {
        // A simple signal: DC component only (flat tile)
        let mut buffer = vec![100i16; 4096];
        let original = buffer.clone();
        let mut temp = vec![0i16; 4096];

        encode(&mut buffer, &mut temp);
        decode(&mut buffer, &mut temp);

        // Due to integer truncation, allow small per-sample error
        let max_err: i16 = buffer
            .iter()
            .zip(original.iter())
            .map(|(&a, &b)| (a - b).abs())
            .max()
            .unwrap_or(0);
        assert!(max_err <= 2, "max round-trip error {max_err} exceeds tolerance");
    }

    #[test]
    fn round_trip_gradient() {
        // Horizontal gradient: tests non-trivial frequency content
        let mut buffer = vec![0i16; 4096];
        for row in 0..64 {
            for col in 0..64 {
                buffer[row * 64 + col] = col as i16 * 4;
            }
        }
        let original = buffer.clone();
        let mut temp = vec![0i16; 4096];

        encode(&mut buffer, &mut temp);
        decode(&mut buffer, &mut temp);

        let max_err: i16 = buffer
            .iter()
            .zip(original.iter())
            .map(|(&a, &b)| (a - b).abs())
            .max()
            .unwrap_or(0);
        assert!(max_err <= 4, "max round-trip error {max_err} exceeds tolerance");
    }

    #[test]
    fn round_trip_random_like() {
        // Pseudo-random signal using a simple LCG to test general case
        let mut buffer = vec![0i16; 4096];
        let mut seed: u32 = 12345;
        for val in buffer.iter_mut() {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            *val = ((seed >> 16) as i16) >> 4; // range roughly -2048..2047
        }
        let original = buffer.clone();
        let mut temp = vec![0i16; 4096];

        encode(&mut buffer, &mut temp);
        decode(&mut buffer, &mut temp);

        let max_err: i16 = buffer
            .iter()
            .zip(original.iter())
            .map(|(&a, &b)| (a - b).abs())
            .max()
            .unwrap_or(0);
        // Reduce-extrapolate DWT has slightly more rounding error at
        // boundaries than standard DWT due to asymmetric sample counts
        assert!(max_err <= 6, "max round-trip error {max_err} exceeds tolerance");
    }

    #[test]
    fn idwt_row_even_input() {
        // oracle: reference Devolutions/IronRDP@f98f51e82d73:crates/ironrdp-graphics/src/dwt_extrapolate.rs (idwt_row
        // worked by hand with two extra low-pass samples: 10 - 5, (18 + 5) / 2 + 2 * 5, 20 - 5 / 2 and (18 + 30) / 2)
        let low = [10i16, 20, 30];
        let high = [5i16];
        let mut dst = [0i16; 4];
        idwt_row::<3, 1>(&low, Some(&high), &mut dst);
        assert_eq!(dst, [5, 21, 18, 24]);
    }

    #[test]
    fn idwt_row_odd_input() {
        // oracle: reference Devolutions/IronRDP@f98f51e82d73:crates/ironrdp-graphics/src/dwt_extrapolate.rs (idwt_row
        // worked by hand with one extra low-pass sample: 10 - 5, (15 + 5) / 2 + 2 * 5 and 20 - 5)
        let low = [10i16, 20];
        let high = [5i16];
        let mut dst = [0i16; 3];
        idwt_row::<2, 1>(&low, Some(&high), &mut dst);
        assert_eq!(dst, [5, 20, 15]);
    }
}
