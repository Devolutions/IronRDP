//! The RTP data mode of the DirectStream data channel (`a=x-data-protocol: rtp`).
//!
//! In this mode the data channel travels as SRTP on the `m=x-data` media section instead of a WebRTC data channel:
//!
//! - each message (one write of RDP bytes) is cut into chunks of at most [`MAX_CHUNK`] bytes, and each chunk carries a
//!   data packet header ([`DataPacketHeader`]) as the payload of one RTP packet of type [`DATA_PAYLOAD_TYPE`];
//! - the receiver asks for lost packets with RTCP generic NACKs ([RFC 4585] section 6.2.1);
//! - the sender answers with retransmissions on payload type [`RTX_PAYLOAD_TYPE`] in the format of [RFC 4588]: a
//!   separate SSRC, its own sequence numbers, and the original sequence number before the original payload.
//!
//! [`RtpDataSender`] and [`RtpDataReceiver`] implement both ends without I/O.
//! The media stack bounds how long its receiver waits for a missing packet and then skips it; IronRDP carries an RDP
//! byte stream, so its receiver keeps asking until [`ReceiverConfig::give_up_after`] and then fails the channel.
//! See `PROTOCOL.md` for the evidence and for what was not recovered.
//!
//! [RFC 4585]: https://www.rfc-editor.org/rfc/rfc4585#section-6.2.1
//! [RFC 4588]: https://www.rfc-editor.org/rfc/rfc4588#section-4

use core::fmt;
use core::time::Duration;
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

use crate::rtp::RtpPacket;

/// Payload type of data packets (`a=rtpmap:127 x-data/90000`).
pub const DATA_PAYLOAD_TYPE: u8 = 127;

/// Payload type of retransmissions (`a=rtpmap:126 rtx/90000`, `a=fmtp:126 apt=127`).
pub const RTX_PAYLOAD_TYPE: u8 = 126;

/// RTP clock rate of both payload types.
pub const CLOCK_RATE: u32 = 90_000;

/// Largest data packet: data packet header and chunk, without the RTP header.
pub const MAX_DATA_PACKET: usize = 1200;

/// Length of the data packet header without extension words.
pub const HEADER_LEN: usize = 6;

/// Largest chunk of a data packet without extension words.
pub const MAX_CHUNK: usize = MAX_DATA_PACKET - HEADER_LEN;

/// Most chunks one message may span.
pub const MAX_CHUNKS: usize = 256;

/// Largest message the packetizer accepts.
pub const MAX_MESSAGE: usize = MAX_CHUNKS * MAX_CHUNK;

/// Highest data identifier: the header keeps six bits for it.
pub const MAX_DATA_ID: u8 = 0x3F;

const FIRST_CHUNK_FLAG: u8 = 0x80;
const RTP_HEADER_LEN: usize = 12;
const RTP_VERSION: u8 = 0x80;
const RTCP_RTPFB: u8 = 205;
const NACK_FMT: u8 = 1;
/// Largest RTCP packet the media stack fills with NACK items.
const MAX_NACK_PACKET: usize = 1300;
/// Highest packet count `BLP` reaches past its `PID` ([RFC 4585] section 6.2.1).
const BLP_SPAN: u16 = 16;

/// Error raised by the data mode codecs and state machines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XDataError {
    /// A data packet is shorter than its header, or its header leaves no payload.
    Truncated,
    /// The packetizer was given an empty message.
    EmptyMessage,
    /// The packetizer was given a message of more than [`MAX_CHUNKS`] chunks.
    MessageTooLarge(usize),
    /// A data identifier above [`MAX_DATA_ID`].
    InvalidDataId(u8),
    /// An RTCP packet is not a well-formed generic NACK.
    InvalidNack,
    /// A packet the receiver needed was not recovered in time.
    Unrecoverable(u16),
    /// More packets wait for a missing one than the receiver buffers.
    ReorderOverflow,
    /// The data packets of a message do not follow each other, so the byte stream has a hole.
    MessageLost,
}

