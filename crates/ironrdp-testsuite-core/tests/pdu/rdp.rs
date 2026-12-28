use ironrdp_core::{Encode as _, decode, encode_vec};
use ironrdp_pdu::rdp::capability_sets::DemandActive;
use ironrdp_pdu::rdp::client_info::{ClientInfo, ClientInfoFlags};
use ironrdp_pdu::rdp::headers::ShareDataPdu;
use ironrdp_testsuite_core::capsets::*;
use ironrdp_testsuite_core::client_info::*;
use ironrdp_testsuite_core::rdp::*;

#[test]
fn from_buffer_correctly_parses_rdp_pdu_client_info() {
    let buf = CLIENT_INFO_PDU_BUFFER;

    assert_eq!(CLIENT_INFO_PDU.clone(), decode(buf.as_slice()).unwrap());
}

#[test]
fn from_buffer_correctly_parses_rdp_pdu_server_license() {
    assert_eq!(*SERVER_LICENSE_PDU, decode(&SERVER_LICENSE_BUFFER).unwrap());
}

#[test]
fn from_buffer_correctly_parses_rdp_pdu_server_demand_active() {
    let buf = SERVER_DEMAND_ACTIVE_PDU_BUFFER;

    assert_eq!(SERVER_DEMAND_ACTIVE_PDU.clone(), decode(buf.as_slice()).unwrap());
}

#[test]
fn from_buffer_correctly_parses_rdp_pdu_client_demand_active() {
    let buf = CLIENT_DEMAND_ACTIVE_PDU_BUFFER;

    assert_eq!(CLIENT_DEMAND_ACTIVE_PDU.clone(), decode(buf.as_slice()).unwrap());
}

#[test]
fn from_buffer_correctly_parses_rdp_pdu_client_synchronize() {
    let buf = CLIENT_SYNCHRONIZE_BUFFER.as_ref();

    assert_eq!(CLIENT_SYNCHRONIZE.clone(), decode(buf).unwrap());
}

#[test]
fn from_buffer_correctly_parses_rdp_pdu_client_control_cooperate() {
    let buf = CONTROL_COOPERATE_BUFFER.as_ref();

    assert_eq!(CONTROL_COOPERATE.clone(), decode(buf).unwrap());
}

#[test]
fn from_buffer_correctly_parses_rdp_pdu_client_control_request_control() {
    let buf = CONTROL_REQUEST_CONTROL_BUFFER.as_ref();

    assert_eq!(CONTROL_REQUEST_CONTROL.clone(), decode(buf).unwrap());
}

#[test]
fn from_buffer_correctly_parses_rdp_pdu_server_control_granted_control() {
    let buf = SERVER_GRANTED_CONTROL_BUFFER.as_ref();

    assert_eq!(SERVER_GRANTED_CONTROL.clone(), decode(buf).unwrap());
}

#[test]
fn from_buffer_correctly_parses_rdp_pdu_client_font_list() {
    let buf = CLIENT_FONT_LIST_BUFFER.as_ref();

    assert_eq!(CLIENT_FONT_LIST.clone(), decode(buf).unwrap());
}

#[test]
fn from_buffer_correctly_parses_rdp_pdu_server_font_map() {
    let buf = SERVER_FONT_MAP_BUFFER.as_ref();

    assert_eq!(SERVER_FONT_MAP.clone(), decode(buf).unwrap());
}

#[test]
fn from_header_only_buffer_defaults_rdp_pdu_server_font_map() {
    let buf = &SERVER_FONT_MAP_BUFFER[..18];

    assert_eq!(SERVER_FONT_MAP.clone(), decode(buf).unwrap());
}

/// VirtualBox's VRDP declares `totalLength` as the size of the two headers (18) and does not
/// count the 8-byte Font Map body that follows it, so the PDU is complete but under-declared.
#[test]
fn from_buffer_with_under_declared_total_length_parses_rdp_pdu_server_font_map() {
    let mut buf = SERVER_FONT_MAP_BUFFER;
    buf[0] = 18;

    assert_eq!(SERVER_FONT_MAP.clone(), decode(buf.as_ref()).unwrap());
}

/// A header-only Server Font Map that declares its own length honestly: 18 bytes sent, 18
/// declared. The decoder supports this compatibility encoding by substituting default Font Map
/// fields when the body is absent.
///
/// It is pinned separately because `ShareDataPdu::from_type` defaults a `FontPdu` in when the
/// cursor is empty, so the re-encoded size is 26 and comparing 18 against it rejected the PDU.
/// Anyone reinstating a comparison against the re-encoded size will fail here. The neighbouring
/// `from_header_only_buffer_defaults` test does not cover it — its fixture still declares 26.
#[test]
fn from_header_only_buffer_with_matching_total_length_parses_rdp_pdu_server_font_map() {
    let mut buf = SERVER_FONT_MAP_BUFFER[..18].to_vec();
    buf[0] = 18;

    assert_eq!(SERVER_FONT_MAP.clone(), decode(buf.as_slice()).unwrap());
}

