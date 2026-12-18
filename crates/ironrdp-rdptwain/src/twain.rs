//! Data-plane frames: the TWAIN requests the server forwards and the responses the client returns.
//!
//! Each request names one `DSM_Entry` triplet and carries the TWAIN structure the data source reads, and each response
//! carries the return code and the structure the data source filled.
//! See [`PROTOCOL.md`] for the layouts and the behavior of the Windows client's proxy.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdptwain/PROTOCOL.md#data-plane-frames

use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};

/// Size of the data-plane frame header.
pub const FRAME_HEADER_SIZE: usize = 2 /* Operation */ + 2 /* Value */ + 4 /* FrameLength */;

/// Largest request frame Windows App forwards.
pub const MAX_REQUEST_FRAME_SIZE: usize = 0xFFFF_FFF3;

/// `DG_CONTROL` data group.
pub const DG_CONTROL: u32 = 0x0001;
/// `DG_IMAGE` data group.
pub const DG_IMAGE: u32 = 0x0002;

/// `MSG_GET` message.
pub const MSG_GET: u16 = 0x0001;
/// `MSG_SET` message.
pub const MSG_SET: u16 = 0x0006;
/// `MSG_XFERREADY` message a data source posts when an image is ready to transfer.
pub const MSG_XFERREADY: u16 = 0x0101;
/// `MSG_CLOSEDSREQ` message a data source posts when the user closes its interface.
pub const MSG_CLOSEDSREQ: u16 = 0x0102;
/// `MSG_CLOSEDSOK` message a data source posts when the user confirms its settings.
pub const MSG_CLOSEDSOK: u16 = 0x0103;
/// `MSG_OPENDS` message.
pub const MSG_OPENDS: u16 = 0x0401;
/// `MSG_CLOSEDS` message.
pub const MSG_CLOSEDS: u16 = 0x0402;
/// `MSG_ENABLEDS` message.
pub const MSG_ENABLEDS: u16 = 0x0502;

/// `TWRC_SUCCESS` return code.
pub const TWRC_SUCCESS: u16 = 0x0000;
/// `TWRC_FAILURE` return code.
pub const TWRC_FAILURE: u16 = 0x0001;
/// `TWRC_XFERDONE` return code.
pub const TWRC_XFERDONE: u16 = 0x0006;

/// `TWON_ARRAY` container type.
pub const TWON_ARRAY: u16 = 3;
/// `TWON_ENUMERATION` container type.
pub const TWON_ENUMERATION: u16 = 4;
/// `TWON_ONEVALUE` container type.
pub const TWON_ONEVALUE: u16 = 5;
/// `TWON_RANGE` container type.
pub const TWON_RANGE: u16 = 6;

const CONTEXT: &str = "TWAIN_FRAME";

/// TWAIN operation a data-plane frame carries.
///
/// Each operation is one `DSM_Entry` data group and data argument type, sent with a request code and answered with the
/// next code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operation {
    Identity,
    Capability,
    UserInterface,
    SetupMemXfer,
    Status,
    PendingXfers,
    XferGroup,
    CustomDsData,
    ImageInfo,
    ImageNativeXfer,
    ImageMemXfer,
    ImageLayout,
    SetupFileXfer,
    ImageFileXfer,
}

impl Operation {
    /// Every operation Windows App forwards, in request code order.
    pub const ALL: [Self; 14] = [
        Self::Identity,
        Self::Capability,
        Self::UserInterface,
        Self::SetupMemXfer,
        Self::Status,
        Self::PendingXfers,
        Self::XferGroup,
        Self::CustomDsData,
        Self::ImageInfo,
        Self::ImageNativeXfer,
        Self::ImageMemXfer,
        Self::ImageLayout,
        Self::SetupFileXfer,
        Self::ImageFileXfer,
    ];

    /// Returns the operation of a request code, or `None` when Windows App does not forward the code.
    pub fn from_request_code(code: u16) -> Option<Self> {
        Self::ALL.into_iter().find(|operation| operation.request_code() == code)
    }

    /// Returns the operation of a response code, which is the request code plus one.
    pub(crate) fn from_response_code(code: u16) -> Option<Self> {
        Self::from_request_code(code.wrapping_sub(1))
    }

    /// Code of the request frame.
    pub fn request_code(self) -> u16 {
        match self {
            Self::Identity => 0x01,
            Self::Capability => 0x03,
            Self::UserInterface => 0x05,
            Self::SetupMemXfer => 0x07,
            Self::Status => 0x09,
            Self::PendingXfers => 0x0B,
            Self::XferGroup => 0x0D,
            Self::CustomDsData => 0x0F,
            Self::ImageInfo => 0x11,
            Self::ImageNativeXfer => 0x13,
            Self::ImageMemXfer => 0x15,
            Self::ImageLayout => 0x17,
            Self::SetupFileXfer => 0x20,
            Self::ImageFileXfer => 0x22,
        }
    }

    /// Code of the response frame, one more than the request code.
    pub fn response_code(self) -> u16 {
        self.request_code() + 1
    }

    /// `DSM_Entry` data group (`DG_*`).
    pub fn data_group(self) -> u32 {
        match self {
            Self::Identity
            | Self::Capability
            | Self::UserInterface
            | Self::SetupMemXfer
            | Self::Status
            | Self::PendingXfers
            | Self::XferGroup
            | Self::CustomDsData
            | Self::SetupFileXfer => DG_CONTROL,
            Self::ImageInfo | Self::ImageNativeXfer | Self::ImageMemXfer | Self::ImageLayout | Self::ImageFileXfer => {
                DG_IMAGE
            }
        }
    }

