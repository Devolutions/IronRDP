use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ironrdp_connector::credssp::{
    CredsspAuth, CredsspClientRequest, CredsspSecurityContext, CredsspSecurityProvider, CredsspSecurityStep,
    CredsspSequence,
};
use ironrdp_connector::sspi::credssp::TsRequest;
use ironrdp_connector::sspi::generator::GeneratorState;
use ironrdp_connector::sspi::{
    self, AuthIdentity, AuthIdentityBuffers, BufferType, ClientRequestFlags, CredentialUse, DataRepresentation,
    EncryptionFlags, Ntlm, SecurityBuffer, SecurityBufferRef, SecurityStatus, Sspi as _, SspiImpl as _, Username,
};
use ironrdp_connector::{ConnectorError, ConnectorErrorKind, Credentials};
use ironrdp_core::WriteBuf;
use ironrdp_pdu::nego::SecurityProtocol;
use rstest::rstest;
use secrecy::ExposeSecret as _;

/// The size of an NTLM message signature ([\[MS-NLMP\] 2.2.2.9] NTLMSSP_MESSAGE_SIGNATURE).
///
/// [\[MS-NLMP\] 2.2.2.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-nlmp/b192b940-a508-4202-a0bf-8a8a6d4ef3cd
const NTLM_SIGNATURE_SIZE: usize = 16;

#[test]
fn provider_delegates_credentials_to_an_sspi_server() {
    // oracle: reference sspi 0.24 CredSSP server checks the binding and decrypts the delegated credentials.
    let server_identity = run_exchange(Tamper::None)
        .result
        .expect("the server accepts the provider's exchange");

    assert_eq!(server_identity.username.account_name(), "alice");
    assert_eq!(server_identity.password.expose_secret(), "secret");
}

#[test]
fn provider_exchange_rejects_a_server_bound_to_another_public_key() {
    // oracle: spec MS-CSSP §3.1.5 requires the client to verify the server's pubKeyAuth.
    let error = run_exchange(Tamper::ServerBinding)
        .result
        .expect_err("the client must refuse the server binding");

    let ConnectorErrorKind::Credssp(sspi_error) = error.kind() else {
        panic!("the refusal must come from the CredSSP client: {error}");
    };
    assert_eq!(sspi_error.error_type, sspi::ErrorKind::MessageAltered);
}

#[rstest]
#[case::ordinary(2, [0x30, 0x42], [0x31, 0x42])]
#[case::wrap(4, [0xff, 0x42], [0x00, 0x42])]
fn legacy_provider_binding_increments_only_the_first_byte(
    #[case] version: u32,
    #[case] key: [u8; 2],
    #[case] echo: [u8; 2],
) {
    // oracle: spec MS-CSSP §3.1.5 steps 3 and 4 use the raw key and increment only its first byte for versions 2-4.
    let (mut client, request) = CredsspSequence::init_with_provider(
        Credentials::UsernamePassword {
            username: "alice".to_owned(),
            password: "secret".to_owned(),
        },
        None,
        SecurityProtocol::HYBRID,
        "server.example.com".to_owned().into(),
        key.to_vec(),
        CredsspAuth::Ntlm,
        &Plaintext,
    )
    .unwrap();
    client_message(&mut client, request).unwrap();
    let challenge = TsRequest {
        version,
        nego_tokens: Some(vec![2]),
        ..TsRequest::default()
    };
    let binding = TsRequest::from_buffer(&client_message(&mut client, challenge).unwrap()).unwrap();
    assert_eq!(binding.pub_key_auth.as_deref(), Some(key.as_slice()));
    assert!(binding.client_nonce.is_none());

    let reply = TsRequest {
        version,
        pub_key_auth: Some(echo.to_vec()),
        ..TsRequest::default()
    };
    let delegation = TsRequest::from_buffer(&client_message(&mut client, reply).unwrap()).unwrap();
    assert!(delegation.auth_info.is_some());
}

/// Exposes the binding bytes without involving a particular security package.
#[derive(Debug)]
struct Plaintext;

