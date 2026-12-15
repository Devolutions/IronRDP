//! Video Redirection Virtual Channel Extension messages defined by [MS-RDPEV].
//!
//! Every message starts with the [2.2.1] shared message header.
//! Requests carry a function ID; responses carry only the interface and message IDs of the request they answer, so a
//! response is decoded with the type the request implies.
//!
//! [MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
//! [2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/

use core::fmt;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};
use ironrdp_dvc::DvcEncode;

/// Size of the header of a request: interface ID, message ID, and function ID.
pub const REQUEST_HEADER_SIZE: usize = 4 /* InterfaceId */ + 4 /* MessageId */ + 4 /* FunctionId */;
/// Size of the header of a response, which has no function ID.
pub const RESPONSE_HEADER_SIZE: usize = 4 /* InterfaceId */ + 4 /* MessageId */;

const GUID_SIZE: usize = 16;
const INTERFACE_VALUE_MASK: u32 = 0x3FFF_FFFF;
const MASK_BITS: u32 = 0xC000_0000;

/// The server data interface, the default interface of the channel ([2.2.5]).
///
/// [2.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
pub const SERVER_DATA_INTERFACE: u32 = 0x0000_0000;
/// The client notifications interface ([2.2.4]).
///
/// [2.2.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
pub const CLIENT_NOTIFICATIONS_INTERFACE: u32 = 0x0000_0001;
/// The interface manipulation exchange capabilities interface ([2.2.3]).
///
/// [2.2.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
pub const CAPABILITIES_NEGOTIATOR_INTERFACE: u32 = 0x0000_0002;

const RIMCALL_RELEASE: u32 = 0x0000_0001;
const RIMCALL_QUERYINTERFACE: u32 = 0x0000_0002;
const RIM_EXCHANGE_CAPABILITY_REQUEST: u32 = 0x0000_0100;

const PLAYBACK_ACK: u32 = 0x0000_0100;
const CLIENT_EVENT_NOTIFICATION: u32 = 0x0000_0101;

const EXCHANGE_CAPABILITIES_REQ: u32 = 0x0000_0100;
const SET_CHANNEL_PARAMS: u32 = 0x0000_0101;
const ADD_STREAM: u32 = 0x0000_0102;
const ON_SAMPLE: u32 = 0x0000_0103;
const SET_VIDEO_WINDOW: u32 = 0x0000_0104;
const ON_NEW_PRESENTATION: u32 = 0x0000_0105;
const SHUTDOWN_PRESENTATION_REQ: u32 = 0x0000_0106;
const SET_TOPOLOGY_REQ: u32 = 0x0000_0107;
const CHECK_FORMAT_SUPPORT_REQ: u32 = 0x0000_0108;
const ON_PLAYBACK_STARTED: u32 = 0x0000_0109;
const ON_PLAYBACK_PAUSED: u32 = 0x0000_010A;
const ON_PLAYBACK_STOPPED: u32 = 0x0000_010B;
const ON_PLAYBACK_RESTARTED: u32 = 0x0000_010C;
const ON_PLAYBACK_RATE_CHANGED: u32 = 0x0000_010D;
const ON_FLUSH: u32 = 0x0000_010E;
const ON_STREAM_VOLUME: u32 = 0x0000_010F;
const ON_CHANNEL_VOLUME: u32 = 0x0000_0110;
const ON_END_OF_STREAM: u32 = 0x0000_0111;
const SET_ALLOCATOR: u32 = 0x0000_0112;
const NOTIFY_PREROLL: u32 = 0x0000_0113;
const UPDATE_GEOMETRY_INFO: u32 = 0x0000_0114;
const REMOVE_STREAM: u32 = 0x0000_0115;
const SET_SOURCE_VIDEO_RECT: u32 = 0x0000_0116;

/// `RIM_CAPABILITY_VERSION_01`, the only interface manipulation capability ([2.2.3.1]).
///
/// [2.2.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
pub const RIM_CAPABILITY_VERSION_01: u32 = 0x0000_0001;

/// `S_OK`.
pub const S_OK: u32 = 0x0000_0000;
/// `E_FAIL`.
pub const E_FAIL: u32 = 0x8000_4005;
/// `E_INVALIDARG`.
pub const E_INVALIDARG: u32 = 0x8007_0057;

/// A GUID in its [MS-DTYP] 2.3.4.2 wire layout: `Data1`, `Data2`, and `Data3` little-endian, then `Data4`.
///
/// [MS-DTYP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-dtyp/
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Guid(pub [u8; GUID_SIZE]);

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u16::from_le_bytes([b[4], b[5]]),
            u16::from_le_bytes([b[6], b[7]]),
            b[8],
            b[9],
            b[10],
            b[11],
            b[12],
            b[13],
            b[14],
            b[15]
        )
    }
}

/// The **Mask** bits of the shared message header **InterfaceId** field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mask {
    /// `STREAM_ID_NONE`: interface manipulation capabilities exchange.
    None,
    /// `STREAM_ID_PROXY`: a request.
    Proxy,
    /// `STREAM_ID_STUB`: a response.
    Stub,
}

impl Mask {
    fn bits(self) -> u32 {
        match self {
            Self::None => 0x0000_0000,
            Self::Proxy => 0x4000_0000,
            Self::Stub => 0x8000_0000,
        }
    }

    fn from_bits(bits: u32) -> Option<Self> {
        match bits {
            0x0000_0000 => Some(Self::None),
            0x4000_0000 => Some(Self::Proxy),
            0x8000_0000 => Some(Self::Stub),
            _ => None,
        }
    }
}

/// Platform cookie values from [2.2.9] TSMM_PLATFORM_COOKIE Constants.
///
/// [2.2.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlatformCookie(pub u32);

impl PlatformCookie {
    pub const UNDEFINED: Self = Self(0);
    pub const MF: Self = Self(1);
    pub const DSHOW: Self = Self(2);
}

/// Platform capability flags from [2.2.10] MMREDIR_CAPABILITY_PLATFORM Constants.
///
/// [2.2.10]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlatformCapability(pub u32);

impl PlatformCapability {
    pub const MF: Self = Self(0x0000_0001);
    pub const DSHOW: Self = Self(0x0000_0002);
    pub const OTHER: Self = Self(0x0000_0004);

    /// Returns whether every flag of `other` is set.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl core::ops::BitOr for PlatformCapability {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Audio support values from [2.2.15] MMREDIR_CAPABILITY_AUDIOSUPPORT Constants.
///
/// [2.2.15]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioSupport(pub u32);

impl AudioSupport {
    pub const SUPPORTED: Self = Self(0x0000_0001);
    pub const NO_DEVICE: Self = Self(0x0000_0002);
}

/// Event IDs from [2.2.14] TSMM_CLIENT_EVENT Constants.
///
/// [2.2.14]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientEventId(pub u32);

impl ClientEventId {
    pub const END_OF_STREAM: Self = Self(0x0064);
    pub const STOP_COMPLETED: Self = Self(0x00C8);
    pub const START_COMPLETED: Self = Self(0x00C9);
    pub const MONITOR_CHANGED: Self = Self(0x012C);
}

/// Video window state flags from [2.2.12] TS_WNDFLAG Flags.
///
/// [2.2.12]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowFlags(pub u32);

impl WindowFlags {
    pub const NEW: Self = Self(0x0000_0001);
    pub const DELETED: Self = Self(0x0000_0002);
    pub const VISRGN: Self = Self(0x0000_1000);

