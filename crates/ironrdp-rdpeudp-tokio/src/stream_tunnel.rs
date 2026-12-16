//! TLS and the MS-RDPEMT tunnel over any reliable byte stream.
//!
//! The multitransport stack runs the same TLS and tunnel layers whatever carries their bytes: RDP-UDP for
//! [`connect_udp`](crate::connect_udp), and the side transport's stream for the AVD Nano stack.
//! [`connect_tunnel_over_stream`] runs them over a stream the caller already opened.
//!
//! Over the side transport the Windows App client requires the server certificate to equal the one of the main
//! transport ("The server certificate on the side (UDP) transport does not match the one we received from the Main
//! Transport!"), which [`StreamTunnelConfig::main_server_certificate`] enforces.

use core::time::Duration;
use std::sync::Arc;

use ironrdp_rdpemt::TunnelConfig;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tracing::debug;

use crate::error::{UdpTransportError, UdpTransportErrorExt as _};
use crate::tls::{tls_accept, tls_upgrade};
use crate::transport::{
    AbortOnDrop, TunnelMessage, UdpTlsConfig, UdpTransportSender, establish_tunnel_server_split,
    establish_tunnel_split, write_pump,
};
use crate::tunnel::tunnel_data_loop;

/// Settings of [`connect_tunnel_over_stream`].
#[derive(Debug)]
pub struct StreamTunnelConfig {
    /// Name the TLS handshake presents and validates.
    pub server_name: String,
    /// Certificate-validation policy.
    pub tls: UdpTlsConfig,
    /// Request ID and security cookie of the Initiate Multitransport Request.
    pub tunnel_config: TunnelConfig,
    /// DER certificate of the main transport's server; when set, the tunnel fails unless the peer presents exactly
    /// this certificate.
    pub main_server_certificate: Option<Vec<u8>>,
    /// Limit on the TLS handshake.
    pub tls_timeout: Duration,
    /// Limit on the Tunnel Create exchange.
    pub tunnel_timeout: Duration,
}

impl StreamTunnelConfig {
    /// Settings with the [`UdpTlsConfig::new`] policy, no certificate pinning, and 10-second limits.
    pub fn new(server_name: String, tunnel_config: TunnelConfig) -> Self {
        Self {
            tls: UdpTlsConfig::new(server_name.clone()),
            server_name,
            tunnel_config,
            main_server_certificate: None,
            tls_timeout: Duration::from_secs(10),
            tunnel_timeout: Duration::from_secs(10),
        }
    }
}

/// An MS-RDPEMT tunnel running over a byte stream.
///
/// Dropping it stops its tasks.
pub struct StreamTunnel {
    data_rx: mpsc::Receiver<TunnelMessage>,
    data_tx: mpsc::Sender<TunnelMessage>,
    pump_handle: AbortOnDrop<Result<(), UdpTransportError>>,
    write_pump_handle: AbortOnDrop<Result<(), UdpTransportError>>,
}

impl StreamTunnel {
    /// Receives the next Tunnel Data PDU's higher-layer data; `None` once the tunnel is closed.
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        self.recv_message().await.map(|message| message.data)
    }

    /// Receives the next Tunnel Data PDU's content, sub-headers included.
    pub async fn recv_message(&mut self) -> Option<TunnelMessage> {
        self.data_rx.recv().await
    }

    /// Sends higher-layer data in a Tunnel Data PDU.
    ///
    /// # Errors
    ///
    /// As [`UdpTransportSender::send`].
    pub async fn send(&self, data: Vec<u8>) -> Result<(), UdpTransportError> {
        self.sender().send(data).await
    }

    /// Returns a cloneable sending handle.
    pub fn sender(&self) -> UdpTransportSender {
        UdpTransportSender::from_channel(self.data_tx.clone())
    }

    /// Closes the tunnel: flushes what was queued, then stops reading.
    ///
    /// # Errors
    ///
    /// Returns the first error the write pump met.
    pub async fn shutdown(mut self) -> Result<(), UdpTransportError> {
        // The read half has no close signal of its own; stop it, which also drops its handle on the send queue.
        if let Some(handle) = self.pump_handle.take() {
            handle.abort();
            // The task was aborted; its result carries nothing to report.
            let _aborted = handle.await;
        }
        drop(self.data_tx);
        match self.write_pump_handle.take() {
            Some(handle) => handle
                .await
                .unwrap_or_else(|_| Err(UdpTransportError::driver_panic("stream tunnel shutdown"))),
            None => Ok(()),
        }
    }

    pub(crate) fn into_parts(self) -> StreamTunnelParts {
        (self.data_rx, self.data_tx, self.pump_handle, self.write_pump_handle)
    }
}

