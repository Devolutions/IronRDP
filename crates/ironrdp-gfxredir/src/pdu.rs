//! RemoteApp graphics redirection PDUs.
//!
//! The channel has no published specification. The layout follows the open-source implementation
//! that WSLg's compositor uses, FreeRDP's `channels/gfxredir` (`include/freerdp/channels/gfxredir.h`):
//! every PDU starts with a `cmdId` and a `length` that counts the header, and all fields are
//! little-endian.

use alloc::string::String;
use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_fixed_part_size,
    ensure_size, invalid_field_err,
};
use ironrdp_dvc::DvcEncode;

const CMDID_LEGACY_CAPS: u32 = 0x0000_0001;
const CMDID_ERROR: u32 = 0x0000_0006;
const CMDID_CAPS_ADVERTISE: u32 = 0x0000_0008;
const CMDID_CAPS_CONFIRM: u32 = 0x0000_0009;
const CMDID_OPEN_POOL: u32 = 0x0000_000A;
const CMDID_CLOSE_POOL: u32 = 0x0000_000B;
const CMDID_CREATE_BUFFER: u32 = 0x0000_000C;
const CMDID_DESTROY_BUFFER: u32 = 0x0000_000D;
const CMDID_PRESENT_BUFFER: u32 = 0x0000_000E;
const CMDID_PRESENT_BUFFER_ACK: u32 = 0x0000_000F;

/// Size of the `cmdId` and `length` header that starts every PDU.
pub const HEADER_SIZE: usize = 4 /* cmdId */ + 4 /* length */;

/// `signature` of every capability set, the bytes `CAPS`.
pub const CAPS_SIGNATURE: u32 = 0x5350_4143;

/// Capability version 2.0, the version that defines shared-memory pools and buffers.
pub const CAPS_VERSION_2_0: u32 = 0x2000;

/// `GFXREDIR_BUFFER_PIXEL_FORMAT_XRGB_8888`: the alpha byte is ignored.
pub const PIXEL_FORMAT_XRGB_8888: u32 = 1;

/// `GFXREDIR_BUFFER_PIXEL_FORMAT_ARGB_8888`.
pub const PIXEL_FORMAT_ARGB_8888: u32 = 2;

/// Most opaque rectangles one Present Buffer PDU carries.
pub const MAX_OPAQUE_RECTS: usize = 16;

/// Most UTF-16 code units, terminator included, accepted in a pool's section name.
pub const MAX_SECTION_NAME_CHARS: usize = 260;

/// A capability set: a `CAPS` signature, a version and version-specific data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySet {
    pub version: u32,
    pub data: Vec<u8>,
}

impl CapabilitySet {
    const NAME: &'static str = "GFXREDIR_CAPS_HEADER";
    const FIXED_PART_SIZE: usize = 4 /* signature */ + 4 /* version */ + 4 /* length */;

    /// The version 2.0 capability set, whose `supportedFeatures` is reserved and zero.
    pub fn version_2_0() -> Self {
        Self {
            version: CAPS_VERSION_2_0,
            data: 0u32.to_le_bytes().to_vec(),
        }
    }
}

impl Encode for CapabilitySet {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(CAPS_SIGNATURE);
        dst.write_u32(self.version);
        dst.write_u32(cast_length!("length", self.size())?);
        dst.write_slice(&self.data);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.data.len()
    }
}

impl<'de> Decode<'de> for CapabilitySet {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);
        if src.read_u32() != CAPS_SIGNATURE {
            return Err(invalid_field_err!("signature", "not a capability set"));
        }
        let version = src.read_u32();
        let length: usize = cast_length!("length", src.read_u32())?;
        let data_length = length
            .checked_sub(Self::FIXED_PART_SIZE)
            .ok_or_else(|| invalid_field_err!("length", "shorter than the capability set header"))?;
        ensure_size!(in: src, size: data_length);
        Ok(Self {
            version,
            data: src.read_slice(data_length).to_vec(),
        })
    }
}

