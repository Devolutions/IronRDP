//! Local time zone of the operating system, sent for time zone redirection.
//!
//! The Client Info PDU carries it as [2.2.1.11.1.1.1.1] "Time Zone Information (TS_TIME_ZONE_INFORMATION)", and names
//! the Windows time zone in the `dynamicDSTTimeZoneKeyName` field of [2.2.1.11.1.1.1] "Extended Info Packet
//! (TS_EXTENDED_INFO_PACKET)".
//!
//! [2.2.1.11.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/05ada9e4-a468-494b-8694-eb806a0ecc89
//! [2.2.1.11.1.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/526ed635-d7a9-4d3c-bbe1-4e3fb17585f4

// Windows reads the rules from Win32, so it converts only the transitions it reports.
#[cfg_attr(
    all(windows, not(feature = "__test")),
    expect(dead_code, reason = "Windows needs only the day-in-month conversion")
)]
pub mod rules;

use ironrdp_pdu::rdp::client_info::{DynamicTimeZone, TimezoneInfo};
use tracing::debug;

/// Reads the local time zone of the operating system.
///
/// Returns `None` when it cannot be determined.
pub(crate) fn local_time_zone() -> Option<(TimezoneInfo, Option<DynamicTimeZone>)> {
    // UNTESTED: The operating system must report the zone set on the machine; tests only cover the conversions that follow.
    let time_zone = imp::local_time_zone();
    match &time_zone {
        Some((timezone_info, dynamic_time_zone)) => {
            debug!(?timezone_info, ?dynamic_time_zone, "Read the local time zone");
        }
        None => debug!("Could not read the local time zone"),
    }
    time_zone
}

#[cfg(all(windows, feature = "__test"))]
pub use imp::convert;
#[cfg(all(unix, feature = "__test"))]
pub use imp::time_zone_from_tz;

#[cfg(windows)]
mod imp {
    use super::rules;
    use ironrdp_pdu::rdp::client_info::{
        DayOfWeek, DayOfWeekOccurrence, DynamicTimeZone, Month, OptionalSystemTime, SystemTime, TimezoneInfo,
    };
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::Time::{
        DYNAMIC_TIME_ZONE_INFORMATION, GetDynamicTimeZoneInformation, TIME_ZONE_ID_INVALID,
    };

    pub(super) fn local_time_zone() -> Option<(TimezoneInfo, Option<DynamicTimeZone>)> {
        let mut info = DYNAMIC_TIME_ZONE_INFORMATION::default();
        // SAFETY: `info` is a valid, writable `DYNAMIC_TIME_ZONE_INFORMATION` for the duration of the call.
        if unsafe { GetDynamicTimeZoneInformation(&mut info) } == TIME_ZONE_ID_INVALID {
            return None;
        }

        Some(convert(&info))
    }

    /// Converts the time zone Windows reports into the time zone of the Client Info PDU, [2.2.1.11.1.1.1.1] "Time
    /// Zone Information (TS_TIME_ZONE_INFORMATION)", and its key name.
    ///
    /// [2.2.1.11.1.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/526ed635-d7a9-4d3c-bbe1-4e3fb17585f4
    pub fn convert(info: &DYNAMIC_TIME_ZONE_INFORMATION) -> (TimezoneInfo, Option<DynamicTimeZone>) {
        // A zone with daylight saving time needs both transitions, so it is sent without daylight saving time when
        // either one cannot be converted.
        let (standard_date, daylight_date, daylight_bias) =
            match (transition(&info.StandardDate), transition(&info.DaylightDate)) {
                (Some(standard_date), Some(daylight_date)) => {
                    (Some(standard_date), Some(daylight_date), info.DaylightBias)
                }
                _ => (None, None, 0),
            };
        let timezone_info = TimezoneInfo {
            bias: info.Bias,
            standard_name: utf16_name(&info.StandardName).into(),
            standard_date: OptionalSystemTime(standard_date),
            standard_bias: info.StandardBias,
            daylight_name: utf16_name(&info.DaylightName).into(),
            daylight_date: OptionalSystemTime(daylight_date),
            daylight_bias,
        };
        let key_name = utf16_name(&info.TimeZoneKeyName);
        let dynamic_time_zone = (!key_name.is_empty()).then_some(DynamicTimeZone {
            key_name: key_name.into(),
            daylight_time_disabled: info.DynamicDaylightTimeDisabled,
        });

        (timezone_info, dynamic_time_zone)
    }

    fn utf16_name(name: &[u16]) -> String {
        let length = name.iter().position(|&unit| unit == 0).unwrap_or(name.len());
        String::from_utf16_lossy(name.get(..length).unwrap_or_default())
    }

