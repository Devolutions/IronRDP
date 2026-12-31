//! Thin safe wrappers over Win32 Common Controls, GDI fonts/brushes, tooltips and DPI layout.

use core::ffi::c_void;
use core::ptr;

use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
    DeleteObject, FF_DONTCARE, FW_BOLD, FW_NORMAL, HBRUSH, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    BST_CHECKED, BST_UNCHECKED, COMBOBOXINFO, GetComboBoxInfo, ICC_BAR_CLASSES, ICC_LINK_CLASS, ICC_PROGRESS_CLASS,
    ICC_STANDARD_CLASSES, ICC_TAB_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, TBM_SETPOS, TBM_SETRANGEMAX,
    TBM_SETRANGEMIN, TBM_SETTICFREQ, TCIF_TEXT, TCITEMW, TCM_ADJUSTRECT, TCM_GETCURSEL, TCM_INSERTITEMW, TCM_SETCURSEL,
    TOOLTIP_FLAGS, TOOLTIPS_CLASSW, TTF_IDISHWND, TTF_SUBCLASS, TTM_ADDTOOLW, TTM_NEWTOOLRECTW, TTM_SETMAXTIPWIDTH,
    TTM_UPDATETIPTEXTW, TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW,
};
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BN_CLICKED, CB_ADDSTRING, CB_FINDSTRINGEXACT, CB_GETCURSEL, CB_RESETCONTENT,
    CB_SETCURSEL, CreateWindowExW, DC_HASDEFID, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, HMENU, IDC_ARROW,
    IDCANCEL, IDOK, LB_SETCURSEL, LoadCursorW, MESSAGEBOX_RESULT, MoveWindow, RegisterClassExW, SW_HIDE, SW_SHOW,
    SendMessageW, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WM_SETFONT, WM_USER, WNDCLASS_STYLES,
    WNDCLASSEXW, WNDPROC, WS_CHILD, WS_POPUP,
};
use windows_core::{Error, HRESULT, HSTRING, PCWSTR, PWSTR, Result, w};

use crate::win;

/// Classic dialog background (`#F0F0F0`), identical in RGB and BGR.
pub(crate) const DIALOG_BG: COLORREF = COLORREF(0x00F0_F0F0);

/// Tab page background (`#FFFFFF`), matching Common Controls v6 tab sheets.
pub(crate) const PAGE_BG: COLORREF = COLORREF(0x00FF_FFFF);

/// Standard dialog `OK` control identifier.
pub(crate) const ID_OK: u16 = dialog_id(IDOK);

/// Standard dialog `Cancel` control identifier.
pub(crate) const ID_CANCEL: u16 = dialog_id(IDCANCEL);

/// Standard button click notification code (`BN_CLICKED`).
pub(crate) const NOTIFY_CLICKED: u16 = u16_const(BN_CLICKED);

/// `DM_GETDEFID` response declaring `IDOK` as the default dialog push button.
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_wrap,
    reason = "packs DC_HASDEFID (0x534B) in the high word and IDOK (1) in the low word of LRESULT"
)]
pub(crate) const DEFAULT_OK_RESULT: LRESULT = LRESULT(((DC_HASDEFID << 16) | (ID_OK as u32)) as isize);

/// Converts a non-negative Win32 style constant into a [`WINDOW_STYLE`].
pub(crate) const fn style(bits: i32) -> WINDOW_STYLE {
    assert!(0 <= bits);
    WINDOW_STYLE(bits.cast_unsigned())
}

/// Converts a Win32 control notification constant into a `u16`.
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "asserts that the Win32 notification constant fits in u16"
)]
pub(crate) const fn u16_const(value: u32) -> u16 {
    assert!(value <= u16::MAX as u32);
    value as u16
}

/// Converts a Win32 dialog button identifier (`IDOK`, `IDCANCEL`) into a `u16`.
pub(crate) const fn dialog_id(id: MESSAGEBOX_RESULT) -> u16 {
    assert!(0 <= id.0);
    u16_const(id.0.cast_unsigned())
}

