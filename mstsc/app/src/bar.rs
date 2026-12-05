//! The connection bar, a small window at the top of the screen while a session is full screen.
//!
//! The remote desktop is a native child window that covers the application window, so the bar is a window of its own above it.

use core::cell::{Cell, RefCell};
use core::time::Duration;
use std::rc::Rc;
use std::time::Instant;

use rustolonia::{
    AppScope, Border, Button, Canvas, Color, ControlKeyDownEventArgs, El, FontWeight, HorizontalAlignment, Key,
    KeyModifiers, NavigationMethod, NodeRef, PixelPoint, ReactiveScope, Show, Signal, Style, TextAlignment, TextBlock,
    VerticalAlignment, Viewbox, Window, WindowDecorations,
};
use windows::Win32::Foundation::{HWND, RECT};

use crate::art::{BarGlyph, bar_glyph, quality_glyph};
use crate::events::NetworkStatus;
use crate::ui::Shell;
use crate::{dialogs, store, win};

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

#[derive(Clone, Copy)]
struct Layout {
    width: f64,
    height: f64,
    button: f64,
    font: f64,
    inset: f64,
    icon: f64,
    text_inset: f64,
    border: f64,
}

impl Layout {
    fn new(width: i32, scale: f64, border: i32) -> Self {
        let metrics = Metrics::at(scale);
        Self {
            width: f64::from(width) / scale,
            height: f64::from(metrics.height) / scale,
            button: f64::from(metrics.height * 3 / 2) / scale,
            font: f64::from(metrics.font) / scale,
            inset: f64::from(END_PANEL) / scale,
            icon: f64::from(metrics.height / 2) / scale,
            text_inset: f64::from(metrics.text_inset) / scale,
            border: f64::from(border) / scale,
        }
    }

    fn window_height(self) -> f64 {
        self.height + self.border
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
            return if now.saturating_duration_since(self.last_active.get()) >= self.linger.get() {
                Step::Conceal
            } else {
                Step::Stay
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
                if now.saturating_duration_since(since) >= DWELL {
                    Step::Reveal
                } else {
                    Step::Stay
                }
            }
            _ => {
                self.resting.set(Some((pointer, now)));
                Step::Stay
            }
        }
    }
}

struct Navigation {
    buttons: [NodeRef<Button>; 5],
    current: Rc<Cell<usize>>,
    keyboard: Rc<Cell<bool>>,
}

struct ContentScope(ReactiveScope);

impl Drop for ContentScope {
    fn drop(&mut self) {
        self.0.dispose();
    }
}

pub(crate) struct Bar {
    window: Window,
    content_scope: RefCell<ContentScope>,
    handle: HWND,
    pinned: Signal<bool>,
    focused: Signal<bool>,
    layout: Signal<Layout>,
    scale: Cell<f64>,
    border: i32,
    navigation: Navigation,
    drag: Cell<Option<Drag>>,
    controls: bool,
    network: Signal<Option<NetworkStatus>>,
    colors: Cell<win::BarColors>,
    theme_checked: Cell<Instant>,
    address: String,
    autohide: Autohide,
}

