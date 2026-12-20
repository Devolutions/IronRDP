#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![forbid(unsafe_code)]

pub mod bridge;
pub mod ice;
pub mod side_transport;

mod driver;

use core::net::SocketAddr;
use std::collections::VecDeque;
use std::io;

use ironrdp_rdpnano::connection::CloseReason;
#[cfg(feature = "srtp")]
use ironrdp_rdpnano::srtp_filter::{SrtpFilterReceiver, SrtpFilterSender};
use ironrdp_rdpnano::{ChannelId, ConnectionConfig, DeliveryMode, Event, NanoConnection, NanoError, Role};
use tokio::net::UdpSocket;
use tokio::time::{self, Duration, Instant};
use tracing::{debug, trace};

/// Largest datagram the transport receives.
const MAX_DATAGRAM_SIZE: usize = 65_535;

/// Nano connection over a UDP socket.
///
/// The transport owns the socket and the clock; every method drives the connection until the awaited event arrives.
/// Events that arrive while another one is awaited are kept for [`NanoUdpTransport::next_event`].
pub struct NanoUdpTransport {
    socket: UdpSocket,
    /// INVARIANT: set once the first datagram is sent, or once a received handshake connects a server; never changed
    /// afterwards.
    peer: Option<SocketAddr>,
    connection: NanoConnection,
    epoch: Instant,
    pending: VecDeque<Event>,
    buffer: Vec<u8>,
}

impl NanoUdpTransport {
    /// Opens a connection to `peer` in the client role.
    pub async fn connect(socket: UdpSocket, peer: SocketAddr, config: ConnectionConfig) -> io::Result<Self> {
        Self::connect_over(socket, peer, NanoConnection::new(config)).await
    }

    /// Opens a connection to `peer` in the client role, through the SRTP filter.
    ///
    /// `sender` protects every datagram sent and `receiver` unprotects every datagram received, as
    /// [`NanoConnection::with_srtp`] describes; a datagram that fails to unprotect is dropped.
    /// The caller supplies the master keys: which component gives a Windows App session its SRTP keys is unknown, so no
    /// client setting builds this filter.
    #[cfg(feature = "srtp")]
    pub async fn connect_with_srtp(
        socket: UdpSocket,
        peer: SocketAddr,
        config: ConnectionConfig,
        sender: SrtpFilterSender,
        receiver: SrtpFilterReceiver,
    ) -> io::Result<Self> {
        Self::connect_over(socket, peer, NanoConnection::with_srtp(config, sender, receiver)).await
    }

    /// Waits for a client's handshake in the server role.
    pub async fn accept(socket: UdpSocket, config: ConnectionConfig) -> io::Result<Self> {
        Self::accept_over(socket, NanoConnection::new(config)).await
    }

    /// Waits for a client's handshake in the server role, through the SRTP filter.
    ///
    /// The filter is that of [`NanoUdpTransport::connect_with_srtp`]; a datagram that fails to unprotect, such as one
    /// from a client without the keys, is dropped and does not connect the server.
    #[cfg(feature = "srtp")]
    pub async fn accept_with_srtp(
        socket: UdpSocket,
        config: ConnectionConfig,
        sender: SrtpFilterSender,
        receiver: SrtpFilterReceiver,
    ) -> io::Result<Self> {
        Self::accept_over(socket, NanoConnection::with_srtp(config, sender, receiver)).await
    }

