//! Composes RemoteApp window surfaces into one desktop image for screenshots.
//!
//! With Enhanced RemoteApp the server presents each window from its own graphics pipeline surface
//! ([MS-RDPEGFX] 2.2.2.20 RDPGFX_MAP_SURFACE_TO_WINDOW_PDU) and sends no desktop image, so a
//! headless client has nothing to capture unless it places the windows itself. Windows are placed
//! at the window offsets of the RAIL window orders ([MS-RDPERP] 2.2.1.3.1), clipped to their
//! window rectangles, and stacked by the z-order of the last Desktop Information order.
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx
//! [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp

use std::collections::BTreeMap;

use crate::ipc::RailWindowInfo;
use ironrdp_egfx::compositor::WindowUpdate;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::window::{DesktopOrder, MonitoredDesktop, ShowState, WindowOrder, WindowOrderBody, WindowingOrder};
use tracing::warn;

use crate::daemon::Frame;

/// Most window pixel bytes retained at once, the same budget as the graphics pipeline compositor
/// the window surfaces come from.
///
/// That compositor releases what it charged for an update once the update is drained, so the copies
/// kept here need a budget of their own.
const MAX_RETAINED_BYTES: usize = 256 * 1024 * 1024;

/// RemoteApp windows and the desktop they are composed onto.
pub(crate) struct RailDesktop {
    width: u16,
    height: u16,
    windows: BTreeMap<u32, RailWindow>,
    /// Window IDs from the topmost down, as the last Desktop Information order listed them.
    z_order: Vec<u32>,
    /// The window the last Desktop Information order reported active.
    active_window_id: Option<u32>,
    /// Whether any window content arrived, so that the desktop is presented from windows.
    presented: bool,
    /// Total length of every window's `rgba`, held within [`MAX_RETAINED_BYTES`].
    retained_bytes: usize,
}

