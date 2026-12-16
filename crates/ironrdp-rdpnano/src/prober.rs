//! UDP connection prober (payload type 102).
//!
//! The prober sends SYN packets of growing size; the peer records the largest one it received and reports it as its
//! MTU in a SYN-ACK.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#connection-prober

use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err,
};

const TYPE_SIZE: usize = 2 /* type */;
const SYN_MIN_SIZE: usize = TYPE_SIZE + 1 /* last */;
const SYN_ACK_SIZE: usize = TYPE_SIZE + 2 /* mtu */;

const TYPE_SYN: u16 = 1;
const TYPE_SYN_ACK: u16 = 2;

/// Connection prober PDU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProberPdu {
    /// MTU probe.
    Syn {
        /// Whether this is the last probe of the series.
        last: bool,
        /// Total size including the type and the zero padding; at least 3.
        size: usize,
    },
    /// Reply carrying the largest probe size the peer received.
    SynAck { mtu: u16 },
    /// Any other packet type, kept raw.
    Other { kind: u16, body: Vec<u8> },
}

impl Encode for ProberPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        if let Self::Syn { size, .. } = self
            && *size < SYN_MIN_SIZE
        {
            return Err(invalid_field_err!("size", "SYN is shorter than 3 bytes", in: dst));
        }

        ensure_size!(in: dst, size: self.size());
        match self {
            Self::Syn { last, size } => {
                dst.write_u16(TYPE_SYN);
                dst.write_u8(u8::from(*last));
                for _ in SYN_MIN_SIZE..*size {
                    dst.write_u8(0);
                }
            }
            Self::SynAck { mtu } => {
                dst.write_u16(TYPE_SYN_ACK);
                dst.write_u16(*mtu);
            }
            Self::Other { kind, body } => {
                dst.write_u16(*kind);
                dst.write_slice(body);
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "ProberPdu"
    }

    fn size(&self) -> usize {
        match self {
            Self::Syn { size, .. } => *size,
            Self::SynAck { .. } => SYN_ACK_SIZE,
            Self::Other { body, .. } => TYPE_SIZE + body.len(),
        }
    }
}

impl<'de> Decode<'de> for ProberPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let size = src.len();
        ensure_size!(in: src, size: TYPE_SIZE);
        match src.read_u16() {
            TYPE_SYN => {
                ensure_size!(in: src, size: 1);
                let last = src.read_u8() != 0;
                src.advance(src.len());
                Ok(Self::Syn { last, size })
            }
            TYPE_SYN_ACK => {
                ensure_size!(in: src, size: 2);
                Ok(Self::SynAck { mtu: src.read_u16() })
            }
            kind => Ok(Self::Other {
                kind,
                body: src.read_slice(src.len()).to_vec(),
            }),
        }
    }
}
