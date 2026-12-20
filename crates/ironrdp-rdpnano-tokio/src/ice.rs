//! ICE session descriptions exchanged over the `CONCTRL` channel, and their translation to SDP candidate attributes.
//!
//! The Windows App client writes the session description as pretty-printed JSON whose every value is a string,
//! including numbers, enumerations and booleans, and whose candidate list is an object keyed by `count`, `"0"`, `"1"`
//! and so on.
//! The client is the ICE-controlled agent; the session host controls.
//! [`IceSessionDescription::to_sdp_candidates`] and [`IceCandidate::from_sdp`] translate candidates to and from the
//! SDP attribute values of `ironrdp-rdpeudp-tokio`'s ICE agent.

use core::fmt;
use core::net::{IpAddr, SocketAddr};

use serde_json::{Map, Value};

/// Version of the session description.
pub const SESSION_DESCRIPTION_VERSION: u32 = 1;

/// Candidate type (`ICE::Candidate::Type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateType {
    Host,
    ServerReflexive,
    PeerReflexive,
    Relayed,
    Manual,
    /// Any other value, kept raw.
    Other(u32),
}

impl CandidateType {
    fn from_u32(value: u32) -> Self {
        match value {
            0 => Self::Host,
            1 => Self::ServerReflexive,
            2 => Self::PeerReflexive,
            3 => Self::Relayed,
            4 => Self::Manual,
            other => Self::Other(other),
        }
    }

    fn to_u32(self) -> u32 {
        match self {
            Self::Host => 0,
            Self::ServerReflexive => 1,
            Self::PeerReflexive => 2,
            Self::Relayed => 3,
            Self::Manual => 4,
            Self::Other(other) => other,
        }
    }

    fn sdp_name(self) -> Option<&'static str> {
        match self {
            Self::Host => Some("host"),
            Self::ServerReflexive => Some("srflx"),
            Self::PeerReflexive => Some("prflx"),
            Self::Relayed => Some("relay"),
            Self::Manual | Self::Other(_) => None,
        }
    }
}

/// Address classification (`SocketAddress::Type`).
pub mod address_type {
    pub const UNICAST: u32 = 0;
    pub const MULTICAST: u32 = 1;
    pub const LOOPBACK: u32 = 2;
    pub const PRIVATE: u32 = 3;
    pub const LINK_LOCAL: u32 = 4;
    pub const SITE_LOCAL: u32 = 5;
    pub const IPV4_MAPPED_IPV6: u32 = 6;
    pub const IPV4_COMPATIBLE_IPV6: u32 = 7;
    pub const UNSPECIFIED_IPV6: u32 = 8;
    pub const INVALID: u32 = 9;
}

/// One candidate of a session description.
///
/// Addresses use the numeric `ip:port` form (`[ip]:port` for IPv6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceCandidate {
    pub transport_address: String,
    pub base_address: String,
    pub nat_address: Option<String>,
    /// Address of the STUN or TURN server the candidate came from.
    ///
    /// UNTESTED: the value the client writes for a host candidate was not recovered; IronRDP writes the empty string.
    pub server_address: String,
    pub ipv6: bool,
    pub kind: CandidateType,
    /// One of the [`address_type`] values.
    pub address_type: u32,
    pub priority: u32,
    pub foundation: u32,
    pub transport: String,
    pub tunnel_transport: Option<String>,
    /// Relay standard of a relayed candidate; which value means RFC 8656 and which MS-TURN was not recovered.
    pub relay_standard: Option<u32>,
}

