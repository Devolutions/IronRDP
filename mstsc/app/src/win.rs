//! Win32 queries about the application window and the screen, and the window's system menu, icon and timer.

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::ptr;

use windows::Win32::Foundation::{E_INVALIDARG, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetCursorPos, GetForegroundWindow, GetSystemMenu, GetSystemMetrics, GetWindowThreadProcessId, HICON,
    ICON_BIG, ICON_SMALL, IMAGE_ICON, InsertMenuW, IsIconic, KillTimer, LR_DEFAULTCOLOR, LoadImageW, MF_BYCOMMAND,
    MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, SC_CLOSE, SM_CXDOUBLECLK, SM_CXICON, SM_CXSCREEN, SM_CXSMICON,
    SM_CYDOUBLECLK, SM_CYICON, SM_CYSCREEN, SM_CYSMICON, SW_MINIMIZE, SendMessageW, SetTimer, ShowWindow, WM_ACTIVATE,
    WM_NCDESTROY, WM_SETICON, WM_SYSCOMMAND, WM_TIMER,
};
use windows_core::{HSTRING, PCWSTR, Result};

use crate::engine::Engine;

/// The identifier of the icon group that the build embeds in the executable.
const ICON_GROUP_ID: usize = 1;
const SUBCLASS_ID: usize = 1;
const ICON_SUBCLASS_ID: usize = 2;
const TIMER_ID: usize = 1;

/// The low four bits of a `WM_SYSCOMMAND` identifier belong to the system.
const COMMAND_MASK: usize = 0xFFF0;

/// The low word of the `WM_ACTIVATE` parameter holds the activation state; zero means the window lost activation.
const ACTIVATION_STATE_MASK: usize = 0xFFFF;
const WA_INACTIVE: usize = 0;

/// A system menu command added by the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    SmartSizing,
    FullScreen,
    About,
    Help,
    /// Chooses the control that hosts the next connection.
    UseEngine(Engine),
}

impl Command {
    const ALL: [Self; 6] = [
        Self::SmartSizing,
        Self::FullScreen,
        Self::About,
        Self::Help,
        Self::UseEngine(Engine::IronRdp),
        Self::UseEngine(Engine::Microsoft),
    ];

    /// The menu identifier, a multiple of 16 because the system owns the low four bits.
    const fn id(self) -> usize {
        match self {
            Self::SmartSizing => 0x0100,
            Self::FullScreen => 0x0110,
            Self::About => 0x0120,
            Self::Help => 0x0130,
            Self::UseEngine(Engine::IronRdp) => 0x0140,
            Self::UseEngine(Engine::Microsoft) => 0x0150,
        }
    }

    fn from_id(id: usize) -> Option<Self> {
        Self::ALL.into_iter().find(|command| command.id() == id)
    }
}

/// What the window procedure reports to the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Message {
    Command(Command),
    Tick,
    /// The window became the active window.
    Activated,
}

/// One entry added to the system menu.
pub(crate) struct MenuItem {
    pub(crate) command: Command,
    pub(crate) label: &'static str,
    pub(crate) checked: bool,
}

thread_local! {
    static HANDLER: Cell<Option<fn(Message)>> = const { Cell::new(None) };
    /// The application icons loaded so far, by size in pixels, kept for the process's life because windows go on using them.
    static ICONS: RefCell<Vec<((i32, i32), HICON)>> = const { RefCell::new(Vec::new()) };
}

/// Routes the window's system menu commands and timer ticks to `handler`, which runs on the window's thread.
pub(crate) fn install(window: HWND, handler: fn(Message)) -> Result<()> {
    HANDLER.set(Some(handler));
    // SAFETY: `subclass` matches the subclass procedure signature, and the window belongs to this thread.
    unsafe { SetWindowSubclass(window, Some(subclass), SUBCLASS_ID, 0).ok() }
}

