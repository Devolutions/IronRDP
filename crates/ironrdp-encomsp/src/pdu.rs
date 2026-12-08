//! Order codecs for the [MS-RDPEMC] multiparty virtual channel.
//!
//! Every order starts with a Common Order Header (ORDER_HDR) whose `Length` covers the header and the payload.
//! One static virtual channel message can carry several concatenated orders; [`decode_orders`] splits them.
//!
//! Decoders follow the receiver rules of [MS-RDPEMC] section 3.1.5.1: an order whose `Length` is too
//! small for its fields, or larger than the bytes left in the message, is rejected.
//! Bytes past the last field of a known order but within its `Length` are reserved for extensions and ignored,
//! so such an order does not re-encode byte-for-byte.
//!
//! [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use bitflags::bitflags;
use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};
use ironrdp_svc::SvcEncode;

const ORDER_HDR_SIZE: usize = 2 /* Type */ + 2 /* Length */;

const ODTYPE_FILTER_STATE_UPDATED: u16 = 0x0001;
const ODTYPE_APP_REMOVED: u16 = 0x0002;
const ODTYPE_APP_CREATED: u16 = 0x0003;
const ODTYPE_WND_REMOVED: u16 = 0x0004;
const ODTYPE_WND_CREATED: u16 = 0x0005;
const ODTYPE_WND_SHOW: u16 = 0x0006;
const ODTYPE_PARTICIPANT_REMOVED: u16 = 0x0007;
const ODTYPE_PARTICIPANT_CREATED: u16 = 0x0008;
const ODTYPE_PARTICIPANT_CTRL_CHANGED: u16 = 0x0009;
const ODTYPE_GRAPHICS_STREAM_PAUSED: u16 = 0x000A;
const ODTYPE_GRAPHICS_STREAM_RESUMED: u16 = 0x000B;
const ODTYPE_WND_REGION_UPDATE: u16 = 0x000C;
const ODTYPE_PARTICIPANT_CTRL_CHANGE_RESPONSE: u16 = 0x000D;

/// Reads an ORDER_HDR of `order_type` and checks that its `Length` covers `min_size` bytes and fits in `src`.
///
/// Returns the position in `src` where the order ends.
fn decode_order_header(
    src: &mut ReadCursor<'_>,
    ctx: &'static str,
    order_type: u16,
    min_size: usize,
) -> DecodeResult<usize> {
    ensure_size!(ctx: ctx, in: src, size: ORDER_HDR_SIZE);
    let start = src.pos();

    if src.read_u16() != order_type {
        return Err(invalid_field_err!(ctx, "Type", "unexpected order type", in: src));
    }

    let length = usize::from(src.read_u16());
    if length < min_size {
        return Err(invalid_field_err!(ctx, "Length", "order length too small for its fields", in: src));
    }

    // Per the check above: ORDER_HDR_SIZE <= min_size <= length.
    let body_size = length - ORDER_HDR_SIZE;
    ensure_size!(ctx: ctx, in: src, size: body_size);

    // Per the check above: start + length <= src.inner().len().
    Ok(start + length)
}

/// Checks that the fields read so far stay within the order ending at `end`, and skips any reserved bytes left.
fn finish_order(src: &mut ReadCursor<'_>, ctx: &'static str, end: usize) -> DecodeResult<()> {
    let pos = src.pos();
    if end < pos {
        return Err(invalid_field_err!(ctx, "Length", "order fields extend past the order length", in: src));
    }
    src.advance(end - pos);
    Ok(())
}

fn encode_order_header(dst: &mut WriteCursor<'_>, ctx: &'static str, order_type: u16, size: usize) -> EncodeResult<()> {
    let length: u16 = cast_length!(ctx, "Length", size, in: dst)?;
    dst.write_u16(order_type);
    dst.write_u16(length);
    Ok(())
}

/// Error returned when a string has more UTF-16 code units than a [`UnicodeString`] can carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StringTooLongError {
    /// Number of UTF-16 code units in the rejected string.
    pub len: usize,
}

impl fmt::Display for StringTooLongError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "string has {} UTF-16 code units, more than the {} allowed",
            self.len,
            UnicodeString::MAX_LEN
        )
    }
}

impl core::error::Error for StringTooLongError {}

/// [2.2.2] Unicode String (UNICODE_STRING)
///
/// The Unicode String (UNICODE_STRING) packet is used to pack a variable-length Unicode string.
///
/// The decoder keeps the characters preceding the first null, and replaces unpaired surrogates with U+FFFD.
///
/// [2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct UnicodeString {
    value: String,
    /// Number of UTF-16 code units in `value`.
    ///
    /// INVARIANT: `usize::from(cch) <= UnicodeString::MAX_LEN`
    cch: u16,
}