/// A rectangle given by its top-left corner and its size (FreeRDP's `RECTANGLE_32`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect32 {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect32 {
    const SIZE: usize = 4 * 4;

    fn encode(&self, dst: &mut WriteCursor<'_>) {
        dst.write_u32(self.left);
        dst.write_u32(self.top);
        dst.write_u32(self.width);
        dst.write_u32(self.height);
    }

    fn decode(src: &mut ReadCursor<'_>) -> Self {
        Self {
            left: src.read_u32(),
            top: src.read_u32(),
            width: src.read_u32(),
            height: src.read_u32(),
        }
    }
}

/// Open Pool: the server shares a memory section that later buffers point into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPoolPdu {
    pub pool_id: u64,
    pub pool_size: u64,
    /// Name of the shared memory section, without its null terminator.
    pub section_name: String,
}

/// Create Buffer: a pixel buffer at `offset` in a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateBufferPdu {
    pub pool_id: u64,
    pub buffer_id: u64,
    pub offset: u64,
    pub stride: u32,
    pub width: u32,
    pub height: u32,
    /// [`PIXEL_FORMAT_XRGB_8888`] or [`PIXEL_FORMAT_ARGB_8888`].
    pub format: u32,
}

/// Present Buffer: a buffer's content is ready to show in a RemoteApp window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentBufferPdu {
    pub timestamp: u64,
    pub present_id: u64,
    pub window_id: u64,
    pub buffer_id: u64,
    /// Rotation in degrees: 0, 90, 180 or 270.
    pub orientation: u32,
    /// Size the window shows the buffer at.
    pub target_width: u32,
    pub target_height: u32,
    /// The part of the buffer that changed, in buffer coordinates.
    pub dirty_rect: Rect32,
    pub opaque_rects: Vec<Rect32>,
}

/// A RemoteApp graphics redirection PDU, in either direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GfxRedirPdu {
    /// Version 1 capabilities, which WSLg's compositor does not support.
    LegacyCaps {
        version: u16,
    },
    Error {
        error_code: u32,
    },
    /// Client capabilities, sent when the channel opens.
    CapsAdvertise(Vec<CapabilitySet>),
    /// The capability set the server selected.
    CapsConfirm(CapabilitySet),
    OpenPool(OpenPoolPdu),
    ClosePool {
        pool_id: u64,
    },
    CreateBuffer(CreateBufferPdu),
    DestroyBuffer {
        buffer_id: u64,
    },
    PresentBuffer(PresentBufferPdu),
    /// The client presented a buffer, so the server may reuse it.
    PresentBufferAck {
        window_id: u64,
        present_id: u64,
    },
}

impl GfxRedirPdu {
    const NAME: &'static str = "GfxRedirPdu";

    fn cmd_id(&self) -> u32 {
        match self {
            Self::LegacyCaps { .. } => CMDID_LEGACY_CAPS,
            Self::Error { .. } => CMDID_ERROR,
            Self::CapsAdvertise(_) => CMDID_CAPS_ADVERTISE,
            Self::CapsConfirm(_) => CMDID_CAPS_CONFIRM,
            Self::OpenPool(_) => CMDID_OPEN_POOL,
            Self::ClosePool { .. } => CMDID_CLOSE_POOL,
            Self::CreateBuffer(_) => CMDID_CREATE_BUFFER,
            Self::DestroyBuffer { .. } => CMDID_DESTROY_BUFFER,
            Self::PresentBuffer(_) => CMDID_PRESENT_BUFFER,
            Self::PresentBufferAck { .. } => CMDID_PRESENT_BUFFER_ACK,
        }
    }

    fn body_size(&self) -> usize {
        match self {
            Self::LegacyCaps { .. } => 2,
            Self::Error { .. } => 4,
            Self::CapsAdvertise(sets) => sets.iter().map(Encode::size).sum(),
            Self::CapsConfirm(set) => set.size(),
            Self::OpenPool(pool) => 8 + 8 + 4 + (pool.section_name.encode_utf16().count() + 1) * 2,
            Self::ClosePool { .. } | Self::DestroyBuffer { .. } => 8,
            Self::CreateBuffer(_) => 8 * 3 + 4 * 4,
            // A Present Buffer PDU without opaque rectangles still carries one zero rectangle.
            Self::PresentBuffer(present) => {
                8 * 4 + 4 * 3 + Rect32::SIZE + 4 + present.opaque_rects.len().max(1) * Rect32::SIZE
            }
            Self::PresentBufferAck { .. } => 8 * 2,
        }
    }
}

