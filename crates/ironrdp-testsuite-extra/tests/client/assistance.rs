//! Windows Remote Assistance with the client as the expert.

use core::time::Duration;

use ironrdp::session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_assistance::encomsp::client::EncomspClient;
use ironrdp_assistance::encomsp::pdu::{
    ChangeParticipantControlLevelPdu, ChangeParticipantControlLevelResponsePdu, ControlLevelFlags, EncomspOrder,
    GraphicsStreamPausedPdu, GraphicsStreamResumedPdu, OrderBatch, ParticipantCreatedPdu, ParticipantFlags,
    UnicodeString,
};
use ironrdp_assistance::remdesk::pdu::CtlPdu;
use ironrdp_assistance::remdesk::{RemdeskClient, RemdeskPdu};
use ironrdp_client::assistance::{Invitation, MachineAddress, RaErrorCode, RemoteAssistance, RemoteAssistanceEvent};
use ironrdp_client::config::{Config, ConfigBuilder, Destination};
use ironrdp_client::output_channel::{OutputEventReceiver, OutputEventSender, output_channel};
use ironrdp_client::rdp::{RdpInputEvent, RdpOutputEvent};
use ironrdp_client::{
    __test_build_connector, __test_connect_remote_assistance, __test_ordered_input_channel,
    __test_remote_assistance_control,
};
use ironrdp_connector::{ClientConnectorState, Credentials, Sequence as _};
use ironrdp_core::{WriteBuf, decode, encode_vec};
use ironrdp_pdu::mcs::SendDataRequest;
use ironrdp_pdu::rdp::ClientInfoPdu;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_pdu::x224::X224;
use ironrdp_svc::{StaticChannelSet, SvcProcessor as _};
use rstest::rstest;
use tokio::sync::watch;

/// A first-type invitation from FreeRDP's `TestCommonAssistance.c`.
const INVITATION: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"Unicode\" ?><UPLOADINFO TYPE=\"Escalated\"><UPLOADDATA USERNAME=\"A",
    "dministrator\" RCTICKET=\"65538,1,10.0.3.105:3389;winxpsp3.contoso3.com:3389,*,rb+v0oPmEISmi8N2zK/vu",
    "hgul/ABqlDt6wW0VxMyxK8=,*,*,IuaRySSbPDNna4+2mKcsKxsbJFI=\"RCTICKETENCRYPTED=\"1\" DtStart=\"13149057",
    "41\" DtLength=\"180\" PassStub=\"RT=0PvIndan52*\" L=\"0\" /></UPLOADINFO>",
);

/// The help session ID (`RASessionID`) of [`INVITATION`].
const SESSION_ID: &str = "rb+v0oPmEISmi8N2zK/vuhgul/ABqlDt6wW0VxMyxK8=";

fn assistance() -> RemoteAssistance {
    RemoteAssistance::from_invitation_file(INVITATION.as_bytes(), "password").expect("usable invitation")
}

