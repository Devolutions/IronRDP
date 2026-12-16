//! URCP reliability: sequence numbers, acknowledgements, loss detection and retransmission.
//!
//! [`RateController`] is a sans-I/O state machine that produces and consumes [`UrcpPacket`]s.
//! It follows the Windows App client's rate controller:
//!
//! - every data packet, retransmissions included, takes the next sequence number;
//! - the receiver acknowledges cumulatively, or with an acknowledgement vector when packets are missing;
//! - the sender announces with an ack-of-acks the lowest sequence number it still tracks, so the receiver stops
//!   waiting for packets the sender abandoned or sent again under a new number;
//! - a packet is retransmitted when its timeout expires or when an acknowledgement vector reports more than
//!   [`RateControllerConfig::nack_threshold`] packets above it and the condition persists for 5 milliseconds.
//!
//! See [`PROTOCOL.md`] for the rules and constants.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#urcp-reliability

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::fmt;

use ironrdp_core::{DecodeError, decode};
use tracing::{debug, trace};

use crate::urcp::{AckVectorEntry, AckVectorPayload, DelayAckInfoPayload, UrcpAck, UrcpPacket, unwrap_sequence_number};

/// RTT samples kept for the packet timeout.
const RTT_SAMPLES: usize = 5;

/// Initial smoothed delay, in milliseconds.
const INITIAL_SMOOTHED_DELAY_MS: u64 = 500;

/// Cap of the smoothed delay, in milliseconds.
const MAX_SMOOTHED_DELAY_MS: u64 = 1000;

/// Bounds of the retransmission timeout, in milliseconds.
const MIN_RTO_MS: u64 = 10;
const MAX_RTO_MS: u64 = 2000;

/// Delay before a packet reported missing by an acknowledgement vector is declared lost, in milliseconds.
const NACK_CONFIRM_MS: u64 = 5;

/// Shortest delayed-ACK timer, in milliseconds.
const MIN_DELAYED_ACK_MS: u64 = 10;

/// Largest number of coded bytes the sender puts in an acknowledgement vector.
const MAX_ACK_VECTOR_BYTES: usize = 21;

/// The overhead size goes out with every 64th acknowledgement.
const OVERHEAD_SIZE_PERIOD: u64 = 64;

/// The delayed-ACK information goes out with every 16th packet.
const DELAY_ACK_INFO_PERIOD: u64 = 16;

/// Configuration of a [`RateController`].
#[derive(Debug, Clone)]
pub struct RateControllerConfig {
    /// log2 of the local receive window written in every header: 13 for a client, 12 for a server.
    pub log_window_size: u8,
    /// First sequence number sent (`InitialSendSN`, 2 by default).
    pub initial_sequence_number: u64,
    /// First sequence number the peer sends.
    ///
    /// The client learns it from the rate controller initializer's SYN; without that exchange both sides use the
    /// default of 2.
    pub peer_initial_sequence_number: u64,
    /// Retransmissions of one packet before the connection fails (50 by default).
    pub max_retransmissions: u32,
    /// Packets that must be reported above a missing one before it counts as lost (6 by default).
    pub nack_threshold: u64,
    /// Floor of the retransmission timeout in milliseconds (`RateController.MinimumRTO`, 0 by default).
    pub minimum_rto_ms: u64,
    /// Delayed-ACK parameters announced to the peer; the client announces a 20 ms timeout.
    pub delay_ack_info: DelayAckInfoPayload,
    /// Per-packet overhead of the layers below, announced to the peer.
    pub overhead_size: u8,
    /// Sending rate of the token bucket, in bytes per second; `None` sends as fast as the window allows.
    ///
    /// UNTESTED: the Windows App client sets this rate from a delay-based estimator and a TFRC loss equation
    /// (`CUdpURCPV2`), which are not implemented; a caller can only fix the rate.
    pub pacing_rate: Option<u64>,
}

impl RateControllerConfig {
    /// Defaults of the Windows App client.
    pub fn client() -> Self {
        Self {
            log_window_size: crate::urcp::CLIENT_LOG_WINDOW_SIZE,
            ..Self::server()
        }
    }

