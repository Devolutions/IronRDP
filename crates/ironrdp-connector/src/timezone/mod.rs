//! Client time zone from the IANA tz database or UTC offset probes.
//!
//! A server with time zone redirection enabled applies the time zone of the Client Info PDU, [2.2.1.11.1.1.1.1] "Time
//! Zone Information (TS_TIME_ZONE_INFORMATION)", to the session, so the remote clock shows the local time.
//! Windows clients read that time zone from the Win32 time zone APIs.
//! These functions build it from the IANA tz database or from UTC offset probes across the local year instead, for
//! systems and runtimes (such as Unix and web browsers) that keep their time zones in IANA form.
//! The Windows key name comes from the IANA name, through the Unicode CLDR mapping.
//! The bias and daylight saving rules come from the transitions a TZif file of version 2 or later stores for the
//! current year, from the POSIX TZ string that ends the file, as [RFC 8536] sections 3.2 and 3.3 describe, or by
//! sampling UTC offsets across the local calendar year.
//!
//! The TZif and POSIX TZ parsing is written here rather than taken from a crate such as `jiff` or `tz-rs`.
//! Those crates read the same files, but the client would still have to turn a year of transitions into the single
//! period of daylight saving time, in day-in-month rules, that Windows holds, and that conversion is a large part of
//! this module.
//! A crate would only replace the parsing, at the cost of a new dependency of the client.
//!
//! `TZ` can make the parsers read any file, so they must not panic on any input.
//! Property tests feed them arbitrary TZif files, POSIX TZ strings and times, but no fuzz target covers them: the fuzz
//! crate does not build `ironrdp-client`.
//!
//! [2.2.1.11.1.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/526ed635-d7a9-4d3c-bbe1-4e3fb17585f4
//! [RFC 8536]: https://www.rfc-editor.org/rfc/rfc8536

mod windows_zones;

use ironrdp_pdu::rdp::client_info::{
    DayOfWeek, DayOfWeekOccurrence, Month, OptionalSystemTime, SystemTime, TimezoneInfo,
};

const SECONDS_PER_MINUTE: i64 = 60;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_DAY: i64 = 86_400;
const SAMPLE_STEP_SECONDS: i64 = 7 * SECONDS_PER_DAY;

/// Largest offset from UTC any time zone has, in minutes (UTC+14:00; the westmost is UTC-12:00).
const MAX_BIAS_MINUTES: i32 = 14 * 60;

/// UTF-16 code units a fixed zone name may take: the field holds 32, with the null that ends it.
const MAX_NAME_UNITS: usize = 31;

/// Times the conversions accept, from 0001-01-01T00:00:00Z to 9999-12-31T23:59:59Z, in seconds since the Unix epoch.
const UNIX_TIME_RANGE: core::ops::RangeInclusive<i64> = -62_135_596_800..=253_402_300_799;

const TZIF_MAGIC: &[u8] = b"TZif";
const TZIF_VERSION_OFFSET: usize = 4;
const TZIF_COUNTS_OFFSET: usize = 4 /* magic */ + 1 /* version */ + 15 /* unused */;
const TZIF_HEADER_SIZE: usize =
    TZIF_COUNTS_OFFSET + 4 /* isutcnt */ + 4 /* isstdcnt */ + 4 /* leapcnt */ + 4 /* timecnt */ + 4 /* typecnt */ + 4 /* charcnt */;
const V1_TIME_SIZE: usize = 4;
const V2_TIME_SIZE: usize = 8;
const TIME_TYPE_SIZE: usize = 4 /* utoff */ + 1 /* isdst */ + 1 /* desigidx */;

/// Standard time name for a time zone with no Windows equivalent, which FreeRDP also uses.
const UNMAPPED_STANDARD_NAME: &str = "Client Local Time";

/// Daylight saving rule that POSIX leaves to the implementation when a TZ string names daylight time without rules.
///
/// This is `M3.2.0,M11.1.0`, the rule the reference tz code applies.
const DEFAULT_DAYLIGHT_RULES: (Rule, Rule) = (
    Rule {
        date: RuleDate::MonthWeekDay {
            month: 3,
            week: 2,
            weekday: 0,
        },
        time: DEFAULT_TRANSITION_TIME,
    },
    Rule {
        date: RuleDate::MonthWeekDay {
            month: 11,
            week: 1,
            weekday: 0,
        },
        time: DEFAULT_TRANSITION_TIME,
    },
);

/// Transition time of a POSIX rule that states none: 02:00.
const DEFAULT_TRANSITION_TIME: i64 = 2 * SECONDS_PER_HOUR;

