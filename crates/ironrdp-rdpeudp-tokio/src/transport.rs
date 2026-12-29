//! Public API: `UdpTransport`, `connect_udp()`, and `accept_udp()`.
//!
//! `connect_udp()` orchestrates the full client-side connection sequence:
//! UDP SYN/SYN+ACK/ACK → TLS handshake → RDPEMT CreateRequest/Response
//! → spawns data pump → returns `UdpTransport` handle.
//!
//! `accept_udp()` orchestrates the server-side accept sequence:
//! receive SYN → SYN+ACK/ACK → TLS accept → RDPEMT CreateResponse
//! → spawns data pump → returns `UdpTransport` handle.
//!
//! `UdpTransport` provides bidirectional higher-layer data transfer
//! (DVC frames) through the tunnel, decoupled from all the protocol
//! machinery running in background tasks.

use crate::clock::Clock;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use core::time::Duration;
use std::sync::{Arc, Mutex};

use ironrdp_rdpemt::{RdpemtErrorExt as _, TunnelConfig};
use ironrdp_rdpeudp::pdu::V1Datagram;
use ironrdp_rdpeudp::{ConnectionConfig, RdpeudpConnection, RdpeudpErrorExt as _};
use ironrdp_tls::{CertificateValidation, CertificateValidationCallback};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, info, trace, warn};

use crate::driver::{DatagramIo, Driver};
use crate::error::{
    DriverError, DriverErrorExt as _, DriverErrorKind, UdpTransportError, UdpTransportErrorExt as _,
    UdpTransportErrorKind,
};
use crate::stream::{RdpeudpStream, SharedIo};
use crate::tls::{tls_accept, tls_upgrade};
use crate::tunnel::{read_tunnel_pdu, tunnel_data_loop, write_tunnel_pdu};

// ════════════════════════════════════════════════════════════════════
// Configuration
// ════════════════════════════════════════════════════════════════════

/// Configuration for establishing a UDP transport to an RDP server.
///
/// The caller must have already received the Initiate Multitransport
/// Request PDU from the TCP connection to obtain the `tunnel_config`
/// (request_id + security_cookie).
#[derive(Clone)]
pub struct UdpTransportConfig {
    /// Resolved peer address for direct UDP connections.
    ///
    /// ICE establishment uses the peer address from its nominated candidate pair instead.
    pub server_addr: SocketAddr,
    /// TLS server name for SNI.
    pub server_name: String,
    /// RDPEMT tunnel parameters from the Initiate Multitransport Request PDU.
    pub tunnel_config: TunnelConfig,
    /// RDPEUDP2 connection parameters (MTU, window size, timeouts).
    /// Uses sensible defaults if not customized.
    pub connection_config: ConnectionConfig,
    /// Maximum time to wait for the RDPEUDP2 handshake to complete.
    /// Default: 10 seconds (matching FreeRDP).
    pub handshake_timeout: Duration,
    /// Maximum time to wait for the TLS handshake to complete.
    /// Default: 130 seconds to allow a 120-second interactive certificate decision plus handshake overhead.
    ///
    /// The timeout cancels the connection attempt, but a synchronous certificate callback already running on a blocking thread continues until it returns.
    pub tls_timeout: Duration,
    /// Maximum time to wait for the RDPEMT tunnel handshake to complete.
    /// Default: 10 seconds.
    pub tunnel_timeout: Duration,
    /// TLS certificate-validation settings for the sideband connection.
    pub tls: UdpTlsConfig,
}

impl UdpTransportConfig {
    /// Create a config with the required parameters, using defaults
    /// for everything else.
    pub fn new(server_addr: SocketAddr, server_name: String, tunnel_config: TunnelConfig) -> Self {
        Self {
            server_addr,
            server_name,
            tunnel_config,
            connection_config: ConnectionConfig::default(),
            handshake_timeout: Duration::from_secs(10),
            tls_timeout: Duration::from_secs(130),
            tunnel_timeout: Duration::from_secs(10),
            tls: UdpTlsConfig::new(server_addr.to_string()),
        }
    }
}

impl core::fmt::Debug for UdpTransportConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UdpTransportConfig")
            .field("server_addr", &self.server_addr)
            .field("server_name", &self.server_name)
            .field("tunnel_config", &self.tunnel_config)
            .field("connection_config", &self.connection_config)
            .field("handshake_timeout", &self.handshake_timeout)
            .field("tls_timeout", &self.tls_timeout)
            .field("tunnel_timeout", &self.tunnel_timeout)
            .field("tls", &self.tls)
            .finish()
    }
}

/// TLS validation settings for an RDP-UDP sideband connection.
#[derive(Clone)]
pub struct UdpTlsConfig {
    /// Certificate-validation policy.
    pub certificate_validation: CertificateValidation,
    /// Optional callback that can accept a certificate rejected by strict validation.
    pub certificate_validation_callback: Option<CertificateValidationCallback>,
    /// Endpoint passed to the validation callback.
    pub certificate_validation_endpoint: String,
}

impl UdpTlsConfig {
    /// Creates settings that preserve the historical permissive certificate policy.
    pub fn new(certificate_validation_endpoint: String) -> Self {
        Self {
            certificate_validation: CertificateValidation::default(),
            certificate_validation_callback: None,
            certificate_validation_endpoint,
        }
    }
}

impl core::fmt::Debug for UdpTlsConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UdpTlsConfig")
            .field("certificate_validation", &self.certificate_validation)
            .field(
                "certificate_validation_callback",
                &self
                    .certificate_validation_callback
                    .as_ref()
                    .map(|_| "Some(..)")
                    .unwrap_or("None"),
            )
            .field("certificate_validation_endpoint", &self.certificate_validation_endpoint)
            .finish()
    }
}

/// Configuration for accepting a UDP transport connection from a client.
///
/// Used by test harnesses or server implementations that need to
/// accept the client-side RDPEUDP2 connection.
pub struct UdpAcceptConfig {
    /// TLS server configuration (certificate + private key).
    pub tls_config: Arc<tokio_rustls::rustls::ServerConfig>,
    /// RDPEMT tunnel parameters: the expected request_id and
    /// security_cookie that the client will present in the
    /// Tunnel Create Request.
    pub tunnel_config: TunnelConfig,
    /// RDPEUDP2 connection parameters (MTU, window size, timeouts).
    pub connection_config: ConnectionConfig,
    /// Maximum time to wait for the full accept sequence.
    pub accept_timeout: Duration,
}

// ════════════════════════════════════════════════════════════════════
// UdpTransport
// ════════════════════════════════════════════════════════════════════

