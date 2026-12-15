//! Wire format of the XPS print virtual channel extension.
//!
//! Every message starts with a [`MessageHeader`].
//! A request adds a FunctionId that selects the call within the interface the header names, and a response carries no FunctionId,
//! so a response decodes only with the FunctionId of the request it answers.
//!
//! Decoding follows the Windows App client: fields are read in order and bytes after the last field are ignored.
//! Length-prefixed fields are checked against the remaining payload before anything is allocated.

use alloc::string::String;
use alloc::vec::Vec;

use ironrdp_core::{DecodeResult, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err};

pub mod driver;
pub mod ticket;

/// [MS-RDPEXPS 2.2.1] FunctionId that releases an interface.
///
/// [MS-RDPEXPS 2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
pub const RIMCALL_RELEASE: u32 = 0x0000_0001;
/// [MS-RDPEXPS 2.2.1] FunctionId that queries for a new interface.
///
/// [MS-RDPEXPS 2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
pub const RIMCALL_QUERYINTERFACE: u32 = 0x0000_0002;
/// [MS-RDPEXPS 3.1.1] InterfaceId of the interface a channel is opened for.
///
/// [MS-RDPEXPS 3.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
pub const DEFAULT_INTERFACE_ID: u32 = 0x0000_0000;

pub(crate) const RESPONSE_HEADER_SIZE: usize = 4 /* InterfaceId */ + 4 /* MessageId */;
pub(crate) const REQUEST_HEADER_SIZE: usize = RESPONSE_HEADER_SIZE + 4 /* FunctionId */;

const IS_NULL_FLAG_SIZE: usize = 1 /* is_null_flag */;
const LENGTH_SIZE: usize = 4 /* cb */;
const GUID_SIZE: usize = 16 /* InterfaceGUID */;

/// The InterfaceId and MessageId that pair a request with its response ([MS-RDPEXPS 2.2.1] Shared Message Header).
///
/// [MS-RDPEXPS 2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageHeader {
    pub interface_id: u32,
    pub message_id: u32,
}

impl MessageHeader {
    pub const fn new(interface_id: u32, message_id: u32) -> Self {
        Self {
            interface_id,
            message_id,
        }
    }

    /// Reads the InterfaceId of a message without consuming it.
    pub fn peek_interface_id(src: &[u8]) -> DecodeResult<u32> {
        let mut src = ReadCursor::new(src);
        read_u32(&mut src, "InterfaceId")
    }

    pub(crate) fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "SHARED_MSG_HEADER", in: src, size: RESPONSE_HEADER_SIZE);
        Ok(Self {
            interface_id: src.read_u32(),
            message_id: src.read_u32(),
        })
    }

    pub(crate) fn encode(self, dst: &mut WriteCursor<'_>) {
        dst.write_u32(self.interface_id);
        dst.write_u32(self.message_id);
    }
}

/// Client Interface Release (IFACE_RELEASE, [MS-RDPEXPS 2.2.2.2]): ends the lifetime of an interface.
///
/// The client sends it for a server callback interface once it no longer calls it.
///
/// [MS-RDPEXPS 2.2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterfaceRelease {
    pub header: MessageHeader,
}

impl InterfaceRelease {
    const NAME: &'static str = "IFACE_RELEASE";
}

impl ironrdp_core::Encode for InterfaceRelease {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: REQUEST_HEADER_SIZE);
        self.header.encode(dst);
        dst.write_u32(RIMCALL_RELEASE);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        REQUEST_HEADER_SIZE
    }
}

impl<'de> ironrdp_core::Decode<'de> for InterfaceRelease {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let header = MessageHeader::decode(src)?;
        if read_u32(src, "FunctionId")? != RIMCALL_RELEASE {
            return Err(invalid_field_err!(Self::NAME, "FunctionId", "not RIMCALL_RELEASE", in: src));
        }
        Ok(Self { header })
    }
}

impl ironrdp_dvc::DvcEncode for InterfaceRelease {}

/// Query Interface Response (QI_RSP, [MS-RDPEXPS 2.2.2.1.2]) as Windows App writes it.
///
/// Windows App marshals the new interface as a 32-bit interface count followed by that many InterfaceIds, then the HRESULT of the query.
/// A refused query has a count of zero and no InterfaceId.
///
/// [MS-RDPEXPS 2.2.2.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryInterfaceReply {
    pub new_interface_id: Option<u32>,
    pub result: u32,
}

impl QueryInterfaceReply {
    /// The refusal Windows App sends when the object does not implement the queried interface.
    pub const fn refused() -> Self {
        Self {
            new_interface_id: None,
            result: crate::E_NOINTERFACE,
        }
    }

    pub(crate) fn size(&self) -> usize {
        interface_size(self.new_interface_id) + 4 /* Result */
    }

    pub(crate) fn encode(&self, dst: &mut WriteCursor<'_>) {
        write_interface(dst, self.new_interface_id);
        dst.write_u32(self.result);
    }

