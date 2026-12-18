use core::fmt;
use core::panic::RefUnwindSafe;

use picky::hash::HashAlgorithm;
use rand::RngCore as _;
use sspi::credssp::{ClientState, TsRequest};
use sspi::{Error, ErrorKind};
use tracing::debug;
use zeroize::Zeroizing;

use super::CredsspAuth;
use crate::Credentials;

const NONCE_SIZE: usize = 32;
/// The first CredSSP version whose public-key binding is a hash over a client nonce.
const HASH_BINDING_VERSION: u32 = 5;
const CLIENT_SERVER_HASH_MAGIC: &[u8] = b"CredSSP Client-To-Server Binding Hash\0";
const SERVER_CLIENT_HASH_MAGIC: &[u8] = b"CredSSP Server-To-Client Binding Hash\0";

/// Supplies the security package that authenticates a client CredSSP exchange in place of sspi.
///
/// [`CredsspSequence`](super::CredsspSequence) still runs CredSSP as
/// [\[MS-CSSP\] 3.1.5 Processing Events and Sequencing Rules] describes: it binds the TLS public key and delegates the
/// credentials.
/// The provider authenticates the user and protects those messages, for example with the operating system's SSPI.
/// A provider that needs a KDC reaches it itself, so the exchange never sends a request to the caller's network client.
/// Its calls may block the calling thread meanwhile, which [`CredsspSequence::uses_security_provider`] tells drivers.
///
/// [`CredsspSequence::uses_security_provider`]: super::CredsspSequence::uses_security_provider
/// [\[MS-CSSP\] 3.1.5 Processing Events and Sequencing Rules]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-cssp/385a7489-d46b-464c-b224-f7340e308a5c
pub trait CredsspSecurityProvider: Send + Sync + fmt::Debug + RefUnwindSafe {
    /// Starts the client security context of one CredSSP exchange.
    ///
    /// The exchange drops the context as soon as it ends, successfully or not.
    fn client_context(&self, request: &CredsspClientRequest<'_>) -> sspi::Result<Box<dyn CredsspSecurityContext>>;
}

/// Whom a [`CredsspSecurityProvider`] authenticates, and to which server.
#[derive(Debug)]
#[non_exhaustive]
pub struct CredsspClientRequest<'a> {
    /// The credentials of the connection.
    pub credentials: &'a Credentials,
    /// The domain configured alongside the credentials.
    pub domain: Option<&'a str>,
    /// The service principal name of the server, such as `TERMSRV/server.example.com`.
    pub target_name: &'a str,
    /// The security packages the exchange may negotiate.
    pub auth: &'a CredsspAuth,
}

/// The client side of one security context, as an SSPI client sees it.
pub trait CredsspSecurityContext: Send + fmt::Debug {
    /// Processes the server's token, or `None` before the first one, as `InitializeSecurityContext` does.
    fn initialize(&mut self, input: Option<&[u8]>) -> sspi::Result<CredsspSecurityStep>;

    /// Encrypts `plaintext` and returns the security trailer followed by the encrypted data.
    ///
    /// CredSSP carries this concatenation in `pubKeyAuth` and `authInfo`.
    fn encrypt(&mut self, plaintext: &[u8], sequence_number: u32) -> sspi::Result<Vec<u8>>;

    /// Decrypts a message that the server's context sealed as [`encrypt`](Self::encrypt) does.
    fn decrypt(&mut self, ciphertext: &[u8], sequence_number: u32) -> sspi::Result<Vec<u8>>;

    /// Whether the established context authenticated with Kerberos.
    fn kerberos(&self) -> bool;
}

/// The outcome of one [`CredsspSecurityContext::initialize`] call.
#[derive(Debug)]
pub enum CredsspSecurityStep {
    /// The context needs another server token after the server receives this one.
    Continue(Vec<u8>),
    /// The context is established; this last token, which may be empty, still goes to the server.
    Complete(Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    Negotiating,
    ServerBinding,
    Done,
}

/// The client side of CredSSP over a [`CredsspSecurityContext`].
pub(super) struct ProviderClient {
    /// `None` once the exchange ends, successfully or not, so that the provider's handles, such as an operating
    /// system's credentials and security context, live no longer than the exchange needs them.
    context: Option<Box<dyn CredsspSecurityContext>>,
    state: State,
    /// Whether the context authenticated with Kerberos, once it is established.
    kerberos: Option<bool>,
    public_key: Vec<u8>,
    nonce: [u8; NONCE_SIZE],
    peer_version: Option<u32>,
    /// The encoded `TSCredentials` to delegate.
    ///
    /// INVARIANT: `Debug` output omits this field, which holds the password or PIN.
    ts_credentials: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for ProviderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderClient")
            .field("context", &self.context)
            .field("state", &self.state)
            .field("peer_version", &self.peer_version)
            .finish_non_exhaustive()
    }
}

impl ProviderClient {
    pub(super) fn new(
        context: Box<dyn CredsspSecurityContext>,
        public_key: Vec<u8>,
        ts_credentials: Zeroizing<Vec<u8>>,
    ) -> Self {
        let mut nonce = [0; NONCE_SIZE];
        // UNTESTED: the nonce must come from a cryptographically secure generator, because it binds the TLS public key
        // ([MS-CSSP] 3.1.5), and no test can tell a weak generator from a secure one.
        // Check the generator's documentation when changing this.
        rand::rng().fill_bytes(&mut nonce);
        Self {
            context: Some(context),
            state: State::Start,
            kerberos: None,
            public_key,
            nonce,
            peer_version: None,
            ts_credentials,
        }
    }

    /// Whether the exchange authenticated with Kerberos, once the security context is established.
    pub(super) fn kerberos(&self) -> Option<bool> {
        self.kerberos
    }