impl UnicodeString {
    const NAME: &'static str = "UNICODE_STRING";

    /// Largest `cchString` value, in UTF-16 code units.
    pub const MAX_LEN: usize = 1024;

    /// Wraps `value`, which must have at most [`Self::MAX_LEN`] UTF-16 code units.
    pub fn new(value: String) -> Result<Self, StringTooLongError> {
        let len = value.encode_utf16().count();
        if Self::MAX_LEN < len {
            return Err(StringTooLongError { len });
        }
        let cch = u16::try_from(len).map_err(|_| StringTooLongError { len })?;
        Ok(Self { value, cch })
    }

    pub fn as_str(&self) -> &str {
        &self.value
    }

    pub fn into_string(self) -> String {
        self.value
    }

    /// Number of UTF-16 code units the string occupies on the wire.
    pub fn len_utf16(&self) -> usize {
        usize::from(self.cch)
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }
}

impl fmt::Display for UnicodeString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.value)
    }
}

impl TryFrom<String> for UnicodeString {
    type Error = StringTooLongError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for UnicodeString {
    type Error = StringTooLongError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(String::from(value))
    }
}

impl Encode for UnicodeString {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(self.cch);
        for unit in self.value.encode_utf16() {
            dst.write_u16(unit);
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        2 /* cchString */ + 2 * usize::from(self.cch) /* String */
    }
}

impl<'de> Decode<'de> for UnicodeString {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 2 /* cchString */);
        let cch = src.read_u16();
        if Self::MAX_LEN < usize::from(cch) {
            return Err(invalid_field_err!(Self::NAME, "cchString", "string too long", in: src));
        }

        let byte_len = 2 * usize::from(cch);
        ensure_size!(ctx: Self::NAME, in: src, size: byte_len);
        let bytes = src.read_slice(byte_len);

        let units = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|&unit| unit != 0);
        let value: String = char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();

        // Each replaced unpaired surrogate is one code unit, so the length never grows past `cch`.
        let len = value.encode_utf16().count();
        let cch =
            u16::try_from(len).map_err(|_| invalid_field_err!(Self::NAME, "String", "string too long", in: src))?;

        Ok(Self { value, cch })
    }
}

/// Decodes the trailing UNICODE_STRING of an order, which Windows treats as optional when no byte is left for it.
fn decode_optional_name(src: &mut ReadCursor<'_>, end: usize) -> DecodeResult<UnicodeString> {
    if src.pos() == end {
        Ok(UnicodeString::default())
    } else {
        UnicodeString::decode(src)
    }
}

bitflags! {
    /// `Flags` of the [`FilterStateUpdatedPdu`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct FilterFlags: u8 {
        /// FILTER_ENABLED: the filter is enabled.
        const ENABLED = 0x01;
    }
}

bitflags! {
    /// `Flags` of the [`ApplicationCreatedPdu`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct ApplicationFlags: u16 {
        /// APPLICATION_SHARED: the application is shared.
        const SHARED = 0x0001;
    }
}

bitflags! {
    /// `Flags` of the [`WindowCreatedPdu`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct WindowFlags: u16 {
        /// WINDOW_SHARED: the window is shared.
        const SHARED = 0x0001;
    }
}

bitflags! {
    /// `Flags` of the [`ParticipantCreatedPdu`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct ParticipantFlags: u16 {
        /// MAY_VIEW: the participant has permission to view the shared desktop.
        const MAY_VIEW = 0x0001;
        /// MAY_INTERACT: the participant has permission to interact with the shared desktop.
        const MAY_INTERACT = 0x0002;
        /// IS_PARTICIPANT: the order describes the participant receiving it.
        const IS_PARTICIPANT = 0x0004;
    }
}

bitflags! {
    /// `Flags` of the [`ChangeParticipantControlLevelPdu`] and [`ChangeParticipantControlLevelResponsePdu`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct ControlLevelFlags: u16 {
        /// REQUEST_VIEW: the participant is requesting view permission.
        const REQUEST_VIEW = 0x0001;
        /// REQUEST_INTERACT: the participant is requesting interact permission.
        const REQUEST_INTERACT = 0x0002;
        /// ALLOW_CONTROL_REQUESTS: the participant is requesting that "permission request" be allowed.
        const ALLOW_CONTROL_REQUESTS = 0x0008;
    }
}

