//! Clipboard, device redirection and RAIL carried on dynamic virtual channels in place of their static channels.

use std::borrow::Cow;

use ironrdp::cliprdr::backend::ClipboardMessage;
use ironrdp::cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, ClipboardPdu, FormatListResponse};
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_client::config::{Config, ConfigBuilder, Destination};
use ironrdp_client::rail::{RailClient, RailEvent, RailInputEvent};
use ironrdp_connector::ClientConnector;
use ironrdp_core::{Decode as _, ReadCursor, decode, encode_vec};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_dvc::pdu::{ClosePdu, CreateRequestPdu, DataPdu, DrdynvcClientPdu, DrdynvcDataPdu, DrdynvcServerPdu};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::Action;
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_pdu::mcs::{SendDataIndication, SendDataRequest};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use ironrdp_pdu::x224::X224;
use ironrdp_rail::pdu::{ActivatePdu, RailPdu};
use rstest::rstest;

const USER_CHANNEL: u16 = 1002;
const DRDYNVC: u16 = 1004;
const DVC_ID: u32 = 7;

fn config(configure: impl FnOnce(ConfigBuilder) -> ConfigBuilder) -> Config {
    configure(
        ConfigBuilder::new()
            .with_destination(Destination::from_parts("svc-over-dvc.invalid", 3389))
            .with_username("user")
            .with_password(String::new())
            .with_client_build(1)
            .with_client_dir(r"C:\")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_client_name("client"),
    )
    .build()
    .expect("test configuration")
}

fn clipboard_connector(dvc: bool) -> ClientConnector {
    let config = config(|builder| builder.with_clipboard_dvc(dvc));
    ironrdp_client::__test_build_connector_with_clipboard(
        &config,
        ironrdp_cliprdr_native::StubClipboard::new().backend_factory(),
    )
    .expect("build connector")
}

fn has_static_channel(connector: &ClientConnector, name: &'static [u8; 8]) -> bool {
    connector
        .static_channels
        .get_by_channel_name_key(&ChannelName::from_static(name))
        .is_some()
}

fn listens_for(connector: &mut ClientConnector, dvc_name: &str) -> bool {
    connector
        .get_static_channel_processor::<DrdynvcClient>()
        .expect("DRDYNVC processor")
        .has_channel_name(dvc_name)
}

/// A session stage over the connector's static channels, with DRDYNVC joined.
fn stage(mut connector: ClientConnector) -> ActiveStage {
    let mut static_channels = core::mem::take(&mut connector.static_channels);
    static_channels.attach_channel_id(core::any::TypeId::of::<DrdynvcClient>(), DRDYNVC);
    ActiveStageBuilder {
        static_channels,
        user_channel_id: USER_CHANNEL,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        rdp_security: None,
    }
    .build()
}

/// Delivers a DRDYNVC PDU as the server sends it: one static channel chunk.
fn server_sends(stage: &mut ActiveStage, pdu: DrdynvcServerPdu) -> Vec<ActiveStageOutput> {
    let pdu = encode_vec(&pdu).expect("encode DRDYNVC PDU");
    let mut data = encode_vec(&ChannelPduHeader {
        length: u32::try_from(pdu.len()).expect("fits"),
        flags: ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
    })
    .expect("encode channel header");
    data.extend_from_slice(&pdu);
    let frame = encode_vec(&X224(SendDataIndication {
        initiator_id: USER_CHANNEL,
        channel_id: DRDYNVC,
        user_data: Cow::Owned(data),
    }))
    .expect("encode X224");
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 8, 8);
    stage
        .process(&mut image, Action::X224, &frame, None)
        .expect("process DRDYNVC PDU")
}

fn open_channel(stage: &mut ActiveStage, name: &str) {
    server_sends(
        stage,
        DrdynvcServerPdu::Create(CreateRequestPdu::new(DVC_ID, name.to_owned())),
    );
}

