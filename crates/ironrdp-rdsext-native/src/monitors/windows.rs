//! Monitor enumeration through the Windows display configuration API.

use std::io;

use ironrdp_rdsext::monitor_config::pdu::MonitorKey;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, POINT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsW, MONITOR_DEFAULTTONULL, MonitorFromPoint,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_BINARY, RegGetValueW};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::GetScaleFactorForMonitor;
use windows::core::PCWSTR;

use super::{DisplayMode, NativeMonitor, edid_physical_size};

/// Largest EDID Windows App reads from a monitor's registry key.
const MAX_EDID_SIZE: usize = 32_768;

/// Returns every active display path as a monitor.
pub(super) fn enumerate() -> io::Result<Vec<NativeMonitor>> {
    let (paths, modes) = query_active_paths()?;
    Ok(paths
        .iter()
        .filter_map(|path| {
            // SAFETY: Without `QDC_VIRTUAL_MODE_AWARE`, the union holds `modeInfoIdx`.
            let mode_index = usize::try_from(unsafe { path.sourceInfo.Anonymous.modeInfoIdx }).ok()?;
            let mode = modes.get(mode_index)?;
            if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                return None;
            }
            // SAFETY: `infoType` says the union holds a source mode.
            let source_mode = unsafe { mode.Anonymous.sourceMode };
            Some(describe_path(path, source_mode))
        })
        .collect())
}

fn query_active_paths() -> io::Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    loop {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        // SAFETY: Both counts are valid out pointers.
        let status =
            unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &raw mut path_count, &raw mut mode_count) };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status.0.cast_signed()));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); usize::try_from(path_count).unwrap_or_default()];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); usize::try_from(mode_count).unwrap_or_default()];
        // SAFETY: The arrays hold as many elements as the counts say.
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &raw mut path_count,
                paths.as_mut_ptr(),
                &raw mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        // The configuration changed between the two calls.
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status.0.cast_signed()));
        }
        paths.truncate(usize::try_from(path_count).unwrap_or_default());
        modes.truncate(usize::try_from(mode_count).unwrap_or_default());
        return Ok((paths, modes));
    }
}

fn describe_path(
    path: &DISPLAYCONFIG_PATH_INFO,
    source_mode: windows::Win32::Devices::Display::DISPLAYCONFIG_SOURCE_MODE,
) -> NativeMonitor {
    let target = path.targetInfo;
    let key = MonitorKey {
        adapter_id_low: target.adapterId.LowPart,
        adapter_id_high: target.adapterId.HighPart,
        target_id: target.id,
        source_id: path.sourceInfo.id,
    };

    let mut source_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    let source_name = device_info(
        &mut source_name,
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        path.sourceInfo.adapterId,
        path.sourceInfo.id,
    )
    .then_some(source_name.viewGdiDeviceName);

    let mut target_name = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
    let edid = device_info(
        &mut target_name,
        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        target.adapterId,
        target.id,
    )
    .then(|| read_edid(&target_name.monitorDevicePath))
    .flatten();

    let mut white_level = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
    // The level is a multiplier of 80 nits, in thousandths.
    let sdr_white_level = device_info(
        &mut white_level,
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
        target.adapterId,
        target.id,
    )
    .then(|| white_level.SDRWhiteLevel * 80 / 1000);

    let (effective_dpi, device_scale_factor) = monitor_scale(source_mode.position.x, source_mode.position.y);

    NativeMonitor {
        key,
        left: source_mode.position.x,
        top: source_mode.position.y,
        width: source_mode.width,
        height: source_mode.height,
        modes: source_name.as_ref().map(display_modes).unwrap_or_default(),
        effective_dpi,
        device_scale_factor,
        physical_size: edid.as_deref().and_then(edid_physical_size),
        sdr_white_level,
        edid,
    }
}

/// A `DisplayConfigGetDeviceInfo` request packet, which starts with its header.
///
/// # Safety
///
/// The type is `#[repr(C)]` and starts with a `DISPLAYCONFIG_DEVICE_INFO_HEADER`.
unsafe trait DeviceInfoPacket: Sized {
    fn header(&mut self) -> &mut DISPLAYCONFIG_DEVICE_INFO_HEADER;
}

// SAFETY: Each packet is `#[repr(C)]` and starts with its header.
unsafe impl DeviceInfoPacket for DISPLAYCONFIG_SOURCE_DEVICE_NAME {
    fn header(&mut self) -> &mut DISPLAYCONFIG_DEVICE_INFO_HEADER {
        &mut self.header
    }
}

