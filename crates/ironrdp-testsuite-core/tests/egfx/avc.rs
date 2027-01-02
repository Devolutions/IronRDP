use ironrdp_core::{Decode as _, EncodeErrorKind, ReadCursor, encode_vec};
use ironrdp_egfx::pdu::{
    Avc420BitmapStream, Avc420Region, MAX_HEVC_NAL_UNITS, QuantQuality, align_to_16, annex_b_to_avc,
    encode_avc420_bitmap_stream, encode_hevc_bitmap_stream, split_annex_b_nal_sizes,
};
use rstest::rstest;

#[test]
fn avc420_region_full_frame() {
    let region = Avc420Region::full_frame(1920, 1080, 22);
    assert_eq!(region.left, 0);
    assert_eq!(region.top, 0);
    assert_eq!(region.right, 1920);
    assert_eq!(region.bottom, 1080);
    assert_eq!(region.quantization_parameter, 22);
    assert_eq!(region.quality, 100);
}

#[test]
fn align_to_16_rounds_up_to_the_next_multiple() {
    assert_eq!(align_to_16(0), 0);
    assert_eq!(align_to_16(1), 16);
    assert_eq!(align_to_16(15), 16);
    assert_eq!(align_to_16(16), 16);
    assert_eq!(align_to_16(17), 32);
    assert_eq!(align_to_16(1920), 1920);
    assert_eq!(align_to_16(1080), 1088);
}

#[test]
fn annex_b_to_avc_3byte_start_code() {
    // NAL with 3-byte start code: 00 00 01 <NAL>
    let annex_b = [0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1E];
    let avc = annex_b_to_avc(&annex_b);

    // Should be: 4-byte length (4) + NAL data
    assert_eq!(avc.len(), 8);
    assert_eq!(&avc[0..4], &[0, 0, 0, 4]); // Length = 4
    assert_eq!(&avc[4..8], &[0x67, 0x42, 0x00, 0x1E]);
}

#[test]
fn annex_b_to_avc_4byte_start_code() {
    // NAL with 4-byte start code: 00 00 00 01 <NAL>
    let annex_b = [0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00];
    let avc = annex_b_to_avc(&annex_b);

    assert_eq!(avc.len(), 7);
    assert_eq!(&avc[0..4], &[0, 0, 0, 3]); // Length = 3
    assert_eq!(&avc[4..7], &[0x67, 0x42, 0x00]);
}

#[test]
fn annex_b_to_avc_multiple_nals() {
    // Two NAL units
    let annex_b = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, // SPS
        0x00, 0x00, 0x01, 0x68, 0xCE, // PPS with 3-byte start
    ];
    let avc = annex_b_to_avc(&annex_b);

    // First NAL: 4 bytes length + 2 bytes data
    // Second NAL: 4 bytes length + 2 bytes data
    assert!(avc.len() >= 12);
}

#[test]
fn annex_b_to_avc_empty_input_yields_empty_output() {
    let avc = annex_b_to_avc(&[]);
    assert!(avc.is_empty());
}

#[test]
fn encode_avc420_bitmap_stream_round_trips_through_decode() {
    let regions = vec![Avc420Region::full_frame(1920, 1080, 22)];
    let h264_data = [0x00, 0x00, 0x00, 0x01, 0x67]; // Minimal H.264

    let encoded = encode_avc420_bitmap_stream(&regions, &h264_data);

    // Should have: 4 bytes (nRect=1) + 8 bytes (rectangle) + 2 bytes (quant) + 5 bytes (data)
    assert_eq!(encoded.len(), 4 + 8 + 2 + 5);

    // Verify we can decode it back
    let mut cursor = ReadCursor::new(&encoded);
    let decoded = Avc420BitmapStream::decode(&mut cursor).expect("decode failed");

    assert_eq!(decoded.rectangles.len(), 1);
    assert_eq!(decoded.quant_qual_vals.len(), 1);
    assert_eq!(decoded.data, &h264_data);
}

#[test]
fn quant_quality_encodes_the_largest_qp_the_field_holds() {
    let quant_quality = QuantQuality {
        quantization_parameter: 63,
        progressive: true,
        quality: 255,
    };

    let encoded = encode_vec(&quant_quality).expect("encode QuantQuality");

    // Progressive flag in bit 7, reserved bit 6 clear, QP in bits 0 to 5.
    assert_eq!(encoded, [0b1011_1111, 255]);
}

