//! RDP 8 framing and profile limits around the shared graphics and bulk payload decoder.

use ironrdp_bulk::rdp8::{RDP8_LITE_HISTORY_SIZE, Rdp8Decompressor, Rdp8Error, Rdp8PayloadError};
use ironrdp_graphics::zgfx::{CompressionMode, Compressor, Decompressor, ZgfxError, compress_and_wrap_egfx};

macro_rules! zgfx_asset {
    ($name:literal) => {
        include_bytes!(concat!("../../ironrdp-graphics/src/zgfx/test_assets/", $name))
    };
}

#[test]
fn rdp8_decodes_windows_egfx_captures() {
    let pairs: [(&[u8], &[u8]); 5] = [
        (zgfx_asset!("encoded.0.bin"), zgfx_asset!("decoded.0.bin")),
        (zgfx_asset!("encoded.1.bin"), zgfx_asset!("decoded.1.bin")),
        (zgfx_asset!("encoded.2.bin"), zgfx_asset!("decoded.2.bin")),
        (zgfx_asset!("encoded.3.bin"), zgfx_asset!("decoded.3.bin")),
        (zgfx_asset!("encoded.4.bin"), zgfx_asset!("decoded.4.bin")),
    ];

    // One decompressor for the whole sequence: later captures match against earlier ones.
    let mut decompressor = Rdp8Decompressor::new();
    for (i, (encoded, decoded)) in pairs.into_iter().enumerate() {
        let mut output = Vec::new();
        let written = decompressor
            .decompress(encoded, &mut output)
            .unwrap_or_else(|e| panic!("capture #{i} should decompress: {e}"));
        assert_eq!(written, decoded.len(), "capture #{i}");
        assert_eq!(output, decoded, "capture #{i}");
    }
}

#[test]
fn rdp8_decodes_ironrdp_compressor_output() {
    let text = "The quick brown fox jumps over the lazy dog. ".repeat(40).into_bytes();
    let mut noise = Vec::with_capacity(70_000);
    let mut state = 0x2545_f491u32;
    for _ in 0..noise.capacity() {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        noise.push(state.to_le_bytes()[0]);
    }
    // Larger than one 65,535-byte segment, so the compressor emits a multipart message.
    let large: Vec<u8> = text.iter().chain(&noise).copied().collect();

    let mut compressor = Compressor::new();
    let mut decompressor = Rdp8Decompressor::new();
    for (i, message) in [&text, &noise, &text, &large, &noise].into_iter().enumerate() {
        let compressed =
            compress_and_wrap_egfx(message, &mut compressor, CompressionMode::Always).expect("message should compress");

        let mut output = Vec::new();
        decompressor
            .decompress(&compressed, &mut output)
            .unwrap_or_else(|e| panic!("message #{i} should decompress: {e}"));
        assert_eq!(&output, message, "message #{i}");
    }
}

// oracle: mutant reading the zero terminator from unused bits past the declared end.
#[test]
fn match_prefix_requires_a_terminator_inside_the_segment() {
    for ones in 0usize..=14 {
        // A distance-one match starts with 10001 00001, followed by the unary length.
        let bits = 10 + ones;
        let bytes = bits.div_ceil(8);
        let padding = bytes * 8 - bits;
        for fill in [0u8, 0xff] {
            let mut input = vec![0xe0, 0x24, 0x88, 0x7f, 0xff];
            input.truncate(2 + bytes);
            let mask = (1u8 << padding) - 1;
            input[1 + bytes] = (input[1 + bytes] & !mask) | (fill & mask);
            input.push(u8::try_from(padding).unwrap());
            assert_eq!(
                Rdp8Decompressor::new().decompress(&input, &mut Vec::new()),
                Err(Rdp8Error::IncompleteBitStream {
                    needed: ones + 1,
                    remaining: ones
                })
            );
        }
    }
}

fn pack_payload(bits: &str) -> Vec<u8> {
    let mut data = vec![0; bits.len().div_ceil(8)];
    for (index, bit) in bits.bytes().enumerate() {
        data[index / 8] |= (bit - b'0') << (7 - index % 8);
    }
    data.push(u8::try_from(data.len() * 8 - bits.len()).unwrap());
    data
}

// oracle: spec MS-RDPEGFX 3.1.9.1.2.4, literal and match token tables.
#[test]
fn every_nine_bit_lookahead_selects_the_expected_token_class() {
    for word in 0u16..512 {
        let mut decoder = Rdp8Decompressor::new_lite();
        let data = pack_payload(&format!("{word:09b}"));
        let mut output = Vec::new();
        let result = decoder.decompress_payload(&data, true, &mut output);
        match word {
            0..=255 => {
                assert_eq!(result, Ok(1), "{word:09b}");
                assert_eq!(output, [u8::try_from(word).unwrap()], "{word:09b}");
            }
            256..=271 | 383 => assert_eq!(
                result,
                Err(Rdp8PayloadError::Bitstream(Rdp8Error::TokenNotFound)),
                "{word:09b}"
            ),
            272..=382 => assert!(
                matches!(
                    result,
                    Err(Rdp8PayloadError::Bitstream(Rdp8Error::IncompleteBitStream { .. }))
                ),
                "{word:09b}"
            ),
            _ => {
                let expected = match word {
                    384..=415 => [0, 1][usize::from(word - 384) / 16],
                    416..=439 => [2, 3, 255][usize::from(word - 416) / 8],
                    440..=503 => {
                        [4, 5, 6, 7, 8, 9, 10, 11, 58, 59, 60, 61, 62, 63, 64, 128][usize::from(word - 440) / 4]
                    }
                    _ => [12, 56, 57, 102][usize::from(word - 504) / 2],
                };
                assert_eq!(output, [expected], "{word:09b}");
            }
        }
    }
}

