//! Win32 queries about the application window and the screen, and the window's system menu, icon and timer.

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::ptr;

use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SetLastError, WIN32_ERROR,
    WPARAM,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, IsWindowEnabled, ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClientRect, GetCursorPos, GetForegroundWindow, GetSystemMenu,
    GetSystemMetrics, GetWindow, GetWindowLongPtrW, GetWindowThreadProcessId, HICON, HTCAPTION, ICON_BIG, ICON_SMALL,
    IMAGE_ICON, InsertMenuW, IsIconic, KillTimer, LR_DEFAULTCOLOR, LoadImageW, MA_NOACTIVATE, MA_NOACTIVATEANDEAT,
    MF_BYCOMMAND, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, PostMessageW, SC_CLOSE, SC_MOVE, SM_CXDOUBLECLK,
    SM_CXICON, SM_CXSCREEN, SM_CXSMICON, SM_CYDOUBLECLK, SM_CYICON, SM_CYSCREEN, SM_CYSMICON, SPI_GETWINARRANGING,
    SW_MINIMIZE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SendMessageW, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW, WM_ACTIVATE,
    WM_CAPTURECHANGED, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCDESTROY,
    WM_SETFOCUS, WM_SETICON, WM_SYSCOMMAND, WM_TIMER, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows_core::{HSTRING, PCWSTR, Result};

use crate::engine::Engine;

/// The identifier of the icon group that the build embeds in the executable.
const ICON_GROUP_ID: usize = 1;
const SUBCLASS_ID: usize = 1;
const ICON_SUBCLASS_ID: usize = 2;
const TIMER_ID: usize = 1;
const BAR_SUBCLASS_ID: usize = 3;
const RESIZE_TIMER_ID: usize = 2;

#[derive(Clone, Copy, Debug)]
pub(crate) enum BarInput {
    Cursor,
    Activate,
    Pressed((i32, i32)),
    Moved((i32, i32)),
    Released,
    CaptureLost,
    DoubleClick((i32, i32)),
}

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
    /// The window size has stayed unchanged long enough for the remote desktop to follow it.
    ResizeSettled,
    /// The window became active or received keyboard focus.
    Activated,
}

/// One entry added to the system menu.
pub(crate) struct MenuItem {
    pub(crate) command: Command,
    pub(crate) label: &'static str,
    pub(crate) checked: bool,
}

type BarHandler = fn(BarInput) -> bool;

thread_local! {
    static HANDLER: Cell<Option<fn(Message)>> = const { Cell::new(None) };
    static BAR_HANDLER: Cell<Option<BarHandler>> = const { Cell::new(None) };
    /// The application icons loaded so far, by size in pixels, kept for the process's life because windows go on using them.
    static ICONS: RefCell<Vec<((i32, i32), HICON)>> = const { RefCell::new(Vec::new()) };
}

