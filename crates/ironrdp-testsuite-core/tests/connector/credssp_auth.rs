use std::process::Command;

use ironrdp_connector::Credentials;
use ironrdp_connector::credssp::{CredsspAuth, CredsspSequence, KerberosConfig};
use ironrdp_connector::sspi::generator::GeneratorState;
use ironrdp_core::WriteBuf;
use ironrdp_pdu::nego;
use rstest::rstest;

// oracle: spec RFC 4178 / MS-SPNG mechanism OIDs, DER-encoded without tag and length
const NTLM_OID: &[u8] = &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x02, 0x0a];
const KRB5_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x12, 0x01, 0x02, 0x02];
const MS_KRB5_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x82, 0xf7, 0x12, 0x01, 0x02, 0x02];
// oracle: spec MS-NLMP 2.2.1.1, the NTLM message signature
const NTLM_SIGNATURE: &[u8] = b"NTLMSSP\0";

/// Set in the child process that runs [`negotiate_without_a_config_child`], to the expected outcome.
const CHILD_EXPECTATION: &str = "IRONRDP_TEST_NEGOTIATE_WITHOUT_CONFIG";

// oracle: regression smart-card Kerberos sign-in, never offer password-based fallback.
#[test]
fn smart_card_negotiation_never_offers_tls_only() {
    let mut connector = smart_card_connector();
    let mut output = WriteBuf::new();
    ironrdp_connector::Sequence::step_no_input(&mut connector, &mut output).unwrap();
    let request = ironrdp_core::decode::<ironrdp_pdu::x224::X224<nego::ConnectionRequest>>(output.filled()).unwrap();
    assert_eq!(
        request.0.protocol,
        nego::SecurityProtocol::HYBRID | nego::SecurityProtocol::HYBRID_EX
    );
}

fn smart_card_connector() -> ironrdp_connector::ClientConnector {
    let mut config = super::test_config();
    config.enable_tls = true;
    config.enable_credssp = true;
    config.enable_standard_rdp_security = true;
    config.credentials = Credentials::SmartCard {
        pin: "pin-sentinel".into(),
        config: None,
    };
    ironrdp_connector::ClientConnector::new(config, "127.0.0.1:3389".parse().unwrap())
}

// oracle: regression smart-card Kerberos sign-in, neither peer nor caller can downgrade to password logon.
#[rstest]
#[case::tls_only(nego::SecurityProtocol::SSL)]
#[case::standard(nego::SecurityProtocol::empty())]
fn smart_card_rejects_security_downgrades(#[case] protocol: nego::SecurityProtocol) {
    use ironrdp_connector::Sequence as _;

    let mut connector = smart_card_connector();
    assert!(
        connector
            .initiate_with_security_protocol(protocol, &mut WriteBuf::new())
            .is_err()
    );
    let mut connector = smart_card_connector();
    connector.step_no_input(&mut WriteBuf::new()).unwrap();
    let response = ironrdp_core::encode_vec(&ironrdp_pdu::x224::X224(nego::ConnectionConfirm::Response {
        flags: nego::ResponseFlags::empty(),
        protocol,
    }))
    .unwrap();
    assert!(connector.step(&response, None, &mut WriteBuf::new()).is_err());
}

// oracle: regression smart-card Kerberos sign-in, disabling CredSSP cannot expose the PIN as a password.
#[test]
fn smart_card_rejects_disabled_credssp() {
    let mut connector = smart_card_connector();
    connector.config.enable_credssp = false;
    assert!(ironrdp_connector::Sequence::step_no_input(&mut connector, &mut WriteBuf::new()).is_err());
}

// oracle: regression authentication outcomes, NLA completed outside the connector keeps its Kerberos result.
#[rstest]
#[case::kerberos(true)]
#[case::ntlm(false)]
fn externally_completed_credssp_keeps_kerberos_result(#[case] kerberos: bool) {
    use ironrdp_connector::Sequence as _;

    let mut connector = smart_card_connector();
    connector.step_no_input(&mut WriteBuf::new()).unwrap();
    let response = ironrdp_core::encode_vec(&ironrdp_pdu::x224::X224(nego::ConnectionConfirm::Response {
        flags: nego::ResponseFlags::empty(),
        protocol: nego::SecurityProtocol::HYBRID,
    }))
    .unwrap();
    connector.step(&response, None, &mut WriteBuf::new()).unwrap();
    connector.mark_security_upgrade_as_done();
    connector.mark_credssp_as_done_with_kerberos(kerberos);
    assert_eq!(connector.__test_kerberos_authenticated(), kerberos);
}

