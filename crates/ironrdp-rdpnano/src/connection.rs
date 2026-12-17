//! Sans-I/O Nano connection: handshake, keepalive, channel multiplexing and sequenced channel data.
//!
//! The caller feeds received datagrams to [`NanoConnection::handle_datagram`], drives timers through
//! [`NanoConnection::poll_timeout`] and [`NanoConnection::handle_timeout`], and sends what
//! [`NanoConnection::poll_transmit`] returns.
//! Time is a caller-defined monotonic clock in milliseconds.
//!
//! The rate controller's acknowledgements, forward error correction, SMILES sideband operations and the DTLS layer sit
//! in the same stack in the Windows App client but are not implemented: their framing was not recovered, so this
//! connection interoperates only with a peer running the same subset, such as a loopback peer in the server role.
//! See [`PROTOCOL.md`] for the layers.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#connection-state-machine

use alloc::borrow::ToOwned as _;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use ironrdp_core::{DecodeError, Encode, EncodeError, ReadCursor, decode, decode_cursor, encode_vec};
use tracing::{debug, trace};

use crate::fin::{FinKind, FinPdu};
use crate::handshake::ConnectionHandshakePdu;
use crate::keepalive::KeepAlivePdu;
use crate::mux::{ChannelCreate, ChannelOpen, MuxControlPdu};
use crate::rtp::{self, PayloadType, RtpHeader, RtpPacket};
use crate::sequencer::{self, DeliveryMode, ReorderError, SequencerHeader, SequencerReceiver, SequencerSender};
#[cfg(feature = "srtp")]
use crate::srtp_filter::{SrtpFilterError, SrtpFilterReceiver, SrtpFilterSender};

// UNTESTED: IronRDP's bounds for the reorder buffer; the Windows App client's were not recovered.
const REORDER_HISTORY: u64 = 4096;
const REORDER_MAX_WAITING: usize = 1024;

/// Channel ID, carried in the low 16 bits of the SSRC.
pub type ChannelId = u16;

/// Which end of the connection this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Sends the connection handshake request and creates channels.
    Client,
    /// Answers the handshake and accepts channels.
    Server,
}

/// Connection parameters.
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    pub role: Role,
    /// Connection ID the client proposes, between 1 and 65535; the server adopts the client's.
    pub connection_id: u16,
    /// Whether channel data carries the sequencer header, as negotiated through `EnableSequencerHeader`.
    pub sequencer_header: bool,
    pub keepalive_interval_ms: u64,
    /// The connection closes when nothing arrives for this long.
    pub idle_timeout_ms: u64,
    pub handshake_retry_ms: u64,
    pub handshake_timeout_ms: u64,
    /// Magic word of the FIN packets, enabling the graceful close handshake.
    /// The Windows App client's raw UDP filter uses [`FIN_MAGIC_WORD`](crate::raw_udp::FIN_MAGIC_WORD); whether this
    /// RTP-framed stack sends FIN packets at all was not recovered.
    pub fin_magic_word: Option<u64>,
}

impl ConnectionConfig {
    /// Builds a configuration with IronRDP's default timers.
    ///
    /// The Windows App client reads its timers from `KeepAlive.*` and `Handshake*` properties whose defaults were not
    /// recovered.
    pub fn new(role: Role, connection_id: u16) -> Self {
        Self {
            role,
            connection_id,
            sequencer_header: false,
            // UNTESTED: the default timer values are IronRDP's choice; tests set their own.
            keepalive_interval_ms: 1_000,
            idle_timeout_ms: 10_000,
            handshake_retry_ms: 500,
            handshake_timeout_ms: 10_000,
            fin_magic_word: None,
        }
    }
}

/// Why the connection closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// The handshake got no response in time.
    HandshakeTimeout,
    /// Nothing arrived for the idle timeout.
    IdleTimeout,
    /// The caller closed the connection.
    Local,
    /// The peer completed the FIN handshake.
    Peer,
}

