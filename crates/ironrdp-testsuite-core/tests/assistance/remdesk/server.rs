use ironrdp_assistance::invitation::{ExpertBlob, Invitation, hex_decode, verify_encrypted_pass_stub};
use ironrdp_assistance::remdesk::pdu::{CtlPdu, VersionInfo};
use ironrdp_assistance::remdesk::{
    RaErrorCode, RaProtocolVersion, RemdeskClient, RemdeskClientConfig, RemdeskClientState, RemdeskServer,
    RemdeskServerHandler,
};
use ironrdp_pdu::gcc::ChannelOptions;
use ironrdp_svc::{SvcMessage, SvcProcessor as _};

use super::{ctl_bytes, decoded_ctl, with_header};
use crate::assistance::{TYPE1_PASSWORD, TYPE2_PASSWORD, assert_show_protocol, samples};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Authenticate {
        ra_connection_string: String,
        expert_blob: String,
    },
    VerifyPassword {
        expert_blob: String,
        encrypted_password: Option<Vec<u8>>,
    },
    RemoteControlDesktop(String),
    Established,
    Result(RaErrorCode),
    Disconnected,
    ExpertName(Vec<u8>),
}

/// Handler that records requests and answers them with fixed verdicts.
#[derive(Clone, Default)]
struct Judge {
    events: crate::assistance::Recorder<Event>,
    verdict: Option<RaErrorCode>,
}

impl Judge {
    fn verdict(&self) -> RaErrorCode {
        self.verdict.unwrap_or(RaErrorCode::NO_ERROR)
    }
}

impl RemdeskServerHandler for Judge {
    fn authenticate(&mut self, ra_connection_string: &str, expert_blob: &str) -> RaErrorCode {
        self.events.push(Event::Authenticate {
            ra_connection_string: ra_connection_string.to_owned(),
            expert_blob: expert_blob.to_owned(),
        });
        self.verdict()
    }

    fn verify_password(&mut self, expert_blob: &str, encrypted_password: Option<&[u8]>) -> RaErrorCode {
        self.events.push(Event::VerifyPassword {
            expert_blob: expert_blob.to_owned(),
            encrypted_password: encrypted_password.map(<[u8]>::to_vec),
        });
        self.verdict()
    }

    fn remote_control_desktop(&mut self, ra_connection_string: &str) -> RaErrorCode {
        self.events
            .push(Event::RemoteControlDesktop(ra_connection_string.to_owned()));
        self.verdict()
    }

    fn established(&mut self) {
        self.events.push(Event::Established);
    }

    fn result(&mut self, result: RaErrorCode) {
        self.events.push(Event::Result(result));
    }

    fn disconnected(&mut self) {
        self.events.push(Event::Disconnected);
    }

    fn expert_name(&mut self, name: &[u8]) {
        self.events.push(Event::ExpertName(name.to_vec()));
    }
}

fn started(judge: &Judge) -> RemdeskServer {
    let mut server = RemdeskServer::new(Box::new(judge.clone()));
    // oracle: spec MS-RA §3.6.5 (announcement and version information first)
    assert_eq!(
        decoded_ctl(server.start().unwrap()),
        [CtlPdu::ServerAnnounce, CtlPdu::VersionInfo(VersionInfo::SUPPORTED)]
    );
    server
}

fn process(server: &mut RemdeskServer, ctl: CtlPdu) -> Vec<CtlPdu> {
    decoded_ctl(server.process(&ctl_bytes(ctl)).unwrap())
}

// oracle: spec MS-RA §3.6.5
#[test]
fn version_2_expert_is_judged_with_its_encrypted_password() {
    let judge = Judge::default();
    let mut server = started(&judge);

    assert!(
        process(
            &mut server,
            CtlPdu::ExpertOnVista {
                encrypted_password: vec![1, 2, 3]
            }
        )
        .is_empty()
    );
    assert_eq!(server.protocol_version(), Some(RaProtocolVersion::V2));

    let answer = process(
        &mut server,
        CtlPdu::VerifyPassword {
            expert_blob: "8;NAME=Ex".to_owned(),
        },
    );
    assert_eq!(answer, [CtlPdu::Result(RaErrorCode::NO_ERROR)]);
    assert!(server.is_established());
    assert_eq!(
        judge.events.take(),
        [
            Event::VerifyPassword {
                expert_blob: "8;NAME=Ex".to_owned(),
                encrypted_password: Some(vec![1, 2, 3]),
            },
            Event::Established,
        ]
    );
}

