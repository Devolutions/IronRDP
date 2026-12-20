//! Stream framing of the AVD side transport.
//!
//! The rate controller host of the side transport runs in raw queue mode: its sequencer writer cuts the RDP byte
//! stream into URCP payloads (payload type 35, guaranteed delivery), each starting with a 16-bit stream sequence
//! number and, when the orchestration enables `EnableSequencerHeader`, the [stream integrity header] before it.
//! Sequence numbers start at 1 and skip 0 when they wrap.
//! See [`PROTOCOL.md`] for the evidence.
//!
//! [stream integrity header]: crate::stream_header
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#rate-controller-host

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::fmt;

use ironrdp_core::{Decode as _, DecodeError, ReadCursor};

use crate::stream_header::{IntegrityError, StreamIntegrityHeader};

/// Bytes the sequencer writer keeps free below `UdpMTUMax` in each packet.
pub const CHUNK_OVERHEAD: usize = 136;

/// `UdpMTUMax` of the side transport: the default of `Microsoft::Basix::Dct.Udp.MtuMax`.
///
/// The sequencer writer reads the property from an empty property tree, so it always gets the default.
pub const UDP_MTU_MAX: usize = 1368;

/// Largest number of stream bytes one side transport packet carries: `UDP_MTU_MAX - CHUNK_OVERHEAD`.
pub const MAX_CHUNK_SIZE: usize = UDP_MTU_MAX - CHUNK_OVERHEAD;

/// Sequence number of the first packet.
pub const FIRST_SEQUENCE_NUMBER: u16 = 1;

/// Number of distinct sequence numbers: 0 is never used.
const SEQUENCE_SPACE: u64 = 0xFFFF;

/// Largest number of stream bytes one packet carries for a given `UdpMTUMax`.
pub fn max_chunk_size(udp_mtu_max: usize) -> usize {
    udp_mtu_max.saturating_sub(CHUNK_OVERHEAD)
}

/// Sequence number following `sequence`, wrapping from 65535 to 1.
pub fn next_sequence_number(sequence: u16) -> u16 {
    if sequence == u16::MAX { 1 } else { sequence + 1 }
}

/// Splits stream bytes into side transport payloads.
#[derive(Debug, Clone)]
pub struct SideStreamWriter {
    integrity_header: bool,
    next_sequence: u16,
}

impl SideStreamWriter {
    /// Creates a writer; `integrity_header` follows the orchestration's `EnableSequencerHeader`.
    pub fn new(integrity_header: bool) -> Self {
        Self {
            integrity_header,
            next_sequence: FIRST_SEQUENCE_NUMBER,
        }
    }

    /// Frames one chunk of stream bytes, at most [`max_chunk_size`] long, as the next payload.
    pub fn frame(&mut self, data: &[u8]) -> Result<Vec<u8>, SideStreamError> {
        let sequence = self.next_sequence;
        self.next_sequence = next_sequence_number(sequence);
        let mut packet = Vec::with_capacity(2 + data.len());
        packet.extend_from_slice(&sequence.to_le_bytes());
        packet.extend_from_slice(data);
        if !self.integrity_header {
            return Ok(packet);
        }
        let header = StreamIntegrityHeader::for_packet(&packet)?;
        let mut payload = ironrdp_core::encode_vec(&header).map_err(|_| SideStreamError::TooLong)?;
        payload.extend_from_slice(&packet);
        Ok(payload)
    }
}

/// Reassembles the stream from side transport payloads, in sequence number order.
#[derive(Debug, Clone)]
pub struct SideStreamReader {
    integrity_header: bool,
    /// Position of the next expected payload; position `p` travels as sequence number `p % 65535 + 1`.
    next_position: u64,
    pending: BTreeMap<u64, Vec<u8>>,
}

impl SideStreamReader {
    /// Creates a reader; `integrity_header` follows the orchestration's `EnableSequencerHeader`.
    pub fn new(integrity_header: bool) -> Self {
        Self {
            integrity_header,
            next_position: 0,
            pending: BTreeMap::new(),
        }
    }

    /// Accepts one payload; stream bytes that become contiguous are returned by [`Self::read`].
    ///
    /// A payload with sequence number 0 is dropped, as the client's reader drops it outside FEC mode; a payload
    /// already delivered is ignored.
    pub fn push(&mut self, payload: &[u8]) -> Result<(), SideStreamError> {
        let packet = if self.integrity_header {
            let mut cursor = ReadCursor::new(payload);
            let header = StreamIntegrityHeader::decode(&mut cursor)?;
            header.verify(cursor.remaining()).map_err(SideStreamError::Integrity)?
        } else {
            payload
        };
        let Some((sequence, data)) = packet.split_first_chunk::<2>() else {
            return Err(SideStreamError::Truncated);
        };
        let sequence = u16::from_le_bytes(*sequence);
        if sequence == 0 {
            return Ok(());
        }
        let position = self.position_of(sequence);
        if self.next_position <= position {
            self.pending.entry(position).or_insert_with(|| data.to_vec());
        }
        Ok(())
    }

    /// Returns the next contiguous stream bytes, if any.
    pub fn read(&mut self) -> Option<Vec<u8>> {
        let data = self.pending.remove(&self.next_position)?;
        self.next_position += 1;
        Some(data)
    }

    /// Maps a sequence number to the position closest to the next expected one.
    fn position_of(&self, sequence: u16) -> u64 {
        let offset = u64::from(sequence - 1);
        let base = self.next_position - self.next_position % SEQUENCE_SPACE;
        let candidate = base + offset;
        let half = SEQUENCE_SPACE / 2;
        if candidate + half < self.next_position {
            candidate + SEQUENCE_SPACE
        } else if self.next_position + half < candidate && SEQUENCE_SPACE <= candidate {
            candidate - SEQUENCE_SPACE
        } else {
            candidate
        }
    }
}

/// Error of the side transport stream framing.
#[derive(Debug)]
pub enum SideStreamError {
    /// The payload is shorter than its headers.
    Truncated,
    /// A chunk does not fit the integrity header's 16-bit length.
    TooLong,
    /// The integrity header does not decode.
    Decode(DecodeError),
    /// The payload fails the integrity check.
    Integrity(IntegrityError),
}

impl fmt::Display for SideStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("side stream payload shorter than its sequence number"),
            Self::TooLong => f.write_str("side stream chunk too long for the integrity header"),
            Self::Decode(_) => f.write_str("invalid stream integrity header"),
            Self::Integrity(error) => write!(f, "side stream payload failed the integrity check: {error:?}"),
        }
    }
}

impl core::error::Error for SideStreamError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            #[cfg(feature = "std")]
            Self::Decode(error) => Some(error),
            _ => None,
        }
    }
}

impl From<DecodeError> for SideStreamError {
    fn from(error: DecodeError) -> Self {
        Self::Decode(error)
    }
}
