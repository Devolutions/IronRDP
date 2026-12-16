use ironrdp_client::avd_nano::{
    advertise_nano_capability, parse_orchestration_transport, selected_transport, withdraw_nano_capability,
};
use ironrdp_rdpnano::orchestration::{NanoServerCapability, TransportType};
use serde_json::{Value, json};

const DEFAULT_CONFIG: &str = r#"{"ProtocolConfigVersion":1,"TransportCapabilities":{"RDPLegacy":{"SmilesVersion":"3"},"NanoTransportStackPrototype":{"SupportedVersion":1,"SelectedVersion":1,"EnableDtlsPinning":false}},"SecurityCapabilities":{"AuthOverConnectionControl":true}}"#;

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Orchestration
#[test]
fn nano_capability_takes_the_client_shape_and_keeps_the_rest() {
    let advertised: Value = serde_json::from_str(&advertise_nano_capability(DEFAULT_CONFIG).unwrap()).unwrap();

    assert_eq!(
        advertised["TransportCapabilities"]["NanoTransportStackPrototype"],
        json!({ "ProtocolVersion": 1 })
    );
    assert_eq!(
        advertised["TransportCapabilities"]["RDPLegacy"],
        json!({ "SmilesVersion": "3" })
    );
    assert_eq!(
        advertised["SecurityCapabilities"],
        json!({ "AuthOverConnectionControl": true })
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Orchestration
#[test]
fn nano_capability_needs_transport_capabilities() {
    assert_eq!(advertise_nano_capability(r#"{"ProtocolConfigVersion":1}"#), None);
}

// oracle: mutant a repeated orchestration that still offers the Nano capability the server just selected
#[test]
fn withdrawing_nano_keeps_the_other_capabilities() {
    let withdrawn: Value = serde_json::from_str(&withdraw_nano_capability(DEFAULT_CONFIG).unwrap()).unwrap();

    assert_eq!(
        withdrawn["TransportCapabilities"],
        json!({ "RDPLegacy": { "SmilesVersion": "3" } })
    );
    assert_eq!(
        withdrawn["SecurityCapabilities"],
        json!({ "AuthOverConnectionControl": true })
    );
}

fn response(protocol_config: &Value) -> Vec<u8> {
    json!({
        "gatewayLocation": "https://gateway.example",
        "protocolConfigResponseAsJson": protocol_config.to_string(),
        "clientRendezvousLocation": "wss://rendezvous.example/session",
        "iceServersConfig": { "iceServers": [] }
    })
    .to_string()
    .into_bytes()
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Orchestration response
#[test]
fn nano_selection_and_settings_come_from_the_protocol_config_string() {
    let config = json!({
        "ProtocolConfigVersion": 1,
        "TransportCapabilities": {
            "NanoTransportStackPrototype": {
                "ProtocolVersion": 1,
                "UdpModeBitMask": 3,
                "IcePortBase": 50000,
                "IcePortRange": 100
            }
        }
    });

    let transport = parse_orchestration_transport(&response(&config)).unwrap();

    assert_eq!(transport.selected, Some(TransportType::NanoTransport));
    assert_eq!(
        transport.nano,
        Some(NanoServerCapability {
            protocol_version: Some(1),
            udp_mode_bit_mask: Some(3),
            ice_port_base: Some(50000),
            ice_port_range: Some(100),
        })
    );
    assert_eq!(
        transport.client_rendezvous_location.as_deref(),
        Some("wss://rendezvous.example/session")
    );
    assert!(transport.has_ice_servers_config);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Orchestration response
#[test]
fn legacy_and_direct_stream_are_selected_by_key() {
    let legacy = json!({ "TransportCapabilities": { "RDPLegacy": { "ProtocolVersion": "524305" } } });
    let direct = json!({ "TransportCapabilities": { "DirectStream": {} } });

    assert_eq!(selected_transport(&response(&legacy)), Some(TransportType::Legacy));
    assert_eq!(
        selected_transport(&response(&direct)),
        Some(TransportType::DirectStream)
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Orchestration response
#[test]
fn the_last_transport_object_wins() {
    let config =
        r#"{"TransportCapabilities":{"NanoTransportStackPrototype":{},"RDPLegacy":{},"DirectStream":"ignored"}}"#;
    let body = json!({ "protocolConfigResponseAsJson": config }).to_string();

    assert_eq!(selected_transport(body.as_bytes()), Some(TransportType::Legacy));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Orchestration response
#[test]
fn the_protocol_config_must_be_a_string() {
    let embedded = json!({
        "protocolConfigResponseAsJson": { "TransportCapabilities": { "NanoTransportStackPrototype": {} } }
    });
    let top_level = json!({ "TransportCapabilities": { "NanoTransportStackPrototype": {} } });

    assert_eq!(selected_transport(embedded.to_string().as_bytes()), None);
    assert_eq!(selected_transport(top_level.to_string().as_bytes()), None);
    assert_eq!(selected_transport(b"not json"), None);
}
