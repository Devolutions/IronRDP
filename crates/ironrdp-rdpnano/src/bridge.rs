//! UDP side of the TCP/UDP channel bridge: MTU prober, keepalive, URCP rate controller and an ordered byte stream.
//!
//! The Windows App client's bridge stacks, from the wire up: RTP framing, a shared-port layer that puts the connection
//! ID in the high 16 bits of the SSRC, the MTU prober (payload type 102), optional DTLS pinned to the certificate of
//! the bridge's TCP/TLS connection, the keepalive filter (payload type 101), and the URCP rate controller (payload
//! type 35).
//! [`BridgeConnection`] runs every layer except RTP and DTLS, which belong to the I/O driver: it consumes and produces
//! `(payload type, payload)` pairs, and [`BridgePacket::secure`] tells the driver which ones go through DTLS.
//! See [`PROTOCOL.md`] for the layouts and timers.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#tcpudp-bridge

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use core::fmt;

use ironrdp_core::{
    Decode, DecodeError, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, decode, ensure_size,
};
use tracing::{debug, trace};

use crate::keepalive::{FLAG_ACK, FLAG_CLOSE, FLAG_MTU, FLAG_SMALL_KEEPALIVE_ACK, FLAG_TIMING, KeepAlivePdu};
use crate::prober::ProberPdu;
use crate::rate_controller::{RateControlError, RateController, RateControllerConfig};
use crate::rtp::PayloadType;
use crate::stream_header::{IntegrityError, StreamIntegrityHeader};
use crate::urcp::unwrap_sequence_number;

/// Payload type of the DTLS handshake records the bridge's TLS filter writes.
pub const DTLS_HANDSHAKE_PAYLOAD_TYPE: PayloadType = PayloadType(99);

/// Probe size and MTU before the prober completes.
pub const DEFAULT_MTU: u16 = 600;

/// Upper bound of a probe (`Udp.MtuMax`).
pub const MAX_PROBE_SIZE: u16 = 1600;

/// Interval between probe retries, in milliseconds.
const PROBE_RETRY_MS: u64 = 800;

/// Probe retries before the prober gives up.
const MAX_PROBE_RETRIES: u32 = 10;

/// Probes of one retry series.
const PROBE_SERIES: u16 = 6;

/// Size step between the probes of one series.
const PROBE_SERIES_STEP: u16 = 16;

/// Size reduction between two series.
const PROBE_SERIES_REDUCTION: u16 = 100;

/// Largest URCP header.
const MAX_URCP_HEADER_SIZE: usize = 78;

/// Stream integrity header and stream sequence number.
const STREAM_HEADER_SIZE: usize = 2 /* codedLength */ + 2 /* checksum */ + 1 /* extensionLength */ + 2 /* sequence */;

/// Marker of a shared-port close packet.
const CLOSE_MARKER: u16 = 0xDEAD;

/// Close notification of a shared-port connection, sent as payload type 102.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedPortClose {
    pub connection_id: u16,
}

impl SharedPortClose {
    const SIZE: usize = 2 /* connectionId */ + 2 /* marker */;

    /// Recognizes a close packet among the payloads of type 102 addressed to `connection_id`.
    pub fn matches(payload: &[u8], connection_id: u16) -> bool {
        decode::<Self>(payload).is_ok_and(|close| close.connection_id == connection_id)
    }
}

impl Encode for SharedPortClose {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::SIZE);
        dst.write_u16(self.connection_id);
        dst.write_u16(CLOSE_MARKER);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "SharedPortClose"
    }

    fn size(&self) -> usize {
        Self::SIZE
    }
}

impl<'de> Decode<'de> for SharedPortClose {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        if src.len() != Self::SIZE {
            return Err(ironrdp_core::invalid_field_err!("SharedPortClose", "length", "not 4 bytes", in: src));
        }
        let connection_id = src.read_u16();
        if src.read_u16() != CLOSE_MARKER {
            return Err(ironrdp_core::invalid_field_err!("SharedPortClose", "marker", "not 0xDEAD", in: src));
        }
        Ok(Self { connection_id })
    }
}