fn builder() -> ConfigBuilder {
    ConfigBuilder::new()
        .with_client_build(1)
        .with_client_dir(r"C:\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_certificate_validation(ironrdp_tls::CertificateValidation::Strict)
}

fn config(assistance: Option<RemoteAssistance>) -> Config {
    let builder = builder()
        .with_destination(Destination::from_parts("novice.invalid", 3389))
        .with_username("expert")
        .with_password("secret");
    match assistance {
        Some(assistance) => builder.with_remote_assistance(assistance),
        None => builder,
    }
    .build()
    .expect("supported Remote Assistance test configuration")
}

async fn next_deferred_event(sender: &OutputEventSender, receiver: &mut OutputEventReceiver) -> Option<RdpOutputEvent> {
    let (_close_sender, mut close_receiver) = watch::channel(false);
    assert!(
        sender
            .__test_send_deferred(&mut close_receiver)
            .await
            .expect("output channel is open")
    );
    receiver.recv().await
}

fn participant_orders(flags: ParticipantFlags) -> Vec<u8> {
    let order = EncomspOrder::ParticipantCreated(ParticipantCreatedPdu {
        participant_id: 7,
        group_id: 0,
        flags: flags | ParticipantFlags::IS_PARTICIPANT,
        friendly_name: UnicodeString::new("expert".to_owned()).expect("short name"),
    });
    orders(vec![order])
}

fn orders(orders: Vec<EncomspOrder>) -> Vec<u8> {
    encode_vec(&OrderBatch { orders }).expect("encode orders")
}

fn remdesk_message(ctl: CtlPdu) -> Vec<u8> {
    encode_vec(&RemdeskPdu::Ctl(ctl)).expect("encode remdesk message")
}

// oracle: mutant guard against an invitation without addresses, for which `with_remote_assistance` would keep the
// previous destination
#[test]
fn an_invitation_without_addresses_is_refused() {
    let mut invitation = Invitation::parse_bytes(INVITATION.as_bytes(), Some("password")).expect("valid invitation");
    invitation.addresses.clear();

    assert!(RemoteAssistance::new(invitation, "password").is_err());
}

// oracle: mutant guard against the connector's debug log showing the help session ID, which MS-RA §2.2.7.2 puts in
// the WorkingDir field of the Client Info PDU
#[test]
fn the_client_info_log_leaves_out_the_help_session_id() {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt as _;

    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<String>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Logs {
        fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            struct Fields(String);
            impl tracing::field::Visit for Fields {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn core::fmt::Debug) {
                    self.0.push_str(&format!("{}={value:?} ", field.name()));
                }
            }
            let mut fields = Fields(String::new());
            event.record(&mut fields);
            self.0.lock().expect("log lock").push_str(&fields.0);
        }
    }

    let mut connector = __test_build_connector(&config(Some(assistance())), None).expect("build connector");
    connector.state = ClientConnectorState::SecureSettingsExchange {
        io_channel_id: 1003,
        user_channel_id: 1002,
    };
    let logs = Logs::default();
    let mut output = WriteBuf::new();
    tracing::subscriber::with_default(tracing_subscriber::registry().with(logs.clone()), || {
        connector.step_no_input(&mut output).expect("send the Client Info PDU");
    });

    let data = decode::<X224<SendDataRequest<'_>>>(output.filled())
        .expect("send data request")
        .0;
    let pdu = decode::<ClientInfoPdu>(data.user_data.as_ref()).expect("Client Info PDU");
    assert_eq!(pdu.client_info.work_dir, SESSION_ID);
    let logs = logs.0.lock().expect("log lock");
    assert!(logs.contains("work_dir_len"), "the Client Info PDU is logged: {logs}");
    assert!(!logs.contains(SESSION_ID), "{logs}");
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/common/assistance.c
// (freerdp_assistance_populate_settings_from_assistance_file: the first address and port, the novice's user name)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:client/common/cmdline.c (NLA off in Remote Assistance mode)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/info.c (rdp_write_info_packet: password "*",
// alternate shell "*" when the invitation has a PassStub, the help session ID as working directory)
#[test]
fn the_connection_answers_the_invitation() {
    let config = config(Some(assistance()));

    assert_eq!(config.destination().name(), "10.0.3.105");
    assert_eq!(config.destination().port(), 3389);
    let connector = config.connector();
    assert!(!connector.enable_credssp);
    let Credentials::UsernamePassword { username, password } = &connector.credentials else {
        panic!("Remote Assistance logs on with a user name and password");
    };
    assert_eq!(username, "Administrator");
    assert_eq!(password, "*");
    assert_eq!(connector.alternate_shell, "*");
    assert_eq!(connector.work_dir, SESSION_ID);
}

// oracle: spec MS-RA §2.2.7.2 ("Password (Variable): This field MUST be filled with "*"", so the password of explicit
// credentials set before the invitation must not reach the novice)
#[test]
fn explicit_credentials_give_way_to_the_invitation() {
    let config = builder()
        .with_credentials(Credentials::UsernamePassword {
            username: "expert".to_owned(),
            password: "secret".to_owned(),
        })
        .with_remote_assistance(assistance())
        .build()
        .expect("supported Remote Assistance test configuration");

    let Credentials::UsernamePassword { username, password } = &config.connector().credentials else {
        panic!("Remote Assistance logs on with a user name and password");
    };
    assert_eq!(username, "Administrator");
    assert_eq!(password, "*");
}

