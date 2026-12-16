use std::sync::{Arc, Mutex};

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdsext::shell_execute::{
    ShellExecuteClient, ShellExecuteHandler, ShellExecutePdu, UriDecision, UriRequest, UriResponse,
};
use proptest::prelude::*;
use rstest::rstest;

use super::{CHANNEL_ID, encoded};

type Requests = Arc<Mutex<Vec<(u32, String)>>>;

struct RecordingHandler {
    requests: Requests,
    decision: UriDecision,
}

impl ShellExecuteHandler for RecordingHandler {
    fn uri_requested(&mut self, request_id: u32, uri: &str) -> UriDecision {
        self.requests.lock().unwrap().push((request_id, uri.to_owned()));
        self.decision
    }
}

fn started_client(decision: UriDecision) -> (ShellExecuteClient, Requests) {
    let requests = Requests::default();
    let mut client = ShellExecuteClient::new(Box::new(RecordingHandler {
        requests: Arc::clone(&requests),
        decision,
    }));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    (client, requests)
}

const SERVER_READY_V1: [u8; 16] = [
    0x01, 0x00, // SERVER_READY
    0x00, 0x00, // reserved
    0x10, 0x00, 0x00, 0x00, // pduLength
    0x00, 0x00, 0x01, 0x00, // protocolVersion 0x00010000
    0x00, 0x00, 0x00, 0x00, // protocolFlags
];

fn ready_client(decision: UriDecision) -> (ShellExecuteClient, Requests) {
    let (mut client, requests) = started_client(decision);
    client
        .process(CHANNEL_ID, &SERVER_READY_V1)
        .expect("process server ready");
    (client, requests)
}

/// Builds a URI request whose `pduLength` and `cbUri` match `uri`.
fn uri_request(request_id: u32, uri: &[u16]) -> Vec<u8> {
    let uri_size = u32::try_from(uri.len() * 2).unwrap();
    let mut pdu = vec![0x03, 0x00, 0x00, 0x00];
    pdu.extend_from_slice(&(uri_size + 16).to_le_bytes());
    pdu.extend_from_slice(&request_id.to_le_bytes());
    pdu.extend_from_slice(&uri_size.to_le_bytes());
    for unit in uri {
        pdu.extend_from_slice(&unit.to_le_bytes());
    }
    pdu
}

fn utf16(value: &str) -> Vec<u16> {
    value.encode_utf16().collect()
}