    /// `DSM_Entry` data argument type (`DAT_*`).
    pub fn data_argument_type(self) -> u16 {
        match self {
            Self::Capability => 0x0001,
            Self::Identity => 0x0003,
            Self::PendingXfers => 0x0005,
            Self::SetupMemXfer => 0x0006,
            Self::SetupFileXfer => 0x0007,
            Self::Status => 0x0008,
            Self::UserInterface => 0x0009,
            Self::XferGroup => 0x000A,
            Self::CustomDsData => 0x000C,
            Self::ImageInfo => 0x0101,
            Self::ImageLayout => 0x0102,
            Self::ImageMemXfer => 0x0103,
            Self::ImageNativeXfer => 0x0104,
            Self::ImageFileXfer => 0x0105,
        }
    }
}

/// Fixed-size NUL-terminated string in the ANSI code page, such as `TW_STR32` (`N` = 34) or `TW_STR255` (`N` = 256).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TwStr<const N: usize>(pub [u8; N]);

/// `TW_STR32`.
pub type TwStr32 = TwStr<34>;
/// `TW_STR255`.
pub type TwStr255 = TwStr<256>;

impl<const N: usize> TwStr<N> {
    /// Creates a string from `text`, truncated so that a terminating NUL fits.
    pub fn new(text: &[u8]) -> Self {
        let mut bytes = [0; N];
        let len = text.len().min(N.saturating_sub(1));
        bytes[..len].copy_from_slice(&text[..len]);
        Self(bytes)
    }

    /// Returns the bytes before the first NUL, or all of them when there is none.
    pub fn text(&self) -> &[u8] {
        let len = self.0.iter().position(|&byte| byte == 0).unwrap_or(N);
        &self.0[..len]
    }

    fn read(src: &mut ReadCursor<'_>) -> Self {
        Self(src.read_array())
    }

    fn write(&self, dst: &mut WriteCursor<'_>) {
        dst.write_array(self.0);
    }
}

impl<const N: usize> Default for TwStr<N> {
    fn default() -> Self {
        Self([0; N])
    }
}

/// `TW_FIX32`: a fixed-point number of `whole + frac / 65536`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Fix32 {
    pub whole: i16,
    pub frac: u16,
}

impl Fix32 {
    const SIZE: usize = 2 /* Whole */ + 2 /* Frac */;

    fn read(src: &mut ReadCursor<'_>) -> Self {
        Self {
            whole: src.read_i16(),
            frac: src.read_u16(),
        }
    }

    fn write(&self, dst: &mut WriteCursor<'_>) {
        dst.write_i16(self.whole);
        dst.write_u16(self.frac);
    }
}

/// `TW_FRAME`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Frame {
    pub left: Fix32,
    pub top: Fix32,
    pub right: Fix32,
    pub bottom: Fix32,
}

impl Frame {
    const SIZE: usize = 4 * Fix32::SIZE /* Left, Top, Right, Bottom */;

    fn read(src: &mut ReadCursor<'_>) -> Self {
        Self {
            left: Fix32::read(src),
            top: Fix32::read(src),
            right: Fix32::read(src),
            bottom: Fix32::read(src),
        }
    }

    fn write(&self, dst: &mut WriteCursor<'_>) {
        for value in [self.left, self.top, self.right, self.bottom] {
            value.write(dst);
        }
    }
}

/// `TW_VERSION`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Version {
    pub major_num: u16,
    pub minor_num: u16,
    pub language: u16,
    pub country: u16,
    pub info: TwStr32,
}

/// `TW_IDENTITY`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Identity {
    pub id: u32,
    pub version: Version,
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub supported_groups: u32,
    pub manufacturer: TwStr32,
    pub product_family: TwStr32,
    pub product_name: TwStr32,
}

impl Identity {
    /// Size of `TW_IDENTITY` on the wire.
    pub const SIZE: usize = 4 /* Id */
        + 2 /* MajorNum */
        + 2 /* MinorNum */
        + 2 /* Language */
        + 2 /* Country */
        + 34 /* Info */
        + 2 /* ProtocolMajor */
        + 2 /* ProtocolMinor */
        + 4 /* SupportedGroups */
        + 34 /* Manufacturer */
        + 34 /* ProductFamily */
        + 34 /* ProductName */;

    fn read(src: &mut ReadCursor<'_>) -> Self {
        Self {
            id: src.read_u32(),
            version: Version {
                major_num: src.read_u16(),
                minor_num: src.read_u16(),
                language: src.read_u16(),
                country: src.read_u16(),
                info: TwStr::read(src),
            },
            protocol_major: src.read_u16(),
            protocol_minor: src.read_u16(),
            supported_groups: src.read_u32(),
            manufacturer: TwStr::read(src),
            product_family: TwStr::read(src),
            product_name: TwStr::read(src),
        }
    }

    fn write(&self, dst: &mut WriteCursor<'_>) {
        dst.write_u32(self.id);
        dst.write_u16(self.version.major_num);
        dst.write_u16(self.version.minor_num);
        dst.write_u16(self.version.language);
        dst.write_u16(self.version.country);
        self.version.info.write(dst);
        dst.write_u16(self.protocol_major);
        dst.write_u16(self.protocol_minor);
        dst.write_u32(self.supported_groups);
        self.manufacturer.write(dst);
        self.product_family.write(dst);
        self.product_name.write(dst);
    }
}

