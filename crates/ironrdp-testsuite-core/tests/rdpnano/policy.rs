use ironrdp_rdpnano::containment::ContainmentSwitches;
use ironrdp_rdpnano::heartbeat::{HeartbeatAction, HeartbeatPolicy};
use ironrdp_rdpnano::orchestration::{IcePortRange, NanoTransportCapability, TransportType};
use rstest::rstest;

const URI: &str = "https://rendezvous.example/heartbeat";
const INTERVAL_MS: u64 = 30_000;
const BACKOFF_MS: u64 = 60_000;

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Client heartbeat
#[rstest]
#[case::empty_uri("", INTERVAL_MS)]
#[case::zero_interval(URI, 0)]
fn heartbeat_disabled(#[case] uri: &str, #[case] interval_ms: u64) {
    assert_eq!(HeartbeatPolicy::new(uri, interval_ms), None);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Client heartbeat
#[rstest]
#[case::success(200, None, true, HeartbeatAction::Wait { ms: INTERVAL_MS })]
#[case::unauthorized(401, None, true, HeartbeatAction::RefreshToken { ms: INTERVAL_MS })]
#[case::forbidden_with_callback(403, None, true, HeartbeatAction::Disconnect)]
#[case::forbidden_without_callback(403, None, false, HeartbeatAction::Stop)]
#[case::not_found(404, None, true, HeartbeatAction::Stop)]
#[case::too_many_requests(429, Some(5_000), true, HeartbeatAction::Wait { ms: 5_000 })]
#[case::too_many_requests_without_retry_after(429, None, true, HeartbeatAction::Wait { ms: INTERVAL_MS })]
#[case::too_many_requests_with_zero_retry_after(429, Some(0), true, HeartbeatAction::Wait { ms: INTERVAL_MS })]
#[case::server_error(503, None, true, HeartbeatAction::Wait { ms: BACKOFF_MS })]
#[case::other_client_error(400, None, true, HeartbeatAction::Wait { ms: INTERVAL_MS })]
fn heartbeat_response(
    #[case] status: u16,
    #[case] retry_after_ms: Option<u64>,
    #[case] can_disconnect: bool,
    #[case] expected: HeartbeatAction,
) {
    let mut policy = HeartbeatPolicy::new(URI, INTERVAL_MS).unwrap();
    assert_eq!(
        policy.on_response(status, retry_after_ms, BACKOFF_MS, can_disconnect),
        expected
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Client heartbeat
#[test]
fn heartbeat_retry_after_becomes_the_interval() {
    let mut policy = HeartbeatPolicy::new(URI, INTERVAL_MS).unwrap();
    policy.on_response(429, Some(5_000), BACKOFF_MS, true);
    assert_eq!(
        policy.on_response(200, None, BACKOFF_MS, true),
        HeartbeatAction::Wait { ms: 5_000 }
    );
    assert_eq!(policy.on_transport_error(), HeartbeatAction::Wait { ms: 5_000 });
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Containment switches
#[test]
fn containment_override_wins_then_original_then_on() {
    let mut switches = ContainmentSwitches::new();
    switches.set_original("Overridden".to_owned(), true);
    switches.set_override("Overridden".to_owned(), false);
    switches.set_original("OriginalOff".to_owned(), false);

    assert!(!switches.is_enabled("Overridden"));
    assert!(!switches.is_enabled("OriginalOff"));
    assert!(switches.is_enabled("Absent"));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Orchestration
#[test]
fn ice_port_range_packs_maximum_in_high_bits() {
    assert_eq!(
        IcePortRange::from_packed(0x0FA0_0BB8),
        IcePortRange { min: 3000, max: 4000 }
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Orchestration
#[rstest]
#[case::without_minimum(None, r#"{"ProtocolVersion":1}"#)]
#[case::with_minimum(Some(1), r#"{"ProtocolVersion":1,"ProtocolVersionMin":1}"#)]
fn nano_capability_json(#[case] protocol_version_min: Option<u32>, #[case] expected: &str) {
    let capability = NanoTransportCapability {
        protocol_version: 1,
        protocol_version_min,
    };
    assert_eq!(capability.to_json(), expected);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Orchestration
#[rstest]
#[case::legacy(1, "RDPLegacy", TransportType::Legacy)]
#[case::direct_stream(2, "DirectStream", TransportType::DirectStream)]
#[case::nano(3, "NanoTransportStackPrototype", TransportType::NanoTransport)]
fn transport_selection(#[case] value: u32, #[case] key: &str, #[case] expected: TransportType) {
    assert_eq!(TransportType::from_selection(value), Some(expected));
    assert_eq!(TransportType::from_capability_key(key), Some(expected));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Orchestration
#[test]
fn unknown_transport_selection() {
    assert_eq!(TransportType::from_selection(0), None);
    assert_eq!(TransportType::from_selection(4), None);
    assert_eq!(TransportType::from_capability_key("SecurityCapabilities"), None);
}
