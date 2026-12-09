//! GSM 6.10 (`WAVE_FORMAT_GSM610`) decoder tests.
//!
//! `test_data/audio/gsm610_mono.wav` holds eight blocks encoded by FFmpeg 9.1 with libgsm
//! (`-c:a libgsm_ms`) from an 8 kHz chirp followed by a full-scale square wave, and
//! `gsm610_mono.decoded.s16` holds libgsm's decoding of it (FFmpeg's own `gsm_ms` decoder produces
//! the same samples). `gsm610_zero.decoded.s16` holds libgsm's decoding of two all-zero blocks,
//! which FFmpeg's `gsm_ms` decoder also produces.
//! `gsm610_lar_sweep.wav` holds 32 blocks built by hand so that frame `f` codes every `LARc[i]` as `f` modulo
//! its range: the 64 frames walk every value of every index.
//! Its subframes likewise walk every `xmaxc`, `bc` and `Mc` value and every `Nc` value, the lags below 40 included.
//! `gsm610_lar_sweep.decoded.s16` holds libgsm's decoding of it.
//! FFmpeg's `gsm_ms` decoder departs from libgsm from the 14th frame of this file on, so libgsm is the reference.
//! GSM 06.10 defines the decoder bit-exactly, so the output must match.

use ironrdp_rdpsnd::codec::{self, AudioDecoder, AudioEncoder, CodecError};
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use rstest::rstest;

use super::codec::{parse_wav, samples};

const BLOCK_SIZE: usize = 65;
const SAMPLES_PER_BLOCK: usize = 320;

fn decode(data: &[u8]) -> Result<Vec<i16>, CodecError> {
    let mut out = Vec::new();
    AudioDecoder::new(&codec::gsm610_format(8000))
        .unwrap()
        .decode(data, &mut out)
        .map(|()| out)
}

// oracle: reference libgsm 1.0 (via FFmpeg 9.1 libgsm_ms) vector in crates/ironrdp-testsuite-core/test_data/audio
#[test]
fn decoder_matches_libgsm() {
    let (format, data) = parse_wav(include_bytes!("../../test_data/audio/gsm610_mono.wav"));
    let reference = samples(include_bytes!("../../test_data/audio/gsm610_mono.decoded.s16"));
    let mut decoder = AudioDecoder::new(&format).unwrap();

    let mut pcm = Vec::new();
    decoder.decode(data, &mut pcm).unwrap();

    assert_eq!(format, codec::gsm610_format(8000));
    assert_eq!(pcm, reference);
}

// oracle: reference libgsm 1.0 (via FFmpeg 9.1 libgsm_ms) vector in crates/ironrdp-testsuite-core/test_data/audio
#[test]
fn decoder_carries_filter_state_across_calls() {
    // GSM frames continue the previous frame's filters, so decoding one block per call must match
    // decoding the whole stream at once.
    let (format, data) = parse_wav(include_bytes!("../../test_data/audio/gsm610_mono.wav"));
    let reference = samples(include_bytes!("../../test_data/audio/gsm610_mono.decoded.s16"));
    let mut decoder = AudioDecoder::new(&format).unwrap();

    let mut pcm = Vec::new();
    for block in data.chunks(BLOCK_SIZE) {
        decoder.decode(block, &mut pcm).unwrap();
    }

    assert_eq!(pcm, reference);
}

// oracle: reference libgsm 1.0 (via FFmpeg 9.1 libgsm_ms) vector gsm610_lar_sweep.decoded.s16 in crates/ironrdp-testsuite-core/test_data/audio
#[test]
fn every_coded_parameter_value_decodes_like_libgsm() {
    let (format, data) = parse_wav(include_bytes!("../../test_data/audio/gsm610_lar_sweep.wav"));
    let reference = samples(include_bytes!("../../test_data/audio/gsm610_lar_sweep.decoded.s16"));

    let decoded = decode(data).unwrap();

    assert_eq!(format, codec::gsm610_format(8000));
    assert_eq!(decoded, reference);
}

// oracle: reference libgsm 1.0 (via FFmpeg 9.1 libgsm_ms) vector gsm610_zero.decoded.s16 in crates/ironrdp-testsuite-core/test_data/audio
#[test]
fn all_zero_blocks_decode_like_libgsm() {
    // An all-zero frame is not silence: LARc = 0 is the most negative log-area ratio and
    // xMc = 0 the most negative pulse, so the decoder rings with a growing negative offset.
    let reference = samples(include_bytes!("../../test_data/audio/gsm610_zero.decoded.s16"));

    let decoded = decode(&[0u8; 2 * BLOCK_SIZE]).unwrap();

    assert_eq!(decoded, reference);
}

// oracle: spec ETSI EN 300 961 Table 1.1 (a 260-bit frame codes 20 ms, 160 samples at 8 kHz)
// oracle: reference FFmpeg 9.1 libgsm_ms WAVEFORMATEX (65-byte blocks of two frames, 320 samples)
#[rstest]
#[case::empty(0, 0)]
#[case::one_block(BLOCK_SIZE, SAMPLES_PER_BLOCK)]
#[case::three_blocks(3 * BLOCK_SIZE, 3 * SAMPLES_PER_BLOCK)]
fn whole_blocks_decode_to_320_samples_each(#[case] length: usize, #[case] expected: usize) {
    assert_eq!(decode(&vec![0x5A; length]).unwrap().len(), expected);
}