impl IceCandidate {
    /// Translates an SDP candidate attribute value (`candidate:...`, with or without the `a=` prefix).
    ///
    /// Only UDP candidates of component 1 translate.
    pub fn from_sdp(attribute: &str) -> Option<Self> {
        let attribute = attribute.strip_prefix("a=").unwrap_or(attribute);
        let attribute = attribute.strip_prefix("candidate:").unwrap_or(attribute);
        let fields: Vec<&str> = attribute.split_whitespace().collect();
        let [
            foundation,
            component,
            transport,
            priority,
            address,
            port,
            "typ",
            kind,
            rest @ ..,
        ] = fields.as_slice()
        else {
            return None;
        };
        if *component != "1" || !transport.eq_ignore_ascii_case("udp") {
            return None;
        }
        let ip: IpAddr = address.parse().ok()?;
        let transport_address = SocketAddr::new(ip, port.parse().ok()?);
        let kind = match *kind {
            "host" => CandidateType::Host,
            "srflx" => CandidateType::ServerReflexive,
            "prflx" => CandidateType::PeerReflexive,
            "relay" => CandidateType::Relayed,
            _ => return None,
        };
        let related = match rest {
            ["raddr", raddr, "rport", rport, ..] => Some(SocketAddr::new(raddr.parse().ok()?, rport.parse().ok()?)),
            _ => None,
        };
        Some(Self {
            transport_address: transport_address.to_string(),
            base_address: related.unwrap_or(transport_address).to_string(),
            nat_address: None,
            server_address: String::new(),
            ipv6: ip.is_ipv6(),
            kind,
            address_type: classify(ip),
            priority: priority.parse().ok()?,
            // The client's foundations are numbers; a non-numeric SDP foundation is hashed into one.
            foundation: foundation.parse().unwrap_or_else(|_| fnv1a(foundation)),
            transport: "udp".to_owned(),
            tunnel_transport: None,
            relay_standard: None,
        })
    }

    /// Translates to an SDP candidate attribute value, without the `a=` prefix.
    pub fn to_sdp(&self) -> Option<String> {
        if !self.transport.eq_ignore_ascii_case("udp") {
            return None;
        }
        let kind = self.kind.sdp_name()?;
        let address: SocketAddr = self.transport_address.parse().ok()?;
        let mut sdp = format!(
            "candidate:{} 1 udp {} {} {} typ {kind}",
            self.foundation,
            self.priority,
            address.ip(),
            address.port()
        );
        if self.kind != CandidateType::Host
            && let Ok(base) = self.base_address.parse::<SocketAddr>()
        {
            sdp.push_str(&format!(" raddr {} rport {}", base.ip(), base.port()));
        }
        Some(sdp)
    }

    fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("transportAddress".to_owned(), self.transport_address.clone().into());
        object.insert("baseAddress".to_owned(), self.base_address.clone().into());
        if let Some(nat) = &self.nat_address {
            object.insert("natAddress".to_owned(), nat.clone().into());
        }
        object.insert("serverAddress".to_owned(), self.server_address.clone().into());
        object.insert("ipv6".to_owned(), if self.ipv6 { "1" } else { "0" }.into());
        object.insert("type".to_owned(), self.kind.to_u32().to_string().into());
        object.insert("addressType".to_owned(), self.address_type.to_string().into());
        object.insert("priority".to_owned(), self.priority.to_string().into());
        object.insert("foundation".to_owned(), self.foundation.to_string().into());
        object.insert("transport".to_owned(), self.transport.clone().into());
        if let Some(tunnel) = self
            .tunnel_transport
            .as_ref()
            .filter(|tunnel| **tunnel != self.transport)
        {
            object.insert("tunnelTransport".to_owned(), tunnel.clone().into());
        }
        if self.kind == CandidateType::Relayed
            && let Some(standard) = self.relay_standard
        {
            object.insert("relayStandard".to_owned(), standard.to_string().into());
        }
        Value::Object(object)
    }

    fn from_json(value: &Value) -> Result<Self, SessionDescriptionError> {
        let transport = optional_string(value, "transport")?.unwrap_or_else(|| "udp".to_owned());
        Ok(Self {
            transport_address: required_string(value, "transportAddress")?,
            base_address: required_string(value, "baseAddress")?,
            nat_address: optional_string(value, "natAddress")?,
            server_address: optional_string(value, "serverAddress")?.unwrap_or_default(),
            ipv6: optional_number(value, "ipv6")?.is_some_and(|flag| flag != 0),
            kind: CandidateType::from_u32(required_number(value, "type")?),
            address_type: optional_number(value, "addressType")?.unwrap_or(address_type::UNICAST),
            priority: required_number(value, "priority")?,
            foundation: required_number(value, "foundation")?,
            tunnel_transport: optional_string(value, "tunnelTransport")?,
            relay_standard: optional_number(value, "relayStandard")?,
            transport,
        })
    }
}

/// Session description (`IceInitialCandidates`), the payload of sideband ICE message type 0.
#[derive(Clone, PartialEq, Eq)]
pub struct IceSessionDescription {
    /// ICE username fragment.
    pub username: String,
    /// ICE password.
    pub password: String,
    pub pacing_ms: Option<u32>,
    pub stun_timeout_ms: Option<u32>,
    pub stun_retry_count: Option<u32>,
    /// INVARIANT: not empty in a valid description.
    pub candidates: Vec<IceCandidate>,
}