/// Decodes the new DPI and optional suggested window rectangle from a `WM_DPICHANGED` message.
pub(crate) fn decode_dpi_changed(wparam: WPARAM, lparam: LPARAM) -> (u32, Option<RECT>) {
    let new_dpi = u32::try_from(wparam.0 & 0xFFFF).unwrap_or(96);
    let rect_ptr = ptr::with_exposed_provenance::<RECT>(lparam.0.cast_unsigned());
    // SAFETY: Windows passes a valid suggested `RECT` pointer for `WM_DPICHANGED`.
    let suggested = (!rect_ptr.is_null()).then(|| unsafe { *rect_ptr });
    (new_dpi, suggested)
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "Win32 structure sizes are small constants"
)]
const WNDCLASSEX_SIZE: u32 = size_of::<WNDCLASSEXW>() as u32;

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "Win32 structure sizes are small constants"
)]
const INIT_CC_SIZE: u32 = size_of::<INITCOMMONCONTROLSEX>() as u32;

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "Win32 structure sizes are small constants"
)]
const TOOLINFO_SIZE: u32 = size_of::<TTTOOLINFOW>() as u32;

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "Win32 structure sizes are small constants"
)]
const COMBOBOXINFO_SIZE: u32 = size_of::<COMBOBOXINFO>() as u32;

/// Registers the common control classes used by the dialog and connecting panel.
pub(crate) fn init_common_controls() -> Result<()> {
    let init = INITCOMMONCONTROLSEX {
        dwSize: INIT_CC_SIZE,
        dwICC: ICC_STANDARD_CLASSES | ICC_TAB_CLASSES | ICC_BAR_CLASSES | ICC_PROGRESS_CLASS | ICC_LINK_CLASS,
    };
    // SAFETY: `init` has the required size and valid class flags.
    unsafe { InitCommonControlsEx(&init).ok() }
}

/// Handle of the running executable.
pub(crate) fn instance() -> Result<HINSTANCE> {
    // SAFETY: querying the current module handle has no preconditions.
    let module = unsafe { GetModuleHandleW(None)? };
    Ok(module.into())
}

/// Registers a window class once for the process, ignoring `ERROR_CLASS_ALREADY_EXISTS`.
pub(crate) fn register_class(name: PCWSTR, proc: WNDPROC, style: WNDCLASS_STYLES, background: HBRUSH) -> Result<()> {
    let module = instance()?;
    // SAFETY: shared system cursor.
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
    let class = WNDCLASSEXW {
        cbSize: WNDCLASSEX_SIZE,
        style,
        lpfnWndProc: proc,
        hInstance: module,
        hCursor: cursor,
        hbrBackground: background,
        lpszClassName: name,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised and `name` and `proc` live for the process.
    if unsafe { RegisterClassExW(&class) } == 0 {
        let error = Error::from_thread();
        if error.code() != HRESULT::from_win32(ERROR_CLASS_ALREADY_EXISTS.0) {
            return Err(error);
        }
    }
    Ok(())
}

/// Converts device-independent pixels at 96 DPI to physical pixels at `dpi`.
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "dialog coordinates are bounded to a few thousand pixels"
)]
pub(crate) fn scale(dip: f64, dpi: u32) -> i32 {
    (dip * f64::from(dpi) / 96.0).round() as i32
}

/// Converts a `0xAARRGGBB` color to a Win32 `COLORREF` (`0x00BBGGRR`).
pub(crate) const fn colorref_from_argb(argb: u32) -> COLORREF {
    let r = (argb >> 16) & 0xFF;
    let g = (argb >> 8) & 0xFF;
    let b = argb & 0xFF;
    COLORREF((b << 16) | (g << 8) | r)
}

/// An owned GDI font deleted on drop.
pub(crate) struct OwnedFont(HFONT);

