use ironrdp_core::{DecodeErrorKind, decode, encode_vec};
use ironrdp_pdu::mcs::decode_send_data_indication;
use ironrdp_pdu::rdp::client_info::{ClientInfo, PasswordCookie};
use ironrdp_pdu::rdp::headers::{ServerDeactivateAll, ShareControlHeader, ShareControlPdu};
use ironrdp_pdu::rdp::server_redirection::{
    ServerRedirectionFlags, ServerRedirectionPdu, StandardSecurityServerRedirection, decode_server_redirection,
};
use ironrdp_testsuite_core::client_info::CLIENT_INFO_UNICODE;

/// The annotated Enhanced Security Server Redirection PDU of [MS-RDPBCGR] 4.6, TPKT header included.
const ANNOTATED_PDU: &[u8] = include_bytes!("../../test_data/pdu/rdp/enhanced_security_server_redirection.pdu");

/// Offset of the MCS user data (the Share Control Header) in [`ANNOTATED_PDU`]: TPKT (4), X.224 (3), SDin (8).
const USER_DATA_OFFSET: usize = 15;

/// Offset and length of the `Password` field in [`ANNOTATED_PDU`], per the annotation.
const PASSWORD_RANGE: core::ops::Range<usize> = 0xAB..0xAB + 120;

fn annotated_redirection() -> ServerRedirectionPdu {
    let ctx = decode_send_data_indication(ANNOTATED_PDU).expect("Send Data Indication");
    *decode_server_redirection(ctx.user_data)
        .expect("valid Server Redirection PDU")
        .expect("a Server Redirection PDU")
}

// oracle: spec MS-RDPBCGR §4.6
#[test]
fn decodes_the_annotated_enhanced_security_server_redirection_pdu() {
    let redirection = annotated_redirection();

    assert_eq!(redirection.session_id, 2);
    assert_eq!(redirection.flags.bits(), 0x0000_0B1D);
    assert_eq!(
        redirection.target_net_address,
        Some("2001:4898:2b:2:9de7:4569:fb39:ef29".into())
    );
    assert_eq!(redirection.username, Some("administrator".into()));
    assert_eq!(redirection.domain, Some("TS-STRESS1".into()));
    assert_eq!(redirection.password.as_deref(), Some(&ANNOTATED_PDU[PASSWORD_RANGE]));
    assert_eq!(
        redirection.target_fqdn,
        Some("jiazou-test2.ts-stress1.nttest.microsoft.com".into())
    );
    assert_eq!(redirection.target_netbios_name, Some("JIAZOU-TEST2".into()));
    assert_eq!(
        redirection.target_net_addresses,
        Some(vec![
            "2001:4898:2b:2:9de7:4569:fb39:ef29".into(),
            "157.59.240.144".into()
        ])
    );
    assert_eq!(redirection.load_balance_info, None);
    assert_eq!(redirection.target_certificate, None);
}

// oracle: reference FreeRDP/FreeRDP@12d8399cf44c:libfreerdp/core/rdp.c
// `rdp_write_share_control_header` sets the 0x10 version bit on every PDU type, so FreeRDP-based servers such as
// gnome-remote-desktop send this PDU with a `pduType` of 0x1A rather than the 0x000A of the MS-RDPBCGR 4.6 example.
#[test]
fn enhanced_security_server_redirection_with_freerdp_pdu_version_is_decoded() {
    /// Offset of the `pduType` low byte: it follows the 2-byte `totalLength`.
    const PDU_TYPE_OFFSET: usize = USER_DATA_OFFSET + 2;

    let mut pdu = ANNOTATED_PDU.to_vec();
    pdu[PDU_TYPE_OFFSET] = 0x1A;

    let ctx = decode_send_data_indication(&pdu).expect("Send Data Indication");
    let redirection = decode_server_redirection(ctx.user_data)
        .expect("valid Server Redirection PDU")
        .expect("a Server Redirection PDU");

    assert_eq!(*redirection, annotated_redirection());
}

// oracle: spec MS-RDPBCGR §4.6
// The padding fields, whose values "MUST be ignored", are expected as zeros.
#[test]
fn encodes_the_annotated_enhanced_security_server_redirection_pdu() {
    let header = ShareControlHeader {
        share_control_pdu: ShareControlPdu::ServerRedirect(Box::new(annotated_redirection())),
        pdu_source: 1002,
        share_id: 0,
    };

    let mut expected = ANNOTATED_PDU[USER_DATA_OFFSET..].to_vec();
    // pad2Octets after the Share Control Header.
    expected[6..8].fill(0);
    // Pad at the end of the Server Redirection Packet, before pad1Octet.
    let pad_end = expected.len() - 1;
    expected[pad_end - 8..pad_end].fill(0);

    assert_eq!(encode_vec(&header).unwrap(), expected);
}

