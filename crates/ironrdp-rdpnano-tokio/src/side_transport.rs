//! Tokio driver of the AVD side transport over one SMILES link.
//!
//! [`connect_side_transport`] and [`accept_side_transport`] run the raw UDP handshake over a link, then return a
//! [`SideTransportStream`] carrying the ordered byte stream the MS-RDPEMT tunnel runs over.
//! A link is any [`BridgeDatagrams`] carrying one SMILES packet per message, such as the rendezvous WebSocket.

use core::fmt;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::io;
use std::sync::Arc;

use ironrdp_rdpnano::side_connection::{
    SideCloseReason, SideRole, SideTransportConfig, SideTransportConnection, SideTransportEvent,
};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream, ReadBuf, WriteHalf};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant};
use tracing::debug;

use crate::bridge::BridgeDatagrams;
use crate::driver::{AbortOnDrop, PendingOutput};

/// Largest link packet read at once.
const MAX_LINK_PACKET: usize = 65_536;

/// Bytes buffered between the stream and its reader or writer.
const STREAM_BUFFER: usize = 256 * 1024;

/// Largest amount of stream bytes read from the local side at once.
const LOCAL_READ: usize = 16 * 1024;

/// Bytes the driver holds in either direction before it stops taking more: written bytes waiting for room in the send
/// window, and received bytes waiting for the local reader; IronRDP's choice.
const MAX_HELD: usize = 256 * 1024;

/// How long the driver of a dropped stream may keep sending what is left and the FIN; IronRDP's choice.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// Ordered byte stream over the side transport.
///
/// Dropping it closes the transport: the driver sends the bytes not yet acknowledged, then the FIN, and is stopped
/// after [`CLOSE_GRACE`] or at once outside a Tokio runtime.
/// The host's FIN and its answers are traced in `PROTOCOL.md`; sending the FIN when the stream is dropped is
/// IronRDP's choice.
pub struct SideTransportStream {
    stream: DuplexStream,
    mtu: u16,
    driver: Option<JoinHandle<()>>,
}

impl fmt::Debug for SideTransportStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SideTransportStream").field("mtu", &self.mtu).finish()
    }
}

impl SideTransportStream {
    /// MTU the handshake agreed on.
    pub fn mtu(&self) -> u16 {
        self.mtu
    }
}

impl Drop for SideTransportStream {
    fn drop(&mut self) {
        let Some(driver) = self.driver.take() else {
            return;
        };
        // Dropping `stream` after this ends the driver's local side, which makes it close the transport.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let abort = driver.abort_handle();
                runtime.spawn(async move {
                    if tokio::time::timeout(CLOSE_GRACE, driver).await.is_err() {
                        abort.abort();
                    }
                });
            }
            Err(_) => driver.abort(),
        }
    }
}

impl AsyncRead for SideTransportStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for SideTransportStream {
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

/// Opens the client side of the side transport over `link`, failing after `open_timeout`.
pub async fn connect_side_transport<L: BridgeDatagrams>(
    link: L,
    config: SideTransportConfig,
    open_timeout: Duration,
) -> io::Result<SideTransportStream> {
    if config.role != SideRole::Client {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "connecting needs a client configuration",
        ));
    }
    open(link, config, open_timeout).await
}

/// Opens the server side of the side transport once a client's SYN arrives on `link`.
pub async fn accept_side_transport<L: BridgeDatagrams>(
    link: L,
    config: SideTransportConfig,
    open_timeout: Duration,
) -> io::Result<SideTransportStream> {
    if config.role != SideRole::Server {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "accepting needs a server configuration",
        ));
    }
    open(link, config, open_timeout).await
}

async fn open<L: BridgeDatagrams>(
    link: L,
    config: SideTransportConfig,
    open_timeout: Duration,
) -> io::Result<SideTransportStream> {
    let epoch = Instant::now();
    let mut connection = SideTransportConnection::new(config, 0);
    connection.start(0).map_err(io::Error::other)?;

    let (stream, local) = tokio::io::duplex(STREAM_BUFFER);
    let (opened_tx, opened_rx) = oneshot::channel();
    let driver = Driver {
        link: Arc::new(link),
        connection,
        epoch,
        opened: Some(opened_tx),
    };
    // Aborted on every way out but success, including this future being dropped.
    let task = AbortOnDrop::new(tokio::spawn(async move {
        if let Err(error) = driver.run(local).await {
            debug!(%error, "Side transport stopped");
        }
    }));

    match tokio::time::timeout(open_timeout, opened_rx).await {
        Ok(Ok(Ok(mtu))) => Ok(SideTransportStream {
            stream,
            mtu,
            driver: Some(task.into_inner()),
        }),
        Ok(Ok(Err(error))) => Err(error),
        Ok(Err(_)) => Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "side transport stopped while opening",
        )),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "side transport did not open in time",
        )),
    }
}

