//! Composes RemoteApp window surfaces into one desktop image for screenshots.
//!
//! With Enhanced RemoteApp the server presents each window from its own graphics pipeline surface
//! ([MS-RDPEGFX] 2.2.2.20 RDPGFX_MAP_SURFACE_TO_WINDOW_PDU) and sends no desktop image, so a
//! headless client has nothing to capture unless it places the windows itself. Windows are placed
//! at the window offsets of the RAIL window orders ([MS-RDPERP] 2.2.1.3.1) and stacked by the
//! z-order of the last Desktop Information order.
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx
//! [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp

use std::collections::BTreeMap;

use ironrdp_egfx::compositor::WindowUpdate;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::window::{DesktopOrder, ShowState, WindowOrder, WindowOrderBody, WindowingOrder};

use crate::daemon::Frame;

/// RemoteApp windows and the desktop they are composed onto.
pub(crate) struct RailDesktop {
    width: u16,
    height: u16,
    windows: BTreeMap<u32, RailWindow>,
    /// Window IDs from the topmost down, as the last Desktop Information order listed them.
    z_order: Vec<u32>,
    /// Whether any window content arrived, so that the desktop is presented from windows.
    presented: bool,
}

#[derive(Default)]
struct RailWindow {
    x: i32,
    y: i32,
    visible: bool,
    width: u16,
    height: u16,
    /// RGBA8888, row-major, `width * height * 4` bytes.
    rgba: Vec<u8>,
}

impl RailDesktop {
    pub(crate) fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            windows: BTreeMap::new(),
            z_order: Vec::new(),
            presented: false,
        }
    }

    /// Follows the session's desktop size, which windows are composed on.
    pub(crate) fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
    }

    /// Tracks window placement, visibility and stacking from RAIL windowing orders.
    pub(crate) fn apply_orders(&mut self, orders: &[WindowingOrder]) {
        for order in orders {
            match order {
                WindowingOrder::Window(order) => self.apply_window_order(order),
                WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(desktop)) => {
                    if let Some(z_order) = &desktop.z_order {
                        self.z_order.clone_from(z_order);
                    }
                }
                WindowingOrder::Desktop(DesktopOrder::NonMonitored) => {
                    self.windows.clear();
                    self.z_order.clear();
                }
                WindowingOrder::NotifyIcon(_) => {}
            }
        }
    }

    fn apply_window_order(&mut self, order: &WindowOrder) {
        match &order.body {
            WindowOrderBody::Deleted => {
                self.windows.remove(&order.window_id);
                self.z_order.retain(|id| *id != order.window_id);
            }
            WindowOrderBody::State(state) => {
                let window = self.windows.entry(order.window_id).or_insert_with(|| RailWindow {
                    visible: true,
                    ..RailWindow::default()
                });
                if let Some(offset) = state.window_offset {
                    window.x = offset.x;
                    window.y = offset.y;
                }
                if let Some(show_state) = state.show_state {
                    window.visible = !matches!(show_state, ShowState::Hide | ShowState::Minimized);
                }
            }
            WindowOrderBody::Icon(_) => {}
        }
    }

    /// Copies the changed regions of window surfaces into their windows.
    ///
    /// Returns whether any window's pixels changed.
    pub(crate) fn apply_surface_updates(&mut self, updates: &[WindowUpdate]) -> bool {
        updates.iter().fold(false, |changed, update| {
            self.apply_surface_pixels(
                update.window_id,
                update.width,
                update.height,
                &update.region,
                &update.data,
            ) || changed
        })
    }

    /// Copies `data`, the RGBA8888 pixels of `region`, into a window presented at `width` x `height`.
    fn apply_surface_pixels(
        &mut self,
        window_id: u64,
        width: u16,
        height: u16,
        region: &ExclusiveRectangle,
        data: &[u8],
    ) -> bool {
        let Ok(window_id) = u32::try_from(window_id) else {
            return false;
        };
        let window = self.windows.entry(window_id).or_insert_with(|| RailWindow {
            visible: true,
            ..RailWindow::default()
        });
        self.presented = true;
        if window.width != width || window.height != height {
            window.width = width;
            window.height = height;
            window.rgba = vec![0; usize::from(width) * usize::from(height) * 4];
        }
        window.copy_region(region, data)
    }

    /// The desktop with every visible window drawn over black, or `None` before any window content
    /// arrived.
    pub(crate) fn compose(&self) -> Option<Frame> {
        if self.width == 0 || self.height == 0 || !self.presented {
            return None;
        }

        let mut pixels = vec![0u32; usize::from(self.width) * usize::from(self.height)];
        for window in self.bottom_to_top() {
            window.draw(&mut pixels, self.width, self.height);
        }
        Some(Frame {
            width: self.width,
            height: self.height,
            pixels,
        })
    }

    /// Windows the z-order does not list first (by ID), then the listed ones from the bottom up.
    fn bottom_to_top(&self) -> impl Iterator<Item = &RailWindow> {
        let unlisted = self
            .windows
            .iter()
            .filter(|(id, _)| !self.z_order.contains(id))
            .map(|(_, window)| window);
        let listed = self.z_order.iter().rev().filter_map(|id| self.windows.get(id));
        unlisted.chain(listed).filter(|window| window.visible)
    }
}