impl Bar {
    /// Builds the bar for `address`, centred at the top of the session's monitor, without showing it.
    pub(crate) fn create(
        shell: &Rc<Shell>,
        address: &str,
        scale: f64,
        monitor: RECT,
        pinned: bool,
        controls: bool,
    ) -> rustolonia::Result<Self> {
        let pinned = shell.scope.signal(pinned && controls);
        let focused = shell.scope.signal(false);
        let saved = read_geometry().unwrap_or_else(|error| {
            dialogs::message(
                shell,
                &format!("The saved connection bar position could not be read: {error}"),
            );
            None
        });
        let border =
            i32::from(win::legacy_bar_border().map_err(|error| rustolonia::Error::InvalidValue(error.message()))?);
        let (position, mut size) = restored_placement(monitor, scale, saved);
        size.1 += border;
        let dimensions = Layout::new(size.0, scale, border);
        let layout = shell.scope.signal(dimensions);
        let buttons = core::array::from_fn(|_| shell.scope.node_ref::<Button>());
        let current = Rc::new(Cell::new(0usize));
        let keyboard = Rc::new(Cell::new(false));
        let colors = win::bar_colors().map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        let keys = Rc::clone(shell);
        let key_current = Rc::clone(&current);
        let key_mode = Rc::clone(&keyboard);
        let navigation = Navigation {
            buttons,
            current,
            keyboard,
        };
        let content_scope = ContentScope(ReactiveScope::new());
        let canvas = content_scope.0.run(|| {
            content(shell, address, pinned, layout, &navigation, controls, colors)
                .styles(styles(colors))
                .build(&shell.scope)
        })?;
        let window = Window::el()
            .title(String::from("Connection bar"))
            .background(Color::from_argb_u32(colors.background))
            .can_resize(false)
            .can_minimize(false)
            .can_maximize(false)
            .show_in_taskbar(false)
            .show_activated(false)
            .window_decorations(WindowDecorations::None)
            // Apply the frameless style before sizing, and replace the system's minimum track height.
            .min_height(dimensions.window_height())
            .max_height(dimensions.window_height())
            .width(dimensions.width)
            .height(dimensions.window_height())
            .on_got_focus(move |_| focused.set(true))
            .on_lost_focus(move |_| focused.set(false))
            .on_key_down(move |args: &mut ControlKeyDownEventArgs| -> rustolonia::Result<()> {
                match args.key {
                    Key::Cancel | Key::Pause
                        if args.key_modifiers.contains(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        args.handled = true;
                        keys.leave_full_screen();
                    }
                    Key::Tab => {
                        args.handled = true;
                        key_mode.set(true);
                        let backward = args.key_modifiers.contains(KeyModifiers::SHIFT);
                        let start = key_current.get();
                        let count = buttons.len();
                        for offset in 1..=count {
                            let index = if backward {
                                (start + count - offset) % count
                            } else {
                                (start + offset) % count
                            };
                            if let Some(button) = buttons[index].get()
                                && button.is_visible()?
                                && button.is_enabled()?
                            {
                                Self::focus_button(buttons[index])?;
                                break;
                            }
                        }
                    }
                    Key::Escape => {
                        args.handled = true;
                        key_mode.set(false);
                        keys.focus_session();
                    }
                    _ => {}
                }
                Ok(())
            })
            .with_op(move |_, window| window.set_content(&canvas))
            .build(&shell.scope)?;
        window.set_position(PixelPoint::from(position))?;
        let handle = shell.scope.platform_handle(&window).and_then(|handle| {
            win::hwnd_from(handle).ok_or_else(|| rustolonia::Error::InvalidValue("connection bar has no HWND".into()))
        })?;
        win::install_bar(handle, crate::ui::bar_native)
            .map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        let owner = shell
            .window_handle()
            .ok_or_else(|| rustolonia::Error::InvalidValue("bar owner has no HWND".into()))?;
        win::shadow_bar(handle, owner, colors.high_contrast)
            .map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        Ok(Self {
            window,
            content_scope: RefCell::new(content_scope),
            handle,
            pinned,
            focused,
            layout,
            scale: Cell::new(scale),
            border,
            navigation,
            drag: Cell::new(None),
            controls,
            network: shell.network,
            colors: Cell::new(colors),
            theme_checked: Cell::new(Instant::now()),
            address: address.to_owned(),
            autohide: Autohide::new(monitor, position, size, win::rest_slop(), Instant::now()),
        })
    }

    pub(crate) fn place(&self, monitor: RECT, scale: f64) -> rustolonia::Result<()> {
        if monitor == self.autohide.monitor.get() && (scale - self.scale.get()).abs() < f64::EPSILON {
            return Ok(());
        }
        self.drag.set(None);
        win::release_mouse(self.handle).map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        let saved = Some((self.autohide.position.get().0, self.autohide.size.get().0));
        let (position, mut size) = restored_placement(monitor, scale, saved);
        size.1 += self.border;
        let layout = Layout::new(size.0, scale, self.border);
        self.window.set_min_height(layout.window_height())?;
        self.window.set_max_height(layout.window_height())?;
        self.window.set_width(layout.width)?;
        self.window.set_height(layout.window_height())?;
        self.window.set_position(PixelPoint::from(position))?;
        win::size_bar(self.handle, size).map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        self.layout.set(layout);
        self.scale.set(scale);
        self.autohide.relocated(monitor, position, size, Instant::now());
        Ok(())
    }

