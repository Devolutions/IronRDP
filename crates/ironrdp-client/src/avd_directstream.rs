//! Opt-in DirectStream transport for Azure Virtual Desktop orchestration.
//!
//! With the `.rdp` property `ironrdp_avd_directstream:i:1`, the client advertises DirectStream the way the Windows App
//! client does, with a fresh DTLS certificate whose private key it keeps.
//! When the service selects DirectStream, the client signals the session through the calling service, opens the
//! `main-channel` data channel over ICE, DTLS and SCTP, and runs RDP over it.
//! By default any failure falls back to the RD Gateway, which Windows App does not do: with
//! [`ConfigBuilder::with_direct_stream_gateway_fallback`](crate::config::ConfigBuilder::with_direct_stream_gateway_fallback)
//! off, the connection ends with the failure instead, carrying the disconnect reason Windows App reports.
//!
//! The module is public only with the internal `__test` feature, for the shared integration tests.
#![cfg_attr(
    not(feature = "__test"),
    expect(unreachable_pub, reason = "the items are public for the shared integration tests")
)]

use core::time::Duration;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Context as _;
use futures_util::future::{FutureExt as _, Shared, TryFutureExt as _};
use ironrdp_connector::ConnectorError;
use ironrdp_directstream::orchestration::{
    self, ClientCapabilities, ClientSettings, DirectStreamParameters, ServerCapabilities,
};
use ironrdp_directstream::session::{SessionConfig, TokenPurpose};
use ironrdp_directstream_tokio::{
    BoxFuture, ConnectFailure, ConnectOptions, DirectStreamConnection, DtlsIdentity, Ic3Config, Ic3Signaling,
    IceServerConfig, Signaling, StreamConnector, TokenSource, WebSocketStreamIo, connect_session,
};
use picky::hash::HashAlgorithm;
use picky::key::{EcCurve, PrivateKey};
use picky::signature::SignatureAlgorithm;
use picky::x509::certificate::CertificateBuilder;
use picky::x509::date::UtcDate;
use picky::x509::name::DirectoryName;
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use crate::avd::AvdIceServer;
use crate::config::Config;

/// `.rdp` property that turns DirectStream on; off by default.
pub(crate) const PROPERTY: &str = "ironrdp_avd_directstream";

/// Value of the top-level `directStreamVersion` orchestration request field.
pub(crate) const DIRECT_STREAM_VERSION: u32 = orchestration::DEFAULT_DIRECT_STREAM_VERSION;

/// Longest time candidate gathering may take.
const GATHER_TIMEOUT: Duration = Duration::from_secs(5);

/// The DTLS identity advertised in orchestration.
pub struct DirectStreamOffer {
    identity: DtlsIdentity,
}

impl DirectStreamOffer {
    /// Generates the DTLS identity.
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            identity: generate_identity().context("generate DirectStream DTLS certificate")?,
        })
    }

    /// Adds the DirectStream capabilities, with the identity's certificate for pinning, to a protocol configuration.
    pub fn advertise(&self, protocol_config: &str) -> anyhow::Result<String> {
        let mut config: serde_json::Value =
            serde_json::from_str(protocol_config).context("decode AVD protocol configuration")?;
        ClientCapabilities::new(Some(self.identity.certificate_der().to_vec()))
            .add_to_protocol_config(&mut config)
            .context("add DirectStream capabilities")?;
        serde_json::to_string(&config).context("encode AVD protocol configuration")
    }

    /// The DER certificate of the DTLS identity, which [`Self::advertise`] pins.
    #[cfg(feature = "__test")]
    pub fn certificate_der(&self) -> &[u8] {
        self.identity.certificate_der()
    }

    /// Applies the service's selection; `None` when DirectStream is not to be used.
    pub fn select(
        self,
        protocol_config_response: Option<&str>,
        client_settings: Option<&serde_json::Value>,
    ) -> Option<DirectStreamPlan> {
        let Some(response) = protocol_config_response else {
            debug!("AVD orchestration response has no protocol configuration; DirectStream not selected");
            return None;
        };
        let server = match ServerCapabilities::from_protocol_config_response_str(response) {
            Ok(Some(server)) => server,
            Ok(None) => {
                debug!("AVD service did not select DirectStream");
                return None;
            }
            Err(error) => {
                warn!(%error, "Ignoring unreadable DirectStream selection");
                return None;
            }
        };
        let settings = match client_settings.map(ClientSettings::from_json).transpose() {
            Ok(settings) => settings.unwrap_or_default(),
            Err(error) => {
                warn!(%error, "Ignoring unreadable DirectStream client settings");
                ClientSettings::default()
            }
        };
        match orchestration::negotiate(&server, &settings, true) {
            Ok(None) => {
                debug!("AVD service left DirectStream disabled");
                None
            }
            Ok(Some(parameters)) => {
                info!(
                    version = parameters.protocol_version,
                    target_id = %parameters.target_id,
                    pinned = parameters.peer_certificate.is_some(),
                    "AVD service selected DirectStream"
                );
                if let Some(version) = server.skip_legacy_protocol_version() {
                    warn!(
                        version,
                        "AVD service asked to skip the legacy protocol; a gateway fallback may be refused"
                    );
                }
                Some(DirectStreamPlan {
                    parameters,
                    identity: self.identity,
                })
            }
            Err(error) => {
                warn!(%error, "Rejecting DirectStream selection; continuing through the gateway");
                None
            }
        }
    }
}

/// A DirectStream selection ready to connect.
pub struct DirectStreamPlan {
    parameters: DirectStreamParameters,
    identity: DtlsIdentity,
}

/// Acquires the calling service token; called again when the stack asks for a refresh.
pub type Ic3TokenAcquirer = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync>;

