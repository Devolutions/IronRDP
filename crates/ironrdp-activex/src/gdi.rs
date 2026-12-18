use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Gdi::{
    COLORONCOLOR, HALFTONE, HDC, SRCCOPY, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
};
use windows_core::Error;

pub(crate) fn stretch_color_bitmap(
    destination_context: HDC,
    destination: (i32, i32, i32, i32),
    source_context: HDC,
    source: (i32, i32, i32, i32),
) -> windows_core::Result<()> {
    let (destination_x, destination_y, destination_width, destination_height) = destination;
    let (source_x, source_y, source_width, source_height) = source;
    let reducing = destination_width < source_width || destination_height < source_height;
    let mode = if reducing { HALFTONE } else { COLORONCOLOR };

    // A reused DC must not retain HALFTONE for identity or enlargement paints.
    if unsafe { SetStretchBltMode(destination_context, mode) } == 0 {
        return Err(Error::new(E_FAIL, "unable to select bitmap stretch mode"));
    }
    // SetStretchBltMode requires resetting the brush origin after selecting HALFTONE.
    if reducing && !unsafe { SetBrushOrgEx(destination_context, 0, 0, None) }.as_bool() {
        return Err(Error::new(E_FAIL, "unable to reset bitmap stretch brush origin"));
    }
    if !unsafe {
        StretchBlt(
            destination_context,
            destination_x,
            destination_y,
            destination_width,
            destination_height,
            Some(source_context),
            source_x,
            source_y,
            source_width,
            source_height,
            SRCCOPY,
        )
    }
    .as_bool()
    {
        return Err(Error::new(E_FAIL, "unable to stretch color bitmap"));
    }
    Ok(())
}
