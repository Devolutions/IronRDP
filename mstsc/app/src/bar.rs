//! The connection bar, a small window at the top of the screen while a session is full screen.
//!
//! The remote desktop is a native child window that covers the application window, so the bar is a window of its own above it.

use core::cell::Cell;
use core::time::Duration;
use std::rc::Rc;
use std::time::Instant;

use rustolonia::{
    AppScope, Border, Button, Canvas, El, HorizontalAlignment, PixelPoint, Show, Signal, Style, TextAlignment,
    TextBlock, VerticalAlignment, Window, WindowDecorations, color,
};
use windows::Win32::Foundation::RECT;

use crate::art::{BarGlyph, bar_glyph};
use crate::dialogs;
use crate::store;
use crate::ui::Shell;
use crate::win;

const WIDTH: f64 = 360.0;
const HEIGHT: f64 = 28.0;
const BUTTON: f64 = 28.0;

/// The preference that records whether the bar stays down.
pub(crate) const PIN_BAR: &str = "PinConnectionBar";

/// How long an unpinned bar stays after the pointer leaves it.
const LINGER: Duration = Duration::from_secs(3);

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
    /// The origin and size of the bar on its monitor, in physical screen pixels.
    position: Cell<(i32, i32)>,
    size: Cell<(i32, i32)>,
    /// How far the pointer may drift while it rests on the edge.
    slop: (i32, i32),
    visible: Cell<bool>,
    last_active: Cell<Instant>,
    /// Where and since when the pointer has rested on the top edge.
    resting: Cell<Option<((i32, i32), Instant)>>,
}

impl Autohide {
    fn new(position: (i32, i32), size: (i32, i32), slop: (i32, i32), now: Instant) -> Self {
        Self {
            position: Cell::new(position),
            size: Cell::new(size),
            slop,
            visible: Cell::new(false),
            last_active: Cell::new(now),
            resting: Cell::new(None),
        }
    }

    fn shown(&self, now: Instant) {
        self.visible.set(true);
        self.last_active.set(now);
        self.resting.set(None);
    }

    fn hidden(&self) {
        self.visible.set(false);
        self.resting.set(None);
    }

    fn relocated(&self, position: (i32, i32), size: (i32, i32), now: Instant) {
        self.position.set(position);
        self.size.set(size);
        self.resting.set(None);
        self.last_active.set(now);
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
                return Step::Stay;
            }
            return if now.saturating_duration_since(self.last_active.get()) >= LINGER {
                Step::Conceal
            } else {
                Step::Stay
            };
        }
        if pinned {
            return Step::Reveal;
        }
        if !(across && (top..=top + 1).contains(&pointer.1)) {
            self.resting.set(None);
            return Step::Stay;
        }
        match self.resting.get() {
            Some((at, since)) if (pointer.0 - at.0).abs() <= self.slop.0 && (pointer.1 - at.1).abs() <= self.slop.1 => {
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

pub(crate) struct Bar {
    window: Window,
    pinned: Signal<bool>,
    focused: Signal<bool>,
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
    ) -> rustolonia::Result<Self> {
        let pinned = shell.scope.signal(pinned);
        let focused = shell.scope.signal(false);
        let window = Window::el()
            .title(String::from("Connection bar"))
            .width(WIDTH)
            .height(HEIGHT)
            .can_resize(false)
            .can_minimize(false)
            .can_maximize(false)
            .show_in_taskbar(false)
            .show_activated(false)
            .window_decorations(WindowDecorations::None)
            .on_got_focus(move |_| focused.set(true))
            .on_lost_focus(move |_| focused.set(false))
            .styles([
                Style::select("Button.bar")
                    .min_width(0.0)
                    .min_height(0.0)
                    .padding(0.0)
                    .border_thickness(0.0)
                    .corner_radius(0.0)
                    .background(color!("#242424")),
                Style::select("Button.bar:pointerover").background(color!("#414141")),
                Style::select("Button.bar:pressed").background(color!("#515151")),
                Style::select("Button.bar:focus-visible")
                    .border_thickness(1.0)
                    .border_brush(color!("#FFFFFF")),
                Style::select("Button.bar.close:pointerover").background(color!("#C42B1C")),
            ])
            .rsx_child(content(shell, address, pinned))
            .build(&shell.scope)?;
        let (position, size) = placement(monitor, scale);
        window.set_position(PixelPoint::from(position))?;
        Ok(Self {
            window,
            pinned,
            focused,
            autohide: Autohide::new(position, size, win::rest_slop(), Instant::now()),
        })
    }

    pub(crate) fn place(&self, monitor: RECT, scale: f64) -> rustolonia::Result<()> {
        let (position, size) = placement(monitor, scale);
        if position != self.autohide.position.get() || size != self.autohide.size.get() {
            self.window.set_position(PixelPoint::from(position))?;
            self.autohide.relocated(position, size, Instant::now());
        }
        Ok(())
    }

    /// Shows the bar above the other windows without taking the keyboard focus from the session.
    pub(crate) fn reveal(&self, scope: &AppScope, owner: &Window) -> rustolonia::Result<()> {
        self.window.show_with_window(owner)?;
        scope.set_topmost(&self.window, true)?;
        self.autohide.shown(Instant::now());
        Ok(())
    }

    pub(crate) fn conceal(&self) -> rustolonia::Result<()> {
        if self.autohide.visible.get() {
            self.window.hide()?;
        }
        self.autohide.hidden();
        Ok(())
    }

    pub(crate) fn close(self) -> rustolonia::Result<()> {
        self.window.close()
    }

    /// Decides from the pointer position, in physical screen pixels, whether to show or hide the bar.
    pub(crate) fn step(&self, pointer: (i32, i32), active: bool) -> Step {
        self.autohide.step(
            pointer,
            active,
            self.pinned.get_untracked() || self.focused.get_untracked(),
            Instant::now(),
        )
    }
}

fn placement(monitor: RECT, scale: f64) -> ((i32, i32), (i32, i32)) {
    let size = (physical(WIDTH, scale), physical(HEIGHT, scale));
    let left = monitor.left + (monitor.right - monitor.left - size.0) / 2;
    ((left, monitor.top), size)
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "the value is clamped to a range that fits an i32"
)]
fn physical(size: f64, scale: f64) -> i32 {
    (size * scale).round().clamp(0.0, f64::from(i32::MAX)) as i32
}

