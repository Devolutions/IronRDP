use core::error::Error as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ironrdp::acceptor::credssp::CredsspSequence as ServerSequence;
use ironrdp::connector::credssp::{CredsspAuth, CredsspSequence};
use ironrdp::connector::sspi::credssp::TsRequest;
use ironrdp::connector::sspi::generator::GeneratorState;
use ironrdp::connector::sspi::{
    AuthIdentity, AuthIdentityBuffers, BufferType, ClientRequestFlags, CredentialUse, DataRepresentation, Error,
    ErrorKind, Ntlm, SecurityBuffer, SecurityBufferRef, SecurityStatus, ServerRequestFlags, Sspi as _, SspiImpl as _,
    Username,
};
use ironrdp::connector::{ConnectorError, ConnectorErrorKind, Credentials};
use ironrdp::pdu::nego::SecurityProtocol;
use ironrdp_core::WriteBuf;
use ironrdp_mstsgu::GwSspiBackend;
use ironrdp_mstsgu::http_auth::{AuthStep, GatewayHttpAuth, split_auth_challenge};
use ironrdp_mstsgu::rpc::{
    PTYPE_REQUEST, PTYPE_RESPONSE, RPC_AUTH_LEVEL_PACKET_INTEGRITY, RPC_AUTH_TYPE_WINNT, RPC_NTLM_VERIFIER_LENGTH,
    RpcAuthenticationInfo, RpcNtlmAuth, prepare_rpc_authenticated_pdu,
};
use ironrdp_sspi_native::{ClientContext, ClientIdentity, Package, WindowsSspi};
use rstest::rstest;
use secrecy::ExposeSecret as _;

#[rstest]
#[case::account_name("alice", None, "alice")]
#[case::domain_argument("alice", Some("EXAMPLE"), r"EXAMPLE\alice")]
#[case::down_level_logon_name(r"EXAMPLE\alice", None, r"EXAMPLE\alice")]
#[case::user_principal_name("alice@example.com", None, "alice@example.com")]
fn windows_ntlm_delegates_credentials_to_an_sspi_server(
    #[case] username: &str,
    #[case] domain: Option<&str>,
    #[case] expected_username: &str,
) {
    // oracle: reference sspi 0.24 verifies the NTLM response and decrypts the delegated credentials.
    let identity = run_exchange(username, domain);

    assert_eq!(identity.username.inner(), expected_username);
    assert_eq!(identity.password.expose_secret(), "secret");
}

#[rstest]
fn windows_rpc_ntlm_signs_requests_and_verifies_responses(#[values(false, true)] header_signing: bool) {
    // oracle: reference sspi 0.24 signs and verifies NTLM packets with per-direction sequence numbers.
    let (mut client, mut server) = established_rpc_ntlm();

    for (sequence, length) in [0, 1, 3, 4, 5, 255].into_iter().enumerate() {
        let sequence = u32::try_from(sequence).unwrap();
        let body = vec![0x5a; length];

        let mut request = rpc_fragment(PTYPE_REQUEST, &body);
        client
            .sign_fragment(&mut request, ntlm_authentication(), sequence, header_signing)
            .unwrap();
        server
            .verify_signature(&mut server_signature_buffers(&mut request, header_signing), sequence)
            .unwrap();

        let mut response = rpc_fragment(PTYPE_RESPONSE, &body);
        server
            .make_signature(
                0,
                &mut server_signature_buffers(&mut response, header_signing),
                sequence,
            )
            .unwrap();
        client
            .verify_fragment(&mut response, ntlm_authentication(), sequence, header_signing)
            .unwrap();
    }
}