/// Something the caller must react to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The handshake completed.
    Connected {
        connection_id: u16,
    },
    /// The client asked to create a channel; the server answers with [`NanoConnection::accept_channel`].
    ChannelRequested {
        channel_id: ChannelId,
        name: String,
    },
    /// The server opened a channel the client created.
    ChannelOpened {
        channel_id: ChannelId,
    },
    ChannelData {
        channel_id: ChannelId,
        data: Vec<u8>,
    },
    ChannelClosed {
        channel_id: ChannelId,
    },
    Closed {
        reason: CloseReason,
    },
}

/// Nano connection error.
///
/// It is non-exhaustive because its variants depend on the crate's features.
#[derive(Debug)]
#[non_exhaustive]
pub enum NanoError {
    Decode(DecodeError),
    Encode(EncodeError),
    /// The operation needs a connected connection.
    NotConnected,
    /// The connection is closed.
    Closed,
    /// The operation belongs to the other role.
    WrongRole,
    UnknownChannel(ChannelId),
    /// The channel exists but is not open.
    ChannelNotOpen(ChannelId),
    /// A packet carried another connection's ID.
    ConnectionIdMismatch {
        expected: u16,
        received: u16,
    },
    /// All 65535 channel IDs are in use.
    ChannelIdsExhausted,
    /// The SRTP filter refused a datagram.
    #[cfg(feature = "srtp")]
    Srtp(SrtpFilterError),
}

impl fmt::Display for NanoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(error) => write!(f, "decode error: {error}"),
            Self::Encode(error) => write!(f, "encode error: {error}"),
            Self::NotConnected => f.write_str("connection is not established"),
            Self::Closed => f.write_str("connection is closed"),
            Self::WrongRole => f.write_str("operation not valid for this endpoint"),
            Self::UnknownChannel(id) => write!(f, "unknown channel {id}"),
            Self::ChannelNotOpen(id) => write!(f, "channel {id} is not open"),
            Self::ConnectionIdMismatch { expected, received } => {
                write!(f, "packet for connection {received} received on connection {expected}")
            }
            Self::ChannelIdsExhausted => f.write_str("no channel ID left"),
            #[cfg(feature = "srtp")]
            Self::Srtp(error) => write!(f, "SRTP filter error: {error}"),
        }
    }
}

impl core::error::Error for NanoError {
    // The decode and encode error kinds implement `Error` only with the standard library.
    #[cfg(feature = "std")]
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::Encode(error) => Some(error),
            #[cfg(feature = "srtp")]
            Self::Srtp(error) => Some(error),
            _ => None,
        }
    }
}

impl From<DecodeError> for NanoError {
    fn from(error: DecodeError) -> Self {
        Self::Decode(error)
    }
}

impl From<EncodeError> for NanoError {
    fn from(error: EncodeError) -> Self {
        Self::Encode(error)
    }
}

#[cfg(feature = "srtp")]
impl From<SrtpFilterError> for NanoError {
    fn from(error: SrtpFilterError) -> Self {
        Self::Srtp(error)
    }
}

pub type NanoResult<T> = Result<T, NanoError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    Handshaking {
        deadline_ms: u64,
        next_retry_ms: u64,
    },
    Connected,
    /// A FIN was sent or received and the handshake is in progress.
    Closing {
        deadline_ms: u64,
    },
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelState {
    /// The client sent a create request and waits for the open.
    Creating,
    /// The server received a create request and has not accepted it yet.
    Requested,
    Open,
}

/// Sans-I/O Nano connection.
#[derive(Debug)]
pub struct NanoConnection {
    config: ConnectionConfig,
    state: State,
    connection_id: u16,
    channels: BTreeMap<ChannelId, ChannelState>,
    next_channel_id: ChannelId,
    rtp_sequence: u16,
    sequencer: SequencerSender,
    reorder: SequencerReceiver<(ChannelId, Vec<u8>)>,
    max_received_size: u32,
    now_ms: u64,
    last_receive_ms: u64,
    next_keepalive_ms: u64,
    transmits: VecDeque<Vec<u8>>,
    events: VecDeque<Event>,
    /// The SRTP filter's send and receive contexts, in place of plain RTP framing.
    #[cfg(feature = "srtp")]
    srtp: Option<(SrtpFilterSender, SrtpFilterReceiver)>,
}