/// The dynamic channel messages in the client frames among `outputs`, as `(channel ID, message)`.
///
/// Fails on a frame for another static channel than DRDYNVC.
fn sent_dvc_messages(outputs: &[ActiveStageOutput]) -> Vec<(u32, Vec<u8>)> {
    let mut messages = Vec::new();
    for output in outputs {
        let ActiveStageOutput::ResponseFrame(frames) = output else {
            continue;
        };
        let mut rest = frames.as_slice();
        while !rest.is_empty() {
            // TPKT length.
            let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
            let (frame, tail) = rest.split_at(length);
            rest = tail;
            let request = decode::<X224<SendDataRequest<'_>>>(frame)
                .expect("decode MCS send data request")
                .0;
            assert_eq!(request.channel_id, DRDYNVC, "client frame on another static channel");
            let mut cursor = ReadCursor::new(&request.user_data);
            let header = ChannelPduHeader::decode(&mut cursor).expect("decode channel header");
            assert!(
                header
                    .flags
                    .contains(ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST)
            );
            let pdu = match decode::<DrdynvcClientPdu>(cursor.remaining()).expect("decode DRDYNVC PDU") {
                DrdynvcClientPdu::Data(pdu) => Some(pdu),
                _ => None,
            }
            .expect("the client sends only DRDYNVC data PDUs here");
            let channel_id = pdu.channel_id();
            let data = match pdu {
                DrdynvcDataPdu::Data(data) => Some(data),
                _ => None,
            }
            .expect("each message fits in one DYNVC_DATA PDU");
            messages.push((channel_id, data.into_data()));
        }
    }
    messages
}

/// Whether `cliprdr` is in the client network data and `CLIPRDR_DVC` is listened for.
// oracle: reference crates/ironrdp-cliprdr/PROTOCOL.md § Selection
#[rstest]
#[case::static_channel(false, (true, false))]
#[case::dynamic_channel(true, (false, true))]
fn clipboard_dvc_option_selects_the_transport(#[case] dvc: bool, #[case] expected: (bool, bool)) {
    let mut connector = clipboard_connector(dvc);

    let actual = (
        has_static_channel(&connector, b"cliprdr\0"),
        listens_for(&mut connector, ironrdp::cliprdr::DVC_CHANNEL_NAME),
    );

    assert_eq!(actual, expected);
}

/// Whether `rdpdr` is in the client network data and `RDPDR` is listened for.
// oracle: reference crates/ironrdp-rdpdr/PROTOCOL.md § Selection
#[rstest]
#[case::static_channel(false, (true, false))]
#[case::dynamic_channel(true, (false, true))]
fn rdpdr_dvc_option_selects_the_transport(#[case] dvc: bool, #[case] expected: (bool, bool)) {
    let config = config(|builder| builder.with_rdpdr(true).with_rdpdr_dvc(dvc));
    let mut connector = ironrdp_client::__test_build_connector(&config, None).expect("build connector");

    let actual = (
        has_static_channel(&connector, b"rdpdr\0\0\0"),
        listens_for(&mut connector, ironrdp_rdpdr::Rdpdr::DVC_CHANNEL_NAME),
    );

    assert_eq!(actual, expected);
}

// oracle: reference Windows App 2.0.1485.0 and 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Interactive Entra authentication, which run the exchange on InteractiveEntraAuth and WebSignInRedirection respectively, only when it is enabled
// oracle: mutant the connector build no longer registering the processor
#[rstest]
#[case::off(false)]
#[case::on(true)]
fn interactive_entra_auth_option_selects_both_listeners(#[case] enabled: bool) {
    let config = config(|builder| builder.with_interactive_entra_auth(enabled));
    let mut connector = ironrdp_client::__test_build_connector(&config, None).expect("build connector");

    let actual = (
        listens_for(&mut connector, ironrdp_client::interactive_entra::CHANNEL_NAME),
        listens_for(
            &mut connector,
            ironrdp_client::interactive_entra::WEB_SIGN_IN_REDIRECTION_CHANNEL_NAME,
        ),
    );

    assert_eq!(actual, (enabled, enabled));
}

/// A copy on the local clipboard reaches the server on `CLIPRDR_DVC`, one clipboard PDU per DVC message.
// oracle: reference crates/ironrdp-cliprdr/PROTOCOL.md § Framing
// oracle: spec MS-RDPECLIP §1.3.2.1
#[test]
fn clipboard_messages_go_on_the_clipboard_dynamic_channel() {
    let mut stage = stage(clipboard_connector(true));
    open_channel(&mut stage, ironrdp::cliprdr::DVC_CHANNEL_NAME);

    let (batch, outputs) = ironrdp_client::__test_process_clipboard_message(
        &mut stage,
        ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]),
    )
    .expect("send the copy");

    assert!(batch.is_none());
    let pdus: Vec<_> = sent_dvc_messages(&outputs)
        .into_iter()
        .map(|(channel_id, message)| {
            assert_eq!(channel_id, DVC_ID);
            decode::<ClipboardPdu<'_>>(&message)
                .expect("each message is one whole clipboard PDU")
                .message_name()
        })
        .collect();
    // The first copy during initialization carries the client's capabilities and temporary directory.
    assert_eq!(
        pdus,
        ["CLIPRDR_CAPABILITIES", "CLIPRDR_TEMP_DIRECTORY", "CLIPRDR_FORMAT_LIST"]
    );
}