impl fmt::Display for XDataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("data packet is truncated"),
            Self::EmptyMessage => f.write_str("data message is empty"),
            Self::MessageTooLarge(len) => write!(f, "data message of {len} bytes exceeds {MAX_MESSAGE} bytes"),
            Self::InvalidDataId(id) => write!(f, "data identifier {id} exceeds {MAX_DATA_ID}"),
            Self::InvalidNack => f.write_str("RTCP packet is not a generic NACK"),
            Self::Unrecoverable(sequence) => write!(f, "RTP data packet {sequence} was not recovered in time"),
            Self::ReorderOverflow => f.write_str("too many RTP data packets wait for a missing one"),
            Self::MessageLost => f.write_str("a data message lost a chunk"),
        }
    }
}

impl core::error::Error for XDataError {}

/// The header the media stack's data packetizer puts before each chunk.
///
/// ```text
///  0               1               2               3
/// +-+-+-----------+---------------+---------------+---------------+
/// |F|r|  data id  |       sequence number         |  chunks - 1   |
/// +-+-+-----------+---------------+---------------+---------------+
/// |  4n + 1       |       n       |  n extension words (32 bits, big endian) ...
/// +---------------+---------------+-------------------------------
/// ```
///
/// `F` marks the first chunk of a message.
/// Bit `r` is never set by the packetizer and is ignored here.
/// The sequence number counts chunks of every message of one data identifier.
/// The chunk count is written in every chunk; the receiver reads it from the first.
/// Byte 4 counts the header bytes after it, so the chunk starts at offset `5 + byte 4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPacketHeader {
    /// First chunk of a message.
    pub first: bool,
    /// Data identifier, at most [`MAX_DATA_ID`].
    pub data_id: u8,
    pub sequence: u16,
    /// Chunks of the message, 1 to [`MAX_CHUNKS`].
    pub chunk_count: u16,
    /// Extension words; the media stack's packetizer fills them from its caller.
    pub extensions: Vec<u32>,
}

impl DataPacketHeader {
    /// Length of the encoded header.
    pub fn len(&self) -> usize {
        HEADER_LEN + 4 * self.extensions.len()
    }

    /// Whether the header has no extension words, the shortest form.
    pub fn is_empty(&self) -> bool {
        self.extensions.is_empty()
    }

    /// Appends the encoded header.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), XDataError> {
        if MAX_DATA_ID < self.data_id {
            return Err(XDataError::InvalidDataId(self.data_id));
        }
        let chunks_minus_one = self
            .chunk_count
            .checked_sub(1)
            .and_then(|count| u8::try_from(count).ok())
            .ok_or_else(|| XDataError::MessageTooLarge(usize::from(self.chunk_count) * MAX_CHUNK))?;
        let words = u8::try_from(self.extensions.len())
            .ok()
            .filter(|words| *words <= 63)
            .ok_or(XDataError::Truncated)?;
        out.push(if self.first {
            self.data_id | FIRST_CHUNK_FLAG
        } else {
            self.data_id
        });
        out.extend_from_slice(&self.sequence.to_be_bytes());
        out.push(chunks_minus_one);
        out.push(4 * words + 1);
        out.push(words);
        for word in &self.extensions {
            out.extend_from_slice(&word.to_be_bytes());
        }
        Ok(())
    }

    /// Decodes the header of a data packet and returns it with the offset of the chunk.
    ///
    /// Like the media stack, it refuses a packet shorter than seven bytes or whose header leaves no chunk.
    pub fn decode(packet: &[u8]) -> Result<(Self, usize), XDataError> {
        if packet.len() <= HEADER_LEN {
            return Err(XDataError::Truncated);
        }
        let offset = usize::from(packet[4]) + 5;
        if packet.len() <= offset {
            return Err(XDataError::Truncated);
        }
        let words = usize::from(packet[5]).min(offset.saturating_sub(HEADER_LEN) / 4);
        let extensions = packet[HEADER_LEN..HEADER_LEN + 4 * words]
            .chunks_exact(4)
            .map(|word| u32::from_be_bytes([word[0], word[1], word[2], word[3]]))
            .collect();
        Ok((
            Self {
                first: packet[0] & FIRST_CHUNK_FLAG != 0,
                data_id: packet[0] & MAX_DATA_ID,
                sequence: u16::from_be_bytes([packet[1], packet[2]]),
                chunk_count: u16::from(packet[3]) + 1,
                extensions,
            },
            offset,
        ))
    }
}

/// Cuts messages into data packets.
#[derive(Debug, Clone)]
pub struct DataPacketizer {
    data_id: u8,
    sequence: u16,
}

