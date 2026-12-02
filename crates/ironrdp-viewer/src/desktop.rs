//! The local desktop that a RemoteApp session mirrors.
//!
//! RemoteApp windows are local windows, so the remote desktop has to match the local one: its
//! size spans every monitor, each monitor is advertised where it is, and the work area that
//! maximized windows fill is the local one, and the server draws for the primary monitor's scale.
//! Like mstsc and msrdc, the viewer derives all of this from the local monitors in RemoteApp mode,
//! unless the desktop size is set explicitly.

use anyhow::Context as _;
use ironrdp::client::config::ConfigBuilder;
use ironrdp::pdu::gcc::{ClientMonitorData, Monitor, MonitorFlags};
use ironrdp_rail::pdu::{ClientSystemParameter, SystemParameterRectangle};
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_SWAPBUTTON, SPI_GETDRAGFULLWINDOWS, SPI_GETKEYBOARDCUES, SPI_GETKEYBOARDPREF,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::BOOL;

/// The keyboard layout ID (KLID) of the calling thread's active keyboard layout, as the server
/// expects it in Client Core Data and Language Profile Information PDUs: `0x00000409` for US
/// English, `0x00011009` for Canadian Multilingual Standard.
pub fn keyboard_layout() -> Option<u32> {
    let mut name = [0u16; 9];
    // SAFETY: `name` holds KL_NAMELENGTH (9) characters.
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayoutNameW(&mut name) }.ok()?;
    let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    u32::from_str_radix(&String::from_utf16_lossy(&name[..length]), 16).ok()
}

/// `MONITORINFOF_PRIMARY`.
const MONITOR_PRIMARY: u32 = 0x0000_0001;

/// The local monitors and the system parameters a RemoteApp session reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalDesktop {
    /// The size of the rectangle spanning every monitor, in physical pixels.
    pub width: u16,
    pub height: u16,
    /// Every monitor, in virtual screen coordinates (the primary's top-left corner is the origin).
    pub monitors: Vec<Monitor>,
    /// The local values of the RAIL client system parameters, the primary's work area included.
    pub system_parameters: Vec<ClientSystemParameter>,
    /// The primary monitor's scale, in percent: 150 at 144 DPI.
    pub scale_factor: Option<u32>,
}

impl LocalDesktop {
    /// Reads the local monitors and system parameters.
    pub fn query() -> anyhow::Result<Self> {
        // Monitor rectangles are scaled for processes that are not DPI aware. winit makes the
        // process per-monitor aware when it starts, which is later, and setting it twice fails
        // harmlessly.
        //
        // SAFETY: No preconditions; a failure leaves the awareness unchanged.
        let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

        let monitors = local_monitors()?;
        Self::from_monitors(&monitors, host_system_parameters())
    }

    fn from_monitors(
        monitors: &[HostMonitor],
        mut system_parameters: Vec<ClientSystemParameter>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(!monitors.is_empty(), "no local monitor");

        let left = monitors.iter().map(|monitor| monitor.rect.left).min().unwrap_or(0);
        let top = monitors.iter().map(|monitor| monitor.rect.top).min().unwrap_or(0);
        let right = monitors.iter().map(|monitor| monitor.rect.right).max().unwrap_or(0);
        let bottom = monitors.iter().map(|monitor| monitor.rect.bottom).max().unwrap_or(0);
        let width = u16::try_from(right - left).context("the monitors are too wide")?;
        let height = u16::try_from(bottom - top).context("the monitors are too tall")?;

        let primary = monitors.iter().find(|monitor| monitor.primary).unwrap_or(&monitors[0]);
        // 96 DPI is 100% ([MS-RDPBCGR] 2.2.1.3.2 `desktopScaleFactor` goes from 100 to 500).
        let scale_factor = primary.dpi.map(|dpi| (dpi * 100 / 96).clamp(100, 500));
        // The primary monitor's top-left corner is the origin, so its work area is never negative.
        let work_area = primary.work;
        system_parameters.push(ClientSystemParameter::WorkArea(SystemParameterRectangle {
            left: u16::try_from(work_area.left).unwrap_or(0),
            top: u16::try_from(work_area.top).unwrap_or(0),
            right: u16::try_from(work_area.right).unwrap_or(width),
            bottom: u16::try_from(work_area.bottom).unwrap_or(height),
        }));

        let monitors = monitors
            .iter()
            .map(|monitor| Monitor {
                left: monitor.rect.left,
                top: monitor.rect.top,
                // TS_MONITOR_DEF edges are inclusive ([MS-RDPBCGR] 2.2.1.3.6.1).
                right: monitor.rect.right - 1,
                bottom: monitor.rect.bottom - 1,
                flags: if monitor.primary {
                    MonitorFlags::PRIMARY
                } else {
                    MonitorFlags::empty()
                },
            })
            .collect();

        Ok(Self {
            width,
            height,
            monitors,
            system_parameters,
            scale_factor,
        })
    }

