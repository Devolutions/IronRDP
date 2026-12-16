//! Sans-I/O AVD side transport over one SMILES link.
//!
//! Each link packet is a [raw UDP] packet, behind a [SMILES V3 header] unless [`SmilesFraming`] says otherwise.
//! The client opens with the MS-RDPEUDP SYN carrying the security cookie hash; once the SYN+ACK arrives, the byte
//! stream travels as URCP payload type 35 packets framed by [`crate::side_stream`].
//! The rate controller skips its own handshake (`SkipInitialHandshake`), so both sides start from the URCP default
//! sequence numbers whatever the SYN carried: the Windows App raw UDP filter keeps the peer's initial sequence number
//! only for its logs and its SYN+ACK.
//! A single link is the primary out link, so the aggregator neither duplicates packets nor switches links.
//! Both sides send the session host's keepalive and take the steps of its close handshake, both payload type 104.
//! See [`PROTOCOL.md`] for the evidence.
//!
//! [SMILES V3 header]: crate::smiles
//! [raw UDP]: crate::raw_udp
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#side-transport-stack

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::fmt;

use ironrdp_core::{Decode as _, EncodeError, ReadCursor};
use ironrdp_rdpeudp::pdu::{V1Datagram, V1Flags};
use tracing::{debug, trace};

use crate::fin::FinKind;
use crate::rate_controller::{RateControlError, RateController, RateControllerConfig};
use crate::raw_udp::{self, RawUdpError, RawUdpPacket};
use crate::side_stream::{MAX_CHUNK_SIZE, SideStreamError, SideStreamReader, SideStreamWriter};
use crate::smiles::{SmilesDelivery, SmilesHeader, SmilesReceiver, SmilesSender};

/// Payload type of the stream's URCP packets.
const CHANNEL_DATA: u8 = 35;

/// What SMILES puts in front of each raw UDP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmilesFraming {
    /// The [SMILES V3 header](crate::smiles), which SMILES V2 reads too: its fields are V3's first five bytes, and it
    /// skips the extension by its length.
    ///
    /// The Windows App client uses it when `Smiles.Version` is 3, and a session host when its AVD configuration
    /// selects SMILES for the connection.
    Header,
    /// No header: `SmilesDisabled`, and SMILES V1 on a single link.
    ///
    /// A session host uses SMILES V1 unless its AVD configuration selects SMILES for the connection.
    None,
    /// Learns the framing from the first handshake packet received.
    ///
    /// A client sends its SYN without a header and alternates between the two framings on each retransmission; a
    /// server answers in the framing the SYN came in.
    /// Anything else received before then is dropped.
    Detect,
}

/// Side of the side transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideRole {
    /// Sends the SYN.
    Client,
    /// Answers it.
    Server,
}

/// Settings of a [`SideTransportConnection`].
#[derive(Debug, Clone)]
pub struct SideTransportConfig {
    pub role: SideRole,
    /// `RawUdpRdpFilter.SecurityCookieHash`: the SHA-256 of the multitransport security cookie (see
    /// [`raw_udp::cookie_hash_property`]); a server drops a SYN carrying another one, like the session host.
    pub cookie_hash_property: [u8; 32],
    /// The side transport's activity ID in the SYN form (see [`raw_udp::correlation_id_from_guid`]).
    pub correlation_id: [u8; 16],
    /// Initial sequence number of the SYN or SYN+ACK.
    pub initial_sequence_number: u32,
    /// Whether the orchestration enabled `EnableSequencerHeader`.
    pub integrity_header: bool,
    pub rate_controller: RateControllerConfig,
    /// Interval between SYN retransmissions.
    ///
    /// The Windows App client arms a 50 ms timer when it sends its SYN; what that timer retransmits was not traced.
    pub syn_retry_ms: u64,
    /// Silence after which the transport closes: the raw UDP filter's network inactivity timeout.
    pub inactivity_timeout_ms: u64,
    pub smiles_framing: SmilesFraming,
    /// Interval of the payload type 104 keepalive; `None` or zero sends none, which is IronRDP's choice.
    ///
    /// The session host closes a link silent for 16.5 seconds and sends this keepalive every 4 seconds.
    pub keepalive_interval_ms: Option<u64>,
}