impl CredsspSecurityProvider for Plaintext {
    fn client_context(&self, _: &CredsspClientRequest<'_>) -> sspi::Result<Box<dyn CredsspSecurityContext>> {
        Ok(Box::new(Self))
    }
}

impl CredsspSecurityContext for Plaintext {
    fn initialize(&mut self, input: Option<&[u8]>) -> sspi::Result<CredsspSecurityStep> {
        Ok(match input {
            None => CredsspSecurityStep::Continue(vec![1]),
            Some(_) => CredsspSecurityStep::Complete(vec![3]),
        })
    }

    fn encrypt(&mut self, plaintext: &[u8], _: u32) -> sspi::Result<Vec<u8>> {
        Ok(plaintext.to_vec())
    }

    fn decrypt(&mut self, ciphertext: &[u8], _: u32) -> sspi::Result<Vec<u8>> {
        Ok(ciphertext.to_vec())
    }

    fn kerberos(&self) -> bool {
        false
    }
}

#[test]
fn provider_context_is_released_when_the_exchange_ends() {
    // oracle: mutant retaining the provider context until the caller drops the finished sequence.
    for tamper in [Tamper::None, Tamper::ServerBinding] {
        let exchange = run_exchange(tamper);

        assert!(exchange.context_released.load(Ordering::SeqCst), "{tamper:?}");
        drop(exchange.client);
    }
}

/// A finished exchange between the provider-backed client and the acceptor's sspi server.
struct Exchange {
    /// The identity the server received, or the client's error.
    result: Result<AuthIdentity, ConnectorError>,
    /// The client, still alive, so that what it releases is observable.
    client: CredsspSequence,
    /// Whether the client dropped the provider's security context.
    context_released: Arc<AtomicBool>,
}

/// Runs CredSSP between the provider-backed client and the acceptor's sspi server for alice/secret.
fn run_exchange(tamper: Tamper) -> Exchange {
    let public_key = vec![0x42; 32];
    let context_released = Arc::new(AtomicBool::new(false));
    let (mut client, request) = CredsspSequence::init_with_provider(
        Credentials::UsernamePassword {
            username: "alice".to_owned(),
            password: "secret".to_owned(),
        },
        None,
        SecurityProtocol::HYBRID_EX,
        "server.example.com".to_owned().into(),
        public_key.clone(),
        CredsspAuth::Ntlm,
        &NtlmProvider {
            tamper,
            context_released: Arc::clone(&context_released),
        },
    )
    .expect("the provider starts a context");
    let result = exchange(&mut client, request, public_key);
    Exchange {
        result,
        client,
        context_released,
    }
}

/// Answers `request` and every later server message until the server holds the client's identity.
fn exchange(
    client: &mut CredsspSequence,
    request: TsRequest,
    public_key: Vec<u8>,
) -> Result<AuthIdentity, ConnectorError> {
    let server_identity = AuthIdentity {
        username: Username::new("alice", None).unwrap(),
        password: "secret".to_owned().into(),
    };
    let mut server = ironrdp_acceptor::credssp::CredsspSequence::init(
        &server_identity,
        "client.example.com".to_owned().into(),
        public_key,
        None,
    )
    .unwrap();
    let mut message = client_message(client, request)?;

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
            return Ok(server.into_identity().expect("a finished server holds the identity"));
        }
        let request = client.decode_server_message(buf.filled())?.unwrap();
        message = client_message(client, request)?;
    }
}

fn client_message(client: &mut CredsspSequence, request: TsRequest) -> Result<Vec<u8>, ConnectorError> {
    let result = {
        let mut generator = client.process_ts_request(request);
        let GeneratorState::Completed(result) = generator.start() else {
            panic!("the provider should not make network requests");
        };
        result.map_err(|error| ConnectorError::new("CredSSP", ConnectorErrorKind::Credssp(error)))?
    };
    let mut buf = WriteBuf::new();
    client.handle_process_result(result, &mut buf)?;
    Ok(buf.filled().to_vec())
}

#[derive(Clone, Copy, Debug)]
enum Tamper {
    None,
    /// Alters the server's decrypted public key binding, as if the server were bound to another TLS key.
    ServerBinding,
}

