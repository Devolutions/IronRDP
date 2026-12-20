//! DirectStream fields of the AVD connection orchestration exchange.
//!
//! The client advertises DirectStream inside the protocol configuration it posts to the AVD orchestration endpoint,
//! and the service answers with the selected transport inside `protocolConfigResponseAsJson` plus a top-level
//! `directStreamClientSettings` object.
//! The field names, JSON types, and selection rules follow the Windows App 2.0.1747.0 client, as `PROTOCOL.md` records them.

use core::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value};

use crate::pin::{CertificatePin, PinError};

/// Name of the DirectStream entry in the `TransportCapabilities` object of the protocol configuration.
pub const TRANSPORT_NAME: &str = "DirectStream";

/// DirectStream protocol version the Windows App client advertises, and the lowest it accepts.
pub const PROTOCOL_VERSION: u32 = 3;

/// Lowest negotiated DirectStream protocol version at which DTLS certificate pinning applies.
pub const PINNING_MIN_PROTOCOL_VERSION: u32 = 3;

/// Top-level orchestration request field that announces DirectStream support.
pub const DIRECT_STREAM_VERSION_FIELD: &str = "directStreamVersion";

/// Value of [`DIRECT_STREAM_VERSION_FIELD`] when no `DirectStreamVersion` registry override is set.
pub const DEFAULT_DIRECT_STREAM_VERSION: u32 = 1;

/// Top-level orchestration response field that carries the service's protocol configuration as a JSON string.
pub const PROTOCOL_CONFIG_RESPONSE_FIELD: &str = "protocolConfigResponseAsJson";

/// Top-level orchestration response field that carries [`ClientSettings`].
pub const CLIENT_SETTINGS_FIELD: &str = "directStreamClientSettings";

/// Skip-legacy-protocol version the client assumes when the service selects DirectStream 2 or later without naming one.
const DEFAULT_SKIP_LEGACY_PROTOCOL_VERSION: u32 = 2;

/// Error raised while building or reading the DirectStream orchestration fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrchestrationError {
    /// A JSON value that must be an object is not one.
    NotAnObject(&'static str),
    /// The protocol configuration response is not valid JSON.
    InvalidJson,
    /// The service selected DirectStream without a target identifier.
    MissingTargetId,
    /// Pinning is in effect and the service sent no `serverCertificate`.
    MissingServerCertificate,
    /// The `serverCertificate` value is not a usable pin.
    InvalidServerCertificate(PinError),
}

impl fmt::Display for OrchestrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnObject(what) => write!(f, "{what} is not a JSON object"),
            Self::InvalidJson => f.write_str("protocol configuration response is not valid JSON"),
            Self::MissingTargetId => f.write_str("DirectStream was selected without a target identifier"),
            Self::MissingServerCertificate => f.write_str("DTLS pinning is in effect but serverCertificate is missing"),
            Self::InvalidServerCertificate(error) => write!(f, "invalid serverCertificate: {error}"),
        }
    }
}

impl core::error::Error for OrchestrationError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::InvalidServerCertificate(error) => Some(error),
            _ => None,
        }
    }
}

/// The `TransportCapabilities.DirectStream` object a client puts in its protocol configuration request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCapabilities {
    /// `ProtocolVersion`: the highest DirectStream version the client speaks.
    pub protocol_version: u32,
    /// `ProtocolVersionMin`: the lowest version the client accepts, omitted when zero.
    pub protocol_version_min: u32,
    /// `clientCertificate`: the DER certificate of the client's DTLS identity, sent Base64-encoded.
    ///
    /// The session host pins the DTLS handshake to this certificate.
    /// The Windows App client sends it whenever pinning is enabled, and aborts orchestration when it cannot.
    pub client_certificate: Option<Vec<u8>>,
}