/// Routes system menu commands, focus changes and timer ticks to `handler` on the window's thread.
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
        WM_TIMER if wparam.0 == RESIZE_TIMER_ID => {
            // The timer is one-shot: each size change arms it again.
            // SAFETY: the timer belongs to this live window.
            let _ = unsafe { KillTimer(Some(window), RESIZE_TIMER_ID) };
            Some(Message::ResizeSettled)
        }
        _ => None,
    };
    if let Some(report) = report {
        if let Some(handler) = HANDLER.get() {
            handler(report);
        }
        return LRESULT(0);
    }
    if message == WM_SETFOCUS || (message == WM_ACTIVATE && wparam.0 & ACTIVATION_STATE_MASK != WA_INACTIVE) {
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

/// Starts the one-shot timer that reports [`Message::ResizeSettled`] after `milliseconds`, restarting it if it is running.
pub(crate) fn arm_resize_timer(window: HWND, milliseconds: u32) -> Result<()> {
    // SAFETY: the window is live and a null procedure makes the system post `WM_TIMER`; an existing timer is replaced.
    if unsafe { SetTimer(Some(window), RESIZE_TIMER_ID, milliseconds, None) } == 0 {
        return Err(windows_core::Error::from_thread());
    }
    Ok(())
}

/// Cancels the timer that [`arm_resize_timer`] started, if it is running.
pub(crate) fn stop_resize_timer(window: HWND) {
    // SAFETY: the window is live; a timer that is not running makes the call fail harmlessly.
    let _ = unsafe { KillTimer(Some(window), RESIZE_TIMER_ID) };
}

/// Gives the frameless bar popup semantics rather than the minimum height of an overlapped window.
pub(crate) fn size_bar(window: HWND, size: (i32, i32)) -> Result<()> {
    let [style, extended] = [GWL_STYLE, GWL_EXSTYLE].map(|index| {
        // SAFETY: the caller owns this live bar window and the index identifies a style.
        unsafe { GetWindowLongPtrW(window, index) }
    });
    for (index, value) in [
        (
            GWL_STYLE,
            style | isize::try_from(WS_POPUP.0).expect("window style fits isize"),
        ),
        (
            GWL_EXSTYLE,
            (extended | isize::try_from(WS_EX_TOOLWINDOW.0).expect("window style fits isize"))
                & !isize::try_from(WS_EX_APPWINDOW.0).expect("window style fits isize"),
        ),
    ] {
        // SAFETY: the window and style index are valid.
        checked_long_write(|| unsafe { SetWindowLongPtrW(window, index, value) })?;
    }
    // SAFETY: the caller owns this live bar window.
    unsafe {
        SetWindowPos(
            window,
            None,
            0,
            0,
            size.0,
            size.1,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE | SWP_FRAMECHANGED,
        )?;
    }
    Ok(())
}

pub(crate) fn install_bar(window: HWND, handler: BarHandler) -> Result<()> {
    // SAFETY: the window belongs to this UI thread and the callback has the required ABI.
    unsafe { SetWindowSubclass(window, Some(bar_subclass), BAR_SUBCLASS_ID, 0).ok()? };
    BAR_HANDLER.set(Some(handler));
    Ok(())
}

unsafe extern "system" fn bar_subclass(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let bytes = lparam.0.to_le_bytes();
    let point = (
        i32::from(i16::from_le_bytes([bytes[0], bytes[1]])),
        i32::from(i16::from_le_bytes([bytes[2], bytes[3]])),
    );
    let input = match message {
        windows::Win32::UI::WindowsAndMessaging::WM_SETCURSOR if bytes[0] == 1 && bytes[1] == 0 => {
            Some(BarInput::Cursor)
        }
        WM_LBUTTONDOWN => Some(BarInput::Pressed(point)),
        WM_MOUSEMOVE => Some(BarInput::Moved(point)),
        WM_LBUTTONUP => Some(BarInput::Released),
        WM_CAPTURECHANGED => Some(BarInput::CaptureLost),
        WM_LBUTTONDBLCLK => Some(BarInput::DoubleClick(point)),
        WM_MOUSEACTIVATE => Some(BarInput::Activate),
        _ => None,
    };
    if message == WM_MOUSEACTIVATE {
        // SAFETY: the callback's window is live; its owner may have been disabled by a modal dialog.
        let disabled =
            unsafe { GetWindow(window, GW_OWNER) }.is_ok_and(|owner| !unsafe { IsWindowEnabled(owner) }.as_bool());
        if disabled {
            return LRESULT(isize::try_from(MA_NOACTIVATEANDEAT).expect("activation result fits isize"));
        }
    }
    let handled = input.is_some_and(|input| BAR_HANDLER.get().is_some_and(|handler| handler(input)));
    if message == WM_MOUSEACTIVATE {
        return LRESULT(isize::try_from(MA_NOACTIVATE).expect("activation result fits isize"));
    }
    if handled {
        return LRESULT(isize::from(
            message == windows::Win32::UI::WindowsAndMessaging::WM_SETCURSOR,
        ));
    }
    if message == WM_NCDESTROY {
        BAR_HANDLER.set(None);
        // SAFETY: removes this callback from the window being destroyed.
        let _ = unsafe { RemoveWindowSubclass(window, Some(bar_subclass), BAR_SUBCLASS_ID) };
    }
    // SAFETY: forwards the unmodified callback arguments.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

pub(crate) fn capture_mouse(window: HWND) -> Result<()> {
    // SAFETY: only this thread's bar receives capture.
    unsafe { SetCapture(window) };
    // SAFETY: querying the calling thread's capture has no preconditions.
    if unsafe { GetCapture() } != window {
        return Err(windows_core::Error::new(
            E_FAIL,
            "the connection bar could not capture the pointer",
        ));
    }
    Ok(())
}

pub(crate) fn focus_bar(window: HWND) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
    // SAFETY: the caller owns this live bar on the calling UI thread.
    let _previous = unsafe { SetFocus(Some(window)) };
    // SAFETY: querying the calling thread's focus has no preconditions.
    if unsafe { GetFocus() } != window {
        return Err(windows_core::Error::new(
            E_FAIL,
            "the connection bar could not receive keyboard input",
        ));
    }
    Ok(())
}

pub(crate) fn resize_cursor() -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{IDC_SIZEWE, LoadCursorW, SetCursor};
    // SAFETY: the cursor is a shared system resource and is not destroyed by this application.
    let cursor = unsafe { LoadCursorW(None, IDC_SIZEWE)? };
    // SAFETY: the shared cursor is live.
    unsafe { SetCursor(Some(cursor)) };
    Ok(())
}