/// `DiscType` of the [`ParticipantRemovedPdu`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisconnectType(pub u32);

impl DisconnectType {
    /// PARTICIPANT_DISCONNECT_REASON_APP: the disconnect was initiated by the host.
    pub const HOST: Self = Self(0x0000_0000);
    /// PARTICIPANT_DISCONNECT_REASON_CLI: the disconnect was initiated by the participant.
    pub const PARTICIPANT: Self = Self(0x0000_0002);
}

/// [2.2.3.1] Filter-Updated PDU (OD_FILTER_STATE_UPDATED)
///
/// The Filter-Updated PDU (OD_FILTER_STATE_UPDATED) is used to inform the participants whether application
/// filtering is enabled.
///
/// [2.2.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilterStateUpdatedPdu {
    pub flags: FilterFlags,
}

impl FilterStateUpdatedPdu {
    const NAME: &'static str = "OD_FILTER_STATE_UPDATED";
    const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE + 1 /* Flags */;
}

impl Encode for FilterStateUpdatedPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        encode_order_header(dst, Self::NAME, ODTYPE_FILTER_STATE_UPDATED, self.size())?;
        dst.write_u8(self.flags.bits());
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

impl<'de> Decode<'de> for FilterStateUpdatedPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let end = decode_order_header(src, Self::NAME, ODTYPE_FILTER_STATE_UPDATED, Self::FIXED_PART_SIZE)?;
        let flags = FilterFlags::from_bits_retain(src.read_u8());
        finish_order(src, Self::NAME, end)?;
        Ok(Self { flags })
    }
}

/// [2.2.3.2] Application-Created PDU (OD_APP_CREATED)
///
/// The Application-Created PDU (OD_APP_CREATED) is sent by the sharing manager to notify participants of newly
/// created applications or other changes in application information.
///
/// A missing `Name` decodes as an empty string, as Windows does not require it.
///
/// [2.2.3.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicationCreatedPdu {
    pub flags: ApplicationFlags,
    pub app_id: u32,
    pub name: UnicodeString,
}

impl ApplicationCreatedPdu {
    const NAME: &'static str = "OD_APP_CREATED";
    const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE + 2 /* Flags */ + 4 /* AppId */;
}

impl Encode for ApplicationCreatedPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        encode_order_header(dst, Self::NAME, ODTYPE_APP_CREATED, self.size())?;
        dst.write_u16(self.flags.bits());
        dst.write_u32(self.app_id);
        self.name.encode(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.name.size() /* Name */
    }
}

impl<'de> Decode<'de> for ApplicationCreatedPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let end = decode_order_header(src, Self::NAME, ODTYPE_APP_CREATED, Self::FIXED_PART_SIZE)?;
        let flags = ApplicationFlags::from_bits_retain(src.read_u16());
        let app_id = src.read_u32();
        let name = decode_optional_name(src, end)?;
        finish_order(src, Self::NAME, end)?;
        Ok(Self { flags, app_id, name })
    }
}

/// [2.2.3.3] Application-Removed PDU (OD_APP_REMOVED)
///
/// The Application-Removed PDU (OD_APP_REMOVED) is sent by the sharing manager to notify participants that an
/// application MUST be removed from their application lists.
///
/// [2.2.3.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplicationRemovedPdu {
    pub app_id: u32,
}

impl ApplicationRemovedPdu {
    const NAME: &'static str = "OD_APP_REMOVED";
    const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE + 4 /* AppId */;
}

impl Encode for ApplicationRemovedPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        encode_order_header(dst, Self::NAME, ODTYPE_APP_REMOVED, self.size())?;
        dst.write_u32(self.app_id);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

impl<'de> Decode<'de> for ApplicationRemovedPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let end = decode_order_header(src, Self::NAME, ODTYPE_APP_REMOVED, Self::FIXED_PART_SIZE)?;
        let app_id = src.read_u32();
        finish_order(src, Self::NAME, end)?;
        Ok(Self { app_id })
    }
}

/// [2.2.3.4] Window-Created PDU (OD_WND_CREATED)
///
/// The Window-Created PDU (OD_WND_CREATED) is sent by the sharing manager to notify participants that a window was
/// created or updated.
///
/// A missing `Name` decodes as an empty string, as Windows does not require it.
///
/// [2.2.3.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowCreatedPdu {
    pub flags: WindowFlags,
    pub app_id: u32,
    pub wnd_id: u32,
    pub name: UnicodeString,
}

