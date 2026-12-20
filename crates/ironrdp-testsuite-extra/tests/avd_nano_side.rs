//! The AVD Nano side transport tunnel against a session host the test plays, over loopback ICE.
//!
//! The host side follows "Host side" in `crates/ironrdp-rdpnano/PROTOCOL.md`: without the `CONCTRL` capabilities it
//! appends its ICE description to the MS-RDPBCGR Initiate Multitransport Request, takes the client's from `CONCTRL`
//! type 21, runs ICE as the controlling agent, and accepts the side transport and the tunnel.

use core::time::Duration;
use std::sync::Arc;

use ironrdp_client::avd_nano_side::{SideTunnelEvent, SideTunnelRequest, SideTunnelSettings, run_side_tunnel};
use ironrdp_core::{decode, encode_vec};
use ironrdp_dvc::pdu::SoftSyncTunnelType;
use ironrdp_rdpemt::TunnelConfig;
use ironrdp_rdpeudp_tokio::{
    IceConnection, IceCredentials, IceGatherConfig, IceRole, RemoteIceDescription, UdpTlsConfig,
    accept_tunnel_over_stream, connect_ice, gather_ice_candidates,
};
use ironrdp_rdpnano::conctrl::{MultitransportInitiate, TUNNEL_TYPE_UDP_FEC_R, coded_ice_descriptor, pdu_type};
use ironrdp_rdpnano::raw_udp::cookie_hash_property;
use ironrdp_rdpnano::side_connection::{SideTransportConfig, SmilesFraming};
use ironrdp_rdpnano::signaling::{IceInfoPdu, PDU_TYPE_ICE_INFO};
use ironrdp_rdpnano_tokio::bridge::BridgeDatagrams;
use ironrdp_rdpnano_tokio::ice::{IceCandidate, IceSessionDescription};
use ironrdp_rdpnano_tokio::side_transport::accept_side_transport;
use tokio::sync::mpsc;

const REQUEST_ID: u32 = 3;
const COOKIE: [u8; 16] = [0xC3; 16];
const STEP: Duration = Duration::from_secs(30);

fn server_identity() -> (Arc<tokio_rustls::rustls::ServerConfig>, Vec<u8>) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("generate cert");
    let cert_der = cert.cert.der().to_vec();
    let key_der = tokio_rustls::rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der())
        .expect("serialize key");
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![tokio_rustls::rustls::pki_types::CertificateDer::from(cert_der.clone())],
            key_der,
        )
        .expect("server config");
    (Arc::new(config), cert_der)
}

/// The host's side of an ICE path as a side transport link.
struct HostLink(IceConnection);

impl BridgeDatagrams for HostLink {
    async fn send<'a>(&'a self, datagram: &'a [u8]) -> std::io::Result<()> {
        self.0.send(datagram).await.map(|_| ())
    }

    async fn recv<'a>(&'a self, buffer: &'a mut [u8]) -> std::io::Result<usize> {
        self.0.recv(buffer).await
    }
}

fn description(username: &str, password: &str, candidates: &[String]) -> IceSessionDescription {
    IceSessionDescription {
        username: username.to_owned(),
        password: password.to_owned(),
        pacing_ms: None,
        stun_timeout_ms: None,
        stun_retry_count: None,
        candidates: candidates
            .iter()
            .filter_map(|candidate| IceCandidate::from_sdp(candidate))
            .collect(),
    }
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 and rdpbase.dll 10.0.26100.9711 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Host side
#[tokio::test]
async fn tunnel_comes_up_from_the_description_the_host_appends_to_its_request() {
    let (server_tls, cert_der) = server_identity();

    // The host gathers first and appends its description, behind two bytes, to the request body.
    let host_gathered = gather_ice_candidates(IceGatherConfig::default())
        .await
        .expect("host gathers candidates");
    let host_description = description(
        &host_gathered.credentials().username_fragment,
        &host_gathered.credentials().password,
        host_gathered.candidates(),
    );
    let request_body = encode_vec(&MultitransportInitiate {
        request_id: REQUEST_ID,
        requested_protocol: 1,
        reserved: MultitransportInitiate::RESERVED_TRAILING_DATA,
        security_cookie: COOKIE,
        trailing: coded_ice_descriptor(&host_description.to_json()),
    })
    .expect("encode request");
    let request = SideTunnelRequest::from_request_data(&request_body).expect("the request carries a description");

    let (events_tx, mut events_rx) = mpsc::channel(4);
    let client = tokio::spawn(async move {
        run_side_tunnel(
            request,
            SideTunnelSettings {
                server_name: "localhost".to_owned(),
                tls: UdpTlsConfig::new("localhost".to_owned()),
                main_server_certificate: cert_der,
            },
            &events_tx,
        )
        .await
    });

    // The client's description arrives as CONCTRL type 21, which the host takes without capabilities.
    let Some(SideTunnelEvent::ConnectionControl(pdu)) = events_rx.recv().await else {
        panic!("the client sends its description first");
    };
    assert_eq!(pdu_type(&pdu), Some(PDU_TYPE_ICE_INFO));
    let ice_info = decode::<IceInfoPdu>(&pdu).expect("host reads the ICE info PDU");
    let client_description = IceSessionDescription::from_json(&ice_info.data).expect("client description");

    let connection = connect_ice(
        host_gathered,
        RemoteIceDescription {
            credentials: IceCredentials {
                username_fragment: client_description.username.clone(),
                password: client_description.password.clone(),
            },
            candidates: client_description.to_sdp_candidates(),
        },
        IceRole::Controlling,
        STEP,
    )
    .await
    .expect("host ICE");
    // An inbox session host runs SMILES V1, which puts no header in front of the raw UDP packets.
    let host_config = SideTransportConfig {
        smiles_framing: SmilesFraming::None,
        ..SideTransportConfig::server(cookie_hash_property(&COOKIE), 0x1234_5678)
    };
    let stream = accept_side_transport(HostLink(connection), host_config, STEP)
        .await
        .expect("host side transport");
    let mut host_tunnel = accept_tunnel_over_stream(
        stream,
        server_tls,
        TunnelConfig {
            request_id: REQUEST_ID,
            security_cookie: COOKIE,
        },
    )
    .await
    .expect("host accepts the tunnel");

    let mut client_transport = client.await.expect("client task").expect("client tunnel");

    // The host moves channels to tunnel 1, the one the client's Soft-Sync handling drives this transport as.
    assert_eq!(
        SoftSyncTunnelType::from(u32::from(TUNNEL_TYPE_UDP_FEC_R)),
        SoftSyncTunnelType::RELIABLE_UDP
    );
    client_transport
        .send(b"dynamic channel data to the host".to_vec())
        .await
        .expect("client sends");
    assert_eq!(
        host_tunnel.recv().await.as_deref(),
        Some(&b"dynamic channel data to the host"[..])
    );
    host_tunnel
        .send(b"dynamic channel data to the client".to_vec())
        .await
        .expect("host sends");
    assert_eq!(
        client_transport.recv().await.as_deref(),
        Some(&b"dynamic channel data to the client"[..])
    );

    client_transport.shutdown().await.expect("client shutdown");
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Multitransport on the host
#[test]
fn request_without_a_description_stays_on_the_main_connection() {
    let body = encode_vec(&MultitransportInitiate {
        request_id: REQUEST_ID,
        requested_protocol: 1,
        reserved: 0,
        security_cookie: COOKIE,
        trailing: Vec::new(),
    })
    .expect("encode request");
    assert!(SideTunnelRequest::from_request_data(&body).is_none());
}
