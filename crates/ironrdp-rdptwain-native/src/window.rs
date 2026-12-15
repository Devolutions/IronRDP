//! The hidden window that parents data source dialogs, and the message pump that drives the sources.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW,
    QS_ALLINPUT, TranslateMessage, WINDOW_EX_STYLE, WS_POPUP,
};
use windows::core::w;

/// A hidden window owned by the worker thread.
pub(crate) struct HiddenWindow(HWND);

impl HiddenWindow {
    pub(crate) fn new() -> windows::core::Result<Self> {
        // SAFETY: Creates a hidden popup of the predefined STATIC class with static strings.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("IronRDP TWAIN"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        }?;
        Ok(Self(window))
    }

    pub(crate) fn handle(&self) -> HWND {
        self.0
    }
}

impl Drop for HiddenWindow {
    fn drop(&mut self) {
        // SAFETY: The window was created on this thread and is destroyed once.
        if let Err(error) = unsafe { DestroyWindow(self.0) } {
            tracing::warn!(%error, "Failed to destroy the TWAIN window");
        }
    }
}

/// Removes the next message of this thread's queue, if any.
pub(crate) fn next_message() -> Option<MSG> {
    let mut message = MSG::default();
    // SAFETY: `message` is writable.
    unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }
        .as_bool()
        .then_some(message)
}

/// Dispatches a message that no data source claimed.
pub(crate) fn dispatch(message: &MSG) {
    // SAFETY: `message` came from the queue of this thread.
    let _ = unsafe { TranslateMessage(message) };
    // SAFETY: `message` came from the queue of this thread.
    unsafe { DispatchMessageW(message) };
}

/// Waits until a message arrives or `milliseconds` pass.
pub(crate) fn wait_for_message(milliseconds: u32) {
    // SAFETY: Waits on no handles, only on this thread's queue.
    unsafe { MsgWaitForMultipleObjects(None, false, milliseconds, QS_ALLINPUT) };
}