unsafe extern "system" fn subclass(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let report = match message {
        WM_SYSCOMMAND => Command::from_id(wparam.0 & COMMAND_MASK).map(Message::Command),
        WM_TIMER if wparam.0 == TIMER_ID => Some(Message::Tick),
        _ => None,
    };
    if let Some(report) = report {
        if let Some(handler) = HANDLER.get() {
            handler(report);
        }
        return LRESULT(0);
    }
    if message == WM_ACTIVATE && wparam.0 & ACTIVATION_STATE_MASK != WA_INACTIVE {
        // SAFETY: the arguments are the ones this procedure received.
        let result = unsafe { DefSubclassProc(window, message, wparam, lparam) };
        // The default handling restores the previous focus, so the application takes over only afterwards.
        if let Some(handler) = HANDLER.get() {
            handler(Message::Activated);
        }
        return result;
    }
    if message == WM_NCDESTROY {
        // SAFETY: this is the subclass that `install` set on the window being destroyed.
        let _ = unsafe { RemoveWindowSubclass(window, Some(subclass), SUBCLASS_ID) };
    }
    // SAFETY: the arguments are the ones this procedure received.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

/// Puts `items` above the Close entry of the window's system menu, after restoring the standard menu.
pub(crate) fn set_system_menu(window: HWND, items: &[MenuItem]) -> Result<()> {
    // SAFETY: reverting the menu of a live window has no preconditions; the returned handle is not used.
    unsafe { GetSystemMenu(window, true) };
    if items.is_empty() {
        return Ok(());
    }
    // SAFETY: `window` is live, and the menu belongs to it.
    let menu = unsafe { GetSystemMenu(window, false) };
    // A full screen window has no system menu to fill; leaving full screen fills it again.
    if menu.is_invalid() {
        return Ok(());
    }
    for item in items {
        let label = HSTRING::from(item.label);
        let flags = MF_BYCOMMAND | MF_STRING | if item.checked { MF_CHECKED } else { MF_UNCHECKED };
        // SAFETY: the menu is live and the label outlives the call.
        unsafe {
            InsertMenuW(
                menu,
                SC_CLOSE,
                flags,
                item.command.id(),
                PCWSTR::from_raw(label.as_ptr()),
            )?;
        }
    }
    // SAFETY: the menu is live; a separator takes no text.
    unsafe { InsertMenuW(menu, SC_CLOSE, MF_BYCOMMAND | MF_SEPARATOR, 0, PCWSTR::null()) }
}

/// Starts a repeating timer on `window` whose ticks arrive as [`Message::Tick`].
pub(crate) fn start_timer(window: HWND, milliseconds: u32) -> Result<()> {
    // SAFETY: the window is live and a null procedure makes the system post `WM_TIMER`.
    if unsafe { SetTimer(Some(window), TIMER_ID, milliseconds, None) } == 0 {
        return Err(windows_core::Error::from_thread());
    }
    Ok(())
}

pub(crate) fn stop_timer(window: HWND) -> Result<()> {
    // SAFETY: the window is live.
    unsafe { KillTimer(Some(window), TIMER_ID) }
}

/// Minimizes the window through the system, which keeps a full-screen window full screen when it is restored.
pub(crate) fn minimize(window: HWND) {
    // SAFETY: the window is live, and the previous visibility the call reports is of no use.
    _ = unsafe { ShowWindow(window, SW_MINIMIZE) };
}

/// Whether the foreground window belongs to the same process as `window`.
pub(crate) fn is_foreground_process(window: HWND) -> bool {
    let process_of = |handle: HWND| {
        let mut process = 0u32;
        // SAFETY: `process` is valid for writes, and a stale handle only makes the call report no thread.
        let thread = unsafe { GetWindowThreadProcessId(handle, Some(&mut process)) };
        (thread != 0).then_some(process)
    };
    // SAFETY: no preconditions.
    let foreground = unsafe { GetForegroundWindow() };
    !foreground.is_invalid() && process_of(foreground).is_some_and(|process| process_of(window) == Some(process))
}

pub(crate) fn is_minimized(window: HWND) -> bool {
    // SAFETY: querying the state of a window has no preconditions.
    unsafe { IsIconic(window).as_bool() }
}

/// The bounds of the session window's monitor, in physical screen pixels.
pub(crate) fn monitor_bounds(window: HWND) -> Result<RECT> {
    // SAFETY: the window is live, and the nearest-monitor fallback covers a window being moved.
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: u32::try_from(size_of::<MONITORINFO>()).expect("MONITORINFO size fits in u32"),
        ..MONITORINFO::default()
    };
    // SAFETY: `info` has the required size and is valid for writes.
    unsafe { GetMonitorInfoW(monitor, &mut info).ok()? };
    Ok(info.rcMonitor)
}