    /// Returns whether every flag of `other` is set.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// The **SampleExtensions** bits of [2.2.8] TS_MM_DATA_SAMPLE.
///
/// [2.2.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SampleExtensions(pub u32);

impl SampleExtensions {
    pub const CLEANPOINT: Self = Self(1 << 0);
    pub const DISCONTINUITY: Self = Self(1 << 1);
    pub const INTERLACED: Self = Self(1 << 2);
    pub const BOTTOMFIELDFIRST: Self = Self(1 << 3);
    pub const REPEATFIELDFIRST: Self = Self(1 << 4);
    pub const SINGLEFIELD: Self = Self(1 << 5);
    pub const DERIVEDFROMTOPFIELD: Self = Self(1 << 6);
    pub const HAS_NO_TIMESTAMPS: Self = Self(1 << 7);
    pub const RELATIVE_TIMESTAMPS: Self = Self(1 << 8);
    pub const ABSOLUTE_TIMESTAMPS: Self = Self(1 << 9);

    /// Returns whether every flag of `other` is set.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// The **CapabilityType** values of [2.2.6] TSMM_CAPABILITIES.
///
/// [2.2.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CapabilityType(pub u32);

impl CapabilityType {
    /// Protocol version.
    pub const VERSION: Self = Self(0x0000_0001);
    /// Supported platforms, a union of [`PlatformCapability`] flags.
    pub const PLATFORM: Self = Self(0x0000_0002);
    /// Audio support, an [`AudioSupport`] value.
    pub const AUDIO_SUPPORT: Self = Self(0x0000_0003);
    /// One-way network latency in milliseconds.
    pub const LATENCY: Self = Self(0x0000_0004);
}

/// The [2.2.6] TSMM_CAPABILITIES structure.
///
/// [2.2.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsmmCapability {
    pub capability_type: CapabilityType,
    /// The **pCapabilityData** bytes, whose layout depends on the type.
    pub data: Vec<u8>,
}

impl TsmmCapability {
    const NAME: &'static str = "TSMM_CAPABILITIES";
    const FIXED_PART_SIZE: usize = 4 /* CapabilityType */ + 4 /* cbCapabilityLength */;

    /// Creates a capability whose data is one 32-bit value, as every defined capability is.
    pub fn new_u32(capability_type: CapabilityType, value: u32) -> Self {
        Self {
            capability_type,
            data: value.to_le_bytes().to_vec(),
        }
    }

    /// Returns the data as a 32-bit value when it is exactly four bytes long.
    pub fn u32_value(&self) -> Option<u32> {
        let bytes: [u8; 4] = self.data.as_slice().try_into().ok()?;
        Some(u32::from_le_bytes(bytes))
    }
}

impl Encode for TsmmCapability {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.capability_type.0);
        dst.write_u32(cast_length!("cbCapabilityLength", self.data.len())?);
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

impl<'de> Decode<'de> for TsmmCapability {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: Self::FIXED_PART_SIZE);
        let capability_type = CapabilityType(src.read_u32());
        let length = read_length(src)?;
        ensure_size!(ctx: Self::NAME, in: src, size: length);
        Ok(Self {
            capability_type,
            data: src.read_slice(length).to_vec(),
        })
    }
}

/// The [2.2.7] TS_AM_MEDIA_TYPE structure.
///
/// The fields come from the server's playback platform and are passed through unchanged.
///
/// [2.2.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsAmMediaType {
    pub major_type: Guid,
    pub sub_type: Guid,
    pub fixed_size_samples: u32,
    pub temporal_compression: u32,
    pub sample_size: u32,
    pub format_type: Guid,
    /// The **pbFormat** block, whose structure **FormatType** names.
    pub format: Vec<u8>,
}

impl TsAmMediaType {
    const NAME: &'static str = "TS_AM_MEDIA_TYPE";
    const FIXED_PART_SIZE: usize = GUID_SIZE /* MajorType */
        + GUID_SIZE /* SubType */
        + 4 /* bFixedSizeSamples */
        + 4 /* bTemporalCompression */
        + 4 /* SampleSize */
        + GUID_SIZE /* FormatType */
        + 4 /* cbFormat */;
}

impl Encode for TsAmMediaType {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_array(self.major_type.0);
        dst.write_array(self.sub_type.0);
        dst.write_u32(self.fixed_size_samples);
        dst.write_u32(self.temporal_compression);
        dst.write_u32(self.sample_size);
        dst.write_array(self.format_type.0);
        dst.write_u32(cast_length!("cbFormat", self.format.len())?);
        dst.write_slice(&self.format);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.format.len()
    }
}

impl<'de> Decode<'de> for TsAmMediaType {
    /// Decodes the structure from the start of `src`, leaving any bytes after **pbFormat**.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: Self::FIXED_PART_SIZE);
        let major_type = Guid(src.read_array());
        let sub_type = Guid(src.read_array());
        let fixed_size_samples = src.read_u32();
        let temporal_compression = src.read_u32();
        let sample_size = src.read_u32();
        let format_type = Guid(src.read_array());
        let format_len = read_length(src)?;
        ensure_size!(ctx: Self::NAME, in: src, size: format_len);
        Ok(Self {
            major_type,
            sub_type,
            fixed_size_samples,
            temporal_compression,
            sample_size,
            format_type,
            format: src.read_slice(format_len).to_vec(),
        })
    }
}

/// The [2.2.8] TS_MM_DATA_SAMPLE structure.
///
/// [2.2.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsMmDataSample {
    /// Start time in 100-ns units.
    pub start_time: i64,
    /// End time in 100-ns units.
    pub end_time: i64,
    /// Duration in server-chosen units, echoed in the playback acknowledgment.
    pub throttle_duration: u64,
    /// Reserved; ignored on receipt.
    pub sample_flags: u32,
    pub sample_extensions: SampleExtensions,
    pub data: Vec<u8>,
}

impl TsMmDataSample {
    const NAME: &'static str = "TS_MM_DATA_SAMPLE";
    const FIXED_PART_SIZE: usize = 8 /* SampleStartTime */
        + 8 /* SampleEndTime */
        + 8 /* ThrottleDuration */
        + 4 /* SampleFlags */
        + 4 /* SampleExtensions */
        + 4 /* cbData */;
}

impl Encode for TsMmDataSample {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_i64(self.start_time);
        dst.write_i64(self.end_time);
        dst.write_u64(self.throttle_duration);
        dst.write_u32(self.sample_flags);
        dst.write_u32(self.sample_extensions.0);
        dst.write_u32(cast_length!("cbData", self.data.len())?);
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

impl<'de> Decode<'de> for TsMmDataSample {
    /// Decodes the structure from the start of `src`, leaving any bytes after **pData**.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: Self::FIXED_PART_SIZE);
        let start_time = src.read_i64();
        let end_time = src.read_i64();
        let throttle_duration = src.read_u64();
        let sample_flags = src.read_u32();
        let sample_extensions = SampleExtensions(src.read_u32());
        let data_len = read_length(src)?;
        ensure_size!(ctx: Self::NAME, in: src, size: data_len);
        Ok(Self {
            start_time,
            end_time,
            throttle_duration,
            sample_flags,
            sample_extensions,
            data: src.read_slice(data_len).to_vec(),
        })
    }
}