impl ClientCapabilities {
    /// Capabilities matching the Windows App client: version 3, minimum 3, and the given DTLS certificate.
    pub fn new(client_certificate: Option<Vec<u8>>) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            protocol_version_min: PROTOCOL_VERSION,
            client_certificate,
        }
    }

    /// Encodes the capabilities as the JSON object placed under `TransportCapabilities.DirectStream`.
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("ProtocolVersion".to_owned(), Value::from(self.protocol_version));
        if self.protocol_version_min != 0 {
            object.insert("ProtocolVersionMin".to_owned(), Value::from(self.protocol_version_min));
        }
        if let Some(certificate) = &self.client_certificate {
            object.insert(
                "clientCertificate".to_owned(),
                Value::from(STANDARD.encode(certificate)),
            );
        }
        Value::Object(object)
    }

    /// Adds these capabilities to a protocol configuration request, creating `TransportCapabilities` if needed.
    pub fn add_to_protocol_config(&self, protocol_config: &mut Value) -> Result<(), OrchestrationError> {
        let config = protocol_config
            .as_object_mut()
            .ok_or(OrchestrationError::NotAnObject("protocol configuration"))?;
        let transports = config
            .entry("TransportCapabilities")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .ok_or(OrchestrationError::NotAnObject("TransportCapabilities"))?;
        transports.insert(TRANSPORT_NAME.to_owned(), self.to_json());
        Ok(())
    }
}

/// The `TransportCapabilities.DirectStream` object of the service's protocol configuration response.
///
/// A field with an unexpected JSON type is ignored and keeps its default, as the Windows App parser does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerCapabilities {
    /// `ProtocolVersion`: the negotiated DirectStream version; zero leaves DirectStream disabled.
    pub protocol_version: u32,
    /// `SkipLegacyProtocol`: the skip-legacy-protocol version, zero when absent.
    pub skip_legacy_protocol: u32,
    /// `TargetId`: the identifier of the session host's DirectStream endpoint.
    pub target_id: Option<String>,
    /// `EnableDirectStreamCapabilitiesCheck`.
    pub capabilities_check: bool,
    /// `EnableDirectStreamIncrementalMonitorUpdates`.
    pub incremental_monitor_updates: bool,
    /// `EnableClipboardDVC`: nonzero when the clipboard runs over its dynamic channel.
    pub enable_clipboard_dvc: u32,
    /// `EnableRdpDrDVC`: nonzero when device redirection runs over its dynamic channel.
    pub enable_rdpdr_dvc: u32,
    /// `serverCertificate`: the Base64 DER certificate the session host presents in the DTLS handshake.
    pub server_certificate: Option<String>,
}

impl ServerCapabilities {
    /// Reads the DirectStream entry of a decoded protocol configuration response.
    ///
    /// Returns `None` when the response selects another transport.
    pub fn from_protocol_config_response(response: &Value) -> Result<Option<Self>, OrchestrationError> {
        let response = response
            .as_object()
            .ok_or(OrchestrationError::NotAnObject("protocol configuration response"))?;
        let Some(transports) = response.get("TransportCapabilities") else {
            return Ok(None);
        };
        let transports = transports
            .as_object()
            .ok_or(OrchestrationError::NotAnObject("TransportCapabilities"))?;
        let Some(direct_stream) = transports.get(TRANSPORT_NAME) else {
            return Ok(None);
        };
        let direct_stream = direct_stream
            .as_object()
            .ok_or(OrchestrationError::NotAnObject("TransportCapabilities.DirectStream"))?;

        Ok(Some(Self {
            protocol_version: read_u32(direct_stream, "ProtocolVersion"),
            skip_legacy_protocol: read_u32(direct_stream, "SkipLegacyProtocol"),
            target_id: read_string(direct_stream, "TargetId"),
            capabilities_check: read_bool(direct_stream, "EnableDirectStreamCapabilitiesCheck"),
            incremental_monitor_updates: read_bool(direct_stream, "EnableDirectStreamIncrementalMonitorUpdates"),
            enable_clipboard_dvc: read_u32(direct_stream, "EnableClipboardDVC"),
            enable_rdpdr_dvc: read_u32(direct_stream, "EnableRdpDrDVC"),
            server_certificate: read_string(direct_stream, "serverCertificate"),
        }))
    }

    /// Reads the DirectStream entry from the `protocolConfigResponseAsJson` string of an orchestration response.
    pub fn from_protocol_config_response_str(response: &str) -> Result<Option<Self>, OrchestrationError> {
        let response: Value = serde_json::from_str(response).map_err(|_| OrchestrationError::InvalidJson)?;
        Self::from_protocol_config_response(&response)
    }

    /// The skip-legacy-protocol version the client applies, or `None` below DirectStream version 2.
    ///
    /// A missing or zero `SkipLegacyProtocol` counts as version 2.
    pub fn skip_legacy_protocol_version(&self) -> Option<u32> {
        if self.protocol_version < 2 {
            return None;
        }
        Some(if self.skip_legacy_protocol == 0 {
            DEFAULT_SKIP_LEGACY_PROTOCOL_VERSION
        } else {
            self.skip_legacy_protocol
        })
    }
}