impl WindowCreatedPdu {
    const NAME: &'static str = "OD_WND_CREATED";
    const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE + 2 /* Flags */ + 4 /* AppId */ + 4 /* WndId */;
}

impl Encode for WindowCreatedPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        encode_order_header(dst, Self::NAME, ODTYPE_WND_CREATED, self.size())?;
        dst.write_u16(self.flags.bits());
        dst.write_u32(self.app_id);
        dst.write_u32(self.wnd_id);
        self.name.encode(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.name.size() /* Name */
    }
}

impl<'de> Decode<'de> for WindowCreatedPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let end = decode_order_header(src, Self::NAME, ODTYPE_WND_CREATED, Self::FIXED_PART_SIZE)?;
        let flags = WindowFlags::from_bits_retain(src.read_u16());
        let app_id = src.read_u32();
        let wnd_id = src.read_u32();
        let name = decode_optional_name(src, end)?;
        finish_order(src, Self::NAME, end)?;
        Ok(Self {
            flags,
            app_id,
            wnd_id,
            name,
        })
    }
}

/// Body shared by the orders that carry only a 32-bit window identifier after the header.
macro_rules! id_order {
    (
        $(#[$meta:meta])*
        $ty:ident, $field:ident, $order_type:expr, $name:literal
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $ty {
            pub $field: u32,
        }

        impl $ty {
            const NAME: &'static str = $name;
            const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE + 4 /* WndId */;
        }

        impl Encode for $ty {
            fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
                ensure_size!(in: dst, size: self.size());
                encode_order_header(dst, Self::NAME, $order_type, self.size())?;
                dst.write_u32(self.$field);
                Ok(())
            }

            fn name(&self) -> &'static str {
                Self::NAME
            }

            fn size(&self) -> usize {
                Self::FIXED_PART_SIZE
            }
        }

        impl<'de> Decode<'de> for $ty {
            fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
                let end = decode_order_header(src, Self::NAME, $order_type, Self::FIXED_PART_SIZE)?;
                let $field = src.read_u32();
                finish_order(src, Self::NAME, end)?;
                Ok(Self { $field })
            }
        }
    };
}

id_order! {
    /// [2.2.3.5] Window-Removed PDU (OD_WND_REMOVED)
    ///
    /// The Window-Removed PDU (OD_WND_REMOVED) is sent by the sharing manager to notify participants that a window
    /// SHOULD be removed from their window lists.
    ///
    /// [2.2.3.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
    WindowRemovedPdu, wnd_id, ODTYPE_WND_REMOVED, "OD_WND_REMOVED"
}

id_order! {
    /// [2.2.3.6] Show Window PDU (OD_WND_SHOW)
    ///
    /// The Show Window PDU (OD_WND_SHOW) is sent by a participant to request that the sharing manager display one of
    /// the shared windows.
    ///
    /// [2.2.3.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
    ShowWindowPdu, wnd_id, ODTYPE_WND_SHOW, "OD_WND_SHOW"
}

/// [2.2.3.7] Window Region Update PDU (OD_WND_REGION_UPDATE)
///
/// The Window Region Update PDU (OD_WND_REGION_UPDATE) MAY be used by the sharing manager to inform the participants
/// that the size of an application window has changed.
///
/// `right` and `bottom` are inclusive bounds.
///
/// [2.2.3.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowRegionUpdatePdu {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl WindowRegionUpdatePdu {
    const NAME: &'static str = "OD_WND_REGION_UPDATE";
    const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE + 4 /* left */ + 4 /* top */ + 4 /* right */ + 4 /* bottom */;
}

impl Encode for WindowRegionUpdatePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        encode_order_header(dst, Self::NAME, ODTYPE_WND_REGION_UPDATE, self.size())?;
        dst.write_u32(self.left);
        dst.write_u32(self.top);
        dst.write_u32(self.right);
        dst.write_u32(self.bottom);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

impl<'de> Decode<'de> for WindowRegionUpdatePdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let end = decode_order_header(src, Self::NAME, ODTYPE_WND_REGION_UPDATE, Self::FIXED_PART_SIZE)?;
        let left = src.read_u32();
        let top = src.read_u32();
        let right = src.read_u32();
        let bottom = src.read_u32();
        finish_order(src, Self::NAME, end)?;
        Ok(Self {
            left,
            top,
            right,
            bottom,
        })
    }
}