/// Returns the size of one capability item of type `item_type` (`TWTY_*`), or 0 for a type the proxy does not size.
pub fn item_size(item_type: u16) -> usize {
    match item_type {
        0 | 3 => 1,     // TWTY_INT8, TWTY_UINT8
        1 | 4 | 6 => 2, // TWTY_INT16, TWTY_UINT16, TWTY_BOOL
        2 | 5 | 7 => 4, // TWTY_INT32, TWTY_UINT32, TWTY_FIX32
        8 => 16,        // TWTY_FRAME
        9 => 34,        // TWTY_STR32
        10 => 66,       // TWTY_STR64
        11 => 130,      // TWTY_STR128
        12 => 256,      // TWTY_STR255
        _ => 0,
    }
}

/// `TW_RANGE`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Range {
    pub item_type: u16,
    pub min_value: u32,
    pub max_value: u32,
    pub step_size: u32,
    pub default_value: u32,
    pub current_value: u32,
}

impl Range {
    const SIZE: usize = 2 /* ItemType */
        + 4 /* MinValue */
        + 4 /* MaxValue */
        + 4 /* StepSize */
        + 4 /* DefaultValue */
        + 4 /* CurrentValue */;
}

/// Capability container, serialized inline in place of the `hContainer` handle.
///
/// Items stay packed as raw bytes, `item_size(item_type)` bytes each.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Container {
    /// `TW_ARRAY`.
    Array {
        item_type: u16,
        num_items: u32,
        items: Vec<u8>,
    },
    /// `TW_ENUMERATION`.
    Enumeration {
        item_type: u16,
        num_items: u32,
        current_index: u32,
        default_index: u32,
        items: Vec<u8>,
    },
    /// `TW_ONEVALUE`, with the item in its own size rather than in a 32-bit slot.
    OneValue { item_type: u16, item: Vec<u8> },
    /// `TW_RANGE`.
    Range(Range),
    /// Any other container type, which carries no container bytes.
    Other(u16),
}

impl Container {
    /// `ConType` of the container.
    pub fn con_type(&self) -> u16 {
        match self {
            Self::Array { .. } => TWON_ARRAY,
            Self::Enumeration { .. } => TWON_ENUMERATION,
            Self::OneValue { .. } => TWON_ONEVALUE,
            Self::Range(_) => TWON_RANGE,
            Self::Other(con_type) => *con_type,
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::Array { items, .. } => 2 /* ItemType */ + 4 /* NumItems */ + items.len(),
            Self::Enumeration { items, .. } => {
                2 /* ItemType */ + 4 /* NumItems */ + 4 /* CurrentIndex */ + 4 /* DefaultIndex */ + items.len()
            }
            Self::OneValue { item, .. } => 2 /* ItemType */ + item.len(),
            Self::Range(_) => Range::SIZE,
            Self::Other(_) => 0,
        }
    }
}

/// `TW_CAPABILITY` with its container inline.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Capability {
    pub cap: u16,
    pub container: Container,
}

impl Default for Capability {
    /// The capability the proxy returns when it fails: `Cap` 0 and `ConType` 0, without container bytes.
    fn default() -> Self {
        Self {
            cap: 0,
            container: Container::Other(0),
        }
    }
}

impl Capability {
    fn size(&self) -> usize {
        2 /* Cap */ + 2 /* ConType */ + self.container.size()
    }

    /// Reads a capability.
    ///
    /// With `require_item_size`, an array, enumeration, or one-value container whose item type has no known size is
    /// rejected, as the proxy rejects it in a request.
    fn decode(src: &mut ReadCursor<'_>, require_item_size: bool) -> DecodeResult<Self> {
        ensure_size!(ctx: CONTEXT, in: src, size: 2 /* Cap */ + 2 /* ConType */);
        let cap = src.read_u16();
        let con_type = src.read_u16();

        let container = match con_type {
            TWON_ARRAY | TWON_ENUMERATION => {
                let fixed_size = if con_type == TWON_ARRAY {
                    2 /* ItemType */ + 4 /* NumItems */
                } else {
                    2 /* ItemType */ + 4 /* NumItems */ + 4 /* CurrentIndex */ + 4 /* DefaultIndex */
                };
                ensure_size!(ctx: CONTEXT, in: src, size: fixed_size);
                let item_type = src.read_u16();
                let num_items = src.read_u32();
                let indexes = (con_type == TWON_ENUMERATION).then(|| (src.read_u32(), src.read_u32()));
                let items = read_items(src, item_type, num_items, require_item_size)?;
                match indexes {
                    Some((current_index, default_index)) => Container::Enumeration {
                        item_type,
                        num_items,
                        current_index,
                        default_index,
                        items,
                    },
                    None => Container::Array {
                        item_type,
                        num_items,
                        items,
                    },
                }
            }
            TWON_ONEVALUE => {
                ensure_size!(ctx: CONTEXT, in: src, size: 2 /* ItemType */);
                let item_type = src.read_u16();
                let item = read_items(src, item_type, 1, require_item_size)?;
                Container::OneValue { item_type, item }
            }
            TWON_RANGE => {
                ensure_size!(ctx: CONTEXT, in: src, size: Range::SIZE);
                Container::Range(Range {
                    item_type: src.read_u16(),
                    min_value: src.read_u32(),
                    max_value: src.read_u32(),
                    step_size: src.read_u32(),
                    default_value: src.read_u32(),
                    current_value: src.read_u32(),
                })
            }
            other => Container::Other(other),
        };

        return Ok(Self { cap, container });

        fn read_items(
            src: &mut ReadCursor<'_>,
            item_type: u16,
            num_items: u32,
            require_item_size: bool,
        ) -> DecodeResult<Vec<u8>> {
            let item_size = item_size(item_type);
            if require_item_size && item_size == 0 {
                return Err(invalid_field_err!(CONTEXT, "ItemType", "capability item type has no size", in: src));
            }
            let items_size = usize::try_from(num_items)
                .ok()
                .and_then(|num_items| num_items.checked_mul(item_size))
                .filter(|&items_size| items_size <= src.len())
                .ok_or_else(
                    || invalid_field_err!(CONTEXT, "NumItems", "capability items do not fit the frame", in: src),
                )?;
            Ok(src.read_slice(items_size).to_vec())
        }
    }

