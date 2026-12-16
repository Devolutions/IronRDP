//! Nano transport negotiation during AVD orchestration.
//!
//! Off by default.
//! The `ironrdp_nano_transport:i:1` property makes the orchestration request advertise the
//! `NanoTransportStackPrototype` capability in the shape the Windows App client sends.
//! IronRDP cannot carry an AVD session over the Nano stack yet: the session starts over the gateway, exchanges ICE
//! session descriptions over `CONCTRL`, then opens an MS-RDPEMT tunnel over SMILES links beside the gateway.
//! The layers under the tunnel (`ironrdp_rdpnano::{smiles, raw_udp, side_stream, side_connection}`), the `CONCTRL`
//! messages (`ironrdp_rdpnano::conctrl`), the rendezvous headers (`ironrdp_rdpnano::rendezvous`), the side transport
//! driver (`ironrdp_rdpnano_tokio::side_transport`) and TLS with the tunnel over a stream
//! (`ironrdp_rdpeudp_tokio::stream_tunnel`) are implemented, and `crate::avd_nano_side` (the `nano-side` feature) opens
//! the tunnel when a session host appends its ICE description to the Initiate Multitransport Request (see
//! `crates/ironrdp-rdpnano/PROTOCOL.md`).
//! When the orchestration selects it anyway, the client repeats the orchestration without the Nano capability and
//! continues over the gateway, or fails when the server selects Nano again.
//!
//! The module is public only with the internal `__test` feature, for the shared integration tests.
#![cfg_attr(
    not(feature = "__test"),
    expect(unreachable_pub, reason = "the items are public for the shared integration tests")
)]

use ironrdp_propertyset::PropertySet;
use ironrdp_rdpnano::orchestration::{
    CLIENT_RENDEZVOUS_LOCATION_KEY, ICE_SERVERS_CONFIG_KEY, NANO_CAPABILITY_KEY, NanoServerCapability,
    PROTOCOL_CONFIG_RESPONSE_KEY, TRANSPORT_CAPABILITIES_KEY, TransportType,
};
use serde::de::{Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `.rdp` property enabling the Nano capability; experimental, like the side transport.
pub const NANO_TRANSPORT_PROPERTY: &str = "ironrdp_nano_transport";

/// Nano protocol version IronRDP advertises, the version its default capabilities already announce.
const NANO_PROTOCOL_VERSION: u32 = 1;

/// Nano negotiation settings of one orchestration.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NanoNegotiation {
    enabled: bool,
}

impl NanoNegotiation {
    pub(crate) fn from_properties(properties: &PropertySet) -> Self {
        // UNTESTED: the property is read like any other boolean `.rdp` property; no test checks this lookup.
        Self {
            enabled: properties.get::<bool>(NANO_TRANSPORT_PROPERTY).unwrap_or(false),
        }
    }

    /// Protocol configuration to send: `default` unchanged unless the option is on.
    pub(crate) fn protocol_config(self, default: &str) -> String {
        if self.enabled {
            or_unchanged(advertise_nano_capability(default), default, "advertised")
        } else {
            default.to_owned()
        }
    }

    /// Whether the orchestration must be repeated with [`fallback_config`].
    pub(crate) fn requires_fallback(self, response: &[u8]) -> bool {
        self.enabled && selected_transport(response) == Some(TransportType::NanoTransport)
    }
}

/// Protocol configuration of the repeated orchestration: `default` without the Nano capability, which the default
/// configuration announces too.
pub(crate) fn fallback_config(default: &str) -> String {
    or_unchanged(withdraw_nano_capability(default), default, "withdrawn")
}

/// `config`, or `default` with a warning when the configuration could not be changed.
fn or_unchanged(config: Option<String>, default: &str, change: &str) -> String {
    config.unwrap_or_else(|| {
        tracing::warn!(
            change,
            "The protocol configuration has no transport capabilities; the Nano capability is left as it was"
        );
        default.to_owned()
    })
}

/// Removes the Nano capability from a protocol configuration, so that the server cannot select the Nano stack.
///
/// Returns `None` when the configuration has no `TransportCapabilities` object.
pub fn withdraw_nano_capability(protocol_config: &str) -> Option<String> {
    with_transport_capabilities(protocol_config, |capabilities| {
        capabilities.remove(NANO_CAPABILITY_KEY);
    })
}

/// Replaces the Nano capability of a protocol configuration with the object the Windows App client sends.
///
/// Returns `None` when the configuration has no `TransportCapabilities` object.
pub fn advertise_nano_capability(protocol_config: &str) -> Option<String> {
    let capability = serde_json::to_value(AdvertisedNanoCapability {
        protocol_version: NANO_PROTOCOL_VERSION,
        protocol_version_min: None,
    })
    .ok()?;
    with_transport_capabilities(protocol_config, |capabilities| {
        capabilities.insert(NANO_CAPABILITY_KEY.to_owned(), capability);
    })
}

