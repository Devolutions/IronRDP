use ironrdp_assistance::invitation::{
    ConnectionString1, ConnectionString2, ExpertBlob, Invitation, InvitationError, InvitationKind, MachineAddress,
    WebSocketListener, build_expert_blob, decrypt_pass_stub, encrypt_pass_stub, hex_decode, hex_encode,
    verify_encrypted_pass_stub,
};
use ironrdp_assistance::remdesk::RaProtocolVersion;
use proptest::prelude::*;
use rstest::rstest;

use super::{
    TYPE1_ENCRYPTED_PASS_STUB, TYPE1_PASSWORD, TYPE2_ENCRYPTED_PASS_STUB, TYPE2_LONG_ENCRYPTED_PASS_STUB,
    TYPE2_LONG_PASSWORD, TYPE2_PASSWORD, samples,
};

fn address(host: &str, port: u16) -> MachineAddress {
    MachineAddress {
        host: host.to_owned(),
        port,
    }
}

// oracle: reference FreeRDP TestCommonAssistance.c test_msrsc_incident_file_type1
#[test]
fn first_type_invitation_is_parsed() {
    let invitation = Invitation::parse(samples::INCIDENT_FILE_TYPE1, Some(TYPE1_PASSWORD)).unwrap();

    assert_eq!(invitation.kind, InvitationKind::Type1);
    assert_eq!(invitation.protocol_version(), RaProtocolVersion::V1);
    assert_eq!(invitation.username.as_deref(), Some("Administrator"));
    assert_eq!(
        invitation.rc_ticket.as_deref(),
        Some(
            "65538,1,10.0.3.105:3389;winxpsp3.contoso3.com:3389,*,rb+v0oPmEISmi8N2zK/vuhgul/ABqlDt6wW0VxMyxK8=,*,*,IuaRySSbPDNna4+2mKcsKxsbJFI="
        )
    );
    assert!(invitation.rc_ticket_encrypted);
    assert_eq!(invitation.lh_ticket, None);
    assert_eq!(invitation.pass_stub.as_deref(), Some("RT=0PvIndan52*"));
    assert_eq!(invitation.dt_start, Some(1_314_905_741));
    assert_eq!(invitation.dt_length, Some(180));
    assert!(!invitation.low_speed);
    assert_eq!(invitation.ra_session_id, "rb+v0oPmEISmi8N2zK/vuhgul/ABqlDt6wW0VxMyxK8=");
    assert_eq!(
        invitation.ra_specific_params.as_deref(),
        Some("IuaRySSbPDNna4+2mKcsKxsbJFI=")
    );
    assert_eq!(
        invitation.addresses,
        [address("10.0.3.105", 3389), address("winxpsp3.contoso3.com", 3389)]
    );
    assert_eq!(invitation.ra_connection_string(), invitation.rc_ticket.as_deref());
}

// oracle: reference FreeRDP TestCommonAssistance.c (TEST_MSRC_INCIDENT_PASSWORD_TYPE1_ENC)
#[test]
fn first_type_pass_stub_encrypts_as_freerdp_does() {
    let invitation = Invitation::parse(samples::INCIDENT_FILE_TYPE1, None).unwrap();
    assert_eq!(
        invitation.encrypted_pass_stub(TYPE1_PASSWORD).unwrap(),
        TYPE1_ENCRYPTED_PASS_STUB
    );
}

