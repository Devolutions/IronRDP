//! Full-stack integration tests: client <-> server over loopback UDP.
//!
//! Exercise connection setup and bidirectional traffic over RDP-UDP, TLS and RDPEMT.
//! Check the timing of the first packets sent to the server.
//!
//! Most tests use a multithreaded runtime.
//! A dedicated test also covers the current-thread runtime used by ActiveX workers.

use core::net::SocketAddr;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};

use ironrdp_rdpemt::{SubHeaderType, TunnelConfig, TunnelSubHeader};
use ironrdp_rdpeudp::pdu::UdpVersion;
use ironrdp_rdpeudp::{ConnectionConfig, MonotonicInstant, RdpeudpConnection};
use ironrdp_rdpeudp_tokio::{
    DatagramIo, MultitransportBootstrap, TunnelMessage, UdpAcceptConfig, UdpTlsConfig, UdpTransport,
    UdpTransportConfig, accept_udp, connect_udp, connect_udp_with_datagram_io,
};
use ironrdp_tls::{CertificateValidation, CertificateValidationCallback};
use tokio::net::UdpSocket;
use tokio::sync::Notify;

/// Generate a self-signed TLS server config for testing.
fn test_tls_server_config() -> Arc<tokio_rustls::rustls::ServerConfig> {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("generate cert");

    let cert_der = tokio_rustls::rustls::pki_types::CertificateDer::from(cert.cert.der().to_vec());
    // rcgen 0.14 renamed `CertifiedKey::key_pair` to `signing_key`.
    let key_der = tokio_rustls::rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der())
        .expect("serialize key");

    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("default protocol versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .expect("server config");

    Arc::new(config)
}

fn test_tunnel_config() -> TunnelConfig {
    TunnelConfig {
        request_id: 42,
        security_cookie: [0xAB; 16],
    }
}

/// Establish a connected client/server pair over loopback.
///
/// `bind_addr` selects the address family for both ends (`connect_udp`'s own
/// bind must match the server's family, which this exercises end to end).
///
/// Returns `(client, server)`: both are `UdpTransport` handles
/// ready for bidirectional data transfer.
async fn establish_loopback_pair_on(bind_addr: &str) -> (UdpTransport, UdpTransport) {
    let server_sock = UdpSocket::bind(bind_addr).await.expect("bind server");
    let server_addr = server_sock.local_addr().expect("server addr");

    let tunnel_config = test_tunnel_config();

    let server_handle = tokio::spawn({
        let tunnel_config = tunnel_config.clone();
        async move {
            accept_udp(
                server_sock,
                UdpAcceptConfig {
                    tls_config: test_tls_server_config(),
                    tunnel_config,
                    connection_config: ConnectionConfig::default(),
                    accept_timeout: Duration::from_secs(10),
                },
            )
            .await
        }
    });

    let client_handle = tokio::spawn(async move {
        connect_udp(UdpTransportConfig::new(server_addr, "localhost".into(), tunnel_config)).await
    });

    let (server_result, client_result) = tokio::join!(server_handle, client_handle);

    let server_transport = server_result.expect("server join").expect("server accept_udp");
    let client_transport = client_result.expect("client join").expect("client connect_udp");

    (client_transport, server_transport)
}

struct Acknowledged {
    client: tokio::task::JoinHandle<Result<UdpTransport, ironrdp_rdpeudp_tokio::UdpTransportError>>,
    socket: UdpSocket,
    server: RdpeudpConnection,
    ack_at: tokio::time::Instant,
}

