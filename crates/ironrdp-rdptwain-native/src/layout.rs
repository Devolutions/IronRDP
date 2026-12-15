//! Conversions between the channel's TWAIN structures and the ones `DSM_Entry` takes in memory.
//!
//! In memory TWAIN structures are 2-byte packed, as on the wire, so most of them have the same bytes in both places.
//! They differ where memory holds a handle or a pointer, which the wire replaces with the data it refers to, and in
//! `TW_IMAGEINFO`, whose wire layout moves `BitsPerPixel` before `BitsPerSample` ([`PROTOCOL.md`]).
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdptwain/PROTOCOL.md#bodies

use ironrdp_core::{decode, encode_vec};
use ironrdp_rdptwain::twain::{
    Capability, Container, FRAME_HEADER_SIZE, ImageInfo, Operation, RequestBody, TWON_ARRAY, TWON_ENUMERATION,
    TWON_ONEVALUE, TWON_RANGE, TwainRequest, TwainResponse, item_size,
};

/// Size of `TW_IMAGEINFO`, the same in memory and on the wire.
pub const IMAGE_INFO_SIZE: usize = ImageInfo::SIZE;

/// Offset of `SamplesPerPixel` in `TW_IMAGEINFO`, after the resolutions and the image size.
const SAMPLES_PER_PIXEL_OFFSET: usize = 4 /* XResolution */ + 4 /* YResolution */ + 4 /* ImageWidth */ + 4 /* ImageLength */;
/// Size of the fixed part of `TW_ONEVALUE`: `ItemType` and a 32-bit `Item` slot.
const ONE_VALUE_SLOT: usize = 4 /* Item */;

/// Returns the body of `request` as the channel sends it, without the frame header.
///
/// For identities, layouts, file transfer setups and the other structures without a handle, these are the bytes
/// `DSM_Entry` takes.
pub fn request_body(request: &TwainRequest) -> Vec<u8> {
    match encode_vec(request) {
        Ok(mut frame) => frame.split_off(FRAME_HEADER_SIZE),
        Err(_) => Vec::new(),
    }
}

/// Builds the response for `operation` whose body has the bytes `body`, or `None` when they do not decode.
pub fn response_from_body(operation: Operation, return_code: u16, body: &[u8]) -> Option<TwainResponse> {
    let frame_length = u32::try_from(FRAME_HEADER_SIZE + body.len()).ok()?;
    let mut frame = Vec::with_capacity(FRAME_HEADER_SIZE + body.len());
    frame.extend_from_slice(&operation.response_code().to_le_bytes());
    frame.extend_from_slice(&return_code.to_le_bytes());
    frame.extend_from_slice(&frame_length.to_le_bytes());
    frame.extend_from_slice(body);
    decode(&frame).ok()
}

/// Reorders an in-memory `TW_IMAGEINFO` into its wire layout, which puts `BitsPerPixel` before `BitsPerSample`.
pub fn image_info_to_wire(native: &[u8]) -> Option<[u8; IMAGE_INFO_SIZE]> {
    let native: &[u8; IMAGE_INFO_SIZE] = native.get(..IMAGE_INFO_SIZE)?.try_into().ok()?;
    let mut wire = *native;
    let bits_per_sample = SAMPLES_PER_PIXEL_OFFSET + 2;
    let bits_per_pixel = bits_per_sample + 8 * 2;
    wire[bits_per_sample..bits_per_sample + 2].copy_from_slice(&native[bits_per_pixel..bits_per_pixel + 2]);
    wire[bits_per_sample + 2..bits_per_pixel + 2].copy_from_slice(&native[bits_per_sample..bits_per_pixel]);
    Some(wire)
}

/// Returns the bytes of the container memory `hContainer` points to for `capability`, or `None` for a container type
/// without one, such as `TWON_DONTCARE16` in a `MSG_GET` request.
///
/// Arrays, enumerations and ranges have their wire bytes in memory. A `TW_ONEVALUE` holds its item in a 32-bit slot,
/// or in as many bytes as a larger item needs.
pub fn container_to_native(capability: &Capability) -> Option<Vec<u8>> {
    let wire = request_body(&TwainRequest {
        msg: 0,
        body: RequestBody::Capability(capability.clone()),
    });
    let container = wire.get(2 /* Cap */ + 2 /* ConType */..)?;
    match &capability.container {
        Container::Other(_) => None,
        Container::OneValue { item, .. } => {
            let mut native = container.to_vec();
            native.resize(2 /* ItemType */ + item.len().max(ONE_VALUE_SLOT), 0);
            Some(native)
        }
        Container::Array { .. } | Container::Enumeration { .. } | Container::Range(_) => Some(container.to_vec()),
    }
}