/// The [2.2.11] GEOMETRY_INFO structure.
///
/// [2.2.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeometryInfo {
    /// Server window handle of the video window.
    pub video_window_id: u64,
    pub video_window_state: WindowFlags,
    pub width: u32,
    pub height: u32,
    /// Left of the window, in screen coordinates.
    pub left: u32,
    /// Top of the window, in screen coordinates.
    pub top: u32,
    /// Reserved; ignored on receipt.
    pub reserved: u64,
    /// Left of the window's client area, in screen coordinates.
    pub client_left: u32,
    /// Top of the window's client area, in screen coordinates.
    pub client_top: u32,
    /// The optional trailing **Padding** field, present when **numGeometryInfo** is 48.
    pub padding: Option<u32>,
}

impl GeometryInfo {
    const NAME: &'static str = "GEOMETRY_INFO";
    const SIZE_WITHOUT_PADDING: usize = 8 /* VideoWindowId */
        + 4 /* VideoWindowState */
        + 4 /* Width */
        + 4 /* Height */
        + 4 /* Left */
        + 4 /* Top */
        + 8 /* Reserved */
        + 4 /* ClientLeft */
        + 4 /* ClientTop */;
    const SIZE_WITH_PADDING: usize = Self::SIZE_WITHOUT_PADDING + 4 /* Padding */;

    /// Decodes the structure from a **pGeoInfo** field of `size` bytes.
    fn decode_sized(src: &mut ReadCursor<'_>, size: usize) -> DecodeResult<Self> {
        if !(size == Self::SIZE_WITHOUT_PADDING || size == Self::SIZE_WITH_PADDING) {
            return Err(invalid_field_err!(
                Self::NAME,
                "numGeometryInfo",
                "geometry information is neither 44 nor 48 bytes",
                in: src
            ));
        }
        ensure_size!(ctx: Self::NAME, in: src, size: size);
        Ok(Self {
            video_window_id: src.read_u64(),
            video_window_state: WindowFlags(src.read_u32()),
            width: src.read_u32(),
            height: src.read_u32(),
            left: src.read_u32(),
            top: src.read_u32(),
            reserved: src.read_u64(),
            client_left: src.read_u32(),
            client_top: src.read_u32(),
            padding: (size == Self::SIZE_WITH_PADDING).then(|| src.read_u32()),
        })
    }
}

impl Encode for GeometryInfo {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u64(self.video_window_id);
        dst.write_u32(self.video_window_state.0);
        dst.write_u32(self.width);
        dst.write_u32(self.height);
        dst.write_u32(self.left);
        dst.write_u32(self.top);
        dst.write_u64(self.reserved);
        dst.write_u32(self.client_left);
        dst.write_u32(self.client_top);
        if let Some(padding) = self.padding {
            dst.write_u32(padding);
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        if self.padding.is_some() {
            Self::SIZE_WITH_PADDING
        } else {
            Self::SIZE_WITHOUT_PADDING
        }
    }
}

/// The [2.2.13] TS_RECT structure.
///
/// [2.2.13]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TsRect {
    pub top: u32,
    pub left: u32,
    pub bottom: u32,
    pub right: u32,
}

impl TsRect {
    const SIZE: usize = 4 /* Top */ + 4 /* Left */ + 4 /* Bottom */ + 4 /* Right */;
}

/// A rectangle in normalized coordinates, where `(0.0, 0.0)` and `(1.0, 1.0)` are the corners of the video.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl NormalizedRect {
    /// The whole video, which applies until the server sends a source rectangle ([3.3.5.3.2.10]).
    ///
    /// [3.3.5.3.2.10]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
    pub const FULL: Self = Self {
        left: 0.0,
        top: 0.0,
        right: 1.0,
        bottom: 1.0,
    };
}

/// A message of the [2.2.5] server data interface, sent by the server.
///
/// [2.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
#[derive(Debug, Clone, PartialEq)]
pub enum ServerDataMessage {
    /// [2.2.5.1.1] SET_CHANNEL_PARAMS: binds the channel to a presentation and stream; stream 0 is the control channel.
    SetChannelParams { presentation_id: Guid, stream_id: u32 },
    /// [2.2.5.1.2] EXCHANGE_CAPABILITIES_REQ.
    ExchangeCapabilitiesRequest { capabilities: Vec<TsmmCapability> },
    /// [2.2.5.2.1] NEW_PRESENTATION.
    NewPresentation {
        presentation_id: Guid,
        platform_cookie: PlatformCookie,
    },
    /// [2.2.5.2.2] CHECK_FORMAT_SUPPORT_REQ.
    CheckFormatSupportRequest {
        platform_cookie: PlatformCookie,
        /// 1 when the client must not try the alternative platform.
        no_rollover_flags: u32,
        media_type: TsAmMediaType,
    },
    /// [2.2.5.2.4] ADD_STREAM.
    AddStream {
        presentation_id: Guid,
        stream_id: u32,
        media_type: TsAmMediaType,
    },
    /// [2.2.5.2.5] SET_TOPOLOGY_REQ.
    SetTopologyRequest { presentation_id: Guid },
    /// [2.2.5.2.7] REMOVE_STREAM.
    RemoveStream { presentation_id: Guid, stream_id: u32 },
    /// [2.2.5.2.8] SHUTDOWN_PRESENTATION_REQ.
    ShutdownPresentationRequest { presentation_id: Guid },
    /// [2.2.5.2.10] SET_SOURCE_VIDEO_RECTANGLE.
    SetSourceVideoRect {
        presentation_id: Guid,
        rect: NormalizedRect,
    },
    /// [2.2.5.3.1] ON_PLAYBACK_STARTED.
    OnPlaybackStarted {
        presentation_id: Guid,
        playback_start_offset: u64,
        /// 1 when the start follows a seek.
        is_seek: u32,
    },
    /// [2.2.5.3.2] ON_PLAYBACK_PAUSED.
    OnPlaybackPaused { presentation_id: Guid },
    /// [2.2.5.3.3] ON_PLAYBACK_RESTARTED.
    OnPlaybackRestarted { presentation_id: Guid },
    /// [2.2.5.3.4] ON_PLAYBACK_STOPPED.
    OnPlaybackStopped { presentation_id: Guid },
    /// [2.2.5.3.5] ON_PLAYBACK_RATE_CHANGED.
    OnPlaybackRateChanged { presentation_id: Guid, new_rate: f32 },
    /// [2.2.5.4.1] SET_ALLOCATOR.
    SetAllocator {
        presentation_id: Guid,
        stream_id: u32,
        buffers: u32,
        buffer_size: u32,
        align: u32,
        prefix: u32,
    },
    /// [2.2.5.4.2] NOTIFY_PREROLL.
    NotifyPreroll { presentation_id: Guid, stream_id: u32 },
    /// [2.2.5.4.3] ON_SAMPLE.
    OnSample {
        presentation_id: Guid,
        stream_id: u32,
        sample: TsMmDataSample,
    },
    /// [2.2.5.4.4] ON_FLUSH.
    OnFlush { presentation_id: Guid, stream_id: u32 },
    /// [2.2.5.4.5] ON_END_OF_STREAM.
    OnEndOfStream { presentation_id: Guid, stream_id: u32 },
    /// [2.2.5.5.1] SET_VIDEO_WINDOW.
    SetVideoWindow {
        presentation_id: Guid,
        video_window_id: u64,
        hwnd_parent: u64,
    },
    /// [2.2.5.5.2] UPDATE_GEOMETRY_INFO.
    UpdateGeometryInfo {
        presentation_id: Guid,
        geometry: GeometryInfo,
        /// Parts of the visible region, in client coordinates.
        visible_rects: Vec<TsRect>,
    },
    /// [2.2.5.6.1] ON_STREAM_VOLUME.
    OnStreamVolume {
        presentation_id: Guid,
        new_volume: u32,
        /// 1 when muted.
        muted: u32,
    },
    /// [2.2.5.6.2] ON_CHANNEL_VOLUME.
    OnChannelVolume {
        presentation_id: Guid,
        channel_volume: u32,
        changed_channel: u32,
    },
}

