//! Plain text on the Windows clipboard, for the address field's copy and paste.

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;

/// Holds the clipboard open, closing it when dropped.
struct Open;

impl Open {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: Opens the clipboard for this thread, without an owner window; `Drop` closes it.
        unsafe { OpenClipboard(None) }?;
        Ok(Self)
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: The clipboard was opened by `Open::new` on this thread.
        let _ = unsafe { CloseClipboard() };
    }
}

/// The clipboard's text, if it holds any.
pub fn text() -> Option<String> {
    let _open = Open::new().ok()?;
    // SAFETY: The clipboard is open; the handle stays owned by the clipboard and is only read while locked.
    unsafe {
        let handle = GetClipboardData(u32::from(CF_UNICODETEXT.0)).ok()?;
        let global = HGLOBAL(handle.0);
        let data = GlobalLock(global).cast::<u16>();
        if data.is_null() {
            return None;
        }
        let units = GlobalSize(global) / 2;
        let slice = std::slice::from_raw_parts(data, units);
        let end = slice.iter().position(|&unit| unit == 0).unwrap_or(units);
        let text = String::from_utf16_lossy(&slice[..end]);
        let _ = GlobalUnlock(global);
        Some(text)
    }
}

/// Puts `text` on the clipboard.
pub fn set_text(text: &str) -> windows::core::Result<()> {
    let units: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let _open = Open::new()?;
    // SAFETY: The clipboard is open. The allocation is sized for `units` and written while locked; once
    // `SetClipboardData` succeeds the clipboard owns it, and otherwise it is freed here.
    unsafe {
        EmptyClipboard()?;
        let global = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2)?;
        let data = GlobalLock(global).cast::<u16>();
        if data.is_null() {
            let _ = GlobalFree(Some(global));
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), data, units.len());
        let _ = GlobalUnlock(global);
        if let Err(error) = SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(global.0))) {
            let _ = GlobalFree(Some(global));
            return Err(error);
        }
    }
    Ok(())
}