impl OwnedFont {
    pub(crate) fn new(dpi: u32, height_dip: f64, bold: bool) -> Self {
        let height = -scale(height_dip, dpi).max(1);
        let weight = if bold { FW_BOLD.0 } else { FW_NORMAL.0 };
        let pitch_and_family = u32::from(DEFAULT_PITCH.0) | u32::from(FF_DONTCARE.0);
        // SAFETY: `Segoe UI` is a static wide literal and all parameters are valid GDI font attributes.
        let font = unsafe {
            CreateFontW(
                height,
                0,
                0,
                0,
                i32::try_from(weight).unwrap_or(400),
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                pitch_and_family,
                w!("Segoe UI"),
            )
        };
        Self(font)
    }

    pub(crate) fn handle(&self) -> HFONT {
        self.0
    }
}

impl Drop for OwnedFont {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: this font is owned exclusively by `self`.
            let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
        }
    }
}

/// An owned solid GDI brush deleted on drop.
pub(crate) struct OwnedBrush(HBRUSH);

impl OwnedBrush {
    pub(crate) fn solid(color: COLORREF) -> Self {
        // SAFETY: creating a solid brush has no preconditions.
        Self(unsafe { CreateSolidBrush(color) })
    }

    pub(crate) fn handle(&self) -> HBRUSH {
        self.0
    }
}

impl Drop for OwnedBrush {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: this brush is owned exclusively by `self`.
            let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
        }
    }
}

/// Computes the outer window size for a client area of `(client_w, client_h)` physical pixels.
pub(crate) fn adjust_window_size(
    client_w: i32,
    client_h: i32,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    dpi: u32,
) -> (i32, i32) {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: client_w,
        bottom: client_h,
    };
    // SAFETY: `rect` is valid for reads and writes and `dpi` is positive.
    let _ = unsafe { AdjustWindowRectExForDpi(&mut rect, style, false, ex_style, dpi.max(96)) };
    (rect.right - rect.left, rect.bottom - rect.top)
}

/// Creates a child control on `parent`, optionally applying `font`.
#[expect(
    clippy::too_many_arguments,
    reason = "maps directly to CreateWindowExW geometry and id"
)]
pub(crate) fn create_control(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: u16,
    font: Option<HFONT>,
) -> Result<HWND> {
    let module = instance()?;
    let wide = HSTRING::from(text);
    let menu = (id != 0).then(|| HMENU(ptr::without_provenance_mut::<c_void>(usize::from(id))));
    // SAFETY: `parent` is a live window of this thread, `class` is a valid class name, and `wide` outlives the call.
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class,
            &wide,
            WS_CHILD | style,
            x,
            y,
            w,
            h,
            Some(parent),
            menu,
            Some(module),
            None,
        )?
    };
    if let Some(font) = font {
        set_font(hwnd, font);
    }
    Ok(hwnd)
}

pub(crate) fn set_font(hwnd: HWND, font: HFONT) {
    let param = WPARAM(font.0.expose_provenance());
    // SAFETY: `hwnd` is a live control and `font` outlives its usage.
    unsafe { SendMessageW(hwnd, WM_SETFONT, Some(param), Some(LPARAM(1))) };
}

pub(crate) fn set_text(hwnd: HWND, text: &str) {
    let wide = HSTRING::from(text);
    // SAFETY: `hwnd` is live and `wide` outlives the call.
    let _ = unsafe { SetWindowTextW(hwnd, &wide) };
}

pub(crate) fn get_text(hwnd: HWND) -> Result<String> {
    // SAFETY: querying the text length of a live window has no preconditions.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return Ok(String::new());
    }
    let capacity = usize::try_from(len).unwrap_or(0).saturating_add(1);
    let mut buffer = vec![0u16; capacity];
    // SAFETY: `buffer` has space for `capacity` UTF-16 code units including the terminator.
    let copied = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    let used = usize::try_from(copied).unwrap_or(0).min(buffer.len());
    Ok(String::from_utf16_lossy(&buffer[..used]))
}