impl ServerDataMessage {
    fn function_id(&self) -> u32 {
        match self {
            Self::SetChannelParams { .. } => SET_CHANNEL_PARAMS,
            Self::ExchangeCapabilitiesRequest { .. } => EXCHANGE_CAPABILITIES_REQ,
            Self::NewPresentation { .. } => ON_NEW_PRESENTATION,
            Self::CheckFormatSupportRequest { .. } => CHECK_FORMAT_SUPPORT_REQ,
            Self::AddStream { .. } => ADD_STREAM,
            Self::SetTopologyRequest { .. } => SET_TOPOLOGY_REQ,
            Self::RemoveStream { .. } => REMOVE_STREAM,
            Self::ShutdownPresentationRequest { .. } => SHUTDOWN_PRESENTATION_REQ,
            Self::SetSourceVideoRect { .. } => SET_SOURCE_VIDEO_RECT,
            Self::OnPlaybackStarted { .. } => ON_PLAYBACK_STARTED,
            Self::OnPlaybackPaused { .. } => ON_PLAYBACK_PAUSED,
            Self::OnPlaybackRestarted { .. } => ON_PLAYBACK_RESTARTED,
            Self::OnPlaybackStopped { .. } => ON_PLAYBACK_STOPPED,
            Self::OnPlaybackRateChanged { .. } => ON_PLAYBACK_RATE_CHANGED,
            Self::SetAllocator { .. } => SET_ALLOCATOR,
            Self::NotifyPreroll { .. } => NOTIFY_PREROLL,
            Self::OnSample { .. } => ON_SAMPLE,
            Self::OnFlush { .. } => ON_FLUSH,
            Self::OnEndOfStream { .. } => ON_END_OF_STREAM,
            Self::SetVideoWindow { .. } => SET_VIDEO_WINDOW,
            Self::UpdateGeometryInfo { .. } => UPDATE_GEOMETRY_INFO,
            Self::OnStreamVolume { .. } => ON_STREAM_VOLUME,
            Self::OnChannelVolume { .. } => ON_CHANNEL_VOLUME,
        }
    }

    /// Returns the presentation the message applies to, if it names one.
    pub fn presentation_id(&self) -> Option<Guid> {
        match self {
            Self::ExchangeCapabilitiesRequest { .. } | Self::CheckFormatSupportRequest { .. } => None,
            Self::SetChannelParams { presentation_id, .. }
            | Self::NewPresentation { presentation_id, .. }
            | Self::AddStream { presentation_id, .. }
            | Self::SetTopologyRequest { presentation_id }
            | Self::RemoveStream { presentation_id, .. }
            | Self::ShutdownPresentationRequest { presentation_id }
            | Self::SetSourceVideoRect { presentation_id, .. }
            | Self::OnPlaybackStarted { presentation_id, .. }
            | Self::OnPlaybackPaused { presentation_id }
            | Self::OnPlaybackRestarted { presentation_id }
            | Self::OnPlaybackStopped { presentation_id }
            | Self::OnPlaybackRateChanged { presentation_id, .. }
            | Self::SetAllocator { presentation_id, .. }
            | Self::NotifyPreroll { presentation_id, .. }
            | Self::OnSample { presentation_id, .. }
            | Self::OnFlush { presentation_id, .. }
            | Self::OnEndOfStream { presentation_id, .. }
            | Self::SetVideoWindow { presentation_id, .. }
            | Self::UpdateGeometryInfo { presentation_id, .. }
            | Self::OnStreamVolume { presentation_id, .. }
            | Self::OnChannelVolume { presentation_id, .. } => Some(*presentation_id),
        }
    }

    fn body_size(&self) -> usize {
        match self {
            Self::SetChannelParams { .. }
            | Self::RemoveStream { .. }
            | Self::NotifyPreroll { .. }
            | Self::OnFlush { .. }
            | Self::OnEndOfStream { .. } => {
                GUID_SIZE + 4 /* StreamId */
            }
            Self::ExchangeCapabilitiesRequest { capabilities } => {
                4 /* numHostCapabilities */ + capabilities.iter().map(Encode::size).sum::<usize>()
            }
            Self::NewPresentation { .. } => {
                GUID_SIZE + 4 /* PlatformCookie */
            }
            Self::CheckFormatSupportRequest { media_type, .. } => {
                4 /* PlatformCookie */ + 4 /* NoRolloverFlags */ + 4 /* numMediaType */ + media_type.size()
            }
            Self::AddStream { media_type, .. } => {
                GUID_SIZE + 4 /* StreamId */ + 4 /* numMediaType */ + media_type.size()
            }
            Self::SetTopologyRequest { .. }
            | Self::ShutdownPresentationRequest { .. }
            | Self::OnPlaybackPaused { .. }
            | Self::OnPlaybackRestarted { .. }
            | Self::OnPlaybackStopped { .. } => GUID_SIZE,
            Self::SetSourceVideoRect { .. } => {
                GUID_SIZE + 4 /* Left */ + 4 /* Top */ + 4 /* Right */ + 4 /* Bottom */
            }
            Self::OnPlaybackStarted { .. } => {
                GUID_SIZE + 8 /* PlaybackStartOffset */ + 4 /* IsSeek */
            }
            Self::OnPlaybackRateChanged { .. } => {
                GUID_SIZE + 4 /* NewRate */
            }
            Self::SetAllocator { .. } => {
                GUID_SIZE + 4 /* StreamId */ + 4 /* cBuffers */ + 4 /* cbBuffer */ + 4 /* cbAlign */ + 4 /* cbPrefix */
            }
            Self::OnSample { sample, .. } => GUID_SIZE + 4 /* StreamId */ + 4 /* numSample */ + sample.size(),
            Self::SetVideoWindow { .. } => {
                GUID_SIZE + 8 /* VideoWindowId */ + 8 /* HwndParent */
            }
            Self::UpdateGeometryInfo {
                geometry,
                visible_rects,
                ..
            } => {
                GUID_SIZE
                    + 4 /* numGeometryInfo */
                    + geometry.size()
                    + 4 /* cbVisibleRect */
                    + TsRect::SIZE * visible_rects.len()
            }
            Self::OnStreamVolume { .. } => {
                GUID_SIZE + 4 /* NewVolume */ + 4 /* bMuted */
            }
            Self::OnChannelVolume { .. } => {
                GUID_SIZE + 4 /* ChannelVolume */ + 4 /* ChangedChannel */
            }
        }
    }