impl DirectStreamPlan {
    /// Signals the session through `signaling` and opens its data channel.
    ///
    /// When that fails, it returns `None` for the caller to continue through the gateway when `config` has
    /// [`direct_stream_gateway_fallback`](Config::direct_stream_gateway_fallback) on, and otherwise the failure, whose
    /// source is the [`ConnectFailure`] naming the Windows App disconnect reason when there is one.
    // UNTESTED: against the Microsoft calling service and a session host.
    pub async fn connect_or_fall_back<S: Signaling>(
        self,
        config: &Config,
        signaling: &mut S,
        ice_servers: &[AvdIceServer],
    ) -> Result<Option<DirectStreamConnection>, ConnectorError> {
        let options = ConnectOptions {
            ice_servers: ice_server_configs(ice_servers),
            gather_timeout: GATHER_TIMEOUT,
            ..ConnectOptions::default()
        };
        match connect_session(
            signaling,
            SessionConfig::new(&self.parameters, None),
            &self.identity,
            options,
        )
        .await
        {
            Ok(connection) => {
                if let Some(video) = &connection.video {
                    debug!(channel = %video.channel, "DirectStream answer offers a video media channel");
                }
                Ok(Some(connection))
            }
            Err(error) => {
                let failure = ConnectFailure::from_io_error(&error);
                let disconnect_reason = failure.and_then(ConnectFailure::disconnect_reason);
                if config.direct_stream_gateway_fallback {
                    warn!(%error, ?disconnect_reason, "DirectStream failed; falling back to the gateway");
                    return Ok(None);
                }
                warn!(%error, ?disconnect_reason, "DirectStream failed; ending the connection");
                Err(match failure {
                    Some(failure) => ironrdp_connector::custom_err!("DirectStream connection", failure),
                    None => ironrdp_connector::custom_err!("DirectStream connection", error),
                })
            }
        }
    }
}

/// The calling service signalling, over TLS-validated WebSocket connections.
pub(crate) fn ic3_signaling(http: reqwest::Client, acquire_token: Ic3TokenAcquirer, user_agent: &str) -> Ic3Signaling {
    let tokens = ic3_token_source(acquire_token);
    let connector: StreamConnector = Box::new(|host: String, port: u16| {
        Box::pin(async move {
            let socket = TcpStream::connect((host.as_str(), port)).await?;
            let (tls, _) = ironrdp_tls::upgrade_with_certificate_validation(
                socket,
                &host,
                ironrdp_tls::CertificateValidation::Strict,
            )
            .await?;
            let stream: Box<dyn WebSocketStreamIo> = Box::new(tls);
            Ok(stream)
        })
    });
    Ic3Signaling::new(Ic3Config::windows_app_defaults(user_agent), http, connector, tokens)
}

/// A token acquisition that every request for a token made while it runs shares.
type TokenAcquisition = Shared<BoxFuture<'static, Result<String, Arc<anyhow::Error>>>>;

/// The calling service token source of the signalling, which runs one acquisition at a time.
///
/// The signalling gives up on a request after a timeout and asks again, but an acquisition goes on, on a blocking
/// thread, after its request was given up; a request made while one runs waits for that one instead of starting
/// another.
pub fn ic3_token_source(acquire_token: Ic3TokenAcquirer) -> TokenSource {
    let running: Arc<Mutex<Option<TokenAcquisition>>> = Arc::default();
    Box::new(move |purpose: TokenPurpose| {
        let acquisition = {
            let mut running = running.lock().unwrap_or_else(PoisonError::into_inner);
            match running.as_ref() {
                Some(acquisition) if acquisition.peek().is_none() => {
                    debug!(
                        ?purpose,
                        "Waiting for the running DirectStream calling service token acquisition"
                    );
                    acquisition.clone()
                }
                _ => {
                    debug!(?purpose, "Acquiring the DirectStream calling service token");
                    let acquisition = acquire_token().map_err(Arc::new).boxed().shared();
                    *running = Some(acquisition.clone());
                    acquisition
                }
            }
        };
        Box::pin(async move {
            acquisition
                .await
                .map_err(|error| std::io::Error::other(format!("{error:#}")))
        })
    })
}

/// Maps the orchestration's ICE servers; servers with neither STUN nor UDP TURN URLs are skipped.
pub fn ice_server_configs(servers: &[AvdIceServer]) -> Vec<IceServerConfig> {
    servers
        .iter()
        .flat_map(|server| {
            server.urls.iter().filter_map(|url| {
                let lower = url.to_ascii_lowercase();
                if lower.starts_with("stun:") {
                    Some(IceServerConfig::stun(url.clone()))
                } else if lower.starts_with("turn:") && !lower.contains("transport=tcp") {
                    Some(IceServerConfig::turn(
                        url.clone(),
                        server.username.clone().unwrap_or_default(),
                        server.credential.clone().unwrap_or_default(),
                    ))
                } else {
                    None
                }
            })
        })
        .collect()
}

fn generate_identity() -> anyhow::Result<DtlsIdentity> {
    let key = PrivateKey::generate_ec(EcCurve::NistP256)?;
    let now = UtcDate::now();
    let valid_to = UtcDate::ymd(now.year().saturating_add(1), now.month(), now.day().min(28))
        .context("certificate expiry date")?;
    let certificate = CertificateBuilder::new()
        .validity(now, valid_to)
        .self_signed(DirectoryName::new_common_name("DirectStream"), &key)
        .signature_hash_type(SignatureAlgorithm::Ecdsa(HashAlgorithm::SHA2_256))
        .build()?;
    Ok(DtlsIdentity::new(certificate.to_der()?, key.to_pkcs8()?))
}
