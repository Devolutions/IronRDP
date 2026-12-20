//! Rate controller initializer (payload type 100).
//!
//! The server sends a SYN carrying the rate controller's initial parameters, the client answers with a SYN-ACK, and a
//! third type (SYN-ACK-OF-ACK) closes the exchange.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#rate-controller-initializer

use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err,
};

const TYPE_SIZE: usize = 2 /* type */;
const SYN_SIZE: usize = 2 /* protocol_version */ + 1 /* receiver_log_window_size */ + 8 /* initial_sequence_number */ + 2 /* urcp_type */ + 2 /* retry_index */;
const SYN_ACK_SIZE: usize = 4 /* elapsedMs */ + 2 /* retry_index */;

const TYPE_SYN: u16 = 0;
const TYPE_SYN_ACK: u16 = 1;
const TYPE_MAX: u16 = 2;

/// SYN body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateControlSyn {
    /// Rate controller protocol version; a peer rejects a SYN whose version differs from its own.
    pub protocol_version: u16,
    /// log2 of the sender's receive window, in packets.
    pub receiver_log_window_size: u8,
    /// First sequence number the sender uses.
    pub initial_sequence_number: u64,
    /// Rate controller type; the accepted values were not recovered.
    pub urcp_type: u16,
    /// Retransmission index of this SYN, echoed by the SYN-ACK.
    pub retry_index: u16,
}

/// SYN-ACK body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateControlSynAck {
    /// Milliseconds elapsed since a timestamp the sender recorded.
    pub elapsed_ms: u32,
    /// Retransmission index of the SYN being answered.
    pub retry_index: u16,
}

/// Rate controller initializer PDU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateControlInitPdu {
    Syn(RateControlSyn),
    SynAck(RateControlSynAck),
    /// Type 2 (SYN-ACK-OF-ACK), whose body was not recovered, kept raw.
    Other {
        kind: u16,
        body: Vec<u8>,
    },
}

impl Encode for RateControlInitPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        match self {
            Self::Syn(syn) => {
                dst.write_u16(TYPE_SYN);
                dst.write_u16(syn.protocol_version);
                dst.write_u8(syn.receiver_log_window_size);
                dst.write_u64(syn.initial_sequence_number);
                dst.write_u16(syn.urcp_type);
                dst.write_u16(syn.retry_index);
            }
            Self::SynAck(ack) => {
                dst.write_u16(TYPE_SYN_ACK);
                dst.write_u32(ack.elapsed_ms);
                dst.write_u16(ack.retry_index);
            }
            Self::Other { kind, body } => {
                if !(TYPE_SYN_ACK < *kind && *kind <= TYPE_MAX) {
                    return Err(invalid_field_err!("type", "invalid flags field", in: dst));
                }
                dst.write_u16(*kind);
                dst.write_slice(body);
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RateControlInitPdu"
    }

    fn size(&self) -> usize {
        TYPE_SIZE
            + match self {
                Self::Syn(_) => SYN_SIZE,
                Self::SynAck(_) => SYN_ACK_SIZE,
                Self::Other { body, .. } => body.len(),
            }
    }
}

impl<'de> Decode<'de> for RateControlInitPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: TYPE_SIZE);
        match src.read_u16() {
            TYPE_SYN => {
                ensure_size!(in: src, size: SYN_SIZE);
                Ok(Self::Syn(RateControlSyn {
                    protocol_version: src.read_u16(),
                    receiver_log_window_size: src.read_u8(),
                    initial_sequence_number: src.read_u64(),
                    urcp_type: src.read_u16(),
                    retry_index: src.read_u16(),
                }))
            }
            TYPE_SYN_ACK => {
                ensure_size!(in: src, size: SYN_ACK_SIZE);
                Ok(Self::SynAck(RateControlSynAck {
                    elapsed_ms: src.read_u32(),
                    retry_index: src.read_u16(),
                }))
            }
            kind if kind <= TYPE_MAX => Ok(Self::Other {
                kind,
                body: src.read_slice(src.len()).to_vec(),
            }),
            _ => Err(invalid_field_err!("type", "invalid flags field", in: src)),
        }
    }
}
