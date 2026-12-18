use std::sync::{Arc, Mutex};

use ironrdp_core::{DecodeErrorKind, encode_vec};
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdsext::monitor_config::client::{MonitorConfigClient, MonitorConfigHandler, MonitorConfigOptions};
use ironrdp_rdsext::monitor_config::pdu::{
    CapabilitySet, CapsVersion, MonitorConfigPdu, MonitorKey, MonitorProperty, MonitorPropertyKind, MonitorRecord,
    MonitorRecordKind, SetMonitorConfigurationPdu,
};
use proptest::prelude::*;

use super::{CHANNEL_ID, dvc_payloads, encoded};

const KEY: MonitorKey = MonitorKey {
    adapter_id_low: 0x0000_1234,
    adapter_id_high: 0,
    target_id: 0x0101,
    source_id: 0,
};

struct FixedMonitors {
    monitors: Vec<MonitorRecord>,
    notifications: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl MonitorConfigHandler for FixedMonitors {
    fn monitors(&mut self, _version: CapsVersion) -> Vec<MonitorRecord> {
        self.monitors.clone()
    }

    fn server_configuration_changed(&mut self, payload: &[u8]) {
        self.notifications.lock().unwrap().push(payload.to_vec());
    }
}

fn physical_size_monitor() -> MonitorRecord {
    MonitorRecord {
        kind: MonitorRecordKind::ADDED,
        key: KEY,
        properties: vec![MonitorProperty {
            kind: MonitorPropertyKind::PHYSICAL_SIZE,
            data: vec![
                0x13, 0x02, 0x00, 0x00, // 531 mm wide
                0x2B, 0x01, 0x00, 0x00, // 299 mm high
            ],
        }],
    }
}

/// The full update of `physical_size_monitor` with the given sequence number.
fn full_update(sequence_number: u8) -> Vec<u8> {
    vec![
        0x38,
        0x00,
        0x00,
        0x00, // pduLength
        0x03,
        0x00,
        0x00,
        0x00, // SET_MONITOR_CONFIGURATION
        sequence_number,
        0x00,
        0x00,
        0x00, // sequenceNumber
        0x00,
        0x00,
        0x00,
        0x00, // full update
        0x28,
        0x00,
        0x00,
        0x00, // record size
        0x01,
        0x00,
        0x00,
        0x00, // added
        0x34,
        0x12,
        0x00,
        0x00, // adapter LUID low part
        0x00,
        0x00,
        0x00,
        0x00, // adapter LUID high part
        0x01,
        0x01,
        0x00,
        0x00, // target identifier
        0x00,
        0x00,
        0x00,
        0x00, // source identifier
        0x10,
        0x00,
        0x00,
        0x00, // property size
        0x04,
        0x00,
        0x00,
        0x00, // physical size
        0x13,
        0x02,
        0x00,
        0x00, // 531 mm wide
        0x2B,
        0x01,
        0x00,
        0x00, // 299 mm high
    ]
}

fn caps_confirm(version: u32) -> Vec<u8> {
    let mut pdu = vec![
        0x14, 0x00, 0x00, 0x00, // pduLength
        0x02, 0x00, 0x00, 0x00, // CAPS_CONFIRM
        0x43, 0x41, 0x50, 0x53, // "CAPS"
    ];
    pdu.extend_from_slice(&version.to_le_bytes());
    pdu.extend_from_slice(&[0x0C, 0x00, 0x00, 0x00]); // capability set length
    pdu
}

const REQUEST: [u8; 12] = [
    0x0C, 0x00, 0x00, 0x00, // pduLength
    0x05, 0x00, 0x00, 0x00, // REQUEST_MONITOR_CONFIGURATION
    0x00, 0x00, 0x00, 0x00, // payload
];

fn started_client(
    monitors: Vec<MonitorRecord>,
    options: MonitorConfigOptions,
) -> (MonitorConfigClient, Arc<Mutex<Vec<Vec<u8>>>>) {
    let notifications = Arc::new(Mutex::new(Vec::new()));
    let handler = FixedMonitors {
        monitors,
        notifications: Arc::clone(&notifications),
    };
    let mut client = MonitorConfigClient::new(options, Box::new(handler));
    client.start(CHANNEL_ID).expect("start channel");
    (client, notifications)
}

fn process(client: &mut MonitorConfigClient, payload: &[u8]) -> Vec<Vec<u8>> {
    encoded(&client.process(CHANNEL_ID, payload).expect("process PDU"))
}

const INCREMENTAL: MonitorConfigOptions = MonitorConfigOptions {
    incremental_updates: true,
};

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Capability sets
#[test]
fn channel_open_advertises_both_capability_versions() {
    let mut client = MonitorConfigClient::new(
        MonitorConfigOptions::default(),
        Box::new(FixedMonitors {
            monitors: Vec::new(),
            notifications: Arc::default(),
        }),
    );

    let messages = encoded(&client.start(CHANNEL_ID).expect("start channel"));

    assert_eq!(
        messages,
        [vec![
            0x20, 0x00, 0x00, 0x00, // pduLength
            0x01, 0x00, 0x00, 0x00, // CAPS_ADVERTISE
            0x43, 0x41, 0x50, 0x53, // "CAPS"
            0x01, 0x00, 0x00, 0x00, // version 1
            0x0C, 0x00, 0x00, 0x00, // capability set length
            0x43, 0x41, 0x50, 0x53, // "CAPS"
            0x00, 0x01, 0x01, 0x00, // version 0x00010100
            0x0C, 0x00, 0x00, 0x00, // capability set length
        ]]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior, which sends a full update once the caps confirm is accepted
#[test]
fn caps_confirm_triggers_a_full_update() {
    let (mut client, _) = started_client(vec![physical_size_monitor()], MonitorConfigOptions::default());

    let replies = process(&mut client, &caps_confirm(1));

    assert_eq!(client.negotiated_version(), Some(CapsVersion::V1));
    assert_eq!(replies, [full_update(1)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Capability sets, where an unadvertised version fails and the client keeps waiting
#[test]
fn unadvertised_caps_version_leaves_the_channel_waiting() {
    let (mut client, _) = started_client(vec![physical_size_monitor()], MonitorConfigOptions::default());

    let rejected = process(&mut client, &caps_confirm(2));
    let accepted = process(&mut client, &caps_confirm(0x0001_0100));

    assert!(rejected.is_empty());
    assert_eq!(accepted, [full_update(1)]);
    assert_eq!(client.negotiated_version(), Some(CapsVersion::V1_1));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Capability sets, where a second confirm fails
#[test]
fn second_caps_confirm_is_ignored() {
    let (mut client, _) = started_client(vec![physical_size_monitor()], MonitorConfigOptions::default());
    process(&mut client, &caps_confirm(1));

    let replies = process(&mut client, &caps_confirm(0x0001_0100));

    assert!(replies.is_empty());
    assert_eq!(client.negotiated_version(), Some(CapsVersion::V1));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior, which answers a request with a full update and counts the sequence from 1
#[test]
fn request_is_answered_with_the_next_full_update() {
    let (mut client, _) = started_client(vec![physical_size_monitor()], MonitorConfigOptions::default());
    process(&mut client, &caps_confirm(1));

    let replies = process(&mut client, &REQUEST);

    assert_eq!(replies, [full_update(2)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior, where requests before initialization fail
#[test]
fn request_before_caps_confirm_is_ignored() {
    let (mut client, _) = started_client(vec![physical_size_monitor()], MonitorConfigOptions::default());

    assert!(process(&mut client, &REQUEST).is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior, which sends no PDU without records
#[test]
fn update_without_monitors_sends_nothing() {
    let (mut client, _) = started_client(Vec::new(), MonitorConfigOptions::default());

    let replies = process(&mut client, &caps_confirm(1));

    assert!(replies.is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior (no PDU without records) and Set monitor configuration (`sequenceNumber` counts the PDUs sent)
#[test]
fn incremental_update_without_changes_sends_nothing_and_keeps_the_sequence() {
    let (mut client, _) = started_client(vec![physical_size_monitor()], INCREMENTAL);
    process(&mut client, &caps_confirm(0x0001_0100));

    let nothing = client.send_changes(Vec::new()).expect("send no changes");
    let next = client
        .send_changes(vec![MonitorRecord::removed(KEY)])
        .expect("send changes");

    assert!(nothing.is_empty());
    let payloads = dvc_payloads(&next);
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0][8..12], [0x02, 0x00, 0x00, 0x00], "sequenceNumber");
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior, which sends incremental updates under version 0x00010100 with the option on
#[test]
fn changes_are_incremental_under_the_extended_version() {
    let (mut client, _) = started_client(vec![physical_size_monitor()], INCREMENTAL);
    process(&mut client, &caps_confirm(0x0001_0100));

    let messages = client
        .send_changes(vec![MonitorRecord::removed(KEY)])
        .expect("send changes");

    assert_eq!(
        dvc_payloads(&messages),
        [vec![
            0x28, 0x00, 0x00, 0x00, // pduLength
            0x03, 0x00, 0x00, 0x00, // SET_MONITOR_CONFIGURATION
            0x02, 0x00, 0x00, 0x00, // sequenceNumber
            0x01, 0x00, 0x00, 0x00, // incremental update
            0x18, 0x00, 0x00, 0x00, // record size
            0x03, 0x00, 0x00, 0x00, // removed
            0x34, 0x12, 0x00, 0x00, // adapter LUID low part
            0x00, 0x00, 0x00, 0x00, // adapter LUID high part
            0x01, 0x01, 0x00, 0x00, // target identifier
            0x00, 0x00, 0x00, 0x00, // source identifier
        ]]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior, where every update under version 1 is full
#[test]
fn changes_are_sent_in_full_under_version_1() {
    let (mut client, _) = started_client(vec![physical_size_monitor()], INCREMENTAL);
    process(&mut client, &caps_confirm(1));

    let messages = client
        .send_changes(vec![MonitorRecord::removed(KEY)])
        .expect("send changes");

    assert_eq!(dvc_payloads(&messages), [full_update(2)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior, which reads EnableMonitorIncrementalUpdates
#[test]
fn changes_are_sent_in_full_with_the_option_off() {
    let (mut client, _) = started_client(vec![physical_size_monitor()], MonitorConfigOptions::default());
    process(&mut client, &caps_confirm(0x0001_0100));

    let messages = client
        .send_changes(vec![MonitorRecord::removed(KEY)])
        .expect("send changes");

    assert_eq!(dvc_payloads(&messages), [full_update(2)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior, where an incremental update needs a full update since initialization
#[test]
fn changes_are_sent_in_full_until_a_full_update_succeeded() {
    let (mut client, _) = started_client(Vec::new(), INCREMENTAL);
    process(&mut client, &caps_confirm(0x0001_0100));

    let messages = client
        .send_changes(vec![MonitorRecord::removed(KEY)])
        .expect("send changes");

    assert!(messages.is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, PDUs, Notify monitor configuration (command 4)
#[test]
fn notification_reaches_the_handler() {
    let (mut client, notifications) = started_client(vec![physical_size_monitor()], MonitorConfigOptions::default());
    process(&mut client, &caps_confirm(1));
    let mut notify = vec![
        0x20, 0x00, 0x00, 0x00, // pduLength
        0x04, 0x00, 0x00, 0x00, // NOTIFY_MONITOR_CONFIGURATION
    ];
    notify.extend_from_slice(&[0x5A; 24]);

    let replies = process(&mut client, &notify);

    assert!(replies.is_empty());
    assert_eq!(*notifications.lock().unwrap(), [vec![0x5A; 24]]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, PDUs, where a notify PDU is at least 32 bytes
#[test]
fn notification_shorter_than_32_bytes_is_rejected() {
    let mut notify = vec![
        0x1F, 0x00, 0x00, 0x00, // pduLength
        0x04, 0x00, 0x00, 0x00, // NOTIFY_MONITOR_CONFIGURATION
    ];
    notify.extend_from_slice(&[0x00; 23]);

    let error = ironrdp_core::decode::<MonitorConfigPdu>(&notify).expect_err("short notification");

    assert!(matches!(
        error.kind(),
        DecodeErrorKind::InvalidField { field: "pduLength", .. }
    ));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Capability sets, which requires the CAPS signature
#[test]
fn capability_set_without_the_signature_is_rejected() {
    let mut confirm = caps_confirm(1);
    confirm[8] = b'X';

    let error = ironrdp_core::decode::<MonitorConfigPdu>(&confirm).expect_err("bad signature");

    assert!(matches!(
        error.kind(),
        DecodeErrorKind::InvalidField { field: "signature", .. }
    ));
}

fn any_capability_set() -> impl Strategy<Value = CapabilitySet> {
    (any::<u32>(), proptest::collection::vec(any::<u8>(), 0..8)).prop_map(|(version, data)| CapabilitySet {
        version: CapsVersion(version),
        data,
    })
}

fn any_record() -> impl Strategy<Value = MonitorRecord> {
    let key = (any::<u32>(), any::<i32>(), any::<u32>(), any::<u32>()).prop_map(
        |(adapter_id_low, adapter_id_high, target_id, source_id)| MonitorKey {
            adapter_id_low,
            adapter_id_high,
            target_id,
            source_id,
        },
    );
    let property =
        (any::<u32>(), proptest::collection::vec(any::<u8>(), 0..16)).prop_map(|(kind, data)| MonitorProperty {
            kind: MonitorPropertyKind(kind),
            data,
        });
    (any::<u32>(), key, proptest::collection::vec(property, 0..4)).prop_map(|(kind, key, properties)| MonitorRecord {
        kind: MonitorRecordKind(kind),
        key,
        properties,
    })
}

fn any_pdu() -> impl Strategy<Value = MonitorConfigPdu> {
    prop_oneof![
        proptest::collection::vec(any_capability_set(), 0..4)
            .prop_map(|capability_sets| MonitorConfigPdu::CapsAdvertise { capability_sets }),
        any_capability_set().prop_map(|capability_set| MonitorConfigPdu::CapsConfirm { capability_set }),
        (
            any::<u32>(),
            any::<bool>(),
            proptest::collection::vec(any_record(), 0..4)
        )
            .prop_map(|(sequence_number, incremental, records)| {
                MonitorConfigPdu::SetMonitorConfiguration(SetMonitorConfigurationPdu {
                    sequence_number,
                    incremental,
                    records,
                })
            }),
        proptest::collection::vec(any::<u8>(), 24..48)
            .prop_map(|payload| MonitorConfigPdu::NotifyMonitorConfiguration { payload }),
        proptest::collection::vec(any::<u8>(), 4..16)
            .prop_map(|payload| MonitorConfigPdu::RequestMonitorConfiguration { payload }),
    ]
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn pdu_round_trips_through_encode_and_decode(pdu in any_pdu()) {
        let bytes = encode_vec(&pdu).expect("encode PDU");

        prop_assert_eq!(ironrdp_core::decode::<MonitorConfigPdu>(&bytes).expect("decode PDU"), pdu);
    }
}