impl DataPacketizer {
    /// A packetizer for one data identifier, starting at sequence number 0 like the media stack's.
    pub fn new(data_id: u8) -> Result<Self, XDataError> {
        if MAX_DATA_ID < data_id {
            return Err(XDataError::InvalidDataId(data_id));
        }
        Ok(Self { data_id, sequence: 0 })
    }

    /// Cuts one message into data packets of at most [`MAX_DATA_PACKET`] bytes.
    pub fn packetize(&mut self, message: &[u8]) -> Result<Vec<Vec<u8>>, XDataError> {
        if message.is_empty() {
            return Err(XDataError::EmptyMessage);
        }
        let chunk_count = message.len().div_ceil(MAX_CHUNK);
        if MAX_CHUNKS < chunk_count {
            return Err(XDataError::MessageTooLarge(message.len()));
        }
        let chunk_count = u16::try_from(chunk_count).map_err(|_| XDataError::MessageTooLarge(message.len()))?;
        message
            .chunks(MAX_CHUNK)
            .enumerate()
            .map(|(index, chunk)| {
                let header = DataPacketHeader {
                    first: index == 0,
                    data_id: self.data_id,
                    sequence: self.sequence,
                    chunk_count,
                    extensions: Vec::new(),
                };
                self.sequence = self.sequence.wrapping_add(1);
                let mut packet = Vec::with_capacity(HEADER_LEN + chunk.len());
                header.encode(&mut packet)?;
                packet.extend_from_slice(chunk);
                Ok(packet)
            })
            .collect()
    }
}

/// What a data packet did to the depacketizer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Depacketized {
    /// The packet completed a message.
    Message(Vec<u8>),
    /// The packet continued a message.
    Pending,
    /// The packet showed that the message in progress lost a chunk; it was dropped, and so is every chunk until the
    /// next first chunk.
    Lost,
    /// The packet belongs to a message already dropped.
    Discarded,
}

/// Reassembles messages from data packets that arrive in order.
///
/// It follows the media stack's depacketizer: a chunk whose sequence number does not follow the previous one drops the
/// message in progress, and chunks are discarded until the next first chunk.
#[derive(Debug, Clone, Default)]
pub struct DataDepacketizer {
    state: Option<Reassembly>,
    last_sequence: Option<u16>,
}

#[derive(Debug, Clone)]
struct Reassembly {
    data: Vec<u8>,
    remaining: u16,
}

impl DataDepacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next data packet.
    pub fn push(&mut self, packet: &[u8]) -> Result<Depacketized, XDataError> {
        let (header, offset) = DataPacketHeader::decode(packet)?;
        let chunk = &packet[offset..];
        let follows = self
            .last_sequence
            .is_none_or(|last| last.wrapping_add(1) == header.sequence);
        self.last_sequence = Some(header.sequence);

        if header.first {
            // A message still in progress lost its last chunks.
            let lost = self.state.take().is_some();
            if header.chunk_count == 1 {
                return Ok(Depacketized::Message(chunk.to_vec()));
            }
            let mut data = Vec::with_capacity(usize::from(header.chunk_count) * MAX_CHUNK);
            data.extend_from_slice(chunk);
            self.state = Some(Reassembly {
                data,
                remaining: header.chunk_count - 1,
            });
            return Ok(if lost {
                Depacketized::Lost
            } else {
                Depacketized::Pending
            });
        }

        let Some(state) = self.state.as_mut() else {
            return Ok(Depacketized::Discarded);
        };
        if !follows {
            self.state = None;
            return Ok(Depacketized::Lost);
        }
        state.data.extend_from_slice(chunk);
        state.remaining -= 1;
        if state.remaining == 0 {
            let data = self.state.take().map(|state| state.data).unwrap_or_default();
            return Ok(Depacketized::Message(data));
        }
        Ok(Depacketized::Pending)
    }
}

/// An RTCP generic NACK ([RFC 4585] section 6.2.1).
///
/// [RFC 4585]: https://www.rfc-editor.org/rfc/rfc4585#section-6.2.1
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericNack {
    /// SSRC of the packet sender, the receiver asking for retransmission.
    pub sender_ssrc: u32,
    /// SSRC of the media source the lost packets came from.
    pub media_ssrc: u32,
    /// Sequence numbers of the lost packets.
    pub lost: Vec<u16>,
}

