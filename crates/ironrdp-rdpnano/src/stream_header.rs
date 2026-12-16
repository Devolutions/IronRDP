//! Integrity header of the Nano stream wrapper, enabled by the `EnableSequencerHeader` orchestration setting.
//!
//! The header precedes each packet the stream wrapper hands to the rate controller and protects it with a 16-bit
//! ones' complement checksum.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#stream-integrity-header

use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};

const FIXED_SIZE: usize = 2 /* codedLength */ + 2 /* checksum */ + 1 /* extensionLength */;
const SEQUENCE_NUMBER_SIZE: usize = 2;

/// Computes the 16-bit ones' complement checksum the stream wrapper uses ([RFC 1071], big-endian words, an odd
/// trailing byte padded with zero).
///
/// [RFC 1071]: https://www.rfc-editor.org/rfc/rfc1071
pub fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut chunks = data.chunks_exact(2);
    for word in &mut chunks {
        sum += u32::from(u16::from_be_bytes([word[0], word[1]]));
    }
    if let [last] = chunks.remainder() {
        sum += u32::from(*last) << 8;
    }
    while 0xFFFF < sum {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    let folded = u16::try_from(sum).unwrap_or(u16::MAX);
    !folded
}

/// Integrity header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamIntegrityHeader {
    /// Number of bytes covered by the checksum, counted after the 16-bit sequence number that starts the packet.
    pub coded_length: u16,
    pub checksum: u16,
    /// Skipped by the receiver; its content was not recovered.
    pub extension: Vec<u8>,
}

impl StreamIntegrityHeader {
    /// Builds the header protecting `packet`, which starts with its 16-bit sequence number.
    pub fn for_packet(packet: &[u8]) -> DecodeResult<Self> {
        let covered = packet.get(SEQUENCE_NUMBER_SIZE..).ok_or_else(
            || invalid_field_err!("StreamIntegrityHeader", "packet", "shorter than a sequence number", at: 0),
        )?;
        Ok(Self {
            coded_length: cast_length!("StreamIntegrityHeader", "codedLength", covered.len(), at: 0)?,
            checksum: checksum(covered),
            extension: Vec::new(),
        })
    }

    /// Checks `packet` (the bytes that follow the header) against this header and returns the protected packet,
    /// sequence number included, trimmed to the coded length.
    pub fn verify<'a>(&self, packet: &'a [u8]) -> Result<&'a [u8], IntegrityError> {
        let end = SEQUENCE_NUMBER_SIZE + usize::from(self.coded_length);
        let protected = packet.get(..end).ok_or(IntegrityError::Truncated)?;
        let actual = checksum(&protected[SEQUENCE_NUMBER_SIZE..]);
        if actual != self.checksum {
            return Err(IntegrityError::ChecksumMismatch {
                coded: self.checksum,
                actual,
            });
        }
        Ok(protected)
    }
}

/// Reason a packet failed the integrity check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityError {
    /// The packet is shorter than its coded length.
    Truncated,
    /// The checksum does not match.
    ChecksumMismatch { coded: u16, actual: u16 },
}

impl Encode for StreamIntegrityHeader {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(self.coded_length);
        dst.write_u16(self.checksum);
        dst.write_u8(cast_length!("extensionLength", self.extension.len(), in: dst)?);
        dst.write_slice(&self.extension);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "StreamIntegrityHeader"
    }

    fn size(&self) -> usize {
        FIXED_SIZE + self.extension.len()
    }
}

impl<'de> Decode<'de> for StreamIntegrityHeader {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: FIXED_SIZE);
        let coded_length = src.read_u16();
        let checksum = src.read_u16();
        let extension_length = usize::from(src.read_u8());
        ensure_size!(in: src, size: extension_length);
        let extension = src.read_slice(extension_length).to_vec();
        Ok(Self {
            coded_length,
            checksum,
            extension,
        })
    }
}
