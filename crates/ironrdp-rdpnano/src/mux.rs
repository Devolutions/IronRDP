//! Channel multiplexer control protocol (payload type 97).
//!
//! Control packets travel with the channel ID in the low 16 bits of the SSRC.
//! The client creates a channel, the server opens it, and either side closes it.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#channel-multiplexer

use alloc::string::String;
use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};

/// Longest channel class name the client accepts.
pub const MAX_CHANNEL_NAME_LENGTH: usize = 256;

const TYPE_SIZE: usize = 4 /* type */;
const BLOB_LENGTH_SIZE: usize = 4 /* length */;
const COUNTER_SIZE: usize = 8 /* counter */;

const TYPE_CHANNEL_CREATE: u32 = 2;
const TYPE_CHANNEL_OPEN: u32 = 3;
const TYPE_CHANNEL_CLOSE: u32 = 4;

/// Channel create request, sent by the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelCreate {
    /// Channel class name; at most [`MAX_CHANNEL_NAME_LENGTH`] bytes.
    pub name: String,
    /// A 32-bit value the client obtains from the channel's configuration; its meaning was not recovered.
    pub value: u32,
    /// Opaque blob the channel carries; its content was not recovered.
    pub data: Vec<u8>,
    /// A 64-bit counter of the channel; its meaning was not recovered.
    pub counter: u64,
}

/// Channel open request, sent by the side accepting a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelOpen {
    /// Opaque blob, the same field as [`ChannelCreate::data`].
    pub data: Vec<u8>,
    /// The same field as [`ChannelCreate::counter`]; the receiver does not require it.
    pub counter: Option<u64>,
}

/// Channel multiplexer control PDU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxControlPdu {
    ChannelCreate(ChannelCreate),
    ChannelOpen(ChannelOpen),
    /// Channel close request; the client always sends a reason of 0.
    ChannelClose {
        reason: u32,
    },
}

fn encode_blob(dst: &mut WriteCursor<'_>, data: &[u8]) -> EncodeResult<()> {
    dst.write_u32(cast_length!("data length", data.len())?);
    dst.write_slice(data);
    Ok(())
}

fn decode_blob(src: &mut ReadCursor<'_>) -> DecodeResult<Vec<u8>> {
    ensure_size!(in: src, size: BLOB_LENGTH_SIZE);
    let length: usize = cast_length!("data length", src.read_u32())?;
    ensure_size!(in: src, size: length);
    Ok(src.read_slice(length).to_vec())
}

impl Encode for MuxControlPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        match self {
            Self::ChannelCreate(create) => {
                if MAX_CHANNEL_NAME_LENGTH < create.name.len() {
                    return Err(invalid_field_err!("name", "channel name is longer than 256 bytes", in: dst));
                }
                dst.write_u32(TYPE_CHANNEL_CREATE);
                dst.write_u16(cast_length!("name length", create.name.len())?);
                dst.write_slice(create.name.as_bytes());
                dst.write_u32(create.value);
                encode_blob(dst, &create.data)?;
                dst.write_u64(create.counter);
            }
            Self::ChannelOpen(open) => {
                dst.write_u32(TYPE_CHANNEL_OPEN);
                encode_blob(dst, &open.data)?;
                if let Some(counter) = open.counter {
                    dst.write_u64(counter);
                }
            }
            Self::ChannelClose { reason } => {
                dst.write_u32(TYPE_CHANNEL_CLOSE);
                dst.write_u32(*reason);
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "MuxControlPdu"
    }

    fn size(&self) -> usize {
        TYPE_SIZE
            + match self {
                Self::ChannelCreate(create) => {
                    2 /* nameLength */ + create.name.len() + 4 /* value */
                        + BLOB_LENGTH_SIZE + create.data.len() + COUNTER_SIZE
                }
                Self::ChannelOpen(open) => {
                    BLOB_LENGTH_SIZE + open.data.len() + open.counter.map_or(0, |_| COUNTER_SIZE)
                }
                Self::ChannelClose { .. } => 4, /* reason */
            }
    }
}

impl<'de> Decode<'de> for MuxControlPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: TYPE_SIZE);
        match src.read_u32() {
            TYPE_CHANNEL_CREATE => {
                ensure_size!(in: src, size: 2);
                let name_length = usize::from(src.read_u16());
                if MAX_CHANNEL_NAME_LENGTH < name_length {
                    return Err(invalid_field_err!("name", "channel name is longer than 256 bytes", in: src));
                }
                ensure_size!(in: src, size: name_length + 4);
                let name = String::from_utf8(src.read_slice(name_length).to_vec())
                    .map_err(|_| invalid_field_err!("name", "channel name is not UTF-8", in: src))?;
                let value = src.read_u32();
                let data = decode_blob(src)?;
                ensure_size!(in: src, size: COUNTER_SIZE);
                let counter = src.read_u64();
                Ok(Self::ChannelCreate(ChannelCreate {
                    name,
                    value,
                    data,
                    counter,
                }))
            }
            TYPE_CHANNEL_OPEN => {
                let data = decode_blob(src)?;
                let counter = (COUNTER_SIZE <= src.len()).then(|| src.read_u64());
                Ok(Self::ChannelOpen(ChannelOpen { data, counter }))
            }
            TYPE_CHANNEL_CLOSE => {
                ensure_size!(in: src, size: 4);
                Ok(Self::ChannelClose { reason: src.read_u32() })
            }
            _ => Err(invalid_field_err!("type", "unknown control packet id", in: src)),
        }
    }
}
