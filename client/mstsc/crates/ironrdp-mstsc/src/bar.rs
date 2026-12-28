//! The native Win32 connection bar, a small popup window at the top of the screen while a session is full screen.
//!
//! The remote desktop is a native child window that covers the application window, so the bar is a topmost owned popup above it.

use core::cell::Cell;
use core::ffi::c_void;
use core::ptr;
use core::time::Duration;
use std::rc::Rc;
use std::time::Instant;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreatePen, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW,
    EndPaint, FillRect, FrameRect, HBRUSH, HGDIOBJ, InvalidateRect, LineTo, MoveToEx, PAINTSTRUCT, PS_SOLID,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_SELECTED, WM_MOUSELEAVE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CANCEL, VK_CONTROL, VK_ESCAPE,
    VK_MENU, VK_PAUSE, VK_RETURN, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, BS_OWNERDRAW, CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST,
    IsWindowVisible, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SetWindowPos, ShowWindow, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_COMMAND, WM_DRAWITEM, WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS, WM_MOUSEMOVE, WM_NCDESTROY,
    WM_PAINT, WM_SETFOCUS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_TABSTOP,
};
use windows_core::{PCWSTR, Result, w};

use crate::art::{self, BarGlyph};
use crate::events::NetworkStatus;
use crate::ui::Shell;
use crate::winui::{self, OwnedBrush, OwnedFont, colorref_from_argb};
use crate::{dialogs, store, win};

const BAR_CLASS: PCWSTR = w!("IronRdpMstscBar");
const BUTTON_SUBCLASS_ID: usize = 10;

const ID_PIN: u16 = 2000;
const ID_QUALITY: u16 = 2001;
const ID_MINIMIZE: u16 = 2002;
const ID_RESTORE: u16 = 2003;
const ID_CLOSE: u16 = 2004;
const BUTTON_IDS: [u16; 5] = [ID_PIN, ID_QUALITY, ID_MINIMIZE, ID_RESTORE, ID_CLOSE];

const END_PANEL: i32 = 8;
const GEOMETRY_PREFERENCE: &str = "ConnectionBarGeometry";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragKind {
    Move,
    Left,
    Right,
}

#[derive(Clone, Copy)]
struct Drag {
    kind: DragKind,
    pointer: (i32, i32),
    left: i32,
    width: i32,
}

impl Drag {
    fn geometry(self, x: i32, monitor: RECT, minimum: i32) -> Option<(i32, i32)> {
        let delta = x.saturating_sub(self.pointer.0);
        let right = self.left.saturating_add(self.width);
        match self.kind {
            DragKind::Move => {
                let left = self.left.saturating_add(delta);
                if monitor.left <= left && i64::from(left) + i64::from(self.width) <= i64::from(monitor.right) {
                    Some((left, self.width))
                } else {
                    None
                }
            }
            DragKind::Left => {
                let left = self.left.saturating_add(delta).clamp(monitor.left, right - minimum);
                Some((left, right - left))
            }
            DragKind::Right => Some((
                self.left,
                self.width
                    .saturating_add(delta)
                    .clamp(minimum, monitor.right - self.left),
            )),
        }
    }

    fn pulled_down(self, y: i32, height: i32) -> bool {
        self.kind == DragKind::Move && i64::from(height) * 5 / 4 < i64::from(y) - i64::from(self.pointer.1)
    }
}

pub(crate) enum Action {
    Pass,
    Handled,
    FocusOwner,
    Restore,
    PullDown((i32, i32)),
    ShowInfo,
    Minimize,
    ConfirmDisconnect,
    PinResult { error: Option<String>, focus_owner: bool },
}

#[derive(Clone, Copy)]
struct Metrics {
    percent: i32,
    height: i32,
    font: i32,
    text_inset: i32,
}

impl Metrics {
    fn at(scale: f64) -> Self {
        let (percent, height, font, text_inset) = if scale <= 1.0 {
            (52, 32, 14, 8)
        } else if scale <= 1.25 {
            (65, 40, 18, 22)
        } else if scale <= 1.5 {
            (78, 48, 21, 32)
        } else {
            (104, 64, 28, 58)
        };
        Self {
            percent,
            height,
            font,
            text_inset,
        }
    }
}

/// The preference that records whether the bar stays down.
pub(crate) const PIN_BAR: &str = "PinConnectionBar";

/// How long an unpinned bar stays after the pointer leaves it.
const LINGER: Duration = Duration::from_secs(3);
const INITIAL_LINGER: Duration = Duration::from_secs(5);

/// How long the pointer must rest on the top edge before a hidden bar drops down.
const DWELL: Duration = Duration::from_millis(250);

/// What the pointer's position asks of the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Reveal,
    Conceal,
    Stay,
}

/// Decides when the bar drops down and when it goes away again, from the pointer alone.
struct Autohide {
    monitor: Cell<RECT>,
    /// The origin and size of the bar on its monitor, in physical screen pixels.
    position: Cell<(i32, i32)>,
    size: Cell<(i32, i32)>,
    /// How far the pointer may drift while it rests on the edge.
    slop: (i32, i32),
    visible: Cell<bool>,
    first_show: Cell<bool>,
    linger: Cell<Duration>,
    last_active: Cell<Instant>,
    /// Where and since when the pointer has rested on the top edge.
    resting: Cell<Option<((i32, i32), Instant)>>,
}

impl Autohide {
    fn new(monitor: RECT, position: (i32, i32), size: (i32, i32), slop: (i32, i32), now: Instant) -> Self {
        Self {
            monitor: Cell::new(monitor),
            position: Cell::new(position),
            size: Cell::new(size),
            slop,
            visible: Cell::new(false),
            first_show: Cell::new(true),
            linger: Cell::new(INITIAL_LINGER),
            last_active: Cell::new(now),
            resting: Cell::new(None),
        }
    }

    fn shown(&self, now: Instant) {
        self.linger.set(if self.first_show.replace(false) {
            INITIAL_LINGER
        } else {
            LINGER
        });
        self.visible.set(true);
        self.last_active.set(now);
        self.resting.set(None);
    }

    fn hidden(&self) {
        self.visible.set(false);
        self.resting.set(None);
    }

    fn relocated(&self, monitor: RECT, position: (i32, i32), size: (i32, i32), now: Instant) {
        self.monitor.set(monitor);
        self.position.set(position);
        self.size.set(size);
        self.resting.set(None);
        self.last_active.set(now);
        self.linger.set(LINGER);
    }