// oracle: reference FreeRDP TestCommonAssistance.c test_msrsc_incident_file_type2 and its decrypted connection string 2 comment
#[test]
fn second_type_invitation_is_decrypted_and_parsed() {
    let invitation = Invitation::parse(samples::INCIDENT_FILE_TYPE2, Some(TYPE2_PASSWORD)).unwrap();

    assert_eq!(invitation.kind, InvitationKind::Type2);
    assert_eq!(invitation.protocol_version(), RaProtocolVersion::V2);
    assert_eq!(invitation.username.as_deref(), Some("awake"));
    assert_eq!(invitation.pass_stub.as_deref(), Some("WB^6HsrIaFmEpi"));
    assert_eq!(invitation.dt_start, Some(1_403_972_263));
    assert_eq!(invitation.dt_length, Some(14_400));
    assert!(invitation.connection_string2.as_deref().unwrap().starts_with("<E>"));
    assert_eq!(
        invitation.ra_session_id,
        "+ULZ6ifjoCa6cGPMLQiGHRPwkg6VyJqGwxMnO6GcelwUh9a6/FBq3It5ADSndmLL"
    );
    assert_eq!(
        invitation.ra_specific_params.as_deref(),
        Some("BNRjdu97DyczQSRuMRrDWoue+HA=")
    );
    assert_eq!(
        invitation.addresses,
        [
            address("fe80::1032:53d9:5a01:909b%3", 49228),
            address("fe80::3d8f:9b2d:6b4e:6aa%6", 49229),
            address("192.168.1.200", 49230),
            address("169.254.6.170", 49231),
        ]
    );
    // FreeRDP presents RCTICKET when the invitation has one.
    assert_eq!(invitation.ra_connection_string(), invitation.rc_ticket.as_deref());
    assert_eq!(
        invitation.encrypted_pass_stub(TYPE2_PASSWORD).unwrap(),
        TYPE2_ENCRYPTED_PASS_STUB
    );
}

// oracle: reference FreeRDP TestCommonAssistance.c (connectionstr3, connectionpwd3_enc)
#[test]
fn long_second_type_invitation_is_decrypted() {
    let invitation = Invitation::parse(samples::INCIDENT_FILE_TYPE2_LONG, Some(TYPE2_LONG_PASSWORD)).unwrap();

    assert_eq!(invitation.kind, InvitationKind::Type2);
    assert_eq!(invitation.username.as_deref(), Some("fx"));
    assert_eq!(invitation.rc_ticket, None);
    assert!(!invitation.ra_session_id.is_empty());
    assert!(!invitation.addresses.is_empty());
    assert_eq!(
        invitation.ra_connection_string(),
        invitation.connection_string2.as_deref()
    );
    assert_eq!(
        invitation.encrypted_pass_stub(TYPE2_LONG_PASSWORD).unwrap(),
        TYPE2_LONG_ENCRYPTED_PASS_STUB
    );
}

// oracle: reference FreeRDP TestCommonAssistance.c test_msrsc_incident_file_type2 (connectionstr2, no PassStub)
#[test]
fn bare_connection_string_2_is_parsed() {
    let invitation = Invitation::parse(samples::CONNECTION_STRING2, None).unwrap();

    assert_eq!(invitation.kind, InvitationKind::ConnectionString2);
    assert_eq!(
        invitation.ra_session_id,
        "8rYm30RBW8/4dAWoUsWbFCF5jno/7jr5tNpHQc2goLbw4uuBBJvLsU02YYLlBMg5"
    );
    assert_eq!(
        invitation.ra_specific_params.as_deref(),
        Some("YiKwWUY8Ioq5NB3wAQHSbs5kwrM=")
    );
    assert_eq!(
        invitation.ra_specific_params2.as_deref(),
        Some("sha256:wKSAkAV3sBfa9WpuRFJcP9q1twJc6wOBuoJ9tsyXwpk=")
    );
    assert_eq!(
        invitation.addresses,
        [
            address("2001:4898:1a:5:79e2:3356:9b22:3470", 49749),
            address("172.31.250.64", 49751),
        ]
    );
    assert_eq!(invitation.encrypted_pass_stub("any"), None);
    assert_eq!(invitation.ra_connection_string(), Some(samples::CONNECTION_STRING2));
}

// oracle: reference FreeRDP TestCommonAssistance.c fail_tests
#[test]
fn freerdp_failure_samples_are_rejected() {
    for sample in samples::FAIL_TESTS {
        assert!(Invitation::parse(sample, None).is_err(), "{sample}");
    }
}

