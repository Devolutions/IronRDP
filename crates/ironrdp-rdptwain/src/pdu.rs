//! Channel PDUs of `Microsoft::Windows::RDS::TWAINRedirection`.
//!
//! See [`PROTOCOL.md`] for the layouts and the client behavior.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdptwain/PROTOCOL.md#channel-pdus

use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};
use ironrdp_dvc::DvcEncode;

use crate::PROTOCOL_VERSION_1;

/// Size of the channel PDU header: a 16-bit type and a 64-bit length that counts the whole PDU.
const HEADER_SIZE: usize = 2 /* PduType */ + 8 /* PduLength */;
const READY_SIZE: usize = 4 /* ProtocolVersion */ + 4 /* ProtocolFlags */;
const PAYLOAD_LENGTH_SIZE: usize = 8 /* PayloadLength */;

const PDU_TYPE_SERVER_READY: u16 = 0x0001;
const PDU_TYPE_CLIENT_READY: u16 = 0x0002;
const PDU_TYPE_TWAIN_MESSAGE: u16 = 0x0003;

/// TWAIN redirection channel PDU.
///
/// Every PDU starts with a 16-bit type and a 64-bit length that counts the whole PDU, header included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwainChannelPdu {
    /// Server to client: the server's protocol version and flags.
    ServerReady { version: u32, flags: u32 },
    /// Client to server: the client's protocol version and flags.
    ClientReady { version: u32, flags: u32 },
    /// Either direction: one data-plane frame, a request from the server or a response from the client.
    ///
    /// [`crate::twain`] decodes and encodes the frame.
    TwainMessage(Vec<u8>),
}

impl TwainChannelPdu {
    const NAME: &'static str = "TWAIN_CHANNEL_PDU";

    /// Creates the client ready PDU Windows App sends.
    pub fn client_ready() -> Self {
        Self::ClientReady {
            version: PROTOCOL_VERSION_1,
            flags: 0,
        }
    }

    fn pdu_type(&self) -> u16 {
        match self {
            Self::ServerReady { .. } => PDU_TYPE_SERVER_READY,
            Self::ClientReady { .. } => PDU_TYPE_CLIENT_READY,
            Self::TwainMessage(_) => PDU_TYPE_TWAIN_MESSAGE,
        }
    }

    fn body_size(&self) -> usize {
        match self {
            Self::ServerReady { .. } | Self::ClientReady { .. } => READY_SIZE,
            Self::TwainMessage(payload) => PAYLOAD_LENGTH_SIZE + payload.len(),
        }
    }
}

impl Encode for TwainChannelPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(self.pdu_type());
        dst.write_u64(cast_length!("pduLength", self.size())?);
        match self {
            Self::ServerReady { version, flags } | Self::ClientReady { version, flags } => {
                dst.write_u32(*version);
                dst.write_u32(*flags);
            }
            Self::TwainMessage(payload) => {
                dst.write_u64(cast_length!("payloadLength", payload.len())?);
                dst.write_slice(payload);
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        HEADER_SIZE + self.body_size()
    }
}

impl<'de> Decode<'de> for TwainChannelPdu {
    /// Decodes one PDU and consumes exactly `pduLength` bytes.
    ///
    /// Like Windows App, the decoder checks each PDU type against a minimum length, ignores bytes past the ready PDU fields,
    /// and requires a TWAIN message payload to fill the rest of the PDU exactly.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: HEADER_SIZE);
        let pdu_type = src.read_u16();
        let pdu_length = usize::try_from(src.read_u64()).unwrap_or(usize::MAX);
        if !(HEADER_SIZE <= pdu_length && pdu_length - HEADER_SIZE <= src.len()) {
            return Err(invalid_field_err!(
                Self::NAME,
                "pduLength",
                "PDU length does not fit its payload",
                in: src
            ));
        }
        let mut body = ReadCursor::new(src.read_slice(pdu_length - HEADER_SIZE));

        match pdu_type {
            PDU_TYPE_SERVER_READY | PDU_TYPE_CLIENT_READY => {
                ensure_size!(ctx: Self::NAME, in: body, size: READY_SIZE);
                let version = body.read_u32();
                let flags = body.read_u32();
                Ok(if pdu_type == PDU_TYPE_SERVER_READY {
                    Self::ServerReady { version, flags }
                } else {
                    Self::ClientReady { version, flags }
                })
            }
            PDU_TYPE_TWAIN_MESSAGE => {
                ensure_size!(ctx: Self::NAME, in: body, size: PAYLOAD_LENGTH_SIZE);
                let payload_length = usize::try_from(body.read_u64()).unwrap_or(usize::MAX);
                if payload_length != body.len() {
                    return Err(invalid_field_err!(
                        Self::NAME,
                        "payloadLength",
                        "TWAIN message payload length does not match the PDU length",
                        in: body
                    ));
                }
                Ok(Self::TwainMessage(body.read_remaining().to_vec()))
            }
            _ => Err(invalid_field_err!(Self::NAME, "pduType", "unknown TWAIN channel PDU type", in: src)),
        }
    }
}

impl DvcEncode for TwainChannelPdu {}