    /// Produces the client's answer to `request`, which is ignored on the first call.
    ///
    /// The exchange ends when this fails or sends the credentials, and the security context is released then.
    pub(super) fn process(&mut self, request: TsRequest) -> sspi::Result<ClientState> {
        let result = self.step(request);
        if result.is_err() || self.state == State::Done {
            self.context = None;
        }
        result
    }

    fn step(&mut self, request: TsRequest) -> sspi::Result<ClientState> {
        match self.state {
            State::Start => {
                let CredsspSecurityStep::Continue(token) = live(&mut self.context)?.initialize(None)? else {
                    return Err(Error::new(
                        ErrorKind::OutOfSequence,
                        "security context completed before the server answered",
                    ));
                };
                self.state = State::Negotiating;
                Ok(ClientState::ReplyNeeded(TsRequest {
                    nego_tokens: Some(token),
                    ..TsRequest::default()
                }))
            }
            State::Negotiating => {
                self.check_server_request(&request)?;
                if request.pub_key_auth.is_some() {
                    return Err(Error::new(
                        ErrorKind::InvalidToken,
                        "server bound its public key before authentication completed",
                    ));
                }
                let token = request
                    .nego_tokens
                    .ok_or_else(|| Error::new(ErrorKind::InvalidToken, "server sent no negoToken"))?;
                match live(&mut self.context)?.initialize(Some(&token))? {
                    CredsspSecurityStep::Continue(token) => Ok(ClientState::ReplyNeeded(TsRequest {
                        nego_tokens: Some(token),
                        ..TsRequest::default()
                    })),
                    CredsspSecurityStep::Complete(token) => {
                        let binding = self.client_binding();
                        let context = live(&mut self.context)?;
                        let pub_key_auth = context.encrypt(&binding, 0)?;
                        self.kerberos = Some(context.kerberos());
                        self.state = State::ServerBinding;
                        debug!("CredSSP security context established");
                        Ok(ClientState::ReplyNeeded(TsRequest {
                            nego_tokens: (!token.is_empty()).then_some(token),
                            pub_key_auth: Some(pub_key_auth),
                            client_nonce: self.binds_hash().then_some(self.nonce),
                            ..TsRequest::default()
                        }))
                    }
                }
            }
            State::ServerBinding => {
                self.check_server_request(&request)?;
                let pub_key_auth = request
                    .pub_key_auth
                    .ok_or_else(|| Error::new(ErrorKind::InvalidToken, "server sent no public key binding"))?;
                let binding = live(&mut self.context)?.decrypt(&pub_key_auth, 0)?;
                if binding != self.server_binding() {
                    return Err(Error::new(
                        ErrorKind::MessageAltered,
                        "server public key binding does not match the TLS public key",
                    ));
                }
                let auth_info = live(&mut self.context)?.encrypt(&self.ts_credentials, 1)?;
                self.state = State::Done;
                Ok(ClientState::FinalMessage(TsRequest {
                    auth_info: Some(auth_info),
                    ..TsRequest::default()
                }))
            }
            State::Done => Err(Error::new(
                ErrorKind::OutOfSequence,
                "CredSSP exchange is already complete",
            )),
        }
    }

    fn check_server_request(&mut self, request: &TsRequest) -> sspi::Result<()> {
        request.check_error()?;
        match self.peer_version {
            Some(version) if version != request.version => Err(Error::new(
                ErrorKind::MessageAltered,
                "server changed its CredSSP version",
            )),
            Some(_) => Ok(()),
            None => {
                self.peer_version = Some(request.version);
                Ok(())
            }
        }
    }

    /// The `pubKeyAuth` plaintext the client sends ([MS-CSSP] 3.1.5).
    fn client_binding(&self) -> Vec<u8> {
        if self.binds_hash() {
            self.binding_hash(CLIENT_SERVER_HASH_MAGIC)
        } else {
            self.public_key.clone()
        }
    }

    /// The `pubKeyAuth` plaintext the server must answer with ([MS-CSSP] 3.1.5).
    fn server_binding(&self) -> Vec<u8> {
        if self.binds_hash() {
            return self.binding_hash(SERVER_CLIENT_HASH_MAGIC);
        }
        // Versions 2 to 4 echo the public key incremented by one as a little-endian integer, as the sspi crate does, so
        // both backends accept the same servers.
        // [MS-CSSP] 3.1.5 increments only the first byte, which differs only when that byte is 0xff.
        // The first byte of an RSA key's DER SEQUENCE or of an EC point never is.
        let mut public_key = self.public_key.clone();
        for byte in &mut public_key {
            let (value, carry) = byte.overflowing_add(1);
            *byte = value;
            if !carry {
                break;
            }
        }
        public_key
    }

    fn binds_hash(&self) -> bool {
        self.peer_version.is_some_and(|version| HASH_BINDING_VERSION <= version)
    }

    fn binding_hash(&self, magic: &[u8]) -> Vec<u8> {
        let mut input = Vec::with_capacity(magic.len() + NONCE_SIZE + self.public_key.len());
        input.extend_from_slice(magic);
        input.extend_from_slice(&self.nonce);
        input.extend_from_slice(&self.public_key);
        HashAlgorithm::SHA2_256.digest(&input)
    }
}

/// The security context of an exchange that has not ended.
fn live(
    context: &mut Option<Box<dyn CredsspSecurityContext>>,
) -> sspi::Result<&mut (dyn CredsspSecurityContext + 'static)> {
    context
        .as_deref_mut()
        .ok_or_else(|| Error::new(ErrorKind::OutOfSequence, "CredSSP exchange has ended"))
}
