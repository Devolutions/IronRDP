//! HTTP authentication helpers for the MS-TSGU WebSocket upgrade.
//!
//! Corporate RD Gateways typically challenge with Negotiate and/or NTLM rather than Basic.
//! Negotiate prefers Kerberos (KDC discovered by sspi) and falls back to NTLM inside SPNEGO.
//! Pure NTLM is used when the server only offers the NTLM scheme.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sspi::ntlm::NtlmConfig;
use sspi::{
    AuthIdentity, AuthIdentityBuffers, BufferType, ClientRequestFlags, CredentialUse, Credentials, CredentialsBuffers,
    DataRepresentation, InitializeSecurityContextResult, Negotiate, NegotiateConfig, Ntlm, SecurityBuffer,
    SecurityStatus, Sspi as _, SspiImpl as _, Username,
};

use crate::native_sspi::{NativeContext, NativeIdentity, NativePackage};
use crate::{Error, GwErrorExt as _, GwErrorKind, GwSspiBackend};

/// Result of consuming one HTTP auth challenge/response.
#[derive(Debug)]
pub enum AuthStep {
    /// Send another request with this `Authorization` header value.
    Continue(String),
    /// Authentication finished (caller should inspect the final HTTP status).
    Complete,
    /// Server did not offer NTLM/Negotiate; try HTTP Basic instead.
    TryBasic,
}

// SSPI state objects are large value types; boxing would add an indirection per call.
#[expect(clippy::large_enum_variant, reason = "SSPI state objects are large value types")]
enum AuthBackend {
    Ntlm {
        ntlm: Ntlm,
        credentials_handle: Option<AuthIdentityBuffers>,
    },
    Negotiate {
        negotiate: Negotiate,
        credentials_handle: Option<CredentialsBuffers>,
    },
    Native(NativeContext),
}

/// Multi-leg HTTP auth state for `Authorization: NTLM …` / `Negotiate …`.
pub struct GatewayHttpAuth {
    backend: AuthBackend,
    /// Scheme used in the Authorization header (`NTLM` or `Negotiate`).
    scheme: &'static str,
    /// Optional SPN / target name (for example `HTTP/rdg.contoso.com`).
    target_name: Option<String>,
    complete: bool,
    allow_basic_fallback: bool,
    /// `SEC_CHANNEL_BINDINGS` of the TLS connection the tokens are sent on, which a native backend keeps itself.
    channel_bindings: Option<Vec<u8>>,
}

impl GatewayHttpAuth {
    /// Build SSPI state for the MS-TSGU NTLM extended-authentication exchange.
    pub(crate) fn new_extended_auth_ntlm(
        backend: GwSspiBackend,
        username: &str,
        password: &str,
    ) -> Result<Self, Error> {
        Self::new_ntlm(backend, username, password, None)
    }

    /// Process one NTLM token from the MS-TSGU extended-authentication exchange.
    pub(crate) fn step_extended_auth(&mut self, input: Option<&[u8]>) -> Result<(Vec<u8>, bool), Error> {
        let token = self.initialize(input)?;
        Ok((token, self.complete))
    }

