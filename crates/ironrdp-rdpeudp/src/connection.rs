//! RDPEUDP2 connection state machine.
//!
//! Sans-I/O design: the state machine never touches the network or system
//! clock. All `MonotonicInstant` values are passed in by the caller, and outgoing
//! packets are returned as `Transmit` values. This mirrors Quinn's
//! `Connection` architecture (ADR-0001).
//!
//! # Lifecycle
//!
//! ```text
//! Client: connect() → SynSent ──(recv SYN+ACK)──→ Established
//! Server: accept()  → SynReceived ──(recv ACK)──→ Established
//! Either: close()   → Closed
//! Either: idle timeout ──→ Closed
//! ```
//!
//! # V1/V2 packet discrimination
//!
//! The v1 wire format is used for the three-way handshake (SYN/SYN+ACK/ACK).
//! Once established, all packets use the v2 format with the PacketPrefixByte
//! framing from MS-RDPEUDP2 Section 2.2.1.3.

use crate::time::MonotonicInstant;
use alloc::collections::VecDeque;
#[cfg(not(feature = "std"))]
use alloc::{vec, vec::Vec};
use core::time::Duration;

use ironrdp_core::{decode, encode_vec};
use tracing::{debug, trace, warn};

use crate::congestion::CongestionControl;
use crate::error::{RdpeudpError, RdpeudpErrorExt as _, SendError};
use crate::loss::LossDetector;
use crate::pdu::prefix::{decode_with_prefix, encode_with_prefix};
use crate::pdu::v1_ack::{V1AckVectorElement, V1AckVectorHeader, VectorElementState};
use crate::pdu::v1_flags::V1Flags;
use crate::pdu::v1_header::FecHeader;
use crate::pdu::v1_syn::{SynDataExPayload, SynDataPayload, SynExFlags, UdpVersion};
use crate::pdu::v2_ack::{ACK_VECTOR_MAX_ENTRIES, AckPayload, AckVectorEntry, AckVectorPayload};
use crate::pdu::v2_control::AckOfAcksPayload;
use crate::pdu::v2_data::{DataBody, DataHeader};
use crate::pdu::v2_flags::V2Flags;
use crate::pdu::v2_header::{LOG_WINDOW_SIZE_MAX, V2Header};
use crate::pdu::{SourceData, SourcePayloadHeader, V1AckOfAcksHeader, V1Datagram, V2Packet};
use crate::recv_window::RecvWindow;
use crate::reliability::ReliabilityController;
use crate::rtt::RttEstimator;
use crate::send_window::SendWindow;
use crate::seq;
use crate::timer::{Timer, TimerTable};

// ════════════════════════════════════════════════════════════════════
// Public types
// ════════════════════════════════════════════════════════════════════

/// Which side of the connection this endpoint represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Initiated the connection (sent the initial SYN).
    Client,
    /// Accepted the connection (responded with SYN+ACK).
    Server,
}

/// Events produced by the state machine for the application layer.
///
/// Retrieved by calling `poll_event()` after any state mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The handshake completed and the connection is established.
    Connected,

    /// Application data has been received and reassembled in order.
    DataReceived(Vec<u8>),

    /// The connection has been closed (locally or by timeout).
    ConnectionClosed,
}

/// An outgoing packet to be sent on the wire.
///
/// Retrieved by calling `poll_transmit()` after any state mutation.
#[derive(Debug, Clone)]
pub struct Transmit {
    /// The raw wire bytes to send (including PacketPrefixByte for v2 packets).
    pub contents: Vec<u8>,
}

/// Configuration for a new RDPEUDP2 connection.
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    /// Initial sequence number from the SYN exchange.
    ///
    /// MS-RDPEUDP 3.1.5.1.1 asks for a random value. The default, 0, keeps
    /// tests deterministic; ironrdp-server sets a random one.
    pub initial_sequence_number: u32,

    /// log2 of the receive window size (0..=15).
    /// Actual window = `1 << log_window_size`.
    pub log_window_size: u8,

    /// Upstream MTU (client → server), negotiated during handshake.
    pub upstream_mtu: u16,

    /// Downstream MTU (server → client), negotiated during handshake.
    pub downstream_mtu: u16,

    /// Idle timeout: connection closes if no packets received within this duration.
    ///
    /// Default: 65 seconds, the interval [MS-RDPEUDP] 3.1.1.9 gives for
    /// deciding the peer has gone. Shortening it below that closes
    /// connections a conforming peer still considers live.
    ///
    /// A connection that settles on the MS-RDPEUDP2 framing closes after at
    /// most 16 seconds without a datagram from its peer, the keepalive
    /// interval [MS-RDPEUDP2] 3.1.1.3 sets, whatever this is set to.
    pub idle_timeout: Duration,

    /// Keep-alive interval: send a probe if no data has been sent for this long.
    /// Should be shorter than the remote's idle timeout.
    ///
    /// Default: 8 seconds. The spec asks only that endpoints acknowledge
    /// "periodically" (3.1.1.9), the point being to hold the NAT binding
    /// open, so the interval is ours to pick.
    pub keep_alive_interval: Duration,

    /// SHA-256 of the `securityCookie` from the Initiate Multitransport
    /// Request PDU ([MS-RDPBCGR] 2.2.15.1).
    ///
    /// Required, despite being an `Option`: this crate implements the
    /// MS-RDPEUDP2 data transfer, which [MS-RDPEUDP] 1.3.2.2 reaches only at
    /// protocol version 3, and 2.2.2.9 requires the hash in a version 3 SYN.
    /// A connection without it cannot be built, so [`RdpeudpConnection::connect`]
    /// and [`RdpeudpConnection::accept`] both refuse one.
    ///
    /// The default is `None` because there is no meaningful value to invent.
    /// Callers get the cookie from the multitransport request and hash it;
    /// `ironrdp-rdpeudp-tokio` does this for them.
    ///
    /// The server holds the same value and compares it against the client's
    /// SYN, which is the check 3.1.5.1.1 asks of it.
    pub cookie_hash: Option<[u8; 32]>,

    /// The protocol version the client SYN offers (MS-RDPEUDP 2.2.2.9).
    ///
    /// Version 3 selects MS-RDPEUDP2 and requires `cookie_hash`. Offering
    /// version 2 or 1 asks for the MS-RDPEUDP framing outright, which is what
    /// a server that only speaks those versions answers; the SYN then carries
    /// no cookie hash, as the specification requires.
    pub offer_version: UdpVersion,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            initial_sequence_number: 0,
            log_window_size: 6,
            upstream_mtu: 1232,
            downstream_mtu: 1232,
            idle_timeout: Duration::from_secs(65),
            keep_alive_interval: Duration::from_secs(8),
            cookie_hash: None,
            offer_version: UdpVersion::V3,
        }
    }
}

// ════════════════════════════════════════════════════════════════════
// Internal state
// ════════════════════════════════════════════════════════════════════

/// The RDP-UDP2 MTU.
///
/// [MS-RDPEUDP2] 1.5 fixes it: "The maximum transmission unit (MTU) size in
/// RDP-UDP2 transport layer is set to 1232 bytes." The v1 handshake still
/// negotiates `uUpStreamMtu` and `uDownStreamMtu` in the range 1132 to 1232,
/// so the effective limit is whichever of the two is smaller.
const RDPEUDP2_MTU: usize = 1232;

/// What a data packet spends on framing before any payload: the
/// PacketPrefixByte (1), the RDP-UDP2 header (2), the DataHeader (2) and the
/// DataBody's ChannelSeqNum (2).
const DATA_PACKET_OVERHEAD: usize = 7;

/// Room held back on every data packet for an acknowledgment riding along.
///
/// The largest is an ACK vector: three bytes fixed, four for the timestamp
/// block, and up to 127 entries, that being the limit of its 7-bit size field.
/// The cumulative form reaches 22 and cannot appear beside it, since 2.2.1.1
/// makes the two flags mutually exclusive. An AckOfAcks adds two more.
///
/// Reserving the worst case costs about a tenth of each packet on a link with
/// nothing to report. Measuring instead, and dropping the acknowledgment when
/// it would not fit, would buy that back at the cost of a second way for a
/// packet to be built; not worth it until something shows the throughput
/// matters. `a_full_data_packet_fits_the_mtu` checks this figure against the
/// encoders rather than leaving it as arithmetic in a comment.
const PIGGYBACK_RESERVE: usize = 134 + 2;

/// How many unanswered retransmits of a handshake datagram we tolerate
/// before closing.
///
/// [MS-RDPEUDP] 3.1.5.4.1 puts the cutoff at "at least three and no more
/// than five", so an endpoint may not give up earlier than three and must
/// have given up by five. Five is the friendliest conforming choice on a
/// link that is losing packets.
const HANDSHAKE_RETRANSMIT_LIMIT: u8 = 5;

/// How long a connection on the MS-RDPEUDP2 framing waits to hear from its peer before closing.
///
/// [MS-RDPEUDP2] 3.1.1.3 has the receiver send a keepalive at least every 16 seconds, and an endpoint that goes 16
/// seconds without one terminates the connection.
/// A peer that went away without a word is noticed this way only: UDP need not report anything, and an ICMP error the
/// operating system may surface for a closed port is not guaranteed.
const RDPEUDP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(16);

/// How many multiples of the send window's own capacity `send()` lets the
/// send buffer hold ahead of it before returning `SendBufferFull`.
///
/// Generous enough that writing well ahead of a slow or lossy link is not
/// mistaken for the unbounded growth this bound exists to catch: this
/// crate's own tests queue up to 4x a window's worth in one burst before
/// any of it drains.
const SEND_BUFFER_WINDOW_MULTIPLE: usize = 8;

/// Reserve the FEC header and optional AckOfAcks on all v1/v2 ACKs.
const V1_ACK_OVERHEAD: usize = 8 /* FEC */ + 4 /* AckOfAcks */;
/// Include the Source payload header and at least 32 runs, plus the
/// two-byte vector length and padding to a DWORD boundary.
const V1_DATA_OVERHEAD: usize = V1_ACK_OVERHEAD + 8 /* Source */ + 36 /* ACK vector */;

/// [MS-RDPEUDP 2.2.2.7 RDPUDP_ACK_VECTOR_HEADER Structure] uses whole DWORDs,
/// including the two-byte length. Each vector element is one byte. The
/// negotiated MTU bounds even a standalone ACK below the 2048-element limit.
///
/// [MS-RDPEUDP 2.2.2.7 RDPUDP_ACK_VECTOR_HEADER Structure]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeudp/56ab5c6b-92a9-46b7-b998-ca9e86fad728
fn v1_vector_capacity(bytes: usize) -> usize {
    const DWORD_BYTES: usize = 4;
    let padded = bytes / DWORD_BYTES * DWORD_BYTES;
    padded.saturating_sub(2 /* uAckVectorSize */)
}

/// MS-RDPEUDP 2.2.2.6: an ACK-of-ACKs SHOULD follow every 20 datagrams.
const V1_ACK_OF_ACKS_INTERVAL: u32 = 20;

/// Connection state in the handshake / lifecycle FSM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Client has sent SYN, waiting for SYN+ACK.
    SynSent,
    /// Server has received SYN and sent SYN+ACK, waiting for final ACK.
    SynReceived,
    /// Handshake complete, data transfer active.
    Established,
    /// Connection terminated.
    Closed,
}

/// An acknowledgment ready to go onto an outgoing packet.
///
/// The cumulative and vector forms are mutually exclusive: [MS-RDPEUDP2]
/// 2.2.1.1 says the ACKVEC flag "MUST NOT be set if the ACK flag is set".
struct Acknowledgement {
    flag: V2Flags,
    ack: Option<AckPayload>,
    ack_vector: Option<AckVectorPayload>,
}

/// Negotiated parameters from the handshake.
/// Which data-transfer framing the handshake settled on (MS-RDPEUDP 3.1.5.1.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireFormat {
    /// MS-RDPEUDP version 1 or 2: `RDPUDP_FEC_HEADER` datagrams. The two differ only
    /// in their minimum timers (2.2.2.9).
    V1 { version: u16 },
    /// MS-RDPEUDP2 (version 3).
    V2,
}

impl WireFormat {
    /// The framing a negotiated `UdpVersion` selects, per `uses_v2_wire_format()`.
    fn for_version(version: UdpVersion) -> Self {
        if version.uses_v2_wire_format() {
            Self::V2
        } else {
            Self::V1 { version: version.0 }
        }
    }
}

#[derive(Debug, Clone)]
struct NegotiatedParams {
    /// Our ISN (from our SYN).
    local_isn: u32,
    /// Remote ISN (from their SYN).
    remote_isn: u32,
    /// Negotiated MTU: min(upstream, downstream, remote_upstream, remote_downstream).
    mtu: u16,
    /// log2 of the window size.
    log_window_size: u8,
    /// Framing selected by the SYN+ACK.
    wire: WireFormat,
}

// ════════════════════════════════════════════════════════════════════
// Connection
// ════════════════════════════════════════════════════════════════════

/// RDPEUDP2 connection state machine.
///
/// Wires together all protocol components (send/receive windows,
/// congestion control, loss detection, RTT estimation, timers,
/// reliability controller) behind a sans-I/O polling API.
///
/// # Usage pattern
///
/// ```ignore
/// // Create
/// let mut conn = RdpeudpConnection::connect(config, now);
///
/// // Main loop:
/// // 1. Send the initial SYN
/// while let Some(transmit) = conn.poll_transmit() {
///     socket.send(&transmit.contents);
/// }
///
/// // 2. Receive packets
/// conn.handle_datagram(&mut incoming_bytes, now)?;
///
/// // 3. Check for events
/// while let Some(event) = conn.poll_event() {
///     match event {
///         Event::Connected => { /* handshake done */ }
///         Event::DataReceived(data) => { /* process data */ }
///         Event::ConnectionClosed => { break; }
///     }
/// }
///
/// // 4. Handle timeouts
/// if let Some(deadline) = conn.poll_timeout() {
///     // schedule wakeup at `deadline`
/// }
/// conn.handle_timeout(now);
/// ```
pub struct RdpeudpConnection {
    /// Which side we are.
    side: Side,

    /// Current lifecycle state.
    state: State,

    /// Configuration (immutable after construction).
    config: ConnectionConfig,

    /// Negotiated handshake parameters (populated during/after handshake).
    params: Option<NegotiatedParams>,

    // ── Data transfer components (initialized on Established) ──
    send_window: Option<SendWindow>,
    recv_window: Option<RecvWindow>,
    congestion: CongestionControl,
    loss_detector: LossDetector,
    reliability: ReliabilityController,
    rtt: RttEstimator,
    timers: TimerTable,

    /// Queued outgoing wire-format packets.
    pending_transmits: VecDeque<Transmit>,

    /// Queued events for the application.
    pending_events: VecDeque<Event>,

    /// Application data waiting to be packaged into packets.
    send_buffer: VecDeque<Vec<u8>>,

    /// Whether we need to send a standalone ACK (no data piggybacked).
    ack_pending: bool,

    /// The DataSeqNum we are waiting to see acknowledged, when the peer still
    /// needs telling.
    ///
    /// [MS-RDPEUDP2] 2.2.1.2.4 defines AckOfAcksSeqNum as "the sequence number
    /// the Sender is waiting to receive acknowledgment of", and 3.1.5.3 has
    /// the sender advertise it after declaring a loss, "so that the Receiver
    /// can stop waiting for any packets with lower sequence numbers to
    /// arrive".
    ///
    /// This is the only thing that can move a receiver past a packet we gave
    /// up on. The retransmission carries a fresh DataSeqNum, so the lost one
    /// is never filled, and 3.1.1.2.2 lets a receiver advance its lower bound
    /// only over received packets or on this payload. Without it the peer's
    /// window sits on the hole until it fills, and the connection stops
    /// carrying data one window later.
    ///
    /// Held as the full 64-bit value and truncated on the wire, so it can be
    /// compared against what the peer reports.
    pending_ack_of_acks: Option<u64>,

    /// The last handshake datagram we put on the wire, kept so it can go
    /// out again. [MS-RDPEUDP] 1.3.1 delivers the SYN, the SYN+ACK and the
    /// ACK by persistent retransmits whatever mode the transport is in.
    ///
    /// The client holds on to its final ACK after establishing, because a
    /// repeated SYN+ACK is the server saying it never arrived.
    handshake_datagram: Option<Vec<u8>>,

    /// How many times `handshake_datagram` has been retransmitted by the
    /// timer. Peer-prompted resends do not count: those got an answer.
    handshake_retransmits: u8,

    /// When the last handshake datagram (`handshake_datagram`) was first
    /// sent, for sampling the handshake round trip as the connection's
    /// first RTT estimate. `None` until the first SYN or SYN+ACK goes out.
    handshake_sent_at: Option<MonotonicInstant>,

    /// When the earliest currently-unacknowledged data arrived, `None` when
    /// nothing is owed an acknowledgment.
    ///
    /// Set the first time [`process_data`]/[`process_dummy_data`] has
    /// something new to acknowledge and [`Timer::AckDelay`] is not already
    /// armed, matching that timer's own arm condition. Read by
    /// [`build_ack_payload`]/[`build_ack_vector_payload`] to report the real
    /// `received_ts` and the real gap between receipt and acknowledgment,
    /// and cleared by [`commit_acknowledgement`] once that acknowledgment has
    /// actually gone out.
    ///
    /// [`process_data`]: RdpeudpConnection::process_data
    /// [`process_dummy_data`]: RdpeudpConnection::process_dummy_data
    /// [`build_ack_payload`]: RdpeudpConnection::build_ack_payload
    /// [`build_ack_vector_payload`]: RdpeudpConnection::build_ack_vector_payload
    /// [`commit_acknowledgement`]: RdpeudpConnection::commit_acknowledgement
    ack_delay_started_at: Option<MonotonicInstant>,

    /// Remote timestamp reference for reconstruction.
    remote_timestamp_ref: u64,

    /// Reusable wire encoding buffer.
    wire_buf: Vec<u8>,

