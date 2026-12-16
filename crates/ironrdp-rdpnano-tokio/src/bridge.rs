//! Tokio driver of the UDP side of the TCP/UDP channel bridge.
//!
//! [`connect_bridge`] and [`accept_bridge`] run the MTU prober, then DTLS when configured, then return a
//! [`BridgeStream`] carrying an ordered byte stream over the URCP rate controller.
//! Every datagram is an RTP packet with sequence number and timestamp 0, whose payload type tells the layers apart.

use core::fmt;
use core::net::SocketAddr;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::io;
use std::sync::{Arc, OnceLock};

#[cfg(feature = "dtls")]
use dimpl::{Config, Dtls, DtlsCertificate, Output};
use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpnano::PayloadType;
#[cfg(feature = "dtls")]
use ironrdp_rdpnano::bridge::DTLS_HANDSHAKE_PAYLOAD_TYPE;
use ironrdp_rdpnano::bridge::{
    BridgeCloseReason, BridgeConfig, BridgeConnection, BridgeEvent, BridgePacket, BridgeRole,
};
use ironrdp_rdpnano::rtp::{self, RtpHeader, RtpPacket};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream, ReadBuf, WriteHalf};
use tokio::net::UdpSocket;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant};
use tracing::{debug, trace};

use crate::driver::{AbortOnDrop, PendingOutput};

/// Largest datagram read from the socket.
const MAX_DATAGRAM: usize = 2048;

/// Bytes buffered between the stream and its reader or writer.
const STREAM_BUFFER: usize = 256 * 1024;

/// Largest amount of stream bytes read from the local side at once.
const LOCAL_READ: usize = 16 * 1024;

/// Bytes the driver holds in either direction before it stops taking more: written bytes waiting for room in the send
/// window, and received bytes waiting for the local reader; IronRDP's choice.
const MAX_HELD: usize = 256 * 1024;

/// DTLS overhead budgeted per secure payload: record header, explicit nonce and authentication tag.
#[cfg(feature = "dtls")]
const DTLS_OVERHEAD: usize = 13 + 8 + 16;

/// Datagram socket the bridge runs on.
pub trait BridgeDatagrams: Send + Sync + 'static {
    /// Sends one datagram to the peer.
    fn send<'a>(&'a self, datagram: &'a [u8]) -> impl Future<Output = io::Result<()>> + Send + 'a;
    /// Receives one datagram from the peer.
    fn recv<'a>(&'a self, buffer: &'a mut [u8]) -> impl Future<Output = io::Result<usize>> + Send + 'a;
}

/// A UDP socket talking to one peer; a socket without a known peer adopts the source of the first datagram.
#[derive(Debug)]
pub struct UdpPeer {
    socket: UdpSocket,
    peer: OnceLock<SocketAddr>,
}

impl UdpPeer {
    /// Talks to `peer`.
    pub fn connected(socket: UdpSocket, peer: SocketAddr) -> Self {
        Self {
            socket,
            peer: OnceLock::from(peer),
        }
    }

    /// Waits for a peer.
    pub fn listening(socket: UdpSocket) -> Self {
        Self {
            socket,
            peer: OnceLock::new(),
        }
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }
}

impl BridgeDatagrams for UdpPeer {
    async fn send<'a>(&'a self, datagram: &'a [u8]) -> io::Result<()> {
        let peer = self
            .peer
            .get()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no bridge peer yet"))?;
        self.socket.send_to(datagram, peer).await.map(|_| ())
    }

    async fn recv<'a>(&'a self, buffer: &'a mut [u8]) -> io::Result<usize> {
        loop {
            let (length, from) = match self.socket.recv_from(buffer).await {
                Ok(received) => received,
                // Windows reports an ICMP port unreachable for an earlier datagram as a reset.
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => continue,
                Err(error) => return Err(error),
            };
            let peer = self.peer.get_or_init(|| from);
            if *peer == from {
                return Ok(length);
            }
            trace!(%from, "Dropping a datagram from another peer");
        }
    }
}

