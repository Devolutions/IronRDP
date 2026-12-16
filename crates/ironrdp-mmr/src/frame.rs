//! Message framing.
//!
//! The channel is a byte stream of protobuf messages, each preceded by its length as a varint.
//! Windows App sends the length prefix and the message as two separate channel writes, and reads the stream without
//! regard to where the server's writes begin and end.
//! See [`PROTOCOL.md`] for the details.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-mmr/PROTOCOL.md#framing

use alloc::vec::Vec;

use ironrdp_core::{DecodeResult, Encode, EncodeResult, WriteCursor, ensure_size, invalid_field_err};
use ironrdp_dvc::DvcEncode;

use crate::pb;

/// Longest length prefix Windows App accepts: a varint of 8 bytes or more is rejected.
pub const MAX_PREFIX_LEN: usize = 7;

/// Largest message the decoder buffers.
///
/// Windows App bounds a message only by the 7-byte prefix.
/// This limit is an IronRDP choice that keeps a misbehaving server from making the client buffer without bound.
pub const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

const CTX: &str = "MMR frame";

/// Length prefix that precedes every message, sent as its own channel write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramePrefix {
    /// Size of the message that follows, in bytes.
    pub length: u32,
}

impl Encode for FramePrefix {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        let mut buf = [0u8; pb::MAX_VARINT_LEN];
        let len = pb::write_varint(&mut buf, u64::from(self.length));
        ensure_size!(in: dst, size: len);
        dst.write_slice(&buf[..len]);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "MMR_FRAME_PREFIX"
    }

    fn size(&self) -> usize {
        pb::varint_len(u64::from(self.length))
    }
}

impl DvcEncode for FramePrefix {}

/// Splits the channel's byte stream into messages.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends bytes received on the channel.
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Number of bytes received but not yet returned as a message.
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Drops the buffered bytes.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Returns the next complete message, or `None` until more bytes arrive.
    ///
    /// Like Windows App, a prefix of 8 bytes or more and a zero-length message are errors.
    /// After an error the stream position is lost, so the caller should [`clear`](Self::clear) the decoder and stop
    /// reading the channel.
    /// Error offsets count from the start of the bytes not yet returned.
    pub fn next_message(&mut self) -> DecodeResult<Option<Vec<u8>>> {
        let prefix_window = &self.buf[..self.buf.len().min(MAX_PREFIX_LEN + 1)];
        let (length, prefix_len) = match pb::read_varint(prefix_window) {
            Ok(Some(found)) => found,
            Ok(None) if self.buf.len() <= MAX_PREFIX_LEN => return Ok(None),
            Ok(None) | Err(_) => {
                return Err(invalid_field_err!(CTX, "length", "length prefix longer than 7 bytes", at: 0));
            }
        };
        if MAX_PREFIX_LEN < prefix_len {
            return Err(invalid_field_err!(CTX, "length", "length prefix longer than 7 bytes", at: 0));
        }
        if length == 0 {
            return Err(invalid_field_err!(CTX, "length", "zero-length message", at: 0));
        }
        let length = usize::try_from(length).unwrap_or(usize::MAX);
        if MAX_MESSAGE_SIZE < length {
            return Err(invalid_field_err!(CTX, "length", "message larger than the decoder accepts", at: 0));
        }
        if self.buf.len() - prefix_len < length {
            return Ok(None);
        }
        let message = self.buf[prefix_len..prefix_len + length].to_vec();
        self.buf.drain(..prefix_len + length);
        Ok(Some(message))
    }
}