#[test]
fn from_buffer_rejects_other_under_declared_total_lengths_for_server_font_map() {
    for total_length in (0u16..26).filter(|length| *length != 18) {
        let mut buf = SERVER_FONT_MAP_BUFFER;
        buf[..2].copy_from_slice(&total_length.to_le_bytes());

        assert!(
            decode::<ironrdp_pdu::rdp::headers::ShareControlHeader>(buf.as_ref()).is_err(),
            "accepted Server Font Map with totalLength {total_length}"
        );
    }
}

#[test]
fn from_header_only_buffer_rejects_rdp_pdu_client_font_list() {
    assert!(decode::<ironrdp_pdu::rdp::headers::ShareControlHeader>(&CLIENT_FONT_LIST_BUFFER[..18]).is_err());
}

// VirtualBox's VRDP declares `totalLength` as 24 on a complete 8550-byte slow-path pointer update.
// oracle: regression #1536
#[test]
fn from_buffer_with_under_declared_total_length_parses_rdp_pdu_pointer() {
    use ironrdp_core::ReadCursor;
    use ironrdp_pdu::pointer::{Point16, PointerUpdateData};
    use ironrdp_pdu::rdp::headers::{ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu};

    let hot_spot = Point16 { x: 2, y: 3 };
    let encoded = vrdp_pointer_pdu(hot_spot);
    assert_eq!(encoded.len(), 8_550);

    let decoded: ShareControlHeader =
        decode(&encoded).expect("complete VRDP pointer update with under-declared totalLength");

    let ShareControlPdu::Data(ShareDataHeader {
        share_data_pdu: ShareDataPdu::Pointer(data),
        ..
    }) = decoded.share_control_pdu
    else {
        panic!("expected a Pointer Share Data PDU");
    };
    let mut cursor = ReadCursor::new(&data);
    let pointer = ironrdp_pdu::slow_path::decode_slow_path_pointer(&mut cursor).expect("complete pointer payload");
    assert!(matches!(
        pointer,
        PointerUpdateData::New(attr)
            if attr.xor_bpp == 32
                && attr.color_pointer.hot_spot == hot_spot
                && attr.color_pointer.width == VRDP_POINTER_WIDTH
                && attr.color_pointer.height == VRDP_POINTER_HEIGHT
                && attr.color_pointer.xor_mask.len() == 8_208
                && attr.color_pointer.and_mask.len() == 304
    ));
    assert!(cursor.is_empty());
}

// MS-RDPBCGR 2.2.9.1.1.4 defines `TS_PTRMSGTYPE_COLOR` (0x0006) as the 24-bpp slow-path pointer
// shape update (`TS_COLORPOINTERATTRIBUTE`).
// oracle: spec MS-RDPBCGR §2.2.9.1.1.4.4
#[test]
fn from_buffer_with_under_declared_total_length_parses_rdp_pdu_color_pointer() {
    use ironrdp_core::ReadCursor;
    use ironrdp_pdu::pointer::{ColorPointerAttribute, Point16, PointerUpdateData};
    use ironrdp_pdu::rdp::headers::{
        ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, VRDP_POINTER_DECLARED_LENGTH,
    };

    let color_pointer = ColorPointerAttribute {
        cache_index: 1,
        hot_spot: Point16 { x: 0, y: 0 },
        width: 1,
        height: 1,
        xor_mask: &[0x10, 0x20, 0x30, 0x00],
        and_mask: &[0x80, 0x00],
    };
    let mut payload = vec![
        0x06, 0x00, // messageType (TS_PTRMSGTYPE_COLOR)
        0x00, 0x00, // pad2Octets
    ];
    payload.extend(encode_vec(&color_pointer).unwrap());
    let encoded = data_pdu_declaring(u16::try_from(VRDP_POINTER_DECLARED_LENGTH).unwrap(), 0x1B, &payload);

    let decoded: ShareControlHeader =
        decode(&encoded).expect("complete Color pointer update with under-declared totalLength");

    let ShareControlPdu::Data(ShareDataHeader {
        share_data_pdu: ShareDataPdu::Pointer(data),
        ..
    }) = decoded.share_control_pdu
    else {
        panic!("expected a Pointer Share Data PDU");
    };
    let mut cursor = ReadCursor::new(&data);
    let pointer = ironrdp_pdu::slow_path::decode_slow_path_pointer(&mut cursor).expect("complete color pointer");
    assert_eq!(pointer, PointerUpdateData::Color(color_pointer));
    assert!(cursor.is_empty());
}

// MS-RDPBCGR 2.2.9.1.1.4.4 (encapsulated by `colorPtrAttr` in 2.2.9.1.1.4.5) defines the trailing
// `pad (1 byte)` field: "An optional 8-bit, unsigned integer. Padding. Values in this field MUST be ignored."
// oracle: spec MS-RDPBCGR §2.2.9.1.1.4.4
#[test]
fn from_buffer_with_optional_pad_and_under_declared_total_length_parses_rdp_pdu_pointer() {
    use ironrdp_pdu::pointer::Point16;
    use ironrdp_pdu::rdp::headers::ShareControlHeader;

    let mut encoded = vrdp_pointer_pdu(Point16 { x: 0, y: 0 });
    encoded.push(0x00);

    decode::<ShareControlHeader>(&encoded).expect("one optional pointer padding octet is valid");
}