impl fmt::Debug for IceSessionDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IceSessionDescription")
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .field("candidates", &self.candidates)
            .finish_non_exhaustive()
    }
}

/// Reason a session description is invalid.
#[derive(Debug)]
pub enum SessionDescriptionError {
    Json(serde_json::Error),
    /// A field is missing or has the wrong type.
    Field(&'static str),
    UnsupportedVersion(u32),
    /// The username or the password is empty.
    MissingCredentials,
    NoCandidates,
}

impl fmt::Display for SessionDescriptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(_) => write!(f, "session description is not JSON"),
            Self::Field(field) => write!(f, "session description field `{field}` is missing or invalid"),
            Self::UnsupportedVersion(version) => write!(f, "unsupported session description version {version}"),
            Self::MissingCredentials => write!(f, "session description has no ICE credentials"),
            Self::NoCandidates => write!(f, "session description has no candidates"),
        }
    }
}

impl core::error::Error for SessionDescriptionError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

impl IceSessionDescription {
    /// Parses the JSON body of an ICE info PDU; values may be strings or numbers.
    pub fn from_json(json: &[u8]) -> Result<Self, SessionDescriptionError> {
        let value: Value = serde_json::from_slice(json).map_err(SessionDescriptionError::Json)?;
        let version = required_number(&value, "Version")?;
        if version != SESSION_DESCRIPTION_VERSION {
            return Err(SessionDescriptionError::UnsupportedVersion(version));
        }
        let username = required_string(&value, "Username")?;
        let password = required_string(&value, "Password")?;
        if username.is_empty() || password.is_empty() {
            return Err(SessionDescriptionError::MissingCredentials);
        }
        let list = value.get("Candidates").ok_or(SessionDescriptionError::NoCandidates)?;
        let count = required_number(list, "count")?;
        let candidates = (0..count)
            .map(|index| {
                let candidate = list
                    .get(index.to_string())
                    .ok_or(SessionDescriptionError::Field("Candidates"))?;
                IceCandidate::from_json(candidate)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if candidates.is_empty() {
            return Err(SessionDescriptionError::NoCandidates);
        }
        Ok(Self {
            username,
            password,
            pacing_ms: optional_number(&value, "PacingMs")?,
            stun_timeout_ms: optional_number(&value, "StunTimeoutMs")?,
            stun_retry_count: optional_number(&value, "StunRetryCount")?,
            candidates,
        })
    }

    /// Writes the description the way the client does: every value a string, pretty-printed.
    pub fn to_json(&self) -> Vec<u8> {
        let mut list = Map::new();
        list.insert("count".to_owned(), self.candidates.len().to_string().into());
        for (index, candidate) in self.candidates.iter().enumerate() {
            list.insert(index.to_string(), candidate.to_json());
        }
        let mut object = Map::new();
        object.insert("Version".to_owned(), SESSION_DESCRIPTION_VERSION.to_string().into());
        object.insert("Username".to_owned(), self.username.clone().into());
        object.insert("Password".to_owned(), self.password.clone().into());
        for (key, value) in [
            ("PacingMs", self.pacing_ms),
            ("StunTimeoutMs", self.stun_timeout_ms),
            ("StunRetryCount", self.stun_retry_count),
        ] {
            if let Some(value) = value {
                object.insert(key.to_owned(), value.to_string().into());
            }
        }
        object.insert("Candidates".to_owned(), Value::Object(list));
        serde_json::to_vec_pretty(&Value::Object(object)).unwrap_or_default()
    }

    /// SDP attribute values of the candidates that translate.
    pub fn to_sdp_candidates(&self) -> Vec<String> {
        self.candidates.iter().filter_map(IceCandidate::to_sdp).collect()
    }
}

/// STUN or TURN server of the `iceServersConfig` orchestration field.
#[derive(Clone, PartialEq, Eq)]
pub struct IceServer {
    /// `host:port`.
    pub address: String,
    /// TURN credentials; `None` for a STUN server.
    pub credentials: Option<(String, String)>,
    pub realm: Option<String>,
}

impl fmt::Debug for IceServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IceServer")
            .field("address", &self.address)
            .field("turn", &self.credentials.is_some())
            .finish_non_exhaustive()
    }
}

