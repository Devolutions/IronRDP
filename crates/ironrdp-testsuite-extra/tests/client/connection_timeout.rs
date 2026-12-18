use core::time::Duration;
use std::sync::Arc;

use ironrdp_client::config::{ClipboardType, ConfigBuilder, Destination, TransportKind};
use ironrdp_client::output_channel::OutputEventReceiver;
use ironrdp_client::output_channel::output_channel;
use ironrdp_client::rdp::{ConnectionTimeout, RdpClient, RdpOutputEvent};
use ironrdp_connector::ConnectorError;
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
}

// oracle: mutant zero timeout accepted at build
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
    /// After reading the preconnection blob of a vmconnect connection and the start of its TLS client hello.
    VmconnectTls,
}

/// A Hyper-V VM ID for the vmconnect connections.
const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";

async fn read_connection_request(stream: &mut TcpStream) -> ConnectionRequest {
    let mut request = [0u8; 512];
    let read = stream.read(&mut request).await.expect("read X.224 request");
    decode::<X224<ConnectionRequest>>(&request[..read])
        .expect("decode X.224 request")
        .0
}

async fn read_tls_record_header(stream: &mut TcpStream) {
    let mut record_header = [0u8; 5];
    stream
        .read_exact(&mut record_header)
        .await
        .expect("read the TLS record header");
    assert_eq!(record_header[0], 0x16, "the client starts the TLS handshake");
}

async fn confirm(stream: &mut TcpStream, protocol: SecurityProtocol) {
    let confirm = encode_vec(&X224(ConnectionConfirm::Response {
        flags: ResponseFlags::empty(),
        protocol,
    }))
    .expect("encode X.224 confirm");
    stream.write_all(&confirm).await.expect("write X.224 confirm");
}

/// Keeps the paused clock from advancing until the returned sender is dropped and the returned task awaited.
///
/// A paused clock advances only while every task is idle, and a blocking task that waits is not idle, so the client and
/// the server can exchange data without the clock moving.
fn hold_clock() -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let hold = tokio::task::spawn_blocking(move || {
        let _ = released.recv();
    });
    (release, hold)
}

/// Checks that a connection to a server that stops answering at `stall` fails exactly at the connection timeout after
/// its transport connected, naming `step`.
async fn assert_fails_at_timeout(stall: Stall, step: &str) {
    assert_fails_at_timeout_with(stall, step, core::convert::identity).await;
}

/// Checks [`assert_fails_at_timeout`] for a client whose configuration `configure` completes.
async fn assert_fails_at_timeout_with(
    stall: Stall,
    step: &str,
    configure: impl FnOnce(ConfigBuilder) -> ConfigBuilder,
) {
    // Not the default, so that the configured timeout is what elapses.
    let timeout = Duration::from_secs(37);
    // The connection reaches the stall at the instant it started.
    let (release, clock_hold) = hold_clock();
    let started = Instant::now();

    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind loopback listener");
    let port = listener.local_addr().expect("listener address").port();
    let (stalled_sender, stalled) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept client connection");
        let _connection: Box<dyn Send> = match stall {
            Stall::Negotiation => {
                read_connection_request(&mut stream).await;
                Box::new(stream)
            }
            Stall::TlsHandshake => {
                let request = read_connection_request(&mut stream).await;
                assert!(request.protocol.contains(SecurityProtocol::SSL));
                confirm(&mut stream, SecurityProtocol::SSL).await;
                read_tls_record_header(&mut stream).await;
                Box::new(stream)
            }
            Stall::VmconnectTls => {
                // A vmconnect connection starts TLS right after its preconnection blob, without an X.224 negotiation.
                // The blob starts with its size, which counts itself.
                let mut size = [0u8; 4];
                stream.read_exact(&mut size).await.expect("read the blob size");
                let size = usize::try_from(u32::from_le_bytes(size)).expect("blob size");
                let mut rest = vec![0u8; size.checked_sub(4).expect("the size counts itself")];
                stream.read_exact(&mut rest).await.expect("read the blob");
                read_tls_record_header(&mut stream).await;
                Box::new(stream)
            }
            Stall::Credssp => {
                let request = read_connection_request(&mut stream).await;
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

    let config = configure(
        complete_builder()
            .with_destination(Destination::from_parts("127.0.0.1", port))
            .with_certificate_validation(ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate)
            .with_connection_timeout(timeout),
    )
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

            let failure = connection_failure(&mut output, timeout * 2).await;
            let elapsed = started.elapsed();
            client_task.await.expect("the client task ends");
            (elapsed, failure)
        })
        .await;
    server.abort();
    let (elapsed, error) = outcome;
    assert_eq!(elapsed, timeout, "{error}");
    assert_timed_out(&error, timeout, step);
}