#[rstest]
#[case::first_value_past_the_field(64)]
#[case::largest_value_of_the_type(255)]
fn quant_quality_encode_rejects_a_qp_that_does_not_fit_the_field(#[case] quantization_parameter: u8) {
    let quant_quality = QuantQuality {
        quantization_parameter,
        progressive: false,
        quality: 100,
    };

    let error = encode_vec(&quant_quality).expect_err("a QP above 63 does not fit the 6-bit field");

    assert!(matches!(
        error.kind(),
        EncodeErrorKind::InvalidField {
            field: "quantization_parameter",
            ..
        }
    ));
}

// oracle: reference crates/ironrdp-egfx/PROTOCOL.md#hevc-bitmap-stream (nalSize entries include Annex B start codes and sum to bitstream length)
#[test]
fn split_annex_b_nal_sizes_handles_3_and_4_byte_start_codes() {
    let stream = [
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0xAA, // VPS (7 bytes)
        0x00, 0x00, 0x01, 0x42, 0x01, // SPS with 3-byte start code (5 bytes)
        0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xBB, 0xCC, // IDR (8 bytes)
    ];

    let sizes = split_annex_b_nal_sizes(&stream).expect("valid Annex B HEVC stream");
    assert_eq!(sizes, vec![7, 5, 8]);
    assert_eq!(
        sizes
            .iter()
            .map(|&n| usize::try_from(n).expect("u32 fits usize"))
            .sum::<usize>(),
        stream.len()
    );
}

#[rstest]
#[case::empty(&[])]
#[case::no_start_code(&[0x40, 0x01, 0x02, 0x03])]
#[case::leading_garbage(&[0xFF, 0x00, 0x00, 0x00, 0x01, 0x40, 0x01])]
#[case::bare_start_code(&[0x00, 0x00, 0x00, 0x01])]
#[case::consecutive_start_codes(&[0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x40, 0x01])]
fn split_annex_b_nal_sizes_rejects_malformed_inputs(#[case] input: &[u8]) {
    assert_eq!(split_annex_b_nal_sizes(input), None);
}

#[test]
fn split_annex_b_nal_sizes_rejects_more_than_max_nal_units() {
    let mut stream = Vec::with_capacity((MAX_HEVC_NAL_UNITS + 1) * 5);
    for _ in 0..=MAX_HEVC_NAL_UNITS {
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x40]);
    }
    assert_eq!(split_annex_b_nal_sizes(&stream), None);
}

// oracle: reference crates/ironrdp-egfx/PROTOCOL.md#hevc-bitmap-stream (metablock, cbNalSizes, nalSize[], optional frameAttributes, bitstream)
#[test]
fn encode_hevc_bitmap_stream_layout_with_and_without_frame_attributes() {
    let regions = [Avc420Region::full_frame(1920, 1080, 20)];
    let bitstream = [
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, // 6 bytes
        0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0x99, // 7 bytes
    ];
    let metablock = encode_avc420_bitmap_stream(&regions, &[]);

    let v11_2 = encode_hevc_bitmap_stream(&regions, &bitstream, false, true).expect("v11.2 stream");
    let mut expected_v11_2 = metablock.clone();
    expected_v11_2.extend_from_slice(&8u32.to_le_bytes()); // cbNalSizes = 2 * 4
    expected_v11_2.extend_from_slice(&6u32.to_le_bytes());
    expected_v11_2.extend_from_slice(&7u32.to_le_bytes());
    expected_v11_2.extend_from_slice(&bitstream);
    assert_eq!(v11_2, expected_v11_2);

    let v11_5_key = encode_hevc_bitmap_stream(&regions, &bitstream, true, true).expect("v11.5 keyframe");
    let mut expected_key = metablock.clone();
    expected_key.extend_from_slice(&8u32.to_le_bytes());
    expected_key.extend_from_slice(&6u32.to_le_bytes());
    expected_key.extend_from_slice(&7u32.to_le_bytes());
    expected_key.push(0x01); // frameAttributes: keyframe
    expected_key.extend_from_slice(&bitstream);
    assert_eq!(v11_5_key, expected_key);

    let v11_5_delta = encode_hevc_bitmap_stream(&regions, &bitstream, true, false).expect("v11.5 delta");
    assert_eq!(v11_5_delta[metablock.len() + 12], 0x00);
}
