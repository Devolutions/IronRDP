//! DirectStream graphics PDUs.
//!
//! See [`PROTOCOL.md`] for the layouts and the rules the Windows App client applies to them.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-directstream/PROTOCOL.md#dsgfx-channel

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};
use ironrdp_dvc::DvcEncode;

/// Media channel the server means when a stream create PDU names none.
pub const DEFAULT_MEDIA_CHANNEL_NAME: &[u8] = b"applicationsharing-video";

/// Size of the PDU header: a 32-bit length that counts the whole PDU and a 32-bit command identifier.
const HEADER_SIZE: usize = 4 /* PduLength */ + 4 /* CmdId */;

const STREAM_ID_SIZE: usize = 16 /* StreamId */;
const SIZE_SIZE: usize = 4 /* Cx */ + 4 /* Cy */;
const RECT_SIZE: usize = 4 /* OriginX */ + 4 /* OriginY */ + SIZE_SIZE;

const CMD_ID_CAPS_ADVERTISE: u32 = 0x0000_0001;
const CMD_ID_CAPS_CONFIRM: u32 = 0x0000_0002;
const CMD_ID_STREAM_CREATE: u32 = 0x0000_0003;
const CMD_ID_STREAM_START: u32 = 0x0000_0004;
const CMD_ID_STREAM_STOP: u32 = 0x0000_0005;
const CMD_ID_STREAM_DESTROY: u32 = 0x0000_0006;
const CMD_ID_VIRTUAL_DESKTOP_UPDATE: u32 = 0x0000_0007;
const CMD_ID_UPDATE_RECT: u32 = 0x0000_0008;

/// Length of a stream create PDU that names no media channel.
const STREAM_CREATE_FIXED_SIZE: usize = HEADER_SIZE + STREAM_ID_SIZE + 4 /* SurfaceId */ + SIZE_SIZE + RECT_SIZE;
const STREAM_GEOMETRY_SIZE: usize = HEADER_SIZE + STREAM_ID_SIZE + SIZE_SIZE + RECT_SIZE;
const STREAM_ID_PDU_SIZE: usize = HEADER_SIZE + STREAM_ID_SIZE;
const VIRTUAL_DESKTOP_UPDATE_SIZE: usize = HEADER_SIZE + RECT_SIZE;

/// Identifies a graphics stream: a GUID, kept in its wire byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId(pub [u8; 16]);

impl StreamId {
    fn decode(src: &mut ReadCursor<'_>) -> Self {
        Self(src.read_array())
    }
}

/// Width and height in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Size {
    pub cx: u32,
    pub cy: u32,
}

impl Size {
    fn decode(src: &mut ReadCursor<'_>) -> Self {
        Self {
            cx: src.read_u32(),
            cy: src.read_u32(),
        }
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) {
        dst.write_u32(self.cx);
        dst.write_u32(self.cy);
    }
}

/// A point in server desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

/// An origin and a size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub origin: Point,
    pub size: Size,
}

impl Rect {
    fn decode(src: &mut ReadCursor<'_>) -> Self {
        let origin = Point {
            x: src.read_i32(),
            y: src.read_i32(),
        };
        Self {
            origin,
            size: Size::decode(src),
        }
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) {
        dst.write_i32(self.origin.x);
        dst.write_i32(self.origin.y);
        self.size.encode(dst);
    }
}

/// A capability set: the `CAPS` signature, a version, and a length that counts the whole set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySet {
    pub version: u32,
    /// Bytes after the 12-byte set header.
    pub data: Vec<u8>,
}

impl CapabilitySet {
    const NAME: &'static str = "DSGFX_CAPSET";

    /// `"CAPS"` read as a little-endian 32-bit integer.
    pub const SIGNATURE: u32 = 0x5350_4143;

    /// Size of the set header.
    pub const HEADER_SIZE: usize = 4 /* Signature */ + 4 /* Version */ + 4 /* Length */;

    /// A set that carries no data, as Windows App advertises every version.
    pub fn empty(version: u32) -> Self {
        Self {
            version,
            data: Vec::new(),
        }
    }

    /// Decodes a capability set from the start of `src` and consumes its `Length` bytes.
    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: Self::HEADER_SIZE);
        let signature = src.read_u32();
        if signature != Self::SIGNATURE {
            return Err(invalid_field_err!(Self::NAME, "signature", "not a capability set", in: src));
        }
        let version = src.read_u32();
        let length = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
        if !(Self::HEADER_SIZE <= length && length - Self::HEADER_SIZE <= src.len()) {
            return Err(invalid_field_err!(
                Self::NAME,
                "length",
                "capability set length does not fit its data",
                in: src
            ));
        }
        Ok(Self {
            version,
            data: src.read_slice(length - Self::HEADER_SIZE).to_vec(),
        })
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_u32(Self::SIGNATURE);
        dst.write_u32(self.version);
        dst.write_u32(cast_length!(Self::NAME, "length", self.size())?);
        dst.write_slice(&self.data);
        Ok(())
    }

    fn size(&self) -> usize {
        Self::HEADER_SIZE + self.data.len()
    }
}