// oracle: spec RFC 4178 §4.2.2 supportedMech and MS-RDPBCGR §2.2.10.2 authorizationResult.
#[rstest]
#[case::standard_authorized(KRB5_OID, [0, 0, 0, 0], true)]
#[case::standard_denied(KRB5_OID, [5, 0, 0, 0], false)]
#[case::microsoft_authorized(MS_KRB5_OID, [0, 0, 0, 0], true)]
#[case::iakerb_authorized(&[0x2b, 0x06, 0x01, 0x05, 0x02, 0x05], [0, 0, 0, 0], true)]
fn kerberos_result_requires_successful_credssp(
    #[case] mechanism: &[u8],
    #[case] authorization: [u8; 4],
    #[case] success: bool,
) {
    use ironrdp_connector::sspi::credssp::{ClientState, TsRequest};

    let (mut sequence, _) = CredsspSequence::init(
        Credentials::UsernamePassword {
            username: "alice".into(),
            password: "secret".into(),
        },
        None,
        nego::SecurityProtocol::HYBRID_EX,
        "server.example.invalid".into(),
        vec![0x42; 32],
        CredsspAuth::Negotiate(Some(explicit_kdc())),
    )
    .unwrap();
    assert!(!sequence.kerberos_authenticated());
    // NegTokenTarg selecting Kerberos, without a context token.
    let oid_len = u8::try_from(mechanism.len()).unwrap();
    let mut token = vec![0xa1, oid_len + 6, 0x30, oid_len + 4, 0xa1, oid_len + 2, 0x06, oid_len];
    token.extend_from_slice(mechanism);
    let request = TsRequest {
        nego_tokens: Some(token),
        ..TsRequest::default()
    };
    drop(sequence.process_ts_request(request));
    sequence
        .handle_process_result(ClientState::FinalMessage(TsRequest::default()), &mut WriteBuf::new())
        .unwrap();
    assert!(!sequence.kerberos_authenticated());
    assert_eq!(sequence.decode_server_message(&authorization).is_ok(), success);
    assert_eq!(sequence.kerberos_authenticated(), success);
}

// oracle: regression SSPI keeps the optimistic mechanism when supportedMech is absent.
#[rstest]
#[case::standard(KRB5_OID, true)]
#[case::microsoft(MS_KRB5_OID, true)]
#[case::iakerb(&[0x2b, 0x06, 0x01, 0x05, 0x02, 0x05], true)]
#[case::ntlm(NTLM_OID, false)]
fn kerberos_result_uses_initial_mechanism_without_supported_mech(#[case] mechanism: &[u8], #[case] kerberos: bool) {
    use ironrdp_connector::sspi::credssp::{ClientState, TsRequest};

    let mut sequence = outcome_sequence();
    sequence
        .handle_process_result(
            ClientState::ReplyNeeded(initial_mechanism(mechanism)),
            &mut WriteBuf::new(),
        )
        .unwrap();
    assert!(!sequence.kerberos_authenticated());
    drop(sequence.process_ts_request(TsRequest::default()));
    sequence
        .handle_process_result(ClientState::FinalMessage(TsRequest::default()), &mut WriteBuf::new())
        .unwrap();
    assert!(!sequence.kerberos_authenticated());
    sequence.decode_server_message(&[0, 0, 0, 0]).unwrap();
    assert_eq!(sequence.kerberos_authenticated(), kerberos);
}

// oracle: regression SSPI honors supportedMech in InProgress, but not during MIC verification or after binding.
#[rstest]
#[case::ongoing(None, None, false)]
#[case::bound(Some(vec![0x42]), None, true)]
#[case::verifying_mic(None, Some(vec![0xa1, 0x07, 0x30, 0x05, 0xa3, 0x03, 0x04, 0x01, 0x00]), true)]
fn kerberos_result_updates_only_during_negotiation(
    #[case] pub_key_auth: Option<Vec<u8>>,
    #[case] nego_tokens: Option<Vec<u8>>,
    #[case] kerberos: bool,
) {
    use ironrdp_connector::sspi::credssp::{ClientState, TsRequest};

    let mut sequence = outcome_sequence();
    sequence
        .handle_process_result(
            ClientState::ReplyNeeded(initial_mechanism(KRB5_OID)),
            &mut WriteBuf::new(),
        )
        .unwrap();
    sequence
        .handle_process_result(
            ClientState::ReplyNeeded(TsRequest {
                pub_key_auth,
                nego_tokens,
                ..TsRequest::default()
            }),
            &mut WriteBuf::new(),
        )
        .unwrap();
    let mut token = vec![0xa1, 0x10, 0x30, 0x0e, 0xa1, 0x0c, 0x06, 0x0a];
    token.extend_from_slice(NTLM_OID);
    drop(sequence.process_ts_request(TsRequest {
        nego_tokens: Some(token),
        ..TsRequest::default()
    }));
    sequence
        .handle_process_result(ClientState::FinalMessage(TsRequest::default()), &mut WriteBuf::new())
        .unwrap();
    sequence.decode_server_message(&[0, 0, 0, 0]).unwrap();
    assert_eq!(sequence.kerberos_authenticated(), kerberos);
}

