//! RemoteFX Progressive codec implementation ([MS-RDPEGFX] 2.2.4.2).
//!
//! This module implements the full progressive RemoteFX codec for both
//! client-side decode and server-side encode. The progressive codec delivers
//! screen updates in multiple passes: a coarse first pass followed by
//! refinement upgrade passes that progressively improve quality.
//!
//! # Architecture
//!
//! ## Decode pipeline (client)
//! - [`decode_first_pass`]: RLGR1 → LL3 delta decode → progressive dequantization →
//!   DAS sign capture → base dequantization
//! - [`decode_upgrade_pass`]: SRL/raw routing by DAS sign state → coefficient
//!   accumulation
//!
//! ## Encode pipeline (server)
//! - [`encode_first_pass`]: forward DWT → base quantization → progressive
//!   quantization → LL3 delta encode → RLGR1
//! - [`encode_upgrade_pass`]: per-band SRL + raw bit encoding for refinement
//! - [`rgba_to_ycbcr`]: ITU-R BT.601 color space conversion
//!
//! ## State management
//! - [`TileState`]: per-tile coefficient and DAS sign storage (~29 KB per tile)
//! - [`SurfaceTiles`]: lazily-allocated tile grid for a surface, shared by every
//!   codec context on it and kept until the surface is deleted or its tile grid
//!   is resized
//! - [`ProgressiveDecoder`]: high-level decoder maintaining surface-scoped tile
//!   grids and sub-band references, wired into the EGFX `WireToSurface2Pdu` path
//!
//! # Progressive quantization
//!
//! Progressive regions use [`ComponentCodecQuant`] (different nibble ordering
//! from classic RFX `Quant`). Each quality level specifies a BitPos per band
//! that controls how many bits are transmitted. Higher BitPos means fewer bits
//! (coarser quality). Upgrade passes decrease BitPos, revealing more bits.

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::collections::btree_map::Entry;
use core::panic::AssertUnwindSafe;

use ironrdp_core::invalid_field_err;
use ironrdp_pdu::codecs::rfx::EntropyAlgorithm;
use ironrdp_pdu::codecs::rfx::progressive::{ComponentCodecQuant, ProgressiveCodecQuant, TILE_FLAG_DIFFERENCE};
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};
use wide::{CmpGt as _, i16x8};

use crate::bit_reader::BitReader;
use crate::coefficient_set::{self, CoefficientSet};
use crate::dwt_extrapolate::BandInfo;
use crate::rectangle_processing::{RectangleRuns, Region};
use crate::rlgr::{CoefficientSink, RlgrError};
use crate::srl::{self, SrlDecoder, SrlError};

/// Number of DWT coefficients per component in a 64x64 tile.
pub const COEFFICIENTS_PER_COMPONENT: usize = 4096;

/// Progressive tile dimension in pixels ([MS-RDPEGFX] 2.2.4.2.1.1: `tileSize` MUST be 0x0040).
pub const TILE_DIM: u16 = 64;

/// Bytes per pixel of decoded RGBA tile output.
pub const TILE_BYTES_PER_PIXEL: usize = 4;

type DecDwtQ = [[i16; COEFFICIENTS_PER_COMPONENT]; 3];
type SubBandDiffingTileKey = (u16, u16, u16);

/// Number of subbands in a 3-level DWT decomposition.
pub const NUM_BANDS: usize = 10;

/// DAS (Delta-Analysis State) values for tri-state sign tracking.
///
/// After the first pass, each coefficient position is classified:
/// - `SIGN_ZERO`: coefficient was zero (eligible for SRL upgrade)
/// - `SIGN_POSITIVE`: coefficient was positive (eligible for raw upgrade)
/// - `SIGN_NEGATIVE`: coefficient was negative (eligible for raw upgrade)
pub const SIGN_ZERO: i8 = 0;
pub const SIGN_POSITIVE: i8 = 1;
pub const SIGN_NEGATIVE: i8 = -1;

// ---------------------------------------------------------------------------
// First-pass decode (TILE_SIMPLE / TILE_FIRST)
// ---------------------------------------------------------------------------

/// Decode a first-pass component from RLGR1-encoded data.
///
/// Performs: RLGR1 decode -> LL3 delta decode -> progressive dequantization
/// -> sign capture -> base dequantization.
///
/// # Arguments
/// - `data`: RLGR1-encoded coefficient stream
/// - `base_quant`: base quantization values (from region quant table, `ComponentCodecQuant` format)
/// - `prog_quant`: progressive quantization BitPos values for this quality level
/// - `use_reduce_extrapolate`: whether to use asymmetric band sizes
/// - `coefficients`: output buffer for decoded coefficients (4096 i16)
/// - `sign`: output buffer for DAS sign state (4096 i8)
///
/// # Panics
///
/// Panics if `coefficients` or `sign` has fewer than 4096 elements.
///
/// # Errors
/// Returns `RlgrError` if RLGR decoding fails.
pub fn decode_first_pass(
    data: &[u8],
    base_quant: &ComponentCodecQuant,
    prog_quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
    coefficients: &mut [i16],
    sign: &mut [i8],
) -> Result<(), RlgrError> {
    assert!(coefficients.len() >= COEFFICIENTS_PER_COMPONENT);
    assert!(sign.len() >= COEFFICIENTS_PER_COMPONENT);

    let values = FirstPassValues::decode(&[data])?;
    let mut component = TileComponent::new();
    component.apply_first_pass(values.component(0), prog_quant, use_reduce_extrapolate);
    component.write_to(coefficients, sign);

    // Apply base dequantization only after the progressive reconstruction.
    dequantize_component_ccq(coefficients, base_quant, use_reduce_extrapolate, 0);

    Ok(())
}

/// Decode an upgrade-pass component from SRL and raw data streams.
///
/// For each coefficient position:
/// - DAS = 0 (zero): decode from SRL stream, update DAS if non-zero
/// - DAS != 0 (non-zero): decode raw magnitude bits, accumulate
///
/// # Arguments
/// - `srl_data`: SRL-encoded stream for zero-DAS positions
/// - `raw_data`: raw bit stream for non-zero-DAS positions
/// - `prev_prog_quant`: BitPos values from previous quality level
/// - `curr_prog_quant`: BitPos values for this quality level
/// - `use_reduce_extrapolate`: whether to use asymmetric band sizes
/// - `coefficients`: coefficient buffer to accumulate into (modified in-place)
/// - `sign`: DAS sign buffer (modified in-place when zeros become non-zero)
///
/// # Panics
///
/// Panics if `coefficients` or `sign` has fewer than 4096 elements.
///
/// # Errors
///
/// Returns [`SrlError`] for a band whose magnitude width, the previous bit
/// position minus the current one, is over 15 bits.
/// A width of zero leaves the band as it is.
/// See MS-RDPEGFX section 3.3.8.2.1.2.
pub fn decode_upgrade_pass(
    srl_data: &[u8],
    raw_data: &[u8],
    prev_prog_quant: &ComponentCodecQuant,
    curr_prog_quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
    coefficients: &mut [i16],
    sign: &mut [i8],
) -> Result<(), SrlError> {
    assert!(coefficients.len() >= COEFFICIENTS_PER_COMPONENT);
    assert!(sign.len() >= COEFFICIENTS_PER_COMPONENT);

    let steps = upgrade_steps(prev_prog_quant, curr_prog_quant)?;
    let mut component = TileComponent::read_from(coefficients, sign);
    component.apply_upgrade_pass(srl_data, raw_data, &steps, use_reduce_extrapolate);
    component.write_to(coefficients, sign);

    Ok(())
}

/// What an upgrade pass adds to the coefficients of a band.
#[derive(Clone, Copy)]
struct UpgradeStep {
    /// Magnitude bits of each value.
    num_bits: u32,
    /// The largest magnitude `num_bits` bits hold.
    max_magnitude: i16,
    /// BitPos of the lowest bit.
    bit_pos: u32,
}

/// The step from one progressive quantization to the next for each band, or `None` for a band it leaves as it is.
///
/// This is the only check an upgrade pass needs, because bits past the end of its streams read as zeros.
fn upgrade_steps(
    prev_prog_quant: &ComponentCodecQuant,
    curr_prog_quant: &ComponentCodecQuant,
) -> Result<[Option<UpgradeStep>; NUM_BANDS], SrlError> {
    let mut steps = [None; NUM_BANDS];
    for (band_idx, step) in steps.iter_mut().enumerate() {
        let bit_pos = curr_prog_quant.for_band(band_idx);
        let num_bits = prev_prog_quant.for_band(band_idx).saturating_sub(bit_pos);
        if num_bits != 0 {
            *step = Some(UpgradeStep {
                num_bits: u32::from(num_bits),
                max_magnitude: srl::max_magnitude(num_bits)?,
                bit_pos: u32::from(bit_pos),
            });
        }
    }
    Ok(steps)
}

// ---------------------------------------------------------------------------
// Progressive quantization
// ---------------------------------------------------------------------------

/// Apply progressive quantization: right-shift each band by its BitPos value.
///
/// The first pass of the decoder shifts them back.
pub fn progressive_quantize(coefficients: &mut [i16], prog_quant: &ComponentCodecQuant, use_reduce_extrapolate: bool) {
    let bands = get_band_layout(use_reduce_extrapolate);

    for (band_idx, band) in bands.iter().enumerate() {
        let bit_pos = prog_quant.for_band(band_idx);
        if bit_pos == 0 {
            continue;
        }

        let is_ll3 = band_idx == 9;
        let start = band.offset;
        let end = start + band.count();

        if is_ll3 {
            // LL3: floor division (right shift)
            for coeff in &mut coefficients[start..end] {
                *coeff >>= bit_pos;
            }
        } else {
            // Other bands: truncation toward zero
            for coeff in &mut coefficients[start..end] {
                let val = i32::from(*coeff);
                if val >= 0 {
                    *coeff = clamp_i16(val >> i32::from(bit_pos));
                } else {
                    *coeff = clamp_i16(-((-val) >> i32::from(bit_pos)));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Server-side encode pipeline
// ---------------------------------------------------------------------------

/// Encode a first-pass component from spatial-domain coefficients.
///
/// Pipeline: forward DWT -> base quantization -> progressive quantization
/// -> LL3 delta encode -> RLGR1 encode.
///
/// Returns the number of bytes written to `output`.
///
/// INVARIANT: In reduce-extrapolate mode every sample is within `-128..=128`, the level-shifted YCbCr range of
/// MS-RDPRFX [3.1.8.1.3] Color Conversion (RGB to YCbCr) as [`rgba_to_ycbcr`] rounds it.
/// Release builds clamp a sample outside it.
/// The transform then stays within 9 * 128 * 16 = 18432 at the 12.4 precision it runs at, and past about 227 it would
/// overflow an `i16`.
/// The level-1 low band's corner is the largest value the transform works on, at 9 times the sample range, but it is
/// not stored: the coefficients that are stored stay under 3.6 times the sample range, which is 3.6 * 128 * 16 = 7373
/// at 12.4 and 29491 at the finest quantization, where each is scaled by 4.
///
/// In reduce-extrapolate mode the transform runs on 12.4 samples, and `base_quant` is raised by the same four bits so
/// that the base quantization drops them again.
/// The coefficients an upgrade pass takes ([`encode_upgrade_pass`]) have to come out of that same conversion and base
/// quantization.
///
/// # Arguments
/// - `coefficients`: spatial-domain coefficients (4096 i16, modified in-place)
/// - `output`: output buffer for RLGR1-encoded data
/// - `base_quant`: base quantization values
/// - `prog_quant`: progressive quantization BitPos values for this quality level
/// - `use_reduce_extrapolate`: DWT mode flag
///
/// # Panics
///
/// Panics if `coefficients` has fewer than 4096 elements.
///
/// In a debug build it also panics if `use_reduce_extrapolate` is set and a sample lies outside -128..=128, the range
/// color conversion produces.
/// A release build saturates such a sample to the nearest end of the range instead.
///
/// # Errors
/// Returns `RlgrError` if RLGR encoding fails.
///
/// [3.1.8.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/b550d1b5-f7d9-4a0c-9141-b3dca9d7f525
pub fn encode_first_pass(
    coefficients: &mut [i16],
    output: &mut [u8],
    base_quant: &ComponentCodecQuant,
    prog_quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
) -> Result<usize, RlgrError> {
    assert!(coefficients.len() >= COEFFICIENTS_PER_COMPONENT);

    let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];

    // Step 1: Forward DWT
    if use_reduce_extrapolate {
        debug_assert!(
            coefficients[..COEFFICIENTS_PER_COMPONENT]
                .iter()
                .all(|sample| (-128..=128).contains(sample)),
            "reduce-extrapolate samples must be within the level-shifted YCbCr range"
        );
        samples_to_fixed_point(&mut coefficients[..COEFFICIENTS_PER_COMPONENT]);
        crate::dwt_extrapolate::encode(coefficients, &mut temp);
    } else {
        crate::dwt::encode(coefficients, &mut temp);
    }

    // Step 2: Base quantization (scale by 2^(quant - 6))
    quantize_component_ccq(coefficients, base_quant, use_reduce_extrapolate);

    // Step 3: Progressive quantization (right-shift by BitPos)
    progressive_quantize(coefficients, prog_quant, use_reduce_extrapolate);

    // Step 4: LL3 delta encoding
    crate::subband_reconstruction::encode(&mut coefficients[ll3_offset(use_reduce_extrapolate)..]);

    // Step 5: RLGR1 entropy encode
    crate::rlgr::encode(EntropyAlgorithm::Rlgr1, coefficients, output)
}

/// Fractional bits a sample carries through the reduce-extrapolate forward DWT and through either inverse DWT.
///
/// MS-RDPRFX [3.1.8.1.3] Color Conversion (RGB to YCbCr) gives the transform real-valued samples, and every lifting
/// step halves, so a transform which keeps whole numbers drops detail at each step.
/// MS-RDPRFX [4.2.4.3] Inverse Quantization/DWT says Microsoft RDP 7.1 and 8.0 run the inverse DWT and the color
/// conversion on 11.5 fixed-point integers and RDP 8.1 on 12.4.
/// This is 12.4, because MS-RDPEGFX [3.2.8.1.2.2] Reduce-Extrapolate Method lets the extrapolated 65th coefficient
/// lie outside the pixel range, and in two dimensions the forward transform's level-1 corner reaches nine times the
/// sample range, which overflows an `i16` at 11.5.
/// For tiles of 8-bit samples quantized with factors up to 13 on every band, every value either inverse DWT stores
/// fits an `i16` at 12.4 too, and the base tables of the Microsoft protocol test suite's encoder go no higher than 10.
/// Past that, the reduce-extrapolate inverse can reach the limit at a tile corner, and it saturates there; for the
/// original-DWT inverse no bound decides, and a search over full-contrast tiles found no value that wraps at factor 15.
///
/// [3.1.8.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/b550d1b5-f7d9-4a0c-9141-b3dca9d7f525
/// [4.2.4.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/140ad8fb-24fb-4170-a0d0-7cfab9eac8b3
/// [3.2.8.1.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f6cbf151-d83e-4f7a-a290-809e376f7722
const SAMPLE_FRACTION_BITS: u8 = 4;

/// Moves each sample to [`SAMPLE_FRACTION_BITS`] fractional bits, saturating one outside `-128..=128` first.
///
/// The clamp has to come ahead of the shift, because the shift drops the high bits of a sample outside -2048..=2047,
/// and at 12.4 a sample past about 227 would send the level-1 corner of the transform past an `i16`.
/// The `debug_assert` in [`encode_first_pass`] keeps a test build from passing such a sample in, so the tests call this
/// directly.
#[cfg_attr(feature = "__test", visibility::make(pub))]
fn samples_to_fixed_point(samples: &mut [i16]) {
    for sample in samples {
        *sample = (*sample).clamp(-128, 128) << SAMPLE_FRACTION_BITS;
    }
}

/// Base quantization using `ComponentCodecQuant` (progressive format).
///
/// Each band is divided by `2^(quant_value - 6)` and rounded. This is the
/// scale specified by MS-RDPRFX section 3.1.8.1.5.
/// In reduce-extrapolate mode the coefficients carry [`SAMPLE_FRACTION_BITS`] fractional bits, which the same rounding
/// removes.
fn quantize_component_ccq(coefficients: &mut [i16], quant: &ComponentCodecQuant, use_reduce_extrapolate: bool) {
    let fraction_bits = if use_reduce_extrapolate {
        SAMPLE_FRACTION_BITS
    } else {
        0
    };
    let bands = get_band_layout(use_reduce_extrapolate);

    for (band_idx, band) in bands.iter().enumerate() {
        let q = quant.for_band(band_idx) + fraction_bits;
        let start = band.offset;
        let end = start + band.count();

        match q.cmp(&6) {
            core::cmp::Ordering::Greater => {
                let shift = q - 6;
                for coeff in &mut coefficients[start..end] {
                    *coeff = round_shift_right(*coeff, shift);
                }
            }
            core::cmp::Ordering::Less => {
                let shift = 6 - q;
                for coeff in &mut coefficients[start..end] {
                    *coeff = clamp_i16(i32::from(*coeff) << i32::from(shift));
                }
            }
            core::cmp::Ordering::Equal => {}
        }
    }
}

/// Compute the upgrade-pass data for a single component.
///
/// Given the previous and current progressive quantization, produces
/// SRL-encoded data (for zero-DAS positions) and raw bit data (for
/// non-zero DAS positions) representing the refinement.
///
/// # Arguments
/// - `coefficients`: current full-resolution DWT coefficients for this component, base-quantized; in
///   reduce-extrapolate mode they come out of the 12.4 conversion and the raised base quantization of
///   [`encode_first_pass`], which this crate doesn't expose on its own yet, so no caller in the repository drives an
///   upgrade pass in that mode.
///   The public functions can't recover them from a first pass either:
///   [`decode_first_pass`] returns coefficients dequantized by the base quantization, and the function that quantizes
///   them again isn't public.
///   Whole-number coefficients from the public forward transform aren't the same values, and an upgrade that uses them
///   can miss refinement bits.
/// - `prev_coefficients`: coefficients as reconstructed from the previous pass
/// - `prev_prog_quant`: BitPos values from the previous pass
/// - `curr_prog_quant`: BitPos values for this upgrade pass
/// - `sign`: DAS sign array from the previous pass
/// - `use_reduce_extrapolate`: DWT mode flag
///
/// # Returns
/// A tuple of `(srl_data, raw_data)` byte vectors.
///
/// # Wire-format invariants (MS-RDPEGFX 3.2.8.1.5.2)
///
/// The non-zero-DAS raw-magnitude path uses `saturating_sub` to compute
/// `raw_mag = curr_q - prev_q`. Upgrade passes are *monotonic refinements*:
/// the encoder only adds magnitude bits, never subtracts. The decoder's
/// counterpart accumulates raw_mag onto the previously-decoded coefficient
/// with the DAS-determined sign (`+=` for SIGN_POSITIVE / LL3, `-=` for
/// SIGN_NEGATIVE), so a hypothetical signed delta would have no place in
/// the wire format. Switching this to a signed-delta encoding would break
/// wire compatibility with mstsc/FreeRDP — do not "fix" the saturating_sub.
///
/// The LL3 raw path sends `(curr - prev) >> curr_bit_pos`.
/// The first pass quantizes LL3 toward negative infinity (MS-RDPEGFX 3.1.8.1.3 "Extra Quantization"), so the previous
/// pass is at or below the coefficient whatever its sign.
/// The decoder always adds the LL3 bits (MS-RDPEGFX 3.3.8.2.1.2 "Performing the Upgrade Progressive Passes").
/// Magnitudes would move a negative LL3 coefficient the wrong way.
///
/// The zero-DAS SRL path uses `clamp_i16(curr_shifted - prev_shifted)`, with both shifts rounding toward zero as the
/// first pass does for these bands (MS-RDPEGFX 3.1.8.1.3).
/// The decoder rebuilds the coefficient as the SRL value shifted left, and a shift that floors puts a negative value
/// one step too low, which can also exceed the magnitude the SRL width allows (MS-RDPEGFX 3.1.8.1.5.2 "Unary
/// Encoding").
/// SRL stream values are i16 by wire-format definition, so wider precision is not available without a spec extension.
/// The clamp is the wire-format boundary, not a precision compromise.
pub fn encode_upgrade_pass(
    coefficients: &[i16],
    prev_coefficients: &[i16],
    prev_prog_quant: &ComponentCodecQuant,
    curr_prog_quant: &ComponentCodecQuant,
    sign: &[i8],
    use_reduce_extrapolate: bool,
) -> Result<(Vec<u8>, Vec<u8>), SrlError> {
    let bands = get_band_layout(use_reduce_extrapolate);
    let mut srl_encoder = srl::SrlEncoder::new();
    let mut has_srl_values = false;
    let mut raw_writer = RawBitWriter::new();

    for (band_idx, band) in bands.iter().enumerate() {
        let prev_bit_pos = prev_prog_quant.for_band(band_idx);
        let curr_bit_pos = curr_prog_quant.for_band(band_idx);

        let num_bits = prev_bit_pos.saturating_sub(curr_bit_pos);
        if num_bits == 0 {
            continue;
        }

        let mut band_srl_values = Vec::new();

        for i in 0..band.count() {
            let coeff_idx = band.offset + i;
            let is_ll3 = band_idx == NUM_BANDS - 1;

            if !is_ll3 && sign[coeff_idx] == SIGN_ZERO {
                // Zero-DAS: compute the refined value and encode via SRL.
                // The shift rounds toward zero, as the first pass does outside LL3.
                let shift_toward_zero = |value: i16| {
                    let value = i32::from(value);
                    if value < 0 {
                        -((-value) >> i32::from(curr_bit_pos))
                    } else {
                        value >> i32::from(curr_bit_pos)
                    }
                };
                let curr_shifted = shift_toward_zero(coefficients[coeff_idx]);
                let prev_shifted = shift_toward_zero(prev_coefficients[coeff_idx]);
                let delta = clamp_i16(curr_shifted - prev_shifted);
                band_srl_values.push(delta);
            } else if is_ll3 {
                // LL3: the previous pass floored the coefficient, so what remains is never negative.
                // The decoder adds it.
                let remaining = i32::from(coefficients[coeff_idx]) - i32::from(prev_coefficients[coeff_idx]);
                let raw_mag = u32::try_from(remaining >> i32::from(curr_bit_pos)).unwrap_or(0);

                raw_writer.write_bits(raw_mag, u32::from(num_bits));
            } else {
                // Non-zero DAS: compute raw magnitude bits
                let curr_abs = i32::from(coefficients[coeff_idx]).unsigned_abs();
                let prev_abs = i32::from(prev_coefficients[coeff_idx]).unsigned_abs();

                let curr_q = curr_abs >> u32::from(curr_bit_pos);
                let prev_q = prev_abs >> u32::from(curr_bit_pos);
                let raw_mag = curr_q.saturating_sub(prev_q);

                raw_writer.write_bits(raw_mag, u32::from(num_bits));
            }
        }

        if !band_srl_values.is_empty() {
            srl_encoder.encode(&band_srl_values, num_bits)?;
            has_srl_values = true;
        }
    }

    let raw_data = raw_writer.finish();
    let srl_data = if has_srl_values {
        srl_encoder.finish()?
    } else {
        Vec::new()
    };
    Ok((srl_data, raw_data))
}

/// Encode RGBA pixels to spatial-domain i16 coefficients (RGB to YCbCr).
///
/// Performs ITU-R BT.601 RGB-to-YCbCr conversion on a 64x64 pixel tile.
/// Output is 3 buffers of 4096 i16 coefficients (Y, Cb, Cr) in tile order.
///
/// # Panics
///
/// Panics if `pixels` has fewer than 64 * 64 * 4 = 16384 bytes.
#[expect(clippy::similar_names)]
pub fn rgba_to_ycbcr(pixels: &[u8], y_out: &mut [i16], cb_out: &mut [i16], cr_out: &mut [i16]) {
    assert!(pixels.len() >= 64 * 64 * 4);
    assert!(y_out.len() >= COEFFICIENTS_PER_COMPONENT);
    assert!(cb_out.len() >= COEFFICIENTS_PER_COMPONENT);
    assert!(cr_out.len() >= COEFFICIENTS_PER_COMPONENT);

    for i in 0..64 * 64 {
        let off = i * 4;
        let r = i32::from(pixels[off]);
        let g = i32::from(pixels[off + 1]);
        let b = i32::from(pixels[off + 2]);

        // ITU-R BT.601: Y = 0.299R + 0.587G + 0.114B
        //               Cb = -0.169R - 0.331G + 0.500B
        //               Cr = 0.500R - 0.419G - 0.081B
        // Fixed-point with 16-bit precision
        let y = ((19595 * r + 38470 * g + 7471 * b + 32768) >> 16) - 128;
        let cb = (-11059 * r - 21709 * g + 32768 * b + 32768) >> 16;
        let cr = (32768 * r - 27439 * g - 5329 * b + 32768) >> 16;

        y_out[i] = clamp_i16(y);
        cb_out[i] = clamp_i16(cb);
        cr_out[i] = clamp_i16(cr);
    }
}

/// Base dequantization using `ComponentCodecQuant` (progressive-format quantization).
///
/// Each band is multiplied by `2^(quant_value - 6)` and rounded. Uses
/// `for_band()` to map band indices to quant values, which handles the
/// progressive nibble ordering.
/// The coefficients come out with `fraction_bits` fractional bits, which the same shift adds.
fn dequantize_component_ccq(
    coefficients: &mut [i16],
    quant: &ComponentCodecQuant,
    use_reduce_extrapolate: bool,
    fraction_bits: u8,
) {
    let bands = get_band_layout(use_reduce_extrapolate);

    for (band_idx, band) in bands.iter().enumerate() {
        let q = quant.for_band(band_idx) + fraction_bits;
        let start = band.offset;
        let end = start + band.count();

        match q.cmp(&6) {
            core::cmp::Ordering::Greater => {
                let shift = q - 6;
                for coeff in &mut coefficients[start..end] {
                    *coeff = clamp_i16(i32::from(*coeff) << i32::from(shift));
                }
            }
            core::cmp::Ordering::Less => {
                let shift = 6 - q;
                for coeff in &mut coefficients[start..end] {
                    *coeff = round_shift_right(*coeff, shift);
                }
            }
            core::cmp::Ordering::Equal => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Get the band layout for the current DWT mode.
fn get_band_layout(use_reduce_extrapolate: bool) -> [BandInfo; NUM_BANDS] {
    if use_reduce_extrapolate {
        crate::dwt_extrapolate::band_layout()
    } else {
        standard_band_layout()
    }
}

/// Standard (non-extrapolate) band layout for a 64x64 tile.
/// Band sizes: 1024 each for level 1, 256 each for level 2, 64 each for level 3.
fn standard_band_layout() -> [BandInfo; NUM_BANDS] {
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
        b(32, 32), // HL1: 1024
        b(32, 32), // LH1: 1024
        b(32, 32), // HH1: 1024
        b(16, 16), // HL2: 256
        b(16, 16), // LH2: 256
        b(16, 16), // HH2: 256
        b(8, 8),   // HL3: 64
        b(8, 8),   // LH3: 64
        b(8, 8),   // HH3: 64
        b(8, 8),   // LL3: 64
    ]
}

/// Starting offset of the LL3 subband for delta decoding.
fn ll3_offset(use_reduce_extrapolate: bool) -> usize {
    if use_reduce_extrapolate {
        4015 // reduce-extrapolate: 9x9 = 81 coefficients at offset 4015
    } else {
        4032 // standard: 8x8 = 64 coefficients at offset 4032
    }
}

/// Clamp to u8 range (0-255).
#[expect(
    clippy::as_conversions,
    clippy::cast_sign_loss,
    reason = "value is clamped to 0..255 before cast"
)]
fn clamp_u8(value: i64) -> u8 {
    value.clamp(0, 255) as u8
}

/// ITU-R BT.601 YCbCr to RGB with 16-bit fixed-point coefficients, from samples carrying [`SAMPLE_FRACTION_BITS`]
/// fractional bits.
/// The descale rounds a half up, which matches the sample image of [MS-RDPRFX] 4.2.4.4 Inverse Color Conversion more
/// closely than truncating does.
///
/// [MS-RDPRFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/62495a4a-a495-46ea-b459-5cde04c44549
///
/// The samples come off the wire and can reach the full i16 range, where
/// the fixed-point products overflow i32. Widening keeps the arithmetic
/// exact for every input a tile can hold, and `clamp_u8` still bounds the
/// result.
fn ycbcr_to_rgb(y: i16, cb: i16, cr: i16) -> [u8; 3] {
    let shift = 16 + u32::from(SAMPLE_FRACTION_BITS);
    let half = 1i64 << (shift - 1);

    let y = (i64::from(y) + (128 << SAMPLE_FRACTION_BITS)) << 16;
    let cb = i64::from(cb);
    let cr = i64::from(cr);

    let r = (y + cr * 91881 + half) >> shift;
    let g = (y - cb * 22554 - cr * 46802 + half) >> shift;
    let b = (y + cb * 116130 + half) >> shift;

    [clamp_u8(r), clamp_u8(g), clamp_u8(b)]
}

/// Converts a tile of samples to opaque RGBA pixels, each one as [`ycbcr_to_rgb`] does.
#[expect(
    clippy::incompatible_msrv,
    reason = "slice::as_chunks is available in the pinned Rust 1.94 toolchain"
)]
fn samples_to_rgba(
    y: &[i16; COEFFICIENTS_PER_COMPONENT],
    cb: &[i16; COEFFICIENTS_PER_COMPONENT],
    cr: &[i16; COEFFICIENTS_PER_COMPONENT],
    pixels: &mut [u8],
) {
    let chroma = cb.as_chunks::<8>().0.iter().zip(cr.as_chunks::<8>().0);
    let samples = y.as_chunks::<8>().0.iter().zip(chroma);
    for ((y, (cb, cr)), pixels) in samples.zip(pixels.as_chunks_mut::<32>().0) {
        *pixels = eight_samples_to_rgba(*y, *cb, *cr);
    }
}

/// Converts eight samples to opaque RGBA pixels, each one as [`ycbcr_to_rgb`] does.
#[inline]
#[expect(clippy::similar_names, reason = "Cb and Cr are standard YCbCr component names")]
fn eight_samples_to_rgba(y: [i16; 8], cb: [i16; 8], cr: [i16; 8]) -> [u8; 32] {
    // INVARIANT: No sum below leaves the i16 range while every sample is within -8192..=8191.
    // The largest are 8191 + 2056 + 2 * 8191 for blue and 8191 + 2056 + 8191 + 3293 for red.
    const LIMIT: i16 = 8191;
    const LUMA_OFFSET: i16 = (128 << SAMPLE_FRACTION_BITS) + (1 << (SAMPLE_FRACTION_BITS - 1));

    let [y_lanes, cb_lanes, cr_lanes] = [y, cb, cr].map(i16x8::new);
    // One's complement folds a negative sample onto the other half of the same range.
    let folded = |v: i16x8| v ^ (v >> 15);
    let largest: i16x8 = folded(y_lanes) | folded(cb_lanes) | folded(cr_lanes);
    if largest.cmp_gt(i16x8::splat(LIMIT)).any() {
        let mut pixels = [0xFF; 32];
        for (i, pixel) in pixels.chunks_exact_mut(4).enumerate() {
            pixel[..3].copy_from_slice(&ycbcr_to_rgb(y[i], cb[i], cr[i]));
        }
        return pixels;
    }

    // The factors of `ycbcr_to_rgb` don't fit an i16, so each is a multiple of 65536 plus a rest that does:
    // 91881 = 65536 + 26345, 116130 = 2 * 65536 - 14942 and -46802 = -65536 + 18734.
    // The multiples add whole samples, and of the products with the rests, only the high halves matter to red and blue.
    let high = |v: i16x8, factor: i16| i16x8::mul_keep_high(v, i16x8::splat(factor));
    let luma = y_lanes + i16x8::splat(LUMA_OFFSET);
    let red = luma + cr_lanes + high(cr_lanes, 26345);
    let blue = luma + cb_lanes + cb_lanes + high(cb_lanes, -14942);

    // Green adds two products, whose low halves can carry into the high ones.
    // The top bit of the sum is clear where the top bits of the operands made it carry.
    let (low_cb, low_cr) = (cb_lanes * i16x8::splat(-22554), cr_lanes * i16x8::splat(18734));
    let carry: i16x8 = ((low_cb & low_cr) | ((low_cb | low_cr) & !(low_cb + low_cr))) >> 15;
    let green = luma - cr_lanes + high(cb_lanes, -22554) + high(cr_lanes, 18734) - carry;

    let [red, green, blue] = [red, green, blue].map(|v| {
        let level: i16x8 = v >> i32::from(SAMPLE_FRACTION_BITS);
        level.max(i16x8::ZERO).min(i16x8::splat(255))
    });
    let high_green: i16x8 = green << 8;
    let red_green = (red | high_green).to_array();
    let blue_alpha = (blue | i16x8::splat(0xFF00u16.cast_signed())).to_array();
    let mut pixels = [0; 32];
    for (i, pixel) in pixels.chunks_exact_mut(4).enumerate() {
        pixel[..2].copy_from_slice(&red_green[i].to_le_bytes());
        pixel[2..].copy_from_slice(&blue_alpha[i].to_le_bytes());
    }
    pixels
}

/// Clamp i32 to i16 range.
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "value is clamped to i16 range before cast"
)]
fn clamp_i16(value: i32) -> i16 {
    value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

/// Divide by a power of two using the base-quantization rounding rule.
fn round_shift_right(value: i16, shift: u8) -> i16 {
    debug_assert!(shift > 0);

    let half = 1i32 << (i32::from(shift) - 1);
    clamp_i16((i32::from(value) + half) >> i32::from(shift))
}

// ---------------------------------------------------------------------------
// Raw bit I/O for upgrade pass
// ---------------------------------------------------------------------------

/// Writes raw magnitude bits MSB-first to a byte stream.
///
/// [`BitReader::read_padded`] reads them back. Callers are expected to pass
/// `count <= 32` to [`write_bits`](Self::write_bits); the upgrade-pass call
/// site bounds `count` by `prev_bit_pos - curr_bit_pos` which is at most a
/// few bits in practice. `count > 32` reads beyond `u32` width in the shift
/// expression, which is wrap-on-release / panic-on-debug — caller responsibility.
struct RawBitWriter {
    bytes: Vec<u8>,
    current: u8,
    bit_count: u8,
}

impl RawBitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            current: 0,
            bit_count: 0,
        }
    }

    fn write_bit(&mut self, bit: bool) {
        self.current = (self.current << 1) | u8::from(bit);
        self.bit_count += 1;
        if self.bit_count >= 8 {
            self.bytes.push(self.current);
            self.current = 0;
            self.bit_count = 0;
        }
    }

    /// Write the low `count` bits of `value`, MSB-first. Caller must ensure
    /// `count <= 32` (see type-level docs).
    fn write_bits(&mut self, value: u32, count: u32) {
        debug_assert!(count <= 32, "RawBitWriter::write_bits count must be <= 32");
        for i in (0..count).rev() {
            self.write_bit((value >> i) & 1 != 0);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bit_count > 0 {
            self.current <<= 8 - self.bit_count;
            self.bytes.push(self.current);
        }
        self.bytes
    }
}