impl NanoConnection {
    pub fn new(config: ConnectionConfig) -> Self {
        Self {
            connection_id: config.connection_id,
            config,
            state: State::Idle,
            channels: BTreeMap::new(),
            next_channel_id: 1,
            rtp_sequence: 0,
            sequencer: SequencerSender::new(),
            reorder: SequencerReceiver::new(REORDER_HISTORY, REORDER_MAX_WAITING),
            max_received_size: 0,
            now_ms: 0,
            last_receive_ms: 0,
            next_keepalive_ms: 0,
            transmits: VecDeque::new(),
            events: VecDeque::new(),
            #[cfg(feature = "srtp")]
            srtp: None,
        }
    }

    /// Builds a connection whose datagrams go through the SRTP filter, as when the stack description carries SRTP
    /// master keys: `sender` protects every datagram sent, the handshake included, and `receiver` unprotects every
    /// datagram received.
    #[cfg(feature = "srtp")]
    pub fn with_srtp(config: ConnectionConfig, sender: SrtpFilterSender, receiver: SrtpFilterReceiver) -> Self {
        let mut connection = Self::new(config);
        connection.srtp = Some((sender, receiver));
        connection
    }

    pub fn role(&self) -> Role {
        self.config.role
    }

    /// Connection ID, the client's proposal until the handshake completes.
    pub fn connection_id(&self) -> u16 {
        self.connection_id
    }

    pub fn is_connected(&self) -> bool {
        self.state == State::Connected
    }

    pub fn is_closed(&self) -> bool {
        self.state == State::Closed
    }

    /// Starts the handshake; client only.
    pub fn connect(&mut self, now_ms: u64) -> NanoResult<()> {
        if self.config.role != Role::Client {
            return Err(NanoError::WrongRole);
        }
        if self.state != State::Idle {
            return Err(NanoError::Closed);
        }
        self.now_ms = now_ms;
        self.state = State::Handshaking {
            deadline_ms: now_ms.saturating_add(self.config.handshake_timeout_ms),
            next_retry_ms: now_ms.saturating_add(self.config.handshake_retry_ms),
        };
        self.send_handshake(ConnectionHandshakePdu::Request {
            connection_id: self.connection_id,
        })
    }

    /// Processes one received datagram.
    pub fn handle_datagram(&mut self, now_ms: u64, datagram: &[u8]) -> NanoResult<()> {
        if self.state == State::Closed {
            return Err(NanoError::Closed);
        }
        self.now_ms = now_ms;

        // No layer reads RTCP, so SRTCP is dropped here too; a caller that reads it unprotects it with
        // `SrtpFilterReceiver::unprotect_rtcp`.
        if rtp::is_rtcp(datagram) {
            trace!("Dropping RTCP packet");
            return Ok(());
        }

        #[cfg(feature = "srtp")]
        let unprotected;
        #[cfg(feature = "srtp")]
        let datagram = match &mut self.srtp {
            Some((_, receiver)) => {
                unprotected = receiver.unprotect(datagram)?;
                unprotected.as_slice()
            }
            None => datagram,
        };

        let packet: RtpPacket<'_> = decode(datagram)?;
        self.last_receive_ms = now_ms;
        let payload_size = u32::try_from(packet.payload.len()).unwrap_or(u32::MAX);
        self.max_received_size = self.max_received_size.max(payload_size);

        if packet.header.payload_type == PayloadType::CONNECTION_HANDSHAKE {
            return self.handle_handshake(decode(packet.payload)?);
        }

        if !matches!(self.state, State::Connected | State::Closing { .. }) {
            trace!(
                payload_type = packet.header.payload_type.0,
                "Dropping packet before the handshake"
            );
            return Ok(());
        }

        let received = rtp::connection_id(packet.header.ssrc);
        if received != self.connection_id {
            return Err(NanoError::ConnectionIdMismatch {
                expected: self.connection_id,
                received,
            });
        }
        let channel_id = rtp::channel_id(packet.header.ssrc);

        match packet.header.payload_type {
            PayloadType::KEEPALIVE => {
                let keepalive: KeepAlivePdu = decode(packet.payload)?;
                trace!(max_received_size = keepalive.max_received_size, "Received keepalive");
                Ok(())
            }
            PayloadType::MUX_CONTROL => self.handle_mux_control(channel_id, decode(packet.payload)?),
            PayloadType::CHANNEL_DATA => {
                self.handle_channel_data(channel_id, packet.header.sequence_number, packet.payload)
            }
            PayloadType::FIN => self.handle_fin(decode(packet.payload)?),
            other => {
                // UNTESTED: the rate controller, prober and FEC payload types are dropped.
                trace!(payload_type = other.0, "Dropping packet of an unimplemented filter");
                Ok(())
            }
        }
    }