// oracle: spec MS-RAI §6 (the LHTICKET is encrypted with a key derived from the invitation password)
#[test]
fn second_type_invitation_needs_the_right_password() {
    assert_eq!(
        Invitation::parse(samples::INCIDENT_FILE_TYPE2, None),
        Err(InvitationError::PasswordRequired)
    );
    assert!(Invitation::parse(samples::INCIDENT_FILE_TYPE2, Some("WRONGPASSWRD")).is_err());
}

// oracle: spec MS-RAI §1.1 (Unicode strings are UTF-16LE) and §6 (the sample files declare encoding="Unicode");
// mutant guard against the byte order marks, a UTF-16LE file without one, and a truncated UTF-16 file
#[test]
fn utf16_invitation_file_is_parsed_like_its_text() {
    let expected = Invitation::parse(samples::INCIDENT_FILE_TYPE1, None).unwrap();

    let mut utf16_with_bom = vec![0xFF, 0xFE];
    utf16_with_bom.extend(samples::INCIDENT_FILE_TYPE1.encode_utf16().flat_map(u16::to_le_bytes));
    utf16_with_bom.extend([0x00, 0x00]);
    assert_eq!(Invitation::parse_bytes(&utf16_with_bom, None).unwrap(), expected);

    let utf16_without_bom: Vec<u8> = utf16_with_bom[2..].to_vec();
    assert_eq!(Invitation::parse_bytes(&utf16_without_bom, None).unwrap(), expected);

    let mut utf8_with_bom = vec![0xEF, 0xBB, 0xBF];
    utf8_with_bom.extend_from_slice(samples::INCIDENT_FILE_TYPE1.as_bytes());
    assert_eq!(Invitation::parse_bytes(&utf8_with_bom, None).unwrap(), expected);

    assert_eq!(
        Invitation::parse_bytes(&[0xFF, 0xFE, 0x3C], None),
        Err(InvitationError::InvalidEncoding)
    );
}

// oracle: mutant guard against the tickets, the PassStub or the session identifier reaching Debug output
#[test]
fn invitation_debug_output_hides_secrets() {
    let first = Invitation::parse(samples::INCIDENT_FILE_TYPE1, None).unwrap();
    let second = Invitation::parse(samples::INCIDENT_FILE_TYPE2, Some(TYPE2_PASSWORD)).unwrap();
    for invitation in [first, second] {
        let debug = format!("{invitation:?}");
        assert!(debug.contains("username: "));
        for field in [
            "rc_ticket: ",
            "lh_ticket",
            "pass_stub",
            "connection_string2",
            "ra_session_id",
        ] {
            assert!(!debug.contains(field), "{field} is shown");
        }
        let secrets = [
            invitation.rc_ticket.as_deref(),
            invitation.lh_ticket.as_deref(),
            invitation.pass_stub.as_deref(),
            invitation.connection_string2.as_deref(),
            Some(invitation.ra_session_id.as_str()),
        ];
        for secret in secrets.into_iter().flatten().filter(|secret| !secret.is_empty()) {
            assert!(!debug.contains(secret), "{secret} is shown");
        }
    }
}

// oracle: mutant guard against unterminated references making attribute unescaping quadratic
#[test]
fn many_unterminated_references_are_kept_as_written() {
    let pass_stub = format!("{}&amp;", "&".repeat(100_000));
    let document = format!(
        r#"<UPLOADINFO TYPE="Escalated"><UPLOADDATA RCTICKET="65538,1,host:3389,*,ID,*,*,KH" PassStub="{pass_stub}" /></UPLOADINFO>"#
    );
    let invitation = Invitation::parse(&document, None).unwrap();
    assert_eq!(invitation.pass_stub, Some("&".repeat(100_001)));
}

