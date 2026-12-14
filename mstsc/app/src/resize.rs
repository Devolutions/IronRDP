//! Keeps the remote desktop the size of the session window, as the Remote Desktop client (`msrdc.exe`) does.
//!
//! Each change of the window size restarts a one-shot timer.
//! When it fires, the client area at that moment becomes the requested desktop, so a drag ends in one request rather than one per step.

use crate::profile::Profile;

/// How long the window size must stay unchanged before the remote desktop follows it, in milliseconds.
pub(crate) const SETTLE_MS: u32 = 500;

/// The smallest desktop requested while following the window; the window shows a smaller one scaled down or cropped.
const MIN_WIDTH: i32 = 800;
const MIN_HEIGHT: i32 = 600;

/// How many refused requests are tried again before waiting for the next size change.
///
/// The Windows control refuses the request until the session's display channel is ready, some time after the sign-in.
const RETRIES: u32 = 20;

/// The desktop the session is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// The desktop scale, in percent of 96 dots per inch.
    pub(crate) desktop_scale: u32,
    /// The device scale: 100, 140 or 180.
    pub(crate) device_scale: u32,
}

impl Layout {
    /// The desktop for a client area of `client` physical pixels on a monitor of `dpi` dots per inch, or `None` for an empty area.
    pub(crate) fn for_window(client: (i32, i32), dpi: u32) -> Option<Self> {
        if client.0 <= 0 || client.1 <= 0 {
            return None;
        }
        let (width, height) = Profile::desktop_size_for(client.0.max(MIN_WIDTH), client.1.max(MIN_HEIGHT));
        Some(Self::new((width, height), dpi))
    }

    /// The desktop of `size` physical pixels on a monitor of `dpi` dots per inch.
    pub(crate) fn new(size: (i32, i32), dpi: u32) -> Self {
        let (desktop_scale, device_scale) = scale_factors(dpi);
        Self {
            width: size.0.unsigned_abs(),
            height: size.1.unsigned_abs(),
            desktop_scale,
            device_scale,
        }
    }
}

/// The desktop and device scales for a monitor of `dpi` dots per inch.
///
/// The desktop scale is kept within 100–500 percent, and the device scale is the largest of 100, 140 and 180 not above it, as [MS-RDPEDISP] requires.
///
/// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/ea2de591-9203-42cd-9908-be7a55237d1c
pub(crate) fn scale_factors(dpi: u32) -> (u32, u32) {
    let desktop = (dpi.saturating_mul(100).saturating_add(48) / 96).clamp(100, 500);
    let device = if desktop < 140 {
        100
    } else if desktop < 180 {
        140
    } else {
        180
    };
    (desktop, device)
}

/// What the session last asked the server for, and how often a refused request may still be tried.
#[derive(Debug)]
pub(crate) struct Follower {
    sent: Option<Layout>,
    retries_left: u32,
}

impl Follower {
    /// Starts from the desktop the connection asked for.
    pub(crate) fn new(connected: Layout) -> Self {
        Self {
            sent: Some(connected),
            retries_left: RETRIES,
        }
    }

    /// Records that the window size changed, which renews the retries.
    pub(crate) fn changed(&mut self) {
        self.retries_left = RETRIES;
    }

    /// The layout to request for a window that settled on `target`: `None` when it is empty or already requested.
    pub(crate) fn due(&self, target: Option<Layout>) -> Option<Layout> {
        target.filter(|target| self.sent != Some(*target))
    }

    /// Records that the control accepted a request for `layout`.
    pub(crate) fn sent(&mut self, layout: Layout) {
        self.sent = Some(layout);
        self.retries_left = RETRIES;
    }

    /// Records that the control refused a request, and tells whether to try again later.
    pub(crate) fn refused(&mut self) -> bool {
        self.retries_left = self.retries_left.saturating_sub(1);
        self.retries_left != 0
    }

    /// Forgets what was requested, so the next settled size is requested even if it did not change.
    pub(crate) fn forget(&mut self) {
        self.sent = None;
        self.retries_left = RETRIES;
    }
}

/// Whether the control is letterboxed rather than filling the client area.
///
/// As in `msrdc.exe`, only smart sizing in a window letterboxes; full screen and a session spanning every monitor fill the client area.
pub(crate) fn letterboxes(smart_sizing: bool, full_screen: bool, multimon: bool) -> bool {
    smart_sizing && !full_screen && !multimon
}

