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

/// The `AUDIO_INPUT` PDUs in a frame the client wrote.
fn sent_audio_input_pdus(frame: &[u8]) -> Vec<RdpeaiPdu> {
    let mut pdus = Vec::new();
    let mut cursor = ironrdp_core::ReadCursor::new(frame);
    while !cursor.is_empty() {
        let X224(request) =
            ironrdp_core::decode_cursor::<X224<SendDataRequest<'_>>>(&mut cursor).expect("decode a client frame");
        let pdu = request.user_data.get(8..).expect("a channel PDU header");
        if let Some(payload) = pdu.strip_prefix(&[0x30, AUDIO_INPUT_CHANNEL_ID]) {
            pdus.push(ironrdp_core::decode(payload).expect("decode an AUDIO_INPUT PDU"));
        }
    }
    pdus
}

fn push(session: &Session, samples: &[u8]) -> Option<bool> {
    let samples = js_sys::Uint8Array::from(samples);
    session
        .invoke_extension(Extension::create("audio_input_data".to_owned(), samples.into()))
        .unwrap_or_else(|error| panic!("audio_input_data extension: {}", error.backtrace()))
        .as_bool()
}

// oracle: spec MS-RDPEAI §3.2.5.1 and §3.2.5.2 (the client's messages and their order)
// oracle: reference web-client/iron-remote-desktop-rdp/src/main.ts (the name `audio_input_data`)
// oracle: reference web-client/iron-remote-desktop-rdp/README.md, Microphone (`false` once no capture is open)
// oracle: mutant the callback not called, or called without its message
#[wasm_bindgen_test]
async fn audio_goes_from_the_page_to_a_server_that_opens_the_microphone() {
    let fixture = BrowserFixture::new();
    let desktop_size = DesktopSize {
        width: 800,
        height: 600,
    };
    let (mut session, mut writer_rx) = test_session(
        &fixture,
        None,
        test_connection_result(desktop_size, None, None, None),
        &[],
    );

    let (told_tx, mut told) = mpsc::unbounded();
    let callback = Closure::<dyn FnMut(JsValue)>::new(move |message: JsValue| {
        let json = js_sys::JSON::stringify(&message).expect("stringify");
        told_tx.unbounded_send(String::from(json)).expect("the test listens");
    });
    let sink = crate::audio_input::AudioInputSink::default();
    session.audio_input = Some(sink.clone());
    session.audio_input_callback = Some(callback.as_ref().unchecked_ref::<js_sys::Function>().clone());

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

    let mono = pcm_format(1, 48_000, 16);
    // DYNVC_CAPS_VERSION1 and DYNVC_CREATE_REQ ([MS-RDPEDYC] 2.2.1.1.1 and 2.2.2.1).
    fixture.deliver(&dvc_frame(&[0x50, 0, 1, 0]));
    fixture.deliver(&dvc_frame(
        &[&[0x10, AUDIO_INPUT_CHANNEL_ID], b"AUDIO_INPUT\0".as_slice()].concat(),
    ));
    for pdu in [
        RdpeaiPdu::Version(VersionPdu::new(Version::V2)),
        RdpeaiPdu::Formats(FormatsPdu::server(vec![mono.clone()])),
        RdpeaiPdu::Open(OpenPdu {
            frames_per_packet: 10,
            initial_format: 0,
            capture_format: mono.clone(),
        }),
    ] {
        fixture.deliver(&audio_input_frame(&pdu));
    }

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
                RdpeaiPdu::Formats(FormatsPdu::client(vec![mono])),
                RdpeaiPdu::FormatChange(FormatChangePdu::new(0)),
                RdpeaiPdu::OpenReply(OpenReplyPdu::ok()),
                RdpeaiPdu::DataIncoming,
                RdpeaiPdu::Data(DataPdu::new(vec![1; 20])),
            ]
        );

        // DYNVC_CLOSE ([MS-RDPEDYC] 2.2.4).
        fixture.deliver(&dvc_frame(&[0x40, AUDIO_INPUT_CHANNEL_ID]));
        assert_eq!(told.next().await.as_deref(), Some(r#"{"type":"close"}"#));
        assert_eq!(push(&session, &[1; 20]), Some(false));
        fixture.deliver(&disconnect_frame());
    };
    join(run_to_end(&session), page).await;
}
