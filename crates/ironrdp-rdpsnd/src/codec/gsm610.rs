//! GSM 06.10 full-rate speech decoder, in the Microsoft "WAV49" packing of `WAVE_FORMAT_GSM610`.
//!
//! The decoder follows [EN 300 961] (GSM 06.10) clause 5.3, "Fixed point implementation of the
//! RPE-LTP decoder", step by step:
//!
//! - 5.3.1 "RPE decoding clause", which uses 5.2.15 "APCM quantization of the selected RPE
//!   sequence" (only the exponent and mantissa of xmaxc), 5.2.16 "APCM inverse quantization" and
//!   5.2.17 "RPE grid positioning";
//! - 5.3.2 "Long term synthesis filtering";
//! - 5.3.3 "Computation of the decoded reflection coefficients", which uses 5.2.8 "Decoding of the
//!   coded Log.-Area Ratios", 5.2.9.1 "Interpolation of the LARpp[1..8] to get the LARp[1..8]" and
//!   5.2.9.2 "Computation of the rp[1..8] from the interpolated LARp[1..8]";
//! - 5.3.4 "Short term synthesis filtering clause";
//! - 5.3.5 "De-emphasis filtering", 5.3.6 "Upscaling of the output signal" and 5.3.7 "Truncation
//!   of the output variable".
//!
//! The standard defines the decoder bit-exactly, so its output matches every conforming
//! implementation, including the reference library.
//!
//! A `WAVE_FORMAT_GSM610` block is 65 bytes holding two consecutive 260-bit frames, packed least
//! significant bit first, for 320 samples.
//!
//! [EN 300 961]: https://www.etsi.org/deliver/etsi_en/300900_300999/300961/08.01.01_60/en_300961v080101p.pdf

use super::CodecError;

/// Bytes in one `WAVE_FORMAT_GSM610` block.
pub(super) const BLOCK_SIZE: u16 = 65;

/// Samples in one `WAVE_FORMAT_GSM610` block (two 160-sample frames).
pub(super) const SAMPLES_PER_BLOCK: u16 = 320;

const FRAMES_PER_BLOCK: usize = 2;
const SAMPLES_PER_FRAME: usize = 160;
const SUBFRAMES: usize = 4;
const SUBFRAME_SIZE: usize = 40;
const RPE_PULSES: usize = 13;

/// Number of past reconstructed residual samples the long-term predictor reaches back to.
const MAX_LAG: usize = 120;
const MIN_LAG: usize = 40;

/// Bit widths of the coded log-area ratios `LARc[1..8]` (EN 300 961 Table 1.1, "Encoder output
/// parameters in order of occurrence and bit allocation within the speech frame of 260 bits/20 ms").
const LAR_BITS: [u32; 8] = [6, 6, 5, 5, 4, 4, 3, 3];

/// `B[1..8]` (EN 300 961 Table 5.1, "Quantization of the Log.-Area Ratios").
const LAR_B: [i16; 8] = [0, 0, 2048, -2560, 94, -1792, -341, -1144];

/// `MIC[1..8]`: the smallest value each coded log-area ratio can take (EN 300 961 Table 5.1,
/// "Quantization of the Log.-Area Ratios").
const LAR_MIC: [i16; 8] = [-32, -32, -16, -16, -8, -8, -4, -4];

/// `INVA[1..8]`: the inverse of the LAR quantizer slopes `A[1..8]` (EN 300 961 Table 5.2,
/// "Tabulation of 1/A[1..8]").
const LAR_INVA: [i16; 8] = [13107, 13107, 13107, 13107, 19223, 17476, 31454, 29708];

/// `QLB[0..3]`: decoded long-term predictor gains (EN 300 961 Table 5.3b, "Quantization levels of
/// the LTP gain quantizer").
const QLB: [i16; 4] = [3277, 11469, 21299, 32767];