// oracle: spec MS-RA §3.4.5
#[test]
fn version_1_expert_is_authenticated_then_granted_control() {
    let judge = Judge::default();
    let mut server = started(&judge);

    assert!(process(&mut server, CtlPdu::VersionInfo(VersionInfo::SUPPORTED)).is_empty());
    assert_eq!(server.protocol_version(), Some(RaProtocolVersion::V1));

    let authenticate = CtlPdu::Authenticate {
        ra_connection_string: "TICKET".to_owned(),
        expert_blob: "8;NAME=Ex".to_owned(),
    };
    assert_eq!(
        process(&mut server, authenticate),
        [CtlPdu::Result(RaErrorCode::NO_ERROR)]
    );
    assert!(!server.is_established(), "control is not granted yet");

    let control = CtlPdu::RemoteControlDesktop {
        ra_connection_string: "TICKET".to_owned(),
    };
    assert_eq!(process(&mut server, control), [CtlPdu::Result(RaErrorCode::NO_ERROR)]);
    assert!(server.is_established());

    assert_eq!(
        judge.events.take(),
        [
            Event::Authenticate {
                ra_connection_string: "TICKET".to_owned(),
                expert_blob: "8;NAME=Ex".to_owned(),
            },
            Event::RemoteControlDesktop("TICKET".to_owned()),
            Event::Established,
        ]
    );
}

// oracle: spec MS-RA §3.4.5 (the expert authenticates with the connection string before the novice shadows)
#[test]
fn control_request_before_authentication_is_refused() {
    let judge = Judge::default();
    let mut server = started(&judge);

    let control = CtlPdu::RemoteControlDesktop {
        ra_connection_string: "TICKET".to_owned(),
    };
    assert_eq!(
        process(&mut server, control),
        [CtlPdu::Result(RaErrorCode::INVALID_PASSWORD)]
    );
    assert!(!server.is_established());
    assert!(judge.events.take().is_empty(), "the handler is not asked");
}

// oracle: spec MS-RA §3.4.5 (SAFERROR_INVALIDPASSWORD for a wrong connection string)
#[test]
fn control_request_after_rejected_authentication_is_refused() {
    let judge = Judge {
        verdict: Some(RaErrorCode::INVALID_PASSWORD),
        ..Judge::default()
    };
    let mut server = started(&judge);

    let authenticate = CtlPdu::Authenticate {
        ra_connection_string: "WRONG".to_owned(),
        expert_blob: String::new(),
    };
    assert_eq!(
        process(&mut server, authenticate),
        [CtlPdu::Result(RaErrorCode::INVALID_PASSWORD)]
    );
    let control = CtlPdu::RemoteControlDesktop {
        ra_connection_string: "WRONG".to_owned(),
    };
    assert_eq!(
        process(&mut server, control),
        [CtlPdu::Result(RaErrorCode::INVALID_PASSWORD)]
    );
    assert!(!server.is_established());
    assert_eq!(
        judge.events.take(),
        [Event::Authenticate {
            ra_connection_string: "WRONG".to_owned(),
            expert_blob: String::new(),
        }]
    );
}

// oracle: mutant guard against authentication outliving a disconnection or a restart
#[test]
fn authentication_ends_with_the_session() {
    let judge = Judge::default();
    let authenticate = || CtlPdu::Authenticate {
        ra_connection_string: "TICKET".to_owned(),
        expert_blob: String::new(),
    };
    let control = || CtlPdu::RemoteControlDesktop {
        ra_connection_string: "TICKET".to_owned(),
    };
    let refused = [CtlPdu::Result(RaErrorCode::INVALID_PASSWORD)];

    let mut server = started(&judge);
    process(&mut server, authenticate());
    assert!(process(&mut server, CtlPdu::Disconnect).is_empty());
    assert_eq!(
        process(&mut server, control()),
        refused,
        "after the expert disconnected"
    );

    process(&mut server, authenticate());
    let _ = server.disconnect();
    assert_eq!(
        process(&mut server, control()),
        refused,
        "after the novice disconnected"
    );

    process(&mut server, authenticate());
    server.start().unwrap();
    assert_eq!(process(&mut server, control()), refused, "after a restart");
}