/// Builds the wire capability `cap` from container memory of type `con_type`.
///
/// `native` holds the bytes of the container memory. A container that does not fit them yields the capability the
/// proxy answers a failure with: `Cap` 0 and `ConType` 0.
pub fn capability_from_native(cap: u16, con_type: u16, native: Option<&[u8]>) -> Capability {
    let failure = Capability::default();
    let mut wire = Vec::new();
    wire.extend_from_slice(&cap.to_le_bytes());
    wire.extend_from_slice(&con_type.to_le_bytes());
    let native = native.unwrap_or_default();
    let item_type = || native.get(..2).map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
    let container_size = match con_type {
        TWON_ONEVALUE => {
            let Some(item_type) = item_type() else {
                return failure;
            };
            let item = item_size(item_type);
            if native.len() < 2 + item.max(ONE_VALUE_SLOT) {
                return failure;
            }
            2 /* ItemType */ + item
        }
        TWON_ARRAY | TWON_ENUMERATION => {
            let header = if con_type == TWON_ARRAY {
                2 /* ItemType */ + 4 /* NumItems */
            } else {
                2 /* ItemType */ + 4 /* NumItems */ + 4 /* CurrentIndex */ + 4 /* DefaultIndex */
            };
            let (Some(item_type), Some(count)) = (item_type(), native.get(2..6)) else {
                return failure;
            };
            let count = u32::from_le_bytes([count[0], count[1], count[2], count[3]]);
            let items = usize::try_from(count)
                .ok()
                .and_then(|count| count.checked_mul(item_size(item_type)));
            match items.and_then(|items| items.checked_add(header)) {
                Some(size) => size,
                None => return failure,
            }
        }
        TWON_RANGE => {
            2 /* ItemType */
                + 4 /* MinValue */
                + 4 /* MaxValue */
                + 4 /* StepSize */
                + 4 /* DefaultValue */
                + 4 /* CurrentValue */
        }
        _ => 0,
    };
    let Some(container) = native.get(..container_size) else {
        return failure;
    };
    wire.extend_from_slice(container);
    match response_from_body(Operation::Capability, 0, &wire).map(|response| response.body) {
        Some(ironrdp_rdptwain::twain::ResponseBody::Capability(capability)) => capability,
        _ => failure,
    }
}

/// Returns the length of the packed DIB at the start of `dib`, at most `dib.len()`.
///
/// A packed DIB is a `BITMAPINFOHEADER`, its color masks or palette, and the pixels.
/// The palette has `biClrUsed` entries, or `1 << biBitCount` when that is 0, and only for 8 bits per pixel or fewer
/// ([`PROTOCOL.md`]). When `biSizeImage` is 0, as it may be for uncompressed bitmaps, the pixel size is computed from the
/// dimensions, so that the image is not sent without its pixels.
///
/// [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdptwain/PROTOCOL.md#native-image-transfer
pub fn packed_dib_len(dib: &[u8]) -> Option<usize> {
    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;

    let u32_at = |offset: usize| {
        dib.get(offset..offset + 4)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    let header_size = usize::try_from(u32_at(0)?).ok()?;
    if !(40 <= header_size && header_size <= dib.len()) {
        return None;
    }
    let width = i32::from_le_bytes(u32_at(4)?.to_le_bytes());
    let height = i32::from_le_bytes(u32_at(8)?.to_le_bytes());
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32_at(16)?;
    let size_image = usize::try_from(u32_at(20)?).ok()?;
    let colors_used = usize::try_from(u32_at(32)?).ok()?;

    let palette = if bit_count <= 8 {
        let entries = if colors_used == 0 {
            1usize << bit_count
        } else {
            colors_used
        };
        entries.checked_mul(4)?
    } else {
        colors_used.checked_mul(4)?
    };
    let masks = if compression == BI_BITFIELDS && header_size == 40 {
        3 * 4
    } else {
        0
    };
    let pixels = if size_image == 0 && (compression == BI_RGB || compression == BI_BITFIELDS) {
        let stride = usize::try_from(width.unsigned_abs())
            .ok()?
            .checked_mul(usize::from(bit_count))?
            .checked_add(31)?
            / 32
            * 4;
        stride.checked_mul(usize::try_from(height.unsigned_abs()).ok()?)?
    } else {
        size_image
    };
    let len = header_size
        .checked_add(masks)?
        .checked_add(palette)?
        .checked_add(pixels)?;
    Some(len.min(dib.len()))
}