/// `FAC[0..7]`: mantissas of the RPE block maximum (EN 300 961 Table 5.6, "Normalized direct
/// mantissa used to compute xM/xmax").
const FAC: [i16; 8] = [18431, 20479, 22527, 24575, 26623, 28671, 30719, 32767];

/// De-emphasis filter coefficient (EN 300 961 5.3.5, "De-emphasis filtering").
const DEEMPHASIS: i16 = 28180;

/// `add` of the standard: saturating 16-bit addition.
fn add(a: i16, b: i16) -> i16 {
    a.saturating_add(b)
}

/// `sub` of the standard: saturating 16-bit subtraction.
fn sub(a: i16, b: i16) -> i16 {
    a.saturating_sub(b)
}

/// `mult_r` of the standard: rounded Q15 multiplication, saturating the one overflowing case.
fn mult_r(a: i16, b: i16) -> i16 {
    if a == i16::MIN && b == i16::MIN {
        return i16::MAX;
    }
    let product = (i32::from(a) * i32::from(b) + 16384) >> 15;
    // Every other product is within (-2^30, 2^30], so the rounded quotient fits in 16 bits.
    i16::try_from(product).unwrap_or(i16::MAX)
}

/// Reads the fields of a block least significant bit first.
struct BitReader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn read(&mut self, width: u32) -> u8 {
        let mut value = 0u8;
        for bit in 0..width {
            // A block holds exactly the bits of its two frames, so the default is never taken.
            let byte = self.bytes.get(self.position / 8).copied().unwrap_or(0);
            value |= ((byte >> (self.position % 8)) & 1) << bit;
            self.position += 1;
        }
        value
    }
}

/// Parameters of one 40-sample subframe (EN 300 961 Table 1.1).
#[derive(Debug, Clone, Copy, Default)]
struct Subframe {
    /// `Nc`: long-term predictor lag.
    lag: u8,
    /// `bc`: coded long-term predictor gain.
    gain: u8,
    /// `Mc`: RPE grid position.
    grid: u8,
    /// `xmaxc`: coded RPE block maximum.
    block_maximum: u8,
    /// `xMc`: coded RPE pulses.
    pulses: [u8; RPE_PULSES],
}

/// Parameters of one 160-sample frame, in transmission order (EN 300 961 Table 1.1).
#[derive(Debug, Clone, Copy, Default)]
struct Frame {
    /// `LARc[1..8]`: coded log-area ratios.
    lar: [u8; 8],
    subframes: [Subframe; SUBFRAMES],
}

impl Frame {
    fn read(reader: &mut BitReader<'_>) -> Self {
        let mut frame = Self::default();
        for (lar, width) in frame.lar.iter_mut().zip(LAR_BITS) {
            *lar = reader.read(width);
        }
        for subframe in &mut frame.subframes {
            subframe.lag = reader.read(7);
            subframe.gain = reader.read(2);
            subframe.grid = reader.read(2);
            subframe.block_maximum = reader.read(6);
            for pulse in &mut subframe.pulses {
                *pulse = reader.read(3);
            }
        }
        frame
    }
}

/// GSM 06.10 decoder state, carried from frame to frame.
#[derive(Debug, Clone)]
pub(super) struct Gsm610 {
    /// `drp[-120..39]`: the reconstructed short-term residual, the past 120 samples followed by
    /// the subframe being decoded.
    residual: [i16; MAX_LAG + SUBFRAME_SIZE],
    /// `nrp`: the last valid long-term predictor lag.
    ///
    /// INVARIANT: `MIN_LAG <= last_lag <= MAX_LAG`, so `residual[MAX_LAG + k - last_lag]` is a past sample.
    last_lag: usize,
    /// `LARpp(j-1)`: decoded log-area ratios of the previous frame.
    previous_lar: [i16; 8],
    /// `v[0..8]`: short-term synthesis lattice filter memory.
    lattice: [i16; 9],
    /// `msr`: de-emphasis filter memory.
    deemphasis: i16,
}

