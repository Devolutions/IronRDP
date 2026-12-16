//! Minimal protocol buffers wire codec for the proto2 messages this crate carries.
//!
//! Only the wire format is implemented: varint, 64-bit, length-delimited, group, and 32-bit fields.
//! Unknown fields are skipped on decode, as protobuf-lite does when it parses into a generated class.

use alloc::string::String;
use alloc::vec::Vec;

use ironrdp_core::{DecodeResult, WriteCursor, invalid_field_err, not_enough_bytes_err};

pub(crate) const WIRE_VARINT: u8 = 0;
pub(crate) const WIRE_FIXED64: u8 = 1;
pub(crate) const WIRE_LEN: u8 = 2;
pub(crate) const WIRE_START_GROUP: u8 = 3;
pub(crate) const WIRE_END_GROUP: u8 = 4;
pub(crate) const WIRE_FIXED32: u8 = 5;

/// Longest varint protobuf allows: 64 bits in 7-bit groups.
pub(crate) const MAX_VARINT_LEN: usize = 10;

/// Deepest group nesting the decoder follows before rejecting the input.
const MAX_GROUP_DEPTH: usize = 32;

const CTX: &str = "protobuf";

/// Value of one field as found on the wire, with where it was found.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WireValue<'a> {
    /// Offset of the field's tag in the outermost input.
    field_offset: usize,
    /// Offset of the field's value in the outermost input.
    value_offset: usize,
    value: Wire<'a>,
}

#[derive(Debug, Clone, Copy)]
enum Wire<'a> {
    Varint(u64),
    Fixed64(u64),
    Len(&'a [u8]),
    /// The fields between a start-group tag and its matching end-group tag.
    Group(&'a [u8]),
    Fixed32(u32),
}

impl<'a> WireValue<'a> {
    pub(crate) fn as_u64(self, field: &'static str) -> DecodeResult<u64> {
        match self.value {
            Wire::Varint(v) => Ok(v),
            _ => Err(self.wire_type_err(field)),
        }
    }

    pub(crate) fn as_u32(self, field: &'static str) -> DecodeResult<u32> {
        // Protobuf truncates an over-long varint to the declared width, and so does this decoder.
        self.as_u64(field).map(low_u32)
    }

    pub(crate) fn as_i32(self, field: &'static str) -> DecodeResult<i32> {
        // A negative int32 is sign-extended to 64 bits on the wire; the low 32 bits hold the value.
        self.as_u64(field).map(|v| i32::from_ne_bytes(low_u32(v).to_ne_bytes()))
    }

    pub(crate) fn as_i64(self, field: &'static str) -> DecodeResult<i64> {
        self.as_u64(field).map(|v| i64::from_ne_bytes(v.to_ne_bytes()))
    }

    pub(crate) fn as_bool(self, field: &'static str) -> DecodeResult<bool> {
        self.as_u64(field).map(|v| v != 0)
    }

    pub(crate) fn as_f64(self, field: &'static str) -> DecodeResult<f64> {
        match self.value {
            Wire::Fixed64(v) => Ok(f64::from_bits(v)),
            _ => Err(self.wire_type_err(field)),
        }
    }

    pub(crate) fn as_f32(self, field: &'static str) -> DecodeResult<f32> {
        match self.value {
            Wire::Fixed32(v) => Ok(f32::from_bits(v)),
            _ => Err(self.wire_type_err(field)),
        }
    }

    pub(crate) fn as_bytes(self, field: &'static str) -> DecodeResult<&'a [u8]> {
        match self.value {
            Wire::Len(v) => Ok(v),
            _ => Err(self.wire_type_err(field)),
        }
    }

    pub(crate) fn as_string(self, field: &'static str) -> DecodeResult<String> {
        let bytes = self.as_bytes(field)?;
        core::str::from_utf8(bytes)
            .map(String::from)
            .map_err(|_| invalid_field_err!(CTX, field, "string is not UTF-8", at: self.value_offset))
    }

    pub(crate) fn as_message<M: Message>(self, field: &'static str) -> DecodeResult<M> {
        M::decode_at(self.as_bytes(field)?, self.value_offset)
    }

    pub(crate) fn as_group<M: Message>(self, field: &'static str) -> DecodeResult<M> {
        match self.value {
            Wire::Group(v) => M::decode_at(v, self.value_offset),
            _ => Err(self.wire_type_err(field)),
        }
    }

    fn wire_type_err(self, field: &'static str) -> ironrdp_core::DecodeError {
        invalid_field_err!(CTX, field, "unexpected wire type", at: self.field_offset)
    }
}

/// Low 32 bits of a varint, as protobuf keeps for 32-bit fields.
fn low_u32(value: u64) -> u32 {
    u32::try_from(value & 0xFFFF_FFFF).unwrap_or(u32::MAX)
}

/// Reads a varint from the start of `src`, returning it and the number of bytes it took.
///
/// Returns `None` when `src` ends inside the varint.
pub(crate) fn read_varint(src: &[u8]) -> DecodeResult<Option<(u64, usize)>> {
    let mut value = 0u64;
    for (i, byte) in src.iter().take(MAX_VARINT_LEN).enumerate() {
        value |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok(Some((value, i + 1)));
        }
    }
    if MAX_VARINT_LEN <= src.len() {
        return Err(invalid_field_err!(CTX, "varint", "varint longer than 10 bytes", at: 0));
    }
    Ok(None)
}

/// Writes `value` as a varint into `buf` and returns the number of bytes used.
pub(crate) fn write_varint(buf: &mut [u8; MAX_VARINT_LEN], mut value: u64) -> usize {
    let mut i = 0;
    loop {
        let low = u8::try_from(value & 0x7F).unwrap_or(0);
        value >>= 7;
        if value == 0 {
            buf[i] = low;
            return i + 1;
        }
        buf[i] = low | 0x80;
        i += 1;
    }
}

pub(crate) fn varint_len(value: u64) -> usize {
    let mut buf = [0u8; MAX_VARINT_LEN];
    write_varint(&mut buf, value)
}

/// Iterates over the fields of one encoded message.
pub(crate) struct FieldReader<'a> {
    buf: &'a [u8],
    pos: usize,
    /// Offset of `buf` in the outermost input, which error offsets count from.
    base: usize,
}