    /// `active` says whether this application owns the foreground window; the bar stays away otherwise.
    /// A pinned bar and a pointer on the bar both keep it down.
    fn step(&self, pointer: (i32, i32), active: bool, pinned: bool, now: Instant) -> Step {
        let visible = self.visible.get();
        if !active {
            self.resting.set(None);
            return if visible { Step::Conceal } else { Step::Stay };
        }
        let (left, top) = self.position.get();
        let (width, height) = self.size.get();
        let across = (left..left + width).contains(&pointer.0);
        if visible {
            if pinned || (across && (top..top + height).contains(&pointer.1)) {
                self.last_active.set(now);
                self.linger.set(LINGER);
                return Step::Stay;
            }
            return if now.saturating_duration_since(self.last_active.get()) < self.linger.get() {
                Step::Stay
            } else {
                Step::Conceal
            };
        }
        if pinned {
            return Step::Reveal;
        }
        let monitor = self.monitor.get();
        if !((monitor.left..monitor.right).contains(&pointer.0) && (monitor.top..monitor.top + 5).contains(&pointer.1))
        {
            self.resting.set(None);
            return Step::Stay;
        }
        match self.resting.get() {
            Some((at, since)) if squared_distance(pointer, at) <= i64::from(self.slop.0) * i64::from(self.slop.1) => {
                if now.saturating_duration_since(since) < DWELL {
                    Step::Stay
                } else {
                    Step::Reveal
                }
            }
            _ => {
                self.resting.set(Some((pointer, now)));
                Step::Stay
            }
        }
    }
}

pub(crate) struct Bar {
    handle: HWND,
    tooltip: HWND,
    buttons: [HWND; 5],
    hovered: Cell<Option<usize>>,
    focused: Cell<bool>,
    current: Cell<usize>,
    keyboard: Cell<bool>,
    pinned: Cell<bool>,
    scale: Cell<f64>,
    border: i32,
    drag: Cell<Option<Drag>>,
    controls: bool,
    network: Cell<Option<NetworkStatus>>,
    colors: Cell<win::BarColors>,
    theme_checked: Cell<Instant>,
    title: String,
    autohide: Autohide,
}