// oracle: spec MS-RA §2.2.7.2 (UserName is the one the expert provides when the invitation names none)
#[test]
fn the_explicit_user_name_is_kept_when_the_invitation_names_none() {
    let invitation = INVITATION.replace("USERNAME=\"Administrator\" ", "");
    let assistance =
        RemoteAssistance::from_invitation_file(invitation.as_bytes(), "password").expect("usable invitation");
    let config = builder()
        .with_credentials(Credentials::UsernamePassword {
            username: "expert".to_owned(),
            password: "secret".to_owned(),
        })
        .with_remote_assistance(assistance)
        .build()
        .expect("supported Remote Assistance test configuration");

    let Credentials::UsernamePassword { username, password } = &config.connector().credentials else {
        panic!("Remote Assistance logs on with a user name and password");
    };
    assert_eq!(username, "expert");
    assert_eq!(password, "*");
}

// oracle: spec MS-RA §2.2.7.2 (WorkingDir is the ID string of the Auth String Node)
// oracle: mutant guard against keeping RemoteApp mode, in which the client sends an empty working directory
#[test]
fn remote_app_mode_is_turned_off() {
    let config = builder()
        .with_destination(Destination::from_parts("novice.invalid", 3389))
        .with_remote_application_mode(true)
        .with_remote_assistance(assistance())
        .build()
        .expect("supported Remote Assistance test configuration");

    let connector = config.connector();
    assert!(!connector.remote_application_mode);
    assert_eq!(connector.alternate_shell, "*");
    assert_eq!(connector.work_dir, SESSION_ID);
}

// oracle: mutant guard against exporting the help session ID, which MS-RA §2.2.7.2 puts in WorkingDir, or printing it
// in debug output
#[test]
fn the_help_session_id_stays_out_of_exports_and_debug_output() {
    let config = config(Some(assistance()));

    assert_eq!(config.connector().work_dir, SESSION_ID);
    assert_eq!(config.properties().get::<&str>("shell working directory"), None);
    let debug = format!("{config:?}");
    assert!(
        !debug.contains(SESSION_ID),
        "Config debug output shows the help session ID"
    );
}

// oracle: spec MS-RAI §2.2.1 (Remote Assistance Connection String 1 lists every address of the novice)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/tcp.c (freerdp_tcp_connect_multi connects to all of
// them in Remote Assistance mode)
#[test]
fn every_address_of_the_invitation_is_kept() {
    let assistance = assistance();
    let addresses: Vec<_> = assistance
        .addresses()
        .iter()
        .map(|address| (address.host.as_str(), address.port))
        .collect();

    assert_eq!(addresses, [("10.0.3.105", 3389), ("winxpsp3.contoso3.com", 3389)]);
}

// oracle: spec MS-RA §2.1 (the remdesk static virtual channel), registered only for a Remote Assistance connection
// oracle: spec MS-RDPEMC §2.1 (the encomsp static virtual channel)
#[rstest]
#[case::remote_assistance(Some(assistance()), true)]
#[case::other_connection(None, false)]
fn connector_registers_the_assistance_channels_only_for_remote_assistance(
    #[case] assistance: Option<RemoteAssistance>,
    #[case] registered: bool,
) {
    let mut connector = __test_build_connector(&config(assistance), None).expect("build connector");

    assert_eq!(
        connector.get_static_channel_processor::<RemdeskClient>().is_some(),
        registered
    );
    assert_eq!(
        connector.get_static_channel_processor::<EncomspClient>().is_some(),
        registered
    );
}

// oracle: spec MS-RDPEMC §3.2.5.2.1 (the Participant-Created PDU describing this participant carries its permissions)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:client/common/client.c (client_encomsp_participant_created requests
// control once when the expert may view but not interact)
#[tokio::test]
async fn control_is_requested_once_when_the_novice_lets_the_expert_view() {
    let (output_sender, mut output_receiver) = output_channel(4);
    let (input_sender, mut ordered_events) = __test_ordered_input_channel();
    let (_, mut encomsp) = assistance()
        .with_request_control(true)
        .__test_processors(&output_sender, &input_sender);

    encomsp
        .process(&participant_orders(ParticipantFlags::MAY_VIEW))
        .expect("process orders");

    assert_eq!(
        next_event(&output_sender, &mut output_receiver).await,
        Some(RemoteAssistanceEvent::Permissions {
            may_view: true,
            may_interact: false
        })
    );
    assert!(matches!(
        ordered_events.try_recv(),
        Ok(RdpInputEvent::RemoteAssistanceControl { interact: true })
    ));

    // The novice took control back: asking again would override its choice.
    encomsp
        .process(&participant_orders(ParticipantFlags::MAY_VIEW))
        .expect("process orders");
    assert!(ordered_events.try_recv().is_err());
}

