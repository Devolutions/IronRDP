use ironrdp_core::{decode, encode_vec};
use ironrdp_pdu::rdp::rdstls::{
    RDSTLS_VERSION_1, RdstlsAuthenticationResponse, RdstlsCapabilities, RdstlsPasswordAuthenticationRequest,
    RdstlsResultCode,
};
use ironrdp_str::prefixed::CbStringNullIncluded;
use proptest::prelude::*;

/// RDSTLS Capabilities PDU advertising version 1 only.
const CAPABILITIES: &[u8] = &[
    0x01, 0x00, // Version = RDSTLS_VERSION_1
    0x01, 0x00, // PduType = RDSTLS_TYPE_CAPABILITIES
    0x01, 0x00, // DataType = RDSTLS_DATA_CAPABILITIES
    0x01, 0x00, // SupportedVersions = RDSTLS_VERSION_1
];

fn authentication_response(result_code: u32) -> Vec<u8> {
    let mut pdu = vec![
        0x01, 0x00, // Version = RDSTLS_VERSION_1
        0x04, 0x00, // PduType = RDSTLS_TYPE_AUTHRSP
        0x01, 0x00, // DataType = RDSTLS_DATA_RESULT_CODE
    ];
    pdu.extend_from_slice(&result_code.to_le_bytes()); // ResultCode
    pdu
}

// oracle: spec MS-RDPBCGR §2.2.17.1
#[test]
fn capabilities_are_decoded() {
    let capabilities: RdstlsCapabilities = decode(CAPABILITIES).expect("valid RDSTLS Capabilities PDU");

    assert_eq!(capabilities.supported_versions, RDSTLS_VERSION_1);
}

// oracle: spec MS-RDPBCGR §2.2.17.4
#[rstest::rstest]
#[case::success(0x0000_0000, RdstlsResultCode::SUCCESS)]
#[case::access_denied(0x0000_0005, RdstlsResultCode::ACCESS_DENIED)]
#[case::logon_failure(0x0000_052E, RdstlsResultCode::LOGON_FAILURE)]
#[case::invalid_logon_hours(0x0000_0530, RdstlsResultCode::INVALID_LOGON_HOURS)]
#[case::password_expired(0x0000_0532, RdstlsResultCode::PASSWORD_EXPIRED)]
#[case::account_disabled(0x0000_0533, RdstlsResultCode::ACCOUNT_DISABLED)]
#[case::password_must_change(0x0000_0773, RdstlsResultCode::PASSWORD_MUST_CHANGE)]
#[case::account_locked_out(0x0000_0775, RdstlsResultCode::ACCOUNT_LOCKED_OUT)]
fn authentication_response_result_code_is_decoded(#[case] wire: u32, #[case] expected: RdstlsResultCode) {
    let response: RdstlsAuthenticationResponse =
        decode(&authentication_response(wire)).expect("valid RDSTLS Authentication Response PDU");

    assert_eq!(response.result_code, expected);
}

// oracle: spec MS-RDPBCGR §2.2.17.4
// PduType "MUST be set to RDSTLS_TYPE_AUTHRSP (0x0004)"; here it is RDSTLS_TYPE_CAPABILITIES in a PDU of the right size.
#[test]
fn authentication_response_with_another_pdu_type_is_rejected() {
    /// Offset of `PduType`: it follows the 2-byte `Version`.
    const PDU_TYPE_OFFSET: usize = 2;

    let mut response = authentication_response(0);
    response[PDU_TYPE_OFFSET..PDU_TYPE_OFFSET + 2].copy_from_slice(&[0x01, 0x00]);

    assert!(decode::<RdstlsAuthenticationResponse>(&response).is_err());
}

// oracle: spec MS-RDPBCGR §2.2.17.2
// UserName and Domain are Unicode with a null terminator that their length counts; the GUID and the password are
// copied verbatim.
#[test]
fn password_authentication_request_is_encoded() {
    let request = RdstlsPasswordAuthenticationRequest {
        redirection_guid: b"G\0U\0".to_vec(),
        username: "us".into(),
        domain: "d".into(),
        password: vec![0xDE, 0xAD, 0xBE],
    };

    let expected: &[u8] = &[
        0x01, 0x00, // Version = RDSTLS_VERSION_1
        0x02, 0x00, // PduType = RDSTLS_TYPE_AUTHREQ
        0x01, 0x00, // DataType = RDSTLS_DATA_PASSWORD_CREDS
        0x04, 0x00, // RedirectionGuidLength
        b'G', 0x00, b'U', 0x00, // RedirectionGuid
        0x06, 0x00, // UserNameLength
        b'u', 0x00, b's', 0x00, 0x00, 0x00, // UserName
        0x04, 0x00, // DomainLength
        b'd', 0x00, 0x00, 0x00, // Domain
        0x03, 0x00, // PasswordLength
        0xDE, 0xAD, 0xBE, // Password
    ];
    assert_eq!(encode_vec(&request).expect("encodable request"), expected);
}

// oracle: reference FreeRDP/FreeRDP@12d8399cf44c:libfreerdp/core/rdstls.c
// `rdstls_write_string` sends an absent user name or domain as a lone null terminator.
#[test]
fn empty_domain_is_sent_as_a_null_terminator() {
    let request = RdstlsPasswordAuthenticationRequest {
        redirection_guid: Vec::new(),
        username: "u".into(),
        domain: "".into(),
        password: vec![0x01],
    };

    let encoded = encode_vec(&request).expect("encodable request");

    let domain_offset = 2 /* Version */ + 2 /* PduType */ + 2 /* DataType */ + 2 /* RedirectionGuidLength */
        + 2 /* UserNameLength */ + 4 /* UserName */;
    assert_eq!(&encoded[domain_offset..domain_offset + 4], &[0x02, 0x00, 0x00, 0x00]);
}

