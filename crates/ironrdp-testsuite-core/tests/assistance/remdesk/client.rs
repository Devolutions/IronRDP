use ironrdp_assistance::invitation::{ExpertBlob, Invitation, hex_encode};
use ironrdp_assistance::remdesk::pdu::{CtlPdu, OtherChannelPacket, VersionInfo};
use ironrdp_assistance::remdesk::{
    RaErrorCode, RaProtocolVersion, RemdeskClient, RemdeskClientConfig, RemdeskClientHandler, RemdeskClientState,
    RemdeskPdu,
};
use ironrdp_svc::SvcProcessor as _;

use super::{ctl_bytes, decoded_ctl, with_header};
use crate::assistance::{TYPE1_ENCRYPTED_PASS_STUB, TYPE1_PASSWORD, assert_show_protocol, samples};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Established,
    Rejected(RaErrorCode),
    Result(RaErrorCode),
    Disconnected,
    NoviceName(Vec<u8>),
    Token(Vec<u8>),
    OtherChannel(OtherChannelPacket),
}

type Recorder = super::Recorder<Event>;

impl RemdeskClientHandler for Recorder {
    fn established(&mut self) {
        self.push(Event::Established);
    }

    fn rejected(&mut self, result: RaErrorCode) {
        self.push(Event::Rejected(result));
    }

    fn result(&mut self, result: RaErrorCode) {
        self.push(Event::Result(result));
    }

    fn disconnected(&mut self) {
        self.push(Event::Disconnected);
    }

    fn novice_name(&mut self, name: &[u8]) {
        self.push(Event::NoviceName(name.to_vec()));
    }

    fn token(&mut self, token: &[u8]) {
        self.push(Event::Token(token.to_vec()));
    }

    fn other_channel_packet(&mut self, packet: &OtherChannelPacket) {
        self.push(Event::OtherChannel(packet.clone()));
    }
}

fn config(version: RaProtocolVersion) -> RemdeskClientConfig {
    RemdeskClientConfig {
        version,
        ra_connection_string: "65538,1,10.0.3.105:3389,*,SESSION,*,*,PARAMS".to_owned(),
        expert_name: "Expert".to_owned(),
        encrypted_pass_stub: TYPE1_ENCRYPTED_PASS_STUB.to_vec(),
    }
}

fn started(version: RaProtocolVersion) -> (RemdeskClient, Recorder) {
    let recorder = Recorder::default();
    let mut client = RemdeskClient::new(config(version), Box::new(recorder.clone()));
    assert!(client.start().unwrap().is_empty(), "the novice speaks first");
    assert_eq!(client.state(), RemdeskClientState::WaitingForAnnounce);
    (client, recorder)
}

fn process(client: &mut RemdeskClient, ctl: CtlPdu) -> Vec<CtlPdu> {
    decoded_ctl(client.process(&ctl_bytes(ctl)).unwrap())
}

fn expected_expert_blob() -> String {
    format!("11;NAME=Expert69;PASS={}", hex_encode(&TYPE1_ENCRYPTED_PASS_STUB))
}

// oracle: spec MS-RA §3.5.5; FreeRDP remdesk_recv_ctl_pdu (EXPERT_ON_VISTA, then VERIFY_PASSWORD)
#[test]
fn version_2_expert_answers_the_announcement_and_is_accepted() {
    let (mut client, recorder) = started(RaProtocolVersion::V2);

    let answer = process(&mut client, CtlPdu::ServerAnnounce);
    assert_eq!(
        answer,
        [
            CtlPdu::ExpertOnVista {
                encrypted_password: TYPE1_ENCRYPTED_PASS_STUB.to_vec()
            },
            CtlPdu::VerifyPassword {
                expert_blob: expected_expert_blob()
            },
        ]
    );
    assert_eq!(client.state(), RemdeskClientState::Authenticating);

    // A version 2 expert drops the novice's version information.
    assert!(process(&mut client, CtlPdu::VersionInfo(VersionInfo::SUPPORTED)).is_empty());

    assert!(process(&mut client, CtlPdu::Result(RaErrorCode::NO_ERROR)).is_empty());
    assert_eq!(client.state(), RemdeskClientState::Established);
    assert_eq!(recorder.take(), [Event::Established]);
}

// oracle: FreeRDP remdesk_recv_ctl_pdu answers REMOTEDESKTOP_CTL_VERSIONINFO
#[test]
fn version_information_before_the_announcement_starts_the_handshake_once() {
    let (mut client, _) = started(RaProtocolVersion::V2);

    assert_eq!(
        process(&mut client, CtlPdu::VersionInfo(VersionInfo::SUPPORTED)).len(),
        2
    );
    assert!(process(&mut client, CtlPdu::ServerAnnounce).is_empty());
}

