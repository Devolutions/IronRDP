//! Clipboard and device redirection carried over dynamic virtual channels.
//!
//! Expected framing and behavior come from the Windows App 2.0.1747.0 client, as `crates/ironrdp-cliprdr/PROTOCOL.md`
//! and `crates/ironrdp-rdpdr/PROTOCOL.md` record it.

use ironrdp_cliprdr::CliprdrClient;
use ironrdp_cliprdr::pdu::{
    Capabilities, CapabilitySet, ClipboardGeneralCapabilityFlags, ClipboardPdu, ClipboardProtocolVersion,
    GeneralCapabilitySet,
};
use ironrdp_core::encode_vec;
use ironrdp_dvc::{DvcMessage, DvcProcessor as _, SvcOverDvc, svc_messages_to_dvc};
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{VersionAndIdPdu, VersionAndIdPduKind};
use ironrdp_rdpdr::{NoopRdpdrBackend, Rdpdr};
use ironrdp_svc::{SvcMessage, SvcProcessor as _};
use ironrdp_testsuite_core::clipboard::TestBackend;

const CHANNEL_ID: u32 = 5;

fn encoded(messages: &[DvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| encode_vec(message.as_ref()).expect("encode DVC message"))
        .collect()
}

fn unframed(messages: &[SvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| message.encode_unframed_pdu().expect("encode SVC message"))
        .collect()
}

fn server_clipboard_capabilities() -> Vec<u8> {
    encode_vec(&ClipboardPdu::Capabilities(Capabilities {
        capabilities: vec![CapabilitySet::General(GeneralCapabilitySet {
            version: ClipboardProtocolVersion::V2,
            general_flags: ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
                | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED,
        })],
    }))
    .unwrap()
}

fn server_announce_request() -> Vec<u8> {
    encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
        version_major: 1,
        version_minor: 12,
        client_id: 0x1234,
        kind: VersionAndIdPduKind::ServerAnnounceRequest,
    }))
    .unwrap()
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-cliprdr/PROTOCOL.md §Channel
#[test]
fn clipboard_channel_name() {
    assert_eq!(ironrdp_cliprdr::DVC_CHANNEL_NAME, "CLIPRDR_DVC");

    let channel = SvcOverDvc::new(
        ironrdp_cliprdr::DVC_CHANNEL_NAME.to_owned(),
        CliprdrClient::new(Box::new(TestBackend)),
    );

    assert_eq!(channel.channel_name(), "CLIPRDR_DVC");
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpdr/PROTOCOL.md §Channel
#[test]
fn device_redirection_channel_name() {
    assert_eq!(Rdpdr::DVC_CHANNEL_NAME, "RDPDR");

    let channel = SvcOverDvc::new(
        Rdpdr::DVC_CHANNEL_NAME.to_owned(),
        Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()),
    );

    assert_eq!(channel.channel_name(), "RDPDR");
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-cliprdr/PROTOCOL.md §Framing, where each DVC message is one reassembled static channel PDU
#[test]
fn clipboard_initialization_sends_the_static_channel_pdus_unframed() {
    let mut svc = CliprdrClient::new(Box::new(TestBackend));
    let mut dvc = SvcOverDvc::new(
        ironrdp_cliprdr::DVC_CHANNEL_NAME.to_owned(),
        CliprdrClient::new(Box::new(TestBackend)),
    );
    let monitor_ready = encode_vec(&ClipboardPdu::MonitorReady).unwrap();

    assert!(dvc.start(CHANNEL_ID).unwrap().is_empty());
    for pdu in [server_clipboard_capabilities(), monitor_ready] {
        assert!(svc.process(&pdu).unwrap().is_empty());
        assert!(dvc.process(CHANNEL_ID, &pdu).unwrap().is_empty());
    }
    let svc_messages: Vec<SvcMessage> = svc.initiate_copy(&[]).unwrap().into();
    let dvc_messages: Vec<SvcMessage> = dvc.processor_mut().initiate_copy(&[]).unwrap().into();
    let dvc_messages = encoded(&svc_messages_to_dvc(dvc_messages).unwrap());

    assert_eq!(dvc_messages, unframed(&svc_messages));
    // The client capabilities, temporary directory, and format list each start with their CLIPRDR_HEADER msgType.
    // oracle: spec MS-RDPECLIP §2.2.1
    let msg_types: Vec<[u8; 2]> = dvc_messages.iter().map(|pdu| [pdu[0], pdu[1]]).collect();
    assert_eq!(msg_types, [[0x07, 0x00], [0x06, 0x00], [0x02, 0x00]]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpdr/PROTOCOL.md §Framing, where each DVC message is one reassembled static channel PDU
#[test]
fn device_redirection_answers_the_server_announce_with_unframed_pdus() {
    let mut svc = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned());
    let mut dvc = SvcOverDvc::new(
        Rdpdr::DVC_CHANNEL_NAME.to_owned(),
        Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()),
    );

    assert!(dvc.start(CHANNEL_ID).unwrap().is_empty());
    let svc_messages = svc.process(&server_announce_request()).unwrap();
    let dvc_messages = encoded(&dvc.process(CHANNEL_ID, &server_announce_request()).unwrap());

    assert_eq!(dvc_messages, unframed(&svc_messages));
    // oracle: spec MS-RDPEFS §2.2.2.3 and §2.2.2.4
    let headers: Vec<[u8; 4]> = dvc_messages
        .iter()
        .map(|pdu| [pdu[0], pdu[1], pdu[2], pdu[3]])
        .collect();
    assert_eq!(headers, [*b"rDCC", *b"rDNC"]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-cliprdr/PROTOCOL.md §Framing and crates/ironrdp-rdpdr/PROTOCOL.md §Framing, which drop empty messages
#[test]
fn empty_messages_are_ignored() {
    let mut cliprdr = SvcOverDvc::new(
        ironrdp_cliprdr::DVC_CHANNEL_NAME.to_owned(),
        CliprdrClient::new(Box::new(TestBackend)),
    );
    let mut rdpdr = SvcOverDvc::new(
        Rdpdr::DVC_CHANNEL_NAME.to_owned(),
        Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()),
    );

    assert!(cliprdr.process(CHANNEL_ID, &[]).unwrap().is_empty());
    assert!(rdpdr.process(CHANNEL_ID, &[]).unwrap().is_empty());

    // The processors still handle the exchange afterwards.
    assert_eq!(rdpdr.process(CHANNEL_ID, &server_announce_request()).unwrap().len(), 2);
}