/// A spawned task that is aborted if its handle is dropped without being
/// taken back.
///
/// Dropping a bare `JoinHandle` detaches the task rather than stopping it, so
/// every early return between spawning the driver and handing it to the caller
/// used to leave it running: still holding the UDP socket, still arming
/// timers, still answering keep-alives, for the life of the process. Wrapping
/// the handle makes each `?` clean up on the way out instead of relying on
/// every path remembering to.
pub(crate) struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    pub(crate) fn new(handle: JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    /// Take the handle back so it can be awaited instead of aborted.
    pub(crate) fn take(&mut self) -> Option<JoinHandle<T>> {
        self.0.take()
    }

    fn is_finished(&self) -> bool {
        self.0.as_ref().is_some_and(JoinHandle::is_finished)
    }

    /// Take the handle back only if the task has already ended, so the result
    /// can be inspected rather than discarded.
    fn take_if_finished(&mut self) -> Option<JoinHandle<T>> {
        if self.is_finished() { self.0.take() } else { None }
    }

    /// Borrow the underlying handle so it can be raced against another
    /// future in `select!` without taking it back.
    ///
    /// # Panics
    ///
    /// Panics if the handle has already been taken.
    fn handle_mut(&mut self) -> &mut JoinHandle<T> {
        self.0.as_mut().expect("driver handle already taken")
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.as_ref() {
            handle.abort();
        }
    }
}

/// One RDPEMT Tunnel Data PDU's content: the higher-layer data and the
/// sub-headers carried beside it ([MS-RDPEMT] 2.2.2.3).
///
/// The sub-headers carry the Continuous Auto-Detection messages that
/// [MS-RDPBCGR] 1.3.9 sends over a sideband channel in use, such as a
/// bandwidth measurement's Start and Stop and the client's results. `data`
/// may be empty when a message carries only sub-headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelMessage {
    pub sub_headers: Vec<ironrdp_rdpemt::TunnelSubHeader>,
    pub data: Vec<u8>,
}

impl From<Vec<u8>> for TunnelMessage {
    fn from(data: Vec<u8>) -> Self {
        Self {
            sub_headers: Vec::new(),
            data,
        }
    }
}

/// A cloneable handle for sending data over an established UDP transport,
/// obtained from [`UdpTransport::sender`].
///
/// Independent of [`UdpTransport::recv`]'s `&mut self` requirement: Sending
/// and receiving already run over separate channels fed by separate
/// background tasks, so this never contends with a concurrent `recv()`.
#[derive(Clone)]
pub struct UdpTransportSender(mpsc::Sender<TunnelMessage>);

impl UdpTransportSender {
    pub(crate) fn from_channel(sender: mpsc::Sender<TunnelMessage>) -> Self {
        Self(sender)
    }

    /// Send a higher-layer data frame through the tunnel.
    ///
    /// Identical validation and error semantics to [`UdpTransport::send`],
    /// which delegates to this.
    ///
    /// # Errors
    ///
    /// Returns `PayloadTooLarge` if `data` exceeds 65535 bytes, the wire
    /// `PayloadLength` field's capacity ([MS-RDPEMT] 2.2.2.3).
    pub async fn send(&self, data: Vec<u8>) -> Result<(), UdpTransportError> {
        self.send_message(TunnelMessage::from(data)).await
    }

    /// Send higher-layer data through the tunnel with sub-headers beside it
    /// in the same Tunnel Data PDU.
    ///
    /// # Errors
    ///
    /// As [`Self::send`], for `message.data`, and `SubHeadersTooLarge` if
    /// the sub-headers do not fit the one-byte `HeaderLength` field
    /// ([MS-RDPEMT] 2.2.1.1), checked here for the same reason.
    pub async fn send_message(&self, message: TunnelMessage) -> Result<(), UdpTransportError> {
        if message.data.len() > usize::from(u16::MAX) {
            debug!(len = message.data.len(), "Rejected oversized tunnel payload");
            return Err(UdpTransportError::payload_too_large("send", message.data.len()));
        }
        let sub_headers_len = message
            .sub_headers
            .iter()
            .map(ironrdp_rdpemt::TunnelSubHeader::wire_size)
            .sum::<usize>();
        // HeaderLength is one byte and counts the 4 byte fixed part of the tunnel
        // header plus the sub-headers ([MS-RDPEMT] 2.2.1.1). The write pump's
        // TunnelData encoder enforces the same bound; a test pins the two together.
        if 4 /* RDP_TUNNEL_HEADER */ + sub_headers_len > usize::from(u8::MAX) {
            return Err(UdpTransportError::new(
                "send",
                UdpTransportErrorKind::SubHeadersTooLarge { len: sub_headers_len },
            ));
        }

        self.0
            .send(message)
            .await
            .map_err(|_| UdpTransportError::driver("send", DriverError::connection_closed("send")))
    }
}

/// Handle to an established UDP transport.
///
/// Provides bidirectional higher-layer data (DVC frames) over the
/// RDPEUDP2 + TLS + RDPEMT tunnel. The protocol machinery runs in
/// background tasks; this handle communicates via channels.
///
/// Drop this handle to initiate shutdown of the background tasks.
///
/// # Lifecycle
///
/// The TLS bytes run over RDP-UDP, driven by a task of this transport, or over a byte stream that has a driver of its
/// own, for a transport made from a [`StreamTunnel`](crate::stream_tunnel::StreamTunnel).
/// Both end the same way for the caller:
///
/// - [`is_alive`](Self::is_alive) is true while the tunnel can still deliver data;
/// - [`shutdown`](Self::shutdown) sends the data already passed to `send`, discards data received but not yet read,
///   and returns once every task of the transport ended.
pub struct UdpTransport {
    /// Receives higher-layer data (DVC frames) from the tunnel.
    data_rx: mpsc::Receiver<TunnelMessage>,

    /// Sends higher-layer data into the tunnel for encryption and transmission.
    data_tx: mpsc::Sender<TunnelMessage>,

    /// Shared I/O bridge between the driver and the TLS/RDPEMT layer.
    /// Held here so `shutdown()` can signal closure to both the
    /// driver (via `write_waker`) and the read pump (via `read_waker`).
    shared: Arc<Mutex<SharedIo>>,

    /// What carries the TLS bytes.
    carrier: Carrier,

    /// Handle to the data pump task (TLS read → RDPEMT decode → channel).
    pump_handle: AbortOnDrop<Result<(), UdpTransportError>>,

    /// Handle to the write pump task (channel → RDPEMT encode → TLS write).
    write_pump_handle: AbortOnDrop<Result<(), UdpTransportError>>,

    #[cfg(feature = "ice")]
    pub(crate) ice_agent: Option<crate::ice::IceAgentGuard>,
}

/// What carries the TLS bytes of a [`UdpTransport`].
enum Carrier {
    /// RDP-UDP, run by the transport's driver task (RDPEUDP2 I/O loop).
    ///
    /// Closing the shared I/O bridge ends the driver and gives the read pump its end of stream.
    Udp(AbortOnDrop<Result<(), DriverError>>),
    /// A byte stream with a driver of its own.
    ///
    /// Closing the shared I/O bridge does not reach the stream, so the read pump has no end of stream to wait for.
    Stream,
}