async fn receive_client_ack(offer: UdpVersion, selected: UdpVersion, tls_timeout: Duration) -> Acknowledged {
    use ironrdp_core::decode;
    use ironrdp_rdpeudp::Event;
    use ironrdp_rdpeudp::pdu::{V1Datagram, V1Flags};
    use tokio::time::{self, Instant};

    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut config = UdpTransportConfig::new(socket.local_addr().unwrap(), "localhost".into(), test_tunnel_config());
    config.connection_config.offer_version = offer;
    config.tls_timeout = tls_timeout;
    let client = tokio::spawn(connect_udp(config));

    let mut buf = [0u8; 2048];
    let (n, peer) = time::timeout(Duration::from_secs(3), socket.recv_from(&mut buf))
        .await
        .expect("client SYN")
        .unwrap();
    let syn: V1Datagram = decode(&buf[..n]).unwrap();
    let now = MonotonicInstant::from_millis(0);
    // A mismatched cookie on a v3 offer selects v2.
    let cookie_hash = if selected == UdpVersion::V3 {
        syn.syn_data_ex.as_ref().unwrap().cookie_hash
    } else {
        Some([0; 32])
    };
    let server_config = ConnectionConfig {
        cookie_hash,
        ..Default::default()
    };
    let mut server = RdpeudpConnection::accept(server_config, &syn, now).unwrap();
    let reply = server.poll_transmit(now).unwrap();
    let syn_ack: V1Datagram = decode(&reply.contents).unwrap();
    assert_eq!(syn_ack.syn_data_ex.unwrap().udp_ver, selected);

    // Freeze the runtime so a slow builder cannot create an artificial gap.
    time::pause();
    socket.send_to(&reply.contents, peer).await.unwrap();
    let (n, _) = time::timeout(Duration::from_secs(1), socket.recv_from(&mut buf))
        .await
        .expect("client ACK")
        .unwrap();
    let ack_at = Instant::now();
    let ack: V1Datagram = decode(&buf[..n]).unwrap();
    assert!(ack.header.flags.contains(V1Flags::ACK));
    assert!(ack.data.is_none());
    server.handle_datagram(&mut buf[..n], now).unwrap();
    assert_eq!(server.poll_event(), Some(Event::Connected));
    Acknowledged {
        client,
        socket,
        server,
        ack_at,
    }
}

async fn first_data_gap(offer: UdpVersion, selected: UdpVersion) -> Duration {
    use ironrdp_rdpeudp::Event;
    use tokio::time;

    let Acknowledged {
        client,
        socket,
        mut server,
        ack_at,
    } = receive_client_ack(offer, selected, Duration::from_secs(3)).await;
    let mut buf = [0u8; 2048];
    let now = MonotonicInstant::from_millis(0);
    let (n, _) = time::timeout(Duration::from_millis(200), socket.recv_from(&mut buf))
        .await
        .expect("initial Source packet before the first retransmission timeout")
        .unwrap();
    let gap = ack_at.elapsed();
    client.abort();
    server.handle_datagram(&mut buf[..n], now).unwrap();
    assert!(matches!(server.poll_event(), Some(Event::DataReceived(_))));
    gap
}

// oracle: mutant Remove the initial wait or choose it from the offered version.
// The 8 ms timer is empirical.
// See the Windows v2 timings at https://github.com/Devolutions/IronRDP/pull/2898#issuecomment-7883926953.
#[rstest::rstest]
#[case::direct(UdpVersion::V2)]
#[case::negotiated_down(UdpVersion::V3)]
#[tokio::test]
async fn v2_separates_first_data_from_the_handshake_ack(#[case] offer: UdpVersion) {
    let gap = first_data_gap(offer, UdpVersion::V2).await;
    assert!(gap >= Duration::from_millis(8), "first data followed ACK by {gap:?}");
}

// oracle: mutant Pace every negotiated version.
#[rstest::rstest]
#[case::v1(UdpVersion::V1)]
#[case::v3(UdpVersion::V3)]
#[tokio::test]
async fn other_versions_send_first_data_immediately(#[case] version: UdpVersion) {
    let gap = first_data_gap(version, version).await;
    assert!(gap.is_zero(), "unexpected delay of {gap:?}");
}

// oracle: mutant Start the TLS timeout after the v2 pacing delay.
#[tokio::test]
async fn v2_pacing_consumes_the_tls_timeout() {
    use ironrdp_rdpeudp_tokio::UdpTransportErrorKind;

    let peer = receive_client_ack(UdpVersion::V2, UdpVersion::V2, Duration::from_millis(2)).await;
    // Keep the UDP peer alive and silent.
    // The 2 ms TLS budget must expire before the 8 ms pacing timer, even if the server never replies.
    let error = peer.client.await.unwrap().expect_err("TLS timeout");
    assert!(matches!(error.kind(), UdpTransportErrorKind::TlsTimeout), "{error}");
    let elapsed = peer.ack_at.elapsed();
    assert!(elapsed < Duration::from_millis(8), "timeout after {elapsed:?}");
}

