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
use crate::ui::Shell;

const WIDTH: f64 = 280.0;
const HEIGHT: f64 = 26.0;
const BUTTON: f64 = 28.0;

/// How long an unpinned bar stays after the pointer leaves it.
const LINGER: Duration = Duration::from_secs(3);

/// What the pointer's position asks of the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Reveal,
    Conceal,
    Stay,
}

pub(crate) struct Bar {
    window: Window,
    pinned: Signal<bool>,
    visible: Cell<bool>,
    last_active: Cell<Instant>,
    /// The left edge and the size of the bar on the screen, in physical pixels.
    left: i32,
    size: (i32, i32),
}

impl Bar {
    /// Builds the bar for `address`, centred on a screen `screen_width` physical pixels wide, without showing it.
    pub(crate) fn create(shell: &Rc<Shell>, address: &str, scale: f64, screen_width: i32) -> rustolonia::Result<Self> {
        let pinned = shell.scope.signal(false);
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
            visible: Cell::new(false),
            last_active: Cell::new(Instant::now()),
            left,
            size,
        })
    }

    /// Shows the bar above the other windows without taking the keyboard focus from the session.
    pub(crate) fn reveal(&self, scope: &AppScope) -> rustolonia::Result<()> {
        scope.show_window(&self.window, false)?;
        scope.set_topmost(&self.window, true)?;
        self.visible.set(true);
        self.last_active.set(Instant::now());
        Ok(())
    }

    pub(crate) fn conceal(&self) -> rustolonia::Result<()> {
        self.window.hide()?;
        self.visible.set(false);
        Ok(())
    }

    pub(crate) fn close(self) -> rustolonia::Result<()> {
        self.window.close()
    }

    /// Decides from the pointer position, in physical screen pixels, whether to show or hide the bar.
    ///
    /// `active` says whether this application owns the foreground window; the bar stays away otherwise.
    pub(crate) fn step(&self, pointer: (i32, i32), active: bool) -> Step {
        let visible = self.visible.get();
        if !active {
            return if visible { Step::Conceal } else { Step::Stay };
        }
        let reach = if visible { self.size.1 } else { 1 };
        let over = (self.left..self.left + self.size.0).contains(&pointer.0) && (0..=reach).contains(&pointer.1);
        if over {
            self.last_active.set(Instant::now());
            if visible { Step::Stay } else { Step::Reveal }
        } else if visible && !self.pinned.get_untracked() && self.last_active.get().elapsed() >= LINGER {
            Step::Conceal
        } else {
            Step::Stay
        }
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
    let pin = button(0.0, move || {
        pinned.set(!pinned.get_untracked());
        pin_shell.focus_session();
    })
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
