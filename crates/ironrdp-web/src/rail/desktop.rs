//! Composes RemoteApp windows onto the one canvas.
//!
//! A RemoteApp server reports its windows with windowing orders ([MS-RDPERP] 2.2.1.3 Windowing Alternate Secondary
//! Drawing Orders).
//! It draws each window either into a graphics pipeline surface of its own ([MS-RDPEGFX] 2.2.2.20
//! RDPGFX_MAP_SURFACE_TO_WINDOW_PDU), or into the session's desktop image at the window's place.
//!
//! The windows are composed over a plain background.
//! Each one is placed at its window offset, clipped to its window rectangles, and stacked by the z-order of the last
//! Desktop Information order.
//! It is drawn from its own surface when it has one, and from the desktop image otherwise.
//!
//! Every window is drawn where the server has it, so input needs no translation.
//! The exception is a window moved or resized on the client ([`super::move_size`]).
//! A moved window is drawn where the pointer took it, from its old place in the desktop image, and the pointer's
//! moves are kept from the server.
//! A resize draws the new rectangle's outline over the window until the server redraws it.
//!
//! The window model follows `ironrdp-daemon`'s `rail_desktop`, which composes whole frames from window surfaces alone
//! for screenshots.
//! This one composes only the rectangles that changed, and draws a window without a surface from the desktop image.
//!
//! [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use ironrdp::pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};
use ironrdp_core::WriteBuf;
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use ironrdp_pdu::window::{
    DesktopOrder, MonitoredDesktop, ShowState, WindowOrder, WindowOrderBody, WindowState, WindowingOrder,
};
use ironrdp_rail::pdu::{LocalMoveSizePdu, MinMaxInfoPdu, SystemCommand};
use tracing::{debug, trace, warn};

use super::move_size::{LocalMoveSize, LocalMoves, ResizeMargins, RoutedInput, WindowRect};

/// Most window pixel bytes retained at once.
/// The graphics pipeline compositor that delivers the window surfaces has the same budget, but releases its charge
/// once an update is drained.
const MAX_RETAINED_BYTES: usize = 256 * 1024 * 1024;

/// Most windows tracked at once.
/// A RemoteApp session reports a few dozen.
/// Past this a new window is refused, neither drawn nor listed, until others close.
const MAX_WINDOWS: usize = 256;

/// How many deleted windows [`RailDesktop::deleted_windows`] remembers.
const MAX_DELETED_WINDOWS: usize = 64;

/// Most window rectangles kept for one window.
/// A window ordered with more is drawn as their bounding box, like an unshaped window.
const MAX_SHAPE_RECTS: usize = 1024;

/// What shows where no window is: opaque black, as in the daemon's composition.
const BACKGROUND: [u8; 4] = [0, 0, 0, 0xFF];

/// The color of the outline a resize draws: grey, to show on both dark and light windows.
const OUTLINE: [u8; 4] = [0x80, 0x80, 0x80, 0xFF];

/// The width of the outline a resize draws, in pixels.
const OUTLINE_WIDTH: i32 = 2;

/// Damage covering more than this share of the desktop is composed as one full rectangle.
const FULL_DAMAGE_DIVISOR: usize = 2;

// Extended window styles, as Windows defines them.
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_APPWINDOW: u32 = 0x0004_0000;
const WS_EX_LAYERED: u32 = 0x0008_0000;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;

/// RemoteApp windows and the desktop they are composed onto.
pub(crate) struct RailDesktop {
    width: u16,
    height: u16,
    windows: BTreeMap<u32, RailWindow>,
    /// Window IDs from the topmost down, as the last Desktop Information order listed them.
    z_order: Vec<u32>,
    active_window: Option<u32>,
    /// The server's z-order marker window, which is neither drawn nor listed ([MS-RDPERP] 2.2.2.11.1 Z-Order Sync
    /// Information PDU).
    marker_window: Option<u32>,
    /// Total length of every window surface's pixels, kept surfaces included, at most [`MAX_RETAINED_BYTES`].
    retained_bytes: usize,
    /// The surfaces of the windows a resend discarded ([`Self::begin_resend`]).
    /// A window the server sends again adopts its kept surface, and the rest are dropped when the resend completes.
    /// Windows sends a window's pixels once, and the graphics pipeline maps surfaces to windows apart from the
    /// windowing orders.
    /// After an auto-reconnect it can map and fill a window's surface before the desktop order that discards the
    /// windows, which would otherwise leave the resent window blank.
    kept_surfaces: BTreeMap<u32, WindowSurface>,
    /// The windows the server deleted last, oldest first, at most [`MAX_DELETED_WINDOWS`].
    /// The graphics pipeline delivers a window's pixels apart from the windowing orders, and later still while an
    /// H.264 picture decodes, so pixels can arrive after the window's Deleted order.
    /// They are dropped, rather than bringing the window back at the desktop's corner with no position.
    /// A window created again under the same ID leaves the list.
    deleted_windows: VecDeque<u32>,
    /// RGBA8888, row-major, `width * height * 4` bytes: what the canvas shows.
    frame: Vec<u8>,
    /// Rectangles of `frame` to compose again, in desktop coordinates, clipped to the desktop.
    damage: Vec<ExclusiveRectangle>,
    /// Whether the windows a taskbar would list changed since [`Self::take_window_list`].
    list_changed: bool,
    /// The system commands that grow the windows a reconnect left short of the desktop, until
    /// [`Self::take_window_commands`].
    window_commands: Vec<(u32, SystemCommand)>,
    /// The windows restored to be maximized again, until the server reports each one restored.
    restoring: BTreeSet<u32>,
    /// Whether a window was refused since the window count last fell below [`MAX_WINDOWS`], to log the refusal once.
    refusing_windows: bool,
    /// The pointer, and the window being moved or resized on the client.
    moves: LocalMoves,
}

#[derive(Default)]
struct RailWindow {
    /// The window offset, in desktop coordinates.
    x: i32,
    y: i32,
    /// The window size from the orders, used when the window has no surface.
    width: u32,
    height: u32,
    show_state: Option<ShowState>,
    cloaked: bool,
    owner: u32,
    title: String,
    extended_style: u32,
    /// `None` until an order says, and `Some(0)` shows the window on the taskbar.
    taskbar_button: Option<u8>,
    /// The invisible borders around the window's frame, which its offset and size leave out.
    margins: ResizeMargins,
    /// The window rectangles of the last order that carried them, relative to the window's origin and sorted by top
    /// ([`shape_of`]).
    /// `None` for a rectangular window.
    shape: Option<Vec<ExclusiveRectangle>>,
    surface: Option<WindowSurface>,
}

struct WindowSurface {
    width: u16,
    height: u16,
    /// RGBA8888, row-major, `width * height * 4` bytes.
    rgba: Vec<u8>,
}

/// A window a taskbar would list, as reported to the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedWindow {
    pub(crate) id: u32,
    pub(crate) title: String,
    pub(crate) state: ListedState,
    pub(crate) active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListedState {
    Normal,
    Minimized,
    Maximized,
}

impl ListedState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Minimized => "minimized",
            Self::Maximized => "maximized",
        }
    }
}

impl RailWindow {
    fn is_visible(&self) -> bool {
        !self.cloaked && !matches!(self.show_state, Some(ShowState::Hide | ShowState::Minimized))
    }

    /// The size the window is drawn at: its surface's, else the size the orders gave.
    fn drawn_size(&self) -> (u32, u32) {
        match &self.surface {
            Some(surface) => (u32::from(surface.width), u32::from(surface.height)),
            None => (self.width, self.height),
        }
    }

    /// The window's drawn area with its top-left at `(x, y)`, clipped to the `desktop`.
    fn bounds_at(&self, (x, y): (i32, i32), desktop: (u16, u16)) -> Option<ExclusiveRectangle> {
        let (drawn_width, drawn_height) = self.drawn_size();
        clip(
            WindowRect::at(x, y, saturating_i32(drawn_width), saturating_i32(drawn_height)),
            desktop,
        )
    }

    /// The window's rectangle as the server knows it.
    /// Its size is the one the orders gave, or else the size the window is drawn at.
    fn rect(&self) -> WindowRect {
        let (drawn_width, drawn_height) = self.drawn_size();
        let width = if self.width > 0 { self.width } else { drawn_width };
        let height = if self.height > 0 { self.height } else { drawn_height };
        WindowRect::at(self.x, self.y, saturating_i32(width), saturating_i32(height))
    }

    /// Whether a taskbar shows the window, by the rules of Windows' own taskbar.
    /// A window has a taskbar button when an order says so, or else when it is an app window, or an unowned window
    /// that is neither a tool window nor one that cannot be activated.
    /// A listed window also has an area or is minimized.
    /// The server's helper windows are zero-size `WS_EX_NOACTIVATE | WS_EX_TOPMOST` popups, which cannot be activated.
    /// Its z-order marker window is a zero-size unowned popup, left out for having no area, since the Z-Order Sync
    /// Information PDU that names it can come after its window orders.
    fn is_listed(&self) -> bool {
        let is_app_window = self.extended_style & WS_EX_APPWINDOW != 0;
        let is_tool_window = self.extended_style & WS_EX_TOOLWINDOW != 0;
        let cannot_activate = self.extended_style & WS_EX_NOACTIVATE != 0;
        let has_taskbar_button = match self.taskbar_button {
            Some(button) => button == 0,
            None => is_app_window || (self.owner == 0 && !is_tool_window && !cannot_activate),
        };
        let is_shown = !self.cloaked && !matches!(self.show_state, Some(ShowState::Hide) | None);
        let can_be_seen = (self.width > 0 && self.height > 0) || self.show_state == Some(ShowState::Minimized);
        has_taskbar_button && is_shown && can_be_seen
    }
}

impl RailDesktop {
    pub(crate) fn new(width: u16, height: u16) -> Self {
        let mut desktop = Self {
            width: 0,
            height: 0,
            windows: BTreeMap::new(),
            z_order: Vec::new(),
            active_window: None,
            marker_window: None,
            retained_bytes: 0,
            kept_surfaces: BTreeMap::new(),
            deleted_windows: VecDeque::new(),
            frame: Vec::new(),
            damage: Vec::new(),
            list_changed: false,
            window_commands: Vec::new(),
            restoring: BTreeSet::new(),
            refusing_windows: false,
            moves: LocalMoves::default(),
        };
        desktop.resize(width, height);
        desktop
    }