    fn write(&self, dst: &mut WriteCursor<'_>) {
        dst.write_u16(self.cap);
        dst.write_u16(self.container.con_type());
        match &self.container {
            Container::Array {
                item_type,
                num_items,
                items,
            } => {
                dst.write_u16(*item_type);
                dst.write_u32(*num_items);
                dst.write_slice(items);
            }
            Container::Enumeration {
                item_type,
                num_items,
                current_index,
                default_index,
                items,
            } => {
                dst.write_u16(*item_type);
                dst.write_u32(*num_items);
                dst.write_u32(*current_index);
                dst.write_u32(*default_index);
                dst.write_slice(items);
            }
            Container::OneValue { item_type, item } => {
                dst.write_u16(*item_type);
                dst.write_slice(item);
            }
            Container::Range(range) => {
                dst.write_u16(range.item_type);
                dst.write_u32(range.min_value);
                dst.write_u32(range.max_value);
                dst.write_u32(range.step_size);
                dst.write_u32(range.default_value);
                dst.write_u32(range.current_value);
            }
            Container::Other(_) => {}
        }
    }
}

/// `TW_SETUPMEMXFER`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SetupMemXfer {
    pub min_buf_size: u32,
    pub max_buf_size: u32,
    pub preferred: u32,
}

impl SetupMemXfer {
    const SIZE: usize = 4 /* MinBufSize */ + 4 /* MaxBufSize */ + 4 /* Preferred */;
}

/// `TW_STATUS`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Status {
    pub condition_code: u16,
    pub data: u16,
}

impl Status {
    const SIZE: usize = 2 /* ConditionCode */ + 2 /* Data */;
}

/// `TW_PENDINGXFERS`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct PendingXfers {
    pub count: u16,
    pub eoj: u32,
}

impl PendingXfers {
    const SIZE: usize = 2 /* Count */ + 4 /* EOJ */;
}

/// `TW_IMAGEINFO`.
///
/// On the wire `BitsPerPixel` precedes `BitsPerSample`, unlike in the structure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ImageInfo {
    pub x_resolution: Fix32,
    pub y_resolution: Fix32,
    pub image_width: i32,
    pub image_length: i32,
    pub samples_per_pixel: i16,
    pub bits_per_sample: [i16; 8],
    pub bits_per_pixel: i16,
    pub planar: u16,
    pub pixel_type: i16,
    pub compression: u16,
}

impl ImageInfo {
    /// Size of `TW_IMAGEINFO`.
    pub const SIZE: usize = Fix32::SIZE /* XResolution */
        + Fix32::SIZE /* YResolution */
        + 4 /* ImageWidth */
        + 4 /* ImageLength */
        + 2 /* SamplesPerPixel */
        + 2 /* BitsPerPixel */
        + 8 * 2 /* BitsPerSample */
        + 2 /* Planar */
        + 2 /* PixelType */
        + 2 /* Compression */;

    fn read(src: &mut ReadCursor<'_>) -> Self {
        let x_resolution = Fix32::read(src);
        let y_resolution = Fix32::read(src);
        let image_width = src.read_i32();
        let image_length = src.read_i32();
        let samples_per_pixel = src.read_i16();
        let bits_per_pixel = src.read_i16();
        let bits_per_sample = core::array::from_fn(|_| src.read_i16());
        Self {
            x_resolution,
            y_resolution,
            image_width,
            image_length,
            samples_per_pixel,
            bits_per_sample,
            bits_per_pixel,
            planar: src.read_u16(),
            pixel_type: src.read_i16(),
            compression: src.read_u16(),
        }
    }

    fn write(&self, dst: &mut WriteCursor<'_>) {
        self.x_resolution.write(dst);
        self.y_resolution.write(dst);
        dst.write_i32(self.image_width);
        dst.write_i32(self.image_length);
        dst.write_i16(self.samples_per_pixel);
        dst.write_i16(self.bits_per_pixel);
        for bits in self.bits_per_sample {
            dst.write_i16(bits);
        }
        dst.write_u16(self.planar);
        dst.write_i16(self.pixel_type);
        dst.write_u16(self.compression);
    }
}

/// `TW_IMAGEMEMXFER` without the memory pointer, which the proxy replaces with a buffer of `memory_length` bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ImageMemXfer {
    pub compression: u16,
    pub bytes_per_row: u32,
    pub columns: u32,
    pub rows: u32,
    pub x_offset: u32,
    pub y_offset: u32,
    pub bytes_written: u32,
    pub memory_flags: u32,
    pub memory_length: u32,
}

impl ImageMemXfer {
    const SIZE: usize = 2 /* Compression */
        + 4 /* BytesPerRow */
        + 4 /* Columns */
        + 4 /* Rows */
        + 4 /* XOffset */
        + 4 /* YOffset */
        + 4 /* BytesWritten */
        + 4 /* Memory.Flags */
        + 4 /* Memory.Length */;

    fn read(src: &mut ReadCursor<'_>) -> Self {
        Self {
            compression: src.read_u16(),
            bytes_per_row: src.read_u32(),
            columns: src.read_u32(),
            rows: src.read_u32(),
            x_offset: src.read_u32(),
            y_offset: src.read_u32(),
            bytes_written: src.read_u32(),
            memory_flags: src.read_u32(),
            memory_length: src.read_u32(),
        }
    }

