//! RemoteApp (RAIL) windows: one local window per server window.
//!
//! The server describes its application windows with Windowing Alternate Secondary
//! Drawing Orders ([MS-RDPERP] 2.2.1.3). Each window is shown as an undecorated local
//! window at the server's screen position, because the server draws the frame. Its
//! pixels come from the window's rectangle in the session frame, or from the graphics
//! pipeline surface the server mapped to the window when there is one.
//!
//! [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp

use std::collections::BTreeMap;
use std::sync::Arc;

#[cfg(windows)]
use ironrdp::client::rail::RailInputEvent;
use ironrdp::client::rdp::TextInputArea;
#[cfg(feature = "teams")]
use ironrdp::client::teams::overlay::{Rect as TeamsVideoRect, TeamsVideoOverlay};
use ironrdp::input::MousePosition;
use ironrdp::pdu::geometry::ExclusiveRectangle;
use ironrdp::pdu::window::{
    DesktopOrder, IconInfo, IconSource, MonitoredDesktop, ShowState, WindowIcon, WindowOrder, WindowOrderBody,
    WindowState, WindowingOrder,
};
#[cfg(windows)]
use ironrdp_rail::pdu::GetApplicationIdRequestPdu;
use raw_window_handle::DisplayHandle;
use tracing::{debug, warn};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Cursor, Icon, Window, WindowAttributes, WindowId};

/// Upper bound on local windows created for server windows.
const MAX_RAIL_WINDOWS: usize = 256;

/// Upper bound on the decoded pixel bytes of icons kept for Cached Icon orders.
///
/// The client echoes the server's icon cache dimensions, which allow up to 255 caches of
/// 65535 entries, so the cache is bounded by memory rather than by entry count: 64 MiB holds
/// every icon of the 3 caches of 12 entries Windows servers use even at 256x256 pixels.
const MAX_CACHED_ICON_BYTES: usize = 64 * 1024 * 1024;

/// Upper bound on the pixels one window keeps from graphics pipeline surfaces: an 8K display.
pub const MAX_WINDOW_PIXELS: usize = 7680 * 4320;

/// Upper bound on the pixels all windows keep from graphics pipeline surfaces.
pub const MAX_TOTAL_WINDOW_PIXELS: usize = 4 * MAX_WINDOW_PIXELS;

const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;

/// The local view of one server window, merged from incremental window orders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RailWindowModel {
    pub owner_window_id: Option<u32>,
    pub extended_style: u32,
    pub show_state: ShowState,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub skip_taskbar: bool,
}

impl Default for RailWindowModel {
    fn default() -> Self {
        Self {
            owner_window_id: None,
            extended_style: 0,
            show_state: ShowState::Show,
            title: String::new(),
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            skip_taskbar: false,
        }
    }
}

/// What a window order changed, so the local window is updated only where needed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelChanges {
    pub geometry: bool,
    pub title: bool,
    pub show_state: bool,
    /// Whether [`RailWindowModel::skips_taskbar`] changed.
    pub taskbar: bool,
}

/// The window ID of the server's desktop, which owns windows that have no owner of their own.
const DESKTOP_WINDOW_ID: u32 = 0xFFFF_FFFF;

impl RailWindowModel {
    /// Merges the fields present in a New or Existing Window order; absent fields keep their value.
    pub fn apply(&mut self, state: &WindowState) -> ModelChanges {
        let skipped_taskbar = self.skips_taskbar();
        let mut changes = ModelChanges::default();
        if let Some(owner) = state.owner_window_id {
            // Servers name the desktop as the owner of windows that have none, as WSLg's Weston
            // does (`RDP_RAIL_DESKTOP_WINDOW_ID`); others send zero.
            self.owner_window_id = (owner != 0 && owner != DESKTOP_WINDOW_ID).then_some(owner);
        }
        if let Some(style) = state.style {
            self.extended_style = style.extended_style;
        }
        if let Some(show_state) = state.show_state {
            changes.show_state = show_state != self.show_state;
            self.show_state = show_state;
        }
        if let Some(title) = &state.title {
            changes.title = *title != self.title;
            self.title.clone_from(title);
        }
        if let Some(offset) = state.window_offset {
            changes.geometry |= (offset.x, offset.y) != (self.x, self.y);
            self.x = offset.x;
            self.y = offset.y;
        }
        if let Some(size) = state.window_size {
            let size = (size.width.max(1), size.height.max(1));
            changes.geometry |= size != (self.width, self.height);
            (self.width, self.height) = size;
        }
        if let Some(taskbar_button) = state.taskbar_button {
            self.skip_taskbar = taskbar_button != 0;
        }
        changes.taskbar = skipped_taskbar != self.skips_taskbar();
        changes
    }

    pub fn is_visible(&self) -> bool {
        self.show_state != ShowState::Hide
    }

    /// Whether the window should stay off the local taskbar: tool windows, owned windows
    /// such as dialogs and menus, and windows the server hides from its taskbar.
    pub fn skips_taskbar(&self) -> bool {
        self.skip_taskbar || self.owner_window_id.is_some() || self.extended_style & WS_EX_TOOLWINDOW != 0
    }

    /// Whether the window takes focus when it opens: tool windows such as menus and
    /// tooltips, and windows the server marks as not activating, leave focus where it is,
    /// as they do on the server.
    pub fn activates_on_open(&self) -> bool {
        self.extended_style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) == 0
    }

    /// Where a point of the server's screen, in the coordinates window orders place windows with,
    /// lies relative to this window's top-left corner, which its local window shows 1:1.
    pub fn window_relative(&self, x: i32, y: i32) -> (i32, i32) {
        (x.saturating_sub(self.x), y.saturating_sub(self.y))
    }

    /// Where this window's top-left corner lies in the session image, given the top-left corner of the
    /// client desktop (`desktop_origin`, from the primary monitor's).
    ///
    /// Window orders place windows from the primary monitor's top-left corner ([MS-RDPERP] 2.2.1.3.1.2.1 New or Existing
    /// Window), which monitors left of or above it put inside the desktop ([MS-RDPBCGR] 2.2.1.3.6.1 Monitor Definition
    /// (TS_MONITOR_DEF)). The session image and pointer input start at the desktop's top-left corner instead
    /// ([MS-RDPBCGR] 2.2.8.1.1.3.1.1.3 Mouse Event (TS_POINTER_EVENT)), so a window's pixels and the points over it are
    /// `desktop_origin` away from its window order position.
    ///
    /// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr
    pub fn session_position(&self, desktop_origin: (i32, i32)) -> (i32, i32) {
        (
            self.x.saturating_sub(desktop_origin.0),
            self.y.saturating_sub(desktop_origin.1),
        )
    }

    /// The `width` by `height` pixels the window shows from the session image `frame`, which starts at the client
    /// desktop's top-left corner, `desktop_origin` from the primary monitor's (see [`Self::session_position`]).
    ///
    /// Pixels outside `frame` are black.
    pub fn session_pixels(
        &self,
        desktop_origin: (i32, i32),
        frame: &[u32],
        frame_size: (u16, u16),
        (width, height): (u32, u32),
    ) -> Vec<u32> {
        crop_frame(
            frame,
            frame_size,
            self.session_position(desktop_origin),
            (width, height),
        )
    }
}

/// Translates a window-relative position by the window's screen origin, clamped to the
/// range of an RDP pointer coordinate.
pub fn window_point_to_desktop(origin: (i32, i32), local_x: f64, local_y: f64) -> Option<MousePosition> {
    if !local_x.is_finite() || !local_y.is_finite() {
        return None;
    }
    let to_coordinate = |origin: i32, local: f64| {
        #[expect(clippy::as_conversions, reason = "the value is finite and clamped to the u16 range")]
        let value = (f64::from(origin) + local.floor()).clamp(0.0, f64::from(u16::MAX)) as u16;
        value
    };
    Some(MousePosition {
        x: to_coordinate(origin.0, local_x),
        y: to_coordinate(origin.1, local_y),
    })
}