// oracle: mutant partial blocks read past the end of the data or emitted as half frames
#[rstest]
#[case::shorter_than_a_block(BLOCK_SIZE - 1)]
#[case::half_a_block(33)]
#[case::one_byte_over(BLOCK_SIZE + 1)]
#[case::one_byte_short_of_two(2 * BLOCK_SIZE - 1)]
fn partial_blocks_are_rejected(#[case] length: usize) {
    let mut out = vec![7];

    let result = AudioDecoder::new(&codec::gsm610_format(8000))
        .unwrap()
        .decode(&vec![0xA5; length], &mut out);

    assert!(matches!(result, Err(CodecError::InvalidData(_))));
    assert_eq!(out, [7]);
}

// oracle: reference FFmpeg 9.1 libgsm_ms WAVEFORMATEX (the Windows GSM 6.10 layout: 65-byte blocks, 320 samples)
#[test]
fn gsm610_format_matches_windows_codec() {
    let format = codec::gsm610_format(8000);

    assert_eq!(
        format,
        AudioFormat {
            format: WaveFormat::GSM610,
            n_channels: 1,
            n_samples_per_sec: 8000,
            n_avg_bytes_per_sec: 1625,
            n_block_align: 65,
            bits_per_sample: 0,
            data: Some(vec![0x40, 0x01]),
        }
    );
    assert!(AudioDecoder::supports(&format));
}

// oracle: mutant decoder built for GSM layouts it cannot decode, or an encoder advertised
#[rstest]
#[case::stereo(AudioFormat { n_channels: 2, ..codec::gsm610_format(8000) })]
#[case::wrong_block_align(AudioFormat { n_block_align: 64, ..codec::gsm610_format(8000) })]
#[case::wrong_samples_per_block(AudioFormat { data: Some(vec![0xA0, 0x00]), ..codec::gsm610_format(8000) })]
#[case::truncated_extra_data(AudioFormat { data: Some(vec![0x40]), ..codec::gsm610_format(8000) })]
fn unsupported_gsm610_formats_are_rejected(#[case] format: AudioFormat) {
    assert!(!AudioDecoder::supports(&format));
}

// oracle: spec MS-RDPEA §2.2.2.1.1 (the data field is cbSize bytes long, so it may be empty)
#[test]
fn gsm610_format_without_extra_data_is_accepted() {
    let format = AudioFormat {
        data: None,
        ..codec::gsm610_format(8000)
    };

    assert!(AudioDecoder::supports(&format));
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:server/common/server.c (GSM 6.10 formats sent by a Windows 10 server)
#[rstest]
#[case::khz_44(44_100, 8957)]
#[case::khz_22(22_050, 4478)]
#[case::khz_11(11_025, 2239)]
#[case::khz_8(8_000, 1625)]
fn windows_server_gsm610_formats_are_decodable(#[case] sample_rate: u32, #[case] average_bytes_per_second: u32) {
    let format = codec::gsm610_format(sample_rate);

    assert_eq!(format.n_avg_bytes_per_sec, average_bytes_per_second);
    assert!(AudioDecoder::supports(&format));
}

// oracle: mutant encoder advertised for a codec that only decodes
#[test]
fn gsm610_has_no_encoder() {
    let format = codec::gsm610_format(8000);

    assert!(!AudioEncoder::supports(&format));
    assert!(matches!(AudioEncoder::new(&format), Err(CodecError::InvalidFormat(_))));
}

// oracle: spec ETSI EN 300 961 §5.1, "Data representation and arithmetic operations" (add, sub and the other operations saturate instead of overflowing)
// oracle: spec ETSI EN 300 961 Table 1.1 (each 260-bit frame codes 160 samples)
// oracle: spec ETSI EN 300 961 §5.3.7, "Truncation of the output variable" (the three low bits are zero)
// oracle: spec ETSI EN 300 961 §5.3.2 and §5.3.5 (the decoder state carries over to the next sub-segment and frame)
#[test]
fn arbitrary_blocks_decode_without_overflow() {
    // Arbitrary frames drive every saturating path (LARs, long-term gains, lattice filter).
    // The decoder runs with overflow checks in tests, so a missed saturation panics here.
    // Every output sample is 13-bit audio upscaled to 16 bits, so its three low bits are zero.
    use proptest::prelude::*;

    proptest!(|(
        data in (1usize..8).prop_flat_map(|blocks| proptest::collection::vec(any::<u8>(), blocks * BLOCK_SIZE)),
    )| {
        let whole = decode(&data).unwrap();
        let mut decoder = AudioDecoder::new(&codec::gsm610_format(8000)).unwrap();
        let mut block_by_block = Vec::new();
        for block in data.chunks(BLOCK_SIZE) {
            decoder.decode(block, &mut block_by_block).unwrap();
        }

        prop_assert_eq!(whole.len(), data.len() / BLOCK_SIZE * SAMPLES_PER_BLOCK);
        prop_assert!(whole.iter().all(|sample| sample & 7 == 0));
        prop_assert_eq!(block_by_block, whole);
    });
}