    pub(crate) fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        let new_interface_id = read_interface(src, "NewInterfaceId")?;
        let result = read_u32(src, "Result")?;
        Ok(Self {
            new_interface_id,
            result,
        })
    }
}

/// Device Capabilities (TSDEVICE_CAPABILITIES, [MS-RDPEXPS 2.2.6]): the outcome of one device capability query.
///
/// [MS-RDPEXPS 2.2.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCapability {
    pub return_value: u32,
    /// Win32 error code of the query.
    pub error_code: u32,
    /// Driver output, at most `u16::MAX` bytes.
    pub data: Vec<u8>,
}

impl DeviceCapability {
    const NAME: &'static str = "TSDEVICE_CAPABILITIES";

    pub(crate) fn size(&self) -> usize {
        4 /* ReturnValue */ + 4 /* ErrorCode */ + 2 /* numBytes */ + self.data.len() + 2 /* numBytes2 */
    }

    pub(crate) fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        let num_bytes: u16 = cast_length!(Self::NAME, "numBytes", self.data.len())?;
        dst.write_u32(self.return_value);
        dst.write_u32(self.error_code);
        dst.write_u16(num_bytes);
        dst.write_slice(&self.data);
        dst.write_u16(num_bytes);
        Ok(())
    }

    pub(crate) fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4 /* ReturnValue */ + 4 /* ErrorCode */ + 2 /* numBytes */);
        let return_value = src.read_u32();
        let error_code = src.read_u32();
        let num_bytes = src.read_u16();
        ensure_size!(ctx: Self::NAME, in: src, size: usize::from(num_bytes) + 2 /* numBytes2 */);
        let data = src.read_slice(usize::from(num_bytes)).to_vec();
        if src.read_u16() != num_bytes {
            return Err(invalid_field_err!(Self::NAME, "numBytes2", "does not match numBytes", in: src));
        }
        Ok(Self {
            return_value,
            error_code,
            data,
        })
    }
}

/// Printer Property (TSPRINTER_PROPERTY, [MS-RDPEXPS 2.2.7]).
///
/// [MS-RDPEXPS 2.2.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrinterProperty {
    /// Kind of value: 0x2 for 32 bits, 0x3 for 64 bits, 0x4 for 8 bits, 0xA for a byte buffer.
    pub property_type: u32,
    pub name: String,
    pub value: Vec<u8>,
}

impl PrinterProperty {
    const NAME: &'static str = "TSPRINTER_PROPERTY";

    pub(crate) fn size(&self) -> usize {
        4 /* PropertyType */ + LENGTH_SIZE + utf16_size(&self.name) + LENGTH_SIZE + self.value.len()
    }

    pub(crate) fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_u32(self.property_type);
        dst.write_u32(cast_length!(Self::NAME, "cbPropertyName", utf16_size(&self.name))?);
        for unit in self.name.encode_utf16() {
            dst.write_u16(unit);
        }
        write_blob(dst, &self.value, "cbPropertyValue")
    }

    pub(crate) fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        let property_type = read_u32(src, "PropertyType")?;
        let name = read_blob_slice(src, "cbPropertyName")?;
        let name = decode_utf16(name)
            .ok_or_else(|| invalid_field_err!(Self::NAME, "pPropertyName", "not valid UTF-16", in: src))?;
        let value = read_blob(src, "cbPropertyValue")?;
        Ok(Self {
            property_type,
            name,
            value,
        })
    }
}