    /// Next `snCoded` for a version 1/2 Source Packet (MS-RDPEUDP 3.1.5.1.4).
    v1_next_coded: u32,
    /// First Source Packet the peer has not confirmed via an AckOfAcks.
    /// Retired, contiguous slots above this floor still belong in subsequent
    /// ACK vectors, but their payloads and slot metadata can be freed.
    ///
    /// INVARIANT: the floor never exceeds the next undelivered Source
    /// number, so a reset cannot erase an unresolved gap.
    v1_ack_floor: u64,
    /// A truncated piggyback may need to repeat a previously sent full ACK.
    /// Limit that fallback to once per receive update during a send burst.
    v1_repeated_full_ack: bool,
    /// Deadline for combining further v1 gap reports. Later arrivals
    /// cannot extend this deadline while a gap remains open.
    v1_gap_until: Option<MonotonicInstant>,
    /// Datagrams sent since the last `RDPUDP_ACK_OF_ACKVECTOR_HEADER` (MS-RDPEUDP 2.2.2.6).
    v1_since_ack_of_acks: u32,
    /// A Congestion Notification was seen; the next Source Packet must carry CWR (MS-RDPEUDP 3.1.1.8).
    v1_cwr_pending: bool,
    /// When the sender last reduced its window for a CN; it reacts at most once per RTT.
    v1_last_cn_reaction: Option<MonotonicInstant>,
    /// The pending acknowledgement is being sent because the delayed-ACK timer fired (MS-RDPEUDP 3.1.6.3).
    v1_ack_delayed: bool,
    /// Diagnostics: retransmitted Source Packets, ACKs sent, datagrams and Source Packets received.
    v1_stats: V1Counters,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct V1Counters {
    retransmits: u64,
    acks_sent: u64,
    datagrams_in: u64,
    data_in: u64,
    data_out: u64,
}

/// A snapshot of the MS-RDPEUDP version 1/2 data path, for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V1Stats {
    pub version: u16,
    pub send_pending: usize,
    pub bytes_in_flight: u64,
    pub send_next_source: u64,
    pub send_lowest_pending: Option<u64>,
    pub retransmits: u64,
    pub data_out: u64,
    /// Datagrams with an ACK header, including piggybacks on Source Packets.
    pub acks_sent: u64,
    pub datagrams_in: u64,
    pub data_in: u64,
    pub recv_base: u64,
    pub recv_highest: u64,
    pub recv_reorder: usize,
    pub recv_has_gaps: bool,
    pub srtt_ms: Option<u64>,
    pub rto_ms: u64,
}

impl RdpeudpConnection {
    // ════════════════════════════════════════════════════════════════
    // Constructors
    // ════════════════════════════════════════════════════════════════

    /// Create a client-side connection and enqueue the initial SYN.
    ///
    /// After calling this, use `poll_transmit()` to retrieve the SYN
    /// datagram to send on the wire.
    ///
    /// Returns an error if `config.cookie_hash` is absent. The SYN advertises
    /// protocol version 3, which is what selects the MS-RDPEUDP2 data
    /// transfer this crate implements, and [MS-RDPEUDP] 2.2.2.9 requires the
    /// hash to accompany that version.
    pub fn connect(config: ConnectionConfig, now: MonotonicInstant) -> Result<Self, RdpeudpError> {
        if config.log_window_size > LOG_WINDOW_SIZE_MAX {
            return Err(RdpeudpError::invalid_state(
                "ConnectionConfig::log_window_size must be 0..=15",
            ));
        }

        if config.cookie_hash.is_none() && config.offer_version == UdpVersion::V3 {
            return Err(RdpeudpError::invalid_state(
                "connect without ConnectionConfig::cookie_hash, which a version 3 SYN must carry",
            ));
        }

        debug!(
            side = ?Side::Client,
            isn = config.initial_sequence_number,
            version = config.offer_version.0,
            upstream_mtu = config.upstream_mtu,
            downstream_mtu = config.downstream_mtu,
            log_window_size = config.log_window_size,
            "Starting handshake"
        );

        let mut conn = Self::new(Side::Client, config);
        conn.enqueue_syn(now);
        Ok(conn)
    }

    /// Create a server-side connection from a received SYN datagram.
    ///
    /// The caller has already decoded the V1 datagram and determined
    /// it's a SYN. This constructs the server state machine and
    /// enqueues the SYN+ACK response.
    ///
    /// Returns an error if the SYN datagram is malformed (missing
    /// SYN data or version negotiation).
    pub fn accept(
        config: ConnectionConfig,
        syn_datagram: &V1Datagram,
        now: MonotonicInstant,
    ) -> Result<Self, RdpeudpError> {
        if config.log_window_size > LOG_WINDOW_SIZE_MAX {
            return Err(RdpeudpError::invalid_state(
                "ConnectionConfig::log_window_size must be 0..=15",
            ));
        }

        let syn_data = syn_datagram
            .syn_data
            .as_ref()
            .ok_or_else(|| RdpeudpError::invalid_packet("accept", "SYN datagram missing SynData payload"))?;

        let syn_data_ex = syn_datagram
            .syn_data_ex
            .as_ref()
            .ok_or_else(|| RdpeudpError::invalid_packet("accept", "SYN datagram missing SynDataEx payload"))?;

        debug!(
            side = ?Side::Server,
            remote_isn = syn_data.initial_sequence_number,
            version = syn_data_ex.udp_ver.0,
            upstream_mtu = syn_data.upstream_mtu,
            downstream_mtu = syn_data.downstream_mtu,
            "Received SYN"
        );

        let expected_hash = config.cookie_hash.ok_or_else(|| {
            RdpeudpError::invalid_state(
                "accept without ConnectionConfig::cookie_hash, needed to check the client's SYN",
            )
        })?;

        // MS-RDPEUDP 1.7's negotiate-down MUST clause: a remote offering
        // anything at or above our own highest supported version (3,
        // including a value this crate does not otherwise recognize) settles
        // on that highest version rather than being refused. A remote
        // offering exactly version 1 or 2 settles there too, now that this
        // crate implements the MS-RDPEUDP data transfer alongside MS-RDPEUDP2.
        // Anything else (an offer below 3 that is not exactly 1 or 2) is not
        // a version this crate can serve.
        let mut negotiated_version = if syn_data_ex.udp_ver.0 >= UdpVersion::V3.0 {
            UdpVersion::V3
        } else if syn_data_ex.udp_ver == UdpVersion::V1 || syn_data_ex.udp_ver == UdpVersion::V2 {
            syn_data_ex.udp_ver
        } else {
            return Err(RdpeudpError::invalid_packet(
                "accept",
                "remote offered a protocol version this crate does not implement",
            ));
        };

        // 2.2.2.9: cookieHash accompanies a version 3 SYN and "MUST NOT be
        // present in any other case", so a version 1 or 2 offer has none to
        // check. 3.1.5.1.1 asks the server to confirm the hash on a version 3
        // SYN and says an invalid one MUST drop the connection to version 2
        // rather than refuse it.
        if negotiated_version == UdpVersion::V3 {
            let offered_hash = syn_data_ex
                .cookie_hash
                .ok_or_else(|| RdpeudpError::invalid_packet("accept", "version 3 SYN carries no cookieHash"))?;

            if offered_hash != expected_hash {
                negotiated_version = UdpVersion::V2;
            }
        }

        let wire = WireFormat::for_version(negotiated_version);

        let mut conn = Self::new(Side::Server, config);
        conn.state = State::SynReceived;

        let remote_isn = syn_data.initial_sequence_number;
        let local_isn = conn.config.initial_sequence_number;

        // Negotiate MTU: minimum of all advertised values
        let mtu = conn
            .config
            .upstream_mtu
            .min(conn.config.downstream_mtu)
            .min(syn_data.upstream_mtu)
            .min(syn_data.downstream_mtu);

        conn.params = Some(NegotiatedParams {
            local_isn,
            remote_isn,
            mtu,
            log_window_size: conn.config.log_window_size,
            wire,
        });

        debug!(
            isn = local_isn,
            remote_isn,
            mtu,
            version = ?negotiated_version,
            log_window_size = conn.config.log_window_size,
            "Accepted SYN"
        );

        conn.enqueue_syn_ack(remote_isn, negotiated_version, now);
        conn.timers.set(Timer::Idle, now + conn.idle_timeout());

        Ok(conn)
    }

    fn new(side: Side, config: ConnectionConfig) -> Self {
        Self {
            side,
            state: State::SynSent,
            config,
            params: None,
            send_window: None,
            recv_window: None,
            congestion: CongestionControl::new(),
            loss_detector: LossDetector::new(),
            reliability: ReliabilityController::new(),
            rtt: RttEstimator::new(),
            timers: TimerTable::new(),
            pending_transmits: VecDeque::new(),
            pending_events: VecDeque::new(),
            send_buffer: VecDeque::new(),
            ack_pending: false,
            pending_ack_of_acks: None,
            handshake_datagram: None,
            handshake_retransmits: 0,
            handshake_sent_at: None,
            ack_delay_started_at: None,
            remote_timestamp_ref: 0,
            wire_buf: Vec::with_capacity(1400),
            v1_next_coded: 0,
            v1_ack_floor: 0,
            v1_repeated_full_ack: false,
            v1_gap_until: None,
            v1_since_ack_of_acks: 0,
            v1_cwr_pending: false,
            v1_last_cn_reaction: None,
            v1_ack_delayed: false,
            v1_stats: V1Counters::default(),
        }
    }

    // ════════════════════════════════════════════════════════════════
    // Public API
    // ════════════════════════════════════════════════════════════════

    /// Enqueue application data for transmission.
    ///
    /// The data will be sent in the next `poll_transmit()` call,
    /// subject to congestion window availability.
    ///
    /// Returns an error if the connection is not established or the send
    /// buffer is full. Either way, the rejected `data` comes back with the
    /// error: for [`SendBufferFull`], the condition is transient, and a
    /// caller with somewhere to hold the bytes can retry once
    /// [`poll_transmit`] drains enough of the backlog for acknowledgements
    /// to open the window again.
    ///
    /// [`SendBufferFull`]: crate::error::RdpeudpErrorKind::SendBufferFull
    /// [`poll_transmit`]: Self::poll_transmit
    pub fn send(&mut self, data: Vec<u8>) -> Result<(), SendError> {
        match self.state {
            State::Established => {}
            State::Closed => {
                trace!(len = data.len(), "Send rejected, connection closed");
                return Err(SendError {
                    error: RdpeudpError::connection_closed("send"),
                    data,
                });
            }
            _ => {
                trace!(len = data.len(), state = ?self.state, "Send rejected, connection not established");
                return Err(SendError {
                    error: RdpeudpError::invalid_state("send"),
                    data,
                });
            }
        }

        let max_payload = self.max_payload();

        // Bounded at the send window's own capacity: past that, nothing
        // queued here can drain any faster than the window already allows,
        // so holding more only grows memory under sustained congestion or an
        // unresponsive peer. Checked whole against every chunk this call
        // would add before pushing any of them, since pushing part of a
        // split chunk set and rejecting the rest would corrupt the byte
        // stream the receiving end reassembles.
        let max_entries = SEND_BUFFER_WINDOW_MULTIPLE * (1usize << usize::from(self.config.log_window_size));
        let chunks_needed = data.len().div_ceil(max_payload).max(1);
        if self.send_buffer.len() + chunks_needed > max_entries {
            trace!(
                len = data.len(),
                chunks_needed,
                send_buffer_len = self.send_buffer.len(),
                max_entries,
                "Send rejected, send buffer full"
            );
            return Err(SendError {
                error: RdpeudpError::send_buffer_full("send"),
                data,
            });
        }

        if data.len() <= max_payload {
            self.send_buffer.push_back(data);
            return Ok(());
        }

        // Split rather than reject. The caller here is a TLS session writing a
        // byte stream: it has no message boundaries to preserve and no notion
        // of what fits in a datagram, and the receiving end concatenates
        // whatever arrives before handing it back to TLS.
        trace!(
            len = data.len(),
            chunks_needed, max_payload, "Split send data into chunks"
        );
        for chunk in data.chunks(max_payload) {
            self.send_buffer.push_back(chunk.to_vec());
        }

        Ok(())
    }

    /// The largest payload this connection will put in one packet.
    ///
    /// [MS-RDPEUDP2] has no segmentation. 3.1.1.2.4.2 has the receiver strip
    /// the ChannelSeqNum and forward "the rest of the data payload to the
    /// upper layer immediately", and the format carries no first or last
    /// marker to reassemble by, so a packet's payload arrives whole or not at
    /// all. Anything longer has to be split before it becomes packets, which
    /// is what [`send`] does.
    ///
    /// [`send`]: Self::send
    pub fn max_payload(&self) -> usize {
        if let Some(params) = self.params.as_ref().filter(|p| matches!(p.wire, WireFormat::V1 { .. })) {
            return usize::from(params.mtu).saturating_sub(V1_DATA_OVERHEAD).max(1);
        }

        let mtu = self
            .params
            .as_ref()
            .map_or(RDPEUDP2_MTU, |params| usize::from(params.mtu).min(RDPEUDP2_MTU));

        mtu.saturating_sub(DATA_PACKET_OVERHEAD + PIGGYBACK_RESERVE).max(1)
    }

    /// Process a received wire-format datagram.
    ///
    /// For v1 (handshake) datagrams, pass the raw UDP payload bytes.
    /// For v2 (data) packets, pass the raw UDP payload including the
    /// PacketPrefixByte framing.
    ///
    /// The `wire` slice must be mutable because `decode_with_prefix`
    /// performs an in-place byte swap.
    pub fn handle_datagram(&mut self, wire: &mut [u8], now: MonotonicInstant) -> Result<(), RdpeudpError> {
        if self.state == State::Closed {
            trace!(len = wire.len(), "Datagram received on closed connection");
            return Err(RdpeudpError::connection_closed("handle datagram"));
        }

        // Reset idle timer on any received packet
        self.timers.set(Timer::Idle, now + self.idle_timeout());

        let state = self.state;
        let result = match self.state {
            State::SynSent => self.handle_syn_ack(wire, now),
            State::SynReceived => self.handle_final_ack(wire, now),
            State::Established => {
                // A server that missed our final ACK repeats its SYN+ACK, in
                // the v1 format, long after we have moved on to v2.
                if self.is_repeated_syn_ack(wire) {
                    debug!("Server repeated SYN+ACK, resending final ACK");
                    self.resend_handshake_datagram();
                    return Ok(());
                }

                if self.wire_is_v1() {
                    self.handle_v1_datagram(wire, now)
                } else {
                    self.handle_v2_packet(wire, now)
                }
            }
            State::Closed => Err(RdpeudpError::connection_closed("handle datagram")),
        };
        if let Err(error) = &result {
            debug!(?error, ?state, len = wire.len(), "Rejected datagram");
        }
        result
    }

    /// Whether `wire` is the server repeating the SYN+ACK we already
    /// answered.
    ///
    /// v1 and v2 datagrams share no framing and no discriminator, so this
    /// leans on the initial sequence number: a v2 data packet would have to
    /// carry the exact 32-bit value the server opened with, at the offset
    /// SYNDATA occupies, to be mistaken for one.
    fn is_repeated_syn_ack(&self, wire: &[u8]) -> bool {
        if self.side != Side::Client {
            return false;
        }

        let Some(params) = self.params.as_ref() else {
            return false;
        };

        // Read the fixed header on its own first. This runs for every
        // datagram the connection receives once established, and a full v1
        // parse of arbitrary bytes can allocate an ACK vector of up to 65535
        // elements before deciding they were never a SYN+ACK.
        let Ok(header) = decode::<FecHeader>(wire) else {
            return false;
        };

        if !header.flags.contains(V1Flags::SYN | V1Flags::ACK) {
            return false;
        }

        let Ok(datagram) = decode::<V1Datagram>(wire) else {
            return false;
        };

        datagram
            .syn_data
            .is_some_and(|syn_data| syn_data.initial_sequence_number == params.remote_isn)
    }

    /// Retrieve the next outgoing packet to send on the wire.
    ///
    /// Returns `None` when there are no more packets to send.
    /// The caller should call this in a loop until it returns `None`.
    ///
    /// This method also generates new data packets from the send
    /// buffer when congestion window budget is available, processes
    /// retransmissions, and sends standalone ACKs.
    pub fn poll_transmit(&mut self, now: MonotonicInstant) -> Option<Transmit> {
        // A closed connection has nothing left to say. Returning early also
        // keeps the handshake branch below from arming the keep-alive timer
        // after `close` cleared it: `handle_timeout` returns early once closed,
        // so a timer armed here would stay due forever and a caller polling
        // the deadline without checking `is_closed` would spin.
        if self.state == State::Closed {
            return None;
        }

        // First, drain pre-built handshake packets and extended ACKs.
        if let Some(t) = self.pending_transmits.pop_front() {
            trace!(len = t.contents.len(), "Sent queued datagram");
            self.timers.set(Timer::KeepAlive, now + self.config.keep_alive_interval);
            return Some(t);
        }

        if self.state != State::Established {
            return None;
        }

        // Priority order:
        // 1. Retransmissions (reliability queue)
        // 2. New data from send buffer
        // 3. Standalone ACK (if needed)
        // 4. Keep-alive probe

        // Try retransmissions
        if let Some(transmit) = self.try_retransmit(now) {
            self.timers.set(Timer::KeepAlive, now + self.config.keep_alive_interval);
            return Some(transmit);
        }

        // Try new data
        if let Some(transmit) = self.try_send_new_data(now) {
            self.timers.set(Timer::KeepAlive, now + self.config.keep_alive_interval);
            return Some(transmit);
        }

        // Standalone ACK
        if self.ack_pending {
            if let Some(transmit) = self.build_standalone_ack(now) {
                self.ack_pending = false;
                self.timers.clear(Timer::AckDelay);
                self.timers.set(Timer::KeepAlive, now + self.config.keep_alive_interval);
                return Some(transmit);
            }
        }

        None
    }

    /// The next time the caller should invoke `handle_timeout()`.
    ///
    /// Returns `None` if no timers are active.
    pub fn poll_timeout(&self) -> Option<MonotonicInstant> {
        self.timers.next_deadline()
    }