    /// Shows the bar above the other windows without taking the keyboard focus from the session.
    pub(crate) fn reveal(&self, scope: &AppScope, owner: &Window) -> rustolonia::Result<()> {
        self.window.show_with_window(owner)?;
        win::size_bar(self.handle, self.autohide.size.get())
            .map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        if self.border == 0 {
            win::round_bar(self.handle).map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        }
        let owner = scope.platform_handle(owner).and_then(|handle| {
            win::hwnd_from(handle).ok_or_else(|| rustolonia::Error::InvalidValue("bar owner has no HWND".into()))
        })?;
        win::shadow_bar(self.handle, owner, self.colors.get().high_contrast)
            .map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        scope.set_topmost(&self.window, true)?;
        self.autohide.shown(Instant::now());
        Ok(())
    }

    pub(crate) fn conceal(&self) -> rustolonia::Result<()> {
        self.drag.set(None);
        win::release_mouse(self.handle).map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        if self.autohide.visible.get() {
            self.window.hide()?;
        }
        self.autohide.hidden();
        Ok(())
    }

    pub(crate) fn close(self) -> rustolonia::Result<()> {
        let released =
            win::release_mouse(self.handle).map_err(|error| rustolonia::Error::InvalidValue(error.message()));
        let closed = self.window.close();
        released.and(closed)
    }

    pub(crate) fn refresh_colors(&self, shell: &Rc<Shell>) -> rustolonia::Result<()> {
        let now = Instant::now();
        if now.duration_since(self.theme_checked.get()) < Duration::from_secs(1) || self.drag.get().is_some() {
            return Ok(());
        }
        self.theme_checked.set(now);
        let colors = win::bar_colors().map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        let owner = shell
            .window_handle()
            .ok_or_else(|| rustolonia::Error::InvalidValue("bar owner has no HWND".into()))?;
        win::shadow_bar(self.handle, owner, colors.high_contrast)
            .map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        if colors == self.colors.get() {
            return Ok(());
        }
        let focused = self.focused.get_untracked();
        let selected = self.navigation.current.get();
        let next_scope = ContentScope(ReactiveScope::new());
        let canvas = next_scope.0.run(|| {
            content(
                shell,
                &self.address,
                self.pinned,
                self.layout,
                &self.navigation,
                self.controls,
                colors,
            )
            .styles(styles(colors))
            .build(&shell.scope)
        })?;
        self.window.set_background(Color::from_argb_u32(colors.background))?;
        self.window.set_content(&canvas)?;
        self.content_scope.replace(next_scope);
        self.colors.set(colors);
        if focused {
            Self::focus_button(self.navigation.buttons[selected])?;
        }
        Ok(())
    }

    pub(crate) fn focus(&self) -> rustolonia::Result<()> {
        self.navigation.keyboard.set(true);
        win::focus_bar(self.handle).map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        Self::focus_button(self.navigation.buttons[if self.controls { 0 } else { 2 }])
    }

    /// Decides from the pointer position, in physical screen pixels, whether to show or hide the bar.
    pub(crate) fn step(&self, pointer: (i32, i32), active: bool, modal: bool) -> Step {
        if !self.controls && !self.autohide.visible.get() {
            return Step::Stay;
        }
        self.autohide.step(
            pointer,
            active,
            modal || self.pinned.get_untracked() || self.focused.get_untracked() || self.drag.get().is_some(),
            Instant::now(),
        )
    }