// oracle: reference FreeRDP remdesk_main.c (CHANNEL_OPTION_SHOW_PROTOCOL) and spec MS-RDPBCGR §3.1.5.2.1
#[test]
fn server_messages_carry_show_protocol() {
    let mut server = RemdeskServer::new(Box::new(Judge::default()));
    assert_eq!(
        server.channel_options(),
        ChannelOptions::INITIALIZED
            | ChannelOptions::ENCRYPT_RDP
            | ChannelOptions::COMPRESS_RDP
            | ChannelOptions::SHOW_PROTOCOL
    );
    assert_show_protocol(server.start().unwrap());
    assert_show_protocol(server.send_result(RaErrorCode::NO_ERROR).into());
    assert_show_protocol(server.disconnect().into());
}

// oracle: spec MS-RA §2.2.1.3 (msgType values); mutant guard against malformed packets being dropped or changing state
#[test]
fn malformed_packet_fails_and_unknown_message_is_skipped() {
    let judge = Judge::default();
    let mut server = started(&judge);

    assert!(server.process(&[0x0E, 0x00, 0x00]).is_err());
    assert!(
        server
            .process(&with_header(&[0x0D, 0x00, 0x00, 0x00]))
            .unwrap()
            .is_empty()
    );
    assert_eq!(server.protocol_version(), None);
    assert!(judge.events.take().is_empty());
}

// oracle: spec MS-RA §3.4.5 (SAFERROR_INCOMPATIBLEVERSION returned to the expert) and §2.2.1.8 (the version 1 novice
// disconnects)
#[test]
fn incompatible_version_is_refused_and_ends_the_session() {
    let judge = Judge::default();
    let mut server = started(&judge);

    assert_eq!(
        process(&mut server, CtlPdu::VersionInfo(VersionInfo { major: 2, minor: 0 })),
        [CtlPdu::Result(RaErrorCode::INCOMPATIBLE_VERSION), CtlPdu::Disconnect]
    );
    let authenticate = CtlPdu::Authenticate {
        ra_connection_string: "TICKET".to_owned(),
        expert_blob: String::new(),
    };
    assert!(process(&mut server, authenticate).is_empty());
    let control = CtlPdu::RemoteControlDesktop {
        ra_connection_string: "TICKET".to_owned(),
    };
    assert!(process(&mut server, control).is_empty());
    let verify = CtlPdu::VerifyPassword {
        expert_blob: String::new(),
    };
    assert!(process(&mut server, verify).is_empty());
    assert!(!server.is_established());
    assert!(judge.events.take().is_empty(), "the handler is not asked");

    server.start().unwrap();
    let authenticate = CtlPdu::Authenticate {
        ra_connection_string: "TICKET".to_owned(),
        expert_blob: String::new(),
    };
    assert_eq!(
        process(&mut server, authenticate),
        [CtlPdu::Result(RaErrorCode::NO_ERROR)],
        "a restart forgets the refusal"
    );
}

// oracle: spec MS-RA §3.6.5 (PASSWORDS_DONT_MATCH)
#[test]
fn rejected_expert_is_not_established() {
    let judge = Judge {
        verdict: Some(RaErrorCode::PASSWORDS_DONT_MATCH),
        ..Judge::default()
    };
    let mut server = started(&judge);

    let answer = process(
        &mut server,
        CtlPdu::VerifyPassword {
            expert_blob: String::new(),
        },
    );
    assert_eq!(answer, [CtlPdu::Result(RaErrorCode::PASSWORDS_DONT_MATCH)]);
    assert!(!server.is_established());
}

// oracle: spec MS-RA §2.2.1.5, §2.2.1.10, §2.2.1.14
#[test]
fn expert_reports_reach_the_handler() {
    let judge = Judge::default();
    let mut server = started(&judge);

    process(&mut server, CtlPdu::ExpertName { name: b"E".to_vec() });
    process(&mut server, CtlPdu::Result(RaErrorCode::INCOMPATIBLE_VERSION));
    process(&mut server, CtlPdu::Disconnect);

    assert_eq!(
        judge.events.take(),
        [
            Event::ExpertName(b"E".to_vec()),
            Event::Result(RaErrorCode::INCOMPATIBLE_VERSION),
            Event::Disconnected,
        ]
    );
    assert_eq!(decoded_ctl(server.disconnect().into()), [CtlPdu::Disconnect]);
}

/// Novice handler that checks the expert against an invitation, as a real novice does.
struct InvitationJudge {
    password: &'static str,
    pass_stub: String,
    connection_string: String,
}

impl InvitationJudge {
    fn pass_matches(&self, expert_blob: &str) -> bool {
        ExpertBlob::parse(expert_blob)
            .ok()
            .and_then(|blob| blob.pass)
            .and_then(|pass| hex_decode(&pass).ok())
            .is_some_and(|encrypted| verify_encrypted_pass_stub(self.password, &self.pass_stub, &encrypted))
    }
}

