//! Nano transport fields of the AVD orchestration exchange.
//!
//! The client advertises the Nano stack in the `TransportCapabilities` object of its protocol configuration, and the
//! orchestration response selects one transport.
//! See [`PROTOCOL.md`] for both directions.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#orchestration

use alloc::format;
use alloc::string::String;

/// Key of the Nano capability inside `TransportCapabilities`.
pub const NANO_CAPABILITY_KEY: &str = "NanoTransportStackPrototype";

/// Key of the legacy capability inside `TransportCapabilities`.
pub const LEGACY_CAPABILITY_KEY: &str = "RDPLegacy";

/// Key of the DirectStream capability inside `TransportCapabilities`.
pub const DIRECT_STREAM_CAPABILITY_KEY: &str = "DirectStream";

/// Key of the orchestration response holding the server's protocol configuration, a JSON document encoded as a string.
pub const PROTOCOL_CONFIG_RESPONSE_KEY: &str = "protocolConfigResponseAsJson";

/// Key of the transport capabilities inside the protocol configuration.
pub const TRANSPORT_CAPABILITIES_KEY: &str = "TransportCapabilities";

/// Key of the orchestration response holding the rendezvous URL the client connects to for signalling.
pub const CLIENT_RENDEZVOUS_LOCATION_KEY: &str = "clientRendezvousLocation";

/// Key of the orchestration response holding the ICE servers (STUN and TURN) configuration.
pub const ICE_SERVERS_CONFIG_KEY: &str = "iceServersConfig";

/// Nano settings the server returns inside its `NanoTransportStackPrototype` object; every field is a JSON number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NanoServerCapability {
    /// `ProtocolVersion`.
    pub protocol_version: Option<u32>,
    /// `UdpModeBitMask`; the meaning of the bits was not recovered.
    pub udp_mode_bit_mask: Option<u32>,
    /// `IcePortBase`.
    pub ice_port_base: Option<u32>,
    /// `IcePortRange`; whether it is packed like the client's `ICEPortRange` property was not recovered.
    pub ice_port_range: Option<u32>,
}

/// Transport the orchestration selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportType {
    /// "Optimized/Legacy": RDP over the gateway, with RDP-UDP shortpath.
    Legacy,
    DirectStream,
    NanoTransport,
}

impl TransportType {
    /// Maps the transport selection value of the orchestration result.
    pub fn from_selection(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Legacy),
            2 => Some(Self::DirectStream),
            3 => Some(Self::NanoTransport),
            _ => None,
        }
    }

    /// Maps a `TransportCapabilities` key to the transport it describes.
    pub fn from_capability_key(key: &str) -> Option<Self> {
        match key {
            LEGACY_CAPABILITY_KEY => Some(Self::Legacy),
            DIRECT_STREAM_CAPABILITY_KEY => Some(Self::DirectStream),
            NANO_CAPABILITY_KEY => Some(Self::NanoTransport),
            _ => None,
        }
    }
}

/// `NanoTransportStackPrototype` capability object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NanoTransportCapability {
    pub protocol_version: u32,
    /// Omitted from the JSON when `None`; the client omits it when the value is 0.
    pub protocol_version_min: Option<u32>,
}

impl NanoTransportCapability {
    /// Serializes the capability object as the client does.
    pub fn to_json(&self) -> String {
        match self.protocol_version_min {
            Some(min) => format!(
                r#"{{"ProtocolVersion":{},"ProtocolVersionMin":{min}}}"#,
                self.protocol_version
            ),
            None => format!(r#"{{"ProtocolVersion":{}}}"#, self.protocol_version),
        }
    }
}

/// UDP port range the ICE agent binds, from the `ICEPortRange` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IcePortRange {
    pub min: u16,
    pub max: u16,
}

impl IcePortRange {
    /// Splits the packed property: the maximum port in the high 16 bits, the minimum in the low 16 bits.
    pub fn from_packed(value: u32) -> Self {
        let [max_high, max_low, min_high, min_low] = value.to_be_bytes();
        Self {
            min: u16::from_be_bytes([min_high, min_low]),
            max: u16::from_be_bytes([max_high, max_low]),
        }
    }
}