impl UdpTransport {
    /// Receive the next higher-layer data frame from the tunnel.
    ///
    /// Returns `None` when the tunnel is closed. Any sub-headers that came
    /// with the frame are dropped; use [`Self::recv_message`] to keep them.
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        self.recv_message().await.map(|message| message.data)
    }

    /// Receive the next Tunnel Data PDU's content, sub-headers included.
    ///
    /// Returns `None` when the tunnel is closed.
    pub async fn recv_message(&mut self) -> Option<TunnelMessage> {
        self.data_rx.recv().await
    }

    /// Send a higher-layer data frame through the tunnel.
    ///
    /// The data is wrapped in an RDPEMT TunnelData PDU, encrypted
    /// with TLS, and transmitted over the RDPEUDP2 connection.
    ///
    /// # Errors
    ///
    /// Returns `PayloadTooLarge` if `data` exceeds 65535 bytes, the wire
    /// `PayloadLength` field's capacity ([MS-RDPEMT] 2.2.2.3). Checked here,
    /// synchronously, rather than left for the background write pump to
    /// discover: that task has no way to report a per-payload failure back
    /// to a caller who already received `Ok(())` from a channel send.
    pub async fn send(&self, data: Vec<u8>) -> Result<(), UdpTransportError> {
        self.sender().send(data).await
    }

    /// Send higher-layer data through the tunnel with sub-headers beside it
    /// in the same Tunnel Data PDU.
    ///
    /// # Errors
    ///
    /// As [`UdpTransportSender::send_message`].
    pub async fn send_message(&self, message: TunnelMessage) -> Result<(), UdpTransportError> {
        self.sender().send_message(message).await
    }

    /// Returns a cloneable handle for sending data, independent of this
    /// object's `&mut self`-requiring [`Self::recv`].
    ///
    /// Sending and receiving are already independent internally (separate
    /// channels fed by separate background tasks), so a caller that shares
    /// one `UdpTransport` between a single dedicated receiver (behind a lock
    /// reserved for `recv()` alone, since only one caller should ever call
    /// it) and one or more senders can send through this handle without
    /// contending on that lock, including for the full duration of an idle
    /// `recv()` wait.
    pub fn sender(&self) -> UdpTransportSender {
        UdpTransportSender(self.data_tx.clone())
    }

    /// Shut down the transport, closing the RDPEUDP2 connection.
    ///
    /// Signals the shared I/O bridge as closed, which propagates to
    /// both the driver (exits the select! loop) and the read pump
    /// (gets EOF from the TLS stream); the write pump stops on its own
    /// once the send channel is dropped, below. Then waits for all
    /// three background tasks to complete.
    pub async fn shutdown(mut self) -> Result<(), UdpTransportError> {
        debug!("Shutting down UDP transport");

        // Drop the send channel to signal the write pump to stop
        drop(self.data_tx);
        drop(self.data_rx);

        // Signal the shared I/O bridge as closed so the driver
        // and read pump can exit cleanly.
        {
            let mut shared = self
                .shared
                .lock()
                .map_err(|_| UdpTransportError::driver_panic("shutdown"))?;
            shared.close();
        }

        // Wait for the pump task (should now get EOF and exit)
        if let Some(pump) = self.pump_handle.take() {
            // Over a stream, the read pump would wait for the peer forever. What it would still read has nowhere to go:
            // the receiving channel was dropped above, as over RDP-UDP.
            if matches!(self.carrier, Carrier::Stream) {
                pump.abort();
            }
            match pump.await {
                // The read pump of a tunnel over a stream was stopped above; its result carries nothing to report.
                Err(join_error) if join_error.is_cancelled() => {}
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(_join_err) => return Err(UdpTransportError::driver_panic("shutdown")),
            }
        }

        // Wait for the write pump (already exited once data_tx was dropped above)
        if let Some(write_pump) = self.write_pump_handle.take() {
            match write_pump.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(_join_err) => return Err(UdpTransportError::driver_panic("shutdown")),
            }
        }

        // Abort the driver (it may still be running the select! loop)
        let Carrier::Udp(driver) = &mut self.carrier else {
            return Ok(());
        };
        let Some(driver) = driver.take() else {
            return Ok(());
        };

        driver.abort();
        let result = match driver.await {
            Ok(Ok(())) | Err(_) => Ok(()),
            Ok(Err(e)) if matches!(e.kind(), DriverErrorKind::ConnectionClosed) => Ok(()),
            Ok(Err(e)) => Err(UdpTransportError::driver("shutdown", e)),
        };
        match &result {
            Ok(()) => debug!("UDP transport shut down"),
            Err(error) => debug!(%error, "UDP transport shut down with a driver error"),
        }
        #[cfg(feature = "ice")]
        if let Some(ice_agent) = self.ice_agent.take() {
            ice_agent.close().await;
        }
        result
    }

    /// Whether the tunnel can still deliver data: over RDP-UDP, whether the driver task runs; over a byte stream, whose
    /// driver this transport does not hold, whether the read pump runs.
    pub fn is_alive(&self) -> bool {
        match &self.carrier {
            Carrier::Udp(driver) => !driver.is_finished(),
            Carrier::Stream => !self.pump_handle.is_finished(),
        }
    }

    /// Create a `UdpTransport` from raw channels, without background tasks.
    ///
    /// For unit tests that exercise the channel-based API (FramedRead,
    /// FramedWrite) without needing a real UDP socket or TLS stack.
    #[cfg(any(test, feature = "__test"))]
    #[doc(hidden)]
    pub fn from_channels(data_rx: mpsc::Receiver<TunnelMessage>, data_tx: mpsc::Sender<TunnelMessage>) -> Self {
        Self {
            data_rx,
            data_tx,
            shared: Arc::new(Mutex::new(SharedIo::new())),
            carrier: Carrier::Udp(AbortOnDrop::new(tokio::spawn(async { Ok(()) }))),
            pump_handle: AbortOnDrop::new(tokio::spawn(async { Ok(()) })),
            write_pump_handle: AbortOnDrop::new(tokio::spawn(async { Ok(()) })),
            #[cfg(feature = "ice")]
            ice_agent: None,
        }
    }
}

impl From<crate::stream_tunnel::StreamTunnel> for UdpTransport {
    /// Drives a tunnel over a byte stream through the same interface as one over RDP-UDP.
    ///
    /// The stream under the tunnel has its own driver, so the transport has no RDP-UDP driver: it is alive while its
    /// read pump runs, and [`shutdown`](Self::shutdown) stops the read pump instead of waiting for the stream to end
    /// (see [Lifecycle](Self#lifecycle)).
    fn from(tunnel: crate::stream_tunnel::StreamTunnel) -> Self {
        let (data_rx, data_tx, pump_handle, write_pump_handle) = tunnel.into_parts();
        Self {
            data_rx,
            data_tx,
            shared: Arc::new(Mutex::new(SharedIo::new())),
            carrier: Carrier::Stream,
            pump_handle,
            write_pump_handle,
            #[cfg(feature = "ice")]
            ice_agent: None,
        }
    }
}