/// Verify the full connection sequence completes on loopback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_stack_loopback_handshake() {
    let (client, server) = establish_loopback_pair_on("127.0.0.1:0").await;
    assert!(client.is_alive());
    assert!(server.is_alive());
    client.shutdown().await.expect("client shutdown");
    server.shutdown().await.expect("server shutdown");
}

/// Verify the full stack works on the current-thread runtime used by ActiveX workers.
#[tokio::test(flavor = "current_thread")]
async fn full_stack_current_thread_runtime() {
    let (client, mut server) = establish_loopback_pair_on("127.0.0.1:0").await;
    client.send(vec![0x01, 0x02, 0x03]).await.expect("client send");
    assert_eq!(server.recv().await.expect("server recv"), vec![0x01, 0x02, 0x03]);
    client.shutdown().await.expect("client shutdown");
    server.shutdown().await.expect("server shutdown");
}

/// Verify strict validation without a callback is safe on the current-thread runtime.
#[tokio::test(flavor = "current_thread")]
async fn strict_validation_without_callback_on_current_thread_runtime() {
    let server_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind server");
    let server_addr = server_sock.local_addr().expect("server addr");
    let tunnel_config = test_tunnel_config();

    let server_handle = tokio::spawn({
        let tunnel_config = tunnel_config.clone();
        async move {
            accept_udp(
                server_sock,
                UdpAcceptConfig {
                    tls_config: test_tls_server_config(),
                    tunnel_config,
                    connection_config: ConnectionConfig::default(),
                    accept_timeout: Duration::from_secs(10),
                },
            )
            .await
        }
    });

    let mut config = UdpTransportConfig::new(server_addr, "localhost".into(), tunnel_config);
    config.tls.certificate_validation = CertificateValidation::Strict;

    let result = connect_udp(config).await;
    assert!(
        result.is_err(),
        "strict validation must reject the self-signed test certificate"
    );

    // The server side also errors, since the client aborts mid-handshake.
    let _ = server_handle.await;
}

/// Verify a blocking certificate prompt cannot starve RDPEUDP timers on the ActiveX runtime.
#[tokio::test(flavor = "current_thread")]
async fn delayed_certificate_callback_does_not_starve_udp_driver() {
    let server_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind server");
    let server_addr = server_sock.local_addr().expect("server addr");
    let tunnel_config = test_tunnel_config();
    let connection_config = ConnectionConfig {
        idle_timeout: Duration::from_millis(100),
        keep_alive_interval: Duration::from_millis(20),
        ..ConnectionConfig::default()
    };

    let server_handle = tokio::spawn({
        let tunnel_config = tunnel_config.clone();
        let connection_config = connection_config.clone();
        async move {
            accept_udp(
                server_sock,
                UdpAcceptConfig {
                    tls_config: test_tls_server_config(),
                    tunnel_config,
                    connection_config,
                    accept_timeout: Duration::from_secs(10),
                },
            )
            .await
        }
    });

    let client_handle = tokio::spawn(async move {
        let mut config = UdpTransportConfig::new(server_addr, "localhost".into(), tunnel_config);
        config.connection_config = connection_config;
        config.tls.certificate_validation = CertificateValidation::Strict;
        config.tls.certificate_validation_callback = Some(Arc::new(|_, _, _| {
            std::thread::sleep(Duration::from_millis(250));
            true
        }));
        connect_udp(config).await
    });

    // Each step waits on datagrams, so each has a limit: a lost one fails the test instead of holding it. The server's
    // accept has its own, ten seconds.
    let (server, client) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(server_handle, client_handle)
    })
    .await
    .expect("the client and server finished the handshake");
    let mut server = server.expect("server join").expect("server transport");
    let client = client.expect("client join").expect("client transport");
    client.send(vec![0x01]).await.expect("send after delayed callback");
    let received = tokio::time::timeout(Duration::from_secs(5), server.recv())
        .await
        .expect("the data reached the server");
    assert_eq!(received.expect("receive after delayed callback"), vec![0x01]);
    tokio::time::timeout(Duration::from_secs(5), async {
        client.shutdown().await.expect("client shutdown");
        server.shutdown().await.expect("server shutdown");
    })
    .await
    .expect("both transports shut down");
}