impl RailWindow {
    fn copy_region(&mut self, region: &ExclusiveRectangle, data: &[u8]) -> bool {
        let left = usize::from(region.left);
        let right = usize::from(region.right.min(self.width));
        let top = usize::from(region.top);
        let bottom = usize::from(region.bottom.min(self.height));
        if left >= right || top >= bottom {
            return false;
        }

        let region_stride = (usize::from(region.right) - left) * 4;
        let row_bytes = (right - left) * 4;
        let window_stride = usize::from(self.width) * 4;
        let mut changed = false;
        for row in top..bottom {
            let source_start = (row - top) * region_stride;
            let Some(source) = data.get(source_start..source_start + row_bytes) else {
                break;
            };
            let target_start = row * window_stride + left * 4;
            self.rgba[target_start..target_start + row_bytes].copy_from_slice(source);
            changed = true;
        }
        changed
    }

    fn draw(&self, desktop: &mut [u32], desktop_width: u16, desktop_height: u16) {
        let width = i64::from(self.width);
        for row in 0..i64::from(self.height) {
            let y = i64::from(self.y) + row;
            if y < 0 || y >= i64::from(desktop_height) {
                continue;
            }
            for column in 0..width {
                let x = i64::from(self.x) + column;
                if x < 0 || x >= i64::from(desktop_width) {
                    continue;
                }
                let source = usize::try_from((row * width + column) * 4).expect("window pixel index fits usize");
                let [red, green, blue, alpha] = [
                    self.rgba[source],
                    self.rgba[source + 1],
                    self.rgba[source + 2],
                    self.rgba[source + 3],
                ];
                let target = usize::try_from(y * i64::from(desktop_width) + x).expect("desktop pixel index fits usize");
                desktop[target] = blend(desktop[target], red, green, blue, alpha);
            }
        }
    }
}

/// Draws a straight-alpha RGBA pixel over a `0x00RRGGBB` pixel.
fn blend(below: u32, red: u8, green: u8, blue: u8, alpha: u8) -> u32 {
    let mix = |over: u8, shift: u32| {
        let under = (below >> shift) & 0xFF;
        let alpha = u32::from(alpha);
        (u32::from(over) * alpha + under * (255 - alpha)) / 255
    };
    (mix(red, 16) << 16) | (mix(green, 8) << 8) | mix(blue, 0)
}

#[cfg(test)]
mod tests {
    use ironrdp_pdu::window::{MonitoredDesktop, WindowPoint, WindowState};

    use super::*;

    const RED: [u8; 4] = [0xFF, 0x00, 0x00, 0xFF];
    const BLUE: [u8; 4] = [0x00, 0x00, 0xFF, 0xFF];

    fn placed_at(window_id: u32, x: i32, y: i32) -> WindowingOrder {
        WindowingOrder::Window(WindowOrder {
            window_id,
            is_new: true,
            body: WindowOrderBody::State(Box::new(WindowState {
                window_offset: Some(WindowPoint { x, y }),
                ..WindowState::default()
            })),
        })
    }