// SAFETY: As above.
unsafe impl DeviceInfoPacket for DISPLAYCONFIG_TARGET_DEVICE_NAME {
    fn header(&mut self) -> &mut DISPLAYCONFIG_DEVICE_INFO_HEADER {
        &mut self.header
    }
}

// SAFETY: As above.
unsafe impl DeviceInfoPacket for DISPLAYCONFIG_SDR_WHITE_LEVEL {
    fn header(&mut self) -> &mut DISPLAYCONFIG_DEVICE_INFO_HEADER {
        &mut self.header
    }
}

/// Fills `packet` with `DisplayConfigGetDeviceInfo`, and returns whether the call succeeded.
fn device_info<P: DeviceInfoPacket>(
    packet: &mut P,
    kind: DISPLAYCONFIG_DEVICE_INFO_TYPE,
    adapter_id: windows::Win32::Foundation::LUID,
    id: u32,
) -> bool {
    let size = u32::try_from(size_of::<P>()).unwrap_or(u32::MAX);
    let header = packet.header();
    header.r#type = kind;
    header.size = size;
    header.adapterId = adapter_id;
    header.id = id;
    // SAFETY: The header starts a packet of `size` bytes, as `DeviceInfoPacket` guarantees.
    unsafe { DisplayConfigGetDeviceInfo(header) == 0 }
}

/// Returns the effective DPI and the device scale factor of the monitor at a point.
fn monitor_scale(x: i32, y: i32) -> (Option<u32>, Option<u32>) {
    // SAFETY: No preconditions.
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL) };
    if monitor.is_invalid() {
        return (None, None);
    }
    let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
    // SAFETY: `monitor` is a monitor handle and both DPIs are valid out pointers.
    let dpi = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y) }
        .ok()
        .map(|()| dpi_x);
    // SAFETY: `monitor` is a monitor handle.
    let scale = unsafe { GetScaleFactorForMonitor(monitor) }
        .ok()
        .and_then(|scale| u32::try_from(scale.0).ok());
    (dpi, scale)
}

/// Returns the distinct modes `EnumDisplaySettingsW` lists for a GDI device.
fn display_modes(device_name: &[u16; 32]) -> Vec<DisplayMode> {
    let mut modes = Vec::new();
    for index in 0u32.. {
        let mut mode = DEVMODEW {
            dmSize: u16::try_from(size_of::<DEVMODEW>()).unwrap_or(u16::MAX),
            ..Default::default()
        };
        // SAFETY: `device_name` is NUL-terminated within its array and `mode` is sized for the call.
        let found = unsafe {
            EnumDisplaySettingsW(
                PCWSTR(device_name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &raw mut mode,
            )
        };
        if !found.as_bool() {
            break;
        }
        // Frequencies 0 and 1 stand for the hardware's default.
        if mode.dmDisplayFrequency <= 1 {
            continue;
        }
        modes.push(DisplayMode {
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            refresh_rate_numerator: mode.dmDisplayFrequency,
            refresh_rate_denominator: 1,
        });
    }
    modes.sort_unstable();
    modes.dedup();
    modes
}

/// Reads the EDID blob from the registry key of the monitor with the device interface path `device_path`.
///
/// `\\?\DISPLAY#GSM5B08#5&1a2b&0&UID4352#{e6f07b5f-...}` has its key under
/// `HKLM\SYSTEM\CurrentControlSet\Enum\DISPLAY\GSM5B08\5&1a2b&0&UID4352\Device Parameters`.
fn read_edid(device_path: &[u16; 128]) -> Option<Vec<u8>> {
    let length = device_path
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(device_path.len());
    let path = String::from_utf16(device_path.get(..length)?).ok()?;
    let instance = path.strip_prefix(r"\\?\")?.rsplit_once('#')?.0.replace('#', r"\");
    let key: Vec<u16> = format!(r"SYSTEM\CurrentControlSet\Enum\{instance}\Device Parameters")
        .encode_utf16()
        .chain(core::iter::once(0))
        .collect();
    let value: Vec<u16> = "EDID".encode_utf16().chain(core::iter::once(0)).collect();

    let mut blob = vec![0u8; MAX_EDID_SIZE];
    let mut size = u32::try_from(blob.len()).unwrap_or(u32::MAX);
    // SAFETY: `key` and `value` are NUL-terminated, and `blob` holds `size` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_BINARY,
            None,
            Some(blob.as_mut_ptr().cast()),
            Some(&raw mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    blob.truncate(usize::try_from(size).ok()?);
    (!blob.is_empty()).then_some(blob)
}