/// Copies a `width` by `height` rectangle at `(x, y)` out of a session frame; pixels outside
/// the frame are black.
pub fn crop_frame(
    frame: &[u32],
    (frame_width, frame_height): (u16, u16),
    (x, y): (i32, i32),
    (width, height): (u32, u32),
) -> Vec<u32> {
    // INVARIANT: every input fits in `i64`, and the clamps below keep each index inside `out` or `frame`.
    let (x, y) = (i64::from(x), i64::from(y));
    let (width, height) = (i64::from(width), i64::from(height));
    let (frame_width, frame_height) = (i64::from(frame_width), i64::from(frame_height));
    let index = |value: i64| usize::try_from(value).unwrap_or(0);

    let mut out = vec![0; index(width * height)];
    // The columns of the crop that fall inside the frame.
    let first = (-x).clamp(0, width);
    let last = (frame_width - x).clamp(0, width);
    if last <= first {
        return out;
    }
    for row in 0..height {
        let source_y = y + row;
        if !(0..frame_height).contains(&source_y) {
            continue;
        }
        let source_start = index(source_y * frame_width + x + first);
        if let Some(source) = frame.get(source_start..source_start + index(last - first)) {
            out[index(row * width + first)..index(row * width + last)].copy_from_slice(source);
        }
    }
    out
}

/// Window content painted by graphics pipeline surfaces mapped to the window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowPixels {
    pub width: u16,
    pub height: u16,
    /// `0xAARRGGBB` pixels, row-major. The alpha is opaque unless the server set it with the
    /// graphics pipeline's Alpha codec, as for client-side shadows.
    pub pixels: Vec<u32>,
}

impl WindowPixels {
    /// Writes an RGBA8888 region in window coordinates, resizing the content first when the
    /// presented size changed.
    pub fn apply(&mut self, (width, height): (u16, u16), region: &ExclusiveRectangle, rgba: &[u8]) {
        if (width, height) != (self.width, self.height) {
            *self = Self {
                width,
                height,
                pixels: vec![0; usize::from(width) * usize::from(height)],
            };
        }
        if !(region.left < region.right && region.top < region.bottom) {
            return;
        }
        let region_width = usize::from(region.right - region.left);
        for (row, source) in rgba.chunks_exact(region_width * 4).enumerate() {
            let y = usize::from(region.top) + row;
            if usize::from(region.bottom) <= y || usize::from(self.height) <= y {
                break;
            }
            for (column, pixel) in source.chunks_exact(4).enumerate() {
                let x = usize::from(region.left) + column;
                if usize::from(self.width) <= x {
                    break;
                }
                self.pixels[y * usize::from(self.width) + x] = (u32::from(pixel[3]) << 24)
                    | (u32::from(pixel[0]) << 16)
                    | (u32::from(pixel[1]) << 8)
                    | u32::from(pixel[2]);
            }
        }
    }

    /// Copies the top-left `width` by `height` pixels; pixels outside the content are black.
    pub fn crop(&self, width: u32, height: u32) -> Vec<u32> {
        crop_frame(&self.pixels, (self.width, self.height), (0, 0), (width, height))
    }
}

/// Whether a window may keep `(width, height)` pixels of graphics pipeline content while the
/// other windows keep `other_windows_pixels`.
///
/// The size comes from the server's surface-to-window mapping, so it is bounded before the
/// window's pixel buffer is allocated.
/// Largest edge of a local RemoteApp window, in pixels.
const MAX_WINDOW_EDGE: u32 = 16384;

/// Bounds a server window size for a local window, whose surface and painting buffers are
/// allocated at that size: each edge stays within [`MAX_WINDOW_EDGE`] and the area within
/// [`MAX_WINDOW_PIXELS`], shrinking the height first.
pub fn bounded_window_size(width: u32, height: u32) -> (u32, u32) {
    let width = width.clamp(1, MAX_WINDOW_EDGE);
    let max_height =
        u32::try_from(MAX_WINDOW_PIXELS / usize::try_from(width).unwrap_or(usize::MAX)).unwrap_or(u32::MAX);
    (width, height.clamp(1, max_height.clamp(1, MAX_WINDOW_EDGE)))
}

/// Whether a local window's painting buffer fits [`MAX_WINDOW_PIXELS`].
fn fits_window_area(width: u32, height: u32) -> bool {
    usize::try_from(u64::from(width) * u64::from(height)).is_ok_and(|area| area <= MAX_WINDOW_PIXELS)
}

pub fn fits_window_pixel_budget((width, height): (u16, u16), other_windows_pixels: usize) -> bool {
    let pixels = usize::from(width) * usize::from(height);
    pixels <= MAX_WINDOW_PIXELS && other_windows_pixels.saturating_add(pixels) <= MAX_TOTAL_WINDOW_PIXELS
}

/// Minimize, maximize and restore commands on RemoteApp windows, which go to the server.
///
/// The taskbar, the keyboard (Win+Up, Win+Down) and Snap send them to the local window, which would
/// act on them by itself and leave the server's window as it was. Like mstsc and msrdc, the viewer
/// sends them to the server in Client System Command PDUs ([MS-RDPERP] 2.2.2.6.1) instead, and
/// shows the window as the server's window orders then say.
#[cfg(windows)]
pub(crate) mod system_commands {
    use core::cell::RefCell;
    use std::collections::HashMap;

