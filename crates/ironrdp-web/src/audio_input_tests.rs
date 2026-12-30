#![cfg(target_arch = "wasm32")]

use core::any::TypeId;

use futures_util::future::join;
use iron_remote_desktop::{IronError as _, Session as _};
use ironrdp::pdu::mcs::SendDataRequest;
use ironrdp::pdu::x224::X224;
use ironrdp_rdpeai::pdu::{
    DataPdu, FormatChangePdu, FormatsPdu, OpenPdu, OpenReplyPdu, RdpeaiPdu, Version, VersionPdu, pcm_format,
};
use wasm_bindgen::closure::Closure;
use wasm_bindgen_test::wasm_bindgen_test;

use super::monitor_layout_tests::{
    BrowserFixture, disconnect_frame, run_to_end, server_channel_frame, test_connection_result, test_session,
};
use super::*;

const DRDYNVC_CHANNEL_ID: u16 = 1004;
const AUDIO_INPUT_CHANNEL_ID: u8 = 7;
/// DYNVC_CLOSE ([MS-RDPEDYC] 2.2.4), the same in both directions.
const CLOSE: [u8; 2] = [0x40, AUDIO_INPUT_CHANNEL_ID];

/// A DRDYNVC PDU from the server, behind the Channel PDU Header ([MS-RDPBCGR] 2.2.6.1.1) of a single chunk.
fn dvc_frame(pdu: &[u8]) -> Vec<u8> {
    let length = u32::try_from(pdu.len()).expect("fits");
    let data = [&length.to_le_bytes(), &3u32.to_le_bytes(), pdu].concat();
    server_channel_frame(DRDYNVC_CHANNEL_ID, data)
}

/// `pdu` in a DYNVC_DATA PDU ([MS-RDPEDYC] 2.2.3.2) on the `AUDIO_INPUT` channel.
fn audio_input_frame(pdu: &RdpeaiPdu) -> Vec<u8> {
    let payload = ironrdp_core::encode_vec(pdu).expect("encode an AUDIO_INPUT PDU");
    dvc_frame(&[&[0x30, AUDIO_INPUT_CHANNEL_ID], payload.as_slice()].concat())
}

/// The DRDYNVC PDUs in a frame the client wrote.
fn sent_dvc_pdus(frame: &[u8]) -> Vec<Vec<u8>> {
    let mut pdus = Vec::new();
    let mut cursor = ironrdp_core::ReadCursor::new(frame);
    while !cursor.is_empty() {
        let X224(request) =
            ironrdp_core::decode_cursor::<X224<SendDataRequest<'_>>>(&mut cursor).expect("decode a client frame");
        if request.channel_id == DRDYNVC_CHANNEL_ID {
            pdus.push(request.user_data.get(8..).expect("a channel PDU header").to_vec());
        }
    }
    pdus
}

/// The `AUDIO_INPUT` PDUs in a frame the client wrote.
fn sent_audio_input_pdus(frame: &[u8]) -> Vec<RdpeaiPdu> {
    sent_dvc_pdus(frame)
        .iter()
        .filter_map(|pdu| pdu.strip_prefix(&[0x30, AUDIO_INPUT_CHANNEL_ID]))
        .map(|payload| ironrdp_core::decode(payload).expect("decode an AUDIO_INPUT PDU"))
        .collect()
}

fn push(session: &Session, samples: &[u8]) -> Option<bool> {
    let samples = js_sys::Uint8Array::from(samples);
    session
        .invoke_extension(Extension::create("audio_input_data".to_owned(), samples.into()))
        .unwrap_or_else(|error| panic!("audio_input_data extension: {}", error.backtrace()))
        .as_bool()
}

/// A session that redirects the microphone, what it writes, and what it tells the page.
fn microphone_session(
    fixture: &BrowserFixture,
) -> (
    Session,
    mpsc::UnboundedReceiver<Vec<u8>>,
    mpsc::UnboundedReceiver<String>,
) {
    let desktop_size = DesktopSize {
        width: 800,
        height: 600,
    };
    let (mut session, writer_rx) = test_session(
        fixture,
        None,
        test_connection_result(desktop_size, None, None, None),
        &[],
    );

    let (told_tx, told) = mpsc::unbounded();
    let callback = Closure::<dyn FnMut(JsValue)>::new(move |message: JsValue| {
        let json = js_sys::JSON::stringify(&message).expect("stringify");
        told_tx.unbounded_send(String::from(json)).expect("the test listens");
    });
    let sink = crate::audio_input::AudioInputSink::default();
    session.audio_input = Some(sink.clone());
    session.audio_input_callback = Some(callback.into_js_value().unchecked_into());

    let mut channels = ironrdp_svc::StaticChannelSet::new();
    channels.insert(
        DrdynvcClient::new().with_listener(crate::audio_input::AudioInputListener {
            tx: session.input_events_tx.clone(),
            sink,
        }),
    );
    channels.attach_channel_id(TypeId::of::<DrdynvcClient>(), DRDYNVC_CHANNEL_ID);
    session
        .connection_result
        .borrow_mut()
        .as_mut()
        .expect("a connection result")
        .static_channels = channels;

    // DYNVC_CAPS_VERSION1 ([MS-RDPEDYC] 2.2.1.1.1).
    fixture.deliver(&dvc_frame(&[0x50, 0, 1, 0]));
    (session, writer_rx, told)
}

