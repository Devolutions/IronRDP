use std::sync::{Arc, Mutex};

use ironrdp_assistance::encomsp::client::{EncomspClient, EncomspClientHandler, EncomspClientMessages};
use ironrdp_assistance::encomsp::pdu::{
    ApplicationCreatedPdu, ApplicationFlags, ApplicationRemovedPdu, ChangeParticipantControlLevelPdu,
    ChangeParticipantControlLevelResponsePdu, ControlLevelFlags, DisconnectType, EncomspOrder, FilterFlags,
    FilterStateUpdatedPdu, GraphicsStreamPausedPdu, GraphicsStreamResumedPdu, OrderBatch, ParticipantCreatedPdu,
    ParticipantFlags, ParticipantRemovedPdu, ShowWindowPdu, UnknownOrder, WindowCreatedPdu, WindowFlags,
    WindowRegionUpdatePdu, WindowRemovedPdu,
};
use ironrdp_core::encode_vec;
use ironrdp_pdu::gcc::ChannelOptions;
use ironrdp_svc::{StaticVirtualChannel, SvcProcessor as _};

use super::{decoded, unicode};
use crate::assistance::assert_show_protocol;

/// Handler that records every notification, shared between clones.
#[derive(Debug, Clone, Default)]
struct Recorder(Arc<Mutex<Vec<EncomspOrder>>>);

impl Recorder {
    fn push(&self, order: impl Into<EncomspOrder>) {
        self.0.lock().unwrap().push(order.into());
    }