// oracle: mutant guard against requesting control the expert did not ask for, or already holds.
#[rstest]
#[case::not_requested(false, ParticipantFlags::MAY_VIEW)]
#[case::already_interacting(true, ParticipantFlags::MAY_VIEW.union(ParticipantFlags::MAY_INTERACT))]
#[tokio::test]
async fn control_is_not_requested_unless_needed(#[case] request_control: bool, #[case] flags: ParticipantFlags) {
    let (output_sender, _output_receiver) = output_channel(4);
    let (input_sender, mut ordered_events) = __test_ordered_input_channel();
    let (_, mut encomsp) = assistance()
        .with_request_control(request_control)
        .__test_processors(&output_sender, &input_sender);

    encomsp.process(&participant_orders(flags)).expect("process orders");

    assert!(ordered_events.try_recv().is_err());
}

// oracle: spec MS-RDPEMC §3.2.5.2.3 (the sharing manager answers a control level change request with
// OD_PARTICIPANT_CTRL_CHANGE_RESPONSE)
#[tokio::test]
async fn the_answer_to_a_control_request_is_reported() {
    let (output_sender, mut output_receiver) = output_channel(4);
    let (input_sender, _ordered_events) = __test_ordered_input_channel();
    let (_, mut encomsp) = assistance().__test_processors(&output_sender, &input_sender);
    let answer = EncomspOrder::ChangeParticipantControlLevelResponse(ChangeParticipantControlLevelResponsePdu {
        flags: ControlLevelFlags::REQUEST_VIEW | ControlLevelFlags::REQUEST_INTERACT,
        participant_id: 7,
        reason_code: 0,
    });

    encomsp
        .process(&encode_vec(&OrderBatch { orders: vec![answer] }).expect("encode orders"))
        .expect("process orders");

    assert_eq!(
        next_event(&output_sender, &mut output_receiver).await,
        Some(RemoteAssistanceEvent::ControlRequestAnswered {
            view: true,
            interact: true,
            reason_code: 0
        })
    );
}

/// A port on the loopback interface that nothing listens on.
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    listener.local_addr().expect("bound address").port()
}

fn loopback(port: u16) -> MachineAddress {
    MachineAddress {
        host: "127.0.0.1".to_owned(),
        port,
    }
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/tcp.c (freerdp_tcp_connect_multi tries every
// address of the invitation, not only the first)
// The refused addresses fail at once, so this does not tell trying them all at once from trying them in turn.
#[tokio::test]
async fn the_reachable_address_is_connected_whatever_its_place() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let open = listener.local_addr().expect("bound address").port();
    let addresses = [loopback(closed_port()), loopback(open), loopback(closed_port())];

    let stream = __test_connect_remote_assistance(&addresses, Some(Duration::from_secs(10)))
        .await
        .expect("one address is reachable");
    // A refused port that another test rebinds would take the connection instead: fail rather than wait.
    let (_accepted, peer) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .expect("the client connected to this listener")
        .expect("accept the connection");
    assert_eq!(stream.local_addr().expect("connected stream"), peer);
}

// oracle: mutant guard against joining an IPv6 literal and its port without brackets, which leaves them inseparable
#[tokio::test]
async fn an_ipv6_address_is_connected() {
    let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
        // UNTESTED: hosts without IPv6 loopback.
        return;
    };
    let address = MachineAddress {
        host: "::1".to_owned(),
        port: listener.local_addr().expect("bound address").port(),
    };

    let stream = __test_connect_remote_assistance(&[address], Some(Duration::from_secs(10)))
        .await
        .expect("the IPv6 loopback address is reachable");
    let (_accepted, peer) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .expect("the client connected to this listener")
        .expect("accept the connection");
    assert_eq!(stream.local_addr().expect("connected stream"), peer);
}