impl Encode for GfxRedirPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.cmd_id());
        dst.write_u32(cast_length!("length", self.size())?);

        match self {
            Self::LegacyCaps { version } => dst.write_u16(*version),
            Self::Error { error_code } => dst.write_u32(*error_code),
            Self::CapsAdvertise(sets) => {
                for set in sets {
                    set.encode(dst)?;
                }
            }
            Self::CapsConfirm(set) => set.encode(dst)?,
            Self::OpenPool(pool) => {
                if pool.section_name.contains('\0') {
                    return Err(invalid_field_err!("sectionName", "contains a null character"));
                }
                dst.write_u64(pool.pool_id);
                dst.write_u64(pool.pool_size);
                let length = pool.section_name.encode_utf16().count() + 1;
                if length > MAX_SECTION_NAME_CHARS {
                    return Err(invalid_field_err!("sectionNameLength", "section name is too long"));
                }
                dst.write_u32(cast_length!("sectionNameLength", length)?);
                for unit in pool.section_name.encode_utf16() {
                    dst.write_u16(unit);
                }
                dst.write_u16(0);
            }
            Self::ClosePool { pool_id } => dst.write_u64(*pool_id),
            Self::CreateBuffer(buffer) => {
                dst.write_u64(buffer.pool_id);
                dst.write_u64(buffer.buffer_id);
                dst.write_u64(buffer.offset);
                dst.write_u32(buffer.stride);
                dst.write_u32(buffer.width);
                dst.write_u32(buffer.height);
                dst.write_u32(buffer.format);
            }
            Self::DestroyBuffer { buffer_id } => dst.write_u64(*buffer_id),
            Self::PresentBuffer(present) => {
                if present.opaque_rects.len() > MAX_OPAQUE_RECTS {
                    return Err(invalid_field_err!("numOpaqueRects", "too many opaque rectangles"));
                }
                dst.write_u64(present.timestamp);
                dst.write_u64(present.present_id);
                dst.write_u64(present.window_id);
                dst.write_u64(present.buffer_id);
                dst.write_u32(present.orientation);
                dst.write_u32(present.target_width);
                dst.write_u32(present.target_height);
                present.dirty_rect.encode(dst);
                dst.write_u32(cast_length!("numOpaqueRects", present.opaque_rects.len())?);
                if present.opaque_rects.is_empty() {
                    Rect32::default().encode(dst);
                }
                for rect in &present.opaque_rects {
                    rect.encode(dst);
                }
            }
            Self::PresentBufferAck { window_id, present_id } => {
                dst.write_u64(*window_id);
                dst.write_u64(*present_id);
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

impl DvcEncode for GfxRedirPdu {}

impl<'de> Decode<'de> for GfxRedirPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: HEADER_SIZE);
        let cmd_id = src.read_u32();
        let length: usize = cast_length!("length", src.read_u32())?;
        let body_length = length
            .checked_sub(HEADER_SIZE)
            .ok_or_else(|| invalid_field_err!("length", "shorter than the header"))?;
        ensure_size!(ctx: Self::NAME, in: src, size: body_length);
        let mut body = ReadCursor::new(src.read_slice(body_length));
        let body = &mut body;

        let pdu = match cmd_id {
            CMDID_LEGACY_CAPS => {
                ensure_size!(ctx: "GFXREDIR_LEGACY_CAPS_PDU", in: body, size: 2);
                Self::LegacyCaps {
                    version: body.read_u16(),
                }
            }
            CMDID_ERROR => {
                ensure_size!(ctx: "GFXREDIR_ERROR_PDU", in: body, size: 4);
                Self::Error {
                    error_code: body.read_u32(),
                }
            }
            CMDID_CAPS_ADVERTISE => {
                let mut sets = Vec::new();
                while !body.is_empty() {
                    sets.push(CapabilitySet::decode(body)?);
                }
                Self::CapsAdvertise(sets)
            }
            CMDID_CAPS_CONFIRM => Self::CapsConfirm(CapabilitySet::decode(body)?),
            CMDID_OPEN_POOL => Self::OpenPool(decode_open_pool(body)?),
            CMDID_CLOSE_POOL => {
                ensure_size!(ctx: "GFXREDIR_CLOSE_POOL_PDU", in: body, size: 8);
                Self::ClosePool {
                    pool_id: body.read_u64(),
                }
            }
            CMDID_CREATE_BUFFER => {
                ensure_size!(ctx: "GFXREDIR_CREATE_BUFFER_PDU", in: body, size: 8 * 3 + 4 * 4);
                Self::CreateBuffer(CreateBufferPdu {
                    pool_id: body.read_u64(),
                    buffer_id: body.read_u64(),
                    offset: body.read_u64(),
                    stride: body.read_u32(),
                    width: body.read_u32(),
                    height: body.read_u32(),
                    format: body.read_u32(),
                })
            }
            CMDID_DESTROY_BUFFER => {
                ensure_size!(ctx: "GFXREDIR_DESTROY_BUFFER_PDU", in: body, size: 8);
                Self::DestroyBuffer {
                    buffer_id: body.read_u64(),
                }
            }
            CMDID_PRESENT_BUFFER => Self::PresentBuffer(decode_present_buffer(body)?),
            CMDID_PRESENT_BUFFER_ACK => {
                ensure_size!(ctx: "GFXREDIR_PRESENT_BUFFER_ACK_PDU", in: body, size: 8 * 2);
                Self::PresentBufferAck {
                    window_id: body.read_u64(),
                    present_id: body.read_u64(),
                }
            }
            _ => return Err(invalid_field_err!("cmdId", "unknown command")),
        };

        if !body.is_empty() {
            return Err(invalid_field_err!("length", "longer than the PDU body"));
        }
        Ok(pdu)
    }
}