    fn write(&self, dst: &mut WriteCursor<'_>) {
        dst.write_u16(self.compression);
        for value in [
            self.bytes_per_row,
            self.columns,
            self.rows,
            self.x_offset,
            self.y_offset,
            self.bytes_written,
            self.memory_flags,
            self.memory_length,
        ] {
            dst.write_u32(value);
        }
    }
}

/// `TW_IMAGELAYOUT`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ImageLayout {
    pub frame: Frame,
    pub document_number: u32,
    pub page_number: u32,
    pub frame_number: u32,
}

impl ImageLayout {
    const SIZE: usize = Frame::SIZE + 4 /* DocumentNumber */ + 4 /* PageNumber */ + 4 /* FrameNumber */;

    fn read(src: &mut ReadCursor<'_>) -> Self {
        Self {
            frame: Frame::read(src),
            document_number: src.read_u32(),
            page_number: src.read_u32(),
            frame_number: src.read_u32(),
        }
    }

    fn write(&self, dst: &mut WriteCursor<'_>) {
        self.frame.write(dst);
        dst.write_u32(self.document_number);
        dst.write_u32(self.page_number);
        dst.write_u32(self.frame_number);
    }
}

/// `TW_SETUPFILEXFER`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SetupFileXfer {
    pub file_name: TwStr255,
    pub format: u16,
    pub v_ref_num: i16,
}

impl SetupFileXfer {
    const SIZE: usize = 256 /* FileName */ + 2 /* Format */ + 2 /* VRefNum */;

    fn read(src: &mut ReadCursor<'_>) -> Self {
        Self {
            file_name: TwStr::read(src),
            format: src.read_u16(),
            v_ref_num: src.read_i16(),
        }
    }

    fn write(&self, dst: &mut WriteCursor<'_>) {
        self.file_name.write(dst);
        dst.write_u16(self.format);
        dst.write_i16(self.v_ref_num);
    }
}

/// Reads a frame header and returns the operation code, the value, and a cursor over the body.
///
/// Consumes exactly `frameLength` bytes from `src`.
fn decode_frame_header<'de>(src: &mut ReadCursor<'de>) -> DecodeResult<(u16, u16, ReadCursor<'de>)> {
    ensure_size!(ctx: CONTEXT, in: src, size: FRAME_HEADER_SIZE);
    let operation = src.read_u16();
    let value = src.read_u16();
    let frame_length = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
    if !(FRAME_HEADER_SIZE <= frame_length && frame_length - FRAME_HEADER_SIZE <= src.len()) {
        return Err(invalid_field_err!(CONTEXT, "frameLength", "frame length does not fit its payload", in: src));
    }
    Ok((
        operation,
        value,
        ReadCursor::new(src.read_slice(frame_length - FRAME_HEADER_SIZE)),
    ))
}

fn encode_frame_header(dst: &mut WriteCursor<'_>, operation: u16, value: u16, frame_size: usize) -> EncodeResult<()> {
    ensure_size!(ctx: CONTEXT, in: dst, size: frame_size);
    dst.write_u16(operation);
    dst.write_u16(value);
    dst.write_u32(cast_length!(CONTEXT, "frameLength", frame_size)?);
    Ok(())
}

/// Reads a 32-bit length and then that many bytes.
fn read_counted(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<Vec<u8>> {
    ensure_size!(ctx: CONTEXT, in: src, size: 4 /* Length */);
    let len = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
    if src.len() < len {
        return Err(invalid_field_err!(CONTEXT, field, "data does not fit the frame", in: src));
    }
    Ok(src.read_slice(len).to_vec())
}

fn write_counted(dst: &mut WriteCursor<'_>, field: &'static str, data: &[u8]) -> EncodeResult<()> {
    dst.write_u32(cast_length!(CONTEXT, field, data.len())?);
    dst.write_slice(data);
    Ok(())
}

/// Request data, the structure the server passes to `DSM_Entry`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RequestBody {
    /// `DAT_IDENTITY`; the identity is absent when the frame is too short to hold one, which the proxy accepts for
    /// `MSG_GET`.
    Identity(Option<Identity>),
    Capability(Capability),
    /// `DAT_USERINTERFACE`; the client supplies the parent window.
    UserInterface {
        show_ui: u16,
        modal_ui: u16,
    },
    /// `DAT_SETUPMEMXFER`; the proxy reads no request data.
    SetupMemXfer,
    /// `DAT_STATUS`; the proxy reads no request data.
    Status,
    /// `DAT_PENDINGXFERS`; the proxy reads no request data.
    PendingXfers,
    XferGroup(u32),
    /// `DAT_CUSTOMDSDATA` bytes.
    CustomDsData(Vec<u8>),
    /// `DAT_IMAGEINFO`; the proxy reads no request data.
    ImageInfo,
    /// `DAT_IMAGENATIVEXFER`; the proxy reads no request data.
    ImageNativeXfer,
    ImageMemXfer(ImageMemXfer),
    ImageLayout(ImageLayout),
    /// `DAT_SETUPFILEXFER`; the file name is the server's, and the client picks its own local file.
    SetupFileXfer(SetupFileXfer),
    /// `DAT_IMAGEFILEXFER`; the offset of the chunk to return, absent on a frame without one.
    ImageFileXfer {
        offset: Option<u32>,
    },
}

