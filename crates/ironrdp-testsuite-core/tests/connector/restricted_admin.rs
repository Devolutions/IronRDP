use ironrdp_connector::credssp::{CredsspAuth, CredsspSequence};
use ironrdp_connector::sspi::credssp::{CredSspServer, CredentialsProxy, ServerMode, ServerState, TsRequest};
use ironrdp_connector::sspi::generator::GeneratorState;
use ironrdp_connector::sspi::ntlm::NtlmConfig;
use ironrdp_connector::sspi::{AuthIdentity, Username};
use ironrdp_connector::{ClientConnector, ClientConnectorState, Credentials, Sequence as _};
use ironrdp_core::{WriteBuf, decode, encode_vec};
use ironrdp_pdu::mcs::SendDataRequest;
use ironrdp_pdu::nego;
use ironrdp_pdu::rdp::ClientInfoPdu;
use ironrdp_pdu::rdp::client_info::ClientInfoFlags;
use ironrdp_pdu::x224::X224;
use secrecy::ExposeSecret as _;

fn connector() -> ClientConnector {
    let mut config = super::test_config();
    config.enable_credssp = true;
    config.credentials = Credentials::UsernamePassword {
        username: "test".into(),
        password: "secret-sentinel".into(),
    };
    config.domain = Some("example.test".into());
    ClientConnector::new(config, "127.0.0.1:3389".parse().unwrap())
}

fn confirm(flags: nego::ResponseFlags, protocol: nego::SecurityProtocol) -> Vec<u8> {
    encode_vec(&X224(nego::ConnectionConfirm::Response { flags, protocol })).unwrap()
}

fn send_request(connector: &mut ClientConnector) -> nego::ConnectionRequest {
    let mut output = WriteBuf::new();
    connector.step_no_input(&mut output).unwrap();
    decode::<X224<nego::ConnectionRequest>>(output.filled()).unwrap().0
}

#[test]
fn restricted_admin_requests_mode_over_credssp_only() {
    for protocol in [nego::SecurityProtocol::HYBRID, nego::SecurityProtocol::HYBRID_EX] {
        let mut connector = connector().with_restricted_admin().unwrap();
        assert!(connector.restricted_admin_enabled());

        let request = send_request(&mut connector);
        assert_eq!(request.flags, nego::RequestFlags::RESTRICTED_ADMIN_MODE_REQUIRED);
        assert_eq!(
            request.protocol,
            nego::SecurityProtocol::HYBRID | nego::SecurityProtocol::HYBRID_EX
        );

        let response = confirm(nego::ResponseFlags::RESTRICTED_ADMIN_MODE_SUPPORTED, protocol);
        connector.step(&response, None, &mut WriteBuf::new()).unwrap();
        connector.mark_security_upgrade_as_done();
        assert!(connector.should_perform_credssp());
    }
}

#[test]
fn restricted_admin_fails_closed_without_server_support() {
    for (flags, protocol) in [
        (nego::ResponseFlags::empty(), nego::SecurityProtocol::HYBRID),
        // RCG support is not Restricted Admin support.
        (
            nego::ResponseFlags::REDIRECTED_AUTHENTICATION_MODE_SUPPORTED,
            nego::SecurityProtocol::HYBRID_EX,
        ),
        (
            nego::ResponseFlags::RESTRICTED_ADMIN_MODE_SUPPORTED,
            nego::SecurityProtocol::SSL,
        ),
        (
            nego::ResponseFlags::RESTRICTED_ADMIN_MODE_SUPPORTED,
            nego::SecurityProtocol::empty(),
        ),
    ] {
        let mut connector = connector().with_restricted_admin().unwrap();
        send_request(&mut connector);
        assert!(
            connector
                .step(&confirm(flags, protocol), None, &mut WriteBuf::new())
                .is_err(),
            "{flags:?} / {protocol:?} must be rejected"
        );
    }
}

#[test]
fn restricted_admin_requires_credssp_and_excludes_other_logons() {
    let mut config = super::test_config();
    config.enable_credssp = false;
    let no_credssp = ClientConnector::new(config, "127.0.0.1:3389".parse().unwrap());
    assert!(no_credssp.with_restricted_admin().is_err());

    assert!(connector().with_entra_auth().with_restricted_admin().is_err());
    assert!(
        connector()
            .with_rdstls_redirection(vec![1; 16], b"cookie".to_vec())
            .with_restricted_admin()
            .is_err()
    );

    // Enabling the other logon after Restricted Admin is caught at negotiation.
    let mut entra_after = connector().with_restricted_admin().unwrap().with_entra_auth();
    assert!(entra_after.step_no_input(&mut WriteBuf::new()).is_err());
    let mut rdstls_after = connector()
        .with_restricted_admin()
        .unwrap()
        .with_rdstls_redirection(vec![1; 16], b"cookie".to_vec());
    assert!(rdstls_after.step_no_input(&mut WriteBuf::new()).is_err());
}