    fn fill(desktop: &mut RailDesktop, window_id: u32, width: u16, height: u16, color: [u8; 4]) {
        let region = ExclusiveRectangle {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let data = color.repeat(usize::from(width) * usize::from(height));
        assert!(desktop.apply_surface_pixels(u64::from(window_id), width, height, &region, &data));
    }

    fn pixel(frame: &Frame, x: u16, y: u16) -> u32 {
        frame.pixels[usize::from(y) * usize::from(frame.width) + usize::from(x)]
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1
    #[test]
    fn window_pixels_land_at_the_window_offset() {
        // WindowOffsetX/Y is the window's top-left corner in screen coordinates.
        let mut desktop = RailDesktop::new(8, 8);
        desktop.apply_orders(&[placed_at(1, 3, 2)]);
        fill(&mut desktop, 1, 2, 2, RED);

        let frame = desktop.compose().expect("a window has pixels");

        assert_eq!(pixel(&frame, 3, 2), 0x00FF_0000);
        assert_eq!(pixel(&frame, 4, 3), 0x00FF_0000);
        assert_eq!(pixel(&frame, 2, 2), 0);
        assert_eq!(pixel(&frame, 5, 2), 0);
    }

    // oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/backend-rdp/rdprail.c
    #[test]
    fn the_first_window_of_the_z_order_is_drawn_on_top() {
        // The WSLg compositor lists windows topmost first and reports the first one as active.
        let mut desktop = RailDesktop::new(4, 4);
        desktop.apply_orders(&[
            placed_at(1, 0, 0),
            placed_at(2, 0, 0),
            WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
                active_window_id: Some(2),
                z_order: Some(vec![2, 1]),
                ..MonitoredDesktop::default()
            })),
        ]);
        fill(&mut desktop, 1, 4, 4, RED);
        fill(&mut desktop, 2, 4, 4, BLUE);

        let frame = desktop.compose().expect("windows have pixels");

        assert_eq!(pixel(&frame, 0, 0), 0x0000_00FF);
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1
    #[test]
    fn a_hidden_window_is_not_drawn() {
        let mut desktop = RailDesktop::new(4, 4);
        desktop.apply_orders(&[
            placed_at(1, 0, 0),
            WindowingOrder::Window(WindowOrder {
                window_id: 1,
                is_new: false,
                body: WindowOrderBody::State(Box::new(WindowState {
                    show_state: Some(ShowState::Hide),
                    ..WindowState::default()
                })),
            }),
        ]);
        fill(&mut desktop, 1, 4, 4, RED);

        let frame = desktop.compose().expect("a window has pixels");

        assert_eq!(pixel(&frame, 0, 0), 0);
    }

    #[test]
    fn a_deleted_window_is_not_drawn() {
        let mut desktop = RailDesktop::new(4, 4);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill(&mut desktop, 1, 4, 4, RED);
        fill(&mut desktop, 2, 1, 1, BLUE);
        desktop.apply_orders(&[WindowingOrder::Window(WindowOrder {
            window_id: 1,
            is_new: false,
            body: WindowOrderBody::Deleted,
        })]);

        let frame = desktop.compose().expect("the other window has pixels");

        assert_eq!(pixel(&frame, 1, 1), 0);
    }

    #[test]
    fn the_desktop_is_empty_once_its_last_window_is_deleted() {
        let mut desktop = RailDesktop::new(2, 2);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill(&mut desktop, 1, 2, 2, RED);
        desktop.apply_orders(&[WindowingOrder::Window(WindowOrder {
            window_id: 1,
            is_new: false,
            body: WindowOrderBody::Deleted,
        })]);

        let frame = desktop.compose().expect("windows were presented");

        assert_eq!(frame.pixels, [0; 4]);
    }

    #[test]
    fn a_partial_update_changes_only_its_region() {
        let mut desktop = RailDesktop::new(4, 1);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill(&mut desktop, 1, 4, 1, RED);
        let region = ExclusiveRectangle {
            left: 2,
            top: 0,
            right: 3,
            bottom: 1,
        };
        assert!(desktop.apply_surface_pixels(1, 4, 1, &region, &BLUE));

        let frame = desktop.compose().expect("a window has pixels");

        assert_eq!(frame.pixels, [0x00FF_0000, 0x00FF_0000, 0x0000_00FF, 0x00FF_0000]);
    }
}
