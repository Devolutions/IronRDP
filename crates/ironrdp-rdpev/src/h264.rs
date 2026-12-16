//! The H.264 format block of a DirectShow `avc1` media type, and the conversion of its length-prefixed samples to
//! the Annex B byte stream decoders take.
//!
//! The `avcC` record that browsers send for the same streams through multimedia redirection is parsed here too, and
//! so is the `hvcC` record of H.265 streams, whose samples are length-prefixed in the same way.
//!
//! `ironrdp-egfx` has an AVC to Annex B converter for graphics pipeline frames, but it reads 4-byte prefixes only,
//! while TSMF samples use the 1, 2 or 4 bytes the format block gives; depending on it would also bring the
//! graphics pipeline into TSMF.

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Out-of-band configuration of a length-prefixed H.264 or H.265 stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvcConfig {
    /// Size of the length prefix of each NAL unit in the samples: 1, 2 or 4 bytes.
    pub nal_length_size: usize,
    /// The parameter sets as Annex B NAL units: the sequence and picture parameter sets, and for H.265 the video
    /// parameter sets and any other units the record carries.
    pub parameter_sets: Vec<u8>,
}

/// Parses the `MPEG2VIDEOINFO` format block of a DirectShow `avc1` media type.
///
/// `dwFlags` holds the length prefix size and `dwSequenceHeader` the parameter sets, each preceded by its 16-bit
/// big-endian length.
pub fn parse_mpeg2_video_info(format: &[u8]) -> Option<AvcConfig> {
    const VIDEOINFOHEADER2_SIZE: usize = 16 /* rcSource */
        + 16 /* rcTarget */
        + 4 /* dwBitRate */
        + 4 /* dwBitErrorRate */
        + 8 /* AvgTimePerFrame */
        + 4 /* dwInterlaceFlags */
        + 4 /* dwCopyProtectFlags */
        + 4 /* dwPictAspectRatioX */
        + 4 /* dwPictAspectRatioY */
        + 4 /* dwControlFlags */
        + 4 /* dwReserved2 */
        + 40 /* bmiHeader */;
    const SEQUENCE_HEADER_SIZE_OFFSET: usize = VIDEOINFOHEADER2_SIZE + 4 /* dwStartTimeCode */;
    const FLAGS_OFFSET: usize = SEQUENCE_HEADER_SIZE_OFFSET + 4 /* cbSequenceHeader */ + 4 /* dwProfile */ + 4 /* dwLevel */;
    const SEQUENCE_HEADER_OFFSET: usize = FLAGS_OFFSET + 4 /* dwFlags */;

    let read_u32 = |offset: usize| -> Option<usize> {
        let bytes = format.get(offset..offset + 4)?;
        usize::try_from(u32::from_le_bytes(bytes.try_into().ok()?)).ok()
    };
    let header_size = read_u32(SEQUENCE_HEADER_SIZE_OFFSET)?;
    let nal_length_size = read_u32(FLAGS_OFFSET)?;
    if !matches!(nal_length_size, 1 | 2 | 4) {
        return None;
    }
    let mut header = format.get(SEQUENCE_HEADER_OFFSET..SEQUENCE_HEADER_OFFSET.checked_add(header_size)?)?;
    let mut parameter_sets = Vec::new();
    while let [high, low, rest @ ..] = header {
        let length = usize::from(u16::from_be_bytes([*high, *low]));
        if length == 0 {
            // The block is padded to a multiple of four bytes.
            break;
        }
        let unit = rest.get(..length)?;
        parameter_sets.extend_from_slice(&START_CODE);
        parameter_sets.extend_from_slice(unit);
        header = &rest[length..];
    }
    Some(AvcConfig {
        nal_length_size,
        parameter_sets,
    })
}