pub(crate) fn set_checked(hwnd: HWND, checked: bool) {
    let state = if checked { BST_CHECKED } else { BST_UNCHECKED };
    // SAFETY: `hwnd` is a live button control.
    unsafe {
        SendMessageW(
            hwnd,
            BM_SETCHECK,
            Some(WPARAM(usize::try_from(state.0).unwrap_or(0))),
            None,
        )
    };
}

pub(crate) fn is_checked(hwnd: HWND) -> bool {
    // SAFETY: `hwnd` is a live button control.
    let state = unsafe { SendMessageW(hwnd, BM_GETCHECK, None, None) }.0;
    state == isize::try_from(BST_CHECKED.0).unwrap_or(1)
}

pub(crate) fn set_enabled(hwnd: HWND, enabled: bool) {
    // SAFETY: `hwnd` is a live window belonging to this thread.
    let _ = unsafe { EnableWindow(hwnd, enabled) };
}

pub(crate) fn show(hwnd: HWND, visible: bool) {
    let command = if visible { SW_SHOW } else { SW_HIDE };
    // SAFETY: `hwnd` is a live window belonging to this thread.
    let _ = unsafe { ShowWindow(hwnd, command) };
}

pub(crate) fn set_rect(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    // SAFETY: `hwnd` is a live child window belonging to this thread.
    let _ = unsafe { MoveWindow(hwnd, x, y, w, h, true) };
}

pub(crate) fn combo_fill(hwnd: HWND, items: &[&str]) {
    // SAFETY: `hwnd` is a live ComboBox control.
    unsafe { SendMessageW(hwnd, CB_RESETCONTENT, None, None) };
    for &item in items {
        let wide = HSTRING::from(item);
        let lparam = LPARAM(wide.as_ptr().expose_provenance().cast_signed());
        // SAFETY: `hwnd` is a live ComboBox and `wide` outlives the synchronous `SendMessageW`.
        unsafe { SendMessageW(hwnd, CB_ADDSTRING, None, Some(lparam)) };
    }
}

pub(crate) fn combo_get_sel(hwnd: HWND) -> i32 {
    // SAFETY: `hwnd` is a live ComboBox control.
    let sel = unsafe { SendMessageW(hwnd, CB_GETCURSEL, None, None) }.0;
    i32::try_from(sel).unwrap_or(-1)
}

pub(crate) fn combo_set_sel(hwnd: HWND, index: i32) {
    let wparam = WPARAM(usize::try_from(index).unwrap_or(usize::MAX));
    // SAFETY: `hwnd` is a live ComboBox control.
    unsafe { SendMessageW(hwnd, CB_SETCURSEL, Some(wparam), None) };
}

/// Highlights the dropdown item matching the editable ComboBox's text case-insensitively without altering the edit box text.
pub(crate) fn combo_highlight_matching_item(hwnd: HWND) {
    let Ok(text) = get_text(hwnd) else {
        return;
    };
    let wide = HSTRING::from(text.as_str());
    let lparam = LPARAM(wide.as_ptr().expose_provenance().cast_signed());
    // SAFETY: `hwnd` is a live ComboBox and `wide` outlives the call.
    let found = unsafe { SendMessageW(hwnd, CB_FINDSTRINGEXACT, Some(WPARAM(usize::MAX)), Some(lparam)) }.0;
    let mut info = COMBOBOXINFO {
        cbSize: COMBOBOXINFO_SIZE,
        ..Default::default()
    };
    // SAFETY: `hwnd` is a live ComboBox and `info.cbSize` is initialized.
    if unsafe { GetComboBoxInfo(hwnd, &mut info) }.is_ok() && !info.hwndList.is_invalid() {
        let sel = usize::try_from(found).unwrap_or(usize::MAX);
        // SAFETY: `info.hwndList` is the live dropdown list box of `hwnd`.
        unsafe { SendMessageW(info.hwndList, LB_SETCURSEL, Some(WPARAM(sel)), None) };
    }
}

