//! Raw UDP filter (`RawUdpRdpTransportFilter`), the framing of the AVD Nano side transport.
//!
//! Each SMILES link packet carries one raw UDP packet: either an MS-RDPEUDP SYN or SYN+ACK, sent as is, or a payload
//! framed with a flag byte at offset 7 that names its payload type.
//! The framing of payload type 35 is the MS-RDPEUDP2 packet prefix byte, so the URCP packets it carries are
//! MS-RDPEUDP2 packets.
//! See [`PROTOCOL.md`] for the layout.
//!
//! UNTESTED: the framing and the handshake follow the Windows App client's code and were not exercised against a
//! session host.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#raw-udp-filter

use alloc::vec::Vec;
use core::fmt;

use ironrdp_core::{Decode as _, Encode as _, EncodeResult, ReadCursor, WriteCursor};
use ironrdp_rdpeudp::pdu::{
    CorrelationIdPayload, FecHeader, SynDataExPayload, SynDataPayload, SynExFlags, UdpVersion, V1Datagram, V1Flags,
};

use crate::fin::FinKind;

/// Offset of the flag byte in every raw UDP packet.
///
/// In a handshake packet it is the low byte of `uFlags`, whose bit 0 is the SYN flag.
pub const FLAG_BYTE_OFFSET: usize = 7;

/// MTU the client offers in both directions; SYN and SYN+ACK are padded to it.
pub const MTU: u16 = 1232;

/// `uReceiveWindowSize` of the SYN and the SYN+ACK.
pub const RECEIVE_WINDOW_SIZE: u16 = 64;

/// Magic word of the [FIN packets](crate::fin) the filter sends and accepts.
pub const FIN_MAGIC_WORD: u64 = 0x5577_6688_4499_4321;

/// Default of `Transport.NetworkInactivityTimeoutMs`, after which the filter closes a silent link.
pub const NETWORK_INACTIVITY_TIMEOUT_MS: u32 = 17_000;

/// Payload type of the session host's keepalive and close packets, which both sides log as `URCPDummyPacket`.
pub const DUMMY_PAYLOAD_TYPE: u8 = 104;

/// Interval of the session host's keepalive.
pub const KEEPALIVE_INTERVAL_MS: u32 = 4_000;

/// Payload of the session host's keepalive.
pub const KEEPALIVE_PAYLOAD: [u8; 4] = [0; 4];

/// Payload types, indexed by bits 1 to 4 of the flag byte; indices 10 to 15 are unused.
///
/// The session host's table stops at 104: it has no index for 106.
pub const PAYLOAD_TYPES: [u8; 10] = [35, 96, 97, 98, 99, 100, 101, 102, 104, 106];

/// Smallest raw UDP packet: the flag byte sits at offset 7.
const MIN_PACKET_SIZE: usize = FLAG_BYTE_OFFSET + 1;

/// Payloads shorter than this are carried as short packets.
const SHORT_PACKET_LIMIT: usize = 7;

const FLAG_HANDSHAKE: u8 = 0x01;

/// Returns the index of `payload_type` in [`PAYLOAD_TYPES`].
pub fn payload_type_index(payload_type: u8) -> Option<u8> {
    PAYLOAD_TYPES
        .iter()
        .position(|&candidate| candidate == payload_type)
        .and_then(|index| u8::try_from(index).ok())
}

/// Returns the payload type at `index` in [`PAYLOAD_TYPES`].
pub fn payload_type_at(index: u8) -> Option<u8> {
    PAYLOAD_TYPES.get(usize::from(index)).copied()
}

/// Raw UDP packet, as read from a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawUdpPacket<'a> {
    /// MS-RDPEUDP SYN or SYN+ACK; decode it with [`V1Datagram`].
    Handshake(&'a [u8]),
    /// Payload of one of the [`PAYLOAD_TYPES`].
    Payload { payload_type: u8, payload: &'a [u8] },
}

/// Error from the raw UDP framing or handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawUdpError {
    /// The packet is shorter than 8 bytes.
    TooShort { len: usize },
    /// The payload type has no index in [`PAYLOAD_TYPES`].
    UnknownPayloadType { payload_type: u8 },
    /// The flag byte names an unused payload type index.
    UnknownPayloadTypeIndex { index: u8 },
    /// The handshake packet is not a SYN+ACK.
    NotSynAck,
    /// The SYN+ACK acknowledges another initial sequence number.
    SpuriousSynAck { acknowledged: u32 },
    /// The SYN+ACK does not select version 3.
    UnsupportedVersion { version: Option<u16> },
}

