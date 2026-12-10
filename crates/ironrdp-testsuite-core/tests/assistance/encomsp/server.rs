use std::sync::{Arc, Mutex};

use ironrdp_assistance::encomsp::pdu::{
    ChangeParticipantControlLevelPdu, ControlLevelFlags, EncomspOrder, FilterFlags, FilterStateUpdatedPdu,
    GraphicsStreamPausedPdu, OrderBatch, ParticipantCreatedPdu, ParticipantFlags, ShowWindowPdu, UnknownOrder,
};
use ironrdp_assistance::encomsp::server::{EncomspServer, EncomspServerHandler};
use ironrdp_core::encode_vec;
use ironrdp_pdu::gcc::ChannelOptions;
use ironrdp_svc::SvcProcessor as _;

use super::{decoded, unicode};
use crate::assistance::assert_show_protocol;

/// Handler that records every request and grants control level changes, shared between clones.
#[derive(Debug, Clone, Default)]
struct Recorder(Arc<Mutex<Vec<EncomspOrder>>>);

impl Recorder {
    fn take(&self) -> Vec<EncomspOrder> {
        core::mem::take(&mut *self.0.lock().unwrap())
    }
}

fn granted(pdu: ChangeParticipantControlLevelPdu) -> ParticipantCreatedPdu {
    let mut flags = ParticipantFlags::empty();
    if pdu.flags.contains(ControlLevelFlags::REQUEST_VIEW) {
        flags |= ParticipantFlags::MAY_VIEW;
    }
    if pdu.flags.contains(ControlLevelFlags::REQUEST_INTERACT) {
        flags |= ParticipantFlags::MAY_INTERACT;
    }
    ParticipantCreatedPdu {
        participant_id: pdu.participant_id,
        group_id: 0,
        flags,
        friendly_name: unicode("viewer"),
    }
}

impl EncomspServerHandler for Recorder {
    fn change_participant_control_level(&mut self, pdu: ChangeParticipantControlLevelPdu) -> Vec<EncomspOrder> {
        self.0.lock().unwrap().push(pdu.into());
        vec![granted(pdu).into()]
    }

    fn show_window(&mut self, pdu: ShowWindowPdu) -> Vec<EncomspOrder> {
        self.0.lock().unwrap().push(pdu.into());
        Vec::new()
    }
}

/// Handler that keeps the default show window behavior.
#[derive(Debug)]
struct DenyAll;

impl EncomspServerHandler for DenyAll {
    fn change_participant_control_level(&mut self, _pdu: ChangeParticipantControlLevelPdu) -> Vec<EncomspOrder> {
        Vec::new()
    }
}

fn server() -> (EncomspServer, Recorder) {
    let recorder = Recorder::default();
    (EncomspServer::new(Box::new(recorder.clone())), recorder)
}

// oracle: spec MS-RDPEMC §2.1 (the static virtual channel is named "encomsp"); reference FreeRDP encomsp_main.c
// (channel options)
#[test]
fn channel_name_is_encomsp() {
    let (server, _) = server();
    assert_eq!(server.channel_name().as_str(), Some("encomsp"));
    assert_eq!(
        server.channel_options(),
        ChannelOptions::INITIALIZED
            | ChannelOptions::ENCRYPT_RDP
            | ChannelOptions::COMPRESS_RDP
            | ChannelOptions::SHOW_PROTOCOL
    );
}

// oracle: reference FreeRDP encomsp_main.c (CHANNEL_OPTION_SHOW_PROTOCOL) and spec MS-RDPBCGR §3.1.5.2.1
#[test]
fn encoded_orders_carry_show_protocol_in_every_chunk() {
    let participant = ParticipantCreatedPdu {
        participant_id: 1,
        group_id: 0,
        flags: ParticipantFlags::MAY_VIEW,
        friendly_name: unicode(&"n".repeat(1024)),
    };
    let messages = EncomspServer::encode_orders(vec![participant.into()]);
    assert!(
        1 < assert_show_protocol(messages.into()),
        "the order spans several chunks"
    );
}