/// DTLS identity: a DER certificate and its DER private key (PKCS#8 or SEC1) on curve P-256 or P-384.
#[cfg(feature = "dtls")]
#[derive(Clone)]
pub struct BridgeIdentity {
    pub certificate_der: Vec<u8>,
    pub private_key_der: Vec<u8>,
}

#[cfg(feature = "dtls")]
impl fmt::Debug for BridgeIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeIdentity").finish_non_exhaustive()
    }
}

/// DTLS settings of a bridge (`Bridge.EnableDTLSOverUDP`); the `dtls` feature adds the DTLS roles.
#[derive(Debug, Clone)]
pub enum BridgeDtls {
    /// No DTLS.
    Disabled,
    /// DTLS client; the server's certificate must equal `pinned_server_certificate` byte for byte, as the Windows App
    /// client compares it with the certificate of the bridge's TCP/TLS connection.
    #[cfg(feature = "dtls")]
    Client {
        identity: BridgeIdentity,
        pinned_server_certificate: Vec<u8>,
    },
    /// DTLS server presenting `identity`.
    #[cfg(feature = "dtls")]
    Server { identity: BridgeIdentity },
}

/// Options of a bridge connection.
#[derive(Debug, Clone)]
pub struct BridgeOptions {
    /// Connection ID agreed on the bridge's TCP connection; a server adopts the one of the first datagram.
    pub connection_id: u16,
    pub dtls: BridgeDtls,
    /// Size of the first probe.
    pub first_probe_size: u16,
    /// Budget of the prober and the DTLS handshake.
    pub open_timeout: Duration,
}

impl BridgeOptions {
    pub fn new(connection_id: u16, dtls: BridgeDtls) -> Self {
        Self {
            connection_id,
            dtls,
            first_probe_size: 1200,
            open_timeout: Duration::from_secs(10),
        }
    }
}

/// An open bridge, read and written as an ordered byte stream.
///
/// Dropping or shutting the stream down closes the bridge once the written bytes are acknowledged.
pub struct BridgeStream {
    stream: DuplexStream,
    mtu: u16,
    driver: JoinHandle<()>,
}

impl fmt::Debug for BridgeStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeStream")
            .field("mtu", &self.mtu)
            .finish_non_exhaustive()
    }
}

impl BridgeStream {
    /// MTU the peer reported through the prober.
    pub fn mtu(&self) -> u16 {
        self.mtu
    }

    /// Whether the task driving the bridge has stopped.
    pub fn is_finished(&self) -> bool {
        self.driver.is_finished()
    }
}

impl AsyncRead for BridgeStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for BridgeStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Opens the client side of a bridge.
pub async fn connect_bridge<D: BridgeDatagrams>(datagrams: D, options: BridgeOptions) -> io::Result<BridgeStream> {
    #[cfg(feature = "dtls")]
    if matches!(options.dtls, BridgeDtls::Server { .. }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a client needs client DTLS settings",
        ));
    }
    open(datagrams, options, BridgeRole::Client).await
}

/// Opens the server side of a bridge once a client probes it.
pub async fn accept_bridge<D: BridgeDatagrams>(datagrams: D, options: BridgeOptions) -> io::Result<BridgeStream> {
    #[cfg(feature = "dtls")]
    if matches!(options.dtls, BridgeDtls::Client { .. }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a server needs server DTLS settings",
        ));
    }
    open(datagrams, options, BridgeRole::Server).await
}