#[test]
fn windows_rpc_ntlm_rejects_a_tampered_response() {
    // oracle: spec MS-RPCE §3.3.1.5.2.2 protects the stub of every packet-integrity PDU.
    let (mut client, mut server) = established_rpc_ntlm();
    let mut signed_response = |sequence| {
        let mut response = rpc_fragment(PTYPE_RESPONSE, b"response");
        server
            .make_signature(0, &mut server_signature_buffers(&mut response, false), sequence)
            .unwrap();
        response
    };
    client
        .verify_fragment(&mut signed_response(0), ntlm_authentication(), 0, false)
        .unwrap();
    let mut response = signed_response(1);
    response[24] ^= 1;

    let error = client
        .verify_fragment(&mut response, ntlm_authentication(), 1, false)
        .unwrap_err();
    let source = error.source().unwrap().downcast_ref::<Error>().unwrap();
    assert_eq!(source.error_type, ErrorKind::MessageAltered);
    assert!(!client.is_complete());
}

#[test]
fn concurrent_windows_ntlm_handshakes_with_the_same_credentials_succeed() {
    // oracle: mutant concurrent Windows NTLM steps for the same identity fail with SEC_E_INVALID_TOKEN.
    let threads: Vec<_> = core::iter::repeat_with(|| {
        std::thread::spawn(|| {
            for _ in 0..25 {
                established_rpc_ntlm();
            }
        })
    })
    .take(8)
    .collect();
    for thread in threads {
        thread.join().expect("every handshake succeeds");
    }
}

const GATEWAY_CONNECTION: &[u8] = b"tls-server-end-point:gateway connection";
const OTHER_CONNECTION: &[u8] = b"tls-server-end-point:a relay's connection";

#[rstest]
#[case::ntlm("NTLM")]
#[case::ntlm_under_negotiate("Negotiate")]
fn windows_gateway_token_signs_in_on_the_connection_it_is_bound_to(#[case] scheme: &str) {
    // oracle: reference sspi 0.24 compares the channel binding hash in the NTLM response with its own.
    gateway_sign_in(scheme, GATEWAY_CONNECTION).unwrap();
}

#[rstest]
#[case::ntlm("NTLM")]
#[case::ntlm_under_negotiate("Negotiate")]
fn windows_gateway_token_is_refused_on_another_connection(#[case] scheme: &str) {
    // oracle: spec MS-NLMP §3.2.5.1.2 refuses a channel binding hash other than the server's own.
    let error = gateway_sign_in(scheme, OTHER_CONNECTION).unwrap_err();

    assert_eq!(error.error_type, ErrorKind::BadBindings, "{error}");
}

#[test]
fn windows_context_refuses_a_channel_binding_after_its_first_token() {
    // oracle: mutant accepting a late binding, which leaves a Kerberos token already sent without one.
    let identity = ClientIdentity::Password {
        username: "alice",
        domain: None,
        password: "secret",
    };
    let mut context = ClientContext::new(Package::Ntlm, identity, None, ClientRequestFlags::empty()).unwrap();
    context.initialize(None).unwrap();

    let error = context.set_channel_binding(GATEWAY_CONNECTION).unwrap_err();

    assert_eq!(error.error_type, ErrorKind::OutOfSequence);
}

/// Runs CredSSP between the Windows SSPI client logging on as `username` with the password secret and the acceptor's
/// sspi server for alice/secret.
///
/// Returns the identity the server received.
fn run_exchange(username: &str, domain: Option<&str>) -> AuthIdentity {
    let public_key = vec![0x42; 32];
    let server_identity = AuthIdentity {
        username: Username::new("alice", None).unwrap(),
        password: "secret".to_owned().into(),
    };
    let mut server = ServerSequence::init(
        &server_identity,
        "client.example.com".to_owned().into(),
        public_key.clone(),
        None,
    )
    .unwrap();
    let (mut client, request) = CredsspSequence::init_with_provider(
        Credentials::UsernamePassword {
            username: username.to_owned(),
            password: "secret".to_owned(),
        },
        domain,
        SecurityProtocol::HYBRID_EX,
        "server.example.com".to_owned().into(),
        public_key,
        CredsspAuth::Ntlm,
        &WindowsSspi,
    )
    .unwrap();
    let mut message = client_message(&mut client, request).unwrap();

    loop {
        let request = server
            .decode_client_message(&message)
            .unwrap()
            .expect("the server reads every client message");
        let result = completed(server.process_ts_request(request).start()).expect("NTLM makes no network requests");
        let mut buf = WriteBuf::new();
        server.handle_process_result(result, &mut buf).unwrap();
        if server.next_pdu_hint().unwrap().is_none() {
            return server.into_identity().expect("a finished server holds the identity");
        }
        let request = client.decode_server_message(buf.filled()).unwrap().unwrap();
        message = client_message(&mut client, request).unwrap();
    }
}