/// Parses an `AVCDecoderConfigurationRecord`, the `avcC` box, as browsers send it.
///
/// [ISO/IEC 14496-15] 5.3.3.1 AVC decoder configuration record.
///
/// [ISO/IEC 14496-15]: https://www.iso.org/standard/83336.html
pub fn parse_avcc(record: &[u8]) -> Option<AvcConfig> {
    let [
        version,
        _profile,
        _compatibility,
        _level,
        length_size,
        sps_count,
        rest @ ..,
    ] = record
    else {
        return None;
    };
    if *version != 1 {
        return None;
    }
    let nal_length_size = usize::from(length_size & 0b11) + 1;
    if nal_length_size == 3 {
        return None;
    }
    let mut parameter_sets = Vec::new();
    let rest = copy_parameter_sets(rest, usize::from(sps_count & 0b1_1111), &mut parameter_sets)?;
    let (pps_count, rest) = rest.split_first()?;
    copy_parameter_sets(rest, usize::from(*pps_count), &mut parameter_sets)?;
    Some(AvcConfig {
        nal_length_size,
        parameter_sets,
    })
}

/// Parses an `HEVCDecoderConfigurationRecord`, the `hvcC` box, as browsers send it.
///
/// [ISO/IEC 14496-15] 8.3.3.1 HEVC decoder configuration record.
/// Every NAL unit of the record's arrays is kept, in order.
///
/// [ISO/IEC 14496-15]: https://www.iso.org/standard/83336.html
pub fn parse_hvcc(record: &[u8]) -> Option<AvcConfig> {
    /// Offset of the byte whose low two bits are `lengthSizeMinusOne`.
    const LENGTH_SIZE_OFFSET: usize = 1 /* configurationVersion */
        + 1 /* general_profile_space, general_tier_flag, general_profile_idc */
        + 4 /* general_profile_compatibility_flags */
        + 6 /* general_constraint_indicator_flags */
        + 1 /* general_level_idc */
        + 2 /* min_spatial_segmentation_idc */
        + 1 /* parallelismType */
        + 1 /* chroma_format_idc */
        + 1 /* bit_depth_luma_minus8 */
        + 1 /* bit_depth_chroma_minus8 */
        + 2 /* avgFrameRate */;
    const ARRAYS_OFFSET: usize = LENGTH_SIZE_OFFSET + 1 /* constantFrameRate .. lengthSizeMinusOne */ + 1 /* numOfArrays */;

    if *record.first()? != 1 {
        return None;
    }
    let nal_length_size = usize::from(record.get(LENGTH_SIZE_OFFSET)? & 0b11) + 1;
    if nal_length_size == 3 {
        return None;
    }
    let array_count = *record.get(ARRAYS_OFFSET - 1)?;
    let mut rest = record.get(ARRAYS_OFFSET..)?;
    let mut parameter_sets = Vec::new();
    for _ in 0..array_count {
        // array_completeness, reserved and NAL_unit_type, then numNalus.
        let [_nal_unit_type, high, low, units @ ..] = rest else {
            return None;
        };
        rest = copy_parameter_sets(
            units,
            usize::from(u16::from_be_bytes([*high, *low])),
            &mut parameter_sets,
        )?;
    }
    Some(AvcConfig {
        nal_length_size,
        parameter_sets,
    })
}

/// Appends the NAL units of a length-prefixed sample to `out` as Annex B units.
///
/// Returns `false`, leaving `out` partly written, when a length runs past the sample.
pub fn to_annex_b(sample: &[u8], nal_length_size: usize, out: &mut Vec<u8>) -> bool {
    let mut rest = sample;
    while !rest.is_empty() {
        let Some(prefix) = rest.get(..nal_length_size) else {
            return false;
        };
        let length = prefix
            .iter()
            .fold(0usize, |length, byte| (length << 8) | usize::from(*byte));
        let Some(unit) = rest.get(nal_length_size..nal_length_size.saturating_add(length)) else {
            return false;
        };
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(unit);
        rest = &rest[nal_length_size + length..];
    }
    true
}

/// Copies `count` parameter sets, each preceded by its 16-bit big-endian length, as Annex B units.
fn copy_parameter_sets<'a>(mut data: &'a [u8], count: usize, out: &mut Vec<u8>) -> Option<&'a [u8]> {
    for _ in 0..count {
        let [high, low, rest @ ..] = data else {
            return None;
        };
        let length = usize::from(u16::from_be_bytes([*high, *low]));
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(rest.get(..length)?);
        data = &rest[length..];
    }
    Some(data)
}
