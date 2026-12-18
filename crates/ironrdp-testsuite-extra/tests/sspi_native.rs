use ironrdp::acceptor::credssp::CredsspSequence as ServerSequence;
use ironrdp::connector::credssp::{CredsspAuth, CredsspSequence};
use ironrdp::connector::sspi::credssp::TsRequest;
use ironrdp::connector::sspi::generator::GeneratorState;
use ironrdp::connector::sspi::{AuthIdentity, Username};
use ironrdp::connector::{ConnectorError, ConnectorErrorKind, Credentials};
use ironrdp::pdu::nego::SecurityProtocol;
use ironrdp_core::WriteBuf;
use ironrdp_sspi_native::WindowsSspi;
use rstest::rstest;
use secrecy::ExposeSecret as _;

#[rstest]
#[case::account_name("alice", None)]
#[case::domain_argument("alice", Some("EXAMPLE"))]
#[case::down_level_logon_name("EXAMPLE\\alice", None)]
#[case::user_principal_name("alice@example.com", None)]
fn windows_ntlm_delegates_credentials_to_an_sspi_server(#[case] username: &str, #[case] domain: Option<&str>) {
    // oracle: the acceptor's sspi CredSSP server, which checks the NTLM response for its account alice and the public
    // key binding, and decrypts the delegated credentials, as [MS-CSSP] 3.1.5 requires.
    let identity = run_exchange(username, domain);

    assert_eq!(identity.username.account_name(), "alice");
    assert_eq!(identity.password.expose_secret(), "secret");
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
        let result = {
            let mut generator = server.process_ts_request(request);
            let GeneratorState::Completed(result) = generator.start() else {
                panic!("NTLM should not make network requests");
            };
            result
        };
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
    let result = {
        let mut generator = client.process_ts_request(request);
        let GeneratorState::Completed(result) = generator.start() else {
            panic!("the Windows SSPI provider should not make network requests");
        };
        result.map_err(|error| ConnectorError::new("CredSSP", ConnectorErrorKind::Credssp(error)))?
    };
    let mut buf = WriteBuf::new();
    client.handle_process_result(result, &mut buf)?;
    Ok(buf.filled().to_vec())
}
