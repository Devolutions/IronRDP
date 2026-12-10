//! An in-process window that exercises the RemoteApp path without native capture or input permissions.
//!
//! Its pixels are a deterministic function of the input it received, so a client can verify rendering, input
//! delivery, and window control from screenshots alone.

use crate::native::{Bounds, Capture, InputEvent, NativeWindow};

pub(crate) const WINDOW_ID: u32 = 0x7F00_0001;
const TITLE: &str = "IronRDP test pattern";
const BORDER: u32 = 4;
const MARKER: u32 = 32;
/// Background colors as B, G, R, cycling with each key press.
const PALETTE: [[u8; 3]; 4] = [
    [0xD0, 0x60, 0x20],
    [0x30, 0xA0, 0x30],
    [0x20, 0x40, 0xD0],
    [0xA0, 0x30, 0xA0],
];

pub(crate) struct TestPattern {
    bounds: Bounds,
    minimized: bool,
    focused: bool,
    key_presses: u32,
    clicks: u32,
    /// Last click position in window coordinates.
    marker: Option<(u32, u32)>,
}

impl TestPattern {
    pub(crate) fn new() -> Self {
        Self {
            bounds: Bounds {
                x: 120,
                y: 120,
                width: 480,
                height: 320,
            },
            minimized: false,
            focused: true,
            key_presses: 0,
            clicks: 0,
            marker: None,
        }
    }

    pub(crate) fn native_window(&self) -> NativeWindow {
        NativeWindow {
            id: WINDOW_ID,
            pid: 0,
            layer: 0,
            bounds: self.bounds,
            minimized: self.minimized,
            title: Some(TITLE.to_owned()),
        }
    }

    pub(crate) fn set_bounds(&mut self, bounds: Bounds) {
        self.bounds = bounds;
    }

    pub(crate) fn set_minimized(&mut self, minimized: bool) {
        self.minimized = minimized;
        if minimized {
            self.focused = false;
        }
    }

    pub(crate) fn minimized(&self) -> bool {
        self.minimized
    }

    pub(crate) fn is_focused(&self) -> bool {
        self.focused
    }

    pub(crate) fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    pub(crate) fn contains(&self, x: i32, y: i32) -> bool {
        if self.minimized {
            return false;
        }
        let b = self.bounds;
        x >= b.x
            && y >= b.y
            && i64::from(x) < i64::from(b.x) + i64::from(b.width)
            && i64::from(y) < i64::from(b.y) + i64::from(b.height)
    }

    pub(crate) fn on_key(&mut self, input: InputEvent) {
        if matches!(
            input,
            InputEvent::Key { pressed: true, .. } | InputEvent::Unicode { pressed: true, .. }
        ) {
            self.key_presses = self.key_presses.wrapping_add(1);
        }
    }

    pub(crate) fn on_pointer(&mut self, input: InputEvent) {
        if let InputEvent::Button {
            x, y, pressed: true, ..
        } = input
        {
            self.clicks = self.clicks.wrapping_add(1);
            let local_x = (x - f64::from(self.bounds.x)).max(0.0);
            let local_y = (y - f64::from(self.bounds.y)).max(0.0);
            #[expect(
                clippy::as_conversions,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped to the window"
            )]
            let marker = (local_x as u32, local_y as u32);
            self.marker = Some(marker);
        }
    }

    pub(crate) fn render(&self) -> Capture {
        let (width, height) = (self.bounds.width, self.bounds.height);
        let background = PALETTE[usize::try_from(self.key_presses).unwrap_or(0) % PALETTE.len()];
        let pixels = usize::try_from(u64::from(width) * u64::from(height)).unwrap_or(0);
        let mut bgrx = Vec::with_capacity(pixels.saturating_mul(4));
        for y in 0..height {
            for x in 0..width {
                let border =
                    x < BORDER || y < BORDER || x >= width - BORDER.min(width) || y >= height - BORDER.min(height);
                let in_marker = self
                    .marker
                    .is_some_and(|(mx, my)| x >= mx && x < mx + MARKER && y >= my && y < my + MARKER);
                // One 8-pixel tick per click along the top edge below the border.
                let in_clicks = (BORDER + 4..BORDER + 12).contains(&y)
                    && x >= BORDER + 4
                    && x < BORDER + 4 + 8 * self.clicks.min(50);
                let pixel = if border {
                    [0x20, 0x20, 0x20]
                } else if in_marker || in_clicks {
                    [0xFF, 0xFF, 0xFF]
                } else {
                    background
                };
                bgrx.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 0xFF]);
            }
        }
        Capture {
            id: WINDOW_ID,
            width,
            height,
            bgrx,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TestPattern;

    // oracle: scaffold
    #[test]
    fn minimized_test_pattern_does_not_receive_input() {
        let mut pattern = TestPattern::new();

        pattern.set_minimized(true);

        assert!(!pattern.is_focused());
        assert!(!pattern.contains(120, 120));
    }
}