/// Returns the inner edit control `HWND` of an editable `COMBOBOX`, if available.
pub(crate) fn combo_edit_hwnd(hwnd: HWND) -> Option<HWND> {
    let mut info = COMBOBOXINFO {
        cbSize: COMBOBOXINFO_SIZE,
        ..Default::default()
    };
    // SAFETY: `hwnd` is a live ComboBox and `info.cbSize` is initialized.
    unsafe { GetComboBoxInfo(hwnd, &mut info) }
        .ok()
        .and_then(|()| (!info.hwndItem.is_invalid()).then_some(info.hwndItem))
}

pub(crate) fn trackbar_configure(hwnd: HWND, max: usize, pos: usize) {
    let max_i32 = i32::try_from(max).unwrap_or(i32::MAX);
    let pos_i32 = i32::try_from(pos).unwrap_or(0);
    // SAFETY: `hwnd` is a live trackbar control.
    unsafe { SendMessageW(hwnd, TBM_SETRANGEMIN, Some(WPARAM(0)), Some(LPARAM(0))) };
    // SAFETY: `hwnd` is a live trackbar control.
    unsafe {
        SendMessageW(
            hwnd,
            TBM_SETRANGEMAX,
            Some(WPARAM(1)),
            Some(LPARAM(isize::try_from(max_i32).unwrap_or(0))),
        )
    };
    // SAFETY: `hwnd` is a live trackbar control.
    unsafe { SendMessageW(hwnd, TBM_SETTICFREQ, Some(WPARAM(1)), None) };
    // SAFETY: `hwnd` is a live trackbar control.
    unsafe {
        SendMessageW(
            hwnd,
            TBM_SETPOS,
            Some(WPARAM(1)),
            Some(LPARAM(isize::try_from(pos_i32).unwrap_or(0))),
        )
    };
}

pub(crate) fn trackbar_get_pos(hwnd: HWND) -> usize {
    // `TBM_GETPOS` is defined as `WM_USER` in CommCtrl.h.
    // SAFETY: `hwnd` is a live trackbar control.
    let pos = unsafe { SendMessageW(hwnd, WM_USER, None, None) }.0;
    usize::try_from(pos).unwrap_or(0)
}

pub(crate) fn tab_insert(hwnd: HWND, index: i32, label: &str) {
    let mut wide: Vec<u16> = label.encode_utf16().chain(core::iter::once(0)).collect();
    let item = TCITEMW {
        mask: TCIF_TEXT,
        pszText: PWSTR(wide.as_mut_ptr()),
        ..Default::default()
    };
    let lparam = LPARAM(ptr::from_ref(&item).expose_provenance().cast_signed());
    let wparam = WPARAM(usize::try_from(index).unwrap_or(0));
    // SAFETY: `hwnd` is a live TabControl and `item` and `wide` outlive `SendMessageW`.
    unsafe { SendMessageW(hwnd, TCM_INSERTITEMW, Some(wparam), Some(lparam)) };
}

pub(crate) fn tab_get_sel(hwnd: HWND) -> i32 {
    // SAFETY: `hwnd` is a live TabControl.
    let sel = unsafe { SendMessageW(hwnd, TCM_GETCURSEL, None, None) }.0;
    i32::try_from(sel).unwrap_or(0)
}

pub(crate) fn tab_set_sel(hwnd: HWND, index: i32) {
    let wparam = WPARAM(usize::try_from(index).unwrap_or(0));
    // SAFETY: `hwnd` is a live TabControl.
    unsafe { SendMessageW(hwnd, TCM_SETCURSEL, Some(wparam), None) };
}

/// Computes the interior display rectangle of a `SysTabControl32` from its outer bounds in parent coordinates.
pub(crate) fn tab_display_rect(hwnd: HWND, outer: RECT) -> RECT {
    let mut rect = outer;
    let lparam = LPARAM(ptr::from_mut(&mut rect).expose_provenance().cast_signed());
    // SAFETY: `hwnd` is a live TabControl and `rect` outlives `SendMessageW`.
    unsafe { SendMessageW(hwnd, TCM_ADJUSTRECT, Some(WPARAM(0)), Some(lparam)) };
    rect
}