    fn encode_body(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        if let Some(presentation_id) = self.presentation_id() {
            dst.write_array(presentation_id.0);
        }
        match self {
            Self::SetChannelParams { stream_id, .. }
            | Self::RemoveStream { stream_id, .. }
            | Self::NotifyPreroll { stream_id, .. }
            | Self::OnFlush { stream_id, .. }
            | Self::OnEndOfStream { stream_id, .. } => dst.write_u32(*stream_id),
            Self::ExchangeCapabilitiesRequest { capabilities } => {
                dst.write_u32(cast_length!("numHostCapabilities", capabilities.len())?);
                for capability in capabilities {
                    capability.encode(dst)?;
                }
            }
            Self::NewPresentation { platform_cookie, .. } => dst.write_u32(platform_cookie.0),
            Self::CheckFormatSupportRequest {
                platform_cookie,
                no_rollover_flags,
                media_type,
            } => {
                dst.write_u32(platform_cookie.0);
                dst.write_u32(*no_rollover_flags);
                dst.write_u32(cast_length!("numMediaType", media_type.size())?);
                media_type.encode(dst)?;
            }
            Self::AddStream {
                stream_id, media_type, ..
            } => {
                dst.write_u32(*stream_id);
                dst.write_u32(cast_length!("numMediaType", media_type.size())?);
                media_type.encode(dst)?;
            }
            Self::SetTopologyRequest { .. }
            | Self::ShutdownPresentationRequest { .. }
            | Self::OnPlaybackPaused { .. }
            | Self::OnPlaybackRestarted { .. }
            | Self::OnPlaybackStopped { .. } => {}
            Self::SetSourceVideoRect { rect, .. } => {
                dst.write_u32(rect.left.to_bits());
                dst.write_u32(rect.top.to_bits());
                dst.write_u32(rect.right.to_bits());
                dst.write_u32(rect.bottom.to_bits());
            }
            Self::OnPlaybackStarted {
                playback_start_offset,
                is_seek,
                ..
            } => {
                dst.write_u64(*playback_start_offset);
                dst.write_u32(*is_seek);
            }
            Self::OnPlaybackRateChanged { new_rate, .. } => dst.write_u32(new_rate.to_bits()),
            Self::SetAllocator {
                stream_id,
                buffers,
                buffer_size,
                align,
                prefix,
                ..
            } => {
                dst.write_u32(*stream_id);
                dst.write_u32(*buffers);
                dst.write_u32(*buffer_size);
                dst.write_u32(*align);
                dst.write_u32(*prefix);
            }
            Self::OnSample { stream_id, sample, .. } => {
                dst.write_u32(*stream_id);
                dst.write_u32(cast_length!("numSample", sample.size())?);
                sample.encode(dst)?;
            }
            Self::SetVideoWindow {
                video_window_id,
                hwnd_parent,
                ..
            } => {
                dst.write_u64(*video_window_id);
                dst.write_u64(*hwnd_parent);
            }
            Self::UpdateGeometryInfo {
                geometry,
                visible_rects,
                ..
            } => {
                dst.write_u32(cast_length!("numGeometryInfo", geometry.size())?);
                geometry.encode(dst)?;
                dst.write_u32(cast_length!("cbVisibleRect", TsRect::SIZE * visible_rects.len())?);
                for rect in visible_rects {
                    dst.write_u32(rect.top);
                    dst.write_u32(rect.left);
                    dst.write_u32(rect.bottom);
                    dst.write_u32(rect.right);
                }
            }
            Self::OnStreamVolume { new_volume, muted, .. } => {
                dst.write_u32(*new_volume);
                dst.write_u32(*muted);
            }
            Self::OnChannelVolume {
                channel_volume,
                changed_channel,
                ..
            } => {
                dst.write_u32(*channel_volume);
                dst.write_u32(*changed_channel);
            }
        }
        Ok(())
    }

    /// Decodes the payload of the server data function `function_id`, or returns `None` for an unknown function.
    fn decode_body(function_id: u32, src: &mut ReadCursor<'_>) -> Option<DecodeResult<Self>> {
        const NAME: &str = "ServerDataMessage";

        let decode = || -> DecodeResult<Self> {
            match function_id {
                EXCHANGE_CAPABILITIES_REQ => {
                    ensure_size!(ctx: NAME, in: src, size: 4 /* numHostCapabilities */);
                    let count = src.read_u32();
                    // Each capability takes at least its 8-byte header, which bounds the allocation by the payload.
                    let capacity = usize::try_from(count).unwrap_or(usize::MAX).min(src.len() / 8);
                    let mut capabilities = Vec::with_capacity(capacity);
                    for _ in 0..count {
                        capabilities.push(TsmmCapability::decode(src)?);
                    }
                    return Ok(Self::ExchangeCapabilitiesRequest { capabilities });
                }
                CHECK_FORMAT_SUPPORT_REQ => {
                    ensure_size!(ctx: NAME, in: src, size: 4 /* PlatformCookie */ + 4 /* NoRolloverFlags */);
                    let platform_cookie = PlatformCookie(src.read_u32());
                    let no_rollover_flags = src.read_u32();
                    let media_type = decode_media_type(src)?;
                    return Ok(Self::CheckFormatSupportRequest {
                        platform_cookie,
                        no_rollover_flags,
                        media_type,
                    });
                }
                _ => {}
            }

            ensure_size!(ctx: NAME, in: src, size: GUID_SIZE);
            let presentation_id = Guid(src.read_array());
            let message = match function_id {
                SET_CHANNEL_PARAMS => Self::SetChannelParams {
                    presentation_id,
                    stream_id: read_u32(src)?,
                },
                ON_NEW_PRESENTATION => Self::NewPresentation {
                    presentation_id,
                    platform_cookie: PlatformCookie(read_u32(src)?),
                },
                ADD_STREAM => {
                    let stream_id = read_u32(src)?;
                    let media_type = decode_media_type(src)?;
                    Self::AddStream {
                        presentation_id,
                        stream_id,
                        media_type,
                    }
                }
                SET_TOPOLOGY_REQ => Self::SetTopologyRequest { presentation_id },
                REMOVE_STREAM => Self::RemoveStream {
                    presentation_id,
                    stream_id: read_u32(src)?,
                },
                SHUTDOWN_PRESENTATION_REQ => Self::ShutdownPresentationRequest { presentation_id },
                SET_SOURCE_VIDEO_RECT => {
                    ensure_size!(ctx: NAME, in: src, size: 4 /* Left */ + 4 /* Top */ + 4 /* Right */ + 4 /* Bottom */);
                    Self::SetSourceVideoRect {
                        presentation_id,
                        rect: NormalizedRect {
                            left: f32::from_bits(src.read_u32()),
                            top: f32::from_bits(src.read_u32()),
                            right: f32::from_bits(src.read_u32()),
                            bottom: f32::from_bits(src.read_u32()),
                        },
                    }
                }
                ON_PLAYBACK_STARTED => {
                    ensure_size!(ctx: NAME, in: src, size: 8 /* PlaybackStartOffset */ + 4 /* IsSeek */);
                    Self::OnPlaybackStarted {
                        presentation_id,
                        playback_start_offset: src.read_u64(),
                        is_seek: src.read_u32(),
                    }
                }
                ON_PLAYBACK_PAUSED => Self::OnPlaybackPaused { presentation_id },
                ON_PLAYBACK_RESTARTED => Self::OnPlaybackRestarted { presentation_id },
                ON_PLAYBACK_STOPPED => Self::OnPlaybackStopped { presentation_id },
                ON_PLAYBACK_RATE_CHANGED => Self::OnPlaybackRateChanged {
                    presentation_id,
                    new_rate: f32::from_bits(read_u32(src)?),
                },
                SET_ALLOCATOR => {
                    ensure_size!(
                        ctx: NAME,
                        in: src,
                        size: 4 /* StreamId */ + 4 /* cBuffers */ + 4 /* cbBuffer */ + 4 /* cbAlign */ + 4 /* cbPrefix */
                    );
                    Self::SetAllocator {
                        presentation_id,
                        stream_id: src.read_u32(),
                        buffers: src.read_u32(),
                        buffer_size: src.read_u32(),
                        align: src.read_u32(),
                        prefix: src.read_u32(),
                    }
                }
                NOTIFY_PREROLL => Self::NotifyPreroll {
                    presentation_id,
                    stream_id: read_u32(src)?,
                },
                ON_SAMPLE => {
                    let stream_id = read_u32(src)?;
                    let mut blob = read_blob(src, "numSample")?;
                    Self::OnSample {
                        presentation_id,
                        stream_id,
                        sample: TsMmDataSample::decode(&mut blob)?,
                    }
                }
                ON_FLUSH => Self::OnFlush {
                    presentation_id,
                    stream_id: read_u32(src)?,
                },
                ON_END_OF_STREAM => Self::OnEndOfStream {
                    presentation_id,
                    stream_id: read_u32(src)?,
                },
                SET_VIDEO_WINDOW => {
                    ensure_size!(ctx: NAME, in: src, size: 8 /* VideoWindowId */ + 8 /* HwndParent */);
                    Self::SetVideoWindow {
                        presentation_id,
                        video_window_id: src.read_u64(),
                        hwnd_parent: src.read_u64(),
                    }
                }
                UPDATE_GEOMETRY_INFO => {
                    let geometry_size = read_length(src)?;
                    let geometry = GeometryInfo::decode_sized(src, geometry_size)?;
                    let rects_size = read_length(src)?;
                    if !rects_size.is_multiple_of(TsRect::SIZE) {
                        return Err(invalid_field_err!(
                            NAME,
                            "cbVisibleRect",
                            "visible region size is not a multiple of 16",
                            in: src
                        ));
                    }
                    ensure_size!(ctx: NAME, in: src, size: rects_size);
                    let visible_rects = core::iter::repeat_with(|| TsRect {
                        top: src.read_u32(),
                        left: src.read_u32(),
                        bottom: src.read_u32(),
                        right: src.read_u32(),
                    })
                    .take(rects_size / TsRect::SIZE)
                    .collect();
                    Self::UpdateGeometryInfo {
                        presentation_id,
                        geometry,
                        visible_rects,
                    }
                }
                ON_STREAM_VOLUME => {
                    ensure_size!(ctx: NAME, in: src, size: 4 /* NewVolume */ + 4 /* bMuted */);
                    Self::OnStreamVolume {
                        presentation_id,
                        new_volume: src.read_u32(),
                        muted: src.read_u32(),
                    }
                }
                ON_CHANNEL_VOLUME => {
                    ensure_size!(ctx: NAME, in: src, size: 4 /* ChannelVolume */ + 4 /* ChangedChannel */);
                    Self::OnChannelVolume {
                        presentation_id,
                        channel_volume: src.read_u32(),
                        changed_channel: src.read_u32(),
                    }
                }
                // Not reached: known_server_data_function admits only the functions matched here.
                _ => {
                    return Err(invalid_field_err!(
                        NAME,
                        "FunctionId",
                        "unknown server data function",
                        in: src
                    ));
                }
            };
            Ok(message)
        };

        known_server_data_function(function_id).then(decode)
    }
}

