//! Nano TCP/UDP bridge tests over loopback UDP sockets, and an RDP session carried over the bridge.
//!
//! Both peers are IronRDP's bridge; the layouts follow the Windows App 2.0.1747.0 client as
//! `crates/ironrdp-rdpnano/PROTOCOL.md` records it.

use core::net::SocketAddr;
use core::time::Duration;
use std::io;
use std::path::Path;

use ironrdp::connector;
use ironrdp::server::{
    self, DesktopSize, DisplayContext, DisplayUpdate, RdpServer, RdpServerDisplay, RdpServerDisplayUpdates,
    ServerResult, TlsIdentityCtx,
};
use ironrdp_rdpnano_tokio::bridge::{
    BridgeDtls, BridgeIdentity, BridgeOptions, BridgeStream, UdpPeer, accept_bridge, connect_bridge,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

const CONNECTION_ID: u16 = 0x0BEE;
const TEST_TIMEOUT: Duration = Duration::from_secs(30);

fn identity(name: &str) -> BridgeIdentity {
    let certified = rcgen::generate_simple_self_signed(vec![name.to_owned()]).expect("certificate");
    BridgeIdentity {
        certificate_der: certified.cert.der().to_vec(),
        private_key_der: certified.signing_key.serialize_der(),
    }
}

/// Starts a bridge server and connects a client to it.
async fn bridge_pair(
    client_dtls: BridgeDtls,
    server_dtls: BridgeDtls,
) -> (io::Result<BridgeStream>, JoinHandle<io::Result<BridgeStream>>) {
    let server_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server = tokio::spawn(accept_bridge(
        UdpPeer::listening(server_socket),
        BridgeOptions::new(0, server_dtls),
    ));

    let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = connect_bridge(
        UdpPeer::connected(client_socket, server_addr),
        BridgeOptions::new(CONNECTION_ID, client_dtls),
    )
    .await;
    (client, server)
}

async fn exchange(mut client: BridgeStream, mut server: BridgeStream) {
    let message: Vec<u8> = (0..100_000u32)
        .map(|index| u8::try_from(index % 253).expect("below 253"))
        .collect();
    let expected = message.clone();
    let reader = tokio::spawn(async move {
        let mut received = vec![0; expected.len()];
        server.read_exact(&mut received).await.unwrap();
        assert_eq!(received, expected);
        server.write_all(b"done").await.unwrap();
        server
    });
    client.write_all(&message).await.unwrap();
    let mut reply = [0; 4];
    client.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"done");
    let _server = reader.await.unwrap();
}

// oracle: property round-trip (bytes written on one end of the bridge arrive unchanged on the other)
#[tokio::test]
async fn bridge_without_dtls_carries_a_stream_both_ways() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let (client, server) = bridge_pair(BridgeDtls::Disabled, BridgeDtls::Disabled).await;
        let client = client.expect("client bridge");
        let server = server.await.unwrap().expect("server bridge");
        assert_eq!(client.mtu(), 1200);
        exchange(client, server).await;
    })
    .await
    .expect("test timed out");
}

// oracle: property round-trip (the same, through DTLS pinned to the server certificate)
#[tokio::test]
async fn bridge_with_dtls_pinned_to_the_server_certificate_carries_a_stream() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let server_identity = identity("bridge-server");
        let client_dtls = BridgeDtls::Client {
            identity: identity("bridge-client"),
            pinned_server_certificate: server_identity.certificate_der.clone(),
        };
        let (client, server) = bridge_pair(
            client_dtls,
            BridgeDtls::Server {
                identity: server_identity,
            },
        )
        .await;
        exchange(
            client.expect("client bridge"),
            server.await.unwrap().expect("server bridge"),
        )
        .await;
    })
    .await
    .expect("test timed out");
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §TCP/UDP bridge (DTLS)
#[tokio::test]
async fn bridge_rejects_a_server_certificate_that_differs_from_the_pin() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let client_dtls = BridgeDtls::Client {
            identity: identity("bridge-client"),
            pinned_server_certificate: identity("expected-server").certificate_der,
        };
        let (client, server) = bridge_pair(
            client_dtls,
            BridgeDtls::Server {
                identity: identity("other-server"),
            },
        )
        .await;
        assert!(client.is_err());
        server.abort();
    })
    .await
    .expect("test timed out");
}

fn client_config() -> connector::Config {
    crate::e2e::default_client_config()
}

/// A desktop that never changes.
struct StillDisplay;

struct NoUpdates;

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for NoUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        core::future::pending().await
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for StillDisplay {
    async fn size(&mut self) -> DesktopSize {
        DesktopSize {
            width: 1024,
            height: 768,
        }
    }

    async fn updates(&mut self, _: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Ok(Box::new(NoUpdates))
    }
}