/// Client to server: the capability sets the client supports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsAdvertisePdu {
    pub capability_sets: Vec<CapabilitySet>,
}

impl CapsAdvertisePdu {
    /// The advertisement Windows App sends: versions 1 through 5, each without data.
    pub fn windows_app() -> Self {
        Self {
            capability_sets: (1..=5).map(CapabilitySet::empty).collect(),
        }
    }
}

/// Server to client: the capability set the server chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsConfirmPdu {
    pub capability_set: CapabilitySet,
}

/// Server to client: announces a stream and the media channel that carries its video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCreatePdu {
    pub stream_id: StreamId,
    pub surface_id: u32,
    pub size: Size,
    pub rect: Rect,
    /// The DirectStream media channel that carries the stream's video.
    ///
    /// `None` encodes no name, which means [`DEFAULT_MEDIA_CHANNEL_NAME`].
    /// A name has 1 to 255 bytes.
    pub media_channel_name: Option<Vec<u8>>,
}

impl StreamCreatePdu {
    /// The media channel name, with the default applied when the PDU names none.
    pub fn media_channel_name(&self) -> &[u8] {
        self.media_channel_name.as_deref().unwrap_or(DEFAULT_MEDIA_CHANNEL_NAME)
    }
}

/// Server to client: start presenting a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamStartPdu {
    pub stream_id: StreamId,
    pub size: Size,
    pub rect: Rect,
}

/// Server to client: a new position for a stream, applied at the next virtual desktop update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateRectPdu {
    pub stream_id: StreamId,
    pub size: Size,
    pub rect: Rect,
}

/// Server to client: the bounds of the server's virtual desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktopUpdatePdu {
    pub rect: Rect,
}

/// A DirectStream graphics PDU.
///
/// Every PDU starts with a 32-bit length that counts the whole PDU, header included, and a 32-bit command identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DsGfxPdu {
    CapsAdvertise(CapsAdvertisePdu),
    CapsConfirm(CapsConfirmPdu),
    StreamCreate(StreamCreatePdu),
    StreamStart(StreamStartPdu),
    /// Server to client: stop presenting a stream.
    StreamStop(StreamId),
    /// Server to client: forget a stream.
    StreamDestroy(StreamId),
    VirtualDesktopUpdate(VirtualDesktopUpdatePdu),
    UpdateRect(UpdateRectPdu),
}

impl DsGfxPdu {
    const NAME: &'static str = "DSGFX_PDU";

    fn cmd_id(&self) -> u32 {
        match self {
            Self::CapsAdvertise(_) => CMD_ID_CAPS_ADVERTISE,
            Self::CapsConfirm(_) => CMD_ID_CAPS_CONFIRM,
            Self::StreamCreate(_) => CMD_ID_STREAM_CREATE,
            Self::StreamStart(_) => CMD_ID_STREAM_START,
            Self::StreamStop(_) => CMD_ID_STREAM_STOP,
            Self::StreamDestroy(_) => CMD_ID_STREAM_DESTROY,
            Self::VirtualDesktopUpdate(_) => CMD_ID_VIRTUAL_DESKTOP_UPDATE,
            Self::UpdateRect(_) => CMD_ID_UPDATE_RECT,
        }
    }
}

impl Encode for DsGfxPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(cast_length!("pduLength", self.size())?);
        dst.write_u32(self.cmd_id());
        match self {
            Self::CapsAdvertise(pdu) => {
                for set in &pdu.capability_sets {
                    set.encode(dst)?;
                }
            }
            Self::CapsConfirm(pdu) => pdu.capability_set.encode(dst)?,
            Self::StreamCreate(pdu) => {
                dst.write_array(pdu.stream_id.0);
                dst.write_u32(pdu.surface_id);
                pdu.size.encode(dst);
                pdu.rect.encode(dst);
                if let Some(name) = &pdu.media_channel_name {
                    if name.is_empty() {
                        return Err(invalid_field_err!(
                            "mediaChannelName",
                            "an empty name is encoded by omitting it",
                            in: dst
                        ));
                    }
                    dst.write_u8(cast_length!("mediaChannelNameLength", name.len())?);
                    dst.write_slice(name);
                }
            }
            Self::StreamStart(StreamStartPdu { stream_id, size, rect })
            | Self::UpdateRect(UpdateRectPdu { stream_id, size, rect }) => {
                dst.write_array(stream_id.0);
                size.encode(dst);
                rect.encode(dst);
            }
            Self::StreamStop(stream_id) | Self::StreamDestroy(stream_id) => dst.write_array(stream_id.0),
            Self::VirtualDesktopUpdate(pdu) => pdu.rect.encode(dst),
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        match self {
            Self::CapsAdvertise(pdu) => {
                HEADER_SIZE + pdu.capability_sets.iter().map(CapabilitySet::size).sum::<usize>()
            }
            Self::CapsConfirm(pdu) => HEADER_SIZE + pdu.capability_set.size(),
            Self::StreamCreate(pdu) => {
                STREAM_CREATE_FIXED_SIZE
                    + pdu
                        .media_channel_name
                        .as_ref()
                        .map_or(0, |name| 1 /* MediaChannelNameLength */ + name.len())
            }
            Self::StreamStart(_) | Self::UpdateRect(_) => STREAM_GEOMETRY_SIZE,
            Self::StreamStop(_) | Self::StreamDestroy(_) => STREAM_ID_PDU_SIZE,
            Self::VirtualDesktopUpdate(_) => VIRTUAL_DESKTOP_UPDATE_SIZE,
        }
    }
}