/// A keyboard-focusable face of the bar; the caller adds the glyph.
fn button(x: f64, action: impl Fn() + 'static) -> El<Button> {
    Button::el()
        .class("bar")
        .width(BUTTON)
        .height(HEIGHT)
        .canvas_left(x)
        .canvas_top(0.0)
        .on_click(move |_| action())
}

fn glyph_button(x: f64, glyph: BarGlyph, tip: &str, action: impl Fn() + 'static) -> El<Button> {
    button(x, action).tool_tip_tip(tip.to_owned()).rsx_child(
        bar_glyph(glyph, color!("#FFFFFF"))
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center),
    )
}

fn content(shell: &Rc<Shell>, address: &str, pinned: Signal<bool>) -> El<Canvas> {
    let ink = color!("#FFFFFF");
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
    let pin = button(0.0, move || {
        let value = !pinned.get_untracked();
        pinned.set(value);
        if let Err(error) = store::set_preference_flag(PIN_BAR, value) {
            dialogs::message(&pin_shell, &format!("The pin setting could not be saved: {error}"));
        }
        pin_shell.focus_session();
    })
    .tool_tip_tip(pin_tip)
    .rsx_child(
        Show::when_else(
            pinned,
            move || bar_glyph(BarGlyph::Unpin, ink),
            move || bar_glyph(BarGlyph::Pin, ink),
        )
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center),
    );
    let right = WIDTH - 4.0 * BUTTON;
    Canvas::el()
        .width(WIDTH)
        .height(HEIGHT)
        .background(color!("#242424"))
        .child(pin)
        .child(
            Border::el()
                .width(right - BUTTON)
                .height(HEIGHT)
                .canvas_left(BUTTON)
                .child(
                    TextBlock::el()
                        .text(address.to_owned())
                        .font_size(12.0)
                        .foreground(color!("#FFFFFF"))
                        .text_alignment(TextAlignment::Center)
                        .text_trimming(String::from("CharacterEllipsis"))
                        .vertical_alignment(VerticalAlignment::Center),
                ),
        )
        .child(glyph_button(
            right,
            BarGlyph::Info,
            "Connection information",
            on(Shell::show_connection_info),
        ))
        .child(glyph_button(
            right + BUTTON,
            BarGlyph::Minimize,
            "Minimize",
            on(Shell::minimize),
        ))
        .child(glyph_button(
            right + 2.0 * BUTTON,
            BarGlyph::Restore,
            "Restore",
            on(Shell::leave_full_screen),
        ))
        .child(
            glyph_button(
                right + 3.0 * BUTTON,
                BarGlyph::Close,
                "Close",
                on(Shell::confirm_disconnect),
            )
            .class("close"),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDGE: (i32, i32) = (960, 0);

    fn hidden_bar(start: Instant) -> Autohide {
        Autohide::new((800, 0), (320, 30), (2, 2), start)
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
    fn the_edge_outside_the_bar_does_not_drop_it() {
        let start = Instant::now();
        let bar = hidden_bar(start);
        assert_eq!(bar.step((100, 0), true, false, start), Step::Stay);
        assert_eq!(bar.step((100, 0), true, false, after(start, 1000)), Step::Stay);
    }

    #[test]
    fn a_shown_bar_waits_for_the_pointer_to_leave_and_the_delay_to_pass() {
        let start = Instant::now();
        let bar = shown_bar(start);
        assert_eq!(bar.step((10, 500), true, false, after(start, 2900)), Step::Stay);
        assert_eq!(bar.step((10, 500), true, false, after(start, 3000)), Step::Conceal);

        // Resting on the bar restarts the delay.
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
        // oracle: mutant keeping the reveal region on the previous monitor
        let start = Instant::now();
        let bar = hidden_bar(start);
        assert_eq!(bar.step(EDGE, true, false, start), Step::Stay);
        bar.relocated((-1740, 120), (360, 28), after(start, 100));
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
        bar.relocated((720, 0), (480, 42), after(start, 200));
        assert_eq!(bar.step(EDGE, true, false, after(start, 250)), Step::Stay);
        assert_eq!(bar.step(EDGE, true, false, after(start, 499)), Step::Stay);
        assert_eq!(bar.step(EDGE, true, false, after(start, 500)), Step::Reveal);
        bar.shown(after(start, 500));
        bar.relocated((600, -1080), (720, 56), after(start, 60_000));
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
}