/// Returns the Windows time zone key name for an IANA time zone name, as the `dynamicDSTTimeZoneKeyName` field of
/// [2.2.1.11.1.1.1] "Extended Info Packet (TS_EXTENDED_INFO_PACKET)" names it.
///
/// For example, `America/New_York` gives `Eastern Standard Time`.
/// Both the current IANA names and the older ones CLDR still uses are recognized, such as `Asia/Kolkata` and
/// `Asia/Calcutta`.
///
/// [2.2.1.11.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/05ada9e4-a468-494b-8694-eb806a0ecc89
pub fn windows_zone_id(iana: &str) -> Option<&'static str> {
    let iana = windows_zones::ALIASES
        .iter()
        .find(|(alias, _)| *alias == iana)
        .map_or(iana, |(_, cldr)| *cldr);

    windows_zones::WINDOWS_ZONES
        .iter()
        .find(|(name, _)| *name == iana)
        .map(|(_, id)| *id)
}

/// Returns the Windows standard and daylight time display names for a Windows time zone key name.
pub fn windows_zone_names(windows_id: &str) -> (String, String) {
    let standard = windows_zones::STANDARD_NAMES
        .iter()
        .find(|(key, _)| *key == windows_id)
        .map_or(windows_id, |(_, name)| *name);
    (standard.to_owned(), standard.replace("Standard Time", "Daylight Time"))
}

/// Truncates `name` to fit in a 32-code-unit UTF-16 field with room for a trailing null terminator.
pub fn truncate_name(name: &str) -> String {
    let mut units = 0;
    name.chars()
        .take_while(|ch| {
            units += ch.len_utf16();
            units <= MAX_NAME_UNITS
        })
        .collect()
}

/// Returns the IANA time zone name that a path into a zoneinfo directory names.
///
/// For example, `/usr/share/zoneinfo/Europe/Paris` gives `Europe/Paris`.
/// The target of the `/etc/localtime` symbolic link names the system time zone only this way.
/// A relative path that goes through no zoneinfo directory, as `TZ` may hold, starts in the zoneinfo directory, so
/// `posix/Europe/Paris` gives `Europe/Paris`.
/// The `posix/` and `right/` subdirectories hold the same zones and are skipped.
pub fn iana_name_from_zoneinfo_path(path: &str) -> Option<&str> {
    let name = match path.split_once("zoneinfo/") {
        Some((_, name)) => name,
        None if !path.starts_with('/') => path,
        None => return None,
    };
    let name = name
        .strip_prefix("posix/")
        .or_else(|| name.strip_prefix("right/"))
        .unwrap_or(name);

    (!name.is_empty()).then_some(name)
}

/// Returns the POSIX TZ string in the footer of a TZif file, as [RFC 8536] section 3.3 defines it.
///
/// Returns `None` for a version 1 file, which has no footer, and for an empty footer, which states no rule for the
/// times after the last transition.
///
/// [RFC 8536]: https://www.rfc-editor.org/rfc/rfc8536
pub fn posix_tz_from_tzif(tzif: &[u8]) -> Option<&str> {
    if !is_tzif_v2(tzif)? {
        return None;
    }

    // The version 1 header and data block come first, then the version 2 header, data block and footer.
    let v2_start = TzifCounts::read(tzif)?.block_size(V1_TIME_SIZE)?;
    let footer_start = v2_start.checked_add(TzifCounts::read(tzif.get(v2_start..)?)?.block_size(V2_TIME_SIZE)?)?;

    let footer = tzif.get(footer_start..)?.strip_prefix(b"\n")?;
    let end = footer.iter().position(|&byte| byte == b'\n')?;
    let posix_tz = core::str::from_utf8(footer.get(..end)?).ok()?;

    (!posix_tz.is_empty()).then_some(posix_tz)
}

/// Builds the client time zone from a POSIX TZ string, such as `EST5EDT,M3.2.0,M11.1.0`.
///
/// The string follows POSIX.1-2017 section 8.3, with the extensions of [RFC 8536] section 3.3.1.
/// `windows_id` gives the names of standard and daylight time; without it, standard time is named as FreeRDP names it.
/// A Windows transition is a weekday of a month at a time of day.
/// A transition at 24:00 becomes 23:59:59.999 of the same day, as Windows writes it.
/// Any other rule that is not a weekday of a month at a time of day, such as one at 26:00, is replaced by the
/// transition that falls on the same date in the year of `unix_time`, in seconds since the Unix epoch.
///
/// Returns `None` when `posix_tz` is not a valid POSIX TZ string, and for a time outside the years 1 to 9999.
///
/// [RFC 8536]: https://www.rfc-editor.org/rfc/rfc8536
pub fn timezone_info_from_posix_tz(posix_tz: &str, windows_id: Option<&str>, unix_time: i64) -> Option<TimezoneInfo> {
    if !UNIX_TIME_RANGE.contains(&unix_time) {
        return None;
    }

    PosixTz::parse(posix_tz)?.timezone_info(ZoneNames::new(windows_id), unix_time)
}