/// Verify the full connection sequence completes on IPv6 loopback.
///
/// `connect_udp` binds its own socket to match `server_addr`'s family; this
/// is the only test that exercises the IPv6 side of that match, guarding
/// against a hardcoded-IPv4 regression.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_stack_loopback_handshake_ipv6() {
    let (client, server) = establish_loopback_pair_on("[::1]:0").await;
    assert!(client.is_alive());
    assert!(server.is_alive());
    client.shutdown().await.expect("client shutdown");
    server.shutdown().await.expect("server shutdown");
}

/// Verify bidirectional data transfer through the tunnel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_stack_bidirectional_data() {
    let (mut client, mut server) = establish_loopback_pair_on("127.0.0.1:0").await;

    // Client -> Server
    client.send(vec![0x01, 0x02, 0x03]).await.expect("client send");
    let received = server.recv().await.expect("server recv");
    assert_eq!(received, vec![0x01, 0x02, 0x03]);

    // Server -> Client
    server.send(vec![0x04, 0x05, 0x06]).await.expect("server send");
    let received = client.recv().await.expect("client recv");
    assert_eq!(received, vec![0x04, 0x05, 0x06]);

    client.shutdown().await.expect("client shutdown");
    server.shutdown().await.expect("server shutdown");
}

/// Sub-headers cross the full stack beside their data, and a message may
/// carry sub-headers alone, as an auto-detect Start or Stop does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_stack_sub_headers() {
    let (mut client, server) = establish_loopback_pair_on("127.0.0.1:0").await;

    let start = TunnelMessage {
        sub_headers: vec![TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectRequest,
            // A Bandwidth Measure Start: sequenceNumber 7, requestType 0x0014. The
            // sub-header's own two bytes are its headerLength and headerTypeId.
            data: vec![0x07, 0x00, 0x14, 0x00],
        }],
        data: Vec::new(),
    };
    let graphics = TunnelMessage {
        sub_headers: vec![TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectRequest,
            data: vec![0x08],
        }],
        data: vec![0x01, 0x02, 0x03],
    };
    server
        .send_message(start.clone())
        .await
        .expect("send sub-headers alone");
    server
        .send_message(graphics.clone())
        .await
        .expect("send sub-headers with data");

    assert_eq!(client.recv_message().await.expect("recv"), start);
    assert_eq!(client.recv_message().await.expect("recv"), graphics);

    client.shutdown().await.expect("client shutdown");
    server.shutdown().await.expect("server shutdown");
}

/// A payload over the wire `PayloadLength` field's 65535-byte capacity must
/// be rejected synchronously by `send()`, and must not take the write pump
/// down with it: a normal-sized send right after must still succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_rejects_oversized_payload_without_killing_the_pump() {
    let (client, mut server) = establish_loopback_pair_on("127.0.0.1:0").await;

    let oversized = vec![0u8; 65536];
    let result = client.send(oversized).await;
    assert!(result.is_err(), "a 65536-byte payload must be rejected");

    // The pump must still be alive: an ordinary send right after succeeds.
    client.send(vec![0x01, 0x02, 0x03]).await.expect("send after rejection");
    let received = server.recv().await.expect("server recv");
    assert_eq!(received, vec![0x01, 0x02, 0x03]);

    client.shutdown().await.expect("client shutdown");
    server.shutdown().await.expect("server shutdown");
}

