//! The physical size sent with the desktop scale factor.
//!
//! The connector sends a physical size of zero unless given one, which [MS-RDPBCGR] 2.2.1.3.2 has the server ignore.
//! Sent zero, Windows Server 2025 reconnected a session at its previous client's scale, not the one asked for.
//! The client therefore sends the size its desktop's pixels have at the requested scale.
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/00f1da4a-ee9c-421a-852f-c19f92343d73

use ironrdp::connector;
use ironrdp::displaycontrol::pdu::{DeviceScaleFactor, MonitorLayoutEntry};
use ironrdp::pdu::gcc;

/// The smallest physical size a server honors, in millimeters.
const MIN_PHYSICAL_MM: u32 = 10;

/// The largest physical size a server honors, in millimeters.
const MAX_PHYSICAL_MM: u32 = 10_000;

/// Requests `desktop_scale_factor` in `config`, with the device scale factor that makes it valid.
///
/// The desktop's physical size at that scale goes in Client Core Data.
/// With a monitor layout, each monitor's physical size, orientation and scale also go in [Client Monitor Extended Data].
/// Call it once `config` holds the desktop size and monitor layout it connects with.
///
/// [Client Monitor Extended Data]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfaf8842-c20c-4626-bd3b-8b7d0463bc0f
pub(crate) fn set_desktop_scale_factor(config: &mut connector::Config, desktop_scale_factor: u32) {
    let device_scale_factor = DeviceScaleFactor::from_desktop_scale_factor(desktop_scale_factor).value();

    config.desktop_scale_factor = desktop_scale_factor;
    config.device_scale_factor = Some(device_scale_factor);
    config.desktop_physical_size = Some(physical_size(
        u32::from(config.desktop_size.width),
        u32::from(config.desktop_size.height),
        desktop_scale_factor,
    ));
    config.monitor_extended_layout = config
        .monitor_layout
        .as_ref()
        .map(|layout| gcc::ClientMonitorExtendedData {
            extended_monitors_info: layout
                .monitors
                .iter()
                .map(|monitor| {
                    let (width, height) = monitor_size(monitor);
                    let (physical_width, physical_height) = physical_size(width, height, desktop_scale_factor);
                    gcc::ExtendedMonitorInfo {
                        physical_width,
                        physical_height,
                        orientation: if width < height {
                            gcc::MonitorOrientation::Portrait
                        } else {
                            gcc::MonitorOrientation::Landscape
                        },
                        desktop_scale_factor,
                        device_scale_factor,
                    }
                })
                .collect(),
        });
}

/// The physical size of a Display Control monitor layout.
///
/// Returns `given`, or else the size `width` by `height` pixels have at `scale_factor`.
pub(crate) fn layout_physical_size(
    width: u32,
    height: u32,
    scale_factor: Option<u32>,
    given: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    given.or_else(|| scale_factor.map(|scale_factor| physical_size(width, height, scale_factor)))
}

/// The size in millimeters of `width` by `height` pixels at `desktop_scale_factor` percent.
///
/// An inch is 96 pixels at 100%, so a side is `pixels * 25.4 / (96 * scale / 100)` millimeters, rounded to the nearest.
/// The scale is clamped as a Display Control layout clamps it, which also keeps the divisor above zero.
/// The size is clamped into the 10 to 10,000 mm a server honors.
fn physical_size(width: u32, height: u32, desktop_scale_factor: u32) -> (u32, u32) {
    let pixels_per_100_inches = 96 * u64::from(MonitorLayoutEntry::adjust_desktop_scale_factor(desktop_scale_factor));
    let millimeters = |pixels: u32| {
        // At most u32::MAX * 2540 + 24_000, well within u64.
        let rounded = (u64::from(pixels) * 2540 + pixels_per_100_inches / 2) / pixels_per_100_inches;
        let clamped = rounded.clamp(u64::from(MIN_PHYSICAL_MM), u64::from(MAX_PHYSICAL_MM));
        u32::try_from(clamped).unwrap_or(MAX_PHYSICAL_MM)
    };
    (millimeters(width), millimeters(height))
}