/// Builds the client time zone from a TZif file, as of `unix_time`, in seconds since the Unix epoch.
///
/// A TZif file stores the transitions of its zone up to some date, and ends with a POSIX TZ string for the times after
/// the last one, as [RFC 8536] sections 3.2 and 3.3 describe.
/// When the stored transitions cover the year of `unix_time`, they decide the time zone sent, and the POSIX TZ string
/// only states it when its rules give the same transitions that year, since rules also hold in later years.
/// When they end before the year does, the POSIX TZ string decides, as [`timezone_info_from_posix_tz`] reads it.
/// A Windows time zone has at most one period of daylight saving time a year, so a year with another pattern of
/// transitions, such as Morocco's around Ramadan, is sent as the offset in effect at `unix_time`.
/// `windows_id` names the zone as for [`timezone_info_from_posix_tz`].
///
/// A POSIX TZ string that is not valid counts as none, so the year follows the stored transitions, or the offset they
/// end with when they end before it.
///
/// Returns `None` for a file before version 2, a malformed file, and a time outside the years 1 to 9999.
///
/// [RFC 8536]: https://www.rfc-editor.org/rfc/rfc8536
pub fn timezone_info_from_tzif(tzif: &[u8], windows_id: Option<&str>, unix_time: i64) -> Option<TimezoneInfo> {
    if !UNIX_TIME_RANGE.contains(&unix_time) {
        return None;
    }

    let table = TransitionTable::parse(tzif)?;
    let footer = posix_tz_from_tzif(tzif).and_then(PosixTz::parse);
    let names = ZoneNames::new(windows_id);

    let offset = table.offset_at(unix_time)?;
    let year = civil_from_days((unix_time + offset).div_euclid(SECONDS_PER_DAY)).0;
    // Each end of the year is local midnight in the offset in effect there, which may not be the offset of now.
    let year_start = midnight_utc(&table, days_from_civil(year, 1, 1), offset)?;
    let year_end = midnight_utc(&table, days_from_civil(year + 1, 1, 1), offset)?;

    if table.last_transition().is_none_or(|last| last < year_end) {
        return match footer {
            Some(footer) => footer.timezone_info(names, unix_time),
            None => YearRules::Fixed { offset }.timezone_info(names),
        };
    }

    let rules = table.year_rules(year_start, year_end, unix_time)?;
    return match footer {
        Some(footer) if footer.year_rules(year) == Some(rules) => footer.timezone_info(names, unix_time),
        _ => rules.timezone_info(names),
    };

    /// The time local midnight starts day `days`, from an `offset` in effect near it.
    fn midnight_utc(table: &TransitionTable<'_>, days: i64, offset: i64) -> Option<i64> {
        let midnight = days * SECONDS_PER_DAY;
        Some(midnight - table.offset_at(midnight - offset)?)
    }
}