/// Verify multiple messages maintain ordering through the tunnel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_stack_message_ordering() {
    let (client, mut server) = establish_loopback_pair_on("127.0.0.1:0").await;

    // Send multiple messages rapidly
    for i in 0u8..10 {
        client.send(vec![i]).await.expect("send");
    }

    // Verify they arrive in order
    for i in 0u8..10 {
        let received = server.recv().await.expect("recv");
        assert_eq!(received, vec![i], "message {i} arrived out of order");
    }

    client.shutdown().await.expect("shutdown");
    server.shutdown().await.expect("shutdown");
}

/// Verify that a payload larger than one RDPEUDP2 packet survives the full
/// stack.
///
/// Sized well past the 1232 byte MTU on purpose, to check that a split write
/// comes back together. It does not check that the split happened: loopback
/// carries an oversized datagram perfectly well, which is why an unsegmented
/// 16 KiB write passed here for as long as it did. The datagram sizes
/// themselves are asserted in `rdpeudp::connection`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_stack_larger_payload() {
    let (client, mut server) = establish_loopback_pair_on("127.0.0.1:0").await;

    let payload: Vec<u8> = (0..8192u32)
        .map(|i| u8::try_from(i % 256).expect("modulo 256 fits in u8"))
        .collect();
    client.send(payload.clone()).await.expect("send");

    let received = server.recv().await.expect("recv");
    assert_eq!(received, payload);

    client.shutdown().await.expect("shutdown");
    server.shutdown().await.expect("shutdown");
}

/// Verify tunnel rejection when the server has a different security cookie.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tunnel_rejection_mismatched_cookie() {
    let server_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let server_addr = server_sock.local_addr().expect("addr");

    // Server expects a different cookie than the client will send
    let server_config = TunnelConfig {
        request_id: 42,
        security_cookie: [0xFF; 16],
    };
    let client_config = TunnelConfig {
        request_id: 42,
        security_cookie: [0xAA; 16],
    };

    let server_handle = tokio::spawn(async move {
        accept_udp(
            server_sock,
            UdpAcceptConfig {
                tls_config: test_tls_server_config(),
                tunnel_config: server_config,
                connection_config: ConnectionConfig::default(),
                accept_timeout: Duration::from_secs(10),
            },
        )
        .await
    });

    let client_handle = tokio::spawn(async move {
        connect_udp(UdpTransportConfig::new(server_addr, "localhost".into(), client_config)).await
    });

    let (server_result, client_result) = tokio::join!(server_handle, client_handle);

    // The mismatch is now caught during the RDPEUDP handshake rather than at
    // the tunnel: the client's SYN carries the SHA-256 of its cookie
    // ([MS-RDPEUDP] 2.2.2.9) and the server compares it against its own, so an
    // unauthenticated peer never reaches the TLS handshake.
    let server_err = server_result.expect("server join").is_err();
    let client_err = client_result.expect("client join").is_err();

    assert!(
        server_err || client_err,
        "at least one side should fail with mismatched cookies"
    );
}

fn rejecting_certificate_callback(hits: Arc<AtomicUsize>) -> CertificateValidationCallback {
    Arc::new(move |_, endpoint, _| {
        assert_eq!(endpoint, "rdp.example.test:3389");
        hits.fetch_add(1, Ordering::SeqCst);
        false
    })
}

/// Verify the sideband applies the primary transport's certificate callback policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_rejects_certificate_when_callback_declines_it() {
    let server_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let server_addr = server_sock.local_addr().expect("addr");
    let tunnel_config = test_tunnel_config();

    let server_handle = tokio::spawn({
        let tunnel_config = tunnel_config.clone();
        async move {
            accept_udp(
                server_sock,
                UdpAcceptConfig {
                    tls_config: test_tls_server_config(),
                    tunnel_config,
                    connection_config: ConnectionConfig::default(),
                    accept_timeout: Duration::from_secs(10),
                },
            )
            .await
        }
    });

    let callback_hits = Arc::new(AtomicUsize::new(0));
    let client_handle = tokio::spawn({
        let callback_hits = Arc::clone(&callback_hits);
        async move {
            let mut config = UdpTransportConfig::new(server_addr, "localhost".into(), tunnel_config);
            config.tls.certificate_validation = CertificateValidation::Strict;
            config.tls.certificate_validation_callback = Some(rejecting_certificate_callback(callback_hits));
            config.tls.certificate_validation_endpoint = "rdp.example.test:3389".into();
            connect_udp(config).await
        }
    });

    let client_result = client_handle.await.expect("client join");
    assert!(
        client_result.is_err(),
        "the self-signed test certificate must be rejected when the callback declines it"
    );
    assert_eq!(callback_hits.load(Ordering::SeqCst), 1);

    // The server side also errors, since the client aborts mid-handshake.
    let _ = server_handle.await;
}