// ---------------------------------------------------------------------------
// Tile state machine
// ---------------------------------------------------------------------------

/// The nonzero coefficients of up to three components of a first pass, as the wire holds them.
struct FirstPassValues {
    /// Positions and values in ascending order, one component after the other.
    values: Vec<(u16, i16)>,
    /// Where each component ends in `values`.
    ends: [usize; 3],
    /// Position of the next coefficient of the component being decoded.
    position: usize,
}

impl FirstPassValues {
    fn decode(component_data: &[&[u8]]) -> Result<Self, RlgrError> {
        let mut this = Self {
            values: Vec::with_capacity(component_data.len() * COEFFICIENTS_PER_COMPONENT),
            ends: [0; 3],
            position: 0,
        };
        for (c, data) in component_data.iter().enumerate() {
            this.position = 0;
            crate::rlgr::decode_to(EntropyAlgorithm::Rlgr1, data, &mut this)?;
            this.ends[c] = this.values.len();
        }
        Ok(this)
    }

    fn component(&self, c: usize) -> &[(u16, i16)] {
        let start = if c == 0 { 0 } else { self.ends[c - 1] };
        &self.values[start..self.ends[c]]
    }
}

impl CoefficientSink for FirstPassValues {
    #[inline]
    fn is_full(&self) -> bool {
        COEFFICIENTS_PER_COMPONENT <= self.position
    }

    #[inline]
    fn push_zeros(&mut self, count: usize) {
        self.position = self.position.saturating_add(count).min(COEFFICIENTS_PER_COMPONENT);
    }

    #[inline]
    fn push(&mut self, value: i16) {
        if !self.is_full() {
            if value != 0 {
                #[expect(
                    clippy::as_conversions,
                    clippy::cast_possible_truncation,
                    reason = "a component has 4096 positions"
                )]
                self.values.push((self.position as u16, value));
            }
            self.position += 1;
        }
    }
}

/// Decoded state of one component (Y, Cb or Cr) of a tile.
///
/// Most coefficients of a tile are zeros, so sets of the others tell what a pass and the reconstruction can leave out.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TileComponent {
    /// Accumulated base-quantized DWT coefficients (`DecDwtQ`).
    coefficients: [i16; COEFFICIENTS_PER_COMPONENT],
    /// Coefficients whose DAS state is [`SIGN_POSITIVE`] or [`SIGN_NEGATIVE`].
    signed: CoefficientSet,
    /// Coefficients whose DAS state is [`SIGN_NEGATIVE`].
    negative: CoefficientSet,
    /// INVARIANT: Every coefficient outside this set is zero.
    occupied: CoefficientSet,
}

impl TileComponent {
    const fn new() -> Self {
        Self {
            coefficients: [0; COEFFICIENTS_PER_COMPONENT],
            signed: CoefficientSet::EMPTY,
            negative: CoefficientSet::EMPTY,
            occupied: CoefficientSet::EMPTY,
        }
    }

    /// Accumulated base-quantized DWT coefficients (`DecDwtQ`), band by band.
    pub fn coefficients(&self) -> &[i16; COEFFICIENTS_PER_COMPONENT] {
        &self.coefficients
    }

    /// The coefficients of [`Self::coefficients`], to be changed. The signs stay as they are.
    pub fn coefficients_mut(&mut self) -> &mut [i16; COEFFICIENTS_PER_COMPONENT] {
        self.occupied = CoefficientSet::ALL;
        &mut self.coefficients
    }

    /// Tri-state sign of each coefficient (DAS array).
    pub fn sign(&self) -> [i8; COEFFICIENTS_PER_COMPONENT] {
        core::array::from_fn(|index| {
            if !self.signed.contains(index) {
                SIGN_ZERO
            } else if self.negative.contains(index) {
                SIGN_NEGATIVE
            } else {
                SIGN_POSITIVE
            }
        })
    }

    fn read_from(coefficients: &[i16], sign: &[i8]) -> Self {
        let mut component = Self::new();
        component
            .coefficients_mut()
            .copy_from_slice(&coefficients[..COEFFICIENTS_PER_COMPONENT]);
        for (index, &sign) in sign[..COEFFICIENTS_PER_COMPONENT].iter().enumerate() {
            component.signed.insert_if(index, sign != SIGN_ZERO);
            component.negative.insert_if(index, sign < SIGN_ZERO);
        }
        component
    }

    fn write_to(&self, coefficients: &mut [i16], sign: &mut [i8]) {
        coefficients[..COEFFICIENTS_PER_COMPONENT].copy_from_slice(&self.coefficients);
        sign[..COEFFICIENTS_PER_COMPONENT].copy_from_slice(&self.sign());
    }

    /// Clears the coefficients, for a first pass that doesn't add to them.
    fn clear(&mut self) {
        self.coefficients.fill(0);
        self.occupied = CoefficientSet::EMPTY;
    }

    /// Adds a first pass to the coefficients and takes over its signs.
    ///
    /// Performs the LL3 delta decode, the progressive dequantization (a left shift of each band by its BitPos value)
    /// and the sign capture.
    /// `values` holds the positions and values of the nonzero coefficients in ascending order.
    fn apply_first_pass(
        &mut self,
        values: &[(u16, i16)],
        prog_quant: &ComponentCodecQuant,
        use_reduce_extrapolate: bool,
    ) {
        self.signed = CoefficientSet::EMPTY;
        self.negative = CoefficientSet::EMPTY;
        let mut add = |index: usize, value: i16, bit_pos: u8| {
            let value = clamp_i16(i32::from(value) << i32::from(bit_pos));
            self.coefficients[index] = self.coefficients[index].saturating_add(value);
            value < 0
        };

        let bands = get_band_layout(use_reduce_extrapolate);
        let ll3 = bands[NUM_BANDS - 1];
        let (values, ll3_values) =
            values.split_at(values.partition_point(|&(index, _)| usize::from(index) < ll3.offset));

        let mut band_idx = 0;
        let mut band_end = bands[0].count();
        let mut bit_pos = prog_quant.for_band(0);
        // The signs of a word collect here first, which saves a dense tile two updates in memory for each value.
        let (mut word, mut signed, mut negative) = (0, 0, 0);
        for &(index, value) in values {
            let index = usize::from(index);
            while band_end <= index {
                band_idx += 1;
                band_end += bands[band_idx].count();
                bit_pos = prog_quant.for_band(band_idx);
            }
            if index / 64 != word {
                self.signed.insert_word(word, signed);
                self.negative.insert_word(word, negative);
                (word, signed, negative) = (index / 64, 0, 0);
            }
            signed |= 1 << (index % 64);
            negative |= u64::from(add(index, value, bit_pos)) << (index % 64);
        }
        self.signed.insert_word(word, signed);
        self.negative.insert_word(word, negative);

        // Each LL3 value is the difference to the coefficient before it.
        let bit_pos = prog_quant.for_band(NUM_BANDS - 1);
        let mut differences = ll3_values.iter().peekable();
        let mut value = 0i16;
        for index in ll3.offset..COEFFICIENTS_PER_COMPONENT {
            if let Some((_, difference)) = differences.next_if(|(next, _)| usize::from(*next) == index) {
                value = value.wrapping_add(*difference);
            }
            if value != 0 {
                self.signed.insert(index);
                self.negative.insert_if(index, add(index, value, bit_pos));
            }
        }

        self.occupied.extend(&self.signed);
    }

    /// Writes the nonzero coefficients to `output`, which holds zeros, with their base dequantization applied.
    ///
    /// Does what [`dequantize_component_ccq`] does to a copy of the coefficients, with [`SAMPLE_FRACTION_BITS`]
    /// fractional bits.
    fn dequantize(
        &self,
        base_quant: &ComponentCodecQuant,
        use_reduce_extrapolate: bool,
        output: &mut [i16; COEFFICIENTS_PER_COMPONENT],
    ) {
        for (band_idx, band) in get_band_layout(use_reduce_extrapolate).iter().enumerate() {
            let factor = base_quant.for_band(band_idx) + SAMPLE_FRACTION_BITS;
            let (left, right) = (factor.saturating_sub(6), 6u8.saturating_sub(factor));
            // Half of the divisor, or zero without a division.
            let half = (1i32 << right) >> 1;
            let dequantize = |value: i16| clamp_i16(((i32::from(value) + half) >> right) << left);

            for (word, mask) in coefficient_set::words(band.offset, band.offset + band.count()) {
                let occupied = self.occupied.word(word) & mask;
                // A loop over all 64 compiles to vector code, which is faster from about this many on.
                if mask == u64::MAX && 12 < occupied.count_ones() {
                    let range = word * 64..(word + 1) * 64;
                    for (output, &value) in output[range.clone()].iter_mut().zip(&self.coefficients[range]) {
                        *output = dequantize(value);
                    }
                } else {
                    for bit in coefficient_set::set_bits(occupied) {
                        output[word * 64 + bit] = dequantize(self.coefficients[word * 64 + bit]);
                    }
                }
            }
        }
    }

    /// Adds an upgrade pass to the coefficients.
    ///
    /// The SRL stream holds the coefficients without a sign, and gives one to those it makes nonzero.
    /// The raw stream holds the magnitudes to add to the others, and to every LL3 coefficient.
    fn apply_upgrade_pass(
        &mut self,
        srl_data: &[u8],
        raw_data: &[u8],
        steps: &[Option<UpgradeStep>; NUM_BANDS],
        use_reduce_extrapolate: bool,
    ) {
        let mut srl_values = SrlDecoder::over(srl_data);
        // Bits past the end of the raw stream read as zeros, so a truncated stream leaves the coefficients it doesn't
        // reach as they are.
        // FreeRDP tolerates a short raw stream in this pass too.
        let mut raw_values = BitReader::new(raw_data);
        let mut raw_value = |step: UpgradeStep| raw_values.read_padded(step.num_bits).cast_signed() << step.bit_pos;

        let bands = get_band_layout(use_reduce_extrapolate);
        for (band_idx, (band, &step)) in bands.iter().zip(steps).enumerate() {
            let Some(step) = step else {
                continue;
            };
            let end = band.offset + band.count();

            if band_idx == NUM_BANDS - 1 {
                // The first pass rounded LL3 toward negative infinity, so its upgrades only add.
                for index in band.offset..end {
                    let value = raw_value(step);
                    if value != 0 {
                        self.coefficients[index] = clamp_i16(i32::from(self.coefficients[index]) + value);
                        self.occupied.insert(index);
                    }
                }
                continue;
            }

            for (word, mask) in coefficient_set::words(band.offset, end) {
                let signed = self.signed.word(word) & mask;
                let mut unsigned = !signed & mask;

                for bit in coefficient_set::set_bits(signed) {
                    let index = word * 64 + bit;
                    let magnitude = raw_value(step);
                    let value = if self.negative.contains(index) {
                        -magnitude
                    } else {
                        magnitude
                    };
                    self.coefficients[index] = clamp_i16(i32::from(self.coefficients[index]) + value);
                }

                while unsigned != 0 {
                    #[expect(clippy::as_conversions, reason = "at most 64")]
                    let left = unsigned.count_ones() as usize;
                    let zeros = srl_values.take_zeros(left);
                    if zeros == left {
                        break;
                    }
                    for _ in 0..zeros {
                        unsigned &= unsigned - 1;
                    }

                    #[expect(clippy::as_conversions, reason = "less than 64")]
                    let index = word * 64 + unsigned.trailing_zeros() as usize;
                    unsigned &= unsigned - 1;
                    let value = srl_values.take_nonzero(step.max_magnitude);
                    self.coefficients[index] =
                        clamp_i16(i32::from(self.coefficients[index]) + (i32::from(value) << step.bit_pos));
                    self.signed.insert(index);
                    self.negative.insert_if(index, value < 0);
                    self.occupied.insert(index);
                }
            }
        }
    }
}