// oracle: spec MS-RDPBCGR §2.2.13.2.1
// A Basic Security Header carrying SEC_REDIRECTION_PKT (0x0400) with flagsHi zero, then the Server Redirection Packet
// whose Flags field is SEC_REDIRECTION_PKT as well.
#[test]
fn standard_security_server_redirection_is_recognized_on_the_io_channel() {
    let redirection = ServerRedirectionPdu {
        session_id: 3,
        flags: ServerRedirectionFlags::DONT_STORE_USERNAME,
        load_balance_info: Some(b"Cookie: msts=3640205228.15629.0000\r\n".to_vec()),
        username: Some("user".into()),
        target_fqdn: Some("target.example.com".into()),
        ..ServerRedirectionPdu::default()
    };
    let encoded = encode_vec(&StandardSecurityServerRedirection {
        redirection: redirection.clone(),
    })
    .unwrap();

    assert_eq!(encoded[..6], [0x00, 0x04, 0x00, 0x00, 0x00, 0x04]);
    // oracle: spec MS-RDPBCGR §2.2.13.1
    // RedirFlags as sent: LB_LOAD_BALANCE_INFO (0x02) | LB_USERNAME (0x04) | LB_DONTSTOREUSERNAME (0x20) |
    // LB_TARGET_FQDN (0x100).
    let expected = ServerRedirectionPdu {
        flags: ServerRedirectionFlags::from_bits_retain(0x0000_0126),
        ..redirection
    };
    assert_eq!(decode_server_redirection(&encoded).unwrap(), Some(Box::new(expected)));
}

// oracle: spec MS-RDPBCGR §2.2.8.1.1.1.1
// A Server Deactivate All PDU has PDU type 0x6, not PDUTYPE_SERVER_REDIR_PKT (0xA).
#[test]
fn other_share_control_pdus_are_not_server_redirections() {
    let deactivate_all = encode_vec(&ShareControlHeader {
        share_control_pdu: ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll),
        pdu_source: 1002,
        share_id: 0x0001_0000,
    })
    .unwrap();

    assert_eq!(decode_server_redirection(&deactivate_all).unwrap(), None);
}

// oracle: spec MS-RDPBCGR §2.2.3.1.1
// The PDUVersion subfield of a Deactivate All PDU "MUST be set to TS_PROTOCOL_VERSION (0x1)"; only the Enhanced
// Security Server Redirection PDU sets it to zero (§2.2.13.3.1).
#[test]
fn share_control_pdu_other_than_a_redirection_with_pdu_version_zero_is_rejected() {
    /// Offset of the `pduType` low byte: it follows the 2-byte `totalLength`.
    const PDU_TYPE_OFFSET: usize = 2;
    /// `PDUTYPE_DEACTIVATEALLPDU` with `TS_PROTOCOL_VERSION`.
    const DEACTIVATE_ALL_VERSION_1: u8 = 0x16;

    let mut deactivate_all = encode_vec(&ShareControlHeader {
        share_control_pdu: ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll),
        pdu_source: 1002,
        share_id: 0x0001_0000,
    })
    .unwrap();
    assert_eq!(deactivate_all[PDU_TYPE_OFFSET], DEACTIVATE_ALL_VERSION_1);
    decode::<ShareControlHeader>(&deactivate_all).expect("the same PDU with version 1 is valid");

    deactivate_all[PDU_TYPE_OFFSET] = 0x06;

    let error = decode::<ShareControlHeader>(&deactivate_all).expect_err("version 0 outside a redirection");
    assert!(
        matches!(
            error.kind(),
            DecodeErrorKind::InvalidField {
                field: "pdu_version",
                ..
            }
        ),
        "{error}"
    );
}

