use ironrdp_pdu::utils::SplitTo as _;
use wide::i16x8;

/// Max RFX sub-band width. The 8-wide tiling and the `[_; MAX_SUBBAND_WIDTH + 1]` scratch in the
/// inverse passes rely on `subband_width` being one of {8, 16, 32}.
const MAX_SUBBAND_WIDTH: usize = 32;

/// Loads 8 contiguous `i16` from `s[off..]` into a vector. The caller guarantees `off + 8 <= s.len()`.
#[inline]
fn vld(s: &[i16], off: usize) -> i16x8 {
    i16x8::from(<[i16; 8]>::try_from(&s[off..off + 8]).expect("off + 8 within bounds"))
}

/// Stores a vector into `s[off..]`.
#[inline]
fn vst(s: &mut [i16], off: usize, v: i16x8) {
    s[off..off + 8].copy_from_slice(v.as_array_ref());
}

/// Ceil average `(a + b + 1) >> 1`, overflow-free (SWAR; arithmetic shift).
#[inline]
fn ceil_avg(a: i16x8, b: i16x8) -> i16x8 {
    (a | b) - ((a ^ b) >> 1)
}

#[inline]
fn ceil_avg_scalar(a: i16, b: i16) -> i16 {
    (a | b) - ((a ^ b) >> 1)
}

/// Floor average `(a + b) >> 1`, overflow-free (SWAR; arithmetic shift).
#[inline]
fn floor_avg(a: i16x8, b: i16x8) -> i16x8 {
    (a & b) + ((a ^ b) >> 1)
}

#[inline]
fn floor_avg_scalar(a: i16, b: i16) -> i16 {
    (a & b) + ((a ^ b) >> 1)
}

pub fn encode(buffer: &mut [i16], temp_buffer: &mut [i16]) {
    encode_block::<32>(&mut *buffer, temp_buffer);
    encode_block::<16>(&mut buffer[3072..], temp_buffer);
    encode_block::<8>(&mut buffer[3840..], temp_buffer);
}

fn encode_block<const SUBBAND_WIDTH: usize>(buffer: &mut [i16], temp_buffer: &mut [i16]) {
    dwt_vertical::<SUBBAND_WIDTH>(buffer, temp_buffer);
    dwt_horizontal::<SUBBAND_WIDTH>(buffer, temp_buffer);
}

// DWT in vertical direction, results in 2 sub-bands in L, H order in tmp buffer dwt.
fn dwt_vertical<const SUBBAND_WIDTH: usize>(buffer: &[i16], dwt: &mut [i16]) {
    let total_width = SUBBAND_WIDTH * 2;

    for x in 0..total_width {
        for n in 0..SUBBAND_WIDTH {
            let y = n * 2;
            let l_index = n * total_width + x;
            let h_index = l_index + SUBBAND_WIDTH * total_width;
            let src_index = y * total_width + x;

            dwt[h_index] = i32_to_i16_possible_truncation(
                (i32::from(buffer[src_index + total_width])
                    - ((i32::from(buffer[src_index])
                        + i32::from(buffer[src_index + if n < SUBBAND_WIDTH - 1 { 2 * total_width } else { 0 }]))
                        >> 1))
                    >> 1,
            );
            dwt[l_index] = i32_to_i16_possible_truncation(
                i32::from(buffer[src_index])
                    + if n == 0 {
                        i32::from(dwt[h_index])
                    } else {
                        (i32::from(dwt[h_index - total_width]) + i32::from(dwt[h_index])) >> 1
                    },
            );
        }
    }
}

pub enum SubbandWidth {
    Width8,
    Width16,
    Width32,
}

impl From<SubbandWidth> for usize {
    fn from(value: SubbandWidth) -> Self {
        match value {
            SubbandWidth::Width8 => 8,
            SubbandWidth::Width16 => 16,
            SubbandWidth::Width32 => 32,
        }
    }
}

impl Into<SubbandWidth> for usize {
    fn into(self) -> SubbandWidth {
        match self {
            8 => SubbandWidth::Width8,
            16 => SubbandWidth::Width16,
            32 => SubbandWidth::Width32,
            _ => panic!("Invalid subband width: {}", self),
        }
    }
}