/// [2.2.4.1] Participant-Created PDU (OD_PARTICIPANT_CREATED)
///
/// The Participant-Created PDU (OD_PARTICIPANT_CREATED) is used by the sharing manager to notify participants that a
/// new participant is now receiving the shared desktop. It is also used to notify participants when the control
/// level of a participant has changed.
///
/// [2.2.4.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantCreatedPdu {
    pub participant_id: u32,
    pub group_id: u32,
    pub flags: ParticipantFlags,
    pub friendly_name: UnicodeString,
}

impl ParticipantCreatedPdu {
    const NAME: &'static str = "OD_PARTICIPANT_CREATED";
    const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE + 4 /* ParticipantId */ + 4 /* GroupId */ + 2 /* Flags */;
    /// Unlike the application and window names, `FriendlyName` is required ([MS-RDPEMC] 3.2.5.2.1), so the
    /// order must hold at least its `cchString`.
    ///
    /// [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
    const MIN_SIZE: usize = Self::FIXED_PART_SIZE + 2 /* cchString */;
}

impl Encode for ParticipantCreatedPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        encode_order_header(dst, Self::NAME, ODTYPE_PARTICIPANT_CREATED, self.size())?;
        dst.write_u32(self.participant_id);
        dst.write_u32(self.group_id);
        dst.write_u16(self.flags.bits());
        self.friendly_name.encode(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.friendly_name.size() /* FriendlyName */
    }
}

impl<'de> Decode<'de> for ParticipantCreatedPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let end = decode_order_header(src, Self::NAME, ODTYPE_PARTICIPANT_CREATED, Self::MIN_SIZE)?;
        let participant_id = src.read_u32();
        let group_id = src.read_u32();
        let flags = ParticipantFlags::from_bits_retain(src.read_u16());
        let friendly_name = UnicodeString::decode(src)?;
        finish_order(src, Self::NAME, end)?;
        Ok(Self {
            participant_id,
            group_id,
            flags,
            friendly_name,
        })
    }
}

/// [2.2.4.2] Participant-Removed PDU (OD_PARTICIPANT_REMOVED)
///
/// The Participant-Removed PDU (OD_PARTICIPANT_REMOVED) is used by the sharing manager to inform the participants
/// that a participant SHOULD be removed from the participant list.
///
/// [2.2.4.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParticipantRemovedPdu {
    pub participant_id: u32,
    pub disc_type: DisconnectType,
    /// Reason for the disconnect: S_OK, a Win32 error code (0x8007xxxx), or another HRESULT.
    pub disc_code: u32,
}

impl ParticipantRemovedPdu {
    const NAME: &'static str = "OD_PARTICIPANT_REMOVED";
    const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE + 4 /* ParticipantId */ + 4 /* DiscType */ + 4 /* DiscCode */;
}

impl Encode for ParticipantRemovedPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        encode_order_header(dst, Self::NAME, ODTYPE_PARTICIPANT_REMOVED, self.size())?;
        dst.write_u32(self.participant_id);
        dst.write_u32(self.disc_type.0);
        dst.write_u32(self.disc_code);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

impl<'de> Decode<'de> for ParticipantRemovedPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let end = decode_order_header(src, Self::NAME, ODTYPE_PARTICIPANT_REMOVED, Self::FIXED_PART_SIZE)?;
        let participant_id = src.read_u32();
        let disc_type = DisconnectType(src.read_u32());
        let disc_code = src.read_u32();
        finish_order(src, Self::NAME, end)?;
        Ok(Self {
            participant_id,
            disc_type,
            disc_code,
        })
    }
}

/// [2.2.4.3] Change Participant Control Level PDU (OD_PARTICIPANT_CTRL_CHANGE)
///
/// The Change Participant Control Level PDU (OD_PARTICIPANT_CTRL_CHANGE) is sent by a participant to request a
/// different control level.
///
/// [2.2.4.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeParticipantControlLevelPdu {
    pub flags: ControlLevelFlags,
    pub participant_id: u32,
}

impl ChangeParticipantControlLevelPdu {
    const NAME: &'static str = "OD_PARTICIPANT_CTRL_CHANGE";
    const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE + 2 /* Flags */ + 4 /* ParticipantId */;
}

impl Encode for ChangeParticipantControlLevelPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        encode_order_header(dst, Self::NAME, ODTYPE_PARTICIPANT_CTRL_CHANGED, self.size())?;
        dst.write_u16(self.flags.bits());
        dst.write_u32(self.participant_id);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