impl<'a> FieldReader<'a> {
    /// Reads the fields of `buf`, which starts at `base` in the outermost input.
    pub(crate) fn new(buf: &'a [u8], base: usize) -> Self {
        Self { buf, pos: 0, base }
    }

    /// Offset of `pos` in the outermost input.
    fn at(&self, pos: usize) -> usize {
        self.base + pos
    }

    fn varint(&mut self) -> DecodeResult<u64> {
        let read = read_varint(&self.buf[self.pos..])
            .map_err(|_| invalid_field_err!(CTX, "varint", "varint longer than 10 bytes", at: self.at(self.pos)))?;
        match read {
            Some((value, len)) => {
                self.pos += len;
                Ok(value)
            }
            None => {
                let remaining = self.buf.len() - self.pos;
                Err(not_enough_bytes_err!(CTX, remaining, remaining + 1, at: self.at(self.pos)))
            }
        }
    }

    fn take(&mut self, len: usize) -> DecodeResult<&'a [u8]> {
        let remaining = self.buf.len() - self.pos;
        if remaining < len {
            return Err(not_enough_bytes_err!(CTX, remaining, len, at: self.at(self.pos)));
        }
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    /// Returns the next field number and value, or `None` at the end of the message.
    pub(crate) fn next_field(&mut self) -> DecodeResult<Option<(u32, WireValue<'a>)>> {
        if self.pos == self.buf.len() {
            return Ok(None);
        }
        let field_offset = self.at(self.pos);
        let (number, wire_type) = self.tag()?;
        let mut value_offset = self.at(self.pos);
        let value = match wire_type {
            WIRE_VARINT => Wire::Varint(self.varint()?),
            WIRE_FIXED64 => {
                let bytes = self.take(8)?;
                let mut raw = [0u8; 8];
                raw.copy_from_slice(bytes);
                Wire::Fixed64(u64::from_le_bytes(raw))
            }
            WIRE_LEN => {
                let len = usize::try_from(self.varint()?).unwrap_or(usize::MAX);
                value_offset = self.at(self.pos);
                Wire::Len(self.take(len)?)
            }
            WIRE_START_GROUP => Wire::Group(self.group_body(number, 0)?),
            WIRE_FIXED32 => {
                let bytes = self.take(4)?;
                let mut raw = [0u8; 4];
                raw.copy_from_slice(bytes);
                Wire::Fixed32(u32::from_le_bytes(raw))
            }
            _ => return Err(invalid_field_err!(CTX, "tag", "unexpected wire type", at: field_offset)),
        };
        Ok(Some((
            number,
            WireValue {
                field_offset,
                value_offset,
                value,
            },
        )))
    }

