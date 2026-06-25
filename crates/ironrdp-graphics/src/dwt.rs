use ironrdp_pdu::utils::SplitTo as _;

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

// SIMD inverse horizontal pass. Vectorizes along `n` (8 coefficients per `v128`): even and odd
// outputs are computed into scratch in i32 lanes (bit-exact with the scalar i32 intermediates,
// wrap-narrowed to i16), then interleaved into the destination row. The `n == 0` even uses
// `high[0]` for its left neighbour (lane shuffle); the `n == sw-1` odd has no right neighbour and is
// fixed up scalar. `sw` is 8/16/32, all multiples of 8.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
fn inverse_horizontal(buffer: &[i16], temp_buffer: &mut [i16], subband_width: usize) {
    let sw = subband_width;
    let tw = sw * 2;
    let ssw = sw * sw;
    let hl = &buffer[0..ssw];
    let lh = &buffer[ssw..2 * ssw];
    let hh = &buffer[2 * ssw..3 * ssw];
    let ll = &buffer[3 * ssw..4 * ssw];
    let (l_dst, h_dst) = temp_buffer.split_at_mut(ssw * 2);

    for r in 0..sw {
        let row = r * sw;
        horizontal_band(
            &ll[row..row + sw],
            &hl[row..row + sw],
            &mut l_dst[r * tw..r * tw + tw],
            sw,
        );
        horizontal_band(
            &lh[row..row + sw],
            &hh[row..row + sw],
            &mut h_dst[r * tw..r * tw + tw],
            sw,
        );
    }
}

// One band of the inverse horizontal pass: `low`/`high` are the two source subband rows (len `sw`),
// `dst` is the reconstructed row (len `2*sw`, even/odd interleaved).
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[expect(
    clippy::wildcard_imports,
    clippy::multiple_unsafe_ops_per_block,
    reason = "SIMD kernel: wasm32 intrinsics glob, one unsafe region"
)]
fn horizontal_band(low: &[i16], high: &[i16], dst: &mut [i16], sw: usize) {
    use core::arch::wasm32::*;

    let one = i32x4_splat(1);
    // `ev`/`od` padded so the odd pass can read `ev[n+1]` at n = sw-1 without going out of bounds.
    let mut ev = [0i16; 33];
    let mut od = [0i16; 33];

    // SAFETY: every load/store is 8 lanes within `low`/`high` (len `sw`, a multiple of 8), the
    // 33-element `ev`/`od` scratch, or `dst` (len `2*sw`); offsets stay in bounds as annotated.
    unsafe {
        let lp = low.as_ptr();
        let hp = high.as_ptr();
        let ld = |p: *const i16, off: usize| v128_load(p.add(off).cast());
        let lo = i32x4_extend_low_i16x8;
        let hi = i32x4_extend_high_i16x8;
        let narrow = |a: v128, b: v128| i8x16_shuffle::<0, 1, 4, 5, 8, 9, 12, 13, 16, 17, 20, 21, 24, 25, 28, 29>(a, b);

        // EVEN: ev[n] = low[n] - ((high[n-1] + high[n] + 1) >> 1), with high[-1] := high[0].
        let mut n = 0;
        while n < sw {
            let l = ld(lp, n);
            let h = ld(hp, n);
            let h_left = if n == 0 {
                i16x8_shuffle::<0, 0, 1, 2, 3, 4, 5, 6>(h, h)
            } else {
                ld(hp, n - 1)
            };
            let e_lo = i32x4_sub(lo(l), i32x4_shr(i32x4_add(i32x4_add(lo(h_left), lo(h)), one), 1));
            let e_hi = i32x4_sub(hi(l), i32x4_shr(i32x4_add(i32x4_add(hi(h_left), hi(h)), one), 1));
            v128_store(ev.as_mut_ptr().add(n).cast(), narrow(e_lo, e_hi));
            n += 8;
        }

        // ODD: od[n] = (high[n] << 1) + ((ev[n] + ev[n+1]) >> 1).
        let ep = ev.as_ptr();
        let mut n = 0;
        while n < sw {
            let h = ld(hp, n);
            let e = ld(ep, n);
            let e1 = ld(ep, n + 1);
            let o_lo = i32x4_add(i32x4_shl(lo(h), 1), i32x4_shr(i32x4_add(lo(e), lo(e1)), 1));
            let o_hi = i32x4_add(i32x4_shl(hi(h), 1), i32x4_shr(i32x4_add(hi(e), hi(e1)), 1));
            v128_store(od.as_mut_ptr().add(n).cast(), narrow(o_lo, o_hi));
            n += 8;
        }
        // n = sw-1 has no right neighbour: od[sw-1] = (high[sw-1] << 1) + ev[sw-1].
        od[sw - 1] = i32_to_i16_possible_truncation((i32::from(high[sw - 1]) << 1) + i32::from(ev[sw - 1]));

        // INTERLEAVE: dst[2n] = ev[n], dst[2n+1] = od[n].
        let dp = dst.as_mut_ptr();
        let mut n = 0;
        while n < sw {
            let e = ld(ep, n);
            let o = ld(od.as_ptr(), n);
            v128_store(dp.add(2 * n).cast(), i16x8_shuffle::<0, 8, 1, 9, 2, 10, 3, 11>(e, o));
            v128_store(
                dp.add(2 * n + 8).cast(),
                i16x8_shuffle::<4, 12, 5, 13, 6, 14, 7, 15>(e, o),
            );
            n += 8;
        }
    }
}

