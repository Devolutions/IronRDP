//! When the server sends a Heartbeat PDU ([MS-RDPBCGR] 2.2.16.1).
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/

use ironrdp_server_session::heartbeat::HeartbeatGate;

// oracle: spec MS-RDPBCGR §2.2.16.1 sends a heartbeat when no other PDU was sent in the interval.
#[test]
fn a_heartbeat_does_not_count_as_traffic_for_the_next_interval() {
    let mut gate = HeartbeatGate::new(7);
    assert!(gate.tick(7));
    // Only the heartbeat was written since.
    assert!(gate.tick(8));
}

// oracle: spec MS-RDPBCGR §2.2.16.1 sends a heartbeat when no other PDU was sent in the interval.
#[test]
fn an_interval_with_other_traffic_sends_no_heartbeat() {
    let mut gate = HeartbeatGate::new(0);
    assert!(!gate.tick(3));
    assert!(gate.tick(3));
}