fn known_server_data_function(function_id: u32) -> bool {
    (EXCHANGE_CAPABILITIES_REQ..=SET_SOURCE_VIDEO_RECT).contains(&function_id)
}

/// A request the server sends on a `TSMF` channel.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerPdu {
    /// [2.2.3.1] RIM_EXCHANGE_CAPABILITY_REQUEST.
    RimExchangeCapabilityRequest { message_id: u32, capability_value: u32 },
    /// [MS-RDPEXPS] 2.2.2.1.1 QI_REQ.
    QueryInterfaceRequest {
        interface_id: u32,
        message_id: u32,
        new_interface_guid: Guid,
    },
    /// [MS-RDPEXPS] 2.2.2.2 IFACE_RELEASE.
    InterfaceRelease { interface_id: u32, message_id: u32 },
    /// A message of the server data interface.
    ServerData {
        message_id: u32,
        message: ServerDataMessage,
    },
    /// A request with a function ID this implementation does not know, whose payload is dropped.
    ///
    /// [MS-RDPEXPS] 3.1.5.1 requires the receiver to answer it with a [`FailureResponse`].
    Unsupported {
        interface_id: u32,
        message_id: u32,
        function_id: u32,
    },
}

impl ServerPdu {
    const NAME: &'static str = "TSMF server PDU";

    fn header(&self) -> (u32, Mask, u32, u32) {
        match self {
            Self::RimExchangeCapabilityRequest { message_id, .. } => (
                CAPABILITIES_NEGOTIATOR_INTERFACE,
                Mask::None,
                *message_id,
                RIM_EXCHANGE_CAPABILITY_REQUEST,
            ),
            Self::QueryInterfaceRequest {
                interface_id,
                message_id,
                ..
            } => (*interface_id, Mask::Proxy, *message_id, RIMCALL_QUERYINTERFACE),
            Self::InterfaceRelease {
                interface_id,
                message_id,
            } => (*interface_id, Mask::Proxy, *message_id, RIMCALL_RELEASE),
            Self::ServerData { message_id, message } => {
                (SERVER_DATA_INTERFACE, Mask::Proxy, *message_id, message.function_id())
            }
            Self::Unsupported {
                interface_id,
                message_id,
                function_id,
            } => (*interface_id, Mask::Proxy, *message_id, *function_id),
        }
    }
}

impl Encode for ServerPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        let (interface_id, mask, message_id, function_id) = self.header();
        write_header(dst, interface_id, mask, message_id, Some(function_id));
        match self {
            Self::RimExchangeCapabilityRequest { capability_value, .. } => dst.write_u32(*capability_value),
            Self::QueryInterfaceRequest { new_interface_guid, .. } => dst.write_array(new_interface_guid.0),
            Self::InterfaceRelease { .. } | Self::Unsupported { .. } => {}
            Self::ServerData { message, .. } => message.encode_body(dst)?,
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        REQUEST_HEADER_SIZE
            + match self {
                Self::RimExchangeCapabilityRequest { .. } => 4, /* CapabilityValue */
                Self::QueryInterfaceRequest { .. } => GUID_SIZE,
                Self::InterfaceRelease { .. } | Self::Unsupported { .. } => 0,
                Self::ServerData { message, .. } => message.body_size(),
            }
    }
}

impl<'de> Decode<'de> for ServerPdu {
    /// Decodes a request; bytes after the last field are ignored.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: REQUEST_HEADER_SIZE);
        let raw_interface_id = src.read_u32();
        let interface_id = raw_interface_id & INTERFACE_VALUE_MASK;
        let mask = Mask::from_bits(raw_interface_id & MASK_BITS);
        let message_id = src.read_u32();
        let function_id = src.read_u32();