    async fn connect_over(socket: UdpSocket, peer: SocketAddr, connection: NanoConnection) -> io::Result<Self> {
        if connection.role() != Role::Client {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "connect needs the client role",
            ));
        }
        let mut transport = Self::new(socket, Some(peer), connection);
        let now = transport.now_ms();
        transport.connection.connect(now).map_err(nano_error)?;
        transport.wait_connected().await?;
        Ok(transport)
    }

    async fn accept_over(socket: UdpSocket, connection: NanoConnection) -> io::Result<Self> {
        if connection.role() != Role::Server {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "accept needs the server role",
            ));
        }
        let mut transport = Self::new(socket, None, connection);
        transport.wait_connected().await?;
        Ok(transport)
    }

    fn new(socket: UdpSocket, peer: Option<SocketAddr>, connection: NanoConnection) -> Self {
        Self {
            socket,
            peer,
            connection,
            epoch: Instant::now(),
            pending: VecDeque::new(),
            buffer: vec![0; MAX_DATAGRAM_SIZE],
        }
    }

    pub fn connection_id(&self) -> u16 {
        self.connection.connection_id()
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }

    /// Creates a channel and waits until the server opens it; client role.
    pub async fn open_channel(&mut self, name: &str) -> io::Result<ChannelId> {
        let channel_id = self.connection.open_channel(name).map_err(nano_error)?;
        self.wait_for(|event| matches!(event, Event::ChannelOpened { channel_id: id } if *id == channel_id))
            .await?;
        Ok(channel_id)
    }

    /// Waits for the client to create a channel and opens it; server role.
    pub async fn accept_channel(&mut self) -> io::Result<(ChannelId, String)> {
        let event = self
            .wait_for(|event| matches!(event, Event::ChannelRequested { .. }))
            .await?;
        let Event::ChannelRequested { channel_id, name } = event else {
            unreachable!("wait_for returns a matching event");
        };
        self.connection.accept_channel(channel_id).map_err(nano_error)?;
        self.flush().await?;
        Ok((channel_id, name))
    }

    pub async fn send(&mut self, channel_id: ChannelId, mode: DeliveryMode, data: &[u8]) -> io::Result<()> {
        self.connection.send(channel_id, mode, data).map_err(nano_error)?;
        self.flush().await
    }

    pub async fn close_channel(&mut self, channel_id: ChannelId) -> io::Result<()> {
        self.connection.close_channel(channel_id).map_err(nano_error)?;
        self.flush().await
    }

    /// Runs the FIN handshake (or closes at once without a FIN magic word) and returns why the connection closed.
    pub async fn close(&mut self) -> io::Result<CloseReason> {
        self.connection.close_gracefully().map_err(nano_error)?;
        self.flush().await?;
        loop {
            while let Some(event) = self.connection.poll_event() {
                if let Event::Closed { reason } = event {
                    return Ok(reason);
                }
            }
            self.step().await?;
        }
    }

    /// Returns the next event, driving the connection until one arrives.
    ///
    /// After [`Event::Closed`], further calls fail with [`io::ErrorKind::NotConnected`].
    pub async fn next_event(&mut self) -> io::Result<Event> {
        loop {
            if let Some(event) = self.pending.pop_front().or_else(|| self.connection.poll_event()) {
                return Ok(event);
            }
            if self.connection.is_closed() {
                return Err(io::Error::new(io::ErrorKind::NotConnected, "Nano connection is closed"));
            }
            self.step().await?;
        }
    }

    async fn wait_connected(&mut self) -> io::Result<()> {
        let event = self
            .wait_for(|event| matches!(event, Event::Connected { .. } | Event::Closed { .. }))
            .await?;
        match event {
            Event::Connected { connection_id } => {
                debug!(connection_id, "Nano transport connected");
                Ok(())
            }
            Event::Closed {
                reason: CloseReason::HandshakeTimeout,
            } => Err(io::Error::new(io::ErrorKind::TimedOut, "Nano handshake timed out")),
            _ => Err(io::Error::new(io::ErrorKind::NotConnected, "Nano connection closed")),
        }
    }

    /// Drives the connection until an event matches, keeping the others for later.
    async fn wait_for(&mut self, matches: impl Fn(&Event) -> bool) -> io::Result<Event> {
        loop {
            while let Some(event) = self.connection.poll_event() {
                if matches(&event) {
                    return Ok(event);
                }
                if let Event::Closed { .. } = event {
                    self.pending.push_back(event);
                    return Err(io::Error::new(io::ErrorKind::NotConnected, "Nano connection closed"));
                }
                self.pending.push_back(event);
            }
            if self.connection.is_closed() {
                return Err(io::Error::new(io::ErrorKind::NotConnected, "Nano connection is closed"));
            }
            self.step().await?;
        }
    }

    /// Sends what is queued, then waits for one datagram or the next timer.
    async fn step(&mut self) -> io::Result<()> {
        self.flush().await?;

        let deadline = self
            .connection
            .poll_timeout()
            .map(|ms| self.epoch + Duration::from_millis(ms));
        let received = match deadline {
            // `recv_from` is cancel-safe, so a timer firing first loses no datagram.
            Some(deadline) => match time::timeout_at(deadline, self.socket.recv_from(&mut self.buffer)).await {
                Ok(result) => Some(result?),
                Err(_elapsed) => None,
            },
            None => Some(self.socket.recv_from(&mut self.buffer).await?),
        };

        let now = self.now_ms();
        match received {
            Some((length, from)) => {
                if self.peer.is_some_and(|peer| peer != from) {
                    trace!(%from, "Dropping datagram from another peer");
                    return Ok(());
                }
                let datagram = self.buffer.get(..length).unwrap_or_default();
                match self.connection.handle_datagram(now, datagram) {
                    // RTCP and packets before the handshake are accepted and ignored, so only a handshake that connected
                    // the server names its peer.
                    Ok(()) if self.connection.is_connected() => {
                        self.peer.get_or_insert(from);
                    }
                    Ok(()) => {}
                    Err(NanoError::Closed) => {}
                    Err(error) => debug!(%error, "Dropping invalid Nano datagram"),
                }
            }
            None => self.connection.handle_timeout(now).map_err(nano_error)?,
        }

        self.flush().await
    }

    async fn flush(&mut self) -> io::Result<()> {
        let Some(peer) = self.peer else {
            return Ok(());
        };
        while let Some(datagram) = self.connection.poll_transmit() {
            self.socket.send_to(&datagram, peer).await?;
        }
        Ok(())
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

fn nano_error(error: NanoError) -> io::Error {
    match error {
        NanoError::NotConnected | NanoError::Closed => io::Error::new(io::ErrorKind::NotConnected, error),
        NanoError::WrongRole | NanoError::UnknownChannel(_) | NanoError::ChannelNotOpen(_) => {
            io::Error::new(io::ErrorKind::InvalidInput, error)
        }
        _ => io::Error::other(error),
    }
}
