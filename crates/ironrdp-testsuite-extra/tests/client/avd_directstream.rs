use core::time::Duration;
use std::io;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ironrdp_client::avd::AvdIceServer;
use ironrdp_client::avd_directstream::{DirectStreamOffer, ice_server_configs};
use ironrdp_directstream::session::TokenPurpose;
use ironrdp_directstream_tokio::{SessionAnswer, Signaling, StartSessionRequest};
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
        Err(io::Error::other("no session without a login"))
    }
}

// oracle: mutant DirectStream login awaited without a deadline, which leaves the AVD connect waiting instead of
// continuing through the gateway
#[tokio::test(start_paused = true)]
async fn unresponsive_calling_service_falls_back_to_the_gateway() {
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
    let plan = DirectStreamOffer::new()
        .unwrap()
        .select(Some(&response), Some(&settings))
        .expect("DirectStream selected");
    let mut calling_service = UnresponsiveCallingService::default();

    let outcome = tokio::time::timeout(
        Duration::from_secs(3600),
        plan.connect_or_fall_back(&mut calling_service, &[]),
    )
    .await
    .expect("the connect gives up on the login");

    assert!(outcome.is_none(), "the gateway takes over");
    assert_eq!(calling_service.logins, 1);
}