    /// Creates a channel; client only.
    ///
    /// The channel opens when [`Event::ChannelOpened`] is returned.
    pub fn open_channel(&mut self, name: &str) -> NanoResult<ChannelId> {
        if self.config.role != Role::Client {
            return Err(NanoError::WrongRole);
        }
        self.ensure_connected()?;

        let channel_id = self.allocate_channel_id()?;
        self.channels.insert(channel_id, ChannelState::Creating);
        // UNTESTED: the value, data and counter fields are sent as zero and empty because their meaning was not
        // recovered.
        self.send_control(
            channel_id,
            &MuxControlPdu::ChannelCreate(ChannelCreate {
                name: name.to_owned(),
                value: 0,
                data: Vec::new(),
                counter: 0,
            }),
        )?;
        Ok(channel_id)
    }

    /// Opens a channel the client requested; server only.
    pub fn accept_channel(&mut self, channel_id: ChannelId) -> NanoResult<()> {
        if self.config.role != Role::Server {
            return Err(NanoError::WrongRole);
        }
        self.ensure_connected()?;
        match self.channels.get_mut(&channel_id) {
            Some(state @ ChannelState::Requested) => *state = ChannelState::Open,
            Some(_) => return Err(NanoError::ChannelNotOpen(channel_id)),
            None => return Err(NanoError::UnknownChannel(channel_id)),
        }
        self.send_control(
            channel_id,
            &MuxControlPdu::ChannelOpen(ChannelOpen {
                data: Vec::new(),
                counter: Some(0),
            }),
        )
    }

    /// Sends data on an open channel.
    pub fn send(&mut self, channel_id: ChannelId, mode: DeliveryMode, data: &[u8]) -> NanoResult<()> {
        self.ensure_connected()?;
        match self.channels.get(&channel_id) {
            Some(ChannelState::Open) => {}
            Some(_) => return Err(NanoError::ChannelNotOpen(channel_id)),
            None => return Err(NanoError::UnknownChannel(channel_id)),
        }

        if self.config.sequencer_header {
            let (sequence, header) = self.sequencer.next(mode);
            let mut payload = Vec::with_capacity(sequencer::HEADER_SIZE + data.len());
            payload.extend_from_slice(&encode_vec(&header)?);
            payload.extend_from_slice(data);
            let [low0, low1, ..] = sequence.to_le_bytes();
            self.queue_packet(
                PayloadType::CHANNEL_DATA,
                channel_id,
                u16::from_le_bytes([low0, low1]),
                &payload,
            )
        } else {
            let sequence = self.next_rtp_sequence();
            self.queue_packet(PayloadType::CHANNEL_DATA, channel_id, sequence, data)
        }
    }