impl core::fmt::Debug for UdpTransport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut debug = f.debug_struct("UdpTransport");
        match &self.carrier {
            Carrier::Udp(driver) => debug
                .field("carrier", &"udp")
                .field("driver_alive", &!driver.is_finished()),
            Carrier::Stream => debug.field("carrier", &"stream"),
        };
        debug
            .field("pump_alive", &!self.pump_handle.is_finished())
            .field("write_pump_alive", &!self.write_pump_handle.is_finished())
            .finish()
    }
}

/// Turn a driver task's join result into the transport error to report when
/// the driver ends before signaling `Event::Connected`, shared between
/// `connect_udp` and `accept_udp_inner`.
fn driver_exit_during_handshake(
    context: &'static str,
    join_result: Result<Result<(), DriverError>, tokio::task::JoinError>,
) -> UdpTransportError {
    let error = match join_result {
        Ok(Ok(())) => UdpTransportError::handshake(context, DriverError::connection_closed(context)),
        Ok(Err(error)) => UdpTransportError::handshake(context, error),
        Err(_) => UdpTransportError::driver_panic(context),
    };
    debug!(%error, "UDP driver exited during the RDP-UDP handshake");
    error
}

// ════════════════════════════════════════════════════════════════════
// connect_udp
// ════════════════════════════════════════════════════════════════════

/// Establish a UDP transport to an RDP server.
///
/// Performs the complete connection sequence:
/// 1. Binds a UDP socket and performs the RDPEUDP2 three-way handshake
/// 2. Performs a TLS handshake over the RDPEUDP2 connection
/// 3. Negotiates the RDPEMT tunnel (CreateRequest/CreateResponse)
/// 4. Spawns background data pump tasks
/// 5. Returns a `UdpTransport` handle for bidirectional data transfer
///
/// # Errors
///
/// Returns `UdpTransportError` if any phase of the connection fails:
/// socket binding, RDPEUDP2 handshake, TLS negotiation, or RDPEMT tunnel
/// rejection.
pub async fn connect_udp(config: UdpTransportConfig) -> Result<UdpTransport, UdpTransportError> {
    // Bind a fresh socket for callers that do not need to gather candidates first.
    // The bind address's family must match server_addr's: an IPv4 socket cannot
    // connect() to an IPv6 destination. Mirrors the TCP listener's family match
    // in ironrdp-server/src/server.rs (RdpServer::run).
    let bind_addr = match config.server_addr {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let socket = UdpSocket::bind(bind_addr).await.map_err(|error| {
        debug!(%error, %bind_addr, "Failed to bind UDP socket");
        UdpTransportError::socket("connect udp", error)
    })?;

    connect_udp_with_socket(config, socket).await
}

/// Establishes a UDP transport using a caller-bound socket.
///
/// Use this after an optional STUN probe on the same socket to preserve its local port for the RDPEUDP2 attempt.
/// The caller selects the peer address (including any address received through its own candidate-signaling mechanism); this function does not perform ICE checks or TURN allocation.
/// The socket's address family must match `config.server_addr`.
///
/// # Errors
///
/// Returns `UdpTransportError` if connecting the socket, the RDPEUDP2 handshake, TLS negotiation, or RDPEMT tunnel negotiation fails.
pub async fn connect_udp_with_socket(
    config: UdpTransportConfig,
    socket: UdpSocket,
) -> Result<UdpTransport, UdpTransportError> {
    let bind_addr = socket
        .local_addr()
        .map_err(|error| UdpTransportError::socket("connect udp", error))?;
    if bind_addr.is_ipv4() != config.server_addr.is_ipv4() {
        let error = std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "UDP socket address family does not match the peer address",
        );
        return Err(UdpTransportError::socket("connect udp", error));
    }

    debug!(peer = %config.server_addr, "Connecting UDP transport");
    socket.connect(config.server_addr).await.map_err(|error| {
        debug!(%error, peer = %config.server_addr, "Failed to connect UDP socket");
        UdpTransportError::socket("connect udp", error)
    })?;

    connect_udp_with_datagram_io(config, socket).await
}