/// Channels and tasks of a [`StreamTunnel`], for [`crate::transport::UdpTransport`] to take over.
pub(crate) type StreamTunnelParts = (
    mpsc::Receiver<TunnelMessage>,
    mpsc::Sender<TunnelMessage>,
    AbortOnDrop<Result<(), UdpTransportError>>,
    AbortOnDrop<Result<(), UdpTransportError>>,
);

impl core::fmt::Debug for StreamTunnel {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StreamTunnel").finish_non_exhaustive()
    }
}

/// Runs TLS and the MS-RDPEMT Tunnel Create exchange as a client over `stream`.
///
/// # Errors
///
/// Fails when the TLS handshake fails or times out, when the peer's certificate differs from
/// [`StreamTunnelConfig::main_server_certificate`], or when the tunnel is rejected or times out.
pub async fn connect_tunnel_over_stream<S>(
    stream: S,
    config: StreamTunnelConfig,
) -> Result<StreamTunnel, UdpTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    const CONTEXT: &str = "connect tunnel over stream";

    let tls_stream = tokio::time::timeout(
        config.tls_timeout,
        tls_upgrade(
            stream,
            &config.server_name,
            config.tls.certificate_validation,
            config.tls.certificate_validation_callback,
            &config.tls.certificate_validation_endpoint,
        ),
    )
    .await
    .map_err(|_| UdpTransportError::tls_timeout(CONTEXT))?
    .map_err(|error| UdpTransportError::tls(CONTEXT, error))?;

    if let Some(expected) = &config.main_server_certificate {
        let presented = tls_stream
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first())
            .map(|certificate| certificate.as_ref());
        if presented != Some(expected.as_slice()) {
            debug!("Side transport certificate differs from the main transport's");
            return Err(UdpTransportError::tls(
                CONTEXT,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "server certificate differs from the main transport's",
                ),
            ));
        }
    }

    let (mut read, mut write) = tokio::io::split(tls_stream);
    let tunnel = tokio::time::timeout(
        config.tunnel_timeout,
        establish_tunnel_split(&mut read, &mut write, config.tunnel_config),
    )
    .await
    .map_err(|_| UdpTransportError::tunnel_timeout(CONTEXT))??;

    debug!("Tunnel established over stream");
    Ok(spawn_pumps(read, write, tunnel))
}

/// Runs TLS and the MS-RDPEMT Tunnel Create exchange as a server over `stream`.
///
/// # Errors
///
/// Fails when the TLS handshake fails, or when the client's Tunnel Create Request does not match `tunnel_config`.
pub async fn accept_tunnel_over_stream<S>(
    stream: S,
    tls_config: Arc<tokio_rustls::rustls::ServerConfig>,
    tunnel_config: TunnelConfig,
) -> Result<StreamTunnel, UdpTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let tls_stream = tls_accept(stream, tls_config)
        .await
        .map_err(|error| UdpTransportError::tls("accept tunnel over stream", error))?;
    let (mut read, mut write) = tokio::io::split(tls_stream);
    let tunnel = establish_tunnel_server_split(&mut read, &mut write, tunnel_config).await?;
    Ok(spawn_pumps(read, write, tunnel))
}

fn spawn_pumps<R, W>(mut read: R, mut write: W, mut tunnel: ironrdp_rdpemt::RdpemtTunnel) -> StreamTunnel
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (incoming_tx, incoming_rx) = mpsc::channel::<TunnelMessage>(64);
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<TunnelMessage>(64);
    let reply_tx = outgoing_tx.clone();

    let pump_handle = AbortOnDrop::new(tokio::spawn(async move {
        tunnel_data_loop(&mut read, &mut tunnel, &incoming_tx, &reply_tx).await
    }));
    let write_pump_handle = AbortOnDrop::new(tokio::spawn(async move {
        let result = write_pump(&mut write, &mut outgoing_rx).await;
        if let Err(error) = tokio::io::AsyncWriteExt::shutdown(&mut write).await {
            debug!(%error, "Closing the stream tunnel's write half failed");
        }
        result
    }));

    StreamTunnel {
        data_rx: incoming_rx,
        data_tx: outgoing_tx,
        pump_handle,
        write_pump_handle,
    }
}
