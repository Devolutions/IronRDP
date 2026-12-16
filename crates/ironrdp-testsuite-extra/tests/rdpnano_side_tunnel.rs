//! TLS and the MS-RDPEMT tunnel over an in-memory byte stream, standing in for the AVD side transport's stream.

use core::time::Duration;
use std::sync::Arc;

use ironrdp_rdpemt::TunnelConfig;
use ironrdp_rdpeudp_tokio::{StreamTunnelConfig, UdpTransport, accept_tunnel_over_stream, connect_tunnel_over_stream};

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

fn tunnel_config() -> TunnelConfig {
    TunnelConfig {
        request_id: 7,
        security_cookie: [0x5A; 16],
    }
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Security layer
#[tokio::test]
async fn tunnel_runs_over_a_stream_with_the_main_certificate() {
    let (server_tls, cert_der) = server_identity();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);

    let server = tokio::spawn(accept_tunnel_over_stream(server_io, server_tls, tunnel_config()));
    let mut config = StreamTunnelConfig::new("localhost".to_owned(), tunnel_config());
    config.main_server_certificate = Some(cert_der);
    let mut client = connect_tunnel_over_stream(client_io, config)
        .await
        .expect("client tunnel");
    let mut server = server.await.expect("server join").expect("server tunnel");

    client.send(b"to server".to_vec()).await.expect("client send");
    assert_eq!(server.recv().await.as_deref(), Some(&b"to server"[..]));
    server.send(b"to client".to_vec()).await.expect("server send");
    assert_eq!(client.recv().await.as_deref(), Some(&b"to client"[..]));

    client.shutdown().await.expect("client shutdown");
    assert_eq!(server.recv().await, None);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Security layer
#[tokio::test]
async fn tunnel_refuses_a_certificate_other_than_the_main_one() {
    let (server_tls, _) = server_identity();
    let (_, other_cert_der) = server_identity();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);

    let _server = tokio::spawn(accept_tunnel_over_stream(server_io, server_tls, tunnel_config()));
    let mut config = StreamTunnelConfig::new("localhost".to_owned(), tunnel_config());
    config.main_server_certificate = Some(other_cert_der);
    connect_tunnel_over_stream(client_io, config)
        .await
        .expect_err("a different certificate must fail the tunnel");
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Security layer (the tunnel cookie is the Initiate Multitransport Request's securityCookie, which the server checks per MS-RDPEMT)
#[tokio::test]
async fn tunnel_with_another_cookie_is_rejected() {
    let (server_tls, _) = server_identity();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);

    let server = tokio::spawn(accept_tunnel_over_stream(server_io, server_tls, tunnel_config()));
    let mut wrong = tunnel_config();
    wrong.security_cookie = [0x00; 16];
    let client = connect_tunnel_over_stream(client_io, StreamTunnelConfig::new("localhost".to_owned(), wrong)).await;
    assert!(client.is_err(), "the client must not see an established tunnel");
    assert!(server.await.expect("server join").is_err());
}

// oracle: mutant a tunnel over a stream that reports itself alive after the stream ended
#[tokio::test]
async fn tunnel_over_a_stream_is_alive_until_the_stream_ends() {
    let (server_tls, cert_der) = server_identity();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);

    let server = tokio::spawn(accept_tunnel_over_stream(server_io, server_tls, tunnel_config()));
    let mut config = StreamTunnelConfig::new("localhost".to_owned(), tunnel_config());
    config.main_server_certificate = Some(cert_der);
    let client = UdpTransport::from(
        connect_tunnel_over_stream(client_io, config)
            .await
            .expect("client tunnel"),
    );
    let server = server.await.expect("server join").expect("server tunnel");
    assert!(client.is_alive());

    server.shutdown().await.expect("server shutdown");
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.is_alive() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the tunnel should end with its stream");
}

// oracle: mutant a shutdown over a stream that waits for the read pump, which only the peer can end
#[tokio::test]
async fn tunnel_over_a_stream_shuts_down_after_sending_what_was_queued() {
    let (server_tls, cert_der) = server_identity();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);

    let server = tokio::spawn(accept_tunnel_over_stream(server_io, server_tls, tunnel_config()));
    let mut config = StreamTunnelConfig::new("localhost".to_owned(), tunnel_config());
    config.main_server_certificate = Some(cert_der);
    let client = UdpTransport::from(
        connect_tunnel_over_stream(client_io, config)
            .await
            .expect("client tunnel"),
    );
    let mut server = server.await.expect("server join").expect("server tunnel");

    for index in 0..8u8 {
        client.send(vec![index; 1000]).await.expect("client send");
    }
    tokio::time::timeout(Duration::from_secs(5), client.shutdown())
        .await
        .expect("shutdown should not wait for the peer")
        .expect("client shutdown");

    for index in 0..8u8 {
        assert_eq!(server.recv().await, Some(vec![index; 1000]));
    }
    assert_eq!(server.recv().await, None);
}