    pub(crate) fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    /// Follows the session's desktop size and composes everything again.
    pub(crate) fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        self.frame = BACKGROUND.repeat(usize::from(width) * usize::from(height));
        self.damage.clear();
        self.damage_all();
    }

    /// Forgets every window and its surface, as a Non-Monitored Desktop order asks ([MS-RDPERP] 3.2.5.1.8).
    /// The server sends none of them again.
    fn clear_windows(&mut self) {
        self.windows.clear();
        self.kept_surfaces.clear();
        self.deleted_windows.clear();
        self.retained_bytes = 0;
        self.forget_window_state();
    }

    /// Forgets every window as the server begins resending them after an auto-reconnect ([MS-RDPERP] 3.2.5.1.8).
    /// Their surfaces are kept until the server sends them again ([`Self::kept_surfaces`]).
    fn begin_resend(&mut self) {
        self.kept_surfaces = core::mem::take(&mut self.windows)
            .into_iter()
            .filter_map(|(id, window)| Some((id, window.surface?)))
            .collect();
        self.retained_bytes = self.kept_surfaces.values().map(|surface| surface.rgba.len()).sum();
        self.forget_window_state();
    }

    fn forget_window_state(&mut self) {
        self.moves.end();
        self.window_commands.clear();
        self.restoring.clear();
        self.z_order.clear();
        self.active_window = None;
        self.list_changed = true;
        self.refusing_windows = false;
        self.damage_all();
    }

    /// Tracks window placement, shape, visibility and stacking from windowing orders.
    pub(crate) fn apply_orders(&mut self, orders: &[WindowingOrder]) {
        for order in orders {
            match order {
                WindowingOrder::Window(order) => self.apply_window_order(order),
                WindowingOrder::Desktop(desktop) => self.apply_desktop_order(desktop),
                WindowingOrder::NotifyIcon(_) => {}
            }
        }
    }

    fn apply_desktop_order(&mut self, desktop: &DesktopOrder) {
        if desktop.resets_windows() {
            match desktop {
                DesktopOrder::NonMonitored => self.clear_windows(),
                DesktopOrder::ActivelyMonitored(_) => self.begin_resend(),
            }
        }
        let DesktopOrder::ActivelyMonitored(desktop) = desktop else {
            return;
        };
        if desktop.arc_completed {
            self.drop_kept_surfaces();
            self.restore_maximized_windows_short_of_the_desktop();
        }
        if let Some(active) = desktop.active_window_id {
            let active = (active != MonitoredDesktop::NO_ACTIVE_WINDOW).then_some(active);
            if active != self.active_window {
                self.active_window = active;
                self.list_changed = true;
            }
        }
        if let Some(z_order) = &desktop.z_order
            && *z_order != self.z_order
        {
            // Restacking changes only where windows overlap, but it is rare enough to compose them all.
            self.z_order.clone_from(z_order);
            self.damage_visible_windows();
        }
    }

    fn apply_window_order(&mut self, order: &WindowOrder) {
        match &order.body {
            WindowOrderBody::Deleted => {
                self.damage_window(order.window_id);
                if self.moving(order.window_id).is_some() {
                    self.damage_move_size();
                    self.moves.end();
                }
                if let Some(window) = self.windows.remove(&order.window_id) {
                    self.retained_bytes -= window.surface.map_or(0, |surface| surface.rgba.len());
                    self.refusing_windows = false;
                }
                if let Some(surface) = self.kept_surfaces.remove(&order.window_id) {
                    self.retained_bytes -= surface.rgba.len();
                }
                self.z_order.retain(|id| *id != order.window_id);
                self.restoring.remove(&order.window_id);
                self.list_changed = true;
                self.deleted_windows.retain(|id| *id != order.window_id);
                if MAX_DELETED_WINDOWS <= self.deleted_windows.len() {
                    self.deleted_windows.pop_front();
                }
                self.deleted_windows.push_back(order.window_id);
            }
            WindowOrderBody::State(state) => self.apply_window_state(order.window_id, order.is_new, state),
            WindowOrderBody::Icon(_) => {}
        }
    }

    /// Takes what a New or Existing Window order says of `window_id` ([MS-RDPERP] 2.2.1.3.1.2.1).
    fn apply_window_state(&mut self, window_id: u32, is_new: bool, state: &WindowState) {
        if !self.admits(window_id) {
            return;
        }
        if is_new {
            self.deleted_windows.retain(|id| *id != window_id);
            debug!(
                window_id,
                title = ?state.title,
                owner = ?state.owner_window_id,
                style = ?state.style,
                show_state = ?state.show_state,
                offset = ?state.window_offset,
                size = ?state.window_size,
                taskbar_button = ?state.taskbar_button,
                "New RemoteApp window"
            );
        }

        // The window is drawn again both where it was and where the order puts it.
        self.damage_window(window_id);
        let window = self.window_mut(window_id);
        if let Some(offset) = state.window_offset {
            window.x = offset.x;
            window.y = offset.y;
        }
        if let Some(size) = state.window_size {
            window.width = size.width;
            window.height = size.height;
        }
        if let Some(rects) = &state.window_rects {
            window.shape = shape_of(rects);
        }
        if let Some(margins) = &state.resize_margin_x {
            window.margins.left = saturating_i32(margins.start);
            window.margins.right = saturating_i32(margins.end);
        }
        if let Some(margins) = &state.resize_margin_y {
            window.margins.top = saturating_i32(margins.start);
            window.margins.bottom = saturating_i32(margins.end);
        }
        if let Some(show_state) = state.show_state {
            window.show_state = Some(show_state);
        }
        if let Some(title) = &state.title {
            window.title.clone_from(title);
        }
        if let Some(owner) = state.owner_window_id {
            window.owner = owner;
        }
        if let Some(style) = state.style {
            window.extended_style = style.extended_style;
        }
        if let Some(button) = state.taskbar_button {
            window.taskbar_button = Some(button);
        }
        self.damage_window(window_id);
        if let Some(show_state) = state.show_state {
            self.follow_restore(window_id, show_state);
        }

        // The window list shows each window's title and state, and picks the windows by owner, style and taskbar
        // button.
        let changes_list = state.show_state.is_some()
            || state.title.is_some()
            || state.owner_window_id.is_some()
            || state.style.is_some()
            || state.taskbar_button.is_some();
        self.list_changed |= changes_list;

        let placed = state.window_offset.is_some() || state.window_size.is_some();
        if placed {
            self.placed_by_server(window_id);
        }
    }

    /// Ends a move or resize the client finished, once the server places the window.
    /// The window is then drawn where the server has it.
    fn placed_by_server(&mut self, window_id: u32) {
        let finished = self.moving(window_id).is_some_and(|moving| !moving.is_dragging());
        if finished {
            self.damage_move_size();
            self.moves.end();
            self.damage_window(window_id);
        }
    }

    /// The move or resize of `window_id`, if one is under way.
    fn moving(&self, window_id: u32) -> Option<&LocalMoveSize> {
        self.moves.active().filter(|moving| moving.window_id() == window_id)
    }

    /// Where `window` is drawn: where a move took it, or else at its offset.
    fn origin(&self, window_id: u32, window: &RailWindow) -> (i32, i32) {
        self.moving(window_id)
            .and_then(LocalMoveSize::drawn_at)
            .unwrap_or((window.x, window.y))
    }

    /// Takes the tracking sizes for a move or resize the server is about to start ([MS-RDPERP] 2.2.2.7.1 Server Min
    /// Max Info PDU).
    pub(crate) fn set_min_max_info(&mut self, pdu: &MinMaxInfoPdu) {
        self.moves.set_min_max_info(pdu);
    }

    /// Starts or ends moving or resizing a window on the client ([MS-RDPERP] 2.2.2.7.2 Server Move/Size Start PDU and
    /// 2.2.2.7.3 Server Move/Size End PDU).
    /// A start is for a known, shown window, with the left button still held.
    /// After an End the window is drawn where the server's orders place it.
    pub(crate) fn local_move_size(&mut self, pdu: &LocalMoveSizePdu) {
        self.damage_move_size();
        let ended = self.moves.end();
        if let Some(ended) = &ended {
            self.damage_window(ended.window_id());
        }
        if !pdu.is_start {
            // An End that names the place the move left the window at puts the window there at once.
            // It would otherwise jump back until the order that moves it arrives.
            let confirmed = ended
                .as_ref()
                .filter(|ended| ended.window_id() == pdu.window_id && !ended.is_dragging())
                .and_then(LocalMoveSize::drawn_at)
                .filter(|at| *at == (i32::from(pdu.x), i32::from(pdu.y)));
            if let Some((x, y)) = confirmed
                && let Some(window) = self.windows.get_mut(&pdu.window_id)
            {
                window.x = x;
                window.y = y;
            }
            self.damage_window(pdu.window_id);
            return;
        }
        let Some((rect, margins)) = self
            .windows
            .get(&pdu.window_id)
            .filter(|window| window.is_visible())
            .map(|window| (window.rect(), window.margins))
        else {
            debug!(
                window_id = pdu.window_id,
                "Move or resize of a window not shown left to the server"
            );
            return;
        };
        // The pointer may have moved on before the start arrived, and a moved window jumps to it.
        self.damage_window(pdu.window_id);
        if self.moves.start(pdu, rect, margins) {
            self.damage_move_size();
        }
    }

    /// The browser's input, less what a move or resize on the client keeps from the server.
    pub(crate) fn route_input(&mut self, events: &[FastPathInputEvent]) -> RoutedInput {
        self.damage_move_size();
        let routed = self.moves.route(events);
        self.damage_move_size();
        routed
    }

    /// Damages what a move or resize draws: the moved window where it is drawn, or the outline.
    fn damage_move_size(&mut self) {
        let Some(moving) = self.moves.active() else {
            return;
        };
        if let Some(outline) = moving.outline() {
            let strips = outline_strips(outline, self.size());
            self.damage.extend(strips);
        } else {
            let window_id = moving.window_id();
            self.damage_window(window_id);
        }
    }

    /// Leaves out the window the server names as its z-order marker.
    pub(crate) fn set_marker_window(&mut self, window_id: u32) {
        self.damage_window(window_id);
        self.marker_window = Some(window_id);
        self.list_changed = true;
    }

    /// Hides or shows a window the server cloaked or uncloaked ([MS-RDPERP] 2.2.2.12.1).
    pub(crate) fn cloak(&mut self, window_id: u32, cloaked: bool) {
        self.damage_window(window_id);
        if let Some(window) = self.windows.get_mut(&window_id) {
            window.cloaked = cloaked;
            self.list_changed = true;
        }
        self.damage_window(window_id);
    }

    /// Copies `data`, the RGBA8888 pixels of `region` of a window presented at `width` by `height`, into that window's
    /// surface.
    pub(crate) fn apply_surface_pixels(
        &mut self,
        window_id: u64,
        (width, height): (u16, u16),
        region: &ExclusiveRectangle,
        data: &[u8],
    ) {
        let Ok(window_id) = u32::try_from(window_id) else {
            return;
        };
        if self.deleted_windows.contains(&window_id) {
            trace!(window_id, "Pixels for a deleted RemoteApp window; dropped");
            return;
        }
        if !self.admits(window_id) {
            return;
        }

        let surface_size = self
            .window_mut(window_id)
            .surface
            .as_ref()
            .map(|surface| (surface.width, surface.height));
        let resized = surface_size != Some((width, height));
        if resized {
            if surface_size.is_none() {
                debug!(
                    window_id,
                    width, height, "RemoteApp window presented from its own surface"
                );
            }
            // The window is drawn again whole, over what its old size covered too.
            self.damage_window(window_id);
            self.replace_surface(window_id, (width, height));
        }
        let Some(surface) = self
            .windows
            .get_mut(&window_id)
            .and_then(|window| window.surface.as_mut())
        else {
            // Past the retained budget the window has no surface.
            return;
        };
        copy_region(surface, region, data);

        if resized {
            self.damage_window(window_id);
        } else if let Some(window) = self.windows.get(&window_id)
            && window.is_visible()
        {
            let (x, y) = self.origin(window_id, window);
            let drawn = WindowRect::from(region).moved_by(x, y);
            self.damage.extend(clip(drawn, self.size()));
        }
    }

    /// Gives the tracked window `window_id` a blank surface of `width` by `height` pixels in place of the one it has.
    /// Past [`MAX_RETAINED_BYTES`] the window is left without one.
    fn replace_surface(&mut self, window_id: u32, (width, height): (u16, u16)) {
        let Some(window) = self.windows.get_mut(&window_id) else {
            return;
        };
        self.retained_bytes -= window.surface.take().map_or(0, |surface| surface.rgba.len());
        let len = usize::from(width)
            .checked_mul(usize::from(height))
            .and_then(|pixels| pixels.checked_mul(4))
            .filter(|len| self.retained_bytes.saturating_add(*len) <= MAX_RETAINED_BYTES);
        let Some(len) = len else {
            warn!(
                window_id,
                width,
                height,
                retained_bytes = self.retained_bytes,
                "RemoteApp window pixels exceed the retained budget"
            );
            return;
        };
        self.retained_bytes += len;
        window.surface = Some(WindowSurface {
            width,
            height,
            rgba: BACKGROUND.repeat(len / 4),
        });
    }

    /// Notes that the server drew `region` of the session's desktop image.
    /// Windows without a surface of their own are drawn from it.
    pub(crate) fn desktop_image_updated(&mut self, region: &InclusiveRectangle) {
        let draws_from_image = self
            .windows
            .values()
            .any(|window| window.surface.is_none() && window.is_visible());
        if !draws_from_image {
            return;
        }
        // A window moved on the client is drawn elsewhere from its place on the server, so the update shows there too.
        let shift = self.moves.active().and_then(|moving| {
            let window = self.windows.get(&moving.window_id())?;
            let (x, y) = moving.drawn_at()?;
            Some((x.saturating_sub(window.x), y.saturating_sub(window.y)))
        });
        let updated = WindowRect::from(region);
        for (dx, dy) in [(0, 0)].into_iter().chain(shift) {
            self.damage.extend(clip(updated.moved_by(dx, dy), self.size()));
        }
    }

    /// Takes the system commands to send for the maximized windows a reconnect left smaller than the desktop.
    /// Each one is restored, then maximized once the server reports it restored.
    /// The server ignores a maximize for a window it still has maximized.
    ///
    /// While no client is connected, Windows gives a session narrower than 800 or shorter than 600 pixels its
    /// 640 x 480 disconnected display.
    /// On reconnect the display returns to its old size, but maximized windows stay laid out for 640 x 480.
    /// A display change to the same size does not grow them, and one sent on the RAIL channel restarts Windows'
    /// RemoteApp shell.
    pub(crate) fn take_window_commands(&mut self) -> Vec<(u32, SystemCommand)> {
        core::mem::take(&mut self.window_commands)
    }

    /// Restores the maximized windows that stop short of the desktop's right or bottom edge when a resend completes.
    fn restore_maximized_windows_short_of_the_desktop(&mut self) {
        let (width, height) = (i32::from(self.width), i32::from(self.height));
        let is_short_of_the_desktop = |window: &RailWindow| {
            let rect = window.rect();
            let has_area = 0 < rect.width() && 0 < rect.height();
            has_area && (rect.right < width || rect.bottom < height)
        };
        for (window_id, window) in &self.windows {
            let is_maximized = window.show_state == Some(ShowState::Maximized) && !window.cloaked;
            if is_maximized && is_short_of_the_desktop(window) {
                self.window_commands.push((*window_id, SystemCommand::Restore));
                self.restoring.insert(*window_id);
            }
        }
    }

    /// Maximizes a window [`Self::restore_maximized_windows_short_of_the_desktop`] restored, once the server reports
    /// it restored.
    /// A window minimized or hidden meanwhile is left as it is.
    fn follow_restore(&mut self, window_id: u32, show_state: ShowState) {
        if show_state == ShowState::Maximized || !self.restoring.remove(&window_id) {
            return;
        }
        if show_state == ShowState::Show {
            self.window_commands.push((window_id, SystemCommand::Maximize));
        }
    }

    /// The windows a taskbar would list, when they changed since the last call.
    pub(crate) fn take_window_list(&mut self) -> Option<Vec<ListedWindow>> {
        if !core::mem::take(&mut self.list_changed) {
            return None;
        }
        Some(
            self.windows
                .iter()
                .filter(|(id, window)| Some(**id) != self.marker_window && window.is_listed())
                .map(|(id, window)| ListedWindow {
                    id: *id,
                    title: window.title.clone(),
                    state: match window.show_state {
                        Some(ShowState::Minimized) => ListedState::Minimized,
                        Some(ShowState::Maximized) => ListedState::Maximized,
                        _ => ListedState::Normal,
                    },
                    active: self.active_window == Some(*id),
                })
                .collect(),
        )
    }

    /// Composes every damaged rectangle and returns them, for the caller to paint from [`Self::extract`].
    /// `image` is the session's desktop image, in RGBA8888 rows of `image_width` pixels.
    pub(crate) fn compose(&mut self, image: &[u8], image_width: u16) -> Vec<ExclusiveRectangle> {
        if self.damage.is_empty() {
            return Vec::new();
        }
        let mut damage = core::mem::take(&mut self.damage);
        let damaged_pixels: usize = damage.iter().map(area).sum();
        if usize::from(self.width) * usize::from(self.height) / FULL_DAMAGE_DIVISOR < damaged_pixels {
            damage = self.whole_desktop().into_iter().collect();
        } else {
            damage.sort_unstable_by_key(|rect| (rect.top, rect.left, rect.bottom, rect.right));
            damage.dedup();
        }

        let order = self.bottom_to_top();
        let stale = self
            .moves
            .active()
            .filter(|moving| moving.is_move())
            .and_then(|moving| self.stale_place(&order, moving.window_id()));
        let outline = self
            .moves
            .active()
            .and_then(LocalMoveSize::outline)
            .map(|outline| outline_strips(outline, self.size()))
            .unwrap_or_default();
        for rect in &damage {
            fill(&mut self.frame, self.width, rect, BACKGROUND);
            for (index, id) in order.iter().enumerate() {
                let window = &self.windows[id];
                let origin = self.origin(*id, window);
                let holes = stale
                    .as_ref()
                    .map(|stale| stale.holes(window, index))
                    .unwrap_or_default();
                for part in without(rect, &holes) {
                    draw_window(
                        &mut self.frame,
                        (self.width, self.height),
                        (window, origin),
                        &part,
                        (image, image_width),
                    );
                }
            }
            for strip in &outline {
                if let Some(part) = intersect(strip, rect) {
                    fill(&mut self.frame, self.width, &part, OUTLINE);
                }
            }
        }
        damage
    }

    /// Where the session's desktop image and the moved window `moved_id` disagree.
    /// Until the move ends, the image holds the window at its place on the server, not where the move draws it.
    /// None for a window drawn from its own surface, which the image does not hold.
    fn stale_place(&self, order: &[u32], moved_id: u32) -> Option<StalePlace> {
        let moved = self.windows.get(&moved_id).filter(|window| window.surface.is_none())?;
        Some(StalePlace {
            old: moved.bounds_at((moved.x, moved.y), self.size())?,
            drawn: self
                .moving(moved_id)
                .and_then(LocalMoveSize::drawn_at)
                .and_then(|at| moved.bounds_at(at, self.size())),
            moved_index: order.iter().position(|id| *id == moved_id)?,
        })
    }

    /// Copies `rect` of the composed frame into `buffer`, row by row.
    /// Returns it as the inclusive rectangle the canvas paints.
    pub(crate) fn extract(&self, rect: &ExclusiveRectangle, buffer: &mut WriteBuf) -> InclusiveRectangle {
        let stride = usize::from(self.width) * 4;
        let row_bytes = usize::from(rect.right - rect.left) * 4;
        let rows = usize::from(rect.bottom - rect.top);
        let dst = buffer.unfilled_to(row_bytes * rows);
        for row in 0..rows {
            let src = (usize::from(rect.top) + row) * stride + usize::from(rect.left) * 4;
            dst[row * row_bytes..(row + 1) * row_bytes].copy_from_slice(&self.frame[src..src + row_bytes]);
        }
        buffer.advance(row_bytes * rows);
        InclusiveRectangle {
            left: rect.left,
            top: rect.top,
            right: rect.right - 1,
            bottom: rect.bottom - 1,
        }
    }

    /// The visible window IDs from the bottom up.
    /// The windows the z-order does not list come first, by ID, then the listed ones, each at its topmost place.
    fn bottom_to_top(&self) -> Vec<u32> {
        let mut seen = BTreeSet::new();
        let listed: Vec<u32> = self
            .z_order
            .iter()
            .copied()
            .filter(|id| self.windows.contains_key(id) && seen.insert(*id))
            .collect();
        let unlisted = self.windows.keys().filter(|id| !seen.contains(*id)).copied();
        unlisted
            .chain(listed.into_iter().rev())
            .filter(|id| Some(*id) != self.marker_window && self.windows[id].is_visible())
            .collect()
    }

    /// The window `window_id`, created with the surface kept for it across a desktop reset, if any.
    fn window_mut(&mut self, window_id: u32) -> &mut RailWindow {
        let kept = &mut self.kept_surfaces;
        self.windows.entry(window_id).or_insert_with(|| RailWindow {
            surface: kept.remove(&window_id),
            ..RailWindow::default()
        })
    }

    /// Drops the surfaces kept for windows the server did not send again.
    fn drop_kept_surfaces(&mut self) {
        for surface in core::mem::take(&mut self.kept_surfaces).into_values() {
            self.retained_bytes -= surface.rgba.len();
        }
    }

    /// Whether `window_id` is tracked or there is room for it.
    /// Past [`MAX_WINDOWS`] a new window is refused, so a server cannot make the client hold any number of them.
    /// Later orders for it are taken once others close, from the state they carry.
    fn admits(&mut self, window_id: u32) -> bool {
        if self.windows.len() < MAX_WINDOWS || self.windows.contains_key(&window_id) {
            return true;
        }
        if !self.refusing_windows {
            self.refusing_windows = true;
            warn!(window_id, MAX_WINDOWS, "RemoteApp windows past the limit are not drawn");
        }
        false
    }

    fn damage_window(&mut self, window_id: u32) {
        if let Some(window) = self.windows.get(&window_id)
            && window.is_visible()
            && let Some(rect) = window.bounds_at(self.origin(window_id, window), self.size())
        {
            self.damage.push(rect);
        }
    }

    fn damage_visible_windows(&mut self) {
        let rects: Vec<_> = self
            .windows
            .iter()
            .filter(|(_, window)| window.is_visible())
            .filter_map(|(id, window)| window.bounds_at(self.origin(*id, window), self.size()))
            .collect();
        self.damage.extend(rects);
    }

    fn damage_all(&mut self) {
        let whole = self.whole_desktop();
        self.damage.extend(whole);
    }

    /// The whole desktop, or `None` for an empty one.
    fn whole_desktop(&self) -> Option<ExclusiveRectangle> {
        clip(
            WindowRect::at(0, 0, i32::from(self.width), i32::from(self.height)),
            self.size(),
        )
    }
}