impl Bar {
    /// Builds the bar for `address`, centred at the top of the session's monitor, without showing it.
    pub(crate) fn create(
        shell: &Rc<Shell>,
        owner: HWND,
        address: &str,
        scale: f64,
        monitor: RECT,
        pinned: bool,
        controls: bool,
    ) -> Result<Self> {
        winui::register_class(BAR_CLASS, Some(bar_proc), CS_DBLCLKS, HBRUSH::default())?;
        let saved = read_geometry().unwrap_or_else(|error| {
            dialogs::message(
                shell,
                &format!("The saved connection bar position could not be read: {error}"),
            );
            None
        });
        let border = i32::from(win::legacy_bar_border()?);
        let (position, mut size) = restored_placement(monitor, scale, saved);
        size.1 += border;
        let colors = win::bar_colors()?;
        let module = winui::instance()?;
        // SAFETY: `BAR_CLASS` is registered and `owner` is a live session window on this thread.
        let handle = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                BAR_CLASS,
                w!("Connection bar"),
                WS_POPUP,
                position.0,
                position.1,
                size.0,
                size.1,
                Some(owner),
                None,
                Some(module),
                None,
            )?
        };
        win::install_bar(handle, crate::ui::bar_native)?;
        win::shadow_bar(handle, owner, colors.high_contrast)?;
        let tooltip = winui::create_tooltip(handle)?;

        let pinned_initial = pinned && controls;
        let network_initial = shell.network.get();
        let make_button = |id: u16, name: &str, index: usize| -> Result<HWND> {
            let hwnd = winui::create_control(
                handle,
                w!("BUTTON"),
                name,
                WINDOW_STYLE(u32::try_from(BS_OWNERDRAW).unwrap_or(0xB)) | WS_TABSTOP,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                id,
                None,
            )?;
            // SAFETY: `button_subclass` matches the subclass ABI and `hwnd` belongs to this UI thread.
            unsafe { SetWindowSubclass(hwnd, Some(button_subclass), BUTTON_SUBCLASS_ID, index).ok()? };
            Ok(hwnd)
        };
        let pin = make_button(ID_PIN, pin_accessible_name(pinned_initial), 0)?;
        let quality = make_button(ID_QUALITY, &quality_tip(network_initial), 1)?;
        let minimize = make_button(ID_MINIMIZE, "Minimize", 2)?;
        let restore = make_button(ID_RESTORE, "Restore", 3)?;
        let close = make_button(ID_CLOSE, "Close", 4)?;

        winui::tooltip_add_control(tooltip, handle, pin, pin_tip(pinned_initial));
        winui::tooltip_add_control(tooltip, handle, quality, &quality_tip(network_initial));
        winui::tooltip_add_control(tooltip, handle, minimize, "Minimize");
        winui::tooltip_add_control(tooltip, handle, restore, "Restore");
        winui::tooltip_add_control(tooltip, handle, close, "Close");

        let bar = Self {
            handle,
            tooltip,
            buttons: [pin, quality, minimize, restore, close],
            hovered: Cell::new(None),
            focused: Cell::new(false),
            current: Cell::new(0),
            keyboard: Cell::new(false),
            pinned: Cell::new(pinned_initial),
            scale: Cell::new(scale),
            border,
            drag: Cell::new(None),
            controls,
            network: Cell::new(network_initial),
            colors: Cell::new(colors),
            theme_checked: Cell::new(Instant::now()),
            title: crate::profile::split_server_address(address).0,
            autohide: Autohide::new(monitor, position, size, win::rest_slop(), Instant::now()),
        };
        bar.layout_buttons();
        bar.sync_button_visibility();
        Ok(bar)
    }

    fn layout_buttons(&self) {
        let width = self.autohide.size.get().0;
        let height = Metrics::at(self.scale.get()).height;
        let button_w = height * 3 / 2;
        winui::set_rect(self.buttons[0], END_PANEL, 0, button_w, height);
        winui::set_rect(self.buttons[1], END_PANEL + button_w, 0, button_w, height);
        winui::set_rect(self.buttons[2], width - END_PANEL - 3 * button_w, 0, button_w, height);
        winui::set_rect(self.buttons[3], width - END_PANEL - 2 * button_w, 0, button_w, height);
        winui::set_rect(self.buttons[4], width - END_PANEL - button_w, 0, button_w, height);
    }

    fn sync_button_visibility(&self) {
        winui::show(self.buttons[0], self.controls);
        winui::show(self.buttons[1], self.controls && self.network.get().is_some());
        winui::show(self.buttons[2], true);
        winui::show(self.buttons[3], true);
        winui::show(self.buttons[4], true);
    }

    fn invalidate(&self) {
        // SAFETY: `self.handle` is a live window owned by this thread.
        let _ = unsafe { InvalidateRect(Some(self.handle), None, false) };
        for button in self.buttons {
            // SAFETY: each button is a live child window of `self.handle`.
            let _ = unsafe { InvalidateRect(Some(button), None, false) };
        }
    }

    pub(crate) fn set_network(&self, status: Option<NetworkStatus>) {
        self.network.set(status);
        let tip = quality_tip(status);
        winui::set_text(self.buttons[1], &tip);
        winui::tooltip_update_control(self.tooltip, self.handle, self.buttons[1], &tip);
        self.sync_button_visibility();
        self.invalidate();
    }

    pub(crate) fn place(&self, monitor: RECT, scale: f64) -> Result<()> {
        if monitor == self.autohide.monitor.get() && (scale - self.scale.get()).abs() < f64::EPSILON {
            return Ok(());
        }
        self.drag.set(None);
        win::release_mouse(self.handle)?;
        let saved = Some((self.autohide.position.get().0, self.autohide.size.get().0));
        let (position, mut size) = restored_placement(monitor, scale, saved);
        size.1 += self.border;
        self.scale.set(scale);
        self.autohide.relocated(monitor, position, size, Instant::now());
        // SAFETY: `self.handle` is a live popup window owned by this thread.
        unsafe {
            SetWindowPos(
                self.handle,
                Some(HWND_TOPMOST),
                position.0,
                position.1,
                size.0,
                size.1,
                SWP_NOACTIVATE,
            )?;
        }
        self.layout_buttons();
        self.invalidate();
        Ok(())
    }

    /// Shows the bar above the other windows without taking the keyboard focus from the session.
    pub(crate) fn reveal(&self, owner: HWND) -> Result<()> {
        let pos = self.autohide.position.get();
        let size = self.autohide.size.get();
        // SAFETY: `self.handle` is a live topmost popup window.
        unsafe {
            SetWindowPos(
                self.handle,
                Some(HWND_TOPMOST),
                pos.0,
                pos.1,
                size.0,
                size.1,
                SWP_NOACTIVATE,
            )?;
        }
        if self.border == 0 {
            win::round_bar(self.handle)?;
        }
        win::shadow_bar(self.handle, owner, self.colors.get().high_contrast)?;
        // SAFETY: reveals the bar without taking keyboard focus.
        let _ = unsafe { ShowWindow(self.handle, SW_SHOWNOACTIVATE) };
        self.autohide.shown(Instant::now());
        self.invalidate();
        Ok(())
    }

    pub(crate) fn conceal(&self) -> Result<()> {
        self.drag.set(None);
        win::release_mouse(self.handle)?;
        if self.autohide.visible.get() {
            // SAFETY: hides the live bar window.
            let _ = unsafe { ShowWindow(self.handle, SW_HIDE) };
        }
        self.autohide.hidden();
        Ok(())
    }

    pub(crate) fn close(self) -> Result<()> {
        let released = win::release_mouse(self.handle);
        // SAFETY: destroys the live bar window owned by this thread.
        let destroyed = unsafe { DestroyWindow(self.handle) };
        released.and(destroyed)
    }

    pub(crate) fn refresh_colors(&self, owner: HWND) -> Result<()> {
        let now = Instant::now();
        if now.duration_since(self.theme_checked.get()) < Duration::from_secs(1) || self.drag.get().is_some() {
            return Ok(());
        }
        self.theme_checked.set(now);
        let colors = win::bar_colors()?;
        win::shadow_bar(self.handle, owner, colors.high_contrast)?;
        if colors == self.colors.get() {
            return Ok(());
        }
        self.colors.set(colors);
        self.invalidate();
        Ok(())
    }

    pub(crate) fn focus(&self) -> Result<()> {
        self.keyboard.set(true);
        let index = if self.controls { 0 } else { 2 };
        self.focus_button(index)
    }

    fn focus_button(&self, index: usize) -> Result<()> {
        let button = self.buttons[index];
        // SAFETY: `button` is a live child window of this thread's bar.
        let _ = unsafe { SetFocus(Some(button)) };
        // SAFETY: querying focus on this thread has no preconditions.
        if unsafe { GetFocus() } != button {
            return Err(windows_core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "connection bar button refused keyboard focus",
            ));
        }
        self.current.set(index);
        self.focused.set(true);
        self.invalidate();
        Ok(())
    }

    pub(crate) fn step(&self, pointer: (i32, i32), active: bool, modal: bool) -> Step {
        if !self.controls && !self.autohide.visible.get() {
            return Step::Stay;
        }
        self.autohide.step(
            pointer,
            active,
            modal || self.pinned.get() || self.focused.get() || self.drag.get().is_some(),
            Instant::now(),
        )
    }

    pub(crate) fn on_paint(&self) {
        let mut paint = PAINTSTRUCT::default();
        // SAFETY: `self.handle` is a live window handling `WM_PAINT`.
        let hdc = unsafe { BeginPaint(self.handle, &mut paint) };
        let colors = self.colors.get();
        let size = self.autohide.size.get();
        let full = RECT {
            left: 0,
            top: 0,
            right: size.0,
            bottom: size.1,
        };
        let bg = OwnedBrush::solid(colorref_from_argb(colors.background));
        // SAFETY: `hdc` and `full` are valid during paint.
        unsafe { FillRect(hdc, &full, bg.handle()) };

        let metrics = Metrics::at(self.scale.get());
        let button_w = metrics.height * 3 / 2;
        let text_inset = END_PANEL + 3 * button_w + metrics.text_inset;
        let mut title_rect = RECT {
            left: text_inset,
            top: 0,
            right: (size.0 - text_inset).max(text_inset),
            bottom: metrics.height,
        };
        let font = OwnedFont::new(96, f64::from(metrics.font), false);
        // SAFETY: `hdc` and `font` are live.
        let old_font = unsafe { SelectObject(hdc, font.handle().into()) };
        // SAFETY: `hdc` is live.
        unsafe { SetBkMode(hdc, TRANSPARENT) };
        // SAFETY: `hdc` is live.
        unsafe { SetTextColor(hdc, colorref_from_argb(colors.foreground)) };
        let mut wide: Vec<u16> = self.title.encode_utf16().collect();
        // SAFETY: `hdc`, `wide`, and `title_rect` are valid.
        unsafe {
            DrawTextW(
                hdc,
                &mut wide,
                &mut title_rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
        // SAFETY: restores the prior font before `font` drops.
        unsafe { SelectObject(hdc, old_font) };

        if self.border > 0 {
            // SAFETY: creates a 1-pixel solid pen for the Windows 10 side and bottom border.
            let pen = unsafe { CreatePen(PS_SOLID, self.border, colorref_from_argb(colors.border)) };
            // SAFETY: selects the pen into `hdc`.
            let old_pen = unsafe { SelectObject(hdc, pen.into()) };
            // SAFETY: draws left, bottom, and right borders.
            let _ = unsafe { MoveToEx(hdc, 0, 0, None) };
            // SAFETY: line to bottom-left.
            let _ = unsafe { LineTo(hdc, 0, size.1 - 1) };
            // SAFETY: line to bottom-right.
            let _ = unsafe { LineTo(hdc, size.0 - 1, size.1 - 1) };
            // SAFETY: line to top-right.
            let _ = unsafe { LineTo(hdc, size.0 - 1, -1) };
            // SAFETY: restores prior pen.
            unsafe { SelectObject(hdc, old_pen) };
            // SAFETY: deletes the temporary pen.
            let _ = unsafe { DeleteObject(HGDIOBJ(pen.0)) };
        }

        // SAFETY: balances `BeginPaint`.
        let _ = unsafe { EndPaint(self.handle, &paint) };
    }

    pub(crate) fn on_draw_item(&self, item: &DRAWITEMSTRUCT) -> bool {
        let index = match u16::try_from(item.CtlID).unwrap_or(0) {
            ID_PIN => 0,
            ID_QUALITY => 1,
            ID_MINIMIZE => 2,
            ID_RESTORE => 3,
            ID_CLOSE => 4,
            _ => return false,
        };
        let colors = self.colors.get();
        let hovered = self.hovered.get() == Some(index);
        let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
        let (bg_argb, fg_argb) = if index == 4 {
            if pressed {
                (colors.close, colors.close_pressed_foreground)
            } else if hovered {
                (colors.close, colors.close_foreground)
            } else {
                (colors.background, colors.foreground)
            }
        } else if pressed {
            (colors.pressed, colors.pressed_foreground)
        } else if hovered {
            (colors.hover, colors.hover_foreground)
        } else {
            (colors.background, colors.foreground)
        };
        let bg = OwnedBrush::solid(colorref_from_argb(bg_argb));
        // SAFETY: `item.hDC` and `item.rcItem` are valid during `WM_DRAWITEM`.
        unsafe { FillRect(item.hDC, &item.rcItem, bg.handle()) };

        let icon = Metrics::at(self.scale.get()).height / 2;
        let w = item.rcItem.right - item.rcItem.left;
        let h = item.rcItem.bottom - item.rcItem.top;
        let icon_rect = RECT {
            left: item.rcItem.left + (w - icon) / 2,
            top: item.rcItem.top + (h - icon) / 2,
            right: item.rcItem.left + (w - icon) / 2 + icon,
            bottom: item.rcItem.top + (h - icon) / 2 + icon,
        };
        match index {
            0 => art::draw_bar_glyph(
                item.hDC,
                icon_rect,
                if self.pinned.get() {
                    BarGlyph::Unpin
                } else {
                    BarGlyph::Pin
                },
                fg_argb,
                bg_argb,
            ),
            1 => {
                let level = self.network.get().map_or(0, |status| status.quality);
                art::draw_quality_glyph(item.hDC, icon_rect, level, fg_argb, bg_argb);
            }
            2 => art::draw_bar_glyph(item.hDC, icon_rect, BarGlyph::Minimize, fg_argb, bg_argb),
            3 => art::draw_bar_glyph(item.hDC, icon_rect, BarGlyph::Restore, fg_argb, bg_argb),
            4 => art::draw_bar_glyph(item.hDC, icon_rect, BarGlyph::Close, fg_argb, bg_argb),
            _ => {}
        }

        if self.keyboard.get() && self.focused.get() && self.current.get() == index {
            let border = OwnedBrush::solid(colorref_from_argb(fg_argb));
            // SAFETY: draws a 1-pixel keyboard focus outline inside `item.rcItem`.
            unsafe { FrameRect(item.hDC, &item.rcItem, border.handle()) };
        }
        true
    }

    pub(crate) fn on_command(&self, id: u16, code: u16) -> Action {
        if code != u16::try_from(BN_CLICKED).unwrap_or(0) {
            return Action::Pass;
        }
        match id {
            ID_PIN => {
                let value = !self.pinned.get();
                self.pinned.set(value);
                winui::set_text(self.buttons[0], pin_accessible_name(value));
                winui::tooltip_update_control(self.tooltip, self.handle, self.buttons[0], pin_tip(value));
                self.invalidate();
                let error = store::set_preference_flag(PIN_BAR, value)
                    .err()
                    .map(|error| format!("The pin setting could not be saved: {error}"));
                Action::PinResult {
                    error,
                    focus_owner: !self.keyboard.get(),
                }
            }
            ID_QUALITY => Action::ShowInfo,
            ID_MINIMIZE => Action::Minimize,
            ID_RESTORE => Action::Restore,
            ID_CLOSE => Action::ConfirmDisconnect,
            _ => Action::Pass,
        }
    }

    pub(crate) fn on_button_hover(&self, index: Option<usize>) {
        if self.hovered.replace(index) != index {
            self.invalidate();
        }
    }

    pub(crate) fn on_button_focus(&self, index: usize, gained: bool) {
        if gained {
            self.current.set(index);
            self.focused.set(true);
        } else {
            // SAFETY: querying current focus has no preconditions.
            let next = unsafe { GetFocus() };
            let still_on_bar = next == self.handle || self.buttons.contains(&next);
            self.focused.set(still_on_bar);
        }
        self.invalidate();
    }

    pub(crate) fn on_key(&self, vkey: u16) -> Action {
        let down = |vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| {
            // SAFETY: querying key state has no preconditions.
            let state = unsafe { GetKeyState(i32::from(vk.0)) };
            state < 0
        };
        let ctrl_alt = down(VK_CONTROL) && down(VK_MENU);
        if (vkey == VK_PAUSE.0 || vkey == VK_CANCEL.0) && ctrl_alt {
            return Action::Restore;
        }
        if vkey == VK_TAB.0 {
            self.keyboard.set(true);
            let backward = down(VK_SHIFT);
            let start = self.current.get();
            let count = self.buttons.len();
            for offset in 1..=count {
                let index = if backward {
                    (start + count - offset) % count
                } else {
                    (start + offset) % count
                };
                let button = self.buttons[index];
                // SAFETY: querying visibility of our own live button.
                let visible = unsafe { IsWindowVisible(button) }.as_bool();
                if visible && win::is_enabled(button) {
                    let _ = self.focus_button(index);
                    break;
                }
            }
            return Action::Handled;
        }
        if vkey == VK_RETURN.0 {
            let index = self.current.get();
            if let (Some(&button), Some(&id)) = (self.buttons.get(index), BUTTON_IDS.get(index)) {
                // SAFETY: querying visibility of our own live button.
                let visible = unsafe { IsWindowVisible(button) }.as_bool();
                if visible && win::is_enabled(button) {
                    return self.on_command(id, u16::try_from(BN_CLICKED).unwrap_or(0));
                }
            }
            return Action::Handled;
        }
        if vkey == VK_ESCAPE.0 {
            self.keyboard.set(false);
            self.focused.set(false);
            return Action::FocusOwner;
        }
        Action::Pass
    }

    pub(crate) fn input(&self, input: win::BarInput) -> core::result::Result<Action, String> {
        match input {
            win::BarInput::Cursor => {
                let pointer = win::cursor().map_err(|error| error.message())?;
                let origin = self.autohide.position.get();
                if matches!(
                    self.hit_test((pointer.0 - origin.0, pointer.1 - origin.1)),
                    Some(DragKind::Left | DragKind::Right)
                ) {
                    win::resize_cursor().map_err(|error| error.message())?;
                    Ok(Action::Handled)
                } else {
                    Ok(Action::Pass)
                }
            }
            win::BarInput::Activate => {
                self.keyboard.set(false);
                Ok(Action::FocusOwner)
            }
            win::BarInput::Pressed(point) => {
                self.keyboard.set(false);
                let Some(kind) = self.hit_test(point) else {
                    return Ok(Action::Pass);
                };
                let pointer = win::screen_point(self.handle, point).map_err(|error| error.message())?;
                win::capture_mouse(self.handle).map_err(|error| error.message())?;
                self.drag.set(Some(Drag {
                    kind,
                    pointer,
                    left: self.autohide.position.get().0,
                    width: self.autohide.size.get().0,
                }));
                Ok(Action::Handled)
            }
            win::BarInput::Moved(point) => {
                let Some(drag) = self.drag.get() else {
                    return Ok(Action::Pass);
                };
                let pointer = win::screen_point(self.handle, point).map_err(|error| error.message())?;
                let height = self.autohide.size.get().1;
                if drag.pulled_down(pointer.1, height) {
                    self.drag.set(None);
                    win::release_mouse(self.handle).map_err(|error| error.message())?;
                    return Ok(Action::PullDown(pointer));
                }
                let monitor = self.autohide.monitor.get();
                let minimum = (Metrics::at(self.scale.get()).height * 14).min(monitor.right - monitor.left);
                let Some((left, width)) = drag.geometry(pointer.0, monitor, minimum) else {
                    return Ok(Action::Handled);
                };
                let position = (left, monitor.top);
                let size = (width, height);
                self.autohide.relocated(monitor, position, size, Instant::now());
                // SAFETY: moves and resizes our own bar window without activating it.
                unsafe {
                    SetWindowPos(
                        self.handle,
                        Some(HWND_TOPMOST),
                        position.0,
                        position.1,
                        size.0,
                        size.1,
                        SWP_NOACTIVATE,
                    )
                    .map_err(|error| error.message())?;
                }
                self.layout_buttons();
                self.invalidate();
                Ok(Action::Handled)
            }
            win::BarInput::Released => {
                if self.drag.take().is_none() {
                    return Ok(Action::Pass);
                }
                win::release_mouse(self.handle).map_err(|error| error.message())?;
                store::set_preference_text(
                    GEOMETRY_PREFERENCE,
                    &format!("{},{}", self.autohide.position.get().0, self.autohide.size.get().0),
                )
                .map_err(|error| error.to_string())?;
                Ok(Action::FocusOwner)
            }
            win::BarInput::CaptureLost => {
                self.drag.set(None);
                Ok(Action::Pass)
            }
            win::BarInput::DoubleClick(point) => Ok(if self.hit_test(point) == Some(DragKind::Move) {
                Action::Restore
            } else {
                Action::Pass
            }),
        }
    }

    fn hit_test(&self, point: (i32, i32)) -> Option<DragKind> {
        let (width, height) = self.autohide.size.get();
        if !((0..width).contains(&point.0) && (0..height).contains(&point.1)) {
            return None;
        }
        let button = Metrics::at(self.scale.get()).height * 3 / 2;
        let left_count = if !self.controls {
            0
        } else if self.network.get().is_some() {
            2
        } else {
            1
        };
        if (END_PANEL..END_PANEL + left_count * button).contains(&point.0)
            || (width - END_PANEL - 3 * button..width - END_PANEL).contains(&point.0)
        {
            return None;
        }
        Some(if point.0 < height {
            DragKind::Left
        } else if width - height <= point.0 {
            DragKind::Right
        } else {
            DragKind::Move
        })
    }
}

unsafe extern "system" fn bar_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            crate::ui::bar_paint();
            return LRESULT(0);
        }
        WM_DRAWITEM => {
            let item = ptr::with_exposed_provenance::<DRAWITEMSTRUCT>(lparam.0.cast_unsigned());
            if !item.is_null() {
                // SAFETY: Windows passes a valid `DRAWITEMSTRUCT` pointer for `WM_DRAWITEM`.
                let item_ref = unsafe { &*item };
                if crate::ui::bar_draw_item(item_ref) {
                    return LRESULT(1);
                }
            }
        }
        WM_COMMAND => {
            let id = u16::try_from(wparam.0 & 0xFFFF).unwrap_or(0);
            let code = u16::try_from((wparam.0 >> 16) & 0xFFFF).unwrap_or(0);
            crate::ui::bar_command(id, code);
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vkey = u16::try_from(wparam.0 & 0xFFFF).unwrap_or(0);
            if crate::ui::bar_key(vkey) {
                return LRESULT(0);
            }
        }
        _ => {}
    }
    // SAFETY: forwards unmodified messages to the default procedure.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