    /// Makes the session's desktop this one, at the primary monitor's scale unless `keep_scale`.
    ///
    /// A single monitor needs no Client Monitor Data: the desktop size describes it.
    pub fn apply(self, builder: ConfigBuilder, keep_scale: bool) -> ConfigBuilder {
        // RemoteApp windows resize from their edges here, so a server may leave out the shadows
        // its windows draw around themselves ([MS-RDPERP] 2.2.2.2.2).
        let rail_flags = ironrdp_rail::pdu::ClientStatusPdu::Z_ORDER_SYNC
            | ironrdp_rail::pdu::ClientStatusPdu::POWER_DISPLAY_REQUEST
            | ironrdp_rail::pdu::ClientStatusPdu::BIDIRECTIONAL_CLOAK
            | ironrdp_rail::pdu::ClientStatusPdu::WINDOW_RESIZE_MARGIN;
        let mut builder = builder
            .with_desktop_width(self.width)
            .with_desktop_height(self.height)
            .with_rail_system_parameters(self.system_parameters)
            .with_rail_client_status_flags(rail_flags);
        if let Some(scale) = self.scale_factor.filter(|_| !keep_scale) {
            builder = builder.with_desktop_scale_factor(scale);
        }
        if self.monitors.len() > 1 {
            builder.with_monitor_layout(ClientMonitorData {
                monitors: self.monitors,
            })
        } else {
            builder
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HostMonitor {
    rect: RECT,
    work: RECT,
    primary: bool,
    /// The monitor's effective DPI, which its scale setting sets.
    dpi: Option<u32>,
}

fn local_monitors() -> anyhow::Result<Vec<HostMonitor>> {
    unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, context: LPARAM) -> BOOL {
        // SAFETY: `context` is the address of the vector below, alive for the enumeration.
        let monitors =
            unsafe { &mut *core::ptr::with_exposed_provenance_mut::<Vec<HostMonitor>>(context.0.cast_unsigned()) };
        let mut info = MONITORINFO {
            cbSize: u32::try_from(size_of::<MONITORINFO>()).expect("MONITORINFO size fits in u32"),
            ..Default::default()
        };
        // SAFETY: `info` is a writable MONITORINFO with its size set.
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            let (mut dpi_x, mut dpi_y) = (0, 0);
            // SAFETY: `monitor` comes from the enumeration, and both outputs are writable.
            let dpi = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
                .ok()
                .map(|()| dpi_x)
                .filter(|dpi| *dpi > 0);
            monitors.push(HostMonitor {
                rect: info.rcMonitor,
                work: info.rcWork,
                primary: info.dwFlags & MONITOR_PRIMARY != 0,
                dpi,
            });
        }
        BOOL::from(true)
    }

    let mut monitors = Vec::new();
    let context = LPARAM((&raw mut monitors).expose_provenance().cast_signed());
    // SAFETY: The callback only runs during the call, while `monitors` is alive.
    let enumerated = unsafe { EnumDisplayMonitors(None, None, Some(collect), context) };
    anyhow::ensure!(enumerated.as_bool(), "unable to enumerate the local monitors");
    Ok(monitors)
}

/// The local values of the system parameters the RAIL client reports by default.
fn host_system_parameters() -> Vec<ClientSystemParameter> {
    vec![
        ClientSystemParameter::FullWindowDrag(spi_flag(SPI_GETDRAGFULLWINDOWS).unwrap_or(false)),
        ClientSystemParameter::KeyboardCues(spi_flag(SPI_GETKEYBOARDCUES).unwrap_or(false)),
        ClientSystemParameter::KeyboardPreference(spi_flag(SPI_GETKEYBOARDPREF).unwrap_or(false)),
        // SAFETY: No preconditions.
        ClientSystemParameter::MouseButtonSwap(unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0),
    ]
}

fn spi_flag(action: windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_ACTION) -> Option<bool> {
    let mut value = BOOL::default();
    // SAFETY: These actions write a BOOL to the buffer.
    unsafe {
        SystemParametersInfoW(
            action,
            0,
            Some((&raw mut value).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()
    .map(|()| value.as_bool())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn single_monitor_desktop_is_the_monitor_with_its_work_area() {
        let desktop = LocalDesktop::from_monitors(
            &[HostMonitor {
                rect: rect(0, 0, 1920, 1200),
                work: rect(0, 0, 1920, 1140),
                primary: true,
                dpi: Some(192),
            }],
            Vec::new(),
        )
        .unwrap();

        assert_eq!((desktop.width, desktop.height), (1920, 1200));
        assert_eq!(desktop.scale_factor, Some(200));
        assert_eq!(
            desktop.system_parameters,
            [ClientSystemParameter::WorkArea(SystemParameterRectangle {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1140,
            })]
        );
        assert_eq!(desktop.monitors.len(), 1);
        assert_eq!((desktop.monitors[0].right, desktop.monitors[0].bottom), (1919, 1199));
    }

    #[test]
    fn desktop_spans_monitors_left_of_the_primary() {
        let desktop = LocalDesktop::from_monitors(
            &[
                HostMonitor {
                    rect: rect(0, 0, 2560, 1440),
                    work: rect(0, 0, 2560, 1392),
                    primary: true,
                    dpi: Some(144),
                },
                HostMonitor {
                    rect: rect(-1920, 200, 0, 1280),
                    work: rect(-1920, 200, 0, 1280),
                    primary: false,
                    dpi: Some(96),
                },
            ],
            Vec::new(),
        )
        .unwrap();

        assert_eq!((desktop.width, desktop.height), (4480, 1440));
        assert_eq!(desktop.scale_factor, Some(150));
        assert!(desktop.monitors[0].flags.contains(MonitorFlags::PRIMARY));
        assert_eq!(desktop.monitors[1].left, -1920);
        assert_eq!(
            desktop.system_parameters,
            [ClientSystemParameter::WorkArea(SystemParameterRectangle {
                left: 0,
                top: 0,
                right: 2560,
                bottom: 1392,
            })]
        );
    }
}