    use ironrdp::client::rail::RailInputEvent;
    use ironrdp::client::rdp::RdpInputSender;
    use ironrdp_rail::pdu::{Rectangle, SystemCommand, SystemCommandPdu, WindowMovePdu};
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use tracing::debug;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
    use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
        IsZoomed, SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE, SM_CXPADDEDBORDER, SM_CXSIZEFRAME, WM_DPICHANGED,
        WM_GETDPISCALEDSIZE, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_SYSCOMMAND,
    };
    use winit::window::Window;

    /// Resize margins of a RemoteApp window: left, top, right and bottom, in pixels.
    type Margins = [u32; 4];

    thread_local! {
        static SENDER: RefCell<Option<RdpInputSender>> = const { RefCell::new(None) };
        /// The resize margins of the windows whose server leaves their shadows out, by window ID.
        static MARGINS: RefCell<HashMap<usize, Margins>> = RefCell::new(HashMap::new());
    }

    /// Lets the RAIL window `window_id` be resized from its edges where its server gives it a
    /// resize margin ([MS-RDPERP] 2.2.1.3.1.2.1): the server left out the shadow the user would
    /// otherwise resize it from.
    pub(crate) fn set_resize_margins(window_id: u32, x: Option<(u32, u32)>, y: Option<(u32, u32)>) {
        let Ok(id) = usize::try_from(window_id) else {
            return;
        };
        MARGINS.with(|cell| {
            let mut margins = cell.borrow_mut();
            let entry = margins.entry(id).or_default();
            if let Some((left, right)) = x {
                (entry[0], entry[2]) = (left, right);
            }
            if let Some((top, bottom)) = y {
                (entry[1], entry[3]) = (top, bottom);
            }
            if *entry == [0; 4] {
                margins.remove(&id);
            }
        });
    }

    /// Which edge or corner of `hwnd` resizes it at the screen point in `lparam`, if any: within
    /// the system's sizing border of an edge with a resize margin.
    fn resize_hit(hwnd: HWND, id: usize, lparam: LPARAM) -> Option<u32> {
        let margins = MARGINS.with(|cell| cell.borrow().get(&id).copied())?;
        // SAFETY: `hwnd` is the live window the message is for.
        if unsafe { IsZoomed(hwnd) }.as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        // SAFETY: As above; `rect` is a valid out pointer.
        unsafe { GetWindowRect(hwnd, &raw mut rect) }.ok()?;
        // The point is in the low and high words, signed on multiple monitors.
        let bytes = lparam.0.to_le_bytes();
        let (x, y) = (
            i32::from(i16::from_le_bytes([bytes[0], bytes[1]])),
            i32::from(i16::from_le_bytes([bytes[2], bytes[3]])),
        );
        // SAFETY: `hwnd` is the live window the message is for.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        // SAFETY: A plain system metric query.
        let frame = unsafe { GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) };
        // SAFETY: As above.
        let padding = unsafe { GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi) };
        let border = frame + padding;
        let thickness = |margin: u32| i32::try_from(margin).unwrap_or(i32::MAX).min(border.max(1));
        let left = margins[0] > 0 && x < rect.left + thickness(margins[0]);
        let top = margins[1] > 0 && y < rect.top + thickness(margins[1]);
        let right = margins[2] > 0 && x >= rect.right - thickness(margins[2]);
        let bottom = margins[3] > 0 && y >= rect.bottom - thickness(margins[3]);
        let hit = match (left, top, right, bottom) {
            (true, true, _, _) => HTTOPLEFT,
            (_, true, true, _) => HTTOPRIGHT,
            (true, _, _, true) => HTBOTTOMLEFT,
            (_, _, true, true) => HTBOTTOMRIGHT,
            (true, ..) => HTLEFT,
            (_, true, ..) => HTTOP,
            (_, _, true, _) => HTRIGHT,
            (.., true) => HTBOTTOM,
            _ => return None,
        };
        Some(hit)
    }

    /// Tells the server where the user resized `hwnd`, the RAIL window `id`, to.
    fn send_window_rect(hwnd: HWND, id: usize) {
        let mut rect = RECT::default();
        // SAFETY: `hwnd` is the live window the message is for; `rect` is a valid out pointer.
        if unsafe { GetWindowRect(hwnd, &raw mut rect) }.is_err() {
            return;
        }
        let Ok(window_id) = u32::try_from(id) else {
            return;
        };
        let clamp = |value: i32| i16::try_from(value).unwrap_or(if value < 0 { i16::MIN } else { i16::MAX });
        let rectangle = Rectangle {
            left: clamp(rect.left),
            top: clamp(rect.top),
            right: clamp(rect.right),
            bottom: clamp(rect.bottom),
        };
        if send(RailInputEvent::WindowMove(WindowMovePdu { window_id, rectangle })) {
            debug!(window_id, ?rectangle, "Resized a RemoteApp window from its edge");
        }
    }

    /// Sends the RemoteApp windows' system commands through `sender`, from now on.
    pub(crate) fn set_sender(sender: RdpInputSender) {
        SENDER.with(|cell| *cell.borrow_mut() = Some(sender));
    }

    /// Sends a RAIL message through the sender, if there is one and it has room.
    pub(crate) fn send(event: RailInputEvent) -> bool {
        SENDER.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|sender| sender.try_send_rail_input(event).is_ok())
        })
    }

    /// Sends `window`'s system commands to the server as the RAIL window `window_id`'s.
    pub(crate) fn forward(window: &Window, window_id: u32) {
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return;
        };
        let hwnd = HWND(core::ptr::with_exposed_provenance_mut(
            handle.hwnd.get().cast_unsigned(),
        ));
        let Ok(id) = usize::try_from(window_id) else {
            return;
        };
        // SAFETY: `hwnd` is a window of this thread; the subclass removes itself when the window
        // is destroyed.
        if !unsafe { SetWindowSubclass(hwnd, Some(subclass), id, 0) }.as_bool() {
            debug!(window_id, "Unable to forward a RemoteApp window's system commands");
        }
    }

    extern "system" fn subclass(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        id: usize,
        _data: usize,
    ) -> LRESULT {
        // A RemoteApp window shows the server's pixels 1:1, so it keeps its size on a monitor with
        // another DPI. This holds inside a move loop too, where the viewer's own handling of the
        // change cannot run: the loop runs from within its event handler.
        if message == WM_GETDPISCALEDSIZE {
            let mut rect = RECT::default();
            // SAFETY: `hwnd` is the live window this message is for; `rect` is a valid out pointer.
            if unsafe { GetWindowRect(hwnd, &raw mut rect) }.is_ok() {
                // SAFETY: For this message, `lparam` points to the SIZE the window will take.
                let size = unsafe { &mut *core::ptr::with_exposed_provenance_mut::<SIZE>(lparam.0.cast_unsigned()) };
                *size = SIZE {
                    cx: rect.right - rect.left,
                    cy: rect.bottom - rect.top,
                };
                return LRESULT(1);
            }
        }
        if message == WM_DPICHANGED {
            // The window stays where the user or the server put it, at its size.
            return LRESULT(0);
        }
        if message == WM_NCHITTEST
            && let Some(hit) = resize_hit(hwnd, id, lparam)
        {
            return LRESULT(isize::try_from(hit).unwrap_or_default());
        }
        if message == WM_NCLBUTTONDOWN
            && (HTLEFT..=HTBOTTOMRIGHT).contains(&u32::try_from(wparam.0).unwrap_or(HTCLIENT))
        {
            // The system's size loop runs until the user lets go; the server then resizes the
            // app's window to match.
            // SAFETY: Passes the message on to the window's own procedure.
            let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
            send_window_rect(hwnd, id);
            return result;
        }
        if message == WM_SYSCOMMAND {
            // The low four bits of the command are used by the system.
            let command = match u32::try_from(wparam.0 & 0xFFF0).unwrap_or(0) {
                SC_MINIMIZE => Some(SystemCommand::Minimize),
                SC_MAXIMIZE => Some(SystemCommand::Maximize),
                SC_RESTORE => Some(SystemCommand::Restore),
                _ => None,
            };
            if let (Some(command), Ok(window_id)) = (command, u32::try_from(id)) {
                let sent = SENDER.with(|cell| {
                    cell.borrow().as_ref().is_some_and(|sender| {
                        sender
                            .try_send_rail_input(RailInputEvent::SystemCommand(SystemCommandPdu { window_id, command }))
                            .is_ok()
                    })
                });
                if sent {
                    debug!(window_id, ?command, "Forwarded a system command to the server");
                    return LRESULT(0);
                }
            }
        }
        if message == WM_NCDESTROY {
            super::taskbar::untag_server_window(hwnd);
            MARGINS.with(|cell| cell.borrow_mut().remove(&id));
            // SAFETY: Removes this subclass from the window being destroyed.
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(subclass), id) };
        }
        // SAFETY: Passes the message on to the window's own procedure.
        unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
    }
}