/// The size in pixels of a Client Monitor Data monitor, whose bounds are inclusive.
fn monitor_size(monitor: &gcc::Monitor) -> (u32, u32) {
    let side = |low: i32, high: i32| high.abs_diff(low).saturating_add(1);
    (side(monitor.left, monitor.right), side(monitor.top, monitor.bottom))
}

#[cfg(test)]
mod tests {
    use ironrdp::displaycontrol::pdu::{DisplayControlMonitorLayout, DisplayControlPdu};

    use super::*;

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn the_physical_size_is_that_of_the_pixels_at_the_scale() {
        // oracle: reference Windows counts 96 pixels to the inch at 100%; the sizes are hand-derived
        // as pixels * 25.4 / (96 * scale / 100), rounded.
        // https://learn.microsoft.com/en-us/windows/win32/learnwin32/dpi-and-device-independent-pixels
        for (pixels, scale, expected) in [
            ((1920, 1080), 100, (508, 286)),
            ((2400, 1350), 125, (508, 286)),
            ((3840, 2160), 200, (508, 286)),
            ((1366, 768), 100, (361, 203)),
            ((1920, 1080), 125, (406, 229)),
            ((2560, 1440), 150, (452, 254)),
            ((3840, 2400), 300, (339, 212)),
        ] {
            assert_eq!(
                physical_size(pixels.0, pixels.1, scale),
                expected,
                "{pixels:?} at {scale}%"
            );
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn the_physical_size_stays_within_what_a_server_honors() {
        // oracle: spec MS-RDPBCGR §2.2.1.3.2 and MS-RDPEDISP §2.2.2.2.1 ignore a physical size outside 10 to 10,000 mm.
        assert_eq!(physical_size(0, 20, 500), (10, 10));
        assert_eq!(physical_size(40_000, u32::MAX, 100), (10_000, 10_000));
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_scale_out_of_range_is_measured_at_the_scale_display_control_sends() {
        // oracle: reference crates/ironrdp-displaycontrol/src/pdu/mod.rs - a layout's scale is sent clamped
        // into 100 to 500 by MonitorLayoutEntry::adjust_desktop_scale_factor.
        assert_eq!(physical_size(1920, 1080, 0), (508, 286));
        assert_eq!(physical_size(3840, 2160, 900), physical_size(3840, 2160, 500));
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_layout_without_a_physical_size_takes_the_one_its_scale_implies() {
        // oracle: hand-derived as in the_physical_size_is_that_of_the_pixels_at_the_scale.
        assert_eq!(layout_physical_size(1920, 1080, Some(125), None), Some((406, 229)));
        // oracle: mutant replacing a physical size the caller gave.
        assert_eq!(
            layout_physical_size(1920, 1080, Some(125), Some((300, 200))),
            Some((300, 200))
        );
        // oracle: mutant inventing a physical size for a layout without a scale.
        assert_eq!(layout_physical_size(1920, 1080, None, None), None);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_derived_physical_size_reaches_the_display_control_layout() {
        // oracle: spec MS-RDPEDISP §2.2.2.2.1 defines PhysicalWidth and PhysicalHeight, decoded as the server reads them.
        let physical = layout_physical_size(2880, 1620, Some(150), None);
        let layout = DisplayControlMonitorLayout::new_single_primary_monitor(2880, 1620, Some(150), physical).unwrap();
        let bytes = ironrdp_core::encode_vec(&DisplayControlPdu::from(layout)).unwrap();
        let DisplayControlPdu::MonitorLayout(decoded) = ironrdp_core::decode::<DisplayControlPdu>(&bytes).unwrap()
        else {
            panic!("expected a monitor layout");
        };

        assert_eq!(decoded.monitors()[0].physical_dimensions(), Some((508, 286)));
    }
}