fn decode_open_pool(src: &mut ReadCursor<'_>) -> DecodeResult<OpenPoolPdu> {
    ensure_size!(ctx: "GFXREDIR_OPEN_POOL_PDU", in: src, size: 8 + 8 + 4);
    let pool_id = src.read_u64();
    let pool_size = src.read_u64();
    let length: usize = cast_length!("sectionNameLength", src.read_u32())?;
    if length == 0 || length > MAX_SECTION_NAME_CHARS {
        return Err(invalid_field_err!("sectionNameLength", "outside the permitted range"));
    }
    ensure_size!(ctx: "GFXREDIR_OPEN_POOL_PDU", in: src, size: length * 2);
    let units: Vec<u16> = core::iter::repeat_with(|| src.read_u16()).take(length).collect();
    let (terminator, name) = units.split_last().expect("length is at least one");
    if *terminator != 0 || name.contains(&0) {
        return Err(invalid_field_err!(
            "sectionName",
            "must end with its only null terminator"
        ));
    }
    let section_name =
        String::from_utf16(name).map_err(|_| invalid_field_err!("sectionName", "contains invalid UTF-16"))?;
    Ok(OpenPoolPdu {
        pool_id,
        pool_size,
        section_name,
    })
}

fn decode_present_buffer(src: &mut ReadCursor<'_>) -> DecodeResult<PresentBufferPdu> {
    ensure_size!(ctx: "GFXREDIR_PRESENT_BUFFER_PDU", in: src, size: 8 * 4 + 4 * 3 + Rect32::SIZE + 4);
    let timestamp = src.read_u64();
    let present_id = src.read_u64();
    let window_id = src.read_u64();
    let buffer_id = src.read_u64();
    let orientation = src.read_u32();
    let target_width = src.read_u32();
    let target_height = src.read_u32();
    let dirty_rect = Rect32::decode(src);
    let count: usize = cast_length!("numOpaqueRects", src.read_u32())?;
    if count > MAX_OPAQUE_RECTS {
        return Err(invalid_field_err!("numOpaqueRects", "too many opaque rectangles"));
    }
    // Without opaque rectangles the PDU still carries one zero rectangle.
    ensure_size!(ctx: "GFXREDIR_PRESENT_BUFFER_PDU", in: src, size: count.max(1) * Rect32::SIZE);
    let opaque_rects = core::iter::repeat_with(|| Rect32::decode(src)).take(count).collect();
    if count == 0 {
        let _ = Rect32::decode(src);
    }
    Ok(PresentBufferPdu {
        timestamp,
        present_id,
        window_id,
        buffer_id,
        orientation,
        target_width,
        target_height,
        dirty_rect,
        opaque_rects,
    })
}