/// Side of the bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeRole {
    /// Sends the first probe and acts as the DTLS client.
    Client,
    Server,
}

/// Configuration of a [`BridgeConnection`].
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub role: BridgeRole,
    /// Connection ID agreed on the bridge's TCP connection.
    pub connection_id: u16,
    /// Size of the first probe: the smaller of the lower layer's maximum packet size and [`MAX_PROBE_SIZE`].
    pub first_probe_size: u16,
    /// Per-packet overhead the driver adds to secure payloads (DTLS), subtracted from the stream chunk size.
    pub secure_overhead: usize,
    /// Interval between keepalives, in milliseconds.
    ///
    /// UNTESTED: the defaults of `KeepAlive.Interval` and of the disconnect timeout were not recovered.
    pub keepalive_interval_ms: u64,
    /// Silence after which the connection closes, in milliseconds.
    pub keepalive_timeout_ms: u64,
    /// Whether each stream chunk carries the integrity header before its sequence number.
    pub integrity_header: bool,
    pub rate_controller: RateControllerConfig,
}

impl BridgeConfig {
    pub fn new(role: BridgeRole, connection_id: u16) -> Self {
        Self {
            role,
            connection_id,
            first_probe_size: DEFAULT_MTU,
            secure_overhead: 0,
            keepalive_interval_ms: 1000,
            keepalive_timeout_ms: 17_000,
            integrity_header: true,
            rate_controller: match role {
                BridgeRole::Client => RateControllerConfig::client(),
                BridgeRole::Server => RateControllerConfig::server(),
            },
        }
    }
}

/// A packet for the driver to frame and send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgePacket {
    pub payload_type: PayloadType,
    pub payload: Vec<u8>,
    /// Whether the payload goes through DTLS when the bridge uses it.
    pub secure: bool,
}

/// Why a bridge closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeCloseReason {
    /// The local side closed.
    Local,
    /// The peer sent a close packet.
    Peer,
    /// The prober got no answer.
    ProbeTimeout,
    /// The keepalive timeout expired.
    KeepAliveTimeout,
    /// A packet was retransmitted too many times.
    RetryLimitExceeded,
}

/// Event of a [`BridgeConnection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeEvent {
    /// The prober completed; the driver establishes DTLS, if used, then calls
    /// [`BridgeConnection::security_established`].
    Probed {
        mtu: u16,
    },
    /// The stream is open.
    Opened,
    /// Stream bytes, in order.
    Data(Vec<u8>),
    Closed(BridgeCloseReason),
}

/// Error of a [`BridgeConnection`].
#[derive(Debug)]
pub enum BridgeError {
    Decode(DecodeError),
    RateControl(RateControlError),
    Integrity(IntegrityError),
    /// The peer answered a probe out of order.
    UnexpectedProbe,
    /// The stream is not open.
    NotOpen,
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(_) => write!(f, "undecodable bridge packet"),
            Self::RateControl(_) => write!(f, "rate controller failure"),
            Self::Integrity(_) => write!(f, "stream integrity check failed"),
            Self::UnexpectedProbe => write!(f, "probe answer out of order"),
            Self::NotOpen => write!(f, "the bridge stream is not open"),
        }
    }
}

impl core::error::Error for BridgeError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            #[cfg(feature = "std")]
            Self::Decode(error) => Some(error),
            Self::RateControl(error) => Some(error),
            _ => None,
        }
    }
}

impl From<DecodeError> for BridgeError {
    fn from(error: DecodeError) -> Self {
        Self::Decode(error)
    }
}

impl From<RateControlError> for BridgeError {
    fn from(error: RateControlError) -> Self {
        Self::RateControl(error)
    }
}