impl SideTransportConfig {
    /// Client settings with the Windows App defaults.
    pub fn client(cookie_hash_property: [u8; 32], correlation_id: [u8; 16], initial_sequence_number: u32) -> Self {
        Self {
            role: SideRole::Client,
            cookie_hash_property,
            correlation_id,
            initial_sequence_number,
            integrity_header: false,
            rate_controller: RateControllerConfig::client(),
            syn_retry_ms: 500,
            inactivity_timeout_ms: u64::from(raw_udp::NETWORK_INACTIVITY_TIMEOUT_MS),
            smiles_framing: SmilesFraming::Header,
            keepalive_interval_ms: Some(u64::from(raw_udp::KEEPALIVE_INTERVAL_MS)),
        }
    }

    /// Server settings with the Windows App defaults.
    pub fn server(cookie_hash_property: [u8; 32], initial_sequence_number: u32) -> Self {
        Self {
            role: SideRole::Server,
            cookie_hash_property,
            correlation_id: [0; 16],
            initial_sequence_number,
            integrity_header: false,
            rate_controller: RateControllerConfig::server(),
            syn_retry_ms: 500,
            inactivity_timeout_ms: u64::from(raw_udp::NETWORK_INACTIVITY_TIMEOUT_MS),
            smiles_framing: SmilesFraming::Header,
            keepalive_interval_ms: Some(u64::from(raw_udp::KEEPALIVE_INTERVAL_MS)),
        }
    }
}

/// Why a side transport closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideCloseReason {
    /// The local side closed it.
    Local,
    /// Nothing arrived for [`SideTransportConfig::inactivity_timeout_ms`].
    InactivityTimeout,
    /// The rate controller gave up on a packet.
    RetryLimitExceeded,
    /// The peer took a step of the close handshake.
    Peer,
}

/// Event of a [`SideTransportConnection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideTransportEvent {
    /// The handshake completed; the MTU both sides agreed on.
    Opened {
        mtu: u16,
    },
    Closed(SideCloseReason),
}

/// Error of a [`SideTransportConnection`].
#[derive(Debug)]
pub enum SideTransportError {
    RawUdp(RawUdpError),
    RateControl(RateControlError),
    Stream(SideStreamError),
    /// A packet could not be encoded.
    Encode(EncodeError),
    /// Data was written before the transport opened or after it closed.
    NotOpen,
}

impl fmt::Display for SideTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RawUdp(error) => write!(f, "raw UDP: {error}"),
            Self::RateControl(error) => write!(f, "rate controller: {error}"),
            Self::Stream(error) => write!(f, "side stream: {error}"),
            Self::Encode(_) => f.write_str("side transport packet could not be encoded"),
            Self::NotOpen => f.write_str("side transport is not open"),
        }
    }
}

impl core::error::Error for SideTransportError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            #[cfg(feature = "std")]
            Self::Encode(error) => Some(error),
            Self::RawUdp(error) => Some(error),
            Self::RateControl(error) => Some(error),
            Self::Stream(error) => Some(error),
            _ => None,
        }
    }
}

impl From<RawUdpError> for SideTransportError {
    fn from(error: RawUdpError) -> Self {
        Self::RawUdp(error)
    }
}

impl From<RateControlError> for SideTransportError {
    fn from(error: RateControlError) -> Self {
        Self::RateControl(error)
    }
}

impl From<SideStreamError> for SideTransportError {
    fn from(error: SideStreamError) -> Self {
        Self::Stream(error)
    }
}

