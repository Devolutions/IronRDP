use ironrdp_core::{DecodeErrorKind, Encode as _, EncodeErrorKind, ReadCursor, decode, encode_vec};
use ironrdp_pdu::gcc::*;
use ironrdp_testsuite_core::cluster_data::*;
use ironrdp_testsuite_core::conference_create::*;
use ironrdp_testsuite_core::core_data::*;
use ironrdp_testsuite_core::gcc::*;
use ironrdp_testsuite_core::network_data::*;
use ironrdp_testsuite_core::security_data::*;
use proptest::prelude::*;

// oracle: spec MS-RDPBCGR 2.2.1.3.4.1, the name is null-terminated; msrdc was seen sending
// `rail\0\02\0`, which then matched no static channel, so RemoteApp never started.
#[test]
fn channel_names_ignore_bytes_after_the_null_terminator() {
    let mut buffer = vec![0x01, 0x00, 0x00, 0x00];
    buffer.extend_from_slice(b"rail\0\x002\0");
    buffer.extend_from_slice(&[0x00, 0x00, 0x80, 0xc0]);
    let data = decode::<ClientNetworkData>(&buffer).unwrap();
    let name = &data.channels[0].name;
    assert_eq!(*name, ChannelName::from_static(b"rail\0\0\0\0"));
    assert_eq!(name.as_bytes(), b"rail\0\0\0\0");
}

// oracle: mutant building a channel name from a string without clearing what follows an embedded
// null, which then changes on the wire and no longer equals itself once decoded.
#[test]
fn channel_name_from_a_string_with_an_embedded_null_survives_the_wire() {
    let name = ChannelName::from_utf8("rail\0x").unwrap();
    assert_eq!(name, ChannelName::from_static(b"rail\0\0\0\0"));

    let data = ClientNetworkData {
        channels: vec![ChannelDef {
            name: name.clone(),
            options: ChannelOptions::INITIALIZED,
        }],
    };
    let decoded = decode::<ClientNetworkData>(&encode_vec(&data).unwrap()).unwrap();
    assert_eq!(decoded.channels[0].name, name);
}

#[test]
fn from_buffer_correctly_parses_client_gcc_blocks_without_optional_data_blocks() {
    let buffer = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS_BUFFER;

    assert_eq!(*CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS, decode(buffer.as_slice()).unwrap());
}

#[test]
fn from_buffer_correctly_parses_client_gcc_blocks_with_one_optional_data_blocks() {
    let buffer = CLIENT_GCC_WITH_CLUSTER_OPTIONAL_FIELD_BUFFER;

    assert_eq!(
        *CLIENT_GCC_WITH_CLUSTER_OPTIONAL_FIELD,
        decode(buffer.as_slice()).unwrap()
    );
}

#[test]
fn from_buffer_correctly_parses_client_gcc_blocks_with_all_optional_data_blocks() {
    let buffer = CLIENT_GCC_WITH_ALL_OPTIONAL_FIELDS_BUFFER;

    assert_eq!(*CLIENT_GCC_WITH_ALL_OPTIONAL_FIELDS, decode(buffer.as_slice()).unwrap());
}

#[test]
fn from_buffer_correctly_parses_client_gcc_blocks_with_optional_data_blocks_in_different_order() {
    let buffer = CLIENT_GCC_WITH_OPTIONAL_FIELDS_IN_DIFFERENT_ORDER_BUFFER;

    assert_eq!(*CLIENT_GCC_WITH_ALL_OPTIONAL_FIELDS, decode(buffer.as_slice()).unwrap());
}

#[test]
fn from_buffer_fails_on_invalid_gcc_type_for_client_gcc_blocks() {
    let mut buffer = CLIENT_GCC_WITH_ALL_OPTIONAL_FIELDS_BUFFER;
    buffer[CLIENT_GCC_CORE_BLOCK_BUFFER.len()] = 0x00;

    assert!(decode::<ClientGccBlocks>(buffer.as_slice()).is_err());
}

