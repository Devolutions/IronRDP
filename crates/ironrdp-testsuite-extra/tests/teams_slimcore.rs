//! The SlimCore endpoint of `ironrdp-teamsredir-native`, which declines to load the media engine.

#![expect(clippy::panic, reason = "the helpers fail the test on messages it does not expect")]

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcChannelListener as _;
use ironrdp_dvc::pdu::{DrdynvcClientPdu, DrdynvcDataPdu};
use ironrdp_svc::SvcMessage;
use ironrdp_teamsredir::serde_json::{Value, json};
use ironrdp_teamsredir_native::ClientIdentity;
use ironrdp_teamsredir_native::slimcore::DecliningSlimCoreListener;

const CHANNEL_ID: u32 = 5;

/// Encodes the messages a dynamic channel processor returned.
fn encoded(messages: &[ironrdp_dvc::DvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| encode_vec(message.as_ref()).expect("encode DVC message"))
        .collect()
}

/// Returns the channel payloads of DRDYNVC messages, checking that each targets the test channel.
fn dvc_payloads(messages: &[SvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| {
            let unframed = message.encode_unframed_pdu().expect("encode DRDYNVC PDU");
            let dvc: DrdynvcClientPdu = ironrdp_core::decode(&unframed).expect("decode DRDYNVC PDU");
            let DrdynvcClientPdu::Data(data_pdu) = dvc else {
                panic!("expected DRDYNVC data");
            };
            assert_eq!(data_pdu.channel_id(), CHANNEL_ID);
            let DrdynvcDataPdu::Data(data) = data_pdu else {
                panic!("expected unsplit DRDYNVC data");
            };
            data.data().to_vec()
        })
        .collect()
}

fn identity() -> ClientIdentity {
    ClientIdentity {
        app_name: "IronRDP".to_owned(),
        app_version: "1.2.3".to_owned(),
        process_name: "ironrdp-viewer.exe".to_owned(),
        os_version: "10.0.26200".to_owned(),
    }
}

fn started() -> (Box<dyn ironrdp_dvc::DvcClientProcessor>, Arc<Mutex<Vec<SvcMessage>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&sent);
    let mut listener = DecliningSlimCoreListener::new(
        Arc::new(move |channel_id, _open, messages| {
            assert_eq!(channel_id, CHANNEL_ID);
            sink.lock().unwrap().extend(messages);
            Ok(())
        }),
        identity(),
    );
    assert_eq!(listener.channel_name(), "com.microsoft.rdc.dvc.cpc.1");
    let mut processor = listener.create(CHANNEL_ID).expect("listener accepts the channel");
    assert!(processor.start(CHANNEL_ID).expect("start channel").is_empty());
    (processor, sent)
}

/// Sends a `VMHello` with request ID 42 and returns the `ClientHello` that answers it.
fn client_hello() -> Value {
    let (mut processor, sent) = started();

    let replies = processor
        .process(
            CHANNEL_ID,
            br#"{"contentType":"scpie","messageName":"VMHello","requestId":42,"version":"2024.1.1","loadTimeoutMs":30000}"#,
        )
        .expect("process VMHello");
    assert!(replies.is_empty(), "the hello goes through the channel sender");

    let payloads = dvc_payloads(&sent.lock().unwrap());
    let [hello] = payloads.as_slice() else {
        panic!("expected one ClientHello, got {payloads:?}");
    };
    serde_json::from_slice(hello).expect("JSON message")
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Client messages (ClientHello members, and a failed load reported as a nonzero load_errc)
#[test]
fn vm_hello_is_answered_with_a_failed_load() {
    let hello = client_hello();

    assert_eq!(hello["messageName"], "ClientHello");
    assert_eq!(hello["requestId"], 42);
    assert!(hello["load_errc"].as_i64().is_some_and(|errc| errc != 0), "{hello}");
    assert_eq!(hello["rdClientVersion"], "1.2.3");
    assert_eq!(hello["rdClientProcuctName"], "IronRDP");
    assert_eq!(hello["rdClientProcessName"], "ironrdp-viewer.exe");
    assert_eq!(hello["clientOsVersion"], "10.0.26200");
}

// oracle: mutant the declined load reported with another load_errc than 15, screen share fallback reported as available, a SlimCore version claimed
#[test]
fn declined_load_reports_no_slimcore() {
    let hello = client_hello();

    // Code 1 in category 7, the category for errors outside the named ones.
    assert_eq!(hello["load_errc"], json!(15));
    assert_eq!(hello["caps"]["screenShareFallback"], false);
    // Nothing claims a SlimCore install or version.
    assert!(hello.get("version").is_none());
    assert!(hello.get("install_errc").is_none());
}

// oracle: mutant a message sent outside of `process` staying deliverable after its channel instance closed, so that a
// server reusing the channel ID would receive it
#[test]
fn messages_are_bound_to_the_channel_instance_that_sent_them() {
    let instances = Arc::new(Mutex::new(Vec::<Arc<AtomicBool>>::new()));
    let seen = Arc::clone(&instances);
    let mut listener = DecliningSlimCoreListener::new(
        Arc::new(move |_channel_id, open: &Arc<AtomicBool>, _messages| {
            seen.lock().unwrap().push(Arc::clone(open));
            Ok(())
        }),
        identity(),
    );
    let mut processor = listener.create(CHANNEL_ID).expect("listener accepts the channel");
    processor.start(CHANNEL_ID).expect("start channel");
    processor
        .process(
            CHANNEL_ID,
            br#"{"contentType":"scpie","messageName":"VMHello","requestId":1,"version":"1"}"#,
        )
        .expect("process VMHello");
    let open = Arc::clone(
        instances
            .lock()
            .unwrap()
            .first()
            .expect("the hello went through the channel sender"),
    );
    assert!(open.load(Ordering::Acquire));

    processor.close(CHANNEL_ID);

    assert!(!open.load(Ordering::Acquire));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Client messages (Pong states)
#[test]
fn every_pong_reports_slimcore_not_loaded() {
    let (mut processor, sent) = started();

    for message in [
        &br#"{"contentType":"scpie","messageName":"Ping","timestamp":1}"#[..],
        br#"{"contentType":"scpie","messageName":"VMHello","requestId":1,"version":"1"}"#,
        br#"{"contentType":"scpie","messageName":"Ping","timestamp":2}"#,
    ] {
        let replies = processor.process(CHANNEL_ID, message).expect("process message");
        for reply in encoded(&replies) {
            let reply: Value = serde_json::from_slice(&reply).expect("JSON reply");
            assert_eq!(reply["messageName"], "Pong");
            assert_eq!(reply["state"], 0);
        }
    }

    // SlimCore traffic and the goodbye are accepted and produce nothing.
    let replies = processor
        .process(CHANNEL_ID, br#"{"contentType":"scpie","messageName":"VMGoodbye"}"#)
        .expect("process VMGoodbye");
    assert!(replies.is_empty());
    assert_eq!(sent.lock().unwrap().len(), 1, "only the ClientHello was sent");
}
