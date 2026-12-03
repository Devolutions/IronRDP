//! The connection bar, a small window at the top of the screen while a session is full screen.
//!
//! The remote desktop is a native child window that covers the application window, so the bar is a window of its own above it.

use core::cell::Cell;
use core::time::Duration;
use std::rc::Rc;
use std::time::Instant;

use rustolonia::{
    AppScope, Border, Canvas, ControlTappedEventArgs, El, HorizontalAlignment, PixelPoint, Show, Signal, TextAlignment,
    TextBlock, VerticalAlignment, Window, WindowDecorations, color,
};

use crate::art::{BarGlyph, bar_glyph};
use crate::dialogs;
use crate::store;
use crate::ui::Shell;
use crate::win;

const WIDTH: f64 = 280.0;
const HEIGHT: f64 = 26.0;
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
    /// The left edge and the size of the bar on the screen, in physical pixels.
    left: i32,
    size: (i32, i32),
    /// How far the pointer may drift while it rests on the edge.
    slop: (i32, i32),
    visible: Cell<bool>,
    last_active: Cell<Instant>,
    /// Where and since when the pointer has rested on the top edge.
    resting: Cell<Option<((i32, i32), Instant)>>,
}

impl Autohide {
    fn new(left: i32, size: (i32, i32), slop: (i32, i32), now: Instant) -> Self {
        Self {
            left,
            size,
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
    }

    /// `active` says whether this application owns the foreground window; the bar stays away otherwise.
    /// A pinned bar and a pointer on the bar both keep it down.
    fn step(&self, pointer: (i32, i32), active: bool, pinned: bool, now: Instant) -> Step {
        let visible = self.visible.get();
        if !active {
            self.resting.set(None);
            return if visible { Step::Conceal } else { Step::Stay };
        }
        let across = (self.left..self.left + self.size.0).contains(&pointer.0);
        if visible {
            if pinned || (across && (0..=self.size.1).contains(&pointer.1)) {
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
        if !(across && (0..=1).contains(&pointer.1)) {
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
    autohide: Autohide,
}

impl Bar {
    /// Builds the bar for `address`, centred on a screen `screen_width` physical pixels wide, without showing it.
    pub(crate) fn create(
        shell: &Rc<Shell>,
        address: &str,
        scale: f64,
        screen_width: i32,
        pinned: bool,
    ) -> rustolonia::Result<Self> {
        let pinned = shell.scope.signal(pinned);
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
            .rsx_child(content(shell, address, pinned))
            .build(&shell.scope)?;
        let size = (physical(WIDTH, scale), physical(HEIGHT, scale));
        let left = (screen_width - size.0) / 2;
        window.set_position(PixelPoint::new(left, 0))?;
        Ok(Self {
            window,
            pinned,
            autohide: Autohide::new(left, size, win::rest_slop(), Instant::now()),
        })
    }

    /// Shows the bar above the other windows without taking the keyboard focus from the session.
    pub(crate) fn reveal(&self, scope: &AppScope) -> rustolonia::Result<()> {
        scope.show_window(&self.window, false)?;
        scope.set_topmost(&self.window, true)?;
        self.autohide.shown(Instant::now());
        Ok(())
    }

    pub(crate) fn conceal(&self) -> rustolonia::Result<()> {
        self.window.hide()?;
        self.autohide.hidden();
        Ok(())
    }

    pub(crate) fn close(self) -> rustolonia::Result<()> {
        self.window.close()
    }

    /// Decides from the pointer position, in physical screen pixels, whether to show or hide the bar.
    pub(crate) fn step(&self, pointer: (i32, i32), active: bool) -> Step {
        self.autohide
            .step(pointer, active, self.pinned.get_untracked(), Instant::now())
    }
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "the value is clamped to a range that fits an i32"
)]
fn physical(size: f64, scale: f64) -> i32 {
    (size * scale).round().clamp(0.0, f64::from(i32::MAX)) as i32
}

/// A square face of the bar that runs `action` when tapped; the caller adds the glyph.
fn button(x: f64, action: impl Fn() + 'static) -> El<Border> {
    Border::el()
        .width(BUTTON)
        .height(HEIGHT)
        .canvas_left(x)
        .canvas_top(0.0)
        .background(color!("#2F5E9E"))
        .on_tapped(move |_: &mut ControlTappedEventArgs| action())
}

fn glyph_button(x: f64, glyph: BarGlyph, action: impl Fn() + 'static) -> El<Border> {
    button(x, action).child(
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
    .child(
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
        .background(color!("#2F5E9E"))
        .child(pin)
        .child(
            TextBlock::el()
                .text(address.to_owned())
                .font_size(12.0)
                .foreground(color!("#FFFFFF"))
                .text_alignment(TextAlignment::Center)
                .text_trimming(String::from("CharacterEllipsis"))
                .width(right - BUTTON)
                .canvas_left(BUTTON)
                .canvas_top(5.0),
        )
        .child(glyph_button(right, BarGlyph::Info, on(Shell::show_connection_info)))
        .child(glyph_button(right + BUTTON, BarGlyph::Minimize, on(Shell::minimize)))
        .child(glyph_button(
            right + 2.0 * BUTTON,
            BarGlyph::Restore,
            on(Shell::leave_full_screen),
        ))
        .child(glyph_button(
            right + 3.0 * BUTTON,
            BarGlyph::Close,
            on(Shell::confirm_disconnect),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDGE: (i32, i32) = (960, 0);

    fn hidden_bar(start: Instant) -> Autohide {
        Autohide::new(800, (320, 30), (2, 2), start)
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
}