/// Per-tile progressive state: coefficients, signs, and quality tracking.
///
/// Each tile in a progressive surface maintains this state across decode
/// passes. The first pass (TILE_SIMPLE or TILE_FIRST) initializes the
/// coefficients and signs; subsequent upgrade passes (TILE_UPGRADE)
/// accumulate refinement data.
///
/// Memory per tile: ~29 KB (24 KB coefficients + 3 KB signs + 1.5 KB occupied positions + metadata).
pub struct TileState {
    /// Coefficients and signs per component (Y, Cb, Cr).
    pub components: [TileComponent; 3],
    /// Progressive quantization BitPos from the last applied pass.
    pub prog_quant: [ComponentCodecQuant; 3],
    /// Base quantization indices (Y, Cb, Cr) into the region's quant table.
    pub quant_idx: [u8; 3],
    /// Base quantization tables (Y, Cb, Cr) used when reconstructing pixels.
    pub base_quant: [ComponentCodecQuant; 3],
    /// Progressive pass counter (0 = no data, 1 = first pass complete, 2+ = upgrade).
    pub pass: u16,
    /// Whether the tile was encoded as a difference tile.
    pub is_difference: bool,
    /// Last progressive quality byte (0xFF = full quality).
    pub quality: u8,
    /// Whether reduce-extrapolate DWT is used for this tile's context.
    pub use_reduce_extrapolate: bool,
}

struct FirstPassOptions {
    quant_idx: [u8; 3],
    quality: u8,
    use_reduce_extrapolate: bool,
}

impl TileState {
    fn boxed(use_reduce_extrapolate: bool) -> Box<Self> {
        let mut tile = Box::new(Self::new());
        tile.use_reduce_extrapolate = use_reduce_extrapolate;
        tile
    }

    /// Create a new tile with zeroed state.
    pub fn new() -> Self {
        Self {
            components: [const { TileComponent::new() }; 3],
            prog_quant: [ComponentCodecQuant::LOSSLESS; 3],
            quant_idx: [0; 3],
            base_quant: [ComponentCodecQuant {
                ll3: 6,
                hl3: 6,
                lh3: 6,
                hh3: 6,
                hl2: 6,
                lh2: 6,
                hh2: 6,
                hl1: 6,
                lh1: 6,
                hh1: 6,
            }; 3],
            pass: 0,
            is_difference: false,
            quality: 0,
            use_reduce_extrapolate: false,
        }
    }

    /// Decode a first-pass tile (TILE_SIMPLE or TILE_FIRST).
    ///
    /// Clears persistent progressive state and decodes three original-tile
    /// components from RLGR1 data.
    ///
    /// # Arguments
    /// - `component_data`: RLGR1-encoded data for [Y, Cb, Cr]
    /// - `base_quants`: base quantization values for [Y, Cb, Cr]
    /// - `prog_quants`: progressive quantization for [Y, Cb, Cr]
    /// - `quality`: progressive quality byte
    /// - `use_reduce_extrapolate`: DWT mode flag
    ///
    /// # Errors
    /// Returns `RlgrError` if any component's RLGR decode fails.
    pub fn decode_first(
        &mut self,
        component_data: [&[u8]; 3],
        base_quants: [&ComponentCodecQuant; 3],
        prog_quants: [ComponentCodecQuant; 3],
        quant_idx: [u8; 3],
        quality: u8,
        use_reduce_extrapolate: bool,
    ) -> Result<(), RlgrError> {
        self.decode_first_with_difference(
            component_data,
            base_quants,
            prog_quants,
            None,
            FirstPassOptions {
                quant_idx,
                quality,
                use_reduce_extrapolate,
            },
        )
    }

    /// Decode a first pass and add difference-tile deltas to a retained DWT
    /// reference.
    fn decode_first_with_difference(
        &mut self,
        component_data: [&[u8]; 3],
        base_quants: [&ComponentCodecQuant; 3],
        prog_quants: [ComponentCodecQuant; 3],
        reference: Option<&DecDwtQ>,
        options: FirstPassOptions,
    ) -> Result<(), RlgrError> {
        // INVARIANT: Everything that can fail comes before the first change to the tile.
        let values = FirstPassValues::decode(&component_data)?;

        for (c, component) in self.components.iter_mut().enumerate() {
            match reference {
                Some(reference) => *component.coefficients_mut() = reference[c],
                None => component.clear(),
            }
            component.apply_first_pass(values.component(c), &prog_quants[c], options.use_reduce_extrapolate);
        }

        self.pass = 1;
        self.quality = options.quality;
        self.quant_idx = options.quant_idx;
        self.base_quant = [*base_quants[0], *base_quants[1], *base_quants[2]];
        self.use_reduce_extrapolate = options.use_reduce_extrapolate;
        self.is_difference = reference.is_some();
        self.prog_quant = prog_quants;

        Ok(())
    }

    /// Decode an upgrade-pass tile (TILE_UPGRADE).
    ///
    /// Accumulates refinement data into existing coefficients.
    /// On error, leaves the tile at its prior upgrade state.
    ///
    /// # Arguments
    /// - `srl_data`: SRL-encoded streams for [Y, Cb, Cr]
    /// - `raw_data`: raw bit streams for [Y, Cb, Cr]
    /// - `prog_quants`: progressive quantization for this upgrade level
    /// - `quality`: progressive quality byte for this pass
    pub fn decode_upgrade(
        &mut self,
        srl_data: [&[u8]; 3],
        raw_data: [&[u8]; 3],
        prog_quants: [ComponentCodecQuant; 3],
        quality: u8,
    ) -> Result<(), SrlError> {
        // INVARIANT: Everything that can fail comes before the first change to the tile.
        let steps = [
            upgrade_steps(&self.prog_quant[0], &prog_quants[0])?,
            upgrade_steps(&self.prog_quant[1], &prog_quants[1])?,
            upgrade_steps(&self.prog_quant[2], &prog_quants[2])?,
        ];

        for (c, steps) in steps.iter().enumerate() {
            self.components[c].apply_upgrade_pass(srl_data[c], raw_data[c], steps, self.use_reduce_extrapolate);
        }

        self.prog_quant = prog_quants;
        self.quality = quality;
        self.pass = self.pass.saturating_add(1);

        Ok(())
    }

    /// Reconstruct the tile to spatial domain and write RGBA pixels.
    ///
    /// Applies base dequantization and inverse DWT to each component, then YCbCr-to-RGB color conversion, with the
    /// samples in 12.4 fixed point in between.
    /// The pixel buffer receives 64x64 RGBA pixels (16384 bytes).
    ///
    /// # Panics
    ///
    /// Panics if `pixels` has fewer than 64 * 64 * 4 = 16384 bytes.
    pub fn reconstruct_to_rgba(&self, pixels: &mut [u8]) {
        assert!(pixels.len() >= 64 * 64 * 4, "pixel buffer too small");

        let [mut y, mut cb, mut cr] = [[0i16; COEFFICIENTS_PER_COMPONENT]; 3];
        let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];
        let components = self.components.iter().zip(&self.base_quant);
        for ((component, base_quant), samples) in components.zip([&mut y, &mut cb, &mut cr]) {
            // The samples of an empty component are the zeros they start as.
            if !component.occupied.is_empty() {
                // The progressive state remains in DecDwtQ form until all refinements are applied.
                component.dequantize(base_quant, self.use_reduce_extrapolate, samples);
                if self.use_reduce_extrapolate {
                    crate::dwt_extrapolate::decode_occupied(samples, &component.occupied, &mut temp);
                } else {
                    // This inverse wraps rather than saturates, so at 12.4 every value it stores must fit an i16.
                    // That's bounded, not tested, for factors up to 13 on every band: Every stored value is the exact
                    // inverse of a tile of 8-bit samples plus each coefficient's quantization error times its weight,
                    // and that stays under the 2047 levels an i16 holds at 12.4.
                    // At 14 and 15 a search backs it, and the test
                    // the_original_dwt_inverse_doesnt_wrap_on_the_worst_tiles_a_search_found
                    // keeps the two worst tiles it found.
                    // UNTESTED: apart from those two tiles and the sample tile, no test covers it, so check it again
                    // before carrying more fractional bits or quantizing this path harder.
                    crate::dwt::decode(samples, &mut temp);
                }
            }
        }

        samples_to_rgba(&y, &cb, &cr, pixels);
    }
}

impl Default for TileState {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Surface tile grid
// ---------------------------------------------------------------------------

/// Grid of progressive tiles for a single surface.
///
/// Manages tile state for a surface, shared by every codec context on it.
/// Tiles are lazily allocated on first access to avoid upfront memory
/// cost for surfaces that only partially receive progressive updates.
pub struct SurfaceTiles {
    /// Width of the surface in tiles (ceildiv of pixel width by 64).
    pub tiles_wide: u16,
    /// Height of the surface in tiles.
    pub tiles_high: u16,
    /// Default DWT variant for tiles created through [`Self::get_or_create`].
    /// [`ProgressiveDecoder`] initializes each tile from its REGION flags instead.
    pub use_reduce_extrapolate: bool,
    /// Tile storage, indexed by `y_idx * tiles_wide + x_idx`.
    /// `None` entries haven't received any progressive data yet.
    pub tiles: Vec<Option<Box<TileState>>>,
}

impl SurfaceTiles {
    /// Create a new tile grid for the given surface dimensions.
    ///
    /// Returns [`ProgressiveDecodeError::SurfaceTooLarge`] if either axis
    /// exceeds [`MAX_SURFACE_DIM`]. The check rejects only inputs that exceed
    /// the MS-RDPEGFX 2.2.2.14 normative ceiling (32766 px), so every
    /// spec-conformant surface is accepted.
    pub fn new(
        width_pixels: u16,
        height_pixels: u16,
        use_reduce_extrapolate: bool,
    ) -> Result<Self, ProgressiveDecodeError> {
        if width_pixels > MAX_SURFACE_DIM || height_pixels > MAX_SURFACE_DIM {
            return Err(ProgressiveDecodeError::SurfaceTooLarge {
                width: width_pixels,
                height: height_pixels,
            });
        }

        let tiles_wide = width_pixels.div_ceil(64);
        let tiles_high = height_pixels.div_ceil(64);
        let count = usize::from(tiles_wide) * usize::from(tiles_high);

        Ok(Self {
            tiles_wide,
            tiles_high,
            use_reduce_extrapolate,
            tiles: core::iter::repeat_with(|| None).take(count).collect(),
        })
    }

    /// Get or create the tile at the given grid position using [`Self::use_reduce_extrapolate`].
    ///
    /// [`ProgressiveDecoder`] manages tile slots directly using per-REGION flags; this method is for direct [`SurfaceTiles`] callers.
    /// Returns `None` if the coordinates are out of bounds.
    pub fn get_or_create(&mut self, x_idx: u16, y_idx: u16) -> Option<&mut TileState> {
        let idx = self.tile_index(x_idx, y_idx)?;
        let tile = self.tiles[idx].get_or_insert_with(|| TileState::boxed(self.use_reduce_extrapolate));
        Some(tile)
    }

    /// Get the tile at the given grid position, if it exists.
    pub fn get(&self, x_idx: u16, y_idx: u16) -> Option<&TileState> {
        let idx = self.tile_index(x_idx, y_idx)?;
        self.tiles[idx].as_deref()
    }

    /// Reset all tiles (e.g., on context reset or surface resize).
    pub fn reset(&mut self) {
        for tile in &mut self.tiles {
            *tile = None;
        }
    }

    fn tile_index(&self, x_idx: u16, y_idx: u16) -> Option<usize> {
        if x_idx >= self.tiles_wide || y_idx >= self.tiles_high {
            return None;
        }
        Some(usize::from(y_idx) * usize::from(self.tiles_wide) + usize::from(x_idx))
    }
}

// ---------------------------------------------------------------------------
// Progressive decoder (EGFX integration)
// ---------------------------------------------------------------------------

/// Decoded tile pixel data for compositing onto a surface.
pub struct DecodedTile {
    /// Tile grid X coordinate (tile column).
    pub x_idx: u16,
    /// Tile grid Y coordinate (tile row).
    pub y_idx: u16,
    /// RGBA pixel data (64x64 = 16384 bytes).
    pub pixels: Vec<u8>,
    /// Surface-relative rectangles where this tile is visible, clipped to the
    /// Progressive REGION and surface bounds.
    pub update_rectangles: Vec<ExclusiveRectangle>,
}

/// Per-axis cap on surface dimensions, in pixels.
///
/// Per MS-RDPEGFX 2.2.2.14 RDPGFX_RESET_GRAPHICS_PDU, the normative maximum
/// allowed width and height are 32766 pixels. We round up to 32768 so that
/// the cap accepts every spec-conformant surface while bounding the
/// per-surface tile-grid allocation: at the cap the backing
/// `Vec<Option<Box<TileState>>>` is 512 * 512 = 262144 slots * 8 bytes per
/// slot = 2 MiB of pointer storage per surface before any tile is populated.
pub const MAX_SURFACE_DIM: u16 = 32768;

/// Maximum aggregate rectangle visits while clipping one progressive bitmap payload.
///
/// `Region::union_rectangle` scans the normalized rectangle list, and each
/// tile intersection scans that list again. Charging both operations bounds
/// server-controlled CPU and allocation amplification without rejecting a
/// large `numRects` solely because many rectangles collapse to a simple region.
const MAX_REGION_CLIPPING_WORK: usize = 1 << 20;

/// Error type for progressive decoding operations.
#[derive(Debug)]
pub enum ProgressiveDecodeError {
    /// PDU parsing failed.
    Pdu(ironrdp_core::DecodeError),
    /// RLGR decode failed within a tile.
    Rlgr(RlgrError),
    /// SRL decode failed within an upgrade tile.
    Srl(SrlError),
    /// The progressive stream is missing a required block.
    MissingBlock(&'static str),
    /// Tile coordinates are out of bounds for the surface.
    TileOutOfBounds { x_idx: u16, y_idx: u16 },
    /// Region references a quant index beyond the table.
    InvalidQuantIndex { index: usize, table_len: usize },
    /// A difference tile has no previously decoded state to use as its reference.
    MissingTileReference { x_idx: u16, y_idx: u16 },
    /// Surface dimensions exceed [`MAX_SURFACE_DIM`] per axis.
    SurfaceTooLarge { width: u16, height: u16 },
}

impl core::fmt::Display for ProgressiveDecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Pdu(e) => write!(f, "progressive PDU decode: {e}"),
            Self::Rlgr(e) => write!(f, "progressive RLGR decode: {e}"),
            Self::Srl(e) => write!(f, "progressive srl decode: {e}"),
            Self::MissingBlock(name) => write!(f, "progressive stream missing {name} block"),
            Self::TileOutOfBounds { x_idx, y_idx } => {
                write!(f, "tile ({x_idx}, {y_idx}) out of surface bounds")
            }
            Self::InvalidQuantIndex { index, table_len } => {
                write!(f, "quant index {index} exceeds table length {table_len}")
            }
            Self::MissingTileReference { x_idx, y_idx } => {
                write!(f, "difference tile ({x_idx}, {y_idx}) has no retained reference")
            }
            Self::SurfaceTooLarge { width, height } => {
                write!(
                    f,
                    "surface dimensions {width}x{height} exceed per-axis cap of {MAX_SURFACE_DIM} \
                     (MS-RDPEGFX 2.2.2.14 normative ceiling: 32766)"
                )
            }
        }
    }
}

impl From<ironrdp_core::DecodeError> for ProgressiveDecodeError {
    fn from(e: ironrdp_core::DecodeError) -> Self {
        Self::Pdu(e)
    }
}

impl From<RlgrError> for ProgressiveDecodeError {
    fn from(e: RlgrError) -> Self {
        Self::Rlgr(e)
    }
}

impl From<SrlError> for ProgressiveDecodeError {
    fn from(e: SrlError) -> Self {
        Self::Srl(e)
    }
}

fn charge_region_clipping_work(used: &mut usize, units: usize) -> Result<(), ProgressiveDecodeError> {
    match (*used).checked_add(units) {
        Some(total) if total <= MAX_REGION_CLIPPING_WORK => {
            *used = total;
            Ok(())
        }
        _ => Err(ProgressiveDecodeError::Pdu(invalid_field_err!(
            "rects",
            "progressive REGION clipping work limit exceeded"
        ))),
    }
}

/// High-level progressive bitmap decoder for EGFX WireToSurface2 processing.
///
/// Maintains progressive tile state and sub-band references per surface across
/// frames. Windows moves a surface to a new codec context ID mid-session and
/// keeps refining tiles, and REGION blocks reusing tiles sent earlier in the
/// same frame, across that switch, so tile state cannot be split by codec
/// context. FreeRDP likewise keeps one progressive tile grid per surface.
/// Two surfaces never share progressive state.
/// Feed it progressive bitmap data from `WireToSurface2Pdu.bitmap_data` and get
/// back decoded RGBA tiles for compositing. Call [`Self::begin_frame`] and
/// [`Self::end_frame`] around an RDPGFX frame so REGION blocks in separate
/// bitmap payloads can share tiles.
///
/// # Usage
///
/// ```ignore
/// let mut decoder = ProgressiveDecoder::new();
///
/// // On receiving WireToSurface2Pdu:
/// let tiles = decoder.decode_bitmap(
///     pdu.surface_id,
///     pdu.codec_context_id,
///     surface_width, surface_height,
///     &pdu.bitmap_data,
/// )?;
///
/// for tile in &tiles {
///     for rectangle in &tile.update_rectangles {
///         blit_tile_region(surface, tile.x_idx, tile.y_idx, rectangle, &tile.pixels);
///     }
/// }
/// ```
pub struct ProgressiveDecoder {
    surfaces: BTreeMap<u16, SurfaceTiles>,
    references: BTreeMap<SubBandDiffingTileKey, Box<DecDwtQ>>,
    frame_tiles: BTreeMap<u16, BTreeSet<(u16, u16)>>,
    frame_active: bool,
    /// Preserves `ProgressiveDecoder`'s public `UnwindSafe` and `RefUnwindSafe` auto-traits for semver compatibility.
    /// Checked-out tile state and references are restored on unwind, so a panicking executor cannot discard retained contexts.
    executor: Option<AssertUnwindSafe<Box<dyn TileExecutor>>>,
}

impl ProgressiveDecoder {
    /// Create a new progressive decoder with no surface state.
    pub fn new() -> Self {
        Self {
            surfaces: BTreeMap::new(),
            references: BTreeMap::new(),
            frame_tiles: BTreeMap::new(),
            frame_active: false,
            executor: None,
        }
    }

    /// Create a new progressive decoder that runs the tile jobs of each REGION with `executor`.
    ///
    /// Without an executor, the decoder decodes the tile blocks in wire order on the calling thread.
    pub fn with_executor(executor: Box<dyn TileExecutor>) -> Self {
        Self {
            executor: Some(AssertUnwindSafe(executor)),
            ..Self::new()
        }
    }

    /// Start an RDPGFX frame, resetting the set of tiles available to REGION blocks.
    pub fn begin_frame(&mut self) {
        self.frame_tiles.clear();
        self.frame_active = true;
    }

    /// Finish an RDPGFX frame and discard its transient tile references.
    pub fn end_frame(&mut self) {
        self.frame_tiles.clear();
        self.frame_active = false;
    }

    /// Decode a progressive bitmap stream from WireToSurface2Pdu.
    ///
    /// Parses the progressive block stream, updates per-tile state, and
    /// returns RGBA pixel data for each tile that was updated.
    ///
    /// When a tile block fails to decode, decoding stops there:
    /// the tile blocks before it have updated the retained state, and those after it have not.
    ///
    /// With a [`TileExecutor`], the tiles of a REGION are decoded at the same time, so none can stop the others.
    /// The error returned is still that of the first failing tile block in wire order,
    /// but every other tile block of that REGION has updated the retained state,
    /// so that this state does not depend on the order the tiles were decoded in.
    /// A REGION that fails then costs at most what a valid REGION of its size costs to decode.
    ///
    /// # Arguments
    /// - `surface_id`: surface ID from the WireToSurface2Pdu
    /// - `codec_context_id`: context ID from the WireToSurface2Pdu; every context of a
    ///   surface decodes into the same tile grid, so it does not select any state
    /// - `surface_width`: surface width in pixels (for tile grid sizing)
    /// - `surface_height`: surface height in pixels
    /// - `bitmap_data`: raw progressive block stream from the PDU
    pub fn decode_bitmap(
        &mut self,
        surface_id: u16,
        _codec_context_id: u32,
        surface_width: u16,
        surface_height: u16,
        bitmap_data: &[u8],
    ) -> Result<Vec<DecodedTile>, ProgressiveDecodeError> {
        use ironrdp_pdu::codecs::rfx::progressive::{ProgressiveBlock, decode_progressive_stream};

        let blocks = decode_progressive_stream(bitmap_data)?;

        // Direct users of the decoder get one self-contained frame per call.
        // The EGFX client brackets multiple payloads with begin_frame/end_frame.
        if !self.frame_active {
            self.frame_tiles.clear();
        }

        let Self {
            surfaces,
            references,
            frame_tiles: all_frame_tiles,
            executor,
            ..
        } = self;

        // Every codec context on a surface decodes into the surface's tile grid.
        let surface = match surfaces.entry(surface_id) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(SurfaceTiles::new(surface_width, surface_height, false)?),
        };

        // If surface dimensions changed, reallocate the tile grid.
        let expected_wide = surface_width.div_ceil(TILE_DIM);
        let expected_high = surface_height.div_ceil(TILE_DIM);
        let surface_resized = surface.tiles_wide != expected_wide || surface.tiles_high != expected_high;
        if surface_resized {
            *surface = SurfaceTiles::new(surface_width, surface_height, false)?;
        }

        let frame_tiles = all_frame_tiles.entry(surface_id).or_default();
        if surface_resized {
            frame_tiles.clear();
        }

        let mut decoded_tiles = Vec::new();
        let mut region_clipping_work = 0;