impl<'de> Decode<'de> for ChangeParticipantControlLevelPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let end = decode_order_header(src, Self::NAME, ODTYPE_PARTICIPANT_CTRL_CHANGED, Self::FIXED_PART_SIZE)?;
        let flags = ControlLevelFlags::from_bits_retain(src.read_u16());
        let participant_id = src.read_u32();
        finish_order(src, Self::NAME, end)?;
        Ok(Self { flags, participant_id })
    }
}

/// [2.2.4.4] Change Participant Control Level Response PDU (OD_PARTICIPANT_CTRL_CHANGE_RESPONSE)
///
/// The Change Participant Control Level Response PDU (OD_PARTICIPANT_CTRL_CHANGE_RESPONSE) is sent by the sharing
/// manager to specify a reason for which the participant control level change request was either accepted or
/// rejected.
///
/// [2.2.4.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeParticipantControlLevelResponsePdu {
    pub flags: ControlLevelFlags,
    pub participant_id: u32,
    pub reason_code: u32,
}

impl ChangeParticipantControlLevelResponsePdu {
    const NAME: &'static str = "OD_PARTICIPANT_CTRL_CHANGE_RESPONSE";
    const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE + 2 /* Flags */ + 4 /* ParticipantId */ + 4 /* ReasonCode */;
}

impl Encode for ChangeParticipantControlLevelResponsePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        encode_order_header(dst, Self::NAME, ODTYPE_PARTICIPANT_CTRL_CHANGE_RESPONSE, self.size())?;
        dst.write_u16(self.flags.bits());
        dst.write_u32(self.participant_id);
        dst.write_u32(self.reason_code);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

impl<'de> Decode<'de> for ChangeParticipantControlLevelResponsePdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let end = decode_order_header(
            src,
            Self::NAME,
            ODTYPE_PARTICIPANT_CTRL_CHANGE_RESPONSE,
            Self::FIXED_PART_SIZE,
        )?;
        let flags = ControlLevelFlags::from_bits_retain(src.read_u16());
        let participant_id = src.read_u32();
        let reason_code = src.read_u32();
        finish_order(src, Self::NAME, end)?;
        Ok(Self {
            flags,
            participant_id,
            reason_code,
        })
    }
}

/// Body shared by the orders that carry nothing after the header.
macro_rules! empty_order {
    (
        $(#[$meta:meta])*
        $ty:ident, $order_type:expr, $name:literal
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $ty;

        impl $ty {
            const NAME: &'static str = $name;
            const FIXED_PART_SIZE: usize = ORDER_HDR_SIZE;
        }

        impl Encode for $ty {
            fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
                ensure_size!(in: dst, size: self.size());
                encode_order_header(dst, Self::NAME, $order_type, self.size())
            }

            fn name(&self) -> &'static str {
                Self::NAME
            }

            fn size(&self) -> usize {
                Self::FIXED_PART_SIZE
            }
        }

        impl<'de> Decode<'de> for $ty {
            fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
                let end = decode_order_header(src, Self::NAME, $order_type, Self::FIXED_PART_SIZE)?;
                finish_order(src, Self::NAME, end)?;
                Ok(Self)
            }
        }
    };
}

empty_order! {
    /// [2.2.5.1] Graphics Stream-Paused PDU (OD_GRAPHICS_STREAM_PAUSED)
    ///
    /// The Graphics Stream-Paused PDU (OD_GRAPHICS_STREAM_PAUSED) is used by the sharing manager to inform the
    /// participants that sharing is suspended.
    ///
    /// [2.2.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
    GraphicsStreamPausedPdu, ODTYPE_GRAPHICS_STREAM_PAUSED, "OD_GRAPHICS_STREAM_PAUSED"
}

empty_order! {
    /// [2.2.5.2] Graphics Stream-Resumed PDU (OD_GRAPHICS_STREAM_RESUMED)
    ///
    /// The Graphics Stream-Resumed PDU (OD_GRAPHICS_STREAM_RESUMED) is used by the sharing manager to inform the
    /// participants that desktop sharing has resumed.
    ///
    /// [2.2.5.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
    GraphicsStreamResumedPdu, ODTYPE_GRAPHICS_STREAM_RESUMED, "OD_GRAPHICS_STREAM_RESUMED"
}

/// Order whose type this crate does not know.
///
/// [MS-RDPEMC] section 1.7 lets either side add optional orders, and receivers ignore unknown types.
///
/// [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownOrder {
    pub order_type: u16,
    /// Bytes following the ORDER_HDR, as covered by its `Length`.
    pub payload: Vec<u8>,
}

