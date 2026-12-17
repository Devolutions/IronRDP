use core::time::Duration;
use std::sync::Arc;

use ironrdp_client::config::{ClipboardType, ConfigBuilder, Destination};
use ironrdp_client::output_channel::output_channel;
use ironrdp_client::rdp::{ConnectionTimeout, RdpClient, RdpOutputEvent};
use ironrdp_core::{decode, encode_vec};
use ironrdp_pdu::nego::{ConnectionConfirm, ConnectionRequest, ResponseFlags, SecurityProtocol};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_pdu::x224::X224;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

fn complete_builder() -> ConfigBuilder {
    ConfigBuilder::new()
        .with_destination(Destination::new("server.example:3389").expect("valid destination"))
        .with_username("user")
        .with_password("password")
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_clipboard(ClipboardType::Disable)
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-client/PROTOCOL.md §Overall connection timeout
// oracle: mutant default of 600 seconds
#[test]
fn connection_timeout_defaults_to_windows_app_overall_timeout() {
    let config = complete_builder().build().expect("valid configuration");
    assert_eq!(config.connection_timeout(), Duration::from_secs(900));

    let config = complete_builder()
        .with_connection_timeout(Duration::from_secs(30))
        .build()
        .expect("valid configuration");
    assert_eq!(config.connection_timeout(), Duration::from_secs(30));
}

// oracle: contract ConfigBuilder::with_connection_timeout rejects a zero timeout at build
#[test]
fn zero_connection_timeout_is_rejected() {
    assert!(
        complete_builder()
            .with_connection_timeout(Duration::ZERO)
            .build()
            .is_err()
    );
}

/// Where the test server stops answering.
#[derive(Clone, Copy, Debug)]
enum Stall {
    /// After reading the X.224 Connection Request.
    Negotiation,
    /// After confirming TLS and reading the start of the TLS client hello.
    TlsHandshake,
    /// After the TLS handshake of a CredSSP connection.
    Credssp,
}

async fn confirm(stream: &mut TcpStream, protocol: SecurityProtocol) {
    let confirm = encode_vec(&X224(ConnectionConfirm::Response {
        flags: ResponseFlags::empty(),
        protocol,
    }))
    .expect("encode X.224 confirm");
    stream.write_all(&confirm).await.expect("write X.224 confirm");
}

/// Checks that a connection to a server that stops answering at `stall` fails exactly at the connection timeout after
/// its transport connected, naming `step`.
#[expect(
    clippy::panic,
    reason = "an output event that is not the connection failure fails the test"
)]
async fn assert_fails_at_timeout(stall: Stall, step: &str) {
    let timeout = Duration::from_secs(900);
    // A blocking task keeps the paused clock from advancing while the client and the server exchange data, so the
    // connection reaches the stall at the instant it started.
    let (release, released) = std::sync::mpsc::channel::<()>();
    let clock_hold = tokio::task::spawn_blocking(move || {
        let _ = released.recv();
    });
    let started = Instant::now();

    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind loopback listener");
    let port = listener.local_addr().expect("listener address").port();
    let (stalled_sender, stalled) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept client connection");
        let mut request = [0u8; 512];
        let read = stream.read(&mut request).await.expect("read X.224 request");
        let request = decode::<X224<ConnectionRequest>>(&request[..read])
            .expect("decode X.224 request")
            .0;
        let _connection: Box<dyn Send> = match stall {
            Stall::Negotiation => Box::new(stream),
            Stall::TlsHandshake => {
                assert!(request.protocol.contains(SecurityProtocol::SSL));
                confirm(&mut stream, SecurityProtocol::SSL).await;
                let mut record_header = [0u8; 5];
                stream
                    .read_exact(&mut record_header)
                    .await
                    .expect("read the TLS record header");
                assert_eq!(record_header[0], 0x16, "the client starts the TLS handshake");
                Box::new(stream)
            }
            Stall::Credssp => {
                assert!(request.protocol.contains(SecurityProtocol::HYBRID));
                confirm(&mut stream, SecurityProtocol::HYBRID).await;
                let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
                    .expect("generate self-signed cert");
                let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(
                    tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()),
                );
                let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
                let server_config = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .expect("default protocol versions")
                    .with_no_client_auth()
                    .with_single_cert(vec![certified.cert.der().clone()], key)
                    .expect("build TLS server config");
                let tls = tokio_rustls::TlsAcceptor::from(Arc::new(server_config))
                    .accept(stream)
                    .await
                    .expect("TLS handshake");
                Box::new(tls)
            }
        };
        stalled_sender.send(()).expect("the test waits for the stall");
        core::future::pending::<()>().await;
    });

    let config = complete_builder()
        .with_destination(Destination::from_parts("127.0.0.1", port))
        .with_certificate_validation(ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate)
        .with_connection_timeout(timeout)
        .build()
        .expect("valid configuration");
    let (output_sender, mut output) = output_channel(16);
    let client = RdpClient::new(config, output_sender);

    let local = tokio::task::LocalSet::new();
    let outcome = local
        .run_until(async move {
            let client_task = tokio::task::spawn_local(client.run());
            stalled.await.expect("the server reaches the stall");
            assert_eq!(
                started.elapsed(),
                Duration::ZERO,
                "the clock stays paused up to the stall"
            );
            drop(release);
            clock_hold.await.expect("the hold ends");

            // Without a connection timeout, the paused clock would jump to this bound instead.
            let failure = tokio::time::timeout(timeout * 2, async {
                loop {
                    match output.recv().await.expect("client output event") {
                        RdpOutputEvent::ConnectionFailure(error) => return error,
                        RdpOutputEvent::Connected => panic!("the client connected to a silent server"),
                        RdpOutputEvent::Terminated(result) => {
                            panic!("the session terminated without a connection failure: {result:?}")
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("the connection fails within twice its timeout");
            let elapsed = started.elapsed();
            client_task.await.expect("the client task ends");
            (elapsed, failure)
        })
        .await;
    server.abort();
    let (elapsed, error) = outcome;
    let failure = error.to_string();
    assert_eq!(elapsed, timeout, "{failure}");
    assert!(failure.contains("connection timeout"), "{failure}");
    assert!(failure.contains(&format!("{step} was still running")), "{failure}");
    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-client/PROTOCOL.md §Overall connection timeout, Expiry
    // oracle: mutant connection timeout error without its typed source
    let timed_out = core::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<ConnectionTimeout>())
        .unwrap_or_else(|| panic!("the error's source names the timeout: {failure}"));
    assert_eq!(timed_out.disconnect_reason(), 264);
    assert_eq!(timed_out.timeout(), timeout);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-client/PROTOCOL.md §Overall connection timeout
// oracle: mutant connection attempt not wrapped in the timeout, deadline at twice the timeout
#[tokio::test(start_paused = true)]
async fn server_silent_after_the_connection_request_fails_at_the_timeout() {
    assert_fails_at_timeout(Stall::Negotiation, "the X.224 negotiation").await;
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-client/PROTOCOL.md §Overall connection timeout
// oracle: mutant TLS step marker removed, connection attempt not wrapped in the timeout
#[tokio::test(start_paused = true)]
async fn server_silent_during_the_tls_handshake_fails_at_the_timeout() {
    assert_fails_at_timeout(Stall::TlsHandshake, "the TLS upgrade").await;
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-client/PROTOCOL.md §Overall connection timeout
// oracle: mutant finalization step marker removed, connection attempt not wrapped in the timeout
#[tokio::test(start_paused = true)]
async fn server_silent_during_credssp_fails_at_the_timeout() {
    assert_fails_at_timeout(Stall::Credssp, "CredSSP or the connection finalization").await;
}