// oracle: reference FreeRDP freerdp_assistance_parse_uploadinfo (PassStub "&amp;" unescaping)
#[test]
fn escaped_pass_stub_is_unescaped() {
    let document = r#"<UPLOADINFO TYPE="Escalated"><UPLOADDATA RCTICKET="65538,1,host:3389,*,ID,*,*,KH" PassStub="a&amp;b&lt;c&#x41;" /></UPLOADINFO>"#;
    let invitation = Invitation::parse(document, None).unwrap();
    assert_eq!(invitation.pass_stub.as_deref(), Some("a&b<cA"));
    assert_eq!(invitation.dt_start, None);
}

// oracle: reference FreeRDP freerdp_assistance_parse_uploadinfo (UPLOADINFO TYPE="Escalated", UPLOADDATA and RCTICKET
// required) and spec MS-RAI §2.2.2 (connection string 2 A node and ID, 16-bit port); mutant guard against accepting
// malformed XML, a non-numeric DtStart, an LHTICKET that is not hex or does not decrypt, and a document without either
// root, whose error kinds no source decides
#[rstest]
#[case::wrong_upload_type(
    r#"<UPLOADINFO TYPE="Other"><UPLOADDATA RCTICKET="65538,1,h:1,*,I,*,*,K"/></UPLOADINFO>"#,
    InvitationError::InvalidAttribute("TYPE")
)]
#[case::missing_upload_data(
    r#"<UPLOADINFO TYPE="Escalated"></UPLOADINFO>"#,
    InvitationError::MissingElement("UPLOADDATA")
)]
#[case::missing_ticket(
    r#"<UPLOADINFO TYPE="Escalated"><UPLOADDATA PassStub="x"/></UPLOADINFO>"#,
    InvitationError::MissingAttribute("RCTICKET")
)]
#[case::missing_end_tag(
    r#"<UPLOADINFO TYPE="Escalated"><UPLOADDATA/>"#,
    InvitationError::MalformedXml("missing end tag")
)]
#[case::unterminated_tag(
    r#"<UPLOADINFO TYPE="Escalated"#,
    InvitationError::MalformedXml("unterminated start tag")
)]
#[case::unquoted_attribute(
    "<UPLOADINFO TYPE=Escalated></UPLOADINFO>",
    InvitationError::MalformedXml("unquoted attribute value")
)]
#[case::invalid_number(
    r#"<UPLOADINFO TYPE="Escalated"><UPLOADDATA RCTICKET="65538,1,h:1,*,I,*,*,K" DtStart="soon"/></UPLOADINFO>"#,
    InvitationError::InvalidAttribute("DtStart")
)]
#[case::invalid_lh_ticket(
    r#"<UPLOADINFO TYPE="Escalated"><UPLOADDATA LHTICKET="ABC"/></UPLOADINFO>"#,
    InvitationError::InvalidHex
)]
#[case::undecryptable_lh_ticket(
    r#"<UPLOADINFO TYPE="Escalated"><UPLOADDATA LHTICKET="00112233"/></UPLOADINFO>"#,
    InvitationError::DecryptionFailed
)]
#[case::neither_upload_info_nor_e("<html></html>", InvitationError::MissingElement("UPLOADINFO"))]
#[case::connection_string_2_without_a(
    r#"<E><C><T ID="1" SID="0"><L P="1" N="h"/></T></C></E>"#,
    InvitationError::MissingElement("A")
)]
#[case::connection_string_2_without_id(r#"<E><A KH="k"/></E>"#, InvitationError::MissingAttribute("ID"))]
#[case::connection_string_2_bad_port(
    r#"<E><A ID="i"/><C><T ID="1" SID="0"><L P="70000" N="h"/></T></C></E>"#,
    InvitationError::InvalidAttribute("port")
)]
fn malformed_invitation_is_rejected(#[case] document: &str, #[case] error: InvitationError) {
    assert_eq!(Invitation::parse(document, Some("password")), Err(error));
}