/// Builds the client time zone for local calendar `year` by probing UTC offsets across the year.
///
/// `current_bias` and `offset_at` use Windows' `Bias` sign (`UTC = local + bias`, in minutes).
/// When `windows_id` is given, its Windows standard and daylight display names are used; otherwise `fallback_name` is
/// used for both.
/// Names are truncated to 31 UTF-16 code units so each 32-unit field keeps a trailing null terminator.
/// A Windows time zone has at most one period of daylight saving time a year, so years with more than two transitions
/// or offsets, or where probing fails, are returned with `current_bias` and no transition dates.
///
/// Returns `None` when `year` is outside 1 to 9999 or `current_bias` is more than 14 hours from UTC.
pub fn timezone_info_from_offset_probe(
    year: i64,
    current_bias: i32,
    windows_id: Option<&str>,
    fallback_name: &str,
    offset_at: impl Fn(i64) -> Option<i32>,
) -> Option<TimezoneInfo> {
    if !(1..=9999).contains(&year) || validated_bias(current_bias).is_none() {
        return None;
    }

    let names = match windows_id {
        Some(id) => {
            let (standard, daylight) = windows_zone_names(id);
            ZoneNames {
                standard: truncate_name(&standard),
                daylight: truncate_name(&daylight),
            }
        }
        None => {
            let fallback = truncate_name(fallback_name);
            ZoneNames {
                standard: fallback.clone(),
                daylight: fallback,
            }
        }
    };
    let fixed_info = |bias: i32, zone_names: ZoneNames| {
        YearRules::Fixed {
            offset: -i64::from(bias) * SECONDS_PER_MINUTE,
        }
        .timezone_info(zone_names)
    };

    // Each end of the year is local midnight in the offset in effect there, which may differ from `current_bias`.
    let midnight_utc = |days: i64| -> Option<i64> {
        let local_midnight = days * SECONDS_PER_DAY;
        let approx_utc = local_midnight + i64::from(current_bias) * SECONDS_PER_MINUTE;
        let boundary_bias = offset_at(approx_utc).and_then(validated_bias)?;
        Some(local_midnight + i64::from(boundary_bias) * SECONDS_PER_MINUTE)
    };
    let (Some(year_start), Some(year_end)) = (
        midnight_utc(days_from_civil(year, 1, 1)),
        midnight_utc(days_from_civil(year + 1, 1, 1)),
    ) else {
        return fixed_info(current_bias, names);
    };

    let mut samples = Vec::new();
    let mut timestamp = year_start;
    while timestamp < year_end {
        let Some(bias) = offset_at(timestamp).and_then(validated_bias) else {
            return fixed_info(current_bias, names);
        };
        samples.push((timestamp, bias));
        timestamp += SAMPLE_STEP_SECONDS;
    }
    let Some(end_bias) = offset_at(year_end).and_then(validated_bias) else {
        return fixed_info(current_bias, names);
    };
    samples.push((year_end, end_bias));

    let (Some(standard_bias), Some(daylight_offset_minutes)) = (
        samples.iter().map(|&(_, bias)| bias).max(),
        samples.iter().map(|&(_, bias)| bias).min(),
    ) else {
        return fixed_info(current_bias, names);
    };

    if standard_bias == daylight_offset_minutes {
        return fixed_info(standard_bias, names);
    }

    let mut daylight_bracket = None;
    let mut standard_bracket = None;
    for pair in samples.windows(2) {
        let [(lo_t, lo_bias), (hi_t, hi_bias)] = *pair else {
            continue;
        };
        if lo_bias == hi_bias {
            continue;
        }
        if lo_bias == standard_bias && hi_bias == daylight_offset_minutes {
            if daylight_bracket.is_some() {
                return fixed_info(current_bias, names);
            }
            daylight_bracket = Some((lo_t, hi_t));
        } else if lo_bias == daylight_offset_minutes && hi_bias == standard_bias {
            if standard_bracket.is_some() {
                return fixed_info(current_bias, names);
            }
            standard_bracket = Some((lo_t, hi_t));
        } else {
            return fixed_info(current_bias, names);
        }
    }

    let (Some((spring_lo, spring_hi)), Some((fall_lo, fall_hi))) = (daylight_bracket, standard_bracket) else {
        return fixed_info(current_bias, names);
    };

    let (Some(spring_utc), Some(fall_utc)) = (
        find_transition(spring_lo, spring_hi, standard_bias, daylight_offset_minutes, &offset_at),
        find_transition(fall_lo, fall_hi, daylight_offset_minutes, standard_bias, &offset_at),
    ) else {
        return fixed_info(current_bias, names);
    };

    YearRules::Daylight {
        standard_offset: -i64::from(standard_bias) * SECONDS_PER_MINUTE,
        daylight_offset: -i64::from(daylight_offset_minutes) * SECONDS_PER_MINUTE,
        start: spring_utc,
        end: fall_utc,
    }
    .timezone_info(names)
}

fn validated_bias(bias_minutes: i32) -> Option<i32> {
    (bias_minutes.abs() <= MAX_BIAS_MINUTES).then_some(bias_minutes)
}

fn find_transition(
    mut lo: i64,
    mut hi: i64,
    before_bias: i32,
    after_bias: i32,
    offset_at: &impl Fn(i64) -> Option<i32>,
) -> Option<i64> {
    while hi - lo > SECONDS_PER_MINUTE {
        let half = ((hi - lo) / (2 * SECONDS_PER_MINUTE)) * SECONDS_PER_MINUTE;
        let mid = lo + if half == 0 { SECONDS_PER_MINUTE } else { half };
        let mid_bias = offset_at(mid).and_then(validated_bias)?;
        if mid_bias == before_bias {
            lo = mid;
        } else if mid_bias == after_bias {
            hi = mid;
        } else {
            return None;
        }
    }
    Some(hi)
}

/// Converts a transition on a date into the day-in-month format of the `StandardDate` and `DaylightDate` fields of
/// [2.2.1.11.1.1.1.1] "Time Zone Information (TS_TIME_ZONE_INFORMATION)".
///
/// Windows reports a transition that happens on a date of one year only, rather than every year, as an absolute date,
/// which those fields cannot carry: their `wYear` is zero, `wMonth` is the month, and `wDay` is the occurrence of the
/// weekday `wDayOfWeek` in that month, 5 for its last.
/// The day-in-month format states the date as the occurrence of its weekday in its month, which falls on the same date
/// that year.
/// Like FreeRDP, a date in the last week of its month is stated as the last such weekday.
///
/// Returns the month, the weekday and its occurrence, or `None` when the date does not exist.
///
/// [2.2.1.11.1.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/526ed635-d7a9-4d3c-bbe1-4e3fb17585f4
pub fn day_in_month_date(year: u16, month: u16, day: u16) -> Option<(Month, DayOfWeek, DayOfWeekOccurrence)> {
    let (year, month, day) = (i64::from(year), i64::from(month), i64::from(day));
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }

    let date = system_time(
        month,
        weekday_of(days_from_civil(year, month, day)),
        occurrence_in_month(year, month, day),
        0,
    )?;

    Some((date.month, date.day_of_week, date.day))
}

/// Names of standard and daylight time.
struct ZoneNames {
    standard: String,
    daylight: String,
}

