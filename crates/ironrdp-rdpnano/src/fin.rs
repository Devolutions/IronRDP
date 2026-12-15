//! FIN packets (payload type 106), the graceful close handshake of the Nano stream.
//!
//! The side that closes first sends a FIN, the peer answers with a FIN-ACK and the first side confirms with an
//! ACK-FIN-ACK, after which both sides close.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#fin-packets

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err,
};

/// Size of the security cookie hash carried by every FIN packet.
pub const SECURITY_COOKIE_HASH_SIZE: usize = 32;

/// Version byte written by the Windows App client.
pub const FIN_VERSION: u8 = 1;

const PDU_SIZE: usize =
    1 /* version */ + 8 /* magicWord */ + 1 /* finFlag */ + SECURITY_COOKIE_HASH_SIZE /* securityCookieHash */;

/// Step of the close handshake carried by a FIN packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinKind {
    /// First packet, sent by the side that closes.
    Fin,
    /// Answer to a FIN.
    FinAck,
    /// Answer to a FIN-ACK; the receiver closes.
    AckFinAck,
}

impl FinKind {
    pub(crate) fn as_u8(self) -> u8 {
        match self {
            Self::Fin => 1,
            Self::FinAck => 2,
            Self::AckFinAck => 3,
        }
    }

    pub(crate) fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Fin),
            2 => Some(Self::FinAck),
            3 => Some(Self::AckFinAck),
            _ => None,
        }
    }

    /// Returns the packet that answers this one, if any.
    pub fn reply(self) -> Option<Self> {
        match self {
            Self::Fin => Some(Self::FinAck),
            Self::FinAck => Some(Self::AckFinAck),
            Self::AckFinAck => None,
        }
    }
}

/// FIN packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinPdu {
    /// Version byte, [`FIN_VERSION`] when sent by the Windows App client.
    pub version: u8,
    /// Value both sides share; a packet with another value is dropped.
    /// The raw UDP filter uses [`FIN_MAGIC_WORD`](crate::raw_udp::FIN_MAGIC_WORD).
    pub magic_word: u64,
    pub kind: FinKind,
    /// Compared with the `RawUdpRdpFilter.SecurityCookieHash` property on a FIN only; a mismatch is logged and
    /// ignored. The Windows App client sends zeros.
    pub security_cookie_hash: [u8; SECURITY_COOKIE_HASH_SIZE],
}

impl FinPdu {
    /// Builds a FIN packet the way the Windows App client does, with a zeroed security cookie hash.
    pub fn new(magic_word: u64, kind: FinKind) -> Self {
        Self {
            version: FIN_VERSION,
            magic_word,
            kind,
            security_cookie_hash: [0; SECURITY_COOKIE_HASH_SIZE],
        }
    }
}

impl Encode for FinPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: PDU_SIZE);
        dst.write_u8(self.version);
        dst.write_u64(self.magic_word);
        dst.write_u8(self.kind.as_u8());
        dst.write_array(self.security_cookie_hash);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "FinPdu"
    }

    fn size(&self) -> usize {
        PDU_SIZE
    }
}

impl<'de> Decode<'de> for FinPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: PDU_SIZE);
        let version = src.read_u8();
        let magic_word = src.read_u64();
        let kind = FinKind::from_u8(src.read_u8())
            .ok_or_else(|| invalid_field_err!("finFlag", "unknown FIN type", in: src))?;
        let security_cookie_hash = src.read_array();
        Ok(Self {
            version,
            magic_word,
            kind,
            security_cookie_hash,
        })
    }
}