impl RequestBody {
    /// Operation of the request.
    pub fn operation(&self) -> Operation {
        match self {
            Self::Identity(_) => Operation::Identity,
            Self::Capability(_) => Operation::Capability,
            Self::UserInterface { .. } => Operation::UserInterface,
            Self::SetupMemXfer => Operation::SetupMemXfer,
            Self::Status => Operation::Status,
            Self::PendingXfers => Operation::PendingXfers,
            Self::XferGroup(_) => Operation::XferGroup,
            Self::CustomDsData(_) => Operation::CustomDsData,
            Self::ImageInfo => Operation::ImageInfo,
            Self::ImageNativeXfer => Operation::ImageNativeXfer,
            Self::ImageMemXfer(_) => Operation::ImageMemXfer,
            Self::ImageLayout(_) => Operation::ImageLayout,
            Self::SetupFileXfer(_) => Operation::SetupFileXfer,
            Self::ImageFileXfer { .. } => Operation::ImageFileXfer,
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::Identity(identity) => identity.map_or(0, |_| Identity::SIZE),
            Self::Capability(capability) => capability.size(),
            Self::UserInterface { .. } => 2 + 2, // ShowUI, ModalUI
            Self::SetupMemXfer | Self::Status | Self::PendingXfers | Self::ImageInfo | Self::ImageNativeXfer => 0,
            Self::XferGroup(_) => 4, // XferGroup
            Self::CustomDsData(data) => 4 /* InfoLength */ + data.len(),
            Self::ImageMemXfer(_) => ImageMemXfer::SIZE,
            Self::ImageLayout(_) => ImageLayout::SIZE,
            Self::SetupFileXfer(_) => SetupFileXfer::SIZE,
            Self::ImageFileXfer { offset } => offset.map_or(0, |_| 4 /* Offset */),
        }
    }
}

/// A TWAIN request the server forwards: one `DSM_Entry` call on the client's data source manager.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TwainRequest {
    /// The TWAIN message (`MSG_*`).
    pub msg: u16,
    pub body: RequestBody,
}

impl TwainRequest {
    const NAME: &'static str = "TWAIN_REQUEST";

    /// Operation of the request.
    pub fn operation(&self) -> Operation {
        self.body.operation()
    }
}

impl Encode for TwainRequest {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        encode_frame_header(dst, self.operation().request_code(), self.msg, self.size())?;
        match &self.body {
            RequestBody::Identity(identity) => {
                if let Some(identity) = identity {
                    identity.write(dst);
                }
            }
            RequestBody::Capability(capability) => capability.write(dst),
            RequestBody::UserInterface { show_ui, modal_ui } => {
                dst.write_u16(*show_ui);
                dst.write_u16(*modal_ui);
            }
            RequestBody::SetupMemXfer
            | RequestBody::Status
            | RequestBody::PendingXfers
            | RequestBody::ImageInfo
            | RequestBody::ImageNativeXfer => {}
            RequestBody::XferGroup(group) => dst.write_u32(*group),
            RequestBody::CustomDsData(data) => write_counted(dst, "InfoLength", data)?,
            RequestBody::ImageMemXfer(xfer) => xfer.write(dst),
            RequestBody::ImageLayout(layout) => layout.write(dst),
            RequestBody::SetupFileXfer(setup) => setup.write(dst),
            RequestBody::ImageFileXfer { offset } => {
                if let Some(offset) = offset {
                    dst.write_u32(*offset);
                }
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        FRAME_HEADER_SIZE + self.body.size()
    }
}

impl<'de> Decode<'de> for TwainRequest {
    /// Decodes one request frame and consumes exactly `frameLength` bytes.
    ///
    /// Like the proxy, the decoder ignores bytes past the fields it reads, rejects a capability whose items have no size
    /// or do not fit, and requires custom data to fill the rest of the frame exactly.
    /// Unlike the proxy, which reads fixed structures without checking the frame length, it rejects a frame too short for
    /// the structure of its operation.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let (code, msg, mut body) = decode_frame_header(src)?;
        let operation = Operation::from_request_code(code)
            .ok_or_else(|| invalid_field_err!(Self::NAME, "operation", "unknown TWAIN request operation", in: src))?;

        let body = match operation {
            Operation::Identity => {
                RequestBody::Identity((Identity::SIZE <= body.len()).then(|| Identity::read(&mut body)))
            }
            Operation::Capability => RequestBody::Capability(Capability::decode(&mut body, true)?),
            Operation::UserInterface => {
                ensure_size!(ctx: Self::NAME, in: body, size: 2 /* ShowUI */ + 2 /* ModalUI */);
                RequestBody::UserInterface {
                    show_ui: body.read_u16(),
                    modal_ui: body.read_u16(),
                }
            }
            Operation::SetupMemXfer => RequestBody::SetupMemXfer,
            Operation::Status => RequestBody::Status,
            Operation::PendingXfers => RequestBody::PendingXfers,
            Operation::XferGroup => {
                ensure_size!(ctx: Self::NAME, in: body, size: 4 /* XferGroup */);
                RequestBody::XferGroup(body.read_u32())
            }
            Operation::CustomDsData => {
                let data = read_counted(&mut body, "InfoLength")?;
                if !body.is_empty() {
                    return Err(invalid_field_err!(
                        Self::NAME,
                        "InfoLength",
                        "custom data does not fill the frame",
                        in: body
                    ));
                }
                RequestBody::CustomDsData(data)
            }
            Operation::ImageInfo => RequestBody::ImageInfo,
            Operation::ImageNativeXfer => RequestBody::ImageNativeXfer,
            Operation::ImageMemXfer => {
                ensure_size!(ctx: Self::NAME, in: body, size: ImageMemXfer::SIZE);
                RequestBody::ImageMemXfer(ImageMemXfer::read(&mut body))
            }
            Operation::ImageLayout => {
                ensure_size!(ctx: Self::NAME, in: body, size: ImageLayout::SIZE);
                RequestBody::ImageLayout(ImageLayout::read(&mut body))
            }
            Operation::SetupFileXfer => {
                ensure_size!(ctx: Self::NAME, in: body, size: SetupFileXfer::SIZE);
                RequestBody::SetupFileXfer(SetupFileXfer::read(&mut body))
            }
            Operation::ImageFileXfer => RequestBody::ImageFileXfer {
                offset: (4 <= body.len()).then(|| body.read_u32()),
            },
        };