    /// Process expired timers at the current time.
    ///
    /// The caller should invoke this when `now >= poll_timeout()`.
    pub fn handle_timeout(&mut self, now: MonotonicInstant) {
        if self.state == State::Closed {
            return;
        }

        let expired: Vec<Timer> = self.timers.expired(now).collect();

        for timer in expired {
            // The idle timer closes the connection, and `close` clears every
            // timer. Handlers later in this list would otherwise still run and
            // re-arm their own timer on a connection that is already gone,
            // leaving a deadline `handle_timeout` will never service because
            // it returns early once closed. A caller that polls the deadline
            // without checking `is_closed` first would then spin.
            if self.state == State::Closed {
                break;
            }

            match timer {
                Timer::Retransmit => self.handle_retransmit_timeout(now),
                Timer::AckDelay => self.handle_ack_delay_timeout(now),
                Timer::Idle => self.handle_idle_timeout(),
                Timer::KeepAlive => self.handle_keep_alive_timeout(now),
            }
        }
    }

    /// Retrieve the next event for the application layer.
    ///
    /// Returns `None` when there are no more events.
    pub fn poll_event(&mut self) -> Option<Event> {
        self.pending_events.pop_front()
    }

    /// Initiate a graceful close of the connection.
    pub fn close(&mut self) {
        if self.state != State::Closed {
            debug!(side = ?self.side, previous_state = ?self.state, "Connection closed");
            self.state = State::Closed;
            self.timers.clear(Timer::Retransmit);
            self.timers.clear(Timer::AckDelay);
            self.timers.clear(Timer::Idle);
            self.timers.clear(Timer::KeepAlive);
            self.pending_events.push_back(Event::ConnectionClosed);
        }
    }

    /// Whether the connection is fully established and ready for data.
    pub fn is_established(&self) -> bool {
        self.state == State::Established
    }

    /// Whether the connection has been closed.
    pub fn is_closed(&self) -> bool {
        self.state == State::Closed
    }

    /// Current smoothed RTT estimate, if available.
    pub fn srtt(&self) -> Option<Duration> {
        self.rtt.srtt()
    }

    /// Current retransmission timeout.
    pub fn rto(&self) -> Duration {
        self.effective_rto()
    }

    /// How long the peer may stay silent before the connection closes.
    ///
    /// The configured timeout, capped at the 16 seconds [MS-RDPEUDP2] 3.1.1.3 allows once the connection exchanges
    /// data in that framing.
    /// The handshake keeps the configured timeout, so that its own retransmit limit (MS-RDPEUDP 3.1.5.2) decides when
    /// an unanswered SYN or SYN+ACK gives up.
    fn idle_timeout(&self) -> Duration {
        let rdpeudp2 = matches!(self.params.as_ref().map(|p| p.wire), Some(WireFormat::V2));
        if self.state == State::Established && rdpeudp2 {
            self.config.idle_timeout.min(RDPEUDP2_KEEPALIVE_TIMEOUT)
        } else {
            self.config.idle_timeout
        }
    }

    /// The retransmit timeout with the negotiated version's floor applied
    /// (MS-RDPEUDP 3.1.6.1): 500 ms for version 1, 300 ms for version 2.
    fn effective_rto(&self) -> Duration {
        Self::apply_rto_floor(self.params.as_ref().map(|p| p.wire), self.rtt.rto())
    }

    fn apply_rto_floor(wire: Option<WireFormat>, rto: Duration) -> Duration {
        match wire {
            Some(WireFormat::V1 { version }) if version < 2 => rto.max(Duration::from_millis(500)),
            Some(WireFormat::V1 { .. }) => rto.max(Duration::from_millis(300)),
            _ => rto,
        }
    }

    fn wire_is_v1(&self) -> bool {
        matches!(self.params.as_ref().map(|p| p.wire), Some(WireFormat::V1 { .. }))
    }

    /// Negotiated MTU (maximum payload per packet), if handshake is complete.
    pub fn mtu(&self) -> Option<u16> {
        self.params.as_ref().map(|p| p.mtu)
    }

    /// Diagnostics for the MS-RDPEUDP version 1/2 data path; `None` on MS-RDPEUDP2.
    pub fn v1_stats(&self) -> Option<V1Stats> {
        let params = self.params.as_ref()?;
        let WireFormat::V1 { version } = params.wire else {
            return None;
        };
        let send_window = self.send_window.as_ref()?;
        let recv_window = self.recv_window.as_ref()?;
        Some(V1Stats {
            version,
            send_pending: send_window.pending_entries().count(),
            bytes_in_flight: send_window.bytes_in_flight(),
            send_next_source: send_window.next_channel_seq(),
            send_lowest_pending: send_window.pending_entries().map(|e| e.channel_seq).min(),
            retransmits: self.v1_stats.retransmits,
            data_out: self.v1_stats.data_out,
            acks_sent: self.v1_stats.acks_sent,
            datagrams_in: self.v1_stats.datagrams_in,
            data_in: self.v1_stats.data_in,
            recv_base: recv_window.base_seq(),
            recv_highest: recv_window.highest_seq(),
            recv_reorder: recv_window.reorder_buf_len(),
            recv_has_gaps: recv_window.has_gaps(),
            srtt_ms: self
                .rtt
                .srtt()
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            rto_ms: u64::try_from(self.effective_rto().as_millis()).unwrap_or(u64::MAX),
        })
    }

    /// Arms the ACK delay timer unless it is already running, so a pending
    /// acknowledgement goes out within the delay even if no data follows.
    fn arm_ack_delay(&mut self, now: MonotonicInstant) {
        if !self.timers.is_set(Timer::AckDelay) {
            let ack_delay = self.ack_delay_timeout();
            trace!(ack_delay_ms = ack_delay.as_millis(), "Armed ACK delay timer");
            self.timers.set(Timer::AckDelay, now + ack_delay);
            self.ack_delay_started_at = Some(now);
        }
    }

    /// The ACK delay timeout to use right now.
    ///
    /// [MS-RDPEUDP2] 3.1.5.2 gives the receiver's assumed default as "half
    /// the round trip time", with no floor or ceiling of its own for the
    /// RDP-UDP2 wire format. [MS-RDPEUDP] 3.1.6.3 gives the VERSION_2 analog
    /// for the v1 wire format a concrete shape, "50 ms or half the RTT,
    /// whichever is longer, up to a maximum of 200 ms"; that formula is used
    /// here as the closest available spec anchor for what RDPEUDP2's own
    /// silence on the floor and ceiling should mean, not as a v2-spec
    /// requirement in its own right.
    ///
    /// Falls back to the floor when no RTT sample exists yet. In practice
    /// this is only reachable when the handshake's own sample was skipped by
    /// Karn's algorithm (`sample_handshake_rtt`) because the handshake
    /// datagram was retransmitted.
    fn ack_delay_timeout(&self) -> Duration {
        const FLOOR: Duration = Duration::from_millis(50);
        const CEILING: Duration = Duration::from_millis(200);

        // MS-RDPEUDP 3.1.6.3: version 1 delays exactly 200 ms; version 2 uses
        // max(50 ms, RTT/2) capped at 200 ms, which MS-RDPEUDP2 also does.
        if let Some(NegotiatedParams {
            wire: WireFormat::V1 { version },
            ..
        }) = self.params.as_ref()
        {
            if *version < 2 {
                return CEILING;
            }
        }

        match self.rtt.srtt() {
            Some(srtt) => (srtt / 2).clamp(FLOOR, CEILING),
            None => FLOOR,
        }
    }

    // ════════════════════════════════════════════════════════════════
    // Handshake: SYN generation
    // ════════════════════════════════════════════════════════════════

    /// Build and enqueue the client SYN datagram.
    fn enqueue_syn(&mut self, now: MonotonicInstant) {
        let datagram = V1Datagram {
            header: FecHeader {
                sn_source_ack: 0xFFFF_FFFF, // No prior packet to ACK
                receive_window_size: 1u16 << u16::from(self.config.log_window_size),
                flags: V1Flags::SYN | V1Flags::SYNEX,
            },
            ack_vector: None,
            ack_of_acks: None,
            syn_data: Some(SynDataPayload {
                initial_sequence_number: self.config.initial_sequence_number,
                upstream_mtu: self.config.upstream_mtu,
                downstream_mtu: self.config.downstream_mtu,
            }),
            correlation_id: None,
            syn_data_ex: Some(SynDataExPayload {
                syn_ex_flags: SynExFlags::VERSION_INFO_VALID,
                // Version 3 is what selects the MS-RDPEUDP2 data transfer
                // (1.3.2.2). Version 2 is the same v1 data transfer with
                // shorter timers, so advertising it and then speaking v2
                // framing leaves the peer unable to parse anything.
                udp_ver: self.config.offer_version,
                // 2.2.2.9: mandatory with version 3 in a client SYN.
                // `connect` refuses to build a connection without it.
                cookie_hash: if self.config.offer_version == UdpVersion::V3 {
                    self.config.cookie_hash
                } else {
                    None
                },
            }),
            data: None,
        };

        if !self.enqueue_handshake(&datagram) {
            return;
        }
        self.handshake_sent_at = Some(now);
        debug!(
            isn = self.config.initial_sequence_number,
            version = self.config.offer_version.0,
            "Queued SYN"
        );

        self.timers.set(Timer::Retransmit, now + self.effective_rto());
        self.timers.set(Timer::Idle, now + self.idle_timeout());
    }

    /// Build and enqueue the server SYN+ACK datagram.
    fn enqueue_syn_ack(&mut self, remote_isn: u32, negotiated_version: UdpVersion, now: MonotonicInstant) {
        let datagram = V1Datagram {
            header: FecHeader {
                sn_source_ack: remote_isn,
                receive_window_size: 1u16 << u16::from(self.config.log_window_size),
                flags: V1Flags::SYN | V1Flags::ACK | V1Flags::SYNEX,
            },
            // A SYN+ACK acknowledges the client's SYN through snSourceAck
            // alone (3.1.5.1.3); no ACK vector goes on the wire.
            ack_vector: None,
            ack_of_acks: None,
            syn_data: Some(SynDataPayload {
                initial_sequence_number: self.config.initial_sequence_number,
                upstream_mtu: self.config.upstream_mtu,
                downstream_mtu: self.config.downstream_mtu,
            }),
            correlation_id: None,
            syn_data_ex: Some(SynDataExPayload {
                syn_ex_flags: SynExFlags::VERSION_INFO_VALID,
                // 3.1.5.1.1: "the highest version supported by both
                // endpoints", per the negotiate-down decision `accept` above
                // already made; not unconditionally our own maximum.
                udp_ver: negotiated_version,
                // 2.2.2.9 puts the hash in the client's SYN and nowhere else:
                // "It MUST NOT be present in any other case."
                cookie_hash: None,
            }),
            data: None,
        };

        if !self.enqueue_handshake(&datagram) {
            return;
        }
        self.handshake_sent_at = Some(now);
        debug!(
            isn = self.config.initial_sequence_number,
            remote_isn,
            version = ?negotiated_version,
            "Queued SYN+ACK"
        );

        self.timers.set(Timer::Retransmit, now + self.effective_rto());
    }

    /// Queue a handshake datagram and keep a copy for retransmission.
    ///
    /// These datagrams have a fixed shape, so the encode cannot fail in
    /// practice. If it somehow does there is no handshake to be had, and
    /// silently dropping the packet would leave the caller waiting on a
    /// connection that will never answer.
    ///
    /// Returns whether the datagram was queued. Callers must not arm timers
    /// when it was not: `close` has just cleared them, and re-arming leaves
    /// a deadline that `handle_timeout` returns early from without ever
    /// clearing.
    #[must_use]
    fn enqueue_handshake(&mut self, datagram: &V1Datagram) -> bool {
        let bytes = match encode_vec(datagram) {
            Ok(bytes) => bytes,
            Err(error) => {
                warn!(?error, "Failed to encode handshake datagram, closing");
                self.close();
                return false;
            }
        };

        self.pending_transmits.push_back(Transmit {
            contents: bytes.clone(),
        });
        self.handshake_datagram = Some(bytes);
        self.handshake_retransmits = 0;

        true
    }

    /// Put the last handshake datagram back on the wire because the peer
    /// repeated the one before it, so ours went missing.
    ///
    /// Not counted against `HANDSHAKE_RETRANSMIT_LIMIT`: that limit counts
    /// datagrams sent "without a response" (3.1.5.4.1), and this one is a
    /// response.
    fn resend_handshake_datagram(&mut self) {
        if let Some(datagram) = self.handshake_datagram.as_ref() {
            self.pending_transmits.push_back(Transmit {
                contents: datagram.clone(),
            });
        }
    }

    // ════════════════════════════════════════════════════════════════
    // Handshake: receiving
    // ════════════════════════════════════════════════════════════════

    /// Client receives SYN+ACK from server.
    fn handle_syn_ack(&mut self, wire: &[u8], now: MonotonicInstant) -> Result<(), RdpeudpError> {
        let datagram: V1Datagram = decode(wire).map_err(RdpeudpError::decode)?;

        // Must have SYN + ACK flags
        if !datagram.header.flags.contains(V1Flags::SYN | V1Flags::ACK) {
            return Err(RdpeudpError::invalid_packet(
                "handle SYN+ACK",
                "expected SYN+ACK during handshake",
            ));
        }

        let syn_data = datagram
            .syn_data
            .as_ref()
            .ok_or_else(|| RdpeudpError::invalid_packet("handle SYN+ACK", "SYN+ACK missing SynData"))?;

        let syn_data_ex = datagram
            .syn_data_ex
            .as_ref()
            .ok_or_else(|| RdpeudpError::invalid_packet("handle SYN+ACK", "SYN+ACK missing SynDataEx"))?;

        // 3.1.5.1.1: the version in the SYN+ACK is "the highest version
        // supported by both endpoints", and per 3.1.5.1.3 that is the version
        // both MUST then use. Version 3 selects the MS-RDPEUDP2 framing; 1 and
        // 2 select the MS-RDPEUDP one, which this crate also implements for
        // reliable transport. Anything else is not a version this crate
        // speaks, and a selection above what our SYN offered is not one the
        // peer could have found on both sides; refuse both rather than map
        // them onto framing and timers chosen by default.
        let selected = syn_data_ex.udp_ver;
        if ![UdpVersion::V1, UdpVersion::V2, UdpVersion::V3].contains(&selected) {
            return Err(RdpeudpError::invalid_packet(
                "handle SYN+ACK",
                "SYN+ACK selected a protocol version this crate does not implement",
            ));
        }
        if selected.0 > self.config.offer_version.0 {
            return Err(RdpeudpError::invalid_packet(
                "handle SYN+ACK",
                "SYN+ACK selected a protocol version above the one the SYN offered",
            ));
        }
        let wire = WireFormat::for_version(selected);

        let local_isn = self.config.initial_sequence_number;
        let remote_isn = syn_data.initial_sequence_number;

        let mtu = self
            .config
            .upstream_mtu
            .min(self.config.downstream_mtu)
            .min(syn_data.upstream_mtu)
            .min(syn_data.downstream_mtu);

        debug!(
            remote_isn,
            version = selected.0,
            ?wire,
            mtu,
            "Received SYN+ACK, negotiated version"
        );

        self.params = Some(NegotiatedParams {
            local_isn,
            remote_isn,
            mtu,
            log_window_size: self.config.log_window_size,
            wire,
        });

        // Sample before enqueuing the final ACK. `enqueue_final_ack` calls
        // `enqueue_handshake`, which resets `handshake_retransmits` to 0 for
        // the new datagram; doing that first would erase whether the SYN
        // this SYN+ACK answers was itself retransmitted, defeating the
        // Karn's-algorithm check `sample_handshake_rtt` relies on.
        self.sample_handshake_rtt(now);

        // Send final ACK to complete handshake
        self.enqueue_final_ack(remote_isn);

        // Transition to established
        self.transition_to_established(now, datagram.header.receive_window_size);

        Ok(())
    }

    /// Server receives the client's final ACK.
    fn handle_final_ack(&mut self, wire: &[u8], now: MonotonicInstant) -> Result<(), RdpeudpError> {
        let datagram: V1Datagram = decode(wire).map_err(RdpeudpError::decode)?;

        // The client repeats its SYN when our SYN+ACK goes missing. Answer it
        // again rather than reading it as a protocol violation.
        if datagram.header.flags.contains(V1Flags::SYN) {
            debug!("Client repeated SYN, resending SYN+ACK");
            self.resend_handshake_datagram();
            return Ok(());
        }

        if !datagram.header.flags.contains(V1Flags::ACK) {
            return Err(RdpeudpError::invalid_packet(
                "handle final ACK",
                "expected ACK during handshake",
            ));
        }

        // The final ACK acknowledges our SYN+ACK, the datagram numbered with our
        // initial sequence number, so that is its snSourceAck. Any other value
        // does not answer this handshake: ignore it and keep waiting.
        let local_isn = self.params.as_ref().map(|params| params.local_isn);
        if local_isn != Some(datagram.header.sn_source_ack) {
            debug!(
                sn_source_ack = datagram.header.sn_source_ack,
                ?local_isn,
                "Ignoring an ACK that does not acknowledge our SYN+ACK"
            );
            return Ok(());
        }

        debug!("Received final ACK");

        self.sample_handshake_rtt(now);

        self.transition_to_established(now, datagram.header.receive_window_size);
        Ok(())
    }

    /// Build and enqueue the client's final ACK.
    fn enqueue_final_ack(&mut self, remote_isn: u32) {
        let datagram = V1Datagram {
            header: FecHeader {
                sn_source_ack: remote_isn,
                receive_window_size: 1u16 << u16::from(self.config.log_window_size),
                flags: V1Flags::ACK,
            },
            ack_vector: Some(V1AckVectorHeader {
                elements: vec![V1AckVectorElement {
                    state: VectorElementState::DatagramReceived,
                    // One datagram (the SYN+ACK): wire runs are count - 1, see
                    // process_v1_acknowledgement.
                    length: 0,
                }],
            }),
            ack_of_acks: None,
            syn_data: None,
            correlation_id: None,
            syn_data_ex: None,
            data: None,
        };

        if self.enqueue_handshake(&datagram) {
            debug!(remote_isn, "Queued final ACK");
        }
    }

