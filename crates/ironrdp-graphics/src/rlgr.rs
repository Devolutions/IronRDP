use core::cmp::min;
use std::io;

use crate::bit_reader::BitReader;
use crate::bit_writer::BitWriter;
use ironrdp_pdu::codecs::rfx::EntropyAlgorithm;
use yuv::YuvError;

const KP_MAX: u32 = 80;
const LS_GR: u32 = 3;
const UP_GR: u32 = 4;
const DN_GR: u32 = 6;
const UQ_GR: u32 = 3;
const DQ_GR: u32 = 3;

macro_rules! write_byte {
    ($output:ident, $value:ident) => {
        if !$output.is_empty() {
            $output[0] = $value;
            $output = &mut $output[1..];
        } else {
            break;
        }
    };
}

pub fn encode(mode: EntropyAlgorithm, input: &[i16], tile: &mut [u8]) -> Result<usize, RlgrError> {
    #![expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "usize-to-u32 conversion of a run of zeros, which is no longer than a tile"
    )]
    #![expect(clippy::missing_panics_doc, reason = "unreachable panics (prior checks)")]

    if input.is_empty() {
        return Err(RlgrError::EmptyTile);
    }

    let available = tile.len();

    let mut k: u32 = 1;
    let kr: u32 = 1;
    let mut kp: u32 = k << LS_GR;
    let mut krp: u32 = kr << LS_GR;
    let mut bits = BitWriter::new(tile);

    let mut input = input;

    while !input.is_empty() {
        match CompressionMode::from(k) {
            CompressionMode::RunLength => {
                // A run that reaches the end of the input has no value after it, and nothing is coded there.
                // RL mode codes the following value's magnitude minus one and so cannot express a magnitude of zero.
                // Coding one decodes as a magnitude of one, which appends a coefficient the input never had.
                let zeros = {
                    // Most of a quantized tile is zeros, so whole blocks of them are skipped first.
                    // Without an early exit, as `all` has, the compiler checks a block in one vector comparison.
                    let blocks = input
                        .chunks_exact(16)
                        .take_while(|block| block.iter().fold(0, |acc, &val| acc | val) == 0)
                        .count()
                        * 16;
                    blocks + input[blocks..].iter().take_while(|&&val| val == 0).count()
                };
                let mut nz = zeros as u32;
                input = &input[zeros..];

                let mut runmax: u32 = 1 << k;
                while nz >= runmax {
                    bits.write(1, 0);
                    nz -= runmax;
                    kp = min(kp + UP_GR, KP_MAX);
                    k = kp >> LS_GR;
                    runmax = 1 << k;
                }
                bits.write(1, 1);
                bits.write(k, nz);

                // Encode the value that ended the run. A run that consumed the
                // rest of the input has no such value.
                if let Some((&val, rest)) = input.split_first() {
                    input = rest;
                    let mag = u32::from(val.unsigned_abs());
                    bits.write(1, u32::from(val < 0));
                    code_gr(&mut bits, &mut krp, mag - 1);
                }

                kp = kp.saturating_sub(DN_GR);
                k = kp >> LS_GR;
            }
            CompressionMode::GolombRice => {
                let (&input_first, rest) = input
                    .split_first()
                    .expect("value is guaranteed to be `Some` due to the prior check");
                input = rest;

                match mode {
                    EntropyAlgorithm::Rlgr1 => {
                        let two_ms = get_2magsign(input_first);
                        code_gr(&mut bits, &mut krp, two_ms);
                        if two_ms == 0 {
                            kp = min(kp + UQ_GR, KP_MAX);
                        } else {
                            kp = kp.saturating_sub(DQ_GR);
                        }
                        k = kp >> LS_GR;
                    }
                    EntropyAlgorithm::Rlgr3 => {
                        let two_ms1 = get_2magsign(input_first);
                        let two_ms2 = if let Some((&n, rest)) = input.split_first() {
                            input = rest;
                            get_2magsign(n)
                        } else {
                            0
                        };
                        let sum2ms = two_ms1 + two_ms2;
                        code_gr(&mut bits, &mut krp, sum2ms);

                        // `two_ms1` fits because it is at most `sum2ms`, and both are zero when the width is.
                        bits.write(32 - sum2ms.leading_zeros(), two_ms1);

                        if two_ms1 != 0 && two_ms2 != 0 {
                            kp = kp.saturating_sub(2 * DQ_GR);
                            k = kp >> LS_GR;
                        } else if two_ms1 == 0 && two_ms2 == 0 {
                            kp = min(kp + 2 * UQ_GR, KP_MAX);
                            k = kp >> LS_GR;
                        }
                    }
                }
            }
        }
    }

    // The whole tile is walked even after an overflow.
    // So `needed` is what the tile needed rather than where the buffer ran out.
    let needed = bits.finish();
    if available < needed {
        return Err(RlgrError::OutputTooSmall { needed, available });
    }

    Ok(needed)
}

