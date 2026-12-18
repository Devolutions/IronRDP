//! RAIL positions are primary-relative, but pointer positions start at the virtual desktop's top left.

use anyhow::{Context as _, ensure};
use ironrdp_displaycontrol::pdu::{DeviceScaleFactor, DisplayControlMonitorLayout};
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_server::{ConnectionInfo, DesktopSize};

use crate::native::Bounds;

pub(crate) const MAX_DIMENSION: u16 = 8192;
pub(crate) const MAX_MONITORS: u32 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scale(u32);

impl Scale {
    pub(crate) const ONE: Self = Self(100);

    fn pair(desktop: u32, device: u32) -> Option<Self> {
        DeviceScaleFactor::from_value(device)?;
        (100..=500).contains(&desktop).then_some(Self(desktop))
    }

    pub(crate) fn percent(self) -> u32 {
        self.0
    }

    pub(crate) fn pixels(self, points: i32) -> i32 {
        let value = i64::from(points) * i64::from(self.0);
        i32::try_from((value + value.signum() * 50) / 100).unwrap_or(if points < 0 { i32::MIN } else { i32::MAX })
    }

    pub(crate) fn length(self, points: u32) -> u32 {
        u32::try_from((u64::from(points) * u64::from(self.0) + 50) / 100).unwrap_or(u32::MAX)
    }

    pub(crate) fn points(self, pixels: i32) -> i32 {
        let scale = i64::from(self.0);
        let value = i64::from(pixels) * 100;
        i32::try_from((value + value.signum() * (scale / 2)) / scale).expect("scale is at least 100 percent")
    }