    pub(crate) fn input(&self, input: win::BarInput) -> Result<Action, String> {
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
                self.navigation.keyboard.set(false);
                Ok(Action::FocusOwner)
            }
            win::BarInput::Pressed(point) => {
                self.navigation.keyboard.set(false);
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
                let layout = Layout::new(width, self.scale.get(), self.border);
                self.layout.set(layout);
                self.window.set_width(layout.width).map_err(|error| error.to_string())?;
                self.window
                    .set_position(PixelPoint::from(position))
                    .map_err(|error| error.to_string())?;
                win::size_bar(self.handle, size).map_err(|error| error.message())?;
                self.autohide.relocated(monitor, position, size, Instant::now());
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
        } else if self.network.get_untracked().is_some() {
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

    fn focus_button(node: NodeRef<Button>) -> rustolonia::Result<()> {
        let button = node
            .get()
            .ok_or_else(|| rustolonia::Error::InvalidValue("connection bar button is not ready".into()))?;
        if button.focus_with_navigation_method_and_key_modifiers(NavigationMethod::Tab, KeyModifiers::NONE)? {
            Ok(())
        } else {
            Err(rustolonia::Error::InvalidValue(
                "connection bar button refused keyboard focus".into(),
            ))
        }
    }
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

/// A keyboard-focusable face of the bar; the caller adds the glyph.
fn button(scope: &AppScope, layout: Signal<Layout>, index: u32, action: impl Fn() + 'static) -> El<Button> {
    Button::el()
        .class("bar")
        .width(scope.memo(move || layout.get().button))
        .height(scope.memo(move || layout.get().height))
        .canvas_left(scope.memo(move || {
            let layout = layout.get();
            if index == 0 {
                layout.inset
            } else {
                layout.width - layout.inset - f64::from(4 - index) * layout.button
            }
        }))
        .canvas_top(0.0)
        .on_click(move |_| action())
}

fn glyph_button(
    scope: &AppScope,
    layout: Signal<Layout>,
    index: u32,
    glyph: BarGlyph,
    tip: &str,
    action: impl Fn() + 'static,
) -> El<Button> {
    // ContentControlAutomationPeer uses the first content TextBlock as the button's accessible name.
    button(scope, layout, index, action)
        .tool_tip_tip(tip.to_owned())
        .rsx_child(
            Viewbox::el()
                .width(scope.memo(move || layout.get().icon))
                .height(scope.memo(move || layout.get().icon))
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .child(bar_glyph(glyph).child(TextBlock::el().text(tip.to_owned()).is_visible(false))),
        )
}

fn content(
    shell: &Rc<Shell>,
    address: &str,
    pinned: Signal<bool>,
    layout: Signal<Layout>,
    navigation: &Navigation,
    controls: bool,
    colors: win::BarColors,
) -> El<Canvas> {
    let scope = &shell.scope;
    let buttons = navigation.buttons;
    let current = Rc::clone(&navigation.current);
    let keyboard = Rc::clone(&navigation.keyboard);
    let ink = Color::from_argb_u32(colors.foreground);
    let on = |action: fn(&Rc<Shell>)| {
        let shell = Rc::clone(shell);
        move || action(&shell)
    };
    let pin_shell = Rc::clone(shell);
    let pin_tip = shell.scope.memo(move || {
        String::from(if pinned.get() {
            "Click to let the connection bar hide"
        } else {
            "Click to keep the connection bar down"
        })
    });
    let pin = button(scope, layout, 0, move || {
        let value = !pinned.get_untracked();
        pinned.set(value);
        if let Err(error) = store::set_preference_flag(PIN_BAR, value) {
            dialogs::message(&pin_shell, &format!("The pin setting could not be saved: {error}"));
        }
        if !keyboard.get() {
            pin_shell.focus_session();
        }
    })
    .name(String::from("PinConnectionBar"))
    .is_visible(controls)
    .tool_tip_tip(pin_tip)
    .rsx_child(
        Viewbox::el()
            .width(scope.memo(move || layout.get().icon))
            .height(scope.memo(move || layout.get().icon))
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .rsx_child(Show::when_else(
                pinned,
                move || {
                    bar_glyph(BarGlyph::Unpin)
                        .child(TextBlock::el().text("Pin connection bar (pinned)").is_visible(false))
                },
                move || {
                    bar_glyph(BarGlyph::Pin)
                        .child(TextBlock::el().text("Pin connection bar (unpinned)").is_visible(false))
                },
            )),
    );
    let focus = |button: El<Button>, index: usize| {
        let current = Rc::clone(&current);
        button
            .node_ref(buttons[index])
            .on_got_focus(move |_| current.set(index))
    };
    let network = shell.network;
    let quality = scope.memo(move || network.get().map_or(0, |status| status.quality));
    let quality_tip = scope.memo(move || {
        network.get().map_or_else(
            || String::from("Connection quality: not reported"),
            |status| format!("Connection quality: {}", status.quality_text()),
        )
    });
    let quality_button = button(scope, layout, 0, on(Shell::show_connection_info))
        .name(String::from("ConnectionQuality"))
        .canvas_left(scope.memo(move || {
            let layout = layout.get();
            layout.inset + layout.button
        }))
        .is_visible(scope.memo(move || controls && network.get().is_some()))
        .tool_tip_tip(quality_tip)
        .rsx_child(
            Viewbox::el()
                .width(scope.memo(move || layout.get().icon))
                .height(scope.memo(move || layout.get().icon))
                .child(quality_glyph(scope, quality).child(TextBlock::el().text(quality_tip).is_visible(false))),
        );
    Canvas::el()
        .width(scope.memo(move || layout.get().width))
        .height(scope.memo(move || layout.get().window_height()))
        .background(Color::from_argb_u32(colors.background))
        .child(
            Border::el()
                .width(scope.memo(move || layout.get().width))
                .height(scope.memo(move || layout.get().window_height()))
                .border_brush(Color::from_argb_u32(colors.border))
                .border_thickness(scope.memo(move || {
                    let border = layout.get().border;
                    rustolonia::Thickness::new(border, 0.0, border, border)
                })),
        )
        .child(focus(pin, 0))
        .child(focus(quality_button, 1))
        .child(
            Border::el()
                .width(scope.memo(move || {
                    let layout = layout.get();
                    (layout.width - 2.0 * (layout.inset + 3.0 * layout.button + layout.text_inset)).max(0.0)
                }))
                .height(scope.memo(move || layout.get().height))
                .canvas_left(scope.memo(move || {
                    let layout = layout.get();
                    layout.inset + 3.0 * layout.button + layout.text_inset
                }))
                .child(
                    TextBlock::el()
                        .text(crate::profile::split_server_address(address).0)
                        .font_family(String::from("Segoe UI"))
                        // Native GDI resolves Segoe UI weight 500 to the regular face.
                        .font_weight(FontWeight::Normal)
                        .font_size(scope.memo(move || layout.get().font))
                        .foreground(ink)
                        .text_alignment(TextAlignment::Center)
                        .text_trimming(String::from("CharacterEllipsis"))
                        .vertical_alignment(VerticalAlignment::Center),
                ),
        )
        .child(focus(
            glyph_button(scope, layout, 1, BarGlyph::Minimize, "Minimize", on(Shell::minimize))
                .name(String::from("MinimizeSession")),
            2,
        ))
        .child(focus(
            glyph_button(
                scope,
                layout,
                2,
                BarGlyph::Restore,
                "Restore",
                on(Shell::leave_full_screen),
            )
            .name(String::from("RestoreSession")),
            3,
        ))
        .child(focus(
            glyph_button(
                scope,
                layout,
                3,
                BarGlyph::Close,
                "Close",
                on(Shell::confirm_disconnect),
            )
            .class("close")
            .name(String::from("CloseSession")),
            4,
        ))
}

fn styles(colors: win::BarColors) -> [Style; 6] {
    [
        Style::select("Button.bar")
            .min_width(0.0)
            .min_height(0.0)
            .padding(0.0)
            .border_thickness(0.0)
            .corner_radius(0.0)
            .background(Color::from_argb_u32(colors.background))
            .foreground(Color::from_argb_u32(colors.foreground))
            .border_brush(Color::from_argb_u32(colors.foreground)),
        Style::select("Button.bar:pointerover")
            .background(Color::from_argb_u32(colors.hover))
            .foreground(Color::from_argb_u32(colors.hover_foreground)),
        Style::select("Button.bar:pressed")
            .background(Color::from_argb_u32(colors.pressed))
            .foreground(Color::from_argb_u32(colors.pressed_foreground)),
        Style::select("Button.bar:focus-visible").border_thickness(1.0),
        Style::select("Button.bar.close:pointerover")
            .background(Color::from_argb_u32(colors.close))
            .foreground(Color::from_argb_u32(colors.close_foreground)),
        Style::select("Button.bar.close:pressed")
            .background(Color::from_argb_u32(colors.close))
            .foreground(Color::from_argb_u32(colors.close_pressed_foreground)),
    ]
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