    /// Sample the handshake round trip as the connection's first RTT
    /// estimate, from whichever handshake datagram we last sent and are
    /// now getting the answer to.
    ///
    /// Skipped if that datagram was retransmitted: Karn's algorithm (RFC
    /// 6298 Section 3) forbids RTT samples from retransmitted segments,
    /// since it is ambiguous which transmission this answer corresponds to.
    fn sample_handshake_rtt(&mut self, now: MonotonicInstant) {
        if self.handshake_retransmits != 0 {
            debug!(
                handshake_retransmits = self.handshake_retransmits,
                "Skipped handshake RTT sample, datagram was retransmitted"
            );
            return;
        }
        if let Some(sent_at) = self.handshake_sent_at {
            self.rtt.update(now.duration_since(sent_at));
        }
    }

    // ════════════════════════════════════════════════════════════════
    // State transitions
    // ════════════════════════════════════════════════════════════════

    /// Transition from handshake to established state.
    ///
    /// Initializes all data transfer components (windows, timers).
    /// `peer_receive_window` is the `uReceiveWindowSize` of the handshake datagram that completes the handshake.
    fn transition_to_established(&mut self, now: MonotonicInstant, peer_receive_window: u16) {
        self.state = State::Established;
        self.timers.clear(Timer::Retransmit);

        // The client keeps its final ACK: nothing acknowledges that ACK, so
        // the only sign it was lost is the server repeating its SYN+ACK. The
        // server, having just received that ACK, has nothing left to repeat.
        if self.side == Side::Server {
            self.handshake_datagram = None;
        }

        let params = self
            .params
            .as_ref()
            .expect("params must be set before transitioning to established");

        // Data sequence numbers start at ISN + 1
        let local_initial_data_seq = u64::from(params.local_isn) + 1;
        let remote_initial_data_seq = u64::from(params.remote_isn) + 1;

        // MS-RDPEUDP2 numbers channel data from 1. MS-RDPEUDP (3.1.1.2) has a single
        // Source sequence space starting at the ISN + 1, so both windows use it.
        let (local_initial_channel_seq, remote_initial_channel_seq) = match params.wire {
            WireFormat::V1 { .. } => (local_initial_data_seq, remote_initial_data_seq),
            WireFormat::V2 => (1u64, 1u64),
        };
        if let WireFormat::V1 { .. } = params.wire {
            self.v1_next_coded = params.local_isn.wrapping_add(1);
            self.v1_ack_floor = remote_initial_data_seq;
        }

        debug!(
            side = ?self.side,
            wire = ?params.wire,
            mtu = params.mtu,
            isn = params.local_isn,
            remote_isn = params.remote_isn,
            log_window_size = params.log_window_size,
            "Connection established"
        );

        let mut send_window = SendWindow::new(
            local_initial_data_seq,
            local_initial_channel_seq,
            params.log_window_size,
        );
        // MS-RDPEUDP 3.1.1.7: the peer's uReceiveWindowSize bounds what may
        // be outstanding. MS-RDPEUDP2 has no such header field.
        if let WireFormat::V1 { .. } = params.wire {
            send_window.set_peer_window(peer_receive_window);
        }
        self.send_window = Some(send_window);

        self.recv_window = Some(RecvWindow::new(
            remote_initial_data_seq,
            remote_initial_channel_seq,
            params.log_window_size,
        ));

        self.timers.set(Timer::Idle, now + self.idle_timeout());
        self.timers.set(Timer::KeepAlive, now + self.config.keep_alive_interval);

        self.pending_events.push_back(Event::Connected);
    }

    // ════════════════════════════════════════════════════════════════
    // V2 packet handling (established state)
    // ════════════════════════════════════════════════════════════════

    /// Process a v2 wire-format packet (with prefix byte framing).
    fn handle_v2_packet(&mut self, wire: &mut [u8], now: MonotonicInstant) -> Result<(), RdpeudpError> {
        let (prefix, packet_bytes) = decode_with_prefix(wire).map_err(RdpeudpError::prefix)?;

        let packet: V2Packet = decode(packet_bytes).map_err(RdpeudpError::decode)?;

        trace!(
            flags = ?packet.header.flags,
            dummy = prefix.is_dummy(),
            "Received v2 packet"
        );

        // Process ACK payload (cumulative acknowledgment)
        if let Some(ref ack) = packet.ack {
            self.process_ack(ack, &packet.header, now);
        }

        // Process AckVector (selective acknowledgment with gaps)
        if let Some(ref ack_vector) = packet.ack_vector {
            self.process_ack_vector(ack_vector, &packet.header, now);
        }

        // Process AckOfAcks (advance recv window base)
        if let Some(ref aoa) = packet.ack_of_acks {
            self.process_ack_of_acks(aoa);
        }

        // Process data payload
        if let (Some(dh), Some(db)) = (&packet.data_header, &packet.data_body) {
            if prefix.is_dummy() {
                // [MS-RDPEUDP2] 3.1.1.1.5: a dummy packet "is treated as a
                // normal RDP-UDP2 packet by the UDP transport", so it still
                // occupies its sequence number and gets acknowledged, but
                // "the contents MUST be ignored by higher layers using the
                // UDP transport".
                self.process_dummy_data(dh, now);
            } else {
                self.process_data(dh, db, now);
            }
        }

        Ok(())
    }

    /// Process a cumulative ACK payload.
    fn process_ack(&mut self, ack: &AckPayload, _header: &V2Header, now: MonotonicInstant) {
        let send_window = match self.send_window.as_mut() {
            Some(sw) => sw,
            None => return,
        };

        // Update remote timestamp reference from the received timestamp
        self.remote_timestamp_ref = seq::reconstruct_timestamp(ack.received_ts, self.remote_timestamp_ref);

        // Reconstruct the full 64-bit DataSeqNum from the 16-bit wire value
        let reference = send_window.next_data_seq().saturating_sub(1);
        let acked_seq = seq::reconstruct_seq(ack.seq_num, reference);

        // A peer cannot legitimately acknowledge a DataSeqNum that was never
        // assigned. Accepting one anyway would let `mark_received_through`
        // drain every currently outstanding entry as if it had been
        // delivered, discarding real in-flight application data on a single
        // malformed or hostile ACK.
        if acked_seq >= send_window.next_data_seq() {
            debug!(
                acked_seq,
                next_data_seq = send_window.next_data_seq(),
                "Ignored ACK for a DataSeqNum never sent"
            );
            return;
        }

        // Time the acknowledged packet before acknowledging it. Resolving an
        // entry drains it off the front of the window, so looking it up
        // afterwards finds nothing and no RTT sample is ever taken: the
        // estimator stays empty and the RTO sits at its initial value for
        // the life of the connection.
        //
        // Karn's algorithm: only packets that went out once can be timed.
        let elapsed = send_window
            .get_by_data_seq(acked_seq)
            .filter(|entry| entry.transmit_count == 1)
            .map(|entry| now.duration_since(entry.sent_at));

        // The ACK seq_num is the highest sequentially received DataSeqNum, so
        // everything at or below it is acknowledged.
        let newly_acked_bytes = send_window.mark_received_through(acked_seq);
        trace!(acked_seq, newly_acked_bytes, "Processed cumulative ACK");

        if let Some(elapsed) = elapsed {
            let ack_gap = Duration::from_millis(u64::from(ack.send_ack_time_gap));
            if let Some(rtt_sample) = elapsed.checked_sub(ack_gap) {
                self.rtt.update(rtt_sample);
            } else {
                trace!(
                    elapsed_ms = elapsed.as_millis(),
                    ack_gap_ms = ack_gap.as_millis(),
                    "Discarded RTT sample, ACK delay exceeds elapsed time"
                );
            }
        }

        // Congestion window growth
        if newly_acked_bytes > 0 {
            self.congestion.on_ack(newly_acked_bytes);
        }

        // Run loss detection after processing the ACK
        self.run_loss_detection(now);

        // New data acknowledged retires the packet the timer's deadline was
        // set for, so a still-outstanding later packet would otherwise be
        // measured against a deadline meant for something else and can be
        // declared lost within milliseconds instead of a full RTO. Clearing
        // only on real progress, never on a duplicate ACK, is what keeps a
        // peer from postponing loss detection indefinitely by repeating one.
        if newly_acked_bytes > 0 {
            self.timers.clear(Timer::Retransmit);
        }
        self.update_retransmit_timer(now);

        // 3.1.5.3: stop advertising once the peer acknowledges past it.
        self.retire_ack_of_acks(acked_seq);
    }

    /// Process a selective ACK vector.
    fn process_ack_vector(&mut self, ack_vector: &AckVectorPayload, _header: &V2Header, now: MonotonicInstant) {
        let send_window = match self.send_window.as_mut() {
            Some(sw) => sw,
            None => return,
        };

        let reference = send_window.next_data_seq().saturating_sub(1);
        let base = seq::reconstruct_seq(ack_vector.base_seq_num, reference);

        // Walk the ack vector entries and mark packets received/not-received
        let mut current_seq = base;
        let mut newly_acked_bytes: u64 = 0;

        // Timing for the highest packet this vector acknowledges, taken as we
        // go because resolving an entry drains it out of the window. Karn's
        // algorithm: only packets that went out once can be timed.
        let mut elapsed = None;

        for entry in &ack_vector.entries {
            match entry {
                AckVectorEntry::RunLength { received, length } => {
                    for _ in 0..u64::from(*length) {
                        if *received {
                            if let Some(sample) = send_window
                                .get_by_data_seq(current_seq)
                                .filter(|entry| entry.transmit_count == 1)
                                .map(|entry| now.duration_since(entry.sent_at))
                            {
                                elapsed = Some(sample);
                            }

                            if let Some(size) = send_window.mark_received(current_seq) {
                                newly_acked_bytes += u64::try_from(size).expect("packet size fits in u64");
                            }
                        }
                        current_seq += 1;
                    }
                }
                AckVectorEntry::StateMap { bitmap } => {
                    // [MS-RDPEUDP2] 2.2.1.2.6 state-map mode: the most
                    // significant bit is the mode marker and the remaining
                    // seven carry one sequence number each, so a state-map byte
                    // covers seven, not eight. Advancing by eight desynchronised
                    // the cursor from the peer's vector for every entry after
                    // the first state map.
                    for bit_pos in 0..7u32 {
                        let received = (bitmap >> bit_pos) & 1 == 1;
                        if received {
                            if let Some(sample) = send_window
                                .get_by_data_seq(current_seq)
                                .filter(|entry| entry.transmit_count == 1)
                                .map(|entry| now.duration_since(entry.sent_at))
                            {
                                elapsed = Some(sample);
                            }

                            if let Some(size) = send_window.mark_received(current_seq) {
                                newly_acked_bytes += u64::try_from(size).expect("packet size fits in u64");
                            }
                        }
                        current_seq += 1;
                    }
                }
            }
        }

        trace!(
            base_seq = base,
            entries = ack_vector.entries.len(),
            newly_acked_bytes,
            "Processed ACK vector"
        );

        // RTT estimation from ACKVEC timing
        if let (Some(elapsed), Some(gap_ms)) = (elapsed, ack_vector.send_ack_time_gap_ms) {
            let ack_gap = Duration::from_millis(u64::from(gap_ms));
            if let Some(rtt_sample) = elapsed.checked_sub(ack_gap) {
                self.rtt.update(rtt_sample);
            } else {
                trace!(
                    elapsed_ms = elapsed.as_millis(),
                    ack_gap_ms = ack_gap.as_millis(),
                    "Discarded RTT sample, ACK delay exceeds elapsed time"
                );
            }
        }

        if newly_acked_bytes > 0 {
            self.congestion.on_ack(newly_acked_bytes);
        }

        self.run_loss_detection(now);

        // See the matching comment in `process_ack`: restart on real
        // progress only, so a duplicate ACK cannot postpone the deadline.
        if newly_acked_bytes > 0 {
            self.timers.clear(Timer::Retransmit);
        }
        self.update_retransmit_timer(now);

        // 3.1.5.3 also retires it on "an acknowledgment vector with its lowest
        // sequence number still missing that is higher than the AckOfAck
        // sequence number", which is this vector's base.
        self.retire_ack_of_acks(base);
    }

    /// Process an AckOfAcks payload: advance our recv window base.
    fn process_ack_of_acks(&mut self, aoa: &AckOfAcksPayload) {
        let recv_window = match self.recv_window.as_mut() {
            Some(rw) => rw,
            None => return,
        };

        let reference = recv_window.highest_seq();
        let new_base = seq::reconstruct_seq(aoa.ack_of_acks_seq_num, reference);
        trace!(ack_of_acks_seq = new_base, "Received AckOfAcks");
        recv_window.advance_base(new_base);
    }

    /// Account for a dummy packet without handing anything to the
    /// application.
    ///
    /// [MS-RDPEUDP2] 3.1.1.1.5 keeps the transport's view of a dummy packet
    /// ordinary: it fills its slot in the receive window and is acknowledged,
    /// which is what lets the sender see it arrive. Only the contents are
    /// off limits.
    fn process_dummy_data(&mut self, dh: &DataHeader, now: MonotonicInstant) {
        let Some(recv_window) = self.recv_window.as_mut() else {
            return;
        };

        let reference = recv_window.highest_seq();
        let data_seq = seq::reconstruct_seq(dh.data_seq_num, reference);
        trace!(data_seq, "Received dummy packet");

        if !recv_window.receive_without_payload(data_seq) {
            return;
        }

        self.ack_pending = true;
        self.arm_ack_delay(now);
    }

    fn process_data(&mut self, dh: &DataHeader, db: &DataBody, now: MonotonicInstant) {
        let recv_window = match self.recv_window.as_mut() {
            Some(rw) => rw,
            None => return,
        };

        // Reconstruct full sequence numbers from 16-bit wire values
        let reference_data = recv_window.highest_seq();
        let data_seq = seq::reconstruct_seq(dh.data_seq_num, reference_data);

        // ChannelSeqNum goes 65535 -> 1 (see `channel_seq_to_wire`)
        let reference_channel = recv_window.next_channel_seq();
        let Some(channel_seq) = seq::channel_seq_from_wire(db.channel_seq_num, reference_channel) else {
            warn!(data_seq, "Data packet with ChannelSeqNum 0, dropped");
            return;
        };

        // Record the packet in the receive window
        let is_new = recv_window.receive(data_seq, channel_seq, db.data.clone());
        trace!(
            data_seq,
            channel_seq,
            len = db.data.len(),
            is_new,
            "Received data packet"
        );

        if is_new {
            // Drain ordered data for application delivery
            let delivered = recv_window.drain_ordered();
            for chunk in delivered {
                self.pending_events.push_back(Event::DataReceived(chunk));
            }

            // Schedule ACK (either piggybacked on next data or standalone)
            self.ack_pending = true;
            self.arm_ack_delay(now);
        }
    }

    // ════════════════════════════════════════════════════════════════
    // Loss detection and retransmission
    // ════════════════════════════════════════════════════════════════

    /// Run the loss detector on the current send window state.
    fn run_loss_detection(&mut self, now: MonotonicInstant) {
        let send_window = match self.send_window.as_mut() {
            Some(sw) => sw,
            None => return,
        };

        let wire = self.params.as_ref().map(|p| p.wire);
        let rto = Self::apply_rto_floor(wire, self.rtt.rto());
        let lost_seqs = if matches!(wire, Some(WireFormat::V1 { .. })) {
            LossDetector::detect_source_loss(send_window, rto, now)
        } else {
            self.loss_detector
                .detect(send_window, send_window.highest_acked_data_seq(), rto, now)
        };

        for data_seq in lost_seqs {
            self.declare_lost(data_seq);
        }
    }

    /// Move one packet out of the send window and onto the retransmit queue.
    fn declare_lost(&mut self, data_seq: u64) {
        let Some(send_window) = self.send_window.as_mut() else {
            return;
        };

        // Read before `mark_lost` drops the entry: this bounds the recovery
        // epoch, so everything already in flight counts as one loss event.
        let largest_sent = send_window.next_data_seq().saturating_sub(1);

        let Some(info) = send_window.mark_lost(data_seq) else {
            return;
        };

        // Losing the packet moved the front of the window past it, and the
        // retransmission will carry a new DataSeqNum, so this one is never
        // going to be acknowledged. Tell the peer where we have got to, or its
        // receive window will sit on the hole forever (3.1.5.3).
        let lowest_unacknowledged = send_window.lowest_unacknowledged();

        trace!(
            data_seq,
            channel_seq = info.channel_seq,
            ack_of_acks_seq = lowest_unacknowledged,
            "Declared packet lost"
        );

        self.congestion.on_loss(data_seq, largest_sent);
        self.reliability.enqueue(info.channel_seq, info.data);
        self.pending_ack_of_acks = Some(lowest_unacknowledged);
    }

    /// Stop advertising the AckOfAcks once the peer has moved past it.
    ///
    /// [MS-RDPEUDP2] 3.1.5.3: the sender "should stop sending this payload
    /// when either it receives an acknowledgment that has a sequence number
    /// that is higher than the AckOfAck sequence number, or it receives an
    /// acknowledgment vector with its lowest sequence number still missing
    /// that is higher than the AckOfAck sequence number".
    fn retire_ack_of_acks(&mut self, peer_reported_seq: u64) {
        if self
            .pending_ack_of_acks
            .is_some_and(|advertised| peer_reported_seq > advertised)
        {
            trace!(
                ack_of_acks_seq = self.pending_ack_of_acks,
                peer_reported_seq, "Retired AckOfAcks"
            );
            self.pending_ack_of_acks = None;
        }
    }