impl RemdeskServerHandler for InvitationJudge {
    fn authenticate(&mut self, ra_connection_string: &str, expert_blob: &str) -> RaErrorCode {
        if ra_connection_string == self.connection_string && self.pass_matches(expert_blob) {
            RaErrorCode::NO_ERROR
        } else {
            RaErrorCode::INVALID_PASSWORD
        }
    }

    fn verify_password(&mut self, expert_blob: &str, encrypted_password: Option<&[u8]>) -> RaErrorCode {
        let vista_matches = encrypted_password
            .is_some_and(|encrypted| verify_encrypted_pass_stub(self.password, &self.pass_stub, encrypted));
        if vista_matches && self.pass_matches(expert_blob) {
            RaErrorCode::NO_ERROR
        } else {
            RaErrorCode::PASSWORDS_DONT_MATCH
        }
    }
}

/// Delivers messages between the two processors until neither has anything left to say.
fn exchange(server: &mut RemdeskServer, client: &mut RemdeskClient) {
    let mut to_client: Vec<SvcMessage> = server.start().unwrap();
    let mut to_server: Vec<SvcMessage> = client.start().unwrap();
    for _ in 0..10 {
        if to_client.is_empty() && to_server.is_empty() {
            return;
        }
        let mut next_to_server = Vec::new();
        for message in to_client.drain(..) {
            next_to_server.extend(client.process(&message.encode_unframed_pdu().unwrap()).unwrap());
        }
        let mut next_to_client = Vec::new();
        for message in to_server.drain(..).chain(next_to_server) {
            next_to_client.extend(server.process(&message.encode_unframed_pdu().unwrap()).unwrap());
        }
        to_client = next_to_client;
    }
    panic!("the processors kept exchanging messages");
}

fn run_session(document: &str, password: &'static str, expert_password: &str) -> (RemdeskServer, RemdeskClient) {
    let invitation = Invitation::parse(document, Some(password)).unwrap();
    let mut server = RemdeskServer::new(Box::new(InvitationJudge {
        password,
        pass_stub: invitation.pass_stub.clone().unwrap(),
        connection_string: invitation.ra_connection_string().unwrap().to_owned(),
    }));
    let config = RemdeskClientConfig::from_invitation(&invitation, expert_password, "Expert".to_owned()).unwrap();
    let mut client = RemdeskClient::new(config, Box::new(crate::assistance::Recorder::<()>::default()));
    exchange(&mut server, &mut client);
    (server, client)
}

impl ironrdp_assistance::remdesk::RemdeskClientHandler for crate::assistance::Recorder<()> {}

// oracle: spec MS-RA §3.3.5, §3.4.5 driven end to end with FreeRDP's sample invitation
#[test]
fn version_1_session_is_established_with_the_right_password() {
    let (server, client) = run_session(samples::INCIDENT_FILE_TYPE1, TYPE1_PASSWORD, TYPE1_PASSWORD);

    assert_eq!(server.protocol_version(), Some(RaProtocolVersion::V1));
    assert!(server.is_established());
    assert_eq!(client.state(), RemdeskClientState::Established);
}

// oracle: spec MS-RA §3.5.5, §3.6.5 driven end to end with FreeRDP's sample invitation
#[test]
fn version_2_session_is_established_with_the_right_password() {
    let (server, client) = run_session(samples::INCIDENT_FILE_TYPE2, TYPE2_PASSWORD, TYPE2_PASSWORD);

    assert_eq!(server.protocol_version(), Some(RaProtocolVersion::V2));
    assert!(server.is_established());
    assert_eq!(client.state(), RemdeskClientState::Established);
}

// oracle: spec MS-RA §3.4.5 (SAFERROR_INVALIDPASSWORD), §3.6.5 (PASSWORDS_DONT_MATCH)
#[test]
fn session_with_the_wrong_password_is_refused() {
    let (server, client) = run_session(samples::INCIDENT_FILE_TYPE1, TYPE1_PASSWORD, "wrong");
    assert!(!server.is_established());
    assert_eq!(
        client.state(),
        RemdeskClientState::Failed(RaErrorCode::INVALID_PASSWORD)
    );

    let (server, client) = run_session(samples::INCIDENT_FILE_TYPE2, TYPE2_PASSWORD, "wrong");
    assert!(!server.is_established());
    assert_eq!(
        client.state(),
        RemdeskClientState::Failed(RaErrorCode::PASSWORDS_DONT_MATCH)
    );
}