#[cfg(feature = "remote-guard")]
#[test]
fn restricted_admin_and_remote_guard_are_mutually_exclusive() {
    use ironrdp_dvc::DrdynvcClient;

    assert!(
        connector()
            .with_remote_guard(DrdynvcClient::new())
            .unwrap()
            .with_restricted_admin()
            .is_err()
    );
    assert!(
        connector()
            .with_restricted_admin()
            .unwrap()
            .with_remote_guard(DrdynvcClient::new())
            .is_err()
    );
}

/// Hands the user's password to the CredSSP server so NTLM can verify the client.
struct KnownUser;

impl CredentialsProxy for KnownUser {
    type AuthenticationData = AuthIdentity;

    fn auth_data_by_user(&mut self, username: &Username) -> std::io::Result<AuthIdentity> {
        Ok(AuthIdentity {
            username: username.clone(),
            password: "secret-sentinel".to_owned().into(),
        })
    }

    fn auth_data(&mut self) -> std::io::Result<Vec<AuthIdentity>> {
        Ok(Vec::new())
    }
}

/// Runs the connector's CredSSP exchange to completion against sspi's NTLM server and
/// returns the credentials the server decrypted from `TSCredentials`.
fn delegated_credentials(mut connector: ClientConnector, flags: nego::ResponseFlags) -> AuthIdentity {
    const PUBLIC_KEY: &[u8] = &[0x42; 32];

    send_request(&mut connector);
    connector
        .step(
            &confirm(flags, nego::SecurityProtocol::HYBRID),
            None,
            &mut WriteBuf::new(),
        )
        .unwrap();
    connector.mark_security_upgrade_as_done();

    let (mut client, mut request) = CredsspSequence::init_for_connector(
        &connector,
        "server.example.test".into(),
        PUBLIC_KEY.to_vec(),
        CredsspAuth::Ntlm,
    )
    .unwrap();
    let mut server =
        CredSspServer::new(PUBLIC_KEY.to_vec(), KnownUser, ServerMode::Ntlm(NtlmConfig::default())).unwrap();

    loop {
        let state = {
            let mut generator = client.process_ts_request(request);
            let GeneratorState::Completed(state) = generator.start() else {
                panic!("NTLM needs no network request");
            };
            state.unwrap()
        };
        let mut wire = WriteBuf::new();
        client.handle_process_result(state, &mut wire).unwrap();
        let to_server = TsRequest::from_buffer(wire.filled()).unwrap();

        let reply = {
            let mut generator = server.process(to_server);
            let GeneratorState::Completed(reply) = generator.start() else {
                panic!("NTLM needs no network request");
            };
            reply.unwrap_or_else(|error| panic!("CredSSP server rejected the client: {}", error.error))
        };
        match reply {
            ServerState::ReplyNeeded(next) => request = next,
            ServerState::Finished(identity) => return identity,
        }
    }
}

// oracle: spec MS-CSSP 2.2.1.2.1, Restricted Admin sends TSPasswordCreds with empty fields
#[test]
fn restricted_admin_credssp_delegates_empty_credentials() {
    let identity = delegated_credentials(
        connector().with_restricted_admin().unwrap(),
        nego::ResponseFlags::RESTRICTED_ADMIN_MODE_SUPPORTED,
    );
    assert_eq!(identity.username, Username::new("", None).unwrap());
    assert_eq!(identity.password.expose_secret(), "");

    // Control: ordinary NLA through the same exchange delegates the password.
    let identity = delegated_credentials(connector(), nego::ResponseFlags::empty());
    assert_eq!(identity.username, Username::new("test", Some("example.test")).unwrap());
    assert_eq!(identity.password.expose_secret(), "secret-sentinel");
}

#[test]
fn restricted_admin_client_info_carries_no_secret() {
    for credentials in [
        Credentials::UsernamePassword {
            username: "test".into(),
            password: "secret-sentinel".into(),
        },
        Credentials::SmartCard {
            pin: "secret-sentinel".into(),
            config: None,
        },
    ] {
        let mut config = super::test_config();
        config.enable_credssp = true;
        config.autologon = true;
        config.credentials = credentials;
        let mut connector = ClientConnector::new(config, "127.0.0.1:3389".parse().unwrap())
            .with_redirection_password_cookie(b"cookie-sentinel".to_vec())
            .with_restricted_admin()
            .unwrap();
        connector.state = ClientConnectorState::SecureSettingsExchange {
            io_channel_id: 1003,
            user_channel_id: 1002,
        };
        let mut output = WriteBuf::new();
        connector.step_no_input(&mut output).unwrap();
        let data = decode::<X224<SendDataRequest<'_>>>(output.filled()).unwrap().0;
        let bytes = data.user_data.into_owned();
        let pdu = decode::<ClientInfoPdu>(&bytes).unwrap();

        assert!(pdu.client_info.credentials.password.is_empty());
        assert!(pdu.client_info.password_cookie.is_none());
        assert!(!pdu.client_info.flags.contains(ClientInfoFlags::PASSWORD_IS_SC_PIN));
        let sentinel = "secret-sentinel"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        assert!(!bytes.windows(sentinel.len()).any(|window| window == sentinel));
    }
}