// oracle: spec MS-RDPEMC §4.2.1 (Request Control Level Change capture) and §3.3.5.2.3 (a granted request is answered with a Participant-Created PDU)
#[test]
fn control_level_request_reaches_the_handler_and_its_answer_is_sent() {
    let (mut server, recorder) = server();
    let request = ChangeParticipantControlLevelPdu {
        flags: ControlLevelFlags::REQUEST_VIEW | ControlLevelFlags::REQUEST_INTERACT,
        participant_id: 0,
    };

    let responses = server
        .process(&[0x09, 0x00, 0x0A, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00])
        .expect("process control level request");

    assert_eq!(recorder.take(), [EncomspOrder::ChangeParticipantControlLevel(request)]);
    let expected: Vec<EncomspOrder> = vec![granted(request).into()];
    assert_eq!(decoded(&responses), [expected]);
}

// oracle: mutant guard against the answers to one message being split or reordered
#[test]
fn several_requests_in_one_message_are_answered_in_one_message() {
    let (mut server, recorder) = server();
    let first = ChangeParticipantControlLevelPdu {
        flags: ControlLevelFlags::REQUEST_VIEW,
        participant_id: 1,
    };
    let second = ChangeParticipantControlLevelPdu {
        flags: ControlLevelFlags::REQUEST_VIEW | ControlLevelFlags::REQUEST_INTERACT,
        participant_id: 2,
    };
    let payload = encode_vec(&OrderBatch {
        orders: vec![
            first.into(),
            ShowWindowPdu { wnd_id: 9 }.into(),
            UnknownOrder {
                order_type: 0x00EE,
                payload: Vec::new(),
            }
            .into(),
            second.into(),
        ],
    })
    .expect("encode requests");

    let responses = server.process(&payload).expect("process requests");

    assert_eq!(
        recorder.take(),
        [
            EncomspOrder::ChangeParticipantControlLevel(first),
            EncomspOrder::ShowWindow(ShowWindowPdu { wnd_id: 9 }),
            EncomspOrder::ChangeParticipantControlLevel(second),
        ]
    );
    let expected: Vec<EncomspOrder> = vec![granted(first).into(), granted(second).into()];
    assert_eq!(decoded(&responses), [expected]);
}

// oracle: mutant guard against a sharing manager acting on orders only a participant receives
#[test]
fn sharing_manager_orders_from_the_client_are_ignored() {
    let (mut server, recorder) = server();
    let payload = encode_vec(&OrderBatch {
        orders: vec![
            GraphicsStreamPausedPdu.into(),
            FilterStateUpdatedPdu {
                flags: FilterFlags::ENABLED,
            }
            .into(),
        ],
    })
    .expect("encode orders");

    assert!(server.process(&payload).expect("process orders").is_empty());
    assert!(recorder.take().is_empty());
}

// oracle: mutant guard against a default handler answering a Show Window PDU it did not act on
#[test]
fn default_show_window_handling_sends_nothing() {
    let mut server = EncomspServer::new(Box::new(DenyAll));
    let responses = server
        .process(&[0x06, 0x00, 0x08, 0x00, 0x96, 0x03, 0x1C, 0x00])
        .expect("process show window");
    assert!(responses.is_empty());
}

// oracle: mutant guard against requests before a malformed order being reported
#[test]
fn malformed_message_is_rejected_before_any_request_is_reported() {
    let (mut server, recorder) = server();
    let payload = [
        0x09, 0x00, 0x0A, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, // OD_PARTICIPANT_CTRL_CHANGE
        0x09, 0x00, 0x09, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, // Length too small for the fields
    ];
    assert!(server.process(&payload).is_err());
    assert!(recorder.take().is_empty());
}

// oracle: mutant guard against an empty orders list producing an empty channel message
#[test]
fn encode_orders_sends_nothing_for_no_order() {
    assert!(Vec::from(EncomspServer::encode_orders(Vec::new())).is_empty());
}

// oracle: property round-trip
#[test]
fn encode_orders_packs_orders_in_one_message() {
    let orders: Vec<EncomspOrder> = vec![
        FilterStateUpdatedPdu {
            flags: FilterFlags::empty(),
        }
        .into(),
        ParticipantCreatedPdu {
            participant_id: 0,
            group_id: 0,
            flags: ParticipantFlags::IS_PARTICIPANT,
            friendly_name: unicode("TESTUSER02"),
        }
        .into(),
    ];
    let messages = Vec::from(EncomspServer::encode_orders(orders.clone()));
    assert_eq!(decoded(&messages), [orders]);
}