// oracle: spec MS-RDPBCGR §2.2.13.1.2
// The container layout, Base64-encoded with Python's `base64` module and split by the CR LF line breaks that FreeRDP
// `rdp_redirection_read_base64_wchar` strips.
#[test]
fn target_certificate_is_read_from_base64_with_line_breaks() {
    const BASE64: &str = "AQAAAAAAAAAC\r\nAAAACQkgAAAA\r\nAQAAAAUAAAAw\r\nAwIBBQ==";
    // An unrelated element, then the DER-encoded certificate.
    const CERTIFICATE: [u8; 5] = [0x30, 0x03, 0x02, 0x01, 0x05];

    let text: Vec<u8> = BASE64.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut packet = Vec::new();
    packet.extend_from_slice(&0x0400u16.to_le_bytes()); // Flags
    packet.extend_from_slice(&u16::try_from(16 + text.len()).unwrap().to_le_bytes()); // Length
    packet.extend_from_slice(&9u32.to_le_bytes()); // SessionID
    packet.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // RedirFlags: LB_TARGET_CERTIFICATE
    packet.extend_from_slice(&u32::try_from(text.len()).unwrap().to_le_bytes()); // TargetCertificateLength
    packet.extend_from_slice(&text);

    let redirection: ServerRedirectionPdu = decode(&packet).unwrap();

    let container = redirection.target_certificate.expect("target certificate");
    assert_eq!(container.elements.len(), 2);
    assert_eq!(container.certificate_der(), Some(CERTIFICATE.as_slice()));
}

// oracle: reference awakecoding/FreeRDP@16a7c2ec2fd0:libfreerdp/core/info.c
// `rdp_write_info_packet` sends the cookie as the Password field, cbPassword including the cookie's own trailing null,
// followed by the mandatory null terminator.
#[test]
fn client_info_sends_a_password_cookie_verbatim() {
    // An unpaired UTF-16 surrogate makes the cookie unreadable as text.
    let cookie = vec![0x00, 0xD8, 0x42, 0x00, 0x00, 0x00];
    let client_info = ClientInfo {
        password_cookie: Some(PasswordCookie(cookie.clone())),
        ..CLIENT_INFO_UNICODE.clone()
    };

    let encoded = encode_vec(&client_info).unwrap();
    let decoded: ClientInfo = decode(&encoded).unwrap();

    // CodePage (4), flags (4), cbDomain (2), cbUserName (2), then cbPassword.
    assert_eq!(encoded[12..14], [6, 0]);
    assert_eq!(decoded.password_cookie, Some(PasswordCookie(cookie)));
    assert_eq!(decoded.credentials.password, "");
}

fn decoded_password_cookie(cookie: &[u8]) -> (String, Option<PasswordCookie>) {
    let client_info = ClientInfo {
        password_cookie: Some(PasswordCookie(cookie.to_vec())),
        ..CLIENT_INFO_UNICODE.clone()
    };
    let mut decoded: ClientInfo = decode(&encode_vec(&client_info).unwrap()).unwrap();
    (
        core::mem::take(&mut decoded.credentials.password),
        decoded.password_cookie,
    )
}

// oracle: spec MS-RDPBCGR §2.2.13.1
// The Password field is an opaque cookie passed to the target as is, so a cookie whose leading code units read as text
// must not be cut at its first null code unit.
#[test]
fn client_info_keeps_a_password_cookie_with_an_embedded_null() {
    let cookie = [0x41, 0x00, 0x00, 0x00, 0x00, 0xD8, 0x00, 0x00];

    assert_eq!(
        decoded_password_cookie(&cookie),
        (String::new(), Some(PasswordCookie(cookie.to_vec())))
    );
}

// oracle: spec MS-RDPBCGR §4.6
// The annotated cookie is valid UTF-16 text and ends with its own null terminator.
#[test]
fn client_info_keeps_a_valid_utf16_password_cookie() {
    let cookie = &ANNOTATED_PDU[PASSWORD_RANGE];

    assert_eq!(
        decoded_password_cookie(cookie),
        (String::new(), Some(PasswordCookie(cookie.to_vec())))
    );
}

/// A Server Redirection Packet with no optional field and the given `Length`, followed by `trailing` bytes.
fn packet_with_length(length: u16, trailing: usize) -> Vec<u8> {
    let mut packet = Vec::new();
    packet.extend_from_slice(&0x0400u16.to_le_bytes()); // Flags
    packet.extend_from_slice(&length.to_le_bytes()); // Length
    packet.extend_from_slice(&1u32.to_le_bytes()); // SessionID
    packet.extend_from_slice(&0u32.to_le_bytes()); // RedirFlags
    packet.resize(packet.len() + trailing, 0);
    packet
}

// oracle: spec MS-RDPBCGR §2.2.13.1
// Length is the overall length of the packet, which cannot be shorter than its fixed fields.
#[test]
fn server_redirection_length_shorter_than_its_fields_is_rejected() {
    assert!(decode::<ServerRedirectionPdu>(&packet_with_length(8, 0)).is_err());
}