impl UnknownOrder {
    const NAME: &'static str = "UnknownOrder";
}

impl Encode for UnknownOrder {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        encode_order_header(dst, Self::NAME, self.order_type, self.size())?;
        dst.write_slice(&self.payload);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        ORDER_HDR_SIZE + self.payload.len() /* payload */
    }
}

impl<'de> Decode<'de> for UnknownOrder {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: ORDER_HDR_SIZE);
        let order_type = src.peek_u16();
        let end = decode_order_header(src, Self::NAME, order_type, ORDER_HDR_SIZE)?;
        // Per decode_order_header: src.pos() <= end <= src.inner().len().
        let payload = src.read_slice(end - src.pos()).to_vec();
        Ok(Self { order_type, payload })
    }
}

/// Any order of the multiparty virtual channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncomspOrder {
    FilterStateUpdated(FilterStateUpdatedPdu),
    ApplicationCreated(ApplicationCreatedPdu),
    ApplicationRemoved(ApplicationRemovedPdu),
    WindowCreated(WindowCreatedPdu),
    WindowRemoved(WindowRemovedPdu),
    ShowWindow(ShowWindowPdu),
    WindowRegionUpdate(WindowRegionUpdatePdu),
    ParticipantCreated(ParticipantCreatedPdu),
    ParticipantRemoved(ParticipantRemovedPdu),
    ChangeParticipantControlLevel(ChangeParticipantControlLevelPdu),
    ChangeParticipantControlLevelResponse(ChangeParticipantControlLevelResponsePdu),
    GraphicsStreamPaused(GraphicsStreamPausedPdu),
    GraphicsStreamResumed(GraphicsStreamResumedPdu),
    Unknown(UnknownOrder),
}

impl EncomspOrder {
    const NAME: &'static str = "EncomspOrder";

    /// The ORDER_HDR `Type` value of this order.
    pub fn order_type(&self) -> u16 {
        match self {
            Self::FilterStateUpdated(_) => ODTYPE_FILTER_STATE_UPDATED,
            Self::ApplicationCreated(_) => ODTYPE_APP_CREATED,
            Self::ApplicationRemoved(_) => ODTYPE_APP_REMOVED,
            Self::WindowCreated(_) => ODTYPE_WND_CREATED,
            Self::WindowRemoved(_) => ODTYPE_WND_REMOVED,
            Self::ShowWindow(_) => ODTYPE_WND_SHOW,
            Self::WindowRegionUpdate(_) => ODTYPE_WND_REGION_UPDATE,
            Self::ParticipantCreated(_) => ODTYPE_PARTICIPANT_CREATED,
            Self::ParticipantRemoved(_) => ODTYPE_PARTICIPANT_REMOVED,
            Self::ChangeParticipantControlLevel(_) => ODTYPE_PARTICIPANT_CTRL_CHANGED,
            Self::ChangeParticipantControlLevelResponse(_) => ODTYPE_PARTICIPANT_CTRL_CHANGE_RESPONSE,
            Self::GraphicsStreamPaused(_) => ODTYPE_GRAPHICS_STREAM_PAUSED,
            Self::GraphicsStreamResumed(_) => ODTYPE_GRAPHICS_STREAM_RESUMED,
            Self::Unknown(order) => order.order_type,
        }
    }

    fn as_encode(&self) -> &dyn Encode {
        match self {
            Self::FilterStateUpdated(pdu) => pdu,
            Self::ApplicationCreated(pdu) => pdu,
            Self::ApplicationRemoved(pdu) => pdu,
            Self::WindowCreated(pdu) => pdu,
            Self::WindowRemoved(pdu) => pdu,
            Self::ShowWindow(pdu) => pdu,
            Self::WindowRegionUpdate(pdu) => pdu,
            Self::ParticipantCreated(pdu) => pdu,
            Self::ParticipantRemoved(pdu) => pdu,
            Self::ChangeParticipantControlLevel(pdu) => pdu,
            Self::ChangeParticipantControlLevelResponse(pdu) => pdu,
            Self::GraphicsStreamPaused(pdu) => pdu,
            Self::GraphicsStreamResumed(pdu) => pdu,
            Self::Unknown(order) => order,
        }
    }
}

impl Encode for EncomspOrder {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        self.as_encode().encode(dst)
    }

    fn name(&self) -> &'static str {
        self.as_encode().name()
    }

    fn size(&self) -> usize {
        self.as_encode().size()
    }
}

