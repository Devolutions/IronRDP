//! The layered child window that parents the control's window.
//!
//! The Rustolonia window is composed without a redirection bitmap, so a GDI-painted child window parented to it directly is never shown.
//! A layered child window has its own surface, which is how Avalonia hosts native controls.
//!
//! UNTESTED: the holder sits below the toolbar, whose physical height is derived from the window's DPI.
//! A wrong value overlaps the toolbar or leaves a gap, and only a display with a scale other than 100% shows it.
//! When changing the placement code, check the session on a scaled monitor and while moving between monitors.

use windows::Win32::Foundation::{COLORREF, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, LWA_ALPHA, MoveWindow, RegisterClassExW,
    SetLayeredWindowAttributes, WNDCLASSEXW, WS_CHILD, WS_CLIPCHILDREN, WS_EX_LAYERED, WS_VISIBLE,
};
use windows_core::{Error, HRESULT, PCWSTR, Result, w};

const CLASS_NAME: PCWSTR = w!("IronRdpMstscViewport");

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "WNDCLASSEXW is a few dozen bytes, far below u32::MAX"
)]
const CLASS_SIZE: u32 = size_of::<WNDCLASSEXW>() as u32;

/// A child window of the application window that holds the control's own window.
pub(crate) struct Holder {
    window: HWND,
}

impl Holder {
    /// Creates the holder inside `parent` at `rect`, in the client coordinates of `parent`.
    pub(crate) fn new(parent: HWND, rect: RECT) -> Result<Self> {
        // SAFETY: a null module name returns the handle of the running executable.
        let instance = unsafe { GetModuleHandleW(None)? };
        let class = WNDCLASSEXW {
            cbSize: CLASS_SIZE,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        // SAFETY: `class` is fully initialised and its name and procedure live for the whole process.
        if unsafe { RegisterClassExW(&class) } == 0 {
            let error = Error::from_thread();
            // The class outlives every holder, so a later session finds it already registered.
            if error.code() != HRESULT::from_win32(ERROR_CLASS_ALREADY_EXISTS.0) {
                return Err(error);
            }
        }
        // SAFETY: the class is registered and `parent` is a live window of this thread.
        let window = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED,
                CLASS_NAME,
                PCWSTR::null(),
                WS_CHILD | WS_CLIPCHILDREN | WS_VISIBLE,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                Some(parent),
                None,
                Some(instance.into()),
                None,
            )?
        };
        let holder = Self { window };
        // A layered window paints nothing until its attributes are set; full opacity makes it a plain surface.
        // SAFETY: the window was created above and is owned by `holder`.
        unsafe { SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA)? };
        Ok(holder)
    }

    pub(crate) fn hwnd(&self) -> HWND {
        self.window
    }

    /// Moves the holder to `rect`, in the client coordinates of its parent.
    pub(crate) fn place(&self, rect: RECT) -> Result<()> {
        // SAFETY: the window is alive until `drop`.
        unsafe {
            MoveWindow(
                self.window,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                true,
            )
        }
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        // A failure leaves nothing to retry: the window is only a surface and goes away with its parent.
        // SAFETY: the window belongs to this thread and is destroyed once.
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: the system passes the message it is delivering, which the default procedure accepts as is.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}
