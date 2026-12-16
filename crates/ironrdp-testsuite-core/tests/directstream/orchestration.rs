use ironrdp_directstream::ic3;
use ironrdp_directstream::orchestration::{
    ClientCapabilities, ClientSettings, OrchestrationError, ServerCapabilities, negotiate,
};
use ironrdp_directstream::pin::{CertificatePin, PinError, encode_certificate};
use serde_json::json;

use super::SERVER_CERTIFICATE;

fn selected(direct_stream: serde_json::Value) -> ServerCapabilities {
    let response = json!({ "TransportCapabilities": { "DirectStream": direct_stream } }).to_string();
    ServerCapabilities::from_protocol_config_response_str(&response)
        .expect("valid response")
        .expect("DirectStream selected")
}

fn settings() -> ClientSettings {
    ClientSettings::from_json(&json!({
        "clientMRI": "8:acs:client",
        "avdProperties": "{\"k\":1}",
        "ic3Ring": "ring3",
    }))
    .expect("settings object")
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration request
fn client_capabilities_match_windows_app() {
    let capabilities = ClientCapabilities::new(Some(vec![1, 2, 3]));
    assert_eq!(
        capabilities.to_json(),
        json!({ "ProtocolVersion": 3, "ProtocolVersionMin": 3, "clientCertificate": "AQID" })
    );
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration request
fn zero_minimum_version_and_missing_certificate_are_omitted() {
    let capabilities = ClientCapabilities {
        protocol_version: 3,
        protocol_version_min: 0,
        client_certificate: None,
    };
    assert_eq!(capabilities.to_json(), json!({ "ProtocolVersion": 3 }));
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration request
fn capabilities_join_existing_transports() {
    let mut config = json!({ "TransportCapabilities": { "RDPLegacy": { "ProtocolVersion": "524305" } } });
    ClientCapabilities::new(None)
        .add_to_protocol_config(&mut config)
        .expect("object");
    assert_eq!(
        config["TransportCapabilities"]["RDPLegacy"]["ProtocolVersion"],
        "524305"
    );
    assert_eq!(config["TransportCapabilities"]["DirectStream"]["ProtocolVersion"], 3);

    let mut empty = json!({});
    ClientCapabilities::new(None)
        .add_to_protocol_config(&mut empty)
        .expect("object");
    assert_eq!(empty["TransportCapabilities"]["DirectStream"]["ProtocolVersionMin"], 3);
}

#[test]
// oracle: mutant protocol configuration that is not an object replaced by an empty one
fn capabilities_reject_non_object_config() {
    let mut config = json!([]);
    assert_eq!(
        ClientCapabilities::new(None).add_to_protocol_config(&mut config),
        Err(OrchestrationError::NotAnObject("protocol configuration"))
    );
    let mut config = json!({ "TransportCapabilities": 1 });
    assert_eq!(
        ClientCapabilities::new(None).add_to_protocol_config(&mut config),
        Err(OrchestrationError::NotAnObject("TransportCapabilities"))
    );
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration response
fn server_capabilities_read_every_field() {
    let server = selected(json!({
        "ProtocolVersion": 3,
        "SkipLegacyProtocol": 4,
        "TargetId": "8:acs:host",
        "EnableDirectStreamCapabilitiesCheck": true,
        "EnableDirectStreamIncrementalMonitorUpdates": true,
        "EnableClipboardDVC": 1,
        "EnableRdpDrDVC": 1,
        "serverCertificate": "AQID",
    }));
    assert_eq!(
        server,
        ServerCapabilities {
            protocol_version: 3,
            skip_legacy_protocol: 4,
            target_id: Some("8:acs:host".to_owned()),
            capabilities_check: true,
            incremental_monitor_updates: true,
            enable_clipboard_dvc: 1,
            enable_rdpdr_dvc: 1,
            server_certificate: Some("AQID".to_owned()),
        }
    );
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration response
fn fields_of_unexpected_type_keep_their_default() {
    let server = selected(json!({
        "ProtocolVersion": "3",
        "TargetId": 7,
        "EnableDirectStreamCapabilitiesCheck": 1,
        "EnableClipboardDVC": true,
    }));
    assert_eq!(server, ServerCapabilities::default());
}

#[test]
// oracle: mutant DirectStream entry that is not an object read as no selection
fn responses_without_direct_stream() {
    assert_eq!(ServerCapabilities::from_protocol_config_response_str("{}"), Ok(None));
    assert_eq!(
        ServerCapabilities::from_protocol_config_response_str(r#"{"TransportCapabilities":{"RDPLegacy":{}}}"#),
        Ok(None)
    );
    assert_eq!(
        ServerCapabilities::from_protocol_config_response_str("not json"),
        Err(OrchestrationError::InvalidJson)
    );
    assert_eq!(
        ServerCapabilities::from_protocol_config_response_str(r#"{"TransportCapabilities":{"DirectStream":[]}}"#),
        Err(OrchestrationError::NotAnObject("TransportCapabilities.DirectStream"))
    );
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration response
fn skip_legacy_protocol_applies_from_version_two() {
    let mut server = ServerCapabilities {
        protocol_version: 1,
        skip_legacy_protocol: 5,
        ..ServerCapabilities::default()
    };
    assert_eq!(server.skip_legacy_protocol_version(), None);
    server.protocol_version = 2;
    assert_eq!(server.skip_legacy_protocol_version(), Some(5));
    server.skip_legacy_protocol = 0;
    assert_eq!(server.skip_legacy_protocol_version(), Some(2));
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration response
fn version_zero_leaves_direct_stream_disabled() {
    let server = selected(json!({ "ProtocolVersion": 0, "TargetId": "8:acs:host" }));
    assert_eq!(negotiate(&server, &settings(), true), Ok(None));
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration response
fn pinning_requires_server_certificate_from_version_three() {
    let server = selected(json!({ "ProtocolVersion": 3, "TargetId": "8:acs:host" }));
    assert_eq!(
        negotiate(&server, &settings(), true),
        Err(OrchestrationError::MissingServerCertificate)
    );
    let server = selected(json!({ "ProtocolVersion": 3, "TargetId": "8:acs:host", "serverCertificate": "" }));
    assert_eq!(
        negotiate(&server, &settings(), true),
        Err(OrchestrationError::MissingServerCertificate)
    );
    let server = selected(json!({ "ProtocolVersion": 3, "TargetId": "8:acs:host", "serverCertificate": "%%" }));
    assert_eq!(
        negotiate(&server, &settings(), true),
        Err(OrchestrationError::InvalidServerCertificate(PinError::InvalidBase64))
    );
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration response
fn no_pinning_below_version_three_or_when_not_requested() {
    let server = selected(json!({ "ProtocolVersion": 2, "TargetId": "8:acs:host" }));
    let parameters = negotiate(&server, &settings(), true).expect("valid").expect("enabled");
    assert_eq!(parameters.peer_certificate, None);

    let server = selected(json!({ "ProtocolVersion": 3, "TargetId": "8:acs:host" }));
    let parameters = negotiate(&server, &settings(), false).expect("valid").expect("enabled");
    assert_eq!(parameters.peer_certificate, None);
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration response
fn negotiated_parameters_carry_settings_and_pin() {
    let server = selected(json!({
        "ProtocolVersion": 3,
        "TargetId": "8:acs:host",
        "EnableClipboardDVC": 1,
        "serverCertificate": encode_certificate(SERVER_CERTIFICATE),
    }));
    let parameters = negotiate(&server, &settings(), true).expect("valid").expect("enabled");
    assert_eq!(parameters.protocol_version, 3);
    assert_eq!(parameters.target_id, "8:acs:host");
    assert_eq!(parameters.client_mri.as_deref(), Some("8:acs:client"));
    assert_eq!(parameters.avd_properties.as_deref(), Some("{\"k\":1}"));
    assert_eq!(parameters.ic3_ring.as_deref(), Some("ring3"));
    assert_eq!(
        parameters.peer_certificate,
        Some(CertificatePin::from_der(SERVER_CERTIFICATE.to_vec()).expect("pin"))
    );
    assert!(parameters.clipboard_dvc);
    assert!(!parameters.rdpdr_dvc);
}

#[test]
// oracle: mutant selection with an empty target identifier accepted
fn missing_target_id_is_rejected() {
    let server = selected(json!({ "ProtocolVersion": 2, "TargetId": "" }));
    assert_eq!(
        negotiate(&server, &settings(), false),
        Err(OrchestrationError::MissingTargetId)
    );
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration response
fn client_settings_ignore_wrong_types() {
    let settings = ClientSettings::from_json(&json!({ "clientMRI": 1, "ic3Ring": "ring0" })).expect("object");
    assert_eq!(settings.client_mri, None);
    assert_eq!(settings.ic3_ring.as_deref(), Some("ring0"));
    assert!(ClientSettings::from_json(&json!("x")).is_err());
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
fn token_claims_hint_targets_ic3_resource() {
    assert_eq!(
        ic3::token_claims_hint("Claims:Authority=https://login/;Resource=https://www.wvd.microsoft.com;Site=x"),
        "Claims:Authority=https://login/;Resource=4fe8abb6-4ddf-4e5e-b2f2-d9409f2a9706;Site=x"
    );
    assert_eq!(
        ic3::token_claims_hint("Claims:Resource=abc"),
        "Claims:Resource=4fe8abb6-4ddf-4e5e-b2f2-d9409f2a9706"
    );
    assert_eq!(ic3::token_claims_hint("Claims:Site=x"), "Claims:Site=x");
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
fn ring_prefers_override_then_service_then_default() {
    assert_eq!(ic3::select_ring(Some("ring0"), Some("ring3")), "ring0");
    assert_eq!(ic3::select_ring(Some(""), Some("ring3")), "ring3");
    assert_eq!(ic3::select_ring(None, Some("")), "ring1");
    assert_eq!(ic3::select_ring(None, None), ic3::DEFAULT_RING);
}
