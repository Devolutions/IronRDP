//! RAIL over dynamic virtual channels.
//!
//! Expected bytes and behavior come from the Windows App 2.0.1747.0 client, the only implementation of these channels,
//! as `crates/ironrdp-rail/PROTOCOL.md` records it.

use std::sync::{Arc, Mutex};

use ironrdp_core::{decode, encode_vec};
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rail::client::{RailClient, RailEvent};
use ironrdp_rail::dvc::client::{RailDvcClient, RailDvcHandler, RailV2DvcClient, RailV2DvcHandler};
use ironrdp_rail::dvc::{
    CAPABILITY_VERSION_1, CHANNEL_NAME, CapabilitySet, CapsAdvertisePdu, CapsConfirmPdu, V2_CHANNEL_NAME,
    V2CapsAdvertisePdu, V2CapsConfirmPdu, v2_pdu_type,
};
use ironrdp_rail::pdu::{ExecutePdu, HandshakePdu};
use ironrdp_rail::{ActivatePdu, ClientStatusPdu, RailPdu, ZOrderSyncPdu};
use ironrdp_svc::{SvcMessage, SvcProcessor as _};
use proptest::prelude::*;
use rstest::rstest;

const CHANNEL_ID: u32 = 7;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Established { max_pdu_type: u16, flags: u32 },
    Pdu(RailPdu),
    V2Pdu { pdu_type: u16, pdu: Vec<u8> },
    Closed,
}

type Events = Arc<Mutex<Vec<Event>>>;

struct RecordingHandler {
    events: Events,
    on_established: Vec<RailPdu>,
    on_pdu: Vec<RailPdu>,
}

impl RailDvcHandler for RecordingHandler {
    fn channel_established(&mut self, max_pdu_type: u16, flags: u32) -> Vec<RailPdu> {
        self.events
            .lock()
            .unwrap()
            .push(Event::Established { max_pdu_type, flags });
        self.on_established.clone()
    }

    fn rail_pdu(&mut self, pdu: RailPdu) -> Vec<RailPdu> {
        self.events.lock().unwrap().push(Event::Pdu(pdu));
        self.on_pdu.clone()
    }

    fn channel_closed(&mut self) {
        self.events.lock().unwrap().push(Event::Closed);
    }
}

impl RailV2DvcHandler for RecordingHandler {
    fn channel_established(&mut self, max_pdu_type: u16, flags: u32) {
        self.events
            .lock()
            .unwrap()
            .push(Event::Established { max_pdu_type, flags });
    }

    fn pdu_received(&mut self, pdu_type: u16, pdu: &[u8]) {
        self.events.lock().unwrap().push(Event::V2Pdu {
            pdu_type,
            pdu: pdu.to_vec(),
        });
    }

    fn channel_closed(&mut self) {
        self.events.lock().unwrap().push(Event::Closed);
    }
}

fn handler(on_established: Vec<RailPdu>, on_pdu: Vec<RailPdu>) -> (Box<RecordingHandler>, Events) {
    let events = Events::default();
    let handler = Box::new(RecordingHandler {
        events: Arc::clone(&events),
        on_established,
        on_pdu,
    });
    (handler, events)
}

fn encoded(messages: &[ironrdp_dvc::DvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| encode_vec(message.as_ref()).expect("encode DVC message"))
        .collect()
}

fn recorded(events: &Events) -> Vec<Event> {
    events.lock().unwrap().clone()
}

/// A capability confirmation with a 20-byte version 1 capability set.
fn caps_confirm(max_pdu_type: u16, flags: u32) -> Vec<u8> {
    let mut pdu = vec![
        0x29, 0x00, // orderType: capability confirmation
        0x1C, 0x00, // orderLength
        0x00, 0x00, 0x00, 0x00, // not read
        0x43, 0x41, 0x50, 0x53, // CAPS
        0x01, 0x00, 0x00, 0x00, // version
        0x14, 0x00, 0x00, 0x00, // length
    ];
    pdu.extend_from_slice(&max_pdu_type.to_le_bytes());
    pdu.extend_from_slice(&[0x00, 0x00]); // reserved
    pdu.extend_from_slice(&flags.to_le_bytes());
    pdu
}

/// Server Z-Order Sync Information PDU ([MS-RDPERP] 2.2.2.11.1).
const Z_ORDER_SYNC: [u8; 8] = [
    0x14, 0x00, // TS_RAIL_ORDER_ZORDER_SYNC
    0x08, 0x00, // orderLength
    0x2A, 0x00, 0x00, 0x00, // windowIdMarker
];