fn client_message(client: &mut CredsspSequence, request: TsRequest) -> Result<Vec<u8>, ConnectorError> {
    let result = completed(client.process_ts_request(request).start())
        .expect("the Windows SSPI provider makes no network requests")
        .map_err(|error| ConnectorError::new("CredSSP", ConnectorErrorKind::Credssp(error)))?;
    let mut buf = WriteBuf::new();
    client.handle_process_result(result, &mut buf)?;
    Ok(buf.filled().to_vec())
}

/// Returns the result of a generator that finished without suspending for a network request.
fn completed<Y, R>(state: GeneratorState<Y, R>) -> Option<R> {
    match state {
        GeneratorState::Completed(result) => Some(result),
        GeneratorState::Suspended(_) => None,
    }
}

/// Runs the DCE-style NTLM bind of [MS-RPCE] 3.3.1.5.2 between the Windows SSPI client and an sspi server.
fn established_rpc_ntlm() -> (RpcNtlmAuth, Ntlm) {
    let mut client = RpcNtlmAuth::new(GwSspiBackend::Windows, "alice", "secret").unwrap();
    let (mut server, mut credentials) = ntlm_server();

    let mut token = client.initial_token().unwrap();
    let mut status = SecurityStatus::ContinueNeeded;
    for leg in 0..2 {
        let mut input = [SecurityBuffer::new(token, BufferType::Token)];
        let mut output = [SecurityBuffer::new(Vec::new(), BufferType::Token)];
        let builder = server
            .accept_security_context()
            .with_credentials_handle(&mut credentials)
            .with_context_requirements(
                ServerRequestFlags::INTEGRITY
                    | ServerRequestFlags::REPLAY_DETECT
                    | ServerRequestFlags::SEQUENCE_DETECT
                    | ServerRequestFlags::ALLOCATE_MEMORY,
            )
            .with_target_data_representation(DataRepresentation::Native)
            .with_input(&mut input)
            .with_output(&mut output);
        status = server
            .accept_security_context_impl(builder)
            .unwrap()
            .resolve_to_result()
            .unwrap()
            .status;
        token = if leg == 0 {
            client.continue_token(&output[0].buffer).unwrap()
        } else {
            Vec::new()
        };
    }
    assert_eq!(status, SecurityStatus::CompleteNeeded);
    server.complete_auth_token(&mut []).unwrap();
    assert!(client.is_complete());

    (client, server)
}

/// An sspi NTLM server that knows alice/secret, and its credentials.
fn ntlm_server() -> (Ntlm, Option<AuthIdentityBuffers>) {
    let mut server = Ntlm::new();
    let identity = AuthIdentity {
        username: Username::new("alice", None).unwrap(),
        password: "secret".to_owned().into(),
    };
    let credentials = server
        .acquire_credentials_handle()
        .with_credential_use(CredentialUse::Inbound)
        .with_auth_data(&identity)
        .execute(&mut server)
        .unwrap()
        .credentials_handle;
    (server, credentials)
}