    /// Closes a channel.
    pub fn close_channel(&mut self, channel_id: ChannelId) -> NanoResult<()> {
        self.ensure_connected()?;
        if self.channels.remove(&channel_id).is_none() {
            return Err(NanoError::UnknownChannel(channel_id));
        }
        self.send_control(channel_id, &MuxControlPdu::ChannelClose { reason: 0 })
    }

    /// Starts the FIN handshake; the connection closes when the peer answers or the idle timeout expires.
    ///
    /// Without [`ConnectionConfig::fin_magic_word`], closes without notifying the peer.
    pub fn close_gracefully(&mut self) -> NanoResult<()> {
        let Some(magic_word) = self.config.fin_magic_word else {
            self.close();
            return Ok(());
        };
        self.ensure_connected()?;
        self.state = State::Closing {
            deadline_ms: self.now_ms.saturating_add(self.config.idle_timeout_ms),
        };
        self.send_fin(FinPdu::new(magic_word, FinKind::Fin))
    }

    /// Closes the connection without notifying the peer.
    pub fn close(&mut self) {
        if self.state != State::Closed {
            self.state = State::Closed;
            self.events.push_back(Event::Closed {
                reason: CloseReason::Local,
            });
        }
    }

    /// Next time [`NanoConnection::handle_timeout`] must be called.
    pub fn poll_timeout(&self) -> Option<u64> {
        match self.state {
            State::Handshaking {
                deadline_ms,
                next_retry_ms,
            } => Some(deadline_ms.min(next_retry_ms)),
            State::Closing { deadline_ms } => Some(deadline_ms),
            State::Connected => Some(
                self.next_keepalive_ms
                    .min(self.last_receive_ms.saturating_add(self.config.idle_timeout_ms)),
            ),
            State::Idle | State::Closed => None,
        }
    }

    /// Runs the timers due at `now_ms`.
    pub fn handle_timeout(&mut self, now_ms: u64) -> NanoResult<()> {
        self.now_ms = now_ms;
        match self.state {
            State::Handshaking {
                deadline_ms,
                next_retry_ms,
            } => {
                if deadline_ms <= now_ms {
                    self.close_with(CloseReason::HandshakeTimeout);
                } else if next_retry_ms <= now_ms {
                    self.state = State::Handshaking {
                        deadline_ms,
                        next_retry_ms: now_ms.saturating_add(self.config.handshake_retry_ms),
                    };
                    self.send_handshake(ConnectionHandshakePdu::Request {
                        connection_id: self.connection_id,
                    })?;
                }
            }
            State::Connected => {
                if self.last_receive_ms.saturating_add(self.config.idle_timeout_ms) <= now_ms {
                    self.close_with(CloseReason::IdleTimeout);
                } else if self.next_keepalive_ms <= now_ms {
                    self.next_keepalive_ms = now_ms.saturating_add(self.config.keepalive_interval_ms);
                    self.send_keepalive()?;
                }
            }
            State::Closing { deadline_ms } => {
                if deadline_ms <= now_ms {
                    self.close_with(CloseReason::IdleTimeout);
                }
            }
            State::Idle | State::Closed => {}
        }
        Ok(())
    }

    /// Next datagram to send.
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.transmits.pop_front()
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    fn ensure_connected(&self) -> NanoResult<()> {
        match self.state {
            State::Connected => Ok(()),
            State::Closing { .. } | State::Closed => Err(NanoError::Closed),
            State::Idle | State::Handshaking { .. } => Err(NanoError::NotConnected),
        }
    }

    fn close_with(&mut self, reason: CloseReason) {
        debug!(?reason, "Nano connection closed");
        self.state = State::Closed;
        self.events.push_back(Event::Closed { reason });
    }

    fn enter_connected(&mut self) {
        self.state = State::Connected;
        self.next_keepalive_ms = self.now_ms.saturating_add(self.config.keepalive_interval_ms);
        debug!(connection_id = self.connection_id, "Nano connection established");
        self.events.push_back(Event::Connected {
            connection_id: self.connection_id,
        });
    }