    /// Declare the oldest unacknowledged packet lost because the retransmit
    /// timer expired on it.
    ///
    /// The timer firing is itself the loss signal: [MS-RDPEUDP] 3.1.6.1 arms
    /// it for a datagram that has gone unacknowledged for an RTO, and 3.1.1.5
    /// leaves the choice of retransmit scheme to the implementation. Without
    /// this, a packet lost with fewer than `DEFAULT_REORDER_THRESHOLD` later
    /// packets behind it is never retransmitted at all, because the time
    /// threshold in `LossDetector` is computed from an RTO that
    /// `RttEstimator::on_timeout` has already doubled and so always sits
    /// ahead of the elapsed time.
    fn declare_oldest_pending_lost(&mut self) {
        let Some(send_window) = self.send_window.as_ref() else {
            return;
        };

        let Some(oldest) = send_window.pending_entries().map(|entry| entry.data_seq).min() else {
            trace!("Retransmit timer fired with no pending packets");
            return;
        };

        trace!(data_seq = oldest, "Retransmit timer expired on oldest pending packet");
        self.declare_lost(oldest);
    }

    /// Update the retransmit timer based on send window state.
    fn update_retransmit_timer(&mut self, now: MonotonicInstant) {
        let has_pending = match self.send_window.as_ref() {
            Some(send_window) => send_window.pending_entries().next().is_some(),
            None => return,
        };

        // The retransmit queue counts too. A packet declared lost leaves the
        // send window immediately but may sit in the queue while the
        // congestion window is full, and with no timer armed nothing would
        // come back to it if the peer had also gone quiet.
        if has_pending || self.reliability.has_pending() {
            // Keep the timer running
            if !self.timers.is_set(Timer::Retransmit) {
                let rto = self.effective_rto();
                trace!(rto_ms = rto.as_millis(), "Armed retransmit timer");
                self.timers.set(Timer::Retransmit, now + rto);
            }
        } else {
            // Nothing outstanding: clear the timer
            if self.timers.is_set(Timer::Retransmit) {
                trace!("Cleared retransmit timer, nothing outstanding");
            }
            self.timers.clear(Timer::Retransmit);
        }
    }

    // ════════════════════════════════════════════════════════════════
    // Transmit generation
    // ════════════════════════════════════════════════════════════════

    /// Try to build and send a retransmission from the reliability queue.
    fn try_retransmit(&mut self, now: MonotonicInstant) -> Option<Transmit> {
        if !self.reliability.has_pending() {
            return None;
        }

        let send_window = self.send_window.as_mut()?;

        // Check congestion window allows sending
        if send_window.bytes_in_flight() >= self.congestion.window() {
            trace!(
                bytes_in_flight = send_window.bytes_in_flight(),
                cwnd = self.congestion.window(),
                "Retransmit held back by congestion window"
            );
            return None;
        }

        if !send_window.has_capacity() {
            trace!("Retransmit held back by full send window");
            return None;
        }

        let entry = self.reliability.dequeue()?;
        self.v1_stats.retransmits += 1;

        // Create a new DataSeqNum for the retransmit but preserve ChannelSeqNum
        let new_data_seq = send_window.push_retransmit(entry.channel_seq, entry.data.clone(), now)?;
        trace!(
            data_seq = new_data_seq,
            channel_seq = entry.channel_seq,
            len = entry.data.len(),
            retransmits = self.v1_stats.retransmits,
            "Retransmitting data"
        );

        let transmit = self.build_data_packet(new_data_seq, entry.channel_seq, entry.data, now);

        if transmit.is_some() {
            // Reset retransmit timer
            self.timers.set(Timer::Retransmit, now + self.effective_rto());
        }

        transmit
    }

    /// Try to build and send new data from the send buffer.
    fn try_send_new_data(&mut self, now: MonotonicInstant) -> Option<Transmit> {
        if self.send_buffer.is_empty() {
            return None;
        }

        let send_window = self.send_window.as_mut()?;

        // Check congestion window
        if send_window.bytes_in_flight() >= self.congestion.window() {
            trace!(
                bytes_in_flight = send_window.bytes_in_flight(),
                cwnd = self.congestion.window(),
                send_buffer_len = self.send_buffer.len(),
                "New data held back by congestion window"
            );
            return None;
        }

        if !send_window.has_capacity() {
            trace!(
                send_buffer_len = self.send_buffer.len(),
                "New data held back by full send window"
            );
            return None;
        }

        let data = self.send_buffer.pop_front()?;

        // Push into send window (assigns DataSeqNum and ChannelSeqNum)
        let (data_seq, channel_seq) = send_window.push(data.clone(), now)?;

        let transmit = self.build_data_packet(data_seq, channel_seq, data, now);

        if transmit.is_some() {
            // Set retransmit timer if not already running
            if !self.timers.is_set(Timer::Retransmit) {
                self.timers.set(Timer::Retransmit, now + self.effective_rto());
            }
        }

        transmit
    }

    /// Build a V2 data packet with optional ACK piggybacking.
    fn build_data_packet(
        &mut self,
        data_seq: u64,
        channel_seq: u64,
        data: Vec<u8>,
        now: MonotonicInstant,
    ) -> Option<Transmit> {
        if self.wire_is_v1() {
            let _ = data_seq;
            return self.build_v1_data_packet(channel_seq, data);
        }

        let log_window_size = self.params.as_ref()?.log_window_size;

        let mut flags = V2Flags::DATA;

        // Piggyback an acknowledgment if one is pending
        let mut acknowledged = false;
        let (ack, ack_vector) = if self.ack_pending {
            match self.build_acknowledgement(now) {
                Some(acknowledgement) => {
                    acknowledged = true;
                    flags |= acknowledgement.flag;
                    (acknowledgement.ack, acknowledgement.ack_vector)
                }
                None => (None, None),
            }
        } else {
            (None, None)
        };

        // AckOfAcks if pending
        let ack_of_acks = self.pending_ack_of_acks.map(|seq| AckOfAcksPayload {
            ack_of_acks_seq_num: seq::truncate_seq(seq),
        });
        if ack_of_acks.is_some() {
            flags |= V2Flags::AOA;
        }

        let packet = V2Packet {
            header: V2Header { flags, log_window_size },
            ack,
            overhead_size: None,
            delay_ack_info: None,
            ack_of_acks,
            data_header: Some(DataHeader {
                data_seq_num: seq::truncate_seq(data_seq),
            }),
            ack_vector,
            data_body: Some(DataBody {
                channel_seq_num: seq::channel_seq_to_wire(channel_seq),
                data,
            }),
        };

        let transmit = self.encode_v2_packet(&packet)?;

        trace!(
            data_seq,
            channel_seq,
            len = transmit.contents.len(),
            ack = acknowledged,
            ack_of_acks_seq = self.pending_ack_of_acks,
            "Sent data packet"
        );

        // Retire what the packet carried only now that it exists. Clearing
        // any of this before the encode drops an acknowledgment that was
        // never sent, and the peer has no way to learn it was owed one.
        if acknowledged {
            self.ack_pending = false;
            self.timers.clear(Timer::AckDelay);
            self.commit_acknowledgement();
        }

        Some(transmit)
    }

    /// Build a standalone ACK (no data).
    fn build_standalone_ack(&mut self, now: MonotonicInstant) -> Option<Transmit> {
        if self.wire_is_v1() {
            return self.build_v1_standalone_ack();
        }

        let log_window_size = self.params.as_ref()?.log_window_size;

        let acknowledgement = self.build_acknowledgement(now)?;
        let mut flags = acknowledgement.flag;
        let (ack, ack_vector) = (acknowledgement.ack, acknowledgement.ack_vector);

        let ack_of_acks = self.pending_ack_of_acks.map(|seq| AckOfAcksPayload {
            ack_of_acks_seq_num: seq::truncate_seq(seq),
        });
        if ack_of_acks.is_some() {
            flags |= V2Flags::AOA;
        }

        let packet = V2Packet {
            header: V2Header { flags, log_window_size },
            ack,
            overhead_size: None,
            delay_ack_info: None,
            ack_of_acks,
            data_header: None,
            ack_vector,
            data_body: None,
        };

        let transmit = self.encode_v2_packet(&packet)?;

        trace!(
            ack_vector = packet.ack_vector.is_some(),
            ack_of_acks_seq = self.pending_ack_of_acks,
            len = transmit.contents.len(),
            "Sent standalone ACK"
        );

        // Same ordering as the data path: the window only moves past packets
        // whose acknowledgment actually made it into a packet.
        self.commit_acknowledgement();

        Some(transmit)
    }

    /// Build the cumulative ACK payload from the recv window state.
    /// Build the acknowledgment to attach to an outgoing packet.
    ///
    /// A cumulative ACK claims every packet through its sequence number, so
    /// it is only true when the window has no holes. [MS-RDPEUDP2] 3.1.1.2.2
    /// keeps the vector form for the other case. Sending the cumulative form
    /// over a hole tells the sender to stop retransmitting a packet that
    /// never arrived, and the receiver never asks for it again.
    fn build_acknowledgement(&self, now: MonotonicInstant) -> Option<Acknowledgement> {
        let recv_window = self.recv_window.as_ref()?;

        let acknowledgement = if recv_window.has_gaps() {
            Acknowledgement {
                flag: V2Flags::ACKVEC,
                ack: None,
                ack_vector: Some(self.build_ack_vector_payload(recv_window, now)),
            }
        } else {
            Acknowledgement {
                flag: V2Flags::ACK,
                ack: Some(self.build_ack_payload(recv_window, now)),
                ack_vector: None,
            }
        };

        Some(acknowledgement)
    }

    /// Retire the receive-window slots covered by an acknowledgment that is
    /// now encoded and on its way out.
    ///
    /// Separate from building it so a failed encode cannot advance the
    /// window past packets whose acknowledgment never reached the wire.
    fn commit_acknowledgement(&mut self) {
        if let Some(recv_window) = self.recv_window.as_mut() {
            recv_window.release_acknowledged();
        }
        self.ack_delay_started_at = None;
    }

    /// Convert an instant to the wire timestamp's 4us units.
    ///
    /// `MonotonicInstant` is millisecond resolution, an exact multiple of
    /// the 4us unit, so this loses no precision the crate's time model has
    /// in the first place.
    fn timestamp_units(instant: MonotonicInstant) -> u64 {
        seq::us_to_timestamp_units(instant.as_millis() * 1_000)
    }

    fn build_ack_payload(&self, recv_window: &RecvWindow, now: MonotonicInstant) -> AckPayload {
        // seq_num = highest sequentially received DataSeqNum
        // For cumulative ACK, this is base_seq + count of contiguous received - 1,
        // but recv_window.highest_seq() gives us the overall highest.
        // For a true cumulative ACK without gaps, highest_seq is correct.
        // When gaps exist, we use ACKVEC instead.
        let cumulative_seq = recv_window.highest_seq();
        let received_at = self.ack_delay_started_at.unwrap_or(now);

        AckPayload {
            seq_num: seq::truncate_seq(cumulative_seq),
            received_ts: seq::truncate_timestamp(Self::timestamp_units(received_at)),
            // MS-RDPEUDP2 2.2.1.2.1 gives this field the full 0..=255 range,
            // unlike the vector payload's equivalent below.
            send_ack_time_gap: u8::try_from(now.duration_since(received_at).as_millis()).unwrap_or(u8::MAX),
            delay_ack_time_scale: 0,
            delay_ack_time_additions: Vec::new(),
        }
    }

    /// Build the selective ACK vector payload from recv window state.
    ///
    /// `codedAckVecSize` is a 7-bit wire field, so at most
    /// [`ACK_VECTOR_MAX_ENTRIES`] entries fit. An alternating received /
    /// not-received pattern needs one entry per slot, which a configured
    /// window above that many slots can produce. Describing only a prefix of
    /// the window here, rather than failing the whole encode once the limit
    /// is hit, is what keeps that case making progress: a truncated vector is
    /// still an accurate description of everything up to where it stops, and
    /// the next acknowledgment picks up wherever the window has moved by
    /// then.
    fn build_ack_vector_payload(&self, recv_window: &RecvWindow, now: MonotonicInstant) -> AckVectorPayload {
        let received_at = self.ack_delay_started_at.unwrap_or(now);
        let ack_vec = recv_window.ack_vector();
        let mut entries: Vec<AckVectorEntry> = Vec::new();

        // RunLength entries have a 6-bit length field (max 63).
        // Split longer runs into multiple entries.
        'runs: for (received, count) in ack_vec {
            let mut remaining = count;
            while remaining > 0 {
                if entries.len() >= ACK_VECTOR_MAX_ENTRIES {
                    break 'runs;
                }
                let chunk = u8::try_from(remaining.min(63)).expect("clamped to 6-bit range");
                entries.push(AckVectorEntry::RunLength {
                    received,
                    length: chunk,
                });
                remaining -= u64::from(chunk);
            }
        }