// DWT in horizontal direction, results in 4 sub-bands in HL(0), LH(1), HH(2),
// LL(3) order, stored in original buffer.
// The lower part L generates LL(3) and HL(0).
// The higher part H generates LH(1) and HH(2).
fn dwt_horizontal<const SUBBAND_WIDTH: usize>(mut buffer: &mut [i16], dwt: &[i16]) {
    let total_width = SUBBAND_WIDTH * 2;
    let squared_subband_width = SUBBAND_WIDTH.pow(2);

    let mut hl = buffer.split_to(squared_subband_width);
    let mut lh = buffer.split_to(squared_subband_width);
    let mut hh = buffer.split_to(squared_subband_width);
    let mut ll = buffer;
    let (mut l_src, mut h_src) = dwt.split_at(squared_subband_width * 2);

    for _ in 0..SUBBAND_WIDTH {
        // L
        for n in 0..SUBBAND_WIDTH {
            let x = n * 2;

            // HL
            hl[n] = i32_to_i16_possible_truncation(
                (i32::from(l_src[x + 1])
                    - ((i32::from(l_src[x]) + i32::from(l_src[if n < SUBBAND_WIDTH - 1 { x + 2 } else { x }])) >> 1))
                    >> 1,
            );
            // LL
            ll[n] = i32_to_i16_possible_truncation(
                i32::from(l_src[x])
                    + if n == 0 {
                        i32::from(hl[n])
                    } else {
                        (i32::from(hl[n - 1]) + i32::from(hl[n])) >> 1
                    },
            );
        }

        // H
        for n in 0..SUBBAND_WIDTH {
            let x = n * 2;

            // HH
            hh[n] = i32_to_i16_possible_truncation(
                (i32::from(h_src[x + 1])
                    - ((i32::from(h_src[x]) + i32::from(h_src[if n < SUBBAND_WIDTH - 1 { x + 2 } else { x }])) >> 1))
                    >> 1,
            );
            // LH
            lh[n] = i32_to_i16_possible_truncation(
                i32::from(h_src[x])
                    + if n == 0 {
                        i32::from(hh[n])
                    } else {
                        (i32::from(hh[n - 1]) + i32::from(hh[n])) >> 1
                    },
            );
        }

        hl = &mut hl[SUBBAND_WIDTH..];
        lh = &mut lh[SUBBAND_WIDTH..];
        hh = &mut hh[SUBBAND_WIDTH..];
        ll = &mut ll[SUBBAND_WIDTH..];

        l_src = &l_src[total_width..];
        h_src = &h_src[total_width..];
    }
}

pub fn decode(buffer: &mut [i16], temp_buffer: &mut [i16]) {
    decode_block(&mut buffer[3840..], temp_buffer, 8);
    decode_block(&mut buffer[3072..], temp_buffer, 16);
    decode_block(&mut *buffer, temp_buffer, 32);
}

fn decode_block(buffer: &mut [i16], temp_buffer: &mut [i16], subband_width: usize) {
    inverse_horizontal(buffer, temp_buffer, subband_width);
    inverse_vertical(buffer, temp_buffer, subband_width);
}