impl ZoneNames {
    fn new(windows_id: Option<&str>) -> Self {
        match windows_id {
            Some(id) => {
                let (standard, daylight) = windows_zone_names(id);
                Self { standard, daylight }
            }
            None => Self {
                standard: UNMAPPED_STANDARD_NAME.to_owned(),
                daylight: String::new(),
            },
        }
    }
}

/// Time zone of a year, with offsets in seconds east of UTC and transitions in seconds since the Unix epoch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum YearRules {
    Fixed {
        offset: i64,
    },
    Daylight {
        standard_offset: i64,
        daylight_offset: i64,
        start: i64,
        end: i64,
    },
}

impl YearRules {
    fn timezone_info(self, names: ZoneNames) -> Option<TimezoneInfo> {
        let timezone_info = TimezoneInfo {
            standard_name: names.standard,
            daylight_name: names.daylight,
            ..TimezoneInfo::default()
        };

        match self {
            Self::Fixed { offset } => Some(TimezoneInfo {
                bias: minutes(-offset)?,
                ..timezone_info
            }),
            Self::Daylight {
                standard_offset,
                daylight_offset,
                start,
                end,
            } => Some(TimezoneInfo {
                bias: minutes(-standard_offset)?,
                // Windows states each transition in the local time in effect before it.
                daylight_date: OptionalSystemTime(Some(wall_clock_transition(start + standard_offset)?)),
                daylight_bias: minutes(standard_offset - daylight_offset)?,
                standard_date: OptionalSystemTime(Some(wall_clock_transition(end + daylight_offset)?)),
                ..timezone_info
            }),
        }
    }
}

/// The transitions and local time types of the version 2 data block of a TZif file, as [RFC 8536] section 3.2 defines
/// them.
///
/// [RFC 8536]: https://www.rfc-editor.org/rfc/rfc8536
struct TransitionTable<'a> {
    times: &'a [u8],
    types: &'a [u8],
    local_time_types: &'a [u8],
}

impl<'a> TransitionTable<'a> {
    fn parse(tzif: &'a [u8]) -> Option<Self> {
        if !is_tzif_v2(tzif)? {
            return None;
        }

        let block = tzif.get(TzifCounts::read(tzif)?.block_size(V1_TIME_SIZE)?..)?;
        let counts = TzifCounts::read(block)?;
        let (times, rest) = block
            .get(TZIF_HEADER_SIZE..)?
            .split_at_checked(counts.timecnt.checked_mul(V2_TIME_SIZE)?)?;
        let (types, rest) = rest.split_at_checked(counts.timecnt)?;
        let local_time_types = rest.get(..counts.typecnt.checked_mul(TIME_TYPE_SIZE)?)?;

        // A file has at least one local time type, and every transition names one.
        if counts.typecnt == 0 || types.iter().any(|&index| counts.typecnt <= usize::from(index)) {
            return None;
        }

        Some(Self {
            times,
            types,
            local_time_types,
        })
    }

    fn transitions(&self) -> impl Iterator<Item = (i64, u8)> + '_ {
        self.times
            .chunks_exact(V2_TIME_SIZE)
            .map(|time| i64::from_be_bytes(time.try_into().expect("chunks of eight bytes")))
            .zip(self.types.iter().copied())
    }

    fn last_transition(&self) -> Option<i64> {
        self.transitions().last().map(|(time, _)| time)
    }

    /// Local time type `index`, as its offset in seconds east of UTC and whether it is daylight saving time.
    fn local_time_type(&self, index: u8) -> Option<(i64, bool)> {
        let start = usize::from(index) * TIME_TYPE_SIZE;
        let record = self.local_time_types.get(start..start + TIME_TYPE_SIZE)?;
        let offset = i32::from_be_bytes(record.get(..4)?.try_into().ok()?);
        Some((i64::from(offset), *record.get(4)? != 0))
    }

    /// Offset in effect at `time`, which the first local time type gives before the first transition.
    fn offset_at(&self, time: i64) -> Option<i64> {
        let index = self
            .transitions()
            .take_while(|&(transition, _)| transition <= time)
            .last()
            .map_or(0, |(_, index)| index);
        Some(self.local_time_type(index)?.0)
    }

    /// The time zone of the year from `year_start` to `year_end`, from the transitions in it.
    fn year_rules(&self, year_start: i64, year_end: i64, now: i64) -> Option<YearRules> {
        let mut transitions = self
            .transitions()
            .filter(|&(time, _)| (year_start..year_end).contains(&time));

        if let (Some(first), Some(second), None) = (transitions.next(), transitions.next(), transitions.next()) {
            let (first_offset, first_is_dst) = self.local_time_type(first.1)?;
            let (second_offset, second_is_dst) = self.local_time_type(second.1)?;
            let ((start, daylight_offset), (end, standard_offset)) = if first_is_dst {
                ((first.0, first_offset), (second.0, second_offset))
            } else {
                ((second.0, second_offset), (first.0, first_offset))
            };

            // One period of daylight saving time, entered from standard time and left back to it.
            if first_is_dst != second_is_dst
                && daylight_offset != standard_offset
                && self.offset_at(start - 1)? == standard_offset
                && self.offset_at(end - 1)? == daylight_offset
            {
                return Some(YearRules::Daylight {
                    standard_offset,
                    daylight_offset,
                    start,
                    end,
                });
            }
        }

        Some(YearRules::Fixed {
            offset: self.offset_at(now)?,
        })
    }
}