    pub fn scheme(&self) -> &'static str {
        self.scheme
    }

    /// Build auth state from a first-round `WWW-Authenticate` challenge set.
    ///
    /// Prefers Negotiate (Kerberos → NTLM SPNEGO) when advertised, otherwise pure NTLM.
    pub fn from_challenges(
        backend: GwSspiBackend,
        username: &str,
        password: &str,
        smart_card: Option<&crate::GwSmartCardCredentials>,
        target_name: Option<String>,
        challenges: &[&str],
    ) -> Result<(Option<Self>, AuthStep), Error> {
        Self::from_challenges_with_channel_binding(
            backend,
            username,
            password,
            smart_card,
            target_name,
            None,
            challenges,
        )
    }

    /// [`Self::from_challenges`] for tokens bound to the TLS connection they are sent on.
    ///
    /// `tls_server_end_point` is the [`tls-server-end-point`] channel binding: `tls-server-end-point:` followed by the
    /// certificate hash.
    /// A gateway that enforces Extended Protection for Authentication rejects tokens without it.
    ///
    /// [`tls-server-end-point`]: https://www.rfc-editor.org/rfc/rfc5929#section-4.1
    pub fn from_challenges_with_channel_binding(
        backend: GwSspiBackend,
        username: &str,
        password: &str,
        smart_card: Option<&crate::GwSmartCardCredentials>,
        target_name: Option<String>,
        tls_server_end_point: Option<&[u8]>,
        challenges: &[&str],
    ) -> Result<(Option<Self>, AuthStep), Error> {
        // Validate the configuration before a Basic-only challenge can bypass SSPI initialization.
        check_backend(backend, smart_card)?;
        let challenges: Vec<&str> = iter_auth_challenges(challenges.iter().copied()).collect();

        if let Some(smart_card) = smart_card {
            let Some(negotiate_token) = challenges
                .iter()
                .find_map(|challenge| split_auth_challenge(challenge, "Negotiate"))
            else {
                return Err(Error::new(
                    "gateway does not offer Negotiate for smart-card authentication",
                    GwErrorKind::UnsupportedFeature,
                ));
            };
            let negotiate_token = if negotiate_token.is_empty() {
                None
            } else {
                Some(
                    STANDARD
                        .decode(negotiate_token.as_bytes())
                        .map_err(|error| Error::custom("decode negotiate challenge", error))?,
                )
            };

            return Self::new_negotiate_smartcard(backend, smart_card, target_name)?
                .start(tls_server_end_point, negotiate_token.as_deref());
        }

        let mut saw_negotiate = false;
        let mut saw_ntlm = false;
        let mut saw_basic = false;
        let mut negotiate_token: Option<Vec<u8>> = None;
        let mut ntlm_token: Option<Vec<u8>> = None;

        for value in challenges {
            if let Some(rest) = split_auth_challenge(value, "Negotiate") {
                saw_negotiate = true;
                if rest.is_empty() {
                    if negotiate_token.is_none() {
                        negotiate_token = Some(Vec::new());
                    }
                } else {
                    negotiate_token = Some(
                        STANDARD
                            .decode(rest.as_bytes())
                            .map_err(|e| Error::custom("decode negotiate challenge", e))?,
                    );
                }
            } else if let Some(rest) = split_auth_challenge(value, "NTLM") {
                saw_ntlm = true;
                if rest.is_empty() {
                    if ntlm_token.is_none() {
                        ntlm_token = Some(Vec::new());
                    }
                } else {
                    ntlm_token = Some(
                        STANDARD
                            .decode(rest.as_bytes())
                            .map_err(|e| Error::custom("decode ntlm challenge", e))?,
                    );
                }
            } else if split_auth_challenge(value, "Basic").is_some() {
                saw_basic = true;
            }
        }

        if saw_negotiate {
            let auth = Self::new_negotiate(backend, username, password, target_name.clone())?;
            let input = negotiate_token.as_deref().filter(|t| !t.is_empty());
            // Kerberos SPNEGO can fail without a reachable KDC (for example a gateway SPN
            // with no ticket path); fall back to plain NTLM, which needs no network.
            match auth.start(tls_server_end_point, input) {
                Ok(started) => return Ok(started),
                Err(error) if saw_ntlm => {
                    log::debug!("Negotiate failed ({error}); falling back to NTLM");
                }
                Err(error) => return Err(error),
            }
        }

        if saw_ntlm {
            let input = ntlm_token.as_deref().filter(|t| !t.is_empty());
            return Self::new_ntlm(backend, username, password, target_name)?.start(tls_server_end_point, input);
        }

        if saw_basic {
            return Ok((None, AuthStep::TryBasic));
        }

        Err(Error::new(
            "websocket upgrade auth challenge",
            GwErrorKind::UnsupportedFeature,
        ))
    }

    /// Binds the tokens to the TLS connection and generates the first one.
    fn start(
        mut self,
        tls_server_end_point: Option<&[u8]>,
        input: Option<&[u8]>,
    ) -> Result<(Option<Self>, AuthStep), Error> {
        if let Some(binding) = tls_server_end_point {
            match &mut self.backend {
                AuthBackend::Native(context) => context.set_channel_binding(binding)?,
                AuthBackend::Ntlm { .. } | AuthBackend::Negotiate { .. } => {
                    self.channel_bindings = Some(sec_channel_bindings(binding)?);
                }
            }
        }
        let token = self.initialize(input)?;
        let header = self.format_authorization(&token);
        Ok((Some(self), AuthStep::Continue(header)))
    }

    fn new_ntlm(
        backend: GwSspiBackend,
        username: &str,
        password: &str,
        target_name: Option<String>,
    ) -> Result<Self, Error> {
        let backend = match backend {
            GwSspiBackend::Sspi => {
                let identity = auth_identity(username, password)?;
                let mut ntlm = Ntlm::new();
                let credentials_handle = ntlm
                    .acquire_credentials_handle()
                    .with_credential_use(CredentialUse::Outbound)
                    .with_auth_data(&identity)
                    .execute(&mut ntlm)
                    .map_err(|e| Error::custom("acquire ntlm credentials", e))?
                    .credentials_handle;
                AuthBackend::Ntlm {
                    ntlm,
                    credentials_handle,
                }
            }
            GwSspiBackend::Windows => AuthBackend::Native(NativeContext::new(
                NativePackage::Ntlm,
                NativeIdentity::Password { username, password },
                target_name.as_deref(),
                default_context_flags(),
            )?),
        };

        Ok(Self {
            backend,
            scheme: "NTLM",
            target_name,
            complete: false,
            allow_basic_fallback: true,
            channel_bindings: None,
        })
    }

    fn new_negotiate(
        backend: GwSspiBackend,
        username: &str,
        password: &str,
        target_name: Option<String>,
    ) -> Result<Self, Error> {
        if backend == GwSspiBackend::Windows {
            let context = NativeContext::new(
                NativePackage::Negotiate,
                NativeIdentity::Password { username, password },
                target_name.as_deref(),
                default_context_flags(),
            )?;
            return Ok(Self {
                backend: AuthBackend::Native(context),
                scheme: "Negotiate",
                target_name,
                complete: false,
                allow_basic_fallback: true,
                channel_bindings: None,
            });
        }

        let identity = auth_identity(username, password)?;
        let credentials = Credentials::AuthIdentity(identity);
        let client_computer_name = client_computer_name();

        // Start as NTLM; Negotiate upgrades to Kerberos when a KDC is discoverable.
        let config = NegotiateConfig::new(
            Box::new(NtlmConfig::new(client_computer_name.clone())),
            // Prefer Kerberos when available; keep NTLM fallback; skip PKU2U for gateway HTTP.
            Some("kerberos,ntlm".to_owned()),
            client_computer_name,
        );

        let mut negotiate = Negotiate::new_client(config).map_err(|e| Error::custom("create negotiate package", e))?;
        let credentials_handle = negotiate
            .acquire_credentials_handle()
            .with_credential_use(CredentialUse::Outbound)
            .with_auth_data(&credentials)
            .execute(&mut negotiate)
            .map_err(|e| Error::custom("acquire negotiate credentials", e))?
            .credentials_handle;

        Ok(Self {
            backend: AuthBackend::Negotiate {
                negotiate,
                credentials_handle,
            },
            scheme: "Negotiate",
            target_name,
            complete: false,
            allow_basic_fallback: true,
            channel_bindings: None,
        })
    }

    fn new_negotiate_smartcard(
        backend: GwSspiBackend,
        smart_card: &crate::GwSmartCardCredentials,
        target_name: Option<String>,
    ) -> Result<Self, Error> {
        match backend {
            GwSspiBackend::Sspi => Self::new_sspi_negotiate_smartcard(smart_card, target_name),
            GwSspiBackend::Windows => {
                let context = NativeContext::new(
                    NativePackage::Kerberos,
                    NativeIdentity::SmartCard {
                        certificate: &smart_card.certificate,
                        pin: &smart_card.pin,
                    },
                    target_name.as_deref(),
                    default_context_flags(),
                )?;
                Ok(Self {
                    backend: AuthBackend::Native(context),
                    scheme: "Negotiate",
                    target_name,
                    complete: false,
                    allow_basic_fallback: false,
                    channel_bindings: None,
                })
            }
        }
    }

    #[cfg(not(feature = "smartcard"))]
    fn new_sspi_negotiate_smartcard(
        _smart_card: &crate::GwSmartCardCredentials,
        _target_name: Option<String>,
    ) -> Result<Self, Error> {
        Err(smartcard_feature_error())
    }

    #[cfg(feature = "smartcard")]
    fn new_sspi_negotiate_smartcard(
        smart_card: &crate::GwSmartCardCredentials,
        target_name: Option<String>,
    ) -> Result<Self, Error> {
        use picky::key::PrivateKey;
        use picky_asn1_x509::Certificate;
        use sspi::{KdcResolution, KerberosConfig, SmartCardIdentity, SmartCardType};

        if smart_card.username.is_empty() {
            return Err(Error::new(
                "smart-card username is required",
                GwErrorKind::UnsupportedFeature,
            ));
        }

        let certificate: Certificate = picky_asn1_der::from_bytes(&smart_card.certificate)
            .map_err(|error| Error::custom("parse smart-card certificate", error))?;
        let username = smart_card.username.clone();

        let (private_key, scard_type) = match &smart_card.private_key {
            Some(private_key) => (
                Some(
                    PrivateKey::from_pkcs1(private_key)
                        .map_err(|error| Error::custom("parse smart-card private key", error))?
                        .into(),
                ),
                SmartCardType::Emulated {
                    scard_pin: smart_card.pin.as_bytes().to_vec().into(),
                },
            ),
            #[cfg(target_os = "windows")]
            None => (None, SmartCardType::WindowsNative),
            #[cfg(not(target_os = "windows"))]
            None => {
                return Err(Error::new(
                    "smart card without a private key requires a Windows card reader",
                    GwErrorKind::UnsupportedFeature,
                ));
            }
        };

        let credentials = Credentials::SmartCard(Box::new(SmartCardIdentity {
            username,
            certificate,
            ca_cert: None,
            reader_name: smart_card.reader_name.clone(),
            card_name: smart_card.card_name.clone(),
            container_name: smart_card.container_name.clone(),
            csp_name: smart_card.csp_name.clone().unwrap_or_default(),
            pin: smart_card.pin.as_bytes().to_vec().into(),
            private_key,
            scard_type,
        }));
        let client_computer_name = client_computer_name();
        // No pinned URL: sspi discovers the KDC for the user's realm from `SSPI_KDC_URL[_<REALM>]`,
        // the Windows Kerberos domain registry, or DNS SRV records.
        let config = NegotiateConfig::new(
            Box::new(KerberosConfig::new(
                KdcResolution::KdcUrl(None),
                client_computer_name.clone(),
            )),
            Some("kerberos".to_owned()),
            client_computer_name,
        );

        let mut negotiate =
            Negotiate::new_client(config).map_err(|error| Error::custom("create negotiate package", error))?;
        let credentials_handle = negotiate
            .acquire_credentials_handle()
            .with_credential_use(CredentialUse::Outbound)
            .with_auth_data(&credentials)
            .execute(&mut negotiate)
            .map_err(|error| Error::custom("acquire negotiate smart-card credentials", error))?
            .credentials_handle;

        Ok(Self {
            backend: AuthBackend::Negotiate {
                negotiate,
                credentials_handle,
            },
            scheme: "Negotiate",
            target_name,
            complete: false,
            allow_basic_fallback: false,
            channel_bindings: None,
        })
    }

    /// Consume a subsequent `WWW-Authenticate` challenge and produce the next step.
    pub fn step_www_authenticate(&mut self, challenges: &[&str]) -> Result<AuthStep, Error> {
        if self.complete {
            return Ok(AuthStep::Complete);
        }

        let mut saw_basic = false;
        let mut token: Option<Vec<u8>> = None;

        for value in iter_auth_challenges(challenges.iter().copied()) {
            let preferred = match self.scheme {
                "Negotiate" => split_auth_challenge(value, "Negotiate"),
                _ => split_auth_challenge(value, "NTLM").or_else(|| split_auth_challenge(value, "Negotiate")),
            };

            if let Some(rest) = preferred {
                if rest.is_empty() {
                    if token.is_none() {
                        token = Some(Vec::new());
                    }
                } else {
                    token = Some(
                        STANDARD
                            .decode(rest.as_bytes())
                            .map_err(|e| Error::custom("decode auth challenge", e))?,
                    );
                }
            } else if split_auth_challenge(value, "Basic").is_some() {
                saw_basic = true;
            }
        }

        match token {
            Some(raw) => {
                let input = if raw.is_empty() { None } else { Some(raw.as_slice()) };
                let next = self.initialize(input)?;
                if self.complete && next.is_empty() {
                    Ok(AuthStep::Complete)
                } else {
                    Ok(AuthStep::Continue(self.format_authorization(&next)))
                }
            }
            None if saw_basic && self.allow_basic_fallback => Ok(AuthStep::TryBasic),
            None => Err(Error::new(
                "websocket upgrade auth challenge",
                GwErrorKind::UnsupportedFeature,
            )),
        }
    }

    /// Consume a final `WWW-Authenticate` token on a successful upgrade (RFC 4559).
    ///
    /// Missing tokens are accepted: NTLM upgrades typically omit them, and some
    /// Negotiate servers do not send an AP-REP. A present token must complete SSPI.
    pub fn finish_www_authenticate(&mut self, challenges: &[&str]) -> Result<(), Error> {
        if self.complete {
            return Ok(());
        }

        let mut token: Option<Vec<u8>> = None;
        for value in iter_auth_challenges(challenges.iter().copied()) {
            let rest = match self.scheme {
                "Negotiate" => split_auth_challenge(value, "Negotiate"),
                _ => split_auth_challenge(value, "NTLM").or_else(|| split_auth_challenge(value, "Negotiate")),
            };
            if let Some(rest) = rest.filter(|rest| !rest.is_empty()) {
                token = Some(
                    STANDARD
                        .decode(rest.as_bytes())
                        .map_err(|e| Error::custom("decode auth challenge", e))?,
                );
            }
        }

        if let Some(raw) = token {
            let _ = self.initialize(Some(&raw))?;
            if !self.complete {
                return Err(Error::new(
                    "websocket upgrade mutual auth incomplete",
                    GwErrorKind::Connect,
                ));
            }
        }

        Ok(())
    }

    fn format_authorization(&self, token: &[u8]) -> String {
        format!("{} {}", self.scheme, STANDARD.encode(token))
    }

    /// Returns whether the last generated token completed the security context.
    pub(crate) const fn is_complete(&self) -> bool {
        self.complete
    }

    fn initialize(&mut self, input: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        let mut input_token = vec![SecurityBuffer::new(
            input.map(<[u8]>::to_vec).unwrap_or_default(),
            BufferType::Token,
        )];
        // UNTESTED: the first call passes the binding too, because Kerberos sends it in its first AP-REQ, while the tests
        // have no KDC and fall back to NTLM, which sends it in its second message.
        // When changing this, sign in with Kerberos to a gateway that enforces Extended Protection for Authentication.
        if let Some(channel_bindings) = &self.channel_bindings {
            input_token.push(SecurityBuffer::new(
                channel_bindings.clone(),
                BufferType::ChannelBindings,
            ));
        }
        let mut output_token = [SecurityBuffer::new(Vec::with_capacity(1024), BufferType::Token)];

        let status = match &mut self.backend {
            AuthBackend::Ntlm {
                ntlm,
                credentials_handle,
            } => {
                let mut builder = ntlm
                    .initialize_security_context()
                    .with_credentials_handle(credentials_handle)
                    .with_context_requirements(default_context_flags())
                    .with_target_data_representation(DataRepresentation::Native)
                    .with_input(&mut input_token)
                    .with_output(&mut output_token);
                builder.target_name = self.target_name.as_deref();

                let InitializeSecurityContextResult { status, .. } = ntlm
                    .initialize_security_context_impl(&mut builder)
                    .map_err(|e| Error::custom("ntlm initialize security context", e))?
                    .resolve_to_result()
                    .map_err(|e| Error::custom("ntlm initialize security context", e))?;
                status
            }
            AuthBackend::Negotiate {
                negotiate,
                credentials_handle,
            } => {
                let mut builder = negotiate
                    .initialize_security_context()
                    .with_credentials_handle(credentials_handle)
                    .with_context_requirements(default_context_flags())
                    .with_target_data_representation(DataRepresentation::Native)
                    .with_input(&mut input_token)
                    .with_output(&mut output_token);
                builder.target_name = self.target_name.as_deref();

                let mut generator = negotiate
                    .initialize_security_context_impl(&mut builder)
                    .map_err(|e| Error::custom("negotiate initialize security context", e))?;

                // Kerberos may suspend for KDC traffic; NTLM completes without network.
                let InitializeSecurityContextResult { status, .. } = generator
                    .resolve_with_default_network_client()
                    .map_err(|e| Error::custom("negotiate initialize security context", e))?;
                status
            }
            AuthBackend::Native(context) => {
                let (token, complete) = context.initialize(input)?;
                self.complete = complete;
                return Ok(token);
            }
        };

        match status {
            SecurityStatus::Ok => {
                self.complete = true;
            }
            SecurityStatus::ContinueNeeded => {}
            other => {
                return Err(Error::new("http auth security status", GwErrorKind::Connect)
                    .with_source(std::io::Error::other(format!("unexpected auth status: {other:?}"))));
            }
        }

        Ok(core::mem::take(&mut output_token[0].buffer))
    }
}