// Inverse DWT in horizontal direction, results in 2 sub-bands in L, H order in output buffer
// The 4 sub-bands are stored in HL(0), LH(1), HH(2), LL(3) order.
// The lower part L uses LL(3) and HL(0).
// The higher part H uses LH(1) and HH(2).
#[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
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
        l_dst[0] = i32_to_i16_possible_truncation(i32::from(ll[0]) - ((i32::from(hl[0]) + i32::from(hl[0]) + 1) >> 1));
        h_dst[0] = i32_to_i16_possible_truncation(i32::from(lh[0]) - ((i32::from(hh[0]) + i32::from(hh[0]) + 1) >> 1));
        for n in 1..subband_width {
            let x = n * 2;
            l_dst[x] =
                i32_to_i16_possible_truncation(i32::from(ll[n]) - ((i32::from(hl[n - 1]) + i32::from(hl[n]) + 1) >> 1));
            h_dst[x] =
                i32_to_i16_possible_truncation(i32::from(lh[n]) - ((i32::from(hh[n - 1]) + i32::from(hh[n]) + 1) >> 1));
        }

        // Odd coefficients
        for n in 0..subband_width - 1 {
            let x = n * 2;
            l_dst[x + 1] = i32_to_i16_possible_truncation(
                i32::from(hl[n] << 1) + ((i32::from(l_dst[x]) + i32::from(l_dst[x + 2])) >> 1),
            );
            h_dst[x + 1] = i32_to_i16_possible_truncation(
                i32::from(hh[n] << 1) + ((i32::from(h_dst[x]) + i32::from(h_dst[x + 2])) >> 1),
            );
        }
        let n = subband_width - 1;
        let x = n * 2;
        l_dst[x + 1] = i32_to_i16_possible_truncation(i32::from(hl[n] << 1) + i32::from(l_dst[x]));
        h_dst[x + 1] = i32_to_i16_possible_truncation(i32::from(hh[n] << 1) + i32::from(h_dst[x]));

        hl = &hl[subband_width..];
        lh = &lh[subband_width..];
        hh = &hh[subband_width..];
        ll = &ll[subband_width..];

        l_dst = &mut l_dst[total_width..];
        h_dst = &mut h_dst[total_width..];
    }
}