        // Process REGION blocks only inside the first FRAME_BEGIN/FRAME_END
        // pair in this bitmap stream. Codec state persists across RDPGFX
        // frames, while frame_tiles persists only across payloads in one frame.
        let mut in_frame = false;
        let mut frame_ended = false;
        for block in &blocks {
            let region = match block {
                ProgressiveBlock::FrameBegin(_) if !frame_ended => {
                    in_frame = true;
                    continue;
                }
                ProgressiveBlock::FrameEnd(_) => {
                    in_frame = false;
                    frame_ended = true;
                    continue;
                }
                ProgressiveBlock::Region(r) if in_frame => r,
                _ => continue,
            };

            // Each REGION names its own DWT variant (MS-RDPEGFX 2.2.4.2.1.5).
            let use_reduce_extrapolate = region.uses_reduce_extrapolate();

            let mut region_tiles = BTreeMap::new();

            if let Some(executor) = executor.as_ref() {
                let mut first_error: Option<(usize, ProgressiveDecodeError)> = None;
                let mut job_index: BTreeMap<(u16, u16), usize> = BTreeMap::new();
                let mut checked_out = RestoreTileJobs {
                    surface,
                    references,
                    surface_id,
                    jobs: Vec::with_capacity(region.tiles.len()),
                };

                // Group the tile blocks by tile, in wire order, and move each tile's state and reference into its job.
                // INVARIANT: `job_index` maps every tile that has a job to that job, so no two jobs name the same tile.
                for (wire_order, tile_block) in region.tiles.iter().enumerate() {
                    let x_idx = tile_block.x_idx();
                    let y_idx = tile_block.y_idx();
                    let Some(tile_index) = checked_out.surface.tile_index(x_idx, y_idx) else {
                        record_first_error(
                            &mut first_error,
                            wire_order,
                            ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx },
                        );
                        continue;
                    };

                    if let Some(&idx) = job_index.get(&(x_idx, y_idx)) {
                        checked_out.jobs[idx].passes.push((wire_order, tile_block));
                    } else {
                        let tile_state = checked_out.surface.tiles[tile_index].take();
                        let reference = checked_out.references.remove(&(surface_id, x_idx, y_idx));
                        let idx = checked_out.jobs.len();
                        checked_out.jobs.push(TileJob {
                            x_idx,
                            y_idx,
                            tile_index,
                            tile_state,
                            reference,
                            passes: vec![(wire_order, tile_block)],
                            quant_vals: &region.quant_vals,
                            prog_quant_vals: &region.quant_prog_vals,
                            use_reduce_extrapolate,
                            ran: false,
                            decoded_pixels: None,
                            first_error: None,
                        });
                        job_index.insert((x_idx, y_idx), idx);
                    }
                }

                if !checked_out.jobs.is_empty() {
                    executor.run(&mut checked_out.jobs);
                }
                // Running a job again does nothing, so this runs only the jobs the executor left.
                for job in &mut checked_out.jobs {
                    job.run();
                }

                // Collect errors and decoded pixels; `RestoreTileJobs::drop` restores every tile's state and reference.
                for job in &mut checked_out.jobs {
                    if let Some((wire_order, err)) = job.first_error.take() {
                        record_first_error(&mut first_error, wire_order, err);
                    }
                    if let Some(pixels) = job.decoded_pixels.take() {
                        record_decoded_tile(frame_tiles, &mut region_tiles, job.x_idx, job.y_idx, pixels);
                    }
                }

                if let Some((_, err)) = first_error {
                    return Err(err);
                }
            } else {
                for tile_block in &region.tiles {
                    let x_idx = tile_block.x_idx();
                    let y_idx = tile_block.y_idx();
                    let tile_index = surface
                        .tile_index(x_idx, y_idx)
                        .ok_or(ProgressiveDecodeError::TileOutOfBounds { x_idx, y_idx })?;

                    // The reference is boxed, so taking it out of the map and putting it back moves a pointer.
                    let reference_key = (surface_id, x_idx, y_idx);
                    let mut reference = references.remove(&reference_key);
                    let updated = decode_tile_block(
                        &mut surface.tiles[tile_index],
                        &mut reference,
                        tile_block,
                        &region.quant_vals,
                        &region.quant_prog_vals,
                        use_reduce_extrapolate,
                    );
                    if let Some(reference) = reference {
                        references.insert(reference_key, reference);
                    }

                    if updated? && let Some(tile_state) = surface.tiles[tile_index].as_deref() {
                        let pixels = reconstruct_tile_pixels(tile_state);
                        record_decoded_tile(frame_tiles, &mut region_tiles, x_idx, y_idx, pixels);
                    }
                }
            }

            let mut clipping_region = Region::new();
            for rectangle in &region.rects {
                let left = rectangle.x.min(surface_width);
                let top = rectangle.y.min(surface_height);
                let right = rectangle.x.saturating_add(rectangle.width).min(surface_width);
                let bottom = rectangle.y.saturating_add(rectangle.height).min(surface_height);
                if left < right && top < bottom {
                    charge_region_clipping_work(
                        &mut region_clipping_work,
                        clipping_region.rectangles.len().saturating_add(1),
                    )?;
                    clipping_region.union_rectangle(InclusiveRectangle {
                        left,
                        top,
                        right: right - 1,
                        bottom: bottom - 1,
                    });
                }
            }

            // REGION rectangles may be covered by tiles sent in an earlier REGION
            // within the same frame, including one sent under another codec context,
            // so clip them against every tile this surface has received in the frame
            // rather than only the newly decoded tiles.
            charge_region_clipping_work(&mut region_clipping_work, clipping_region.rectangles.len())?;
            let clipping_runs = RectangleRuns::new(&clipping_region.rectangles);
            for &(x_idx, y_idx) in frame_tiles.iter() {
                let left = x_idx.saturating_mul(TILE_DIM);
                let top = y_idx.saturating_mul(TILE_DIM);
                let right = left.saturating_add(TILE_DIM).min(surface_width);
                let bottom = top.saturating_add(TILE_DIM).min(surface_height);
                if left >= right || top >= bottom {
                    charge_region_clipping_work(&mut region_clipping_work, 1)?;
                    continue;
                }

                let tile_rectangle = InclusiveRectangle {
                    left,
                    top,
                    right: right - 1,
                    bottom: bottom - 1,
                };
                let run = clipping_runs.run(&tile_rectangle);
                charge_region_clipping_work(&mut region_clipping_work, run.len().max(1))?;
                let update_rectangles = Region::intersect_rectangles(&clipping_region.rectangles[run], &tile_rectangle)
                    .rectangles
                    .into_iter()
                    .map(|rectangle| ExclusiveRectangle {
                        left: rectangle.left,
                        top: rectangle.top,
                        right: rectangle.right + 1,
                        bottom: rectangle.bottom + 1,
                    })
                    .collect::<Vec<_>>();
                if update_rectangles.is_empty() {
                    continue;
                }

                let mut tile = if let Some(tile) = region_tiles.remove(&(x_idx, y_idx)) {
                    tile
                } else {
                    let Some(tile_state) = surface.get(x_idx, y_idx) else {
                        continue;
                    };
                    decoded_tile(x_idx, y_idx, reconstruct_tile_pixels(tile_state))
                };
                tile.update_rectangles = update_rectangles;
                decoded_tiles.push(tile);
            }
        }

        if !self.frame_active {
            self.frame_tiles.clear();
        }

        Ok(decoded_tiles)
    }

    /// Handle RDPGFX_DELETE_ENCODING_CONTEXT for a codec context.
    ///
    /// A progressive tile context belongs to a surface tile and can be shared by
    /// several codec contexts ([MS-RDPEGFX] 3.3.1.2). Windows deletes the previous
    /// context after it has opened the next one, which keeps refining the same
    /// tiles, so tile state stays with the surface.
    pub fn delete_context(&mut self, _surface_id: u16, _codec_context_id: u32) {}

    /// Delete the progressive state of a surface.
    ///
    /// Call this when discarding a surface so a subsequent surface with the
    /// same ID cannot inherit stale Progressive tile state.
    pub fn delete_surface(&mut self, surface_id: u16) {
        self.surfaces.remove(&surface_id);
        self.references
            .retain(|(reference_surface_id, _, _), _| *reference_surface_id != surface_id);
        self.frame_tiles.remove(&surface_id);
    }

    /// Reset tile state while retaining surface sub-band references and executor.
    pub fn reset(&mut self) {
        self.surfaces.clear();
        self.frame_tiles.clear();
        self.frame_active = false;
    }

    /// Discard all surface tile state and sub-band references while preserving the executor.
    pub fn clear(&mut self) {
        self.reset();
        self.references.clear();
    }
}

/// Restores checked-out tile state and sub-band references if [`TileExecutor::run`] unwinds.
struct RestoreTileJobs<'a, 'b> {
    surface: &'a mut SurfaceTiles,
    references: &'a mut BTreeMap<SubBandDiffingTileKey, Box<DecDwtQ>>,
    surface_id: u16,
    jobs: Vec<TileJob<'b>>,
}

impl Drop for RestoreTileJobs<'_, '_> {
    fn drop(&mut self) {
        for job in self.jobs.drain(..) {
            if let Some(tile_state) = job.tile_state {
                self.surface.tiles[job.tile_index] = Some(tile_state);
            }
            if let Some(reference) = job.reference {
                self.references
                    .insert((self.surface_id, job.x_idx, job.y_idx), reference);
            }
        }
    }
}

fn reconstruct_tile_pixels(tile_state: &TileState) -> Vec<u8> {
    let mut pixels = vec![0u8; usize::from(TILE_DIM) * usize::from(TILE_DIM) * TILE_BYTES_PER_PIXEL];
    tile_state.reconstruct_to_rgba(&mut pixels);
    pixels
}

fn decoded_tile(x_idx: u16, y_idx: u16, pixels: Vec<u8>) -> DecodedTile {
    DecodedTile {
        x_idx,
        y_idx,
        pixels,
        update_rectangles: Vec::new(),
    }
}

fn record_decoded_tile(
    frame_tiles: &mut BTreeSet<(u16, u16)>,
    region_tiles: &mut BTreeMap<(u16, u16), DecodedTile>,
    x_idx: u16,
    y_idx: u16,
    pixels: Vec<u8>,
) {
    let key = (x_idx, y_idx);
    frame_tiles.insert(key);
    region_tiles.insert(key, decoded_tile(x_idx, y_idx, pixels));
}

/// Keep in `first_error` the error of the tile block with the lowest position in its REGION.
fn record_first_error(
    first_error: &mut Option<(usize, ProgressiveDecodeError)>,
    wire_order: usize,
    err: ProgressiveDecodeError,
) {
    if first_error
        .as_ref()
        .is_none_or(|(existing_order, _)| wire_order < *existing_order)
    {
        *first_error = Some((wire_order, err));
    }
}

/// Resolve the progressive quantization values a tile's `quality` byte selects.
///
/// Per [MS-RDPEGFX] 2.2.4.2.1.5.2 `quality` indexes the REGION's `quantProgVals`, except for
/// the reserved value 0xFF, which selects full quality instead of indexing. Windows servers
/// send 0xFF with an empty table, so treating it as an index rejects every tile they encode.
fn progressive_quant_for(
    quality: u8,
    prog_quant_vals: &[ProgressiveCodecQuant],
) -> Result<ProgressiveCodecQuant, ProgressiveDecodeError> {
    const FULL_QUALITY: u8 = 0xFF;

    if quality == FULL_QUALITY {
        return Ok(ProgressiveCodecQuant {
            quality,
            y_quant: ComponentCodecQuant::LOSSLESS,
            cb_quant: ComponentCodecQuant::LOSSLESS,
            cr_quant: ComponentCodecQuant::LOSSLESS,
        });
    }

    prog_quant_vals
        .get(usize::from(quality))
        .copied()
        .ok_or(ProgressiveDecodeError::InvalidQuantIndex {
            index: usize::from(quality),
            table_len: prog_quant_vals.len(),
        })
}

/// Runs the tile jobs of one REGION, so that a caller can decode tiles on several threads.
///
/// A payload that decodes gives the same tiles and leaves the same state with any executor as with none.
/// [`ProgressiveDecoder::decode_bitmap`] describes what a payload that fails to decode leaves.
pub trait TileExecutor: Send + Sync {
    /// Call [`TileJob::run`] on every job of `jobs` before returning.
    ///
    /// Each job owns the state of a distinct tile, so the jobs may run in any order and at the same time.
    /// The decoder runs on the calling thread any job left unrun, so skipping a job costs time and nothing else.
    /// If `run` panics, the decoder restores every checked-out tile state and sub-band reference before the unwind leaves [`ProgressiveDecoder::decode_bitmap`].
    fn run(&self, jobs: &mut [TileJob<'_>]);
}

/// A tile block and its position among the tile blocks of its REGION.
type TilePass<'a> = (usize, &'a ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile<'a>);

/// One tile's decode and RGBA reconstruction work within a progressive REGION.
///
/// A job owns the tile's retained [`TileState`] and sub-band reference while [`TileExecutor::run`] runs.
/// INVARIANT: no two jobs given to one [`TileExecutor::run`] call name the same tile.
pub struct TileJob<'a> {
    x_idx: u16,
    y_idx: u16,
    /// Index of the tile in [`SurfaceTiles::tiles`].
    tile_index: usize,
    tile_state: Option<Box<TileState>>,
    reference: Option<Box<DecDwtQ>>,
    /// The tile blocks of the REGION that name this tile, in wire order.
    passes: Vec<TilePass<'a>>,
    quant_vals: &'a [ComponentCodecQuant],
    prog_quant_vals: &'a [ProgressiveCodecQuant],
    use_reduce_extrapolate: bool,
    /// Whether [`Self::run`] was called.
    ran: bool,
    /// The tile's pixels after its last pass, when a pass changed them.
    decoded_pixels: Option<Vec<u8>>,
    /// The error of a failed pass, with the position of its tile block in the REGION.
    ///
    /// INVARIANT: no failed pass of this job has a lower position.
    first_error: Option<(usize, ProgressiveDecodeError)>,
}

impl TileJob<'_> {
    /// Decode every pass queued for this tile in wire order and reconstruct its RGBA pixels.
    ///
    /// Calling this more than once on the same job is a no-op.
    pub fn run(&mut self) {
        if self.ran {
            return;
        }
        self.ran = true;

        let mut produced_pixels = false;

        // A failed pass does not stop the later passes, just as it does not stop the jobs of other tiles.
        for &(wire_order, tile_block) in &self.passes {
            match decode_tile_block(
                &mut self.tile_state,
                &mut self.reference,
                tile_block,
                self.quant_vals,
                self.prog_quant_vals,
                self.use_reduce_extrapolate,
            ) {
                Ok(updated) => {
                    if updated {
                        produced_pixels = true;
                    }
                }
                Err(err) => record_first_error(&mut self.first_error, wire_order, err),
            }
        }

        if produced_pixels && let Some(tile_state) = self.tile_state.as_deref() {
            self.decoded_pixels = Some(reconstruct_tile_pixels(tile_state));
        }
    }
}

fn update_reference(reference: &mut Option<Box<DecDwtQ>>, tile_state: &TileState) {
    let reference = reference.get_or_insert_with(|| Box::new([[0; COEFFICIENTS_PER_COMPONENT]; 3]));
    for (reference, component) in reference.iter_mut().zip(&tile_state.components) {
        *reference = component.coefficients;
    }
}

/// Decode one tile block into the tile's state and sub-band reference.
///
/// Returns whether the block changed the tile's coefficients.
#[expect(
    clippy::similar_names,
    reason = "q_y/q_cb/q_cr are standard component quant index names"
)]
fn decode_tile_block(
    tile_state_slot: &mut Option<Box<TileState>>,
    reference_slot: &mut Option<Box<DecDwtQ>>,
    tile_block: &ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile<'_>,
    quant_vals: &[ComponentCodecQuant],
    prog_quant_vals: &[ProgressiveCodecQuant],
    use_reduce_extrapolate: bool,
) -> Result<bool, ProgressiveDecodeError> {
    use ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile;

    let (x_idx, y_idx, flags, quant_idx, data, quality) = match tile_block {
        ProgressiveTile::Simple(tile) => (
            tile.x_idx,
            tile.y_idx,
            tile.flags,
            [tile.quant_idx_y, tile.quant_idx_cb, tile.quant_idx_cr],
            [tile.y_data, tile.cb_data, tile.cr_data],
            None,
        ),
        ProgressiveTile::First(tile) => (
            tile.x_idx,
            tile.y_idx,
            tile.flags,
            [tile.quant_idx_y, tile.quant_idx_cb, tile.quant_idx_cr],
            [tile.y_data, tile.cb_data, tile.cr_data],
            Some(tile.quality),
        ),
        ProgressiveTile::Upgrade(tile) => {
            let tile_state = tile_state_slot.get_or_insert_with(|| TileState::boxed(use_reduce_extrapolate));

            // If this tile hasn't had a first pass, skip the upgrade
            if tile_state.pass == 0 {
                return Ok(false);
            }

            let pq = progressive_quant_for(tile.quality, prog_quant_vals)?;

            tile_state.decode_upgrade(
                [tile.y_srl_data, tile.cb_srl_data, tile.cr_srl_data],
                [tile.y_raw_data, tile.cb_raw_data, tile.cr_raw_data],
                [pq.y_quant, pq.cb_quant, pq.cr_quant],
                tile.quality,
            )?;
            update_reference(reference_slot, tile_state);
            return Ok(true);
        }
    };

    let is_difference = flags & TILE_FLAG_DIFFERENCE != 0;
    let reference = if is_difference {
        Some(
            reference_slot
                .as_deref()
                .ok_or(ProgressiveDecodeError::MissingTileReference { x_idx, y_idx })?,
        )
    } else {
        None
    };
    let tile_state = tile_state_slot.get_or_insert_with(|| TileState::boxed(use_reduce_extrapolate));

    let [q_y, q_cb, q_cr] = quant_idx.map(usize::from);
    if !(q_y < quant_vals.len() && q_cb < quant_vals.len() && q_cr < quant_vals.len()) {
        return Err(ProgressiveDecodeError::InvalidQuantIndex {
            index: q_y.max(q_cb).max(q_cr),
            table_len: quant_vals.len(),
        });
    }

    let (prog_quants, effective_quality) = match quality {
        // TILE_SIMPLE uses lossless progressive quant (no progressive refinement).
        None => ([ComponentCodecQuant::LOSSLESS; 3], 0xFF),
        Some(q) => {
            let pq = progressive_quant_for(q, prog_quant_vals)?;
            ([pq.y_quant, pq.cb_quant, pq.cr_quant], q)
        }
    };

    tile_state.decode_first_with_difference(
        data,
        [&quant_vals[q_y], &quant_vals[q_cb], &quant_vals[q_cr]],
        prog_quants,
        reference,
        FirstPassOptions {
            quant_idx,
            quality: effective_quality,
            use_reduce_extrapolate,
        },
    )?;
    update_reference(reference_slot, tile_state);
    Ok(true)
}

impl Default for ProgressiveDecoder {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
mod tests {
    use super::*;

    /// The coefficients of a tile's three components.
    fn coefficients_of(tile: &TileState) -> DecDwtQ {
        tile.components.each_ref().map(|component| *component.coefficients())
    }

    fn minimal_progressive_stream(include_context: bool) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        use ironrdp_pdu::codecs::rfx::progressive::{
            ProgressiveBlock, ProgressiveContextPdu, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu,
            ProgressiveRegion, ProgressiveSyncPdu, encode_progressive_stream,
        };