impl<'de> Decode<'de> for EncomspOrder {
    /// Decodes one order; an order of unknown type decodes as [`EncomspOrder::Unknown`].
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: ORDER_HDR_SIZE);
        let order = match src.peek_u16() {
            ODTYPE_FILTER_STATE_UPDATED => Self::FilterStateUpdated(FilterStateUpdatedPdu::decode(src)?),
            ODTYPE_APP_REMOVED => Self::ApplicationRemoved(ApplicationRemovedPdu::decode(src)?),
            ODTYPE_APP_CREATED => Self::ApplicationCreated(ApplicationCreatedPdu::decode(src)?),
            ODTYPE_WND_REMOVED => Self::WindowRemoved(WindowRemovedPdu::decode(src)?),
            ODTYPE_WND_CREATED => Self::WindowCreated(WindowCreatedPdu::decode(src)?),
            ODTYPE_WND_SHOW => Self::ShowWindow(ShowWindowPdu::decode(src)?),
            ODTYPE_PARTICIPANT_REMOVED => Self::ParticipantRemoved(ParticipantRemovedPdu::decode(src)?),
            ODTYPE_PARTICIPANT_CREATED => Self::ParticipantCreated(ParticipantCreatedPdu::decode(src)?),
            ODTYPE_PARTICIPANT_CTRL_CHANGED => {
                Self::ChangeParticipantControlLevel(ChangeParticipantControlLevelPdu::decode(src)?)
            }
            ODTYPE_GRAPHICS_STREAM_PAUSED => Self::GraphicsStreamPaused(GraphicsStreamPausedPdu::decode(src)?),
            ODTYPE_GRAPHICS_STREAM_RESUMED => Self::GraphicsStreamResumed(GraphicsStreamResumedPdu::decode(src)?),
            ODTYPE_WND_REGION_UPDATE => Self::WindowRegionUpdate(WindowRegionUpdatePdu::decode(src)?),
            ODTYPE_PARTICIPANT_CTRL_CHANGE_RESPONSE => {
                Self::ChangeParticipantControlLevelResponse(ChangeParticipantControlLevelResponsePdu::decode(src)?)
            }
            _ => Self::Unknown(UnknownOrder::decode(src)?),
        };
        Ok(order)
    }
}

macro_rules! impl_from_pdu {
    ($($variant:ident($ty:ty)),+ $(,)?) => {
        $(
            impl From<$ty> for EncomspOrder {
                fn from(pdu: $ty) -> Self {
                    Self::$variant(pdu)
                }
            }

            impl SvcEncode for $ty {}
        )+
    };
}

impl_from_pdu! {
    FilterStateUpdated(FilterStateUpdatedPdu),
    ApplicationCreated(ApplicationCreatedPdu),
    ApplicationRemoved(ApplicationRemovedPdu),
    WindowCreated(WindowCreatedPdu),
    WindowRemoved(WindowRemovedPdu),
    ShowWindow(ShowWindowPdu),
    WindowRegionUpdate(WindowRegionUpdatePdu),
    ParticipantCreated(ParticipantCreatedPdu),
    ParticipantRemoved(ParticipantRemovedPdu),
    ChangeParticipantControlLevel(ChangeParticipantControlLevelPdu),
    ChangeParticipantControlLevelResponse(ChangeParticipantControlLevelResponsePdu),
    GraphicsStreamPaused(GraphicsStreamPausedPdu),
    GraphicsStreamResumed(GraphicsStreamResumedPdu),
    Unknown(UnknownOrder),
}

impl SvcEncode for EncomspOrder {}

/// Orders concatenated into one static virtual channel message ([MS-RDPEMC] section 3.1.5.1).
///
/// Decoding consumes the whole input and fails if any order is malformed.
///
/// [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrderBatch {
    pub orders: Vec<EncomspOrder>,
}

impl OrderBatch {
    const NAME: &'static str = "OrderBatch";
}

impl Encode for OrderBatch {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        for order in &self.orders {
            order.encode(dst)?;
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        self.orders.iter().map(Encode::size).sum()
    }
}

impl<'de> Decode<'de> for OrderBatch {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let mut orders = Vec::new();
        while !src.is_empty() {
            orders.push(EncomspOrder::decode(src)?);
        }
        Ok(Self { orders })
    }
}

impl SvcEncode for OrderBatch {}

/// Decodes every order of one static virtual channel message.
pub fn decode_orders(payload: &[u8]) -> DecodeResult<Vec<EncomspOrder>> {
    ironrdp_core::decode::<OrderBatch>(payload).map(|batch| batch.orders)
}