    fn tag(&mut self) -> DecodeResult<(u32, u8)> {
        let start = self.pos;
        let tag = self.varint()?;
        let wire_type = u8::try_from(tag & 7).unwrap_or(0);
        let number = u32::try_from(tag >> 3)
            .map_err(|_| invalid_field_err!(CTX, "tag", "field number too large", at: self.at(start)))?;
        if number == 0 {
            return Err(invalid_field_err!(CTX, "tag", "field number 0", at: self.at(start)));
        }
        Ok((number, wire_type))
    }

    /// Consumes a group's fields up to its end-group tag and returns them, without the end tag.
    fn group_body(&mut self, number: u32, depth: usize) -> DecodeResult<&'a [u8]> {
        if MAX_GROUP_DEPTH <= depth {
            return Err(invalid_field_err!(CTX, "group", "groups nested too deep", at: self.at(self.pos)));
        }
        let start = self.pos;
        loop {
            let field_start = self.pos;
            if field_start == self.buf.len() {
                return Err(invalid_field_err!(CTX, "group", "group has no end tag", at: self.at(field_start)));
            }
            let (inner, wire_type) = self.tag()?;
            match wire_type {
                WIRE_END_GROUP if inner == number => return Ok(&self.buf[start..field_start]),
                WIRE_END_GROUP => {
                    return Err(invalid_field_err!(CTX, "group", "mismatched end-group tag", at: self.at(field_start)));
                }
                WIRE_VARINT => {
                    self.varint()?;
                }
                WIRE_FIXED64 => {
                    self.take(8)?;
                }
                WIRE_LEN => {
                    let len = usize::try_from(self.varint()?).unwrap_or(usize::MAX);
                    self.take(len)?;
                }
                WIRE_START_GROUP => {
                    self.group_body(inner, depth + 1)?;
                }
                WIRE_FIXED32 => {
                    self.take(4)?;
                }
                _ => return Err(invalid_field_err!(CTX, "tag", "unexpected wire type", at: self.at(field_start))),
            }
        }
    }
}

/// Destination of an encoder pass: a cursor, or nothing when only the size is wanted.
pub(crate) struct Writer<'a, 'b> {
    cursor: Option<&'a mut WriteCursor<'b>>,
    len: usize,
}

impl<'a, 'b> Writer<'a, 'b> {
    pub(crate) fn counter() -> Self {
        Self { cursor: None, len: 0 }
    }