// oracle: spec MS-RDPBCGR §2.2.13.1
// Only the optional 8-byte Pad may be missing from the bytes Length counts.
#[test]
fn server_redirection_length_past_the_padding_is_rejected() {
    assert!(decode::<ServerRedirectionPdu>(&packet_with_length(12 + 9, 0)).is_err());
}

// oracle: reference awakecoding/FreeRDP@16a7c2ec2fd0:libfreerdp/core/redirection.c
// `rdp_recv_server_redirection_pdu` skips the Pad only when present, because "some versions of windows don't included
// this padding before closing the connection".
#[test]
fn server_redirection_without_its_counted_padding_is_accepted() {
    assert!(decode::<ServerRedirectionPdu>(&packet_with_length(12 + 8, 0)).is_ok());
    assert!(decode::<ServerRedirectionPdu>(&packet_with_length(12 + 8, 8)).is_ok());
}

// oracle: property round-trip
#[test]
fn redirection_preserves_unpaired_surrogates() {
    // A username containing a lone high surrogate, followed by its terminator and the packet pad.
    let wire = b"\0\x04\x1c\0\0\0\0\0\x04\0\0\0\x04\0\0\0\0\xd8\0\0\0\0\0\0\0\0\0\0";
    let pdu = decode::<ServerRedirectionPdu>(wire).unwrap();
    assert_eq!(encode_vec(&pdu).unwrap(), wire);
}

// oracle: reference Devolutions/IronRDP@8dd528207:crates/ironrdp-pdu/src/utils.rs accepts unterminated strings.
#[test]
fn redirection_normalizes_unterminated_username() {
    let wire = b"\0\x04\x1a\0\0\0\0\0\x04\0\0\0\x02\0\0\0A\0\0\0\0\0\0\0\0\0";
    let pdu = decode::<ServerRedirectionPdu>(wire).unwrap();
    // oracle: spec MS-RDPBCGR §2.2.13.1
    assert_eq!(
        encode_vec(&pdu).unwrap(),
        b"\0\x04\x1c\0\0\0\0\0\x04\0\0\0\x04\0\0\0A\0\0\0\0\0\0\0\0\0\0\0"
    );
}

// oracle: spec MS-RDPBCGR §2.2.13.1
// oracle: mutant validating padding after the first null
#[test]
fn redirection_ignores_invalid_padding_when_reading_text() {
    use ironrdp_pdu::rdp::server_redirection::redirection_text;

    let wire = b"\0\x04\x20\0\0\0\0\0\x04\0\0\0\x08\0\0\0A\0\0\0\0\xd8\0\0\0\0\0\0\0\0\0\0";
    let pdu = decode::<ServerRedirectionPdu>(wire).unwrap();
    assert_eq!(redirection_text(pdu.username.as_ref().unwrap()).unwrap(), "A");
    // oracle: property round-trip
    assert_eq!(encode_vec(&pdu).unwrap(), wire);
}

// oracle: spec MS-RDPBCGR §2.2.13.1
#[test]
fn redirection_rejects_partial_code_units() {
    let wire = b"\0\x04\x17\0\0\0\0\0\x04\0\0\0\x03\0\0\0A\0\0";
    assert!(decode::<ServerRedirectionPdu>(wire).is_err());
}

// oracle: spec MS-RDPBCGR §2.2.13.1 and §2.2.13.1.1
#[test]
fn redirection_writes_one_terminator() {
    let pdu = ServerRedirectionPdu {
        username: Some("A\0\0".into()),
        target_net_addresses: Some(vec!["A\0\0".into()]),
        ..ServerRedirectionPdu::default()
    };
    let expected = [
        b"\0\x04\x2c\0\0\0\0\0\x04\x08\0\0".as_slice(),
        b"\x04\0\0\0A\0\0\0",
        b"\x0c\0\0\0\x01\0\0\0\x04\0\0\0A\0\0\0",
        &[0; 8],
    ]
    .concat();
    assert_eq!(encode_vec(&pdu).unwrap(), expected);
}

proptest::proptest! {
    // oracle: property round-trip
    #[test]
    fn redirection_round_trips_raw_username_units(units in proptest::collection::vec(proptest::num::u16::ANY, 0..128)) {
        use ironrdp_pdu::rdp::server_redirection::CbU32StringNullIncluded;

        let packet = ServerRedirectionPdu {
            flags: ServerRedirectionFlags::USERNAME,
            username: Some(CbU32StringNullIncluded::from_wire_units(units)),
            ..ServerRedirectionPdu::default()
        };
        let wire = encode_vec(&packet).unwrap();
        proptest::prop_assert_eq!(decode::<ServerRedirectionPdu>(&wire).unwrap(), packet);
    }
}