#[cfg_attr(feature = "__test", visibility::make(pub))]
pub(crate) async fn connect_udp_with_datagram_io<S: DatagramIo>(
    config: UdpTransportConfig,
    socket: S,
) -> Result<UdpTransport, UdpTransportError> {
    debug!(
        peer = %config.server_addr,
        local_addr = ?socket.local_addr(),
        "UDP socket bound, starting RDPEUDP2 handshake"
    );

    // Phase 2: Create the sans-I/O connection and shared I/O bridge
    let shared = Arc::new(Mutex::new(SharedIo::new()));
    let connected_notify = Arc::new(Notify::new());

    let mut connection_config = config.connection_config;
    connection_config.cookie_hash = Some(cookie_hash(&config.tunnel_config));

    let conn = RdpeudpConnection::connect(connection_config, Clock::new().now()).map_err(|error| {
        UdpTransportError::handshake("connect UDP", DriverError::rdpeudp("build RDP-UDP connection", error))
    })?;
    let driver = Driver::new(socket, conn, Arc::clone(&shared), Arc::clone(&connected_notify));

    // Spawn the driver task (it immediately sends the SYN packet)
    // Guarded from here on, so the TLS and tunnel steps below abort the driver
    // if they fail rather than detaching it.
    let mut driver_handle = AbortOnDrop::new(tokio::spawn(async move { driver.run().await }));

    // Wait for the RDPEUDP2 handshake to complete (Event::Connected), racing
    // against the driver task exiting early with its real cause and against
    // the configured timeout. Without the driver race, a driver that dies
    // right away (a socket error on the first send, say) still sleeps out
    // the full timeout before this returns, and reports a misleading
    // HandshakeTimeout instead of the actual failure.
    tokio::select! {
        () = connected_notify.notified() => {}
        join_result = driver_handle.handle_mut() => {
            return Err(driver_exit_during_handshake("connect udp", join_result));
        }
        () = tokio::time::sleep(config.handshake_timeout) => {
            debug!(timeout = ?config.handshake_timeout, "RDP-UDP handshake timed out");
            return Err(UdpTransportError::handshake_timeout("connect udp"));
        }
    }

    // The notify and the driver's exit can race each other on the same
    // tick; check once more for a driver that died right as it signaled.
    if let Some(driver) = driver_handle.take_if_finished() {
        return Err(driver_exit_during_handshake("connect udp", driver.await));
    }

    debug!("RDPEUDP2 handshake complete, starting TLS");

    // Run the TLS handshake over the reliable RDP-UDP stream.
    let rdpeudp_stream = RdpeudpStream::new(Arc::clone(&shared));
    let v2_established_at = shared.lock().ok().and_then(|state| state.v2_established_at);
    let tls_stream = tokio::time::timeout(config.tls_timeout, async {
        // A Windows v2 peer needed both ClientHello fragments retransmitted when they followed the ACK by 1.3 ms.
        // Give the peer time to process the ACK, counting any time this task has already spent waiting to run.
        if let Some(ack) = v2_established_at {
            tokio::time::sleep_until(ack + Duration::from_millis(8)).await;
        }
        tls_upgrade(
            rdpeudp_stream,
            &config.server_name,
            config.tls.certificate_validation,
            config.tls.certificate_validation_callback,
            &config.tls.certificate_validation_endpoint,
        )
        .await
    })
    .await
    .map_err(|_| {
        debug!(timeout = ?config.tls_timeout, "TLS handshake timed out");
        UdpTransportError::tls_timeout("connect udp")
    })?
    .map_err(|error| {
        debug!(%error, "TLS handshake failed");
        UdpTransportError::tls("connect udp", error)
    })?;

    debug!("TLS handshake complete, starting RDPEMT tunnel negotiation");

    // Phase 4: RDPEMT tunnel handshake
    //
    // Split the TLS stream so we can read and write concurrently.
    // tokio::io::split gives us independent read/write halves.
    let (mut tls_read, mut tls_write) = tokio::io::split(tls_stream);

    let mut tunnel = tokio::time::timeout(
        config.tunnel_timeout,
        establish_tunnel_split(&mut tls_read, &mut tls_write, config.tunnel_config),
    )
    .await
    .map_err(|_| {
        debug!(timeout = ?config.tunnel_timeout, "RDPEMT tunnel negotiation timed out");
        UdpTransportError::tunnel_timeout("connect udp")
    })?
    .inspect_err(|error| debug!(%error, "RDPEMT tunnel negotiation failed"))?;

    debug!("RDPEMT tunnel established, starting data pump");

    // Phase 5: Set up data channels and spawn the read pump
    let (incoming_tx, incoming_rx) = mpsc::channel::<TunnelMessage>(64);
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<TunnelMessage>(64);
    let reply_tx = outgoing_tx.clone();

    // Read pump: TLS → RDPEMT decode → channel
    let pump_handle = AbortOnDrop::new(tokio::spawn(async move {
        tunnel_data_loop(&mut tls_read, &mut tunnel, &incoming_tx, &reply_tx).await
    }));

    // Write pump: channel → RDPEMT encode → TLS
    let write_pump_handle = AbortOnDrop::new(tokio::spawn(async move {
        write_pump(&mut tls_write, &mut outgoing_rx).await
    }));

    info!(peer = %config.server_addr, "UDP transport established");

    Ok(UdpTransport {
        data_rx: incoming_rx,
        data_tx: outgoing_tx,
        shared,
        carrier: Carrier::Udp(driver_handle),
        pump_handle,
        write_pump_handle,
        #[cfg(feature = "ice")]
        ice_agent: None,
    })
}

/// Establish the RDPEMT tunnel using already-split TLS read/write halves.
pub(crate) async fn establish_tunnel_split<R, W>(
    reader: &mut R,
    writer: &mut W,
    config: TunnelConfig,
) -> Result<ironrdp_rdpemt::RdpemtTunnel, UdpTransportError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut tunnel = ironrdp_rdpemt::RdpemtTunnel::client(config);

    // Send CreateRequest
    if let Some(pdu_bytes) = tunnel.poll_pdu() {
        write_tunnel_pdu(writer, &pdu_bytes).await?;
        debug!(len = pdu_bytes.len(), "Sent tunnel create request");
    }

    // Read CreateResponse. The peer closing before it arrives is a failed
    // handshake, not a legitimate clean shutdown (there is no established
    // tunnel yet for a clean shutdown to end).
    let response = read_tunnel_pdu(reader).await?.ok_or_else(|| {
        UdpTransportError::tls(
            "establish tunnel split",
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed before tunnel response",
            ),
        )
    })?;
    tunnel
        .handle_pdu(&response)
        .map_err(|error| UdpTransportError::rdpemt("establish tunnel split", error))?;

    match tunnel.poll_event() {
        Some(ironrdp_rdpemt::TunnelEvent::Established) => Ok(tunnel),
        Some(ironrdp_rdpemt::TunnelEvent::Failed { hr_response }) => Err(UdpTransportError::tunnel_rejected(
            "establish tunnel split",
            hr_response,
        )),
        _ => Err(UdpTransportError::rdpemt(
            "establish tunnel split",
            ironrdp_rdpemt::RdpemtError::invalid_state("establish tunnel split"),
        )),
    }
}

// ════════════════════════════════════════════════════════════════════
// accept_udp (server side)
// ════════════════════════════════════════════════════════════════════

/// Accept a UDP transport connection from a client.
///
/// Performs the server-side connection sequence:
/// 1. Receives the initial SYN datagram from the pre-bound socket
/// 2. Performs the RDPEUDP2 handshake (SYN+ACK → ACK)
/// 3. Performs a TLS server-side handshake
/// 4. Handles the RDPEMT tunnel negotiation (CreateRequest → CreateResponse)
/// 5. Spawns background data pump tasks
/// 6. Returns a `UdpTransport` handle for bidirectional data transfer
///
/// The caller must provide a pre-bound `UdpSocket`. After the first
/// datagram is received, the socket is `connect()`ed to the client's
/// address so all subsequent I/O is scoped to that peer.
///
/// # Errors
///
/// Returns `UdpTransportError` if any phase of the accept fails.
pub async fn accept_udp(socket: UdpSocket, config: UdpAcceptConfig) -> Result<UdpTransport, UdpTransportError> {
    // Wrap the entire accept sequence in a timeout
    let config_timeout = config.accept_timeout;
    tokio::time::timeout(config.accept_timeout, accept_udp_inner(socket, config))
        .await
        .map_err(|_| {
            debug!(timeout = ?config_timeout, "UDP accept timed out");
            UdpTransportError::handshake_timeout("accept udp")
        })?
}

async fn accept_udp_inner(socket: UdpSocket, config: UdpAcceptConfig) -> Result<UdpTransport, UdpTransportError> {
    // Phase 1: Receive the initial SYN datagram and learn the client address
    let mut recv_buf = vec![0u8; 9000];
    debug!(local_addr = ?socket.local_addr().ok(), "Waiting for the initial UDP datagram");

    let (n, client_addr) = socket.recv_from(&mut recv_buf).await.map_err(|error| {
        debug!(%error, "Failed to receive the initial UDP datagram");
        UdpTransportError::socket("accept udp inner", error)
    })?;

    debug!(peer = %client_addr, len = n, "Received initial datagram, decoding SYN");

    // Connect the socket to the client so the driver can use send/recv
    socket.connect(client_addr).await.map_err(|error| {
        debug!(%error, peer = %client_addr, "Failed to connect UDP socket");
        UdpTransportError::socket("accept udp inner", error)
    })?;

    accept_udp_after_initial_datagram(socket, config, recv_buf[..n].to_vec(), client_addr).await
}