unsafe extern "system" fn button_subclass(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    index: usize,
) -> LRESULT {
    match message {
        WM_MOUSEMOVE => {
            let mut track = TRACKMOUSEEVENT {
                cbSize: u32::try_from(size_of::<TRACKMOUSEEVENT>()).unwrap_or(0),
                dwFlags: TME_LEAVE,
                hwndTrack: window,
                dwHoverTime: 0,
            };
            // SAFETY: `track` is properly initialized for `window`.
            let _ = unsafe { TrackMouseEvent(&mut track) };
            crate::ui::bar_button_hover(Some(index));
        }
        WM_MOUSELEAVE => {
            crate::ui::bar_button_hover(None);
        }
        WM_SETFOCUS => {
            crate::ui::bar_button_focus(index, true);
        }
        WM_KILLFOCUS => {
            crate::ui::bar_button_focus(index, false);
        }
        WM_KEYDOWN => {
            let vkey = u16::try_from(wparam.0 & 0xFFFF).unwrap_or(0);
            if crate::ui::bar_key(vkey) {
                return LRESULT(0);
            }
        }
        WM_NCDESTROY => {
            // SAFETY: removes this subclass from the button being destroyed.
            let _ = unsafe { RemoveWindowSubclass(window, Some(button_subclass), BUTTON_SUBCLASS_ID) };
        }
        _ => {}
    }
    let _ = ptr::null::<c_void>();
    // SAFETY: forwards unmodified messages to the next procedure.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

const fn pin_tip(pinned: bool) -> &'static str {
    if pinned {
        "Click to let the connection bar hide"
    } else {
        "Click to keep the connection bar down"
    }
}