    fn take(&self) -> Vec<EncomspOrder> {
        core::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl EncomspClientHandler for Recorder {
    fn filter_state_updated(&mut self, pdu: FilterStateUpdatedPdu) {
        self.push(pdu);
    }

    fn application_created(&mut self, pdu: ApplicationCreatedPdu) {
        self.push(pdu);
    }

    fn application_removed(&mut self, pdu: ApplicationRemovedPdu) {
        self.push(pdu);
    }

    fn window_created(&mut self, pdu: WindowCreatedPdu) {
        self.push(pdu);
    }

    fn window_removed(&mut self, pdu: WindowRemovedPdu) {
        self.push(pdu);
    }

    fn window_region_updated(&mut self, pdu: WindowRegionUpdatePdu) {
        self.push(pdu);
    }

    fn participant_created(&mut self, pdu: ParticipantCreatedPdu) {
        self.push(pdu);
    }

    fn participant_removed(&mut self, pdu: ParticipantRemovedPdu) {
        self.push(pdu);
    }

    fn control_level_change_response(&mut self, pdu: ChangeParticipantControlLevelResponsePdu) {
        self.push(pdu);
    }

    fn graphics_stream_paused(&mut self) {
        self.push(GraphicsStreamPausedPdu);
    }

    fn graphics_stream_resumed(&mut self) {
        self.push(GraphicsStreamResumedPdu);
    }
}

fn client() -> (EncomspClient, Recorder) {
    let recorder = Recorder::default();
    (EncomspClient::new(Box::new(recorder.clone())), recorder)
}

fn message(orders: Vec<EncomspOrder>) -> Vec<u8> {
    encode_vec(&OrderBatch { orders }).expect("encode orders")
}

fn own_participant(participant_id: u32) -> ParticipantCreatedPdu {
    ParticipantCreatedPdu {
        participant_id,
        group_id: 0,
        flags: ParticipantFlags::MAY_VIEW | ParticipantFlags::IS_PARTICIPANT,
        friendly_name: unicode("me"),
    }
}

// oracle: spec MS-RDPEMC §2.1 (the static virtual channel is named "encomsp")
#[test]
fn channel_name_is_encomsp() {
    let (client, _) = client();
    assert_eq!(client.channel_name().as_str(), Some("encomsp"));
    assert_eq!(
        StaticVirtualChannel::new(client).channel_name().as_str(),
        Some("encomsp")
    );
}

// oracle: spec MS-RDPEMC §3.1.5.1 (each order type the sharing manager sends has its own processing rule)
#[test]
fn every_server_order_reaches_the_handler() {
    let (mut client, recorder) = client();

    let app_created = ApplicationCreatedPdu {
        flags: ApplicationFlags::SHARED,
        app_id: 10,
        name: unicode("calc"),
    };
    let window_created = WindowCreatedPdu {
        flags: WindowFlags::SHARED,
        app_id: 10,
        wnd_id: 20,
        name: unicode("Calculator"),
    };
    let region = WindowRegionUpdatePdu {
        left: 0,
        top: 0,
        right: 99,
        bottom: 49,
    };
    let other_participant = ParticipantCreatedPdu {
        participant_id: 3,
        group_id: 0,
        flags: ParticipantFlags::MAY_VIEW,
        friendly_name: unicode("bob"),
    };
    let removed = ParticipantRemovedPdu {
        participant_id: 3,
        disc_type: DisconnectType::PARTICIPANT,
        disc_code: 0,
    };
    let response = ChangeParticipantControlLevelResponsePdu {
        flags: ControlLevelFlags::REQUEST_VIEW,
        participant_id: 1,
        reason_code: 0,
    };

    let payload = message(vec![
        FilterStateUpdatedPdu {
            flags: FilterFlags::ENABLED,
        }
        .into(),
        app_created.clone().into(),
        window_created.clone().into(),
        region.into(),
        other_participant.clone().into(),
        removed.into(),
        response.into(),
        GraphicsStreamPausedPdu.into(),
        GraphicsStreamResumedPdu.into(),
        WindowRemovedPdu { wnd_id: 20 }.into(),
        ApplicationRemovedPdu { app_id: 10 }.into(),
    ]);

    let responses = client.process(&payload).expect("process server orders");
    assert!(responses.is_empty());

    assert_eq!(
        recorder.take(),
        [
            EncomspOrder::FilterStateUpdated(FilterStateUpdatedPdu {
                flags: FilterFlags::ENABLED
            }),
            EncomspOrder::ApplicationCreated(app_created),
            EncomspOrder::WindowCreated(window_created),
            EncomspOrder::WindowRegionUpdate(region),
            EncomspOrder::ParticipantCreated(other_participant),
            EncomspOrder::ParticipantRemoved(removed),
            EncomspOrder::ChangeParticipantControlLevelResponse(response),
            EncomspOrder::GraphicsStreamPaused(GraphicsStreamPausedPdu),
            EncomspOrder::GraphicsStreamResumed(GraphicsStreamResumedPdu),
            EncomspOrder::WindowRemoved(WindowRemovedPdu { wnd_id: 20 }),
            EncomspOrder::ApplicationRemoved(ApplicationRemovedPdu { app_id: 10 }),
        ]
    );
    assert_eq!(client.participant_id(), None);
}

// oracle: spec MS-RDPEMC §3.1.5.1 (a PDU of unknown type SHOULD be ignored)
// oracle: mutant guard against a participant acting on orders only a sharing manager receives
#[test]
fn unknown_and_participant_orders_are_ignored() {
    let (mut client, recorder) = client();
    let payload = message(vec![
        UnknownOrder {
            order_type: 0x0077,
            payload: vec![1, 2],
        }
        .into(),
        ShowWindowPdu { wnd_id: 1 }.into(),
        ChangeParticipantControlLevelPdu {
            flags: ControlLevelFlags::REQUEST_VIEW,
            participant_id: 1,
        }
        .into(),
        GraphicsStreamPausedPdu.into(),
    ]);

    assert!(client.process(&payload).expect("process orders").is_empty());
    assert_eq!(
        recorder.take(),
        [EncomspOrder::GraphicsStreamPaused(GraphicsStreamPausedPdu)]
    );
}

// oracle: mutant guard against orders before a malformed one being reported
#[test]
fn malformed_message_reports_nothing() {
    let (mut client, recorder) = client();
    let mut payload = message(vec![GraphicsStreamPausedPdu.into()]);
    payload.extend([0x02, 0x00, 0x08, 0x00, 0x01]); // truncated OD_APP_REMOVED

    assert!(client.process(&payload).is_err());
    assert!(recorder.take().is_empty());
}

fn assert_requested(messages: EncomspClientMessages, flags: ControlLevelFlags, participant_id: u32) {
    let expected: Vec<EncomspOrder> = vec![ChangeParticipantControlLevelPdu { flags, participant_id }.into()];
    assert_eq!(decoded(&Vec::from(messages)), [expected]);
}

// oracle: reference FreeRDP encomsp_main.c (channel options) and spec MS-RDPBCGR §3.1.5.2.1
#[test]
fn client_defines_the_channel_and_marks_its_messages_as_freerdp_does() {
    let (client, _recorder) = client();
    assert_eq!(
        client.channel_options(),
        ChannelOptions::INITIALIZED
            | ChannelOptions::ENCRYPT_RDP
            | ChannelOptions::COMPRESS_RDP
            | ChannelOptions::SHOW_PROTOCOL
    );
    assert_eq!(assert_show_protocol(client.request_control().into()), 1);
}

// oracle: mutant guard against a request naming a participant the sharing manager has not assigned
#[test]
fn control_requests_name_participant_0_before_an_id_is_assigned() {
    let (client, _recorder) = client();
    let interact = ControlLevelFlags::REQUEST_VIEW | ControlLevelFlags::REQUEST_INTERACT;
    assert_requested(client.request_control(), interact, 0);
}

// oracle: spec MS-RDPEMC §3.2.5.2.1 (IS_PARTICIPANT marks the order that describes the receiver) and §2.2.4.3
#[test]
fn control_requests_name_the_assigned_participant() {
    let (mut client, _recorder) = client();
    let interact = ControlLevelFlags::REQUEST_VIEW | ControlLevelFlags::REQUEST_INTERACT;

    client
        .process(&message(vec![own_participant(7).into()]))
        .expect("process participant created");
    assert_eq!(client.participant_id(), Some(7));

    assert_requested(client.request_control(), interact, 7);
    assert_requested(client.release_control(), ControlLevelFlags::REQUEST_VIEW, 7);
    let allow = ControlLevelFlags::REQUEST_VIEW | ControlLevelFlags::ALLOW_CONTROL_REQUESTS;
    assert_requested(client.change_control_level(allow), allow, 7);
}

// oracle: mutant guard against requests naming a participant the sharing manager removed
#[test]
fn own_participant_id_is_forgotten_when_removed() {
    let (mut client, _recorder) = client();
    client
        .process(&message(vec![own_participant(4).into()]))
        .expect("process participant created");
    assert_eq!(client.participant_id(), Some(4));

    let other_removed = ParticipantRemovedPdu {
        participant_id: 5,
        disc_type: DisconnectType::HOST,
        disc_code: 0,
    };
    client
        .process(&message(vec![other_removed.into()]))
        .expect("process other participant removed");
    assert_eq!(client.participant_id(), Some(4));

    let own_removed = ParticipantRemovedPdu {
        participant_id: 4,
        disc_type: DisconnectType::HOST,
        disc_code: 0,
    };
    client
        .process(&message(vec![own_removed.into()]))
        .expect("process own participant removed");
    assert_eq!(client.participant_id(), None);
}

// oracle: spec MS-RDPEMC §4.2.2 (Request Show Window capture)
#[test]
fn show_window_request_has_spec_layout() {
    let messages = Vec::from(EncomspClient::show_window(1_835_926));
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].encode_unframed_pdu().expect("encode show window"),
        [0x06, 0x00, 0x08, 0x00, 0x96, 0x03, 0x1C, 0x00]
    );
}