// SIMD inverse vertical pass: 8 contiguous columns per `v128`. Each output value is computed in
// i32 lanes (matching the scalar i32 intermediates) then wrap-narrowed to i16 (matching `as i16`),
// so it is bit-exact with the scalar fallback below.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[expect(
    clippy::wildcard_imports,
    clippy::similar_names,
    clippy::multiple_unsafe_ops_per_block,
    reason = "SIMD kernel: wasm32 intrinsics glob, lane-local names, one unsafe region"
)]
fn inverse_vertical(buffer: &mut [i16], temp_buffer: &[i16], subband_width: usize) {
    use core::arch::wasm32::*;

    let sw = subband_width;
    let tw = sw * 2;
    let one = i32x4_splat(1);
    let tp = temp_buffer.as_ptr();
    let bp = buffer.as_mut_ptr();

    let mut cb = 0;
    while cb < tw {
        // SAFETY: every offset below equals `row * tw + cb` for a row in-bounds in the scalar
        // version; `tw` is a multiple of 8 and we touch exactly 8 lanes, so each 16-byte access
        // stays within `temp_buffer` / `buffer`.
        unsafe {
            let ldt = |off: usize| v128_load(tp.add(off).cast());
            let ldb = |off: usize| v128_load(bp.add(off).cast());
            let widen = |v: v128| (i32x4_extend_low_i16x8(v), i32x4_extend_high_i16x8(v));
            let st = |off: usize, lo: v128, hi: v128| {
                let packed = i8x16_shuffle::<0, 1, 4, 5, 8, 9, 12, 13, 16, 17, 20, 21, 24, 25, 28, 29>(lo, hi);
                v128_store(bp.add(off).cast(), packed);
            };

            // Row 0: L0 - ((H0 << 1) + 1 >> 1)
            let (l0_lo, l0_hi) = widen(ldt(cb));
            let (h0_lo, h0_hi) = widen(ldt(cb + sw * tw));
            st(
                cb,
                i32x4_sub(l0_lo, i32x4_shr(i32x4_add(i32x4_shl(h0_lo, 1), one), 1)),
                i32x4_sub(l0_hi, i32x4_shr(i32x4_add(i32x4_shl(h0_hi, 1), one), 1)),
            );

            for k in 1..sw {
                let (l_lo, l_hi) = widen(ldt(cb + k * tw));
                let (h_lo, h_hi) = widen(ldt(cb + (sw + k) * tw));
                let (lh_lo, lh_hi) = widen(ldt(cb + (sw - 1 + k) * tw));
                let even = cb + k * 2 * tw;
                // even = l - ((lh + h + 1) >> 1)
                st(
                    even,
                    i32x4_sub(l_lo, i32x4_shr(i32x4_add(i32x4_add(lh_lo, h_lo), one), 1)),
                    i32x4_sub(l_hi, i32x4_shr(i32x4_add(i32x4_add(lh_hi, h_hi), one), 1)),
                );
                // odd = (lh << 1) + ((d0 + even) >> 1), reading the just-stored (wrapped) values
                let (d0_lo, d0_hi) = widen(ldb(cb + (k - 1) * 2 * tw));
                let (ev_lo, ev_hi) = widen(ldb(even));
                st(
                    cb + (2 * k - 1) * tw,
                    i32x4_add(i32x4_shl(lh_lo, 1), i32x4_shr(i32x4_add(d0_lo, ev_lo), 1)),
                    i32x4_add(i32x4_shl(lh_hi, 1), i32x4_shr(i32x4_add(d0_hi, ev_hi), 1)),
                );
            }

            // Final odd row.
            let (lhn_lo, lhn_hi) = widen(ldt(cb + (2 * sw - 1) * tw));
            let (dl_lo, dl_hi) = widen(ldb(cb + (2 * sw - 2) * tw));
            st(
                cb + (2 * sw - 1) * tw,
                i32x4_add(i32x4_shl(lhn_lo, 1), i32x4_shr(i32x4_add(dl_lo, dl_lo), 1)),
                i32x4_add(i32x4_shl(lhn_hi, 1), i32x4_shr(i32x4_add(dl_hi, dl_hi), 1)),
            );
        }
        cb += 8;
    }
}

#[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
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