/// Size of the fixed part of [`SEC_CHANNEL_BINDINGS`], after which the application data starts.
///
/// [`SEC_CHANNEL_BINDINGS`]: https://learn.microsoft.com/en-us/windows/win32/api/sspi/ns-sspi-sec_channel_bindings
const SEC_CHANNEL_BINDINGS_FIXED_PART_SIZE: u32 = 4 /* dwInitiatorAddrType */
    + 4 /* cbInitiatorLength */
    + 4 /* dwInitiatorOffset */
    + 4 /* dwAcceptorAddrType */
    + 4 /* cbAcceptorLength */
    + 4 /* dwAcceptorOffset */
    + 4 /* cbApplicationDataLength */
    + 4 /* dwApplicationDataOffset */;

/// `application_data` in a [`SEC_CHANNEL_BINDINGS`] structure, the form SSPI takes a channel binding in.
///
/// [`SEC_CHANNEL_BINDINGS`]: https://learn.microsoft.com/en-us/windows/win32/api/sspi/ns-sspi-sec_channel_bindings
fn sec_channel_bindings(application_data: &[u8]) -> Result<Vec<u8>, Error> {
    let length =
        u32::try_from(application_data.len()).map_err(|error| Error::custom("channel binding length", error))?;
    // The initiator and acceptor addresses are empty, so their type, length and offset are 0.
    let fixed_part = [
        0,                                    // dwInitiatorAddrType
        0,                                    // cbInitiatorLength
        0,                                    // dwInitiatorOffset
        0,                                    // dwAcceptorAddrType
        0,                                    // cbAcceptorLength
        0,                                    // dwAcceptorOffset
        length,                               // cbApplicationDataLength
        SEC_CHANNEL_BINDINGS_FIXED_PART_SIZE, // dwApplicationDataOffset
    ];

    let mut bindings = Vec::new();
    for field in fixed_part {
        bindings.extend_from_slice(&field.to_le_bytes());
    }
    bindings.extend_from_slice(application_data);
    Ok(bindings)
}