// oracle: property round-trip (an RDP connection sequence completes over the bridge)
#[tokio::test]
async fn rdp_connection_runs_over_the_bridge() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    // The server's connection future is not `Send`.
    let local = tokio::task::LocalSet::new();
    let session = local.run_until(async {
        let (client, server_bridge) = bridge_pair(BridgeDtls::Disabled, BridgeDtls::Disabled).await;
        let client_stream = client.expect("client bridge");
        let server_stream = server_bridge.await.unwrap().expect("server bridge");

        let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
        let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
        let tls = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("TLS identity");
        let mut rdp_server = RdpServer::builder()
            .with_addr(([127, 0, 0, 1], 0))
            .with_tls(tls.make_acceptor().expect("TLS acceptor"))
            .with_no_input()
            .with_display_handler(StillDisplay)
            .build();
        rdp_server.set_credentials(Some(server::Credentials {
            username: String::new(),
            password: String::new(),
            domain: None,
        }));
        let server_task = tokio::task::spawn_local(async move {
            let _ = Box::pin(rdp_server.run_connection(server_stream)).await;
        });

        let client_addr = ([127, 0, 0, 1], 0).into();
        let mut connector = connector::ClientConnector::new(client_config(), client_addr);
        let mut framed = ironrdp_tokio::TokioFramed::new(client_stream);
        let should_upgrade = ironrdp_async::connect_begin(&mut framed, &mut connector)
            .await
            .expect("begin connection");
        let (tls_stream, certificate) = ironrdp_tls::upgrade_with_certificate_validation(
            framed.into_inner_no_leftover(),
            "localhost",
            ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate,
        )
        .await
        .expect("TLS upgrade over the bridge");
        let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
        let server_public_key = ironrdp_tls::extract_tls_server_public_key(&certificate)
            .expect("server public key")
            .to_owned();
        let mut framed = ironrdp_tokio::TokioFramed::new(tls_stream);
        let result = Box::pin(ironrdp_async::connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut ironrdp_tokio::reqwest::ReqwestNetworkClient::new(),
            "localhost".into(),
            server_public_key,
            None,
        ))
        .await
        .expect("finalize connection over the bridge")
        .into_connected()
        .expect("connected");
        assert_ne!(result.user_channel_id, 0);

        drop(framed);
        server_task.abort();
    });
    tokio::time::timeout(TEST_TIMEOUT, session)
        .await
        .expect("test timed out");
}

const CLIENT_USERNAME: &str = "nano";
const CLIENT_PASSWORD: &str = "nano-password";

fn tls_server() -> RdpServer {
    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let tls = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("TLS identity");
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(tls.make_acceptor().expect("TLS acceptor"))
        .with_no_input()
        .with_display_handler(StillDisplay)
        .build();
    server.set_credentials(Some(server::Credentials {
        username: CLIENT_USERNAME.to_owned(),
        password: CLIENT_PASSWORD.to_owned(),
        domain: None,
    }));
    server
}

/// Client configuration for `destination`, naming `bridge` as the Nano bridge endpoint.
fn ironrdp_client_config(destination: SocketAddr, bridge: SocketAddr) -> ironrdp_client::config::Config {
    use ironrdp_client::config::{ClipboardType, ConfigBuilder, Destination};
    use ironrdp_client::nano_bridge::{BRIDGE_PROPERTY, CONNECTION_ID_PROPERTY};

    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.insert(BRIDGE_PROPERTY, bridge.to_string());
    properties.insert(CONNECTION_ID_PROPERTY, i64::from(CONNECTION_ID));
    ConfigBuilder::new()
        .with_destination(Destination::from_parts("127.0.0.1", destination.port()))
        .with_username(CLIENT_USERNAME)
        .with_password(CLIENT_PASSWORD)
        .with_credssp(false)
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(ironrdp_pdu::rdp::capability_sets::MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_clipboard(ClipboardType::Disable)
        .with_property_set(&properties)
        .expect("bridge properties")
        .build()
        .expect("client configuration")
}

/// Runs `ironrdp-client` until it reports the connection up.
#[expect(clippy::panic, reason = "any outcome but a connection fails the test")]
async fn client_connects(config: ironrdp_client::config::Config) {
    use ironrdp_client::rdp::{RdpClient, RdpOutputEvent};

    let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(64);
    let client = RdpClient::new(config, output_tx);
    let client_task = tokio::task::spawn_local(client.run());
    loop {
        match output_rx.recv().await.expect("the client is running") {
            RdpOutputEvent::Connected => break,
            RdpOutputEvent::ConnectionFailure(error) => panic!("the client failed to connect: {error:?}"),
            RdpOutputEvent::Terminated(result) => panic!("the client terminated: {result:?}"),
            _ => {}
        }
    }
    client_task.abort();
}

// oracle: property round-trip (the client runs its whole connection over the bridge when the property names one)
#[tokio::test]
async fn client_carries_the_rdp_connection_over_the_bridge() {
    let local = tokio::task::LocalSet::new();
    let session = local.run_until(async {
        let bridge_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let bridge_addr = bridge_socket.local_addr().unwrap();
        // Nothing listens on the TCP destination: the connection only succeeds over the bridge.
        let unused_tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let destination = unused_tcp.local_addr().unwrap();
        drop(unused_tcp);

        let server_task = tokio::task::spawn_local(async move {
            let stream = accept_bridge(
                UdpPeer::listening(bridge_socket),
                BridgeOptions::new(0, BridgeDtls::Disabled),
            )
            .await
            .expect("server bridge");
            let mut rdp_server = tls_server();
            let _ = Box::pin(rdp_server.run_connection(stream)).await;
        });

        client_connects(ironrdp_client_config(destination, bridge_addr)).await;
        server_task.abort();
    });
    tokio::time::timeout(TEST_TIMEOUT, session)
        .await
        .expect("test timed out");
}

// oracle: property round-trip (a bridge that does not answer leaves the client on its TCP connection)
#[tokio::test]
async fn client_falls_back_to_tcp_when_the_bridge_does_not_answer() {
    let local = tokio::task::LocalSet::new();
    let session = local.run_until(async {
        // A bound socket that never reads: the prober gets no answer.
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let bridge_addr = silent.local_addr().unwrap();

        let mut rdp_server = tls_server();
        let handle = rdp_server.handle().clone();
        let server_task = tokio::task::spawn_local(async move {
            let _ = rdp_server.run().await;
        });
        let destination = handle.local_addr().await.unwrap().expect("server address");

        client_connects(ironrdp_client_config(destination, bridge_addr)).await;
        drop(silent);
        server_task.abort();
    });
    tokio::time::timeout(TEST_TIMEOUT, session)
        .await
        .expect("test timed out");
}
