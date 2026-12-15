//! Microsoft Teams call video in the frames the daemon serves.
//!
//! RPC consumers read whole session frames, so the video of the session's Teams video elements is drawn into each
//! frame, where the viewer draws it over its window: at each element's session geometry, or in a corner tile while it
//! has none, on a desktop frame, and clipped to the window holding it, without corner tiles, on a frame composed from
//! RemoteApp windows.
//! Teams WebRTC redirection is enabled for a session by the `ironrdp_teams` property, see [`TEAMS_PROPERTY`].

use ironrdp_client::rdp::RdpOutputEvent;
use ironrdp_client::teams::TeamsVideoEvent;
use ironrdp_client::teams::overlay::{Rect, TeamsVideoOverlay, ends_elements};

use crate::daemon::Frame;

/// The connection property selecting the Teams media optimization channels a session offers: a comma-separated list
/// of `webrtc`, `webview`, and `slimcore`, as the viewer's `--teams` option takes.
///
/// Windows App has no `.rdp` property for these channels, so this one is IronRDP's own.
pub const TEAMS_PROPERTY: &str = "ironrdp_teams";

/// The Teams channels `value`, the [`TEAMS_PROPERTY`] value, selects, and the entries it does not recognize.
pub fn teams_config(value: &str) -> (ironrdp_client::teams::TeamsConfig, Vec<&str>) {
    let mut config = ironrdp_client::teams::TeamsConfig::default();
    let mut unrecognized = Vec::new();
    for entry in value.split(',').map(str::trim).filter(|entry| !entry.is_empty()) {
        match entry.to_ascii_lowercase().as_str() {
            "webrtc" => config.webrtc = true,
            "webview" => config.webview = true,
            "slimcore" => config.slimcore = true,
            _ => unrecognized.push(entry),
        }
    }
    (config, unrecognized)
}

/// The Teams video elements of a session and the frame they are drawn over.
pub struct TeamsFrames {
    overlay: TeamsVideoOverlay,
    /// The session desktop coordinates of a desktop frame's top-left pixel.
    desktop_origin: (i32, i32),
    /// The latest session frame without the video, kept while the presented frame shows video.
    ///
    /// INVARIANT: `None` when the presented frame is the session frame itself.
    base: Option<Frame>,
}

impl TeamsFrames {
    /// Elements drawn on desktop frames whose top-left pixel is at `desktop_origin` in session desktop coordinates.
    pub fn new(desktop_origin: (i32, i32)) -> Self {
        Self {
            overlay: TeamsVideoOverlay::default(),
            desktop_origin,
            base: None,
        }
    }

    /// The frame to present for `base`, a new session frame: `base` with the video drawn over it.
    ///
    /// `windows` lists the RemoteApp windows, topmost first, with their rectangle in frame pixels, when `base` is
    /// composed from them.
    pub fn present(&mut self, base: Frame, windows: Option<&[(u32, Rect)]>) -> Frame {
        if self.overlay.is_empty() {
            self.base = None;
            return base;
        }
        let mut frame = base.clone();
        let size = (frame.width, frame.height);
        match windows {
            Some(windows) => {
                // RemoteApp frames place windows at their server screen position, as the elements' geometry is.
                self.overlay.set_desktop_origin((0, 0));
                self.overlay.composite_remote_app(&mut frame.pixels, size, windows);
            }
            None => {
                self.overlay.set_desktop_origin(self.desktop_origin);
                self.overlay.composite(&mut frame.pixels, size);
            }
        }
        self.base = Some(base);
        frame
    }

    /// Applies a Teams video event and, when the video drawn over `presented` may have changed, redraws it and returns
    /// `true`.
    ///
    /// `presented` is the frame last returned by [`Self::present`], and `windows` as for [`Self::present`].
    pub fn apply(
        &mut self,
        event: TeamsVideoEvent,
        presented: &mut Option<Frame>,
        windows: Option<&[(u32, Rect)]>,
    ) -> bool {
        let changed = self.overlay.apply(event);
        changed && self.redraw(presented, windows)
    }

    /// Forgets the elements when `event` ends the session they belong to, and then redraws `presented` as
    /// [`Self::apply`] does.
    pub fn end_elements(
        &mut self,
        event: &RdpOutputEvent,
        presented: &mut Option<Frame>,
        windows: Option<&[(u32, Rect)]>,
    ) -> bool {
        ends_elements(event) && self.overlay.clear() && self.redraw(presented, windows)
    }

    fn redraw(&mut self, presented: &mut Option<Frame>, windows: Option<&[(u32, Rect)]>) -> bool {
        let Some(base) = self.base.take().or_else(|| presented.take()) else {
            return false;
        };
        *presented = Some(self.present(base, windows));
        true
    }
}