// Inverse DWT in horizontal direction, results in 2 sub-bands in L, H order in output buffer
// The 4 sub-bands are stored in HL(0), LH(1), HH(2), LL(3) order.
// The lower part L uses LL(3) and HL(0).
// The higher part H uses LH(1) and HH(2).
fn inverse_horizontal(mut buffer: &[i16], temp_buffer: &mut [i16], subband_width: usize) {
    let total_width = subband_width * 2;
    let squared_subband_width = subband_width.pow(2);

    let mut hl = buffer.split_to(squared_subband_width);
    let mut lh = buffer.split_to(squared_subband_width);
    let mut hh = buffer.split_to(squared_subband_width);
    let mut ll = buffer;

    let (mut l_dst, mut h_dst) = temp_buffer.split_at_mut(squared_subband_width * 2);

    for _ in 0..subband_width {
        // Even coefficients

        let mut n = 0;
        loop {
            if n + 8 > subband_width {
                assert_eq!(n, subband_width); // N must be a multiple of 8, hence we should assert that n == subband_width here, otherwise we have a bug in the code.
                break;
            }

            let lowx8: i16x8 = i16x8::from_slice_unaligned(&ll[n..n + 8]);
            let high_n1_x8: i16x8 = if n != 0 {
                i16x8::from_slice_unaligned(&hl[n - 1..n + 7])
            } else {
                // high[-1] is clamped to high[0], so the first block's left-neighbour vector is
                // [hl[0], hl[0], hl[1], hl[2], ..., hl[6]] (a right-shift-by-one with the hole filled).
                let mut left = [0i16; 8];
                left[0] = hl[0];
                left[1..].copy_from_slice(&hl[0..7]);
                i16x8::from_slice_unaligned(&left)
            };
            let high_n_x8: i16x8 = i16x8::from_slice_unaligned(&hl[n..n + 8]);

            let e_n = lowx8 - ceil_avg(high_n1_x8, high_n_x8);
            let e_n_ref = e_n.as_array_ref();

            // this suppose to at the end to zigzag into even indices, but for the sake of SIMD
            // we will write it as 8 contiguous values and then zigzag them later after
            // odd coefficients are calculated.
            let l_dst_slice = &mut l_dst[n..n + 8];
            l_dst_slice.copy_from_slice(e_n_ref);

            let lowx8: i16x8 = i16x8::from_slice_unaligned(&lh[n..n + 8]);
            let high_n1_x8: i16x8 = if n != 0 {
                i16x8::from_slice_unaligned(&hh[n - 1..n + 7])
            } else {
                // high[-1] is clamped to high[0], so the first block's left-neighbour vector is
                // [hh[0], hh[0], hh[1], hh[2], ..., hh[6]] (a right-shift-by-one with the hole filled).
                let mut left = [0i16; 8];
                left[0] = hh[0];
                left[1..].copy_from_slice(&hh[0..7]);
                i16x8::from_slice_unaligned(&left)
            };
            let high_n_x8: i16x8 = i16x8::from_slice_unaligned(&hh[n..n + 8]);

            let e_n = lowx8 - ceil_avg(high_n1_x8, high_n_x8);
            let e_n_ref = e_n.as_array_ref();

            // Same as above, we will write it as 8 contiguous values and then zigzag them later after
            let h_dst_slice = &mut h_dst[n..n + 8];
            h_dst_slice.copy_from_slice(e_n_ref);

            n += 8;
        }

        // Evens live in the first half of the row ([0, subband_width)); we stage the odds in the
        // second half ([subband_width, 2*subband_width)) and interleave both in the zigzag below.
        let odd_base = subband_width;

        /*  now, the row's first half is full of even coefficients:
           l_dst = [e0, e1, e2, ..., e_{n-1}, _, _, ...]
           we compute the odd coefficients into the second half:
           l_dst = [e0, e1, e2, ..., e_{n-1}, o0, o1, ..., o_{n-1}]
           then zigzag into the final interleaved layout:
           l_dst = [e0, o0, e1, o1, e2, o2, ...]
        */

        // Odd coefficients: o_n = 2*high[n] + floor_avg(e_n, e_{n+1}), with e_N clamped to e_{N-1}.
        let mut n = 0;
        loop {
            if n + 8 > subband_width {
                assert_eq!(n, subband_width); // N must be a multiple of 8, hence we should assert that n == subband_width here, otherwise we have a bug in the code.
                break;
            }

            // The last block reaches e_N (one past the evens); the shifted load must clamp it to e_{N-1}.
            let is_last_block = n + 8 == subband_width;

            let highx8_double: i16x8 = i16x8::from_slice_unaligned(&hl[n..n + 8]) << 1;
            let even_n_x8: i16x8 = i16x8::from_slice_unaligned(&l_dst[n..n + 8]);
            let even_n_plus_1_x8: i16x8 = if is_last_block {
                // [e_{n+1}, ..., e_{n+7}, e_{N-1}] — the last lane is the clamped e_N.
                let mut shifted = [0i16; 8];
                shifted[..7].copy_from_slice(&l_dst[n + 1..n + 8]);
                shifted[7] = l_dst[n + 7];
                i16x8::from_slice_unaligned(&shifted)
            } else {
                i16x8::from_slice_unaligned(&l_dst[n + 1..n + 9])
            };
            let oddx8: i16x8 = highx8_double + floor_avg(even_n_x8, even_n_plus_1_x8);
            l_dst[odd_base + n..odd_base + n + 8].copy_from_slice(oddx8.as_array_ref());

            let highx8_double: i16x8 = i16x8::from_slice_unaligned(&hh[n..n + 8]) << 1;
            let even_n_x8: i16x8 = i16x8::from_slice_unaligned(&h_dst[n..n + 8]);
            let even_n_plus_1_x8: i16x8 = if is_last_block {
                let mut shifted = [0i16; 8];
                shifted[..7].copy_from_slice(&h_dst[n + 1..n + 8]);
                shifted[7] = h_dst[n + 7];
                i16x8::from_slice_unaligned(&shifted)
            } else {
                i16x8::from_slice_unaligned(&h_dst[n + 1..n + 9])
            };
            let oddx8: i16x8 = highx8_double + floor_avg(even_n_x8, even_n_plus_1_x8);
            h_dst[odd_base + n..odd_base + n + 8].copy_from_slice(oddx8.as_array_ref());

            n += 8;
        }

        // Zigzag: interleave evens (first half) and odds (second half) into the final row layout
        // [e0, o0, e1, o1, ...]. Done through a small stack scratch so the in-place halves don't clash.
        let mut zz = [0i16; 2 * MAX_SUBBAND_WIDTH];
        for i in 0..subband_width {
            zz[2 * i] = l_dst[i];
            zz[2 * i + 1] = l_dst[odd_base + i];
        }
        l_dst[..total_width].copy_from_slice(&zz[..total_width]);

        let mut zz = [0i16; 2 * MAX_SUBBAND_WIDTH];
        for i in 0..subband_width {
            zz[2 * i] = h_dst[i];
            zz[2 * i + 1] = h_dst[odd_base + i];
        }
        h_dst[..total_width].copy_from_slice(&zz[..total_width]);


        hl = &hl[subband_width..];
        lh = &lh[subband_width..];
        hh = &hh[subband_width..];
        ll = &ll[subband_width..];

        l_dst = &mut l_dst[total_width..];
        h_dst = &mut h_dst[total_width..];
    }
}