#[cfg(feature = "ice")]
pub(crate) async fn accept_udp_with_datagram_io<S: DatagramIo>(
    socket: S,
    config: UdpAcceptConfig,
) -> Result<UdpTransport, UdpTransportError> {
    let client_addr = socket.peer_addr().ok_or_else(|| {
        UdpTransportError::socket(
            "accept udp with datagram I/O",
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "datagram transport has no selected peer",
            ),
        )
    })?;
    let mut recv_buf = vec![0u8; 9000];
    let n = socket.recv(&mut recv_buf).await.map_err(|error| {
        debug!(%error, peer = %client_addr, "Failed to receive the initial datagram");
        UdpTransportError::socket("accept udp with datagram I/O", error)
    })?;

    accept_udp_after_initial_datagram(socket, config, recv_buf[..n].to_vec(), client_addr).await
}

async fn accept_udp_after_initial_datagram<S: DatagramIo>(
    socket: S,
    config: UdpAcceptConfig,
    initial_datagram: Vec<u8>,
    client_addr: SocketAddr,
) -> Result<UdpTransport, UdpTransportError> {
    // Phase 2: Decode the V1 SYN datagram and create a server-side connection
    let syn_datagram: V1Datagram = ironrdp_core::decode(&initial_datagram).map_err(|error| {
        warn!(
            %error,
            peer = %client_addr,
            len = initial_datagram.len(),
            "Failed to decode initial SYN datagram"
        );
        UdpTransportError::handshake(
            "accept UDP",
            DriverError::rdpeudp(
                "decode SYN datagram",
                ironrdp_rdpeudp::RdpeudpError::invalid_packet("decode SYN datagram", "SYN datagram did not decode"),
            ),
        )
    })?;

    let mut connection_config = config.connection_config;
    connection_config.cookie_hash = Some(cookie_hash(&config.tunnel_config));

    let conn = RdpeudpConnection::accept(connection_config, &syn_datagram, Clock::new().now()).map_err(|error| {
        warn!(%error, peer = %client_addr, "Rejected initial SYN datagram");
        UdpTransportError::handshake("accept UDP", DriverError::rdpeudp("accept RDP-UDP connection", error))
    })?;

    // Phase 3: Start the driver (it picks up the SYN+ACK from poll_transmit)
    let shared = Arc::new(Mutex::new(SharedIo::new()));
    let connected_notify = Arc::new(Notify::new());

    let driver = Driver::new(socket, conn, Arc::clone(&shared), Arc::clone(&connected_notify));
    // Guarded from here on, so the TLS and tunnel steps below abort the driver
    // if they fail rather than detaching it.
    let mut driver_handle = AbortOnDrop::new(tokio::spawn(async move { driver.run().await }));

    // Wait for the RDPEUDP2 handshake to complete (ACK received), racing
    // against the driver task exiting early with its real cause. Without
    // this race, a driver that dies here blocks on a Notify that will never
    // fire: nothing bounds this wait on its own, so the caller only finds
    // out once the outer accept_timeout cancels the whole accept_udp call,
    // and even then gets a generic HandshakeTimeout instead of the actual
    // failure.
    tokio::select! {
        () = connected_notify.notified() => {}
        join_result = driver_handle.handle_mut() => {
            return Err(driver_exit_during_handshake("accept udp inner", join_result));
        }
    }

    // The notify and the driver's exit can race each other on the same
    // tick; check once more for a driver that died right as it signaled.
    if let Some(driver) = driver_handle.take_if_finished() {
        return Err(driver_exit_during_handshake("accept udp inner", driver.await));
    }

    debug!("RDPEUDP2 server handshake complete, starting TLS accept");

    // Phase 4: TLS server-side handshake
    let rdpeudp_stream = RdpeudpStream::new(Arc::clone(&shared));
    let tls_stream = tls_accept(rdpeudp_stream, config.tls_config).await.map_err(|error| {
        debug!(%error, "TLS accept failed");
        UdpTransportError::tls("accept udp inner", error)
    })?;

    debug!("TLS accept complete, starting RDPEMT tunnel negotiation");

    // Phase 5: RDPEMT server-side tunnel handshake
    let (mut tls_read, mut tls_write) = tokio::io::split(tls_stream);

    let mut tunnel = establish_tunnel_server_split(&mut tls_read, &mut tls_write, config.tunnel_config)
        .await
        .inspect_err(|error| debug!(%error, "RDPEMT tunnel negotiation failed"))?;

    debug!("RDPEMT server tunnel established, starting data pump");

    // Phase 6: Set up data channels and spawn pumps (identical to client side)
    let (incoming_tx, incoming_rx) = mpsc::channel::<TunnelMessage>(64);
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<TunnelMessage>(64);
    let reply_tx = outgoing_tx.clone();

    let pump_handle = AbortOnDrop::new(tokio::spawn(async move {
        tunnel_data_loop(&mut tls_read, &mut tunnel, &incoming_tx, &reply_tx).await
    }));

    // Write pump: channel → RDPEMT encode → TLS
    let write_pump_handle = AbortOnDrop::new(tokio::spawn(async move {
        write_pump(&mut tls_write, &mut outgoing_rx).await
    }));

    info!(peer = %client_addr, "UDP transport accepted");

    Ok(UdpTransport {
        data_rx: incoming_rx,
        data_tx: outgoing_tx,
        shared,
        carrier: Carrier::Udp(driver_handle),
        pump_handle,
        write_pump_handle,
        #[cfg(feature = "ice")]
        ice_agent: None,
    })
}

/// Server-side RDPEMT tunnel establishment.
///
/// Mirrors `establish_tunnel_split` but uses `RdpemtTunnel::server()`:
/// reads the client's CreateRequest, validates it, sends CreateResponse.
pub(crate) async fn establish_tunnel_server_split<R, W>(
    reader: &mut R,
    writer: &mut W,
    config: TunnelConfig,
) -> Result<ironrdp_rdpemt::RdpemtTunnel, UdpTransportError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut tunnel = ironrdp_rdpemt::RdpemtTunnel::server(config);

    // Read CreateRequest from client. A close before it arrives is a failed
    // handshake, not a legitimate clean shutdown.
    let request = read_tunnel_pdu(reader).await?.ok_or_else(|| {
        UdpTransportError::tls(
            "establish tunnel server split",
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed before tunnel request",
            ),
        )
    })?;
    tunnel
        .handle_pdu(&request)
        .map_err(|error| UdpTransportError::rdpemt("establish tunnel server split", error))?;

    // Send CreateResponse
    if let Some(pdu_bytes) = tunnel.poll_pdu() {
        write_tunnel_pdu(writer, &pdu_bytes).await?;
        debug!(len = pdu_bytes.len(), "Sent tunnel create response");
    }

    match tunnel.poll_event() {
        Some(ironrdp_rdpemt::TunnelEvent::Established) => Ok(tunnel),
        Some(ironrdp_rdpemt::TunnelEvent::Failed { hr_response }) => Err(UdpTransportError::tunnel_rejected(
            "establish tunnel server split",
            hr_response,
        )),
        _ => Err(UdpTransportError::rdpemt(
            "establish tunnel server side",
            ironrdp_rdpemt::RdpemtError::invalid_state("establish tunnel server side"),
        )),
    }
}