        Ok(Self { msg, body })
    }
}

/// Response data, the structure `DSM_Entry` returned.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ResponseBody {
    Identity(Identity),
    Capability(Capability),
    /// `DAT_USERINTERFACE`, which carries no data.
    UserInterface,
    SetupMemXfer(SetupMemXfer),
    Status(Status),
    PendingXfers(PendingXfers),
    XferGroup(u32),
    /// `DAT_CUSTOMDSDATA` bytes.
    CustomDsData(Vec<u8>),
    ImageInfo(ImageInfo),
    /// `DAT_IMAGENATIVEXFER`: the packed DIB, a `BITMAPINFOHEADER` followed by the palette and the pixels.
    ImageNativeXfer(Vec<u8>),
    /// `DAT_IMAGEMEMXFER`: the transfer fields and the whole transfer buffer.
    ImageMemXfer {
        xfer: ImageMemXfer,
        buffer: Vec<u8>,
    },
    ImageLayout(ImageLayout),
    SetupFileXfer(SetupFileXfer),
    /// `DAT_IMAGEFILEXFER`: the size of the transferred file and one chunk of it at `offset`.
    ImageFileXfer {
        total_size: u32,
        offset: u32,
        chunk: Vec<u8>,
    },
}

impl ResponseBody {
    /// Zeroed data for `operation`, as the proxy returns with `TWRC_FAILURE`.
    pub fn empty(operation: Operation) -> Self {
        match operation {
            Operation::Identity => Self::Identity(Identity::default()),
            Operation::Capability => Self::Capability(Capability::default()),
            Operation::UserInterface => Self::UserInterface,
            Operation::SetupMemXfer => Self::SetupMemXfer(SetupMemXfer::default()),
            Operation::Status => Self::Status(Status::default()),
            Operation::PendingXfers => Self::PendingXfers(PendingXfers::default()),
            Operation::XferGroup => Self::XferGroup(0),
            Operation::CustomDsData => Self::CustomDsData(Vec::new()),
            Operation::ImageInfo => Self::ImageInfo(ImageInfo::default()),
            Operation::ImageNativeXfer => Self::ImageNativeXfer(Vec::new()),
            Operation::ImageMemXfer => Self::ImageMemXfer {
                xfer: ImageMemXfer::default(),
                buffer: Vec::new(),
            },
            Operation::ImageLayout => Self::ImageLayout(ImageLayout::default()),
            Operation::SetupFileXfer => Self::SetupFileXfer(SetupFileXfer::default()),
            Operation::ImageFileXfer => Self::ImageFileXfer {
                total_size: 0,
                offset: 0,
                chunk: Vec::new(),
            },
        }
    }

    /// Operation of the response.
    pub fn operation(&self) -> Operation {
        match self {
            Self::Identity(_) => Operation::Identity,
            Self::Capability(_) => Operation::Capability,
            Self::UserInterface => Operation::UserInterface,
            Self::SetupMemXfer(_) => Operation::SetupMemXfer,
            Self::Status(_) => Operation::Status,
            Self::PendingXfers(_) => Operation::PendingXfers,
            Self::XferGroup(_) => Operation::XferGroup,
            Self::CustomDsData(_) => Operation::CustomDsData,
            Self::ImageInfo(_) => Operation::ImageInfo,
            Self::ImageNativeXfer(_) => Operation::ImageNativeXfer,
            Self::ImageMemXfer { .. } => Operation::ImageMemXfer,
            Self::ImageLayout(_) => Operation::ImageLayout,
            Self::SetupFileXfer(_) => Operation::SetupFileXfer,
            Self::ImageFileXfer { .. } => Operation::ImageFileXfer,
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::Identity(_) => Identity::SIZE,
            Self::Capability(capability) => capability.size(),
            Self::UserInterface => 0,
            Self::SetupMemXfer(_) => SetupMemXfer::SIZE,
            Self::Status(_) => Status::SIZE,
            Self::PendingXfers(_) => PendingXfers::SIZE,
            Self::XferGroup(_) => 4, // XferGroup
            Self::CustomDsData(data) => 4 /* InfoLength */ + data.len(),
            Self::ImageInfo(_) => ImageInfo::SIZE,
            Self::ImageNativeXfer(dib) => dib.len(),
            Self::ImageMemXfer { buffer, .. } => ImageMemXfer::SIZE + buffer.len(),
            Self::ImageLayout(_) => ImageLayout::SIZE,
            Self::SetupFileXfer(_) => SetupFileXfer::SIZE,
            Self::ImageFileXfer { chunk, .. } => {
                4 /* TotalSize */ + 4 /* Offset */ + 4 /* ChunkLength */ + chunk.len()
            }
        }
    }
}

/// The client's answer to a [`TwainRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TwainResponse {
    /// The `DSM_Entry` return code (`TWRC_*`).
    ///
    /// For a successful `MSG_ENABLEDS` user interface request, this is instead the message the data source posted
    /// (`MSG_XFERREADY`, `MSG_CLOSEDSREQ`, or `MSG_CLOSEDSOK`), or `TWRC_SUCCESS` when the client stopped waiting.
    pub return_code: u16,
    pub body: ResponseBody,
}

