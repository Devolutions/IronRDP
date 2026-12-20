//! The panel shown while a connection is being made.

use std::rc::Rc;

use rustolonia::{Border, Canvas, El, FontWeight, ProgressBar, color};

use crate::dialog::{WIDTH, banner, push, text};
use crate::ui::Shell;

/// The computer being connected to, what the connection is doing, and a way to stop it.
pub(crate) fn connecting_view(shell: &Rc<Shell>) -> El<Border> {
    let address = shell.connecting_to;
    let status = shell.status;
    let cancel = {
        let shell = Rc::clone(shell);
        move |()| shell.disconnect()
    };
    let panel = Canvas::el()
        .width(WIDTH)
        .height(212.0)
        .child(banner())
        .child(text("Connecting to:", 16.0, 84.0))
        .child(
            rustolonia::TextBlock::el()
                .text(address)
                .font_size(12.0)
                .font_weight(FontWeight::Bold)
                .canvas_left(16.0)
                .canvas_top(104.0),
        )
        .child(
            rustolonia::TextBlock::el()
                .text(status)
                .font_size(12.0)
                .canvas_left(16.0)
                .canvas_top(126.0),
        )
        .child(
            ProgressBar::el()
                .is_indeterminate(true)
                .width(WIDTH - 32.0)
                .height(8.0)
                .canvas_left(16.0)
                .canvas_top(152.0),
        )
        .child(push("Cancel", WIDTH - 94.0, 176.0, 78.0).on_click(cancel));
    Border::el().background(color!("#F0F0F0")).child(panel)
}