// oracle: reference FreeRDP freerdp_assistance_parse_connection_string1
#[rstest]
#[case::too_few_fields("65538,1,h:1,*,I,*,*")]
#[case::too_many_fields("65538,1,h:1,*,I,*,*,K,X")]
#[case::wrong_version("65537,1,h:1,*,I,*,*,K")]
#[case::wrong_protocol("65538,2,h:1,*,I,*,*,K")]
#[case::used_account_password("65538,1,h:1,pwd,I,*,*,K")]
#[case::address_without_port("65538,1,host,*,I,*,*,K")]
#[case::zero_port("65538,1,host:0,*,I,*,*,K")]
fn malformed_connection_string_1_is_rejected(#[case] value: &str) {
    assert!(matches!(
        ConnectionString1::parse(value),
        Err(InvitationError::InvalidConnectionString1(_))
    ));
}

// oracle: reference FreeRDP freerdp_assistance_parse_address_list (empty entries skipped); mutant guard against splitting an IPv6
// host at its first colon, as FreeRDP does
#[test]
fn connection_string_1_skips_empty_addresses_and_splits_at_the_last_colon() {
    let parsed = ConnectionString1::parse("65538,1,;fe80::1:3389;;h:1,*,I,*,*,K").unwrap();
    assert_eq!(parsed.addresses, [address("fe80::1", 3389), address("h", 1)]);
    assert_eq!(parsed.session_id, "I");
    assert_eq!(parsed.specific_params, "K");
}