/// Write pump: drains outgoing channel → RDPEMT encode → TLS write.
///
/// Shared by both `connect_udp` and `accept_udp`. Returns the first failure
/// encountered rather than only logging it, so `shutdown()` can surface it
/// to the caller instead of the pump silently going quiet.
pub(crate) async fn write_pump<W>(
    tls_write: &mut W,
    outgoing_rx: &mut mpsc::Receiver<TunnelMessage>,
) -> Result<(), UdpTransportError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    while let Some(message) = outgoing_rx.recv().await {
        let len = message.data.len();
        let sub_headers = message.sub_headers.len();
        let pdu = ironrdp_rdpemt::TunnelData {
            sub_headers: message.sub_headers,
            higher_layer_data: message.data,
        };
        let encoded = ironrdp_core::encode_vec(&pdu)
            .map_err(|error| UdpTransportError::rdpemt("write pump", ironrdp_rdpemt::RdpemtError::encode(error)))?;
        tls_write.write_all(&encoded).await.map_err(|error| {
            debug!(%error, "Write pump failed to write tunnel data");
            UdpTransportError::tls("write pump", error)
        })?;
        tls_write.flush().await.map_err(|error| {
            debug!(%error, "Write pump failed to flush tunnel data");
            UdpTransportError::tls("write pump", error)
        })?;
        trace!(len, sub_headers, encoded_len = encoded.len(), "Sent tunnel data");
    }
    debug!("Write pump stopped, send channel closed");
    Ok(())
}