// oracle: mutant guard against reporting a connection when no address of the invitation is reachable
#[tokio::test]
async fn no_reachable_address_fails_the_connection() {
    let addresses = [loopback(closed_port()), loopback(closed_port())];

    let result = __test_connect_remote_assistance(&addresses, Some(Duration::from_secs(10))).await;
    assert!(result.is_err());
}

/// The next deferred output event, when it is a Remote Assistance event.
#[expect(clippy::panic, reason = "a test helper names the unexpected event")]
async fn next_event(sender: &OutputEventSender, receiver: &mut OutputEventReceiver) -> Option<RemoteAssistanceEvent> {
    match next_deferred_event(sender, receiver).await {
        Some(RdpOutputEvent::RemoteAssistance(event)) => Some(event),
        Some(other) => panic!("expected a Remote Assistance event, got {other:?}"),
        None => None,
    }
}

// oracle: spec MS-RA §3.3.5 (a version 1 novice accepts the authentication, then the remote control request, each with a
// NO_ERROR result) and MS-RA §2.2.1.10 and §2.2.1.5 (later results and the disconnect message)
#[tokio::test]
async fn the_novices_answers_are_reported() {
    let (output_sender, mut output_receiver) = output_channel(8);
    let (input_sender, _) = __test_ordered_input_channel();
    let (mut remdesk, _) = assistance().__test_processors(&output_sender, &input_sender);
    remdesk.start().expect("start the remdesk channel");

    for message in [
        CtlPdu::ServerAnnounce,
        CtlPdu::Result(RaErrorCode::NO_ERROR),
        CtlPdu::Result(RaErrorCode::NO_ERROR),
        CtlPdu::Result(RaErrorCode::SHADOW_END_UNKNOWN),
        CtlPdu::Disconnect,
    ] {
        remdesk.process(&remdesk_message(message)).expect("process message");
    }

    for expected in [
        RemoteAssistanceEvent::Established,
        RemoteAssistanceEvent::Result(RaErrorCode::SHADOW_END_UNKNOWN),
        RemoteAssistanceEvent::Disconnected,
    ] {
        assert_eq!(next_event(&output_sender, &mut output_receiver).await, Some(expected));
    }
}

// oracle: spec MS-RA §3.5.5 (SAFERROR_HELPEESAIDNO: the novice refused the expert)
#[tokio::test]
async fn a_refusal_is_reported() {
    let (output_sender, mut output_receiver) = output_channel(4);
    let (input_sender, _) = __test_ordered_input_channel();
    let (mut remdesk, _) = assistance().__test_processors(&output_sender, &input_sender);
    remdesk.start().expect("start the remdesk channel");

    remdesk
        .process(&remdesk_message(CtlPdu::ServerAnnounce))
        .expect("process announcement");
    remdesk
        .process(&remdesk_message(CtlPdu::Result(RaErrorCode::HELPEE_SAID_NO)))
        .expect("process result");

    assert_eq!(
        next_event(&output_sender, &mut output_receiver).await,
        Some(RemoteAssistanceEvent::Rejected(RaErrorCode::HELPEE_SAID_NO))
    );
}

// oracle: spec MS-RDPEMC §3.2.5.3.1 and §3.2.5.3.2 (the sharing manager pauses and resumes the graphics stream) and
// MS-RDPEMC §3.2.5.2.1 (a Participant-Created PDU without IS_PARTICIPANT is about another participant)
#[tokio::test]
async fn sharing_pauses_and_resumes_are_reported() {
    let (output_sender, mut output_receiver) = output_channel(4);
    let (input_sender, _) = __test_ordered_input_channel();
    let (_, mut encomsp) = assistance().__test_processors(&output_sender, &input_sender);
    let other_participant = EncomspOrder::ParticipantCreated(ParticipantCreatedPdu {
        participant_id: 8,
        group_id: 0,
        flags: ParticipantFlags::MAY_VIEW,
        friendly_name: UnicodeString::new("novice".to_owned()).expect("short name"),
    });

    encomsp
        .process(&orders(vec![
            other_participant,
            EncomspOrder::GraphicsStreamPaused(GraphicsStreamPausedPdu),
            EncomspOrder::GraphicsStreamResumed(GraphicsStreamResumedPdu),
        ]))
        .expect("process orders");

    // The order about another participant reports no permissions.
    for expected in [
        RemoteAssistanceEvent::SharingPaused,
        RemoteAssistanceEvent::SharingResumed,
    ] {
        assert_eq!(next_event(&output_sender, &mut output_receiver).await, Some(expected));
    }
}