/// The part of `rect` inside the `width` by `height` desktop, or `None` when nothing of it is inside.
fn clip(rect: WindowRect, (width, height): (u16, u16)) -> Option<ExclusiveRectangle> {
    let to_u16 = |value: i32, max: u16| u16::try_from(value.clamp(0, i32::from(max))).expect("clamped to u16");
    let clipped = ExclusiveRectangle {
        left: to_u16(rect.left, width),
        top: to_u16(rect.top, height),
        right: to_u16(rect.right, width),
        bottom: to_u16(rect.bottom, height),
    };
    (clipped.left < clipped.right && clipped.top < clipped.bottom).then_some(clipped)
}

/// A length from a windowing order, saturated to the `i32` range of desktop coordinates.
fn saturating_i32(length: u32) -> i32 {
    i32::try_from(length).unwrap_or(i32::MAX)
}

fn area(rect: &ExclusiveRectangle) -> usize {
    usize::from(rect.right - rect.left) * usize::from(rect.bottom - rect.top)
}

/// Where a window moved on the client and the desktop image it is drawn from disagree, until the server has moved it.
/// The image still holds the window at its old place, and holds what the server has beneath it where the move draws
/// it.
struct StalePlace {
    old: ExclusiveRectangle,
    drawn: Option<ExclusiveRectangle>,
    /// The moved window's place in the bottom-to-top drawing order.
    moved_index: usize,
}