/// How RemoteApp windows join the Windows taskbar.
#[cfg(windows)]
pub(crate) mod taskbar {
    use core::ffi::c_void;
    use core::mem::ManuallyDrop;

    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use tracing::debug;
    use windows::Win32::Foundation::{HANDLE, HWND};
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::StructuredStorage::{
        PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
    use windows::Win32::UI::Shell::SHStrDupW;
    use windows::Win32::UI::WindowsAndMessaging::{RemovePropW, SetPropW};
    use windows::core::{HSTRING, w};
    use winit::window::Window;

    /// The window property WSLg's client plug-in finds a server window's local window by.
    const SERVER_WINDOW_ID: windows::core::PCWSTR = w!("WslgServerWindowId");

    pub(super) fn hwnd(window: &Window) -> Option<HWND> {
        let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        Some(HWND(core::ptr::with_exposed_provenance_mut(
            handle.hwnd.get().cast_unsigned(),
        )))
    }

    /// Tags `window` with the server window it shows, as msrdc does for WSLg: the
    /// `WslgServerWindowId` property holds `provider` (the first field of WSLg's service ID) in its
    /// high half and the window ID in its low half. WSLg's client plug-in finds the window by it to
    /// give the taskbar the app's relaunch command, name and icon.
    pub(crate) fn tag_server_window(window: &Window, provider: u32, window_id: u32) {
        let Some(hwnd) = hwnd(window) else {
            return;
        };
        let tag = (u64::from(provider) << 32) | u64::from(window_id);
        let Ok(tag) = usize::try_from(tag) else {
            return;
        };
        // SAFETY: `hwnd` is a live window of this thread; the property holds a number, not a handle.
        if let Err(error) = unsafe {
            SetPropW(
                hwnd,
                SERVER_WINDOW_ID,
                Some(HANDLE(core::ptr::without_provenance_mut::<c_void>(tag))),
            )
        } {
            debug!(%error, window_id, "Unable to tag a RemoteApp window");
        }
    }

    /// Removes the tag from a window being destroyed.
    pub(crate) fn untag_server_window(hwnd: HWND) {
        // SAFETY: Removing a property the window may not have is harmless.
        let _ = unsafe { RemovePropW(hwnd, SERVER_WINDOW_ID) };
    }

    /// Groups `window` on the taskbar with the other windows of the server's app
    /// `application_id`, apart from the viewer's other windows.
    pub(crate) fn set_app_id(window: &Window, application_id: &str) {
        let Some(hwnd) = hwnd(window) else {
            return;
        };
        // An AppUserModelID has no spaces and at most 128 characters.
        let id: String = format!("IronRDP.RemoteApp.{application_id}")
            .chars()
            .filter(|c| !c.is_whitespace())
            .take(128)
            .collect();
        let set = || -> windows::core::Result<()> {
            // SAFETY: `hwnd` is a live window of this thread.
            let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(hwnd) }?;
            // SAFETY: Copies the string into memory the PROPVARIANT owns and frees on drop.
            let text = unsafe { SHStrDupW(&HSTRING::from(id.as_str())) }?;
            let value = PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_LPWSTR,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: PROPVARIANT_0_0_0 { pwszVal: text },
                    }),
                },
            };
            // SAFETY: `value` is a valid VT_LPWSTR PROPVARIANT.
            unsafe { store.SetValue(&PKEY_AppUserModel_ID, &value) }?;
            // SAFETY: No preconditions.
            unsafe { store.Commit() }
        };
        match set() {
            Ok(()) => debug!(%id, "RemoteApp window grouped on the taskbar"),
            Err(error) => debug!(%error, %id, "Unable to group a RemoteApp window on the taskbar"),
        }
    }
}

/// Windows whose content has per-pixel alpha, shown with `UpdateLayeredWindow`: softbuffer
/// presents opaque pixels only.
#[cfg(windows)]
mod layered {
    use core::ffi::c_void;

    use tracing::debug;
    use windows::Win32::Foundation::{COLORREF, POINT, SIZE};
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
        CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, SetWindowLongPtrW, ULW_ALPHA, UpdateLayeredWindow, WS_EX_LAYERED,
    };
    use winit::window::Window;

    /// Shows `pixels` (`0xAARRGGBB`, `width` by `height`) as `window`'s content with their alpha,
    /// making it a layered window; returns whether it did.
    pub(super) fn present(window: &Window, pixels: &[u32], width: u32, height: u32) -> bool {
        let Some(hwnd) = super::taskbar::hwnd(window) else {
            return false;
        };
        let (Ok(cx), Ok(cy)) = (i32::try_from(width), i32::try_from(height)) else {
            return false;
        };
        let Ok(area) = usize::try_from(u64::from(width) * u64::from(height)) else {
            return false;
        };
        if pixels.len() != area {
            return false;
        }
        let layered = isize::try_from(WS_EX_LAYERED.0).unwrap_or(0);
        // SAFETY: `hwnd` is a live window of this thread.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        if style & layered == 0 {
            // SAFETY: As above; adding WS_EX_LAYERED leaves the window's other styles.
            unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | layered) };
        }

        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
                biWidth: cx,
                // Top-down rows.
                biHeight: -cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: Gets the screen's device context, released below.
        let screen = unsafe { GetDC(None) };
        // SAFETY: A memory device context compatible with the screen, deleted below.
        let memory = unsafe { CreateCompatibleDC(Some(screen)) };
        let mut bits: *mut c_void = core::ptr::null_mut();
        // SAFETY: `info` describes a top-down 32-bit bitmap; `bits` receives its memory.
        let bitmap = unsafe { CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut bits, None, 0) };
        let presented = match bitmap {
            Ok(bitmap) if !bits.is_null() => {
                // SAFETY: The bitmap holds `area` 32-bit pixels at `bits` while it lives, and
                // nothing else refers to them.
                let target = unsafe { core::slice::from_raw_parts_mut(bits.cast::<u32>(), area) };
                for (target, &pixel) in target.iter_mut().zip(pixels) {
                    *target = premultiply(pixel);
                }
                // SAFETY: Selects the bitmap into the memory device context created above.
                let previous = unsafe { SelectObject(memory, bitmap.into()) };
                let blend = BLENDFUNCTION {
                    BlendOp: u8::try_from(AC_SRC_OVER).unwrap_or(0),
                    BlendFlags: 0,
                    SourceConstantAlpha: 0xFF,
                    AlphaFormat: u8::try_from(AC_SRC_ALPHA).unwrap_or(1),
                };
                // SAFETY: `hwnd` is a live layered window of this thread; the device contexts and
                // the selected bitmap are valid, and the size matches the bitmap.
                let result = unsafe {
                    UpdateLayeredWindow(
                        hwnd,
                        Some(screen),
                        None,
                        Some(&SIZE { cx, cy }),
                        Some(memory),
                        Some(&POINT { x: 0, y: 0 }),
                        COLORREF(0),
                        Some(&blend),
                        ULW_ALPHA,
                    )
                };
                // SAFETY: Restores the device context's bitmap, so the DIB can be deleted.
                unsafe { SelectObject(memory, previous) };
                // SAFETY: The DIB is no longer selected anywhere.
                let _ = unsafe { DeleteObject(bitmap.into()) };
                if let Err(error) = &result {
                    debug!(%error, "Unable to show a RemoteApp window with alpha");
                }
                result.is_ok()
            }
            Ok(_) => false,
            Err(error) => {
                debug!(%error, "Unable to create a RemoteApp window bitmap");
                false
            }
        };
        // SAFETY: Deletes the memory device context created above.
        let _ = unsafe { DeleteDC(memory) };
        // SAFETY: Releases the screen device context obtained above.
        unsafe { ReleaseDC(None, screen) };
        presented
    }

    /// `0xAARRGGBB` with its color multiplied by its alpha, as layered windows take it.
    fn premultiply(pixel: u32) -> u32 {
        let alpha = pixel >> 24;
        if alpha == 0xFF {
            return pixel;
        }
        let channel = |shift: u32| (((pixel >> shift) & 0xFF) * alpha + 127) / 0xFF;
        (alpha << 24) | (channel(16) << 16) | (channel(8) << 8) | channel(0)
    }
}

/// Sets the icon the taskbar and Alt+Tab show (Windows' big window icon), which winit keeps apart
/// from the title bar's.
fn set_taskbar_icon(window: &Window, icon: Option<Icon>) {
    #[cfg(windows)]
    winit::platform::windows::WindowExtWindows::set_taskbar_icon(window, icon);
    #[cfg(not(windows))]
    let _ = (window, icon);
}