        let region = ProgressiveRegion {
            tile_size: 0x40,
            rects: vec![RfxRectangle {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            }],
            quant_vals: vec![],
            quant_prog_vals: vec![],
            flags: 0,
            tiles: vec![],
        };
        let mut blocks = vec![ProgressiveBlock::Sync(ProgressiveSyncPdu)];
        if include_context {
            blocks.push(ProgressiveBlock::Context(ProgressiveContextPdu {
                context_id: 0,
                tile_size: 0x0040,
                flags: 0,
            }));
        }
        blocks.extend([
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: 0,
                region_count: 1,
            }),
            ProgressiveBlock::Region(region),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ]);

        encode_progressive_stream(&blocks).unwrap()
    }

    #[test]
    fn surface_tiles_rejects_over_cap_dimensions() {
        // At-cap accepted on both axes
        assert!(SurfaceTiles::new(MAX_SURFACE_DIM, MAX_SURFACE_DIM, false).is_ok());

        // One axis over the cap is rejected with SurfaceTooLarge carrying both inputs
        let over_w = MAX_SURFACE_DIM.checked_add(1).unwrap();
        match SurfaceTiles::new(over_w, 1024, false) {
            Err(ProgressiveDecodeError::SurfaceTooLarge { width, height }) => {
                assert_eq!(width, over_w);
                assert_eq!(height, 1024);
            }
            Err(other) => panic!("expected SurfaceTooLarge, got Err({other})"),
            Ok(_) => panic!("expected SurfaceTooLarge, got Ok"),
        }

        match SurfaceTiles::new(1024, over_w, false) {
            Err(ProgressiveDecodeError::SurfaceTooLarge { width, height }) => {
                assert_eq!(width, 1024);
                assert_eq!(height, over_w);
            }
            Err(other) => panic!("expected SurfaceTooLarge, got Err({other})"),
            Ok(_) => panic!("expected SurfaceTooLarge, got Ok"),
        }
    }

    #[test]
    fn standard_band_layout_totals_4096() {
        let bands = standard_band_layout();
        let total: usize = bands.iter().map(|b| b.count()).sum();
        assert_eq!(total, 4096);
    }

    #[test]
    fn standard_band_offsets() {
        let bands = standard_band_layout();
        assert_eq!(bands[0].offset, 0);
        assert_eq!(bands[1].offset, 1024);
        assert_eq!(bands[2].offset, 2048);
        assert_eq!(bands[3].offset, 3072);
        assert_eq!(bands[4].offset, 3328);
        assert_eq!(bands[5].offset, 3584);
        assert_eq!(bands[6].offset, 3840);
        assert_eq!(bands[7].offset, 3904);
        assert_eq!(bands[8].offset, 3968);
        assert_eq!(bands[9].offset, 4032);
    }

    #[test]
    fn a_first_pass_scales_each_band_by_its_bit_position_and_captures_the_signs() {
        // oracle: spec MS-RDPEGFX §3.3.8.2.1.1 (DecDwtQ is the wire value times two to the BitPos of its band, after the
        // differences in LL3 are summed up)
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
            let bands = get_band_layout(use_reduce_extrapolate);
            for (band, shift) in bands[..9].iter().zip(1..) {
                let last = band.offset + band.count() - 1;
                (wire[band.offset], expected[band.offset]) = (5, 5 << shift);
                (wire[last], expected[last]) = (-7, -7 << shift);
            }
            // 32 << 10 is one past the largest i16.
            let ll3 = bands[9].offset;
            wire[ll3..ll3 + 5].copy_from_slice(&[3, 0, -4, 1, 32]);
            expected[ll3..ll3 + 4].copy_from_slice(&[3 << 10, 3 << 10, -1 << 10, 0]);
            expected[ll3 + 4..].fill(i16::MAX);

            let mut encoded = vec![0; 1 << 15];
            let len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &wire, &mut encoded).unwrap();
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
                assert_eq!(component.sign(), expected.map(|value| value.signum() as i8));
            }
        }
    }

    // oracle: reference the reconstruction of the same tile with every coefficient treated as a nonzero one
    #[test]
    fn leaving_zeros_out_of_the_reconstruction_does_not_change_the_pixels() {
        let mut state = 0x9E37_79B9u32;
        let mut next = move |bound: u32| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 3) % bound
        };

        for round in 0..60 {
            let mut tile = TileState::new();
            let nonzero = [0, 1, 5, 60, 700, 6000][next(6) as usize];
            let magnitude = [2, 40, 32767][next(3) as usize];
            let streams: [Vec<u8>; 3] = core::array::from_fn(|_| {
                let mut wire = [0i16; COEFFICIENTS_PER_COMPONENT];
                for _ in 0..nonzero {
                    let value = next(2 * magnitude + 1) as i32 - magnitude as i32;
                    wire[next(4096) as usize] = value as i16;
                }
                let mut encoded = vec![0; 1 << 16];
                let len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &wire, &mut encoded).unwrap();
                encoded.truncate(len);
                encoded
            });
            let mut factors = || {
                let mut factor = || next(16) as u8;
                ComponentCodecQuant {
                    ll3: factor(),
                    hl3: factor(),
                    lh3: factor(),
                    hh3: factor(),
                    hl2: factor(),
                    lh2: factor(),
                    hh2: factor(),
                    hl1: factor(),
                    lh1: factor(),
                    hh1: factor(),
                }
            };
            let base_quant = factors();
            tile.decode_first(
                [&streams[0], &streams[1], &streams[2]],
                [&base_quant; 3],
                [ComponentCodecQuant::LOSSLESS; 3],
                [0; 3],
                0,
                round % 3 != 0,
            )
            .unwrap();
            let mut pixels = vec![0; 64 * 64 * 4];
            tile.reconstruct_to_rgba(&mut pixels);

            for component in &mut tile.components {
                component.coefficients_mut();
            }
            let mut expected = vec![0; 64 * 64 * 4];
            tile.reconstruct_to_rgba(&mut expected);
            assert!(pixels == expected, "round {round}");
        }
    }

    #[test]
    fn clamp_i16_limits() {
        assert_eq!(clamp_i16(40000), i16::MAX);
        assert_eq!(clamp_i16(-40000), i16::MIN);
        assert_eq!(clamp_i16(100), 100);
        assert_eq!(clamp_i16(-100), -100);
    }

    #[test]
    fn ll3_offsets_correct() {
        assert_eq!(ll3_offset(false), 4032);
        assert_eq!(ll3_offset(true), 4015);
    }

    #[test]
    fn upgrade_pass_zero_das_becomes_nonzero() {
        let mut coefficients = vec![0i16; 4096];
        let mut sign = vec![SIGN_POSITIVE; 4096];
        sign[0] = SIGN_ZERO;

        // Set up SRL data that produces a non-zero value for the first position
        // For band 0 (HL1), with num_bits=2, SRL should produce some values
        let prev_prog_quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 4,
            lh1: 0,
            hh1: 0,
        };
        let curr_prog_quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 2,
            lh1: 0,
            hh1: 0,
        };

        // Zero run 0 (10), positive sign (0), magnitude 1 (1), then a
        // trailing zero byte.
        let srl_data = vec![0b1001_0000, 0x00];
        let raw_data = vec![];

        decode_upgrade_pass(
            &srl_data,
            &raw_data,
            &prev_prog_quant,
            &curr_prog_quant,
            false,
            &mut coefficients,
            &mut sign,
        )
        .unwrap();

        assert_eq!(coefficients[0], 4);
        assert_eq!(sign[0], SIGN_POSITIVE);
    }

    #[test]
    fn upgrade_pass_preserves_component_streams_across_bands() {
        // MS-RDPEGFX 4.1.2.1.2 treats SRL entries in different bands as
        // consecutive. A component also has one raw bit stream for the upgrade.
        let mut coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [SIGN_POSITIVE; COEFFICIENTS_PER_COMPONENT];
        sign[0] = SIGN_ZERO;
        sign[1024] = SIGN_ZERO;

        let mut prev_prog_quant = ComponentCodecQuant::LOSSLESS;
        prev_prog_quant.hl1 = 1;
        prev_prog_quant.lh1 = 1;

        // The bits encode +1 in HL1 followed by -1 in LH1. The raw stream
        // provides one bit for HL1 and then runs out before LH1.
        decode_upgrade_pass(
            &[0b1001_1000, 0x00],
            &[0b1000_0000],
            &prev_prog_quant,
            &ComponentCodecQuant::LOSSLESS,
            false,
            &mut coefficients,
            &mut sign,
        )
        .unwrap();

        assert_eq!(coefficients[0], 1);
        assert_eq!(coefficients[1024], -1);
        assert_eq!(coefficients[1], 1);
        assert_eq!(coefficients[1025], 0);
    }

    #[test]
    fn upgrade_pass_rejects_an_srl_width_over_15_bits() {
        let mut coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [SIGN_POSITIVE; COEFFICIENTS_PER_COMPONENT];
        sign[0] = SIGN_ZERO;

        let mut prev_prog_quant = ComponentCodecQuant::LOSSLESS;
        prev_prog_quant.hl1 = 16;

        assert_eq!(
            decode_upgrade_pass(
                &[0x80, 0x00],
                &[],
                &prev_prog_quant,
                &ComponentCodecQuant::LOSSLESS,
                false,
                &mut coefficients,
                &mut sign,
            ),
            Err(SrlError::InvalidBitCount(16))
        );
    }

    #[test]
    fn tile_upgrade_keeps_all_components_on_srl_error() {
        // Y decodes and changes a coefficient; Cb's SRL width is invalid, so
        // the tile must keep none of Y's change either.
        let mut tile = TileState::new();
        let mut y_quant = ComponentCodecQuant::LOSSLESS;
        y_quant.hl1 = 4;
        let mut cb_quant = ComponentCodecQuant::LOSSLESS;
        cb_quant.hl1 = 16;
        let prog_quant = [y_quant, cb_quant, y_quant];
        tile.prog_quant = prog_quant;
        tile.pass = 1;
        tile.quality = 50;

        let components = tile.components.clone();

        assert_eq!(
            tile.decode_upgrade(
                [&[0x90, 0x00], &[0x80, 0x00], &[]],
                [&[], &[], &[]],
                [ComponentCodecQuant::LOSSLESS; 3],
                75,
            ),
            Err(SrlError::InvalidBitCount(16))
        );

        assert_eq!(tile.components, components);
        assert_eq!(tile.prog_quant, prog_quant);
        assert_eq!(tile.pass, 1);
        assert_eq!(tile.quality, 50);
    }

    #[test]
    fn tile_state_default_is_zeroed() {
        let tile = TileState::new();
        assert_eq!(tile.pass, 0);
        assert_eq!(tile.quality, 0);
        assert!(!tile.use_reduce_extrapolate);
        assert!(tile.components[0].coefficients().iter().all(|&v| v == 0));
        assert!(tile.components[0].sign().iter().all(|&v| v == 0));
    }

    #[test]
    fn surface_tiles_dimensions() {
        let surface = SurfaceTiles::new(1920, 1080, true).unwrap();
        assert_eq!(surface.tiles_wide, 30);
        assert_eq!(surface.tiles_high, 17);
        assert!(surface.use_reduce_extrapolate);
    }

    #[test]
    fn surface_tiles_exact_multiple() {
        // 1280 / 64 = 20, 768 / 64 = 12 (exact, no rounding)
        let surface = SurfaceTiles::new(1280, 768, false).unwrap();
        assert_eq!(surface.tiles_wide, 20);
        assert_eq!(surface.tiles_high, 12);
    }

    #[test]
    fn surface_tiles_lazy_allocation() {
        let mut surface = SurfaceTiles::new(128, 128, false).unwrap();
        // No tiles allocated yet
        assert!(surface.get(0, 0).is_none());

        // Access creates tile
        let tile = surface.get_or_create(0, 0).unwrap();
        assert_eq!(tile.pass, 0);
        assert!(!tile.use_reduce_extrapolate);

        // Now it exists
        assert!(surface.get(0, 0).is_some());

        // Out of bounds returns None
        assert!(surface.get_or_create(2, 2).is_none());
    }

    #[test]
    fn surface_tiles_reset() {
        let mut surface = SurfaceTiles::new(128, 128, false).unwrap();
        surface.get_or_create(0, 0);
        assert!(surface.get(0, 0).is_some());

        surface.reset();
        assert!(surface.get(0, 0).is_none());
    }

    #[test]
    fn decoder_new_is_empty() {
        let decoder = ProgressiveDecoder::new();
        assert!(decoder.surfaces.is_empty());
    }

    #[test]
    fn decoder_delete_nonexistent_context() {
        let mut decoder = ProgressiveDecoder::new();
        // Should not panic on non-existent context
        decoder.delete_context(1, 42);
    }

    // oracle: regression #1698
    #[test]
    fn decoder_reset_clears_tile_state_but_preserves_sub_band_references() {
        let mut decoder = ProgressiveDecoder::new();

        let result = decoder.decode_bitmap(1, 1, 64, 64, &simple_tile_stream(0, [64, -16, 24], true));
        assert!(result.is_ok());
        assert_eq!(decoder.surfaces.len(), 1);
        assert_eq!(decoder.references.len(), 1);
        let reference = **decoder
            .references
            .get(&(1, 0, 0))
            .expect("original tile reference should be retained");

        decoder.reset();
        assert!(decoder.surfaces.is_empty());
        assert_eq!(decoder.references.get(&(1, 0, 0)).map(Box::as_ref), Some(&reference));

        assert!(
            decoder
                .decode_bitmap(
                    1,
                    2,
                    64,
                    64,
                    &simple_tile_stream(TILE_FLAG_DIFFERENCE, [7, -3, 5], true),
                )
                .is_ok(),
            "a new codec context should use the retained surface reference"
        );
    }

    #[test]
    fn decoder_tile_state_is_scoped_by_surface() {
        let mut decoder = ProgressiveDecoder::new();

        let stream = minimal_progressive_stream(true);
        assert!(decoder.decode_bitmap(1, 0, 640, 480, &stream).is_ok());
        assert!(decoder.decode_bitmap(1, 1, 640, 480, &stream).is_ok());
        assert!(decoder.decode_bitmap(2, 0, 800, 600, &stream).is_ok());
        assert_eq!(decoder.surfaces.len(), 2);

        decoder.delete_context(1, 0);
        assert_eq!(decoder.surfaces.len(), 2);

        decoder.delete_surface(1);
        assert_eq!(decoder.surfaces.len(), 1);
        assert!(decoder.surfaces.contains_key(&2));
    }

    #[test]
    fn decoder_does_not_require_a_context_block() {
        // MS-RDPEGFX 2.2.4.2.1.4 makes RFX_PROGRESSIVE_CONTEXT optional.
        let mut decoder = ProgressiveDecoder::new();

        assert!(
            decoder
                .decode_bitmap(1, 0, 640, 480, &minimal_progressive_stream(false))
                .is_ok()
        );
    }

    fn rect(x: u16, y: u16, width: u16, height: u16) -> ironrdp_pdu::codecs::rfx::RfxRectangle {
        ironrdp_pdu::codecs::rfx::RfxRectangle { x, y, width, height }
    }

    /// A progressive stream with one REGION of the given rectangles and no tiles.
    fn stream_with_rects(rects: Vec<ironrdp_pdu::codecs::rfx::RfxRectangle>) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::progressive::{
            ProgressiveBlock, ProgressiveContextPdu, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu,
            ProgressiveRegion, ProgressiveSyncPdu, encode_progressive_stream,
        };

        encode_progressive_stream(&[
            ProgressiveBlock::Sync(ProgressiveSyncPdu),
            ProgressiveBlock::Context(ProgressiveContextPdu {
                context_id: 0,
                tile_size: 0x0040,
                flags: 0,
            }),
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: 0,
                region_count: 1,
            }),
            ProgressiveBlock::Region(ProgressiveRegion {
                tile_size: 0x40,
                rects,
                quant_vals: vec![],
                quant_prog_vals: vec![],
                flags: 0,
                tiles: vec![],
            }),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ])
        .unwrap()
    }

    // oracle: mutant region building or tile clipping not charged to the budget, or the budget charged per rectangle
    #[test]
    fn decoder_bounds_region_clipping_work() {
        // Each disjoint rectangle grows the normalized Region by one entry.
        // 1,500 such inserts exceed the aggregate scan budget long before the
        // wire-format u16 rectangle count could drive quadratic work unchecked.
        const RECT_COUNT: u16 = 1_500;
        let fragmented = (0..RECT_COUNT).map(|x| rect(x.saturating_mul(3), 0, 2, 2)).collect();
        let mut decoder = ProgressiveDecoder::new();
        let error = match decoder.decode_bitmap(1, 1, 8192, 64, &stream_with_rects(fragmented)) {
            Err(error) => error,
            Ok(_) => panic!("fragmented clipping region must exhaust the work budget"),
        };
        assert!(error.to_string().contains("clipping work limit exceeded"));

        // The limit tracks actual normalized-region work rather than rejecting
        // the same numRects when all rectangles collapse to one simple region.
        let collapsed = vec![rect(0, 0, 2, 2); usize::from(RECT_COUNT)];
        assert!(
            ProgressiveDecoder::new()
                .decode_bitmap(1, 1, 4096, 64, &stream_with_rects(collapsed))
                .is_ok()
        );

        // Intersecting a moderately fragmented region with an attacker-sized
        // accumulated tile set is charged to the same per-payload budget.
        // The rectangles span every row, so each tile is intersected with all of them.
        let rects = (0..100u16).map(|x| rect(x.saturating_mul(3), 0, 2, 8192)).collect();
        let frame_tiles = (0..11_000u16).map(|index| (index % 128, index / 128)).collect();
        let mut decoder = ProgressiveDecoder::new();
        decoder.begin_frame();
        decoder.frame_tiles.insert(1, frame_tiles);
        let error = match decoder.decode_bitmap(1, 1, 8192, 8192, &stream_with_rects(rects)) {
            Err(error) => error,
            Ok(_) => panic!("tile intersections must share the clipping work budget"),
        };
        assert!(error.to_string().contains("clipping work limit exceeded"));
    }

    // oracle: regression #2547
    #[test]
    fn decoder_clips_frame_tiles_against_the_rectangles_of_their_rows() {
        // A REGION spread over a 4400x2600 surface, as Windows sends it while a video plays:
        // 18 disjoint rectangles in each of the 41 tile rows.
        let rects = (0..41u16)
            .flat_map(|row| (0..18u16).map(move |column| rect(column * 240, row * 64, 16, 16)))
            .collect();
        // Tiles received from earlier payloads of the same frame.
        let frame_tiles = (0..1542u16).map(|index| (index % 69, index / 69)).collect();
        let mut decoder = ProgressiveDecoder::new();
        decoder.begin_frame();
        decoder.frame_tiles.insert(1, frame_tiles);

        let result = decoder.decode_bitmap(1, 1, 4400, 2600, &stream_with_rects(rects));

        if let Err(error) = result {
            panic!("a REGION spread over the surface must be clipped within the work budget: {error}");
        }
    }

    #[test]
    fn decoder_ignores_regions_outside_frame() {
        use ironrdp_pdu::codecs::rfx::progressive::{
            ComponentCodecQuant, ProgressiveBlock, ProgressiveContextPdu, ProgressiveFrameBeginPdu,
            ProgressiveFrameEndPdu, ProgressiveRegion, ProgressiveSyncPdu, ProgressiveTile, TileSimple,
            encode_progressive_stream,
        };

        fn invalid_region() -> ProgressiveRegion<'static> {
            ProgressiveRegion {
                tile_size: 0x40,
                rects: vec![rect(0, 0, 64, 64)],
                quant_vals: vec![ComponentCodecQuant::LOSSLESS],
                quant_prog_vals: vec![],
                flags: 0,
                tiles: vec![ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 1,
                    y_idx: 0,
                    flags: 0,
                    y_data: &[],
                    cb_data: &[],
                    cr_data: &[],
                    tail_data: &[],
                })],
            }
        }

        let context = ProgressiveBlock::Context(ProgressiveContextPdu {
            context_id: 0,
            tile_size: 0x0040,
            flags: 0,
        });
        let empty_frame_begin = ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
            frame_index: 0,
            region_count: 0,
        });

        let outside = encode_progressive_stream(&[
            ProgressiveBlock::Sync(ProgressiveSyncPdu),
            context.clone(),
            ProgressiveBlock::Region(invalid_region()),
            empty_frame_begin,
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
            ProgressiveBlock::Region(invalid_region()),
        ])
        .unwrap();

        let mut decoder = ProgressiveDecoder::new();
        let tiles = decoder.decode_bitmap(1, 10, 64, 64, &outside).unwrap();
        assert!(tiles.is_empty(), "out-of-frame regions must not produce tiles");

        // The same deliberately out-of-bounds REGION must still be decoded,
        // and fail, when it appears inside the frame.
        let inside = encode_progressive_stream(&[
            ProgressiveBlock::Sync(ProgressiveSyncPdu),
            context,
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: 0,
                region_count: 1,
            }),
            ProgressiveBlock::Region(invalid_region()),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ])
        .unwrap();
        assert!(matches!(
            decoder.decode_bitmap(1, 11, 64, 64, &inside),
            Err(ProgressiveDecodeError::TileOutOfBounds { .. })
        ));
    }

    #[test]
    fn full_quality_tiles_bypass_the_progressive_quant_table() {
        let lossless = progressive_quant_for(0xFF, &[]).expect("0xFF selects full quality");
        assert_eq!(lossless.y_quant, ComponentCodecQuant::LOSSLESS);
        assert_eq!(lossless.cb_quant, ComponentCodecQuant::LOSSLESS);
        assert_eq!(lossless.cr_quant, ComponentCodecQuant::LOSSLESS);

        // Every other value still indexes the table the REGION carried.
        assert!(matches!(
            progressive_quant_for(0, &[]),
            Err(ProgressiveDecodeError::InvalidQuantIndex { index: 0, table_len: 0 })
        ));
    }

    #[test]
    fn decoder_error_display() {
        let e = ProgressiveDecodeError::MissingBlock("SYNC");
        assert!(e.to_string().contains("SYNC"));

        let e = ProgressiveDecodeError::TileOutOfBounds { x_idx: 5, y_idx: 10 };
        assert!(e.to_string().contains("5"));
        assert!(e.to_string().contains("10"));

        let e = ProgressiveDecodeError::InvalidQuantIndex { index: 3, table_len: 2 };
        assert!(e.to_string().contains("3"));
    }

    #[test]
    fn dequantize_component_ccq_shifts_correctly() {
        let mut coefficients = vec![0i16; 4096];
        coefficients[0] = 10; // HL1 band (index 0)
        coefficients[4032] = 5; // LL3 band (index 9, standard layout)

        let quant = ComponentCodecQuant {
            ll3: 7,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 8,
            lh1: 0,
            hh1: 0,
        };

        dequantize_component_ccq(&mut coefficients, &quant, false, 0);

        // HL1: scale 2^(8 - 6) = 4 -> 10 * 4 = 40
        assert_eq!(coefficients[0], 40);
        // LL3: scale 2^(7 - 6) = 2 -> 5 * 2 = 10
        assert_eq!(coefficients[4032], 10);
    }

    // --- B10: Server encode pipeline tests ---

    #[test]
    fn rgba_to_ycbcr_pure_white() {
        let pixels = vec![255u8; 64 * 64 * 4];
        let mut y = vec![0i16; 4096];
        let mut cb = vec![0i16; 4096];
        let mut cr = vec![0i16; 4096];

        rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

        // Pure white: R=G=B=255
        // Y = (19595*255 + 38470*255 + 7471*255 + 32768) >> 16 - 128
        //   = (65536*255 + 32768) >> 16 - 128 = 255 - 128 = 127
        // Cb and Cr should be ~0 (achromatic)
        assert!((y[0] - 127).abs() <= 1, "Y for white: got {}", y[0]);
        assert!(cb[0].abs() <= 1, "Cb for white: got {}", cb[0]);
        assert!(cr[0].abs() <= 1, "Cr for white: got {}", cr[0]);
    }

    #[test]
    fn rgba_to_ycbcr_pure_black() {
        let pixels = vec![0u8; 64 * 64 * 4];
        let mut y = vec![0i16; 4096];
        let mut cb = vec![0i16; 4096];
        let mut cr = vec![0i16; 4096];

        rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

        // Pure black: Y = -128, Cb = 0, Cr = 0
        assert_eq!(y[0], -128);
        assert_eq!(cb[0], 0);
        assert_eq!(cr[0], 0);
    }

    #[test]
    fn base_quantization_handles_all_wire_factors() {
        for factor in 0..=15 {
            let input = if factor < 6 { 1 } else { 1i16 << u32::from(factor - 6) };
            let quant = ComponentCodecQuant {
                ll3: factor,
                hl3: factor,
                lh3: factor,
                hh3: factor,
                hl2: factor,
                lh2: factor,
                hh2: factor,
                hl1: factor,
                lh1: factor,
                hh1: factor,
            };
            let mut coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
            coefficients[0] = input;

            quantize_component_ccq(&mut coefficients, &quant, false);
            dequantize_component_ccq(&mut coefficients, &quant, false, 0);

            assert_eq!(coefficients[0], input, "factor {factor}");
        }
    }

    #[test]
    fn base_dequantization_rounds_fractional_scales() {
        let quant = ComponentCodecQuant {
            ll3: 5,
            hl3: 5,
            lh3: 5,
            hh3: 5,
            hl2: 5,
            lh2: 5,
            hh2: 5,
            hl1: 5,
            lh1: 5,
            hh1: 5,
        };
        let mut coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
        coefficients[0] = 7;
        coefficients[1] = -7;

        dequantize_component_ccq(&mut coefficients, &quant, false, 0);

        assert_eq!(coefficients[0], 4);
        assert_eq!(coefficients[1], -3);
    }

    #[test]
    fn progressive_state_retains_base_quantized_coefficients() {
        let base_quant = ComponentCodecQuant {
            ll3: 5,
            hl3: 5,
            lh3: 5,
            hh3: 5,
            hl2: 5,
            lh2: 5,
            hh2: 5,
            hl1: 5,
            lh1: 5,
            hh1: 5,
        };
        let prog_quant = ComponentCodecQuant {
            ll3: 1,
            hl3: 1,
            lh3: 1,
            hh3: 1,
            hl2: 1,
            lh2: 1,
            hh2: 1,
            hl1: 1,
            lh1: 1,
            hh1: 1,
        };
        let mut progressive_coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
        progressive_coefficients[0] = 7;
        progressive_coefficients[1] = -7;
        let mut encoded = [0u8; 8192];
        let encoded_len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &progressive_coefficients, &mut encoded)
            .expect("RLGR encoding should succeed");
        let mut tile = TileState::new();

        tile.decode_first(
            [&encoded[..encoded_len]; 3],
            [&base_quant; 3],
            [prog_quant; 3],
            [0; 3],
            0,
            false,
        )
        .expect("first-pass decoding should succeed");

        // MS-RDPEGFX 3.3.8.2.1.1 requires DecDwtQ to be reconstructed with
        // only the progressive factor while upgrade data is accumulated.
        assert_eq!(tile.components[0].coefficients()[0], 14);
        assert_eq!(tile.components[0].coefficients()[1], -14);

        let mut coefficients = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [SIGN_ZERO; COEFFICIENTS_PER_COMPONENT];
        decode_first_pass(
            &encoded[..encoded_len],
            &base_quant,
            &prog_quant,
            false,
            &mut coefficients,
            &mut sign,
        )
        .expect("standalone first-pass decoding should succeed");

        // The standalone path applies the base scale after progressive
        // dequantization, so the factor-5 and BitPos-1 scales cancel exactly.
        assert_eq!(coefficients[0], 7);
        assert_eq!(coefficients[1], -7);
    }

    #[test]
    #[expect(clippy::similar_names, reason = "Cb and Cr are standard YCbCr component names")]
    fn progressive_fractional_base_quantization_reconstructs_rgb() {
        let base_quant = ComponentCodecQuant {
            ll3: 5,
            hl3: 5,
            lh3: 5,
            hh3: 5,
            hl2: 5,
            lh2: 5,
            hh2: 5,
            hl1: 5,
            lh1: 5,
            hh1: 5,
        };
        let prog_quant = ComponentCodecQuant {
            ll3: 1,
            hl3: 1,
            lh3: 1,
            hh3: 1,
            hl2: 1,
            lh2: 1,
            hh2: 1,
            hl1: 1,
            lh1: 1,
            hh1: 1,
        };
        let expected = [64, 128, 192];
        let mut pixels = vec![0u8; 64 * 64 * 4];
        for pixel in pixels.chunks_exact_mut(4) {
            pixel[..3].copy_from_slice(&expected);
            pixel[3] = 0xFF;
        }

        let mut y = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut cb = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut cr = [0i16; COEFFICIENTS_PER_COMPONENT];
        rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

        let mut y_data = [0u8; 8192];
        let mut cb_data = [0u8; 8192];
        let mut cr_data = [0u8; 8192];
        let y_len = encode_first_pass(&mut y, &mut y_data, &base_quant, &prog_quant, false)
            .expect("Y first-pass encoding should succeed");
        let cb_len = encode_first_pass(&mut cb, &mut cb_data, &base_quant, &prog_quant, false)
            .expect("Cb first-pass encoding should succeed");
        let cr_len = encode_first_pass(&mut cr, &mut cr_data, &base_quant, &prog_quant, false)
            .expect("Cr first-pass encoding should succeed");

        let mut tile = TileState::new();
        tile.decode_first(
            [&y_data[..y_len], &cb_data[..cb_len], &cr_data[..cr_len]],
            [&base_quant; 3],
            [prog_quant; 3],
            [0; 3],
            0,
            false,
        )
        .expect("first-pass decoding should succeed");

        let mut actual = vec![0u8; 64 * 64 * 4];
        tile.reconstruct_to_rgba(&mut actual);

        for actual in actual.chunks_exact(4) {
            for channel in 0..3 {
                let difference = i16::from(expected[channel]) - i16::from(actual[channel]);
                assert!(difference.abs() <= 2, "expected {expected:?}, got {:?}", &actual[..3]);
            }
            assert_eq!(actual[3], 0xFF);
        }
    }

    #[test]
    fn ycbcr_to_rgb_handles_full_i16_range() {
        // oracle: spec MS-RDPRFX §3.1.8.2.5 (Figure 15, on samples in 12.4 fixed point).
        //
        // These products overflow i32: `cr * 91881` for |cr| > 23372,
        // `cb * 116130` for |cb| > 18492, and the `cb`/`cr` sum.
        // A sample is 16 times its level, so green is Y / 16 + 128 - (0.343730 * Cb + 0.714401 * Cr) / 16, which is
        // inside the range when all three samples are equal: -1920 + 2167.1, 2175.9 - 2167.0, -1122 + 1322.7 and
        // 1378 - 1322.7.
        // Red and blue clamp to 0 or 255 in the last four rows, and no green is closer than 0.1 of a level to a
        // rounding tie, so rounding to the nearest level gives these values whichever way a tie breaks.
        let cases: [(i16, i16, i16, [u8; 3]); 10] = [
            (0, 0, 0, [128, 128, 128]),
            (0, 0, i16::MAX, [255, 0, 128]),
            (0, i16::MAX, 0, [128, 0, 255]),
            (0, i16::MAX, i16::MAX, [255, 0, 255]),
            (0, 0, i16::MIN, [0, 255, 128]),
            (0, i16::MIN, 0, [128, 255, 0]),
            (i16::MIN, i16::MIN, i16::MIN, [0, 247, 0]),
            (i16::MAX, i16::MAX, i16::MAX, [255, 9, 255]),
            (-20000, -20000, -20000, [0, 201, 0]),
            (20000, 20000, 20000, [255, 55, 255]),
        ];
        for (y, cb, cr, expected) in cases {
            assert_eq!(ycbcr_to_rgb(y, cb, cr), expected, "y={y} cb={cb} cr={cr}");
        }
    }

    // oracle: reference ycbcr_to_rgb
    #[test]
    fn samples_convert_eight_at_a_time_as_they_do_one_at_a_time() {
        let check = |y: [i16; 8], cb: [i16; 8], cr: [i16; 8]| {
            let pixels = eight_samples_to_rgba(y, cb, cr);
            for (i, pixel) in pixels.chunks_exact(4).enumerate() {
                let [r, g, b] = ycbcr_to_rgb(y[i], cb[i], cr[i]);
                assert_eq!(pixel, [r, g, b, 0xFF], "y={} cb={} cr={}", y[i], cb[i], cr[i]);
            }
        };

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
                    check([y; 8], [cb; 8], [cr; 8]);
                    // One sample outside the limits must not disturb its neighbours.
                    check(
                        [0, 1, 2, y, 4, 5, 6, 7],
                        [cb, 9, 9, 9, 9, 9, 9, 9],
                        [5, 5, 5, 5, 5, 5, 5, cr],
                    );
                }
            }
        }

        let mut state = 0x9E37_79B9u32;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as i16
        };
        for shift in [0, 2, 3, 4, 6, 8] {
            for _ in 0..20_000 {
                let [y, cb, cr] = core::array::from_fn(|_| core::array::from_fn(|_| next() >> shift));
                check(y, cb, cr);
            }
        }
    }

    #[test]
    fn progressive_q6_reconstructs_rgb_color_vectors() {
        let base_quant = ComponentCodecQuant {
            ll3: 6,
            hl3: 6,
            lh3: 6,
            hh3: 6,
            hl2: 6,
            lh2: 6,
            hh2: 6,
            hl1: 6,
            lh1: 6,
            hh1: 6,
        };

        for expected in [
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [64, 128, 192],
        ] {
            let mut pixels = vec![0u8; 64 * 64 * 4];
            for pixel in pixels.chunks_exact_mut(4) {
                pixel[..3].copy_from_slice(&expected);
                pixel[3] = 0xFF;
            }

            let mut y = [0i16; COEFFICIENTS_PER_COMPONENT];
            let mut cb = [0i16; COEFFICIENTS_PER_COMPONENT];
            let mut cr = [0i16; COEFFICIENTS_PER_COMPONENT];
            rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

            let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];
            crate::dwt::encode(&mut y, &mut temp);
            crate::dwt::encode(&mut cb, &mut temp);
            crate::dwt::encode(&mut cr, &mut temp);

            quantize_component_ccq(&mut y, &base_quant, false);
            quantize_component_ccq(&mut cb, &base_quant, false);
            quantize_component_ccq(&mut cr, &base_quant, false);
            dequantize_component_ccq(&mut y, &base_quant, false, 0);
            dequantize_component_ccq(&mut cb, &base_quant, false, 0);
            dequantize_component_ccq(&mut cr, &base_quant, false, 0);

            let mut tile = TileState::new();
            for (component, coefficients) in tile.components.iter_mut().zip([y, cb, cr]) {
                *component.coefficients_mut() = coefficients;
            }

            let mut actual = vec![0u8; 64 * 64 * 4];
            tile.reconstruct_to_rgba(&mut actual);

            for actual in actual.chunks_exact(4) {
                for channel in 0..3 {
                    let difference = i16::from(expected[channel]) - i16::from(actual[channel]);
                    assert!(difference.abs() <= 2, "expected {:?}, got {:?}", expected, &actual[..3]);
                }
                assert_eq!(actual[3], 0xFF);
            }
        }
    }

    #[test]
    fn quantize_ccq_scales_coefficients() {
        let mut coefficients = [0i16; 4096];
        coefficients[0] = 40; // HL1 band
        coefficients[4032] = 10; // LL3 band

        let quant = ComponentCodecQuant {
            ll3: 7,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 8,
            lh1: 0,
            hh1: 0,
        };

        quantize_component_ccq(&mut coefficients, &quant, false);

        // HL1: 40 / 2^(8 - 6) = 40 / 4 = 10
        assert_eq!(coefficients[0], 10);
        // LL3: 10 / 2^(7 - 6) = 10 / 2 = 5
        assert_eq!(coefficients[4032], 5);
    }

    #[test]
    fn quantize_ccq_preserves_negative_sign() {
        let mut coefficients = [0i16; 4096];
        coefficients[0] = -40; // HL1 band, negative

        let quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 8,
            lh1: 0,
            hh1: 0,
        };

        quantize_component_ccq(&mut coefficients, &quant, false);

        // -40 / 2^(8 - 6) = -40 / 4 = -10
        assert_eq!(coefficients[0], -10);
    }

    #[test]
    fn raw_bit_writer_single_byte() {
        let mut w = RawBitWriter::new();
        w.write_bits(0xA5, 8);
        assert_eq!(w.finish(), vec![0xA5]);
    }

    #[test]
    fn raw_bit_writer_partial_byte_padded() {
        let mut w = RawBitWriter::new();
        w.write_bits(0b101, 3);
        // 3 bits: 101, padded to 10100000 = 0xA0
        assert_eq!(w.finish(), vec![0xA0]);
    }

    #[test]
    fn raw_bit_writer_multi_byte() {
        let mut w = RawBitWriter::new();
        w.write_bits(0xFF, 8);
        w.write_bits(0b1010, 4);
        // First byte: 0xFF, second partial: 1010_0000 = 0xA0
        assert_eq!(w.finish(), vec![0xFF, 0xA0]);
    }

    #[test]
    fn encode_first_pass_produces_output() {
        // Flat tile: all same value, should compress well
        let mut coefficients = [100i16; 4096];
        let mut output = vec![0u8; 8192];

        let base_quant = ComponentCodecQuant::LOSSLESS;
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let result = encode_first_pass(&mut coefficients, &mut output, &base_quant, &prog_quant, false);

        assert!(result.is_ok(), "RLGR encode failed: {:?}", result.err());
        let bytes_written = result.unwrap();
        assert!(bytes_written > 0, "expected non-zero encoded output");
        assert!(bytes_written < 8192, "flat tile should compress");
    }

    #[test]
    fn encode_first_pass_reduce_extrapolate() {
        let mut coefficients = [50i16; 4096];
        let mut output = vec![0u8; 8192];

        let base_quant = ComponentCodecQuant::LOSSLESS;
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let result = encode_first_pass(
            &mut coefficients,
            &mut output,
            &base_quant,
            &prog_quant,
            true, // reduce-extrapolate mode
        );

        assert!(result.is_ok(), "RLGR encode failed: {:?}", result.err());
        assert!(result.unwrap() > 0);
    }

    #[test]
    fn encode_upgrade_pass_empty_when_no_refinement() {
        let coefficients = [0i16; 4096];
        let prev_coefficients = [0i16; 4096];
        let sign = [SIGN_ZERO; 4096];

        // Same prog_quant for prev and curr -> num_bits = 0, no refinement
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let (srl_data, raw_data) = encode_upgrade_pass(
            &coefficients,
            &prev_coefficients,
            &prog_quant,
            &prog_quant,
            &sign,
            false,
        )
        .unwrap();

        assert!(srl_data.is_empty(), "no refinement bits, SRL should be empty");
        assert!(raw_data.is_empty(), "no refinement bits, raw should be empty");
    }

    // --- B12: Integration / round-trip tests ---

    #[test]
    fn first_pass_encode_decode_round_trip_lossless() {
        // With LOSSLESS quants (all 1s), quantization is a no-op (shift by 0).
        // The only error source is DWT integer truncation (LeGall 5/3).
        //
        // decode_first_pass returns frequency-domain coefficients (post-dequant),
        // so we apply inverse DWT to get back to spatial domain for comparison.
        let original = [42i16; COEFFICIENTS_PER_COMPONENT];
        let mut encode_buf = original;
        let mut output = vec![0u8; 16384];

        let base_quant = ComponentCodecQuant::LOSSLESS;
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let bytes = encode_first_pass(&mut encode_buf, &mut output, &base_quant, &prog_quant, false).unwrap();

        let mut decoded = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [0i8; COEFFICIENTS_PER_COMPONENT];
        decode_first_pass(
            &output[..bytes],
            &base_quant,
            &prog_quant,
            false,
            &mut decoded,
            &mut sign,
        )
        .unwrap();

        // Inverse DWT to get back to spatial domain
        let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];
        crate::dwt::decode(&mut decoded, &mut temp);

        let max_err = original
            .iter()
            .zip(decoded.iter())
            .map(|(a, b)| (i32::from(*a) - i32::from(*b)).unsigned_abs())
            .max()
            .unwrap();

        assert!(max_err <= 4, "flat data round-trip max error {max_err} exceeds 4");
    }

    #[test]
    fn first_pass_encode_decode_round_trip_reduce_extrapolate() {
        let original = [42i16; COEFFICIENTS_PER_COMPONENT];
        let mut encode_buf = original;
        let mut output = vec![0u8; 16384];

        let base_quant = ComponentCodecQuant::LOSSLESS;
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let bytes = encode_first_pass(&mut encode_buf, &mut output, &base_quant, &prog_quant, true).unwrap();

        let mut decoded = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [0i8; COEFFICIENTS_PER_COMPONENT];
        decode_first_pass(
            &output[..bytes],
            &base_quant,
            &prog_quant,
            true,
            &mut decoded,
            &mut sign,
        )
        .unwrap();

        // Inverse DWT (reduce-extrapolate variant)
        let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];
        crate::dwt_extrapolate::decode(&mut decoded, &mut temp);

        let max_err = original
            .iter()
            .zip(decoded.iter())
            .map(|(a, b)| (i32::from(*a) - i32::from(*b)).unsigned_abs())
            .max()
            .unwrap();

        assert!(
            max_err <= 6,
            "reduce-extrapolate round-trip max error {max_err} exceeds 6"
        );
    }

    #[test]
    fn first_pass_encode_decode_with_quantization() {
        // Test encode/decode with realistic quantization (non-lossless).
        // Quantization introduces controlled error, so we just verify
        // the pipeline completes and the decoded output is in a sensible range.
        let mut coefficients = [42i16; COEFFICIENTS_PER_COMPONENT];
        let mut output = vec![0u8; 16384];

        let base_quant = ComponentCodecQuant {
            ll3: 6,
            hl3: 6,
            lh3: 6,
            hh3: 6,
            hl2: 7,
            lh2: 7,
            hh2: 7,
            hl1: 8,
            lh1: 8,
            hh1: 8,
        };
        let prog_quant = ComponentCodecQuant::LOSSLESS;

        let bytes = encode_first_pass(&mut coefficients, &mut output, &base_quant, &prog_quant, false).unwrap();
        assert!(bytes > 0, "should produce encoded output");

        // Quantized data should compress better than lossless
        let mut decoded = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = [0i8; COEFFICIENTS_PER_COMPONENT];
        decode_first_pass(
            &output[..bytes],
            &base_quant,
            &prog_quant,
            false,
            &mut decoded,
            &mut sign,
        )
        .unwrap();

        // Inverse DWT
        let mut temp = [0i16; COEFFICIENTS_PER_COMPONENT];
        crate::dwt::decode(&mut decoded, &mut temp);

        // With quantization, values should be approximately the original (42)
        // but with significant quantization noise. Just check within +-200.
        let mean_err: f64 = decoded
            .iter()
            .map(|v| f64::from((i32::from(*v) - 42).unsigned_abs()))
            .sum::<f64>()
            / 4096.0;

        assert!(
            mean_err < 200.0,
            "mean error {mean_err} too large for quantized flat tile"
        );
    }

    #[test]
    #[expect(clippy::similar_names, reason = "y/cb/cr are standard YCbCr component names")]
    fn rgba_ycbcr_reconstruct_round_trip() {
        // RGB -> YCbCr -> RGB. ITU-R BT.601 fixed-point round-trip carries a
        // few units of integer-rounding error per channel. We assert a bounded
        // per-channel max and verify Y/Cb/Cr stay in [-128, 127] in between.
        let mut pixels = vec![0u8; 64 * 64 * 4];
        for i in 0..64 * 64 {
            // Smooth gradient
            let row = i / 64;
            let col = i % 64;
            pixels[i * 4] = (row * 4) as u8; // R
            pixels[i * 4 + 1] = (col * 4) as u8; // G
            pixels[i * 4 + 2] = 128; // B
            pixels[i * 4 + 3] = 255; // A
        }

        let mut y = vec![0i16; 4096];
        let mut cb = vec![0i16; 4096];
        let mut cr = vec![0i16; 4096];

        rgba_to_ycbcr(&pixels, &mut y, &mut cb, &mut cr);

        // Verify Y is in expected range [-128..127] and Cb/Cr in [-128..127]
        for i in 0..4096 {
            assert!(y[i] >= -128 && y[i] <= 127, "Y[{i}] = {} out of range", y[i]);
            assert!(cb[i] >= -128 && cb[i] <= 127, "Cb[{i}] = {} out of range", cb[i]);
            assert!(cr[i] >= -128 && cr[i] <= 127, "Cr[{i}] = {} out of range", cr[i]);
        }

        // Inverse YCbCr -> RGB using the same BT.601 matrix as
        // TileState::reconstruct_to_rgba (the decode-side counterpart).
        let mut max_err = 0i32;
        for i in 0..64 * 64 {
            let y_val = i32::from(y[i]) + 128;
            let cb_val = i32::from(cb[i]);
            let cr_val = i32::from(cr[i]);

            let r_rec = (y_val + ((cr_val * 91881 + 32768) >> 16)).clamp(0, 255);
            let g_rec = (y_val - ((cb_val * 22554 + cr_val * 46802 + 32768) >> 16)).clamp(0, 255);
            let b_rec = (y_val + ((cb_val * 116130 + 32768) >> 16)).clamp(0, 255);

            let off = i * 4;
            let r_orig = i32::from(pixels[off]);
            let g_orig = i32::from(pixels[off + 1]);
            let b_orig = i32::from(pixels[off + 2]);

            max_err = max_err.max((r_rec - r_orig).abs());
            max_err = max_err.max((g_rec - g_orig).abs());
            max_err = max_err.max((b_rec - b_orig).abs());
        }
        assert!(
            max_err <= 2,
            "RGB -> YCbCr -> RGB max per-channel error {max_err} exceeds 2"
        );
    }

    #[test]
    fn upgrade_pass_encode_decode_round_trip() {
        // Two-pass refinement round-trip on the upgrade-pass wire format. Uses
        // synthetic post-DWT post-quant coefficients to isolate the upgrade-pass
        // mechanism from forward/inverse DWT and RLGR1 framing.
        //
        // The contract under test: encode_upgrade_pass(refined, prev, ...)
        // followed by decode_upgrade_pass applied to prev must not increase the
        // L1 distance to refined. The wire format is monotonic (encoder writes
        // additive magnitude deltas with DAS-determined sign per MS-RDPRFX
        // 3.1.8.1.7.2), so the post-decode distance cannot exceed pre-decode.
        let prev_prog_quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 4,
            lh1: 0,
            hh1: 0,
        };
        let curr_prog_quant = ComponentCodecQuant {
            ll3: 0,
            hl3: 0,
            lh3: 0,
            hh3: 0,
            hl2: 0,
            lh2: 0,
            hh2: 0,
            hl1: 2,
            lh1: 0,
            hh1: 0,
        };

        // Populate HL1 band (band index 0, offset 0, count 1024) with paired
        // values: prev is coarser (low 4 bits zeroed), refined adds those bits.
        let mut prev_coeffs = vec![0i16; COEFFICIENTS_PER_COMPONENT];
        let mut refined_coeffs = vec![0i16; COEFFICIENTS_PER_COMPONENT];
        let mut sign = vec![SIGN_ZERO; COEFFICIENTS_PER_COMPONENT];

        for i in 0..1024 {
            let base = ((i as i32) * 5) % 256 - 128;
            let coarse = base & !0x0F;
            let refined = base;
            prev_coeffs[i] = coarse as i16;
            refined_coeffs[i] = refined as i16;
            sign[i] = match prev_coeffs[i].cmp(&0) {
                core::cmp::Ordering::Greater => SIGN_POSITIVE,
                core::cmp::Ordering::Less => SIGN_NEGATIVE,
                core::cmp::Ordering::Equal => SIGN_ZERO,
            };
        }

        let prev_dist: u32 = prev_coeffs
            .iter()
            .zip(refined_coeffs.iter())
            .map(|(p, r)| (i32::from(*p) - i32::from(*r)).unsigned_abs())
            .sum();

        let (srl_data, raw_data) = encode_upgrade_pass(
            &refined_coeffs,
            &prev_coeffs,
            &prev_prog_quant,
            &curr_prog_quant,
            &sign,
            false,
        )
        .unwrap();

        let mut decoded = prev_coeffs.clone();
        let mut decoded_sign = sign.clone();
        decode_upgrade_pass(
            &srl_data,
            &raw_data,
            &prev_prog_quant,
            &curr_prog_quant,
            false,
            &mut decoded,
            &mut decoded_sign,
        )
        .unwrap();

        let post_dist: u32 = decoded
            .iter()
            .zip(refined_coeffs.iter())
            .map(|(d, r)| (i32::from(*d) - i32::from(*r)).unsigned_abs())
            .sum();

        // Upgrade pass must not move further from the refined target.
        assert!(
            post_dist <= prev_dist,
            "upgrade pass must not increase distance to refined: prev_dist={prev_dist} post_dist={post_dist}"
        );
    }

    #[test]
    fn quantize_dequantize_ccq_round_trip() {
        let quant = ComponentCodecQuant {
            ll3: 4,
            hl3: 4,
            lh3: 4,
            hh3: 5,
            hl2: 5,
            lh2: 5,
            hh2: 6,
            hl1: 6,
            lh1: 6,
            hh1: 7,
        };

        // Start with some known coefficient values
        let original = {
            let mut c = [0i16; COEFFICIENTS_PER_COMPONENT];
            for (i, v) in c.iter_mut().enumerate() {
                *v = ((i * 7 % 256) as i16) - 128;
            }
            c
        };

        let mut coefficients = original;

        // Quantize then dequantize
        quantize_component_ccq(&mut coefficients, &quant, false);
        dequantize_component_ccq(&mut coefficients, &quant, false, 0);

        // Quantization is lossy, but the round-trip should be in the right ballpark.
        // Error bound per coefficient: at most 2^(quant_val-1) per quantization step
        // With quant values 4-7, max error per step is 2^6 = 64
        let max_err = original
            .iter()
            .zip(coefficients.iter())
            .map(|(a, b)| (i32::from(*a) - i32::from(*b)).unsigned_abs())
            .max()
            .unwrap();

        assert!(
            max_err <= 64,
            "quantize/dequantize round-trip max error {max_err} exceeds 64"
        );
    }

    fn encode_full_quality_component(value: i16) -> Vec<u8> {
        let mut coefficients = [value; COEFFICIENTS_PER_COMPONENT];
        let mut encoded = vec![0; 8192];
        let encoded_len = encode_first_pass(
            &mut coefficients,
            &mut encoded,
            &ComponentCodecQuant::LOSSLESS,
            &ComponentCodecQuant::LOSSLESS,
            false,
        )
        .expect("full-quality component encoding should succeed");
        encoded.truncate(encoded_len);
        encoded
    }

    fn progressive_tile_stream(
        include_context: bool,
        quant_vals: Vec<ComponentCodecQuant>,
        quant_prog_vals: Vec<ProgressiveCodecQuant>,
        tile: ironrdp_pdu::codecs::rfx::progressive::ProgressiveTile<'_>,
    ) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        use ironrdp_pdu::codecs::rfx::progressive::{
            ProgressiveBlock, ProgressiveContextPdu, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu,
            ProgressiveRegion, ProgressiveSyncPdu, encode_progressive_stream,
        };

        let mut blocks = vec![ProgressiveBlock::Sync(ProgressiveSyncPdu)];
        if include_context {
            blocks.push(ProgressiveBlock::Context(ProgressiveContextPdu {
                context_id: 0,
                tile_size: 0x0040,
                flags: 0,
            }));
        }

        blocks.extend([
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: 0,
                region_count: 1,
            }),
            ProgressiveBlock::Region(ProgressiveRegion {
                tile_size: 0x40,
                rects: vec![RfxRectangle {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                }],
                quant_vals,
                quant_prog_vals,
                flags: 0,
                tiles: vec![tile],
            }),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ]);

        encode_progressive_stream(&blocks).expect("synthetic progressive stream should encode")
    }

    fn simple_tile_stream(flags: u8, components: [i16; 3], include_context: bool) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::progressive::{ProgressiveTile, TileSimple};

        let component_data = components.map(encode_full_quality_component);
        progressive_tile_stream(
            include_context,
            vec![ComponentCodecQuant::LOSSLESS],
            vec![],
            ProgressiveTile::Simple(TileSimple {
                quant_idx_y: 0,
                quant_idx_cb: 0,
                quant_idx_cr: 0,
                x_idx: 0,
                y_idx: 0,
                flags,
                y_data: &component_data[0],
                cb_data: &component_data[1],
                cr_data: &component_data[2],
                tail_data: &[],
            }),
        )
    }

    fn first_tile_stream(
        flags: u8,
        component_data: &[u8],
        base_quant: ComponentCodecQuant,
        progressive_quant: ComponentCodecQuant,
        include_context: bool,
    ) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::progressive::{ProgressiveTile, TileFirst};

        progressive_tile_stream(
            include_context,
            vec![base_quant],
            vec![ProgressiveCodecQuant {
                quality: 0,
                y_quant: progressive_quant,
                cb_quant: progressive_quant,
                cr_quant: progressive_quant,
            }],
            ProgressiveTile::First(TileFirst {
                quant_idx_y: 0,
                quant_idx_cb: 0,
                quant_idx_cr: 0,
                x_idx: 0,
                y_idx: 0,
                flags,
                quality: 0,
                y_data: component_data,
                cb_data: component_data,
                cr_data: component_data,
                tail_data: &[],
            }),
        )
    }

    fn upgrade_tile_stream(
        raw_data: &[u8],
        base_quant: ComponentCodecQuant,
        first_progressive_quant: ComponentCodecQuant,
        upgrade_progressive_quant: ComponentCodecQuant,
        include_context: bool,
    ) -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::progressive::{ProgressiveTile, TileUpgrade};

        progressive_tile_stream(
            include_context,
            vec![base_quant],
            vec![
                ProgressiveCodecQuant {
                    quality: 0,
                    y_quant: first_progressive_quant,
                    cb_quant: first_progressive_quant,
                    cr_quant: first_progressive_quant,
                },
                ProgressiveCodecQuant {
                    quality: 1,
                    y_quant: upgrade_progressive_quant,
                    cb_quant: upgrade_progressive_quant,
                    cr_quant: upgrade_progressive_quant,
                },
            ],
            ProgressiveTile::Upgrade(TileUpgrade {
                quant_idx_y: 0,
                quant_idx_cb: 0,
                quant_idx_cr: 0,
                x_idx: 0,
                y_idx: 0,
                quality: 1,
                y_srl_data: &[],
                y_raw_data: raw_data,
                cb_srl_data: &[],
                cb_raw_data: raw_data,
                cr_srl_data: &[],
                cr_raw_data: raw_data,
            }),
        )
    }

    fn decode_full_quality_components(components: [i16; 3]) -> DecDwtQ {
        let component_data = components.map(encode_full_quality_component);
        let mut state = TileState::new();
        state
            .decode_first(
                [&component_data[0], &component_data[1], &component_data[2]],
                [&ComponentCodecQuant::LOSSLESS; 3],
                [ComponentCodecQuant::LOSSLESS; 3],
                [0; 3],
                0xFF,
                false,
            )
            .expect("full-quality components should decode");
        coefficients_of(&state)
    }

    #[test]
    fn difference_tile_adds_to_its_retained_surface_reference() {
        let original_components = [64, -16, 24];
        let other_surface_components = [-48, 8, 40];
        let difference_components = [7, -3, 5];
        let mut decoder = ProgressiveDecoder::new();

        let first_pixels = decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, original_components, true))
            .expect("original tile should decode")
            .pop()
            .expect("original tile should produce an update")
            .pixels;
        let reference = coefficients_of(
            decoder
                .surfaces
                .get(&1)
                .and_then(|surface| surface.get(0, 0))
                .expect("original tile state should be retained"),
        );

        decoder
            .decode_bitmap(2, 8, 64, 64, &simple_tile_stream(0, other_surface_components, true))
            .expect("other surface tile should decode");
        let other_reference = coefficients_of(
            decoder
                .surfaces
                .get(&2)
                .and_then(|surface| surface.get(0, 0))
                .expect("other surface tile state should be retained"),
        );

        let expected_delta = decode_full_quality_components(difference_components);

        let difference_pixels = decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, difference_components, false),
            )
            .expect("difference tile should decode")
            .pop()
            .expect("difference tile should produce an update")
            .pixels;
        assert_ne!(first_pixels, difference_pixels);

        let updated_tile = decoder
            .surfaces
            .get(&1)
            .and_then(|surface| surface.get(0, 0))
            .expect("difference tile state should be retained");
        assert!(updated_tile.is_difference);
        for ((updated_component, reference_component), delta_component) in coefficients_of(updated_tile)
            .iter()
            .zip(reference.iter())
            .zip(expected_delta.iter())
        {
            for ((updated, retained), delta) in updated_component
                .iter()
                .zip(reference_component.iter())
                .zip(delta_component.iter())
            {
                assert_eq!(*updated, retained.saturating_add(*delta));
            }
        }

        assert_eq!(
            coefficients_of(
                decoder
                    .surfaces
                    .get(&2)
                    .and_then(|surface| surface.get(0, 0))
                    .expect("other surface tile state should remain retained")
            ),
            other_reference
        );
    }

    #[test]
    fn first_difference_tile_adds_to_its_retained_surface_reference() {
        let progressive_quant = ComponentCodecQuant::LOSSLESS;
        let original_data = encode_full_quality_component(64);
        let difference_data = encode_full_quality_component(7);
        let summed_data = encode_full_quality_component(71);
        let mut decoder = ProgressiveDecoder::new();

        decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &first_tile_stream(
                    0,
                    &original_data,
                    ComponentCodecQuant::LOSSLESS,
                    progressive_quant,
                    true,
                ),
            )
            .expect("original first-pass tile should decode");
        let accumulated = decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &first_tile_stream(
                    TILE_FLAG_DIFFERENCE,
                    &difference_data,
                    ComponentCodecQuant::LOSSLESS,
                    progressive_quant,
                    false,
                ),
            )
            .expect("difference first-pass tile should decode");

        let mut summed_decoder = ProgressiveDecoder::new();
        let summed = summed_decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &first_tile_stream(0, &summed_data, ComponentCodecQuant::LOSSLESS, progressive_quant, true),
            )
            .expect("summed first-pass tile should decode");

        assert_eq!(accumulated[0].pixels, summed[0].pixels);
        assert_eq!(
            decoder.references.get(&(1, 0, 0)),
            summed_decoder.references.get(&(1, 0, 0))
        );
        assert!(
            decoder
                .surfaces
                .get(&1)
                .and_then(|surface| surface.get(0, 0))
                .expect("difference tile state should be retained")
                .is_difference
        );
    }

    #[test]
    fn original_tile_replaces_a_retained_surface_reference() {
        let original_components = [64, -16, 24];
        let difference_components = [7, -3, 5];
        let replacement_components = [-48, 8, 40];
        let mut decoder = ProgressiveDecoder::new();

        decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, original_components, true))
            .expect("original tile should decode");
        decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, difference_components, false),
            )
            .expect("difference tile should decode");
        let replacement = decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, replacement_components, false))
            .expect("replacement tile should decode");

        let mut standalone_decoder = ProgressiveDecoder::new();
        let standalone = standalone_decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, replacement_components, true))
            .expect("standalone replacement tile should decode");

        assert_eq!(replacement[0].pixels, standalone[0].pixels);
        assert_eq!(
            decoder.references.get(&(1, 0, 0)),
            standalone_decoder.references.get(&(1, 0, 0))
        );
        assert!(
            !decoder
                .surfaces
                .get(&1)
                .and_then(|surface| surface.get(0, 0))
                .expect("replacement tile state should be retained")
                .is_difference
        );
    }

    // oracle: regression #1698
    #[test]
    fn difference_tile_uses_the_reference_updated_by_an_upgrade() {
        let base_quant = ComponentCodecQuant {
            ll3: 6,
            hl3: 6,
            lh3: 6,
            hh3: 6,
            hl2: 6,
            lh2: 6,
            hh2: 6,
            hl1: 6,
            lh1: 6,
            hh1: 6,
        };
        let mut progressive_quant = ComponentCodecQuant::LOSSLESS;
        progressive_quant.ll3 = 1;

        let mut original_coefficients = [0; COEFFICIENTS_PER_COMPONENT];
        original_coefficients[4032] = 25;
        let mut difference_coefficients = [0; COEFFICIENTS_PER_COMPONENT];
        difference_coefficients[4032] = 5;
        let original_data = {
            let mut encoded = vec![0; 16 * 1024];
            let len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &original_coefficients, &mut encoded)
                .expect("original RLGR encoding should succeed");
            encoded.truncate(len);
            encoded
        };
        let difference_data = {
            let mut encoded = vec![0; 16 * 1024];
            let len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &difference_coefficients, &mut encoded)
                .expect("difference RLGR encoding should succeed");
            encoded.truncate(len);
            encoded
        };
        let mut decoder = ProgressiveDecoder::new();

        decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &first_tile_stream(0, &original_data, base_quant, progressive_quant, true),
            )
            .expect("original first-pass tile should decode");
        let initial_reference = **decoder
            .references
            .get(&(1, 0, 0))
            .expect("original tile should retain a reference");
        let raw_data = [0xFF; 8];
        decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &upgrade_tile_stream(
                    &raw_data,
                    base_quant,
                    progressive_quant,
                    ComponentCodecQuant::LOSSLESS,
                    false,
                ),
            )
            .expect("upgrade tile should decode");
        let upgraded_reference = **decoder
            .references
            .get(&(1, 0, 0))
            .expect("upgrade should update the retained reference");
        assert_ne!(upgraded_reference[0][4032], initial_reference[0][4032]);

        decoder
            .decode_bitmap(
                1,
                7,
                64,
                64,
                &first_tile_stream(
                    TILE_FLAG_DIFFERENCE,
                    &difference_data,
                    base_quant,
                    progressive_quant,
                    false,
                ),
            )
            .expect("difference first-pass tile should decode");
        let updated_reference = decoder
            .references
            .get(&(1, 0, 0))
            .expect("difference tile should update the retained reference");

        let mut delta = TileState::new();
        delta
            .decode_first(
                [&difference_data; 3],
                [&base_quant; 3],
                [progressive_quant; 3],
                [0; 3],
                0,
                false,
            )
            .expect("difference tile payload should decode independently");

        for ((updated_component, upgraded_component), delta_component) in updated_reference
            .iter()
            .zip(upgraded_reference.iter())
            .zip(coefficients_of(&delta).iter())
        {
            for ((updated, upgraded), delta) in updated_component
                .iter()
                .zip(upgraded_component.iter())
                .zip(delta_component.iter())
            {
                assert_eq!(*updated, upgraded.saturating_add(*delta));
            }
        }
    }

    // oracle: spec MS-RDPEGFX §3.3.1.2 (a progressive tile context belongs to a surface tile and is shared across codec contexts)
    #[test]
    fn upgrade_under_a_new_codec_context_refines_the_surface_tile() {
        let base_quant = ComponentCodecQuant {
            ll3: 6,
            hl3: 6,
            lh3: 6,
            hh3: 6,
            hl2: 6,
            lh2: 6,
            hh2: 6,
            hl1: 6,
            lh1: 6,
            hh1: 6,
        };
        let mut progressive_quant = ComponentCodecQuant::LOSSLESS;
        progressive_quant.ll3 = 1;

        let mut coefficients = [0; COEFFICIENTS_PER_COMPONENT];
        coefficients[4032] = 25;
        let first_data = {
            let mut encoded = vec![0; 16 * 1024];
            let len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &coefficients, &mut encoded)
                .expect("first-pass RLGR encoding should succeed");
            encoded.truncate(len);
            encoded
        };
        let raw_data = [0xFF; 8];
        let refine = |upgrade_codec_context_id: u32| {
            let mut decoder = ProgressiveDecoder::new();
            decoder
                .decode_bitmap(
                    1,
                    7,
                    64,
                    64,
                    &first_tile_stream(0, &first_data, base_quant, progressive_quant, true),
                )
                .expect("first-pass tile should decode");
            let first_reference = **decoder
                .references
                .get(&(1, 0, 0))
                .expect("first-pass tile should retain a reference");

            // Windows opens a new codec context and deletes the old one while the
            // tile is still being refined.
            if upgrade_codec_context_id != 7 {
                decoder.delete_context(1, 7);
            }
            let tiles = decoder
                .decode_bitmap(
                    1,
                    upgrade_codec_context_id,
                    64,
                    64,
                    &upgrade_tile_stream(
                        &raw_data,
                        base_quant,
                        progressive_quant,
                        ComponentCodecQuant::LOSSLESS,
                        false,
                    ),
                )
                .expect("upgrade tile should decode");
            let tile_state = decoder
                .surfaces
                .get(&1)
                .and_then(|surface| surface.get(0, 0))
                .expect("upgraded tile state should be retained");
            (
                first_reference,
                tiles.into_iter().map(|tile| tile.pixels).collect::<Vec<_>>(),
                coefficients_of(tile_state),
                tile_state.pass,
            )
        };

        let (first_reference, pixels, coefficients, pass) = refine(8);
        assert_eq!(pixels.len(), 1, "the upgrade must repaint the tile");
        assert_eq!(
            pass, 2,
            "the upgrade must refine the tile decoded under the previous codec context"
        );
        assert_ne!(coefficients[0][4032], first_reference[0][4032]);

        let (_, same_context_pixels, same_context_coefficients, _) = refine(7);
        assert_eq!(coefficients, same_context_coefficients);
        assert_eq!(pixels, same_context_pixels);
    }

    // oracle: regression #1698
    #[test]
    fn difference_tile_reference_survives_codec_context_deletion() {
        let original_components = [64, -16, 24];
        let difference_components = [7, -3, 5];
        let mut decoder = ProgressiveDecoder::new();

        decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, original_components, true))
            .expect("original tile should decode");
        let reference = **decoder
            .references
            .get(&(1, 0, 0))
            .expect("original tile reference should be retained");

        decoder.delete_context(1, 7);
        assert!(decoder.references.contains_key(&(1, 0, 0)));

        decoder
            .decode_bitmap(
                1,
                8,
                64,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, difference_components, true),
            )
            .expect("difference tile should decode with the surface reference");
        let expected_delta = decode_full_quality_components(difference_components);
        let updated = coefficients_of(
            decoder
                .surfaces
                .get(&1)
                .and_then(|surface| surface.get(0, 0))
                .expect("difference tile state should be retained"),
        );

        for ((updated_component, reference_component), delta_component) in
            updated.iter().zip(reference.iter()).zip(expected_delta.iter())
        {
            for ((updated, retained), delta) in updated_component
                .iter()
                .zip(reference_component.iter())
                .zip(delta_component.iter())
            {
                assert_eq!(*updated, retained.saturating_add(*delta));
            }
        }

        assert_eq!(decoder.references.get(&(1, 0, 0)).map(Box::as_ref), Some(&updated));

        decoder.delete_surface(1);
        assert!(!decoder.references.contains_key(&(1, 0, 0)));
        assert!(matches!(
            decoder.decode_bitmap(
                1,
                9,
                64,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, difference_components, true),
            ),
            Err(ProgressiveDecodeError::MissingTileReference { x_idx: 0, y_idx: 0 })
        ));
    }

    // oracle: regression #1698
    #[test]
    fn resizing_a_surface_preserves_sub_band_references() {
        let mut decoder = ProgressiveDecoder::new();
        let original_components = [64, -16, 24];
        let difference_components = [7, -3, 5];

        decoder
            .decode_bitmap(1, 7, 64, 64, &simple_tile_stream(0, original_components, true))
            .expect("original tile should decode");
        let reference = **decoder
            .references
            .get(&(1, 0, 0))
            .expect("original tile reference should be retained");

        decoder
            .decode_bitmap(1, 7, 128, 64, &minimal_progressive_stream(true))
            .expect("resized surface should decode");
        assert_eq!(decoder.references.get(&(1, 0, 0)).map(Box::as_ref), Some(&reference));

        decoder
            .decode_bitmap(
                1,
                7,
                128,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, difference_components, false),
            )
            .expect("difference tile should decode after resizing");

        let expected_delta = decode_full_quality_components(difference_components);
        let updated = decoder
            .references
            .get(&(1, 0, 0))
            .expect("difference tile should update the retained reference");
        for ((updated_component, reference_component), delta_component) in
            updated.iter().zip(reference.iter()).zip(expected_delta.iter())
        {
            for ((updated_coefficient, reference_coefficient), delta_coefficient) in updated_component
                .iter()
                .zip(reference_component.iter())
                .zip(delta_component.iter())
            {
                assert_eq!(
                    *updated_coefficient,
                    reference_coefficient.saturating_add(*delta_coefficient)
                );
            }
        }
    }

    #[test]
    fn difference_tile_requires_a_retained_reference() {
        let mut decoder = ProgressiveDecoder::new();

        assert!(matches!(
            decoder.decode_bitmap(
                1,
                7,
                64,
                64,
                &simple_tile_stream(TILE_FLAG_DIFFERENCE, [7, -3, 5], true),
            ),
            Err(ProgressiveDecodeError::MissingTileReference { x_idx: 0, y_idx: 0 })
        ));
    }

    #[test]
    fn failed_difference_tile_keeps_retained_state() {
        let original_data = [64, -16, 24].map(encode_full_quality_component);
        let difference_data = [7, -3, 5].map(encode_full_quality_component);
        let mut state = TileState::new();
        let base_quants = [&ComponentCodecQuant::LOSSLESS; 3];
        let prog_quants = [ComponentCodecQuant::LOSSLESS; 3];

        state
            .decode_first(
                [&original_data[0], &original_data[1], &original_data[2]],
                base_quants,
                prog_quants,
                [0; 3],
                0xFF,
                false,
            )
            .expect("original tile should decode");

        let components = state.components.clone();
        let coefficients = coefficients_of(&state);
        let prog_quant = state.prog_quant;
        let quant_idx = state.quant_idx;
        let base_quant = state.base_quant;
        let pass = state.pass;
        let is_difference = state.is_difference;
        let quality = state.quality;
        let use_reduce_extrapolate = state.use_reduce_extrapolate;

        assert!(
            state
                .decode_first_with_difference(
                    [&difference_data[0], &difference_data[1], &[]],
                    base_quants,
                    prog_quants,
                    Some(&coefficients),
                    FirstPassOptions {
                        quant_idx: [0; 3],
                        quality: 0xFF,
                        use_reduce_extrapolate: false,
                    },
                )
                .is_err(),
            "invalid difference payload should fail"
        );

        assert_eq!(state.components, components);
        assert_eq!(state.prog_quant, prog_quant);
        assert_eq!(state.quant_idx, quant_idx);
        assert_eq!(state.base_quant, base_quant);
        assert_eq!(state.pass, pass);
        assert_eq!(state.is_difference, is_difference);
        assert_eq!(state.quality, quality);
        assert_eq!(state.use_reduce_extrapolate, use_reduce_extrapolate);

        let mut delta = TileState::new();
        delta
            .decode_first(
                [&difference_data[0], &difference_data[1], &difference_data[2]],
                base_quants,
                prog_quants,
                [0; 3],
                0xFF,
                false,
            )
            .expect("valid difference payload should decode");
        state
            .decode_first_with_difference(
                [&difference_data[0], &difference_data[1], &difference_data[2]],
                base_quants,
                prog_quants,
                Some(&coefficients),
                FirstPassOptions {
                    quant_idx: [0; 3],
                    quality: 0xFF,
                    use_reduce_extrapolate: false,
                },
            )
            .expect("difference tile after failed decode should use retained state");

        for ((updated_component, retained_component), delta_component) in coefficients_of(&state)
            .iter()
            .zip(coefficients.iter())
            .zip(coefficients_of(&delta).iter())
        {
            for ((updated, retained), delta) in updated_component
                .iter()
                .zip(retained_component.iter())
                .zip(delta_component.iter())
            {
                assert_eq!(*updated, retained.saturating_add(*delta));
            }
        }
    }

    struct ScopedThreadExecutor;

    impl TileExecutor for ScopedThreadExecutor {
        fn run(&self, jobs: &mut [TileJob<'_>]) {
            std::thread::scope(|scope| {
                for job in jobs.iter_mut() {
                    scope.spawn(move || job.run());
                }
            });
        }
    }

    struct ReverseOrderExecutor;

    impl TileExecutor for ReverseOrderExecutor {
        fn run(&self, jobs: &mut [TileJob<'_>]) {
            for job in jobs.iter_mut().rev() {
                job.run();
            }
        }
    }

    struct DoubleRunExecutor;

    impl TileExecutor for DoubleRunExecutor {
        fn run(&self, jobs: &mut [TileJob<'_>]) {
            for job in jobs.iter_mut() {
                job.run();
                job.run();
            }
        }
    }

    /// Counts the jobs it is given and leaves them all to the decoder.
    struct CountingExecutor(alloc::sync::Arc<core::sync::atomic::AtomicUsize>);

    impl TileExecutor for CountingExecutor {
        fn run(&self, jobs: &mut [TileJob<'_>]) {
            self.0.fetch_add(jobs.len(), core::sync::atomic::Ordering::Relaxed);
        }
    }

    struct EveryOtherJobExecutor;

    impl TileExecutor for EveryOtherJobExecutor {
        fn run(&self, jobs: &mut [TileJob<'_>]) {
            for job in jobs.iter_mut().step_by(2) {
                job.run();
            }
        }
    }

    fn assert_decoders_equal(case: &str, left: &ProgressiveDecoder, right: &ProgressiveDecoder) {
        assert_eq!(left.frame_tiles, right.frame_tiles, "{case}");
        assert_eq!(left.references, right.references, "{case}");
        assert_eq!(left.surfaces.len(), right.surfaces.len(), "{case}");
        for ((id_l, surf_l), (id_r, surf_r)) in left.surfaces.iter().zip(right.surfaces.iter()) {
            assert_eq!(id_l, id_r, "{case}");
            assert_eq!(surf_l.tiles_wide, surf_r.tiles_wide, "{case}");
            assert_eq!(surf_l.tiles_high, surf_r.tiles_high, "{case}");
            assert_eq!(surf_l.tiles.len(), surf_r.tiles.len(), "{case}");
            for (slot_l, slot_r) in surf_l.tiles.iter().zip(surf_r.tiles.iter()) {
                match (slot_l, slot_r) {
                    (None, None) => {}
                    (Some(a), Some(b)) => {
                        assert_eq!(a.components, b.components, "{case}");
                        assert_eq!(a.prog_quant, b.prog_quant, "{case}");
                        assert_eq!(a.quant_idx, b.quant_idx, "{case}");
                        assert_eq!(a.base_quant, b.base_quant, "{case}");
                        assert_eq!(a.pass, b.pass, "{case}");
                        assert_eq!(a.is_difference, b.is_difference, "{case}");
                        assert_eq!(a.quality, b.quality, "{case}");
                        assert_eq!(a.use_reduce_extrapolate, b.use_reduce_extrapolate, "{case}");
                    }
                    _ => panic!("{case}: tile state presence mismatch between decoders"),
                }
            }
        }
    }

    fn assert_decoded_tiles_equal(case: &str, left: &[DecodedTile], right: &[DecodedTile]) {
        assert_eq!(left.len(), right.len(), "{case}");
        for (a, b) in left.iter().zip(right.iter()) {
            assert_eq!(a.x_idx, b.x_idx, "{case}");
            assert_eq!(a.y_idx, b.y_idx, "{case}");
            assert_eq!(a.update_rectangles, b.update_rectangles, "{case}");
            assert_eq!(a.pixels, b.pixels, "{case}");
        }
    }

    /// Three payloads for a 256x64 surface: one that decodes, one with two failing tile blocks,
    /// and one that refines tiles of the first two.
    fn tile_executor_frames() -> [Vec<u8>; 3] {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        use ironrdp_pdu::codecs::rfx::progressive::{
            ProgressiveBlock, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu, ProgressiveRegion, ProgressiveSyncPdu,
            ProgressiveTile, TileFirst, TileSimple, TileUpgrade, encode_progressive_stream,
        };

        let base_quant = ComponentCodecQuant {
            ll3: 6,
            hl3: 6,
            lh3: 6,
            hh3: 6,
            hl2: 6,
            lh2: 6,
            hh2: 6,
            hl1: 6,
            lh1: 6,
            hh1: 6,
        };
        let mut prog_q = ComponentCodecQuant::LOSSLESS;
        prog_q.ll3 = 1;

        let comp_a = encode_full_quality_component(24);
        let comp_b = encode_full_quality_component(-18);
        let delta_c = encode_full_quality_component(5);
        let mut first_coeffs = [0i16; COEFFICIENTS_PER_COMPONENT];
        first_coeffs[4032] = 25;
        let mut first_encoded = vec![0u8; 8192];
        let first_len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &first_coeffs, &mut first_encoded)
            .expect("encode first-pass coeffs");
        first_encoded.truncate(first_len);
        let raw_upgrade = [0xFFu8; 8];

        let wrap_region = |region: ProgressiveRegion<'_>| {
            encode_progressive_stream(&[
                ProgressiveBlock::Sync(ProgressiveSyncPdu),
                ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                    frame_index: 0,
                    region_count: 1,
                }),
                ProgressiveBlock::Region(region),
                ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
            ])
            .expect("encode region stream")
        };

        // Frame 1 names four tiles.
        // Tile (1, 0) is named twice, by a first pass and an upgrade, and so is tile (2, 0), by two simple blocks.
        let frame1 = wrap_region(ProgressiveRegion {
            tile_size: 0x40,
            rects: vec![RfxRectangle {
                x: 0,
                y: 0,
                width: 256,
                height: 64,
            }],
            quant_vals: vec![base_quant],
            quant_prog_vals: vec![
                ProgressiveCodecQuant {
                    quality: 0,
                    y_quant: prog_q,
                    cb_quant: prog_q,
                    cr_quant: prog_q,
                },
                ProgressiveCodecQuant {
                    quality: 1,
                    y_quant: ComponentCodecQuant::LOSSLESS,
                    cb_quant: ComponentCodecQuant::LOSSLESS,
                    cr_quant: ComponentCodecQuant::LOSSLESS,
                },
            ],
            flags: 0,
            tiles: vec![
                ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 0,
                    y_idx: 0,
                    flags: 0,
                    y_data: &comp_a,
                    cb_data: &comp_b,
                    cr_data: &comp_a,
                    tail_data: &[],
                }),
                ProgressiveTile::First(TileFirst {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 1,
                    y_idx: 0,
                    flags: 0,
                    quality: 0,
                    y_data: &first_encoded,
                    cb_data: &first_encoded,
                    cr_data: &first_encoded,
                    tail_data: &[],
                }),
                ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 2,
                    y_idx: 0,
                    flags: 0,
                    y_data: &comp_a,
                    cb_data: &comp_a,
                    cr_data: &comp_b,
                    tail_data: &[],
                }),
                ProgressiveTile::Upgrade(TileUpgrade {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 1,
                    y_idx: 0,
                    quality: 1,
                    y_srl_data: &[],
                    y_raw_data: &raw_upgrade,
                    cb_srl_data: &[],
                    cb_raw_data: &raw_upgrade,
                    cr_srl_data: &[],
                    cr_raw_data: &raw_upgrade,
                }),
                ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 2,
                    y_idx: 0,
                    flags: TILE_FLAG_DIFFERENCE,
                    y_data: &delta_c,
                    cb_data: &delta_c,
                    cr_data: &delta_c,
                    tail_data: &[],
                }),
                ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 3,
                    y_idx: 0,
                    flags: 0,
                    y_data: &comp_b,
                    cb_data: &comp_a,
                    cr_data: &comp_b,
                    tail_data: &[],
                }),
            ],
        });

        // Frame 2 has two failing tile blocks, with a valid one before them and one between them.
        // The invalid quality of tile (1, 0) comes before the invalid RLGR data of tile (3, 0) in wire order,
        // so it is the error to return whichever job fails first.
        let frame2_with_errors = wrap_region(ProgressiveRegion {
            tile_size: 0x40,
            rects: vec![RfxRectangle {
                x: 0,
                y: 0,
                width: 256,
                height: 64,
            }],
            quant_vals: vec![base_quant],
            quant_prog_vals: vec![],
            flags: 0,
            tiles: vec![
                ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 0,
                    y_idx: 0,
                    flags: TILE_FLAG_DIFFERENCE,
                    y_data: &delta_c,
                    cb_data: &delta_c,
                    cr_data: &delta_c,
                    tail_data: &[],
                }),
                ProgressiveTile::First(TileFirst {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 1,
                    y_idx: 0,
                    flags: 0,
                    quality: 5, // Names no progressive quant of the REGION.
                    y_data: &comp_a,
                    cb_data: &comp_a,
                    cr_data: &comp_a,
                    tail_data: &[],
                }),
                ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 2,
                    y_idx: 0,
                    flags: TILE_FLAG_DIFFERENCE,
                    y_data: &delta_c,
                    cb_data: &delta_c,
                    cr_data: &delta_c,
                    tail_data: &[],
                }),
                ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 3,
                    y_idx: 0,
                    flags: 0,
                    y_data: &[], // Not a valid RLGR stream.
                    cb_data: &comp_a,
                    cr_data: &comp_a,
                    tail_data: &[],
                }),
            ],
        });

        // Frame 3 refines tiles (0, 0) and (2, 0) from the state the valid tile blocks of frame 2 left.
        let frame3 = wrap_region(ProgressiveRegion {
            tile_size: 0x40,
            rects: vec![RfxRectangle {
                x: 0,
                y: 0,
                width: 256,
                height: 64,
            }],
            quant_vals: vec![base_quant],
            quant_prog_vals: vec![],
            flags: 0,
            tiles: vec![
                ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 0,
                    y_idx: 0,
                    flags: TILE_FLAG_DIFFERENCE,
                    y_data: &delta_c,
                    cb_data: &delta_c,
                    cr_data: &delta_c,
                    tail_data: &[],
                }),
                ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: 2,
                    y_idx: 0,
                    flags: TILE_FLAG_DIFFERENCE,
                    y_data: &delta_c,
                    cb_data: &delta_c,
                    cr_data: &delta_c,
                    tail_data: &[],
                }),
            ],
        });

        [frame1, frame2_with_errors, frame3]
    }

    fn tile_executor_decoders() -> [(&'static str, ProgressiveDecoder); 4] {
        let executors: [(&str, Box<dyn TileExecutor>); 4] = [
            ("one thread per job", Box::new(ScopedThreadExecutor)),
            ("jobs in reverse order", Box::new(ReverseOrderExecutor)),
            ("every job run twice", Box::new(DoubleRunExecutor)),
            ("every other job left to the decoder", Box::new(EveryOtherJobExecutor)),
        ];
        executors.map(|(case, executor)| (case, ProgressiveDecoder::with_executor(executor)))
    }

    // oracle: mutant a job reading or writing the state of another job's tile, tiles returned in the order the jobs
    // ran in, a second run of a job decoding its passes again, or a job the executor left not decoded
    #[test]
    fn a_payload_decodes_the_same_with_any_executor_as_with_none() {
        let [frame1, _, frame3] = tile_executor_frames();
        let mut alone = ProgressiveDecoder::new();
        let mut others = tile_executor_decoders();

        for frame in [&frame1, &frame3] {
            let expected = alone
                .decode_bitmap(1, 0, 256, 64, frame)
                .expect("payload should decode");
            for (case, other) in &mut others {
                let tiles = other
                    .decode_bitmap(1, 0, 256, 64, frame)
                    .expect("payload should decode");
                assert_decoded_tiles_equal(case, &expected, &tiles);
                assert_decoders_equal(case, &alone, other);
            }
        }
    }

    // oracle: mutant a tile block after a failing one decoded without an executor
    #[test]
    fn without_an_executor_decoding_stops_at_the_first_failing_tile_block() {
        let [frame1, frame2_with_errors, _] = tile_executor_frames();
        let mut decoder = ProgressiveDecoder::new();
        decoder
            .decode_bitmap(1, 0, 256, 64, &frame1)
            .expect("payload should decode");
        let reference_before = **decoder.references.get(&(1, 0, 0)).expect("tile (0, 0) reference");
        let reference_after = **decoder.references.get(&(1, 2, 0)).expect("tile (2, 0) reference");

        let error = decoder
            .decode_bitmap(1, 0, 256, 64, &frame2_with_errors)
            .err()
            .expect("payload should fail");

        assert!(matches!(
            error,
            ProgressiveDecodeError::InvalidQuantIndex { index: 5, table_len: 0 }
        ));
        assert_ne!(
            decoder.references.get(&(1, 0, 0)).map(Box::as_ref),
            Some(&reference_before),
            "the tile block before the failing one is decoded"
        );
        assert_eq!(
            decoder.references.get(&(1, 2, 0)).map(Box::as_ref),
            Some(&reference_after),
            "the tile block after the failing one is not decoded"
        );
    }

    // oracle: mutant the error of the job that failed first returned instead of the first in wire order,
    // a tile block beside a failing one not decoded, or the state a failed payload leaves depending on the executor
    #[test]
    fn with_an_executor_the_tile_blocks_beside_a_failing_one_are_decoded() {
        let [frame1, frame2_with_errors, frame3] = tile_executor_frames();
        let mut decoders = tile_executor_decoders();

        for (case, decoder) in &mut decoders {
            decoder
                .decode_bitmap(1, 0, 256, 64, &frame1)
                .expect("payload should decode");
            let reference_before = **decoder.references.get(&(1, 0, 0)).expect("tile (0, 0) reference");
            let reference_after = **decoder.references.get(&(1, 2, 0)).expect("tile (2, 0) reference");

            let error = decoder
                .decode_bitmap(1, 0, 256, 64, &frame2_with_errors)
                .err()
                .expect("payload should fail");

            assert!(
                matches!(
                    error,
                    ProgressiveDecodeError::InvalidQuantIndex { index: 5, table_len: 0 }
                ),
                "{case}"
            );
            assert_ne!(
                decoder.references.get(&(1, 0, 0)).map(Box::as_ref),
                Some(&reference_before),
                "{case}: the tile block before the failing ones is decoded"
            );
            assert_ne!(
                decoder.references.get(&(1, 2, 0)).map(Box::as_ref),
                Some(&reference_after),
                "{case}: the tile block between the failing ones is decoded"
            );
        }

        let ((_, first), rest) = decoders.split_first_mut().expect("several decoders");
        for (case, other) in rest.iter() {
            assert_decoders_equal(case, first, other);
        }
        let expected = first
            .decode_bitmap(1, 0, 256, 64, &frame3)
            .expect("payload should decode");
        for (case, other) in rest {
            let tiles = other
                .decode_bitmap(1, 0, 256, 64, &frame3)
                .expect("payload should decode");
            assert_decoded_tiles_equal(case, &expected, &tiles);
        }
    }

    // oracle: mutant the executor dropped by `reset` or `clear`
    #[test]
    fn executor_is_kept_when_the_decoder_state_is_discarded() {
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicUsize, Ordering};

        let jobs_given = Arc::new(AtomicUsize::new(0));
        let mut decoder = ProgressiveDecoder::with_executor(Box::new(CountingExecutor(Arc::clone(&jobs_given))));
        let stream = simple_tile_stream(0, [32, -8, 12], true);

        decoder
            .decode_bitmap(1, 0, 64, 64, &stream)
            .expect("tile should decode");
        assert_eq!(jobs_given.load(Ordering::Relaxed), 1);
        decoder.reset();
        decoder
            .decode_bitmap(1, 0, 64, 64, &stream)
            .expect("tile should decode");
        assert_eq!(jobs_given.load(Ordering::Relaxed), 2);
        decoder.clear();
        decoder
            .decode_bitmap(1, 0, 64, 64, &stream)
            .expect("tile should decode");
        assert_eq!(jobs_given.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn panicking_executor_restores_checked_out_tile_state_and_references() {
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicBool, Ordering};

        struct PanickingOnceExecutor(Arc<AtomicBool>);

        impl TileExecutor for PanickingOnceExecutor {
            fn run(&self, jobs: &mut [TileJob<'_>]) {
                if let Some(first) = jobs.first_mut() {
                    first.run();
                }
                if self.0.swap(false, Ordering::AcqRel) {
                    panic!("simulated executor panic");
                }
                for job in jobs {
                    job.run();
                }
            }
        }

        let [frame1, _, frame3] = tile_executor_frames();
        let should_panic = Arc::new(AtomicBool::new(false));
        let mut decoder = ProgressiveDecoder::with_executor(Box::new(PanickingOnceExecutor(Arc::clone(&should_panic))));

        decoder
            .decode_bitmap(1, 0, 256, 64, &frame1)
            .expect("initial frame should decode");

        should_panic.store(true, Ordering::Release);
        let unwind = std::panic::catch_unwind(AssertUnwindSafe(|| decoder.decode_bitmap(1, 0, 256, 64, &frame3)));
        // oracle: mutant checked-out tile state or sub-band references dropped when TileExecutor::run unwinds
        assert!(unwind.is_err());

        assert!(decoder.references.contains_key(&(1, 0, 0)));
        assert!(decoder.references.contains_key(&(1, 2, 0)));
        // oracle: spec MS-RDPEGFX §3.3.1.3 (retained sub-band diffing tile contexts persist across frames)
        assert!(
            decoder.decode_bitmap(1, 0, 256, 64, &frame3).is_ok(),
            "difference tiles must decode with the restored sub-band references"
        );
    }

    // oracle: mutant executor/serial decode divergence, wire-order error mismatch, or order-dependent
    // post-failure state across generated progressive streams
    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(64))]

        #[test]
        fn generated_progressive_streams_match_between_serial_and_executors(
            frames in proptest::collection::vec(
                (
                    proptest::bool::ANY,
                    proptest::collection::vec(
                        (
                            0u8..8u8,
                            0u16..4u16,
                            0u16..2u16,
                            proptest::bool::ANY,
                            proptest::bool::ANY,
                        ),
                        1..=10,
                    ),
                ),
                1..=3,
            )
        ) {
            use ironrdp_pdu::codecs::rfx::RfxRectangle;
            use ironrdp_pdu::codecs::rfx::progressive::{
                FLAG_DWT_REDUCE_EXTRAPOLATE, ProgressiveBlock, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu,
                ProgressiveRegion, ProgressiveSyncPdu, ProgressiveTile, TileFirst, TileSimple, TileUpgrade,
                encode_progressive_stream,
            };

            let base_quant = ComponentCodecQuant {
                ll3: 6,
                hl3: 6,
                lh3: 6,
                hh3: 6,
                hl2: 6,
                lh2: 6,
                hh2: 6,
                hl1: 6,
                lh1: 6,
                hh1: 6,
            };
            let mut prog_q = ComponentCodecQuant::LOSSLESS;
            prog_q.ll3 = 1;

            let comp_a = encode_full_quality_component(24);
            let comp_b = encode_full_quality_component(-18);
            let delta_c = encode_full_quality_component(5);
            let mut first_coeffs = [0i16; COEFFICIENTS_PER_COMPONENT];
            first_coeffs[4032] = 25;
            let mut first_encoded = vec![0u8; 8192];
            let first_len = crate::rlgr::encode(EntropyAlgorithm::Rlgr1, &first_coeffs, &mut first_encoded)
                .expect("encode first-pass coeffs");
            first_encoded.truncate(first_len);
            let raw_upgrade = [0xFFu8; 8];

            let streams: Vec<Vec<u8>> = frames
                .into_iter()
                .map(|(use_reduce_extrapolate, blocks)| {
                    let tiles: Vec<ProgressiveTile<'_>> = blocks
                        .into_iter()
                        .map(|(kind, x_idx, y_idx, is_diff, alt_comp)| {
                            let flags = if is_diff { TILE_FLAG_DIFFERENCE } else { 0 };
                            let comp = if alt_comp { &comp_b } else { &comp_a };
                            match kind {
                                // Simple (valid)
                                0 | 1 => ProgressiveTile::Simple(TileSimple {
                                    quant_idx_y: 0,
                                    quant_idx_cb: 0,
                                    quant_idx_cr: 0,
                                    x_idx,
                                    y_idx,
                                    flags,
                                    y_data: if is_diff { &delta_c } else { comp },
                                    cb_data: if is_diff { &delta_c } else { comp },
                                    cr_data: if is_diff { &delta_c } else { comp },
                                    tail_data: &[],
                                }),
                                // First (valid, table quality or full quality 0xFF)
                                2 | 3 => ProgressiveTile::First(TileFirst {
                                    quant_idx_y: 0,
                                    quant_idx_cb: 0,
                                    quant_idx_cr: 0,
                                    x_idx,
                                    y_idx,
                                    flags,
                                    quality: if alt_comp { 0xFF } else { 0 },
                                    y_data: &first_encoded,
                                    cb_data: &first_encoded,
                                    cr_data: &first_encoded,
                                    tail_data: &[],
                                }),
                                // Upgrade
                                4 => ProgressiveTile::Upgrade(TileUpgrade {
                                    quant_idx_y: 0,
                                    quant_idx_cb: 0,
                                    quant_idx_cr: 0,
                                    x_idx,
                                    y_idx,
                                    quality: 1,
                                    y_srl_data: &[],
                                    y_raw_data: &raw_upgrade,
                                    cb_srl_data: &[],
                                    cb_raw_data: &raw_upgrade,
                                    cr_srl_data: &[],
                                    cr_raw_data: &raw_upgrade,
                                }),
                                // Upgrade with invalid progressive quality index
                                5 => ProgressiveTile::Upgrade(TileUpgrade {
                                    quant_idx_y: 0,
                                    quant_idx_cb: 0,
                                    quant_idx_cr: 0,
                                    x_idx,
                                    y_idx,
                                    quality: 5,
                                    y_srl_data: &[],
                                    y_raw_data: &raw_upgrade,
                                    cb_srl_data: &[],
                                    cb_raw_data: &raw_upgrade,
                                    cr_srl_data: &[],
                                    cr_raw_data: &raw_upgrade,
                                }),
                                // Invalid progressive quality index
                                6 => ProgressiveTile::First(TileFirst {
                                    quant_idx_y: 0,
                                    quant_idx_cb: 0,
                                    quant_idx_cr: 0,
                                    x_idx,
                                    y_idx,
                                    flags: 0,
                                    quality: 5,
                                    y_data: comp,
                                    cb_data: comp,
                                    cr_data: comp,
                                    tail_data: &[],
                                }),
                                // Invalid RLGR stream or out-of-bounds tile
                                _ => ProgressiveTile::Simple(TileSimple {
                                    quant_idx_y: 0,
                                    quant_idx_cb: 0,
                                    quant_idx_cr: 0,
                                    x_idx: if alt_comp { 4 } else { x_idx },
                                    y_idx: if is_diff { 2 } else { y_idx },
                                    flags: 0,
                                    y_data: &[],
                                    cb_data: comp,
                                    cr_data: comp,
                                    tail_data: &[],
                                }),
                            }
                        })
                        .collect();

                    encode_progressive_stream(&[
                        ProgressiveBlock::Sync(ProgressiveSyncPdu),
                        ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                            frame_index: 0,
                            region_count: 1,
                        }),
                        ProgressiveBlock::Region(ProgressiveRegion {
                            tile_size: 0x40,
                            rects: vec![RfxRectangle {
                                x: 0,
                                y: 0,
                                width: 256,
                                height: 128,
                            }],
                            quant_vals: vec![base_quant],
                            quant_prog_vals: vec![
                                ProgressiveCodecQuant {
                                    quality: 0,
                                    y_quant: prog_q,
                                    cb_quant: prog_q,
                                    cr_quant: prog_q,
                                },
                                ProgressiveCodecQuant {
                                    quality: 1,
                                    y_quant: ComponentCodecQuant::LOSSLESS,
                                    cb_quant: ComponentCodecQuant::LOSSLESS,
                                    cr_quant: ComponentCodecQuant::LOSSLESS,
                                },
                            ],
                            flags: if use_reduce_extrapolate {
                                FLAG_DWT_REDUCE_EXTRAPOLATE
                            } else {
                                0
                            },
                            tiles,
                        }),
                        ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
                    ])
                    .expect("encode generated progressive stream")
                })
                .collect();

            let mut serial = ProgressiveDecoder::new();
            let mut executors = tile_executor_decoders();
            let mut serial_failed = false;

            for stream in &streams {
                let mut results: Vec<(&str, Result<Vec<DecodedTile>, String>)> = Vec::with_capacity(executors.len());
                for (case, decoder) in &mut executors {
                    let res = decoder
                        .decode_bitmap(1, 0, 256, 128, stream)
                        .map_err(|e| alloc::format!("{e}"));
                    results.push((*case, res));
                }

                if !serial_failed {
                    match serial.decode_bitmap(1, 0, 256, 128, stream) {
                        Ok(expected) => {
                            for (case, res) in &results {
                                let actual = res
                                    .as_ref()
                                    .unwrap_or_else(|e| panic!("{case}: expected Ok, got Err({e})"));
                                assert_decoded_tiles_equal(case, &expected, actual);
                            }
                            for (case, decoder) in &executors {
                                assert_decoders_equal(case, &serial, decoder);
                            }
                        }
                        Err(expected_err) => {
                            serial_failed = true;
                            let expected_msg = alloc::format!("{expected_err}");
                            for (case, res) in &results {
                                let actual_msg = res
                                    .as_ref()
                                    .err()
                                    .unwrap_or_else(|| panic!("{case}: expected Err({expected_msg}), got Ok"));
                                proptest::prop_assert_eq!(actual_msg, &expected_msg, "{}", case);
                            }
                        }
                    }
                } else if let Some(((_, first_res), rest_res)) = results.split_first() {
                    for (case, res) in rest_res {
                        match (first_res, res) {
                            (Ok(expected), Ok(actual)) => assert_decoded_tiles_equal(case, expected, actual),
                            (Err(expected_msg), Err(actual_msg)) => {
                                proptest::prop_assert_eq!(actual_msg, expected_msg, "{}", case);
                            }
                            _ => panic!("{case}: executor outcomes diverged after earlier failure"),
                        }
                    }
                }

                if serial_failed && let Some(((_, first), rest)) = executors.split_first() {
                    for (case, other) in rest {
                        assert_decoders_equal(case, first, other);
                    }
                }
            }
        }
    }
}