/// The server creates the channel and opens the microphone in 48 kHz mono, 10 frames a packet.
fn open_microphone(fixture: &BrowserFixture) {
    let mono = pcm_format(1, 48_000, 16);
    // DYNVC_CREATE_REQ ([MS-RDPEDYC] 2.2.2.1).
    fixture.deliver(&dvc_frame(
        &[&[0x10, AUDIO_INPUT_CHANNEL_ID], b"AUDIO_INPUT\0".as_slice()].concat(),
    ));
    for pdu in [
        RdpeaiPdu::Version(VersionPdu::new(Version::V2)),
        RdpeaiPdu::Formats(FormatsPdu::server(vec![mono.clone()])),
        RdpeaiPdu::Open(OpenPdu {
            frames_per_packet: 10,
            initial_format: 0,
            capture_format: mono,
        }),
    ] {
        fixture.deliver(&audio_input_frame(&pdu));
    }
}

// oracle: spec MS-RDPEAI §3.2.5.1 and §3.2.5.2 (the client's messages and their order)
// oracle: reference web-client/iron-remote-desktop-rdp/src/main.ts (the name `audio_input_data`)
// oracle: mutant the callback not called, or called without its message, or audio taken once no capture is open
#[wasm_bindgen_test]
async fn audio_goes_from_the_page_to_a_server_that_opens_the_microphone() {
    let fixture = BrowserFixture::new();
    let (session, mut writer_rx, mut told) = microphone_session(&fixture);
    open_microphone(&fixture);

    let page = async {
        assert_eq!(
            told.next().await.as_deref(),
            Some(r#"{"type":"open","sampleRate":48000,"channels":1}"#)
        );
        assert_eq!(push(&session, &[1; 20]), Some(true));

        let mut sent = Vec::new();
        while !matches!(sent.last(), Some(RdpeaiPdu::Data(_))) {
            sent.extend(sent_audio_input_pdus(&writer_rx.next().await.expect("a client frame")));
        }
        assert_eq!(
            sent,
            [
                RdpeaiPdu::Version(VersionPdu::new(Version::V2)),
                RdpeaiPdu::DataIncoming,
                RdpeaiPdu::Formats(FormatsPdu::client(vec![pcm_format(1, 48_000, 16)])),
                RdpeaiPdu::FormatChange(FormatChangePdu::new(0)),
                RdpeaiPdu::OpenReply(OpenReplyPdu::ok()),
                RdpeaiPdu::DataIncoming,
                RdpeaiPdu::Data(DataPdu::new(vec![1; 20])),
            ]
        );

        fixture.deliver(&dvc_frame(&CLOSE));
        assert_eq!(told.next().await.as_deref(), Some(r#"{"type":"close"}"#));
        assert_eq!(push(&session, &[1; 20]), Some(false));
        fixture.deliver(&disconnect_frame());
    };
    join(run_to_end(&session), page).await;
}

// oracle: spec MS-RDPEDYC §3.1.1 (a channel ID is valid until either side closes the channel)
#[wasm_bindgen_test]
async fn nothing_follows_the_answer_to_a_close() {
    let fixture = BrowserFixture::new();
    let (session, mut writer_rx, mut told) = microphone_session(&fixture);

    let page = async {
        // The loop picks at random between a server frame and its own queue, so one round proves little.
        for _ in 0..16 {
            open_microphone(&fixture);
            assert!(told.next().await.is_some_and(|message| message.contains("open")));
            assert_eq!(push(&session, &[1; 20]), Some(true));
            fixture.deliver(&dvc_frame(&CLOSE));
            assert_eq!(told.next().await.as_deref(), Some(r#"{"type":"close"}"#));
        }
        fixture.deliver(&disconnect_frame());
    };
    join(run_to_end(&session), page).await;

    let (mut closed, mut rounds) = (false, 0);
    while let Ok(frame) = writer_rx.try_recv() {
        for pdu in sent_dvc_pdus(&frame) {
            match pdu.as_slice() {
                pdu if pdu == CLOSE => (closed, rounds) = (true, rounds + 1),
                // DYNVC_CREATE_RSP ([MS-RDPEDYC] 2.2.2.2).
                [0x10, AUDIO_INPUT_CHANNEL_ID, ..] => closed = false,
                pdu => assert!(!closed, "after close {rounds}: {pdu:?}"),
            }
        }
    }
    assert_eq!(rounds, 16);
}