/// Verify the bootstrap forwards the same certificate policy to the sideband.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bootstrap_connect_rejects_certificate_when_callback_declines_it() {
    let server_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let server_addr = server_sock.local_addr().expect("addr");
    let tunnel_config = test_tunnel_config();

    let server_handle = tokio::spawn({
        let tunnel_config = tunnel_config.clone();
        async move {
            accept_udp(
                server_sock,
                UdpAcceptConfig {
                    tls_config: test_tls_server_config(),
                    tunnel_config,
                    connection_config: ConnectionConfig::default(),
                    accept_timeout: Duration::from_secs(10),
                },
            )
            .await
        }
    });

    // Wire bytes for a MultitransportRequestPdu (UdpFecR); see
    // failed_reconnect_clears_the_transport_from_an_earlier_success for the
    // layout note. Must match test_tunnel_config()'s request_id/cookie.
    let request_wire = {
        let mut wire = vec![0x02, 0x00, 0x00, 0x00]; // BasicSecurityHeader: TRANSPORT_REQ
        wire.extend_from_slice(&42u32.to_le_bytes()); // requestId
        wire.extend_from_slice(&1u16.to_le_bytes()); // requestedProtocol = UdpFecR
        wire.extend_from_slice(&[0x00, 0x00]); // reserved
        wire.extend_from_slice(&[0xAB; 16]); // securityCookie
        wire
    };

    let callback_hits = Arc::new(AtomicUsize::new(0));
    let client_handle = tokio::spawn({
        let callback_hits = Arc::clone(&callback_hits);
        async move {
            let mut bootstrap = MultitransportBootstrap::from_pdu(&request_wire).expect("decode request");
            let mut tls = UdpTlsConfig::new("rdp.example.test:3389".into());
            tls.certificate_validation = CertificateValidation::Strict;
            tls.certificate_validation_callback = Some(rejecting_certificate_callback(callback_hits));
            let result = bootstrap
                .connect(server_addr, "localhost".into(), ConnectionConfig::default(), tls)
                .await;
            (result, bootstrap.is_connected())
        }
    });

    let (client_result, is_connected) = client_handle.await.expect("client join");
    assert!(
        client_result.is_err(),
        "the self-signed test certificate must be rejected when the bootstrap callback declines it"
    );
    assert!(
        !is_connected,
        "a rejected certificate must not leave a transport behind"
    );
    assert_eq!(callback_hits.load(Ordering::SeqCst), 1);

    // The server side also errors, since the client aborts mid-handshake.
    let _ = server_handle.await;
}