/// Converts a TS_ICON_INFO ([MS-RDPERP] 2.2.1.2.3) to RGBA8888 rows, top-down.
///
/// Color bitmaps are bottom-up DIB rows of 1, 4 or 8 bits per pixel (palette indexes),
/// 16 (RGB555), 24 or 32 (BGRA) bits per pixel; the stride is derived from each buffer's size
/// so packed and DWORD-aligned rows both work.
/// When the color bitmap carries no alpha, the AND mask decides transparency.
///
/// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp
pub fn icon_to_rgba(icon: &IconInfo) -> Option<(Vec<u8>, u32, u32)> {
    let width = usize::from(icon.width);
    let height = usize::from(icon.height);
    if width == 0 || height == 0 {
        return None;
    }
    let bits_per_pixel = match icon.bpp {
        1 | 4 | 8 | 16 | 24 | 32 => usize::from(icon.bpp),
        _ => return None,
    };
    let color_stride = icon.bits_color.len() / height;
    if color_stride < (width * bits_per_pixel).div_ceil(8) {
        return None;
    }
    let palette = |index: u8| -> [u8; 3] {
        let offset = usize::from(index) * 4;
        icon.color_table
            .get(offset..offset + 3)
            .map_or([0, 0, 0], |bgr| [bgr[2], bgr[1], bgr[0]])
    };

    let mut rgba = vec![0; width * height * 4];
    for y in 0..height {
        let source = &icon.bits_color[(height - 1 - y) * color_stride..];
        for x in 0..width {
            let [r, g, b, a] = if bits_per_pixel < 8 {
                // Packed palette indexes, most significant bits first.
                let bit = x * bits_per_pixel;
                let shift = 8 - bits_per_pixel - bit % 8;
                let index = (source[bit / 8] >> shift) & ((1 << bits_per_pixel) - 1);
                let [r, g, b] = palette(index);
                [r, g, b, 0xFF]
            } else {
                pixel_to_rgba(&source[x * bits_per_pixel / 8..(x + 1) * bits_per_pixel / 8], palette)
            };
            rgba[(y * width + x) * 4..(y * width + x + 1) * 4].copy_from_slice(&[r, g, b, a]);
        }
    }

    let has_alpha = icon.bpp == 32 && rgba.chunks_exact(4).any(|pixel| pixel[3] != 0);
    let mask_stride = icon.bits_mask.len() / height;
    if !has_alpha && width.div_ceil(8) <= mask_stride {
        for y in 0..height {
            let mask = &icon.bits_mask[(height - 1 - y) * mask_stride..];
            for x in 0..width {
                let transparent = mask[x / 8] & (0x80 >> (x % 8)) != 0;
                rgba[(y * width + x) * 4 + 3] = if transparent { 0 } else { 0xFF };
            }
        }
    }

    Some((rgba, u32::from(icon.width), u32::from(icon.height)))
}

/// Converts one 8, 16 (RGB555), 24 or 32 (BGRA) bit icon pixel to RGBA8888.
fn pixel_to_rgba(pixel: &[u8], palette: impl Fn(u8) -> [u8; 3]) -> [u8; 4] {
    match *pixel {
        [index] => {
            let [r, g, b] = palette(index);
            [r, g, b, 0xFF]
        }
        [low, high] => {
            let value = u16::from_le_bytes([low, high]);
            let expand = |bits: u16| {
                let bits = u8::try_from(bits & 0x1F).unwrap_or(0);
                (bits << 3) | (bits >> 2)
            };
            [expand(value >> 10), expand(value >> 5), expand(value), 0xFF]
        }
        [b, g, r] => [r, g, b, 0xFF],
        [b, g, r, a] => [r, g, b, a],
        _ => [0, 0, 0, 0],
    }
}

type Surface = softbuffer::Surface<DisplayHandle<'static>, Arc<Window>>;

struct LocalWindow {
    window: Arc<Window>,
    surface: Surface,
    /// The RAIL window whose local window this one was created with as owner.
    owner: Option<u32>,
    /// Whether the window shows its content with per-pixel alpha (a layered window), as it has
    /// had transparency.
    #[cfg(windows)]
    layered: bool,
}

struct RailWindow {
    model: RailWindowModel,
    local: Option<LocalWindow>,
    pixels: Option<WindowPixels>,
    /// The title bar icon: the small icon, or the big one when the server sends no small one.
    icon: Option<Icon>,
    /// The taskbar and Alt+Tab icon.
    big_icon: Option<Icon>,
}

/// The local windows of a RemoteApp session.
#[derive(Default)]
pub(crate) struct RailWindows {
    windows: BTreeMap<u32, RailWindow>,
    /// Icons that arrived before their window's first state order.
    pending_icons: BTreeMap<u32, Icon>,
    /// The window stacking order the server last reported, topmost first.
    #[cfg(feature = "teams")]
    z_order: Vec<u32>,
    /// Icons for Cached Icon orders, with their decoded size in bytes.
    icon_cache: BTreeMap<(u8, u16), (Icon, usize)>,
    icon_cache_bytes: usize,
    cursor: Option<Cursor>,
    /// Whether the server pointer is hidden; windows created later start the same way.
    cursor_hidden: bool,
    /// Whether windows take text from the local input method, which goes to the server as
    /// Unicode input.
    local_ime: bool,
    /// The first field of WSLg's service ID, which tags windows for WSLg's client plug-in.
    server_window_tag: Option<u32>,
    /// The top-left corner of the client desktop, all monitors included, from the primary
    /// monitor's: negative with a monitor left of or above the primary.
    desktop_origin: (i32, i32),
}

impl RailWindows {
    /// Sets the top-left corner of the client desktop, from the primary monitor's.
    pub(crate) fn set_desktop_origin(&mut self, origin: (i32, i32)) {
        self.desktop_origin = origin;
    }

    /// A window's position on the session desktop, whose origin is the client desktop's top-left
    /// corner, as pointer input and the session image need it; see [`RailWindowModel::session_position`].
    // UNTESTED: pointer input over a RemoteApp window uses the desktop origin `set_desktop_origin` was given; reaching
    // this needs a viewer with live windows, which the test suites cannot open.
    pub(crate) fn session_origin(&self, window_id: u32) -> Option<(i32, i32)> {
        Some(self.model(window_id)?.session_position(self.desktop_origin))
    }

    /// Tags windows created from now on for WSLg's client plug-in, with `provider` (the first
    /// field of WSLg's service ID).
    pub(crate) fn set_server_window_tag(&mut self, provider: Option<u32>) {
        self.server_window_tag = provider;
    }

    /// Groups a window on the taskbar by its server app.
    pub(crate) fn set_app_id(&self, window_id: u32, application_id: &str) {
        #[cfg(windows)]
        if let Some(local) = self.windows.get(&window_id).and_then(|window| window.local.as_ref()) {
            taskbar::set_app_id(&local.window, application_id);
        }
        #[cfg(not(windows))]
        let _ = (self, window_id, application_id);
    }

    /// Lets windows created from now on take text from the local input method.
    pub(crate) fn set_local_ime(&mut self, enabled: bool) {
        self.local_ime = enabled;
    }

    pub(crate) fn local_ime(&self) -> bool {
        self.local_ime
    }

    /// Places the local input method's composition and candidate windows of a RemoteApp window
    /// over `area`, given in the server's screen coordinates.
    pub(crate) fn set_ime_cursor_area(&self, window_id: u32, area: TextInputArea) {
        let Some(window) = self.windows.get(&window_id) else {
            return;
        };
        let Some(local) = window.local.as_ref() else {
            return;
        };
        let (x, y) = window.model.window_relative(area.x, area.y);
        // A caret is often reported as an empty rectangle, which the input method would not keep
        // clear of its windows.
        local.window.set_ime_cursor_area(
            PhysicalPosition::new(x, y),
            PhysicalSize::new(area.width.max(1), area.height.max(1)),
        );
    }