/// The pointer position in physical screen pixels.
pub(crate) fn cursor() -> Result<(i32, i32)> {
    let mut point = POINT::default();
    // SAFETY: `point` is valid for writes.
    unsafe { GetCursorPos(&mut point)? };
    Ok((point.x, point.y))
}

/// How far the pointer may drift while it rests, in physical pixels either way: half the system's double-click rectangle.
pub(crate) fn rest_slop() -> (i32, i32) {
    // SAFETY: querying a system metric has no preconditions.
    let width = unsafe { GetSystemMetrics(SM_CXDOUBLECLK) };
    // SAFETY: as above.
    let height = unsafe { GetSystemMetrics(SM_CYDOUBLECLK) };
    (width / 2, height / 2)
}

/// Gives the window the application icon, which the executable carries as resource 1, and keeps it there.
///
/// Avalonia takes a window icon only from a file, so the window has no Avalonia icon.
/// Avalonia then clears the window's icon when it shows the window and when the window's DPI changes, by setting a null icon.
/// The window puts the application icon, at its current DPI, in place of every null icon.
///
/// UNTESTED: the icon survives Avalonia's refreshes only while Avalonia clears it through `WM_SETICON` and leaves `WM_GETICON` to the default procedure.
/// Without that, the title bar falls back to the generic icon after the window is shown or moved to a monitor with another DPI.
/// When updating Avalonia, show the dialog, move it to a monitor with another scale and check that `WM_GETICON` still returns an icon.
pub(crate) fn keep_icon(window: HWND) -> Result<()> {
    // SAFETY: `icon_subclass` matches the subclass procedure signature, and the window belongs to this thread.
    unsafe { SetWindowSubclass(window, Some(icon_subclass), ICON_SUBCLASS_ID, 0).ok()? };
    for kind in [ICON_BIG, ICON_SMALL] {
        let icon = icon_parameter(application_icon(window, kind)?);
        let kind = WPARAM(usize::try_from(kind).map_err(|_| E_INVALIDARG)?);
        // SAFETY: the window is live and the icon handle stays valid for the process's life.
        unsafe { SendMessageW(window, WM_SETICON, Some(kind), Some(icon)) };
    }
    Ok(())
}