impl TwainResponse {
    const NAME: &'static str = "TWAIN_RESPONSE";

    /// Creates the `TWRC_FAILURE` response with zeroed data the proxy sends when it cannot run a request.
    pub fn failure(operation: Operation) -> Self {
        Self {
            return_code: TWRC_FAILURE,
            body: ResponseBody::empty(operation),
        }
    }

    /// Operation of the response.
    pub fn operation(&self) -> Operation {
        self.body.operation()
    }
}

impl Encode for TwainResponse {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        encode_frame_header(dst, self.operation().response_code(), self.return_code, self.size())?;
        match &self.body {
            ResponseBody::Identity(identity) => identity.write(dst),
            ResponseBody::Capability(capability) => capability.write(dst),
            ResponseBody::UserInterface => {}
            ResponseBody::SetupMemXfer(setup) => {
                dst.write_u32(setup.min_buf_size);
                dst.write_u32(setup.max_buf_size);
                dst.write_u32(setup.preferred);
            }
            ResponseBody::Status(status) => {
                dst.write_u16(status.condition_code);
                dst.write_u16(status.data);
            }
            ResponseBody::PendingXfers(pending) => {
                dst.write_u16(pending.count);
                dst.write_u32(pending.eoj);
            }
            ResponseBody::XferGroup(group) => dst.write_u32(*group),
            ResponseBody::CustomDsData(data) => write_counted(dst, "InfoLength", data)?,
            ResponseBody::ImageInfo(info) => info.write(dst),
            ResponseBody::ImageNativeXfer(dib) => dst.write_slice(dib),
            ResponseBody::ImageMemXfer { xfer, buffer } => {
                xfer.write(dst);
                dst.write_slice(buffer);
            }
            ResponseBody::ImageLayout(layout) => layout.write(dst),
            ResponseBody::SetupFileXfer(setup) => setup.write(dst),
            ResponseBody::ImageFileXfer {
                total_size,
                offset,
                chunk,
            } => {
                dst.write_u32(*total_size);
                dst.write_u32(*offset);
                write_counted(dst, "ChunkLength", chunk)?;
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        FRAME_HEADER_SIZE + self.body.size()
    }
}

impl<'de> Decode<'de> for TwainResponse {
    /// Decodes one response frame and consumes exactly `frameLength` bytes.
    ///
    /// A capability item type with no known size carries no item bytes, as the proxy serializes it.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let (code, return_code, mut body) = decode_frame_header(src)?;
        let operation = Operation::from_response_code(code)
            .ok_or_else(|| invalid_field_err!(Self::NAME, "operation", "unknown TWAIN response operation", in: src))?;

        let body = match operation {
            Operation::Identity => {
                ensure_size!(ctx: Self::NAME, in: body, size: Identity::SIZE);
                ResponseBody::Identity(Identity::read(&mut body))
            }
            Operation::Capability => ResponseBody::Capability(Capability::decode(&mut body, false)?),
            Operation::UserInterface => ResponseBody::UserInterface,
            Operation::SetupMemXfer => {
                ensure_size!(ctx: Self::NAME, in: body, size: SetupMemXfer::SIZE);
                ResponseBody::SetupMemXfer(SetupMemXfer {
                    min_buf_size: body.read_u32(),
                    max_buf_size: body.read_u32(),
                    preferred: body.read_u32(),
                })
            }
            Operation::Status => {
                ensure_size!(ctx: Self::NAME, in: body, size: Status::SIZE);
                ResponseBody::Status(Status {
                    condition_code: body.read_u16(),
                    data: body.read_u16(),
                })
            }
            Operation::PendingXfers => {
                ensure_size!(ctx: Self::NAME, in: body, size: PendingXfers::SIZE);
                ResponseBody::PendingXfers(PendingXfers {
                    count: body.read_u16(),
                    eoj: body.read_u32(),
                })
            }
            Operation::XferGroup => {
                ensure_size!(ctx: Self::NAME, in: body, size: 4 /* XferGroup */);
                ResponseBody::XferGroup(body.read_u32())
            }
            Operation::CustomDsData => ResponseBody::CustomDsData(read_counted(&mut body, "InfoLength")?),
            Operation::ImageInfo => {
                ensure_size!(ctx: Self::NAME, in: body, size: ImageInfo::SIZE);
                ResponseBody::ImageInfo(ImageInfo::read(&mut body))
            }
            Operation::ImageNativeXfer => ResponseBody::ImageNativeXfer(body.read_remaining().to_vec()),
            Operation::ImageMemXfer => {
                ensure_size!(ctx: Self::NAME, in: body, size: ImageMemXfer::SIZE);
                ResponseBody::ImageMemXfer {
                    xfer: ImageMemXfer::read(&mut body),
                    buffer: body.read_remaining().to_vec(),
                }
            }
            Operation::ImageLayout => {
                ensure_size!(ctx: Self::NAME, in: body, size: ImageLayout::SIZE);
                ResponseBody::ImageLayout(ImageLayout::read(&mut body))
            }
            Operation::SetupFileXfer => {
                ensure_size!(ctx: Self::NAME, in: body, size: SetupFileXfer::SIZE);
                ResponseBody::SetupFileXfer(SetupFileXfer::read(&mut body))
            }
            Operation::ImageFileXfer => {
                ensure_size!(ctx: Self::NAME, in: body, size: 4 /* TotalSize */ + 4 /* Offset */);
                let total_size = body.read_u32();
                let offset = body.read_u32();
                ResponseBody::ImageFileXfer {
                    total_size,
                    offset,
                    chunk: read_counted(&mut body, "ChunkLength")?,
                }
            }
        };

        Ok(Self { return_code, body })
    }
}