const fn pin_accessible_name(pinned: bool) -> &'static str {
    if pinned {
        "Pin connection bar (pinned)"
    } else {
        "Pin connection bar (unpinned)"
    }
}

fn quality_tip(status: Option<NetworkStatus>) -> String {
    status.map_or_else(
        || String::from("Connection quality: not reported"),
        |status| format!("Connection quality: {}", status.quality_text()),
    )
}

fn placement(monitor: RECT, scale: f64) -> ((i32, i32), (i32, i32)) {
    let metrics = Metrics::at(scale);
    let size = (
        (monitor.right - monitor.left).min(1280) * metrics.percent / 100,
        metrics.height,
    );
    let left = monitor.left + (monitor.right - monitor.left - size.0) / 2;
    ((left, monitor.top), size)
}

fn restored_placement(monitor: RECT, scale: f64, saved: Option<(i32, i32)>) -> ((i32, i32), (i32, i32)) {
    let (mut position, mut size) = placement(monitor, scale);
    if let Some((left, width)) = saved
        && 0 < width
        && monitor.left <= left
        && i64::from(left) + i64::from(width) < i64::from(monitor.right)
    {
        position.0 = left;
        size.0 = width;
    }
    size.0 = size.0.max(size.1 * 14).min(monitor.right - monitor.left);
    position.0 = position.0.min(monitor.right - size.0).max(monitor.left);
    (position, size)
}