pub(crate) fn is_enabled(window: HWND) -> bool {
    // SAFETY: the caller owns this live window.
    unsafe { IsWindowEnabled(window).as_bool() }
}

pub(crate) fn release_mouse(window: HWND) -> Result<()> {
    // SAFETY: do not release capture belonging to another window.
    if unsafe { GetCapture() } == window {
        // SAFETY: this thread's bar owns capture.
        unsafe { ReleaseCapture()? };
    }
    Ok(())
}

pub(crate) fn screen_point(window: HWND, point: (i32, i32)) -> Result<(i32, i32)> {
    let mut point = POINT { x: point.0, y: point.1 };
    // SAFETY: the point is live and belongs to the caller's window.
    unsafe { windows::Win32::Graphics::Gdi::ClientToScreen(window, &mut point).ok()? };
    Ok((point.x, point.y))
}

pub(crate) fn window_arranging() -> Result<bool> {
    let mut enabled = windows_core::BOOL::default();
    // SAFETY: the setting writes one BOOL, and no global setting is changed.
    unsafe {
        SystemParametersInfoW(
            SPI_GETWINARRANGING,
            0,
            Some(ptr::from_mut(&mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?
    };
    Ok(enabled.as_bool())
}

pub(crate) fn begin_window_move(window: HWND) -> Result<()> {
    // SAFETY: posts the standard move command to this client's own restored window, without injecting input.
    unsafe {
        PostMessageW(
            Some(window),
            WM_SYSCOMMAND,
            WPARAM(usize::try_from(SC_MOVE | HTCAPTION).expect("system command fits usize")),
            LPARAM(0),
        )
    }
}

pub(crate) fn caption_drag_offset(window: HWND) -> Result<(i32, i32)> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, SM_CXPADDEDBORDER, SM_CYCAPTION, SM_CYFRAME};
    let mut rect = RECT::default();
    // SAFETY: the caller owns this live window and the rectangle is writable.
    unsafe { GetWindowRect(window, &mut rect)? };
    // SAFETY: the window is live.
    let dpi = unsafe { GetDpiForWindow(window) };
    if dpi == 0 {
        return Err(E_INVALIDARG.into());
    }
    let [frame, padding, caption] = [SM_CYFRAME, SM_CXPADDEDBORDER, SM_CYCAPTION].map(|metric| {
        // SAFETY: the metric and DPI are valid.
        unsafe { GetSystemMetricsForDpi(metric, dpi) }
    });
    Ok(((rect.right - rect.left) / 2, frame + padding + caption / 2))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct BarColors {
    pub(crate) background: u32,
    pub(crate) foreground: u32,
    pub(crate) hover: u32,
    pub(crate) hover_foreground: u32,
    pub(crate) pressed: u32,
    pub(crate) pressed_foreground: u32,
    pub(crate) close: u32,
    pub(crate) close_foreground: u32,
    pub(crate) close_pressed_foreground: u32,
    pub(crate) high_contrast: bool,
    pub(crate) border: u32,
}

impl BarColors {
    fn high_contrast(background: u32, foreground: u32) -> Self {
        Self {
            background,
            foreground,
            hover: foreground,
            hover_foreground: background,
            pressed: foreground,
            pressed_foreground: background,
            close: foreground,
            close_foreground: background,
            close_pressed_foreground: background,
            high_contrast: true,
            border: foreground,
        }
    }

    fn themed(dark: bool, border: u32) -> Self {
        if dark {
            Self {
                background: 0xFF20_2020,
                foreground: 0xFFFF_FFFF,
                hover: 0xFF32_3130,
                hover_foreground: 0xFFFF_FFFF,
                pressed: 0xFF29_2827,
                pressed_foreground: 0xFFD2_D0CE,
                close: 0xFFC4_2B1C,
                close_foreground: 0xFFFF_FFFF,
                close_pressed_foreground: 0xFFD2_D0CE,
                high_contrast: false,
                border,
            }
        } else {
            Self {
                background: 0xFFF3_F3F3,
                foreground: 0xFF16_1514,
                hover: 0xFFED_EBE9,
                hover_foreground: 0xFF16_1514,
                pressed: 0xFFED_EBE9,
                pressed_foreground: 0xFF60_5E5C,
                close: 0xFFC4_2B1C,
                close_foreground: 0xFFFF_FFFF,
                close_pressed_foreground: 0xFFD2_D0CE,
                high_contrast: false,
                border,
            }
        }
    }
}

pub(crate) fn bar_colors() -> Result<BarColors> {
    // UNTESTED: Theme changes must keep text and glyphs legible; check live light/dark and high-contrast transitions.
    use windows::UI::ViewManagement::{UIColorType, UISettings};
    use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, COLOR_WINDOWTEXT, GetSysColor};
    use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows::Win32::UI::WindowsAndMessaging::SPI_GETHIGHCONTRAST;
    let mut contrast = HIGHCONTRASTW {
        cbSize: u32::try_from(size_of::<HIGHCONTRASTW>()).expect("structure size fits u32"),
        ..Default::default()
    };
    // SAFETY: the initialized structure matches the action's required size.
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some(ptr::from_mut(&mut contrast).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?;
    }
    let rgb = |value: u32| 0xFF00_0000 | ((value & 0xFF) << 16) | (value & 0xFF00) | ((value >> 16) & 0xFF);
    let [background, border] = [COLOR_WINDOW, COLOR_WINDOWTEXT].map(|index| {
        // SAFETY: this is a defined system color index.
        rgb(unsafe { GetSysColor(index) })
    });
    if contrast.dwFlags.contains(HCF_HIGHCONTRASTON) {
        return Ok(BarColors::high_contrast(background, border));
    }
    let foreground = UISettings::new()?.GetColorValue(UIColorType::Foreground)?;
    Ok(BarColors::themed(
        384 < u16::from(foreground.R) + u16::from(foreground.G) + u16::from(foreground.B),
        border,
    ))
}

pub(crate) fn legacy_bar_border() -> Result<bool> {
    // UNTESTED: Check the legacy frame on Windows 10; injected policy checks do not verify its compositor.
    use windows::Win32::System::SystemInformation::{GetVersionExW, OSVERSIONINFOW};
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: u32::try_from(size_of::<OSVERSIONINFOW>()).expect("structure size fits u32"),
        ..Default::default()
    };
    // The executable manifest declares Windows 10 compatibility so this reports the actual build.
    // SAFETY: the initialized structure has the required size and is valid for writes.
    unsafe { GetVersionExW(&mut version)? };
    Ok(version.dwMajorVersion < 10 || (version.dwMajorVersion == 10 && version.dwBuildNumber < 22000))
}