fn negotiated_client(on_established: Vec<RailPdu>, on_pdu: Vec<RailPdu>) -> (RailDvcClient, Events) {
    let (handler, events) = handler(on_established, on_pdu);
    let mut client = RailDvcClient::new(handler, 0);
    client.start(CHANNEL_ID).expect("start channel");
    assert!(client.process(CHANNEL_ID, &caps_confirm(0x29, 0)).unwrap().is_empty());
    events.lock().unwrap().clear();
    (client, events)
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §RAIL
#[test]
fn channel_names() {
    assert_eq!(CHANNEL_NAME, "Microsoft::Windows::RDS::RAIL");
    assert_eq!(V2_CHANNEL_NAME, "Microsoft::Windows::RDS::RAILV2");

    let (rail_handler, _) = handler(Vec::new(), Vec::new());
    let (v2_handler, _) = handler(Vec::new(), Vec::new());
    assert_eq!(RailDvcClient::new(rail_handler, 0).channel_name(), CHANNEL_NAME);
    assert_eq!(RailV2DvcClient::new(v2_handler, 0).channel_name(), V2_CHANNEL_NAME);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §Capability advertisement
#[test]
fn opening_the_channel_advertises_version_1_capabilities_without_the_unadvertised_status_flags() {
    let (handler, events) = handler(Vec::new(), Vec::new());
    let flags = ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE
        | ClientStatusPdu::AUTO_RECONNECT
        | ClientStatusPdu::Z_ORDER_SYNC
        | ClientStatusPdu::WINDOW_RESIZE_MARGIN
        | ClientStatusPdu::HIGH_DPI_ICONS
        | ClientStatusPdu::BIDIRECTIONAL_CLOAK
        | ClientStatusPdu::SUPPRESS_ICON_ORDERS;
    let mut client = RailDvcClient::new(handler, flags);

    let messages = client.start(CHANNEL_ID).expect("start channel");

    assert_eq!(
        encoded(&messages),
        [vec![
            0x28, 0x00, // orderType: capability advertisement
            0x1C, 0x00, // orderLength: 28
            0x03, 0x06, 0x00, 0x00, // clientStatusFlags: 0x0637 without 0x01F4
            0x43, 0x41, 0x50, 0x53, // CAPS
            0x01, 0x00, 0x00, 0x00, // version 1
            0x14, 0x00, 0x00, 0x00, // length 20
            0x29, 0x00, // maxPduType
            0x00, 0x00, // reserved
            0x00, 0x00, 0x00, 0x00, // flags
        ]]
    );
    assert!(recorded(&events).is_empty());
    assert_eq!(client.negotiated(), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §Capability confirmation, which caps maxPduType at 0x0029
#[rstest]
#[case::at_the_client_maximum(0x29, 0x29)]
#[case::above_the_client_maximum(0x40, 0x29)]
#[case::below_the_client_maximum(0x12, 0x12)]
fn capability_confirmation_establishes_the_channel(#[case] server_max: u16, #[case] negotiated_max: u16) {
    let (handler, events) = handler(Vec::new(), Vec::new());
    let mut client = RailDvcClient::new(handler, 0);
    client.start(CHANNEL_ID).expect("start channel");

    let messages = client
        .process(CHANNEL_ID, &caps_confirm(server_max, 0x0000_0003))
        .expect("process confirmation");

    assert!(messages.is_empty());
    assert_eq!(client.negotiated(), Some((negotiated_max, 0x0000_0003)));
    assert_eq!(
        recorded(&events),
        [Event::Established {
            max_pdu_type: negotiated_max,
            flags: 0x0000_0003
        }]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §Capability confirmation, which ignores orderLength and the field after the header
#[test]
fn capability_confirmation_ignores_order_length_and_the_unread_field() {
    let (handler, _) = handler(Vec::new(), Vec::new());
    let mut client = RailDvcClient::new(handler, 0);
    client.start(CHANNEL_ID).expect("start channel");
    let mut confirm = caps_confirm(0x20, 1);
    confirm[2..8].copy_from_slice(&[0xFF, 0xFF, 0xDE, 0xAD, 0xBE, 0xEF]);

    client.process(CHANNEL_ID, &confirm).expect("process confirmation");

    assert_eq!(client.negotiated(), Some((0x20, 1)));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §Capability confirmation, which reads the values only from a 20-byte set
#[test]
fn a_longer_capability_set_keeps_the_values_in_force() {
    let (handler, events) = handler(Vec::new(), Vec::new());
    let mut client = RailDvcClient::new(handler, 0);
    client.start(CHANNEL_ID).expect("start channel");
    let mut confirm = caps_confirm(0x20, 1);
    confirm[16] = 0x18; // length 24
    confirm.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);

    client.process(CHANNEL_ID, &confirm).expect("process confirmation");

    assert_eq!(client.negotiated(), Some((0, 0)));
    assert_eq!(
        recorded(&events),
        [Event::Established {
            max_pdu_type: 0,
            flags: 0
        }]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §Capability confirmation, whose failed checks close the channel
#[rstest]
#[case::wrong_signature(8, 0x00)]
#[case::version_2(12, 0x02)]
#[case::shorter_than_the_advertised_set(16, 0x0C)]
#[case::longer_than_the_message(16, 0x40)]
fn a_failed_capability_check_ends_the_channel(#[case] offset: usize, #[case] value: u8) {
    let (handler, events) = handler(Vec::new(), Vec::new());
    let mut client = RailDvcClient::new(handler, 0);
    client.start(CHANNEL_ID).expect("start channel");
    let mut confirm = caps_confirm(0x29, 0);
    confirm[offset] = value;

    assert!(client.process(CHANNEL_ID, &confirm).unwrap().is_empty());
    assert_eq!(client.negotiated(), None);
    assert_eq!(recorded(&events), [Event::Closed]);

    // Traffic on the failed channel is ignored, a valid confirmation included.
    assert!(client.process(CHANNEL_ID, &caps_confirm(0x29, 0)).unwrap().is_empty());
    assert!(client.process(CHANNEL_ID, &Z_ORDER_SYNC).unwrap().is_empty());
    assert_eq!(client.negotiated(), None);
    assert_eq!(recorded(&events), [Event::Closed]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §RAIL PDUs, which rejects every other PDU before the confirmation
#[test]
fn rail_pdus_before_the_confirmation_are_ignored() {
    let (handler, events) = handler(Vec::new(), Vec::new());
    let mut client = RailDvcClient::new(handler, 0);
    client.start(CHANNEL_ID).expect("start channel");

    assert!(client.process(CHANNEL_ID, &Z_ORDER_SYNC).unwrap().is_empty());

    assert!(recorded(&events).is_empty());
    assert_eq!(client.negotiated(), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §RAIL PDUs
#[test]
fn rail_pdus_after_the_confirmation_reach_the_handler_and_responses_are_sent_unchanged() {
    let activate = RailPdu::Activate(ActivatePdu {
        window_id: 0x0102_0304,
        enabled: true,
    });
    let (mut client, events) = negotiated_client(Vec::new(), vec![activate]);

    let messages = client.process(CHANNEL_ID, &Z_ORDER_SYNC).expect("process PDU");

    assert_eq!(
        recorded(&events),
        [Event::Pdu(RailPdu::ZOrderSync(ZOrderSyncPdu {
            window_id_marker: 0x2A
        }))]
    );
    // oracle: spec MS-RDPERP §2.2.2.6.1
    assert_eq!(
        encoded(&messages),
        [vec![
            0x02, 0x00, // TS_RAIL_ORDER_ACTIVATE
            0x09, 0x00, // orderLength
            0x04, 0x03, 0x02, 0x01, // windowId
            0x01, // enabled
        ]]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §Capability confirmation, which takes the place of the server handshake
#[test]
fn pdus_returned_on_establishment_are_sent() {
    let activate = RailPdu::Activate(ActivatePdu {
        window_id: 1,
        enabled: false,
    });
    let (handler, _) = handler(vec![activate.clone()], Vec::new());
    let mut client = RailDvcClient::new(handler, 0);
    client.start(CHANNEL_ID).expect("start channel");

    let messages = client
        .process(CHANNEL_ID, &caps_confirm(0x29, 0))
        .expect("process confirmation");

    assert_eq!(encoded(&messages), [encode_vec(&activate).unwrap()]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §RAIL, which drops messages shorter than the header
#[test]
fn malformed_messages_are_ignored() {
    let (mut client, events) = negotiated_client(Vec::new(), Vec::new());

    assert!(client.process(CHANNEL_ID, &[]).unwrap().is_empty());
    assert!(client.process(CHANNEL_ID, &[0x14]).unwrap().is_empty());
    assert!(client.process(CHANNEL_ID, &Z_ORDER_SYNC[..6]).unwrap().is_empty());

    assert!(recorded(&events).is_empty());
    assert!(client.negotiated().is_some());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §RAIL, which drops messages shorter than the header
#[test]
fn a_truncated_confirmation_header_leaves_the_negotiation_open() {
    let (handler, events) = handler(Vec::new(), Vec::new());
    let mut client = RailDvcClient::new(handler, 0);
    client.start(CHANNEL_ID).expect("start channel");

    assert!(client.process(CHANNEL_ID, &[0x29, 0x00]).unwrap().is_empty());
    assert!(client.process(CHANNEL_ID, &caps_confirm(0x29, 0)).unwrap().is_empty());

    assert!(matches!(recorded(&events).as_slice(), [Event::Established { .. }]));
}

// oracle: mutant a dynamic channel confirmation re-initializing RAIL the static handshake initialized, failing on the launch awaiting its result
#[test]
fn a_dynamic_channel_confirmation_keeps_the_static_initialization() {
    let mut client = RailClient::new(1, 1024, 768);
    client
        .queue_execute(ExecutePdu {
            flags: 0,
            executable: "app".to_owned(),
            working_directory: String::new(),
            arguments: String::new(),
        })
        .unwrap();
    client
        .process(&encode_vec(&RailPdu::Handshake(HandshakePdu { build_number: 1 })).unwrap())
        .unwrap();
    let launched: Vec<SvcMessage> = client.release_queued_after_handshake().unwrap().into();
    assert_eq!(launched.len(), 1);
    client.take_events();

    let messages: Vec<SvcMessage> = client
        .establish_dynamic_channel()
        .expect("the static initialization stands")
        .into();

    assert!(messages.is_empty());
    assert!(
        !client
            .take_events()
            .iter()
            .any(|event| matches!(event, RailEvent::Handshake { .. }))
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §RAIL
#[test]
fn closing_an_open_channel_notifies_the_handler_once() {
    let (mut client, events) = negotiated_client(Vec::new(), Vec::new());

    client.close(CHANNEL_ID);
    client.close(CHANNEL_ID);

    assert_eq!(recorded(&events), [Event::Closed]);
    assert_eq!(client.negotiated(), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §RAIL V2, Capability exchange
#[rstest]
#[case::no_flags(0, 0x00)]
#[case::flag_bit_0(1, 0x01)]
fn opening_the_v2_channel_advertises_version_2_capabilities(#[case] flags: u32, #[case] flags_byte: u8) {
    let (handler, events) = handler(Vec::new(), Vec::new());
    let mut client = RailV2DvcClient::new(handler, flags);

    let messages = client.start(CHANNEL_ID).expect("start channel");

    assert_eq!(
        encoded(&messages),
        [vec![
            0x00, 0x00, // pduType: capability advertisement
            0x18, 0x00, // pduLength: 24
            0x43, 0x41, 0x50, 0x53, // CAPS
            0x02, 0x00, 0x00, 0x00, // version 2
            0x14, 0x00, 0x00, 0x00, // length 20
            0x19, 0x00, // maxPduType 25
            0x32, 0x00, // reserved
            flags_byte, 0x00, 0x00, 0x00, // flags
        ]]
    );
    assert!(recorded(&events).is_empty());
}

/// A V2 capability confirmation whose signature, version, and length are garbage, which the client does not check.
fn v2_caps_confirm(max_pdu_type: u16, flags: u32) -> Vec<u8> {
    let mut pdu = vec![
        0x01, 0x00, // pduType: capability confirmation
        0x18, 0x00, // pduLength
        0xEE, 0xEE, 0xEE, 0xEE, // signature, not checked
        0xEE, 0xEE, 0xEE, 0xEE, // version, not checked
        0xEE, 0xEE, 0xEE, 0xEE, // length, not checked
    ];
    pdu.extend_from_slice(&max_pdu_type.to_le_bytes());
    pdu.extend_from_slice(&[0xEE, 0xEE]); // reserved
    pdu.extend_from_slice(&flags.to_le_bytes());
    pdu
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §RAIL V2, Capability exchange
#[test]
fn v2_confirmation_is_read_at_fixed_offsets_and_unlocks_server_pdus() {
    let (handler, events) = handler(Vec::new(), Vec::new());
    let mut client = RailV2DvcClient::new(handler, 1);
    client.start(CHANNEL_ID).expect("start channel");
    let window_delete = [
        0x04, 0x00, // RAIL_PDU_SC_WINDOW_DELETE
        0x08, 0x00, 0x11, 0x22, 0x33, 0x44,
    ];

    assert!(client.process(CHANNEL_ID, &window_delete).unwrap().is_empty());
    assert!(
        client
            .process(CHANNEL_ID, &v2_caps_confirm(0x19, 1))
            .unwrap()
            .is_empty()
    );
    assert!(client.process(CHANNEL_ID, &window_delete).unwrap().is_empty());

    assert_eq!(
        recorded(&events),
        [
            Event::Established {
                max_pdu_type: 0x19,
                flags: 1
            },
            Event::V2Pdu {
                pdu_type: 4, // WINDOW_DELETE
                pdu: window_delete.to_vec()
            },
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §RAIL V2
#[test]
fn short_v2_messages_are_ignored() {
    let (handler, events) = handler(Vec::new(), Vec::new());
    let mut client = RailV2DvcClient::new(handler, 0);
    client.start(CHANNEL_ID).expect("start channel");

    assert!(
        client
            .process(CHANNEL_ID, &v2_caps_confirm(0x19, 0)[..23])
            .unwrap()
            .is_empty()
    );
    assert!(
        client
            .process(CHANNEL_ID, &v2_caps_confirm(0x19, 0))
            .unwrap()
            .is_empty()
    );
    assert!(client.process(CHANNEL_ID, &[0x02, 0x00, 0x04]).unwrap().is_empty());
    client.close(CHANNEL_ID);

    assert_eq!(
        recorded(&events),
        [
            Event::Established {
                max_pdu_type: 0x19,
                flags: 0
            },
            Event::Closed,
        ]
    );
}

fn any_capability_set() -> impl Strategy<Value = CapabilitySet> {
    (
        any::<u32>(),
        any::<u16>(),
        any::<u16>(),
        any::<u32>(),
        proptest::collection::vec(any::<u8>(), 0..16),
    )
        .prop_map(|(version, max_pdu_type, reserved, flags, trailing)| CapabilitySet {
            version,
            max_pdu_type,
            reserved,
            flags,
            trailing,
        })
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn caps_advertise_round_trips(client_status_flags in any::<u32>(), capability in any_capability_set()) {
        let pdu = CapsAdvertisePdu { client_status_flags, capability };
        let bytes = encode_vec(&pdu).unwrap();
        prop_assert_eq!(decode::<CapsAdvertisePdu>(&bytes).unwrap(), pdu);
    }

    // oracle: property round-trip
    #[test]
    fn caps_confirm_round_trips(reserved in any::<u32>(), capability in any_capability_set()) {
        let pdu = CapsConfirmPdu { reserved, capability };
        let bytes = encode_vec(&pdu).unwrap();
        prop_assert_eq!(decode::<CapsConfirmPdu>(&bytes).unwrap(), pdu);
    }

    // oracle: property round-trip
    #[test]
    fn v2_caps_advertise_round_trips(capability in any_capability_set()) {
        let pdu = V2CapsAdvertisePdu { capability };
        let bytes = encode_vec(&pdu).unwrap();
        prop_assert_eq!(decode::<V2CapsAdvertisePdu>(&bytes).unwrap(), pdu);
    }

    // oracle: property round-trip
    #[test]
    fn v2_caps_confirm_round_trips(max_pdu_type in any::<u16>(), flags in any::<u32>()) {
        let pdu = V2CapsConfirmPdu { max_pdu_type, flags };
        let bytes = encode_vec(&pdu).unwrap();
        prop_assert_eq!(bytes.len(), 24);
        prop_assert_eq!(decode::<V2CapsConfirmPdu>(&bytes).unwrap(), pdu);
    }
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rail/PROTOCOL.md §Capability advertisement
proptest! {
    #[test]
    fn caps_advertise_never_carries_unadvertised_status_flags(flags in any::<u32>()) {
        let pdu = CapsAdvertisePdu::new(flags);
        prop_assert_eq!(pdu.client_status_flags & 0x0000_01F4, 0);
        prop_assert_eq!(pdu.capability.version, CAPABILITY_VERSION_1);
    }
}