// oracle: spec MS-RA §3.3.5
#[test]
fn version_1_expert_authenticates_then_requests_control() {
    let (mut client, recorder) = started(RaProtocolVersion::V1);
    let connection_string = config(RaProtocolVersion::V1).ra_connection_string;

    assert_eq!(
        process(&mut client, CtlPdu::ServerAnnounce),
        [
            CtlPdu::VersionInfo(VersionInfo::SUPPORTED),
            CtlPdu::Authenticate {
                ra_connection_string: connection_string.clone(),
                expert_blob: expected_expert_blob(),
            },
        ]
    );
    assert!(process(&mut client, CtlPdu::VersionInfo(VersionInfo::SUPPORTED)).is_empty());

    assert_eq!(
        process(&mut client, CtlPdu::Result(RaErrorCode::NO_ERROR)),
        [CtlPdu::RemoteControlDesktop {
            ra_connection_string: connection_string
        }]
    );
    assert_eq!(client.state(), RemdeskClientState::RequestingControl);
    assert!(recorder.take().is_empty());

    assert!(process(&mut client, CtlPdu::Result(RaErrorCode::NO_ERROR)).is_empty());
    assert_eq!(client.state(), RemdeskClientState::Established);
    assert_eq!(recorder.take(), [Event::Established]);
}

// oracle: reference FreeRDP remdesk_main.c (CHANNEL_OPTION_SHOW_PROTOCOL) and spec MS-RDPBCGR §3.1.5.2.1
#[test]
fn client_messages_carry_show_protocol_in_every_chunk() {
    let recorder = Recorder::default();
    let mut config = config(RaProtocolVersion::V1);
    config.expert_name = "E".repeat(2000);
    let mut client = RemdeskClient::new(config, Box::new(recorder));
    client.start().unwrap();

    let handshake = client.process(&ctl_bytes(CtlPdu::ServerAnnounce)).unwrap();
    assert!(
        assert_show_protocol(handshake) > 2,
        "the long authentication message spans several chunks"
    );
    assert_eq!(assert_show_protocol(client.keep_alive().into()), 1);
    assert_eq!(assert_show_protocol(client.disconnect().into()), 1);
}

// oracle: spec MS-RA §3.3.5 (SAFERROR_INCOMPATIBLEVERSION returned to the novice)
#[test]
fn version_1_expert_refuses_an_incompatible_version() {
    let (mut client, recorder) = started(RaProtocolVersion::V1);

    let answer = process(&mut client, CtlPdu::VersionInfo(VersionInfo { major: 1, minor: 3 }));
    assert_eq!(answer, [CtlPdu::Result(RaErrorCode::INCOMPATIBLE_VERSION)]);
    assert_eq!(
        client.state(),
        RemdeskClientState::Failed(RaErrorCode::INCOMPATIBLE_VERSION)
    );
    assert_eq!(recorder.take(), [Event::Rejected(RaErrorCode::INCOMPATIBLE_VERSION)]);
}

// oracle: spec MS-RA §3.5.5 (SAFERROR_HELPEESAIDNO, PASSWORDS_DONT_MATCH)
#[test]
fn rejection_is_reported() {
    for code in [RaErrorCode::HELPEE_SAID_NO, RaErrorCode::PASSWORDS_DONT_MATCH] {
        let (mut client, recorder) = started(RaProtocolVersion::V2);
        process(&mut client, CtlPdu::ServerAnnounce);

        assert!(process(&mut client, CtlPdu::Result(code)).is_empty());
        assert_eq!(client.state(), RemdeskClientState::Failed(code));
        assert_eq!(recorder.take(), [Event::Rejected(code)]);
    }
}

// oracle: spec MS-RA §3.3.5 (rejected request for control)
#[test]
fn version_1_refused_control_is_reported() {
    let (mut client, recorder) = started(RaProtocolVersion::V1);
    process(&mut client, CtlPdu::ServerAnnounce);
    process(&mut client, CtlPdu::Result(RaErrorCode::NO_ERROR));

    process(&mut client, CtlPdu::Result(RaErrorCode::HELPEE_SAID_NO));
    assert_eq!(client.state(), RemdeskClientState::Failed(RaErrorCode::HELPEE_SAID_NO));
    assert_eq!(recorder.take(), [Event::Rejected(RaErrorCode::HELPEE_SAID_NO)]);
}