/// The value a version 3 SYN binds itself to: the SHA-256 of the
/// `securityCookie` the server sent in the Initiate Multitransport Request
/// PDU ([MS-RDPEUDP] 2.2.2.9).
///
/// Derived here rather than asked of the caller, so the hash in the handshake
/// is always over the same cookie the RDPEMT tunnel will present a moment
/// later. The sans-I/O crate takes the finished hash and stays free of any
/// cryptographic dependency.
fn cookie_hash(tunnel_config: &TunnelConfig) -> [u8; 32] {
    Sha256::digest(tunnel_config.security_cookie).into()
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    // oracle: mutant connect_udp_with_socket allows mismatched socket and peer address families
    #[tokio::test]
    async fn connect_with_socket_rejects_a_peer_with_another_address_family() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind IPv4 socket");
        let peer = "[::1]:3389".parse().expect("valid IPv6 socket address");
        let config = UdpTransportConfig::new(
            peer,
            "localhost".into(),
            TunnelConfig {
                request_id: 1,
                security_cookie: [0; 16],
            },
        );

        let error = match connect_udp_with_socket(config, socket).await {
            Err(error) => error,
            Ok(_) => panic!("address family mismatch must fail before connecting"),
        };

        assert!(matches!(error.kind(), UdpTransportErrorKind::Socket(_)));
    }

    /// Dropping the guard stops the task rather than detaching it.
    ///
    /// A bare `JoinHandle` detaches on drop, so every early return between
    /// spawning the driver and returning a `UdpTransport` used to leave it
    /// running with the socket, the timers and the keep-alives.
    #[tokio::test]
    async fn the_guard_aborts_a_task_it_still_owns() {
        static STILL_RUNNING: AtomicBool = AtomicBool::new(false);
        STILL_RUNNING.store(false, Ordering::SeqCst);

        let guard = AbortOnDrop::new(tokio::spawn(async {
            loop {
                STILL_RUNNING.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }));

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(STILL_RUNNING.load(Ordering::SeqCst), "the task should have started");

        drop(guard);
        tokio::time::sleep(Duration::from_millis(20)).await;

        STILL_RUNNING.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(
            !STILL_RUNNING.load(Ordering::SeqCst),
            "the task outlived the guard that owned it"
        );
    }

    /// Taking the handle back disarms the guard, so a task that is about to be
    /// awaited is not killed underneath the caller.
    #[tokio::test]
    async fn taking_the_handle_back_disarms_the_guard() {
        let mut guard = AbortOnDrop::new(tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            7u8
        }));

        let handle = guard.take().expect("the handle is still there");
        drop(guard);

        assert_eq!(handle.await.expect("the task should not have been aborted"), 7);
    }

    /// Dropping a `UdpTransport` stops its background tasks. Without this the
    /// driver keeps the socket open and keeps answering keep-alives for the
    /// life of the process.
    #[tokio::test]
    async fn dropping_the_transport_stops_its_tasks() {
        static DRIVER_RUNNING: AtomicBool = AtomicBool::new(false);
        DRIVER_RUNNING.store(false, Ordering::SeqCst);

        let (_incoming_tx, incoming_rx) = mpsc::channel::<TunnelMessage>(4);
        let (outgoing_tx, _outgoing_rx) = mpsc::channel::<TunnelMessage>(4);

        let transport = UdpTransport {
            data_rx: incoming_rx,
            data_tx: outgoing_tx,
            shared: Arc::new(Mutex::new(SharedIo::new())),
            carrier: Carrier::Udp(AbortOnDrop::new(tokio::spawn(async {
                loop {
                    DRIVER_RUNNING.store(true, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }))),
            pump_handle: AbortOnDrop::new(tokio::spawn(async { Ok(()) })),
            write_pump_handle: AbortOnDrop::new(tokio::spawn(async { Ok(()) })),
            #[cfg(feature = "ice")]
            ice_agent: None,
        };

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(DRIVER_RUNNING.load(Ordering::SeqCst));

        drop(transport);
        tokio::time::sleep(Duration::from_millis(20)).await;

        DRIVER_RUNNING.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(
            !DRIVER_RUNNING.load(Ordering::SeqCst),
            "the driver outlived the transport that owned it"
        );
    }

    /// `driver_exit_during_handshake` reports the driver's actual error, not
    /// a generic outcome, for a task that returned a real `DriverError`.
    #[test]
    fn driver_exit_during_handshake_reports_the_real_driver_error() {
        let driver_error = DriverError::socket(
            "test",
            std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused"),
        );
        let error = driver_exit_during_handshake("test", Ok(Err(driver_error)));

        assert!(
            matches!(error.kind(), UdpTransportErrorKind::Handshake(_)),
            "got {error:?}, expected a Handshake error carrying the driver's own cause"
        );
    }

    /// A driver task that exits `Ok(())` before signaling `Connected` (the
    /// peer closed, or the idle timeout fired) is still a handshake failure,
    /// not a silent success.
    #[test]
    fn driver_exit_during_handshake_treats_a_clean_exit_as_a_failure() {
        let error = driver_exit_during_handshake("test", Ok(Ok(())));

        assert!(
            matches!(error.kind(), UdpTransportErrorKind::Handshake(_)),
            "got {error:?}, expected a Handshake error for an unexpectedly-clean driver exit"
        );
    }

    /// A driver task that panics is reported as `DriverPanic`, not folded
    /// into the same bucket as a reported error.
    #[tokio::test]
    async fn driver_exit_during_handshake_reports_a_panic_distinctly() {
        let join_result = tokio::spawn(async { panic!("simulated driver panic") }).await;
        assert!(join_result.is_err(), "the spawned task was supposed to panic");

        let error = driver_exit_during_handshake("test", join_result);

        assert!(
            matches!(error.kind(), UdpTransportErrorKind::DriverPanic),
            "got {error:?}, expected DriverPanic"
        );
    }

    /// This is the actual defect: before racing the driver task's own
    /// completion alongside the handshake notification, a driver that died
    /// immediately was only discovered after the full (much longer) timeout
    /// elapsed, and by then the real cause had already been discarded in
    /// favor of a generic `HandshakeTimeout`. Reproduces the same
    /// `select!` shape `connect_udp` and `accept_udp_inner` use, with a
    /// synthetic driver task standing in for a real one.
    #[tokio::test]
    async fn a_driver_that_dies_immediately_is_detected_without_waiting_for_the_timeout() {
        let mut driver_handle = AbortOnDrop::new(tokio::spawn(async {
            // Yield once so this genuinely races the other branches instead
            // of winning by already being complete before the select! polls.
            tokio::task::yield_now().await;
            Err(DriverError::socket(
                "test",
                std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused"),
            ))
        }));
        let never_notified = Notify::new();

        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = never_notified.notified() => unreachable!("nothing ever notifies this"),
                join_result = driver_handle.handle_mut() => driver_exit_during_handshake("test", join_result),
                // Stands in for connect_udp's real handshake_timeout / the
                // outer accept_timeout: long enough that the outer 5-second
                // timeout below only wins if the driver branch is never
                // reached at all, which would itself be a test bug, not a
                // pass.
                () = tokio::time::sleep(Duration::from_secs(60)) => {
                    panic!("fell through to the timeout branch instead of detecting the driver's own exit")
                }
            }
        })
        .await
        .expect("the driver branch should resolve almost immediately, well inside 5 seconds");

        assert!(
            matches!(outcome.kind(), UdpTransportErrorKind::Handshake(_)),
            "got {outcome:?}, expected the driver's real error to surface"
        );
    }

    /// A message's sub-headers go into the Tunnel Data PDU beside its data.
    #[tokio::test]
    async fn the_write_pump_encodes_sub_headers() {
        use ironrdp_rdpemt::{SubHeaderType, TunnelData, TunnelSubHeader};
        use tokio::io::AsyncReadExt as _;

        let sub_header = TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectRequest,
            // A Bandwidth Measure Start: sequenceNumber 7, requestType 0x0014. The
            // sub-header's own two bytes are its headerLength and headerTypeId.
            data: vec![0x07, 0x00, 0x14, 0x00],
        };
        let (tx, mut rx) = mpsc::channel(4);
        tx.send(TunnelMessage {
            sub_headers: vec![sub_header.clone()],
            data: vec![0xaa, 0xbb],
        })
        .await
        .expect("queue message");
        drop(tx);

        let (mut writer, mut reader) = tokio::io::duplex(1024);
        write_pump(&mut writer, &mut rx).await.expect("pump drains");
        drop(writer);

        let mut wire = Vec::new();
        reader.read_to_end(&mut wire).await.expect("read back");
        let pdu: TunnelData = ironrdp_core::decode(&wire).expect("decode");
        assert_eq!(pdu.sub_headers, vec![sub_header]);
        assert_eq!(pdu.higher_layer_data, vec![0xaa, 0xbb]);
    }

    /// `recv` keeps its old shape and drops sub-headers; `recv_message` keeps them.
    #[tokio::test]
    async fn recv_message_keeps_what_recv_drops() {
        use ironrdp_rdpemt::{SubHeaderType, TunnelSubHeader};

        let (incoming_tx, incoming_rx) = mpsc::channel(4);
        let (outgoing_tx, _outgoing_rx) = mpsc::channel(4);
        let mut transport = UdpTransport::from_channels(incoming_rx, outgoing_tx);
        let message = TunnelMessage {
            sub_headers: vec![TunnelSubHeader {
                sub_header_type: SubHeaderType::AutoDetectResponse,
                data: vec![0x01],
            }],
            data: vec![0x02],
        };

        incoming_tx.send(message.clone()).await.expect("queue");
        incoming_tx.send(message.clone()).await.expect("queue");

        assert_eq!(transport.recv().await, Some(vec![0x02]));
        assert_eq!(transport.recv_message().await, Some(message));
    }

    /// Sub-headers that would overflow `HeaderLength` are refused at the
    /// call, not left to fail the write pump; the largest that fit go out. The
    /// boundary is also checked against the real `TunnelData` encoder, so the
    /// precheck cannot drift from the bound the write pump enforces.
    #[tokio::test]
    async fn send_message_refuses_sub_headers_the_header_cannot_hold() {
        use ironrdp_rdpemt::{SubHeaderType, TunnelData, TunnelSubHeader};

        let (_incoming_tx, incoming_rx) = mpsc::channel(4);
        let (outgoing_tx, mut outgoing_rx) = mpsc::channel(4);
        let transport = UdpTransport::from_channels(incoming_rx, outgoing_tx);
        let message = |data_len| TunnelMessage {
            sub_headers: vec![TunnelSubHeader {
                sub_header_type: SubHeaderType::AutoDetectRequest,
                data: vec![0; data_len],
            }],
            data: Vec::new(),
        };

        // 4 (tunnel header) + 2 (sub-header header) + 249 = 255.
        transport.send_message(message(249)).await.expect("fits");
        let error = transport.send_message(message(250)).await.expect_err("one byte over");
        assert!(matches!(
            error.kind(),
            UdpTransportErrorKind::SubHeadersTooLarge { len: 252 }
        ));

        assert_eq!(outgoing_rx.recv().await, Some(message(249)));
        assert!(outgoing_rx.try_recv().is_err(), "the refused message was not queued");

        let encode = |message: TunnelMessage| {
            ironrdp_core::encode_vec(&TunnelData {
                sub_headers: message.sub_headers,
                higher_layer_data: message.data,
            })
        };
        assert!(
            encode(message(249)).is_ok(),
            "the encoder accepts what the precheck accepts"
        );
        assert!(
            encode(message(250)).is_err(),
            "the encoder refuses what the precheck refuses"
        );
    }
}