// oracle: spec MS-RAI §2.2.2 (U holds the full WebSocket URI and is used instead of P; N is still included)
#[test]
fn connection_string_2_separates_tcp_and_websocket_listeners() {
    let parsed = ConnectionString2::parse(
        r#"<E><A ID='i' KH='k'/><C><T ID="1" SID="2"><L P="10" N="a"/><L N="b" U="wss://b/ra"/></T><T ID="2" SID="2"><L P="20" N="c" U="wss://c/ra"/></T></C></E>"#,
    )
    .unwrap();
    assert_eq!(parsed.session_id, "i");
    assert_eq!(parsed.key_hash.as_deref(), Some("k"));
    assert_eq!(parsed.key_hash2, None);
    assert_eq!(parsed.addresses, [address("a", 10)]);
    assert_eq!(
        parsed.websocket_listeners,
        [
            websocket_listener(Some("b"), "wss://b/ra"),
            websocket_listener(Some("c"), "wss://c/ra")
        ]
    );

    let invitation = Invitation::parse(r#"<E><A ID='i'/><C><T><L N="b" U="wss://b/ra"/></T></C></E>"#, None).unwrap();
    assert!(invitation.addresses.is_empty());
    assert_eq!(
        invitation.websocket_listeners,
        [websocket_listener(Some("b"), "wss://b/ra")]
    );

    let parsed = ConnectionString2::parse(r#"<E><A ID='i'/><C><T><L U="wss://d/ra"/></T></C></E>"#).unwrap();
    assert_eq!(parsed.websocket_listeners, [websocket_listener(None, "wss://d/ra")]);

    return;

    fn websocket_listener(host: Option<&str>, uri: &str) -> WebSocketListener {
        WebSocketListener {
            host: host.map(str::to_owned),
            uri: uri.to_owned(),
        }
    }
}

// oracle: spec MS-RAI §2.2.2 (a TCP listener gives its port in P)
#[test]
fn connection_string_2_tcp_listener_needs_a_port() {
    assert!(matches!(
        ConnectionString2::parse(r#"<E><A ID='i'/><C><T><L N="a"/></T></C></E>"#),
        Err(InvitationError::InvalidConnectionString2("missing port"))
    ));
}

// oracle: spec MS-RA §2.2.1.11 (example expert blob)
#[test]
fn specification_expert_blob_is_parsed() {
    let blob = ExpertBlob::parse("9;NAME=John69;PASS=D4B4277E9E9D06CFC19BB23FD869B5E0C99B0908280407A6E2EEC43F98035F7D")
        .unwrap();
    assert_eq!(blob.name.as_deref(), Some("John"));
    assert_eq!(
        blob.pass.as_deref(),
        Some("D4B4277E9E9D06CFC19BB23FD869B5E0C99B0908280407A6E2EEC43F98035F7D")
    );
}

// oracle: reference FreeRDP freerdp_assistance_construct_expert_blob
#[test]
fn expert_blob_is_built_as_freerdp_does() {
    assert_eq!(build_expert_blob("John", "ABCD"), "9;NAME=John9;PASS=ABCD");
    assert_eq!(build_expert_blob("", ""), "5;NAME=5;PASS=");
}

// oracle: spec MS-RA §2.2.1.11 (each property pair is prefixed with its length in characters, including "=")
#[rstest]
#[case::missing_separator("9NAME=John")]
#[case::bad_length("x;NAME=John")]
#[case::length_past_the_end("90;NAME=John")]
#[case::pair_without_equals("4;NAME")]
fn malformed_expert_blob_is_rejected(#[case] blob: &str) {
    assert!(matches!(
        ExpertBlob::parse(blob),
        Err(InvitationError::InvalidExpertBlob(_))
    ));
}

// oracle: property round-trip (hex_decode inverts hex_encode); mutant guard against odd lengths and non-hex digits
#[test]
fn hex_round_trips_and_rejects_bad_digits() {
    assert_eq!(hex_encode(&[0x00, 0xAB, 0x7F]), "00AB7F");
    assert_eq!(hex_decode("00ab7F").unwrap(), [0x00, 0xAB, 0x7F]);
    assert_eq!(hex_decode("0"), Err(InvitationError::InvalidHex));
    assert_eq!(hex_decode("0g"), Err(InvitationError::InvalidHex));
}

// oracle: property round-trip (RC4 is its own inverse); reference FreeRDP freerdp_assistance_encrypt_pass_stub (layout)
#[test]
fn encrypted_pass_stub_decrypts_and_verifies() {
    assert_eq!(
        decrypt_pass_stub(TYPE1_PASSWORD, &TYPE1_ENCRYPTED_PASS_STUB).unwrap(),
        "RT=0PvIndan52*"
    );
    assert!(verify_encrypted_pass_stub(
        TYPE1_PASSWORD,
        "RT=0PvIndan52*",
        &TYPE1_ENCRYPTED_PASS_STUB
    ));
    assert!(!verify_encrypted_pass_stub(
        "wrong",
        "RT=0PvIndan52*",
        &TYPE1_ENCRYPTED_PASS_STUB
    ));
    assert_eq!(
        decrypt_pass_stub("wrong", &TYPE1_ENCRYPTED_PASS_STUB),
        Err(InvitationError::DecryptionFailed)
    );
    assert_eq!(
        decrypt_pass_stub(TYPE1_PASSWORD, &[1, 2]),
        Err(InvitationError::DecryptionFailed)
    );
}

proptest! {
    // oracle: property round-trip (RC4 is its own inverse, so decryption returns the encrypted PassStub)
    #[test]
    fn pass_stub_encryption_round_trips(password in ".{0,20}", pass_stub in ".{0,20}") {
        let encrypted = encrypt_pass_stub(&password, &pass_stub);
        prop_assert_eq!(encrypted.len(), 4 + pass_stub.encode_utf16().count() * 2);
        prop_assert_eq!(decrypt_pass_stub(&password, &encrypted).unwrap(), pass_stub);
    }

    // oracle: property round-trip (a built expert blob parses back to its name and password)
    #[test]
    fn expert_blob_round_trips(name in "[^;]{0,20}", pass in "[0-9A-F]{0,64}") {
        let blob = ExpertBlob::parse(&build_expert_blob(&name, &pass)).unwrap();
        prop_assert_eq!(blob.name, Some(name));
        prop_assert_eq!(blob.pass, Some(pass));
    }

    // oracle: property (parsing never panics; the remdesk_decode fuzz target covers the same parser)
    #[test]
    fn parsing_arbitrary_text_does_not_panic(document in ".{0,200}") {
        let _ = Invitation::parse(&document, Some("password"));
    }
}