impl<'de> Decode<'de> for DsGfxPdu {
    /// Decodes one PDU and consumes exactly `pduLength` bytes.
    ///
    /// Like Windows App, the decoder checks each command against a minimum `pduLength` and ignores bytes past the fields it knows.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: HEADER_SIZE);
        let pdu_length = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
        let cmd_id = src.read_u32();

        let pdu = match cmd_id {
            CMD_ID_CAPS_ADVERTISE => {
                let mut body = body(src, pdu_length, HEADER_SIZE)?;
                let mut capability_sets = Vec::new();
                while !body.is_empty() {
                    capability_sets.push(CapabilitySet::decode(&mut body)?);
                }
                Self::CapsAdvertise(CapsAdvertisePdu { capability_sets })
            }
            CMD_ID_CAPS_CONFIRM => {
                let mut body = body(src, pdu_length, HEADER_SIZE + CapabilitySet::HEADER_SIZE)?;
                Self::CapsConfirm(CapsConfirmPdu {
                    capability_set: CapabilitySet::decode(&mut body)?,
                })
            }
            CMD_ID_STREAM_CREATE => {
                let mut body = body(src, pdu_length, STREAM_CREATE_FIXED_SIZE)?;
                let stream_id = StreamId::decode(&mut body);
                let surface_id = body.read_u32();
                let size = Size::decode(&mut body);
                let rect = Rect::decode(&mut body);
                // A zero name length, or no length byte at all, selects the default media channel.
                let name_length = if body.is_empty() {
                    0
                } else {
                    usize::from(body.read_u8())
                };
                let media_channel_name = if name_length == 0 {
                    None
                } else {
                    ensure_size!(ctx: "STREAM_CREATE", in: body, size: name_length);
                    Some(body.read_slice(name_length).to_vec())
                };
                Self::StreamCreate(StreamCreatePdu {
                    stream_id,
                    surface_id,
                    size,
                    rect,
                    media_channel_name,
                })
            }
            CMD_ID_STREAM_START => {
                let mut body = body(src, pdu_length, STREAM_GEOMETRY_SIZE)?;
                Self::StreamStart(StreamStartPdu {
                    stream_id: StreamId::decode(&mut body),
                    size: Size::decode(&mut body),
                    rect: Rect::decode(&mut body),
                })
            }
            CMD_ID_UPDATE_RECT => {
                let mut body = body(src, pdu_length, STREAM_GEOMETRY_SIZE)?;
                Self::UpdateRect(UpdateRectPdu {
                    stream_id: StreamId::decode(&mut body),
                    size: Size::decode(&mut body),
                    rect: Rect::decode(&mut body),
                })
            }
            CMD_ID_STREAM_STOP => Self::StreamStop(StreamId::decode(&mut body(src, pdu_length, STREAM_ID_PDU_SIZE)?)),
            CMD_ID_STREAM_DESTROY => {
                Self::StreamDestroy(StreamId::decode(&mut body(src, pdu_length, STREAM_ID_PDU_SIZE)?))
            }
            CMD_ID_VIRTUAL_DESKTOP_UPDATE => Self::VirtualDesktopUpdate(VirtualDesktopUpdatePdu {
                rect: Rect::decode(&mut body(src, pdu_length, VIRTUAL_DESKTOP_UPDATE_SIZE)?),
            }),
            _ => return Err(invalid_field_err!(Self::NAME, "cmdId", "unknown DsGfx command", in: src)),
        };
        return Ok(pdu);

        /// Checks `pduLength` against the command's minimum and the bytes available, and returns the bytes after the header.
        fn body<'de>(src: &mut ReadCursor<'de>, pdu_length: usize, min_length: usize) -> DecodeResult<ReadCursor<'de>> {
            if !(min_length <= pdu_length && pdu_length - HEADER_SIZE <= src.len()) {
                return Err(invalid_field_err!(
                    DsGfxPdu::NAME,
                    "pduLength",
                    "PDU length does not fit the command or its payload",
                    in: src
                ));
            }
            Ok(ReadCursor::new(src.read_slice(pdu_length - HEADER_SIZE)))
        }
    }
}

impl DvcEncode for DsGfxPdu {}