pub(crate) fn shadow_bar(window: HWND, owner: HWND, high_contrast: bool) -> Result<()> {
    // UNTESTED: Class-style changes must draw the right shadow; check local, remote and high-contrast compositors.
    use windows::Win32::UI::WindowsAndMessaging::{
        CS_DROPSHADOW, GCL_STYLE, GCW_ATOM, GetClassLongPtrW, IsWindowVisible, SM_REMOTESESSION, SW_HIDE,
        SW_SHOWNOACTIVATE, SetClassLongPtrW,
    };
    // Avalonia gives each window its own class; refuse to change a class shared with the owner.
    let class_of = |window| {
        // SAFETY: the caller supplies a live window in this process.
        unsafe { GetClassLongPtrW(window, GCW_ATOM) }
    };
    let (bar_class, owner_class) = (class_of(window), class_of(owner));
    if bar_class == 0 || owner_class == 0 || bar_class == owner_class {
        return Err(E_INVALIDARG.into());
    }
    // SAFETY: querying this system metric has no preconditions.
    let remote = unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0;
    // SAFETY: the bar has a live, per-window class.
    let style = unsafe { GetClassLongPtrW(window, GCL_STYLE) };
    let shadow = usize::try_from(CS_DROPSHADOW.0).expect("class style fits usize");
    let next = if high_contrast || remote {
        style & !shadow
    } else {
        style | shadow
    };
    if next == style {
        return Ok(());
    }
    // SAFETY: the bar is a live window in this process.
    let visible = unsafe { IsWindowVisible(window).as_bool() };
    if visible {
        // SAFETY: only this bar is hidden.
        _ = unsafe { ShowWindow(window, SW_HIDE) };
    }
    // SAFETY: the class belongs only to this bar, and the style preserves all unrelated bits.
    let result = checked_long_write(|| unsafe {
        SetClassLongPtrW(
            window,
            GCL_STYLE,
            isize::try_from(next).expect("class style fits isize"),
        )
    });
    if visible {
        // SAFETY: restoring this bar's visibility does not activate it.
        _ = unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
    }
    result
}

