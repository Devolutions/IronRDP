use std::sync::{Arc, Mutex};

use ironrdp_core::{DecodeErrorKind, encode_vec};
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdsext::named_pipe::client::{NamedPipeClient, NamedPipeHandler};
use ironrdp_rdsext::named_pipe::pdu::{NamedPipePdu, PipeId, PipeName};
use proptest::prelude::*;

use super::{CHANNEL_ID, dvc_payloads, encoded};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Ready(u32),
    OpenPipeResult(PipeId, u32),
    Connected(PipeId),
    Disconnected(PipeId),
    Message(PipeId, Vec<u8>),
    ChannelClosed,
}

struct RecordingHandler {
    events: Arc<Mutex<Vec<Event>>>,
}

impl NamedPipeHandler for RecordingHandler {
    fn ready(&mut self, version: u32) {
        self.events.lock().unwrap().push(Event::Ready(version));
    }

    fn open_pipe_result(&mut self, pipe_id: PipeId, hresult: u32) {
        self.events
            .lock()
            .unwrap()
            .push(Event::OpenPipeResult(pipe_id, hresult));
    }

    fn pipe_connected(&mut self, pipe_id: PipeId) {
        self.events.lock().unwrap().push(Event::Connected(pipe_id));
    }

    fn pipe_disconnected(&mut self, pipe_id: PipeId) {
        self.events.lock().unwrap().push(Event::Disconnected(pipe_id));
    }

    fn message_received(&mut self, pipe_id: PipeId, data: &[u8]) {
        self.events.lock().unwrap().push(Event::Message(pipe_id, data.to_vec()));
    }

    fn channel_closed(&mut self) {
        self.events.lock().unwrap().push(Event::ChannelClosed);
    }
}

const SERVER_READY_V1: [u8; 14] = [
    0x01, 0x00, // SERVER_READY
    0x0E, 0x00, 0x00, 0x00, // pduLength
    0x01, 0x00, 0x00, 0x00, // version 1
    0x00, 0x00, 0x00, 0x00, // flags
];

const CLIENT_READY_V1: [u8; 14] = [
    0x02, 0x00, // CLIENT_READY
    0x0E, 0x00, 0x00, 0x00, // pduLength
    0x01, 0x00, 0x00, 0x00, // version 1
    0x00, 0x00, 0x00, 0x00, // flags
];

fn started_client() -> (NamedPipeClient, Arc<Mutex<Vec<Event>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let handler = RecordingHandler {
        events: Arc::clone(&events),
    };
    let mut client = NamedPipeClient::new(Box::new(handler));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    (client, events)
}

fn ready_client() -> (NamedPipeClient, Arc<Mutex<Vec<Event>>>) {
    let (mut client, events) = started_client();
    process(&mut client, &SERVER_READY_V1);
    events.lock().unwrap().clear();
    (client, events)
}

fn process(client: &mut NamedPipeClient, payload: &[u8]) -> Vec<Vec<u8>> {
    encoded(&client.process(CHANNEL_ID, payload).expect("process PDU"))
}

fn pipe_name(name: &str) -> PipeName {
    PipeName::new(name.to_owned()).expect("valid pipe name")
}

fn share(client: &mut NamedPipeClient, name: &str) -> PipeId {
    client.share_pipe(pipe_name(name), 0).expect("share pipe").0
}