fn read_geometry() -> std::io::Result<Option<(i32, i32)>> {
    let Some(text) = store::preference_text(GEOMETRY_PREFERENCE)? else {
        return Ok(None);
    };
    let parsed = text
        .split_once(',')
        .and_then(|(left, width)| Some((left.parse().ok()?, width.parse().ok()?)));
    parsed
        .map(Some)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid connection bar geometry"))
}

fn squared_distance(left: (i32, i32), right: (i32, i32)) -> i64 {
    let dx = i64::from(left.0) - i64::from(right.0);
    let dy = i64::from(left.1) - i64::from(right.1);
    dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDGE: (i32, i32) = (960, 0);
    const MONITOR: RECT = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };

    fn hidden_bar(start: Instant) -> Autohide {
        Autohide::new(MONITOR, (800, 0), (320, 30), (4, 4), start)
    }

    fn shown_bar(start: Instant) -> Autohide {
        let bar = hidden_bar(start);
        bar.shown(start);
        bar
    }

    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn the_bar_drops_only_after_the_pointer_rests_on_the_edge() {
        let start = Instant::now();
        let bar = hidden_bar(start);
        assert_eq!(bar.step(EDGE, true, false, start), Step::Stay);
        assert_eq!(bar.step(EDGE, true, false, after(start, 200)), Step::Stay);
        assert_eq!(bar.step(EDGE, true, false, after(start, 260)), Step::Reveal);
    }

    #[test]
    fn a_pointer_that_sweeps_along_or_leaves_the_edge_restarts_the_wait() {
        let start = Instant::now();
        let bar = hidden_bar(start);
        assert_eq!(bar.step(EDGE, true, false, start), Step::Stay);
        assert_eq!(bar.step((970, 0), true, false, after(start, 200)), Step::Stay);
        assert_eq!(bar.step((970, 0), true, false, after(start, 300)), Step::Stay);
        assert_eq!(bar.step((970, 0), true, false, after(start, 460)), Step::Reveal);

        let bar = hidden_bar(start);
        assert_eq!(bar.step(EDGE, true, false, start), Step::Stay);
        assert_eq!(bar.step((960, 200), true, false, after(start, 200)), Step::Stay);
        assert_eq!(bar.step(EDGE, true, false, after(start, 260)), Step::Stay);
    }

    #[test]
    fn the_full_session_edge_reveals_the_bar_with_a_five_pixel_hotzone() {
        // oracle: reference mstscax.dll 10.0.26100.8875 UIRecomputeBBarHotzone uses the full width and five pixels.
        let start = Instant::now();
        let bar = hidden_bar(start);
        assert_eq!(bar.step((100, 0), true, false, start), Step::Stay);
        assert_eq!(bar.step((100, 0), true, false, after(start, 250)), Step::Reveal);
        bar.hidden();
        assert_eq!(bar.step((1919, 4), true, false, after(start, 500)), Step::Stay);
        assert_eq!(bar.step((1919, 4), true, false, after(start, 750)), Step::Reveal);
        bar.hidden();
        assert_eq!(bar.step((1919, 5), true, false, after(start, 1000)), Step::Stay);
        assert_eq!(bar.step((1919, 5), true, false, after(start, 1500)), Step::Stay);
        assert_eq!(bar.step((1920, 0), true, false, after(start, 2000)), Step::Stay);
        assert_eq!(bar.step((1920, 0), true, false, after(start, 2500)), Step::Stay);
    }

    #[test]
    fn diagonal_motion_uses_the_squared_double_click_threshold() {
        // oracle: reference mstscax.dll 10.0.26100.8875 UISetBBarUnhideTimer uses squared motion and a 250 ms dwell.
        let start = Instant::now();
        let bar = hidden_bar(start);
        assert_eq!(bar.step(EDGE, true, false, start), Step::Stay);
        assert_eq!(bar.step((963, 3), true, false, after(start, 250)), Step::Stay);
        assert_eq!(bar.step((963, 3), true, false, after(start, 500)), Step::Reveal);
    }

    #[test]
    fn a_shown_bar_waits_for_the_pointer_to_leave_and_the_delay_to_pass() {
        // oracle: reference mstscax.dll 10.0.26100.8875 OnAutoHideTimer keeps the bar visible under the pointer.
        let start = Instant::now();
        let bar = shown_bar(start);
        assert_eq!(bar.step((900, 10), true, false, after(start, 2900)), Step::Stay);
        assert_eq!(bar.step((10, 500), true, false, after(start, 5000)), Step::Stay);
        assert_eq!(bar.step((10, 500), true, false, after(start, 5900)), Step::Conceal);
    }

    #[test]
    fn a_pinned_bar_stays_down_and_comes_back_when_the_application_is_active_again() {
        let start = Instant::now();
        let bar = shown_bar(start);
        assert_eq!(bar.step((10, 500), true, true, after(start, 60_000)), Step::Stay);
        // Unpinning later still gives the full delay.
        assert_eq!(bar.step((10, 500), true, false, after(start, 61_000)), Step::Stay);
        assert_eq!(bar.step((10, 500), true, false, after(start, 63_000)), Step::Conceal);

        bar.hidden();
        assert_eq!(bar.step((10, 500), true, true, after(start, 64_000)), Step::Reveal);
        assert_eq!(bar.step((10, 500), false, true, after(start, 64_000)), Step::Stay);
    }

    #[test]
    fn the_bar_leaves_when_another_application_takes_the_foreground() {
        let start = Instant::now();
        let bar = shown_bar(start);
        assert_eq!(bar.step(EDGE, false, true, start), Step::Conceal);
    }

    #[test]
    fn a_relocated_bar_reveals_at_its_current_monitor_edge() {
        // oracle: reference mstscax.dll 10.0.26100.8875 UIRecomputeBBarHotzone uses the selected monitor.
        let start = Instant::now();
        let bar = hidden_bar(start);
        assert_eq!(bar.step(EDGE, true, false, start), Step::Stay);
        let monitor = RECT {
            left: -1920,
            top: 120,
            right: 0,
            bottom: 1200,
        };
        bar.relocated(monitor, (-1740, 120), (360, 28), after(start, 100));
        assert_eq!(bar.step(EDGE, true, false, after(start, 400)), Step::Stay);
        let edge = (-1560, 120);
        assert_eq!(bar.step(edge, true, false, after(start, 500)), Step::Stay);
        assert_eq!(bar.step(edge, true, false, after(start, 750)), Step::Reveal);
        bar.shown(after(start, 750));
        assert_eq!(bar.step((-1560, 130), true, false, after(start, 5000)), Step::Stay);
    }

    #[test]
    fn resizing_restarts_the_reveal_dwell_and_visible_linger() {
        // oracle: mutant reusing the previous reveal dwell and linger after relocation
        let start = Instant::now();
        let bar = hidden_bar(start);
        assert_eq!(bar.step(EDGE, true, false, start), Step::Stay);
        bar.relocated(MONITOR, (720, 0), (480, 42), after(start, 200));
        assert_eq!(bar.step(EDGE, true, false, after(start, 250)), Step::Stay);
        assert_eq!(bar.step(EDGE, true, false, after(start, 499)), Step::Stay);
        assert_eq!(bar.step(EDGE, true, false, after(start, 500)), Step::Reveal);
        bar.shown(after(start, 500));
        bar.relocated(
            RECT {
                top: -1080,
                bottom: 0,
                ..MONITOR
            },
            (600, -1080),
            (720, 56),
            after(start, 60_000),
        );
        assert_eq!(bar.step((0, 0), true, false, after(start, 62_900)), Step::Stay);
        assert_eq!(bar.step((0, 0), true, false, after(start, 63_000)), Step::Conceal);
    }

    #[test]
    fn placement_centers_on_the_owner_monitor_at_each_scale() {
        // oracle: mutant centering on the primary screen instead of the session's monitor
        let monitor = RECT {
            left: -1920,
            top: 120,
            right: 0,
            bottom: 1200,
        };
        for scale in [1.0, 1.25, 1.5, 1.75] {
            let (position, size) = placement(monitor, scale);
            assert!((position.0 + size.0 / 2 + 960).abs() <= 1, "scale {scale}");
            assert_eq!(position.1, 120, "scale {scale}");
        }
    }

    #[test]
    fn placement_uses_native_physical_dpi_buckets() {
        // oracle: reference mstscax.dll 10.0.26100.8875 GetBBarDimensions uses bucketed physical dimensions.
        let monitor = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        for (scale, expected) in [
            (1.0, (665, 32)),
            (1.25, (832, 40)),
            (1.5, (998, 48)),
            (1.75, (1331, 64)),
        ] {
            assert_eq!(placement(monitor, scale).1, expected, "scale {scale}");
        }
    }

    #[test]
    fn first_show_lingers_five_seconds_and_later_shows_three() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CBBar constructor and OnLowerAnimationCompleted intervals.
        let start = Instant::now();
        let bar = shown_bar(start);
        assert_eq!(bar.step((10, 500), true, false, after(start, 4999)), Step::Stay);
        assert_eq!(bar.step((10, 500), true, false, after(start, 5000)), Step::Conceal);
        bar.hidden();
        bar.shown(after(start, 6000));
        assert_eq!(bar.step((10, 500), true, false, after(start, 8999)), Step::Stay);
        assert_eq!(bar.step((10, 500), true, false, after(start, 9000)), Step::Conceal);
    }

    #[test]
    fn saved_geometry_must_fit_strictly_inside_the_current_monitor() {
        // oracle: reference mstscax.dll 10.0.26100.8875 GetBBarDimensions validates saved geometry before clamping.
        assert_eq!(
            restored_placement(MONITOR, 1.25, Some((200, 900))),
            ((200, 0), (900, 40))
        );
        let default = ((544, 0), (832, 40));
        assert_eq!(restored_placement(MONITOR, 1.25, Some((1020, 900))), default);
        assert_eq!(restored_placement(MONITOR, 1.25, Some((-1, 900))), default);
        assert_eq!(restored_placement(MONITOR, 1.25, Some((200, 0))), default);
        assert_eq!(restored_placement(MONITOR, 1.25, Some((200, i32::MAX))), default);
        assert_eq!(
            restored_placement(MONITOR, 1.25, Some((1800, 1))),
            ((1360, 0), (560, 40))
        );
    }

    #[test]
    fn dragging_rejects_moves_off_monitor_without_replacing_the_last_valid_position() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CBBar::WndProc rejects off-monitor drag proposals.
        let drag = Drag {
            kind: DragKind::Move,
            pointer: (500, 20),
            left: 200,
            width: 832,
        };
        assert_eq!(drag.geometry(550, MONITOR, 560), Some((250, 832)));
        assert_eq!(drag.geometry(-1, MONITOR, 560), None);
        assert_eq!(drag.geometry(2000, MONITOR, 560), None);
    }

    #[test]
    fn resizing_keeps_the_opposite_end_and_enforces_toolbar_and_monitor_bounds() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CBBar::WndProc retains the monitor and minimum width.
        let left = Drag {
            kind: DragKind::Left,
            pointer: (200, 20),
            left: 200,
            width: 832,
        };
        assert_eq!(left.geometry(-200, MONITOR, 560), Some((0, 1032)));
        assert_eq!(left.geometry(900, MONITOR, 560), Some((472, 560)));
        let right = Drag {
            kind: DragKind::Right,
            pointer: (1032, 20),
            ..left
        };
        assert_eq!(right.geometry(2500, MONITOR, 560), Some((200, 1720)));
        assert_eq!(right.geometry(500, MONITOR, 560), Some((200, 560)));
    }

    #[test]
    fn only_a_title_drag_beyond_five_quarters_height_requests_restore() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CBBar::WndProc pulls down only beyond 5 * height / 4.
        let drag = Drag {
            kind: DragKind::Move,
            pointer: (500, 20),
            left: 200,
            width: 832,
        };
        assert!(!drag.pulled_down(70, 40));
        assert!(drag.pulled_down(71, 40));
        assert!(
            !Drag {
                kind: DragKind::Left,
                ..drag
            }
            .pulled_down(200, 40)
        );
        assert!(
            !Drag {
                kind: DragKind::Right,
                ..drag
            }
            .pulled_down(200, 40)
        );
    }

    #[test]
    fn edge_dwell_accepts_threshold_drift_without_restarting() {
        // oracle: reference mstscax.dll 10.0.26100.8875 UISetBBarUnhideTimer uses inclusive squared drift.
        for (case, pointer) in [("below_threshold", (963, 0)), ("at_threshold", (964, 0))] {
            let start = Instant::now();
            let bar = hidden_bar(start);
            assert_eq!(bar.step(EDGE, true, false, start), Step::Stay, "{case}");
            assert_eq!(bar.step(pointer, true, false, after(start, 249)), Step::Stay, "{case}");
            assert_eq!(
                bar.step(pointer, true, false, after(start, 250)),
                Step::Reveal,
                "{case}"
            );
        }
    }

    #[test]
    fn reveal_band_includes_only_the_monitor_top_edge() {
        // oracle: reference mstscax.dll 10.0.26100.8875 UIRecomputeBBarHotzone uses the full top five physical pixels.
        let monitor = RECT {
            left: -1920,
            top: 120,
            right: 0,
            bottom: 1200,
        };
        for (case, pointer, expected) in [
            ("before_left", (-1921, 120), Step::Stay),
            ("at_left_outside_bar", (-1920, 120), Step::Reveal),
            ("before_right_outside_bar", (-1, 124), Step::Reveal),
            ("at_right", (0, 120), Step::Stay),
            ("above_top", (-1700, 119), Step::Stay),
            ("at_top_inside_bar", (-1700, 120), Step::Reveal),
            ("last_hot_row_inside_bar", (-1700, 124), Step::Reveal),
            ("below_hot_rows", (-1700, 125), Step::Stay),
        ] {
            let start = Instant::now();
            let bar = Autohide::new(monitor, (-1740, 120), (320, 30), (4, 4), start);
            assert_eq!(bar.step(pointer, true, false, start), Step::Stay, "{case}");
            assert_eq!(bar.step(pointer, true, false, after(start, 250)), expected, "{case}");
        }
    }

    #[test]
    fn visible_pointer_hold_uses_the_current_bar_rectangle() {
        // oracle: reference mstscax.dll 10.0.26100.8875 OnAutoHideTimer keeps the bar visible inside its rectangle.
        for (case, pointer, expected) in [
            ("at_left", (800, 15), Step::Stay),
            ("before_right", (1119, 15), Step::Stay),
            ("at_top", (960, 0), Step::Stay),
            ("before_bottom", (960, 29), Step::Stay),
            ("before_left", (799, 15), Step::Conceal),
            ("at_right", (1120, 15), Step::Conceal),
            ("above_top", (960, -1), Step::Conceal),
            ("at_bottom", (960, 30), Step::Conceal),
        ] {
            let start = Instant::now();
            let bar = shown_bar(start);
            assert_eq!(bar.step(pointer, true, false, after(start, 5000)), expected, "{case}");
        }
    }

    #[test]
    fn placement_changes_bucket_above_each_dpi_threshold() {
        // oracle: reference mstscax.dll 10.0.26100.8875 GetBBarDimensions uses inclusive DPI bucket thresholds.
        for (case, dpi, expected) in [
            ("at_first_threshold", 96, (665, 32)),
            ("above_first_threshold", 97, (832, 40)),
            ("at_second_threshold", 120, (832, 40)),
            ("above_second_threshold", 121, (998, 48)),
            ("at_third_threshold", 144, (998, 48)),
            ("above_third_threshold", 145, (1331, 64)),
        ] {
            assert_eq!(placement(MONITOR, f64::from(dpi) / 96.0).1, expected, "{case}");
        }
    }

    #[test]
    fn restored_geometry_handles_narrow_monitors_and_adjacent_saved_bounds() {
        // oracle: reference mstscax.dll 10.0.26100.8875 GetBBarDimensions validates saved bounds before clamping.
        let narrow = RECT {
            left: -1000,
            top: 120,
            right: 0,
            bottom: 1200,
        };
        for (case, monitor, saved, expected) in [
            ("negative_width", MONITOR, Some((200, -1)), ((544, 0), (832, 40))),
            ("at_left", MONITOR, Some((0, 900)), ((0, 0), (900, 40))),
            ("before_right", MONITOR, Some((1019, 900)), ((1019, 0), (900, 40))),
            ("narrow_default", narrow, None, ((-825, 120), (650, 40))),
            ("narrow_saved", narrow, Some((-100, 1)), ((-560, 120), (560, 40))),
        ] {
            assert_eq!(restored_placement(monitor, 1.25, saved), expected, "{case}");
        }
    }

    #[test]
    fn dragging_accepts_monitor_edges_and_rejects_adjacent_moves() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CBBar::WndProc allows same-monitor movement up to either edge.
        let drag = Drag {
            kind: DragKind::Move,
            pointer: (500, 20),
            left: 200,
            width: 832,
        };
        for (case, pointer, expected) in [
            ("at_left", 300, Some((0, 832))),
            ("before_left", 299, None),
            ("at_right", 1388, Some((1088, 832))),
            ("after_right", 1389, None),
        ] {
            assert_eq!(drag.geometry(pointer, MONITOR, 560), expected, "{case}");
        }
    }
}