impl From<EncodeError> for SideTransportError {
    fn from(error: EncodeError) -> Self {
        Self::Encode(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Client before [`SideTransportConnection::start`].
    Idle,
    /// Client waiting for the SYN+ACK.
    SynSent,
    /// Server waiting for the SYN.
    Listening,
    Open,
    Closed,
}

/// One side of the AVD side transport over a single SMILES link.
#[derive(Debug)]
pub struct SideTransportConnection {
    config: SideTransportConfig,
    state: State,
    smiles_sender: SmilesSender,
    smiles_receiver: SmilesReceiver,
    rate: RateController,
    writer: SideStreamWriter,
    reader: SideStreamReader,
    /// Whether link packets carry a SMILES header, once known.
    smiles_header: Option<bool>,
    syn: Option<Vec<u8>>,
    syn_attempts: u32,
    syn_deadline_ms: Option<u64>,
    last_receive_ms: u64,
    keepalive_deadline_ms: Option<u64>,
    transmits: VecDeque<Vec<u8>>,
    events: VecDeque<SideTransportEvent>,
    framed: Vec<u8>,
}

impl SideTransportConnection {
    /// Creates a side transport whose SMILES send times count from `now_ms`.
    pub fn new(config: SideTransportConfig, now_ms: u64) -> Self {
        let state = match config.role {
            SideRole::Client => State::Idle,
            SideRole::Server => State::Listening,
        };
        Self {
            state,
            smiles_sender: SmilesSender::new(now_ms),
            smiles_receiver: SmilesReceiver::new(),
            rate: RateController::new(config.rate_controller.clone()),
            writer: SideStreamWriter::new(config.integrity_header),
            reader: SideStreamReader::new(config.integrity_header),
            smiles_header: match config.smiles_framing {
                SmilesFraming::Header => Some(true),
                SmilesFraming::None => Some(false),
                SmilesFraming::Detect => None,
            },
            syn: None,
            syn_attempts: 0,
            syn_deadline_ms: None,
            last_receive_ms: now_ms,
            keepalive_deadline_ms: None,
            transmits: VecDeque::new(),
            events: VecDeque::new(),
            framed: Vec::new(),
            config,
        }
    }

    /// Whether the stream is open.
    pub fn is_open(&self) -> bool {
        self.state == State::Open
    }

    /// Whether the transport closed.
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

    /// Sends the client's SYN; a server waits for it.
    pub fn start(&mut self, now_ms: u64) -> Result<(), SideTransportError> {
        if self.state != State::Idle {
            return Ok(());
        }
        let syn = raw_udp::client_syn(
            self.config.initial_sequence_number,
            self.config.correlation_id,
            raw_udp::cookie_hash_from_property(self.config.cookie_hash_property),
        );
        self.syn = Some(raw_udp::encode_handshake(&syn)?);
        self.send_syn(now_ms)?;
        self.state = State::SynSent;
        Ok(())
    }

    /// Queues stream bytes.
    pub fn write(&mut self, data: &[u8]) -> Result<(), SideTransportError> {
        if self.state != State::Open {
            return Err(SideTransportError::NotOpen);
        }
        for chunk in data.chunks(MAX_CHUNK_SIZE) {
            let payload = self.writer.frame(chunk)?;
            self.rate.send(payload, true);
        }
        Ok(())
    }

    /// Returns the next contiguous stream bytes, if any.
    pub fn read(&mut self) -> Option<Vec<u8>> {
        self.reader.read()
    }

    /// Closes the transport.
    ///
    /// An open transport first queues the session host's FIN; it does not wait for the answer.
    pub fn close(&mut self, now_ms: u64) {
        if self.state == State::Open
            && let Err(error) = self.queue_dummy(now_ms, &raw_udp::dummy_fin_payload(FinKind::Fin))
        {
            debug!(%error, "Side transport FIN could not be queued");
        }
        self.close_with(SideCloseReason::Local);
    }

    /// Processes one packet received on the link.
    ///
    /// Like the session host's raw UDP endpoint, it drops what it cannot parse instead of failing: a lost SYN or a
    /// detecting peer sends packets in the other framing.
    pub fn handle_link_packet(&mut self, now_ms: u64, packet: &[u8]) -> Result<(), SideTransportError> {
        if self.state == State::Closed {
            return Ok(());
        }
        let smiles_header = match self.smiles_header {
            Some(smiles_header) => smiles_header,
            None => {
                let Some(smiles_header) = self.detect_framing(packet) else {
                    trace!("Dropping a packet received before the SMILES framing is known");
                    return Ok(());
                };
                debug!(smiles_header, "Side transport SMILES framing detected");
                self.smiles_header = Some(smiles_header);
                smiles_header
            }
        };
        let mut cursor = ReadCursor::new(packet);
        if smiles_header {
            // A SYN sent without a header by a detecting peer parses as a header with every flag set: the session host's
            // SMILES V2 takes its counter, then drops it as carrying no data. IronRDP drops it before SMILES sees it.
            if self.is_expected_handshake(packet) {
                trace!("Dropping a handshake packet sent without a SMILES header");
                return Ok(());
            }
            let Ok(header) = SmilesHeader::decode(&mut cursor) else {
                trace!("Dropping a packet without a valid SMILES header");
                return Ok(());
            };
            if self.smiles_receiver.classify(&header) != SmilesDelivery::Deliver {
                trace!(
                    flags = header.flags,
                    counter = header.counter,
                    "Dropping a SMILES packet"
                );
                return Ok(());
            }
        }
        self.last_receive_ms = now_ms;
        let mut raw = cursor.remaining().to_vec();
        let decoded = match raw_udp::decode_packet(&mut raw) {
            Ok(decoded) => decoded,
            Err(error) => {
                trace!(%error, "Dropping a malformed raw UDP packet");
                return Ok(());
            }
        };
        match decoded {
            RawUdpPacket::Handshake(handshake) => {
                let handshake = handshake.to_vec();
                self.handle_handshake(now_ms, &handshake)
            }
            RawUdpPacket::Payload { payload_type, .. } if self.state != State::Open => {
                trace!(payload_type, "Dropping a payload before the handshake completed");
                Ok(())
            }
            RawUdpPacket::Payload { payload_type, payload } if payload_type == CHANNEL_DATA => {
                if let Some(chunk) = self.rate.handle_packet(now_ms, payload)? {
                    self.reader.push(&chunk)?;
                }
                Ok(())
            }
            RawUdpPacket::Payload { payload_type, payload } if payload_type == raw_udp::DUMMY_PAYLOAD_TYPE => {
                match raw_udp::dummy_fin_kind(payload) {
                    Some(kind) => self.handle_fin(now_ms, kind),
                    None => Ok(()),
                }
            }
            RawUdpPacket::Payload { payload_type, .. } => {
                trace!(payload_type, "Dropping a side transport packet");
                Ok(())
            }
        }
    }

    /// Returns the next link packet to send.
    pub fn poll_transmit(&mut self, now_ms: u64) -> Result<Option<Vec<u8>>, SideTransportError> {
        if let Some(packet) = self.transmits.pop_front() {
            return Ok(Some(packet));
        }
        if self.state != State::Open {
            return Ok(None);
        }
        let Some(payload) = self.rate.poll_transmit(now_ms) else {
            return Ok(None);
        };
        raw_udp::encode_packet(CHANNEL_DATA, &payload, &mut self.framed)?;
        let framed = core::mem::take(&mut self.framed);
        let packet = self.frame_link_packet(now_ms, &framed);
        self.framed = framed;
        Ok(Some(packet?))
    }

    /// Returns the next event.
    pub fn poll_event(&mut self) -> Option<SideTransportEvent> {
        self.events.pop_front()
    }

    /// Time at which [`Self::handle_timeout`] must run next.
    pub fn poll_timeout(&self) -> Option<u64> {
        match self.state {
            State::SynSent => self.syn_deadline_ms,
            State::Open => {
                let inactivity = self.last_receive_ms + self.config.inactivity_timeout_ms;
                let deadline = self.keepalive_deadline_ms.map_or(inactivity, |at| at.min(inactivity));
                Some(self.rate.poll_timeout().map_or(deadline, |rate| rate.min(deadline)))
            }
            State::Idle | State::Listening | State::Closed => None,
        }
    }

    /// Runs the timers that expired.
    pub fn handle_timeout(&mut self, now_ms: u64) -> Result<(), SideTransportError> {
        match self.state {
            State::SynSent => {
                if self.syn_deadline_ms.is_some_and(|deadline| deadline <= now_ms) {
                    self.send_syn(now_ms)?;
                }
                Ok(())
            }
            State::Open => {
                if self.last_receive_ms + self.config.inactivity_timeout_ms <= now_ms {
                    debug!("Side transport inactivity timeout");
                    self.close_with(SideCloseReason::InactivityTimeout);
                    return Ok(());
                }
                if self.keepalive_deadline_ms.is_some_and(|deadline| deadline <= now_ms) {
                    self.queue_dummy(now_ms, &raw_udp::KEEPALIVE_PAYLOAD)?;
                    self.keepalive_deadline_ms = self.keepalive_interval().map(|interval| now_ms + interval);
                }
                match self.rate.handle_timeout(now_ms) {
                    Ok(()) => Ok(()),
                    Err(RateControlError::RetryLimitExceeded) => {
                        self.close_with(SideCloseReason::RetryLimitExceeded);
                        Ok(())
                    }
                    Err(error) => Err(error.into()),
                }
            }
            State::Idle | State::Listening | State::Closed => Ok(()),
        }
    }

    fn handle_handshake(&mut self, now_ms: u64, handshake: &[u8]) -> Result<(), SideTransportError> {
        match self.state {
            State::SynSent => {
                let syn_ack = match raw_udp::check_syn_ack(handshake, self.config.initial_sequence_number) {
                    Ok(syn_ack) => syn_ack,
                    // The SYN+ACK answering this SYN, in a version IronRDP does not speak.
                    Err(error @ RawUdpError::UnsupportedVersion { .. }) => return Err(error.into()),
                    Err(error) => {
                        trace!(%error, "Dropping a handshake packet that is not the expected SYN+ACK");
                        return Ok(());
                    }
                };
                debug!(mtu = syn_ack.mtu, "Side transport handshake completed");
                self.syn = None;
                self.syn_deadline_ms = None;
                self.open(now_ms, syn_ack.mtu);
                Ok(())
            }
            State::Listening => {
                let Ok(syn) = V1Datagram::decode(&mut ReadCursor::new(handshake)) else {
                    trace!("Dropping an undecodable handshake packet");
                    return Ok(());
                };
                let peer_initial_sequence_number = match &syn.syn_data {
                    Some(syn_data) if !syn.header.flags.contains(V1Flags::ACK) => syn_data.initial_sequence_number,
                    _ => {
                        trace!("Dropping a handshake packet that is not a SYN");
                        return Ok(());
                    }
                };
                let expected = raw_udp::cookie_hash_from_property(self.config.cookie_hash_property);
                if syn.syn_data_ex.and_then(|ex| ex.cookie_hash) != Some(expected) {
                    // The session host drops it too.
                    debug!("Dropping a SYN carrying another security cookie hash");
                    return Ok(());
                }
                let syn_ack =
                    raw_udp::server_syn_ack(self.config.initial_sequence_number, peer_initial_sequence_number);
                let syn_ack = raw_udp::encode_handshake(&syn_ack)?;
                self.queue_link_packet(now_ms, &syn_ack)?;
                self.open(now_ms, raw_udp::MTU);
                Ok(())
            }
            State::Idle | State::Open | State::Closed => {
                // The client logs "UDP handshake retransmission packet received. Ignoring".
                trace!("Ignoring a handshake retransmission");
                Ok(())
            }
        }
    }

    fn open(&mut self, now_ms: u64, mtu: u16) {
        self.state = State::Open;
        self.last_receive_ms = now_ms;
        self.keepalive_deadline_ms = self.keepalive_interval().map(|interval| now_ms + interval);
        self.events.push_back(SideTransportEvent::Opened { mtu });
    }

    fn keepalive_interval(&self) -> Option<u64> {
        self.config.keepalive_interval_ms.filter(|&interval| 0 < interval)
    }

    /// Sends the SYN; while the framing is unknown, attempts alternate between none and the header.
    fn send_syn(&mut self, now_ms: u64) -> Result<(), SideTransportError> {
        let Some(syn) = self.syn.take() else {
            return Ok(());
        };
        let smiles_header = self.smiles_header.unwrap_or(self.syn_attempts % 2 == 1);
        let packet = if smiles_header {
            self.smiles_sender
                .encode_packet(now_ms, &syn)
                .map_err(SideTransportError::from)
        } else {
            Ok(syn.clone())
        };
        self.syn = Some(syn);
        self.transmits.push_back(packet?);
        self.syn_attempts += 1;
        self.syn_deadline_ms = Some(now_ms + self.config.syn_retry_ms);
        Ok(())
    }

    /// Returns whether `packet` carries a SMILES header, when it is the handshake packet this side waits for.
    fn detect_framing(&self, packet: &[u8]) -> Option<bool> {
        if self.is_expected_handshake(packet) {
            return Some(false);
        }
        let mut cursor = ReadCursor::new(packet);
        SmilesHeader::decode(&mut cursor).ok()?;
        self.is_expected_handshake(cursor.remaining()).then_some(true)
    }

    fn is_expected_handshake(&self, raw: &[u8]) -> bool {
        if !matches!(self.state, State::SynSent | State::Listening) {
            return false;
        }
        let mut raw = raw.to_vec();
        let Ok(RawUdpPacket::Handshake(handshake)) = raw_udp::decode_packet(&mut raw) else {
            return false;
        };
        match self.state {
            State::SynSent => raw_udp::check_syn_ack(handshake, self.config.initial_sequence_number).is_ok(),
            State::Listening => V1Datagram::decode(&mut ReadCursor::new(handshake))
                .is_ok_and(|syn| syn.syn_data.is_some() && !syn.header.flags.contains(V1Flags::ACK)),
            State::Idle | State::Open | State::Closed => false,
        }
    }

    /// Answers a step of the session host's close handshake, then closes.
    fn handle_fin(&mut self, now_ms: u64, kind: FinKind) -> Result<(), SideTransportError> {
        debug!(?kind, "Side transport close step received");
        if let Some(reply) = kind.reply() {
            self.queue_dummy(now_ms, &raw_udp::dummy_fin_payload(reply))?;
        }
        self.close_with(SideCloseReason::Peer);
        Ok(())
    }

    /// Queues a payload type 104 packet.
    fn queue_dummy(&mut self, now_ms: u64, payload: &[u8]) -> Result<(), SideTransportError> {
        let mut raw = Vec::new();
        raw_udp::encode_packet(raw_udp::DUMMY_PAYLOAD_TYPE, payload, &mut raw)?;
        self.queue_link_packet(now_ms, &raw)
    }

    fn queue_link_packet(&mut self, now_ms: u64, raw: &[u8]) -> Result<(), SideTransportError> {
        let packet = self.frame_link_packet(now_ms, raw)?;
        self.transmits.push_back(packet);
        Ok(())
    }

    /// Puts the SMILES framing in front of a raw UDP packet; the framing is known once the transport is open.
    fn frame_link_packet(&mut self, now_ms: u64, raw: &[u8]) -> Result<Vec<u8>, SideTransportError> {
        if self.smiles_header == Some(false) {
            Ok(raw.to_vec())
        } else {
            Ok(self.smiles_sender.encode_packet(now_ms, raw)?)
        }
    }

    fn close_with(&mut self, reason: SideCloseReason) {
        if self.state != State::Closed {
            self.state = State::Closed;
            self.events.push_back(SideTransportEvent::Closed(reason));
        }
    }
}