/// Parses a protocol configuration, lets `change` edit its `TransportCapabilities` object, and writes it back.
///
/// Returns `None` when the configuration is not JSON or has no `TransportCapabilities` object.
fn with_transport_capabilities(protocol_config: &str, change: impl FnOnce(&mut Map<String, Value>)) -> Option<String> {
    let mut config: Value = serde_json::from_str(protocol_config).ok()?;
    change(config.get_mut(TRANSPORT_CAPABILITIES_KEY)?.as_object_mut()?);
    serde_json::to_string(&config).ok()
}

/// `NanoTransportStackPrototype` object of the client's protocol configuration, in the shape of
/// `ironrdp_rdpnano::orchestration::NanoTransportCapability::to_json`.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct AdvertisedNanoCapability {
    protocol_version: u32,
    /// Omitted when `None`, as the client omits a zero minimum.
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol_version_min: Option<u32>,
}

/// Transport fields of an orchestration response.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OrchestrationTransport {
    /// Transport the server's `TransportCapabilities` names; with several, the last one in document order.
    pub selected: Option<TransportType>,
    /// Settings of the `NanoTransportStackPrototype` object, when the server returned one.
    pub nano: Option<NanoServerCapability>,
    /// `clientRendezvousLocation`, the signalling URL of a Nano session.
    pub client_rendezvous_location: Option<String>,
    /// Whether `iceServersConfig` is present.
    pub has_ice_servers_config: bool,
}

/// Reads the transport fields of an orchestration response the way the Windows App client does.
///
/// The response is a JSON object whose `protocolConfigResponseAsJson` string holds the server's protocol
/// configuration; its `TransportCapabilities` object names the selected transport by key.
/// Returns `None` when the response is not a JSON object.
pub fn parse_orchestration_transport(response: &[u8]) -> Option<OrchestrationTransport> {
    let response: Value = serde_json::from_slice(response).ok()?;
    let response = response.as_object()?;

    let mut transport = OrchestrationTransport {
        client_rendezvous_location: response
            .get(CLIENT_RENDEZVOUS_LOCATION_KEY)
            .and_then(Value::as_str)
            .map(str::to_owned),
        has_ice_servers_config: response.contains_key(ICE_SERVERS_CONFIG_KEY),
        ..OrchestrationTransport::default()
    };

    // The client accepts the protocol configuration only as a JSON string.
    let Some(Value::String(protocol_config)) = response.get(PROTOCOL_CONFIG_RESPONSE_KEY) else {
        return Some(transport);
    };
    let Ok(protocol_config) = serde_json::from_str::<ProtocolConfigResponse>(protocol_config) else {
        return Some(transport);
    };
    if let Some(capabilities) = protocol_config.transport_capabilities {
        transport.selected = capabilities.selected;
        transport.nano = capabilities.nano;
    }
    Some(transport)
}

/// Finds the transport an orchestration response selected; see [`parse_orchestration_transport`].
pub fn selected_transport(response: &[u8]) -> Option<TransportType> {
    parse_orchestration_transport(response)?.selected
}

#[derive(Deserialize)]
struct ProtocolConfigResponse {
    #[serde(rename = "TransportCapabilities", default)]
    transport_capabilities: Option<ServerTransportCapabilities>,
}

/// `TransportCapabilities` of the response, read in document order.
struct ServerTransportCapabilities {
    selected: Option<TransportType>,
    nano: Option<NanoServerCapability>,
}

impl<'de> Deserialize<'de> for ServerTransportCapabilities {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CapabilitiesVisitor;

        impl<'de> Visitor<'de> for CapabilitiesVisitor {
            type Value = ServerTransportCapabilities;

            fn expecting(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                formatter.write_str("a TransportCapabilities object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut capabilities = ServerTransportCapabilities {
                    selected: None,
                    nano: None,
                };
                while let Some(key) = map.next_key::<String>()? {
                    let value: Value = map.next_value()?;
                    // The client only takes a transport whose value is an object.
                    let Value::Object(object) = value else { continue };
                    let Some(transport) = TransportType::from_capability_key(&key) else {
                        continue;
                    };
                    if transport == TransportType::NanoTransport {
                        let number = |name: &str| {
                            object
                                .get(name)
                                .and_then(Value::as_u64)
                                .and_then(|value| u32::try_from(value).ok())
                        };
                        capabilities.nano = Some(NanoServerCapability {
                            protocol_version: number("ProtocolVersion"),
                            udp_mode_bit_mask: number("UdpModeBitMask"),
                            ice_port_base: number("IcePortBase"),
                            ice_port_range: number("IcePortRange"),
                        });
                    }
                    capabilities.selected = Some(transport);
                }
                Ok(capabilities)
            }
        }

        deserializer.deserialize_map(CapabilitiesVisitor)
    }
}