/// Build a Basic authorization header value.
pub fn basic_authorization(username: &str, password: &str) -> String {
    let token = STANDARD.encode(format!("{username}:{password}"));
    format!("Basic {token}")
}

pub(crate) async fn run_http_auth<T, F>(f: F) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, Error> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|error| custom_err!("http auth task", error))?
}

fn auth_identity(username: &str, password: &str) -> Result<AuthIdentity, Error> {
    let username = Username::parse(username)
        .or_else(|_| Username::new(username, None))
        .map_err(|e| Error::custom("parse gateway username", e))?;

    Ok(AuthIdentity {
        username,
        password: password.to_owned().into(),
    })
}

fn check_backend(backend: GwSspiBackend, smart_card: Option<&crate::GwSmartCardCredentials>) -> Result<(), Error> {
    match (backend, smart_card) {
        (GwSspiBackend::Sspi, Some(_)) if cfg!(not(feature = "smartcard")) => Err(smartcard_feature_error()),
        // The Windows SSPI reads the key from the card through its CSP, never from memory.
        (GwSspiBackend::Windows, Some(card)) if card.private_key.is_some() => Err(Error::new(
            "Windows SSPI cannot use a smart-card private key from memory",
            GwErrorKind::UnsupportedFeature,
        )),
        #[cfg(not(all(windows, feature = "native-sspi")))]
        (GwSspiBackend::Windows, _) => Err(crate::native_sspi::unavailable()),
        _ => Ok(()),
    }
}