impl fmt::Display for RawUdpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort { len } => write!(f, "raw UDP packet of {len} bytes is too short"),
            Self::UnknownPayloadType { payload_type } => {
                write!(f, "payload type {payload_type} has no raw UDP index")
            }
            Self::UnknownPayloadTypeIndex { index } => write!(f, "unused raw UDP payload type index {index}"),
            Self::NotSynAck => write!(f, "handshake packet is not a SYN+ACK"),
            Self::SpuriousSynAck { acknowledged } => {
                write!(f, "SYN+ACK acknowledges another sequence number ({acknowledged})")
            }
            Self::UnsupportedVersion { version } => write!(f, "SYN+ACK selects unsupported version {version:?}"),
        }
    }
}

impl core::error::Error for RawUdpError {}

/// Frames `payload` of `payload_type` into `out`, replacing its content.
///
/// A payload of 7 bytes or more keeps its length plus one; a shorter one becomes 8 bytes.
pub fn encode_packet(payload_type: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<(), RawUdpError> {
    let index = payload_type_index(payload_type).ok_or(RawUdpError::UnknownPayloadType { payload_type })?;
    let short_length = u8::try_from(payload.len()).map_or(7, |len| len.min(7));
    let flag = (index << 1) | (short_length << 5);

    out.clear();
    if payload.len() < SHORT_PACKET_LIMIT {
        // The receiver reads a short payload from offset 1 and the flag at offset 7.
        out.resize(MIN_PACKET_SIZE, 0);
        out[1..=payload.len()].copy_from_slice(payload);
    } else {
        // The payload byte at offset 6 moves to the front and the flag takes its place.
        out.reserve(payload.len() + 1);
        out.push(payload[SHORT_PACKET_LIMIT - 1]);
        out.extend_from_slice(payload);
    }
    out[FLAG_BYTE_OFFSET] = flag;

    Ok(())
}

/// Reads a raw UDP packet, restoring a long payload in place.
pub fn decode_packet(packet: &mut [u8]) -> Result<RawUdpPacket<'_>, RawUdpError> {
    if packet.len() < MIN_PACKET_SIZE {
        return Err(RawUdpError::TooShort { len: packet.len() });
    }

    let flag = packet[FLAG_BYTE_OFFSET];
    if flag & FLAG_HANDSHAKE != 0 {
        return Ok(RawUdpPacket::Handshake(packet));
    }

    let index = (flag >> 1) & 0x0F;
    let payload_type = payload_type_at(index).ok_or(RawUdpError::UnknownPayloadTypeIndex { index })?;
    let short_length = usize::from(flag >> 5);

    let payload = if short_length < SHORT_PACKET_LIMIT {
        &packet[1..=short_length]
    } else {
        packet[FLAG_BYTE_OFFSET] = packet[0];
        &packet[1..]
    };

    Ok(RawUdpPacket::Payload { payload_type, payload })
}

/// Returns the payload type 104 payload of a session host close step: eight zero bytes, then the step.
pub fn dummy_fin_payload(kind: FinKind) -> [u8; 9] {
    let mut payload = [0; 9];
    payload[8] = kind.as_u8();
    payload
}

/// Returns the close step a payload type 104 payload carries: its last byte, when it is 1, 2 or 3.
///
/// A keepalive ends with a zero byte and carries none.
pub fn dummy_fin_kind(payload: &[u8]) -> Option<FinKind> {
    payload.last().copied().and_then(FinKind::from_u8)
}

/// Converts a GUID to the correlation ID the SYN carries: `Data1`, `Data2` and `Data3` big-endian, then `Data4`.
pub fn correlation_id_from_guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> [u8; 16] {
    let mut id = [0; 16];
    id[..4].copy_from_slice(&data1.to_be_bytes());
    id[4..6].copy_from_slice(&data2.to_be_bytes());
    id[6..8].copy_from_slice(&data3.to_be_bytes());
    id[8..].copy_from_slice(&data4);
    id
}

/// Computes the `RawUdpRdpFilter.SecurityCookieHash` property from the 16-byte `securityCookie` of the MS-RDPBCGR
/// Initiate Multitransport Request PDU: its SHA-256 digest.
pub fn cookie_hash_property(security_cookie: &[u8; 16]) -> [u8; 32] {
    use sha2::Digest as _;

    sha2::Sha256::digest(security_cookie).into()
}

/// `RawUdpRdpFilter.SecurityCookieHash` property of a connection that starts directly on the side transport
/// (`StartDirectlyWithSideTransport` with `GatewayBrokeringType` 1), which has no Initiate Multitransport Request.
pub const START_DIRECTLY_COOKIE_HASH_PROPERTY: [u8; 32] = [
    0x02, 0xB9, 0xC7, 0xF7, 0x7F, 0x5A, 0x3E, 0x3D, 0x9A, 0x01, 0x25, 0xCE, 0x1C, 0x2C, 0x2B, 0xE9, 0x57, 0x56, 0xD7,
    0x0B, 0xDE, 0x74, 0xCD, 0xDC, 0xE0, 0x59, 0x33, 0xAB, 0x3F, 0x13, 0xDD, 0x70,
];