/// Prober state, numbered as in the Windows App client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeState {
    /// Client, before it opens.
    ClientIdle,
    /// Server, waiting for the client's probes.
    ServerListening,
    /// Server, sent its probes, waiting for the client's SYN-ACK.
    ServerProbing,
    /// Client, sent its probes, waiting for the server's.
    ClientProbing,
    /// Client, sent its SYN-ACK, waiting for the server's.
    ClientAcknowledged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Probing(ProbeState),
    Securing,
    Open,
    Closed,
}

/// UDP side of a TCP/UDP channel bridge.
#[derive(Debug)]
pub struct BridgeConnection {
    config: BridgeConfig,
    state: State,
    mtu: u16,
    peer_mtu: u16,
    probe_size: u16,
    probe_retries: u32,
    probe_deadline_ms: Option<u64>,
    max_received_size: u32,
    last_receive_ms: u64,
    next_keepalive_ms: u64,
    rate: RateController,
    send_sequence: u64,
    receive_sequence: u64,
    reorder: BTreeMap<u64, Vec<u8>>,
    transmits: VecDeque<BridgePacket>,
    events: VecDeque<BridgeEvent>,
}

impl BridgeConnection {
    pub fn new(config: BridgeConfig, now_ms: u64) -> Self {
        let probe_state = match config.role {
            BridgeRole::Client => ProbeState::ClientIdle,
            BridgeRole::Server => ProbeState::ServerListening,
        };
        let rate = RateController::new(config.rate_controller.clone());
        let probe_size = config.first_probe_size.clamp(DEFAULT_MTU, MAX_PROBE_SIZE);
        Self {
            config,
            state: State::Probing(probe_state),
            mtu: DEFAULT_MTU,
            peer_mtu: DEFAULT_MTU,
            probe_size,
            probe_retries: 0,
            probe_deadline_ms: None,
            max_received_size: 0,
            last_receive_ms: now_ms,
            next_keepalive_ms: now_ms,
            rate,
            send_sequence: 0,
            receive_sequence: 0,
            reorder: BTreeMap::new(),
            transmits: VecDeque::new(),
            events: VecDeque::new(),
        }
    }

    /// MTU the peer reported, or [`DEFAULT_MTU`] before the prober completes.
    pub fn mtu(&self) -> u16 {
        self.mtu
    }

    /// Whether the stream is open.
    pub fn is_open(&self) -> bool {
        self.state == State::Open
    }

    /// Whether the bridge closed.
    pub fn is_closed(&self) -> bool {
        self.state == State::Closed
    }

    /// Whether every stream byte written was acknowledged.
    pub fn is_flushed(&self) -> bool {
        self.rate.is_idle()
    }

    /// Bytes written and waiting for room in the send window, framing included.
    pub fn queued_bytes(&self) -> usize {
        self.rate.queued_bytes()
    }

    /// Connection ID the bridge recognizes and writes in its close packet.
    pub fn connection_id(&self) -> u16 {
        self.config.connection_id
    }

    /// Takes the connection ID of the client's first datagram, which a server learns from the datagram rather than from
    /// the bridge's TCP connection.
    pub fn adopt_connection_id(&mut self, connection_id: u16) {
        self.config.connection_id = connection_id;
    }

    /// Opens the client side by sending its first probe; a server waits for the client.
    pub fn start(&mut self, now_ms: u64) {
        if self.state == State::Probing(ProbeState::ClientIdle) {
            self.state = State::Probing(ProbeState::ClientProbing);
            self.send_probes(now_ms, true);
        }
    }

    /// Reports that DTLS, if used, is established; the stream opens.
    pub fn security_established(&mut self, now_ms: u64) {
        if self.state == State::Securing {
            self.state = State::Open;
            self.last_receive_ms = now_ms;
            self.next_keepalive_ms = now_ms;
            self.events.push_back(BridgeEvent::Opened);
        }
    }

    /// Queues stream bytes.
    pub fn write(&mut self, data: &[u8]) -> Result<(), BridgeError> {
        if self.state != State::Open {
            return Err(BridgeError::NotOpen);
        }
        for chunk in data.chunks(self.max_chunk()) {
            let chunk = self.encode_chunk(chunk)?;
            self.rate.send(chunk, true);
        }
        Ok(())
    }