/// A provider that authenticates with sspi's NTLM client, as a test stand-in for the operating system's SSPI.
#[derive(Debug)]
struct NtlmProvider {
    tamper: Tamper,
    context_released: Arc<AtomicBool>,
}

impl CredsspSecurityProvider for NtlmProvider {
    fn client_context(&self, request: &CredsspClientRequest<'_>) -> sspi::Result<Box<dyn CredsspSecurityContext>> {
        let Credentials::UsernamePassword { username, password } = request.credentials else {
            panic!("the test authenticates with a password");
        };
        let identity = AuthIdentity {
            username: Username::new(username, request.domain)?,
            password: password.clone().into(),
        };
        let mut ntlm = Ntlm::new();
        let credentials = ntlm
            .acquire_credentials_handle()
            .with_credential_use(CredentialUse::Outbound)
            .with_auth_data(&identity)
            .execute(&mut ntlm)?
            .credentials_handle;
        Ok(Box::new(NtlmContext {
            ntlm,
            credentials,
            tamper: self.tamper,
            released: Arc::clone(&self.context_released),
        }))
    }
}

#[derive(Debug)]
struct NtlmContext {
    ntlm: Ntlm,
    credentials: Option<AuthIdentityBuffers>,
    tamper: Tamper,
    released: Arc<AtomicBool>,
}

impl Drop for NtlmContext {
    fn drop(&mut self) {
        self.released.store(true, Ordering::SeqCst);
    }
}

impl CredsspSecurityContext for NtlmContext {
    fn initialize(&mut self, input: Option<&[u8]>) -> sspi::Result<CredsspSecurityStep> {
        let mut input = vec![SecurityBuffer::new(
            input.unwrap_or_default().to_vec(),
            BufferType::Token,
        )];
        let mut output = vec![SecurityBuffer::new(Vec::new(), BufferType::Token)];
        let mut builder = self
            .ntlm
            .initialize_security_context()
            .with_credentials_handle(&mut self.credentials)
            .with_context_requirements(
                ClientRequestFlags::MUTUAL_AUTH
                    | ClientRequestFlags::USE_SESSION_KEY
                    | ClientRequestFlags::INTEGRITY
                    | ClientRequestFlags::CONFIDENTIALITY,
            )
            .with_target_data_representation(DataRepresentation::Native)
            .with_input(&mut input)
            .with_output(&mut output);
        let result = self
            .ntlm
            .initialize_security_context_impl(&mut builder)?
            .resolve_to_result()?;
        let token = output.remove(0).buffer;
        if result.status == SecurityStatus::Ok {
            Ok(CredsspSecurityStep::Complete(token))
        } else {
            Ok(CredsspSecurityStep::Continue(token))
        }
    }

    fn encrypt(&mut self, plaintext: &[u8], _sequence_number: u32) -> sspi::Result<Vec<u8>> {
        let mut signature = [0; NTLM_SIGNATURE_SIZE];
        let mut data = plaintext.to_vec();
        let mut buffers = [
            SecurityBufferRef::token_buf(&mut signature),
            SecurityBufferRef::data_buf(&mut data),
        ];
        self.ntlm.encrypt_message(EncryptionFlags::empty(), &mut buffers)?;
        let mut sealed = signature.to_vec();
        sealed.extend_from_slice(&data);
        Ok(sealed)
    }

    fn decrypt(&mut self, ciphertext: &[u8], _sequence_number: u32) -> sspi::Result<Vec<u8>> {
        let mut ciphertext = ciphertext.to_vec();
        let (signature, data) = ciphertext.split_at_mut(NTLM_SIGNATURE_SIZE);
        let mut buffers = [
            SecurityBufferRef::data_buf(data),
            SecurityBufferRef::token_buf(signature),
        ];
        self.ntlm.decrypt_message(&mut buffers)?;
        let mut plaintext = SecurityBufferRef::buf_data(&buffers, BufferType::Data)?.to_vec();
        if let Tamper::ServerBinding = self.tamper {
            plaintext[0] ^= 1;
        }
        Ok(plaintext)
    }

    fn kerberos(&self) -> bool {
        false
    }
}