// oracle: spec MS-RA §2.2.1.5, §2.2.1.13, §2.2.1.15, §2.2.6 (SAFERROR_SHADOWEND_*), §2.1 (other channels)
#[test]
fn messages_after_establishment_reach_the_handler() {
    let (mut client, recorder) = started(RaProtocolVersion::V2);
    process(&mut client, CtlPdu::ServerAnnounce);
    process(&mut client, CtlPdu::Result(RaErrorCode::NO_ERROR));
    recorder.take();

    assert!(process(&mut client, CtlPdu::NoviceName { name: b"N\0".to_vec() }).is_empty());
    assert!(process(&mut client, CtlPdu::Token { token: vec![1, 2] }).is_empty());
    assert!(process(&mut client, CtlPdu::IsConnected).is_empty());
    assert!(process(&mut client, CtlPdu::Result(RaErrorCode::SHADOW_END_UNKNOWN)).is_empty());
    let chat = OtherChannelPacket {
        channel_name: "70".to_owned(),
        data: b"hello".to_vec(),
    };
    let chat_bytes = ironrdp_core::encode_vec(&RemdeskPdu::Other(chat.clone())).unwrap();
    assert!(client.process(&chat_bytes).unwrap().is_empty());
    assert!(process(&mut client, CtlPdu::Disconnect).is_empty());

    assert_eq!(client.state(), RemdeskClientState::Disconnected);
    assert_eq!(
        recorder.take(),
        [
            Event::NoviceName(b"N\0".to_vec()),
            Event::Token(vec![1, 2]),
            Event::Result(RaErrorCode::SHADOW_END_UNKNOWN),
            Event::OtherChannel(chat),
            Event::Disconnected,
        ]
    );
}

// oracle: spec MS-RA §2.2.1.3 (msgType values); mutant guard against malformed packets being dropped or changing state
#[test]
fn malformed_packet_fails_and_unknown_message_is_skipped() {
    let (mut client, recorder) = started(RaProtocolVersion::V2);

    assert!(client.process(&[0x0E, 0x00, 0x00]).is_err());
    assert!(
        client
            .process(&with_header(&[0x0D, 0x00, 0x00, 0x00]))
            .unwrap()
            .is_empty()
    );
    assert_eq!(client.state(), RemdeskClientState::WaitingForAnnounce);
    assert!(recorder.take().is_empty());
}

// oracle: spec MS-RA §2.2.1.5, §2.2.1.6
#[test]
fn disconnect_and_keep_alive_send_their_messages() {
    let (mut client, _) = started(RaProtocolVersion::V1);

    assert_eq!(decoded_ctl(client.keep_alive().into()), [CtlPdu::IsConnected]);
    assert_eq!(decoded_ctl(client.disconnect().into()), [CtlPdu::Disconnect]);
    assert_eq!(client.state(), RemdeskClientState::Disconnected);
}

// oracle: FreeRDP TestCommonAssistance.c (encrypted PassStub), remdesk_generate_expert_blob
#[test]
fn configuration_from_a_first_type_invitation() {
    let invitation = Invitation::parse(samples::INCIDENT_FILE_TYPE1, None).unwrap();
    let config =
        RemdeskClientConfig::from_invitation(&invitation, TYPE1_PASSWORD, "Edgar Olougouna".to_owned()).unwrap();

    assert_eq!(config.version, RaProtocolVersion::V1);
    assert_eq!(config.ra_connection_string, invitation.rc_ticket.unwrap());
    assert_eq!(config.encrypted_pass_stub, TYPE1_ENCRYPTED_PASS_STUB);

    let blob = ExpertBlob::parse(&config.expert_blob()).unwrap();
    assert_eq!(blob.name.as_deref(), Some("Edgar Olougouna"));
    assert_eq!(blob.pass, Some(hex_encode(&TYPE1_ENCRYPTED_PASS_STUB)));
}

// oracle: mutant guard against the connection string or the encrypted PassStub reaching Debug output
#[test]
fn configuration_debug_output_hides_secrets() {
    let config = config(RaProtocolVersion::V2);
    let debug = format!("{config:?}");
    assert!(debug.contains("version: V2"));
    assert!(debug.contains("expert_name: \"Expert\""));
    assert!(!debug.contains("ra_connection_string"));
    assert!(!debug.contains(&config.ra_connection_string));
    assert!(!debug.contains("encrypted_pass_stub"));
    assert!(!debug.contains(&format!("{:?}", config.encrypted_pass_stub)));
    assert!(!debug.contains(&hex_encode(&config.encrypted_pass_stub)));
}