/// The part of a `client`-sized area that shows a `desktop`-sized remote desktop scaled without distortion, centred, as `(x, y, width, height)`.
///
/// Smart sizing in a window places the control there, as `msrdc.exe` does, because the Windows control stretches to fill its window.
/// An empty client area or desktop gives the whole client area.
pub(crate) fn letterbox(client: (i32, i32), desktop: (i32, i32)) -> (i32, i32, i32, i32) {
    let (client_width, client_height) = client;
    let (desktop_width, desktop_height) = desktop;
    if !(0 < client_width && 0 < client_height && 0 < desktop_width && 0 < desktop_height) {
        return (0, 0, client_width.max(0), client_height.max(0));
    }
    let (cw, ch, dw, dh) = (
        i64::from(client_width),
        i64::from(client_height),
        i64::from(desktop_width),
        i64::from(desktop_height),
    );
    // The client is relatively wider than the desktop when cw / ch > dw / dh, so its height limits the scale.
    let (width, height) = if dw * ch < cw * dh {
        (dw * ch / dh, ch)
    } else {
        (cw, dh * cw / dw)
    };
    // Both values are at most the client's, which fits in i32.
    let width = i32::try_from(width).unwrap_or(client_width).max(1);
    let height = i32::try_from(height).unwrap_or(client_height).max(1);
    (
        (client_width - width) / 2,
        (client_height - height) / 2,
        width,
        height,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_keeps_the_aspect_ratio_and_centres_the_desktop() {
        // oracle: msrdc.exe 1.2.7430.0 places the control at an aspect-preserving rectangle centred in the client area while smart sizing a window.
        // A 1024x768 desktop in a 1200x768 client is limited by height: 1024 wide, with 88-pixel bars at the sides.
        assert_eq!(letterbox((1200, 768), (1024, 768)), (88, 0, 1024, 768));
        // In a 1024x1000 client it is limited by width: 768 high, with 116-pixel bars above and below.
        assert_eq!(letterbox((1024, 1000), (1024, 768)), (0, 116, 1024, 768));
        // Halving each side of a 1920x1080 desktop gives 960x540 in a 960x700 client, with 80-pixel bars above and below.
        assert_eq!(letterbox((960, 700), (1920, 1080)), (0, 80, 960, 540));
        assert_eq!(letterbox((800, 600), (1600, 1200)), (0, 0, 800, 600));
    }

    #[test]
    fn only_smart_sizing_in_a_single_monitor_window_letterboxes() {
        // oracle: msrdc.exe 1.2.7430.0 ResizeAxHostWnd fills the client area when smart sizing is off, in full screen, or with multiple monitors.
        assert!(letterboxes(true, false, false));
        assert!(!letterboxes(false, false, false));
        assert!(!letterboxes(true, true, false));
        assert!(!letterboxes(true, false, true));
        assert!(!letterboxes(true, true, true));
    }

    #[test]
    fn letterbox_fills_an_empty_client_or_desktop() {
        assert_eq!(letterbox((0, 0), (1024, 768)), (0, 0, 0, 0));
        assert_eq!(letterbox((640, 480), (0, 768)), (0, 0, 640, 480));
    }

    #[test]
    fn small_windows_ask_for_at_least_800_by_600() {
        // oracle: msrdc.exe 1.2.7430.0 floors each client dimension to 800 by 600 before UpdateSessionDisplaySettings.
        let layout = Layout::for_window((640, 700), 96).expect("a nonempty window");
        assert_eq!((layout.width, layout.height), (800, 700));
        let layout = Layout::for_window((1000, 480), 96).expect("a nonempty window");
        assert_eq!((layout.width, layout.height), (1000, 600));
    }

    #[test]
    fn sizes_keep_the_connection_alignment_and_limit() {
        // oracle: the desktop size rule of the connection, `Profile::desktop_size_for`: width a multiple of 4, height even, at most 8192.
        let layout = Layout::for_window((1366, 767), 96).expect("a nonempty window");
        assert_eq!((layout.width, layout.height), (1364, 766));
        let layout = Layout::for_window((9000, 9000), 96).expect("a nonempty window");
        assert_eq!((layout.width, layout.height), (8192, 8192));
    }

    #[test]
    fn empty_or_minimized_windows_ask_for_nothing() {
        assert_eq!(Layout::for_window((0, 0), 96), None);
        assert_eq!(Layout::for_window((1024, 0), 96), None);
    }

    #[test]
    fn scales_follow_the_monitor_dpi() {
        // oracle: [MS-RDPEDISP] 2.2.2.2.1 desktop scale 100–500 and device scale 100, 140 or 180.
        assert_eq!(scale_factors(96), (100, 100));
        assert_eq!(scale_factors(120), (125, 100));
        assert_eq!(scale_factors(144), (150, 140));
        assert_eq!(scale_factors(168), (175, 140));
        assert_eq!(scale_factors(192), (200, 180));
        assert_eq!(scale_factors(72), (100, 100));
        assert_eq!(scale_factors(960), (500, 180));
    }

    #[test]
    fn a_settled_size_already_requested_is_not_sent_again() {
        let connected = Layout::new((1024, 768), 96);
        let mut follower = Follower::new(connected);
        assert_eq!(follower.due(Some(connected)), None);
        let wider = Layout::new((1280, 768), 96);
        assert_eq!(follower.due(Some(wider)), Some(wider));
        follower.sent(wider);
        assert_eq!(follower.due(Some(wider)), None);
        assert_eq!(follower.due(None), None);
    }

    #[test]
    fn a_new_scale_alone_is_requested() {
        let mut follower = Follower::new(Layout::new((1024, 768), 96));
        let scaled = Layout::new((1024, 768), 144);
        assert_eq!(follower.due(Some(scaled)), Some(scaled));
        follower.sent(scaled);
        assert_eq!(follower.due(Some(scaled)), None);
    }

    #[test]
    fn refusals_retry_a_bounded_number_of_times_until_the_size_changes() {
        let mut follower = Follower::new(Layout::new((1024, 768), 96));
        let retries = (0..100).take_while(|_| follower.refused()).count();
        assert_eq!(retries, usize::try_from(RETRIES - 1).expect("small"));
        assert!(!follower.refused());
        follower.changed();
        assert!(follower.refused());
    }

    #[test]
    fn forgetting_requests_the_same_size_again() {
        let connected = Layout::new((1024, 768), 96);
        let mut follower = Follower::new(connected);
        follower.forget();
        assert_eq!(follower.due(Some(connected)), Some(connected));
    }
}
