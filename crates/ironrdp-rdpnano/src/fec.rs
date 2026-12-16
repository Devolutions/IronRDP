//! Header of a forward error correction symbol, sent as the payload of an unreliable URCP data packet.
//!
//! The sender concatenates a burst of packets into one frame, splits it into [`SYMBOL_SIZE`]-byte source symbols, and
//! adds RaptorQ ([RFC 6330]) repair symbols.
//! A frame is one RFC 6330 source block: the frame ID plays the role of the source block number and the symbol ID
//! carries the RFC 6330 encoding symbol ID.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [RFC 6330]: https://www.rfc-editor.org/rfc/rfc6330
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#fec-symbol-header

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err,
};

/// Size of every symbol (the RFC 6330 symbol size T).
pub const SYMBOL_SIZE: usize = 1232;

/// Size of [`FecSymbolHeader`].
pub const HEADER_SIZE: usize = 2 /* lastSymbolSize */ + 2 /* frameId */ + 2 /* K */ + 2 /* symbolId */;

const REPAIR_FLAG: u16 = 0x8000;
const INDEX_MASK: u16 = 0x07FF;

/// Identifier of a symbol within its frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FecSymbolId {
    /// Source symbol; its RFC 6330 ESI is `esi` (0..=2047).
    Source { esi: u16 },
    /// Repair symbol of a repair round (0..=15); its RFC 6330 ESI is the source symbol count plus `index` (0..=2047).
    Repair { round: u8, index: u16 },
}

impl FecSymbolId {
    fn to_wire(self) -> Option<u16> {
        match self {
            Self::Source { esi } if esi <= INDEX_MASK => Some(esi),
            Self::Repair { round, index } if round <= 0x0F && index <= INDEX_MASK => {
                Some(REPAIR_FLAG | (u16::from(round) << 11) | index)
            }
            _ => None,
        }
    }

    fn from_wire(wire: u16) -> Self {
        if wire & REPAIR_FLAG == 0 {
            Self::Source { esi: wire & INDEX_MASK }
        } else {
            Self::Repair {
                round: u8::try_from((wire >> 11) & 0x0F).unwrap_or(0),
                index: wire & INDEX_MASK,
            }
        }
    }

    /// RFC 6330 encoding symbol ID, given the frame's source symbol count.
    pub fn esi(self, source_symbol_count: u16) -> u32 {
        match self {
            Self::Source { esi } => u32::from(esi),
            Self::Repair { index, .. } => u32::from(source_symbol_count) + u32::from(index),
        }
    }
}

/// Header preceding each [`SYMBOL_SIZE`]-byte symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecSymbolHeader {
    /// Size of the frame's last source symbol before padding (1..=1232).
    pub last_symbol_size: u16,
    /// Low 16 bits of the frame ID.
    pub frame_id: u16,
    /// Number of source symbols in the frame (K); nonzero.
    pub source_symbol_count: u16,
    pub symbol: FecSymbolId,
}

impl FecSymbolHeader {
    /// Size of the frame the header describes.
    pub fn frame_size(&self) -> usize {
        (usize::from(self.source_symbol_count) - 1) * SYMBOL_SIZE + usize::from(self.last_symbol_size)
    }

    fn check(&self) -> Result<(), &'static str> {
        if self.last_symbol_size == 0 || SYMBOL_SIZE < usize::from(self.last_symbol_size) {
            return Err("lastSymbolSize is outside 1..=1232");
        }
        if self.source_symbol_count == 0 {
            return Err("source symbol count is zero");
        }
        Ok(())
    }
}

impl Encode for FecSymbolHeader {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        self.check()
            .map_err(|reason| invalid_field_err!("FecSymbolHeader", reason, in: dst))?;
        let symbol = self
            .symbol
            .to_wire()
            .ok_or_else(|| invalid_field_err!("symbolId", "round or index out of range", in: dst))?;
        ensure_size!(in: dst, size: HEADER_SIZE);
        dst.write_u16(self.last_symbol_size);
        dst.write_u16(self.frame_id);
        dst.write_u16(self.source_symbol_count);
        dst.write_u16(symbol);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "FecSymbolHeader"
    }

    fn size(&self) -> usize {
        HEADER_SIZE
    }
}

impl<'de> Decode<'de> for FecSymbolHeader {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: HEADER_SIZE);
        let header = Self {
            last_symbol_size: src.read_u16(),
            frame_id: src.read_u16(),
            source_symbol_count: src.read_u16(),
            symbol: FecSymbolId::from_wire(src.read_u16()),
        };
        header
            .check()
            .map_err(|reason| invalid_field_err!("FecSymbolHeader", reason, in: src))?;
        // The receiver drops a symbol shorter than the symbol size.
        ensure_size!(in: src, size: SYMBOL_SIZE);
        Ok(header)
    }
}
