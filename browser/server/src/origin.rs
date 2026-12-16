//! Website origins allowed to use a redirected device.

use std::fmt;
use std::str::FromStr;

/// A website origin (`http` or `https` scheme, host, and port), or `*` for every origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AllowedOrigin {
    Any,
    Origin(String),
}

impl FromStr for AllowedOrigin {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "*" {
            return Ok(Self::Any);
        }
        normalize(value).map(Self::Origin).ok_or_else(|| {
            format!("`{value}` is not an origin such as https://example.com or https://example.com:8443, or `*`")
        })
    }
}

impl fmt::Display for AllowedOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => f.write_str("*"),
            Self::Origin(origin) => f.write_str(origin),
        }
    }
}

/// The origins allowed to use one device; empty denies every origin.
#[derive(Clone, Debug, Default)]
pub struct OriginPolicy(Vec<AllowedOrigin>);

impl OriginPolicy {
    pub fn new(origins: Vec<AllowedOrigin>) -> Self {
        Self(origins)
    }

    /// A policy that allows every origin.
    pub fn any() -> Self {
        Self(vec![AllowedOrigin::Any])
    }

    /// Whether any origin may use the device.
    pub fn is_enabled(&self) -> bool {
        !self.0.is_empty()
    }

    /// Whether `origin`, as CEF reports a requesting origin (for example `https://example.com/`), may use the device.
    pub fn allows(&self, origin: &str) -> bool {
        let Some(origin) = normalize(origin) else {
            return false;
        };
        self.0.iter().any(|allowed| match allowed {
            AllowedOrigin::Any => true,
            AllowedOrigin::Origin(allowed) => *allowed == origin,
        })
    }
}

/// Returns `scheme://host[:port]` in lowercase, without a default port or a trailing slash,
/// or `None` unless `value` is an `http` or `https` origin.
fn normalize(value: &str) -> Option<String> {
    let value = value.strip_suffix('/').unwrap_or(value);
    let (scheme, authority) = value.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    if authority.is_empty() || authority.contains(['/', '?', '#', '@', '\\']) || authority.contains(char::is_whitespace)
    {
        return None;
    }
    // An IPv6 address is bracketed and contains colons itself.
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (address, after) = rest.split_once(']')?;
        let port = if after.is_empty() {
            None
        } else {
            Some(after.strip_prefix(':')?)
        };
        (format!("[{address}]"), port)
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host.to_owned(), Some(port)),
            None => (authority.to_owned(), None),
        }
    };
    if host.is_empty() || host == "[]" {
        return None;
    }
    let host = host.to_ascii_lowercase();
    let Some(port) = port else {
        return Some(format!("{scheme}://{host}"));
    };
    let port: u16 = port.parse().ok().filter(|port| *port != 0)?;
    if port == default_port {
        Some(format!("{scheme}://{host}"))
    } else {
        Some(format!("{scheme}://{host}:{port}"))
    }
}
