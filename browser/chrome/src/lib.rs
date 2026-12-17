//! The browser chrome that Devolutions Browser and the browser server both draw: the tab strip, the toolbar and its
//! address field, in the same markup and styles, so that a client drawing its own chrome looks like the chrome the
//! server draws for clients that do not.
//!
//! Surfaces are small Avalonia UI trees drawn in memory by rustolonia's Rust core (`rustolonia_core::offscreen`).

mod address;
pub mod style;
mod toolbar;

pub use address::{AddressField, AddressKey, Key, Modifiers};
pub use rustolonia_core::offscreen::PixelRect;
pub use style::{Hit, device_length, load_font};
pub use toolbar::{
    BAR_HEIGHT, BLANK_PAGE, HistoryButton, Page, SPINNER_STEPS, Security, TAB_SLOTS, TAB_STRIP_HEIGHT, TabAudio,
    TabState, Toolbar, ToolbarCommand, strip_title,
};

/// How long until a chrome surface changes on its own (a timer or an animation), so the next render picks it up;
/// `None` when nothing is scheduled.
pub fn next_wakeup() -> Option<std::time::Duration> {
    rustolonia_core::offscreen::next_wakeup()
}