// oracle: spec MS-RDPEGFX 3.1.9.1.2.4 reserves lengths with more than 14 leading ones.
#[test]
fn graphics_reports_reserved_match_lengths_at_every_alignment() {
    for offset in 0..8 {
        // Each inline literal shifts the following distance-one token by one bit.
        let literals = "000000000".repeat(offset);
        for ones in [15, 16, 19, 70] {
            let mut decoder = Decompressor::new();
            let mut input = vec![0xe0, 0x24];
            input.extend(pack_payload(&format!("{literals}1000100001{}0", "1".repeat(ones))));
            assert!(matches!(
                decoder.decompress(&input, &mut Vec::new()),
                Err(ZgfxError::LengthTokenSizeTooLarge(count)) if count == ones
            ));
        }
    }
}

// oracle: reference a linear history growing one byte at a time across the Lite ring boundary.
#[test]
fn overlapping_matches_wrap_at_every_alignment() {
    let seed: Vec<_> = (0..=250u8).cycle().take(RDP8_LITE_HISTORY_SIZE).collect();
    for offset in 0..8 {
        let literals = "010101010".repeat(offset);
        for distance in (1..=31).chain([RDP8_LITE_HISTORY_SIZE]) {
            let code = if distance == RDP8_LITE_HISTORY_SIZE {
                // The 14-bit distance range starts at 5792.
                format!("101100{:014b}", distance - 5792)
            } else {
                format!("10001{distance:05b}")
            };
            for (length, suffix) in [
                (3, "0"),
                (7, "1011"),
                (16, "11100000"),
                (31, "11101111"),
                (4096, "111111111110000000000000"),
            ] {
                let mut decoder = Rdp8Decompressor::new_lite();
                let mut output = Vec::new();
                decoder.decompress_payload(&seed, false, &mut output).unwrap();
                let mut expected = seed.clone();
                expected.extend(core::iter::repeat_n(0xaa, offset));
                for _ in 0..length {
                    expected.push(expected[expected.len() - distance]);
                }
                let data = pack_payload(&format!("{literals}{code}{suffix}"));
                decoder.decompress_payload(&data, true, &mut output).unwrap();
                assert_eq!(output, expected);
            }
        }
    }
}

// oracle: mutant recording rejected raw bytes in the history or counting the header against the limit.
#[test]
fn graphics_checks_the_raw_limit_before_updating_history() {
    const LIMIT: usize = 64 * 1024 * 1024;
    let mut decoder = Decompressor::new();
    let mut input = vec![0xab; LIMIT + 2];
    input[..2].copy_from_slice(&[0xe0, 0x04]);
    let mut output = Vec::new();
    assert_eq!(decoder.decompress(&input, &mut output).unwrap(), LIMIT);
    output.clear();
    input.push(0xcd);
    assert!(matches!(
        decoder.decompress(&input, &mut output),
        Err(ZgfxError::SegmentDecompressedSizeExceedsLimit { decompressed, limit: LIMIT }) if decompressed == LIMIT + 1
    ));
    assert!(output.is_empty());
    // Copy three bytes at distance one from the last accepted segment.
    decoder.decompress(&[0xe0, 0x24, 0x88, 0x40, 5], &mut output).unwrap();
    assert_eq!(output, [0xab; 3]);
}

proptest::proptest! {
    // oracle: reference overlapping copies from a linear byte stream across the Lite history wrap.
    #[test]
    fn match_copies_follow_a_linear_history(
        seed in proptest::collection::vec(proptest::num::u8::ANY, 32..=512),
        position in 0usize..32,
        distance in 1usize..=31,
        length in 4usize..=4096,
    ) {
        let mut decoder = Rdp8Decompressor::new_lite();
        let mut output = Vec::new();
        let history: Vec<_> = seed.iter().copied().cycle().take(RDP8_LITE_HISTORY_SIZE).collect();
        decoder.decompress_payload(&history, false, &mut output).unwrap();
        decoder.decompress_payload(&seed[..position], false, &mut output).unwrap();
        let mut expected = output.clone();
        for _ in 0..length {
            expected.push(expected[expected.len() - distance]);
        }
        let width = usize::try_from(length.ilog2()).unwrap();
        let value = length - (1 << width);
        let bits = format!("10001{distance:05b}{}0{value:0width$b}", "1".repeat(width - 1));
        decoder.decompress_payload(&pack_payload(&bits), true, &mut output).unwrap();
        proptest::prop_assert_eq!(output, expected);
    }
}