    /// Defaults of the Windows App client's server role.
    pub fn server() -> Self {
        Self {
            log_window_size: crate::urcp::SERVER_LOG_WINDOW_SIZE,
            initial_sequence_number: 2,
            peer_initial_sequence_number: 2,
            max_retransmissions: 50,
            nack_threshold: 6,
            minimum_rto_ms: 0,
            delay_ack_info: DelayAckInfoPayload {
                // UNTESTED: the MaxDelayedAcks value the client announces was not recovered.
                max_delayed_acks: 2,
                delayed_ack_timeout_ms: 20,
            },
            overhead_size: 0,
            pacing_rate: None,
        }
    }
}

/// Error of a [`RateController`].
#[derive(Debug)]
pub enum RateControlError {
    /// A packet could not be decoded.
    Decode(DecodeError),
    /// A packet was retransmitted [`RateControllerConfig::max_retransmissions`] times without being acknowledged.
    RetryLimitExceeded,
    /// The peer acknowledged a sequence number never sent.
    AckOfUnsentPacket(u64),
}

impl fmt::Display for RateControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(_) => write!(f, "undecodable URCP packet"),
            Self::RetryLimitExceeded => write!(f, "retransmission limit exceeded"),
            Self::AckOfUnsentPacket(sequence) => write!(f, "acknowledgement of unsent sequence number {sequence}"),
        }
    }
}

impl core::error::Error for RateControlError {
    // The decode error kind implements `Error` only with the standard library.
    #[cfg(feature = "std")]
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::RetryLimitExceeded | Self::AckOfUnsentPacket(_) => None,
        }
    }
}

impl From<DecodeError> for RateControlError {
    fn from(error: DecodeError) -> Self {
        Self::Decode(error)
    }
}

#[derive(Debug)]
struct SentPacket {
    payload: Vec<u8>,
    sent_ms: u64,
    deadline_ms: u64,
    retransmissions: u32,
    nack_deadline_ms: Option<u64>,
}

#[derive(Debug)]
struct Outgoing {
    payload: Vec<u8>,
    reliable: bool,
    retransmissions: u32,
}

/// URCP reliability state machine for one direction pair.
#[derive(Debug)]
pub struct RateController {
    config: RateControllerConfig,

    // Sender.
    next_sequence: u64,
    in_flight: BTreeMap<u64, SentPacket>,
    queue: VecDeque<Outgoing>,
    retransmit: VecDeque<Outgoing>,
    peer_log_window_size: u8,
    pacing_credit: i64,
    pacing_updated_ms: u64,
    pacing_wake_ms: Option<u64>,
    peer_cumulative: u64,
    rtt_samples: VecDeque<u64>,
    smoothed_delay_ms: u64,
    packets_sent: u64,

    // Receiver.
    cumulative: u64,
    received_above: BTreeSet<u64>,
    highest_received: u64,
    last_receive_ms: u64,
    ack_pending_since: Option<u64>,
    ack_immediately: bool,
    unacked_count: u64,
    acks_sent: u64,
    peer_overhead_size: Option<u8>,
    peer_delay_ack_info: Option<DelayAckInfoPayload>,
}

impl RateController {
    pub fn new(config: RateControllerConfig) -> Self {
        let next_sequence = config.initial_sequence_number;
        let cumulative = config.peer_initial_sequence_number;
        Self {
            config,
            next_sequence,
            in_flight: BTreeMap::new(),
            queue: VecDeque::new(),
            retransmit: VecDeque::new(),
            peer_log_window_size: crate::urcp::SERVER_LOG_WINDOW_SIZE,
            pacing_credit: 0,
            pacing_updated_ms: 0,
            pacing_wake_ms: None,
            peer_cumulative: next_sequence,
            rtt_samples: VecDeque::new(),
            smoothed_delay_ms: INITIAL_SMOOTHED_DELAY_MS,
            packets_sent: 0,
            cumulative,
            received_above: BTreeSet::new(),
            highest_received: cumulative,
            last_receive_ms: 0,
            ack_pending_since: None,
            ack_immediately: false,
            unacked_count: 0,
            acks_sent: 0,
            peer_overhead_size: None,
            peer_delay_ack_info: None,
        }
    }