// MS-RDPBCGR 2.2.9.1.1.4.4 defines at most one optional `pad (1 byte)` octet after `andMaskData`.
// oracle: spec MS-RDPBCGR §2.2.9.1.1.4.4
#[test]
fn from_buffer_rejects_extra_trailing_bytes_on_under_declared_pointer() {
    use ironrdp_pdu::pointer::Point16;
    use ironrdp_pdu::rdp::headers::ShareControlHeader;

    let mut encoded = vrdp_pointer_pdu(Point16 { x: 0, y: 0 });
    encoded.extend_from_slice(&[0x00, 0x00]);

    decode::<ShareControlHeader>(&encoded).expect_err("more than one trailing byte is not optional padding");
}

// oracle: spec MS-RDPBCGR §3.2.5.2
#[rstest::rstest]
#[case::zero(0)]
#[case::min_nonzero(1)]
#[case::below_headers(17)]
#[case::header_only(18)]
#[case::below_vrdp(23)]
#[case::above_vrdp(25)]
#[case::one_below_actual(8_549)]
fn from_buffer_rejects_other_under_declared_total_lengths_for_pointer(#[case] total_length: u16) {
    use ironrdp_pdu::pointer::Point16;
    use ironrdp_pdu::rdp::headers::ShareControlHeader;

    let mut encoded = vrdp_pointer_pdu(Point16 { x: 0, y: 0 });
    encoded[..2].copy_from_slice(&total_length.to_le_bytes());

    let error = decode::<ShareControlHeader>(&encoded).expect_err("unexpected under-declared pointer totalLength");

    assert!(matches!(
        error.kind(),
        ironrdp_core::DecodeErrorKind::NotEnoughBytes { received, .. } if *received == usize::from(total_length)
    ));
}

// System and Position updates carry no shape attribute body, and Large pointer updates are defined
// only for Fast-Path (MS-RDPBCGR 2.2.9.1.1.4 vs 2.2.9.1.2.1.11), so none may use VRDP's 24-byte
// slow-path pointer shape carve-out.
// oracle: spec MS-RDPBCGR §2.2.9.1.1.4
#[rstest::rstest]
#[case::system(&[0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00])]
#[case::position(&[0x03, 0x00, 0x00, 0x00, 0x40, 0x00, 0x80, 0x00])]
#[case::large(&[
    0x09, 0x00, 0x00, 0x00, // messageType (Large) + pad2Octets
    24, 0x00, // xorBpp
    0x00, 0x00, // cacheIndex
    0x00, 0x00, 0x00, 0x00, // hotSpot
    0x01, 0x00, 0x01, 0x00, // width = 1, height = 1
    0x02, 0x00, 0x00, 0x00, // lengthAndMask = 2
    0x04, 0x00, 0x00, 0x00, // lengthXorMask = 4
    0xFF, 0xFF, 0xFF, 0x00, // xorMaskData
    0x80, 0x00, // andMaskData
])]
fn from_buffer_rejects_non_slow_path_shape_pointers_with_vrdp_total_length(#[case] pointer_payload: &[u8]) {
    use ironrdp_pdu::rdp::headers::ShareControlHeader;

    let encoded = data_pdu_declaring(24, 0x1B, pointer_payload);

    decode::<ShareControlHeader>(&encoded).expect_err("non-slow-path-shape pointer updates must be rejected");
}

// oracle: spec MS-RDPBCGR §2.2.9.1.1.4.4
#[test]
fn from_buffer_rejects_truncated_pointer_with_vrdp_total_length() {
    use ironrdp_pdu::pointer::Point16;
    use ironrdp_pdu::rdp::headers::ShareControlHeader;

    let mut encoded = vrdp_pointer_pdu(Point16 { x: 0, y: 0 });
    encoded.pop();

    decode::<ShareControlHeader>(&encoded).expect_err("truncated pointer mask must fail");
}

// oracle: spec MS-RDPBCGR §2.2.9.1.1.4
#[test]
fn from_buffer_rejects_invalid_pointer_message_type_with_vrdp_total_length() {
    use ironrdp_pdu::pointer::Point16;
    use ironrdp_pdu::rdp::headers::ShareControlHeader;

    let mut encoded = vrdp_pointer_pdu(Point16 { x: 0, y: 0 });
    encoded[18..20].copy_from_slice(&0xFFFFu16.to_le_bytes());

    decode::<ShareControlHeader>(&encoded).expect_err("unknown pointer messageType must fail");
}