        match mask {
            Some(Mask::None) => {
                if !(interface_id == CAPABILITIES_NEGOTIATOR_INTERFACE
                    && function_id == RIM_EXCHANGE_CAPABILITY_REQUEST)
                {
                    return Err(invalid_field_err!(
                        Self::NAME,
                        "InterfaceId",
                        "STREAM_ID_NONE is only valid for the capabilities exchange",
                        in: src
                    ));
                }
                Ok(Self::RimExchangeCapabilityRequest {
                    message_id,
                    capability_value: read_u32(src)?,
                })
            }
            Some(Mask::Proxy) => match function_id {
                RIMCALL_RELEASE => Ok(Self::InterfaceRelease {
                    interface_id,
                    message_id,
                }),
                RIMCALL_QUERYINTERFACE => {
                    ensure_size!(ctx: Self::NAME, in: src, size: GUID_SIZE);
                    Ok(Self::QueryInterfaceRequest {
                        interface_id,
                        message_id,
                        new_interface_guid: Guid(src.read_array()),
                    })
                }
                _ => {
                    let message = if interface_id == SERVER_DATA_INTERFACE {
                        ServerDataMessage::decode_body(function_id, src).transpose()?
                    } else {
                        None
                    };
                    Ok(match message {
                        Some(message) => Self::ServerData { message_id, message },
                        None => Self::Unsupported {
                            interface_id,
                            message_id,
                            function_id,
                        },
                    })
                }
            },
            Some(Mask::Stub) => Err(invalid_field_err!(
                Self::NAME,
                "InterfaceId",
                "the client sends no request the server answers",
                in: src
            )),
            None => Err(invalid_field_err!(Self::NAME, "InterfaceId", "invalid mask bits", in: src)),
        }
    }
}

/// Declares a client-sent message with a fixed header and `Encode`, `Decode`, and `DvcEncode` implementations.
macro_rules! client_message {
    (
        $(#[$meta:meta])*
        $name:ident ($wire_name:literal, $interface:expr, $mask:expr, $function:expr) {
            $( $(#[$fmeta:meta])* $field:ident : $ty:ty ),* $(,)?
        }
        size: |$s:ident| $size:expr,
        encode: |$se:ident, $dst:ident| $encode:block,
        decode: |$src:ident| $decode:block
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $name {
            $( $(#[$fmeta])* pub $field: $ty ),*
        }

        impl $name {
            const NAME: &'static str = $wire_name;
        }

        impl Encode for $name {
            fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
                ensure_size!(in: dst, size: self.size());
                let $se = self;
                let $dst = dst;
                write_header($dst, $interface, $mask, $se.message_id, $function);
                $encode
                Ok(())
            }

            fn name(&self) -> &'static str {
                Self::NAME
            }

            fn size(&self) -> usize {
                let $s = self;
                header_size($function) + $size
            }
        }

        impl<'de> Decode<'de> for $name {
            fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
                let message_id = decode_header(src, Self::NAME, $interface, $mask, $function)?;
                let $src = src;
                let mut message: Self = $decode;
                message.message_id = message_id;
                Ok(message)
            }
        }

        impl DvcEncode for $name {}
    };
}

client_message! {
    /// [2.2.3.2] RIM_EXCHANGE_CAPABILITY_RESPONSE.
    ///
    /// [2.2.3.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
    RimExchangeCapabilityResponse("RIM_EXCHANGE_CAPABILITY_RESPONSE", CAPABILITIES_NEGOTIATOR_INTERFACE, Mask::None, None) {
        message_id: u32,
        capability_value: u32,
        result: u32,
    }
    size: |_s| 4 /* CapabilityValue */ + 4 /* Result */,
    encode: |s, dst| {
        dst.write_u32(s.capability_value);
        dst.write_u32(s.result);
    },
    decode: |src| {
        ensure_size!(ctx: Self::NAME, in: src, size: 4 /* CapabilityValue */ + 4 /* Result */);
        Self { message_id: 0, capability_value: src.read_u32(), result: src.read_u32() }
    }
}

client_message! {
    /// [2.2.5.1.3] EXCHANGE_CAPABILITIES_RSP.
    ///
    /// [2.2.5.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
    ExchangeCapabilitiesResponse("EXCHANGE_CAPABILITIES_RSP", SERVER_DATA_INTERFACE, Mask::Stub, None) {
        message_id: u32,
        capabilities: Vec<TsmmCapability>,
        result: u32,
    }
    size: |s| 4 /* numClientCapabilities */ + s.capabilities.iter().map(Encode::size).sum::<usize>() + 4 /* Result */,
    encode: |s, dst| {
        dst.write_u32(cast_length!("numClientCapabilities", s.capabilities.len())?);
        for capability in &s.capabilities {
            capability.encode(dst)?;
        }
        dst.write_u32(s.result);
    },
    decode: |src| {
        let count = read_u32(src)?;
        let capacity = usize::try_from(count).unwrap_or(usize::MAX).min(src.len() / 8);
        let mut capabilities = Vec::with_capacity(capacity);
        for _ in 0..count {
            capabilities.push(TsmmCapability::decode(src)?);
        }
        Self { message_id: 0, capabilities, result: read_u32(src)? }
    }
}

client_message! {
    /// [2.2.5.2.3] CHECK_FORMAT_SUPPORT_RSP.
    ///
    /// [2.2.5.2.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
    CheckFormatSupportResponse("CHECK_FORMAT_SUPPORT_RSP", SERVER_DATA_INTERFACE, Mask::Stub, None) {
        message_id: u32,
        /// 1 when the format is supported.
        format_supported: u32,
        /// The platform that plays the format, set only when it is supported.
        platform_cookie: PlatformCookie,
        result: u32,
    }
    size: |_s| 4 /* FormatSupported */ + 4 /* PlatformCookie */ + 4 /* Result */,
    encode: |s, dst| {
        dst.write_u32(s.format_supported);
        dst.write_u32(s.platform_cookie.0);
        dst.write_u32(s.result);
    },
    decode: |src| {
        ensure_size!(ctx: Self::NAME, in: src, size: 4 /* FormatSupported */ + 4 /* PlatformCookie */ + 4 /* Result */);
        Self {
            message_id: 0,
            format_supported: src.read_u32(),
            platform_cookie: PlatformCookie(src.read_u32()),
            result: src.read_u32(),
        }
    }
}

client_message! {
    /// [2.2.5.2.6] SET_TOPOLOGY_RSP.
    ///
    /// [2.2.5.2.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
    SetTopologyResponse("SET_TOPOLOGY_RSP", SERVER_DATA_INTERFACE, Mask::Stub, None) {
        message_id: u32,
        /// 1 when the presentation is ready to play.
        topology_ready: u32,
        result: u32,
    }
    size: |_s| 4 /* TopologyReady */ + 4 /* Result */,
    encode: |s, dst| {
        dst.write_u32(s.topology_ready);
        dst.write_u32(s.result);
    },
    decode: |src| {
        ensure_size!(ctx: Self::NAME, in: src, size: 4 /* TopologyReady */ + 4 /* Result */);
        Self { message_id: 0, topology_ready: src.read_u32(), result: src.read_u32() }
    }
}

client_message! {
    /// [2.2.5.2.9] SHUTDOWN_PRESENTATION_RSP.
    ///
    /// [2.2.5.2.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
    ShutdownPresentationResponse("SHUTDOWN_PRESENTATION_RSP", SERVER_DATA_INTERFACE, Mask::Stub, None) {
        message_id: u32,
        result: u32,
    }
    size: |_s| 4 /* Results */,
    encode: |s, dst| {
        dst.write_u32(s.result);
    },
    decode: |src| {
        Self { message_id: 0, result: read_u32(src)? }
    }
}

client_message! {
    /// [2.2.4.1] PLAYBACK_ACK.
    ///
    /// [2.2.4.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
    PlaybackAck("PLAYBACK_ACK", CLIENT_NOTIFICATIONS_INTERFACE, Mask::Proxy, Some(PLAYBACK_ACK)) {
        message_id: u32,
        stream_id: u32,
        /// The **ThrottleDuration** of the acknowledged sample.
        data_duration: u64,
        /// The **cbData** of the acknowledged sample.
        cb_data: u64,
    }
    size: |_s| 4 /* StreamId */ + 8 /* DataDuration */ + 8 /* cbData */,
    encode: |s, dst| {
        dst.write_u32(s.stream_id);
        dst.write_u64(s.data_duration);
        dst.write_u64(s.cb_data);
    },
    decode: |src| {
        ensure_size!(ctx: Self::NAME, in: src, size: 4 /* StreamId */ + 8 /* DataDuration */ + 8 /* cbData */);
        Self { message_id: 0, stream_id: src.read_u32(), data_duration: src.read_u64(), cb_data: src.read_u64() }
    }
}

client_message! {
    /// [2.2.4.2] CLIENT_EVENT_NOTIFICATION.
    ///
    /// [2.2.4.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
    ClientEventNotification(
        "CLIENT_EVENT_NOTIFICATION",
        CLIENT_NOTIFICATIONS_INTERFACE,
        Mask::Proxy,
        Some(CLIENT_EVENT_NOTIFICATION)
    ) {
        message_id: u32,
        stream_id: u32,
        event_id: ClientEventId,
        data: Vec<u8>,
    }
    size: |s| 4 /* StreamId */ + 4 /* EventId */ + 4 /* cbData */ + s.data.len(),
    encode: |s, dst| {
        dst.write_u32(s.stream_id);
        dst.write_u32(s.event_id.0);
        dst.write_u32(cast_length!("cbData", s.data.len())?);
        dst.write_slice(&s.data);
    },
    decode: |src| {
        ensure_size!(ctx: Self::NAME, in: src, size: 4 /* StreamId */ + 4 /* EventId */);
        let stream_id = src.read_u32();
        let event_id = ClientEventId(src.read_u32());
        let mut blob = read_blob(src, "cbData")?;
        Self { message_id: 0, stream_id, event_id, data: blob.read_remaining().to_vec() }
    }
}

/// [MS-RDPEXPS] 2.2.2.1.2 QI_RSP.
///
/// [MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryInterfaceResponse {
    pub interface_id: u32,
    pub message_id: u32,
    /// The new interface ID, or `None` when the interface is not supported.
    pub new_interface_id: Option<u32>,
}

impl QueryInterfaceResponse {
    const NAME: &'static str = "QI_RSP";
}

impl Encode for QueryInterfaceResponse {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        write_header(dst, self.interface_id, Mask::Stub, self.message_id, None);
        if let Some(new_interface_id) = self.new_interface_id {
            dst.write_u32(new_interface_id);
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        RESPONSE_HEADER_SIZE
            + if self.new_interface_id.is_some() {
                4 /* NewInterfaceId */
            } else {
                0
            }
    }
}

impl<'de> Decode<'de> for QueryInterfaceResponse {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let (interface_id, message_id) = decode_response_header(src, Self::NAME)?;
        let new_interface_id = (4 <= src.len()).then(|| src.read_u32());
        Ok(Self {
            interface_id,
            message_id,
            new_interface_id,
        })
    }
}