async fn open<D: BridgeDatagrams>(datagrams: D, options: BridgeOptions, role: BridgeRole) -> io::Result<BridgeStream> {
    let epoch = Instant::now();
    let mut config = BridgeConfig::new(role, options.connection_id);
    config.first_probe_size = options.first_probe_size;
    #[cfg(feature = "dtls")]
    if !matches!(options.dtls, BridgeDtls::Disabled) {
        config.secure_overhead = DTLS_OVERHEAD;
    }
    let mut bridge = BridgeConnection::new(config, 0);
    bridge.start(0);

    let (stream, local) = tokio::io::duplex(STREAM_BUFFER);
    let (opened_tx, opened_rx) = oneshot::channel();
    let driver = Driver {
        datagrams: Arc::new(datagrams),
        bridge,
        learn_connection_id: role == BridgeRole::Server,
        dtls_settings: options.dtls,
        #[cfg(feature = "dtls")]
        dtls: None,
        epoch,
        opened: Some(opened_tx),
        #[cfg(feature = "dtls")]
        dtls_timeout: None,
        #[cfg(feature = "dtls")]
        pending_records: Vec::new(),
        #[cfg(feature = "dtls")]
        out: vec![0; MAX_DATAGRAM],
    };
    // Aborted on every way out but success, including this future being dropped.
    let task = AbortOnDrop::new(tokio::spawn(async move {
        if let Err(error) = driver.run(local).await {
            debug!(%error, "Bridge stopped");
        }
    }));

    let opened = tokio::time::timeout(options.open_timeout, opened_rx).await;
    match opened {
        Ok(Ok(Ok(mtu))) => Ok(BridgeStream {
            stream,
            mtu,
            driver: task.into_inner(),
        }),
        Ok(Ok(Err(error))) => Err(error),
        Ok(Err(_)) => Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "bridge stopped while opening",
        )),
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "bridge did not open in time")),
    }
}

enum Wake {
    Datagram(usize),
    Local(usize),
    Delivered(io::Result<usize>),
    Timer,
}

struct Driver<D> {
    datagrams: Arc<D>,
    bridge: BridgeConnection,
    learn_connection_id: bool,
    dtls_settings: BridgeDtls,
    #[cfg(feature = "dtls")]
    dtls: Option<Dtls>,
    epoch: Instant,
    opened: Option<oneshot::Sender<io::Result<u16>>>,
    #[cfg(feature = "dtls")]
    dtls_timeout: Option<std::time::Instant>,
    #[cfg(feature = "dtls")]
    pending_records: Vec<(PayloadType, Vec<u8>)>,
    #[cfg(feature = "dtls")]
    out: Vec<u8>,
}

