//! Local time zone of the operating system, sent for time zone redirection.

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

#[cfg(windows)]
mod imp {
    use ironrdp_connector::timezone;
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

    /// Converts the time zone Windows reports into the time zone of the Client Info PDU.
    pub(super) fn convert(info: &DYNAMIC_TIME_ZONE_INFORMATION) -> (TimezoneInfo, Option<DynamicTimeZone>) {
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
            standard_name: utf16_name(&info.StandardName),
            standard_date: OptionalSystemTime(standard_date),
            standard_bias: info.StandardBias,
            daylight_name: utf16_name(&info.DaylightName),
            daylight_date: OptionalSystemTime(daylight_date),
            daylight_bias,
        };
        let key_name = utf16_name(&info.TimeZoneKeyName);
        let dynamic_time_zone = (!key_name.is_empty()).then_some(DynamicTimeZone {
            key_name,
            daylight_time_disabled: info.DynamicDaylightTimeDisabled,
        });

        (timezone_info, dynamic_time_zone)
    }

    fn utf16_name(name: &[u16]) -> String {
        let length = name.iter().position(|&unit| unit == 0).unwrap_or(name.len());
        String::from_utf16_lossy(name.get(..length).unwrap_or_default())
    }

    /// Converts a transition into day-in-month format, the only one the Client Info PDU can carry.
    ///
    /// A transition on an absolute date, with a nonzero year, is stated as the weekday it falls on.
    /// A zone without daylight saving time has an all-zero transition, which converts to no transition.
    fn transition(time: &SYSTEMTIME) -> Option<SystemTime> {
        let (month, day_of_week, day) = if time.wYear == 0 {
            (
                Month::try_from(time.wMonth).ok()?,
                DayOfWeek::try_from(time.wDayOfWeek).ok()?,
                DayOfWeekOccurrence::try_from(time.wDay).ok()?,
            )
        } else {
            timezone::day_in_month_date(time.wYear, time.wMonth, time.wDay)?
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

    use ironrdp_connector::timezone;
    use ironrdp_pdu::rdp::client_info::{DynamicTimeZone, TimezoneInfo};

    const LOCALTIME_PATH: &str = "/etc/localtime";
    const TIMEZONE_NAME_PATH: &str = "/etc/timezone";
    const DEFAULT_ZONEINFO_DIR: &str = "/usr/share/zoneinfo";

    pub(super) fn local_time_zone() -> Option<(TimezoneInfo, Option<DynamicTimeZone>)> {
        let (iana_name, posix_tz) = match env::var("TZ") {
            Ok(tz) if !tz.is_empty() => from_tz_variable(&tz)?,
            _ => from_system()?,
        };
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;

        let windows_id = iana_name.as_deref().and_then(timezone::windows_zone_id);
        let timezone_info = timezone::timezone_info_from_posix_tz(&posix_tz, windows_id, now)?;
        let dynamic_time_zone = windows_id.map(|id| DynamicTimeZone {
            key_name: id.to_owned(),
            daylight_time_disabled: false,
        });

        Some((timezone_info, dynamic_time_zone))
    }

    /// Reads the zone a `TZ` value selects, as its IANA name, when known, and its POSIX TZ string.
    ///
    /// The value names a zoneinfo file, relative to the zoneinfo directory or absolute, optionally after a `:`.
    /// A value that names no file is a POSIX TZ string itself.
    fn from_tz_variable(tz: &str) -> Option<(Option<String>, String)> {
        let tz = tz.strip_prefix(':').unwrap_or(tz);
        let path = if tz.starts_with('/') {
            PathBuf::from(tz)
        } else {
            let zoneinfo_dir = env::var_os("TZDIR").map_or_else(|| PathBuf::from(DEFAULT_ZONEINFO_DIR), PathBuf::from);
            zoneinfo_dir.join(tz)
        };
        let iana_name = timezone::iana_name_from_zoneinfo_path(tz);

        match fs::read(&path) {
            Ok(tzif) => Some((
                iana_name.map(str::to_owned),
                timezone::posix_tz_from_tzif(&tzif)?.to_owned(),
            )),
            Err(_) => Some((None, tz.to_owned())),
        }
    }

    /// Reads the system zone from `/etc/localtime`, named by its symbolic link target or, failing that, by
    /// `/etc/timezone`.
    fn from_system() -> Option<(Option<String>, String)> {
        let tzif = fs::read(LOCALTIME_PATH).ok()?;
        let iana_name = fs::read_link(LOCALTIME_PATH)
            .ok()
            .as_deref()
            .and_then(Path::to_str)
            .and_then(timezone::iana_name_from_zoneinfo_path)
            .map(str::to_owned)
            .or_else(|| {
                let name = fs::read_to_string(TIMEZONE_NAME_PATH).ok()?;
                let name = name.trim();
                (!name.is_empty()).then(|| name.to_owned())
            });

        Some((iana_name, timezone::posix_tz_from_tzif(&tzif)?.to_owned()))
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    use ironrdp_pdu::rdp::client_info::{DynamicTimeZone, TimezoneInfo};

    pub(super) fn local_time_zone() -> Option<(TimezoneInfo, Option<DynamicTimeZone>)> {
        None
    }
}

#[cfg(all(test, windows))]
mod tests {
    use ironrdp_pdu::rdp::client_info::{
        DayOfWeek, DayOfWeekOccurrence, DynamicTimeZone, Month, OptionalSystemTime, SystemTime, TimezoneInfo,
    };
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION;

    use super::imp::convert;

    fn utf16<const N: usize>(name: &str) -> [u16; N] {
        let mut buffer = [0; N];
        for (unit, slot) in name.encode_utf16().zip(buffer.iter_mut()) {
            *slot = unit;
        }
        buffer
    }

    fn system_time(year: u16, month: u16, day_of_week: u16, day: u16, hour: u16) -> SYSTEMTIME {
        SYSTEMTIME {
            wYear: year,
            wMonth: month,
            wDayOfWeek: day_of_week,
            wDay: day,
            wHour: hour,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        }
    }

    fn eastern(standard_date: SYSTEMTIME, daylight_date: SYSTEMTIME) -> DYNAMIC_TIME_ZONE_INFORMATION {
        DYNAMIC_TIME_ZONE_INFORMATION {
            Bias: 300,
            StandardName: utf16("Eastern Standard Time"),
            StandardDate: standard_date,
            StandardBias: 0,
            DaylightName: utf16("Eastern Daylight Time"),
            DaylightDate: daylight_date,
            DaylightBias: -60,
            TimeZoneKeyName: utf16("Eastern Standard Time"),
            DynamicDaylightTimeDisabled: false,
        }
    }

    fn transition(month: Month, day: DayOfWeekOccurrence) -> OptionalSystemTime {
        OptionalSystemTime(Some(SystemTime {
            month,
            day_of_week: DayOfWeek::Sunday,
            day,
            hour: 2,
            minute: 0,
            second: 0,
            milliseconds: 0,
        }))
    }

    fn expected_eastern() -> (TimezoneInfo, Option<DynamicTimeZone>) {
        (
            TimezoneInfo {
                bias: 300,
                standard_name: "Eastern Standard Time".to_owned(),
                standard_date: transition(Month::November, DayOfWeekOccurrence::First),
                standard_bias: 0,
                daylight_name: "Eastern Daylight Time".to_owned(),
                daylight_date: transition(Month::March, DayOfWeekOccurrence::Second),
                daylight_bias: -60,
            },
            Some(DynamicTimeZone {
                key_name: "Eastern Standard Time".to_owned(),
                daylight_time_disabled: false,
            }),
        )
    }

    // oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (StandardDate and DaylightDate in day-in-month format, wYear 0)
    // oracle: reference Windows 11 26200 time zone data for "Eastern Standard Time" (read through .NET TimeZoneInfo)
    #[test]
    fn day_in_month_transitions_are_sent_as_reported() {
        let info = eastern(system_time(0, 11, 0, 1, 2), system_time(0, 3, 0, 2, 2));

        assert_eq!(convert(&info), expected_eastern());
    }

    /// The 2026 dates of the Eastern rules, stated as absolute dates, give the same rules.
    // oracle: reference Python 3 datetime.date.strftime("%A") (2026-03-08 and 2026-11-01 are Sundays)
    #[test]
    fn absolute_transitions_are_sent_as_the_weekdays_they_fall_on() {
        let info = eastern(system_time(2026, 11, 0, 1, 2), system_time(2026, 3, 0, 8, 2));

        assert_eq!(convert(&info), expected_eastern());
    }

    /// Daylight saving time needs both transitions, so one that cannot be converted removes both, and the daylight
    /// bias with them.
    // oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (both transitions are set for a zone with daylight saving time)
    #[test]
    fn zone_with_one_invalid_transition_is_sent_without_daylight_saving_time() {
        let invalid_transitions = [
            system_time(0, 13, 0, 1, 2),    // month 13
            system_time(2026, 2, 0, 29, 2), // February 29 of a common year
            system_time(0, 0, 0, 0, 0),     // no transition
        ];

        for invalid_transition in invalid_transitions {
            for info in [
                eastern(invalid_transition, system_time(0, 3, 0, 2, 2)),
                eastern(system_time(0, 11, 0, 1, 2), invalid_transition),
            ] {
                let (timezone_info, _) = convert(&info);

                assert_eq!(timezone_info.standard_date, OptionalSystemTime(None));
                assert_eq!(timezone_info.daylight_date, OptionalSystemTime(None));
                assert_eq!(timezone_info.daylight_bias, 0);
                assert_eq!(timezone_info.bias, 300);
            }
        }
    }
}