/// The top-level `directStreamClientSettings` object of an orchestration response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientSettings {
    /// `clientMRI`: the client's identity in the calling service, passed to the IC3 login.
    pub client_mri: Option<String>,
    /// `avdProperties`: an opaque JSON string the client forwards when it starts the session.
    pub avd_properties: Option<String>,
    /// `ic3Ring`: the calling service ring, used when no registry override exists.
    pub ic3_ring: Option<String>,
}

impl ClientSettings {
    /// Reads the `directStreamClientSettings` object; fields with an unexpected JSON type are ignored.
    pub fn from_json(settings: &Value) -> Result<Self, OrchestrationError> {
        let settings = settings
            .as_object()
            .ok_or(OrchestrationError::NotAnObject(CLIENT_SETTINGS_FIELD))?;
        Ok(Self {
            client_mri: read_string(settings, "clientMRI"),
            avd_properties: read_string(settings, "avdProperties"),
            ic3_ring: read_string(settings, "ic3Ring"),
        })
    }
}

/// DirectStream connection parameters once the service selected DirectStream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectStreamParameters {
    /// Negotiated DirectStream protocol version.
    pub protocol_version: u32,
    /// Session host endpoint to start the session with.
    pub target_id: String,
    /// Client identity for the IC3 login.
    pub client_mri: Option<String>,
    /// Opaque properties forwarded with the session start.
    pub avd_properties: Option<String>,
    /// Calling service ring from the service configuration.
    pub ic3_ring: Option<String>,
    /// Certificate the session host must present in the DTLS handshake, when pinning is in effect.
    pub peer_certificate: Option<CertificatePin>,
    /// Whether the clipboard uses its dynamic channel.
    pub clipboard_dvc: bool,
    /// Whether device redirection uses its dynamic channel.
    pub rdpdr_dvc: bool,
    /// Whether the DirectStream capabilities check is enabled.
    pub capabilities_check: bool,
    /// Whether incremental monitor layout updates are enabled.
    pub incremental_monitor_updates: bool,
}

/// Applies the Windows App selection rules to the service's DirectStream answer.
///
/// `pinning_requested` is true when the client advertised a `clientCertificate`.
/// Returns `None` when the negotiated version is zero, which leaves DirectStream disabled.
/// Pinning is in effect only when requested and the negotiated version is at least [`PINNING_MIN_PROTOCOL_VERSION`];
/// then a missing or unusable `serverCertificate` aborts the connection, because the session must be end-to-end encrypted.
pub fn negotiate(
    server: &ServerCapabilities,
    settings: &ClientSettings,
    pinning_requested: bool,
) -> Result<Option<DirectStreamParameters>, OrchestrationError> {
    if server.protocol_version == 0 {
        return Ok(None);
    }

    let pinning_in_effect = pinning_requested && PINNING_MIN_PROTOCOL_VERSION <= server.protocol_version;
    let peer_certificate = if pinning_in_effect {
        let encoded = server
            .server_certificate
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or(OrchestrationError::MissingServerCertificate)?;
        Some(CertificatePin::from_base64(encoded).map_err(OrchestrationError::InvalidServerCertificate)?)
    } else {
        None
    };

    let target_id = server
        .target_id
        .clone()
        .filter(|s| !s.is_empty())
        .ok_or(OrchestrationError::MissingTargetId)?;

    Ok(Some(DirectStreamParameters {
        protocol_version: server.protocol_version,
        target_id,
        client_mri: settings.client_mri.clone(),
        avd_properties: settings.avd_properties.clone().filter(|s| !s.is_empty()),
        ic3_ring: settings.ic3_ring.clone(),
        peer_certificate,
        clipboard_dvc: server.enable_clipboard_dvc != 0,
        rdpdr_dvc: server.enable_rdpdr_dvc != 0,
        capabilities_check: server.capabilities_check,
        incremental_monitor_updates: server.incremental_monitor_updates,
    }))
}

fn read_u32(object: &Map<String, Value>, key: &str) -> u32 {
    object
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0)
}

fn read_bool(object: &Map<String, Value>, key: &str) -> bool {
    object.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn read_string(object: &Map<String, Value>, key: &str) -> Option<String> {
    object.get(key).and_then(Value::as_str).map(str::to_owned)
}
