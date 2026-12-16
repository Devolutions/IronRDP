use ironrdp_rdpev::h264::{parse_avcc, parse_hvcc, parse_mpeg2_video_info, to_annex_b};

// oracle: spec ITU-T H.264 §B.1.1 (start code prefix 0x000001 before each NAL unit)
#[test]
fn length_prefixed_nal_units_become_annex_b() {
    let sample = [
        0, 0, 0, 2, 0x65, 0xAA, // 2-byte IDR slice
        0, 0, 0, 1, 0x06, // 1-byte SEI
    ];
    let mut out = Vec::new();
    assert!(to_annex_b(&sample, 4, &mut out));
    assert_eq!(out, [0, 0, 0, 1, 0x65, 0xAA, 0, 0, 0, 1, 0x06]);
}

// oracle: spec ITU-T H.264 §B.1.1 (start code prefix 0x000001 before each NAL unit)
#[test]
fn two_byte_lengths_become_annex_b() {
    let sample = [0, 2, 0x65, 0xAA, 0, 1, 0x06];
    let mut out = Vec::new();
    assert!(to_annex_b(&sample, 2, &mut out));
    assert_eq!(out, [0, 0, 0, 1, 0x65, 0xAA, 0, 0, 0, 1, 0x06]);
}

// oracle: spec ITU-T H.264 §B.1.1 (start code prefix 0x000001 before each NAL unit)
#[test]
fn a_nal_length_past_the_sample_is_rejected() {
    let mut out = Vec::new();
    assert!(!to_annex_b(&[0, 0, 0, 5, 0x65], 4, &mut out));
}

/// An `MPEG2VIDEOINFO` block: a zeroed `VIDEOINFOHEADER2`, then `dwStartTimeCode`, `cbSequenceHeader`, `dwProfile`,
/// `dwLevel`, `dwFlags` and `dwSequenceHeader`.
fn mpeg2_video_info(flags: u32, sequence_header: &[u8]) -> Vec<u8> {
    let mut format = vec![0; 112];
    format.extend_from_slice(&0u32.to_le_bytes()); // dwStartTimeCode
    format.extend_from_slice(&u32::try_from(sequence_header.len()).unwrap().to_le_bytes()); // cbSequenceHeader
    format.extend_from_slice(&100u32.to_le_bytes()); // dwProfile
    format.extend_from_slice(&31u32.to_le_bytes()); // dwLevel
    format.extend_from_slice(&flags.to_le_bytes()); // dwFlags
    format.extend_from_slice(sequence_header);
    format
}

// oracle: reference Microsoft Learn "MPEG2VIDEOINFO structure" and "H.264 Video Types" (for `avc1`, dwFlags is the NAL length size and dwSequenceHeader holds the parameter sets, each after a 2-byte big-endian length)
#[test]
fn an_avc1_format_block_gives_the_length_size_and_parameter_sets() {
    let sequence_header = [
        0, 3, 0x67, 0x64, 0x1F, // SPS
        0, 2, 0x68, 0xEE, // PPS
    ];

    let config = parse_mpeg2_video_info(&mpeg2_video_info(4, &sequence_header)).expect("valid format block");

    assert_eq!(config.nal_length_size, 4);
    assert_eq!(
        config.parameter_sets,
        [0, 0, 0, 1, 0x67, 0x64, 0x1F, 0, 0, 0, 1, 0x68, 0xEE]
    );
}

// oracle: reference Microsoft Learn "H.264 Video Types" (the NAL length size of `avc1` is 1, 2 or 4 bytes)
#[test]
fn an_avc1_format_block_with_three_byte_lengths_is_rejected() {
    assert_eq!(parse_mpeg2_video_info(&mpeg2_video_info(3, &[0, 1, 0x67])), None);
}

// oracle: mutant a sequence header length taken past the end of the format block
#[test]
fn a_sequence_header_past_the_format_block_is_rejected() {
    let mut format = mpeg2_video_info(4, &[0, 1, 0x67, 0, 1, 0x68]);
    format.truncate(format.len() - 3);

    assert_eq!(parse_mpeg2_video_info(&format), None);
}

// oracle: spec ISO/IEC 14496-15 §5.3.3.1 (AVCDecoderConfigurationRecord)
#[test]
fn an_avcc_record_gives_the_length_size_and_parameter_sets() {
    let record = [
        1,    // configurationVersion
        0x64, // AVCProfileIndication (High)
        0x00, // profile_compatibility
        0x1F, // AVCLevelIndication
        0xFD, // reserved (6 bits) | lengthSizeMinusOne = 1
        0xE1, // reserved (3 bits) | numOfSequenceParameterSets = 1
        0, 3, 0x67, 0x64, 0x1F, // sequenceParameterSetLength = 3, SPS
        1,    // numOfPictureParameterSets
        0, 2, 0x68, 0xEE, // pictureParameterSetLength = 2, PPS
    ];
    let config = parse_avcc(&record).expect("valid record");
    assert_eq!(config.nal_length_size, 2);
    assert_eq!(
        config.parameter_sets,
        [0, 0, 0, 1, 0x67, 0x64, 0x1F, 0, 0, 0, 1, 0x68, 0xEE]
    );
}