impl GenericNack {
    /// Encodes the NACK the way the media stack fills it: each sequence number either sets a `BLP` bit of the current
    /// item, when it is at most 16 past its `PID`, or starts a new item.
    ///
    /// Items that do not fit in 1300 bytes are left out; the returned count says how many sequence numbers were
    /// written.
    pub fn encode(&self) -> (Vec<u8>, usize) {
        let mut items: Vec<(u16, u16)> = Vec::new();
        let mut written = 0;
        for &sequence in &self.lost {
            if let Some((pid, blp)) = items.last_mut() {
                let distance = sequence.wrapping_sub(*pid);
                if (1..=BLP_SPAN).contains(&distance) {
                    *blp |= 1 << (distance - 1);
                    written += 1;
                    continue;
                }
            }
            if MAX_NACK_PACKET < 12 + 4 * (items.len() + 1) {
                break;
            }
            items.push((sequence, 0));
            written += 1;
        }
        let words = u16::try_from(2 + items.len()).unwrap_or(u16::MAX);
        let mut out = Vec::with_capacity(12 + 4 * items.len());
        out.push(RTP_VERSION | NACK_FMT);
        out.push(RTCP_RTPFB);
        out.extend_from_slice(&words.to_be_bytes());
        out.extend_from_slice(&self.sender_ssrc.to_be_bytes());
        out.extend_from_slice(&self.media_ssrc.to_be_bytes());
        for (pid, blp) in items {
            out.extend_from_slice(&pid.to_be_bytes());
            out.extend_from_slice(&blp.to_be_bytes());
        }
        (out, written)
    }

    /// Decodes one RTCP packet; `None` when it is not a generic NACK.
    pub fn decode(packet: &[u8]) -> Result<Option<Self>, XDataError> {
        let Some(header) = packet.get(..4) else {
            return Err(XDataError::InvalidNack);
        };
        if header[1] != RTCP_RTPFB || header[0] & 0x1F != NACK_FMT {
            return Ok(None);
        }
        let len = 4 * usize::from(u16::from_be_bytes([header[2], header[3]])) + 4;
        if len < 12 || packet.len() < len {
            return Err(XDataError::InvalidNack);
        }
        let word = |at: usize| u32::from_be_bytes([packet[at], packet[at + 1], packet[at + 2], packet[at + 3]]);
        let mut lost = Vec::new();
        for item in packet[12..len].chunks_exact(4) {
            let pid = u16::from_be_bytes([item[0], item[1]]);
            let blp = u16::from_be_bytes([item[2], item[3]]);
            lost.push(pid);
            for bit in 0..BLP_SPAN {
                if blp & (1 << bit) != 0 {
                    lost.push(pid.wrapping_add(bit + 1));
                }
            }
        }
        Ok(Some(Self {
            sender_ssrc: word(4),
            media_ssrc: word(8),
            lost,
        }))
    }
}

/// Splits an RTCP compound packet into its packets.
pub fn rtcp_packets(compound: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = compound;
    core::iter::from_fn(move || {
        let header = rest.get(..4)?;
        let len = (4 * usize::from(u16::from_be_bytes([header[2], header[3]])) + 4).min(rest.len());
        let (packet, tail) = rest.split_at(len);
        rest = tail;
        Some(packet)
    })
}

/// Whether a datagram that is RTP or RTCP by its first byte is RTCP ([RFC 5761] section 4).
///
/// [RFC 5761]: https://www.rfc-editor.org/rfc/rfc5761#section-4
pub fn is_rtcp(datagram: &[u8]) -> bool {
    datagram.get(1).is_some_and(|byte| (192..=223).contains(byte))
}

/// Whether a datagram is RTP of the data channel: payload type [`DATA_PAYLOAD_TYPE`] or [`RTX_PAYLOAD_TYPE`].
pub fn is_data_rtp(datagram: &[u8]) -> bool {
    !is_rtcp(datagram)
        && datagram
            .get(1)
            .is_some_and(|byte| matches!(byte & 0x7F, DATA_PAYLOAD_TYPE | RTX_PAYLOAD_TYPE))
}

/// The RTP sequence number of an extended index.
fn low16(index: u64) -> u16 {
    u16::try_from(index & 0xFFFF).unwrap_or_default()
}