/// Waits for the connection failure, which must come within `bound`: without a connection timeout, the paused clock
/// would jump to that bound instead.
#[expect(
    clippy::panic,
    reason = "an output event that is not the connection failure fails the test"
)]
async fn connection_failure(output: &mut OutputEventReceiver, bound: Duration) -> ConnectorError {
    tokio::time::timeout(bound, async {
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
    .expect("the connection fails within its bound")
}

/// Checks that `error` is the connection timeout of `timeout`, naming `step`.
#[expect(clippy::panic, reason = "an error without the timeout as its source fails the test")]
fn assert_timed_out(error: &ConnectorError, timeout: Duration, step: &str) {
    let failure = error.to_string();
    assert!(failure.contains("connection timeout"), "{failure}");
    assert!(failure.contains(&format!("{step} was still running")), "{failure}");
    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-client/PROTOCOL.md §Overall connection timeout, Expiry
    // oracle: mutant connection timeout error without its typed source
    let timed_out = core::error::Error::source(error)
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

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-client/PROTOCOL.md §Overall connection timeout
// oracle: mutant vmconnect handshake under a timer of twice the timeout; vmconnect TLS step marker removed
#[tokio::test(start_paused = true)]
async fn vmconnect_server_silent_during_the_tls_handshake_fails_at_the_timeout() {
    assert_fails_at_timeout_with(Stall::VmconnectTls, "the TLS upgrade", |builder| {
        builder.with_vmconnect(VM_ID)
    })
    .await;
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-client/PROTOCOL.md §Overall connection timeout, Span (the timer starts once the transport connected, so the time to set it up is not counted)
// oracle: mutant connection timeout started before the RDCleanPath WebSocket connected
#[tokio::test(start_paused = true)]
async fn the_timeout_starts_once_the_rdcleanpath_websocket_connected() {
    let timeout = Duration::from_secs(37);
    let websocket_delay = Duration::from_secs(25);
    // The server lets the clock advance only while it delays the WebSocket handshake.
    let (release_connect, connect_hold) = hold_clock();
    let started = Instant::now();

    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind loopback listener");
    let port = listener.local_addr().expect("listener address").port();
    let (stalled_sender, stalled) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept client connection");
        drop(release_connect);
        connect_hold.await.expect("the hold ends");
        tokio::time::sleep(websocket_delay).await;
        let (release_handshake, handshake_hold) = hold_clock();
        let mut websocket = tokio_tungstenite::accept_async(stream)
            .await
            .expect("WebSocket handshake");
        let request = futures_util::StreamExt::next(&mut websocket).await;
        assert!(
            matches!(request, Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(_)))),
            "the client sends its RDCleanPath request: {request:?}"
        );
        stalled_sender
            .send(release_handshake)
            .expect("the test waits for the stall");
        let _ = handshake_hold.await;
        core::future::pending::<()>().await;
    });

    let url = url::Url::parse(&format!("ws://127.0.0.1:{port}/")).expect("valid URL");
    let config = complete_builder()
        .with_transport(TransportKind::RDCleanPath { url })
        .with_rdcleanpath_token("token")
        .with_connection_timeout(timeout)
        .build()
        .expect("valid configuration");
    let (output_sender, mut output) = output_channel(16);
    let client = RdpClient::new(config, output_sender);

    let local = tokio::task::LocalSet::new();
    let (elapsed, error) = local
        .run_until(async move {
            let client_task = tokio::task::spawn_local(client.run());
            let release_handshake = stalled.await.expect("the server reaches the stall");
            assert_eq!(
                started.elapsed(),
                websocket_delay,
                "the clock advances only while the WebSocket handshake waits"
            );
            drop(release_handshake);

            let failure = connection_failure(&mut output, timeout * 2).await;
            let elapsed = started.elapsed();
            client_task.await.expect("the client task ends");
            (elapsed, failure)
        })
        .await;
    server.abort();
    assert_eq!(elapsed, websocket_delay + timeout, "{error}");
    assert_timed_out(&error, timeout, "the RDCleanPath handshake");
}