impl DvcEncode for QueryInterfaceResponse {}

/// The failure reply of [MS-RDPEXPS] 3.1.5.1: only the interface and message IDs of a request with an unknown function.
///
/// [MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureResponse {
    pub interface_id: u32,
    pub message_id: u32,
}

impl FailureResponse {
    const NAME: &'static str = "failure response";
}

impl Encode for FailureResponse {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        write_header(dst, self.interface_id, Mask::Stub, self.message_id, None);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        RESPONSE_HEADER_SIZE
    }
}

impl<'de> Decode<'de> for FailureResponse {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let (interface_id, message_id) = decode_response_header(src, Self::NAME)?;
        Ok(Self {
            interface_id,
            message_id,
        })
    }
}

impl DvcEncode for FailureResponse {}

fn header_size(function_id: Option<u32>) -> usize {
    if function_id.is_some() {
        REQUEST_HEADER_SIZE
    } else {
        RESPONSE_HEADER_SIZE
    }
}

fn write_header(dst: &mut WriteCursor<'_>, interface_id: u32, mask: Mask, message_id: u32, function_id: Option<u32>) {
    dst.write_u32((interface_id & INTERFACE_VALUE_MASK) | mask.bits());
    dst.write_u32(message_id);
    if let Some(function_id) = function_id {
        dst.write_u32(function_id);
    }
}

/// Decodes a fixed client message header and returns its message ID.
fn decode_header(
    src: &mut ReadCursor<'_>,
    context: &'static str,
    interface_id: u32,
    mask: Mask,
    function_id: Option<u32>,
) -> DecodeResult<u32> {
    ensure_size!(ctx: context, in: src, size: header_size(function_id));
    if src.read_u32() != (interface_id | mask.bits()) {
        return Err(invalid_field_err!(context, "InterfaceId", "unexpected interface ID or mask", in: src));
    }
    let message_id = src.read_u32();
    if let Some(function_id) = function_id
        && src.read_u32() != function_id
    {
        return Err(invalid_field_err!(context, "FunctionId", "unexpected function ID", in: src));
    }
    Ok(message_id)
}

/// Decodes the header of a response whose interface ID varies, and returns the interface and message IDs.
fn decode_response_header(src: &mut ReadCursor<'_>, context: &'static str) -> DecodeResult<(u32, u32)> {
    ensure_size!(ctx: context, in: src, size: RESPONSE_HEADER_SIZE);
    let raw_interface_id = src.read_u32();
    if Mask::from_bits(raw_interface_id & MASK_BITS) != Some(Mask::Stub) {
        return Err(invalid_field_err!(context, "InterfaceId", "response mask is not STREAM_ID_STUB", in: src));
    }
    Ok((raw_interface_id & INTERFACE_VALUE_MASK, src.read_u32()))
}

fn read_u32(src: &mut ReadCursor<'_>) -> DecodeResult<u32> {
    ensure_size!(in: src, size: 4);
    Ok(src.read_u32())
}

fn read_length(src: &mut ReadCursor<'_>) -> DecodeResult<usize> {
    Ok(usize::try_from(read_u32(src)?).unwrap_or(usize::MAX))
}

/// Reads a 32-bit byte count and returns a cursor over that many following bytes.
fn read_blob<'de>(src: &mut ReadCursor<'de>, field: &'static str) -> DecodeResult<ReadCursor<'de>> {
    let length = read_length(src)?;
    if src.len() < length {
        return Err(invalid_field_err!(field, "byte count exceeds the message", in: src));
    }
    Ok(ReadCursor::new(src.read_slice(length)))
}

/// Decodes a **numMediaType** byte count and the TS_AM_MEDIA_TYPE that fills it.
fn decode_media_type(src: &mut ReadCursor<'_>) -> DecodeResult<TsAmMediaType> {
    let mut blob = read_blob(src, "numMediaType")?;
    TsAmMediaType::decode(&mut blob)
}