/// Builds an RTP packet with one CSRC.
fn rtp_packet(payload_type: u8, sequence: u16, timestamp: u32, ssrc: u32, csrc: u32, payload: &[&[u8]]) -> Vec<u8> {
    let len: usize = payload.iter().map(|part| part.len()).sum();
    let mut out = Vec::with_capacity(RTP_HEADER_LEN + 4 + len);
    out.push(RTP_VERSION | 1);
    out.push(payload_type);
    out.extend_from_slice(&sequence.to_be_bytes());
    out.extend_from_slice(&timestamp.to_be_bytes());
    out.extend_from_slice(&ssrc.to_be_bytes());
    out.extend_from_slice(&csrc.to_be_bytes());
    for part in payload {
        out.extend_from_slice(part);
    }
    out
}

/// Parameters of the sending end.
#[derive(Debug, Clone)]
pub struct SenderConfig {
    /// SSRC of the data packets.
    pub ssrc: u32,
    /// SSRC of the retransmissions (`a=ssrc-group:FID <ssrc> <rtx_ssrc>`).
    pub rtx_ssrc: u32,
    /// Data identifier written in each data packet header.
    pub data_id: u8,
    /// Sequence number of the first data packet.
    pub initial_sequence: u16,
    /// Sequence number of the first retransmission.
    pub initial_rtx_sequence: u16,
    /// Data packets kept for retransmission.
    pub history: usize,
}

/// Sending end of the RTP data mode.
#[derive(Debug)]
pub struct RtpDataSender {
    config: SenderConfig,
    packetizer: DataPacketizer,
    sequence: u16,
    rtx_sequence: u16,
    /// Sent data packets: sequence number, timestamp and data packet.
    history: VecDeque<(u16, u32, Vec<u8>)>,
}

impl RtpDataSender {
    pub fn new(config: SenderConfig) -> Result<Self, XDataError> {
        Ok(Self {
            packetizer: DataPacketizer::new(config.data_id)?,
            sequence: config.initial_sequence,
            rtx_sequence: config.initial_rtx_sequence,
            history: VecDeque::new(),
            config,
        })
    }

    /// SSRC of the data packets.
    pub fn ssrc(&self) -> u32 {
        self.config.ssrc
    }

    /// Cuts a message into RTP packets, unprotected, and keeps them for retransmission.
    ///
    /// The CSRC list carries the sender's own SSRC, as the media stack's data device writes it for a single-SSRC
    /// range; the marker bit stays clear.
    pub fn send(&mut self, message: &[u8], timestamp: u32) -> Result<Vec<Vec<u8>>, XDataError> {
        let packets = self.packetizer.packetize(message)?;
        let mut out = Vec::with_capacity(packets.len());
        for packet in packets {
            let sequence = self.sequence;
            self.sequence = self.sequence.wrapping_add(1);
            out.push(rtp_packet(
                DATA_PAYLOAD_TYPE,
                sequence,
                timestamp,
                self.config.ssrc,
                self.config.ssrc,
                &[&packet],
            ));
            if self.history.len() == self.config.history {
                self.history.pop_front();
            }
            self.history.push_back((sequence, timestamp, packet));
        }
        Ok(out)
    }

    /// Answers the generic NACKs of an RTCP compound packet with retransmissions, unprotected.
    ///
    /// NACKs for another media SSRC and sequence numbers no longer in the history are ignored.
    pub fn handle_rtcp(&mut self, compound: &[u8]) -> Result<Vec<Vec<u8>>, XDataError> {
        let mut out = Vec::new();
        for packet in rtcp_packets(compound) {
            let Some(nack) = GenericNack::decode(packet)? else {
                continue;
            };
            if nack.media_ssrc != self.config.ssrc {
                continue;
            }
            out.extend(nack.lost.into_iter().filter_map(|sequence| self.retransmit(sequence)));
        }
        Ok(out)
    }

    /// Retransmits the last data packet, unprotected; `None` before the first one.
    ///
    /// A receiver learns of a lost packet from the packets after it, so the loss of the last packets of a burst goes
    /// unnoticed until more data follows.
    /// IronRDP's driver sends this probe when the sender has been idle for a while; the receiver drops it as a
    /// duplicate or, when it lost the tail, asks for what is missing.
    /// The media stack was not seen sending such probes.
    pub fn probe_tail(&mut self) -> Option<Vec<u8>> {
        let (sequence, _, _) = self.history.back()?;
        self.retransmit(*sequence)
    }