impl Gsm610 {
    pub(super) fn new() -> Self {
        Self {
            residual: [0; MAX_LAG + SUBFRAME_SIZE],
            last_lag: MIN_LAG,
            previous_lar: [0; 8],
            lattice: [0; 9],
            deemphasis: 0,
        }
    }

    /// Decodes whole blocks and appends their samples to `out`.
    ///
    /// The data must be a whole number of blocks; otherwise nothing is decoded.
    pub(super) fn decode(&mut self, data: &[u8], out: &mut Vec<i16>) -> Result<(), CodecError> {
        let block_size = usize::from(BLOCK_SIZE);
        if !data.len().is_multiple_of(block_size) {
            return Err(CodecError::InvalidData(
                "GSM 6.10 data is not a whole number of 65-byte blocks",
            ));
        }
        out.reserve(data.len() / block_size * usize::from(SAMPLES_PER_BLOCK));
        for block in data.chunks_exact(block_size) {
            let mut reader = BitReader::new(block);
            for _ in 0..FRAMES_PER_BLOCK {
                let frame = Frame::read(&mut reader);
                self.decode_frame(&frame, out);
            }
        }
        Ok(())
    }

    fn decode_frame(&mut self, frame: &Frame, out: &mut Vec<i16>) {
        let mut samples = [0i16; SAMPLES_PER_FRAME];
        for (subframe, residual) in frame.subframes.iter().zip(samples.chunks_exact_mut(SUBFRAME_SIZE)) {
            let excitation = rpe_decode(subframe);
            self.long_term_synthesis(subframe, &excitation);
            residual.copy_from_slice(&self.residual[MAX_LAG..]);
        }
        self.short_term_synthesis(&frame.lar, &mut samples);
        self.postprocess(&mut samples);
        out.extend_from_slice(&samples);
    }

    /// Adds the scaled past residual to the excitation (EN 300 961 5.3.2, "Long term synthesis
    /// filtering").
    fn long_term_synthesis(&mut self, subframe: &Subframe, excitation: &[i16; SUBFRAME_SIZE]) {
        let lag = usize::from(subframe.lag);
        // Out-of-range lags only occur on transmission errors; the last valid one is reused.
        if (MIN_LAG..=MAX_LAG).contains(&lag) {
            self.last_lag = lag;
        }
        let lag = self.last_lag;
        let gain = QLB[usize::from(subframe.gain)];

        for (k, sample) in excitation.iter().enumerate() {
            // Because the lag is at least 40, `drp[k - lag]` is always a past sample.
            let predicted = mult_r(gain, self.residual[MAX_LAG + k - lag]);
            self.residual[MAX_LAG + k] = add(*sample, predicted);
        }
        self.residual.copy_within(SUBFRAME_SIZE.., 0);
    }

    /// Filters a frame of residual in place (EN 300 961 5.3.4, "Short term synthesis filtering
    /// clause").
    ///
    /// The reflection coefficients are interpolated between the previous and the current frame
    /// over the first 40 samples (EN 300 961 5.2.9.1, "Interpolation of the LARpp[1..8] to get the
    /// LARp[1..8]").
    fn short_term_synthesis(&mut self, coded_lar: &[u8; 8], samples: &mut [i16; SAMPLES_PER_FRAME]) {
        let current = decode_lar(coded_lar);
        let previous = self.previous_lar;

        let interpolate = |weigh: fn(i16, i16) -> i16| -> [i16; 8] {
            core::array::from_fn(|i| lar_to_reflection(weigh(previous[i], current[i])))
        };
        let segments: [(core::ops::Range<usize>, [i16; 8]); 4] = [
            (
                0..13,
                interpolate(|previous, current| add(add(previous >> 2, current >> 2), previous >> 1)),
            ),
            (
                13..27,
                interpolate(|previous, current| add(previous >> 1, current >> 1)),
            ),
            (
                27..40,
                interpolate(|previous, current| add(add(previous >> 2, current >> 2), current >> 1)),
            ),
            (40..SAMPLES_PER_FRAME, interpolate(|_, current| current)),
        ];

        for (range, reflection) in segments {
            for sample in &mut samples[range] {
                let mut sri = *sample;
                for i in (0..8).rev() {
                    sri = sub(sri, mult_r(reflection[i], self.lattice[i]));
                    self.lattice[i + 1] = add(self.lattice[i], mult_r(reflection[i], sri));
                }
                self.lattice[0] = sri;
                *sample = sri;
            }
        }

        self.previous_lar = current;
    }

