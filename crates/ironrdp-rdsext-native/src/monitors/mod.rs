//! Monitor descriptions for the monitor configuration channel.

use ironrdp_rdsext::monitor_config::pdu::{
    MonitorKey, MonitorProperty, MonitorPropertyKind, MonitorRecord, MonitorRecordKind,
};

#[cfg(windows)]
mod windows;

/// One monitor of the layout the client asks the session for, in client desktop coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutMonitor {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    /// Physical width and height in millimeters.
    pub physical_size: Option<(u32, u32)>,
    /// Desktop scale factor as a percentage, as in MS-RDPEDISP.
    pub desktop_scale_factor: Option<u32>,
    /// Device scale factor as a percentage, as in MS-RDPEDISP.
    pub device_scale_factor: Option<u32>,
}

/// A display mode a monitor supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_rate_numerator: u32,
    pub refresh_rate_denominator: u32,
}

/// A monitor as the operating system reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeMonitor {
    /// The display path that identifies the monitor across updates.
    pub key: MonitorKey,
    /// Position and size of the monitor's desktop area, in client desktop coordinates.
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub modes: Vec<DisplayMode>,
    /// Effective DPI.
    pub effective_dpi: Option<u32>,
    /// Device scale factor as a percentage.
    pub device_scale_factor: Option<u32>,
    /// Physical width and height in millimeters.
    pub physical_size: Option<(u32, u32)>,
    /// SDR white level in nits.
    pub sdr_white_level: Option<u32>,
    pub edid: Option<Vec<u8>>,
}

/// Which optional properties a description carries.
///
/// Windows App sends them only under capability version `0x00010100` and when the matching connection property is
/// set: `EnableMonitorEdid` for the EDID, `EnableMonitorHdr` for the SDR white level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DescriptionOptions {
    pub edid: bool,
    pub hdr: bool,
}

/// A monitor as the channel describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorDescription {
    pub key: MonitorKey,
    pub properties: Vec<MonitorProperty>,
}

/// Describes each monitor of `layout`, from the native monitor at the same position and size when there is one.
///
/// A layout monitor without a native match, such as a window smaller than its monitor, gets a key made of its index
/// and a description made of what the layout knows: its scale and physical size.
pub fn describe_monitors(
    layout: &[LayoutMonitor],
    native: &[NativeMonitor],
    options: DescriptionOptions,
) -> Vec<MonitorDescription> {
    layout
        .iter()
        .zip(0u32..)
        .map(|(monitor, index)| {
            let matching = native.iter().find(|native| {
                (native.left, native.top, native.width, native.height)
                    == (monitor.left, monitor.top, monitor.width, monitor.height)
            });
            match matching {
                Some(native) => describe_native(monitor, native, options),
                None => describe_layout(monitor, index),
            }
        })
        .collect()
}