        AckVectorPayload {
            base_seq_num: seq::truncate_seq(recv_window.base_seq()),
            timestamp: Some(seq::truncate_timestamp(Self::timestamp_units(received_at))),
            // MS-RDPEUDP2 2.2.1.2.6 reserves 255 to mean "invalid, MUST NOT
            // be used", unlike the cumulative payload's equivalent above.
            send_ack_time_gap_ms: Some(
                u8::try_from(now.duration_since(received_at).as_millis())
                    .unwrap_or(254)
                    .min(254),
            ),
            entries,
        }
    }

    /// Encode a V2 packet with the PacketPrefixByte framing.
    fn encode_v2_packet(&mut self, packet: &V2Packet) -> Option<Transmit> {
        let packet_bytes = match encode_vec(packet) {
            Ok(bytes) => bytes,
            Err(error) => {
                warn!(?error, "Failed to encode v2 packet");
                return None;
            }
        };
        // We never originate dummy packets. They exist for a sender that wants
        // to probe or pad without giving the higher layer anything to read,
        // and this transport has no use for that.
        let is_dummy = false;

        self.wire_buf.clear();
        if let Err(error) = encode_with_prefix(&packet_bytes, is_dummy, &mut self.wire_buf) {
            warn!(?error, "Failed to apply v2 packet prefix");
            return None;
        }

        Some(Transmit {
            contents: self.wire_buf.clone(),
        })
    }

    // ════════════════════════════════════════════════════════════════
    // Timer handlers
    // ════════════════════════════════════════════════════════════════

    /// Handle retransmit timer expiry.
    fn handle_retransmit_timeout(&mut self, now: MonotonicInstant) {
        trace!(state = ?self.state, "Retransmit timer fired");
        self.timers.clear(Timer::Retransmit);

        if self.state != State::Established {
            self.rtt.on_timeout();
            self.retransmit_handshake(now);
            return;
        }

        // Before the backoff, which moves the threshold this would be
        // measured against out of reach. See `declare_oldest_pending_lost`.
        self.declare_oldest_pending_lost();

        // Apply exponential backoff
        self.rtt.on_timeout();

        // Reset the timer if there is still unfinished business
        self.update_retransmit_timer(now);
    }

    /// Resend the handshake datagram the peer has not answered, or close
    /// once it has had enough chances (3.1.5.4.1).
    fn retransmit_handshake(&mut self, now: MonotonicInstant) {
        if self.handshake_datagram.is_none() {
            return;
        }

        if self.handshake_retransmits >= HANDSHAKE_RETRANSMIT_LIMIT {
            debug!(
                handshake_retransmits = self.handshake_retransmits,
                "Handshake retransmit limit reached, closing"
            );
            self.close();
            return;
        }

        self.handshake_retransmits += 1;
        debug!(
            handshake_retransmits = self.handshake_retransmits,
            rto_ms = self.effective_rto().as_millis(),
            "Retransmitting handshake datagram"
        );
        self.resend_handshake_datagram();

        // 3.1.6.1 wants the timer to keep firing at no less than the same
        // interval; `on_timeout` above has already backed the RTO off.
        self.timers.set(Timer::Retransmit, now + self.effective_rto());
    }

    /// Handle ACK delay timer expiry: send a standalone ACK.
    fn handle_ack_delay_timeout(&mut self, _now: MonotonicInstant) {
        trace!("ACK delay timer fired");
        self.timers.clear(Timer::AckDelay);
        self.ack_pending = true;
        self.v1_ack_delayed = true;
    }

    /// Handle idle timeout: close the connection.
    fn handle_idle_timeout(&mut self) {
        debug!(
            idle_timeout_ms = self.idle_timeout().as_millis(),
            "Idle timeout expired, closing"
        );
        self.close();
    }

    /// Handle keep-alive timer: enqueue a keep-alive probe.
    fn handle_keep_alive_timeout(&mut self, now: MonotonicInstant) {
        self.timers.clear(Timer::KeepAlive);

        // Send a standalone ACK as a keep-alive probe
        trace!("Keep-alive timer fired, queuing probe");
        self.ack_pending = true;

        self.timers.set(Timer::KeepAlive, now + self.config.keep_alive_interval);
    }

    // ════════════════════════════════════════════════════════════════════
    // MS-RDPEUDP version 1/2 data transfer (reliable mode)
    // ════════════════════════════════════════════════════════════════════

    /// Handles an established-state datagram in `RDPUDP_FEC_HEADER` framing.
    fn handle_v1_datagram(&mut self, wire: &[u8], now: MonotonicInstant) -> Result<(), RdpeudpError> {
        let datagram: V1Datagram = decode(wire).map_err(RdpeudpError::decode)?;
        self.v1_stats.datagrams_in += 1;

        trace!(flags = ?datagram.header.flags, "Received v1 datagram");

        // A late handshake retransmit; the peer is already answered elsewhere.
        if datagram.header.flags.contains(V1Flags::SYN) {
            trace!("Ignored late handshake retransmit");
            return Ok(());
        }

        // The peer's receive window bounds what may be outstanding (MS-RDPEUDP
        // 3.1.1.7, uReceiveWindowSize), whatever the local window size.
        if let Some(send_window) = self.send_window.as_mut() {
            send_window.set_peer_window(datagram.header.receive_window_size);
        }

        let delayed = datagram.header.flags.contains(V1Flags::ACKDELAYED);
        if datagram.header.flags.contains(V1Flags::ACK) {
            self.process_v1_acknowledgement(&datagram.header, datagram.ack_vector.as_ref(), delayed, now);
        }

        if datagram.header.flags.contains(V1Flags::CN) {
            self.react_to_v1_congestion_notification(now);
        }

        if let Some(ack_of_acks) = datagram.ack_of_acks {
            self.process_v1_ack_of_acks(ack_of_acks);
        }

        if let Some(data) = datagram.data {
            self.process_v1_data(data, now);
        }

        Ok(())
    }

    /// MS-RDPEUDP 3.1.1.4: `snSourceAck` is the highest Source sequence number
    /// the peer has seen, and the ACK vector walks down from it, one run at a
    /// time, saying which of those Source Packets arrived.
    fn process_v1_acknowledgement(
        &mut self,
        header: &FecHeader,
        ack_vector: Option<&V1AckVectorHeader>,
        delayed: bool,
        now: MonotonicInstant,
    ) {
        let Some(send_window) = self.send_window.as_mut() else {
            return;
        };

        let reference = send_window.next_channel_seq().saturating_sub(1);
        let highest_seen = seq::reconstruct_seq32(header.sn_source_ack, reference);

        if send_window.is_empty() && !self.reliability.has_pending() {
            return;
        }

        // Index the received runs, not each individual packet represented
        // by the vector. Even a long cumulative ACK normally has one run.
        // Windows encodes a run of n datagrams as n - 1 (0x00 means one).
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        let mut high = highest_seen;
        for element in ack_vector.into_iter().flat_map(|vector| &vector.elements) {
            let low = high.saturating_sub(u64::from(element.length));
            if element.state.is_received() {
                if let Some((start, _)) = ranges
                    .last_mut()
                    .filter(|(start, _)| high.checked_add(1) == Some(*start))
                {
                    *start = low;
                } else {
                    ranges.push((low, high));
                }
            }
            let Some(next) = low.checked_sub(1) else {
                break;
            };
            high = next;
        }
        let received = |source| {
            let index = ranges.partition_point(|&(low, _)| source < low);
            ranges.get(index).is_some_and(|&(_, high)| source <= high)
        };
        self.reliability.cancel_acknowledged(received);
        let (newly_acked_bytes, first_sent) = send_window.acknowledge_sources(received);
        let rtt_sample = first_sent
            .filter(|_| !delayed)
            .map(|sent_at| now.duration_since(sent_at));

        trace!(
            source_seq = highest_seen,
            newly_acked_bytes, delayed, "Processed v1 acknowledgement"
        );

        if let Some(sample) = rtt_sample {
            self.rtt.update(sample);
        }

        if newly_acked_bytes > 0 {
            self.congestion.on_ack(newly_acked_bytes);
        }

        self.run_loss_detection(now);

        if newly_acked_bytes > 0 {
            self.timers.clear(Timer::Retransmit);
        }
        self.update_retransmit_timer(now);
    }

    /// MS-RDPEUDP 3.1.1.8: react to a Congestion Notification at most once per
    /// RTT and answer it with CWR on the next Source Packet.
    fn react_to_v1_congestion_notification(&mut self, now: MonotonicInstant) {
        let rtt = self.rtt.srtt().unwrap_or_else(|| self.effective_rto());
        let recently = self
            .v1_last_cn_reaction
            .is_some_and(|last| now.duration_since(last) < rtt);
        if recently {
            trace!("Congestion notification ignored, already reacted within one RTT");
            return;
        }
        if let Some(send_window) = self.send_window.as_ref() {
            let largest_sent = send_window.next_data_seq().saturating_sub(1);
            self.congestion.on_loss(largest_sent, largest_sent);
        }
        trace!(cwnd = self.congestion.window(), "Reacted to congestion notification");
        self.v1_last_cn_reaction = Some(now);
        self.v1_cwr_pending = true;
    }

    /// MS-RDPEUDP 2.2.2.6: the receiver only reports Source Packets above `snResetSeqNum`.
    fn process_v1_ack_of_acks(&mut self, ack_of_acks: V1AckOfAcksHeader) {
        let Some(recv_window) = self.recv_window.as_mut() else {
            return;
        };
        let reference = recv_window.highest_seq();
        let reset = seq::reconstruct_seq32(ack_of_acks.reset_seq_num, reference);
        // A reset must not skip an unresolved gap, even when we already
        // buffered later packets. Doing so would reject the missing packet
        // on arrival and strand the entire reliable stream.
        if recv_window.next_channel_seq() <= reset {
            debug!(
                reset_seq = reset,
                highest_seq = reference,
                "Ignored AckOfAcks ahead of received data"
            );
            return;
        }
        trace!(reset_seq = reset, "Received v1 AckOfAcks");
        self.v1_ack_floor = self.v1_ack_floor.max(reset.saturating_add(1));
        recv_window.advance_base(self.v1_ack_floor);
    }

    /// MS-RDPEUDP 3.1.5.3.3: accept in-window Source Packets, deliver in order,
    /// and schedule a (delayed) acknowledgement.
    fn process_v1_data(&mut self, data: SourceData, now: MonotonicInstant) {
        let Some(recv_window) = self.recv_window.as_mut() else {
            return;
        };

        let reference = recv_window.highest_seq();
        let source_seq = seq::reconstruct_seq32(data.header.sn_source_start, reference);
        trace!(source_seq, len = data.payload.len(), "Received v1 data packet");

        let received = recv_window.receive(source_seq, source_seq, data.payload);
        if !received && (reference < source_seq || source_seq < self.v1_ack_floor) {
            // Outside the receive window or already confirmed by the peer.
            return;
        }

        // A new Source changes the vector. A duplicate may mean the last ACK was lost.
        self.v1_repeated_full_ack = false;
        if received {
            self.v1_stats.data_in += 1;
            for chunk in recv_window.drain_ordered() {
                self.pending_events.push_back(Event::DataReceived(chunk));
            }

            // Report the first gap promptly. Coalesce further ACKs briefly
            // so short bursts of reordering do not cause a fast retransmit
            // and congestion backoff. Never hold up ordered delivery, a
            // pending ACK, or the ACK that closes the last gap.
            if recv_window.reorder_buf_len() == 0 {
                // A prompt gap closure can still cover Sources we held.
                // Keep ACKDELAYED on this vector so it cannot bias the RTT
                // measured from one of those Sources (MS-RDPEUDP 2.2.2.1).
                self.v1_gap_until = None;
            } else if let Some(until) = self.v1_gap_until {
                if now < until && !self.ack_pending {
                    self.timers.set(Timer::AckDelay, until);
                    self.ack_delay_started_at.get_or_insert(now);
                    self.v1_ack_delayed = true;
                    return;
                }
            } else {
                let rtt = self.rtt.srtt().unwrap_or_default();
                let delay = (rtt / 2).clamp(Duration::from_millis(4), Duration::from_millis(20));
                self.v1_gap_until = Some(now + delay);
            }
        }

        self.ack_pending = true;
        self.arm_ack_delay(now);
    }

    /// The `RDPUDP_FEC_HEADER` and ACK vector describing what we have received
    /// (MS-RDPEUDP 3.1.5.1.2): `snSourceAck` is the highest Source sequence
    /// number seen and the vector runs down from it.
    fn build_v1_ack_parts(&self, flags: V1Flags) -> Option<(FecHeader, V1AckVectorHeader)> {
        let params = self.params.as_ref()?;
        let recv_window = self.recv_window.as_ref()?;

        // MS-RDPEUDP 3.1.1.4: ACKs are cumulative. The active window only
        // retains slots back to the first unresolved gap. Include the prefix
        // below it until the sender confirms it, without pinning those slots.
        // The element limit below bounds the work even without an AckOfAcks.
        // snSourceAck names the newest position. Even a standalone ACK
        // can run out of space with a very large fragmented window. Drop
        // only the oldest suffix of the vector, never intervening gaps.
        let capacity = v1_vector_capacity(usize::from(params.mtu).saturating_sub(V1_ACK_OVERHEAD));
        let mut prefix = recv_window.base_seq().saturating_sub(self.v1_ack_floor);
        let mut runs = recv_window.ack_vector();
        if let Some((true, count)) = runs.first_mut() {
            *count += prefix;
            prefix = 0;
        }

        let mut elements: Vec<V1AckVectorElement> = Vec::new();
        'runs: for (received, count) in runs.into_iter().rev().chain([(true, prefix)]) {
            let mut remaining = count;
            while remaining > 0 {
                if capacity <= elements.len() {
                    break 'runs;
                }
                let chunk = u8::try_from(remaining.min(u64::from(V1AckVectorElement::MAX_LENGTH) + 1))
                    .expect("clamped to 6-bit range plus one");
                elements.push(V1AckVectorElement {
                    state: if received {
                        VectorElementState::DatagramReceived
                    } else {
                        VectorElementState::DatagramNotYetReceived
                    },
                    // Wire length is count - 1; see process_v1_acknowledgement.
                    length: chunk - 1,
                });
                remaining -= u64::from(chunk);
            }
        }
        if elements.is_empty() {
            // Nothing since the handshake: acknowledge the SYN+ACK's own sequence number.
            elements.push(V1AckVectorElement {
                state: VectorElementState::DatagramReceived,
                length: 0,
            });
        }

        let mut flags = flags | V1Flags::ACK;
        if self.v1_ack_delayed {
            flags |= V1Flags::ACKDELAYED;
        }

        let header = FecHeader {
            sn_source_ack: seq::truncate_seq32(recv_window.highest_seq()),
            receive_window_size: 1u16 << u16::from(params.log_window_size),
            flags,
        };

        Some((header, V1AckVectorHeader { elements }))
    }

    /// MS-RDPEUDP 2.2.2.6: every 20 datagrams, tell the peer the highest Source
    /// sequence number below which everything we sent was acknowledged.
    fn take_v1_ack_of_acks(&mut self) -> Option<V1AckOfAcksHeader> {
        self.v1_since_ack_of_acks += 1;
        if self.v1_since_ack_of_acks < V1_ACK_OF_ACKS_INTERVAL {
            return None;
        }
        self.v1_since_ack_of_acks = 0;
        let send_window = self.send_window.as_ref()?;
        let cumulative = send_window
            .pending_entries()
            .map(|entry| entry.channel_seq)
            .chain(self.reliability.lowest_pending())
            .min()
            .unwrap_or_else(|| send_window.next_channel_seq())
            .saturating_sub(1);
        trace!(reset_seq = cumulative, "Sending v1 AckOfAcks");
        Some(V1AckOfAcksHeader {
            reset_seq_num: seq::truncate_seq32(cumulative),
        })
    }

    fn finish_v1_acknowledgement(&mut self) {
        self.v1_stats.acks_sent += 1;
        self.commit_acknowledgement();
        self.ack_pending = false;
        self.timers.clear(Timer::AckDelay);
        self.v1_ack_delayed = false;
    }

    /// MS-RDPEUDP 3.1.5.1.4: an ACK datagram carrying one Source Packet.
    fn build_v1_data_packet(&mut self, channel_seq: u64, data: Vec<u8>) -> Option<Transmit> {
        let mut flags = V1Flags::DATA;
        if self.v1_cwr_pending {
            flags |= V1Flags::CWR;
        }
        let (header, mut ack_vector) = self.build_v1_ack_parts(flags)?;
        // The vector counts down from snSourceAck. Omitting a gap to fit
        // an older run would acknowledge the wrong packets. Use any spare
        // DWORDs in this datagram and queue a full standalone ACK if needed.
        let available = usize::from(self.mtu()?).saturating_sub(V1_ACK_OVERHEAD + 8 /* Source */ + data.len());
        let capacity = v1_vector_capacity(available);
        let follow_up = capacity < ack_vector.elements.len() && (self.ack_pending || !self.v1_repeated_full_ack);
        ack_vector.elements.truncate(capacity);
        let ack_of_acks = self.take_v1_ack_of_acks();

        let sn_coded = self.v1_next_coded;
        self.v1_next_coded = sn_coded.wrapping_add(1);

        let datagram = V1Datagram {
            header,
            ack_vector: Some(ack_vector),
            ack_of_acks,
            syn_data: None,
            correlation_id: None,
            syn_data_ex: None,
            data: Some(SourceData {
                header: SourcePayloadHeader {
                    sn_coded,
                    sn_source_start: seq::truncate_seq32(channel_seq),
                },
                payload: data,
            }),
        };

        let contents = match encode_vec(&datagram) {
            Ok(contents) => contents,
            Err(error) => {
                warn!(?error, "Failed to encode v1 data datagram");
                return None;
            }
        };
        trace!(
            source_seq = channel_seq,
            sn_coded,
            len = contents.len(),
            cwr = self.v1_cwr_pending,
            "Sent v1 data packet"
        );
        self.v1_cwr_pending = false;
        self.v1_stats.data_out += 1;
        if follow_up {
            // This Source datagram also carries an ACK. Only the standalone
            // datagram commits the full vector and clears the pending state.
            self.v1_stats.acks_sent += 1;
            if let Some(ack) = self.build_v1_standalone_ack() {
                self.v1_repeated_full_ack = true;
                self.pending_transmits.push_back(ack);
            }
        } else {
            self.finish_v1_acknowledgement();
        }
        Some(Transmit { contents })
    }

    /// MS-RDPEUDP 3.1.5.1.2: a standalone ACK datagram; also our keepalive (3.1.1.9).
    fn build_v1_standalone_ack(&mut self) -> Option<Transmit> {
        let (header, ack_vector) = self.build_v1_ack_parts(V1Flags::empty())?;
        let ack_of_acks = self.take_v1_ack_of_acks();

        let datagram = V1Datagram {
            header,
            ack_vector: Some(ack_vector),
            ack_of_acks,
            syn_data: None,
            correlation_id: None,
            syn_data_ex: None,
            data: None,
        };

        let contents = match encode_vec(&datagram) {
            Ok(contents) => contents,
            Err(error) => {
                warn!(?error, "Failed to encode v1 acknowledgement datagram");
                return None;
            }
        };
        trace!(delayed = self.v1_ack_delayed, "Sent v1 standalone ACK");
        self.finish_v1_acknowledgement();
        Some(Transmit { contents })
    }
}

impl core::fmt::Debug for RdpeudpConnection {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RdpeudpConnection")
            .field("side", &self.side)
            .field("state", &self.state)
            .field("rto", &self.effective_rto())
            .field("srtt", &self.rtt.srtt())
            .field("pending_transmits", &self.pending_transmits.len())
            .field("pending_events", &self.pending_events.len())
            .field("send_buffer", &self.send_buffer.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worst data packet this connection can build still fits the MTU.
    ///
    /// `PIGGYBACK_RESERVE` is arithmetic over payload sizes that live in
    /// another module, so measure it rather than trust it. If any of those
    /// payloads grows, this fails instead of a peer silently receiving an
    /// over-length datagram.
    #[test]
    fn a_full_data_packet_fits_the_mtu() {
        let max_payload = RDPEUDP2_MTU - DATA_PACKET_OVERHEAD - PIGGYBACK_RESERVE;

        let packet = V2Packet {
            header: V2Header {
                flags: V2Flags::DATA | V2Flags::ACKVEC | V2Flags::AOA,
                log_window_size: 6,
            },
            ack: None,
            overhead_size: None,
            delay_ack_info: None,
            ack_of_acks: Some(AckOfAcksPayload {
                ack_of_acks_seq_num: 0xFFFF,
            }),
            data_header: Some(DataHeader { data_seq_num: 0xFFFF }),
            // The biggest vector the 7-bit size field can describe, with the
            // optional timestamp block present.
            ack_vector: Some(AckVectorPayload {
                base_seq_num: 0xFFFF,
                timestamp: Some(0x00FF_FFFF),
                send_ack_time_gap_ms: Some(0xFF),
                entries: vec![
                    AckVectorEntry::RunLength {
                        received: true,
                        length: 63,
                    };
                    127
                ],
            }),
            data_body: Some(DataBody {
                channel_seq_num: 0xFFFF,
                data: vec![0xAB; max_payload],
            }),
        };

        let encoded = encode_vec(&packet).expect("encode");

        let mut wire = Vec::new();
        encode_with_prefix(&encoded, false, &mut wire).expect("prefix");

        assert!(
            wire.len() <= RDPEUDP2_MTU,
            "a full data packet is {} bytes, over the {RDPEUDP2_MTU} byte MTU",
            wire.len()
        );
    }

    /// The reserve should not be wildly larger than it needs to be either.
    #[test]
    fn the_piggyback_reserve_is_not_wasteful() {
        let max_payload = RDPEUDP2_MTU - DATA_PACKET_OVERHEAD - PIGGYBACK_RESERVE;

        assert!(
            max_payload >= 1000,
            "only {max_payload} bytes of every packet are usable"
        );
    }

    /// An alternating received/not-received pattern needs one run-length
    /// entry per slot, which a window above 127 slots can produce more of
    /// than the 7-bit wire field allows. The vector must still respect the
    /// limit and still encode, rather than describing the whole window and
    /// failing the encode outright.
    #[test]
    fn build_ack_vector_payload_truncates_to_the_wire_limit() {
        let conn = RdpeudpConnection::new(Side::Client, test_config());

        let mut recv_window = RecvWindow::new(1, 1, 8); // 256 slots
        for seq in 1..256u64 {
            if seq % 2 == 1 {
                recv_window.receive_without_payload(seq);
            }
        }

        let payload = conn.build_ack_vector_payload(&recv_window, MonotonicInstant::from_millis(0));

        assert!(
            payload.entries.len() <= ACK_VECTOR_MAX_ENTRIES,
            "got {} entries, over the wire limit of {ACK_VECTOR_MAX_ENTRIES}",
            payload.entries.len()
        );
        encode_vec(&payload).expect("a truncated vector must still encode");
    }

    /// Both ACK builders must report the real receive-to-send gap, not a
    /// hardcoded zero: an always-zero gap makes the peer fold the entire
    /// delayed-ACK hold time into its RTT sample instead of only the network
    /// transit time.
    #[test]
    fn ack_builders_report_the_real_delay_gap_and_timestamp() {
        let mut conn = RdpeudpConnection::new(Side::Client, test_config());
        conn.ack_delay_started_at = Some(MonotonicInstant::from_millis(100));
        let now = MonotonicInstant::from_millis(140);

        let mut recv_window = RecvWindow::new(1, 1, 6);
        recv_window.receive_without_payload(1);

        let expected_ts =
            seq::truncate_timestamp(RdpeudpConnection::timestamp_units(MonotonicInstant::from_millis(100)));

        let ack = conn.build_ack_payload(&recv_window, now);
        assert_eq!(ack.send_ack_time_gap, 40);
        assert_eq!(ack.received_ts, expected_ts);

        let vector = conn.build_ack_vector_payload(&recv_window, now);
        assert_eq!(vector.send_ack_time_gap_ms, Some(40));
        assert_eq!(vector.timestamp, Some(expected_ts));
    }

    /// With nothing outstanding, `ack_delay_started_at` is `None` and the
    /// gap must read as zero rather than panicking or reporting stale state.
    #[test]
    fn ack_builders_report_a_zero_gap_with_nothing_pending() {
        let conn = RdpeudpConnection::new(Side::Client, test_config());
        let now = MonotonicInstant::from_millis(140);

        let mut recv_window = RecvWindow::new(1, 1, 6);
        recv_window.receive_without_payload(1);

        let ack = conn.build_ack_payload(&recv_window, now);
        assert_eq!(ack.send_ack_time_gap, 0);

        let vector = conn.build_ack_vector_payload(&recv_window, now);
        assert_eq!(vector.send_ack_time_gap_ms, Some(0));
    }

    fn test_config() -> ConnectionConfig {
        ConnectionConfig {
            cookie_hash: Some([0x5A; 32]),
            ..Default::default()
        }
    }

    #[test]
    fn ack_delay_timeout_floors_when_no_rtt_sample() {
        let conn = RdpeudpConnection::new(Side::Client, test_config());
        assert_eq!(conn.ack_delay_timeout(), Duration::from_millis(50));
    }

    #[test]
    fn ack_delay_timeout_floors_below_the_50ms_minimum() {
        let mut conn = RdpeudpConnection::new(Side::Client, test_config());
        conn.rtt.update(Duration::from_millis(60)); // half = 30ms, below the floor
        assert_eq!(conn.ack_delay_timeout(), Duration::from_millis(50));
    }

    #[test]
    fn ack_delay_timeout_tracks_half_the_srtt_between_the_bounds() {
        let mut conn = RdpeudpConnection::new(Side::Client, test_config());
        conn.rtt.update(Duration::from_millis(300)); // half = 150ms, within bounds
        assert_eq!(conn.ack_delay_timeout(), Duration::from_millis(150));
    }

    #[test]
    fn ack_delay_timeout_caps_above_the_200ms_maximum() {
        let mut conn = RdpeudpConnection::new(Side::Client, test_config());
        conn.rtt.update(Duration::from_secs(1)); // half = 500ms, above the cap
        assert_eq!(conn.ack_delay_timeout(), Duration::from_millis(200));
    }

    #[test]
    fn sample_handshake_rtt_updates_the_estimator() {
        let mut conn = RdpeudpConnection::new(Side::Client, test_config());
        let sent_at = MonotonicInstant::from_millis(1_000);
        conn.handshake_sent_at = Some(sent_at);

        conn.sample_handshake_rtt(sent_at + Duration::from_millis(40));

        assert_eq!(conn.rtt.srtt(), Some(Duration::from_millis(40)));
    }

    /// Karn's algorithm (RFC 6298 Section 3): a retransmitted handshake
    /// datagram makes it ambiguous which transmission an answer is for, so
    /// no sample should be taken.
    #[test]
    fn sample_handshake_rtt_skips_after_a_retransmit() {
        let mut conn = RdpeudpConnection::new(Side::Client, test_config());
        let sent_at = MonotonicInstant::from_millis(1_000);
        conn.handshake_sent_at = Some(sent_at);
        conn.handshake_retransmits = 1;

        conn.sample_handshake_rtt(sent_at + Duration::from_millis(40));

        assert_eq!(conn.rtt.srtt(), None);
    }
}

#[cfg(test)]
mod v1_tests {
    use super::*;