fn outcome_sequence() -> CredsspSequence {
    CredsspSequence::init(
        Credentials::UsernamePassword {
            username: "alice".into(),
            password: "secret".into(),
        },
        None,
        nego::SecurityProtocol::HYBRID_EX,
        "server.example.invalid".into(),
        vec![0x42; 32],
        CredsspAuth::Negotiate(Some(explicit_kdc())),
    )
    .unwrap()
    .0
}

fn initial_mechanism(mechanism: &[u8]) -> ironrdp_connector::sspi::credssp::TsRequest {
    let oid_len = u8::try_from(mechanism.len()).unwrap();
    let mut token = vec![
        0x60,
        oid_len + 18,
        0x06,
        0x06,
        0x2b,
        0x06,
        0x01,
        0x05,
        0x05,
        0x02,
        0xa0,
        oid_len + 8,
        0x30,
        oid_len + 6,
        0xa0,
        oid_len + 4,
        0x30,
        oid_len + 2,
        0x06,
        oid_len,
    ];
    token.extend_from_slice(mechanism);
    ironrdp_connector::sspi::credssp::TsRequest {
        nego_tokens: Some(token),
        ..Default::default()
    }
}

// oracle: regression authentication outcomes, offering Kerberos does not make an accepted NTLM exchange Kerberos.
#[test]
fn negotiated_ntlm_does_not_report_requested_kerberos() {
    use ironrdp_connector::sspi::credssp::{CredSspServer, CredentialsProxy, ServerMode, ServerState, TsRequest};
    use ironrdp_connector::sspi::{AuthIdentity, NegotiateConfig, Username, ntlm::NtlmConfig};

    struct Password;

    impl CredentialsProxy for Password {
        type AuthenticationData = AuthIdentity;

        fn auth_data_by_user(&mut self, username: &Username) -> std::io::Result<AuthIdentity> {
            Ok(AuthIdentity {
                username: username.clone(),
                password: "secret".to_owned().into(),
            })
        }

        fn auth_data(&mut self) -> std::io::Result<Vec<AuthIdentity>> {
            Ok(vec![AuthIdentity {
                username: Username::parse("alice").unwrap(),
                password: "secret".to_owned().into(),
            }])
        }
    }

    let (mut client, mut request) = CredsspSequence::init(
        Credentials::UsernamePassword {
            username: "alice".into(),
            password: "secret".into(),
        },
        None,
        nego::SecurityProtocol::HYBRID,
        "server.example.invalid".into(),
        vec![0x42; 32],
        CredsspAuth::Negotiate(Some(explicit_kdc())),
    )
    .unwrap();
    let mut server = CredSspServer::new(
        vec![0x42; 32],
        Password,
        ServerMode::Negotiate(NegotiateConfig {
            protocol_config: Box::new(NtlmConfig::default()),
            package_list: Some("ntlm".into()),
            client_computer_name: "server".into(),
        }),
    )
    .unwrap();
    loop {
        let state = {
            let mut generator = client.process_ts_request(request);
            let GeneratorState::Completed(state) = generator.start() else {
                panic!("server-selected NTLM must not contact a KDC");
            };
            state.unwrap()
        };
        let mut wire = WriteBuf::new();
        client.handle_process_result(state, &mut wire).unwrap();
        let response = {
            let request = TsRequest::from_buffer(wire.filled()).unwrap();
            let mut generator = server.process(request);
            let GeneratorState::Completed(response) = generator.start() else {
                panic!("NTLM needs no network");
            };
            response.unwrap()
        };
        match response {
            ServerState::ReplyNeeded(next) => request = next,
            ServerState::Finished(_) => break,
        }
    }
    assert!(!client.kerberos_authenticated());
}