/// The clipboard PDUs a local copy sends on `CLIPRDR_DVC`, by name.
fn copy_on_the_clipboard_channel(stage: &mut ActiveStage) -> Vec<&'static str> {
    let (batch, outputs) = ironrdp_client::__test_process_clipboard_message(
        stage,
        ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]),
    )
    .expect("send the copy");
    assert!(batch.is_none());
    sent_dvc_messages(&outputs)
        .into_iter()
        .map(|(channel_id, message)| {
            assert_eq!(channel_id, DVC_ID);
            decode::<ClipboardPdu<'_>>(&message)
                .expect("clipboard PDU")
                .message_name()
        })
        .collect()
}

/// The server accepts the client's format list on `CLIPRDR_DVC`, which completes clipboard initialization.
fn server_accepts_the_format_list(stage: &mut ActiveStage) {
    let response = encode_vec(&ClipboardPdu::FormatListResponse(FormatListResponse::Ok)).expect("encode response");
    server_sends(
        stage,
        DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(DVC_ID, response))),
    );
}

/// Each opening of `CLIPRDR_DVC` gets a new processor, so a reopened channel initializes the clipboard again.
// oracle: mutant a reopened dynamic channel reusing the processor of the closed one
#[test]
fn a_reopened_clipboard_channel_starts_a_new_clipboard_session() {
    let mut stage = stage(clipboard_connector(true));
    open_channel(&mut stage, ironrdp::cliprdr::DVC_CHANNEL_NAME);
    copy_on_the_clipboard_channel(&mut stage);
    server_accepts_the_format_list(&mut stage);
    assert_eq!(copy_on_the_clipboard_channel(&mut stage), ["CLIPRDR_FORMAT_LIST"]);

    server_sends(&mut stage, DrdynvcServerPdu::Close(ClosePdu::new(DVC_ID)));
    open_channel(&mut stage, ironrdp::cliprdr::DVC_CHANNEL_NAME);

    assert_eq!(
        copy_on_the_clipboard_channel(&mut stage),
        ["CLIPRDR_CAPABILITIES", "CLIPRDR_TEMP_DIRECTORY", "CLIPRDR_FORMAT_LIST"]
    );
}

/// Which RAIL dynamic channels a RemoteApp session listens for: RAIL with the option, and never RAILV2.
// oracle: mutant the option registering no listener, or the client registering the RAILV2 channel it cannot act on
#[rstest]
#[case::off(false, (false, false))]
#[case::on(true, (true, false))]
fn rail_dvc_option_selects_the_listeners(#[case] rail: bool, #[case] expected: (bool, bool)) {
    let config = config(|builder| builder.with_remote_application_mode(true).with_rail_dvc(rail));
    let mut connector = ironrdp_client::__test_build_connector(&config, None).expect("build connector");

    let actual = (
        listens_for(&mut connector, ironrdp_rail::dvc::CHANNEL_NAME),
        listens_for(&mut connector, ironrdp_rail::dvc::V2_CHANNEL_NAME),
    );

    assert_eq!(actual, expected);
}

fn rail_stage() -> ActiveStage {
    let config = config(|builder| builder.with_remote_application_mode(true).with_rail_dvc(true));
    let connector = ironrdp_client::__test_build_connector(&config, None).expect("build connector");
    stage(connector)
}

/// A capability confirmation with a 20-byte version 1 capability set.
// oracle: reference crates/ironrdp-rail/PROTOCOL.md § Capability confirmation
fn caps_confirm() -> Vec<u8> {
    vec![
        0x29, 0x00, // orderType: capability confirmation
        0x1C, 0x00, // orderLength
        0x00, 0x00, 0x00, 0x00, // not read
        0x43, 0x41, 0x50, 0x53, // CAPS
        0x01, 0x00, 0x00, 0x00, // version
        0x14, 0x00, 0x00, 0x00, // length
        0x29, 0x00, // maxPduType
        0x00, 0x00, // reserved
        0x00, 0x00, 0x00, 0x00, // flags
    ]
}