    /// The retransmission of a data packet still in the history ([RFC 4588] section 4).
    ///
    /// [RFC 4588]: https://www.rfc-editor.org/rfc/rfc4588#section-4
    fn retransmit(&mut self, sequence: u16) -> Option<Vec<u8>> {
        let (_, timestamp, data) = self.history.iter().find(|(kept, _, _)| *kept == sequence)?;
        let rtx_sequence = self.rtx_sequence;
        self.rtx_sequence = self.rtx_sequence.wrapping_add(1);
        Some(rtp_packet(
            RTX_PAYLOAD_TYPE,
            rtx_sequence,
            *timestamp,
            self.config.rtx_ssrc,
            self.config.ssrc,
            &[&sequence.to_be_bytes(), data],
        ))
    }
}

/// Parameters of the receiving end.
#[derive(Debug, Clone)]
pub struct ReceiverConfig {
    /// SSRC written as the sender of NACKs.
    pub local_ssrc: u32,
    /// SSRC of the peer's data packets; when `None`, learned from the first data packet, or from the CSRC of a
    /// retransmission that arrives first.
    pub remote_ssrc: Option<u32>,
    /// SSRC of the peer's retransmissions; any SSRC is accepted when `None`.
    pub remote_rtx_ssrc: Option<u32>,
    /// Time between two NACKs of the same packet.
    ///
    /// The media stack asks again after its round-trip time estimate plus 20 ms.
    pub nack_interval: Duration,
    /// Time after which a packet still missing fails the receiver.
    pub give_up_after: Duration,
    /// Packets kept while waiting for a missing one.
    pub max_buffered: usize,
}

