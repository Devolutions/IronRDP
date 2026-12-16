use std::sync::{Arc, Mutex};

use ironrdp_core::{decode, encode_vec};
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_teamsredir::serde_json::json;
use ironrdp_teamsredir::slimcore::{
    ClientHello, ClientMessage, PongState, ServerMessage, SlimCoreClient, SlimCoreHandler, VmHello,
};
use proptest::prelude::*;
use rstest::rstest;

use super::{CHANNEL_ID, dvc_payloads, encoded};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Hello(VmHello),
    Goodbye,
    SlimCore(Vec<u8>),
}

struct RecordingHandler {
    events: Arc<Mutex<Vec<Event>>>,
    state: PongState,
}

impl SlimCoreHandler for RecordingHandler {
    fn vm_hello(&mut self, hello: VmHello) {
        self.events.lock().unwrap().push(Event::Hello(hello));
    }

    fn load_state(&mut self) -> PongState {
        self.state
    }

    fn vm_goodbye(&mut self) {
        self.events.lock().unwrap().push(Event::Goodbye);
    }

    fn slimcore_message(&mut self, message: Vec<u8>) {
        self.events.lock().unwrap().push(Event::SlimCore(message));
    }
}

fn started_client(state: PongState) -> (SlimCoreClient, Arc<Mutex<Vec<Event>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut client = SlimCoreClient::new(Box::new(RecordingHandler {
        events: Arc::clone(&events),
        state,
    }));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    (client, events)
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Client messages
#[test]
fn ping_is_answered_with_pong_echoing_the_timestamp_and_load_state() {
    let (mut client, events) = started_client(PongState::LOADED);

    let replies = client
        .process(
            CHANNEL_ID,
            br#"{"contentType":"scpie","messageName":"Ping","timestamp":1733580000123}"#,
        )
        .expect("process ping");

    assert_eq!(
        encoded(&replies),
        [br#"{"contentType":"scpie","messageName":"Pong","timestamp":1733580000123,"state":1}"#.to_vec()]
    );
    assert!(events.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Server messages
#[rstest]
#[case::fractional_timestamp(&br#"{"contentType":"scpie","messageName":"Ping","timestamp":1.5}"#[..])]
#[case::missing_timestamp(&br#"{"contentType":"scpie","messageName":"Ping"}"#[..])]
#[case::string_timestamp(&br#"{"contentType":"scpie","messageName":"Ping","timestamp":"1"}"#[..])]
fn malformed_ping_is_ignored(#[case] message: &[u8]) {
    let (mut client, events) = started_client(PongState::LOADED);

    let replies = client.process(CHANNEL_ID, message).expect("process ping");

    assert!(replies.is_empty());
    assert!(events.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Server messages
#[test]
fn vm_hello_reaches_the_handler_with_its_optional_members() {
    let (mut client, events) = started_client(PongState::NOT_LOADED);

    let replies = client
        .process(
            CHANNEL_ID,
            br#"{"contentType":"scpie","messageName":"VMHello","requestId":42,"version":"2024.1.1","loadTimeoutMs":30000}"#,
        )
        .expect("process hello");

    assert!(replies.is_empty());
    let events = events.lock().unwrap();
    let [Event::Hello(hello)] = events.as_slice() else {
        panic!("expected one VMHello, got {events:?}");
    };
    assert_eq!(hello.request_id, 42);
    assert_eq!(hello.version, "2024.1.1");
    assert_eq!(hello.other.get("loadTimeoutMs"), Some(&json!(30000)));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Framing and §Server messages
#[rstest]
#[case::reordered_members(&br#"{"messageName":"VMHello","contentType":"scpie","requestId":1,"version":"1"}"#[..])]
#[case::whitespace(&br#"{ "contentType":"scpie","messageName":"VMHello","requestId":1,"version":"1"}"#[..])]
#[case::missing_version(&br#"{"contentType":"scpie","messageName":"VMHello","requestId":1}"#[..])]
#[case::request_id_beyond_32_bits(&br#"{"contentType":"scpie","messageName":"VMHello","requestId":4294967296,"version":"1"}"#[..])]
#[case::unrelated_message(&br#"{"type":"callStart","id":3}"#[..])]
fn other_messages_pass_through_to_slimcore_unchanged(#[case] message: &[u8]) {
    let (mut client, events) = started_client(PongState::LOADED);

    let replies = client.process(CHANNEL_ID, message).expect("process message");

    assert!(replies.is_empty());
    assert_eq!(*events.lock().unwrap(), [Event::SlimCore(message.to_vec())]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Server messages
#[test]
fn vm_goodbye_unloads_slimcore() {
    let (mut client, events) = started_client(PongState::LOADED);

    client
        .process(CHANNEL_ID, br#"{"contentType":"scpie","messageName":"VMGoodbye"}"#)
        .expect("process goodbye");

    assert_eq!(*events.lock().unwrap(), [Event::Goodbye]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Client messages
#[test]
fn client_hello_writes_members_in_order_and_omits_unset_ones() {
    let hello = ClientHello {
        request_id: 42,
        platform: "win32".to_owned(),
        vdi_vendor: 3,
        load_errc: Some(17),
        rd_client_version: "2.0.1747.0".to_owned(),
        rd_client_sandboxed: true,
        node_id: 9,
        version: "2024.1.1".to_owned(),
        screen_share_fallback: true,
        content_protection: true,
        is_seamless: false,
        browser_errc: Some(-8),
        ds_engaged: true,
        ..ClientHello::default()
    };

    let bytes = encode_vec(&ClientMessage::Hello(Box::new(hello))).expect("encode hello");

    assert_eq!(
        String::from_utf8(bytes).expect("UTF-8"),
        concat!(
            r#"{"contentType":"scpie","messageName":"ClientHello","requestId":42,"platform":"win32","vdiVendor":3,"#,
            r#""load_errc":17,"rdClientVersion":"2.0.1747.0","rdClientSandboxed":true,"node_id":9,"version":"2024.1.1","#,
            r#""caps":{"contentProtection":true},"isSeamless":false,"browser_errc":-8,"dsEngaged":true}"#,
        )
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Client messages
#[test]
fn client_hello_reports_a_missing_screen_share_fallback_as_false() {
    let hello = ClientHello {
        request_id: 1,
        platform: "win32".to_owned(),
        ..ClientHello::default()
    };

    let bytes = encode_vec(&ClientMessage::Hello(Box::new(hello))).expect("encode hello");

    assert_eq!(
        String::from_utf8(bytes).expect("UTF-8"),
        concat!(
            r#"{"contentType":"scpie","messageName":"ClientHello","requestId":1,"platform":"win32","vdiVendor":0,"#,
            r#""rdClientSandboxed":false,"caps":{"screenShareFallback":false},"isSeamless":false}"#,
        )
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Client messages
#[rstest]
#[case::downloading(
    ClientMessage::DownloadingSlimCore { request_id: 42 },
    r#"{"contentType":"scpie","messageName":"ClientDownloadingSlimCore","requestId":42}"#,
)]
#[case::log(
    ClientMessage::Log { level: 2, line: "loading \"SlimCore\"".to_owned() },
    r#"{"contentType":"scpie","messageName":"ClientLog","level":2,"line":"loading \"SlimCore\""}"#,
)]
fn plugin_messages_are_sent_without_a_terminator(#[case] message: ClientMessage, #[case] expected: &str) {
    let (client, _) = started_client(PongState::LOADING);

    let payloads = dvc_payloads(&client.send(message).expect("send message"));

    assert_eq!(payloads, [expected.as_bytes().to_vec()]);
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn server_messages_round_trip(message in prop_oneof![
        (any::<u32>(), ".*").prop_map(|(request_id, version)| ServerMessage::VmHello(VmHello {
            request_id,
            version,
            other: Default::default(),
        })),
        any::<i64>().prop_map(|timestamp| ServerMessage::Ping { timestamp }),
        Just(ServerMessage::VmGoodbye),
        "[^{].*".prop_map(|text| ServerMessage::SlimCore(text.into_bytes())),
    ]) {
        let decoded: ServerMessage = decode(&encode_vec(&message).expect("encode message")).expect("decode message");

        prop_assert_eq!(decoded, message);
    }
}