    /// Queues a payload; an unreliable payload is never retransmitted.
    pub fn send(&mut self, payload: Vec<u8>, reliable: bool) {
        self.queue.push_back(Outgoing {
            payload,
            reliable,
            retransmissions: 0,
        });
    }

    /// Whether nothing is queued or waiting for an acknowledgement.
    pub fn is_idle(&self) -> bool {
        self.queue.is_empty() && self.retransmit.is_empty() && self.in_flight.is_empty()
    }

    /// Payload bytes queued and not yet sent.
    pub fn queued_bytes(&self) -> usize {
        self.queue.iter().map(|outgoing| outgoing.payload.len()).sum()
    }

    /// Number of reliable packets sent and not yet acknowledged.
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Smoothed delay, in milliseconds.
    pub fn smoothed_delay_ms(&self) -> u64 {
        self.smoothed_delay_ms
    }

    /// Per-packet overhead the peer announced.
    pub fn peer_overhead_size(&self) -> Option<u8> {
        self.peer_overhead_size
    }

    /// Processes a received URCP packet and returns its payload if it carries new data.
    pub fn handle_packet(&mut self, now_ms: u64, packet: &[u8]) -> Result<Option<Vec<u8>>, RateControlError> {
        let packet: UrcpPacket = decode(packet)?;
        self.peer_log_window_size = packet.log_window_size;

        if let Some(ack_of_acks) = packet.ack_of_acks {
            self.handle_ack_of_acks(ack_of_acks);
        }
        let delivered = match packet.data_sequence_number {
            Some(low) => self.handle_data(now_ms, low, packet.payload),
            None => None,
        };
        if let Some(overhead_size) = packet.overhead_size {
            self.peer_overhead_size = Some(overhead_size);
        }
        if packet.fec_ack.is_some() {
            // UNTESTED: FEC is not implemented; its acknowledgements are ignored.
            trace!("Ignoring a FEC acknowledgement");
        }
        if let Some(info) = packet.delay_ack_info {
            self.peer_delay_ack_info = Some(info);
        }
        if let Some(ack) = &packet.ack {
            self.handle_ack(now_ms, ack)?;
        }
        if let Some(vector) = &packet.ack_vector {
            self.handle_ack_vector(now_ms, vector)?;
        }
        Ok(delivered)
    }

