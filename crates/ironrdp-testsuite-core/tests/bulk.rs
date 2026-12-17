//! RDP 8 framing and profile limits around the shared graphics and bulk payload decoder.

use ironrdp_bulk::rdp8::{Rdp8Decompressor, Rdp8Error};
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

// oracle: mutant accepting a reserved 15-one length prefix through graphics framing.
#[test]
fn graphics_rejects_reserved_match_lengths() {
    let input = [0xe0, 0x24, 0x88, 0x7f, 0xff, 0x80, 6];
    assert!(matches!(
        Decompressor::new().decompress(&input, &mut Vec::new()),
        Err(ZgfxError::LengthTokenSizeTooLarge(15))
    ));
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