fn get_2magsign(val: i16) -> u32 {
    let sign = if val < 0 { 1 } else { 0 };

    (u32::from(val.unsigned_abs())) * 2 - sign
}

fn code_gr(bits: &mut BitWriter<'_>, krp: &mut u32, val: u32) {
    let kr = *krp >> LS_GR;

    let vk = val >> kr;

    bits.write_ones(vk);
    bits.write(1, 0);
    bits.write(kr, val & ((1 << kr) - 1));

    if vk == 0 {
        *krp = krp.saturating_sub(2);
    } else if vk > 1 {
        *krp = min(*krp + vk, KP_MAX);
    }
}

pub fn decode(mode: EntropyAlgorithm, tile: &[u8], mut output: &mut [i16]) -> Result<(), RlgrError> {
    #![expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "u32-to-usize and usize-to-u32 conversions, mostly fine, and hot loop"
    )]

    if tile.is_empty() {
        return Err(RlgrError::EmptyTile);
    }

    let mut k: u32 = 1;
    let mut kr: u32 = 1;
    let mut kp: u32 = k << LS_GR;
    let mut krp: u32 = kr << LS_GR;

    let mut bits = BitReader::new(tile);

    while !bits.is_empty() && !output.is_empty() {
        match CompressionMode::from(k) {
            CompressionMode::RunLength => {
                let number_of_zeros = bits.skip_leading(false);
                if bits.read(1).is_none() {
                    break;
                }
                // `count_run` advances `k`, and the run's low bits are then read
                // with the updated `k`. Order matters.
                let run = count_run(number_of_zeros, &mut k, &mut kp);
                let Some(run_low_bits) = bits.read(k) else {
                    break;
                };
                let run = run + run_low_bits;

                let Some(sign_bit) = bits.read(1) else {
                    break;
                };

                let number_of_ones = bits.skip_leading(true);
                if bits.read(1).is_none() {
                    break;
                }

                let Some(remainder) = bits.read(kr) else {
                    break;
                };
                let code_remainder = remainder + ((number_of_ones as u32) << kr);

                update_parameters_according_to_number_of_ones(number_of_ones, &mut kr, &mut krp);
                kp = kp.saturating_sub(DN_GR);
                k = kp >> LS_GR;

                let magnitude = compute_rl_magnitude(sign_bit, code_remainder)?;

                let size = min(run as usize, output.len());
                output[..size].fill(0);
                output = &mut output[size..];
                write_byte!(output, magnitude);
            }
            CompressionMode::GolombRice => {
                let number_of_ones = bits.skip_leading(true);
                if bits.read(1).is_none() {
                    break;
                }

                let Some(remainder) = bits.read(kr) else {
                    break;
                };
                let code_remainder = remainder + ((number_of_ones as u32) << kr);

                update_parameters_according_to_number_of_ones(number_of_ones, &mut kr, &mut krp);

                match mode {
                    EntropyAlgorithm::Rlgr1 => {
                        let magnitude = compute_rlgr1_magnitude(code_remainder, &mut k, &mut kp)?;
                        write_byte!(output, magnitude);
                    }
                    EntropyAlgorithm::Rlgr3 => {
                        let n_index = compute_n_index(code_remainder);

                        let Some(val1) = bits.read(n_index) else {
                            break;
                        };
                        let val2 = code_remainder
                            .checked_sub(val1)
                            .ok_or(RlgrError::InvalidIntegralConversion("code remainder - val1"))?;
                        if val1 != 0 && val2 != 0 {
                            kp = kp.saturating_sub(2 * DQ_GR);
                            k = kp >> LS_GR;
                        } else if val1 == 0 && val2 == 0 {
                            kp = min(kp + 2 * UQ_GR, KP_MAX);
                            k = kp >> LS_GR;
                        }

                        let magnitude = compute_rlgr3_magnitude(val1)?;
                        write_byte!(output, magnitude);

                        let magnitude = compute_rlgr3_magnitude(val2)?;
                        write_byte!(output, magnitude);
                    }
                }
            }
        }
    }

    // Fill remaining buffer with zeros.
    output.fill(0);

    Ok(())
}