unsafe extern "system" fn icon_subclass(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    mut lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == WM_SETICON && lparam.0 == 0 {
        // A window that cannot load the icon keeps the generic one rather than failing the message.
        if let Some(icon) = u32::try_from(wparam.0)
            .ok()
            .and_then(|kind| application_icon(window, kind).ok())
        {
            lparam = icon_parameter(icon);
        }
    }
    if message == WM_NCDESTROY {
        // SAFETY: this is the subclass that `keep_icon` set on the window being destroyed.
        let _ = unsafe { RemoveWindowSubclass(window, Some(icon_subclass), ICON_SUBCLASS_ID) };
    }
    // SAFETY: the arguments are the ones this procedure received, with a null icon replaced by a live one.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

/// The application icon in the size `kind` takes at `window`'s DPI; anything but `ICON_BIG` takes the small size.
fn application_icon(window: HWND, kind: u32) -> Result<HICON> {
    let (width, height) = if kind == ICON_BIG {
        (SM_CXICON, SM_CYICON)
    } else {
        (SM_CXSMICON, SM_CYSMICON)
    };
    // SAFETY: querying the DPI of a live window has no preconditions.
    let dpi = unsafe { GetDpiForWindow(window) };
    // SAFETY: querying a system metric has no preconditions.
    let width = unsafe { GetSystemMetricsForDpi(width, dpi) };
    // SAFETY: as above.
    let height = unsafe { GetSystemMetricsForDpi(height, dpi) };
    let size = (width, height);
    let cached = ICONS.with_borrow(|icons| {
        icons
            .iter()
            .find_map(|&(loaded, icon)| (loaded == size).then_some(icon))
    });
    if let Some(icon) = cached {
        return Ok(icon);
    }
    // SAFETY: no preconditions.
    let module = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
    let name = PCWSTR::from_raw(ptr::without_provenance(ICON_GROUP_ID));
    // SAFETY: the name is an integer resource identifier, which `LoadImageW` accepts in place of a string.
    let icon = HICON(unsafe { LoadImageW(Some(module), name, IMAGE_ICON, width, height, LR_DEFAULTCOLOR)? }.0);
    ICONS.with_borrow_mut(|icons| icons.push((size, icon)));
    Ok(icon)
}

fn icon_parameter(icon: HICON) -> LPARAM {
    LPARAM(icon.0.expose_provenance().cast_signed())
}

/// The window a Rustolonia platform handle names.
pub(crate) fn hwnd_from(handle: isize) -> Option<HWND> {
    (handle != 0).then(|| HWND(ptr::with_exposed_provenance_mut::<c_void>(handle.cast_unsigned())))
}

/// The size of the primary screen in physical pixels.
pub(crate) fn primary_screen() -> (i32, i32) {
    // SAFETY: querying a system metric has no preconditions.
    let width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    // SAFETY: as above.
    let height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    (width, height)
}

/// The whole client area of `window`, in physical pixels.
pub(crate) fn client_rect(window: HWND) -> Result<RECT> {
    let mut client = RECT::default();
    // SAFETY: `window` is a live window and `client` is valid for writes.
    unsafe { GetClientRect(window, &mut client)? };
    Ok(client)
}

/// How many physical pixels a device-independent pixel covers on `window`'s monitor.
pub(crate) fn scale_of(window: HWND) -> Result<f64> {
    // SAFETY: querying the DPI of a live window has no preconditions.
    let dpi = unsafe { GetDpiForWindow(window) };
    if dpi == 0 {
        return Err(E_INVALIDARG.into());
    }
    Ok(f64::from(dpi) / 96.0)
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WM_GETICON, WNDCLASSW,
        WS_OVERLAPPEDWINDOW,
    };
    use windows_core::w;

    use super::*;

    unsafe extern "system" fn plain_window(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // SAFETY: the arguments are the ones this procedure received.
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }

    fn icon_of(window: HWND, kind: u32) -> isize {
        let kind = WPARAM(usize::try_from(kind).expect("icon kinds are small"));
        // SAFETY: the window is live; asking for its icon has no other precondition.
        unsafe { SendMessageW(window, WM_GETICON, Some(kind), None) }.0
    }

    #[test]
    fn a_cleared_icon_is_replaced_by_the_application_icon() {
        // oracle: Avalonia shows a window, and handles a DPI change, by setting a null icon, which left the title bar with the generic icon.
        // SAFETY: no preconditions.
        let module = HINSTANCE(unsafe { GetModuleHandleW(None) }.expect("module handle").0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(plain_window),
            hInstance: module,
            lpszClassName: w!("IronRdpMstscIconTest"),
            ..WNDCLASSW::default()
        };
        // SAFETY: the class structure and its name outlive the call.
        assert_ne!(unsafe { RegisterClassW(&class) }, 0);
        // SAFETY: the class is registered; the window is never shown.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("IronRdpMstscIconTest"),
                w!("Icon test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                100,
                None,
                None,
                Some(module),
                None,
            )
        }
        .expect("hidden test window");
        keep_icon(window).expect("the test executable carries the application icon");

        for kind in [ICON_SMALL, ICON_BIG] {
            let kind = WPARAM(usize::try_from(kind).expect("icon kinds are small"));
            // SAFETY: the window is live; a null icon is what Avalonia sends.
            unsafe { SendMessageW(window, WM_SETICON, Some(kind), Some(LPARAM(0))) };
        }
        let icons = (icon_of(window, ICON_SMALL), icon_of(window, ICON_BIG));

        // SAFETY: the window belongs to this thread and is not used afterwards.
        unsafe { DestroyWindow(window) }.expect("destroy the test window");
        assert_ne!(icons.0, 0);
        assert_ne!(icons.1, 0);
    }
}