impl IceServer {
    /// URL for `ironrdp-rdpeudp-tokio`'s ICE agent.
    pub fn url(&self) -> String {
        match self.credentials {
            Some(_) => format!("turn:{}?transport=udp", self.address),
            None => format!("stun:{}", self.address),
        }
    }
}

/// Parses `iceServersConfig`: `turnServers` and `stunServers` arrays of `{"url": {"host", "port"}, ...}`.
///
/// A TURN server is kept only with a host, a username and a password, as the client does.
pub fn parse_ice_servers(config: &Value) -> Vec<IceServer> {
    let address = |entry: &Value| -> Option<String> {
        let url = entry.get("url")?;
        let host = url.get("host")?.as_str().filter(|host| !host.is_empty())?;
        let port = number(url.get("port")?)?;
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        Some(format!("{host}:{port}"))
    };
    let entries = |key: &str| config.get(key).and_then(Value::as_array).cloned().unwrap_or_default();

    let mut servers = Vec::new();
    for entry in entries("turnServers") {
        let username = entry.get("username").and_then(Value::as_str).unwrap_or_default();
        let password = entry.get("password").and_then(Value::as_str).unwrap_or_default();
        if let Some(address) = address(&entry)
            && !username.is_empty()
            && !password.is_empty()
        {
            servers.push(IceServer {
                address,
                credentials: Some((username.to_owned(), password.to_owned())),
                realm: entry.get("realm").and_then(Value::as_str).map(str::to_owned),
            });
        }
    }
    for entry in entries("stunServers") {
        if let Some(address) = address(&entry) {
            servers.push(IceServer {
                address,
                credentials: None,
                realm: None,
            });
        }
    }
    servers
}

/// Classifies an address like the client's `SocketAddress::GetAddressType`.
///
/// UNTESTED: the classifier's exact ranges were not recovered; the common private, loopback and link-local ranges
/// are assumed.
fn classify(ip: IpAddr) -> u32 {
    match ip {
        IpAddr::V4(ip) if ip.is_loopback() => address_type::LOOPBACK,
        IpAddr::V4(ip) if ip.is_private() => address_type::PRIVATE,
        IpAddr::V4(ip) if ip.is_link_local() => address_type::LINK_LOCAL,
        IpAddr::V4(ip) if ip.is_multicast() => address_type::MULTICAST,
        IpAddr::V6(ip) if ip.is_loopback() => address_type::LOOPBACK,
        IpAddr::V6(ip) if ip.is_unspecified() => address_type::UNSPECIFIED_IPV6,
        IpAddr::V6(ip) if ip.is_multicast() => address_type::MULTICAST,
        IpAddr::V6(ip) if ip.is_unicast_link_local() => address_type::LINK_LOCAL,
        IpAddr::V6(ip) if ip.to_ipv4_mapped().is_some() => address_type::IPV4_MAPPED_IPV6,
        _ => address_type::UNICAST,
    }
}

fn fnv1a(text: &str) -> u32 {
    text.bytes().fold(0x811C_9DC5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

fn number(value: &Value) -> Option<u32> {
    match value {
        Value::String(text) => text.parse().ok(),
        Value::Number(number) => number.as_u64().and_then(|number| u32::try_from(number).ok()),
        Value::Bool(flag) => Some(u32::from(*flag)),
        _ => None,
    }
}

fn required_number(value: &Value, key: &'static str) -> Result<u32, SessionDescriptionError> {
    optional_number(value, key)?.ok_or(SessionDescriptionError::Field(key))
}

fn optional_number(value: &Value, key: &'static str) -> Result<Option<u32>, SessionDescriptionError> {
    value
        .get(key)
        .map(|field| number(field).ok_or(SessionDescriptionError::Field(key)))
        .transpose()
}

fn required_string(value: &Value, key: &'static str) -> Result<String, SessionDescriptionError> {
    optional_string(value, key)?.ok_or(SessionDescriptionError::Field(key))
}

fn optional_string(value: &Value, key: &'static str) -> Result<Option<String>, SessionDescriptionError> {
    value
        .get(key)
        .map(|field| {
            field
                .as_str()
                .map(str::to_owned)
                .ok_or(SessionDescriptionError::Field(key))
        })
        .transpose()
}