    fn handle_handshake(&mut self, pdu: ConnectionHandshakePdu) -> NanoResult<()> {
        match (self.config.role, pdu) {
            (Role::Server, ConnectionHandshakePdu::Request { connection_id }) => match self.state {
                State::Idle => {
                    self.connection_id = connection_id;
                    self.send_handshake(ConnectionHandshakePdu::Response { connection_id })?;
                    self.enter_connected();
                    Ok(())
                }
                // A retransmitted request: the response was lost.
                State::Connected if connection_id == self.connection_id => {
                    self.send_handshake(ConnectionHandshakePdu::Response { connection_id })
                }
                _ => Err(NanoError::ConnectionIdMismatch {
                    expected: self.connection_id,
                    received: connection_id,
                }),
            },
            (Role::Client, ConnectionHandshakePdu::Response { connection_id }) => {
                if connection_id != self.connection_id {
                    return Err(NanoError::ConnectionIdMismatch {
                        expected: self.connection_id,
                        received: connection_id,
                    });
                }
                if matches!(self.state, State::Handshaking { .. }) {
                    self.enter_connected();
                }
                Ok(())
            }
            _ => Err(NanoError::WrongRole),
        }
    }

    fn handle_mux_control(&mut self, channel_id: ChannelId, pdu: MuxControlPdu) -> NanoResult<()> {
        match pdu {
            MuxControlPdu::ChannelCreate(create) => {
                if self.config.role != Role::Server {
                    return Err(NanoError::WrongRole);
                }
                self.channels.insert(channel_id, ChannelState::Requested);
                self.events.push_back(Event::ChannelRequested {
                    channel_id,
                    name: create.name,
                });
            }
            MuxControlPdu::ChannelOpen(_) => match self.channels.get_mut(&channel_id) {
                Some(state @ ChannelState::Creating) => {
                    *state = ChannelState::Open;
                    self.events.push_back(Event::ChannelOpened { channel_id });
                }
                Some(_) => debug!(channel_id, "Ignoring duplicate channel open request"),
                None => return Err(NanoError::UnknownChannel(channel_id)),
            },
            MuxControlPdu::ChannelClose { .. } => {
                if self.channels.remove(&channel_id).is_some() {
                    self.events.push_back(Event::ChannelClosed { channel_id });
                }
            }
        }
        Ok(())
    }

    fn handle_fin(&mut self, pdu: FinPdu) -> NanoResult<()> {
        let Some(magic_word) = self.config.fin_magic_word else {
            trace!("Dropping FIN packet: the graceful close handshake is disabled");
            return Ok(());
        };
        if pdu.magic_word != magic_word {
            debug!(received = pdu.magic_word, "Dropping FIN packet with a wrong magic word");
            return Ok(());
        }
        if let Some(reply) = pdu.kind.reply() {
            self.send_fin(FinPdu::new(magic_word, reply))?;
        }
        match pdu.kind {
            FinKind::Fin => {
                self.state = State::Closing {
                    deadline_ms: self.now_ms.saturating_add(self.config.idle_timeout_ms),
                };
            }
            FinKind::FinAck => self.close_with(CloseReason::Local),
            FinKind::AckFinAck => self.close_with(CloseReason::Peer),
        }
        Ok(())
    }