    const LOCAL_ISN: u32 = 5000;
    const REMOTE_ISN: u32 = 1000;

    // oracle: spec MS-RDPEUDP §3.1.1.4.1. A single acknowledgment five
    // positions above a hole still only proves one later packet arrived.
    #[test]
    fn fast_retransmit_needs_three_distinct_later_sources() {
        let mut conn = established(2);
        for _ in 0..5 {
            conn.send(vec![1]).unwrap();
            let _ = conn.poll_transmit(at(30)).unwrap();
        }
        for n in [5, 5, 4] {
            let mut ack = server_datagram(LOCAL_ISN + n, &[(true, 1)], None);
            conn.handle_datagram(&mut ack, at(40)).unwrap();
            assert!(!conn.reliability.has_pending());
        }
        let mut third = server_datagram(LOCAL_ISN + 3, &[(true, 1)], None);
        conn.handle_datagram(&mut third, at(41)).unwrap();
        assert_eq!(conn.reliability.len(), 2);
    }

    // oracle: spec MS-RDPEUDP §3.1.1.4.1. The first retry is also lost.
    // Acknowledging three higher Source numbers in that same retry burst
    // permits another retransmission without a retransmit timeout.
    #[test]
    fn higher_source_retries_can_reveal_a_lost_retry() {
        let mut conn = established(2);
        for _ in 0..7 {
            conn.send(vec![1]).unwrap();
            let _ = conn.poll_transmit(at(30)).unwrap();
        }
        let mut gap = server_datagram(LOCAL_ISN + 7, &[(true, 3), (false, 4)], None);
        conn.handle_datagram(&mut gap, at(40)).unwrap();
        for source in 1..=4 {
            let retry = conn.poll_transmit(at(40)).unwrap();
            let packet = decode::<V1Datagram>(&retry.contents).unwrap();
            assert_eq!(packet.data.unwrap().header.sn_source_start, LOCAL_ISN + source);
        }
        // Duplicate ACKs for 5..=7 predate the retry burst. Neither these
        // nor just two acknowledged retries may trigger another loss.
        for received in [3, 5, 5] {
            let mut ack = server_datagram(LOCAL_ISN + 7, &[(true, received)], None);
            conn.handle_datagram(&mut ack, at(41)).unwrap();
            assert!(!conn.reliability.has_pending());
        }
        let mut ack = server_datagram(LOCAL_ISN + 7, &[(true, 6), (false, 1)], None);
        conn.handle_datagram(&mut ack, at(42)).unwrap();
        let retry = conn
            .poll_transmit(at(42))
            .expect("retry source 1 without waiting for RTO");
        let packet = decode::<V1Datagram>(&retry.contents).unwrap();
        assert_eq!(packet.data.unwrap().header.sn_source_start, LOCAL_ISN + 1);
    }

    // oracle: spec MS-RDPEUDP §3.1.1.4.1. Retrying Source 1 does not acknowledge a new Source 8.
    #[test]
    fn acknowledging_an_earlier_retry_does_not_declare_later_sources_lost() {
        let mut conn = established(2);
        for _ in 0..7 {
            conn.send(vec![1]).unwrap();
            let _ = conn.poll_transmit(at(30)).unwrap();
        }
        let mut gap = server_datagram(LOCAL_ISN + 4, &[(true, 3), (false, 1)], None);
        conn.handle_datagram(&mut gap, at(40)).unwrap();
        let retry = conn.poll_transmit(at(40)).unwrap();
        let packet = decode::<V1Datagram>(&retry.contents).unwrap();
        assert_eq!(packet.data.unwrap().header.sn_source_start, LOCAL_ISN + 1);
        let mut ack = server_datagram(LOCAL_ISN + 4, &[(true, 4)], None);
        conn.handle_datagram(&mut ack, at(41)).unwrap();
        assert!(!conn.reliability.has_pending());
        assert_eq!(conn.v1_stats().unwrap().send_pending, 3);
        assert!(conn.poll_transmit(at(41)).is_none());
    }

    // oracle: spec MS-RDPEUDP §2.2.2.6. The reset stops before any unacknowledged Source.
    // Only LOCAL_ISN is confirmed while the first Source Packet awaits a retry.
    #[test]
    fn ack_of_acks_does_not_retire_a_queued_retransmission() {
        let mut conn = established(2);
        conn.send(b"hello".to_vec()).unwrap();
        let _ = conn.poll_transmit(at(30)).unwrap();
        conn.handle_timeout(at(1_030));
        assert!(conn.reliability.has_pending());
        conn.v1_since_ack_of_acks = V1_ACK_OF_ACKS_INTERVAL - 1;
        assert_eq!(conn.take_v1_ack_of_acks().unwrap().reset_seq_num, LOCAL_ISN);
    }

    fn fragmented_window() -> RdpeudpConnection {
        let mut conn = established(2);
        let packet = |n| server_datagram(LOCAL_ISN, &[(true, 1)], Some((REMOTE_ISN + n, b"x")));
        conn.handle_datagram(&mut packet(1), at(30)).unwrap();
        assert_eq!(conn.poll_event(), Some(Event::DataReceived(b"x".to_vec())));
        let _lost = conn.poll_transmit(at(30)).unwrap();
        for n in (3..=41).step_by(2) {
            conn.handle_datagram(&mut packet(n), at(40)).unwrap();
        }
        conn.handle_datagram(&mut packet(1), at(50)).unwrap();
        assert!(conn.poll_event().is_none());
        conn
    }

    // The newest data and the unconfirmed prefix are received. Every
    // intervening position alternates between a gap and a received packet.
    fn fragmented_ack(conn: &mut RdpeudpConnection) -> V1Datagram {
        let tx = conn.poll_transmit(at(50)).expect("expected an ACK");
        assert!(tx.contents.len() <= usize::from(conn.mtu().unwrap()));
        let ack = decode::<V1Datagram>(&tx.contents).unwrap();
        assert!(ack.header.flags.contains(V1Flags::ACK));
        assert_eq!(ack.header.sn_source_ack, REMOTE_ISN + 41);
        let elements = &ack.ack_vector.as_ref().unwrap().elements;
        assert!(!elements.is_empty());
        for (i, element) in elements.iter().enumerate() {
            assert_eq!(element.length, 0);
            assert_eq!(element.state.is_received(), i % 2 == 0, "vector offset {i}");
        }
        ack
    }

    fn check_standalone_ack(conn: &mut RdpeudpConnection) {
        let ack = fragmented_ack(conn);
        assert!(ack.data.is_none());
        assert_eq!(ack.ack_vector.unwrap().elements.len(), 41);
    }

    fn check_truncated_piggyback(conn: &mut RdpeudpConnection) {
        let ack = fragmented_ack(conn);
        assert!(ack.data.is_some());
        assert!(ack.ack_vector.unwrap().elements.len() < 41);
    }

    // oracle: spec MS-RDPEUDP §3.1.1.4. Acknowledgments are cumulative.
    // oracle: mutant dropping an unconfirmed prefix that still fits in one datagram.
    // The number of Sources acknowledged at once is implementation-specific.
    #[test]
    fn a_standalone_ack_covers_the_prefix_beyond_40_alternating_positions() {
        let mut conn = fragmented_window();
        check_standalone_ack(&mut conn);
        assert!(conn.poll_transmit(at(50)).is_none());
    }

    // oracle: mutant limiting every piggybacked ACK to the minimum capacity.
    #[test]
    fn spare_payload_space_carries_the_whole_vector_without_an_extra_packet() {
        let mut conn = fragmented_window();
        conn.send(vec![42; conn.max_payload() - 64]).unwrap();
        let ack = fragmented_ack(&mut conn);
        assert!(ack.data.is_some());
        assert_eq!(ack.ack_vector.unwrap().elements.len(), 41);
        assert!(conn.poll_transmit(at(50)).is_none());
    }

    // oracle: mutant counting only standalone ACKs and missing the one carrying data.
    #[test]
    fn a_full_data_packet_and_its_follow_up_each_count_as_one_ack() {
        let mut conn = fragmented_window();
        let before = conn.v1_stats().unwrap().acks_sent;
        conn.send(vec![42; conn.max_payload()]).unwrap();
        check_truncated_piggyback(&mut conn);
        check_standalone_ack(&mut conn);
        assert!(conn.poll_transmit(at(50)).is_none());
        assert_eq!(conn.v1_stats().unwrap().acks_sent - before, 2);
    }

    // oracle: mutant omitting the oldest positions after the standalone ACK was lost.
    #[test]
    fn the_first_truncated_reply_repeats_a_lost_ack_once_per_receive_update() {
        let mut conn = fragmented_window();
        check_standalone_ack(&mut conn);
        assert!(!conn.ack_pending);
        for _ in 0..2 {
            conn.send(vec![42; conn.max_payload()]).unwrap();
        }
        check_truncated_piggyback(&mut conn);
        check_standalone_ack(&mut conn);
        check_truncated_piggyback(&mut conn);
        assert!(conn.poll_transmit(at(50)).is_none());
    }

    fn config() -> ConnectionConfig {
        ConnectionConfig {
            initial_sequence_number: LOCAL_ISN,
            cookie_hash: Some([0x5A; 32]),
            ..ConnectionConfig::default()
        }
    }

    fn at(ms: u64) -> MonotonicInstant {
        MonotonicInstant::from_millis(ms)
    }

    fn syn_ack(version: u16) -> Vec<u8> {
        encode_vec(&V1Datagram {
            header: FecHeader {
                sn_source_ack: LOCAL_ISN,
                receive_window_size: 64,
                flags: V1Flags::SYN | V1Flags::ACK,
            },
            ack_vector: None,
            ack_of_acks: None,
            syn_data: Some(SynDataPayload {
                initial_sequence_number: REMOTE_ISN,
                upstream_mtu: 1232,
                downstream_mtu: 1232,
            }),
            correlation_id: None,
            syn_data_ex: Some(SynDataExPayload {
                syn_ex_flags: SynExFlags::VERSION_INFO_VALID,
                udp_ver: UdpVersion(version),
                cookie_hash: None,
            }),
            data: None,
        })
        .unwrap()
    }

    /// A server ACK (optionally carrying data) in MS-RDPEUDP framing.
    fn server_datagram(highest_seen: u32, received: &[(bool, u8)], data: Option<(u32, &[u8])>) -> Vec<u8> {
        encode_vec(&V1Datagram {
            header: FecHeader {
                sn_source_ack: highest_seen,
                receive_window_size: 64,
                flags: V1Flags::empty(),
            },
            ack_vector: Some(V1AckVectorHeader {
                elements: received
                    .iter()
                    .map(|(r, n)| V1AckVectorElement {
                        state: if *r {
                            VectorElementState::DatagramReceived
                        } else {
                            VectorElementState::DatagramNotYetReceived
                        },
                        length: n - 1, // wire runs are count - 1
                    })
                    .collect(),
            }),
            ack_of_acks: None,
            syn_data: None,
            correlation_id: None,
            syn_data_ex: None,
            data: data.map(|(seq, payload)| SourceData {
                header: SourcePayloadHeader {
                    sn_coded: seq,
                    sn_source_start: seq,
                },
                payload: payload.to_vec(),
            }),
        })
        .unwrap()
    }

    fn established(version: u16) -> RdpeudpConnection {
        let mut conn = RdpeudpConnection::connect(config(), at(0)).unwrap();
        let syn = conn.poll_transmit(at(0)).expect("client SYN");
        let decoded: V1Datagram = decode(&syn.contents).unwrap();
        assert!(decoded.header.flags.contains(V1Flags::SYN));

        let mut wire = syn_ack(version);
        conn.handle_datagram(&mut wire, at(20))
            .expect("SYN+ACK with an MS-RDPEUDP version is accepted");
        assert_eq!(conn.poll_event(), Some(Event::Connected));
        assert!(conn.is_established());

        let final_ack = conn.poll_transmit(at(20)).expect("final ACK");
        let decoded: V1Datagram = decode(&final_ack.contents).unwrap();
        assert!(decoded.header.flags.contains(V1Flags::ACK));
        assert_eq!(decoded.header.sn_source_ack, REMOTE_ISN);
        conn
    }

    #[test]
    fn version_2_syn_ack_selects_the_rdpeudp_framing() {
        let conn = established(2);
        assert_eq!(conn.params.as_ref().unwrap().wire, WireFormat::V1 { version: 2 });
        assert!(conn.effective_rto() >= Duration::from_millis(300));
        assert_eq!(conn.max_payload(), 1232 - V1_DATA_OVERHEAD);
    }

    #[test]
    fn version_1_uses_its_longer_timers() {
        let conn = established(1);
        assert!(conn.effective_rto() >= Duration::from_millis(500));
        assert_eq!(conn.ack_delay_timeout(), Duration::from_millis(200));
    }

    #[test]
    fn data_goes_out_as_a_source_packet_with_an_ack() {
        let mut conn = established(2);
        conn.send(b"hello".to_vec()).unwrap();
        let out = conn.poll_transmit(at(30)).expect("source packet");
        let datagram: V1Datagram = decode(&out.contents).unwrap();

        assert!(datagram.header.flags.contains(V1Flags::DATA | V1Flags::ACK));
        assert_eq!(datagram.header.sn_source_ack, REMOTE_ISN, "nothing received yet");
        let data = datagram.data.expect("source payload");
        assert_eq!(data.header.sn_source_start, LOCAL_ISN + 1);
        assert_eq!(data.header.sn_coded, LOCAL_ISN + 1);
        assert_eq!(data.payload, b"hello");
        assert_eq!(datagram.ack_vector.unwrap().elements.len(), 1);
        assert!(conn.poll_transmit(at(31)).is_none(), "single packet, no ack pending");
    }

    #[test]
    fn a_peer_ack_vector_retires_our_source_packet_and_no_retransmit_follows() {
        let mut conn = established(2);
        conn.send(b"hello".to_vec()).unwrap();
        let _ = conn.poll_transmit(at(30)).unwrap();

        // Server saw LOCAL_ISN+1 and acknowledges exactly it.
        let mut ack = server_datagram(LOCAL_ISN + 1, &[(true, 1)], None);
        conn.handle_datagram(&mut ack, at(60)).unwrap();

        // Well past any RTO: nothing to retransmit.
        conn.handle_timeout(at(5_000));
        let next = conn.poll_transmit(at(5_000));
        let is_data = next
            .as_ref()
            .and_then(|t| decode::<V1Datagram>(&t.contents).ok())
            .is_some_and(|d| d.data.is_some());
        assert!(!is_data, "acknowledged packet must not be retransmitted");
    }