fn count_run(number_of_zeros: usize, k: &mut u32, kp: &mut u32) -> u32 {
    core::iter::repeat_with(|| {
        let run = 1 << *k;
        *kp = min(*kp + UP_GR, KP_MAX);
        *k = *kp >> LS_GR;

        run
    })
    .take(number_of_zeros)
    .sum()
}

fn compute_rl_magnitude(sign_bit: u32, code_remainder: u32) -> Result<i16, RlgrError> {
    let rl_magnitude =
        i16::try_from(code_remainder + 1).map_err(|_| RlgrError::InvalidIntegralConversion("code remainder + 1"))?;

    if sign_bit != 0 {
        Ok(-rl_magnitude)
    } else {
        Ok(rl_magnitude)
    }
}

fn compute_rlgr1_magnitude(code_remainder: u32, k: &mut u32, kp: &mut u32) -> Result<i16, RlgrError> {
    if code_remainder == 0 {
        *kp = min(*kp + UQ_GR, KP_MAX);
        *k = *kp >> LS_GR;

        Ok(0)
    } else {
        *kp = kp.saturating_sub(DQ_GR);
        *k = *kp >> LS_GR;

        if !code_remainder.is_multiple_of(2) {
            Ok(-i16::try_from((code_remainder + 1) >> 1)
                .map_err(|_| RlgrError::InvalidIntegralConversion("(code remainder + 1) >> 1"))?)
        } else {
            i16::try_from(code_remainder >> 1).map_err(|_| RlgrError::InvalidIntegralConversion("code remainder >> 1"))
        }
    }
}

fn compute_rlgr3_magnitude(val: u32) -> Result<i16, RlgrError> {
    if !val.is_multiple_of(2) {
        Ok(-i16::try_from((val + 1) >> 1).map_err(|_| RlgrError::InvalidIntegralConversion("(val + 1) >> 1"))?)
    } else {
        i16::try_from(val >> 1).map_err(|_| RlgrError::InvalidIntegralConversion("val >> 1"))
    }
}

/// Number of significant bits in `code_remainder`, i.e. the width of the field
/// that follows it in RLGR3.
fn compute_n_index(code_remainder: u32) -> u32 {
    32 - code_remainder.leading_zeros()
}

fn update_parameters_according_to_number_of_ones(number_of_ones: usize, kr: &mut u32, krp: &mut u32) {
    #![expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "usize-to-u32 conversions, hot loop"
    )]

    if number_of_ones == 0 {
        *krp = (*krp).saturating_sub(2);
        *kr = *krp >> LS_GR;
    } else if number_of_ones > 1 {
        *krp = min(*krp + (number_of_ones as u32), KP_MAX);
        *kr = *krp >> LS_GR;
    }
}

#[derive(Debug, Copy, Clone, PartialEq)]
enum CompressionMode {
    RunLength,
    GolombRice,
}

impl From<u32> for CompressionMode {
    fn from(m: u32) -> Self {
        if m != 0 { Self::RunLength } else { Self::GolombRice }
    }
}

#[derive(Debug)]
pub enum RlgrError {
    Io(io::Error),
    Yuv(YuvError),
    EmptyTile,
    InvalidIntegralConversion(&'static str),
    /// The encoded tile did not fit in the buffer the caller provided.
    ///
    /// `needed` is the size the tile would have taken, so a caller that sizes
    /// its buffer on an assumed compression ratio can tell how far off it was.
    OutputTooSmall {
        needed: usize,
        available: usize,
    },
}

impl core::fmt::Display for RlgrError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Io(_) => write!(f, "IO error"),
            Self::Yuv(_) => write!(f, "YUV error"),
            Self::EmptyTile => write!(f, "the input tile is empty"),
            Self::InvalidIntegralConversion(s) => write!(f, "invalid `{s}`: out of range integral type conversion"),
            Self::OutputTooSmall { needed, available } => {
                write!(f, "encoded tile needs {needed} bytes, output buffer is {available}")
            }
        }
    }
}

impl core::error::Error for RlgrError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Yuv(error) => Some(error),
            Self::EmptyTile => None,
            Self::InvalidIntegralConversion(_) => None,
            Self::OutputTooSmall { .. } => None,
        }
    }
}

impl From<io::Error> for RlgrError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