/// Opens the RAIL dynamic channel and has the server confirm the capabilities, returning what the client sent then.
fn establish_rail(stage: &mut ActiveStage) -> Vec<(u32, Vec<u8>)> {
    open_channel(stage, ironrdp_rail::dvc::CHANNEL_NAME);
    server_sends(
        stage,
        DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(DVC_ID, caps_confirm()))),
    );
    let (batch, outputs) = ironrdp_client::__test_pump_rail_dvc(stage).expect("hand RAIL PDUs to the client");
    assert!(batch.is_none());
    sent_dvc_messages(&outputs)
}

/// The capability confirmation completes RAIL initialization without a handshake or client status PDU.
// oracle: reference crates/ironrdp-rail/PROTOCOL.md § Capability confirmation
#[test]
fn rail_capability_confirmation_replaces_the_handshake() {
    let mut stage = rail_stage();

    let sent = establish_rail(&mut stage);

    let pdus: Vec<_> = sent
        .iter()
        .map(|(channel_id, message)| {
            assert_eq!(*channel_id, DVC_ID);
            decode::<RailPdu>(message).expect("RAIL PDU")
        })
        .collect();
    assert!(!pdus.is_empty(), "initialization sends the system parameters");
    assert!(
        pdus.iter().all(|pdu| matches!(pdu, RailPdu::ClientSystemParameters(_))),
        "{pdus:?}"
    );
}

/// The host learns that RAIL is initialized as it does after a static channel handshake.
// oracle: mutant a capability confirmation that initializes RAIL without telling the host, whose session loop then never releases the queued application launch
#[test]
fn rail_capability_confirmation_reports_the_handshake_event() {
    let mut stage = rail_stage();

    establish_rail(&mut stage);

    let events = stage
        .get_svc_processor_mut::<RailClient>()
        .expect("RAIL processor")
        .take_events();
    assert!(
        matches!(
            events.as_slice(),
            [RailEvent::Handshake {
                handshake_ex_flags: None,
                ..
            }]
        ),
        "{events:?}"
    );
}

// oracle: reference crates/ironrdp-rail/PROTOCOL.md §RAIL PDUs
// oracle: spec MS-RDPERP §3.3.5.1.8 Constructing Desktop Information Orders
#[test]
fn split_desktop_snapshot_releases_queued_input_on_the_confirmed_dynamic_channel() {
    use ironrdp_pdu::window::{DesktopOrder, MonitoredDesktop, WindowingOrder};

    let mut stage = rail_stage();
    establish_rail(&mut stage);
    let marker = |arc_began| {
        vec![WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(
            MonitoredDesktop {
                hooked: arc_began,
                arc_began,
                arc_completed: !arc_began,
                ..MonitoredDesktop::default()
            },
        ))]
    };
    ironrdp_client::__test_rail_desktop_orders(&mut stage, marker(true)).unwrap();
    let activate = ActivatePdu {
        window_id: 0x20,
        enabled: true,
    };
    let (batch, outputs) = ironrdp_client::__test_process_rail_input(&mut stage, RailInputEvent::Activate(activate));
    assert!(batch.is_none() && outputs.is_empty());

    let (batch, outputs) = ironrdp_client::__test_rail_desktop_orders(&mut stage, marker(false)).unwrap();
    assert!(batch.is_none());
    assert_eq!(
        sent_dvc_messages(&outputs),
        [(DVC_ID, encode_vec(&RailPdu::Activate(activate)).unwrap())]
    );
}

/// Once the server confirmed the capabilities, client RAIL PDUs go on the dynamic channel.
// oracle: reference crates/ironrdp-rail/PROTOCOL.md § RAIL PDUs
#[test]
fn rail_input_goes_on_the_rail_dynamic_channel() {
    let mut stage = rail_stage();
    establish_rail(&mut stage);
    let _ = stage
        .get_svc_processor_mut::<RailClient>()
        .expect("RAIL processor")
        .complete_desktop_synchronization()
        .expect("synchronize the desktop");
    let activate = ActivatePdu {
        window_id: 0x20,
        enabled: true,
    };

    let (batch, outputs) = ironrdp_client::__test_process_rail_input(&mut stage, RailInputEvent::Activate(activate));

    assert!(batch.is_none());
    let sent = sent_dvc_messages(&outputs);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, DVC_ID);
    assert_eq!(
        decode::<RailPdu>(&sent[0].1).expect("RAIL PDU"),
        RailPdu::Activate(activate)
    );
}
