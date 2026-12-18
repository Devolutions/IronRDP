use core::cell::Cell;

use ironrdp_graphics::pointer::DecodedPointer;
use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY, HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject, HBITMAP,
    HGDIOBJ,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyCursor, GetCursor, HCURSOR, ICONINFO, IDC_ARROW, LoadCursorW, SetCursor,
};
use windows_core::Error;

pub(crate) fn configure(builder: ironrdp_client::config::ConfigBuilder) -> ironrdp_client::config::ConfigBuilder {
    builder.with_pointer_software_rendering(false)
}

pub(crate) fn map_coordinate(position: i32, source: i32, destination: i32) -> Option<i32> {
    if !(0 <= position && position < source && 0 < destination) {
        return None;
    }
    // Round up so the input mapping's floor division returns the same remote pixel when upscaled.
    let mapped = (i64::from(position) * i64::from(destination) + i64::from(source) - 1) / i64::from(source);
    i32::try_from(mapped.min(i64::from(destination) - 1)).ok()
}

pub(crate) fn consume_warp(warp: &Cell<Option<(HWND, POINT)>>, window: HWND, point: POINT) -> bool {
    warp.take()
        .is_some_and(|(target, position)| target == window && position.x == point.x && position.y == point.y)
}

#[derive(Debug, Default)]
pub(crate) enum Pointer {
    #[default]
    Default,
    Hidden,
    Custom(OwnedCursor),
}

impl Pointer {
    pub(crate) fn handle(&self) -> windows_core::Result<Option<HCURSOR>> {
        match self {
            Self::Default => unsafe { LoadCursorW(None, IDC_ARROW) }.map(Some),
            Self::Hidden => Ok(None),
            Self::Custom(cursor) => Ok(Some(cursor.0)),
        }
    }
}

#[derive(Debug)]
pub(crate) struct OwnedCursor(HCURSOR);

impl OwnedCursor {
    pub(crate) fn new(pointer: &DecodedPointer) -> windows_core::Result<Self> {
        let width = usize::from(pointer.width);
        let height = usize::from(pointer.height);
        // MS-RDPBCGR 2.2.7.2.7 limits negotiated large pointers to 384 pixels per edge.
        if !(0 < width
            && width <= 384
            && 0 < height
            && height <= 384
            && pointer.bitmap_data.len() == width * height * 4)
        {
            return Err(Error::new(
                E_INVALIDARG,
                "invalid native pointer dimensions or bitmap length",
            ));
        }
        let mut bgra = Vec::with_capacity(pointer.bitmap_data.len());
        for rgba in pointer.bitmap_data.chunks_exact(4) {
            if rgba[3] == 0 {
                bgra.extend_from_slice(&[0; 4]);
            } else {
                bgra.extend_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
            }
        }
        let mask = crate::rail_icons::mask_from_alpha(width, height, &bgra);
        let bitmap_info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).expect("bitmap header size"),
                biWidth: i32::from(pointer.width),
                biHeight: -i32::from(pointer.height),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = core::ptr::null_mut();
        let color = Bitmap(unsafe { CreateDIBSection(None, &bitmap_info, DIB_RGB_COLORS, &mut pixels, None, 0)? });
        if pixels.is_null() {
            return Err(Error::from_hresult(E_OUTOFMEMORY));
        }
        // CreateIconIndirect premultiplies cursor colors; premultiplying here darkens translucent pixels twice.
        unsafe { core::ptr::copy_nonoverlapping(bgra.as_ptr(), pixels.cast::<u8>(), bgra.len()) };
        let mask = Bitmap(unsafe {
            CreateBitmap(
                i32::from(pointer.width),
                i32::from(pointer.height),
                1,
                1,
                Some(mask.as_ptr().cast()),
            )
        });
        if mask.0.is_invalid() {
            return Err(Error::from_thread());
        }
        let info = ICONINFO {
            fIcon: false.into(),
            xHotspot: u32::from(pointer.hotspot_x),
            yHotspot: u32::from(pointer.hotspot_y),
            hbmMask: mask.0,
            hbmColor: color.0,
        };
        // CreateIconIndirect copies both bitmaps; neither is selected into a DC.
        let cursor = unsafe { CreateIconIndirect(&info)? };
        Ok(Self(HCURSOR(cursor.0)))
    }
}

impl Drop for OwnedCursor {
    fn drop(&mut self) {
        if unsafe { GetCursor() } == self.0 {
            let replacement = match unsafe { LoadCursorW(None, IDC_ARROW) } {
                Ok(cursor) => Some(cursor),
                Err(error) => {
                    tracing::warn!(?error, "Unable to restore the system pointer");
                    None
                }
            };
            unsafe { SetCursor(replacement) };
        }
        if let Err(error) = unsafe { DestroyCursor(self.0) } {
            tracing::warn!(?error, "Unable to destroy a native pointer");
        }
    }
}

struct Bitmap(HBITMAP);

impl Drop for Bitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !unsafe { DeleteObject(HGDIOBJ(self.0.0)) }.as_bool() {
            tracing::warn!("Unable to destroy a native pointer bitmap");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::empty_width(0, 16, 0)]
    #[case::oversized_width(385, 16, 385 * 16 * 4)]
    #[case::empty_height(16, 0, 0)]
    #[case::oversized_height(16, 385, 16 * 385 * 4)]
    #[case::truncated_bitmap(16, 16, 16 * 16 * 4 - 1)]
    #[case::excess_bitmap(16, 16, 16 * 16 * 4 + 1)]
    fn malformed_shapes_are_rejected_before_win32_creation(
        #[case] width: u16,
        #[case] height: u16,
        #[case] length: usize,
    ) {
        // oracle: spec MS-RDPBCGR §2.2.7.2.7 for the size limit; RGBA requires four bytes per pixel.
        let pointer = DecodedPointer {
            width,
            height,
            hotspot_x: 0,
            hotspot_y: 0,
            bitmap_data: vec![255; length],
        };
        assert_eq!(OwnedCursor::new(&pointer).unwrap_err().code(), E_INVALIDARG);
    }
}