    /// Applies decoded windowing orders, creating, updating and closing local windows.
    pub(crate) fn apply_orders(
        &mut self,
        event_loop: &ActiveEventLoop,
        context: &softbuffer::Context<DisplayHandle<'static>>,
        orders: Vec<WindowingOrder>,
    ) {
        for order in orders {
            match order {
                WindowingOrder::Window(order) => self.apply_window_order(event_loop, context, order),
                WindowingOrder::Desktop(desktop) => {
                    if desktop.resets_windows() {
                        debug!("RAIL desktop reset; closing every RemoteApp window");
                        self.windows.clear();
                        self.pending_icons.clear();
                        #[cfg(feature = "teams")]
                        self.z_order.clear();
                    }
                    if let DesktopOrder::ActivelyMonitored(desktop) = desktop {
                        if let Some(active_window_id) = desktop.active_window_id {
                            self.activate(active_window_id);
                        }
                        if let Some(z_order) = &desktop.z_order {
                            // winit has no way to restack windows relative to each other; the order only places the
                            // Teams call video.
                            debug!("RAIL z-order is not applied to the local windows");
                            #[cfg(feature = "teams")]
                            self.z_order.clone_from(z_order);
                            #[cfg(not(feature = "teams"))]
                            let _ = z_order;
                        }
                    }
                }
                WindowingOrder::NotifyIcon(order) => {
                    debug!(
                        window_id = order.window_id,
                        notify_icon_id = order.notify_icon_id,
                        "Notification icons are not shown by the viewer"
                    );
                }
            }
        }
    }

    fn apply_window_order(
        &mut self,
        event_loop: &ActiveEventLoop,
        context: &softbuffer::Context<DisplayHandle<'static>>,
        order: WindowOrder,
    ) {
        let window_id = order.window_id;
        match order.body {
            WindowOrderBody::Deleted => {
                self.windows.remove(&window_id);
                self.pending_icons.remove(&window_id);
            }
            WindowOrderBody::Icon(icon) => self.apply_icon(window_id, icon),
            WindowOrderBody::State(state) => {
                if !self.windows.contains_key(&window_id) {
                    if !order.is_new {
                        debug!(window_id, "Ignoring an update for an unknown RAIL window");
                        return;
                    }
                    // UNTESTED: a server cannot make the viewer hold more than MAX_RAIL_WINDOWS windows.
                    // This needs a winit event loop to exercise; keep the check before the insertion below.
                    if MAX_RAIL_WINDOWS <= self.windows.len() {
                        warn!(window_id, "Ignoring a RAIL window beyond the window limit");
                        return;
                    }
                }
                let pending_icons = &mut self.pending_icons;
                let window = self.windows.entry(window_id).or_insert_with(|| {
                    let icon = pending_icons.remove(&window_id);
                    RailWindow {
                        model: RailWindowModel::default(),
                        local: None,
                        pixels: None,
                        big_icon: icon.clone(),
                        icon,
                    }
                });
                let changes = window.model.apply(&state);
                #[cfg(windows)]
                if state.resize_margin_x.is_some() || state.resize_margin_y.is_some() {
                    let pair = |margins: Option<ironrdp::pdu::window::ResizeMargins>| {
                        margins.map(|margins| (margins.start, margins.end))
                    };
                    system_commands::set_resize_margins(
                        window_id,
                        pair(state.resize_margin_x),
                        pair(state.resize_margin_y),
                    );
                }
                self.sync_local_window(event_loop, context, window_id, changes);
            }
        }
    }

    fn apply_icon(&mut self, window_id: u32, icon: WindowIcon) {
        if icon.overlay {
            debug!(window_id, "Taskbar overlay icons are not shown by the viewer");
            return;
        }
        let local_icon = match &icon.icon {
            IconSource::Icon(info) => {
                let Some((local_icon, bytes)) = icon_to_rgba(info).and_then(|(rgba, width, height)| {
                    let bytes = rgba.len();
                    Icon::from_rgba(rgba, width, height)
                        .inspect_err(|error| debug!(%error, "Unable to create a RAIL window icon"))
                        .ok()
                        .map(|icon| (icon, bytes))
                }) else {
                    debug!(window_id, bpp = info.bpp, "Unsupported RAIL window icon");
                    return;
                };
                if info.cache_entry != IconInfo::NO_CACHE_ENTRY && info.cache_id != IconInfo::NO_CACHE_ID {
                    self.cache_icon((info.cache_id, info.cache_entry), local_icon.clone(), bytes);
                }
                local_icon
            }
            IconSource::Cached(cached) => match self.icon_cache.get(&(cached.cache_id, cached.cache_entry)) {
                Some((icon, _)) => icon.clone(),
                None => {
                    debug!(window_id, ?cached, "Unknown cached RAIL window icon");
                    return;
                }
            },
        };
        let Some(window) = self.windows.get_mut(&window_id) else {
            // The server may send a window's icon before its first state order.
            if self.pending_icons.contains_key(&window_id) {
                // The large icon is the one the taskbar shows; it replaces a queued small one.
                if icon.big {
                    self.pending_icons.insert(window_id, local_icon);
                }
            } else if self.pending_icons.len() < MAX_RAIL_WINDOWS {
                // UNTESTED: a server cannot queue icons for more than MAX_RAIL_WINDOWS unknown windows.
                // This needs a winit event loop to exercise; keep the bound on new entries only.
                self.pending_icons.insert(window_id, local_icon);
            } else {
                debug!(window_id, "Dropping an icon for an unknown RAIL window");
            }
            return;
        };
        // The big icon is the one the taskbar and Alt+Tab show; the title bar takes the small
        // one, or the big one until a small one comes.
        if icon.big {
            if let Some(local) = &window.local {
                set_taskbar_icon(&local.window, Some(local_icon.clone()));
            }
            window.big_icon = Some(local_icon.clone());
        }
        if !icon.big || window.icon.is_none() {
            if let Some(local) = &window.local {
                local.window.set_window_icon(Some(local_icon.clone()));
            }
            window.icon = Some(local_icon);
        }
    }

    /// Stores an icon for later Cached Icon orders, within [`MAX_CACHED_ICON_BYTES`].
    fn cache_icon(&mut self, key: (u8, u16), icon: Icon, bytes: usize) {
        let replaced = self.icon_cache.get(&key).map_or(0, |(_, bytes)| *bytes);
        let total = self.icon_cache_bytes - replaced + bytes;
        if MAX_CACHED_ICON_BYTES < total {
            debug!(?key, "Not caching a RAIL icon beyond the icon cache budget");
            return;
        }
        self.icon_cache.insert(key, (icon, bytes));
        self.icon_cache_bytes = total;
    }

    /// Brings the local window of the server's active window to the front when one of the
    /// RemoteApp windows already has focus, so a server change never takes focus from another
    /// local application.
    fn activate(&self, window_id: u32) {
        if window_id == MonitoredDesktop::NO_ACTIVE_WINDOW {
            return;
        }
        let has_focus = self
            .windows
            .values()
            .filter_map(|window| window.local.as_ref())
            .any(|local| local.window.has_focus());
        let target = self.windows.get(&window_id).and_then(|window| window.local.as_ref());
        if let Some(target) = target
            && has_focus
            && !target.window.has_focus()
        {
            target.window.focus_window();
        }
    }

