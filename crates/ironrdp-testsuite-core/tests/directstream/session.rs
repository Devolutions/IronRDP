use core::time::Duration;
use std::time::Instant;

use ironrdp_directstream::orchestration::DirectStreamParameters;
use ironrdp_directstream::pin::CertificatePin;
use ironrdp_directstream::session::{
    Action, CONNECT_TIMEOUT_HRESULT, ChannelEvent, ClientSession, CloseReason, DEFAULT_CONNECT_TIMEOUT, SessionConfig,
    State, TokenPurpose, UNMAPPED_DISCONNECT_REASON, disconnect_reason,
};

use super::SERVER_CERTIFICATE;

fn parameters(pinned: bool) -> DirectStreamParameters {
    DirectStreamParameters {
        protocol_version: 3,
        target_id: "8:acs:host".to_owned(),
        client_mri: Some("8:acs:client".to_owned()),
        avd_properties: Some("{}".to_owned()),
        ic3_ring: Some("ring3".to_owned()),
        peer_certificate: pinned.then(|| CertificatePin::from_der(SERVER_CERTIFICATE.to_vec()).expect("pin")),
        clipboard_dvc: false,
        rdpdr_dvc: false,
        capabilities_check: false,
        incremental_monitor_updates: false,
    }
}

/// Drives a session up to the session start and returns it with the time the connect budget began.
fn connecting(pinned: bool) -> (ClientSession, Instant) {
    let mut session = ClientSession::new(SessionConfig::new(&parameters(pinned), None));
    assert_eq!(
        session.start().expect("start"),
        [Action::AcquireToken(TokenPurpose::InitialLogin)]
    );
    assert_eq!(
        session.token_acquired("token".to_owned()).expect("token"),
        [Action::Login {
            client_mri: Some("8:acs:client".to_owned()),
            token: "token".to_owned(),
            ic3_ring: "ring3".to_owned(),
        }]
    );
    let now = Instant::now();
    let actions = session.logged_in(now).expect("login");
    assert_eq!(
        actions,
        [Action::StartSession {
            target_id: "8:acs:host".to_owned(),
            avd_properties: Some("{}".to_owned()),
            expected_peer_certificate: parameters(pinned).peer_certificate,
        }]
    );
    assert_eq!(session.state(), State::Connecting);
    (session, now)
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
fn ring_override_wins_and_budget_defaults_to_15_seconds() {
    let config = SessionConfig::new(&parameters(false), Some("ring0"));
    assert_eq!(config.ic3_ring, "ring0");
    assert_eq!(config.connect_timeout, Duration::from_millis(15_000));
    assert_eq!(DEFAULT_CONNECT_TIMEOUT, config.connect_timeout);
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
fn pinned_session_opens_after_matching_certificate() {
    let (mut session, now) = connecting(true);
    assert_eq!(session.poll_timeout(), Some(now + DEFAULT_CONNECT_TIMEOUT));
    assert_eq!(session.peer_certificate(SERVER_CERTIFICATE).expect("cert"), []);
    assert_eq!(
        session.channel_event(ChannelEvent::Opened).expect("open"),
        [Action::Connected]
    );
    assert_eq!(session.state(), State::Open);
    assert_eq!(session.poll_timeout(), None);
    assert!(session.is_writable());
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DTLS and pinning
fn mismatching_certificate_terminates() {
    let (mut session, _) = connecting(true);
    assert_eq!(
        session.peer_certificate(b"other").expect("cert"),
        [Action::Terminate(CloseReason::PeerCertificateMismatch)]
    );
    assert_eq!(session.state(), State::Closed(CloseReason::PeerCertificateMismatch));
    assert!(session.channel_event(ChannelEvent::Opened).is_err());
}

#[test]
// oracle: mutant data channel opened without the pin check
fn unverified_channel_is_refused() {
    let (mut session, _) = connecting(true);
    assert_eq!(
        session.channel_event(ChannelEvent::Opened).expect("open"),
        [Action::Terminate(CloseReason::PeerCertificateNotVerified)]
    );
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
fn unpinned_session_opens_without_certificate_check() {
    let (mut session, _) = connecting(false);
    assert_eq!(
        session.channel_event(ChannelEvent::Opened).expect("open"),
        [Action::Connected]
    );
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
fn connect_budget_expires() {
    let (mut session, now) = connecting(false);
    assert_eq!(session.handle_timeout(now + Duration::from_millis(14_999)), []);
    assert_eq!(
        session.handle_timeout(now + DEFAULT_CONNECT_TIMEOUT),
        [Action::Terminate(CloseReason::ConnectTimeout)]
    );
    assert_eq!(session.state(), State::Closed(CloseReason::ConnectTimeout));
    assert_eq!(session.handle_timeout(now + DEFAULT_CONNECT_TIMEOUT * 2), []);
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
fn token_refresh_is_requested_once() {
    let (mut session, _) = connecting(false);
    assert_eq!(
        session.token_required().expect("refresh"),
        [Action::AcquireToken(TokenPurpose::Refresh)]
    );
    assert_eq!(session.token_required().expect("refresh"), []);
    assert_eq!(
        session.token_acquired("fresh".to_owned()).expect("token"),
        [Action::UpdateToken {
            token: "fresh".to_owned()
        }]
    );
    assert!(session.token_acquired("unsolicited".to_owned()).is_err());
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Data channel
fn pause_and_resume_writes() {
    let (mut session, _) = connecting(false);
    session.channel_event(ChannelEvent::Opened).expect("open");
    session.channel_event(ChannelEvent::Paused).expect("pause");
    assert!(!session.is_writable());
    session
        .channel_event(ChannelEvent::AvailableBandwidthChanged)
        .expect("bandwidth");
    assert!(!session.is_writable());
    session.channel_event(ChannelEvent::BufferAvailable).expect("resume");
    assert!(session.is_writable());
}

#[test]
// oracle: mutant state check that always passes
fn out_of_order_inputs_are_rejected() {
    let mut session = ClientSession::new(SessionConfig::new(&parameters(false), None));
    assert!(session.token_acquired("t".to_owned()).is_err());
    assert!(session.logged_in(Instant::now()).is_err());
    assert!(session.channel_event(ChannelEvent::Opened).is_err());
    assert!(session.token_required().is_err());
    session.start().expect("start");
    assert!(session.start().is_err());
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
fn login_failure_and_termination_close() {
    let mut session = ClientSession::new(SessionConfig::new(&parameters(false), None));
    session.start().expect("start");
    session.token_acquired("t".to_owned()).expect("token");
    assert_eq!(
        session.login_failed().expect("failure"),
        [Action::Terminate(CloseReason::LoginFailed)]
    );

    let (mut session, _) = connecting(false);
    session.channel_event(ChannelEvent::Opened).expect("open");
    session.session_terminated(0x8007_0005);
    assert_eq!(
        session.state(),
        State::Closed(CloseReason::SessionTerminated(0x8007_0005))
    );
    assert!(!session.is_writable());
    session.session_terminated(1);
    assert_eq!(
        session.state(),
        State::Closed(CloseReason::SessionTerminated(0x8007_0005))
    );
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant 0x84530009 mapped like its neighbours; an ending with no traced reason given one
fn session_result_codes_map_to_windows_app_disconnect_reasons() {
    let table = [
        (0x8453_0001, 0x010F),
        (0x8453_0002, 0x020F),
        (0x8453_0003, 0x030F),
        (0x8453_0004, 0x040F),
        (0x8453_0005, 0x050F),
        (0x8453_0006, 0x060F),
        (0x8453_0007, 0x070F),
        (0x8453_0008, 0x080F),
        (0x8453_000A, 0x0A0F),
        (0x8453_000B, 0x0B0F),
        (0x8453_000C, 0x0C0F),
        (0x8453_000D, 0x0D0F),
        (0x8453_000E, 0x0E0F),
        (0x8453_000F, 0x0F0F),
        (0x8453_0010, 0x100F),
        (0x8453_0011, 0x110F),
        (0x8453_0012, 0x120F),
        (0x8453_0013, 0x130F),
        (0x8453_0014, 0x140F),
        (0x8453_0015, 0x150F),
        (0x8453_0016, 0x160F),
        (0x8453_0017, 0x170F),
        (0x8453_0018, 0x180F),
    ];
    for (hresult, reason) in table {
        assert_eq!(disconnect_reason(hresult), reason, "{hresult:#010x}");
    }
    assert_eq!(disconnect_reason(0x8453_0001), 271);
    assert_eq!(disconnect_reason(0x8453_0018), 6159);

    for unmapped in [0x8453_0009, 0x8453_0000, 0x8453_0019, 0x8007_0005, 0] {
        assert_eq!(
            disconnect_reason(unmapped),
            UNMAPPED_DISCONNECT_REASON,
            "{unmapped:#010x}"
        );
    }
    assert_eq!(UNMAPPED_DISCONNECT_REASON, 1);

    assert_eq!(CONNECT_TIMEOUT_HRESULT, 0x8453_0002);
    assert_eq!(CloseReason::ConnectTimeout.disconnect_reason(), Some(527));
    assert_eq!(
        CloseReason::SessionTerminated(0x8453_0005).disconnect_reason(),
        Some(0x050F)
    );
    assert_eq!(CloseReason::SessionTerminated(0x8007_0005).disconnect_reason(), Some(1));
    assert_eq!(CloseReason::SessionTerminated(0).disconnect_reason(), Some(1));
    for untraced in [
        CloseReason::PeerCertificateMismatch,
        CloseReason::PeerCertificateNotVerified,
        CloseReason::LoginFailed,
    ] {
        assert_eq!(untraced.disconnect_reason(), None, "{untraced:?}");
    }
}