/// Whether `tzif` is a TZif file of version 2 or later, or `None` when it is no TZif file.
fn is_tzif_v2(tzif: &[u8]) -> Option<bool> {
    if !tzif.starts_with(TZIF_MAGIC) {
        return None;
    }
    Some(b'2' <= *tzif.get(TZIF_VERSION_OFFSET)?)
}

/// The counts of a TZif header, as [RFC 8536] section 3.1 defines them.
///
/// [RFC 8536]: https://www.rfc-editor.org/rfc/rfc8536
struct TzifCounts {
    isutcnt: usize,
    isstdcnt: usize,
    leapcnt: usize,
    timecnt: usize,
    typecnt: usize,
    charcnt: usize,
}

impl TzifCounts {
    /// Reads the counts of the header that starts `block`.
    fn read(block: &[u8]) -> Option<Self> {
        let mut counts = block
            .get(TZIF_COUNTS_OFFSET..TZIF_HEADER_SIZE)?
            .chunks_exact(4)
            .map(|count| {
                let count = u32::from_be_bytes(count.try_into().expect("chunks of four bytes"));
                usize::try_from(count).ok()
            });
        let mut next_count = || counts.next().flatten();

        Some(Self {
            isutcnt: next_count()?,
            isstdcnt: next_count()?,
            leapcnt: next_count()?,
            timecnt: next_count()?,
            typecnt: next_count()?,
            charcnt: next_count()?,
        })
    }

    /// Size of the header and of the data block after it, with times of `time_size` bytes.
    ///
    /// [RFC 8536] section 3.2 defines the data block.
    ///
    /// [RFC 8536]: https://www.rfc-editor.org/rfc/rfc8536
    fn block_size(&self, time_size: usize) -> Option<usize> {
        const LEAP_CORRECTION_SIZE: usize = 4 /* correction */;

        let sizes = [
            TZIF_HEADER_SIZE,
            self.timecnt.checked_mul(time_size)?,      /* transition times */
            self.timecnt,                              /* transition types */
            self.typecnt.checked_mul(TIME_TYPE_SIZE)?, /* local time type records */
            self.charcnt,                              /* time zone designations */
            self.leapcnt.checked_mul(time_size + LEAP_CORRECTION_SIZE)?, /* leap second records */
            self.isstdcnt,                             /* standard/wall indicators */
            self.isutcnt,                              /* UT/local indicators */
        ];

        sizes.into_iter().try_fold(0usize, usize::checked_add)
    }
}

/// Converts an offset in seconds to whole minutes.
fn minutes(seconds: i64) -> Option<i32> {
    i32::try_from(seconds / SECONDS_PER_MINUTE).ok()
}

/// A POSIX TZ string.
struct PosixTz {
    /// Seconds to add to standard time to get UTC, positive west of Greenwich like a Windows bias.
    standard_offset: i64,
    daylight: Option<Daylight>,
}

struct Daylight {
    /// Seconds to add to daylight time to get UTC.
    offset: i64,
    /// Transition from standard to daylight time, in standard time.
    start: Rule,
    /// Transition from daylight to standard time, in daylight time.
    end: Rule,
}

#[derive(Clone, Copy)]
struct Rule {
    date: RuleDate,
    /// Local time of the transition, in seconds after midnight, from -167 to 167 hours.
    time: i64,
}

#[derive(Clone, Copy)]
enum RuleDate {
    /// `Jn`: day `n` of the year, from 1 to 365, never counting February 29.
    Julian(i64),
    /// `n`: day `n` of the year, from 0 to 365, counting February 29.
    ZeroBased(i64),
    /// `Mm.w.d`: weekday `d` of week `w` of month `m`, where week 5 is the last, and weekday 0 is Sunday.
    MonthWeekDay { month: i64, week: i64, weekday: i64 },
}

impl PosixTz {
    fn parse(posix_tz: &str) -> Option<Self> {
        let mut parser = Parser {
            rest: posix_tz.as_bytes(),
        };

        parser.designation()?;
        let standard_offset = parser.time(24)?;
        if parser.rest.is_empty() {
            return Some(Self {
                standard_offset,
                daylight: None,
            });
        }

        parser.designation()?;
        let offset = if matches!(parser.peek(), Some(b'+' | b'-' | b'0'..=b'9')) {
            parser.time(24)?
        } else {
            standard_offset - SECONDS_PER_HOUR
        };
        let (start, end) = if parser.rest.is_empty() {
            DEFAULT_DAYLIGHT_RULES
        } else {
            parser.expect(b',')?;
            let start = parser.rule()?;
            parser.expect(b',')?;
            (start, parser.rule()?)
        };

        parser.rest.is_empty().then_some(Self {
            standard_offset,
            daylight: Some(Daylight { offset, start, end }),
        })
    }