    /// Closes the bridge and tells the peer.
    pub fn close(&mut self) {
        if self.state == State::Closed {
            return;
        }
        self.push_close_packet();
        self.close_with(BridgeCloseReason::Local);
    }

    /// Processes a received payload; a secure payload has already been decrypted.
    pub fn handle_packet(&mut self, now_ms: u64, payload_type: PayloadType, payload: &[u8]) -> Result<(), BridgeError> {
        if self.state == State::Closed {
            return Ok(());
        }
        self.last_receive_ms = now_ms;
        let size = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        self.max_received_size = self.max_received_size.max(size);

        match payload_type {
            PayloadType::CONNECTION_PROBER => {
                if SharedPortClose::matches(payload, self.config.connection_id) {
                    debug!("Peer closed the bridge");
                    self.close_with(BridgeCloseReason::Peer);
                    return Ok(());
                }
                self.handle_probe(now_ms, decode(payload)?)
            }
            _ if matches!(self.state, State::Probing(ProbeState::ClientAcknowledged)) => {
                // Any other packet completes the client's prober.
                self.complete_probing();
                Ok(())
            }
            PayloadType::KEEPALIVE if self.state == State::Open => self.handle_keepalive(decode(payload)?),
            PayloadType::CHANNEL_DATA if self.state == State::Open => {
                if let Some(chunk) = self.rate.handle_packet(now_ms, payload)? {
                    self.handle_chunk(&chunk)?;
                }
                Ok(())
            }
            other => {
                trace!(payload_type = other.0, "Dropping a bridge packet");
                Ok(())
            }
        }
    }

    /// Returns the next packet to send.
    pub fn poll_transmit(&mut self, now_ms: u64) -> Option<BridgePacket> {
        if let Some(packet) = self.transmits.pop_front() {
            return Some(packet);
        }
        if self.state != State::Open {
            return None;
        }
        self.rate.poll_transmit(now_ms).map(|payload| BridgePacket {
            payload_type: PayloadType::CHANNEL_DATA,
            payload,
            secure: true,
        })
    }

    /// Returns the next event.
    pub fn poll_event(&mut self) -> Option<BridgeEvent> {
        self.events.pop_front()
    }

    /// Time at which [`Self::handle_timeout`] must run next.
    pub fn poll_timeout(&self) -> Option<u64> {
        match self.state {
            State::Probing(_) => self.probe_deadline_ms,
            State::Open => {
                let keepalive = self
                    .next_keepalive_ms
                    .min(self.last_receive_ms + self.config.keepalive_timeout_ms);
                Some(self.rate.poll_timeout().map_or(keepalive, |rate| rate.min(keepalive)))
            }
            State::Securing | State::Closed => None,
        }
    }