    /// Converts a transition into day-in-month format, the only one the `StandardDate` and `DaylightDate` fields of
    /// [2.2.1.11.1.1.1.1] "Time Zone Information (TS_TIME_ZONE_INFORMATION)" can carry.
    ///
    /// A transition on an absolute date, with a nonzero year, is stated as the weekday it falls on.
    /// A zone without daylight saving time has an all-zero transition, which converts to no transition.
    ///
    /// [2.2.1.11.1.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/526ed635-d7a9-4d3c-bbe1-4e3fb17585f4
    fn transition(time: &SYSTEMTIME) -> Option<SystemTime> {
        let (month, day_of_week, day) = if time.wYear == 0 {
            (
                Month::try_from(time.wMonth).ok()?,
                DayOfWeek::try_from(time.wDayOfWeek).ok()?,
                DayOfWeekOccurrence::try_from(time.wDay).ok()?,
            )
        } else {
            rules::day_in_month_date(time.wYear, time.wMonth, time.wDay)?
        };

        Some(SystemTime {
            month,
            day_of_week,
            day,
            hour: time.wHour,
            minute: time.wMinute,
            second: time.wSecond,
            milliseconds: time.wMilliseconds,
        })
    }
}

#[cfg(unix)]
mod imp {
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::{env, fs};

    use super::rules;
    use ironrdp_pdu::rdp::client_info::{DynamicTimeZone, TimezoneInfo};

    const LOCALTIME_PATH: &str = "/etc/localtime";
    const TIMEZONE_NAME_PATH: &str = "/etc/timezone";
    const DEFAULT_ZONEINFO_DIR: &str = "/usr/share/zoneinfo";
    const UTC_NAME: &str = "Etc/UTC";
    const UTC_POSIX_TZ: &str = "UTC0";

    /// Rules of a time zone, from a TZif file or a POSIX TZ string.
    enum ZoneRules {
        Tzif(Vec<u8>),
        PosixTz(String),
    }

    pub(super) fn local_time_zone() -> Option<(TimezoneInfo, Option<DynamicTimeZone>)> {
        time_zone_from_tz(
            env::var("TZ").ok().as_deref(),
            Path::new(LOCALTIME_PATH),
            Path::new(TIMEZONE_NAME_PATH),
        )
    }

    /// Reads the zone a `TZ` value selects, or the system zone when `TZ` is unset.
    ///
    /// The system zone is the TZif file `localtime`, `/etc/localtime` on the system, named by the target of its
    /// symbolic link or, failing that, by the file `timezone_name`, `/etc/timezone` on the system.
    /// As in the C library, an empty `TZ` selects UTC.
    /// Another value names a zoneinfo file, relative to the zoneinfo directory or absolute, optionally after a `:`.
    /// A value that names no file is a POSIX TZ string itself.
    pub fn time_zone_from_tz(
        tz: Option<&str>,
        localtime: &Path,
        timezone_name: &Path,
    ) -> Option<(TimezoneInfo, Option<DynamicTimeZone>)> {
        let (iana_name, rules) = match tz {
            None => from_system(localtime, timezone_name)?,
            Some("") => (Some(UTC_NAME.to_owned()), ZoneRules::PosixTz(UTC_POSIX_TZ.to_owned())),
            Some(tz) => {
                let tz = tz.strip_prefix(':').unwrap_or(tz);
                let path = if tz.starts_with('/') {
                    PathBuf::from(tz)
                } else {
                    let zoneinfo_dir =
                        env::var_os("TZDIR").map_or_else(|| PathBuf::from(DEFAULT_ZONEINFO_DIR), PathBuf::from);
                    zoneinfo_dir.join(tz)
                };

                match fs::read(&path) {
                    Ok(tzif) => (
                        rules::iana_name_from_zoneinfo_path(tz).map(str::to_owned),
                        ZoneRules::Tzif(tzif),
                    ),
                    Err(_) => (None, ZoneRules::PosixTz(tz.to_owned())),
                }
            }
        };
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;

        let windows_id = iana_name.as_deref().and_then(rules::windows_zone_id);
        let timezone_info = match &rules {
            ZoneRules::Tzif(tzif) => rules::timezone_info_from_tzif(tzif, windows_id, now)?,
            ZoneRules::PosixTz(posix_tz) => rules::timezone_info_from_posix_tz(posix_tz, windows_id, now)?,
        };
        let dynamic_time_zone = windows_id.map(|id| DynamicTimeZone {
            key_name: id.into(),
            daylight_time_disabled: false,
        });

        Some((timezone_info, dynamic_time_zone))
    }

    /// Reads the system zone from `localtime`, named by its symbolic link target or, failing that, by `timezone_name`.
    fn from_system(localtime: &Path, timezone_name: &Path) -> Option<(Option<String>, ZoneRules)> {
        let tzif = fs::read(localtime).ok()?;
        let iana_name = fs::read_link(localtime)
            .ok()
            .as_deref()
            .and_then(Path::to_str)
            .and_then(rules::iana_name_from_zoneinfo_path)
            .map(str::to_owned)
            .or_else(|| {
                let name = fs::read_to_string(timezone_name).ok()?;
                let name = name.trim();
                (!name.is_empty()).then(|| name.to_owned())
            });

        Some((iana_name, ZoneRules::Tzif(tzif)))
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    use ironrdp_pdu::rdp::client_info::{DynamicTimeZone, TimezoneInfo};

    pub(super) fn local_time_zone() -> Option<(TimezoneInfo, Option<DynamicTimeZone>)> {
        None
    }
}