    fn handle_channel_data(&mut self, channel_id: ChannelId, rtp_sequence: u16, payload: &[u8]) -> NanoResult<()> {
        match self.channels.get(&channel_id) {
            Some(ChannelState::Open) => {}
            Some(_) => return Err(NanoError::ChannelNotOpen(channel_id)),
            None => return Err(NanoError::UnknownChannel(channel_id)),
        }

        if !self.config.sequencer_header {
            self.events.push_back(Event::ChannelData {
                channel_id,
                data: payload.to_vec(),
            });
            return Ok(());
        }

        let mut src = ReadCursor::new(payload);
        let header: SequencerHeader = decode_cursor(&mut src)?;
        let sequence = self.reorder.extend_sequence(rtp_sequence);
        match self
            .reorder
            .receive(sequence, &header, (channel_id, src.remaining().to_vec()))
        {
            Ok(ready) => {
                for (_, (channel_id, data)) in ready {
                    self.events.push_back(Event::ChannelData { channel_id, data });
                }
            }
            Err(ReorderError::Duplicate) => trace!(sequence, "Dropping duplicate channel data"),
            Err(ReorderError::Overflow) => debug!(sequence, "Dropping channel data: reorder buffer full"),
        }
        Ok(())
    }

    fn allocate_channel_id(&mut self) -> NanoResult<ChannelId> {
        // Channel 0 carries connection-level packets.
        for _ in 0..u16::MAX {
            let candidate = self.next_channel_id;
            self.next_channel_id = self.next_channel_id.checked_add(1).unwrap_or(1);
            if !self.channels.contains_key(&candidate) {
                return Ok(candidate);
            }
        }
        Err(NanoError::ChannelIdsExhausted)
    }

    fn next_rtp_sequence(&mut self) -> u16 {
        let sequence = self.rtp_sequence;
        self.rtp_sequence = self.rtp_sequence.wrapping_add(1);
        sequence
    }

    fn send_handshake(&mut self, pdu: ConnectionHandshakePdu) -> NanoResult<()> {
        let sequence = self.next_rtp_sequence();
        self.queue_pdu(PayloadType::CONNECTION_HANDSHAKE, 0, sequence, &pdu)
    }

    fn send_keepalive(&mut self) -> NanoResult<()> {
        let sequence = self.next_rtp_sequence();
        let pdu = KeepAlivePdu::new(self.max_received_size);
        self.queue_pdu(PayloadType::KEEPALIVE, 0, sequence, &pdu)
    }

    fn send_fin(&mut self, pdu: FinPdu) -> NanoResult<()> {
        let sequence = self.next_rtp_sequence();
        // UNTESTED: FIN packets travel as RTP payload type 106 on channel 0; the Windows App client sends them through
        // its raw UDP framing, which maps payload types through a table that was not recovered.
        self.queue_pdu(PayloadType::FIN, 0, sequence, &pdu)
    }

    fn send_control(&mut self, channel_id: ChannelId, pdu: &MuxControlPdu) -> NanoResult<()> {
        let sequence = self.next_rtp_sequence();
        self.queue_pdu(PayloadType::MUX_CONTROL, channel_id, sequence, pdu)
    }

    fn queue_pdu(
        &mut self,
        payload_type: PayloadType,
        channel_id: ChannelId,
        sequence: u16,
        pdu: &dyn Encode,
    ) -> NanoResult<()> {
        let payload = encode_vec(pdu)?;
        self.queue_packet(payload_type, channel_id, sequence, &payload)
    }

    fn queue_packet(
        &mut self,
        payload_type: PayloadType,
        channel_id: ChannelId,
        sequence: u16,
        payload: &[u8],
    ) -> NanoResult<()> {
        let [t0, t1, t2, t3, ..] = self.now_ms.to_le_bytes();
        // UNTESTED: the RTP timestamp is the low 32 bits of the millisecond clock; the client's clock source was not
        // recovered.
        let header = RtpHeader {
            marker: false,
            payload_type,
            sequence_number: sequence,
            timestamp: u32::from_le_bytes([t0, t1, t2, t3]),
            ssrc: rtp::ssrc(self.connection_id, channel_id),
        };
        let datagram = encode_vec(&RtpPacket::new(header, payload))?;
        #[cfg(feature = "srtp")]
        let datagram = match &mut self.srtp {
            Some((sender, _)) => sender.protect(&datagram)?,
            None => datagram,
        };
        self.transmits.push_back(datagram);
        Ok(())
    }
}
