//! Connection handshake filter (payload type 96).
//!
//! The client proposes a connection ID and the server echoes it; afterwards every packet carries the ID in the high
//! 16 bits of its SSRC.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#connection-handshake

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err,
};

const PDU_SIZE: usize = 1 /* type */ + 2 /* connectionId */;

const TYPE_REQUEST: u8 = 0;
const TYPE_RESPONSE: u8 = 1;

/// Connection handshake PDU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionHandshakePdu {
    /// Sent by the side that opens the connection.
    Request { connection_id: u16 },
    /// Reply to a request, echoing its connection ID.
    Response { connection_id: u16 },
}

impl ConnectionHandshakePdu {
    pub fn connection_id(&self) -> u16 {
        match self {
            Self::Request { connection_id } | Self::Response { connection_id } => *connection_id,
        }
    }
}

impl Encode for ConnectionHandshakePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: PDU_SIZE);
        let kind = match self {
            Self::Request { .. } => TYPE_REQUEST,
            Self::Response { .. } => TYPE_RESPONSE,
        };
        dst.write_u8(kind);
        dst.write_u16(self.connection_id());
        Ok(())
    }

    fn name(&self) -> &'static str {
        "ConnectionHandshakePdu"
    }

    fn size(&self) -> usize {
        PDU_SIZE
    }
}

impl<'de> Decode<'de> for ConnectionHandshakePdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: PDU_SIZE);
        let kind = src.read_u8();
        let connection_id = src.read_u16();
        match kind {
            TYPE_REQUEST => Ok(Self::Request { connection_id }),
            TYPE_RESPONSE => Ok(Self::Response { connection_id }),
            _ => Err(invalid_field_err!("type", "invalid packet type", in: src)),
        }
    }
}