fn uri_response(request_id: u32, status: u16, reason: u16) -> Vec<u8> {
    let mut pdu = vec![
        0x04, 0x00, // URI_RESPONSE
        0x00, 0x00, // reserved
        0x10, 0x00, 0x00, 0x00, // pduLength
    ];
    pdu.extend_from_slice(&request_id.to_le_bytes());
    pdu.extend_from_slice(&status.to_le_bytes());
    pdu.extend_from_slice(&reason.to_le_bytes());
    pdu
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection
#[test]
fn server_ready_is_answered_with_a_version_1_client_ready() {
    let (mut client, _) = started_client(UriDecision::Launch);

    let replies = encoded(&client.process(CHANNEL_ID, &SERVER_READY_V1).expect("process PDU"));

    assert_eq!(
        replies,
        [vec![
            0x02, 0x00, // CLIENT_READY
            0x00, 0x00, // reserved
            0x10, 0x00, 0x00, 0x00, // pduLength
            0x00, 0x00, 0x01, 0x00, // protocolVersion 0x00010000
            0x00, 0x00, 0x00, 0x00, // protocolFlags
        ]]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, Server ready
#[test]
fn unsupported_server_version_gets_no_answer_and_requests_stay_refused() {
    let (mut client, requests) = started_client(UriDecision::Launch);
    let server_ready_v2 = [
        0x01, 0x00, 0x00, 0x00, // SERVER_READY, reserved
        0x10, 0x00, 0x00, 0x00, // pduLength
        0x00, 0x00, 0x02, 0x00, // protocolVersion 0x00020000
        0x00, 0x00, 0x00, 0x00, // protocolFlags
    ];

    let ready_replies = client.process(CHANNEL_ID, &server_ready_v2).expect("process PDU");
    let request_replies = encoded(
        &client
            .process(CHANNEL_ID, &uri_request(5, &utf16("https://example.com/")))
            .expect("process PDU"),
    );

    assert!(ready_replies.is_empty());
    assert_eq!(request_replies, [uri_response(5, 1, 3)]);
    assert!(requests.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, URI response
#[test]
fn uri_request_before_server_ready_is_refused_as_invalid() {
    let (mut client, requests) = started_client(UriDecision::Launch);

    let replies = encoded(
        &client
            .process(CHANNEL_ID, &uri_request(9, &utf16("https://example.com/")))
            .expect("process PDU"),
    );

    assert_eq!(replies, [uri_response(9, 1, 3)]);
    assert!(requests.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, URI request
#[test]
fn uri_request_reaches_the_handler() {
    let (mut client, requests) = ready_client(UriDecision::Launch);
    let request = [
        0x03, 0x00, 0x00, 0x00, // URI_REQUEST, reserved
        0x1A, 0x00, 0x00, 0x00, // pduLength
        0x2A, 0x00, 0x00, 0x00, // requestId
        0x0A, 0x00, 0x00, 0x00, // cbUri
        b'h', 0x00, b't', 0x00, b't', 0x00, b'p', 0x00, b':', 0x00, // uri "http:", no NUL
    ];

    client.process(CHANNEL_ID, &request).expect("process PDU");

    assert_eq!(*requests.lock().unwrap(), [(42, "http:".to_owned())]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, URI request (`cbUri` up to 0xFFFE)
#[test]
fn largest_uri_reaches_the_handler() {
    let (mut client, requests) = ready_client(UriDecision::Launch);
    let uri = [u16::from(b'a'); 0x7FFF];

    client.process(CHANNEL_ID, &uri_request(6, &uri)).expect("process PDU");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, 6);
    assert_eq!(requests[0].1.len(), 0x7FFF);
}

// oracle: mutant decoding the URI lossily instead of refusing an unpaired surrogate
#[test]
fn uri_with_an_unpaired_surrogate_is_refused_as_invalid() {
    let (mut client, requests) = ready_client(UriDecision::Launch);
    let request = uri_request(6, &[u16::from(b'a'), 0xD800, u16::from(b'b')]);

    let replies = encoded(&client.process(CHANNEL_ID, &request).expect("process PDU"));

    assert_eq!(replies, [uri_response(6, 1, 3)]);
    assert!(requests.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, URI response
#[rstest]
#[case::launched(UriDecision::Launch, 0, 0)]
#[case::not_allowed(UriDecision::NotAllowed, 1, 2)]
#[case::busy(UriDecision::Busy, 1, 4)]
#[case::not_scheduled(UriDecision::Failed, 1, 0)]
fn handler_decision_sets_the_response(#[case] decision: UriDecision, #[case] status: u16, #[case] reason: u16) {
    let (mut client, _) = ready_client(decision);

    let replies = encoded(
        &client
            .process(CHANNEL_ID, &uri_request(0x0102_0304, &utf16("https://example.com/")))
            .expect("process PDU"),
    );

    assert_eq!(replies, [uri_response(0x0102_0304, status, reason)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, URI request
#[rstest]
#[case::zero_request_id(uri_request(0, &utf16("https://example.com/")), 0)]
#[case::empty_uri(uri_request(6, &[]), 6)]
#[case::embedded_nul(uri_request(6, &[u16::from(b'a'), 0, u16::from(b'b')]), 6)]
#[case::odd_uri_size({
    let mut pdu = uri_request(6, &utf16("ab"));
    pdu.push(0x00);
    pdu[4] += 1; // pduLength
    pdu[12] += 1; // cbUri
    pdu
}, 6)]
#[case::length_past_uri({
    let mut pdu = uri_request(6, &utf16("ab"));
    pdu.extend_from_slice(&[0x61, 0x00]);
    pdu[4] += 2; // pduLength
    pdu
}, 6)]
#[case::shorter_than_request_id(vec![0x03, 0x00, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00], 0)]
#[case::uri_size_past_0xfffe(uri_request(6, &[u16::from(b'a'); 0x8000]), 6)]
fn malformed_uri_request_is_refused_as_invalid(#[case] request: Vec<u8>, #[case] echoed_request_id: u32) {
    let (mut client, requests) = ready_client(UriDecision::Launch);

    let replies = encoded(&client.process(CHANNEL_ID, &request).expect("process PDU"));

    assert_eq!(replies, [uri_response(echoed_request_id, 1, 3)]);
    assert!(requests.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, Header
#[rstest]
#[case::shorter_than_header(vec![0x03, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00])]
#[case::length_past_buffer({
    let mut pdu = uri_request(6, &utf16("ab"));
    pdu[4] += 2; // pduLength
    pdu
})]
#[case::length_below_header(vec![0x03, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00])]
fn pdu_with_a_malformed_header_is_dropped_without_an_answer(#[case] pdu: Vec<u8>) {
    let (mut client, requests) = ready_client(UriDecision::Launch);

    let replies = client.process(CHANNEL_ID, &pdu).expect("process PDU");

    assert!(replies.is_empty());
    assert!(requests.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, Header
#[test]
fn unknown_pdu_type_is_ignored() {
    let (mut client, _) = ready_client(UriDecision::Launch);
    let unknown = [
        0x07, 0x00, 0x00, 0x00, // pduType 7, reserved
        0x0C, 0x00, 0x00, 0x00, // pduLength
        0x01, 0x02, 0x03, 0x04, // body
    ];

    assert!(client.process(CHANNEL_ID, &unknown).expect("process PDU").is_empty());
}

// oracle: mutant keeping the server ready state when the channel reopens (each Windows App channel starts unready)
#[test]
fn reopened_channel_waits_for_a_new_server_ready() {
    let (mut client, _) = ready_client(UriDecision::Launch);
    client.close(CHANNEL_ID);
    client.start(CHANNEL_ID).expect("restart channel");

    let replies = encoded(
        &client
            .process(CHANNEL_ID, &uri_request(3, &utf16("https://example.com/")))
            .expect("process PDU"),
    );

    assert_eq!(replies, [uri_response(3, 1, 3)]);
}

fn any_uri() -> impl Strategy<Value = String> {
    // Any non-empty text without NUL that fits the 0xFFFE-byte cap.
    "[^\u{0}]{1,200}"
}

fn any_pdu() -> impl Strategy<Value = ShellExecutePdu> {
    prop_oneof![
        (any::<u32>(), any::<u32>()).prop_map(|(version, flags)| ShellExecutePdu::ServerReady { version, flags }),
        (any::<u32>(), any::<u32>()).prop_map(|(version, flags)| ShellExecutePdu::ClientReady { version, flags }),
        (1..=u32::MAX, any_uri())
            .prop_map(|(request_id, uri)| ShellExecutePdu::UriRequest(UriRequest { request_id, uri })),
        (any::<u32>(), any::<u16>(), any::<u16>()).prop_map(|(request_id, status, reason)| {
            ShellExecutePdu::UriResponse(UriResponse {
                request_id,
                status,
                reason,
            })
        }),
    ]
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn pdu_round_trips_through_encode_and_decode(pdu in any_pdu()) {
        let bytes = encode_vec(&pdu).expect("encode PDU");

        prop_assert_eq!(ironrdp_core::decode::<ShellExecutePdu>(&bytes).expect("decode PDU"), pdu);
    }
}