impl StalePlace {
    /// Where `window`, at `index` in the drawing order, would draw a stale picture of the move.
    /// A window beneath the moved one and drawn from the image shows the moved window at the old place.
    /// A layered window's image blends in what the server has beneath it: the moved window at the old place, and not
    /// at the new one.
    /// An opaque window above holds its own pixels in both places and draws them, as does a window drawn from its own
    /// surface.
    fn holes(&self, window: &RailWindow, index: usize) -> Vec<&ExclusiveRectangle> {
        if window.surface.is_some() || index == self.moved_index {
            return Vec::new();
        }
        if window.extended_style & WS_EX_LAYERED != 0 {
            return core::iter::once(&self.old).chain(self.drawn.as_ref()).collect();
        }
        if index < self.moved_index {
            return vec![&self.old];
        }
        Vec::new()
    }
}

/// `rect` less every one of `holes`.
fn without(rect: &ExclusiveRectangle, holes: &[&ExclusiveRectangle]) -> Vec<ExclusiveRectangle> {
    holes.iter().fold(vec![rect.clone()], |parts, hole| {
        parts.iter().flat_map(|part| less(part, hole)).collect()
    })
}

/// `rect` less `hole`: up to four rectangles, or all of `rect` when they do not meet.
fn less(rect: &ExclusiveRectangle, hole: &ExclusiveRectangle) -> Vec<ExclusiveRectangle> {
    let Some(cut) = intersect(rect, hole) else {
        return vec![rect.clone()];
    };
    let band = |left: u16, top: u16, right: u16, bottom: u16| {
        (left < right && top < bottom).then_some(ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        })
    };
    [
        band(rect.left, rect.top, rect.right, cut.top),
        band(rect.left, cut.bottom, rect.right, rect.bottom),
        band(rect.left, cut.top, cut.left, cut.bottom),
        band(cut.right, cut.top, rect.right, cut.bottom),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn intersect(a: &ExclusiveRectangle, b: &ExclusiveRectangle) -> Option<ExclusiveRectangle> {
    let rect = ExclusiveRectangle {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (rect.left < rect.right && rect.top < rect.bottom).then_some(rect)
}

/// The four sides of `rect`'s outline, [`OUTLINE_WIDTH`] wide inside it, clipped to the `desktop`.
fn outline_strips(rect: WindowRect, desktop: (u16, u16)) -> Vec<ExclusiveRectangle> {
    let inner_top = rect.top.saturating_add(OUTLINE_WIDTH).min(rect.bottom);
    let inner_bottom = rect.bottom.saturating_sub(OUTLINE_WIDTH).max(inner_top);
    let top = WindowRect {
        bottom: inner_top,
        ..rect
    };
    let bottom = WindowRect {
        top: inner_bottom,
        ..rect
    };
    let left = WindowRect {
        top: inner_top,
        right: rect.left.saturating_add(OUTLINE_WIDTH),
        bottom: inner_bottom,
        ..rect
    };
    let right = WindowRect {
        left: rect.right.saturating_sub(OUTLINE_WIDTH),
        top: inner_top,
        bottom: inner_bottom,
        ..rect
    };
    [top, bottom, left, right]
        .into_iter()
        .filter_map(|side| clip(side, desktop))
        .collect()
}

/// A window's shape from the window rectangles an order carried.
/// `None` for no rectangles, a rectangular window.
/// Otherwise the rectangles that cover anything, sorted by top for [`draw_window`].
/// Past [`MAX_SHAPE_RECTS`] it is their bounding box alone, so a server cannot make the client hold, or scan as it
/// composes, any number of them.
fn shape_of(rects: &[ExclusiveRectangle]) -> Option<Vec<ExclusiveRectangle>> {
    if rects.is_empty() {
        return None;
    }
    let mut covering: Vec<ExclusiveRectangle> = rects
        .iter()
        .filter(|rect| rect.left < rect.right && rect.top < rect.bottom)
        .cloned()
        .collect();
    if MAX_SHAPE_RECTS < rects.len() {
        debug!(
            rects = rects.len(),
            MAX_SHAPE_RECTS, "RemoteApp window drawn as its bounding box"
        );
        let bounds = covering.iter().cloned().reduce(|bounds, rect| ExclusiveRectangle {
            left: bounds.left.min(rect.left),
            top: bounds.top.min(rect.top),
            right: bounds.right.max(rect.right),
            bottom: bounds.bottom.max(rect.bottom),
        });
        return Some(bounds.into_iter().collect());
    }
    covering.sort_unstable_by_key(|rect| (rect.top, rect.left));
    Some(covering)
}

/// The columns of `covering`, rectangles sorted by left, between `first` and `end`.
/// They are written to `spans` from left to right, as runs that neither overlap nor touch.
fn merge_spans(covering: &[&ExclusiveRectangle], (first, end): (i64, i64), spans: &mut Vec<(i64, i64)>) {
    spans.clear();
    for rect in covering {
        let left = i64::from(rect.left).max(first);
        let right = i64::from(rect.right).min(end);
        if left >= right {
            continue;
        }
        match spans.last_mut() {
            Some(last) if left <= last.1 => last.1 = last.1.max(right),
            _ => spans.push((left, right)),
        }
    }
}

fn fill(frame: &mut [u8], width: u16, rect: &ExclusiveRectangle, color: [u8; 4]) {
    let stride = usize::from(width) * 4;
    for row in rect.top..rect.bottom {
        let start = usize::from(row) * stride + usize::from(rect.left) * 4;
        let end = usize::from(row) * stride + usize::from(rect.right) * 4;
        for pixel in frame[start..end].chunks_exact_mut(4) {
            pixel.copy_from_slice(&color);
        }
    }
}

fn copy_region(surface: &mut WindowSurface, region: &ExclusiveRectangle, data: &[u8]) {
    let left = usize::from(region.left);
    let right = usize::from(region.right.min(surface.width));
    let top = usize::from(region.top);
    let bottom = usize::from(region.bottom.min(surface.height));
    if left >= right || top >= bottom {
        return;
    }
    let region_stride = (usize::from(region.right) - left) * 4;
    let row_bytes = (right - left) * 4;
    let surface_stride = usize::from(surface.width) * 4;
    for row in top..bottom {
        let source_start = (row - top) * region_stride;
        let Some(source) = data.get(source_start..source_start + row_bytes) else {
            break;
        };
        let target_start = row * surface_stride + left * 4;
        surface.rgba[target_start..target_start + row_bytes].copy_from_slice(source);
    }
}

/// Draws the part of `window` inside `rect` over `frame`, with its top-left at `origin`, only inside its window
/// rectangles.
/// A window with a surface is alpha-blended from it.
/// Otherwise it is copied from the desktop `image`, where the server has the window: at its offset.
fn draw_window(
    frame: &mut [u8],
    (width, height): (u16, u16),
    (window, (origin_x, origin_y)): (&RailWindow, (i32, i32)),
    rect: &ExclusiveRectangle,
    (image, image_width): (&[u8], u16),
) {
    let (drawn_width, drawn_height) = window.drawn_size();
    let whole = [ExclusiveRectangle {
        left: 0,
        top: 0,
        right: u16::try_from(drawn_width).unwrap_or(u16::MAX),
        bottom: u16::try_from(drawn_height).unwrap_or(u16::MAX),
    }];
    let shape = window.shape.as_deref().unwrap_or(&whole);
    let frame_stride = usize::from(width) * 4;
    let image_stride = usize::from(image_width) * 4;
    let image_height = image.len().checked_div(image_stride).unwrap_or(0);

    // The window's rows and columns inside `rect`, in window coordinates.
    let first_row = (i64::from(rect.top) - i64::from(origin_y)).max(0);
    let end_row = (i64::from(rect.bottom) - i64::from(origin_y)).min(i64::from(drawn_height));
    let first_column = (i64::from(rect.left) - i64::from(origin_x)).max(0);
    let end_column = (i64::from(rect.right) - i64::from(origin_x)).min(i64::from(drawn_width));
    if first_row >= end_row || first_column >= end_column {
        return;
    }

    // The shape's rectangles that reach the rows and columns drawn, by top, the order `shape_of` keeps.
    // Going down the rows, each rectangle joins the ones covering the row at its top, and leaves after its bottom.
    // The row's spans are merged again only when they change, so a row costs its spans, not every rectangle.
    let mut starting = shape
        .iter()
        .filter(|shape_rect| {
            i64::from(shape_rect.top) < end_row
                && first_row < i64::from(shape_rect.bottom)
                && i64::from(shape_rect.left) < end_column
                && first_column < i64::from(shape_rect.right)
        })
        .peekable();
    // By left, as `merge_spans` takes them.
    let mut covering: Vec<&ExclusiveRectangle> = Vec::new();
    let mut next_bottom = i64::MAX;
    // The parts of the row inside the shape and `rect`, each column once even where rectangles overlap.
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for row in first_row..end_row {
        let y = usize::try_from(i64::from(origin_y) + row).expect("inside rect");
        if y >= usize::from(height) {
            break;
        }
        let mut changed = next_bottom <= row;
        if changed {
            covering.retain(|shape_rect| row < i64::from(shape_rect.bottom));
        }
        while let Some(shape_rect) = starting.next_if(|shape_rect| i64::from(shape_rect.top) <= row) {
            let at = covering.partition_point(|other| other.left <= shape_rect.left);
            covering.insert(at, shape_rect);
            changed = true;
        }
        if changed {
            next_bottom = covering
                .iter()
                .map(|shape_rect| i64::from(shape_rect.bottom))
                .min()
                .unwrap_or(i64::MAX);
            merge_spans(&covering, (first_column, end_column), &mut spans);
        }
        if covering.is_empty() && starting.peek().is_none() {
            break;
        }
        for &(left, right) in &spans {
            let x = usize::try_from(i64::from(origin_x) + left).expect("inside rect");
            let columns = usize::try_from(right - left).expect("positive span");
            let target = y * frame_stride + x * 4;
            let target = &mut frame[target..target + columns * 4];
            let column = usize::try_from(left).expect("window coordinate");
            let window_row = usize::try_from(row).expect("window coordinate");
            match &window.surface {
                Some(surface) => {
                    let source = (window_row * usize::from(surface.width) + column) * 4;
                    blend_span(target, &surface.rgba[source..source + columns * 4]);
                }
                None => {
                    // The span's columns the image has, where the server has the window.
                    let source_y = i64::from(window.y) + row;
                    let source_x = i64::from(window.x) + left;
                    let skip = (-source_x).max(0);
                    let end = (i64::from(image_width) - source_x).min(right - left);
                    let image_rows = i64::try_from(image_height).unwrap_or(i64::MAX);
                    if (0..image_rows).contains(&source_y) && skip < end {
                        let to_usize = |value: i64| usize::try_from(value).expect("inside the image");
                        let source = to_usize(source_y) * image_stride + to_usize(source_x + skip) * 4;
                        let copied = to_usize(end - skip) * 4;
                        let target_start = to_usize(skip) * 4;
                        target[target_start..target_start + copied].copy_from_slice(&image[source..source + copied]);
                    }
                }
            }
        }
    }
}

/// Draws straight-alpha RGBA pixels over opaque ones.
fn blend_span(target: &mut [u8], source: &[u8]) {
    for (below, over) in target.chunks_exact_mut(4).zip(source.chunks_exact(4)) {
        match over[3] {
            0xFF => below.copy_from_slice(over),
            0 => {}
            alpha => {
                let alpha = u32::from(alpha);
                for channel in 0..3 {
                    let mixed = (u32::from(over[channel]) * alpha + u32::from(below[channel]) * (255 - alpha)) / 255;
                    below[channel] = u8::try_from(mixed).expect("a blend of two bytes");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_pdu::input::mouse::{MousePdu, PointerFlags};
    use ironrdp_pdu::window::{WindowPoint, WindowSize};
    use ironrdp_rail::pdu::{MoveSizeType, Rectangle};

    use super::*;

    const RED: [u8; 4] = [0xFF, 0x00, 0x00, 0xFF];
    const BLUE: [u8; 4] = [0x00, 0x00, 0xFF, 0xFF];

    fn state(window_id: u32, state: WindowState) -> WindowingOrder {
        WindowingOrder::Window(WindowOrder {
            window_id,
            is_new: false,
            body: WindowOrderBody::State(Box::new(state)),
        })
    }

    fn placed_at(window_id: u32, x: i32, y: i32) -> WindowingOrder {
        state(
            window_id,
            WindowState {
                window_offset: Some(WindowPoint { x, y }),
                show_state: Some(ShowState::Show),
                ..WindowState::default()
            },
        )
    }

    fn fill_surface(desktop: &mut RailDesktop, window_id: u32, (width, height): (u16, u16), color: [u8; 4]) {
        let data = color.repeat(usize::from(width) * usize::from(height));
        let region = ExclusiveRectangle {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        desktop.apply_surface_pixels(u64::from(window_id), (width, height), &region, &data);
    }

    fn compose(desktop: &mut RailDesktop) -> Vec<ExclusiveRectangle> {
        desktop.compose(&[], 0)
    }

    fn pixel(desktop: &RailDesktop, x: u16, y: u16) -> [u8; 4] {
        let at = (usize::from(y) * usize::from(desktop.width) + usize::from(x)) * 4;
        desktop.frame[at..at + 4].try_into().unwrap()
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 - WindowOffsetX/Y is the window's top-left corner in screen coordinates.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn window_pixels_land_at_the_window_offset() {
        let mut desktop = RailDesktop::new(8, 8);
        desktop.apply_orders(&[placed_at(1, 2, 3)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 2, 3), RED);
        assert_eq!(pixel(&desktop, 3, 4), RED);
        assert_eq!(pixel(&desktop, 1, 3), BACKGROUND);
        assert_eq!(pixel(&desktop, 4, 3), BACKGROUND);
    }

    // oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/backend-rdp/rdprail.c lists windows topmost first.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn the_first_window_of_the_z_order_is_drawn_on_top() {
        let mut desktop = RailDesktop::new(4, 4);
        desktop.apply_orders(&[placed_at(1, 0, 0), placed_at(2, 0, 0)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        fill_surface(&mut desktop, 2, (2, 2), BLUE);
        let topmost = |id| {
            WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
                z_order: Some(if id == 1 { vec![1, 2] } else { vec![2, 1] }),
                ..MonitoredDesktop::default()
            }))
        };

        desktop.apply_orders(&[topmost(1)]);
        compose(&mut desktop);
        assert_eq!(pixel(&desktop, 0, 0), RED);

        desktop.apply_orders(&[topmost(2)]);
        compose(&mut desktop);
        assert_eq!(pixel(&desktop, 0, 0), BLUE);
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 - ShowState 0x02 shows the window minimized.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_minimized_window_is_not_drawn_and_its_area_is_cleared() {
        let mut desktop = RailDesktop::new(4, 4);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        compose(&mut desktop);
        assert_eq!(pixel(&desktop, 0, 0), RED);

        let minimized = WindowState {
            show_state: Some(ShowState::Minimized),
            ..WindowState::default()
        };
        desktop.apply_orders(&[state(1, minimized)]);
        let damage = compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND);
        assert!(!damage.is_empty());
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 - a new WindowOffsetX/Y moves the window.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_moved_window_clears_where_it_was() {
        let mut desktop = RailDesktop::new(8, 2);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        compose(&mut desktop);

        desktop.apply_orders(&[placed_at(1, 5, 0)]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND);
        assert_eq!(pixel(&desktop, 5, 0), RED);
        assert_eq!(pixel(&desktop, 6, 1), RED);
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.4 - the Deleted Window order removes the window.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_deleted_window_is_not_drawn() {
        let mut desktop = RailDesktop::new(4, 4);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        compose(&mut desktop);

        desktop.apply_orders(&[WindowingOrder::Window(WindowOrder {
            window_id: 1,
            is_new: false,
            body: WindowOrderBody::Deleted,
        })]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND);
        assert_eq!(desktop.retained_bytes, 0);
    }

    /// Pixels that arrive after a window's Deleted order, as a picture still decoding when the window
    /// closed does, neither bring the window back nor paint at the desktop's corner.
    // oracle: mutant pixels for a deleted window creating a window with no position at the desktop origin
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn pixels_after_a_window_is_deleted_are_dropped() {
        let mut desktop = RailDesktop::new(8, 8);
        desktop.apply_orders(&[placed_at(1, 4, 4)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        compose(&mut desktop);

        desktop.apply_orders(&[deleted(1)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND);
        assert_eq!(pixel(&desktop, 4, 4), BACKGROUND);
        assert!(!desktop.windows.contains_key(&1));
        assert_eq!(desktop.retained_bytes, 0);
    }

    /// Windows reuses window IDs: a window created again under a deleted one's ID is drawn.
    // oracle: mutant a deleted window's ID refusing the pixels of a window created again under it
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_created_again_under_a_deleted_id_is_drawn() {
        let mut desktop = RailDesktop::new(8, 8);
        desktop.apply_orders(&[placed_at(1, 4, 4), deleted(1)]);

        let mut created = placed_at(1, 2, 2);
        if let WindowingOrder::Window(order) = &mut created {
            order.is_new = true;
        }
        desktop.apply_orders(&[created]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 2, 2), RED);
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 - WindowRects describe the window geometry in window coordinates.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_is_drawn_only_inside_its_window_rectangles() {
        let mut desktop = RailDesktop::new(4, 4);
        let shaped = WindowState {
            window_offset: Some(WindowPoint { x: 0, y: 0 }),
            show_state: Some(ShowState::Show),
            window_rects: Some(vec![ExclusiveRectangle {
                left: 1,
                top: 1,
                right: 3,
                bottom: 2,
            }]),
            ..WindowState::default()
        };
        desktop.apply_orders(&[state(1, shaped)]);
        fill_surface(&mut desktop, 1, (4, 4), RED);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND);
        assert_eq!(pixel(&desktop, 1, 1), RED);
        assert_eq!(pixel(&desktop, 2, 1), RED);
        assert_eq!(pixel(&desktop, 3, 1), BACKGROUND);
        assert_eq!(pixel(&desktop, 1, 2), BACKGROUND);
    }

    // oracle: reference crates/ironrdp-viewer/src/rail.rs draws such a window from its rectangle of the session frame.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_without_a_surface_is_drawn_from_the_desktop_image() {
        let mut desktop = RailDesktop::new(4, 1);
        let sized = WindowState {
            window_offset: Some(WindowPoint { x: 1, y: 0 }),
            window_size: Some(WindowSize { width: 2, height: 1 }),
            show_state: Some(ShowState::Show),
            ..WindowState::default()
        };
        desktop.apply_orders(&[state(1, sized)]);
        let image = BLUE.repeat(4);
        desktop.compose(&image, 4);

        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND);
        assert_eq!(pixel(&desktop, 1, 0), BLUE);
        assert_eq!(pixel(&desktop, 2, 0), BLUE);
        assert_eq!(pixel(&desktop, 3, 0), BACKGROUND);
    }

    // oracle: mutant a partial surface update that repaints the whole window, or the wrong place.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_partial_update_damages_only_its_region() {
        let mut desktop = RailDesktop::new(8, 8);
        desktop.apply_orders(&[placed_at(1, 2, 2)]);
        fill_surface(&mut desktop, 1, (4, 4), RED);
        compose(&mut desktop);

        let region = ExclusiveRectangle {
            left: 1,
            top: 1,
            right: 2,
            bottom: 2,
        };
        desktop.apply_surface_pixels(1, (4, 4), &region, &BLUE);
        let damage = compose(&mut desktop);

        assert_eq!(
            damage,
            vec![ExclusiveRectangle {
                left: 3,
                top: 3,
                right: 4,
                bottom: 4
            }]
        );
        assert_eq!(pixel(&desktop, 3, 3), BLUE);
        assert_eq!(pixel(&desktop, 2, 2), RED);
    }

    // oracle: reference crates/ironrdp-daemon/src/rail_desktop.rs blends straight alpha: (0x00 * 0x80 + 0xFF * 0x7F) / 0xFF.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_translucent_pixel_is_blended_over_what_is_below() {
        let mut desktop = RailDesktop::new(1, 1);
        desktop.apply_orders(&[placed_at(1, 0, 0), placed_at(2, 0, 0)]);
        fill_surface(&mut desktop, 1, (1, 1), [0xFF, 0xFF, 0xFF, 0xFF]);
        fill_surface(&mut desktop, 2, (1, 1), [0x00, 0x00, 0x00, 0x80]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), [0x7F, 0x7F, 0x7F, 0xFF]);
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 - WindowOffsetX/Y are signed, so a window may start off the screen.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_partly_off_the_desktop_is_clipped() {
        let mut desktop = RailDesktop::new(4, 4);
        desktop.apply_orders(&[placed_at(1, -1, 3)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 3), RED);
        assert_eq!(pixel(&desktop, 1, 3), BACKGROUND);
    }

    // oracle: spec MS-RDPERP §3.2.5.1.8 - on a Non-Monitored Desktop the client discards every RAIL window.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_desktop_reset_forgets_every_window() {
        let mut desktop = RailDesktop::new(4, 4);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        compose(&mut desktop);

        desktop.apply_orders(&[WindowingOrder::Desktop(DesktopOrder::NonMonitored)]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND);
        assert_eq!(desktop.retained_bytes, 0);
    }

    // oracle: mutant a compositor that allocates window pixels without a total budget.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn retained_window_pixels_stay_within_the_budget() {
        let mut desktop = RailDesktop::new(4, 4);
        let region = ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        desktop.apply_surface_pixels(1, (u16::MAX, u16::MAX), &region, &RED);

        assert_eq!(desktop.retained_bytes, 0);
        assert!(desktop.windows[&1].surface.is_none());
    }

    // oracle: spec MSDN "The Taskbar" §Managing Taskbar Buttons - an unowned window, unless WS_EX_TOOLWINDOW, or one with WS_EX_APPWINDOW.
    // oracle: spec MSDN "Extended Window Styles" - a WS_EX_NOACTIVATE window does not appear on the taskbar by default.
    // oracle: spec MS-RDPERP §2.2.2.11.1 - the Z-order marker window is the server's own.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn the_window_list_holds_the_windows_a_taskbar_shows() {
        let mut desktop = RailDesktop::new(4, 4);
        let app = WindowState {
            title: Some("Notepad".to_owned()),
            owner_window_id: Some(0),
            show_state: Some(ShowState::Minimized),
            ..WindowState::default()
        };
        let dialog = WindowState {
            title: Some("Save As".to_owned()),
            owner_window_id: Some(1),
            show_state: Some(ShowState::Show),
            ..WindowState::default()
        };
        let marker = WindowState {
            title: Some("RemoteApp Marker Window".to_owned()),
            owner_window_id: Some(0),
            show_state: Some(ShowState::Show),
            ..WindowState::default()
        };
        let active = WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
            active_window_id: Some(1),
            ..MonitoredDesktop::default()
        }));
        let helper = WindowState {
            title: Some(String::new()),
            owner_window_id: Some(0),
            style: Some(ironrdp_pdu::window::WindowStyle {
                style: 0x8000_0000,
                extended_style: 0x0800_0008,
            }),
            show_state: Some(ShowState::Show),
            ..WindowState::default()
        };
        desktop.apply_orders(&[
            state(1, app),
            state(2, dialog),
            state(3, marker),
            state(4, helper),
            active,
        ]);
        desktop.set_marker_window(3);

        assert_eq!(
            desktop.take_window_list(),
            Some(vec![ListedWindow {
                id: 1,
                title: "Notepad".to_owned(),
                state: ListedState::Minimized,
                active: true,
            }])
        );
        assert_eq!(desktop.take_window_list(), None);
    }

    // oracle: regression Windows' z-order marker window, a zero-size unowned popup, was listed for the moment between
    // its window orders and the Z-Order Sync Information PDU that names it.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_with_no_area_is_listed_only_when_minimized() {
        let mut desktop = RailDesktop::new(4, 4);
        let unowned = |title: &str, (width, height): (u32, u32), show_state: ShowState| WindowState {
            title: Some(title.to_owned()),
            owner_window_id: Some(0),
            window_size: Some(WindowSize { width, height }),
            show_state: Some(show_state),
            ..WindowState::default()
        };
        desktop.apply_orders(&[
            state(1, unowned("RemoteApp Marker Window", (0, 0), ShowState::Show)),
            state(2, unowned("Notepad", (2, 2), ShowState::Show)),
            state(3, unowned("Paint", (0, 0), ShowState::Minimized)),
        ]);

        let listed: Vec<u32> = desktop
            .take_window_list()
            .expect("the orders change the list")
            .into_iter()
            .map(|window| window.id)
            .collect();
        assert_eq!(listed, [2, 3]);
    }

    fn desktop_resend(arc_began: bool, arc_completed: bool) -> WindowingOrder {
        WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
            hooked: true,
            arc_began,
            arc_completed,
            ..MonitoredDesktop::default()
        }))
    }

    // oracle: regression after a reconnect at another scale, Windows Server 2025 mapped and filled every window's new
    // surface before the desktop order that began its resend, and the windows it then sent again drew blank.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_sent_again_after_a_desktop_reset_keeps_its_pixels() {
        let mut desktop = RailDesktop::new(4, 4);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        desktop.apply_orders(&[desktop_resend(true, false)]);
        assert!(desktop.windows.is_empty(), "the reset discards the window");

        desktop.apply_orders(&[placed_at(1, 1, 1)]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 1, 1), RED);
        assert_eq!(pixel(&desktop, 2, 2), RED);
        assert_eq!(desktop.retained_bytes, 2 * 2 * 4);
    }

    // oracle: regression the same, with the window's next update arriving before the order that sends it again.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn an_update_after_a_desktop_reset_draws_into_the_kept_surface() {
        let mut desktop = RailDesktop::new(4, 4);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        desktop.apply_orders(&[desktop_resend(true, false)]);

        let corner = ExclusiveRectangle {
            left: 1,
            top: 1,
            right: 2,
            bottom: 2,
        };
        desktop.apply_surface_pixels(1, (2, 2), &corner, &BLUE);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), RED, "the pixels sent before the reset are kept");
        assert_eq!(pixel(&desktop, 1, 1), BLUE);
    }

    // oracle: mutant kept surfaces never dropped, so a window the resend did not send again keeps its memory.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_kept_surface_goes_when_the_resend_completes() {
        let mut desktop = RailDesktop::new(4, 4);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        desktop.apply_orders(&[desktop_resend(true, false), desktop_resend(false, true)]);

        desktop.apply_orders(&[placed_at(1, 1, 1)]);
        compose(&mut desktop);

        assert_eq!(desktop.retained_bytes, 0);
        assert!(desktop.windows[&1].surface.is_none());
    }

    fn shown(window_id: u32, show_state: ShowState, (x, y): (i32, i32), (width, height): (u32, u32)) -> WindowingOrder {
        state(
            window_id,
            WindowState {
                window_offset: Some(WindowPoint { x, y }),
                window_size: Some(WindowSize { width, height }),
                show_state: Some(show_state),
                ..WindowState::default()
            },
        )
    }

    // oracle: regression a RemoteApp session reconnected at 980 x 552 after Windows' 640 x 480 disconnected display
    // resent its maximized windows at 640 x 480, and they stayed in the desktop's corner.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_resend_completed_with_maximized_windows_short_of_the_desktop_restores_then_maximizes_them() {
        let mut desktop = RailDesktop::new(980, 552);

        desktop.apply_orders(&[
            desktop_resend(true, false),
            shown(1, ShowState::Maximized, (-8, -8), (656, 496)),
            shown(2, ShowState::Maximized, (-8, -8), (996, 568)),
            shown(3, ShowState::Show, (10, 10), (300, 200)),
            shown(4, ShowState::Maximized, (-8, -8), (996, 400)),
            desktop_resend(false, true),
        ]);
        let restores = desktop.take_window_commands();
        desktop.apply_orders(&[shown(1, ShowState::Maximized, (-8, -8), (656, 496))]);
        let while_still_maximized = desktop.take_window_commands();
        desktop.apply_orders(&[shown(1, ShowState::Show, (140, 0), (674, 368))]);
        let maximize = desktop.take_window_commands();
        desktop.apply_orders(&[shown(1, ShowState::Show, (140, 0), (674, 368))]);
        let again = desktop.take_window_commands();

        assert_eq!(restores, [(1, SystemCommand::Restore), (4, SystemCommand::Restore)]);
        assert!(while_still_maximized.is_empty(), "{while_still_maximized:?}");
        assert_eq!(maximize, [(1, SystemCommand::Maximize)]);
        assert!(again.is_empty(), "each window is maximized again once: {again:?}");
    }

    // oracle: mutant maximizing a restored window whatever state the server reports next.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_minimized_while_it_is_restored_is_not_maximized() {
        let mut desktop = RailDesktop::new(980, 552);
        desktop.apply_orders(&[
            desktop_resend(true, false),
            shown(1, ShowState::Maximized, (-8, -8), (656, 496)),
            desktop_resend(false, true),
        ]);
        desktop.take_window_commands();

        desktop.apply_orders(&[shown(1, ShowState::Minimized, (-8, -8), (656, 496))]);
        desktop.apply_orders(&[shown(1, ShowState::Show, (140, 0), (674, 368))]);

        assert!(desktop.take_window_commands().is_empty());
    }

    // oracle: mutant restoring a maximized window short of the desktop on any order, while Windows lays out maximized
    // windows itself as the desktop changes size.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_maximized_window_short_of_the_desktop_outside_a_resend_is_left_alone() {
        let mut desktop = RailDesktop::new(980, 552);

        desktop.apply_orders(&[shown(1, ShowState::Maximized, (-8, -8), (656, 496))]);
        desktop.resize(1200, 800);
        desktop.apply_orders(&[shown(1, ShowState::Show, (140, 0), (674, 368))]);

        assert!(desktop.take_window_commands().is_empty());
    }

    // oracle: mutant extract copying the wrong rows, or reporting the exclusive rectangle as the inclusive one.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn extract_copies_a_rectangle_of_the_frame() {
        let mut desktop = RailDesktop::new(4, 4);
        desktop.apply_orders(&[placed_at(1, 1, 1)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        compose(&mut desktop);

        let mut buffer = WriteBuf::new();
        let rect = ExclusiveRectangle {
            left: 1,
            top: 1,
            right: 3,
            bottom: 2,
        };
        let painted = desktop.extract(&rect, &mut buffer);

        assert_eq!(buffer.filled(), RED.repeat(2).as_slice());
        assert_eq!(
            painted,
            InclusiveRectangle {
                left: 1,
                top: 1,
                right: 2,
                bottom: 1
            }
        );
    }

    fn deleted(window_id: u32) -> WindowingOrder {
        WindowingOrder::Window(WindowOrder {
            window_id,
            is_new: false,
            body: WindowOrderBody::Deleted,
        })
    }

    fn shaped(window_id: u32, rects: Vec<ExclusiveRectangle>) -> WindowingOrder {
        state(
            window_id,
            WindowState {
                window_offset: Some(WindowPoint { x: 0, y: 0 }),
                show_state: Some(ShowState::Show),
                window_rects: Some(rects),
                ..WindowState::default()
            },
        )
    }

    fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
        ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        }
    }

    /// A desktop holding as many windows as it tracks, IDs 1 and up.
    fn full_desktop() -> RailDesktop {
        let mut desktop = RailDesktop::new(4, 4);
        let orders: Vec<_> = (1..=u32::try_from(MAX_WINDOWS).unwrap())
            .map(|id| placed_at(id, 0, 0))
            .collect();
        desktop.apply_orders(&orders);
        desktop
    }

    // oracle: mutant a compositor that tracks any number of windows, or never admits one after the limit.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_past_the_limit_is_refused_until_another_closes() {
        let mut desktop = full_desktop();
        let new = u32::try_from(MAX_WINDOWS).unwrap() + 1;

        desktop.apply_orders(&[placed_at(new, 1, 1)]);
        assert_eq!(desktop.windows.len(), MAX_WINDOWS);
        assert!(!desktop.windows.contains_key(&new));

        desktop.apply_orders(&[placed_at(1, 2, 2)]);
        assert_eq!((desktop.windows[&1].x, desktop.windows[&1].y), (2, 2));

        desktop.apply_orders(&[deleted(2), placed_at(new, 1, 1)]);
        assert_eq!(desktop.windows.len(), MAX_WINDOWS);
        assert_eq!((desktop.windows[&new].x, desktop.windows[&new].y), (1, 1));
    }

    // oracle: mutant surface updates that track a window the orders were refused for.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn surface_pixels_of_a_window_past_the_limit_are_dropped() {
        let mut desktop = full_desktop();
        let new = u32::try_from(MAX_WINDOWS).unwrap() + 1;

        fill_surface(&mut desktop, new, (2, 2), RED);

        assert!(!desktop.windows.contains_key(&new));
        assert_eq!(desktop.retained_bytes, 0);
    }

    /// Single-pixel rectangles in the even columns of `rows` rows of 32, `count` of them: a comb.
    fn comb(count: u16) -> Vec<ExclusiveRectangle> {
        (0..count)
            .map(|i| {
                let (left, top) = ((i % 32) * 2, i / 32);
                rect(left, top, left + 1, top + 1)
            })
            .collect()
    }

    // oracle: mutant a shape cut short below the limit.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_keeps_as_many_window_rectangles_as_the_limit() {
        let mut desktop = RailDesktop::new(64, 40);
        let rects = comb(u16::try_from(MAX_SHAPE_RECTS).unwrap());
        desktop.apply_orders(&[shaped(1, rects)]);
        fill_surface(&mut desktop, 1, (64, 40), RED);
        compose(&mut desktop);

        assert_eq!(desktop.windows[&1].shape.as_ref().map(Vec::len), Some(MAX_SHAPE_RECTS));
        assert_eq!(pixel(&desktop, 0, 0), RED);
        assert_eq!(pixel(&desktop, 1, 0), BACKGROUND);
        assert_eq!(pixel(&desktop, 62, 31), RED);
    }

    // oracle: mutant a compositor that keeps any number of window rectangles.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_with_more_window_rectangles_is_drawn_as_their_bounding_box() {
        let mut desktop = RailDesktop::new(64, 40);
        let rects = comb(u16::try_from(MAX_SHAPE_RECTS).unwrap() + 1);
        desktop.apply_orders(&[shaped(1, rects)]);
        fill_surface(&mut desktop, 1, (64, 40), RED);
        compose(&mut desktop);

        assert_eq!(desktop.windows[&1].shape, Some(vec![rect(0, 0, 63, 33)]));
        assert_eq!(pixel(&desktop, 1, 0), RED);
        assert_eq!(pixel(&desktop, 61, 32), RED);
        assert_eq!(pixel(&desktop, 63, 0), BACKGROUND);
        assert_eq!(pixel(&desktop, 0, 33), BACKGROUND);
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 - WindowRects describe one window geometry, which covers each pixel once.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn overlapping_window_rectangles_in_any_order_draw_each_pixel_once() {
        let mut desktop = RailDesktop::new(4, 1);
        desktop.apply_orders(&[placed_at(1, 0, 0), shaped(2, vec![rect(1, 0, 3, 1), rect(0, 0, 2, 1)])]);
        fill_surface(&mut desktop, 1, (4, 1), [0xFF, 0xFF, 0xFF, 0xFF]);
        fill_surface(&mut desktop, 2, (4, 1), [0x00, 0x00, 0x00, 0x80]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), [0x7F, 0x7F, 0x7F, 0xFF]);
        assert_eq!(pixel(&desktop, 1, 0), [0x7F, 0x7F, 0x7F, 0xFF]);
        assert_eq!(pixel(&desktop, 2, 0), [0x7F, 0x7F, 0x7F, 0xFF]);
        assert_eq!(pixel(&desktop, 3, 0), [0xFF, 0xFF, 0xFF, 0xFF]);
    }

    // oracle: mutant a window ID repeated in the z-order drawing the window twice.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_listed_twice_in_the_z_order_is_drawn_once() {
        let mut desktop = RailDesktop::new(1, 1);
        desktop.apply_orders(&[placed_at(1, 0, 0), placed_at(2, 0, 0)]);
        fill_surface(&mut desktop, 1, (1, 1), [0xFF, 0xFF, 0xFF, 0xFF]);
        fill_surface(&mut desktop, 2, (1, 1), [0x00, 0x00, 0x00, 0x80]);
        desktop.apply_orders(&[WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(
            MonitoredDesktop {
                z_order: Some(vec![2, 2, 1]),
                ..MonitoredDesktop::default()
            },
        ))]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), [0x7F, 0x7F, 0x7F, 0xFF]);
    }

    /// Composes a window shaped by many overlapping rectangles in no order, some reaching past it,
    /// then a partial update of it, and checks every pixel against the shape tested pixel by pixel.
    // oracle: reference `inside`, a pixel-by-pixel model of the window rectangles.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_shaped_window_is_drawn_exactly_inside_its_window_rectangles() {
        const X: u16 = 3;
        const Y: u16 = 2;
        const SURFACE: (u16, u16) = (40, 30);
        let mut seed = 0x2545_F491u32;
        let mut next = |below: u16| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            u16::try_from(seed % u32::from(below)).unwrap()
        };
        let rects: Vec<_> = core::iter::repeat_with(|| {
            let (left, top) = (next(44), next(34));
            rect(left, top, left + 1 + next(12), top + 1 + next(6))
        })
        .take(120)
        .collect();
        let inside = |x: u16, y: u16| {
            let (column, row) = (x.wrapping_sub(X), y.wrapping_sub(Y));
            column < SURFACE.0
                && row < SURFACE.1
                && rects
                    .iter()
                    .any(|r| r.left <= column && column < r.right && r.top <= row && row < r.bottom)
        };

        let mut desktop = RailDesktop::new(48, 36);
        desktop.apply_orders(&[state(
            1,
            WindowState {
                window_offset: Some(WindowPoint {
                    x: i32::from(X),
                    y: i32::from(Y),
                }),
                show_state: Some(ShowState::Show),
                window_rects: Some(rects.clone()),
                ..WindowState::default()
            },
        )]);
        fill_surface(&mut desktop, 1, SURFACE, RED);
        compose(&mut desktop);
        for y in 0..36 {
            for x in 0..48 {
                assert_eq!(
                    pixel(&desktop, x, y),
                    if inside(x, y) { RED } else { BACKGROUND },
                    "({x}, {y})"
                );
            }
        }

        let update = rect(5, 4, 27, 19);
        let blue = BLUE.repeat(usize::from(update.right - update.left) * usize::from(update.bottom - update.top));
        desktop.apply_surface_pixels(1, SURFACE, &update, &blue);
        let damage = compose(&mut desktop);
        assert_eq!(damage, vec![rect(X + 5, Y + 4, X + 27, Y + 19)]);
        let updated = |x: u16, y: u16| {
            (X + update.left..X + update.right).contains(&x) && (Y + update.top..Y + update.bottom).contains(&y)
        };
        for y in 0..36 {
            for x in 0..48 {
                let expected = match (inside(x, y), updated(x, y)) {
                    (false, _) => BACKGROUND,
                    (true, true) => BLUE,
                    (true, false) => RED,
                };
                assert_eq!(pixel(&desktop, x, y), expected, "({x}, {y})");
            }
        }
    }

    fn mouse(flags: PointerFlags, x: u16, y: u16) -> FastPathInputEvent {
        FastPathInputEvent::MouseEvent(MousePdu {
            flags,
            number_of_wheel_rotation_units: 0,
            x_position: x,
            y_position: y,
        })
    }

    fn press_at(x: u16, y: u16) -> FastPathInputEvent {
        mouse(PointerFlags::LEFT_BUTTON | PointerFlags::DOWN, x, y)
    }

    fn release_at(x: u16, y: u16) -> FastPathInputEvent {
        mouse(PointerFlags::LEFT_BUTTON, x, y)
    }

    fn move_to(x: u16, y: u16) -> FastPathInputEvent {
        mouse(PointerFlags::MOVE, x, y)
    }

    fn move_size(window_id: u32, (is_start, move_size_type): (bool, MoveSizeType), x: i16, y: i16) -> LocalMoveSizePdu {
        LocalMoveSizePdu {
            window_id,
            is_start,
            move_size_type,
            x,
            y,
        }
    }

    /// A 12 by 4 desktop with a red 2 by 2 window at the top-left, its title bar taken at (1, 0) and
    /// the pointer taken to (6, 1), which draws the window at (5, 1).
    fn dragged() -> RailDesktop {
        let mut desktop = RailDesktop::new(12, 4);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        desktop.route_input(&[press_at(1, 0)]);
        desktop.local_move_size(&move_size(1, (true, MoveSizeType::Move), 1, 0));
        compose(&mut desktop);
        let routed = desktop.route_input(&[move_to(4, 1), move_to(6, 1)]);
        assert!(
            routed.events.is_empty(),
            "the server does not see the drag's pointer moves"
        );
        compose(&mut desktop);
        desktop
    }

    // oracle: spec MS-RDPERP §1.3.2.5 - the client moves the window itself and keeps the mouse events from the server.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_moved_on_the_client_follows_the_pointer_and_clears_where_it_was() {
        let desktop = dragged();

        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND);
        assert_eq!(pixel(&desktop, 5, 1), RED);
        assert_eq!(pixel(&desktop, 6, 2), RED);
        assert_eq!(pixel(&desktop, 7, 1), BACKGROUND);
    }

    // oracle: regression a quick drag left a strip of the window where it started: the Move/Size Start
    // reached the client after the pointer had moved on, and the window jumped to the pointer.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_that_catches_up_with_the_pointer_clears_where_it_was() {
        let mut desktop = RailDesktop::new(12, 4);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill_surface(&mut desktop, 1, (2, 2), RED);
        desktop.route_input(&[press_at(1, 0), move_to(4, 1), move_to(6, 1)]);
        compose(&mut desktop);

        desktop.local_move_size(&move_size(1, (true, MoveSizeType::Move), 1, 0));
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND, "where the window was is drawn again");
        assert_eq!(pixel(&desktop, 1, 1), BACKGROUND);
        assert_eq!(pixel(&desktop, 5, 1), RED);
        assert_eq!(pixel(&desktop, 6, 2), RED);
    }

    // oracle: mutant a moved window sampled where it is drawn rather than where the server still has it.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_drawn_from_the_desktop_image_is_moved_with_its_pixels() {
        let mut desktop = RailDesktop::new(8, 1);
        let sized = WindowState {
            window_offset: Some(WindowPoint { x: 1, y: 0 }),
            window_size: Some(WindowSize { width: 2, height: 1 }),
            show_state: Some(ShowState::Show),
            ..WindowState::default()
        };
        desktop.apply_orders(&[state(1, sized)]);
        let mut image = BACKGROUND.repeat(8);
        image[4..8].copy_from_slice(&RED);
        image[8..12].copy_from_slice(&BLUE);

        desktop.route_input(&[press_at(1, 0)]);
        desktop.local_move_size(&move_size(1, (true, MoveSizeType::Move), 0, 0));
        desktop.route_input(&[move_to(5, 0)]);
        desktop.compose(&image, 8);

        assert_eq!(
            pixel(&desktop, 5, 0),
            RED,
            "sampled where the server still has the window"
        );
        assert_eq!(pixel(&desktop, 6, 0), BLUE);
        assert_eq!(pixel(&desktop, 1, 0), BACKGROUND);
        assert_eq!(pixel(&desktop, 2, 0), BACKGROUND);
    }

    const GREEN: [u8; 4] = [0x00, 0xFF, 0x00, 0xFF];

    /// An 8 by 1 desktop drawn from the desktop image: window 1 across all of it, green, with
    /// `extended_style`; window 2 at 1 and 2, above it unless `under` puts window 1 above; window 2
    /// taken by its title bar at 1 and the pointer at 5, which draws it at 5 and 6. The image holds
    /// what the server shows: `old_place` at 1 and 2, the green window elsewhere.
    fn moved_over_a_window_from_the_image(extended_style: u32, under: bool, old_place: [[u8; 4]; 2]) -> RailDesktop {
        let mut desktop = RailDesktop::new(8, 1);
        let sized = |x: i32, width: u32| WindowState {
            window_offset: Some(WindowPoint { x, y: 0 }),
            window_size: Some(WindowSize { width, height: 1 }),
            show_state: Some(ShowState::Show),
            ..WindowState::default()
        };
        let styled = WindowState {
            style: Some(ironrdp_pdu::window::WindowStyle {
                style: 0,
                extended_style,
            }),
            ..sized(0, 8)
        };
        desktop.apply_orders(&[state(1, styled), state(2, sized(1, 2))]);
        if under {
            desktop.apply_orders(&[WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(
                MonitoredDesktop {
                    z_order: Some(vec![1, 2]),
                    ..MonitoredDesktop::default()
                },
            ))]);
        }
        let mut image = GREEN.repeat(8);
        image[4..8].copy_from_slice(&old_place[0]);
        image[8..12].copy_from_slice(&old_place[1]);

        desktop.route_input(&[press_at(1, 0)]);
        desktop.local_move_size(&move_size(2, (true, MoveSizeType::Move), 0, 0));
        desktop.route_input(&[move_to(5, 0)]);
        desktop.compose(&image, 8);
        desktop
    }

    // oracle: regression a window beneath a dragged one drew a stale copy of it where it started, from
    // the desktop image the server had not yet updated.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_beneath_a_moved_one_shows_no_stale_copy_where_it_was() {
        let desktop = moved_over_a_window_from_the_image(0, false, [RED, BLUE]);

        assert_eq!(
            [pixel(&desktop, 1, 0), pixel(&desktop, 2, 0)],
            [BACKGROUND, BACKGROUND],
            "the image there still holds the moved window"
        );
        assert_eq!([pixel(&desktop, 5, 0), pixel(&desktop, 6, 0)], [RED, BLUE]);
        assert_eq!([pixel(&desktop, 0, 0), pixel(&desktop, 7, 0)], [GREEN, GREEN]);
    }

    // oracle: regression a layered window above a dragged one drew the dragged window where it started
    // and hid it where it went, from the desktop image the server had not yet updated.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_layered_window_over_a_moved_one_draws_neither_where_it_was_nor_where_it_is() {
        let desktop = moved_over_a_window_from_the_image(WS_EX_LAYERED, true, [RED, BLUE]);

        assert_eq!(
            [pixel(&desktop, 1, 0), pixel(&desktop, 2, 0)],
            [BACKGROUND, BACKGROUND],
            "its image there blends in the moved window"
        );
        assert_eq!(
            [pixel(&desktop, 5, 0), pixel(&desktop, 6, 0)],
            [RED, BLUE],
            "its image there does not hold the moved window"
        );
        assert_eq!([pixel(&desktop, 0, 0), pixel(&desktop, 7, 0)], [GREEN, GREEN]);
    }

    // oracle: mutant every window above a moved one left out where the image and the move disagree.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn an_opaque_window_over_a_moved_one_still_draws_its_own_pixels() {
        let desktop = moved_over_a_window_from_the_image(0, true, [GREEN, GREEN]);

        assert_eq!(
            [pixel(&desktop, 1, 0), pixel(&desktop, 5, 0)],
            [GREEN, GREEN],
            "the image holds the top window's own pixels over the moved one's old place, and it covers the new"
        );
    }

    // oracle: spec MS-RDPERP §1.3.2.5 - the client reports the new rectangle (Client Window Move PDU, §2.2.2.7.4) and forwards the button-up.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn the_release_reports_the_window_s_place_and_the_server_s_order_takes_over() {
        let mut desktop = dragged();

        let routed = desktop.route_input(&[release_at(6, 1)]);
        assert_eq!(
            routed.window_move.map(|window_move| window_move.rectangle),
            Some(Rectangle {
                left: 5,
                top: 1,
                right: 7,
                bottom: 3
            })
        );
        assert_eq!(routed.events, vec![release_at(6, 1)]);
        compose(&mut desktop);
        assert_eq!(
            pixel(&desktop, 5, 1),
            RED,
            "kept where it was let go until the server places it"
        );

        desktop.apply_orders(&[placed_at(1, 5, 1)]);
        compose(&mut desktop);
        assert_eq!(pixel(&desktop, 5, 1), RED);
        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND);
        assert_eq!(
            desktop.route_input(&[move_to(0, 0)]).events.len(),
            1,
            "the pointer reaches the server again"
        );
    }

    // oracle: spec MS-RDPERP §2.2.2.7.3 - the Move/Size End PDU carries the window's final position.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn an_end_naming_where_the_move_left_the_window_keeps_it_there() {
        let mut desktop = dragged();
        desktop.route_input(&[release_at(6, 1)]);

        desktop.local_move_size(&move_size(1, (false, MoveSizeType::Move), 5, 1));
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 5, 1), RED);
        assert_eq!(pixel(&desktop, 0, 0), BACKGROUND);
    }

    // oracle: mutant an End during the drag leaving the window where the client drew it.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn an_end_during_the_drag_puts_the_window_back_where_the_server_has_it() {
        // As after Escape, which the server takes.
        let mut desktop = dragged();

        desktop.local_move_size(&move_size(1, (false, MoveSizeType::Move), 0, 0));
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), RED);
        assert_eq!(pixel(&desktop, 5, 1), BACKGROUND);
        assert_eq!(desktop.route_input(&[move_to(8, 2)]).events.len(), 1);
    }

    // oracle: spec MS-RDPERP §2.2.2.7.3 - the Move/Size End PDU carries the window's final position.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn an_end_naming_another_place_leaves_the_window_to_the_server_s_orders() {
        let mut desktop = dragged();
        desktop.route_input(&[release_at(6, 1)]);

        desktop.local_move_size(&move_size(1, (false, MoveSizeType::Move), 4, 1));
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), RED, "where the last order put it");
        assert_eq!(pixel(&desktop, 5, 1), BACKGROUND);
    }

    // oracle: spec MS-RDPERP §1.3.2.5 - a resize ends with a Client Window Move PDU naming the new rectangle.
    // oracle: mutant the outline left drawn after the End, or drawn over the wrong pixels.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_resize_draws_the_new_outline_over_the_window_until_it_ends() {
        let mut desktop = RailDesktop::new(12, 12);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill_surface(&mut desktop, 1, (4, 4), RED);
        desktop.route_input(&[press_at(4, 4)]);
        desktop.local_move_size(&move_size(1, (true, MoveSizeType::BottomRight), 4, 4));

        desktop.route_input(&[move_to(8, 8)]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 0, 0), OUTLINE);
        assert_eq!(pixel(&desktop, 7, 7), OUTLINE);
        assert_eq!(pixel(&desktop, 7, 3), OUTLINE);
        assert_eq!(pixel(&desktop, 2, 2), RED, "the window stays as the server drew it");
        assert_eq!(pixel(&desktop, 4, 4), BACKGROUND);
        assert_eq!(pixel(&desktop, 9, 9), BACKGROUND);

        let routed = desktop.route_input(&[release_at(8, 8)]);
        assert_eq!(
            routed.window_move.map(|window_move| window_move.rectangle),
            Some(Rectangle {
                left: 0,
                top: 0,
                right: 8,
                bottom: 8
            })
        );
        desktop.local_move_size(&move_size(1, (false, MoveSizeType::BottomRight), 0, 0));
        compose(&mut desktop);
        assert_eq!(pixel(&desktop, 7, 7), BACKGROUND);
        assert_eq!(pixel(&desktop, 0, 0), RED);
    }

    // oracle: mutant an outline that leaves its earlier sides drawn.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_resize_outline_shrinks_without_leaving_its_old_sides_behind() {
        let mut desktop = RailDesktop::new(12, 12);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill_surface(&mut desktop, 1, (4, 4), RED);
        desktop.route_input(&[press_at(4, 4)]);
        desktop.local_move_size(&move_size(1, (true, MoveSizeType::BottomRight), 4, 4));
        desktop.route_input(&[move_to(10, 10)]);
        compose(&mut desktop);
        assert_eq!(pixel(&desktop, 9, 9), OUTLINE);

        desktop.route_input(&[move_to(6, 6)]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 9, 9), BACKGROUND);
        assert_eq!(pixel(&desktop, 5, 5), OUTLINE);
    }

    // oracle: mutant a local move started for a window the client does not show.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_not_shown_is_moved_by_the_server() {
        let mut desktop = RailDesktop::new(8, 8);
        let minimized = WindowState {
            window_offset: Some(WindowPoint { x: 0, y: 0 }),
            show_state: Some(ShowState::Minimized),
            ..WindowState::default()
        };
        desktop.apply_orders(&[state(1, minimized)]);
        desktop.route_input(&[press_at(1, 0)]);

        desktop.local_move_size(&move_size(1, (true, MoveSizeType::Move), 1, 0));
        desktop.local_move_size(&move_size(9, (true, MoveSizeType::Move), 1, 0));

        assert_eq!(desktop.route_input(&[move_to(5, 5)]).events.len(), 1);
    }

    // oracle: mutant a move that outlives its window and keeps the pointer from the server.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_deleted_window_ends_its_move() {
        let mut desktop = dragged();

        desktop.apply_orders(&[WindowingOrder::Window(WindowOrder {
            window_id: 1,
            is_new: false,
            body: WindowOrderBody::Deleted,
        })]);
        compose(&mut desktop);

        assert_eq!(pixel(&desktop, 5, 1), BACKGROUND);
        assert_eq!(desktop.route_input(&[move_to(8, 2)]).events.len(), 1);
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 - the resize margins extend the window geometry and are not included in it.
    // oracle: reference FreeRDP/FreeRDP@58f2d5aa5e63:client/X11/xf_rail.c reports the window grown by its resize margins.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_resize_reports_the_window_with_its_resize_margins() {
        let mut desktop = RailDesktop::new(12, 12);
        let sized = WindowState {
            window_offset: Some(WindowPoint { x: 2, y: 2 }),
            window_size: Some(WindowSize { width: 4, height: 4 }),
            show_state: Some(ShowState::Show),
            resize_margin_x: Some(ironrdp_pdu::window::ResizeMargins { start: 1, end: 1 }),
            resize_margin_y: Some(ironrdp_pdu::window::ResizeMargins { start: 0, end: 1 }),
            ..WindowState::default()
        };
        desktop.apply_orders(&[state(1, sized)]);
        fill_surface(&mut desktop, 1, (4, 4), RED);
        desktop.route_input(&[press_at(6, 6)]);
        desktop.local_move_size(&move_size(1, (true, MoveSizeType::BottomRight), 6, 6));

        desktop.route_input(&[move_to(8, 9)]);
        let routed = desktop.route_input(&[release_at(8, 9)]);

        assert_eq!(
            routed.window_move.map(|window_move| window_move.rectangle),
            Some(Rectangle {
                left: 1,
                top: 2,
                right: 9,
                bottom: 10
            })
        );
    }
}
