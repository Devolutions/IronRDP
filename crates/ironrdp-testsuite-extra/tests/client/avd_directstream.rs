use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::io;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ironrdp_client::avd::AvdIceServer;
use ironrdp_client::avd_directstream::{
    DirectStreamOffer, DirectStreamPlan, Ic3TokenAcquirer, ic3_token_source, ice_server_configs,
};
use ironrdp_client::config::{Config, ConfigBuilder, Destination};
use ironrdp_directstream::session::TokenPurpose;
use ironrdp_directstream_tokio::{BoxFuture, ConnectFailure, SessionAnswer, Signaling, StartSessionRequest};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use picky::x509::Cert;
use picky::x509::date::UtcDate;
use serde_json::Value;

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-directstream/PROTOCOL.md §Orchestration request
#[test]
fn advertised_capability_pins_a_currently_valid_certificate() {
    let offer = DirectStreamOffer::new().unwrap();
    let config = offer
        .advertise(r#"{"TransportCapabilities":{"RDPLegacy":{}}}"#)
        .unwrap();
    let config: Value = serde_json::from_str(&config).unwrap();
    let direct_stream = &config["TransportCapabilities"]["DirectStream"];
    assert_eq!(direct_stream["ProtocolVersion"], 3);
    assert_eq!(direct_stream["ProtocolVersionMin"], 3);
    assert!(config["TransportCapabilities"]["RDPLegacy"].is_object());

    let der = STANDARD
        .decode(direct_stream["clientCertificate"].as_str().unwrap())
        .unwrap();
    assert_eq!(der, offer.certificate_der());
    let certificate = Cert::from_der(&der).unwrap();
    certificate
        .verifier::<core::iter::Empty<&Cert>>()
        .exact_date(&UtcDate::now())
        .ignore_chain_check()
        .verify()
        .unwrap();
}

// oracle: reference crates/ironrdp-rdpeudp-tokio/src/ice.rs, whose ICE agent gathers over UDP only and rejects `turns:` and TURN over TCP URLs
#[test]
fn ice_servers_keep_stun_and_udp_turn() {
    let servers = [AvdIceServer {
        urls: vec![
            "stun:stun.example:3478".to_owned(),
            "turn:relay.example:3478?transport=udp".to_owned(),
            "turn:relay.example:443?transport=tcp".to_owned(),
            "turns:relay.example:443".to_owned(),
        ],
        username: Some("user".to_owned()),
        credential: Some("secret".to_owned()),
    }];

    let configs = ice_server_configs(&servers);

    let urls: Vec<&str> = configs.iter().map(|config| config.url.as_str()).collect();
    assert_eq!(
        urls,
        ["stun:stun.example:3478", "turn:relay.example:3478?transport=udp"]
    );
    assert_eq!(configs[1].username.as_deref(), Some("user"));
}

/// A calling service that hands out tokens but never completes a login.
#[derive(Default)]
struct UnresponsiveCallingService {
    logins: usize,
    session_starts: usize,
}

impl Signaling for UnresponsiveCallingService {
    async fn acquire_token(&mut self, _purpose: TokenPurpose) -> io::Result<String> {
        Ok("ic3-token".to_owned())
    }

    async fn login(&mut self, _client_mri: Option<&str>, _token: &str, _ic3_ring: &str) -> io::Result<()> {
        self.logins += 1;
        core::future::pending().await
    }

    async fn start_session(&mut self, _request: StartSessionRequest<'_>) -> io::Result<SessionAnswer> {
        self.session_starts += 1;
        Err(io::Error::other("no session without a login"))
    }
}

/// A DirectStream selection from a pinned orchestration response.
fn direct_stream_plan() -> DirectStreamPlan {
    let response = serde_json::json!({
        "TransportCapabilities": {
            "DirectStream": {
                "ProtocolVersion": 3,
                "TargetId": "8:acs:host",
                "serverCertificate": STANDARD.encode(b"server-certificate"),
            }
        }
    })
    .to_string();
    let settings = serde_json::json!({ "clientMRI": "8:acs:client", "ic3Ring": "ring3" });
    DirectStreamOffer::new()
        .unwrap()
        .select(Some(&response), Some(&settings))
        .expect("DirectStream selected")
}

// oracle: mutant DirectStream login awaited without a deadline, which leaves the AVD connect waiting instead of
// continuing through the gateway
#[tokio::test(start_paused = true)]
async fn unresponsive_calling_service_falls_back_to_the_gateway() {
    let mut calling_service = UnresponsiveCallingService::default();

    let outcome = tokio::time::timeout(
        Duration::from_secs(3600),
        direct_stream_plan().connect_or_fall_back(&config(None), &mut calling_service, &[]),
    )
    .await
    .expect("the connect gives up on the login");

    assert!(
        outcome.expect("no error with the fallback").is_none(),
        "the gateway takes over"
    );
    assert_eq!(calling_service.logins, 1);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails, which ends the connection with reason 516 when its transport connection timer fires and does not switch to the gateway
// oracle: mutant gateway fallback taken whatever the option; login timeout returned as an untyped error
#[tokio::test(start_paused = true)]
async fn without_the_fallback_an_unresponsive_calling_service_ends_the_connection_with_reason_516() {
    let mut calling_service = UnresponsiveCallingService::default();
    let started = tokio::time::Instant::now();

    let outcome = tokio::time::timeout(
        Duration::from_secs(3600),
        direct_stream_plan().connect_or_fall_back(&config(Some(false)), &mut calling_service, &[]),
    )
    .await
    .expect("the connect gives up on the login");

    let error = outcome.expect_err("the connection ends instead of continuing through the gateway");
    let failure = core::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<ConnectFailure>())
        .expect("the error's source names the failure");
    assert_eq!(*failure, ConnectFailure::ConnectionTimeout);
    assert_eq!(failure.disconnect_reason(), Some(516));
    assert_eq!(started.elapsed(), Duration::from_secs(180));
    assert_eq!(calling_service.logins, 1);
    assert_eq!(calling_service.session_starts, 0);
}

/// A calling service that refuses the token, a failure for which Windows App reports no disconnect reason.
struct TokenRefusingCallingService;

impl Signaling for TokenRefusingCallingService {
    async fn acquire_token(&mut self, _purpose: TokenPurpose) -> io::Result<String> {
        Err(io::Error::other("token refused"))
    }

    async fn login(&mut self, _client_mri: Option<&str>, _token: &str, _ic3_ring: &str) -> io::Result<()> {
        Err(io::Error::other("no login without a token"))
    }

    async fn start_session(&mut self, _request: StartSessionRequest<'_>) -> io::Result<SessionAnswer> {
        Err(io::Error::other("no session without a token"))
    }
}

// oracle: mutant a DirectStream failure without a disconnect reason continues through the gateway whatever the option;
// the error of such a failure dropped from the connector error
#[tokio::test]
async fn without_the_fallback_a_failure_without_a_reason_ends_the_connection_with_its_own_error() {
    let outcome = direct_stream_plan()
        .connect_or_fall_back(&config(Some(false)), &mut TokenRefusingCallingService, &[])
        .await;

    let error = outcome.expect_err("the connection ends instead of continuing through the gateway");
    let source = core::error::Error::source(&error).expect("the error has a source");
    assert!(source.downcast_ref::<ConnectFailure>().is_none());
    let source = source.downcast_ref::<io::Error>().expect("the DirectStream error");
    assert_eq!(source.to_string(), "token refused");
}

/// A complete client configuration, with the DirectStream gateway fallback left to its default when `fallback` is
/// `None`.
fn config(fallback: Option<bool>) -> Config {
    let builder = ConfigBuilder::new()
        .with_destination(Destination::new("server.example:3389").unwrap())
        .with_username("user")
        .with_password("password")
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client");
    match fallback {
        Some(enabled) => builder.with_direct_stream_gateway_fallback(enabled),
        None => builder,
    }
    .build()
    .expect("valid configuration")
}

// oracle: mutant direct_stream_gateway_fallback defaulting to false; with_direct_stream_gateway_fallback ignored
#[test]
fn gateway_fallback_is_on_unless_the_builder_turns_it_off() {
    assert!(config(None).direct_stream_gateway_fallback());
    assert!(!config(Some(false)).direct_stream_gateway_fallback());
}

// oracle: intent a token request made while an acquisition runs waits for it instead of starting another
// oracle: mutant every token request starts an acquisition
#[tokio::test]
async fn a_token_request_made_while_an_acquisition_runs_shares_it() {
    let started = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let acquire: Ic3TokenAcquirer = {
        let (started, gate) = (Arc::clone(&started), Arc::clone(&gate));
        Arc::new(move || -> BoxFuture<'static, anyhow::Result<String>> {
            let number = started.fetch_add(1, Ordering::SeqCst) + 1;
            let gate = Arc::clone(&gate);
            Box::pin(async move {
                let _permit = gate.acquire().await?;
                Ok(format!("token-{number}"))
            })
        })
    };
    let mut tokens = ic3_token_source(acquire);

    // The signalling gives up on the first request while its acquisition runs.
    let given_up = tokio::time::timeout(Duration::from_millis(50), tokens(TokenPurpose::InitialLogin)).await;
    assert!(given_up.is_err());
    let repeated = tokens(TokenPurpose::Refresh);
    gate.add_permits(2);
    assert_eq!(repeated.await.expect("token"), "token-1");
    assert_eq!(started.load(Ordering::SeqCst), 1);

    // Once that acquisition ended, a request starts another.
    assert_eq!(tokens(TokenPurpose::Refresh).await.expect("token"), "token-2");
}