/// A failed reconnect must not leave a stale transport from an earlier
/// successful `connect()` reachable through `is_connected()` /
/// `take_transport()`: the bootstrap just told the server the connection
/// is down via the abort response, so its own state must agree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_reconnect_clears_the_transport_from_an_earlier_success() {
    let server_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind server");
    let server_addr = server_sock.local_addr().expect("server addr");
    let tunnel_config = test_tunnel_config();

    let server_handle = tokio::spawn({
        let tunnel_config = tunnel_config.clone();
        async move {
            accept_udp(
                server_sock,
                UdpAcceptConfig {
                    tls_config: test_tls_server_config(),
                    tunnel_config,
                    connection_config: ConnectionConfig::default(),
                    accept_timeout: Duration::from_secs(10),
                },
            )
            .await
        }
    });

    // Wire bytes for a MultitransportRequestPdu (UdpFecR), built by hand to
    // avoid a new ironrdp-pdu dev-dependency for a single test. Layout per
    // MS-RDPBCGR 2.2.15.1: BasicSecurityHeader, requestId, requestedProtocol,
    // 2 reserved bytes, 16-byte securityCookie. Must match the server's
    // test_tunnel_config() (request_id 42, cookie 0xAB) or the RDPEUDP2 SYN's
    // cookie hash mismatches and the server silently ignores it, which times
    // out rather than failing fast.
    let request_wire = {
        let mut wire = vec![0x02, 0x00, 0x00, 0x00]; // BasicSecurityHeader: TRANSPORT_REQ
        wire.extend_from_slice(&42u32.to_le_bytes()); // requestId
        wire.extend_from_slice(&1u16.to_le_bytes()); // requestedProtocol = UdpFecR
        wire.extend_from_slice(&[0x00, 0x00]); // reserved
        wire.extend_from_slice(&[0xAB; 16]); // securityCookie
        wire
    };
    let mut bootstrap = MultitransportBootstrap::from_pdu(&request_wire).expect("decode request");
    bootstrap
        .connect(
            server_addr,
            "localhost".into(),
            ConnectionConfig::default(),
            UdpTlsConfig::new(server_addr.to_string()),
        )
        .await
        .expect("first connect succeeds");
    assert!(bootstrap.is_connected());
    server_handle.await.expect("server join").expect("server accept_udp");

    // Reconnect against a closed loopback port nothing is listening on.
    let unreachable_addr: SocketAddr = "127.0.0.1:1".parse().expect("valid loopback address");
    let result = bootstrap
        .connect(
            unreachable_addr,
            "localhost".into(),
            ConnectionConfig::default(),
            UdpTlsConfig::new(unreachable_addr.to_string()),
        )
        .await;
    assert!(result.is_err(), "reconnect against an unreachable address must fail");

    assert!(
        !bootstrap.is_connected(),
        "is_connected() must not report the stale transport from the earlier success"
    );
    assert!(
        bootstrap.take_transport().is_none(),
        "take_transport() must not hand back the stale transport"
    );
}

/// What a client did with its datagrams, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The driver waited for a datagram and got one.
    Received,
    /// The driver took another one that was already there.
    TookWaiting,
    Sent,
}

/// A client's socket whose datagrams can be held back, to hand them over as one burst.
struct HeldLink {
    socket: Arc<UdpSocket>,
    waiting: Mutex<VecDeque<Vec<u8>>>,
    arrived: Notify,
    held: AtomicBool,
    /// The error of a socket that was told about an ICMP message, reported once when nothing is waiting.
    error: Mutex<Option<io::Error>>,
    steps: Mutex<Vec<Step>>,
}

impl HeldLink {
    fn hold(&self) {
        self.held.store(true, Ordering::SeqCst);
    }

    fn release(&self) {
        self.steps.lock().unwrap().clear();
        self.held.store(false, Ordering::SeqCst);
        self.arrived.notify_one();
    }

    fn take(&self, buf: &mut [u8], step: Step) -> Option<usize> {
        if self.held.load(Ordering::SeqCst) {
            return None;
        }
        let datagram = self.waiting.lock().unwrap().pop_front()?;
        buf[..datagram.len()].copy_from_slice(&datagram);
        self.steps.lock().unwrap().push(step);
        Some(datagram.len())
    }
}

struct HeldSocket(Arc<HeldLink>);

impl DatagramIo for HeldSocket {
    fn local_addr(&self) -> Option<SocketAddr> {
        self.0.socket.local_addr().ok()
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.0.socket.peer_addr().ok()
    }

    async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        self.0.steps.lock().unwrap().push(Step::Sent);
        self.0.socket.send(buf).await
    }

    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(length) = self.0.take(buf, Step::Received) {
                return Ok(length);
            }
            self.0.arrived.notified().await;
        }
    }

    fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(length) = self.0.take(buf, Step::TookWaiting) {
            return Ok(length);
        }
        let error = self.0.error.lock().unwrap().take();
        Err(error.unwrap_or_else(|| io::ErrorKind::WouldBlock.into()))
    }
}