fn any_name() -> impl Strategy<Value = CbStringNullIncluded> {
    prop_oneof![
        "[^\0]{0,64}".prop_map(CbStringNullIncluded::new),
        proptest::collection::vec(1..=u16::MAX, 0..64).prop_map(CbStringNullIncluded::from_wire_units),
    ]
}

fn any_password_authentication_request() -> impl Strategy<Value = RdstlsPasswordAuthenticationRequest> {
    (
        proptest::collection::vec(any::<u8>(), 0..64),
        any_name(),
        any_name(),
        proptest::collection::vec(any::<u8>(), 1..512),
    )
        .prop_map(
            |(redirection_guid, username, domain, password)| RdstlsPasswordAuthenticationRequest {
                redirection_guid,
                username,
                domain,
                password,
            },
        )
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn password_authentication_request_round_trips(request in any_password_authentication_request()) {
        let encoded = encode_vec(&request).unwrap();

        prop_assert_eq!(decode::<RdstlsPasswordAuthenticationRequest>(&encoded).unwrap(), request);
    }

    // oracle: property round-trip
    #[test]
    fn authentication_response_round_trips(result_code in any::<u32>()) {
        let response = RdstlsAuthenticationResponse { result_code: RdstlsResultCode(result_code) };

        prop_assert_eq!(decode::<RdstlsAuthenticationResponse>(&encode_vec(&response).unwrap()).unwrap(), response);
    }
}

// oracle: mutant RdstlsPasswordAuthenticationRequest Debug output exposing the GUID or password bytes or omitting the
// user name.
#[test]
fn password_authentication_request_debug_redacts_guid_and_password() {
    let request = RdstlsPasswordAuthenticationRequest {
        redirection_guid: b"guidsecret".to_vec(),
        username: "Administrator".into(),
        domain: "".into(),
        password: b"blobsecret".to_vec(),
    };

    let rendered = format!("{request:?}");
    assert!(rendered.contains("Administrator"));
    for secret in [b"guidsecret", b"blobsecret"] {
        assert!(!rendered.contains(&format!("{secret:?}")));
        assert!(!rendered.contains(&format!("{:?}", secret.to_vec())));
    }
}

fn authentication_bytes(username: &[u8], domain: &[u8]) -> Vec<u8> {
    [
        b"\x01\0\x02\0\x01\0".as_slice(), // Version, PDU type and data type
        b"\x01\0G",                       // RedirectionGuidLength and RedirectionGuid
        username,
        domain,
        b"\x01\0P", // PasswordLength and Password
    ]
    .concat()
}

#[test]
fn authentication_preserves_unpaired_surrogates() {
    // The user name contains a lone high surrogate and the domain contains a lone low surrogate.
    let bytes = authentication_bytes(&[4, 0, 0, 0xd8, 0, 0], &[4, 0, 0, 0xdc, 0, 0]);
    // oracle: mutant eagerly converting the names to text rejects complete UTF-16 units before use.
    let request = decode::<RdstlsPasswordAuthenticationRequest>(&bytes).unwrap();
    // oracle: reference std::char::decode_utf16
    assert!(request.username.to_native().is_err());
    assert!(request.domain.to_native().is_err());
    // oracle: property round-trip
    assert_eq!(encode_vec(&request).unwrap(), bytes);
}

#[rstest::rstest]
#[case::missing(&[2, 0, b'u', 0], &[0, 0])]
#[case::redundant(&[6, 0, b'u', 0, 0, 0, 0, 0], &[4, 0, 0, 0, 0, 0])]
fn authentication_normalizes_terminators(#[case] username: &[u8], #[case] domain: &[u8]) {
    let bytes = authentication_bytes(username, domain);
    // oracle: reference IronRDP 8dd528207 read_unicode_field accepts complete length-delimited units
    // regardless of the number of trailing terminators.
    let request = decode::<RdstlsPasswordAuthenticationRequest>(&bytes).unwrap();
    // oracle: spec MS-RDPBCGR §2.2.17.2
    let expected = authentication_bytes(&[4, 0, b'u', 0, 0, 0], &[2, 0, 0, 0]);
    assert_eq!(encode_vec(&request).unwrap(), expected);
}

// oracle: spec MS-RDPBCGR §2.2.17.2
#[test]
fn authentication_rejects_incomplete_code_units() {
    let bytes = authentication_bytes(&[1, 0, b'u'], &[2, 0, 0, 0]);
    assert!(decode::<RdstlsPasswordAuthenticationRequest>(&bytes).is_err());
}

#[test]
fn authentication_cannot_encode_a_name_whose_terminator_overflows_the_prefix() {
    // The largest even byte count fits on input but leaves no room for a counted terminator.
    let length = u16::MAX - 1;
    let mut name = length.to_le_bytes().to_vec();
    name.extend_from_slice(&[0, 0xd8].repeat(usize::from(length) / 2));
    // oracle: mutant a decoder truncates or rejects a complete field to make room for a terminator.
    let bytes = authentication_bytes(&name, &[2, 0, 0, 0]);
    let request = decode::<RdstlsPasswordAuthenticationRequest>(&bytes).unwrap();
    // oracle: mutant silently dropping the last unit to fit a counted terminator.
    assert_eq!(request.username.utf16_len(), usize::from(length) / 2);
    // oracle: spec MS-RDPBCGR §2.2.17.2
    assert!(encode_vec(&request).is_err());
}