pub(crate) fn create_tooltip(owner: HWND) -> Result<HWND> {
    let module = instance()?;
    // SAFETY: `TOOLTIPS_CLASSW` is a registered system class and `owner` is a live window.
    let tip = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            TOOLTIPS_CLASSW,
            PCWSTR::null(),
            WS_POPUP | WINDOW_STYLE(TTS_NOPREFIX | TTS_ALWAYSTIP),
            0,
            0,
            0,
            0,
            Some(owner),
            None,
            Some(module),
            None,
        )?
    };
    // Enable multiline tooltips up to 360 pixels wide.
    // SAFETY: `tip` is a live tooltip window.
    unsafe { SendMessageW(tip, TTM_SETMAXTIPWIDTH, None, Some(LPARAM(360))) };
    Ok(tip)
}

fn tooltip_send(tip: HWND, message: u32, owner: HWND, flags: TOOLTIP_FLAGS, id: usize, rect: RECT, text: Option<&str>) {
    let mut wide: Vec<u16> = text.map_or_else(Vec::new, |s| s.encode_utf16().chain(core::iter::once(0)).collect());
    let lpsz_text = if text.is_some() {
        PWSTR(wide.as_mut_ptr())
    } else {
        PWSTR::null()
    };
    let info = TTTOOLINFOW {
        cbSize: TOOLINFO_SIZE,
        uFlags: flags,
        hwnd: owner,
        uId: id,
        rect,
        lpszText: lpsz_text,
        ..Default::default()
    };
    let lparam = LPARAM(ptr::from_ref(&info).expose_provenance().cast_signed());
    // SAFETY: `tip` is live and `info` and `wide` outlive the synchronous message.
    unsafe { SendMessageW(tip, message, None, Some(lparam)) };
}

pub(crate) fn tooltip_add_control(tip: HWND, owner: HWND, control: HWND, text: &str) {
    tooltip_send(
        tip,
        TTM_ADDTOOLW,
        owner,
        TTF_IDISHWND | TTF_SUBCLASS,
        control.0.expose_provenance(),
        RECT::default(),
        Some(text),
    );
}

pub(crate) fn tooltip_update_control(tip: HWND, owner: HWND, control: HWND, text: &str) {
    tooltip_send(
        tip,
        TTM_UPDATETIPTEXTW,
        owner,
        TTF_IDISHWND,
        control.0.expose_provenance(),
        RECT::default(),
        Some(text),
    );
}

/// Registers a rectangular tooltip region on `owner` so even disabled controls show tooltips.
pub(crate) fn tooltip_add_rect(tip: HWND, owner: HWND, id: usize, rect: RECT, text: &str) {
    tooltip_send(tip, TTM_ADDTOOLW, owner, TTF_SUBCLASS, id, rect, Some(text));
}

pub(crate) fn tooltip_update_rect(tip: HWND, owner: HWND, id: usize, rect: RECT) {
    tooltip_send(tip, TTM_NEWTOOLRECTW, owner, TOOLTIP_FLAGS::default(), id, rect, None);
}

/// Computes the top-left origin that centres a window of `(width, height)` over `owner`, clamped to its monitor.
pub(crate) fn center_on(owner: HWND, width: i32, height: i32) -> (i32, i32) {
    let mut rect = RECT::default();
    // SAFETY: `owner` is live and `rect` is writable.
    let have_owner = unsafe { GetWindowRect(owner, &mut rect) }.is_ok();
    let monitor = win::monitor_bounds(owner).unwrap_or_else(|_| {
        let screen = win::primary_screen();
        RECT {
            left: 0,
            top: 0,
            right: screen.0,
            bottom: screen.1,
        }
    });
    let (cx, cy) = if have_owner {
        ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2)
    } else {
        ((monitor.left + monitor.right) / 2, (monitor.top + monitor.bottom) / 2)
    };
    let x = (cx - width / 2).clamp(monitor.left, (monitor.right - width).max(monitor.left));
    let y = (cy - height / 2).clamp(monitor.top, (monitor.bottom - height).max(monitor.top));
    (x, y)
}