fn server_pdu(pdu: NamedPipePdu) -> Vec<u8> {
    encode_vec(&pdu).expect("encode server PDU")
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, which answers a server ready PDU with a client ready PDU
#[test]
fn server_ready_is_answered_with_client_ready() {
    let (mut client, events) = started_client();

    let replies = process(&mut client, &SERVER_READY_V1);

    assert_eq!(replies, [CLIENT_READY_V1.to_vec()]);
    assert_eq!(client.negotiated_version(), Some(1));
    assert_eq!(*events.lock().unwrap(), [Event::Ready(1)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, which answers with the lower version and no flags
#[test]
fn client_ready_caps_the_version_at_1_and_clears_the_flags() {
    let (mut client, _) = started_client();
    let server_ready = [
        0x01, 0x00, // SERVER_READY
        0x0E, 0x00, 0x00, 0x00, // pduLength
        0x05, 0x00, 0x00, 0x00, // version 5
        0xFF, 0xFF, 0xFF, 0xFF, // every flag
    ];

    let replies = process(&mut client, &server_ready);

    assert_eq!(replies, [CLIENT_READY_V1.to_vec()]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, where version 0 disables the channel
#[test]
fn server_ready_with_version_0_disables_the_channel() {
    let (mut client, _) = started_client();
    let server_ready = [
        0x01, 0x00, // SERVER_READY
        0x0E, 0x00, 0x00, 0x00, // pduLength
        0x00, 0x00, 0x00, 0x00, // version 0
        0x00, 0x00, 0x00, 0x00, // flags
    ];

    let replies = process(&mut client, &server_ready);

    assert!(replies.is_empty());
    assert!(client.share_pipe(pipe_name("pipe"), 0).is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, which accepts a nonzero server ready PDU only while waiting for it
#[test]
fn second_server_ready_is_not_answered() {
    let (mut client, _) = ready_client();

    let replies = process(&mut client, &SERVER_READY_V1);

    assert!(replies.is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Header, which rejects a pduLength different from the buffer size
#[test]
fn pdu_whose_length_differs_from_the_buffer_is_ignored() {
    let (mut client, events) = started_client();
    let mut padded = SERVER_READY_V1.to_vec();
    padded.push(0x00);

    let replies = process(&mut client, &padded);

    assert!(replies.is_empty());
    assert!(events.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, which rejects other server PDUs until the channel is ready
#[test]
fn pdus_before_server_ready_are_ignored() {
    let (mut client, events) = started_client();

    process(&mut client, &server_pdu(NamedPipePdu::Connected { pipe_id: PipeId(0) }));

    assert!(events.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, Open pipe (type 4)
#[test]
fn sharing_a_pipe_sends_an_open_pipe_request() {
    let (mut client, _) = ready_client();

    let (pipe_id, messages) = client.share_pipe(pipe_name("ab"), 0x1234).expect("share pipe");

    assert_eq!(pipe_id, PipeId(0));
    assert_eq!(
        dvc_payloads(&messages),
        [vec![
            0x04, 0x00, // OPEN_PIPE
            0x12, 0x00, 0x00, 0x00, // pduLength: 14 + 2 * length
            0x00, 0x00, // pipeId
            0x34, 0x12, 0x00, 0x00, // targetProcessId
            0x02, 0x00, // pipeNameLength in code units
            0x61, 0x00, 0x62, 0x00, // "ab" in UTF-16 without a terminator
        ]]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, which assigns the lowest identifier not in use
#[test]
fn pipe_identifiers_reuse_the_lowest_free_slot() {
    let (mut client, _) = ready_client();
    share(&mut client, "a");
    let second = share(&mut client, "b");
    share(&mut client, "c");
    client.close_pipe(second).expect("close pipe");

    let reused = share(&mut client, "d");

    assert_eq!(reused, PipeId(1));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, which refuses a name already shared
#[test]
fn sharing_the_same_name_twice_fails() {
    let (mut client, _) = ready_client();
    share(&mut client, "pipe");

    assert!(client.share_pipe(pipe_name("pipe"), 0).is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, where a failure HRESULT removes the pipe
#[test]
fn failed_open_pipe_result_removes_the_pipe() {
    let (mut client, events) = ready_client();
    let pipe_id = share(&mut client, "pipe");

    process(
        &mut client,
        &server_pdu(NamedPipePdu::OpenPipeResult {
            pipe_id,
            hresult: 0x8007_0002,
        }),
    );

    assert_eq!(*events.lock().unwrap(), [Event::OpenPipeResult(pipe_id, 0x8007_0002)]);
    assert_eq!(client.pipe_id("pipe"), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, where the open wait timing out removes the pipe without a close pipe PDU
#[test]
fn abandoning_a_pending_open_forgets_the_pipe() {
    let (mut client, _events) = ready_client();
    let pipe_id = share(&mut client, "pipe");

    assert!(client.abandon_pipe(pipe_id));

    assert_eq!(client.pipe_id("pipe"), None);
    // The slot is free again, so the next share reuses it.
    assert_eq!(share(&mut client, "other"), pipe_id);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, where only the open wait times out
#[test]
fn abandoning_an_answered_pipe_keeps_it() {
    let (mut client, _events) = ready_client();
    let pipe_id = share(&mut client, "pipe");
    process(
        &mut client,
        &server_pdu(NamedPipePdu::OpenPipeResult { pipe_id, hresult: 0 }),
    );

    assert!(!client.abandon_pipe(pipe_id));

    assert_eq!(client.pipe_id("pipe"), Some(pipe_id));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, which ignores a second open pipe result for the same pipe
#[test]
fn second_open_pipe_result_is_ignored() {
    let (mut client, events) = ready_client();
    let pipe_id = share(&mut client, "pipe");
    let success = server_pdu(NamedPipePdu::OpenPipeResult { pipe_id, hresult: 0 });
    process(&mut client, &success);

    process(
        &mut client,
        &server_pdu(NamedPipePdu::OpenPipeResult {
            pipe_id,
            hresult: 0x8000_4005,
        }),
    );

    assert_eq!(*events.lock().unwrap(), [Event::OpenPipeResult(pipe_id, 0)]);
    assert_eq!(client.pipe_id("pipe"), Some(pipe_id));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, Connected, Disconnected, and Message (types 7 to 9)
#[test]
fn server_pipe_events_reach_the_handler() {
    let (mut client, events) = ready_client();
    let pipe_id = share(&mut client, "pipe");
    let message = [
        0x09, 0x00, // MESSAGE
        0x0D, 0x00, 0x00, 0x00, // pduLength
        0x00, 0x00, // pipeId
        0x03, 0x00, // messageSize
        0xAA, 0xBB, 0xCC, // message
    ];

    process(&mut client, &server_pdu(NamedPipePdu::Connected { pipe_id }));
    process(&mut client, &message);
    process(&mut client, &server_pdu(NamedPipePdu::Disconnected { pipe_id }));

    assert_eq!(
        *events.lock().unwrap(),
        [
            Event::Connected(pipe_id),
            Event::Message(pipe_id, vec![0xAA, 0xBB, 0xCC]),
            Event::Disconnected(pipe_id),
        ]
    );
    assert_eq!(client.pipe_id("pipe"), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, which ignores PDUs for unknown pipes
#[test]
fn message_for_an_unknown_pipe_is_ignored() {
    let (mut client, events) = ready_client();

    process(
        &mut client,
        &server_pdu(NamedPipePdu::Message {
            pipe_id: PipeId(7),
            data: vec![0x01],
        }),
    );

    assert!(events.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, where a message PDU is at least 11 bytes
#[test]
fn message_pdu_shorter_than_11_bytes_is_rejected() {
    let empty_message = [
        0x09, 0x00, // MESSAGE
        0x0A, 0x00, 0x00, 0x00, // pduLength
        0x00, 0x00, // pipeId
        0x00, 0x00, // messageSize
    ];

    let error = ironrdp_core::decode::<NamedPipePdu>(&empty_message).expect_err("short message");

    assert!(matches!(
        error.kind(),
        DecodeErrorKind::InvalidField { field: "pduLength", .. }
    ));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, where messageSize bytes must follow the fixed fields
#[test]
fn message_size_past_the_pdu_is_rejected() {
    let truncated = [
        0x09, 0x00, // MESSAGE
        0x0B, 0x00, 0x00, 0x00, // pduLength
        0x00, 0x00, // pipeId
        0x02, 0x00, // messageSize claims 2 bytes
        0xAA, // only 1 present
    ];

    assert!(ironrdp_core::decode::<NamedPipePdu>(&truncated).is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, Close pipe (type 6), sent even for an unknown identifier
#[test]
fn closing_a_pipe_sends_a_close_pipe_request() {
    let (mut client, _) = ready_client();

    let messages = client.close_pipe(PipeId(0x0102)).expect("close pipe");

    assert_eq!(
        dvc_payloads(&messages),
        [vec![
            0x06, 0x00, // CLOSE_PIPE
            0x08, 0x00, 0x00, 0x00, // pduLength
            0x02, 0x01, // pipeId
        ]]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, Message (type 9)
#[test]
fn local_pipe_data_is_sent_as_a_message() {
    let (mut client, _) = ready_client();
    let pipe_id = share(&mut client, "pipe");

    let messages = client.send_message(pipe_id, vec![0x10, 0x20]).expect("send message");

    assert_eq!(
        dvc_payloads(&messages),
        [vec![
            0x09, 0x00, // MESSAGE
            0x0C, 0x00, 0x00, 0x00, // pduLength
            0x00, 0x00, // pipeId
            0x02, 0x00, // messageSize
            0x10, 0x20, // message
        ]]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, where the client sends messages of at most 65,535 bytes
#[test]
fn message_larger_than_65535_bytes_is_refused() {
    let (mut client, _) = ready_client();
    let pipe_id = share(&mut client, "pipe");

    assert!(client.send_message(pipe_id, vec![0; 0x1_0000]).is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, Message (type 9), whose PDU is at least 11 bytes long
#[test]
fn empty_message_is_refused() {
    let (mut client, _) = ready_client();
    let pipe_id = share(&mut client, "pipe");

    assert!(client.send_message(pipe_id, Vec::new()).is_err());
    assert!(
        encode_vec(&NamedPipePdu::Message {
            pipe_id,
            data: Vec::new(),
        })
        .is_err()
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, Message (type 9), whose PDU is at least 11 bytes long
#[test]
fn one_byte_message_is_sent() {
    let (mut client, _) = ready_client();
    let pipe_id = share(&mut client, "pipe");

    let messages = client.send_message(pipe_id, vec![0xAB]).expect("send message");

    assert_eq!(dvc_payloads(&messages)[0].len(), 11);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, Initialize (type 3)
#[test]
fn uia_initialize_carries_the_fixed_value_and_the_machine_id() {
    let (client, _) = ready_client();
    let machine_id = [0x11; 16];

    let messages = client.initialize_uia(machine_id).expect("initialize");

    let mut expected = vec![
        0x03, 0x00, // INITIALIZE
        0x26, 0x00, 0x00, 0x00, // pduLength
    ];
    expected.extend_from_slice(&[
        0xEA, 0xE2, 0xAA, 0x33, 0xB3, 0x08, 0xF2, 0x44, 0x85, 0xE3, 0xD8, 0xC4, 0x70, 0xF5, 0x03, 0x93,
    ]);
    expected.extend_from_slice(&machine_id);
    assert_eq!(dvc_payloads(&messages), [expected]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior, which drops every shared pipe when the channel closes
#[test]
fn closing_the_channel_drops_every_pipe() {
    let (mut client, events) = ready_client();
    share(&mut client, "pipe");

    client.close(CHANNEL_ID);

    assert_eq!(*events.lock().unwrap(), [Event::ChannelClosed]);
    assert_eq!(client.pipe_id("pipe"), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, PDUs, where a pipe name is at most 256 code units
#[test]
fn pipe_name_longer_than_256_units_is_refused() {
    assert!(PipeName::new("a".repeat(256)).is_ok());
    assert!(PipeName::new("a".repeat(257)).is_err());
}

// oracle: mutant PipeName::new accepting a name that cannot round-trip through its encoding
#[test]
fn pipe_name_with_a_nul_is_refused() {
    assert!(PipeName::new("a\0b".to_owned()).is_err());
}

fn any_pdu() -> impl Strategy<Value = NamedPipePdu> {
    let pipe_id = any::<u16>().prop_map(PipeId);
    let name = "[^\u{0}]{0,32}".prop_map(|name| PipeName::new(name).expect("generated name is valid"));
    prop_oneof![
        (any::<u32>(), any::<u32>()).prop_map(|(version, flags)| NamedPipePdu::ServerReady { version, flags }),
        (any::<u32>(), any::<u32>()).prop_map(|(version, flags)| NamedPipePdu::ClientReady { version, flags }),
        (any::<[u8; 16]>(), any::<[u8; 16]>())
            .prop_map(|(fixed, machine_id)| NamedPipePdu::Initialize { fixed, machine_id }),
        (pipe_id.clone(), any::<u32>(), name).prop_map(|(pipe_id, target_process_id, pipe_name)| {
            NamedPipePdu::OpenPipe {
                pipe_id,
                target_process_id,
                pipe_name,
            }
        }),
        (pipe_id.clone(), any::<u32>())
            .prop_map(|(pipe_id, hresult)| NamedPipePdu::OpenPipeResult { pipe_id, hresult }),
        pipe_id.clone().prop_map(|pipe_id| NamedPipePdu::ClosePipe { pipe_id }),
        pipe_id.clone().prop_map(|pipe_id| NamedPipePdu::Connected { pipe_id }),
        pipe_id
            .clone()
            .prop_map(|pipe_id| NamedPipePdu::Disconnected { pipe_id }),
        (pipe_id, proptest::collection::vec(any::<u8>(), 1..64))
            .prop_map(|(pipe_id, data)| NamedPipePdu::Message { pipe_id, data }),
    ]
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn pdu_round_trips_through_encode_and_decode(pdu in any_pdu()) {
        let bytes = encode_vec(&pdu).expect("encode PDU");

        prop_assert_eq!(ironrdp_core::decode::<NamedPipePdu>(&bytes).expect("decode PDU"), pdu);
    }
}