// oracle: mutant guard against `RdpInputSender::remote_assistance_control` queuing anything but the control request
// the session turns into an encomsp frame
#[test]
fn the_input_sender_queues_the_control_request() {
    let (sender, mut ordered) = __test_ordered_input_channel();

    sender.remote_assistance_control(false).expect("queue the request");

    let Ok(RdpInputEvent::RemoteAssistanceControl { interact }) = ordered.try_recv() else {
        unreachable!("the request is queued on the ordered channel");
    };
    let mut stage = stage_with_encomsp(&[]);
    let outputs = __test_remote_assistance_control(&mut stage, interact).expect("control request");
    assert_control_request(&outputs, ControlLevelFlags::REQUEST_VIEW, 0);
}

fn stage(static_channels: StaticChannelSet) -> ActiveStage {
    ActiveStageBuilder {
        static_channels,
        user_channel_id: 1002,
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

/// An active stage whose encomsp channel has processed `orders`.
fn stage_with_encomsp(orders: &[u8]) -> ActiveStage {
    let (output_sender, _) = output_channel(4);
    let (input_sender, _) = __test_ordered_input_channel();
    let (_, mut encomsp) = assistance().__test_processors(&output_sender, &input_sender);
    if !orders.is_empty() {
        encomsp.process(orders).expect("process orders");
    }
    let mut channels = StaticChannelSet::new();
    channels.insert(encomsp);
    channels.attach_channel_id(core::any::TypeId::of::<EncomspClient>(), 1005);
    stage(channels)
}

/// Asserts that `outputs` is a single response frame ending with the control level change request.
fn assert_control_request(outputs: &[ActiveStageOutput], flags: ControlLevelFlags, participant_id: u32) {
    let expected = encode_vec(&ChangeParticipantControlLevelPdu { flags, participant_id }).expect("encode request");
    assert!(
        matches!(outputs, [ActiveStageOutput::ResponseFrame(frame)] if frame.ends_with(&expected)),
        "expected one response frame ending with the encoded control level change request, got {outputs:?}"
    );
}

// oracle: spec MS-RDPEMC §2.2.4.3 (OD_PARTICIPANT_CTRL_CHANGE: REQUEST_VIEW and REQUEST_INTERACT to take control,
// REQUEST_VIEW alone to give it back)
// The participant ID 0 documents the client's default before the sharing manager assigns one, which no source decides.
#[rstest]
#[case::take_control(true, ControlLevelFlags::REQUEST_VIEW.union(ControlLevelFlags::REQUEST_INTERACT))]
#[case::give_control_back(false, ControlLevelFlags::REQUEST_VIEW)]
fn a_control_request_is_sent_on_the_encomsp_channel(#[case] interact: bool, #[case] flags: ControlLevelFlags) {
    let mut stage = stage_with_encomsp(&[]);

    let outputs = __test_remote_assistance_control(&mut stage, interact).expect("control request");

    assert_control_request(&outputs, flags, 0);
}

// oracle: spec MS-RDPEMC §3.2.5.2.1 (a Participant-Created PDU with IS_PARTICIPANT refers to the participant itself)
// oracle: spec MS-RDPEMC §2.2.4.3 (ParticipantId identifies the participant whose control level changes)
#[test]
fn a_control_request_carries_the_assigned_participant_id() {
    let mut stage = stage_with_encomsp(&participant_orders(ParticipantFlags::MAY_VIEW));

    let outputs = __test_remote_assistance_control(&mut stage, true).expect("control request");

    assert_control_request(
        &outputs,
        ControlLevelFlags::REQUEST_VIEW.union(ControlLevelFlags::REQUEST_INTERACT),
        7,
    );
}

// oracle: mutant guard against failing a session that has no encomsp channel when the embedder asks for control.
#[test]
fn a_control_request_without_the_encomsp_channel_is_ignored() {
    let mut stage = stage(StaticChannelSet::new());

    let outputs = __test_remote_assistance_control(&mut stage, true).expect("control request");

    assert!(outputs.is_empty());
}