    /// Runs the timers that expired.
    pub fn handle_timeout(&mut self, now_ms: u64) -> Result<(), BridgeError> {
        match self.state {
            State::Probing(state) => {
                if self.probe_deadline_ms.is_some_and(|deadline| deadline <= now_ms) {
                    self.probe_retries += 1;
                    if MAX_PROBE_RETRIES < self.probe_retries {
                        self.close_with(BridgeCloseReason::ProbeTimeout);
                        return Ok(());
                    }
                    match state {
                        ProbeState::ServerProbing | ProbeState::ClientProbing => self.send_probes(now_ms, false),
                        ProbeState::ClientAcknowledged => self.send_probe_ack(now_ms),
                        _ => self.probe_deadline_ms = None,
                    }
                }
            }
            State::Open => {
                if self.last_receive_ms + self.config.keepalive_timeout_ms <= now_ms {
                    debug!("Bridge keepalive timeout");
                    self.close_with(BridgeCloseReason::KeepAliveTimeout);
                    return Ok(());
                }
                if self.next_keepalive_ms <= now_ms {
                    self.send_keepalive(0);
                    self.next_keepalive_ms = now_ms + self.config.keepalive_interval_ms;
                }
                match self.rate.handle_timeout(now_ms) {
                    Ok(()) => {}
                    Err(RateControlError::RetryLimitExceeded) => {
                        self.close_with(BridgeCloseReason::RetryLimitExceeded);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            State::Securing | State::Closed => {}
        }
        Ok(())
    }

    fn close_with(&mut self, reason: BridgeCloseReason) {
        self.state = State::Closed;
        self.events.push_back(BridgeEvent::Closed(reason));
    }

    fn push_close_packet(&mut self) {
        if let Ok(payload) = ironrdp_core::encode_vec(&SharedPortClose {
            connection_id: self.config.connection_id,
        }) {
            self.transmits.push_back(BridgePacket {
                payload_type: PayloadType::CONNECTION_PROBER,
                payload,
                secure: false,
            });
        }
    }

    fn handle_probe(&mut self, now_ms: u64, probe: ProberPdu) -> Result<(), BridgeError> {
        let last = match probe {
            ProberPdu::Syn { last, size } => {
                self.peer_mtu = self.peer_mtu.max(u16::try_from(size).unwrap_or(u16::MAX));
                Some(last)
            }
            ProberPdu::SynAck { mtu } => {
                self.mtu = mtu;
                None
            }
            ProberPdu::Other { kind, .. } => {
                trace!(kind, "Dropping an unknown probe");
                return Ok(());
            }
        };

        let State::Probing(state) = self.state else {
            // Once complete, either side answers a late probe with its SYN-ACK so the peer completes too.
            if last.is_some() || self.config.role == BridgeRole::Server {
                self.push_probe_ack();
            }
            return Ok(());
        };
        match (state, last) {
            (ProbeState::ServerListening, Some(true)) => {
                self.state = State::Probing(ProbeState::ServerProbing);
                self.send_probes(now_ms, true);
            }
            (ProbeState::ServerProbing, None) => {
                self.push_probe_ack();
                self.complete_probing();
            }
            (ProbeState::ServerProbing, Some(_)) => self.send_probes(now_ms, false),
            (ProbeState::ClientProbing, Some(true)) => {
                self.state = State::Probing(ProbeState::ClientAcknowledged);
                self.send_probe_ack(now_ms);
            }
            (ProbeState::ClientProbing, None) => return Err(BridgeError::UnexpectedProbe),
            (ProbeState::ClientAcknowledged, Some(_)) => self.push_probe_ack(),
            (ProbeState::ClientAcknowledged, None) => self.complete_probing(),
            _ => {}
        }
        Ok(())
    }

    fn complete_probing(&mut self) {
        self.state = State::Securing;
        self.probe_deadline_ms = None;
        self.events.push_back(BridgeEvent::Probed { mtu: self.mtu });
    }

    fn send_probes(&mut self, now_ms: u64, first: bool) {
        let sizes: Vec<u16> = if first {
            alloc::vec![self.probe_size]
        } else if DEFAULT_MTU <= self.probe_size {
            let series = (0..PROBE_SERIES)
                .map(|k| self.probe_size.saturating_sub(k * PROBE_SERIES_STEP))
                .collect();
            self.probe_size = self.probe_size.saturating_sub(PROBE_SERIES_REDUCTION);
            series
        } else {
            alloc::vec![DEFAULT_MTU]
        };
        let count = sizes.len();
        for (index, size) in sizes.into_iter().enumerate() {
            let probe = ProberPdu::Syn {
                last: index + 1 == count,
                size: usize::from(size),
            };
            self.push_unsecured(PayloadType::CONNECTION_PROBER, &probe);
        }
        self.probe_deadline_ms = Some(now_ms + PROBE_RETRY_MS);
    }

    fn send_probe_ack(&mut self, now_ms: u64) {
        self.push_probe_ack();
        self.probe_deadline_ms = Some(now_ms + PROBE_RETRY_MS);
    }

    fn push_probe_ack(&mut self) {
        let ack = ProberPdu::SynAck { mtu: self.peer_mtu };
        self.push_unsecured(PayloadType::CONNECTION_PROBER, &ack);
    }

    fn push_unsecured(&mut self, payload_type: PayloadType, pdu: &dyn Encode) {
        match ironrdp_core::encode_vec(pdu) {
            Ok(payload) => self.transmits.push_back(BridgePacket {
                payload_type,
                payload,
                secure: false,
            }),
            Err(error) => debug!(%error, "Failed to encode a bridge packet"),
        }
    }

    fn handle_keepalive(&mut self, keepalive: KeepAlivePdu) -> Result<(), BridgeError> {
        if keepalive.flags & FLAG_CLOSE != 0 || keepalive.max_received_size == u32::MAX {
            debug!("Peer closed the bridge through a keepalive");
            self.close_with(BridgeCloseReason::Peer);
            return Ok(());
        }
        if keepalive.flags & FLAG_TIMING != 0 {
            let flags = if keepalive.flags & FLAG_MTU != 0 {
                FLAG_ACK | FLAG_SMALL_KEEPALIVE_ACK
            } else {
                FLAG_ACK
            };
            self.send_keepalive(flags);
        }
        Ok(())
    }

    fn send_keepalive(&mut self, flags: u32) {
        let keepalive = KeepAlivePdu {
            flags,
            ..KeepAlivePdu::new(self.max_received_size)
        };
        match ironrdp_core::encode_vec(&keepalive) {
            Ok(payload) => self.transmits.push_back(BridgePacket {
                payload_type: PayloadType::KEEPALIVE,
                payload,
                secure: true,
            }),
            Err(error) => debug!(%error, "Failed to encode a keepalive"),
        }
    }

    fn max_chunk(&self) -> usize {
        usize::from(self.mtu)
            .saturating_sub(self.config.secure_overhead + MAX_URCP_HEADER_SIZE + STREAM_HEADER_SIZE)
            .max(64)
    }

    fn encode_chunk(&mut self, data: &[u8]) -> Result<Vec<u8>, BridgeError> {
        let sequence = u16::try_from(self.send_sequence & 0xFFFF).unwrap_or(0);
        self.send_sequence += 1;
        let mut packet = Vec::with_capacity(2 + data.len());
        packet.extend_from_slice(&sequence.to_le_bytes());
        packet.extend_from_slice(data);
        if !self.config.integrity_header {
            return Ok(packet);
        }
        let header = StreamIntegrityHeader::for_packet(&packet)?;
        let mut chunk = ironrdp_core::encode_vec(&header).map_err(|_| BridgeError::NotOpen)?;
        chunk.extend_from_slice(&packet);
        Ok(chunk)
    }

    fn handle_chunk(&mut self, chunk: &[u8]) -> Result<(), BridgeError> {
        let packet = if self.config.integrity_header {
            let mut cursor = ReadCursor::new(chunk);
            let header = StreamIntegrityHeader::decode(&mut cursor)?;
            header.verify(cursor.remaining()).map_err(BridgeError::Integrity)?
        } else {
            chunk
        };
        let Some((sequence, data)) = packet.split_first_chunk::<2>() else {
            return Err(BridgeError::Decode(ironrdp_core::invalid_field_err!(
                "stream chunk",
                "sequence",
                "shorter than a sequence number",
                at: 0
            )));
        };
        let sequence = unwrap_sequence_number(u16::from_le_bytes(*sequence), self.receive_sequence);
        if sequence < self.receive_sequence {
            return Ok(());
        }
        self.reorder.insert(sequence, data.to_vec());
        while let Some(data) = self.reorder.remove(&self.receive_sequence) {
            self.receive_sequence += 1;
            if !data.is_empty() {
                self.events.push_back(BridgeEvent::Data(data));
            }
        }
        Ok(())
    }
}