    fn timezone_info(&self, names: ZoneNames, unix_time: i64) -> Option<TimezoneInfo> {
        let mut timezone_info = TimezoneInfo {
            bias: minutes(self.standard_offset)?,
            standard_name: names.standard,
            daylight_name: names.daylight,
            ..TimezoneInfo::default()
        };

        let Some(daylight) = &self.daylight else {
            return Some(timezone_info);
        };

        let year = civil_from_days((unix_time - self.standard_offset).div_euclid(SECONDS_PER_DAY)).0;
        let year_length = days_from_civil(year + 1, 1, 1) - days_from_civil(year, 1, 1);

        // The tz database writes a zone on daylight saving time all year as a transition to daylight time when the
        // year starts and one back after it ends, such as `EST5EDT,0/0,J365/25`.
        if daylight.start.seconds_into(year)? <= 0
            && year_length * SECONDS_PER_DAY + self.standard_offset - daylight.offset
                <= daylight.end.seconds_into(year)?
        {
            timezone_info.bias = minutes(daylight.offset)?;
            return Some(timezone_info);
        }

        timezone_info.daylight_date = OptionalSystemTime(Some(daylight.start.transition(year)?));
        timezone_info.daylight_bias = minutes(daylight.offset - self.standard_offset)?;
        timezone_info.standard_date = OptionalSystemTime(Some(daylight.end.transition(year)?));

        Some(timezone_info)
    }

    /// The time zone these rules give `year`, as the transitions of a TZif file would state it.
    fn year_rules(&self, year: i64) -> Option<YearRules> {
        let Some(daylight) = &self.daylight else {
            return Some(YearRules::Fixed {
                offset: -self.standard_offset,
            });
        };

        let year_start = days_from_civil(year, 1, 1) * SECONDS_PER_DAY;
        Some(YearRules::Daylight {
            standard_offset: -self.standard_offset,
            daylight_offset: -daylight.offset,
            start: year_start + daylight.start.seconds_into(year)? + self.standard_offset,
            end: year_start + daylight.end.seconds_into(year)? + daylight.offset,
        })
    }
}

impl Rule {
    /// Seconds from the start of `year` to the transition, in the local time the rule is stated in.
    fn seconds_into(self, year: i64) -> Option<i64> {
        Some(self.day_of_year(year)? * SECONDS_PER_DAY + self.time)
    }

    /// Day of `year` the rule names, counted from 0.
    fn day_of_year(self, year: i64) -> Option<i64> {
        match self.date {
            RuleDate::Julian(day) => {
                let leap_day = i64::from(is_leap_year(year) && 60 <= day);
                Some(day - 1 + leap_day)
            }
            RuleDate::ZeroBased(day) => Some(day),
            RuleDate::MonthWeekDay { month, week, weekday } => {
                let first = days_from_civil(year, month, 1);
                let month_length = days_in_month(year, month);
                let mut day = (weekday - weekday_of(first)).rem_euclid(7) + 7 * (week - 1);
                while month_length <= day {
                    day -= 7;
                }
                Some(first - days_from_civil(year, 1, 1) + day)
            }
        }
    }

    /// The transition as a Windows `SYSTEMTIME` in day-in-month format.
    fn transition(self, year: i64) -> Option<SystemTime> {
        if let RuleDate::MonthWeekDay { month, week, weekday } = self.date {
            if (0..SECONDS_PER_DAY).contains(&self.time) {
                return system_time(month, weekday, week, self.time);
            }

            // Windows states a transition at the end of a day as 23:59:59.999 of that day.
            if self.time == SECONDS_PER_DAY {
                let mut end_of_day = system_time(month, weekday, week, SECONDS_PER_DAY - 1)?;
                end_of_day.milliseconds = 999;
                return Some(end_of_day);
            }
        }

        wall_clock_transition((days_from_civil(year, 1, 1) + self.day_of_year(year)?) * SECONDS_PER_DAY + self.time)
    }
}

/// The transition at a local time, in seconds since 1970-01-01T00:00 local time, in day-in-month format.
fn wall_clock_transition(local_time: i64) -> Option<SystemTime> {
    let days = local_time.div_euclid(SECONDS_PER_DAY);
    let (year, month, day) = civil_from_days(days);

    system_time(
        month,
        weekday_of(days),
        occurrence_in_month(year, month, day),
        local_time.rem_euclid(SECONDS_PER_DAY),
    )
}

/// Occurrence of the weekday of a date in its month, from 1 to 5.
///
/// Like FreeRDP, a date in the last week of its month is counted as the last such weekday, 5.
fn occurrence_in_month(year: i64, month: i64, day: i64) -> i64 {
    if days_in_month(year, month) < day + 7 {
        5
    } else {
        (day - 1) / 7 + 1
    }
}