/// Runs a `SetWindowLongPtrW`-style write, which reports failure only through a zero result and the thread's error value.
fn checked_long_write<T: Default + PartialEq>(write: impl FnOnce() -> T) -> Result<()> {
    // SAFETY: setting this thread's error value has no preconditions.
    unsafe { SetLastError(WIN32_ERROR(0)) };
    let previous = write();
    // SAFETY: reads only this thread's error value.
    if previous == T::default() && unsafe { GetLastError() } != WIN32_ERROR(0) {
        return Err(windows_core::Error::from_thread());
    }
    Ok(())
}

pub(crate) fn round_bar(window: HWND) -> Result<()> {
    // UNTESTED: DWM must realize rounded corners; check the active compositor, not just the attribute result.
    use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
    // SAFETY: the attribute takes a DWM_WINDOW_CORNER_PREFERENCE value.
    let result = unsafe {
        DwmSetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            ptr::from_ref(&DWMWCP_ROUND).cast(),
            u32::try_from(size_of_val(&DWMWCP_ROUND)).expect("attribute size fits u32"),
        )
    };
    match result {
        // Windows 10 does not implement the corner preference attribute.
        Err(error) if error.code() == E_INVALIDARG => Ok(()),
        result => result,
    }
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

/// Covers the bounding rectangle of every monitor with `window`, which is how a multi-monitor session fills the screens.
pub(crate) fn span_monitors(window: HWND) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    let [left, top, width, height] = [
        SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
        SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN,
    ]
    .map(|metric| {
        // SAFETY: querying a system metric has no preconditions.
        unsafe { GetSystemMetrics(metric) }
    });
    // SAFETY: the window is live and belongs to this thread.
    unsafe { SetWindowPos(window, None, left, top, width, height, SWP_NOACTIVATE | SWP_NOZORDER) }
}

/// The pointer position in physical screen pixels.
pub(crate) fn cursor() -> Result<(i32, i32)> {
    let mut point = POINT::default();
    // SAFETY: `point` is valid for writes.
    unsafe { GetCursorPos(&mut point)? };
    Ok((point.x, point.y))
}

/// The system's double-click dimensions, whose product is the bar's squared movement threshold.
pub(crate) fn rest_slop() -> (i32, i32) {
    // SAFETY: querying a system metric has no preconditions.
    let width = unsafe { GetSystemMetrics(SM_CXDOUBLECLK) };
    // SAFETY: as above.
    let height = unsafe { GetSystemMetrics(SM_CYDOUBLECLK) };
    (width, height)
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
    dpi_of(window).map(|dpi| f64::from(dpi) / 96.0)
}

/// The dots per inch of `window`'s monitor.
pub(crate) fn dpi_of(window: HWND) -> Result<u32> {
    // SAFETY: querying the DPI of a live window has no preconditions.
    let dpi = unsafe { GetDpiForWindow(window) };
    if dpi == 0 {
        return Err(E_INVALIDARG.into());
    }
    Ok(dpi)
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
    fn frame_focus_requests_the_control_without_reactivation() {
        use windows::Win32::UI::WindowsAndMessaging::{HWND_MESSAGE, WINDOW_STYLE};

        // oracle: reference Windows mstscax returns typing to the session after Escape leaves its bar.
        thread_local! {
            static REQUESTS: Cell<u32> = const { Cell::new(0) };
        }
        // SAFETY: STATIC is a system class, and the message-only window is never shown or focused.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("Focus test"),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .expect("message-only test window");
        install(window, |message| {
            if message == Message::Activated {
                REQUESTS.set(REQUESTS.get() + 1);
            }
        })
        .expect("install the host message handler");

        // SAFETY: the window belongs to this thread, and the message carries no pointers.
        unsafe { SendMessageW(window, WM_SETFOCUS, None, None) };
        let requests = REQUESTS.get();
        // SAFETY: the window belongs to this thread and is not used afterwards.
        unsafe { DestroyWindow(window) }.expect("destroy the test window");
        HANDLER.set(None);

        assert_eq!(requests, 1, "frame focus must hand keyboard input back to the control");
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