    fn sync_local_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        context: &softbuffer::Context<DisplayHandle<'static>>,
        window_id: u32,
        changes: ModelChanges,
    ) {
        let owner = self.attachable_owner(window_id);
        let cursor = self.cursor.clone();
        let cursor_hidden = self.cursor_hidden;
        let local_ime = self.local_ime;
        #[cfg(windows)]
        let server_window_tag = self.server_window_tag;
        let Some(window) = self.windows.get_mut(&window_id) else {
            return;
        };
        let model = &window.model;

        let Some(local) = &window.local else {
            if !model.is_visible() {
                return;
            }
            let owner_id = owner.as_ref().map(|(owner_id, _)| *owner_id);
            let owner_window = owner.map(|(_, window)| window);
            match create_local_window(event_loop, context, model, owner_window.as_deref()) {
                Ok(mut local) => {
                    local.owner = owner_id;
                    #[cfg(windows)]
                    {
                        system_commands::forward(&local.window, window_id);
                        if let Some(provider) = server_window_tag {
                            taskbar::tag_server_window(&local.window, provider, window_id);
                        }
                        // Top-level windows group on the taskbar by the server's app.
                        if owner_id.is_none() && model.activates_on_open() {
                            system_commands::send(RailInputEvent::GetApplicationId(GetApplicationIdRequestPdu {
                                window_id,
                            }));
                        }
                    }
                    local.window.set_window_icon(window.icon.clone());
                    set_taskbar_icon(&local.window, window.big_icon.clone());
                    if let Some(cursor) = cursor {
                        local.window.set_cursor(cursor);
                    }
                    local.window.set_cursor_visible(!cursor_hidden);
                    local.window.set_ime_allowed(local_ime);
                    window.local = Some(local);
                    self.attach_owned_windows(event_loop, context, window_id);
                }
                Err(error) => warn!(window_id, %error, "Unable to create a RemoteApp window"),
            }
            return;
        };

        if local.owner != owner.as_ref().map(|(owner_id, _)| *owner_id) {
            // An owner cannot be changed after a window is created, so the window and the
            // windows it owns are created again with the new owner.
            self.recreate_with_owned(event_loop, context, window_id);
            return;
        }
        if changes.title {
            local.window.set_title(&model.title);
        }
        if changes.taskbar {
            set_skip_taskbar(&local.window, model.skips_taskbar());
        }
        if changes.geometry {
            local.window.set_outer_position(PhysicalPosition::new(model.x, model.y));
            let (width, height) = bounded_window_size(model.width, model.height);
            let _ = local.window.request_inner_size(PhysicalSize::new(width, height));
        }
        if changes.show_state {
            match model.show_state {
                ShowState::Hide => local.window.set_visible(false),
                ShowState::Minimized => local.window.set_minimized(true),
                // The server sends the maximized geometry, which the window already follows.
                ShowState::Maximized | ShowState::Show => {
                    local.window.set_minimized(false);
                    local.window.set_visible(true);
                }
            }
        }
        local.window.request_redraw();
    }

    /// The owner a window's local window should be created with: its server owner's local
    /// window, when local windows take owners and the owner has one.
    ///
    /// A window whose owner chain leads back to itself gets no owner, so a cyclic ownership
    /// from the server cannot make owners and owned windows recreate each other forever.
    fn attachable_owner(&self, window_id: u32) -> Option<(u32, Arc<Window>)> {
        if !OWNER_WINDOWS_SUPPORTED {
            return None;
        }
        let owner_id = self.windows.get(&window_id)?.model.owner_window_id?;
        let mut ancestor = Some(owner_id);
        for _ in 0..=MAX_RAIL_WINDOWS {
            match ancestor {
                Some(id) if id == window_id => return None,
                Some(id) => ancestor = self.windows.get(&id).and_then(|window| window.model.owner_window_id),
                None => break,
            }
        }
        let owner = self.windows.get(&owner_id)?.local.as_ref()?;
        Some((owner_id, Arc::clone(&owner.window)))
    }

    /// Recreates the local windows owned by `owner_window_id` that were created while it had
    /// no local window, so they stay above it and minimize with it.
    ///
    /// The owner of a window cannot change after it is created, and the server may show an
    /// owned window before its owner.
    fn attach_owned_windows(
        &mut self,
        event_loop: &ActiveEventLoop,
        context: &softbuffer::Context<DisplayHandle<'static>>,
        owner_window_id: u32,
    ) {
        if !OWNER_WINDOWS_SUPPORTED {
            return;
        }
        let unattached = self
            .windows
            .iter()
            .filter(|(window_id, window)| {
                **window_id != owner_window_id
                    && window.model.owner_window_id == Some(owner_window_id)
                    && window
                        .local
                        .as_ref()
                        .is_some_and(|local| local.owner != Some(owner_window_id))
            })
            .map(|(window_id, _)| *window_id)
            .collect::<Vec<_>>();
        for window_id in unattached {
            self.recreate_with_owned(event_loop, context, window_id);
        }
    }

    /// Destroys the local windows of `window_id` and of every window it owns, directly or
    /// through other owned windows, then creates them again, owners first.
    ///
    /// Destroying a native owner also destroys the windows it owns, so they are dropped
    /// first and recreated with it rather than left pointing at destroyed windows.
    fn recreate_with_owned(
        &mut self,
        event_loop: &ActiveEventLoop,
        context: &softbuffer::Context<DisplayHandle<'static>>,
        window_id: u32,
    ) {
        let mut subtree = vec![window_id];
        let mut index = 0;
        while let Some(&owner_id) = subtree.get(index) {
            subtree.extend(
                self.windows
                    .iter()
                    .filter(|(id, window)| window.model.owner_window_id == Some(owner_id) && !subtree.contains(id))
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>(),
            );
            index += 1;
        }
        // UNTESTED: owned windows are dropped before their owners and recreated after them, so no
        // native window outlives its owner and every owned window comes back. This needs a winit
        // event loop to exercise; keep both orders when changing this.
        for id in subtree.iter().rev() {
            if let Some(window) = self.windows.get_mut(id) {
                window.local = None;
            }
        }
        for id in subtree {
            if self.windows.get(&id).is_some_and(|window| window.local.is_none()) {
                self.sync_local_window(event_loop, context, id, ModelChanges::default());
            }
        }
    }

    /// Applies one graphics pipeline window update for the RAIL window it names.
    pub(crate) fn apply_surface_update(
        &mut self,
        window_id: u64,
        size: (u16, u16),
        region: &ExclusiveRectangle,
        rgba: &[u8],
    ) {
        let Ok(rail_window_id) = u32::try_from(window_id) else {
            debug!(window_id, "Graphics pipeline update for an unknown RAIL window");
            return;
        };
        let other_windows_pixels = self
            .windows
            .iter()
            .filter(|(id, _)| **id != rail_window_id)
            .filter_map(|(_, window)| window.pixels.as_ref())
            .map(|pixels| pixels.pixels.len())
            .sum();
        let Some(window) = self.windows.get_mut(&rail_window_id) else {
            debug!(window_id, "Graphics pipeline update for an unknown RAIL window");
            return;
        };
        if !fits_window_pixel_budget(size, other_windows_pixels) {
            debug!(
                window_id,
                ?size,
                "Graphics pipeline window content beyond the pixel budget"
            );
            // The window falls back to its rectangle of the session frame.
            window.pixels = None;
            return;
        }
        window.pixels.get_or_insert_default().apply(size, region, rgba);
        if let Some(local) = &window.local {
            local.window.request_redraw();
        }
    }

    /// Returns the model of a RAIL window.
    pub(crate) fn model(&self, window_id: u32) -> Option<&RailWindowModel> {
        self.windows.get(&window_id).map(|window| &window.model)
    }

    /// Returns the local window of a RAIL window, while it is shown.
    pub(crate) fn local_window(&self, window_id: u32) -> Option<Arc<Window>> {
        let local = self.windows.get(&window_id)?.local.as_ref()?;
        Some(Arc::clone(&local.window))
    }

    /// Records where a window went after a local move or resize, so input keeps mapping to it.
    pub(crate) fn set_origin(&mut self, window_id: u32, x: i32, y: i32) {
        if let Some(window) = self.windows.get_mut(&window_id) {
            window.model.x = x;
            window.model.y = y;
        }
    }

    /// Returns the RAIL window ID of a local window.
    pub(crate) fn find(&self, id: WindowId) -> Option<u32> {
        self.windows.iter().find_map(|(window_id, window)| {
            window
                .local
                .as_ref()
                .is_some_and(|local| local.window.id() == id)
                .then_some(*window_id)
        })
    }

    pub(crate) fn request_redraw_all(&self) {
        for local in self.windows.values().filter_map(|window| window.local.as_ref()) {
            local.window.request_redraw();
        }
    }

    /// Applies a server pointer shape to every local window and shows the pointer.
    pub(crate) fn set_cursor(&mut self, cursor: Cursor) {
        for local in self.windows.values().filter_map(|window| window.local.as_ref()) {
            local.window.set_cursor(cursor.clone());
            local.window.set_cursor_visible(true);
        }
        self.cursor = Some(cursor);
        self.cursor_hidden = false;
    }

    pub(crate) fn set_cursor_visible(&mut self, visible: bool) {
        for local in self.windows.values().filter_map(|window| window.local.as_ref()) {
            local.window.set_cursor_visible(visible);
        }
        self.cursor_hidden = !visible;
    }

    /// The shown windows, topmost first, with their rectangle in session image pixels, as the Teams call video overlay
    /// places elements in them.
    ///
    /// The windows the server's z-order lists come first, in its order, then the others by ID.
    ///
    /// UNTESTED: the order, and each rectangle is the local window's size at the window's server screen position less the desktop
    /// origin, the same translation the overlay applies to the elements' geometry, so an element lands at the place in
    /// the window where the server laid it out; another origin or size would put the video beside its window content.
    #[cfg(feature = "teams")]
    fn teams_video_windows(&self) -> Vec<(u32, TeamsVideoRect)> {
        let unlisted = self.windows.keys().filter(|id| !self.z_order.contains(id));
        self.z_order
            .iter()
            .chain(unlisted)
            .filter_map(|window_id| self.windows.get_key_value(window_id))
            .filter(|(_, window)| window.model.is_visible())
            .filter_map(|(&window_id, window)| {
                let size = window.local.as_ref()?.window.inner_size();
                let (x, y) = (window.model.x, window.model.y);
                Some((
                    window_id,
                    TeamsVideoRect {
                        x: i64::from(x) - i64::from(self.desktop_origin.0),
                        y: i64::from(y) - i64::from(self.desktop_origin.1),
                        width: size.width,
                        height: size.height,
                    },
                ))
            })
            .collect()
    }

    /// Paints a RAIL window from its graphics pipeline content, or from the session frame, with the Teams call video
    /// it holds over it.
    pub(crate) fn draw(
        &mut self,
        #[cfg(feature = "teams")] teams_video: &TeamsVideoOverlay,
        window_id: u32,
        frame: &[u32],
        frame_size: (u16, u16),
    ) {
        #[cfg(feature = "teams")]
        let teams_windows = if teams_video.is_empty() {
            Vec::new()
        } else {
            self.teams_video_windows()
        };
        let Some(window) = self.windows.get_mut(&window_id) else {
            return;
        };
        let Some(local) = window.local.as_mut() else {
            return;
        };
        let size = local.window.inner_size();
        let (Some(width), Some(height)) = (
            core::num::NonZeroU32::new(size.width),
            core::num::NonZeroU32::new(size.height),
        ) else {
            return;
        };
        if !fits_window_area(size.width, size.height) {
            // The platform may size a window past what it was asked for; painting it would
            // allocate a buffer beyond the window pixel budget.
            debug!(
                window_id,
                ?size,
                "RemoteApp window beyond the pixel budget is not painted"
            );
            return;
        }
        let pixels = match &window.pixels {
            Some(pixels) => pixels.crop(size.width, size.height),
            None if frame.is_empty() => return,
            // UNTESTED: painting passes the desktop origin `set_desktop_origin` was given; reaching this needs a viewer
            // with live windows, which the test suites cannot open.
            None => window
                .model
                .session_pixels(self.desktop_origin, frame, frame_size, (size.width, size.height)),
        };
        #[cfg(feature = "teams")]
        let pixels = {
            let mut pixels = pixels;
            // Graphics pipeline content carries alpha, which the video covers opaquely.
            let alpha = if window.pixels.is_some() { 0xFF } else { 0 };
            teams_video.composite_window(&mut pixels, &teams_windows, window_id, alpha);
            pixels
        };
        // Content with transparency, such as client-side shadows, shows through to the windows
        // below instead of as black; the session frame has no alpha.
        #[cfg(windows)]
        if window.pixels.is_some()
            && (local.layered || pixels.iter().any(|pixel| pixel >> 24 != 0xFF))
            && layered::present(&local.window, &pixels, size.width, size.height)
        {
            local.layered = true;
            return;
        }
        if let Err(error) = local.surface.resize(width, height) {
            debug!(window_id, %error, "Unable to resize a RemoteApp window surface");
            return;
        }
        match local.surface.buffer_mut() {
            Ok(mut buffer) => {
                // softbuffer takes 0x00RRGGBB.
                for (target, pixel) in buffer.iter_mut().zip(&pixels) {
                    *target = pixel & 0x00FF_FFFF;
                }
                if let Err(error) = buffer.present() {
                    debug!(window_id, %error, "Unable to present a RemoteApp window");
                }
            }
            Err(error) => debug!(window_id, %error, "Unable to map a RemoteApp window surface"),
        }
    }
}

