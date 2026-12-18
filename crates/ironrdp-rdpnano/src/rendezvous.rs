//! HTTP side of the rendezvous link: the request to `clientRendezvousLocation` and the WebSocket upgrade to the
//! gateway it returns.
//!
//! This module builds header lists and names the response fields; it sends nothing and parses no JSON.
//! The 6-byte handshake that opens the link once the WebSocket is up is
//! [`RendezvousOpen`](crate::signaling::RendezvousOpen).
//! See [`PROTOCOL.md`] for the evidence.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#rendezvous-link

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use base64::Engine as _;

/// Method of the rendezvous request: the request has no body.
pub const REQUEST_METHOD: &str = "GET";

/// User agent the client presents, in both `User-Agent` and `X-MS-User-Agent`.
pub const USER_AGENT: &str = "rdpnanotransport.dll/1.2.3.4 (generic 0.0.0.0)";

/// Value of `X-MS-Rendezvous-Side` on the client.
pub const RENDEZVOUS_SIDE_CLIENT: &str = "client";

/// Value of `RDG-Auth-Scheme` on the WebSocket upgrade.
pub const GATEWAY_AUTH_SCHEME: &str = "CONNID";

/// Prefix of the activity hint, followed by the `HostPoolId` property.
pub const ACTIVITY_HINT_PREFIX: &str = "ms-wvd-hp:";

/// `Connection` header name.
pub const CONNECTION_HEADER: &str = "Connection";
/// `Accept` header name.
pub const ACCEPT_HEADER: &str = "Accept";
/// `User-Agent` header name.
pub const USER_AGENT_HEADER: &str = "User-Agent";
/// `X-MS-User-Agent` header name.
pub const MS_USER_AGENT_HEADER: &str = "X-MS-User-Agent";
/// `X-MS-Correlation-Id` header name.
pub const CORRELATION_ID_HEADER: &str = "X-MS-Correlation-Id";
/// `X-MS-Rendezvous-Side` header name.
pub const RENDEZVOUS_SIDE_HEADER: &str = "X-MS-Rendezvous-Side";
/// `Authorization` header name.
pub const AUTHORIZATION_HEADER: &str = "Authorization";
/// `Cookie` header name.
pub const COOKIE_HEADER: &str = "Cookie";
/// `RDG-Auth-Scheme` header name.
pub const GATEWAY_AUTH_SCHEME_HEADER: &str = "RDG-Auth-Scheme";
/// `RDmiGatewayToken` header name.
pub const GATEWAY_TOKEN_HEADER: &str = "RDmiGatewayToken";
/// `RDG-Connection-Id` header name.
pub const CONNECTION_ID_HEADER: &str = "RDG-Connection-Id";
/// `ms-wvd-activity-hint` header name.
pub const ACTIVITY_HINT_HEADER: &str = "ms-wvd-activity-hint";

/// Builds the activity hint from the `HostPoolId` property.
pub fn activity_hint(host_pool_id: &str) -> String {
    format!("{ACTIVITY_HINT_PREFIX}{host_pool_id}")
}

/// Value of `X-MS-Correlation-Id`: the 16 bytes of the activity ID, base64-encoded.
///
/// UNTESTED: the standard alphabet with padding is assumed; no capture confirmed it.
pub fn correlation_id(activity_id: &[u8; 16]) -> String {
    base64::engine::general_purpose::STANDARD.encode(activity_id)
}

/// Inputs of the rendezvous request.
#[derive(Clone, PartialEq, Eq)]
pub struct RendezvousRequest<'a> {
    /// The bearer token (`Rendezvous.AadIdAuthToken`): the orchestration bearer token, without its `ADAL-OOB=` prefix.
    pub token: &'a str,
    /// `Dct.ActivityId`.
    pub activity_id: [u8; 16],
}

impl core::fmt::Debug for RendezvousRequest<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RendezvousRequest")
            .field("token", &"<redacted>")
            .field("activity_id", &self.activity_id)
            .finish()
    }
}

impl RendezvousRequest<'_> {
    /// Headers of the [`REQUEST_METHOD`] request, `Host` excepted.
    ///
    /// UNTESTED: `HTTPDownload` also sets `User-Agent: libnano`; whether the caller's value replaces it or both are
    /// sent was not determined, and this list carries the caller's value only.
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        alloc::vec![
            (CONNECTION_HEADER, String::from("keep-alive")),
            (ACCEPT_HEADER, String::from("*/*")),
            (USER_AGENT_HEADER, String::from(USER_AGENT)),
            (MS_USER_AGENT_HEADER, String::from(USER_AGENT)),
            (CORRELATION_ID_HEADER, correlation_id(&self.activity_id)),
            (RENDEZVOUS_SIDE_HEADER, String::from(RENDEZVOUS_SIDE_CLIENT)),
            (AUTHORIZATION_HEADER, format!("Bearer {}", self.token)),
        ]
    }
}

/// Fields of the rendezvous response the WebSocket upgrade needs.
#[derive(Clone, PartialEq, Eq)]
pub struct RendezvousGrant {
    /// `gatewayLocation`: the WebSocket URL.
    pub gateway_location: String,
    /// `gatewayLoadBalancerToken`.
    pub gateway_load_balancer_token: String,
    /// `gatewayConnectionToken`.
    pub gateway_connection_token: String,
    /// `connectionId`.
    pub connection_id: String,
}

impl core::fmt::Debug for RendezvousGrant {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RendezvousGrant")
            .field("gateway_location", &self.gateway_location)
            .field("gateway_load_balancer_token", &"<redacted>")
            .field("gateway_connection_token", &"<redacted>")
            .field("connection_id", &self.connection_id)
            .finish()
    }
}

impl RendezvousGrant {
    /// Headers the client adds to the WebSocket upgrade to [`Self::gateway_location`], beside the RFC 6455 ones.
    pub fn websocket_headers(&self, activity_id: &[u8; 16], activity_hint: &str) -> Vec<(&'static str, String)> {
        alloc::vec![
            (USER_AGENT_HEADER, String::from(USER_AGENT)),
            (MS_USER_AGENT_HEADER, String::from(USER_AGENT)),
            (COOKIE_HEADER, self.gateway_load_balancer_token.clone()),
            (CORRELATION_ID_HEADER, correlation_id(activity_id)),
            (GATEWAY_AUTH_SCHEME_HEADER, String::from(GATEWAY_AUTH_SCHEME)),
            (GATEWAY_TOKEN_HEADER, self.gateway_connection_token.clone()),
            (CONNECTION_ID_HEADER, self.connection_id.clone()),
            (ACTIVITY_HINT_HEADER, String::from(activity_hint)),
            (RENDEZVOUS_SIDE_HEADER, String::from(RENDEZVOUS_SIDE_CLIENT)),
        ]
    }
}