fn system_time(month: i64, weekday: i64, occurrence: i64, seconds: i64) -> Option<SystemTime> {
    let field = |value: i64| u16::try_from(value).ok();

    Some(SystemTime {
        month: Month::try_from(field(month)?).ok()?,
        day_of_week: DayOfWeek::try_from(field(weekday)?).ok()?,
        day: DayOfWeekOccurrence::try_from(field(occurrence)?).ok()?,
        hour: field(seconds / SECONDS_PER_HOUR)?,
        minute: field(seconds / SECONDS_PER_MINUTE % 60)?,
        second: field(seconds % SECONDS_PER_MINUTE)?,
        milliseconds: 0,
    })
}

/// Reads a POSIX TZ string.
struct Parser<'a> {
    rest: &'a [u8],
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.rest.first().copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        match self.rest.split_first() {
            Some((&first, rest)) if first == byte => {
                self.rest = rest;
                true
            }
            _ => false,
        }
    }

    fn expect(&mut self, byte: u8) -> Option<()> {
        self.eat(byte).then_some(())
    }

    /// Skips a time zone designation: three or more letters, or three or more letters, digits and signs between `<`
    /// and `>`.
    fn designation(&mut self) -> Option<()> {
        let length = if self.eat(b'<') {
            let length = self
                .rest
                .iter()
                .position(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-')))?;
            if self.rest.get(length) != Some(&b'>') {
                return None;
            }
            self.rest = self.rest.get(length + 1..)?;
            length
        } else {
            let length = self
                .rest
                .iter()
                .position(|byte| !byte.is_ascii_alphabetic())
                .unwrap_or(self.rest.len());
            self.rest = self.rest.get(length..)?;
            length
        };

        (3 <= length).then_some(())
    }

    /// Reads up to `max_digits` decimal digits, at least one.
    fn number(&mut self, max_digits: usize) -> Option<i64> {
        let length = self
            .rest
            .iter()
            .take(max_digits)
            .position(|byte| !byte.is_ascii_digit())
            .unwrap_or_else(|| max_digits.min(self.rest.len()));
        if length == 0 {
            return None;
        }

        let (digits, rest) = self.rest.split_at(length);
        self.rest = rest;
        digits
            .iter()
            .try_fold(0i64, |value, digit| Some(value * 10 + i64::from(digit - b'0')))
    }

    /// Reads a signed `hh[:mm[:ss]]` time with at most `max_hours` hours, in seconds.
    fn time(&mut self, max_hours: i64) -> Option<i64> {
        let sign = if self.eat(b'-') {
            -1
        } else {
            self.eat(b'+');
            1
        };

        let hours = self.number(3).filter(|hours| *hours <= max_hours)?;
        let mut seconds = hours * SECONDS_PER_HOUR;
        if self.eat(b':') {
            seconds += self.number(2).filter(|minutes| *minutes < 60)? * SECONDS_PER_MINUTE;
            if self.eat(b':') {
                seconds += self.number(2).filter(|seconds| *seconds < 60)?;
            }
        }

        Some(sign * seconds)
    }

    /// Reads a `date[/time]` transition rule.
    fn rule(&mut self) -> Option<Rule> {
        let date = if self.eat(b'J') {
            RuleDate::Julian(self.number(3).filter(|day| (1..=365).contains(day))?)
        } else if self.eat(b'M') {
            let month = self.number(2).filter(|month| (1..=12).contains(month))?;
            self.expect(b'.')?;
            let week = self.number(1).filter(|week| (1..=5).contains(week))?;
            self.expect(b'.')?;
            let weekday = self.number(1).filter(|weekday| (0..=6).contains(weekday))?;
            RuleDate::MonthWeekDay { month, week, weekday }
        } else {
            RuleDate::ZeroBased(self.number(3).filter(|day| (0..=365).contains(day))?)
        };

        let time = if self.eat(b'/') {
            self.time(167)?
        } else {
            DEFAULT_TRANSITION_TIME
        };

        Some(Rule { date, time })
    }
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    days_from_civil(next_year, next_month, 1) - days_from_civil(year, month, 1)
}

/// Day of the week of a day counted from the Unix epoch, from 0 for Sunday.
fn weekday_of(days: i64) -> i64 {
    // 1970-01-01 was a Thursday.
    (days + 4).rem_euclid(7)
}

/// Days from 1970-01-01 to a date of the proleptic Gregorian calendar.
///
/// This is the `days_from_civil` algorithm of Howard Hinnant's "chrono-Compatible Low-Level Date Algorithms".
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if 2 < month { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Date of the proleptic Gregorian calendar a number of days after 1970-01-01, as year, month and day.
///
/// This is the `civil_from_days` algorithm of Howard Hinnant's "chrono-Compatible Low-Level Date Algorithms".
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}