/// Connects a client that sends and receives through `link` to a new server on `server_socket`.
async fn connect_through(
    server_socket: UdpSocket,
    link: impl DatagramIo,
) -> (
    Result<UdpTransport, ironrdp_rdpeudp_tokio::UdpTransportError>,
    tokio::task::JoinHandle<Result<UdpTransport, ironrdp_rdpeudp_tokio::UdpTransportError>>,
) {
    let server_addr = server_socket.local_addr().unwrap();
    let server = tokio::spawn(accept_udp(
        server_socket,
        UdpAcceptConfig {
            tls_config: test_tls_server_config(),
            tunnel_config: test_tunnel_config(),
            connection_config: ConnectionConfig::default(),
            accept_timeout: Duration::from_secs(10),
        },
    ));
    let config = UdpTransportConfig::new(server_addr, "localhost".into(), test_tunnel_config());
    (connect_udp_with_datagram_io(config, link).await, server)
}

/// A client with more than `datagrams` datagrams of `messages` held back on its link.
async fn client_with_burst(messages: &[Vec<u8>], datagrams: usize) -> (UdpTransport, UdpTransport, Arc<HeldLink>) {
    let server_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.connect(server_socket.local_addr().unwrap()).await.unwrap();
    let link = Arc::new(HeldLink {
        socket: Arc::new(socket),
        waiting: Mutex::default(),
        arrived: Notify::new(),
        held: AtomicBool::new(false),
        error: Mutex::default(),
        steps: Mutex::default(),
    });
    let reader = Arc::downgrade(&link);
    let socket = Arc::clone(&link.socket);
    tokio::spawn(async move {
        let mut buf = [0; 2048];
        while let Ok(length) = socket.recv(&mut buf).await
            && let Some(link) = reader.upgrade()
        {
            link.waiting.lock().unwrap().push_back(buf[..length].to_vec());
            link.arrived.notify_one();
        }
    });
    let (client, server) = connect_through(server_socket, HeldSocket(Arc::clone(&link))).await;
    let (mut client, server) = (client.unwrap(), server.await.unwrap().unwrap());

    // The server's congestion window has to grow before it sends this much without an acknowledgment.
    for _ in 0..50 {
        server.send(vec![0; 10_000]).await.unwrap();
        client.recv().await.expect("the connection is in use");
    }
    link.hold();
    for message in messages {
        server.send(message.clone()).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        while link.waiting.lock().unwrap().len() <= datagrams {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the server sends the burst");
    (client, server, link)
}

// oracle: mutant that acknowledges each datagram of a burst, or that takes a burst of any size before it does anything
// else, so that writes and timers wait
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_is_taken_in_batches_with_one_acknowledgment_each() {
    let messages: Vec<Vec<u8>> = (0..60).map(|id| vec![id; 1_000]).collect();
    let (mut client, _server, link) = client_with_burst(&messages, 32).await;
    link.release();
    for message in &messages {
        assert_eq!(client.recv().await.as_ref(), Some(message));
    }

    let steps = link.steps.lock().unwrap().clone();
    let batches: Vec<&[Step]> = steps.split(|step| *step == Step::Received).skip(1).collect();
    let taken = |batch: &[Step]| 1 + batch.iter().filter(|step| **step == Step::TookWaiting).count();
    assert_eq!(taken(batches[0]), 32, "{steps:?}");
    for batch in batches {
        assert!(taken(batch) <= 32, "{steps:?}");
        assert!(
            batch.iter().filter(|step| **step == Step::Sent).count() <= 1,
            "{steps:?}"
        );
    }
}

// oracle: mutant that ignores the error of a read that takes waiting datagrams.
// A socket reports an ICMP message to one read only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_after_a_burst_ends_the_connection() {
    let (mut client, _server, link) = client_with_burst(&[vec![1; 5_000]], 1).await;
    *link.error.lock().unwrap() = Some(io::ErrorKind::ConnectionRefused.into());
    link.release();
    tokio::time::timeout(Duration::from_secs(20), async {
        while client.recv().await.is_some() {}
    })
    .await
    .expect("the connection ends");
    assert!(!client.is_alive());
}