    pub(crate) fn new(cursor: &'a mut WriteCursor<'b>) -> Self {
        Self {
            cursor: Some(cursor),
            len: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    fn put(&mut self, bytes: &[u8]) {
        if let Some(cursor) = &mut self.cursor {
            cursor.write_slice(bytes);
        }
        self.len += bytes.len();
    }

    fn put_varint(&mut self, value: u64) {
        let mut buf = [0u8; MAX_VARINT_LEN];
        let len = write_varint(&mut buf, value);
        self.put(&buf[..len]);
    }

    fn put_tag(&mut self, number: u32, wire_type: u8) {
        self.put_varint((u64::from(number) << 3) | u64::from(wire_type));
    }

    pub(crate) fn uint64(&mut self, number: u32, value: Option<u64>) {
        if let Some(value) = value {
            self.put_tag(number, WIRE_VARINT);
            self.put_varint(value);
        }
    }

    pub(crate) fn uint32(&mut self, number: u32, value: Option<u32>) {
        self.uint64(number, value.map(u64::from));
    }

    pub(crate) fn int64(&mut self, number: u32, value: Option<i64>) {
        self.uint64(number, value.map(|v| u64::from_ne_bytes(v.to_ne_bytes())));
    }

    pub(crate) fn int32(&mut self, number: u32, value: Option<i32>) {
        // Protobuf sign-extends a negative int32 to 64 bits.
        self.int64(number, value.map(i64::from));
    }

    pub(crate) fn bool(&mut self, number: u32, value: Option<bool>) {
        self.uint64(number, value.map(u64::from));
    }

    pub(crate) fn double(&mut self, number: u32, value: Option<f64>) {
        if let Some(value) = value {
            self.put_tag(number, WIRE_FIXED64);
            self.put(&value.to_bits().to_le_bytes());
        }
    }

    pub(crate) fn float(&mut self, number: u32, value: Option<f32>) {
        if let Some(value) = value {
            self.put_tag(number, WIRE_FIXED32);
            self.put(&value.to_bits().to_le_bytes());
        }
    }

    pub(crate) fn bytes(&mut self, number: u32, value: Option<&[u8]>) {
        if let Some(value) = value {
            self.put_tag(number, WIRE_LEN);
            self.put_varint(u64::try_from(value.len()).unwrap_or(u64::MAX));
            self.put(value);
        }
    }

    pub(crate) fn string(&mut self, number: u32, value: Option<&str>) {
        self.bytes(number, value.map(str::as_bytes));
    }

    pub(crate) fn message<M: Message>(&mut self, number: u32, value: Option<&M>) {
        if let Some(value) = value {
            let len = value.encoded_len();
            self.put_tag(number, WIRE_LEN);
            self.put_varint(u64::try_from(len).unwrap_or(u64::MAX));
            value.write(self);
        }
    }

    pub(crate) fn group<M: Message>(&mut self, number: u32, value: &M) {
        self.put_tag(number, WIRE_START_GROUP);
        value.write(self);
        self.put_tag(number, WIRE_END_GROUP);
    }
}

/// A proto2 message with presence-tracked fields.
pub(crate) trait Message: Default {
    /// Writes the set fields in field-number order.
    fn write(&self, w: &mut Writer<'_, '_>);

    /// Merges one decoded field; unknown field numbers are ignored.
    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()>;

    fn encoded_len(&self) -> usize {
        let mut counter = Writer::counter();
        self.write(&mut counter);
        counter.len()
    }

    fn decode_bytes(bytes: &[u8]) -> DecodeResult<Self> {
        Self::decode_at(bytes, 0)
    }

    /// Decodes a message that starts at `base` in the outermost input, which error offsets count from.
    fn decode_at(bytes: &[u8], base: usize) -> DecodeResult<Self> {
        let mut message = Self::default();
        let mut reader = FieldReader::new(bytes, base);
        while let Some((number, value)) = reader.next_field()? {
            message.read_field(number, value)?;
        }
        Ok(message)
    }
}

/// Implements `Encode` and `Decode` for a [`Message`] type.
///
/// A protobuf message is not self-delimiting, so `Decode` consumes the whole remaining input.
macro_rules! impl_message_codec {
    ($ty:ty, $name:literal) => {
        impl ironrdp_core::Encode for $ty {
            fn encode(&self, dst: &mut ironrdp_core::WriteCursor<'_>) -> ironrdp_core::EncodeResult<()> {
                ironrdp_core::ensure_size!(in: dst, size: <Self as $crate::pb::Message>::encoded_len(self));
                <Self as $crate::pb::Message>::write(self, &mut $crate::pb::Writer::new(dst));
                Ok(())
            }

            fn name(&self) -> &'static str {
                $name
            }

            fn size(&self) -> usize {
                <Self as $crate::pb::Message>::encoded_len(self)
            }
        }

        impl<'de> ironrdp_core::Decode<'de> for $ty {
            fn decode(src: &mut ironrdp_core::ReadCursor<'de>) -> ironrdp_core::DecodeResult<Self> {
                let base = src.pos();
                <Self as $crate::pb::Message>::decode_at(src.read_remaining(), base)
            }
        }
    };
}

pub(crate) use impl_message_codec;

/// Returns the bytes of a message for an opaque field.
pub(crate) fn raw_field(value: WireValue<'_>, field: &'static str) -> DecodeResult<Vec<u8>> {
    value.as_bytes(field).map(<[u8]>::to_vec)
}