enum Wake {
    Link(usize),
    Local(usize),
    Delivered(io::Result<usize>),
    Timer,
}

struct Driver<L> {
    link: Arc<L>,
    connection: SideTransportConnection,
    epoch: Instant,
    opened: Option<oneshot::Sender<io::Result<u16>>>,
}

impl<L: BridgeDatagrams> Driver<L> {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    async fn run(mut self, local: DuplexStream) -> io::Result<()> {
        let mut packet = vec![0; MAX_LINK_PACKET];
        let mut chunk = vec![0; LOCAL_READ];
        let mut local_open = true;
        let (mut local_reader, mut local_writer) = tokio::io::split(local);
        let mut received = PendingOutput::default();
        let result = loop {
            if let Err(error) = self.flush().await {
                break Err(error);
            }
            match self.handle_events(&mut received, &mut local_writer).await {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) => break Err(error),
            }
            if !local_open && self.connection.is_flushed() {
                let now = self.now_ms();
                self.connection.close(now);
                continue;
            }

            let deadline = self
                .connection
                .poll_timeout()
                .map(|at| self.epoch + Duration::from_millis(at));
            // Each side waits while the other holds too much: a full send window pauses the local writer, and a
            // local reader that falls behind pauses the link.
            let read_local = local_open && self.connection.is_open() && self.connection.queued_bytes() < MAX_HELD;
            let read_link = received.len() < MAX_HELD;
            let link = Arc::clone(&self.link);
            let wake = tokio::select! {
                read = link.recv(&mut packet), if read_link => read.map(Wake::Link),
                read = local_reader.read(&mut chunk), if read_local => read.map(Wake::Local),
                written = local_writer.write(received.front()), if !received.is_empty() => Ok(Wake::Delivered(written)),
                () = sleep_until_opt(deadline) => Ok(Wake::Timer),
            };
            let now = self.now_ms();
            let step = match wake {
                Ok(Wake::Link(length)) => self
                    .connection
                    .handle_link_packet(now, &packet[..length])
                    .map_err(io::Error::other),
                Ok(Wake::Local(0)) => {
                    local_open = false;
                    Ok(())
                }
                Ok(Wake::Local(length)) => self.connection.write(&chunk[..length]).map_err(io::Error::other),
                Ok(Wake::Delivered(written)) => received.delivered(written),
                Ok(Wake::Timer) => self.connection.handle_timeout(now).map_err(io::Error::other),
                Err(error) => Err(error),
            };
            if let Err(error) = step {
                break Err(error);
            }
        };
        if let Err(error) = &result
            && let Some(opened) = self.opened.take()
        {
            let _ = opened.send(Err(io::Error::new(error.kind(), error.to_string())));
        }
        result
    }

    /// Returns whether the transport closed.
    async fn handle_events(
        &mut self,
        received: &mut PendingOutput,
        local: &mut WriteHalf<DuplexStream>,
    ) -> io::Result<bool> {
        while let Some(data) = self.connection.read() {
            received.push(data);
        }
        while let Some(event) = self.connection.poll_event() {
            match event {
                SideTransportEvent::Opened { mtu } => {
                    if let Some(opened) = self.opened.take() {
                        let _ = opened.send(Ok(mtu));
                    }
                }
                SideTransportEvent::Closed(reason) => {
                    debug!(?reason, "Side transport closed");
                    if let Some(opened) = self.opened.take() {
                        let _ = opened.send(Err(close_error(reason)));
                    }
                    received.write_all_to(local).await?;
                    local.shutdown().await?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    async fn flush(&mut self) -> io::Result<()> {
        let now = self.now_ms();
        while let Some(packet) = self.connection.poll_transmit(now).map_err(io::Error::other)? {
            self.link.send(&packet).await?;
        }
        Ok(())
    }
}

fn close_error(reason: SideCloseReason) -> io::Error {
    let kind = match reason {
        SideCloseReason::InactivityTimeout => io::ErrorKind::TimedOut,
        SideCloseReason::Local | SideCloseReason::RetryLimitExceeded => io::ErrorKind::ConnectionAborted,
        SideCloseReason::Peer => io::ErrorKind::ConnectionReset,
    };
    io::Error::new(kind, format!("side transport closed: {reason:?}"))
}

async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => core::future::pending().await,
    }
}