// Inverse DWT vertical pass.
fn inverse_vertical(mut buffer: &mut [i16], mut temp_buffer: &[i16], subband_width: usize) {
    let total_width = subband_width * 2;

    for _ in 0..total_width {
        buffer[0] = i32_to_i16_possible_truncation(
            i32::from(temp_buffer[0]) - ((i32::from(temp_buffer[subband_width * total_width]) * 2 + 1) >> 1),
        );

        let mut l = temp_buffer;
        let mut lh = &temp_buffer[(subband_width - 1) * total_width..];
        let mut h = &temp_buffer[subband_width * total_width..];
        let mut dst = &mut *buffer;

        for _ in 1..subband_width {
            l = &l[total_width..];
            lh = &lh[total_width..];
            h = &h[total_width..];

            // Even coefficients
            dst[2 * total_width] =
                i32_to_i16_possible_truncation(i32::from(l[0]) - ((i32::from(lh[0]) + i32::from(h[0]) + 1) >> 1));

            // Odd coefficients
            dst[total_width] = i32_to_i16_possible_truncation(
                i32::from(lh[0] << 1) + ((i32::from(dst[0]) + i32::from(dst[2 * total_width])) >> 1),
            );

            dst = &mut dst[2 * total_width..];
        }

        dst[total_width] = i32_to_i16_possible_truncation(
            i32::from(lh[total_width] << 1) + ((i32::from(dst[0]) + i32::from(dst[0])) >> 1),
        );

        temp_buffer = &temp_buffer[1..];
        buffer = &mut buffer[1..];
    }
}

#[expect(clippy::as_conversions)]
#[expect(clippy::cast_possible_truncation)]
fn i32_to_i16_possible_truncation(value: i32) -> i16 {
    value as i16
}