fn first_token(username: &str, auth: CredsspAuth) -> Vec<u8> {
    let (mut sequence, request) = CredsspSequence::init(
        Credentials::UsernamePassword {
            username: username.to_owned(),
            password: "secret".to_owned(),
        },
        None,
        nego::SecurityProtocol::HYBRID,
        "rdp.example.invalid".to_owned().into(),
        vec![0x42; 32],
        auth,
    )
    .unwrap();
    let state = {
        let mut generator = sequence.process_ts_request(request);
        let GeneratorState::Completed(state) = generator.start() else {
            panic!("the first token was expected without a network request");
        };
        state.unwrap()
    };
    let mut buf = WriteBuf::new();
    sequence.handle_process_result(state, &mut buf).unwrap();
    buf.filled().to_vec()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

fn offers_kerberos(token: &[u8]) -> bool {
    contains(token, KRB5_OID) || contains(token, MS_KRB5_OID)
}

fn explicit_kdc() -> KerberosConfig {
    KerberosConfig::new_with_kdc_url(Some("tcp://127.0.0.1:1".to_owned()), "client".to_owned()).unwrap()
}

// oracle: rustdoc CredsspAuth::Ntlm, NTLM only
#[test]
fn ntlm_sends_a_bare_ntlm_negotiate_message() {
    let token = first_token("alice", CredsspAuth::Ntlm);
    assert!(contains(&token, NTLM_SIGNATURE));
    assert!(!offers_kerberos(&token));
}

// oracle: reference sspi 0.23.1 negotiate/mod.rs `Negotiate::new`, the protocol config is the first mechanism; NTLM stays enabled without a package list
#[test]
fn negotiate_with_a_kerberos_config_starts_with_kerberos_and_still_offers_ntlm() {
    let token = first_token("alice@EXAMPLE.INVALID", CredsspAuth::Negotiate(Some(explicit_kdc())));
    assert!(offers_kerberos(&token));
    assert!(contains(&token, NTLM_OID));
}

// oracle: reference sspi 0.23.1 negotiate/mod.rs `PackageListConfig::parse`, a package list of "kerberos" disables NTLM
#[rstest]
#[case::kdc_from_realm(None)]
#[case::explicit_kdc(Some(explicit_kdc()))]
fn kerberos_never_offers_ntlm(#[case] config: Option<KerberosConfig>) {
    let token = first_token("alice@EXAMPLE.INVALID", CredsspAuth::Kerberos(config));
    assert!(offers_kerberos(&token));
    assert!(!contains(&token, NTLM_OID));
    assert!(!contains(&token, NTLM_SIGNATURE));
}

// oracle: reference sspi 0.23.1 negotiate/mod.rs `negotiate_protocol`, NTLM until `detect_kdc_url` finds a KDC for the realm; kdc.rs `detect_kdc_hosts`, `SSPI_KDC_URL` is consulted first
//
// sspi's discovery reads the process environment, so each case runs in a child process whose environment is pinned:
// no `SSPI_KDC_URL*` variables except the case's own, and a krb5.conf path that does not exist. EXAMPLE.INVALID is
// reserved (RFC 2606), so neither the Windows registry nor DNS knows it.
#[rstest]
#[case::no_kdc_found(None, "ntlm")]
#[case::kdc_found(Some("tcp://127.0.0.1:1"), "kerberos")]
fn negotiate_without_a_config_uses_kerberos_only_when_a_kdc_is_found(
    #[case] kdc_url: Option<&str>,
    #[case] expected: &str,
) {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "connector::credssp_auth::negotiate_without_a_config_child",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD_EXPECTATION, expected)
        .env("KRB5_CONFIG", "/nonexistent/krb5.conf");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("SSPI_KDC_URL") {
            child.env_remove(name);
        }
    }
    if let Some(kdc_url) = kdc_url {
        child.env("SSPI_KDC_URL", kdc_url);
    }

    let output = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("1 passed"), "the child test did not run:\n{stdout}");
}

#[test]
fn negotiate_without_a_config_child() {
    let Ok(expected) = std::env::var(CHILD_EXPECTATION) else {
        return;
    };
    let token = first_token("alice@EXAMPLE.INVALID", CredsspAuth::Negotiate(None));
    match expected.as_str() {
        "ntlm" => {
            assert!(contains(&token, NTLM_SIGNATURE));
            assert!(!offers_kerberos(&token));
        }
        "kerberos" => {
            assert!(offers_kerberos(&token));
            assert!(contains(&token, NTLM_OID));
        }
        other => panic!("unexpected expectation {other}"),
    }
}