// oracle: spec MS-RDPBCGR §3.2.5.2
#[test]
fn from_buffer_rejects_compressed_pointer_with_vrdp_total_length() {
    use ironrdp_pdu::pointer::Point16;
    use ironrdp_pdu::rdp::headers::{CompressionFlags, ShareControlHeader};

    let mut encoded = vrdp_pointer_pdu(Point16 { x: 0, y: 0 });
    encoded[15] = CompressionFlags::COMPRESSED.bits();

    decode::<ShareControlHeader>(&encoded).expect_err("compressed pointer payload cannot be validated before decode");
}

// oracle: spec MS-RDPBCGR §3.2.5.2
#[test]
fn from_buffer_rejects_non_pointer_data_pdu_with_vrdp_total_length() {
    use ironrdp_pdu::rdp::headers::ShareControlHeader;

    let encoded = data_pdu_declaring(24, 0x22, &[0x00; 8]);

    decode::<ShareControlHeader>(&encoded).expect_err("Play Sound PDU must not use VRDP pointer exception");
}

// oracle: spec MS-RDPBCGR §2.2.8.1.1.1.1
#[test]
fn over_declared_total_length_consumes_trailing_padding() {
    use ironrdp_core::{Decode as _, ReadCursor};
    use ironrdp_pdu::rdp::headers::ShareControlHeader;

    let with_padding = data_pdu_declaring(22, 0x25, &[0x00; 4]);
    let mut cursor = ReadCursor::new(&with_padding);

    ShareControlHeader::decode(&mut cursor).expect("declared trailing padding is present");
    assert!(cursor.is_empty(), "declared trailing padding must be consumed");
}

// oracle: spec MS-RDPBCGR §3.2.5.2
#[test]
fn over_declared_total_length_rejects_missing_padding() {
    use ironrdp_pdu::rdp::headers::ShareControlHeader;

    let missing_padding = data_pdu_declaring(22, 0x25, &[]);

    decode::<ShareControlHeader>(&missing_padding).expect_err("declared padding is missing from the buffer");
}