    /// The client's final handshake ACK acknowledges exactly the SYN+ACK, so
    /// its single run must be encoded as 0x00, the same way build_v1_ack_parts
    /// encodes a run of one.
    #[test]
    fn the_final_handshake_ack_encodes_one_datagram_as_zero() {
        let mut conn = RdpeudpConnection::connect(config(), at(0)).unwrap();
        let _ = conn.poll_transmit(at(0)).expect("client SYN");
        let mut wire = syn_ack(2);
        conn.handle_datagram(&mut wire, at(20)).unwrap();

        let out = conn.poll_transmit(at(20)).expect("final ACK");
        let datagram: V1Datagram = decode(&out.contents).unwrap();
        assert_eq!(datagram.header.sn_source_ack, REMOTE_ISN);
        assert_eq!(
            datagram.ack_vector.unwrap().elements,
            vec![V1AckVectorElement {
                state: VectorElementState::DatagramReceived,
                length: 0,
            }]
        );
    }

    /// ACKs captured from Windows Server (10.0.0.12) over an MS-RDPEUDP
    /// version 2 tunnel, verbatim apart from `snSourceAck`, which is rebased
    /// onto this test's ISN:
    ///
    /// * after our first Source Packet (the TLS ClientHello, seq 1), the
    ///   ServerHello came back as `00 00 00 01 00 c8 00 0c 00 01 00 b5 ...`:
    ///   `snSourceAck` 1 and one element 0x00;
    /// * after four Source Packets (seq 1..=4, all of which the server acted
    ///   on: the TLS handshake finished), `00 00 00 04 00 c6 00 04 00 01 03 b5`:
    ///   `snSourceAck` 4 and one element 0x03.
    ///
    /// Read literally 0x00 would be an empty run and 0x03 would leave seq 1
    /// unacknowledged forever; Windows means "one" and "four", so the six-bit
    /// run length is count - 1.
    #[test]
    fn windows_ack_vector_runs_are_count_minus_one() {
        fn windows_ack(sn_source_ack: u32, element: u8, window: u16, flags: u16) -> Vec<u8> {
            let mut bytes = sn_source_ack.to_be_bytes().to_vec();
            bytes.extend_from_slice(&window.to_be_bytes());
            bytes.extend_from_slice(&flags.to_be_bytes());
            bytes.extend_from_slice(&[0x00, 0x01, element, 0xb5]);
            bytes
        }
        fn pending(conn: &RdpeudpConnection) -> usize {
            conn.send_window.as_ref().unwrap().pending_entries().count()
        }

        // One Source Packet, acknowledged by element 0x00.
        let mut conn = established(2);
        conn.send(b"ClientHello".to_vec()).unwrap();
        let _ = conn.poll_transmit(at(30)).unwrap();
        assert_eq!(pending(&conn), 1);
        let mut ack = windows_ack(LOCAL_ISN + 1, 0x00, 0x00c8, 0x000c);
        // The captured datagram also carried data; a bare ACK is enough here.
        ack[7] = 0x04;
        conn.handle_datagram(&mut ack, at(50)).unwrap();
        assert_eq!(pending(&conn), 0, "element 0x00 acknowledges exactly one datagram");

        // Four Source Packets, acknowledged by element 0x03.
        let mut conn = established(2);
        for payload in [&b"1"[..], b"2", b"3", b"4"] {
            conn.send(payload.to_vec()).unwrap();
            let _ = conn.poll_transmit(at(30)).unwrap();
        }
        assert_eq!(pending(&conn), 4);
        let mut ack = windows_ack(LOCAL_ISN + 4, 0x03, 0x00c6, 0x0004);
        conn.handle_datagram(&mut ack, at(50)).unwrap();
        assert_eq!(pending(&conn), 0, "element 0x03 acknowledges seq 4 down to seq 1");

        conn.handle_timeout(at(5_000));
        let retransmit = conn
            .poll_transmit(at(5_000))
            .and_then(|t| decode::<V1Datagram>(&t.contents).ok())
            .is_some_and(|d| d.data.is_some());
        assert!(!retransmit, "nothing left to retransmit");
    }

    // oracle: mutant considering only in-flight packets when processing a late ACK.
    #[test]
    fn a_late_ack_cancels_a_queued_but_unsent_retransmission() {
        let mut conn = established(2);
        conn.send(b"hello".to_vec()).unwrap();
        let _ = conn.poll_transmit(at(30)).unwrap();
        conn.handle_timeout(at(1_030));
        assert!(conn.reliability.has_pending());

        let mut ack = server_datagram(LOCAL_ISN + 1, &[(true, 1)], None);
        conn.handle_datagram(&mut ack, at(1_031)).unwrap();
        assert!(!conn.reliability.has_pending());
        conn.v1_since_ack_of_acks = V1_ACK_OF_ACKS_INTERVAL - 1;
        assert_eq!(conn.take_v1_ack_of_acks().unwrap().reset_seq_num, LOCAL_ISN + 1);
        assert!(conn.poll_transmit(at(1_031)).is_none());
        assert_eq!(conn.v1_stats().unwrap().retransmits, 0);
    }

    // oracle: spec MS-RDPEUDP §3.1.1.4, descending runs from snSourceAck.
    // Repeating a selective ACK must not free the hole or count its
    // neighboring bytes twice, even when two received runs are adjacent.
    #[test]
    fn selective_source_acks_keep_only_the_missing_payload_in_flight() {
        let mut conn = established(2);
        for n in 1..=5 {
            conn.send(vec![0xaa; n]).unwrap();
            let _ = conn.poll_transmit(at(30)).unwrap();
        }
        for time in [40, 41] {
            let mut ack = server_datagram(LOCAL_ISN + 5, &[(true, 1), (true, 1), (false, 1), (true, 2)], None);
            conn.handle_datagram(&mut ack, at(time)).unwrap();
            assert_eq!(conn.send_window.as_ref().unwrap().bytes_in_flight(), 3);
        }
        let mut ack = server_datagram(LOCAL_ISN + 5, &[(true, 5)], None);
        conn.handle_datagram(&mut ack, at(42)).unwrap();
        assert!(conn.send_window.as_ref().unwrap().is_empty());
    }

    #[test]
    fn an_unacknowledged_source_packet_is_retransmitted_with_a_new_coded_number() {
        let mut conn = established(2);
        conn.send(b"hello".to_vec()).unwrap();
        let _ = conn.poll_transmit(at(30)).unwrap();

        conn.handle_timeout(at(30 + 1_000));
        let again = conn.poll_transmit(at(30 + 1_000)).expect("retransmit");
        let datagram: V1Datagram = decode(&again.contents).unwrap();
        let data = datagram.data.expect("retransmitted source payload");
        assert_eq!(
            data.header.sn_source_start,
            LOCAL_ISN + 1,
            "same Source sequence number"
        );
        assert_eq!(data.header.sn_coded, LOCAL_ISN + 2, "new Coded sequence number");
        assert_eq!(data.payload, b"hello");
    }

    #[test]
    fn a_syn_ack_selecting_an_unknown_version_is_rejected() {
        let mut conn = RdpeudpConnection::connect(config(), at(0)).unwrap();
        let _ = conn.poll_transmit(at(0)).expect("client SYN");
        let mut wire = syn_ack(0x0004);
        conn.handle_datagram(&mut wire, at(20))
            .expect_err("version 4 is neither MS-RDPEUDP nor MS-RDPEUDP2");
    }

    #[test]
    fn a_syn_ack_selecting_a_version_above_the_offer_is_rejected() {
        let config = ConnectionConfig {
            offer_version: UdpVersion::V2,
            cookie_hash: None,
            ..config()
        };
        let mut conn = RdpeudpConnection::connect(config, at(0)).unwrap();
        let _ = conn.poll_transmit(at(0)).expect("client SYN");
        let mut wire = syn_ack(UdpVersion::V3.0);
        conn.handle_datagram(&mut wire, at(20))
            .expect_err("the SYN offered version 2, so version 3 is not supported by both endpoints");
    }

    /// A reset ahead of everything received would push the window base into
    /// the future and strand every later Source Packet below it.
    #[test]
    fn an_ack_of_acks_ahead_of_the_receive_window_is_ignored() {
        let mut conn = established(2);

        let mut first = server_datagram(LOCAL_ISN, &[(true, 1)], Some((REMOTE_ISN + 1, b"hello ")));
        conn.handle_datagram(&mut first, at(40)).unwrap();
        assert_eq!(conn.poll_event(), Some(Event::DataReceived(b"hello ".to_vec())));

        let mut ack_of_acks = encode_vec(&V1Datagram {
            header: FecHeader {
                sn_source_ack: LOCAL_ISN,
                receive_window_size: 64,
                flags: V1Flags::empty(),
            },
            ack_vector: Some(V1AckVectorHeader {
                elements: vec![V1AckVectorElement {
                    state: VectorElementState::DatagramReceived,
                    length: 0,
                }],
            }),
            ack_of_acks: Some(V1AckOfAcksHeader {
                reset_seq_num: REMOTE_ISN + 50,
            }),
            syn_data: None,
            correlation_id: None,
            syn_data_ex: None,
            data: None,
        })
        .unwrap();
        conn.handle_datagram(&mut ack_of_acks, at(41)).unwrap();

        let mut second = server_datagram(LOCAL_ISN, &[(true, 1)], Some((REMOTE_ISN + 2, b"world")));
        conn.handle_datagram(&mut second, at(42)).unwrap();
        assert_eq!(
            conn.poll_event(),
            Some(Event::DataReceived(b"world".to_vec())),
            "a bogus reset must not strand later Source Packets"
        );
    }

    /// A vector that runs far below anything outstanding is bounded by the
    /// window, not by the vector: 2048 elements of 64 must still resolve the
    /// one pending Source Packet and stop.
    #[test]
    fn an_oversized_ack_vector_still_acknowledges_what_is_pending() {
        let mut conn = established(2);
        conn.send(b"only".to_vec()).unwrap();
        let _ = conn.poll_transmit(at(30)).unwrap();
        assert_eq!(conn.send_window.as_ref().unwrap().pending_entries().count(), 1);

        let runs: Vec<(bool, u8)> = core::iter::repeat_n((true, 64), 2048).collect();
        let mut ack = server_datagram(LOCAL_ISN + 1, &runs, None);
        conn.handle_datagram(&mut ack, at(50)).unwrap();
        assert_eq!(conn.send_window.as_ref().unwrap().pending_entries().count(), 0);
    }

    #[test]
    fn server_data_is_delivered_in_order_and_acknowledged_from_the_highest_seen() {
        let mut conn = established(2);

        let mut second = server_datagram(LOCAL_ISN, &[(true, 1)], Some((REMOTE_ISN + 2, b"world")));
        conn.handle_datagram(&mut second, at(40)).unwrap();
        assert_eq!(conn.poll_event(), None, "out of order: held back");

        let mut first = server_datagram(LOCAL_ISN, &[(true, 1)], Some((REMOTE_ISN + 1, b"hello ")));
        conn.handle_datagram(&mut first, at(41)).unwrap();
        assert_eq!(conn.poll_event(), Some(Event::DataReceived(b"hello ".to_vec())));
        assert_eq!(conn.poll_event(), Some(Event::DataReceived(b"world".to_vec())));

        // The delayed ACK fires and reports both, walking down from the highest seen.
        conn.handle_timeout(at(41 + 250));
        let ack = conn.poll_transmit(at(41 + 250)).expect("standalone ACK");
        let datagram: V1Datagram = decode(&ack.contents).unwrap();
        assert!(datagram.header.flags.contains(V1Flags::ACK));
        assert!(datagram.header.flags.contains(V1Flags::ACKDELAYED));
        assert!(datagram.data.is_none());
        assert_eq!(datagram.header.sn_source_ack, REMOTE_ISN + 2);
        let elements = datagram.ack_vector.unwrap().elements;
        assert_eq!(elements.len(), 1);
        assert!(elements[0].state.is_received());
        assert_eq!(elements[0].length, 1, "two datagrams, encoded as count - 1");
    }

    fn receive_source(conn: &mut RdpeudpConnection, offset: u32, payload: &[u8], ms: u64) {
        let mut wire = server_datagram(LOCAL_ISN, &[(true, 1)], Some((REMOTE_ISN + offset, payload)));
        conn.handle_datagram(&mut wire, at(ms)).unwrap();
    }

    // oracle: mutant sending three gap reports before a briefly reordered packet arrives.
    #[test]
    fn short_reordering_only_reports_the_first_gap_and_its_closure() {
        let mut conn = established(2);
        receive_source(&mut conn, 2, b"b", 30);
        let first = conn.poll_transmit(at(30)).expect("first gap");
        let first: V1Datagram = decode(&first.contents).unwrap();
        assert_eq!(first.header.sn_source_ack, REMOTE_ISN + 2);
        assert!(!first.header.flags.contains(V1Flags::ACKDELAYED));
        for (offset, payload) in [(3, b"c"), (4, b"d")] {
            receive_source(&mut conn, offset, payload, 31);
            assert!(conn.poll_transmit(at(31)).is_none());
            assert_eq!(conn.poll_event(), None);
        }
        receive_source(&mut conn, 1, b"a", 32);
        for payload in [b"a", b"b", b"c", b"d"] {
            assert_eq!(conn.poll_event(), Some(Event::DataReceived(payload.to_vec())));
        }
        let closed = conn.poll_transmit(at(32)).expect("gap closed");
        let closed: V1Datagram = decode(&closed.contents).unwrap();
        // oracle: spec MS-RDPEUDP §2.2.2.1. The newest Source (+4) waited
        // for +1, even though the acknowledgment follows +1 immediately.
        assert_eq!(closed.header.sn_source_ack, REMOTE_ISN + 4);
        assert!(closed.header.flags.contains(V1Flags::ACKDELAYED));
        let elements = closed.ack_vector.unwrap().elements;
        assert_eq!(elements.len(), 1);
        assert!(elements[0].state.is_received());
        assert_eq!(elements[0].length, 3);
        conn.handle_timeout(at(50));
        assert!(conn.poll_transmit(at(50)).is_none());
        receive_source(&mut conn, 5, b"e", 51);
        let next = conn.poll_transmit(at(51)).expect("next in-order acknowledgment");
        let next: V1Datagram = decode(&next.contents).unwrap();
        assert!(!next.header.flags.contains(V1Flags::ACKDELAYED));
    }

    // oracle: mutant rearming the coalescing deadline on every arrival or partial gap fill.
    #[test]
    fn overlapping_gaps_do_not_postpone_feedback_or_ordered_delivery() {
        let mut conn = established(2);
        receive_source(&mut conn, 2, b"b", 30);
        conn.poll_transmit(at(30)).expect("first gap");
        receive_source(&mut conn, 4, b"d", 31);
        assert!(conn.poll_transmit(at(31)).is_none());
        // The handshake took 20 ms. Feedback is due at the first gap + half that RTT.
        assert_eq!(conn.poll_timeout(), Some(at(40)));
        receive_source(&mut conn, 1, b"a", 38);
        for payload in [b"a", b"b"] {
            assert_eq!(conn.poll_event(), Some(Event::DataReceived(payload.to_vec())));
        }
        assert_eq!(conn.poll_event(), None);
        receive_source(&mut conn, 5, b"e", 39);
        assert!(conn.poll_transmit(at(39)).is_none());
        assert_eq!(conn.poll_timeout(), Some(at(40)));
        conn.handle_timeout(at(40));
        let ack = conn.poll_transmit(at(40)).expect("feedback on time");
        let ack: V1Datagram = decode(&ack.contents).unwrap();
        assert!(ack.header.flags.contains(V1Flags::ACKDELAYED));
        assert_eq!(ack.header.sn_source_ack, REMOTE_ISN + 5);
        let elements = ack.ack_vector.unwrap().elements;
        assert_eq!(elements.len(), 3);
        assert!(elements[0].state.is_received());
        assert_eq!(elements[0].length, 1);
        assert!(!elements[1].state.is_received());
        assert_eq!(elements[1].length, 0);
        assert!(elements[2].state.is_received());
        assert_eq!(elements[2].length, 1);
    }

    // oracle: mutant delaying an ACK for a duplicate or for an in-order packet.
    #[test]
    fn gap_coalescing_never_holds_duplicates_or_in_order_traffic() {
        let mut conn = established(1);
        receive_source(&mut conn, 1, b"a", 30);
        conn.poll_transmit(at(30)).expect("in order");
        receive_source(&mut conn, 3, b"c", 31);
        conn.poll_transmit(at(31)).expect("first gap");
        receive_source(&mut conn, 4, b"d", 32);
        assert!(conn.poll_transmit(at(32)).is_none());
        receive_source(&mut conn, 3, b"c", 33);
        conn.poll_transmit(at(33)).expect("duplicate");
        assert_eq!(conn.poll_event(), Some(Event::DataReceived(b"a".to_vec())));
        assert_eq!(conn.poll_event(), None);
    }

    #[test]
    fn a_gap_is_reported_as_not_yet_received() {
        let mut conn = established(2);
        let mut third = server_datagram(LOCAL_ISN, &[(true, 1)], Some((REMOTE_ISN + 3, b"c")));
        conn.handle_datagram(&mut third, at(40)).unwrap();
        conn.handle_timeout(at(400));
        let ack = conn.poll_transmit(at(400)).expect("ACK");
        let datagram: V1Datagram = decode(&ack.contents).unwrap();
        assert_eq!(datagram.header.sn_source_ack, REMOTE_ISN + 3);
        let elements = datagram.ack_vector.unwrap().elements;
        // Highest first: +3 received, then +2 and +1 missing.
        assert!(elements[0].state.is_received());
        assert_eq!(elements[0].length, 0, "one datagram");
        assert!(!elements[1].state.is_received());
        assert_eq!(elements[1].length, 1, "two datagrams");
    }

    #[test]
    fn version_3_still_selects_the_rdpeudp2_framing() {
        let mut conn = RdpeudpConnection::connect(config(), at(0)).unwrap();
        let _ = conn.poll_transmit(at(0));
        let mut wire = syn_ack(0x0101);
        conn.handle_datagram(&mut wire, at(20)).unwrap();
        assert_eq!(conn.params.as_ref().unwrap().wire, WireFormat::V2);
    }
}