pub(crate) fn read_u8(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<u8> {
    ensure_size!(ctx: field, in: src, size: 1);
    Ok(src.read_u8())
}

pub(crate) fn read_u16(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<u16> {
    ensure_size!(ctx: field, in: src, size: 2);
    Ok(src.read_u16())
}

pub(crate) fn read_u32(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<u32> {
    ensure_size!(ctx: field, in: src, size: 4);
    Ok(src.read_u32())
}

pub(crate) fn read_u64(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<u64> {
    ensure_size!(ctx: field, in: src, size: 8);
    Ok(src.read_u64())
}

/// Reads `count` items one after the other.
///
/// The list grows as items decode, so a forged count cannot reserve memory the payload does not back.
pub(crate) fn read_list<'de, T>(
    src: &mut ReadCursor<'de>,
    count: u32,
    mut read: impl FnMut(&mut ReadCursor<'de>) -> DecodeResult<T>,
) -> DecodeResult<Vec<T>> {
    let mut items = Vec::new();
    for _ in 0..count {
        items.push(read(src)?);
    }
    Ok(items)
}

pub(crate) fn read_guid(src: &mut ReadCursor<'_>) -> DecodeResult<[u8; GUID_SIZE]> {
    ensure_size!(ctx: "NewInterfaceGUID", in: src, size: GUID_SIZE);
    Ok(src.read_array())
}

/// Reads a 32-bit byte count and borrows that many bytes.
fn read_blob_slice<'de>(src: &mut ReadCursor<'de>, field: &'static str) -> DecodeResult<&'de [u8]> {
    let len = usize::try_from(read_u32(src, field)?).unwrap_or(usize::MAX);
    ensure_size!(ctx: field, in: src, size: len);
    Ok(src.read_slice(len))
}

/// Reads a 32-bit byte count and copies that many bytes.
pub(crate) fn read_blob(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<Vec<u8>> {
    read_blob_slice(src, field).map(<[u8]>::to_vec)
}

pub(crate) fn write_blob(dst: &mut WriteCursor<'_>, data: &[u8], field: &'static str) -> EncodeResult<()> {
    dst.write_u32(cast_length!(field, data.len())?);
    dst.write_slice(data);
    Ok(())
}

pub(crate) fn blob_size(data: &[u8]) -> usize {
    LENGTH_SIZE + data.len()
}

/// Reads an is_null_flag followed, when it is zero, by an XML_DOCUMENT ([MS-RDPEXPS 2.2.5]).
///
/// Like Windows App, any nonzero flag means the document is absent.
///
/// [MS-RDPEXPS 2.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
pub(crate) fn read_nullable_blob(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<Option<Vec<u8>>> {
    if read_u8(src, "is_null_flag")? != 0 {
        return Ok(None);
    }
    read_blob(src, field).map(Some)
}

pub(crate) fn write_nullable_blob(
    dst: &mut WriteCursor<'_>,
    data: Option<&[u8]>,
    field: &'static str,
) -> EncodeResult<()> {
    match data {
        Some(data) => {
            dst.write_u8(0);
            write_blob(dst, data, field)
        }
        None => {
            dst.write_u8(1);
            Ok(())
        }
    }
}

pub(crate) fn nullable_blob_size(data: Option<&[u8]>) -> usize {
    IS_NULL_FLAG_SIZE + data.map_or(0, blob_size)
}

/// Reads a NUL-terminated UTF-16LE string and drops the terminator.
pub(crate) fn read_wide_string(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<String> {
    let remaining = src.remaining();
    let Some(units) = remaining
        .chunks_exact(2)
        .position(|unit| unit == [0, 0])
        .map(|terminator| terminator + 1)
    else {
        return Err(invalid_field_err!(field, field, "missing NUL terminator", in: src));
    };
    let bytes = src.read_slice(units * 2);
    decode_utf16(&bytes[..bytes.len() - 2]).ok_or_else(|| invalid_field_err!(field, field, "not valid UTF-16", in: src))
}

pub(crate) fn write_wide_string(dst: &mut WriteCursor<'_>, text: &str, field: &'static str) -> EncodeResult<()> {
    if text.contains('\0') {
        return Err(invalid_field_err!(field, field, "string contains a NUL character"));
    }
    for unit in text.encode_utf16() {
        dst.write_u16(unit);
    }
    dst.write_u16(0);
    Ok(())
}

pub(crate) fn wide_string_size(text: &str) -> usize {
    utf16_size(text) + 2 /* NUL */
}

/// Reads an is_null_flag followed, when it is zero, by a NUL-terminated UTF-16LE string.
pub(crate) fn read_nullable_wide_string(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<Option<String>> {
    if read_u8(src, "is_null_flag")? != 0 {
        return Ok(None);
    }
    read_wide_string(src, field).map(Some)
}

pub(crate) fn write_nullable_wide_string(
    dst: &mut WriteCursor<'_>,
    text: Option<&str>,
    field: &'static str,
) -> EncodeResult<()> {
    match text {
        Some(text) => {
            dst.write_u8(0);
            write_wide_string(dst, text, field)
        }
        None => {
            dst.write_u8(1);
            Ok(())
        }
    }
}

pub(crate) fn nullable_wide_string_size(text: Option<&str>) -> usize {
    IS_NULL_FLAG_SIZE + text.map_or(0, wide_string_size)
}

/// Reads a marshaled interface: a 32-bit count followed by that many InterfaceIds, of which a single one is accepted.
pub(crate) fn read_interface(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<Option<u32>> {
    match read_u32(src, field)? {
        0 => Ok(None),
        1 => read_u32(src, field).map(Some),
        _ => Err(invalid_field_err!(field, field, "more than one interface", in: src)),
    }
}

pub(crate) fn write_interface(dst: &mut WriteCursor<'_>, interface_id: Option<u32>) {
    match interface_id {
        Some(interface_id) => {
            dst.write_u32(1);
            dst.write_u32(interface_id);
        }
        None => dst.write_u32(0),
    }
}

pub(crate) fn interface_size(interface_id: Option<u32>) -> usize {
    4 /* count */ + if interface_id.is_some() { 4 /* InterfaceId */ } else { 0 }
}

pub(crate) fn guid_size() -> usize {
    GUID_SIZE
}

fn utf16_size(text: &str) -> usize {
    text.encode_utf16().count() * 2
}

fn decode_utf16(bytes: &[u8]) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units = bytes.chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
    char::decode_utf16(units).collect::<Result<String, _>>().ok()
}