// oracle: spec ISO/IEC 14496-15 §5.3.3.1 (lengthSizeMinusOne is 0, 1 or 3)
#[test]
fn an_avcc_record_with_three_byte_lengths_is_rejected() {
    let record = [1, 0x64, 0x00, 0x1F, 0xFE, 0xE0, 0];
    assert_eq!(parse_avcc(&record), None);
}

/// An `HEVCDecoderConfigurationRecord` of a Main profile stream up to `lengthSizeMinusOne`, which takes the low two
/// bits of `length_size_byte`.
fn hvcc_header(length_size_byte: u8) -> Vec<u8> {
    let mut record = vec![
        1,    // configurationVersion
        0x01, // general_profile_space 0, general_tier_flag 0, general_profile_idc 1 (Main)
        0x60, 0x00, 0x00, 0x00, // general_profile_compatibility_flags
        0x90, 0x00, 0x00, 0x00, 0x00, 0x00, // general_constraint_indicator_flags
        0x5D, // general_level_idc (3.1)
        0xF0, 0x00, // reserved '1111'b | min_spatial_segmentation_idc 0
        0xFC, // reserved '111111'b | parallelismType 0
        0xFD, // reserved '111111'b | chroma_format_idc 1
        0xF8, // reserved '11111'b | bit_depth_luma_minus8 0
        0xF8, // reserved '11111'b | bit_depth_chroma_minus8 0
        0x00, 0x00, // avgFrameRate
    ];
    record.push(length_size_byte); // constantFrameRate, numTemporalLayers, temporalIdNested, lengthSizeMinusOne
    record
}

// oracle: spec ISO/IEC 14496-15 §8.3.3.1 (HEVCDecoderConfigurationRecord)
#[test]
fn an_hvcc_record_gives_the_length_size_and_parameter_sets() {
    let mut record = hvcc_header(0x0F); // numTemporalLayers 1, temporalIdNested 1, lengthSizeMinusOne 3
    record.extend_from_slice(&[
        3, // numOfArrays
        0xA0, 0, 1, // array_completeness 1, NAL_unit_type 32 (VPS), numNalus 1
        0, 2, 0x40, 0x01, //   nalUnitLength 2, VPS
        0xA1, 0, 1, // array_completeness 1, NAL_unit_type 33 (SPS), numNalus 1
        0, 3, 0x42, 0x01, 0x01, //   nalUnitLength 3, SPS
        0xA2, 0, 2, // array_completeness 1, NAL_unit_type 34 (PPS), numNalus 2
        0, 2, 0x44, 0x01, //   nalUnitLength 2, PPS
        0, 2, 0x44, 0x02, //   nalUnitLength 2, PPS
    ]);

    let config = parse_hvcc(&record).expect("valid record");

    assert_eq!(config.nal_length_size, 4);
    assert_eq!(
        config.parameter_sets,
        [
            0, 0, 0, 1, 0x40, 0x01, // VPS
            0, 0, 0, 1, 0x42, 0x01, 0x01, // SPS
            0, 0, 0, 1, 0x44, 0x01, // PPS
            0, 0, 0, 1, 0x44, 0x02, // PPS
        ]
    );
}

// oracle: spec ISO/IEC 14496-15 §8.3.3.1 (lengthSizeMinusOne is 0, 1 or 3)
#[test]
fn an_hvcc_record_with_three_byte_lengths_is_rejected() {
    let mut record = hvcc_header(0x0E); // lengthSizeMinusOne 2
    record.push(0); // numOfArrays

    assert_eq!(parse_hvcc(&record), None);
}

// oracle: spec ISO/IEC 14496-15 §8.3.3.1 (nalUnitLength is the length of the NAL unit that follows)
#[test]
fn an_hvcc_parameter_set_past_the_record_is_rejected() {
    let mut record = hvcc_header(0x0F);
    record.extend_from_slice(&[
        1, // numOfArrays
        0xA1, 0, 1, // NAL_unit_type 33 (SPS), numNalus 1
        0, 3, 0x42, 0x01, //   nalUnitLength 3, but 2 bytes follow
    ]);

    assert_eq!(parse_hvcc(&record), None);
}