    pub(crate) fn rect(self, native: Bounds) -> Bounds {
        Bounds {
            x: self.pixels(native.x),
            y: self.pixels(native.y),
            width: self.length(native.width),
            height: self.length(native.height),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Layout {
    pub(crate) monitors: Vec<Monitor>,
    scales: Vec<Scale>,
    fallback: Scale,
    pub(crate) desktop: Bounds,
    pub(crate) primary: usize,
}

impl Layout {
    pub(crate) fn single(width: u16, height: u16, scale: Scale) -> Self {
        Self {
            monitors: vec![Monitor {
                left: 0,
                top: 0,
                right: i32::from(width) - 1,
                bottom: i32::from(height) - 1,
                flags: MonitorFlags::PRIMARY,
            }],
            scales: vec![scale],
            fallback: scale,
            primary: 0,
            desktop: Bounds {
                x: 0,
                y: 0,
                width: width.into(),
                height: height.into(),
            },
        }
    }

    pub(crate) fn initial(info: &ConnectionInfo) -> anyhow::Result<Self> {
        let scale = info
            .desktop_scale_factor
            .zip(info.device_scale_factor)
            .and_then(|(desktop, device)| Scale::pair(desktop, device))
            .unwrap_or(Scale::ONE);
        let DesktopSize { width, height } = info.client_desktop_size;
        ensure!(
            (200..=MAX_DIMENSION).contains(&width) && (200..=MAX_DIMENSION).contains(&height),
            "client desktop outside supported dimensions"
        );
        if info.client_monitors.is_empty() {
            return Ok(Self::single(width, height, scale));
        }
        let scales = (0..info.client_monitors.len())
            .map(|i| {
                info.client_monitors_ex
                    .get(i)
                    .and_then(|m| Scale::pair(m.desktop_scale_factor, m.device_scale_factor))
                    .unwrap_or(scale)
            })
            .collect();
        let layout = Self::new(info.client_monitors.clone(), scales, scale)?;
        ensure!(
            layout.size() == info.client_desktop_size,
            "client monitor bounds differ from desktop size"
        );
        Ok(layout)
    }

    pub(crate) fn changed(&self, request: &DisplayControlMonitorLayout) -> anyhow::Result<Self> {
        let mut monitors = Vec::new();
        let mut scales = Vec::new();
        for entry in request.monitors() {
            let (left, top) = entry.position().context("invalid monitor position")?;
            let (width, height) = entry.dimensions();
            monitors.push(Monitor {
                left,
                top,
                right: left
                    .checked_add_unsigned(width - 1)
                    .context("monitor right edge overflow")?,
                bottom: top
                    .checked_add_unsigned(height - 1)
                    .context("monitor bottom edge overflow")?,
                flags: if entry.is_primary() {
                    MonitorFlags::PRIMARY
                } else {
                    MonitorFlags::empty()
                },
            });
            scales.push(
                entry
                    .desktop_scale_factor()
                    .zip(entry.device_scale_factor())
                    .map_or(self.fallback, |(percent, _)| Scale(percent)),
            );
        }
        Self::new(monitors, scales, self.fallback)
    }

    fn new(monitors: Vec<Monitor>, scales: Vec<Scale>, fallback: Scale) -> anyhow::Result<Self> {
        ensure!(u32::try_from(monitors.len())? <= MAX_MONITORS, "too many monitors");
        let mut primary = None;
        let (mut x, mut y, mut right, mut bottom) = (0, 0, 0, 0);
        for (i, m) in monitors.iter().enumerate() {
            ensure!(m.left <= m.right && m.top <= m.bottom, "inverted monitor");
            if m.flags.contains(MonitorFlags::PRIMARY) {
                ensure!(
                    primary.replace(i).is_none() && (m.left, m.top) == (0, 0),
                    "invalid primary monitor"
                );
            }
            x = x.min(m.left);
            y = y.min(m.top);
            right = right.max(m.right);
            bottom = bottom.max(m.bottom);
            let mut adjacent = monitors.len() == 1;
            for (j, other) in monitors.iter().enumerate().filter(|(j, _)| *j != i) {
                let dx = i64::from(m.left.max(other.left)) - i64::from(m.right.min(other.right));
                let dy = i64::from(m.top.max(other.top)) - i64::from(m.bottom.min(other.bottom));
                ensure!(0 < dx || 0 < dy, "monitors {i} and {j} overlap");
                adjacent |= dx <= 1 && dy <= 1;
            }
            ensure!(adjacent, "isolated monitor {i}");
        }
        let width = right.abs_diff(x).checked_add(1).context("desktop width overflow")?;
        let height = bottom.abs_diff(y).checked_add(1).context("desktop height overflow")?;
        ensure!(
            width <= u32::from(MAX_DIMENSION) && height <= u32::from(MAX_DIMENSION),
            "desktop too large"
        );
        Ok(Self {
            monitors,
            scales,
            fallback,
            desktop: Bounds { x, y, width, height },
            primary: primary.context("missing primary monitor")?,
        })
    }

    pub(crate) fn size(&self) -> DesktopSize {
        DesktopSize {
            width: u16::try_from(self.desktop.width).expect("validated desktop width"),
            height: u16::try_from(self.desktop.height).expect("validated desktop height"),
        }
    }

    pub(crate) fn point(&self, (x, y): (u16, u16)) -> (i32, i32) {
        (self.desktop.x + i32::from(x), self.desktop.y + i32::from(y))
    }

    pub(crate) fn scale(&self, monitor: usize) -> Scale {
        self.scales[monitor]
    }

    pub(crate) fn select(&self, rect: Bounds, current: usize) -> usize {
        let overlap = |p: i32, n: u32, lo: i32, hi: i32| {
            ((i64::from(p) + i64::from(n)).min(i64::from(hi) + 1) - i64::from(p.max(lo))).max(0)
        };
        self.monitors
            .iter()
            .enumerate()
            .max_by_key(|(i, m)| {
                let area = overlap(rect.x, rect.width, m.left, m.right) * overlap(rect.y, rect.height, m.top, m.bottom);
                (area, *i == current, *i == self.primary)
            })
            .expect("layout has a primary monitor")
            .0
    }

    pub(crate) fn reachable(&self, rect: Bounds, monitor: usize, work: Option<Bounds>) -> Bounds {
        let area = if self.monitors.len() == 1 {
            work.unwrap_or(self.desktop)
        } else {
            self.desktop
        };
        let mut placed = rect.fit_inside(area);
        let m = &self.monitors[monitor];
        if self.monitors.len() != 1
            && !self.monitors.iter().any(|screen| {
                screen.top <= placed.y
                    && placed.y <= screen.bottom
                    && placed.x <= screen.right
                    && screen.left < placed.x.saturating_add_unsigned(rect.width)
            })
        {
            placed.x = placed
                .x
                .clamp(m.left, m.right.saturating_sub_unsigned(rect.width - 1).max(m.left));
            placed.y = placed
                .y
                .clamp(m.top, m.bottom.saturating_sub_unsigned(rect.height - 1).max(m.top));
        }
        Bounds {
            x: placed.x,
            y: placed.y,
            ..rect
        }
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_displaycontrol::pdu::MonitorLayoutEntry;
    use ironrdp_pdu::gcc::{ExtendedMonitorInfo, KeyboardType, MonitorOrientation};

    use super::*;

    // oracle: reference a 1040x660 mstsc resize at 200% requests 520x330 TextEdit points.
    #[test]
    fn retina_resize_uses_points_not_hundredths_of_points() {
        let scale = Scale::pair(200, 180).unwrap();
        assert_eq!((scale.points(1040), scale.points(660)), (520, 330));
    }

    // oracle: property round-trip
    #[test]
    fn fractional_scaling_round_trips_signed_point_offsets() {
        for percent in [100, 125, 150, 175, 200, 500] {
            let scale = Scale(percent);
            for point in -8192..=8192 {
                assert_eq!(scale.points(scale.pixels(point)), point, "{percent}%");
            }
        }
    }

    // oracle: spec MS-RDPBCGR §2.2.1.3.2 and §2.2.1.3.10.1 (ignore incomplete or invalid scale pairs).
    #[test]
    fn invalid_monitor_scale_uses_the_connection_pair_or_unscaled_points() {
        let mut info = ConnectionInfo::new(0, KeyboardType::IBM_ENHANCED, String::new());
        info.client_desktop_size = DesktopSize {
            width: 1920,
            height: 1080,
        };
        info.client_monitors = Layout::single(1920, 1080, Scale::ONE).monitors;
        info.client_monitors_ex.push(ExtendedMonitorInfo {
            physical_width: 480,
            physical_height: 270,
            orientation: MonitorOrientation::Landscape,
            desktop_scale_factor: 200,
            device_scale_factor: 200,
        });
        info.desktop_scale_factor = Some(125);
        assert_eq!(Layout::initial(&info).unwrap().scale(0).length(621), 621);
        info.device_scale_factor = Some(100);
        assert_eq!(Layout::initial(&info).unwrap().scale(0).length(621), 776);
        info.client_monitors_ex[0].device_scale_factor = 180;
        assert_eq!(Layout::initial(&info).unwrap().scale(0).length(621), 1242);
    }

    // oracle: spec MS-RDPBCGR §2.2.1.3.6.1 (primary-relative inclusive bounds).
    #[test]
    fn desktop_points_include_the_space_above_and_left_of_the_primary() {
        let primary = MonitorLayoutEntry::new_primary(1920, 1080).unwrap();
        let left = MonitorLayoutEntry::new_secondary(1280, 1024)
            .unwrap()
            .with_position(-1280, -240)
            .unwrap();
        let request = DisplayControlMonitorLayout::new(&[left, primary]).unwrap();
        let layout = Layout::single(1920, 1080, Scale::ONE).changed(&request).unwrap();
        assert_eq!(layout.point((0, 0)), (-1280, -240));
        assert_eq!(layout.point((1280, 240)), (0, 0));
        assert_eq!(
            layout.size(),
            DesktopSize {
                width: 3200,
                height: 1320
            }
        );
        let gap = Bounds {
            x: 200,
            y: -220,
            width: 400,
            height: 200,
        };
        assert_eq!(layout.reachable(gap, layout.primary, None).y, 0);
    }

    // oracle: spec MS-RDPBCGR §2.2.1.3.2 (desktopWidth cannot exceed 8192).
    #[test]
    fn a_live_layout_cannot_exceed_the_desktop_limit() {
        let primary = MonitorLayoutEntry::new_primary(4096, 2160).unwrap();
        let right = MonitorLayoutEntry::new_secondary(4098, 2160)
            .unwrap()
            .with_position(4096, 0)
            .unwrap();
        let layout = DisplayControlMonitorLayout::new(&[primary, right]).unwrap();
        assert!(Layout::single(4096, 2160, Scale::ONE).changed(&layout).is_err());
    }
}