fn create_local_window(
    event_loop: &ActiveEventLoop,
    context: &softbuffer::Context<DisplayHandle<'static>>,
    model: &RailWindowModel,
    owner: Option<&Window>,
) -> anyhow::Result<LocalWindow> {
    let (width, height) = bounded_window_size(model.width, model.height);
    let attributes = WindowAttributes::default()
        .with_title(model.title.clone())
        .with_decorations(false)
        .with_position(PhysicalPosition::new(model.x, model.y))
        .with_inner_size(PhysicalSize::new(width, height))
        .with_active(model.activates_on_open());
    let attributes = windows_attributes(attributes, model, owner);
    let window = Arc::new(event_loop.create_window(attributes)?);
    if model.show_state == ShowState::Minimized {
        window.set_minimized(true);
    }
    let surface = softbuffer::Surface::new(context, Arc::clone(&window))
        .map_err(|error| anyhow::anyhow!("unable to create a window surface: {error}"))?;
    Ok(LocalWindow {
        window,
        surface,
        owner: None,
        #[cfg(windows)]
        layered: false,
    })
}

/// Whether local windows take an owner window, which only the Windows backend supports.
const OWNER_WINDOWS_SUPPORTED: bool = cfg!(windows);

#[cfg(windows)]
fn windows_attributes(
    attributes: WindowAttributes,
    model: &RailWindowModel,
    owner: Option<&Window>,
) -> WindowAttributes {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use winit::platform::windows::WindowAttributesExtWindows as _;

    let attributes = attributes.with_skip_taskbar(model.skips_taskbar());
    let owner = owner
        .and_then(|owner| owner.window_handle().ok())
        .and_then(|handle| match handle.as_raw() {
            RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
            _ => None,
        });
    match owner {
        // Owned windows stay above their owner and minimize with it, like on the server.
        Some(owner) => attributes.with_owner_window(owner),
        None => attributes,
    }
}

#[cfg(windows)]
fn set_skip_taskbar(window: &Window, skip: bool) {
    use winit::platform::windows::WindowExtWindows as _;

    window.set_skip_taskbar(skip);
}

#[cfg(not(windows))]
fn set_skip_taskbar(_window: &Window, _skip: bool) {}

#[cfg(not(windows))]
fn windows_attributes(
    attributes: WindowAttributes,
    _model: &RailWindowModel,
    _owner: Option<&Window>,
) -> WindowAttributes {
    attributes
}