#[derive(Default)]
struct RailWindow {
    x: i32,
    y: i32,
    visible: bool,
    /// The window rectangles of the last order that carried them, in window coordinates, or `None`
    /// for a rectangular window.
    shape: Option<Vec<ExclusiveRectangle>>,
    width: u16,
    height: u16,
    /// Whether a window order announced the window, rather than only its surface.
    announced: bool,
    owner_window_id: Option<u32>,
    title: Option<String>,
    /// The window size of the last order that carried one.
    window_size: Option<(u32, u32)>,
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
            active_window_id: None,
            presented: false,
            retained_bytes: 0,
        }
    }

    /// Follows the session's desktop size, which windows are composed on.
    pub(crate) fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
    }

    /// Forgets every window and goes back to presenting the session's desktop image, for a
    /// connection that does not resume the session the windows belong to.
    pub(crate) fn reset(&mut self) {
        self.clear_windows();
        self.presented = false;
    }

    fn clear_windows(&mut self) {
        self.windows.clear();
        self.z_order.clear();
        self.active_window_id = None;
        self.retained_bytes = 0;
    }

    /// Tracks window placement, visibility and stacking from RAIL windowing orders.
    pub(crate) fn apply_orders(&mut self, orders: &[WindowingOrder]) {
        for order in orders {
            match order {
                WindowingOrder::Window(order) => self.apply_window_order(order),
                WindowingOrder::Desktop(desktop) => {
                    // A server that stops monitoring the desktop, or resends it after an automatic
                    // reconnect, replaces every window ([MS-RDPERP] 3.2.5.1.8).
                    if desktop.resets_windows() {
                        self.clear_windows();
                    }
                    if let DesktopOrder::ActivelyMonitored(desktop) = desktop {
                        if let Some(z_order) = &desktop.z_order {
                            self.z_order.clone_from(z_order);
                        }
                        if let Some(active) = desktop.active_window_id {
                            self.active_window_id = (active != MonitoredDesktop::NO_ACTIVE_WINDOW).then_some(active);
                        }
                    }
                }
                WindowingOrder::NotifyIcon(_) => {}
            }
        }
    }

    fn apply_window_order(&mut self, order: &WindowOrder) {
        match &order.body {
            WindowOrderBody::Deleted => {
                if let Some(window) = self.windows.remove(&order.window_id) {
                    self.retained_bytes -= window.rgba.len();
                }
                self.z_order.retain(|id| *id != order.window_id);
                if self.active_window_id == Some(order.window_id) {
                    self.active_window_id = None;
                }
            }
            WindowOrderBody::State(state) => {
                let window = self.windows.entry(order.window_id).or_insert_with(|| RailWindow {
                    visible: true,
                    ..RailWindow::default()
                });
                window.announced = true;
                if let Some(owner) = state.owner_window_id {
                    window.owner_window_id = (owner != 0).then_some(owner);
                }
                if let Some(title) = &state.title {
                    window.title = Some(title.clone());
                }
                if let Some(size) = state.window_size {
                    window.window_size = Some((size.width, size.height));
                }
                if let Some(offset) = state.window_offset {
                    window.x = offset.x;
                    window.y = offset.y;
                }
                if let Some(show_state) = state.show_state {
                    window.visible = !matches!(show_state, ShowState::Hide | ShowState::Minimized);
                }
                if let Some(rects) = &state.window_rects {
                    window.shape = (!rects.is_empty()).then(|| rects.clone());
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
        if window.width != width || window.height != height {
            self.retained_bytes -= window.rgba.len();
            window.rgba = Vec::new();
            window.width = 0;
            window.height = 0;

            let len = usize::from(width)
                .checked_mul(usize::from(height))
                .and_then(|pixels| pixels.checked_mul(4))
                .filter(|len| self.retained_bytes.saturating_add(*len) <= MAX_RETAINED_BYTES);
            let Some(len) = len else {
                warn!(
                    window_id,
                    width,
                    height,
                    retained_bytes = self.retained_bytes,
                    "RemoteApp window pixels exceed the retained budget"
                );
                return false;
            };
            self.retained_bytes += len;
            window.rgba = vec![0; len];
            window.width = width;
            window.height = height;
        }
        self.presented = true;
        window.copy_region(region, data)
    }

    /// The windows the server announced, by ID.
    pub(crate) fn window_infos(&self) -> Vec<RailWindowInfo> {
        self.windows
            .iter()
            .filter(|(_, window)| window.announced)
            .map(|(&window_id, window)| {
                let (width, height) = window
                    .window_size
                    .unwrap_or_else(|| (u32::from(window.width), u32::from(window.height)));
                RailWindowInfo {
                    window_id,
                    owner_window_id: window.owner_window_id,
                    title: window.title.clone(),
                    x: window.x,
                    y: window.y,
                    width,
                    height,
                    visible: window.visible,
                    z_index: self
                        .z_order
                        .iter()
                        .position(|id| *id == window_id)
                        .and_then(|index| u32::try_from(index).ok()),
                    active: self.active_window_id == Some(window_id),
                }
            })
            .collect()
    }

    /// Whether the server announced `window_id` and has not deleted it.
    pub(crate) fn knows_window(&self, window_id: u32) -> bool {
        self.windows.get(&window_id).is_some_and(|window| window.announced)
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

    /// The shown windows, topmost first, with their rectangle in frame pixels, when the desktop is presented from
    /// windows; Teams call video is drawn in the window holding it.
    #[cfg(feature = "teams")]
    pub(crate) fn teams_video_windows(&self) -> Option<Vec<(u32, ironrdp_client::teams::overlay::Rect)>> {
        if !self.presented {
            return None;
        }
        let unlisted = self.windows.keys().filter(|id| !self.z_order.contains(id));
        let bottom_to_top = unlisted.chain(self.z_order.iter().rev());
        let mut windows: Vec<_> = bottom_to_top
            .filter_map(|&id| {
                let window = self.windows.get(&id).filter(|window| window.visible)?;
                let rect = ironrdp_client::teams::overlay::Rect {
                    x: i64::from(window.x),
                    y: i64::from(window.y),
                    width: u32::from(window.width),
                    height: u32::from(window.height),
                };
                Some((id, rect))
            })
            .collect();
        windows.reverse();
        Some(windows)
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

    /// Draws the window over `desktop`, only inside its window rectangles.
    fn draw(&self, desktop: &mut [u32], desktop_width: u16, desktop_height: u16) {
        let whole = [ExclusiveRectangle {
            left: 0,
            top: 0,
            right: self.width,
            bottom: self.height,
        }];
        let rects = self.shape.as_deref().unwrap_or(&whole);
        let mut spans = Vec::new();
        for row in 0..self.height {
            let y = i64::from(self.y) + i64::from(row);
            if y < 0 || y >= i64::from(desktop_height) {
                continue;
            }

            // The parts of this row inside the shape, each column once even where rectangles overlap.
            spans.clear();
            spans.extend(
                rects
                    .iter()
                    .filter(|rect| rect.top <= row && row < rect.bottom)
                    .map(|rect| (rect.left.min(self.width), rect.right.min(self.width)))
                    .filter(|(left, right)| left < right),
            );
            spans.sort_unstable();
            let mut drawn_to = 0;
            for &(left, right) in &spans {
                for column in left.max(drawn_to)..right {
                    let x = i64::from(self.x) + i64::from(column);
                    if x < 0 || x >= i64::from(desktop_width) {
                        continue;
                    }
                    let source = (usize::from(row) * usize::from(self.width) + usize::from(column)) * 4;
                    let [red, green, blue, alpha] = [
                        self.rgba[source],
                        self.rgba[source + 1],
                        self.rgba[source + 2],
                        self.rgba[source + 3],
                    ];
                    let target =
                        usize::try_from(y * i64::from(desktop_width) + x).expect("desktop pixel index fits usize");
                    desktop[target] = blend(desktop[target], red, green, blue, alpha);
                }
                drawn_to = drawn_to.max(right);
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
    use ironrdp_pdu::window::{WindowPoint, WindowSize, WindowState};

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

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1, §2.2.1.3.3.2.1
    #[test]
    fn window_infos_report_announced_windows_with_stacking_and_activity() {
        let mut desktop = RailDesktop::new(800, 600);
        desktop.apply_orders(&[
            WindowingOrder::Window(WindowOrder {
                window_id: 1,
                is_new: true,
                body: WindowOrderBody::State(Box::new(WindowState {
                    owner_window_id: Some(0),
                    title: Some("Editor".to_owned()),
                    window_offset: Some(WindowPoint { x: 10, y: 20 }),
                    window_size: Some(WindowSize {
                        width: 300,
                        height: 200,
                    }),
                    ..WindowState::default()
                })),
            }),
            WindowingOrder::Window(WindowOrder {
                window_id: 2,
                is_new: true,
                body: WindowOrderBody::State(Box::new(WindowState {
                    owner_window_id: Some(1),
                    show_state: Some(ShowState::Minimized),
                    ..WindowState::default()
                })),
            }),
            placed_at(3, 0, 0),
            WindowingOrder::Window(WindowOrder {
                window_id: 3,
                is_new: false,
                body: WindowOrderBody::Deleted,
            }),
            WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
                active_window_id: Some(1),
                z_order: Some(vec![1]),
                ..MonitoredDesktop::default()
            })),
        ]);
        // Pixels for a window no order announced.
        fill(&mut desktop, 9, 4, 4, RED);

        let infos = desktop.window_infos();

        assert_eq!(
            infos,
            [
                RailWindowInfo {
                    window_id: 1,
                    owner_window_id: None,
                    title: Some("Editor".to_owned()),
                    x: 10,
                    y: 20,
                    width: 300,
                    height: 200,
                    visible: true,
                    z_index: Some(0),
                    active: true,
                },
                RailWindowInfo {
                    window_id: 2,
                    owner_window_id: Some(1),
                    title: None,
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                    visible: false,
                    z_index: None,
                    active: false,
                },
            ]
        );
        assert!(!desktop.knows_window(3));
        assert!(!desktop.knows_window(9));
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

    // oracle: mutant a compositor that keeps windows across an auto-reconnect resend of the desktop
    #[test]
    fn a_desktop_resend_replaces_every_window() {
        // MS-RDPERP §3.2.5.1.8: with ARC_BEGAN the client discards its windows before the resend.
        let mut desktop = RailDesktop::new(2, 1);
        desktop.apply_orders(&[placed_at(1, 0, 0), placed_at(2, 1, 0)]);
        fill(&mut desktop, 1, 1, 1, RED);
        fill(&mut desktop, 2, 1, 1, BLUE);

        desktop.apply_orders(&[
            WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
                hooked: true,
                arc_began: true,
                ..MonitoredDesktop::default()
            })),
            placed_at(2, 1, 0),
        ]);
        fill(&mut desktop, 2, 1, 1, BLUE);

        let frame = desktop.compose().expect("a window has pixels");

        assert_eq!(frame.pixels, [0, 0x0000_00FF]);
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1
    #[test]
    fn a_window_is_drawn_only_inside_its_window_rectangles() {
        // WindowRects describe the window geometry in window coordinates; the holes show what is below.
        let mut desktop = RailDesktop::new(4, 1);
        desktop.apply_orders(&[
            placed_at(1, 0, 0),
            placed_at(2, 0, 0),
            WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
                z_order: Some(vec![2, 1]),
                ..MonitoredDesktop::default()
            })),
            WindowingOrder::Window(WindowOrder {
                window_id: 2,
                is_new: false,
                body: WindowOrderBody::State(Box::new(WindowState {
                    window_rects: Some(vec![
                        ExclusiveRectangle {
                            left: 0,
                            top: 0,
                            right: 2,
                            bottom: 1,
                        },
                        // Overlaps the first rectangle, so a translucent pixel there would blend twice.
                        ExclusiveRectangle {
                            left: 1,
                            top: 0,
                            right: 2,
                            bottom: 1,
                        },
                    ]),
                    ..WindowState::default()
                })),
            }),
        ]);
        fill(&mut desktop, 1, 4, 1, RED);
        fill(&mut desktop, 2, 4, 1, [0x00, 0x00, 0xFF, 0x80]);

        let frame = desktop.compose().expect("windows have pixels");

        let blended = blend(0x00FF_0000, 0x00, 0x00, 0xFF, 0x80);
        assert_eq!(frame.pixels, [blended, blended, 0x00FF_0000, 0x00FF_0000]);
    }

    // oracle: mutant a compositor that allocates window pixels without a total budget
    #[test]
    fn retained_window_pixels_stay_within_the_budget() {
        const SIDE: u16 = 4096;
        let window_bytes = usize::from(SIDE) * usize::from(SIDE) * 4;
        let fitting = u32::try_from(MAX_RETAINED_BYTES / window_bytes).expect("window count fits u32");
        let mut desktop = RailDesktop::new(1, 1);
        let region = ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };

        for window_id in 1..=fitting {
            assert!(desktop.apply_surface_pixels(u64::from(window_id), SIDE, SIDE, &region, &RED));
        }
        assert!(!desktop.apply_surface_pixels(u64::from(fitting + 1), SIDE, SIDE, &region, &RED));
        assert_eq!(desktop.retained_bytes, MAX_RETAINED_BYTES);

        // Deleting a window releases its pixels for another.
        desktop.apply_orders(&[WindowingOrder::Window(WindowOrder {
            window_id: 1,
            is_new: false,
            body: WindowOrderBody::Deleted,
        })]);
        assert!(desktop.apply_surface_pixels(u64::from(fitting + 1), SIDE, SIDE, &region, &RED));

        // A window that shrinks gives back the difference.
        assert!(desktop.apply_surface_pixels(2, 1, 1, &region, &RED));
        assert_eq!(desktop.retained_bytes, MAX_RETAINED_BYTES - window_bytes + 4);
    }

    #[test]
    fn a_reset_desktop_presents_no_windows() {
        let mut desktop = RailDesktop::new(2, 2);
        desktop.apply_orders(&[placed_at(1, 0, 0)]);
        fill(&mut desktop, 1, 2, 2, RED);

        desktop.reset();

        assert!(desktop.compose().is_none());
        assert_eq!(desktop.retained_bytes, 0);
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