/// Converts the `RawUdpRdpFilter.SecurityCookieHash` property to the `cookieHash` the SYN carries, reversing each
/// 4-byte group.
pub fn cookie_hash_from_property(property: [u8; 32]) -> [u8; 32] {
    let mut hash = property;
    for group in hash.chunks_exact_mut(4) {
        group.reverse();
    }
    hash
}

/// Builds the client SYN.
///
/// `correlation_id` is the side transport's activity ID (see [`correlation_id_from_guid`]) and `cookie_hash` the
/// wire form of the security cookie hash (see [`cookie_hash_from_property`]).
pub fn client_syn(initial_sequence_number: u32, correlation_id: [u8; 16], cookie_hash: [u8; 32]) -> V1Datagram {
    V1Datagram {
        header: FecHeader {
            sn_source_ack: u32::MAX,
            receive_window_size: RECEIVE_WINDOW_SIZE,
            flags: V1Flags::empty(),
        },
        ack_vector: None,
        ack_of_acks: None,
        syn_data: Some(SynDataPayload {
            initial_sequence_number,
            upstream_mtu: MTU,
            downstream_mtu: MTU,
        }),
        correlation_id: Some(CorrelationIdPayload { correlation_id }),
        syn_data_ex: Some(SynDataExPayload {
            syn_ex_flags: SynExFlags::VERSION_INFO_VALID,
            udp_ver: UdpVersion::V3,
            cookie_hash: Some(cookie_hash),
        }),
        data: None,
    }
}

/// Builds the server SYN+ACK answering a SYN with `peer_initial_sequence_number`.
pub fn server_syn_ack(initial_sequence_number: u32, peer_initial_sequence_number: u32) -> V1Datagram {
    V1Datagram {
        header: FecHeader {
            sn_source_ack: peer_initial_sequence_number,
            receive_window_size: RECEIVE_WINDOW_SIZE,
            flags: V1Flags::ACK,
        },
        ack_vector: None,
        ack_of_acks: None,
        syn_data: Some(SynDataPayload {
            initial_sequence_number,
            upstream_mtu: MTU,
            downstream_mtu: MTU,
        }),
        correlation_id: None,
        syn_data_ex: Some(SynDataExPayload {
            syn_ex_flags: SynExFlags::VERSION_INFO_VALID,
            udp_ver: UdpVersion::V3,
            cookie_hash: None,
        }),
        data: None,
    }
}

/// Encodes a SYN or SYN+ACK, zero-padded to [`MTU`].
pub fn encode_handshake(datagram: &V1Datagram) -> EncodeResult<Vec<u8>> {
    let mut buf = alloc::vec![0; datagram.size().max(usize::from(MTU))];
    datagram.encode(&mut WriteCursor::new(&mut buf))?;
    Ok(buf)
}

/// What the client keeps from the server's SYN+ACK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SynAck {
    /// The server's initial sequence number.
    pub initial_sequence_number: u32,
    /// The smaller of the server's MTUs and [`MTU`].
    pub mtu: u16,
}

/// Checks a handshake packet received after the client SYN with `own_initial_sequence_number`.
pub fn check_syn_ack(packet: &[u8], own_initial_sequence_number: u32) -> Result<SynAck, RawUdpError> {
    let datagram = V1Datagram::decode(&mut ReadCursor::new(packet)).map_err(|_| RawUdpError::NotSynAck)?;

    let flags = datagram.header.flags;
    let Some(syn_data) = datagram
        .syn_data
        .filter(|_| flags.contains(V1Flags::SYN | V1Flags::ACK))
    else {
        return Err(RawUdpError::NotSynAck);
    };

    if datagram.header.sn_source_ack != own_initial_sequence_number {
        return Err(RawUdpError::SpuriousSynAck {
            acknowledged: datagram.header.sn_source_ack,
        });
    }

    match &datagram.syn_data_ex {
        Some(ex) if ex.syn_ex_flags.contains(SynExFlags::VERSION_INFO_VALID) && ex.udp_ver == UdpVersion::V3 => {}
        other => {
            return Err(RawUdpError::UnsupportedVersion {
                version: other.as_ref().map(|ex| ex.udp_ver.0),
            });
        }
    }

    Ok(SynAck {
        initial_sequence_number: syn_data.initial_sequence_number,
        mtu: MTU.min(syn_data.upstream_mtu).min(syn_data.downstream_mtu),
    })
}