/// Returns the monitors Windows reports, or none elsewhere or when the query fails.
pub fn native_monitors() -> Vec<NativeMonitor> {
    #[cfg(windows)]
    {
        match windows::enumerate() {
            Ok(monitors) => monitors,
            Err(error) => {
                tracing::debug!(%error, "Unable to enumerate the local monitors");
                Vec::new()
            }
        }
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

fn describe_native(layout: &LayoutMonitor, native: &NativeMonitor, options: DescriptionOptions) -> MonitorDescription {
    let mut properties: Vec<MonitorProperty> = native.modes.iter().copied().map(supported_mode).collect();
    let dpi_percentage = native
        .effective_dpi
        .map(|dpi| (100 * dpi + 48) / 96)
        .or(layout.desktop_scale_factor);
    let device_scale_factor = native.device_scale_factor.or(layout.device_scale_factor);
    if let Some(dpi_percentage) = dpi_percentage {
        properties.push(scale(dpi_percentage, device_scale_factor.unwrap_or(100)));
    }
    if let Some((width, height)) = native.physical_size.or(layout.physical_size) {
        properties.push(physical_size(width, height));
    }
    if options.hdr
        && let Some(nits) = native.sdr_white_level
    {
        properties.push(sdr_white_level(nits));
    }
    if options.edid
        && let Some(blob) = &native.edid
    {
        properties.push(edid(blob));
    }
    MonitorDescription {
        key: native.key,
        properties,
    }
}

fn describe_layout(layout: &LayoutMonitor, index: u32) -> MonitorDescription {
    let mut properties = Vec::new();
    if let Some(dpi_percentage) = layout.desktop_scale_factor {
        properties.push(scale(dpi_percentage, layout.device_scale_factor.unwrap_or(100)));
    }
    if let Some((width, height)) = layout.physical_size {
        properties.push(physical_size(width, height));
    }
    MonitorDescription {
        key: MonitorKey {
            adapter_id_low: 0,
            adapter_id_high: 0,
            target_id: index,
            source_id: index,
        },
        properties,
    }
}

/// Records for a full update: every monitor, added with all its properties.
pub fn full_update(monitors: &[MonitorDescription]) -> Vec<MonitorRecord> {
    monitors
        .iter()
        .map(|monitor| MonitorRecord {
            kind: MonitorRecordKind::ADDED,
            key: monitor.key,
            properties: monitor.properties.clone(),
        })
        .collect()
}

/// Records for an incremental update from `previous` to `current`, or `None` when only a full update can describe
/// `current`.
///
/// New monitors are added with all their properties, monitors that went away are removed, and the others carry the
/// properties whose kind changed: every property of that kind, so a changed list of supported modes is sent whole.
/// A changed record cannot say that a monitor lost every property of a kind, such as its EDID, so that change takes a
/// full update.
pub fn changes(previous: &[MonitorDescription], current: &[MonitorDescription]) -> Option<Vec<MonitorRecord>> {
    let mut records = Vec::new();
    for monitor in current {
        let Some(before) = previous.iter().find(|before| before.key == monitor.key) else {
            records.push(MonitorRecord {
                kind: MonitorRecordKind::ADDED,
                key: monitor.key,
                properties: monitor.properties.clone(),
            });
            continue;
        };
        if before
            .properties
            .iter()
            .any(|property| of_kind(&monitor.properties, property.kind).next().is_none())
        {
            return None;
        }
        let mut kinds: Vec<MonitorPropertyKind> = monitor.properties.iter().map(|property| property.kind).collect();
        kinds.sort_unstable();
        kinds.dedup();
        let changed: Vec<MonitorProperty> = kinds
            .into_iter()
            .filter(|kind| !of_kind(&monitor.properties, *kind).eq(of_kind(&before.properties, *kind)))
            .flat_map(|kind| of_kind(&monitor.properties, kind).cloned())
            .collect();
        if !changed.is_empty() {
            records.push(MonitorRecord {
                kind: MonitorRecordKind::CHANGED,
                key: monitor.key,
                properties: changed,
            });
        }
    }
    records.extend(
        previous
            .iter()
            .filter(|before| !current.iter().any(|monitor| monitor.key == before.key))
            .map(|before| MonitorRecord::removed(before.key)),
    );
    Some(records)
}

fn of_kind(properties: &[MonitorProperty], kind: MonitorPropertyKind) -> impl Iterator<Item = &MonitorProperty> {
    properties.iter().filter(move |property| property.kind == kind)
}

/// A supported mode property; the 8 bytes after the refresh rate, whose meaning is not known, are zero.
pub fn supported_mode(mode: DisplayMode) -> MonitorProperty {
    let mut data = Vec::with_capacity(
        4 /* Width */ + 4 /* Height */ + 4 /* Numerator */ + 4 /* Denominator */ + 8, /* Unknown */
    );
    data.extend_from_slice(&mode.width.to_le_bytes());
    data.extend_from_slice(&mode.height.to_le_bytes());
    data.extend_from_slice(&mode.refresh_rate_numerator.to_le_bytes());
    data.extend_from_slice(&mode.refresh_rate_denominator.to_le_bytes());
    data.extend_from_slice(&[0; 8]);
    MonitorProperty {
        kind: MonitorPropertyKind::SUPPORTED_MODE,
        data,
    }
}

/// A scale property: the effective DPI as a percentage of 96, and the device scale factor percentage.
pub fn scale(dpi_percentage: u32, device_scale_factor: u32) -> MonitorProperty {
    let mut data = Vec::with_capacity(4 /* DpiPercentage */ + 4 /* DeviceScaleFactor */);
    data.extend_from_slice(&dpi_percentage.to_le_bytes());
    data.extend_from_slice(&device_scale_factor.to_le_bytes());
    MonitorProperty {
        kind: MonitorPropertyKind::SCALE,
        data,
    }
}

/// A physical size property, in millimeters.
pub fn physical_size(width: u32, height: u32) -> MonitorProperty {
    let mut data = Vec::with_capacity(4 /* Width */ + 4 /* Height */);
    data.extend_from_slice(&width.to_le_bytes());
    data.extend_from_slice(&height.to_le_bytes());
    MonitorProperty {
        kind: MonitorPropertyKind::PHYSICAL_SIZE,
        data,
    }
}

/// An SDR white level property, in nits.
pub fn sdr_white_level(nits: u32) -> MonitorProperty {
    MonitorProperty {
        kind: MonitorPropertyKind::SDR_WHITE_LEVEL,
        data: nits.to_le_bytes().to_vec(),
    }
}

/// An EDID property: the value 1 Windows App writes first, then the blob.
pub fn edid(blob: &[u8]) -> MonitorProperty {
    let mut data = Vec::with_capacity(4 /* Present */ + blob.len());
    data.extend_from_slice(&1u32.to_le_bytes());
    data.extend_from_slice(blob);
    MonitorProperty {
        kind: MonitorPropertyKind::EDID,
        data,
    }
}

/// Reads the physical image size from an EDID blob, in millimeters.
///
/// Uses the first detailed timing descriptor, which gives millimeters, and falls back to the basic display
/// parameters, which give centimeters (VESA E-EDID 1.4, sections 3.6.2 and 3.10.2).
pub fn edid_physical_size(blob: &[u8]) -> Option<(u32, u32)> {
    /// Offset of the first detailed timing descriptor.
    const DESCRIPTOR: usize = 54;

    let pixel_clock = u16::from_le_bytes([*blob.get(DESCRIPTOR)?, *blob.get(DESCRIPTOR + 1)?]);
    if pixel_clock != 0 {
        let low_width = u32::from(*blob.get(DESCRIPTOR + 12)?);
        let low_height = u32::from(*blob.get(DESCRIPTOR + 13)?);
        let high = u32::from(*blob.get(DESCRIPTOR + 14)?);
        let width = ((high & 0xF0) << 4) | low_width;
        let height = ((high & 0x0F) << 8) | low_height;
        if width != 0 && height != 0 {
            return Some((width, height));
        }
    }
    let width = u32::from(*blob.get(21)?);
    let height = u32::from(*blob.get(22)?);
    (width != 0 && height != 0).then_some((width * 10, height * 10))
}