#[test]
fn to_buffer_correctly_serializes_client_gcc_blocks_without_optional_data_blocks() {
    let data = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    let expected_buffer = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_slice(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_client_gcc_blocks_with_one_optional_data_blocks() {
    let data = CLIENT_GCC_WITH_CLUSTER_OPTIONAL_FIELD.clone();
    let expected_buffer = CLIENT_GCC_WITH_CLUSTER_OPTIONAL_FIELD_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_slice(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_client_gcc_blocks_with_all_optional_data_blocks() {
    let data = CLIENT_GCC_WITH_ALL_OPTIONAL_FIELDS.clone();
    let expected_buffer = CLIENT_GCC_WITH_ALL_OPTIONAL_FIELDS_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_slice(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_client_gcc_blocks_without_optional_data_blocks() {
    let data = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    let expected_buffer_len = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_client_gcc_blocks_with_one_optional_data_blocks() {
    let data = CLIENT_GCC_WITH_CLUSTER_OPTIONAL_FIELD.clone();
    let expected_buffer_len = CLIENT_GCC_WITH_CLUSTER_OPTIONAL_FIELD_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_client_gcc_blocks_with_all_optional_data_blocks() {
    let data = CLIENT_GCC_WITH_ALL_OPTIONAL_FIELDS.clone();
    let expected_buffer_len = CLIENT_GCC_WITH_ALL_OPTIONAL_FIELDS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_server_gcc_blocks_without_optional_data_blocks() {
    let buffer = SERVER_GCC_WITHOUT_OPTIONAL_FIELDS_BUFFER;

    assert_eq!(*SERVER_GCC_WITHOUT_OPTIONAL_FIELDS, decode(buffer.as_slice()).unwrap());
}

#[test]
fn from_buffer_correctly_parses_server_gcc_blocks_with_optional_data_blocks() {
    let buffer = SERVER_GCC_WITH_OPTIONAL_FIELDS_BUFFER;

    assert_eq!(*SERVER_GCC_WITH_OPTIONAL_FIELDS, decode(buffer.as_slice()).unwrap());
}

#[test]
fn from_buffer_correctly_parses_server_gcc_blocks_with_optional_data_blocks_in_different_order() {
    let buffer = SERVER_GCC_WITH_OPTIONAL_FIELDS_IN_DIFFERENT_ORDER_BUFFER;

    assert_eq!(*SERVER_GCC_WITH_OPTIONAL_FIELDS, decode(buffer.as_slice()).unwrap());
}

#[test]
fn from_buffer_fails_on_invalid_gcc_type_for_server_gcc_blocks() {
    let mut buffer = SERVER_GCC_WITH_OPTIONAL_FIELDS_BUFFER;
    buffer[SERVER_GCC_CORE_BLOCK_BUFFER.len()] = 0x00;

    assert!(decode::<ServerGccBlocks>(buffer.as_slice()).is_err());
}

#[test]
fn to_buffer_correctly_serializes_server_gcc_blocks_without_optional_data_blocks() {
    let data = SERVER_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    let expected_buffer = SERVER_GCC_WITHOUT_OPTIONAL_FIELDS_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_slice(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_server_gcc_blocks_with_optional_data_blocks() {
    let data = SERVER_GCC_WITH_OPTIONAL_FIELDS.clone();
    let expected_buffer = SERVER_GCC_WITH_OPTIONAL_FIELDS_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_slice(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_server_gcc_blocks_without_optional_data_blocks() {
    let data = SERVER_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    let expected_buffer_len = SERVER_GCC_WITHOUT_OPTIONAL_FIELDS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_server_gcc_blocks_with_optional_data_blocks() {
    let data = SERVER_GCC_WITH_OPTIONAL_FIELDS.clone();
    let expected_buffer_len = SERVER_GCC_WITH_OPTIONAL_FIELDS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_handles_invalid_lengths_in_user_data_header() {
    let buffer: [u8; 4] = [0x01, 0xc0, 0x00, 0x00];
    let mut cur = ReadCursor::new(&buffer);

    assert!(UserDataHeader::decode::<ClientGccType>(&mut cur).is_err());
}

#[test]
fn decode_raw_returns_raw_block_type_for_unknown_type() {
    // blockType = 0xC00D (an undocumented type not modelled by IronRDP),
    // blockLen = 8, then 4 body bytes. decode_raw returns the raw type instead
    // of rejecting it, so block decoders can skip unrecognised blocks
    // (MS-RDPBCGR forward-compat).
    let buffer: [u8; 8] = [0x0d, 0xc0, 0x08, 0x00, 0xde, 0xad, 0xbe, 0xef];
    let mut cur = ReadCursor::new(&buffer);

    let (block_type, body) = UserDataHeader::decode_raw(&mut cur).unwrap();

    assert_eq!(block_type, 0xc00d);
    assert_eq!(body, [0xde, 0xad, 0xbe, 0xef]);
}

#[test]
fn from_buffer_skips_unknown_client_gcc_block_and_parses_known_blocks() {
    // An undocumented block (type 0xC00D, blockLen 8, 4 body bytes) preceding
    // known blocks must be skipped without affecting the known blocks.
    // Recent Microsoft clients emit such blocks; rejecting them would break the
    // connection (see ClientGccBlocks::decode).
    let mut buffer = CLIENT_GCC_CORE_BLOCK_BUFFER.to_vec();
    buffer.extend_from_slice(&[0x0d, 0xc0, 0x08, 0x00, 0xde, 0xad, 0xbe, 0xef]);
    buffer.extend_from_slice(&CLIENT_GCC_SECURITY_BLOCK_BUFFER);
    buffer.extend_from_slice(&CLIENT_GCC_NETWORK_BLOCK_BUFFER);

    assert_eq!(*CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS, decode(buffer.as_slice()).unwrap());
}

#[test]
fn from_buffer_ignores_cs_unused1_client_gcc_block() {
    // TS_UD_CS_UNUSED1 (type 0xC00C, blockLen 6, 2 pad octets) is a documented
    // padding block the server "SHOULD ignore" (MS-RDPBCGR 2.2.1.3.9). It is
    // skipped through the forward-compatible unknown-block path.
    let mut buffer = CLIENT_GCC_CORE_BLOCK_BUFFER.to_vec();
    buffer.extend_from_slice(&[0x0c, 0xc0, 0x06, 0x00, 0x00, 0x00]);
    buffer.extend_from_slice(&CLIENT_GCC_SECURITY_BLOCK_BUFFER);
    buffer.extend_from_slice(&CLIENT_GCC_NETWORK_BLOCK_BUFFER);

    assert_eq!(*CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS, decode(buffer.as_slice()).unwrap());
}

#[test]
fn from_buffer_rejects_truncated_unknown_client_gcc_block() {
    let mut buffer = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS_BUFFER.to_vec();
    buffer.extend_from_slice(&[0x0d, 0xc0, 0xff, 0xff]);

    assert!(decode::<ClientGccBlocks>(buffer.as_slice()).is_err());
}

#[test]
fn from_buffer_rejects_truncated_unknown_server_gcc_block() {
    let mut buffer = SERVER_GCC_WITHOUT_OPTIONAL_FIELDS_BUFFER.to_vec();
    buffer.extend_from_slice(&[0x0d, 0x0c, 0xff, 0xff]);

    assert!(decode::<ServerGccBlocks>(buffer.as_slice()).is_err());
}

#[test]
fn from_buffer_correctly_parses_client_cluster_data() {
    let buffer = CLUSTER_DATA_BUFFER.as_ref();

    assert_eq!(*CLUSTER_DATA, decode(buffer).unwrap());
}

#[test]
fn cluster_data_with_undefined_flag_bits_decodes_and_retains_them() {
    // [MS-RDPBCGR] 3.3.5.3.3 never asks the server to validate this bit set;
    // an unknown flag must not fail the GCC exchange. The bit is retained so
    // re-encoding preserves the wire value.
    const UNDEFINED_BIT: u32 = 0x0000_0080; // undefined in 2.2.1.3.5

    let mut buffer = CLUSTER_DATA_BUFFER.to_vec();
    let flags = u32::from_le_bytes(buffer[0..4].try_into().unwrap()) | UNDEFINED_BIT;
    buffer[0..4].copy_from_slice(&flags.to_le_bytes());

    let data: ClientClusterData = decode(buffer.as_slice()).expect("undefined redirection bits are not fatal");

    assert_ne!(data.flags.bits() & UNDEFINED_BIT, 0);
    assert_eq!(encode_vec(&data).unwrap(), buffer);
}

#[test]
fn to_buffer_correctly_serializes_client_cluster_data() {
    let data = CLUSTER_DATA.clone();
    let expected_buffer = CLUSTER_DATA_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_client_cluster_data() {
    let data = CLUSTER_DATA.clone();
    let expected_buffer_len = CLUSTER_DATA_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_client_core_data_without_optional_fields() {
    let buffer = CLIENT_CORE_DATA_BUFFER.as_ref();

    assert_eq!(*CLIENT_CORE_DATA_WITHOUT_OPTIONAL_FIELDS, decode(buffer).unwrap());
}

#[test]
fn from_buffer_correctly_parses_client_core_data_without_few_optional_fields() {
    let buffer = CLIENT_OPTIONAL_CORE_DATA_TO_SERVER_SELECTED_PROTOCOL_BUFFER;

    assert_eq!(
        *CLIENT_OPTIONAL_CORE_DATA_TO_SERVER_SELECTED_PROTOCOL,
        decode(buffer.as_slice()).unwrap()
    );
}

#[test]
fn from_buffer_correctly_parses_client_core_data_with_all_optional_fields() {
    let buffer = CLIENT_OPTIONAL_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_BUFFER;

    assert_eq!(
        *CLIENT_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS,
        decode(buffer.as_slice()).unwrap()
    );
}

#[test]
fn to_buffer_correctly_serializes_client_core_data_without_optional_fields() {
    let core_data = CLIENT_CORE_DATA_WITHOUT_OPTIONAL_FIELDS.clone();
    let expected_buffer = CLIENT_CORE_DATA_BUFFER.as_ref();

    let buf = encode_vec(&core_data).unwrap();

    assert_eq!(expected_buffer, buf.as_slice());
}

#[test]
fn client_core_data_decode_reencode_round_trip_for_keyboard_types_outside_original_closed_enum() {
    // keyboardType occupies CLIENT_CORE_DATA_BUFFER[52..56]. MS-RDPBCGR documents keyboardType
    // twice: 2.2.1.3.2 (Client Core Data) lists values 1-8 including KOREAN, while 2.2.7.1.6
    // (Input Capability Set), the table the original closed enum was built from, stops at 7 and
    // omits KOREAN entirely. 0x51 is in neither table; it is Windows' GetKeyboardType generic-HID
    // value, not a spec-named constant.
    for keyboard_type in [KeyboardType::KOREAN, KeyboardType(0x51)] {
        let mut buffer = CLIENT_CORE_DATA_BUFFER;
        buffer[52..56].copy_from_slice(&u32::from(keyboard_type).to_le_bytes());

        let mut expected = CLIENT_CORE_DATA_WITHOUT_OPTIONAL_FIELDS.clone();
        expected.keyboard_type = keyboard_type;

        let decoded: ClientCoreData = decode(buffer.as_slice()).unwrap();
        assert_eq!(expected, decoded);

        let reencoded = encode_vec(&decoded).unwrap();
        assert_eq!(buffer.as_slice(), reencoded.as_slice());
    }
}

#[test]
fn to_buffer_correctly_serializes_client_core_data_without_few_optional_fields() {
    let core_data = CLIENT_OPTIONAL_CORE_DATA_TO_SERVER_SELECTED_PROTOCOL.clone();
    let expected_buffer = CLIENT_OPTIONAL_CORE_DATA_TO_SERVER_SELECTED_PROTOCOL_BUFFER;

    let buf = encode_vec(&core_data).unwrap();

    assert_eq!(expected_buffer.as_slice(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_client_core_data_with_all_optional_fields() {
    let core_data = CLIENT_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS.clone();
    let expected_buffer = CLIENT_OPTIONAL_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_BUFFER;

    let buf = encode_vec(&core_data).unwrap();

    assert_eq!(expected_buffer.as_slice(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_client_core_data_without_optional_fields() {
    let data = CLIENT_CORE_DATA_WITHOUT_OPTIONAL_FIELDS.clone();
    let expected_buffer_len = CLIENT_CORE_DATA_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_client_core_data_without_few_optional_fields() {
    let data = CLIENT_OPTIONAL_CORE_DATA_TO_SERVER_SELECTED_PROTOCOL.clone();
    let expected_buffer_len = CLIENT_OPTIONAL_CORE_DATA_TO_SERVER_SELECTED_PROTOCOL_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_client_core_data_with_all_optional_fields() {
    let data = CLIENT_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS.clone();
    let expected_buffer_len = CLIENT_OPTIONAL_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

const CLIENT_NAME_OFFSET: usize = 4 /* version */
    + 2 /* desktopWidth */
    + 2 /* desktopHeight */
    + 2 /* colorDepth */
    + 2 /* SASSequence */
    + 4 /* keyboardLayout */
    + 4 /* clientBuild */;
const CLIENT_NAME_UNITS: usize = 15;
const IME_FILE_NAME_OFFSET: usize = CLIENT_NAME_OFFSET
    + 32 /* clientName */
    + 4 /* keyboardType */
    + 4 /* keyboardSubType */
    + 4 /* keyboardFunctionKey */;
const IME_FILE_NAME_UNITS: usize = 31;

/// The last UTF-16 unit a name field keeps, before its terminator.
fn last_name_unit(buffer: &[u8], offset: usize, units: usize) -> u16 {
    let at = offset + (units - 1) * 2;
    u16::from_le_bytes([buffer[at], buffer[at + 1]])
}

/// What a field keeps of `value`: its first `units` UTF-16 units, minus a high surrogate the cut leaves unpaired.
fn kept(value: &str, units: usize) -> String {
    let mut kept: Vec<u16> = value.encode_utf16().take(units).collect();
    if matches!(kept.last(), Some(0xD800..=0xDBFF)) {
        kept.pop();
    }
    String::from_utf16(&kept).unwrap()
}

/// Names mixing one- and two-unit characters, long enough to be cut by either field.
fn names() -> impl Strategy<Value = String> {
    "[A-Za-z\u{E9}\u{4E2D}\u{1F600}\u{1F4A9}]{0,40}"
}

#[test]
fn names_are_not_cut_inside_a_surrogate_pair() {
    // oracle: spec MS-RDPBCGR §2.2.1.3.2 (clientName keeps 15 UTF-16 units, imeFileName 31)
    // oracle: spec RFC 2781 §2.2 (a high surrogate must be followed by a low one)
    let mut data = CLIENT_CORE_DATA_WITHOUT_OPTIONAL_FIELDS.clone();
    data.client_name = format!("{}\u{1F600}", "A".repeat(14)).into();
    data.ime_file_name = format!("{}\u{1F600}", "B".repeat(30)).into();

    let buffer = encode_vec(&data).unwrap();
    assert_eq!(last_name_unit(&buffer, CLIENT_NAME_OFFSET, CLIENT_NAME_UNITS), 0);
    assert_eq!(last_name_unit(&buffer, IME_FILE_NAME_OFFSET, IME_FILE_NAME_UNITS), 0);
    let decoded: ClientCoreData = decode(buffer.as_slice()).unwrap();

    assert_eq!("A".repeat(14), decoded.client_name.to_native().unwrap());
    assert_eq!("B".repeat(30), decoded.ime_file_name.to_native().unwrap());
}

// oracle: reference str::encode_utf16 models the cut at 15 and 31 units (MS-RDPBCGR §2.2.1.3.2)
// oracle: spec RFC 2781 §2.2 (a cut through valid text must not leave an unpaired high surrogate)
proptest! {
    #[test]
    fn names_keep_their_longest_well_formed_prefix((client_name, ime_file_name) in (names(), names())) {
        let mut data = CLIENT_CORE_DATA_WITHOUT_OPTIONAL_FIELDS.clone();
        data.client_name = client_name.clone().into();
        data.ime_file_name = ime_file_name.clone().into();

        let buffer = encode_vec(&data).unwrap();
        prop_assert!(!(0xD800..=0xDBFF).contains(&last_name_unit(&buffer, CLIENT_NAME_OFFSET, CLIENT_NAME_UNITS)));
        prop_assert!(!(0xD800..=0xDBFF).contains(&last_name_unit(&buffer, IME_FILE_NAME_OFFSET, IME_FILE_NAME_UNITS)));
        let decoded: ClientCoreData = decode(buffer.as_slice()).unwrap();

        prop_assert_eq!(decoded.client_name.to_native().unwrap(), kept(&client_name, CLIENT_NAME_UNITS));
        prop_assert_eq!(decoded.ime_file_name.to_native().unwrap(), kept(&ime_file_name, IME_FILE_NAME_UNITS));
    }
}

#[test]
fn client_color_depth_is_color_depth_if_post_beta_color_depth_is_absent() {
    let buffer = CLIENT_CORE_DATA_BUFFER.as_ref();

    let core_data: ClientCoreData = decode(buffer).unwrap();
    let expected_client_color_depth: ClientColorDepth = From::from(core_data.color_depth);

    assert_eq!(expected_client_color_depth, core_data.client_color_depth());
}

#[test]
fn client_color_depth_is_post_beta_color_depth_if_high_color_depth_is_absent() {
    let buffer = CLIENT_OPTIONAL_CORE_DATA_TO_HIGH_COLOR_DEPTH_BUFFER_BUFFER;

    let core_data: ClientCoreData = decode(buffer.as_slice()).unwrap();
    let expected_client_color_depth: ClientColorDepth =
        From::from(core_data.optional_data.post_beta2_color_depth.unwrap());

    assert_eq!(expected_client_color_depth, core_data.client_color_depth());
}

#[test]
fn client_color_depth_is_high_color_depth_if_want_32_bpp_flag_is_absent() {
    let buffer = CLIENT_OPTIONAL_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_BUFFER;

    let core_data: ClientCoreData = decode(buffer.as_slice()).unwrap();
    let expected_client_color_depth: ClientColorDepth = From::from(core_data.optional_data.high_color_depth.unwrap());

    assert_eq!(expected_client_color_depth, core_data.client_color_depth());
}

#[test]
fn client_color_depth_is_32_bpp_if_want_32_bpp_flag_is_set() {
    let buffer = CLIENT_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_WITH_WANT_32_BPP_EARLY_FLAG_BUFFER.clone();
    let expected_core_data = CLIENT_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_WITH_WANT_32_BPP_EARLY_FLAG.clone();
    let expected_client_color_depth = ClientColorDepth::Bpp32;

    let core_data: ClientCoreData = decode(buffer.as_slice()).unwrap();

    assert_eq!(expected_core_data, core_data);
    assert_eq!(expected_client_color_depth, core_data.client_color_depth());
}

#[test]
fn from_buffer_correctly_parses_server_core_data_without_optional_fields() {
    let buffer = SERVER_CORE_DATA_BUFFER.as_ref();

    assert_eq!(*SERVER_CORE_DATA, decode(buffer).unwrap());
}

#[test]
fn client_core_data_with_undefined_protocol_echo_bits_decodes_and_retains_them() {
    // serverSelectedProtocol echoes the X.224 negotiation value, which
    // nego.rs already accepts with retain; the echo must not be stricter.
    // [MS-RDPBCGR] 3.3.5.3.3 handles this field by value comparison, so the
    // value has to survive decode. The bit is retained so re-encoding
    // preserves the wire value.
    const UNDEFINED_BIT: u32 = 0x0000_0020; // undefined in 2.2.1.1.1

    let mut buffer = CLIENT_OPTIONAL_CORE_DATA_TO_SERVER_SELECTED_PROTOCOL_BUFFER.to_vec();
    let at = buffer.len() - 4;
    let protocol = u32::from_le_bytes(buffer[at..].try_into().unwrap()) | UNDEFINED_BIT;
    buffer[at..].copy_from_slice(&protocol.to_le_bytes());

    let data: ClientCoreData = decode(buffer.as_slice()).expect("undefined echo bits are not fatal");

    assert_ne!(
        data.optional_data.server_selected_protocol.unwrap().bits() & UNDEFINED_BIT,
        0
    );
    assert_eq!(encode_vec(&data).unwrap(), buffer);
}

#[test]
fn server_core_data_with_undefined_protocol_echo_bits_decodes_and_retains_them() {
    // clientRequestedProtocols echoes the client's own X.224 request; the
    // client compares it against what it actually requested rather than
    // validating the bit set.
    const UNDEFINED_BIT: u32 = 0x0000_0020; // undefined in 2.2.1.1.1

    let mut buffer = SERVER_CORE_DATA_TO_REQUESTED_PROTOCOL_BUFFER.to_vec();
    let protocol = u32::from_le_bytes(buffer[4..8].try_into().unwrap()) | UNDEFINED_BIT;
    buffer[4..8].copy_from_slice(&protocol.to_le_bytes());

    let data: ServerCoreData = decode(buffer.as_slice()).expect("undefined echo bits are not fatal");

    assert_ne!(
        data.optional_data.client_requested_protocols.unwrap().bits() & UNDEFINED_BIT,
        0
    );
    assert_eq!(encode_vec(&data).unwrap(), buffer);
}

#[test]
fn from_buffer_correctly_parses_server_core_data_without_few_optional_fields() {
    let buffer = SERVER_CORE_DATA_TO_REQUESTED_PROTOCOL_BUFFER;

    assert_eq!(*SERVER_CORE_DATA_TO_FLAGS, decode(buffer.as_slice()).unwrap());
}

#[test]
fn from_buffer_correctly_parses_server_core_data_with_all_optional_fields() {
    let buffer = SERVER_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_BUFFER;

    assert_eq!(
        *SERVER_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS,
        decode(buffer.as_slice()).unwrap()
    );
}

#[test]
fn to_buffer_correctly_serializes_server_core_data_without_optional_fields() {
    let data = SERVER_CORE_DATA.clone();
    let expected_buffer = SERVER_CORE_DATA_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_server_core_data_without_few_optional_fields() {
    let data = SERVER_CORE_DATA_TO_FLAGS.clone();
    let expected_buffer = SERVER_CORE_DATA_TO_REQUESTED_PROTOCOL_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_slice(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_server_core_data_with_all_optional_fields() {
    let core_data = SERVER_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS.clone();
    let expected_buffer = SERVER_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_BUFFER;

    let buf = encode_vec(&core_data).unwrap();

    assert_eq!(expected_buffer.as_slice(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_server_core_data_without_optional_fields() {
    let data = SERVER_CORE_DATA.clone();
    let expected_buffer_len = SERVER_CORE_DATA_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_server_core_data_without_few_optional_fields() {
    let data = SERVER_CORE_DATA_TO_FLAGS.clone();
    let expected_buffer_len = SERVER_CORE_DATA_TO_REQUESTED_PROTOCOL_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_server_core_data_with_all_optional_fields() {
    let data = SERVER_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS.clone();
    let expected_buffer_len = SERVER_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_server_message_channel_data() {
    let buffer = ironrdp_testsuite_core::message_channel_data::SERVER_GCC_MESSAGE_CHANNEL_BLOCK_BUFFER.as_ref();

    assert_eq!(
        ironrdp_testsuite_core::message_channel_data::SERVER_GCC_MESSAGE_CHANNEL_BLOCK,
        decode(buffer).unwrap()
    );
}

#[test]
fn to_buffer_correctly_serializes_server_message_channel_data() {
    let data = ironrdp_testsuite_core::message_channel_data::SERVER_GCC_MESSAGE_CHANNEL_BLOCK.clone();
    let expected_buffer = ironrdp_testsuite_core::message_channel_data::SERVER_GCC_MESSAGE_CHANNEL_BLOCK_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_server_message_channel_data() {
    let data = ironrdp_testsuite_core::message_channel_data::SERVER_GCC_MESSAGE_CHANNEL_BLOCK.clone();
    let expected_buffer_len =
        ironrdp_testsuite_core::message_channel_data::SERVER_GCC_MESSAGE_CHANNEL_BLOCK_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_client_monitor_data_without_monitors() {
    let buffer = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITHOUT_MONITORS_BUFFER.as_ref();

    assert_eq!(
        *ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITHOUT_MONITORS,
        decode(buffer).unwrap()
    );
}

#[test]
fn from_buffer_correctly_parses_client_monitor_data_with_monitors() {
    let buffer = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITH_MONITORS_BUFFER.as_ref();

    assert_eq!(
        *ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITH_MONITORS,
        decode(buffer).unwrap()
    );
}

#[test]
fn monitor_with_undefined_flag_bits_decodes_and_retains_them() {
    // [MS-RDPBCGR] 2.2.1.3.6.1 defines only TS_MONITOR_PRIMARY; a vendor or
    // future bit must not refuse a multimon client at GCC. The bit is
    // retained so re-encoding preserves the wire value.
    const UNDEFINED_BIT: u32 = 0x0000_0002; // undefined in 2.2.1.3.6.1

    let mut buffer = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITH_MONITORS_BUFFER.to_vec();
    // First monitor starts after the 8-byte header; its flags are the fifth
    // dword of the 20-byte TS_MONITOR_DEF.
    let flags = u32::from_le_bytes(buffer[24..28].try_into().unwrap()) | UNDEFINED_BIT;
    buffer[24..28].copy_from_slice(&flags.to_le_bytes());

    let data: ClientMonitorData = decode(buffer.as_slice()).expect("undefined monitor bits are not fatal");

    assert_ne!(data.monitors[0].flags.bits() & UNDEFINED_BIT, 0);
    assert_eq!(encode_vec(&data).unwrap(), buffer);
}

#[test]
fn to_buffer_correctly_serializes_client_monitor_data_without_monitors() {
    let data = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITHOUT_MONITORS.clone();
    let expected_buffer = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITHOUT_MONITORS_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_client_monitor_data_with_monitors() {
    let data = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITH_MONITORS.clone();
    let expected_buffer = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITH_MONITORS_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_client_monitor_data_without_monitors() {
    let data = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITHOUT_MONITORS.clone();
    let expected_buffer_len = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITHOUT_MONITORS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_client_monitor_data_with_monitors() {
    let data = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITH_MONITORS.clone();
    let expected_buffer_len = ironrdp_testsuite_core::monitor_data::MONITOR_DATA_WITH_MONITORS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_client_monitor_extended_data_without_monitors() {
    let buffer = ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITHOUT_MONITORS_BUFFER.as_ref();

    assert_eq!(
        *ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITHOUT_MONITORS,
        decode(buffer).unwrap()
    );
}

#[test]
fn from_buffer_correctly_parses_client_monitor_extended_data_with_monitors() {
    let buffer = ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITH_MONITORS_BUFFER.as_ref();

    assert_eq!(
        *ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITH_MONITORS,
        decode(buffer).unwrap()
    );
}

#[test]
fn to_buffer_correctly_serializes_client_monitor_extended_data_without_monitors() {
    let data = ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITHOUT_MONITORS.clone();
    let expected_buffer = ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITHOUT_MONITORS_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_client_monitor_extended_data_with_monitors() {
    let data = ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITH_MONITORS.clone();
    let expected_buffer = ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITH_MONITORS_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_client_monitor_extended_data_without_monitors() {
    let data = ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITHOUT_MONITORS.clone();
    let expected_buffer_len = ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITHOUT_MONITORS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_client_monitor_extended_data_with_monitors() {
    let data = ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITH_MONITORS.clone();
    let expected_buffer_len = ironrdp_testsuite_core::monitor_extended_data::MONITOR_DATA_WITH_MONITORS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_server_multi_transport_channel_data() {
    let buffer =
        ironrdp_testsuite_core::multi_transport_channel_data::SERVER_GCC_MULTI_TRANSPORT_CHANNEL_BLOCK_BUFFER.as_ref();

    assert_eq!(
        *ironrdp_testsuite_core::multi_transport_channel_data::SERVER_GCC_MULTI_TRANSPORT_CHANNEL_BLOCK,
        decode(buffer).unwrap()
    );
}

#[test]
fn multi_transport_with_undefined_flag_bits_decodes_and_retains_them() {
    // [MS-RDPBCGR] 2.2.1.3.8's transportFlags list has grown before; an
    // unknown bit must not fail the GCC exchange. The bit is retained so
    // re-encoding preserves the wire value.
    const UNDEFINED_BIT: u32 = 0x0000_0002; // undefined in 2.2.1.3.8

    let mut buffer =
        ironrdp_testsuite_core::multi_transport_channel_data::SERVER_GCC_MULTI_TRANSPORT_CHANNEL_BLOCK_BUFFER.to_vec();
    let flags = u32::from_le_bytes(buffer[0..4].try_into().unwrap()) | UNDEFINED_BIT;
    buffer[0..4].copy_from_slice(&flags.to_le_bytes());

    let data: MultiTransportChannelData = decode(buffer.as_slice()).expect("undefined transport bits are not fatal");

    assert_ne!(data.flags.bits() & UNDEFINED_BIT, 0);
    assert_eq!(encode_vec(&data).unwrap(), buffer);
}

#[test]
fn to_buffer_correctly_serializes_server_multi_transport_channel_data() {
    let data = ironrdp_testsuite_core::multi_transport_channel_data::SERVER_GCC_MULTI_TRANSPORT_CHANNEL_BLOCK.clone();
    let expected_buffer =
        ironrdp_testsuite_core::multi_transport_channel_data::SERVER_GCC_MULTI_TRANSPORT_CHANNEL_BLOCK_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_server_multi_transport_channel_data() {
    let data = ironrdp_testsuite_core::multi_transport_channel_data::SERVER_GCC_MULTI_TRANSPORT_CHANNEL_BLOCK.clone();
    let expected_buffer_len =
        ironrdp_testsuite_core::multi_transport_channel_data::SERVER_GCC_MULTI_TRANSPORT_CHANNEL_BLOCK_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_client_network_data_without_channels() {
    let buffer = CLIENT_NETWORK_DATA_WITHOUT_CHANNELS_BUFFER.as_ref();

    assert_eq!(*CLIENT_NETWORK_DATA_WITHOUT_CHANNELS, decode(buffer).unwrap());
}

#[test]
fn from_buffer_correctly_parses_client_network_data_with_channels() {
    let buffer = CLIENT_NETWORK_DATA_WITH_CHANNELS_BUFFER.as_ref();

    assert_eq!(*CLIENT_NETWORK_DATA_WITH_CHANNELS, decode(buffer).unwrap());
}

#[test]
fn to_buffer_correctly_serializes_client_network_data_without_channels() {
    let data = CLIENT_NETWORK_DATA_WITHOUT_CHANNELS.clone();
    let expected_buffer = CLIENT_NETWORK_DATA_WITHOUT_CHANNELS_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_client_network_data_with_channels() {
    let data = CLIENT_NETWORK_DATA_WITH_CHANNELS.clone();
    let expected_buffer = CLIENT_NETWORK_DATA_WITH_CHANNELS_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_client_network_data_without_channels() {
    let data = CLIENT_NETWORK_DATA_WITHOUT_CHANNELS.clone();
    let expected_buffer_len = CLIENT_NETWORK_DATA_WITHOUT_CHANNELS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_client_network_data_with_channels() {
    let data = CLIENT_NETWORK_DATA_WITH_CHANNELS.clone();
    let expected_buffer_len = CLIENT_NETWORK_DATA_WITH_CHANNELS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_server_network_data_without_channels_id() {
    let buffer = SERVER_NETWORK_DATA_WITHOUT_CHANNELS_ID_BUFFER.as_ref();

    assert_eq!(*SERVER_NETWORK_DATA_WITHOUT_CHANNELS_ID, decode(buffer).unwrap());
}

#[test]
fn from_buffer_correctly_parses_server_network_data_with_channels_id() {
    let buffer = SERVER_NETWORK_DATA_WITH_CHANNELS_ID_BUFFER.as_ref();

    assert_eq!(*SERVER_NETWORK_DATA_WITH_CHANNELS_ID, decode(buffer).unwrap());
}

#[test]
fn to_buffer_correctly_serializes_server_network_data_without_channels_id() {
    let data = SERVER_NETWORK_DATA_WITHOUT_CHANNELS_ID.clone();
    let expected_buffer = SERVER_NETWORK_DATA_WITHOUT_CHANNELS_ID_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_server_network_data_with_channels_id() {
    let data = SERVER_NETWORK_DATA_WITH_CHANNELS_ID.clone();
    let expected_buffer = SERVER_NETWORK_DATA_WITH_CHANNELS_ID_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_server_network_data_without_channels_id() {
    let data = SERVER_NETWORK_DATA_WITHOUT_CHANNELS_ID.clone();
    let expected_buffer_len = SERVER_NETWORK_DATA_WITHOUT_CHANNELS_ID_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_server_network_data_with_channels_id() {
    let data = SERVER_NETWORK_DATA_WITH_CHANNELS_ID.clone();
    let expected_buffer_len = SERVER_NETWORK_DATA_WITH_CHANNELS_ID_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_client_security_data() {
    let buffer = CLIENT_SECURITY_DATA_BUFFER.as_ref();

    assert_eq!(*CLIENT_SECURITY_DATA, decode(buffer).unwrap());
}

#[test]
fn client_security_data_with_undefined_method_bits_decodes_and_retains_them() {
    // [MS-RDPBCGR] 2.2.1.3.3: encryptionMethods is an advertisement and the
    // server selects only methods it knows; an unknown bit must not fail the
    // GCC exchange. The bit is retained so re-encoding preserves the wire
    // value. The server-selected method in ServerSecurityData stays strict.
    const UNDEFINED_BIT: u32 = 0x0000_0004; // undefined in 2.2.1.3.3

    let mut buffer = CLIENT_SECURITY_DATA_BUFFER.to_vec();
    let methods = u32::from_le_bytes(buffer[0..4].try_into().unwrap()) | UNDEFINED_BIT;
    buffer[0..4].copy_from_slice(&methods.to_le_bytes());

    let data: ClientSecurityData = decode(buffer.as_slice()).expect("undefined method bits are not fatal");

    assert_ne!(data.encryption_methods.bits() & UNDEFINED_BIT, 0);
    assert_eq!(encode_vec(&data).unwrap(), buffer);
}

#[test]
fn to_buffer_correctly_serializes_client_security_data() {
    let security_data = CLIENT_SECURITY_DATA.clone();
    let expected_buffer = CLIENT_SECURITY_DATA_BUFFER;

    let buf = encode_vec(&security_data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_client_security_data() {
    let data = CLIENT_SECURITY_DATA.clone();
    let expected_buffer_len = CLIENT_SECURITY_DATA_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_server_security_data_without_optional_fields() {
    let buffer = SERVER_SECURITY_DATA_WITHOUT_OPTIONAL_FIELDS_BUFFER.as_ref();

    assert_eq!(*SERVER_SECURITY_DATA_WITHOUT_OPTIONAL_FIELDS, decode(buffer).unwrap());
}

#[test]
fn from_buffer_correctly_parses_server_security_data_with_all_fields() {
    let buffer = SERVER_SECURITY_DATA_WITH_OPTIONAL_FIELDS_BUFFER;

    assert_eq!(
        *SERVER_SECURITY_DATA_WITH_OPTIONAL_FIELDS,
        decode(buffer.as_slice()).unwrap()
    );
}

#[test]
fn from_buffer_server_security_data_fails_with_invalid_server_random_length() {
    let buffer = SERVER_SECURITY_DATA_WITH_INVALID_SERVER_RANDOM_BUFFER;

    match decode::<ServerSecurityData>(buffer.as_slice()) {
        Err(e) if matches!(e.kind(), DecodeErrorKind::InvalidField { .. }) => (),
        res => panic!("Expected the invalid server random length error, got: {res:?}"),
    };
}

#[test]
fn to_buffer_correctly_serializes_server_security_data_without_optional_fields() {
    let security_data = SERVER_SECURITY_DATA_WITHOUT_OPTIONAL_FIELDS.clone();
    let expected_buffer = SERVER_SECURITY_DATA_WITHOUT_OPTIONAL_FIELDS_BUFFER;

    let buf = encode_vec(&security_data).unwrap();

    assert_eq!(expected_buffer.as_ref(), buf.as_slice());
}

#[test]
fn to_buffer_correctly_serializes_server_security_data_with_optional_fields() {
    let security_data = SERVER_SECURITY_DATA_WITH_OPTIONAL_FIELDS.clone();

    let buf = encode_vec(&security_data).unwrap();
    assert_eq!(buf, SERVER_SECURITY_DATA_WITH_OPTIONAL_FIELDS_BUFFER.as_slice());
}

#[test]
fn to_buffer_server_security_data_fails_on_mismatch_of_required_and_optional_fields() {
    let security_data = SERVER_SECURITY_DATA_WITH_MISMATCH_OF_REQUIRED_AND_OPTIONAL_FIELDS.clone();

    match encode_vec(&security_data) {
        Err(e) if matches!(e.kind(), EncodeErrorKind::InvalidField { .. }) => (),
        res => panic!("Expected the invalid input error, got: {res:?}"),
    };
}

#[test]
fn buffer_length_is_correct_for_server_security_data_without_optional_fields() {
    let data = SERVER_SECURITY_DATA_WITHOUT_OPTIONAL_FIELDS.clone();
    let expected_buffer_len = SERVER_SECURITY_DATA_WITHOUT_OPTIONAL_FIELDS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn buffer_length_is_correct_for_server_security_data_with_optional_fields() {
    let data = SERVER_SECURITY_DATA_WITH_OPTIONAL_FIELDS.clone();
    let expected_buffer_len = SERVER_SECURITY_DATA_WITH_OPTIONAL_FIELDS_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

#[test]
fn from_buffer_correctly_parses_conference_create_request() {
    assert_eq!(
        *CONFERENCE_CREATE_REQUEST,
        decode(CONFERENCE_CREATE_REQUEST_BUFFER.as_slice()).unwrap()
    );
}

#[test]
fn to_buffer_correctly_serializes_conference_create_request() {
    let data = CONFERENCE_CREATE_REQUEST.clone();

    let buf = encode_vec(&data).unwrap();

    assert_eq!(buf.as_slice(), CONFERENCE_CREATE_REQUEST_BUFFER.as_slice());
}

#[test]
fn buffer_length_is_correct_for_conference_create_request() {
    let len = CONFERENCE_CREATE_REQUEST.size();
    assert_eq!(len, CONFERENCE_CREATE_REQUEST_BUFFER.len());
}

#[test]
fn from_buffer_correctly_parses_conference_create_response() {
    let buffer = CONFERENCE_CREATE_RESPONSE_BUFFER;

    assert_eq!(*CONFERENCE_CREATE_RESPONSE, decode(buffer.as_slice()).unwrap());
}

// oracle: spec MS-RDPBCGR §4.1.4 (ConferenceCreateResponse::nodeID = 0x760a + 1001 = 30218 + 1001 = 31219)
#[test]
fn decoded_conference_create_response_reports_its_node_id() {
    let response: ConferenceCreateResponse = decode(CONFERENCE_CREATE_RESPONSE_BUFFER.as_slice()).unwrap();

    assert_eq!(response.user_id(), 31219);
}

#[test]
fn to_buffer_correctly_serializes_conference_create_response() {
    let data = CONFERENCE_CREATE_RESPONSE.clone();
    let expected_buffer = CONFERENCE_CREATE_RESPONSE_BUFFER;

    let buf = encode_vec(&data).unwrap();

    assert_eq!(expected_buffer.as_slice(), buf.as_slice());
}

#[test]
fn buffer_length_is_correct_for_conference_create_response() {
    let data = CONFERENCE_CREATE_RESPONSE.clone();
    let expected_buffer_len = CONFERENCE_CREATE_RESPONSE_BUFFER.len();

    let len = data.size();

    assert_eq!(expected_buffer_len, len);
}

/// Decoding any prefix of a Client Core Data block must never panic.
#[test]
fn decoding_truncated_client_core_data_does_not_panic() {
    let buffer = CLIENT_OPTIONAL_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_BUFFER;

    for len in 0..buffer.len() {
        let truncated = &buffer[..len];
        let result = std::panic::catch_unwind(|| decode::<ClientCoreData>(truncated));
        assert!(result.is_ok(), "prefix of length {len} panicked during decoding");
    }
}

/// desktopPhysicalHeight and deviceScaleFactor are mandatory when, respectively, desktopPhysicalWidth and
/// desktopScaleFactor are present: a block ending in between is rejected rather than read out of bounds.
#[test]
fn client_core_data_with_unpaired_optional_fields_is_rejected() {
    let buffer = CLIENT_OPTIONAL_CORE_DATA_WITH_ALL_OPTIONAL_FIELDS_BUFFER;
    let physical_width_end = CLIENT_OPTIONAL_CORE_DATA_TO_SERVER_SELECTED_PROTOCOL_BUFFER.len() + 4 /* desktopPhysicalWidth */;
    let desktop_scale_factor_end = physical_width_end
        + 4 /* desktopPhysicalHeight */
        + 2 /* desktopOrientation */
        + 4 /* desktopScaleFactor */;

    for end in [physical_width_end, desktop_scale_factor_end] {
        for len in end..end + 4 {
            let e = decode::<ClientCoreData>(&buffer[..len]).unwrap_err();
            assert!(
                matches!(e.kind(), DecodeErrorKind::NotEnoughBytes { .. }),
                "unexpected error for prefix of length {len}: {e:?}"
            );
        }
    }
}

fn read_per_length(buf: &[u8]) -> (usize, usize) {
    if buf[0] & 0x80 != 0 {
        let len = (usize::from(buf[0] & !0x80) << 8) | usize::from(buf[1]);
        (len, 2)
    } else {
        (usize::from(buf[0]), 1)
    }
}

fn minimal_client_gcc_blocks() -> ClientGccBlocks {
    let mut blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    blocks.network = None;
    blocks
}

// oracle: spec MS-RDPBCGR §2.2.1.3, §3.3.5.3.3; ITU-T T.124 §8.7, §9.5, §9.6
// oracle: property round-trip
#[rstest::rstest]
#[case::minimal(minimal_client_gcc_blocks())]
#[case::without_optional_fields(CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone())]
#[case::with_cluster(CLIENT_GCC_WITH_CLUSTER_OPTIONAL_FIELD.clone())]
#[case::with_all_optional_fields(CLIENT_GCC_WITH_ALL_OPTIONAL_FIELDS.clone())]
fn conference_create_request_connect_pdu_length_matches_encoded_payload(#[case] blocks: ClientGccBlocks) {
    let user_data_expected_len = blocks.size();
    let request = ConferenceCreateRequest::new(blocks).unwrap();
    let encoded = encode_vec(&request).unwrap();

    assert_eq!(encoded.len(), request.size());
    // Offset 0..7 holds ConnectData::Key choice (1 byte) and T.124 OID (6 bytes).
    assert_eq!(&encoded[..7], &[0x00, 0x05, 0x00, 0x14, 0x7c, 0x00, 0x01]);

    let (connect_pdu_len, connect_pdu_len_size) = read_per_length(&encoded[7..]);
    let connect_pdu_payload = &encoded[7 + connect_pdu_len_size..];
    assert_eq!(connect_pdu_len, connect_pdu_payload.len());

    // First 12 bytes of connectPDU payload are fixed GCC headers ending with "Duca".
    assert_eq!(
        &connect_pdu_payload[..12],
        &[0x00, 0x08, 0x00, 0x10, 0x00, 0x01, 0xc0, 0x00, 0x44, 0x75, 0x63, 0x61]
    );

    let (user_data_len, user_data_len_size) = read_per_length(&connect_pdu_payload[12..]);
    assert_eq!(user_data_len, user_data_expected_len);
    assert_eq!(connect_pdu_len, 12 + user_data_len_size + user_data_len);

    let decoded: ConferenceCreateRequest = decode(&encoded).unwrap();
    assert_eq!(decoded, request);
}

// oracle: regression #2684 (WALLIX Bastion / Redemption rejects 286-byte userData when connectPDU announces 298 instead of 300)
// oracle: spec MS-RDPBCGR §2.2.1.3, §3.3.5.3.3
#[test]
fn conference_create_request_wallix_286_byte_user_data_announces_300_byte_connect_pdu() {
    // Core (4 + 128 + 2 = 134) + security (4 + 8 = 12) + network (4 + 4 + 11 * 12 = 140) = 286.
    let mut blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    blocks.core.optional_data = ClientCoreOptionalData {
        post_beta2_color_depth: Some(ColorDepth::Bpp8),
        ..ClientCoreOptionalData::default()
    };
    blocks.network = Some(ClientNetworkData {
        channels: vec![
            ChannelDef {
                name: ChannelName::from_static(b"rdpdr\0\0\0"),
                options: ChannelOptions::INITIALIZED,
            };
            11
        ],
    });
    assert_eq!(blocks.size(), 286);

    let request = ConferenceCreateRequest::new(blocks).unwrap();
    let encoded = encode_vec(&request).unwrap();

    assert_eq!(encoded.len(), request.size());
    // ConnectData::connectPDU PER length encodes 300 (12 + 2 + 286) as 0x81 0x2c.
    assert_eq!(&encoded[7..9], &[0x81, 0x2c]);
    assert_eq!(read_per_length(&encoded[7..]), (300, 2));
    assert_eq!(encoded.len() - 9, 300);
    assert_eq!(read_per_length(&encoded[21..]), (286, 2));
}

// oracle: regression #2684 (older IronRDP clients wrote 0x81 0x28 = 296 instead of 0x81 0x2a = 298; decoding must remain tolerant)
#[test]
fn conference_create_request_decodes_legacy_short_connect_pdu_length() {
    let mut legacy = CONFERENCE_CREATE_REQUEST_BUFFER;
    legacy[7] = 0x81;
    legacy[8] = 0x28;

    let decoded: ConferenceCreateRequest = decode(legacy.as_slice()).unwrap();
    assert_eq!(decoded, *CONFERENCE_CREATE_REQUEST);
}

// oracle: mutant leaving the old `gcc_blocks.size() <= u16::MAX - 12` invariant
// in `ConferenceCreateRequest::new` accepts 65522-byte blocks whose encoded connectPDU
// length is 65536 (> u16::MAX), causing `ConferenceCreateRequest::size()` to panic.
#[test]
fn conference_create_request_rejects_gcc_blocks_exceeding_u16_connect_pdu_length() {
    let mut blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    blocks.core.optional_data = ClientCoreOptionalData {
        post_beta2_color_depth: Some(ColorDepth::Bpp8),
        client_product_id: Some(1),
        serial_number: Some(0),
        ..ClientCoreOptionalData::default()
    };
    blocks.network = Some(ClientNetworkData {
        channels: vec![
            ChannelDef {
                name: ChannelName::from_static(b"rdpdr\0\0\0"),
                options: ChannelOptions::INITIALIZED,
            };
            5444
        ],
    });
    blocks.monitor = Some(ClientMonitorData {
        monitors: vec![Monitor {
            left: 0,
            top: 0,
            right: 1919,
            bottom: 1079,
            flags: MonitorFlags::PRIMARY,
        }],
    });
    // Core (140) + security (12) + network (65336) + monitor (32) = 65520 -> connectPDU = 65534 <= u16::MAX.
    assert_eq!(blocks.size(), 65520);
    let ok_request = ConferenceCreateRequest::new(blocks.clone()).unwrap();
    let expected_size = 1 /* ConnectData::Key choice */
        + 6 /* T.124 OID */
        + 2 /* ConnectData::connectPDU PER length */
        + 12 /* ConnectGCCPDU header through H.221 key */
        + 2 /* UserData PER length */
        + 65520; /* UserData blocks */
    assert_eq!(ok_request.size(), expected_size);

    // Adding high_color_depth (+2 bytes) yields 65522 -> connectPDU = 65536 > u16::MAX.
    blocks.core.optional_data.high_color_depth = Some(HighColorDepth::Bpp24);
    assert_eq!(blocks.size(), 65522);
    let Err(err) = ConferenceCreateRequest::new(blocks) else {
        panic!("expected InvalidField error when connectPDU length exceeds u16::MAX");
    };
    assert!(matches!(err.kind(), DecodeErrorKind::InvalidField { .. }));
}

// oracle: property round-trip
#[test]
fn gcc_names_preserve_unpaired_surrogates() {
    let mut wire = encode_vec(&*CLIENT_CORE_DATA_WITHOUT_OPTIONAL_FIELDS).unwrap();
    for offset in [CLIENT_NAME_OFFSET, IME_FILE_NAME_OFFSET] {
        wire[offset..offset + 6].copy_from_slice(b"A\0\0\xd8B\0");
    }
    let decoded: ClientCoreData = decode(&wire).unwrap();
    // oracle: reference String::from_utf16 rejects a lone high surrogate.
    assert!(decoded.client_name.to_native().is_err());
    assert!(decoded.ime_file_name.to_native().is_err());
    assert_eq!(encode_vec(&decoded).unwrap(), wire);
}

// oracle: mutant reject full-width peer names or replace a lone surrogate at the cut
#[test]
fn gcc_names_accept_full_width_and_restore_the_terminator() {
    let mut wire = encode_vec(&*CLIENT_CORE_DATA_WITHOUT_OPTIONAL_FIELDS).unwrap();
    let client_end = CLIENT_NAME_OFFSET + (CLIENT_NAME_UNITS + 1) * 2;
    let ime_end = IME_FILE_NAME_OFFSET + (IME_FILE_NAME_UNITS + 1) * 2;
    wire[CLIENT_NAME_OFFSET..client_end].fill(0x41);
    wire[IME_FILE_NAME_OFFSET..ime_end].fill(0x42);
    wire[client_end - 4..client_end - 2].copy_from_slice(&0xd800u16.to_le_bytes());

    let decoded: ClientCoreData = decode(&wire).unwrap();
    let mut client = [0x4141; CLIENT_NAME_UNITS + 1];
    client[CLIENT_NAME_UNITS - 1] = 0xd800;
    assert_eq!(decoded.client_name.to_wire_units().as_ref(), client);
    assert_eq!(
        decoded.ime_file_name.to_wire_units().as_ref(),
        [0x4242; IME_FILE_NAME_UNITS + 1]
    );

    // oracle: spec MS-RDPBCGR §2.2.1.3.2 requires a terminator on output.
    wire[client_end - 2..client_end].fill(0);
    wire[ime_end - 2..ime_end].fill(0);
    assert_eq!(encode_vec(&decoded).unwrap(), wire);
}