impl ReceiverConfig {
    /// Default parameters for a peer of known or unknown SSRC.
    pub fn new(local_ssrc: u32) -> Self {
        Self {
            local_ssrc,
            remote_ssrc: None,
            remote_rtx_ssrc: None,
            nack_interval: Duration::from_millis(100),
            give_up_after: Duration::from_secs(10),
            max_buffered: 8192,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Missing {
    since: Instant,
    next_nack: Instant,
}

/// Receiving end of the RTP data mode: reorders, asks for lost packets, and reassembles messages.
#[derive(Debug)]
pub struct RtpDataReceiver {
    config: ReceiverConfig,
    remote_ssrc: Option<u32>,
    /// Extended sequence number of the next packet to deliver.
    next: Option<u64>,
    /// Extended sequence number of the highest packet seen.
    highest: Option<u64>,
    buffered: BTreeMap<u64, Vec<u8>>,
    missing: BTreeMap<u64, Missing>,
    depacketizer: DataDepacketizer,
}

impl RtpDataReceiver {
    pub fn new(config: ReceiverConfig) -> Self {
        Self {
            remote_ssrc: config.remote_ssrc,
            config,
            next: None,
            highest: None,
            buffered: BTreeMap::new(),
            missing: BTreeMap::new(),
            depacketizer: DataDepacketizer::new(),
        }
    }

    /// Takes one unprotected RTP packet and returns the messages it completed, in order.
    ///
    /// Packets of other payload types or SSRCs are ignored.
    /// The first packet to arrive also marks as missing the packets its data packet header says came before it.
    pub fn receive(&mut self, packet: &[u8], now: Instant) -> Result<Vec<Vec<u8>>, XDataError> {
        let Some(rtp) = RtpPacket::parse(packet) else {
            return Ok(Vec::new());
        };
        let (sequence, payload) = match rtp.header.payload_type {
            DATA_PAYLOAD_TYPE => {
                if *self.remote_ssrc.get_or_insert(rtp.header.ssrc) != rtp.header.ssrc {
                    return Ok(Vec::new());
                }
                (rtp.header.sequence_number, rtp.payload)
            }
            RTX_PAYLOAD_TYPE => {
                if self.config.remote_rtx_ssrc.is_some_and(|ssrc| ssrc != rtp.header.ssrc) {
                    return Ok(Vec::new());
                }
                let Some((osn, payload)) = rtp.payload.split_first_chunk::<2>() else {
                    return Ok(Vec::new());
                };
                // A retransmission keeps the CSRC list of the original packet (RFC 4588 section 4), where the data
                // packetizer writes the data SSRC, so a retransmission arriving first still names the source to ask.
                if self.remote_ssrc.is_none() && packet[0] & 0x0F != 0 {
                    self.remote_ssrc = packet
                        .get(RTP_HEADER_LEN..RTP_HEADER_LEN + 4)
                        .map(|csrc| u32::from_be_bytes([csrc[0], csrc[1], csrc[2], csrc[3]]));
                }
                (u16::from_be_bytes(*osn), payload)
            }
            _ => return Ok(Vec::new()),
        };

        let index = self.extend(sequence);
        let next = match self.next {
            Some(next) => next,
            None => {
                // The packetizer numbers every data packet from 0, in step with the RTP sequence number, so the
                // first packet to arrive tells how many were sent before it.
                let (header, _) = DataPacketHeader::decode(payload)?;
                let preceding = u64::from(header.sequence).min(u64::try_from(self.config.max_buffered).unwrap_or(0));
                let first = index - preceding;
                for gap in first..index {
                    self.missing.insert(
                        gap,
                        Missing {
                            since: now,
                            next_nack: now,
                        },
                    );
                }
                self.highest = Some(index);
                self.next = Some(first);
                first
            }
        };
        if index < next || self.buffered.contains_key(&index) {
            return Ok(Vec::new());
        }
        self.missing.remove(&index);
        let highest = self.highest.unwrap_or(index);
        if highest < index {
            for gap in highest + 1..index {
                self.missing.insert(
                    gap,
                    Missing {
                        since: now,
                        next_nack: now,
                    },
                );
            }
        }
        self.highest = Some(highest.max(index));
        if self.config.max_buffered <= self.buffered.len() {
            return Err(XDataError::ReorderOverflow);
        }
        self.buffered.insert(index, payload.to_vec());

        let mut messages = Vec::new();
        let mut next = next;
        while let Some(data) = self.buffered.remove(&next) {
            next += 1;
            match self.depacketizer.push(&data)? {
                Depacketized::Message(message) => messages.push(message),
                Depacketized::Pending => {}
                Depacketized::Lost | Depacketized::Discarded => return Err(XDataError::MessageLost),
            }
        }
        self.next = Some(next);
        Ok(messages)
    }

    /// When [`Self::handle_timeout`] has a NACK to send or a packet to give up on.
    pub fn poll_timeout(&self) -> Option<Instant> {
        self.missing.values().map(|missing| missing.next_nack).min()
    }

    /// Returns the generic NACK due at `now`, unprotected, or fails when a packet stayed missing too long.
    ///
    /// While the peer's data SSRC is unknown, no NACK can name the source, so none is sent; the timers still move on,
    /// and a packet that stays missing still fails the receiver.
    pub fn handle_timeout(&mut self, now: Instant) -> Result<Option<Vec<u8>>, XDataError> {
        let mut lost = Vec::new();
        for (index, missing) in &mut self.missing {
            if now < missing.next_nack {
                continue;
            }
            if self.config.give_up_after <= now.duration_since(missing.since) {
                return Err(XDataError::Unrecoverable(low16(*index)));
            }
            missing.next_nack = now + self.config.nack_interval;
            lost.push(low16(*index));
        }
        let Some(media_ssrc) = self.remote_ssrc else {
            return Ok(None);
        };
        if lost.is_empty() {
            return Ok(None);
        }
        let (packet, _) = GenericNack {
            sender_ssrc: self.config.local_ssrc,
            media_ssrc,
            lost,
        }
        .encode();
        Ok(Some(packet))
    }

    /// Extends a 16-bit sequence number to the index closest to the highest one seen.
    fn extend(&self, sequence: u16) -> u64 {
        let Some(highest) = self.highest else {
            // Start far from zero so that packets reordered before the first one still extend below it.
            return (1 << 32) | u64::from(sequence);
        };
        let candidate = (highest & !0xFFFF) | u64::from(sequence);
        let window = 1u64 << 16;
        if candidate + window / 2 < highest {
            candidate + window
        } else if highest + window / 2 < candidate && window <= candidate {
            candidate - window
        } else {
            candidate
        }
    }
}