impl<D: BridgeDatagrams> Driver<D> {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    async fn run(mut self, local: DuplexStream) -> io::Result<()> {
        let mut datagram = vec![0; MAX_DATAGRAM];
        let mut chunk = vec![0; LOCAL_READ];
        let mut local_open = true;
        let (mut local_reader, mut local_writer) = tokio::io::split(local);
        let mut received = PendingOutput::default();
        loop {
            self.flush().await?;
            if self.handle_events(&mut received, &mut local_writer).await? {
                return Ok(());
            }
            if !local_open && self.bridge.is_flushed() {
                self.bridge.close();
                self.flush().await?;
                return Ok(());
            }

            let deadline = self.next_deadline();
            // Each side waits while the other holds too much: a full send window pauses the local writer, and a
            // local reader that falls behind pauses the socket.
            let read_local = local_open && self.bridge.is_open() && self.bridge.queued_bytes() < MAX_HELD;
            let read_datagrams = received.len() < MAX_HELD;
            let datagrams = Arc::clone(&self.datagrams);
            let wake = tokio::select! {
                read = datagrams.recv(&mut datagram), if read_datagrams => Wake::Datagram(read?),
                read = local_reader.read(&mut chunk), if read_local => Wake::Local(read?),
                written = local_writer.write(received.front()), if !received.is_empty() => Wake::Delivered(written),
                () = sleep_until_opt(deadline) => Wake::Timer,
            };
            let now = self.now_ms();
            match wake {
                Wake::Datagram(length) => self.handle_datagram(now, &datagram[..length])?,
                Wake::Local(0) => local_open = false,
                Wake::Local(length) => self.bridge.write(&chunk[..length]).map_err(io::Error::other)?,
                Wake::Delivered(written) => received.delivered(written)?,
                Wake::Timer => {
                    self.bridge.handle_timeout(now).map_err(io::Error::other)?;
                    #[cfg(feature = "dtls")]
                    if let Some(dtls) = &mut self.dtls
                        && self.dtls_timeout.is_some_and(|at| at <= std::time::Instant::now())
                    {
                        dtls.handle_timeout(std::time::Instant::now()).map_err(dtls_error)?;
                        self.dtls_timeout = None;
                    }
                }
            }
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let bridge = self
            .bridge
            .poll_timeout()
            .map(|at| self.epoch + Duration::from_millis(at));
        #[cfg(feature = "dtls")]
        let bridge = match (bridge, self.dtls_timeout.map(Instant::from_std)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        bridge
    }

    /// Returns whether the bridge closed.
    async fn handle_events(
        &mut self,
        received: &mut PendingOutput,
        local: &mut WriteHalf<DuplexStream>,
    ) -> io::Result<bool> {
        while let Some(event) = self.bridge.poll_event() {
            match event {
                BridgeEvent::Probed { mtu } => {
                    debug!(mtu, "Bridge prober completed");
                    self.start_security()?;
                    self.flush().await?;
                }
                BridgeEvent::Opened => {
                    if let Some(opened) = self.opened.take() {
                        let _ = opened.send(Ok(self.bridge.mtu()));
                    }
                }
                BridgeEvent::Data(data) => received.push(data),
                BridgeEvent::Closed(reason) => {
                    debug!(?reason, "Bridge closed");
                    if let Some(opened) = self.opened.take() {
                        let _ = opened.send(Err(close_error(&reason)));
                    }
                    self.flush().await?;
                    received.write_all_to(local).await?;
                    local.shutdown().await?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn start_security(&mut self) -> io::Result<()> {
        match self.dtls_settings.clone() {
            BridgeDtls::Disabled => {
                let now = self.now_ms();
                self.bridge.security_established(now);
                Ok(())
            }
            #[cfg(feature = "dtls")]
            BridgeDtls::Client { identity, .. } => self.start_dtls(&identity, true),
            #[cfg(feature = "dtls")]
            BridgeDtls::Server { identity } => self.start_dtls(&identity, false),
        }
    }

    #[cfg(feature = "dtls")]
    fn start_dtls(&mut self, identity: &BridgeIdentity, active: bool) -> io::Result<()> {
        let certificate = DtlsCertificate {
            certificate: identity.certificate_der.clone(),
            private_key: identity.private_key_der.clone(),
        };
        let mut dtls = Dtls::new_auto(Arc::new(Config::default()), certificate, std::time::Instant::now());
        if active {
            dtls.set_active(true);
        }
        // dimpl initializes its handshake state on the first timeout.
        dtls.handle_timeout(std::time::Instant::now()).map_err(dtls_error)?;
        self.dtls = Some(dtls);
        Ok(())
    }

    fn handle_datagram(&mut self, now: u64, datagram: &[u8]) -> io::Result<()> {
        if rtp::is_rtcp(datagram) {
            return Ok(());
        }
        let Ok(packet) = decode::<RtpPacket<'_>>(datagram) else {
            trace!("Dropping a datagram that is not RTP");
            return Ok(());
        };
        let connection_id = rtp::connection_id(packet.header.ssrc);
        if self.learn_connection_id {
            // The state machine recognizes the client's close packet and writes its own with this ID.
            self.bridge.adopt_connection_id(connection_id);
            self.learn_connection_id = false;
        } else if connection_id != self.bridge.connection_id() {
            trace!(connection_id, "Dropping a datagram for another connection");
            return Ok(());
        }
        let payload_type = packet.header.payload_type;

        // Prober packets bypass DTLS.
        #[cfg(feature = "dtls")]
        if payload_type != PayloadType::CONNECTION_PROBER
            && let Some(dtls) = &mut self.dtls
        {
            dtls.handle_packet(packet.payload).map_err(dtls_error)?;
            return self.drain_dtls(now, payload_type);
        }
        self.bridge
            .handle_packet(now, payload_type, packet.payload)
            .map_err(io::Error::other)
    }

    /// Collects DTLS output: records go out with the handshake payload type, decrypted data goes to the bridge with
    /// the payload type of the datagram that carried it.
    #[cfg(feature = "dtls")]
    fn drain_dtls(&mut self, now: u64, payload_type: PayloadType) -> io::Result<()> {
        let mut packets = Vec::new();
        let mut received = Vec::new();
        let mut connected = false;
        let mut peer_certificate = None;
        {
            let Some(dtls) = &mut self.dtls else {
                return Ok(());
            };
            loop {
                match dtls.poll_output(&mut self.out) {
                    Output::Packet(packet) => packets.push(packet.to_vec()),
                    Output::BufferTooSmall { needed } => self.out.resize(needed, 0),
                    Output::Timeout(at) => {
                        self.dtls_timeout = Some(at);
                        break;
                    }
                    Output::Connected => connected = true,
                    Output::PeerCert(der) => peer_certificate = Some(der.to_vec()),
                    Output::ApplicationData(data) => received.push(data.to_vec()),
                    Output::CloseNotify => {
                        self.bridge.close();
                        break;
                    }
                    _ => {}
                }
            }
        }
        if let Some(der) = peer_certificate
            && let BridgeDtls::Client {
                pinned_server_certificate,
                ..
            } = &self.dtls_settings
            && der != *pinned_server_certificate
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the bridge's DTLS certificate differs from the pinned one",
            ));
        }
        for packet in packets {
            self.pending_records.push((DTLS_HANDSHAKE_PAYLOAD_TYPE, packet));
        }
        if connected {
            debug!("Bridge DTLS established");
            self.bridge.security_established(now);
        }
        for data in received {
            self.bridge
                .handle_packet(now, payload_type, &data)
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> io::Result<()> {
        let now = self.now_ms();
        #[cfg(feature = "dtls")]
        {
            if self.dtls.is_some() {
                self.drain_dtls(now, DTLS_HANDSHAKE_PAYLOAD_TYPE)?;
            }
            for (payload_type, record) in core::mem::take(&mut self.pending_records) {
                self.send(payload_type, &record).await?;
            }
        }
        while let Some(packet) = self.bridge.poll_transmit(now) {
            self.send_packet(packet).await?;
        }
        Ok(())
    }

    async fn send_packet(&mut self, packet: BridgePacket) -> io::Result<()> {
        #[cfg(feature = "dtls")]
        if packet.secure
            && let Some(dtls) = self.dtls.as_mut()
        {
            dtls.send_application_data(&packet.payload).map_err(dtls_error)?;
            let mut records = Vec::new();
            loop {
                match dtls.poll_output(&mut self.out) {
                    Output::Packet(record) => records.push(record.to_vec()),
                    Output::BufferTooSmall { needed } => self.out.resize(needed, 0),
                    Output::Timeout(at) => {
                        self.dtls_timeout = Some(at);
                        break;
                    }
                    _ => {}
                }
            }
            for record in records {
                self.send(packet.payload_type, &record).await?;
            }
            return Ok(());
        }
        self.send(packet.payload_type, &packet.payload).await
    }

    async fn send(&self, payload_type: PayloadType, payload: &[u8]) -> io::Result<()> {
        let header = RtpHeader {
            marker: false,
            payload_type,
            sequence_number: 0,
            timestamp: 0,
            ssrc: rtp::ssrc(self.bridge.connection_id(), 0),
        };
        let datagram = encode_vec(&RtpPacket::new(header, payload)).map_err(io::Error::other)?;
        self.datagrams.send(&datagram).await
    }
}

fn close_error(reason: &BridgeCloseReason) -> io::Error {
    let kind = match reason {
        BridgeCloseReason::ProbeTimeout | BridgeCloseReason::KeepAliveTimeout => io::ErrorKind::TimedOut,
        _ => io::ErrorKind::ConnectionAborted,
    };
    io::Error::new(kind, format!("bridge closed: {reason:?}"))
}

async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => core::future::pending().await,
    }
}

#[cfg(feature = "dtls")]
fn dtls_error(error: dimpl::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("DTLS: {error}"))
}