#[test]
fn from_buffer_correctly_parses_rdp_pdu_server_monitor_layout() {
    let buf = MONITOR_LAYOUT_PDU_BUFFER.clone();

    assert_eq!(MONITOR_LAYOUT_PDU.clone(), decode(buf.as_slice()).unwrap());
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_client_info() {
    let buf = encode_vec(&*CLIENT_INFO_PDU).unwrap();
    assert_eq!(buf, CLIENT_INFO_PDU_BUFFER.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_server_license() {
    let buf = encode_vec(&*SERVER_LICENSE_PDU).unwrap();

    assert_eq!(SERVER_LICENSE_BUFFER.as_ref(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_server_demand_active() {
    let buf = encode_vec(&*SERVER_DEMAND_ACTIVE_PDU).unwrap();
    assert_eq!(buf, SERVER_DEMAND_ACTIVE_PDU_BUFFER.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_client_demand_active() {
    let buf = encode_vec(&*CLIENT_DEMAND_ACTIVE_PDU).unwrap();
    assert_eq!(buf, CLIENT_DEMAND_ACTIVE_PDU_BUFFER.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_client_synchronize() {
    let pdu = CLIENT_SYNCHRONIZE.clone();
    let expected_buf = CLIENT_SYNCHRONIZE_BUFFER.to_vec();

    let buf = encode_vec(&pdu).unwrap();

    assert_eq!(expected_buf, buf);
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_client_control_cooperate() {
    let pdu = CONTROL_COOPERATE.clone();
    let expected_buf = CONTROL_COOPERATE_BUFFER.to_vec();

    let buf = encode_vec(&pdu).unwrap();

    assert_eq!(expected_buf, buf);
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_client_control_request_control() {
    let pdu = CONTROL_REQUEST_CONTROL.clone();
    let expected_buf = CONTROL_REQUEST_CONTROL_BUFFER.to_vec();

    let buf = encode_vec(&pdu).unwrap();

    assert_eq!(expected_buf, buf);
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_server_control_granted_control() {
    let pdu = SERVER_GRANTED_CONTROL.clone();
    let expected_buf = SERVER_GRANTED_CONTROL_BUFFER.to_vec();

    let buf = encode_vec(&pdu).unwrap();

    assert_eq!(expected_buf, buf);
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_client_font_list() {
    let pdu = CLIENT_FONT_LIST.clone();
    let expected_buf = CLIENT_FONT_LIST_BUFFER.to_vec();

    let buf = encode_vec(&pdu).unwrap();

    assert_eq!(expected_buf, buf);
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_server_font_map() {
    let pdu = SERVER_FONT_MAP.clone();
    let expected_buf = SERVER_FONT_MAP_BUFFER.to_vec();

    let buf = encode_vec(&pdu).unwrap();

    assert_eq!(expected_buf, buf);
}

#[test]
fn to_buffer_correctly_serializes_rdp_pdu_server_monitor_layout() {
    let pdu = MONITOR_LAYOUT_PDU.clone();
    let expected_buf = MONITOR_LAYOUT_PDU_BUFFER.to_vec();

    let buf = encode_vec(&pdu).unwrap();

    assert_eq!(expected_buf, buf);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_client_info() {
    let pdu = CLIENT_INFO_PDU.clone();
    let expected_buf_len = CLIENT_INFO_PDU_BUFFER.len();

    let len = pdu.size();

    assert_eq!(expected_buf_len, len);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_server_license() {
    let len = SERVER_LICENSE_PDU.size();

    assert_eq!(SERVER_LICENSE_BUFFER.len(), len);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_server_demand_active() {
    let pdu = SERVER_DEMAND_ACTIVE_PDU.clone();
    let expected_buf_len = SERVER_DEMAND_ACTIVE_PDU_BUFFER.len();

    let len = pdu.size();

    assert_eq!(expected_buf_len, len);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_client_demand_active() {
    let pdu = CLIENT_DEMAND_ACTIVE_PDU.clone();
    let expected_buf_len = CLIENT_DEMAND_ACTIVE_PDU_BUFFER.len();

    let len = pdu.size();

    assert_eq!(expected_buf_len, len);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_client_synchronize() {
    let pdu = CLIENT_SYNCHRONIZE.clone();
    let expected_buf_len = CLIENT_SYNCHRONIZE_BUFFER.len();

    let len = pdu.size();

    assert_eq!(expected_buf_len, len);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_client_control_cooperate() {
    let pdu = CONTROL_COOPERATE.clone();
    let expected_buf_len = CONTROL_COOPERATE_BUFFER.len();

    let len = pdu.size();

    assert_eq!(expected_buf_len, len);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_client_control_request_control() {
    let pdu = CONTROL_REQUEST_CONTROL.clone();
    let expected_buf_len = CONTROL_REQUEST_CONTROL_BUFFER.len();

    let len = pdu.size();

    assert_eq!(expected_buf_len, len);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_server_control_granted_control() {
    let pdu = SERVER_GRANTED_CONTROL.clone();
    let expected_buf_len = SERVER_GRANTED_CONTROL_BUFFER.len();

    let len = pdu.size();

    assert_eq!(expected_buf_len, len);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_client_font_list() {
    let pdu = CLIENT_FONT_LIST.clone();
    let expected_buf_len = CLIENT_FONT_LIST_BUFFER.len();

    let len = pdu.size();

    assert_eq!(expected_buf_len, len);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_server_font_map() {
    let pdu = SERVER_FONT_MAP.clone();
    let expected_buf_len = SERVER_FONT_MAP_BUFFER.len();

    let len = pdu.size();

    assert_eq!(expected_buf_len, len);
}

#[test]
fn buffer_length_is_correct_for_rdp_pdu_server_monitor_layout() {
    let pdu = MONITOR_LAYOUT_PDU.clone();
    let expected_buf_len = MONITOR_LAYOUT_PDU_BUFFER.len();

    let len = pdu.size();

    assert_eq!(expected_buf_len, len);
}

#[test]
fn from_buffer_correct_parses_client_info_pdu_ansi() {
    assert_eq!(
        CLIENT_INFO_ANSI.clone(),
        decode(CLIENT_INFO_BUFFER_ANSI.as_ref()).unwrap()
    );
}

#[test]
fn from_buffer_correct_parses_client_info_pdu_unicode() {
    assert_eq!(
        CLIENT_INFO_UNICODE.clone(),
        decode(CLIENT_INFO_BUFFER_UNICODE.as_ref()).unwrap()
    );
}

#[test]
fn client_info_with_undefined_flag_bits_decodes_and_retains_them() {
    // [MS-RDPBCGR] 2.2.1.11.1.1's INFO_* list keeps growing; a client setting
    // a bit this library does not know yet must not be refused at the login
    // step (3.3.5.3.11 mandates no validation of this field). The unknown bit
    // is retained rather than dropped so re-encoding preserves the wire value.
    const UNDEFINED_BIT: u32 = 0x0000_0004; // undefined in 2.2.1.11.1.1

    let mut buffer = CLIENT_INFO_BUFFER_UNICODE.to_vec();
    let flags = u32::from_le_bytes(buffer[4..8].try_into().unwrap()) | UNDEFINED_BIT;
    buffer[4..8].copy_from_slice(&flags.to_le_bytes());

    let client_info: ClientInfo = decode(buffer.as_slice()).expect("undefined INFO bits are not fatal");

    assert_ne!(client_info.flags.bits() & UNDEFINED_BIT, 0);

    let reencoded = encode_vec(&client_info).unwrap();
    assert_eq!(reencoded, buffer);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Overview
#[test]
fn client_info_bit_26_decodes_as_multiple_audio_devices() {
    let mut buffer = CLIENT_INFO_BUFFER_UNICODE.to_vec();
    let flags = u32::from_le_bytes(buffer[4..8].try_into().unwrap()) | 0x0400_0000;
    buffer[4..8].copy_from_slice(&flags.to_le_bytes());

    let client_info: ClientInfo = decode(buffer.as_slice()).unwrap();

    assert!(client_info.flags.contains(ClientInfoFlags::MULTIPLE_AUDIO_DEVICES));
}

#[test]
fn from_buffer_correct_parses_client_info_pdu_unicode_without_optional_fields() {
    assert_eq!(
        CLIENT_INFO_UNICODE_WITHOUT_OPTIONAL_FIELDS.clone(),
        decode(CLIENT_INFO_BUFFER_UNICODE_WITHOUT_OPTIONAL_FIELDS.as_slice()).unwrap()
    );
}

#[test]
fn to_buffer_correct_serializes_client_info_pdu_ansi() {
    let data = CLIENT_INFO_ANSI.clone();
    let expected_buffer = CLIENT_INFO_BUFFER_ANSI.to_vec();

    let buffer = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer, buffer);
}

#[test]
fn buffer_length_is_correct_for_client_info_pdu_ansi() {
    let data = CLIENT_INFO_ANSI.clone();
    let expected_buffer_len = CLIENT_INFO_BUFFER_ANSI.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn to_buffer_correct_serializes_client_info_pdu_unicode() {
    let data = CLIENT_INFO_UNICODE.clone();
    let expected_buffer = CLIENT_INFO_BUFFER_UNICODE.to_vec();

    let buffer = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer, buffer);
}

#[test]
fn buffer_length_is_correct_for_client_info_pdu_unicode() {
    let data = CLIENT_INFO_UNICODE.clone();
    let expected_buffer_len = CLIENT_INFO_BUFFER_UNICODE.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn to_buffer_correct_serializes_client_info_pdu_unicode_without_optional_fields() {
    let data = CLIENT_INFO_UNICODE_WITHOUT_OPTIONAL_FIELDS.clone();
    let expected_buffer = CLIENT_INFO_BUFFER_UNICODE_WITHOUT_OPTIONAL_FIELDS.to_vec();

    let buffer = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer, buffer);
}

#[test]
fn buffer_length_is_correct_for_client_info_pdu_unicode_without_optional_fields() {
    let data = CLIENT_INFO_UNICODE_WITHOUT_OPTIONAL_FIELDS.clone();
    let expected_buffer_len = CLIENT_INFO_BUFFER_UNICODE_WITHOUT_OPTIONAL_FIELDS.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_server_demand_active() {
    let buffer = SERVER_DEMAND_ACTIVE_BUFFER.as_ref();

    assert_eq!(*SERVER_DEMAND_ACTIVE, decode(buffer).unwrap());
}

#[test]
fn from_buffer_correctly_parses_client_demand_active_with_incomplete_capability_set() {
    let buffer = CLIENT_DEMAND_ACTIVE_WITH_INCOMPLETE_CAPABILITY_SET_BUFFER.as_ref();

    assert_eq!(
        *CLIENT_DEMAND_ACTIVE_WITH_INCOMPLETE_CAPABILITY_SET,
        decode(buffer).unwrap()
    );
}

#[test]
fn from_buffer_correctly_parses_client_demand_active() {
    let buffer = CLIENT_DEMAND_ACTIVE_BUFFER.as_ref();

    assert_eq!(*CLIENT_DEMAND_ACTIVE, decode(buffer).unwrap());
}

#[test]
fn to_buffer_correctly_serializes_server_demand_active() {
    let data = SERVER_DEMAND_ACTIVE.clone();
    let expected_buffer = SERVER_DEMAND_ACTIVE_BUFFER.to_vec();

    let buff = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer, buff);
}

#[test]
fn to_buffer_correctly_serializes_client_demand_active_with_incomplete_capability_set() {
    let data = CLIENT_DEMAND_ACTIVE_WITH_INCOMPLETE_CAPABILITY_SET.clone();
    let expected_buffer = CLIENT_DEMAND_ACTIVE_WITH_INCOMPLETE_CAPABILITY_SET_BUFFER.to_vec();

    let buff = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer, buff);
}

#[test]
fn to_buffer_correctly_serializes_client_demand_active() {
    let data = CLIENT_DEMAND_ACTIVE.clone();
    let expected_buffer = CLIENT_DEMAND_ACTIVE_BUFFER.to_vec();

    let buff = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer, buff);
}

#[test]
fn buffer_length_is_correct_for_server_demand_active() {
    let data = SERVER_DEMAND_ACTIVE.clone();
    let expected_buffer_len = SERVER_DEMAND_ACTIVE_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_client_demand_active_with_incomplete_capability_set() {
    let data = CLIENT_DEMAND_ACTIVE_WITH_INCOMPLETE_CAPABILITY_SET.clone();
    let expected_buffer_len = CLIENT_DEMAND_ACTIVE_WITH_INCOMPLETE_CAPABILITY_SET_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_client_demand_active() {
    let data = CLIENT_DEMAND_ACTIVE.clone();
    let expected_buffer_len = CLIENT_DEMAND_ACTIVE_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

/// Regression for issue #1292: decoding a `BitmapCacheV3` capability set then re-encoding it
/// must not reach `unreachable!()` in the `Encode` impl. The decoder accepts
/// `CapabilitySetType::BitmapCacheV3CodecID` (0x06) and stores the body in
/// `CapabilitySet::BitmapCacheV3(Vec<u8>)`; before the fix the inner `match` of the encoder's
/// catch-all arm did not cover that variant.
#[test]
fn bitmap_cache_v3_round_trip_does_not_panic() {
    use ironrdp_pdu::rdp::capability_sets::CapabilitySet;

    // 4-byte capability-set header with type=BitmapCacheV3CodecID(0x06) and length=4 (header only)
    let input: [u8; 4] = [0x06, 0x00, 0x04, 0x00];

    let decoded: CapabilitySet = decode(&input).expect("decode BitmapCacheV3 capability set");
    assert!(matches!(decoded, CapabilitySet::BitmapCacheV3(_)));

    let encoded = encode_vec(&decoded).expect("re-encode must not panic");
    assert_eq!(encoded, input, "round-trip must reproduce the original bytes");
}

// oracle: reference microsoft/FreeRDP-mirror@f31f15e7cc3d:libfreerdp/core/settings.c
#[test]
fn window_list_capability_from_freerdp_decodes_as_supported_ex() {
    use ironrdp_pdu::rdp::capability_sets::{WindowList, WindowSupportLevel};

    // FreeRDP servers set wndSupportLevel to WINDOW_LEVEL_SUPPORTED | WINDOW_LEVEL_SUPPORTED_EX.
    let buffer = [
        0x03, 0x00, 0x00, 0x00, // wndSupportLevel
        0x03, // numIconCaches
        0x0c, 0x00, // numIconCacheEntries
    ];

    let window_list: WindowList = decode(buffer.as_slice()).expect("decode the FreeRDP window list capability");

    assert_eq!(window_list.support_level, WindowSupportLevel::SupportedEx);
}

/// Shares the headers of the raw-buffer share data PDU tests below.
fn raw_buffer_share_control_header(
    pdu: ShareDataPdu,
    pdu_source: u16,
) -> ironrdp_pdu::rdp::headers::ShareControlHeader {
    use ironrdp_pdu::rdp::client_info::CompressionType;
    use ironrdp_pdu::rdp::headers::{
        CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, StreamPriority,
    };

    ShareControlHeader {
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: pdu,
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: CompressionType::K8,
        }),
        pdu_source,
        share_id: 0x0001_03ea,
    }
}

const SERVER_CHANNEL_ID: u16 = 0x03ea;

// The share data PDUs that IronRDP carries as raw payload buffers must encode back to the PDU they
// were built from, at the length `size()` reports, under their own pduType2.
// oracle: property round-trip
// oracle: spec MS-RDPBCGR §2.2.8.1.1.1.2 (pduType2 values)
#[rstest::rstest]
#[case::update(ShareDataPdu::Update(vec![0x03, 0x00, 0x00, 0x00]), SERVER_CHANNEL_ID, 0x02)]
#[case::pointer(ShareDataPdu::Pointer(vec![0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]), SERVER_CHANNEL_ID, 0x1b)]
#[case::play_sound(ShareDataPdu::PlaySound(vec![0xfa, 0x00, 0x00, 0x00, 0xb8, 0x01, 0x00, 0x00]), SERVER_CHANNEL_ID, 0x22)]
#[case::set_keyboard_indicators(ShareDataPdu::SetKeyboardIndicators(vec![0x00, 0x00, 0x06, 0x00]), SERVER_CHANNEL_ID, 0x29)]
#[case::bitmap_cache_persistent_list(ShareDataPdu::BitmapCachePersistentList(vec![0; 24]), 0x03ef, 0x2b)]
#[case::bitmap_cache_error(ShareDataPdu::BitmapCacheErrorPdu(vec![0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]), SERVER_CHANNEL_ID, 0x2c)]
#[case::set_keyboard_ime_status(ShareDataPdu::SetKeyboardImeStatus(vec![0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x19, 0x00, 0x00, 0x00]), SERVER_CHANNEL_ID, 0x2d)]
#[case::offscreen_cache_error(ShareDataPdu::OffscreenCacheErrorPdu(vec![0x01, 0x00, 0x00, 0x00]), SERVER_CHANNEL_ID, 0x2e)]
#[case::draw_nine_grid_error(ShareDataPdu::DrawNineGridErrorPdu(vec![0x01, 0x00, 0x00, 0x00]), SERVER_CHANNEL_ID, 0x30)]
#[case::draw_gdiplus_error(ShareDataPdu::DrawGdiPusErrorPdu(vec![0x01, 0x00, 0x00, 0x00]), SERVER_CHANNEL_ID, 0x31)]
// oracle: spec MS-RDPBCGR §2.2.4.1.1 (pduSource and arcStatus MUST be zero)
#[case::arc_status(ShareDataPdu::ArcStatusPdu(vec![0x00, 0x00, 0x00, 0x00]), 0, 0x32)]
// oracle: spec MS-RDPBCGR §2.2.5.2 (pduSource MUST be zero)
#[case::status_info(ShareDataPdu::StatusInfoPdu(vec![0x01, 0x04, 0x00, 0x00]), 0, 0x36)]
fn raw_buffer_share_data_pdus_round_trip(#[case] pdu: ShareDataPdu, #[case] pdu_source: u16, #[case] pdu_type2: u8) {
    use ironrdp_pdu::rdp::headers::ShareControlHeader;

    /// totalLength, pduType, pduSource, shareId, pad1, streamId and uncompressedLength come first.
    const PDU_TYPE2_OFFSET: usize = 14;

    let header = raw_buffer_share_control_header(pdu, pdu_source);

    let encoded = encode_vec(&header).expect("raw-buffer share data PDUs encode");
    assert_eq!(encoded.len(), header.size());
    assert_eq!(encoded[PDU_TYPE2_OFFSET], pdu_type2);

    let decoded: ShareControlHeader = decode(&encoded).expect("the encoded PDU decodes");
    assert_eq!(decoded, header);
}

// Auto-Reconnect Status and Status Info PDUs are refused under a nonzero pduSource.
// oracle: spec MS-RDPBCGR §2.2.4.1.1 (pduSource MUST be zero)
// oracle: spec MS-RDPBCGR §2.2.5.2 (pduSource MUST be zero)
#[rstest::rstest]
#[case::arc_status(ShareDataPdu::ArcStatusPdu(vec![0x00, 0x00, 0x00, 0x00]))]
#[case::status_info(ShareDataPdu::StatusInfoPdu(vec![0x01, 0x04, 0x00, 0x00]))]
fn zero_pdu_source_share_data_pdus_reject_another_pdu_source(#[case] pdu: ShareDataPdu) {
    let header = raw_buffer_share_control_header(pdu, SERVER_CHANNEL_ID);

    let error = encode_vec(&header).expect_err("a nonzero pduSource is refused");
    assert!(error.to_string().contains("pduSource"), "{error}");
}

// A compressed body is decompressed on decode; encoding one back is not supported.
// oracle: mutant guard against encoding a compressed Share Data PDU body as if it were raw
#[test]
fn compressed_share_data_pdu_does_not_encode() {
    use ironrdp_pdu::rdp::headers::ShareDataPduType;

    let header = raw_buffer_share_control_header(
        ShareDataPdu::Compressed {
            pdu_type: ShareDataPduType::Update,
            data: vec![0x03, 0x00, 0x00, 0x00],
        },
        SERVER_CHANNEL_ID,
    );

    encode_vec(&header).expect_err("compressed share data PDUs do not encode");
}

// oracle: spec MS-RDPBCGR §2.2.5.2 (pduType2 0x36, zero pduSource, statusCode), §2.2.8.1.1.1.1 and
// §2.2.8.1.1.1.2 (header layout); uncompressedLength counts the body, as in CLIENT_SYNCHRONIZE_BUFFER
#[test]
fn raw_buffer_status_info_pdu_encodes_to_the_wire_layout() {
    let header = raw_buffer_share_control_header(ShareDataPdu::StatusInfoPdu(vec![0x03, 0x04, 0x00, 0x00]), 0);

    let expected = [
        0x16, 0x00, // ShareControlHeader::totalLength
        0x17, 0x00, // ShareControlHeader::pduType: PDUTYPE_DATAPDU | TS_PROTOCOL_VERSION
        0x00, 0x00, // ShareControlHeader::pduSource
        0xea, 0x03, 0x01, 0x00, // shareId
        0x00, // pad1
        0x02, // streamId: STREAM_MED (STREAM_LOW is 0x01, STREAM_HI 0x04)
        0x04, 0x00, // uncompressedLength
        0x36, // pduType2: PDUTYPE2_STATUS_INFO_PDU
        0x00, // compressedType
        0x00, 0x00, // compressedLength
        0x03, 0x04, 0x00, 0x00, // statusCode: TS_STATUS_BRINGING_SESSION_ONLINE
    ];
    assert_eq!(encode_vec(&header).unwrap(), expected);
}

// oracle: spec MS-RDPBCGR §2.2.1.13.1.1 and §2.2.1.13.2.1 delimit sourceDescriptor by byte count
#[rstest::rstest]
#[case::empty(b"\0\0\x04\0\0\0\0\0")]
#[case::unterminated(b"\x03\0\x04\0RDP\0\0\0\0")]
#[case::non_utf8(b"\x02\0\x04\0\xff\0\0\0\0\0")]
#[case::trailing_zeroes(b"\x03\0\x04\0A\0\0\0\0\0\0")]
fn source_descriptor_round_trips_as_bytes(#[case] wire: &[u8]) {
    let pdu = decode::<DemandActive>(wire).unwrap();
    assert_eq!(encode_vec(&pdu).unwrap(), wire);
}

proptest::proptest! {
    // oracle: property round-trip
    #[test]
    fn arbitrary_source_descriptors_round_trip(bytes in proptest::collection::vec(proptest::num::u8::ANY, 0..256)) {
        let packet = DemandActive { source_descriptor: bytes, capability_sets: Vec::new() };
        let wire = encode_vec(&packet).unwrap();
        proptest::prop_assert_eq!(decode::<DemandActive>(&wire).unwrap(), packet);
    }
}
