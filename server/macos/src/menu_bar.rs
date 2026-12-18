use super::RemoteWindow;
use crate::geometry::{Layout, MAX_DIMENSION, Scale};
use crate::native::menu::{MenuBar, Strip};
use crate::native::{Bounds, Capture, NativeWindow};

// Synthetic window ID outside CoreGraphics and other local synthetic windows.
pub(super) const WINDOW_ID: u32 = 0x7F00_0002;

pub(super) struct MenuBarWindow {
    pub(super) window: NativeWindow,
    pub(super) monitor: usize,
    pub(super) scale: Scale,
    pub(super) strip: Strip,
    pub(super) dirty: bool,
}

impl MenuBarWindow {
    pub(super) fn sync(
        slot: &mut Option<Self>,
        menu: Option<&MenuBar>,
        monitor: usize,
        layout: &Layout,
        work: Option<Bounds>,
        local_focus: bool,
    ) {
        let Some(menu) = menu.filter(|bar| !local_focus && !bar.items.is_empty()) else {
            *slot = None;
            return;
        };
        let monitor = if monitor < layout.monitors.len() {
            monitor
        } else {
            layout.primary
        };
        let scale = layout.scale(monitor);
        let screen = &layout.monitors[monitor];
        let monitor_bounds = Bounds {
            x: screen.left,
            y: screen.top,
            width: screen.right.abs_diff(screen.left) + 1,
            height: screen.bottom.abs_diff(screen.top) + 1,
        };
        let area = if monitor == layout.primary {
            work.map_or(monitor_bounds, |w| w.fit_inside(monitor_bounds))
        } else {
            monitor_bounds
        };
        let max_width = area.width.min(u32::from(MAX_DIMENSION)).max(1);
        let min_width = scale.length(80).min(max_width);
        let content_width = menu
            .items
            .iter()
            .fold(0u32, |acc, item| acc.saturating_add(scale.length(item.width.max(24))));
        let width = content_width.clamp(min_width, max_width);
        let layer = i64::from(objc2_core_graphics::kCGMainMenuWindowLevel);

        if let Some(current) = slot.as_mut()
            && current.strip.matches(menu, width, scale)
        {
            let bounds = Bounds {
                x: area.x,
                y: area.y,
                width,
                height: current.strip.height,
            };
            current.monitor = monitor;
            current.scale = scale;
            current.window.bounds = bounds;
            return;
        }

        let strip = Strip::new(menu, width, scale);
        let bounds = Bounds {
            x: area.x,
            y: area.y,
            width,
            height: strip.height,
        };
        *slot = Some(Self {
            window: NativeWindow {
                id: WINDOW_ID,
                pid: 0,
                owner: None,
                layer,
                bounds,
                minimized: false,
                title: None,
            },
            monitor,
            scale,
            strip,
            dirty: true,
        });
    }

    pub(super) fn capture(&mut self, window: &mut RemoteWindow) -> anyhow::Result<Option<Capture>> {
        if window.cloaked() {
            return Ok(None);
        }
        if !self.dirty && window.surface.is_some() {
            return Ok(window.pending_frame.take());
        }
        let bgra = self.strip.render()?;
        self.dirty = false;
        window.pending_frame = None;
        let Bounds { width, height, .. } = self.window.bounds;
        Ok(Some(Capture {
            id: WINDOW_ID,
            width,
            height,
            bgra,
        }))
    }

    pub(super) fn hit(&self, (x, y): (i32, i32)) -> Option<usize> {
        let bounds = self.window.bounds;
        let rx = x - bounds.x;
        let ry = y - bounds.y;
        if rx < 0 || ry < 0 || bounds.width <= rx.unsigned_abs() || bounds.height <= ry.unsigned_abs() {
            return None;
        }
        self.strip.labels.iter().position(|label| {
            label.x <= rx
                && rx < label.x.saturating_add_unsigned(label.width)
                && label.y <= ry
                && ry < label.y.saturating_add_unsigned(label.height)
        })
    }

    pub(super) fn place_dropdown(&self, child: &NativeWindow, layout: &Layout, work: Option<Bounds>) -> Option<Bounds> {
        if !child.is_menu() || child.pid != self.strip.menu.pid {
            return None;
        }
        let (index, root) = self.strip.menu.selected?;
        let label = *self.strip.labels.get(index)?;
        let bar = self.window.bounds;
        let x = bar.x.saturating_add(label.x);
        let y = bar.y.saturating_add(label.y);
        let mut origin = self.scale.rect(root);
        origin.x = x;
        origin.y = y.saturating_add_unsigned(label.height);
        origin = layout.reachable(origin, self.monitor, work);
        // Clamping a tall menu upward can put a command under the pointer that opened it.
        if origin.y < y.saturating_add_unsigned(label.height) {
            let above = y.saturating_sub_unsigned(origin.height);
            let right = x.saturating_add_unsigned(label.width);
            let left = x.saturating_sub_unsigned(origin.width);
            for (cx, cy) in [(origin.x, above), (right, origin.y), (left, origin.y)] {
                let candidate = Bounds { x: cx, y: cy, ..origin };
                if layout.reachable(candidate, self.monitor, work) == candidate {
                    origin = candidate;
                    break;
                }
            }
        }
        let mut bounds = self.scale.rect(child.bounds);
        bounds.x = origin
            .x
            .saturating_add(self.scale.pixels(child.bounds.x.saturating_sub(root.x)));
        bounds.y = origin
            .y
            .saturating_add(self.scale.pixels(child.bounds.y.saturating_sub(root.y)));
        Some(layout.reachable(bounds, self.monitor, work))
    }
}