    /// De-emphasizes, upscales and truncates a frame to 13 bits, in place (EN 300 961 5.3.5,
    /// "De-emphasis filtering", 5.3.6, "Upscaling of the output signal" and 5.3.7, "Truncation of
    /// the output variable").
    fn postprocess(&mut self, samples: &mut [i16; SAMPLES_PER_FRAME]) {
        for sample in samples {
            self.deemphasis = add(*sample, mult_r(self.deemphasis, DEEMPHASIS));
            *sample = add(self.deemphasis, self.deemphasis) & !7;
        }
    }
}

/// Rebuilds the 40-sample excitation of a subframe (EN 300 961 5.3.1, "RPE decoding clause").
fn rpe_decode(subframe: &Subframe) -> [i16; SUBFRAME_SIZE] {
    // Split xmaxc into exponent and mantissa (EN 300 961 5.2.15).
    let block_maximum = i16::from(subframe.block_maximum);
    let mut exponent: i16 = if 16 <= block_maximum {
        (block_maximum >> 3) - 1
    } else {
        0
    };
    let mut mantissa = block_maximum - (exponent << 3);
    if mantissa == 0 {
        exponent = -4;
        mantissa = 7;
    } else {
        while mantissa <= 7 {
            mantissa = (mantissa << 1) | 1;
            exponent -= 1;
        }
        mantissa -= 8;
    }
    // INVARIANT: exponent is within -4..=6 and mantissa within 0..=7 for every 6-bit xmaxc.
    let factor = FAC[usize::try_from(mantissa).unwrap_or(0) & 7];
    let shift = u32::try_from(6 - exponent).unwrap_or(0);
    let rounding: i16 = if shift == 0 { 0 } else { 1 << (shift - 1) };

    // APCM inverse quantization (EN 300 961 5.2.16) and grid positioning (EN 300 961 5.2.17).
    let mut excitation = [0i16; SUBFRAME_SIZE];
    let grid = usize::from(subframe.grid);
    for (position, pulse) in excitation[grid..].iter_mut().step_by(3).zip(subframe.pulses) {
        // Restore the sign of the 3-bit code, then scale it to Q15.
        let code = (i16::from(pulse) << 1) - 7;
        let value = mult_r(factor, code << 12);
        *position = add(value, rounding) >> shift;
    }
    excitation
}

/// Decodes `LARc` into `LARpp` (EN 300 961 5.2.8, "Decoding of the coded Log.-Area Ratios").
fn decode_lar(coded: &[u8; 8]) -> [i16; 8] {
    core::array::from_fn(|i| {
        // `LARc + MIC` is within -32..=31, so the Q10 shift cannot overflow.
        let value = add(i16::from(coded[i]), LAR_MIC[i]) << 10;
        let value = sub(value, LAR_B[i] << 1);
        let value = mult_r(LAR_INVA[i], value);
        add(value, value)
    })
}

/// Converts an interpolated log-area ratio `LARp` into a reflection coefficient `rp` (EN 300 961
/// 5.2.9.2, "Computation of the rp[1..8] from the interpolated LARp[1..8]").
fn lar_to_reflection(lar: i16) -> i16 {
    let magnitude = if lar == i16::MIN { i16::MAX } else { lar.abs() };
    let reflection = if magnitude < 11059 {
        magnitude << 1
    } else if magnitude < 20070 {
        magnitude + 11059
    } else {
        add(magnitude >> 2, 26112)
    };
    if lar < 0 { -reflection } else { reflection }
}