/// Signs the Windows SSPI client, bound to [`GATEWAY_CONNECTION`], in to a gateway over the TLS connection `connection`.
///
/// Without a KDC for the target, Windows sends bare NTLM messages under the Negotiate scheme too.
fn gateway_sign_in(scheme: &str, connection: &[u8]) -> Result<(), Error> {
    let (mut server, mut credentials) = ntlm_server();
    let (client, mut step) = GatewayHttpAuth::from_challenges_with_channel_binding(
        GwSspiBackend::Windows,
        "alice",
        "secret",
        None,
        None,
        Some(GATEWAY_CONNECTION),
        &[scheme],
    )
    .unwrap();
    let mut client = client.unwrap();

    // The NEGOTIATE and AUTHENTICATE messages.
    for _ in 0..2 {
        let authorization = match &step {
            AuthStep::Continue(authorization) => Some(authorization),
            AuthStep::Complete | AuthStep::TryBasic => None,
        }
        .expect("the client has a token to send");
        let token = STANDARD
            .decode(split_auth_challenge(authorization, scheme).unwrap())
            .unwrap();
        let mut input = [
            SecurityBuffer::new(token, BufferType::Token),
            SecurityBuffer::new(sec_channel_bindings(connection), BufferType::ChannelBindings),
        ];
        let mut output = [SecurityBuffer::new(Vec::new(), BufferType::Token)];
        let builder = server
            .accept_security_context()
            .with_credentials_handle(&mut credentials)
            .with_context_requirements(ServerRequestFlags::ALLOCATE_MEMORY)
            .with_target_data_representation(DataRepresentation::Native)
            .with_input(&mut input)
            .with_output(&mut output);
        let status = server
            .accept_security_context_impl(builder)?
            .resolve_to_result()?
            .status;
        if status != SecurityStatus::ContinueNeeded {
            return Ok(());
        }
        let challenge = format!("{scheme} {}", STANDARD.encode(&output[0].buffer));
        step = client.step_www_authenticate(&[challenge.as_str()]).unwrap();
    }
    Err(Error::new(
        ErrorKind::OutOfSequence,
        "the server expects a third message",
    ))
}

/// Builds the SEC_CHANNEL_BINDINGS structure of `application_data`, without initiator and acceptor addresses.
fn sec_channel_bindings(application_data: &[u8]) -> Vec<u8> {
    let length = u32::try_from(application_data.len()).unwrap();
    let mut bindings = Vec::new();
    for field in [
        0,      // dwInitiatorAddrType
        0,      // cbInitiatorLength
        0,      // dwInitiatorOffset
        0,      // dwAcceptorAddrType
        0,      // cbAcceptorLength
        0,      // dwAcceptorOffset
        length, // cbApplicationDataLength
        32,     // dwApplicationDataOffset
    ] {
        bindings.extend_from_slice(&field.to_le_bytes());
    }
    bindings.extend_from_slice(application_data);
    bindings
}

fn ntlm_authentication() -> RpcAuthenticationInfo {
    RpcAuthenticationInfo {
        auth_type: RPC_AUTH_TYPE_WINNT,
        auth_level: RPC_AUTH_LEVEL_PACKET_INTEGRITY,
        auth_context_id: 1,
        verifier_length: RPC_NTLM_VERIFIER_LENGTH,
    }
}

/// Builds a request or response PDU of [C706] 12.6.4, whose stub starts at byte 24, with an empty verifier.
fn rpc_fragment(ptype: u8, stub: &[u8]) -> Vec<u8> {
    let mut body = u32::try_from(stub.len()).unwrap().to_le_bytes().to_vec(); // alloc_hint
    body.extend_from_slice(&[0, 0]); // p_cont_id
    body.extend_from_slice(&[0, 0]); // opnum, or cancel_count and reserved
    body.extend_from_slice(stub);
    prepare_rpc_authenticated_pdu(ptype, 3, 7, &body, ntlm_authentication())
        .unwrap()
        .finish(&[0; 16])
        .unwrap()
}

/// Splits `fragment` into the verifier and the data [MS-RPCE] 3.3.1.5.2.2 signs.
///
/// With header signing that is everything before the verifier, otherwise the stub and its padding, which end at the
/// 8-byte security trailer of [MS-RPCE] 2.2.2.11.
fn server_signature_buffers(fragment: &mut [u8], header_signing: bool) -> [SecurityBufferRef<'_>; 2] {
    let verifier_offset = fragment.len() - 16;
    let data = if header_signing {
        0..verifier_offset
    } else {
        24..verifier_offset - 8
    };
    let (signed, verifier) = fragment.split_at_mut(verifier_offset);
    [
        SecurityBufferRef::token_buf(verifier),
        SecurityBufferRef::data_buf(&mut signed[data]),
    ]
}