    /// Returns the next packet to send, if any.
    pub fn poll_transmit(&mut self, now_ms: u64) -> Option<Vec<u8>> {
        let can_send = self.window_open() && self.pacing_allows(now_ms);
        let outgoing = if can_send {
            self.retransmit.pop_front().or_else(|| self.queue.pop_front())
        } else {
            // Unreliable packets do not wait for the window.
            match self.queue.front() {
                Some(next) if !next.reliable => self.queue.pop_front(),
                _ => None,
            }
        };
        let ack_due = self.ack_due(now_ms);
        if outgoing.is_none() && !ack_due {
            return None;
        }

        let mut packet = UrcpPacket::new(self.config.log_window_size);
        if self.ack_pending_since.is_some() || ack_due {
            self.fill_ack(now_ms, &mut packet);
        }
        let lowest = self.lowest_tracked();
        if self.peer_cumulative < lowest {
            packet.ack_of_acks = Some(low16(lowest));
        }
        if self.packets_sent.is_multiple_of(DELAY_ACK_INFO_PERIOD) {
            packet.delay_ack_info = Some(self.config.delay_ack_info);
        }
        self.packets_sent += 1;

        if let Some(outgoing) = outgoing {
            self.pacing_credit -= i64::try_from(outgoing.payload.len()).unwrap_or(i64::MAX);
            let sequence = self.next_sequence;
            self.next_sequence += 1;
            packet.data_sequence_number = Some(low16(sequence));
            packet.payload = outgoing.payload.clone();
            if outgoing.reliable {
                let timeout = if outgoing.retransmissions == 0 {
                    self.packet_timeout_ms(0)
                } else {
                    self.rto_ms(self.packet_timeout_ms(outgoing.retransmissions))
                };
                self.in_flight.insert(
                    sequence,
                    SentPacket {
                        payload: outgoing.payload,
                        sent_ms: now_ms,
                        deadline_ms: now_ms + timeout,
                        retransmissions: outgoing.retransmissions,
                        nack_deadline_ms: None,
                    },
                );
            }
        }

        match ironrdp_core::encode_vec(&packet) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                debug!(%error, "Failed to encode a URCP packet");
                None
            }
        }
    }

    /// Whether the span of sequence numbers in use leaves room in the receive window.
    ///
    /// The client scales its byte budget down linearly once the span passes half of the smaller of the two windows,
    /// down to zero two packets before the window is full; only the zero point is enforced here.
    fn window_open(&self) -> bool {
        let log = self.config.log_window_size.min(self.peer_log_window_size);
        let window = (1u64 << log).saturating_sub(2);
        let span = self.next_sequence - self.lowest_tracked() + 1;
        span < window
    }

    fn pacing_allows(&mut self, now_ms: u64) -> bool {
        self.pacing_wake_ms = None;
        let Some(rate) = self.config.pacing_rate else {
            return true;
        };
        let rate = i64::try_from(rate).unwrap_or(i64::MAX);
        let elapsed = i64::try_from(now_ms.saturating_sub(self.pacing_updated_ms)).unwrap_or(i64::MAX);
        self.pacing_updated_ms = now_ms;
        // Idle time accrues at most 100 ms of credit.
        let burst = rate / 10;
        self.pacing_credit = self
            .pacing_credit
            .saturating_add(rate.saturating_mul(elapsed) / 1000)
            .min(burst.max(1));
        if 0 < self.pacing_credit {
            return true;
        }
        let deficit = u64::try_from(1 - self.pacing_credit).unwrap_or(0);
        let rate = u64::try_from(rate.max(1)).unwrap_or(1);
        self.pacing_wake_ms = Some(now_ms + (deficit * 1000).div_ceil(rate));
        false
    }

    /// Time at which [`Self::handle_timeout`] must run next.
    pub fn poll_timeout(&self) -> Option<u64> {
        let pacing = self
            .pacing_wake_ms
            .filter(|_| !self.queue.is_empty() || !self.retransmit.is_empty());
        let retransmit = self.in_flight.values().map(|packet| packet.deadline_ms).min();
        let retransmit = match (retransmit, pacing) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let ack = self
            .ack_pending_since
            .map(|since| since + self.delayed_ack_timeout_ms());
        match (retransmit, ack) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Queues the packets whose timeout expired for retransmission.
    pub fn handle_timeout(&mut self, now_ms: u64) -> Result<(), RateControlError> {
        let expired: Vec<u64> = self
            .in_flight
            .iter()
            .filter(|(_, packet)| packet.deadline_ms <= now_ms)
            .map(|(sequence, _)| *sequence)
            .collect();
        for sequence in expired {
            self.declare_lost(sequence)?;
        }
        Ok(())
    }

    fn declare_lost(&mut self, sequence: u64) -> Result<(), RateControlError> {
        let Some(packet) = self.in_flight.remove(&sequence) else {
            return Ok(());
        };
        let retransmissions = packet.retransmissions + 1;
        if self.config.max_retransmissions < retransmissions {
            return Err(RateControlError::RetryLimitExceeded);
        }
        trace!(sequence, retransmissions, "Retransmitting");
        self.retransmit.push_back(Outgoing {
            payload: packet.payload,
            reliable: true,
            retransmissions,
        });
        Ok(())
    }

    fn lowest_tracked(&self) -> u64 {
        self.in_flight.keys().next().copied().unwrap_or(self.next_sequence)
    }

    fn packet_timeout_ms(&self, retransmissions: u32) -> u64 {
        let factor = u64::from(retransmissions);
        match self.rtt_samples.iter().max() {
            Some(max_rtt) => (*max_rtt).max(1) * (factor + 2),
            None => 500 * (factor + 1),
        }
    }

    fn rto_ms(&self, timeout_ms: u64) -> u64 {
        timeout_ms
            .min(3 * self.smoothed_delay_ms)
            .max(self.config.minimum_rto_ms)
            .clamp(MIN_RTO_MS, MAX_RTO_MS)
    }

    fn acknowledge(&mut self, now_ms: u64, sequence: u64) {
        if let Some(packet) = self.in_flight.remove(&sequence) {
            let sample = now_ms.saturating_sub(packet.sent_ms);
            if self.rtt_samples.len() == RTT_SAMPLES {
                self.rtt_samples.pop_front();
            }
            self.rtt_samples.push_back(sample);
            self.smoothed_delay_ms = ((sample + 9 * self.smoothed_delay_ms) / 10).min(MAX_SMOOTHED_DELAY_MS);
        }
    }

    fn handle_ack(&mut self, now_ms: u64, ack: &UrcpAck) -> Result<(), RateControlError> {
        let highest_sent = self.next_sequence.saturating_sub(1);
        let acked = unwrap_sequence_number(ack.sequence_number, highest_sent);
        if self.next_sequence <= acked {
            return Err(RateControlError::AckOfUnsentPacket(acked));
        }
        let covered: Vec<u64> = self.in_flight.range(..=acked).map(|(sequence, _)| *sequence).collect();
        for sequence in covered {
            self.acknowledge(now_ms, sequence);
        }
        self.peer_cumulative = self.peer_cumulative.max(acked + 1);
        Ok(())
    }

    fn handle_ack_vector(&mut self, now_ms: u64, vector: &AckVectorPayload) -> Result<(), RateControlError> {
        let highest_sent = self.next_sequence.saturating_sub(1);
        let base = unwrap_sequence_number(vector.base_seq_num, highest_sent);
        let below: Vec<u64> = self.in_flight.range(..base).map(|(sequence, _)| *sequence).collect();
        for sequence in below {
            self.acknowledge(now_ms, sequence);
        }
        self.peer_cumulative = self.peer_cumulative.max(base);

        let mut sequence = base;
        let mut highest_acked = None;
        for entry in &vector.entries {
            match *entry {
                AckVectorEntry::StateMap { bitmap } => {
                    for bit in 0..7 {
                        if bitmap & (1 << bit) != 0 {
                            let received = sequence + bit;
                            if self.next_sequence <= received {
                                return Err(RateControlError::AckOfUnsentPacket(received));
                            }
                            self.acknowledge(now_ms, received);
                            highest_acked = Some(received);
                        }
                    }
                    sequence += 7;
                }
                AckVectorEntry::RunLength { received, length } => {
                    let length = u64::from(length);
                    if received && 0 < length {
                        let last = sequence + length - 1;
                        if self.next_sequence <= last {
                            return Err(RateControlError::AckOfUnsentPacket(last));
                        }
                        for acked in sequence..=last {
                            self.acknowledge(now_ms, acked);
                        }
                        highest_acked = Some(last);
                    }
                    sequence += length;
                }
            }
        }

        // A packet with more than `nack_threshold` packets reported above it is lost once that holds for 5 ms.
        let Some(highest_acked) = highest_acked else {
            return Ok(());
        };
        let mut lost = Vec::new();
        for (sequence, packet) in self.in_flight.range_mut(..highest_acked) {
            if highest_acked - sequence <= self.config.nack_threshold {
                continue;
            }
            match packet.nack_deadline_ms {
                Some(deadline) if now_ms > deadline => lost.push(*sequence),
                Some(_) => {}
                None => packet.nack_deadline_ms = Some(now_ms + NACK_CONFIRM_MS),
            }
        }
        for sequence in lost {
            self.declare_lost(sequence)?;
        }
        Ok(())
    }

    fn handle_ack_of_acks(&mut self, low: u16) {
        let lowest = unwrap_sequence_number(low, self.highest_received);
        if self.cumulative < lowest {
            self.cumulative = lowest;
            self.received_above = self.received_above.split_off(&lowest);
            self.advance_cumulative();
        }
    }

    fn advance_cumulative(&mut self) {
        while self.received_above.remove(&self.cumulative) {
            self.cumulative += 1;
        }
        self.highest_received = self.highest_received.max(self.cumulative);
    }

    fn handle_data(&mut self, now_ms: u64, low: u16, payload: Vec<u8>) -> Option<Vec<u8>> {
        let cumulative = self.cumulative;
        let sequence = unwrap_sequence_number(low, self.highest_received);
        self.ack_pending_since.get_or_insert(now_ms);
        self.last_receive_ms = now_ms;

        if sequence < cumulative || self.received_above.contains(&sequence) {
            trace!(sequence, "Duplicate URCP data packet");
            self.ack_immediately = true;
            return None;
        }
        self.highest_received = self.highest_received.max(sequence);
        self.received_above.insert(sequence);
        self.advance_cumulative();
        self.unacked_count += 1;

        let max_delayed = u64::from(
            self.peer_delay_ack_info
                .map_or(self.config.delay_ack_info.max_delayed_acks, |info| {
                    info.max_delayed_acks
                }),
        );
        if !self.received_above.is_empty() || max_delayed + 1 < self.unacked_count {
            self.ack_immediately = true;
        }
        Some(payload)
    }

    fn delayed_ack_timeout_ms(&self) -> u64 {
        let timeout = self
            .peer_delay_ack_info
            .map_or(self.config.delay_ack_info.delayed_ack_timeout_ms, |info| {
                info.delayed_ack_timeout_ms
            });
        u64::from(timeout).max(MIN_DELAYED_ACK_MS)
    }

    fn ack_due(&self, now_ms: u64) -> bool {
        match self.ack_pending_since {
            Some(since) => self.ack_immediately || since + self.delayed_ack_timeout_ms() <= now_ms,
            None => false,
        }
    }

    fn fill_ack(&mut self, now_ms: u64, packet: &mut UrcpPacket) {
        let cumulative = self.cumulative;
        let received_ts = u32::try_from((self.last_receive_ms * 250) & 0x00FF_FFFF).unwrap_or(0);
        let gap = u8::try_from(now_ms.saturating_sub(self.last_receive_ms)).unwrap_or(u8::MAX);
        if self.received_above.is_empty() {
            packet.ack = Some(UrcpAck {
                sequence_number: low16(cumulative.wrapping_sub(1)),
                received_ts,
                send_ack_time_gap_ms: gap,
                delay_time_scale: 0,
                delay_deltas: Vec::new(),
            });
        } else {
            packet.ack_vector = Some(AckVectorPayload {
                base_seq_num: low16(cumulative),
                timestamp: Some(received_ts),
                send_ack_time_gap_ms: Some(gap),
                entries: self.ack_vector_entries(cumulative),
            });
        }
        if self.acks_sent.is_multiple_of(OVERHEAD_SIZE_PERIOD) {
            packet.overhead_size = Some(self.config.overhead_size);
        }
        self.acks_sent += 1;
        self.ack_pending_since = None;
        self.ack_immediately = false;
        self.unacked_count = 0;
    }

    /// Codes the receive state from `base` to the highest received packet, with runs for spans longer than 7.
    fn ack_vector_entries(&self, base: u64) -> Vec<AckVectorEntry> {
        let received = |sequence: u64| self.received_above.contains(&sequence);
        let mut entries = Vec::new();
        let mut sequence = base;
        while sequence <= self.highest_received && entries.len() < MAX_ACK_VECTOR_BYTES {
            let state = received(sequence);
            let mut run = 1;
            while run < 63 && sequence + run <= self.highest_received && received(sequence + run) == state {
                run += 1;
            }
            if 7 < run {
                entries.push(AckVectorEntry::RunLength {
                    received: state,
                    length: u8::try_from(run).unwrap_or(63),
                });
                sequence += run;
            } else {
                let mut bitmap = 0u8;
                for bit in 0..7 {
                    if received(sequence + bit) {
                        bitmap |= 1 << bit;
                    }
                }
                entries.push(AckVectorEntry::StateMap { bitmap });
                sequence += 7;
            }
        }
        entries
    }
}

fn low16(sequence: u64) -> u16 {
    u16::try_from(sequence & 0xFFFF).unwrap_or(0)
}