fn smartcard_feature_error() -> Error {
    Error::new(
        "smart-card gateway authentication requires the `smartcard` feature",
        GwErrorKind::UnsupportedFeature,
    )
}

fn client_computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "IRONRDP".to_owned())
}

fn default_context_flags() -> ClientRequestFlags {
    ClientRequestFlags::ALLOCATE_MEMORY
        | ClientRequestFlags::CONFIDENTIALITY
        | ClientRequestFlags::INTEGRITY
        | ClientRequestFlags::MUTUAL_AUTH
}

fn iter_auth_challenges<'a, I>(values: I) -> impl Iterator<Item = &'a str>
where
    I: IntoIterator<Item = &'a str>,
{
    values.into_iter().flat_map(split_challenge_list)
}

/// Split a list-valued `WWW-Authenticate` field into individual challenges.
///
/// Commas inside quoted auth-param values are not separators.
fn split_challenge_list(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, ch) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                if let Some(piece) = value.get(start..i).map(str::trim).filter(|piece| !piece.is_empty()) {
                    out.push(piece);
                }
                start = i + ch.len_utf8();
            }
            _ => {}
        }
    }
    if let Some(piece) = value.get(start..).map(str::trim).filter(|piece| !piece.is_empty()) {
        out.push(piece);
    }
    out
}

/// Case-insensitive scheme match; returns the remainder after the scheme (may be empty).
pub fn split_auth_challenge<'a>(header_value: &'a str, scheme: &str) -> Option<&'a str> {
    let header_value = header_value.trim();
    let scheme_len = scheme.len();
    if header_value.len() < scheme_len {
        return None;
    }
    if !header_value.as_bytes()[..scheme_len].eq_ignore_ascii_case(scheme.as_bytes()) {
        return None;
    }
    // The scheme is ASCII, so this byte offset is always a char boundary.
    let rest = header_value.get(scheme_len..)?;
    if rest.is_empty() {
        return Some("");
    }
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some(rest.trim())
}

/// Collect all `WWW-Authenticate` header values as strings.
pub(crate) fn www_authenticate_values(headers: &hyper::HeaderMap) -> Vec<&str> {
    headers
        .get_all(hyper::header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect()
}
