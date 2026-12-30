use ironrdp_client::timezone::rules::{
    day_in_month_date, iana_name_from_zoneinfo_path, posix_tz_from_tzif, timezone_info_from_posix_tz,
    timezone_info_from_tzif, windows_zone_id,
};
use ironrdp_pdu::rdp::client_info::{
    DayOfWeek, DayOfWeekOccurrence, Month, OptionalSystemTime, SystemTime, TimezoneInfo,
};
use proptest::prelude::*;
use rstest::rstest;

use super::windows_zones_oracle::{WINDOWS_NAMES, WINDOWS_ZONES};

/// 2026-06-01T00:00:00Z, which selects 2026 for the rules that depend on the year.
const JUNE_2026: i64 = 1_780_272_000;

fn transition(month: Month, day_of_week: DayOfWeek, day: DayOfWeekOccurrence, hour: u16) -> OptionalSystemTime {
    OptionalSystemTime(Some(SystemTime {
        month,
        day_of_week,
        day,
        hour,
        minute: 0,
        second: 0,
        milliseconds: 0,
    }))
}

/// 23:59:59.999, which Windows writes for a transition at the end of a day.
fn end_of_day(month: Month, day_of_week: DayOfWeek, day: DayOfWeekOccurrence) -> OptionalSystemTime {
    OptionalSystemTime(Some(SystemTime {
        month,
        day_of_week,
        day,
        hour: 23,
        minute: 59,
        second: 59,
        milliseconds: 999,
    }))
}

fn without_daylight_time(bias: i32, standard_name: &str, daylight_name: &str) -> TimezoneInfo {
    TimezoneInfo {
        bias,
        standard_name: standard_name.into(),
        standard_date: OptionalSystemTime(None),
        standard_bias: 0,
        daylight_name: daylight_name.into(),
        daylight_date: OptionalSystemTime(None),
        daylight_bias: 0,
    }
}

// oracle: reference .NET 10 TimeZoneInfo.TryConvertIanaIdToWindowsId (ICU CLDR data of Windows 11 26200)
#[rstest]
#[case::new_york("America/New_York", "Eastern Standard Time")]
#[case::paris("Europe/Paris", "Romance Standard Time")]
#[case::tokyo("Asia/Tokyo", "Tokyo Standard Time")]
#[case::sydney("Australia/Sydney", "AUS Eastern Standard Time")]
#[case::etc_utc("Etc/UTC", "UTC")]
#[case::kolkata("Asia/Kolkata", "India Standard Time")]
#[case::kyiv("Europe/Kyiv", "FLE Standard Time")]
#[case::nuuk("America/Nuuk", "Greenland Standard Time")]
#[case::utc("UTC", "UTC")]
fn iana_names_map_to_windows_key_names(#[case] iana: &str, #[case] windows: &str) {
    assert_eq!(windows_zone_id(iana), Some(windows));
}

/// Every IANA name that Windows also maps, aliases included, gets the Windows time zone Windows gives it.
// oracle: reference .NET 10 TimeZoneInfo.TryConvertIanaIdToWindowsId (ICU CLDR data of Windows 11 26200, 472 names)
#[test]
fn iana_names_map_to_the_windows_time_zones_windows_gives() {
    for (iana, windows) in WINDOWS_ZONES {
        assert_eq!(windows_zone_id(iana), Some(*windows), "{iana}");
    }
}

/// Names that ICU does not know, or maps from older CLDR data, follow the newer CLDR data FreeRDP carries.
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:winpr/libwinpr/timezone/WindowsZones.c
#[rstest]
#[case::ciudad_juarez("America/Ciudad_Juarez", "Mountain Standard Time")]
#[case::ojinaga("America/Ojinaga", "Central Standard Time")]
#[case::chihuahua("America/Chihuahua", "Central Standard Time (Mexico)")]
#[case::coyhaique("America/Coyhaique", "Magallanes Standard Time")]
#[case::almaty("Asia/Almaty", "West Asia Standard Time")]
#[case::qostanay("Asia/Qostanay", "West Asia Standard Time")]
#[case::vostok("Antarctica/Vostok", "Central Asia Standard Time")]
#[case::urumqi("Asia/Urumqi", "Central Asia Standard Time")]
fn iana_names_beyond_windows_follow_freerdp(#[case] iana: &str, #[case] windows: &str) {
    assert_eq!(windows_zone_id(iana), Some(windows));
}

/// Every Windows time zone the table maps to is named as Windows names it.
// oracle: reference .NET 10 TimeZoneInfo.FindSystemTimeZoneById (StandardName and DaylightName on Windows 11 26200, 139 time zones)
#[test]
fn windows_time_zones_are_named_as_windows_names_them() {
    for (id, standard_name, daylight_name) in WINDOWS_NAMES {
        let info = timezone_info_from_posix_tz("UTC0", Some(id), JUNE_2026).unwrap();

        assert_eq!(
            (
                info.standard_name.to_native().unwrap().as_ref(),
                info.daylight_name.to_native().unwrap().as_ref()
            ),
            (*standard_name, *daylight_name),
            "{id}"
        );
    }
}

// oracle: reference .NET 10 TimeZoneInfo.TryConvertIanaIdToWindowsId (rejects names outside the tz database)
#[test]
fn unknown_iana_name_has_no_windows_key_name() {
    assert_eq!(windows_zone_id("Mars/Olympus_Mons"), None);
}

// oracle: reference tz database installation layout (TZDIR, and its posix/ and right/ copies of the zones)
// oracle: reference /etc/localtime of Ubuntu 24.04 (../usr/share/zoneinfo/...) and macOS (/var/db/timezone/zoneinfo/...)
// oracle: spec POSIX.1-2017 §8.3 (a TZ value naming a file, which glibc and tzcode look up under TZDIR)
#[rstest]
#[case::absolute("/usr/share/zoneinfo/America/Toronto", Some("America/Toronto"))]
#[case::relative("../usr/share/zoneinfo/Europe/Paris", Some("Europe/Paris"))]
#[case::posix("/usr/share/zoneinfo/posix/Asia/Tokyo", Some("Asia/Tokyo"))]
#[case::right("/usr/share/zoneinfo/right/Etc/UTC", Some("Etc/UTC"))]
#[case::tz_name("America/New_York", Some("America/New_York"))]
#[case::tz_posix_name("posix/America/New_York", Some("America/New_York"))]
#[case::tz_right_name("right/Europe/Paris", Some("Europe/Paris"))]
#[case::macos("/var/db/timezone/zoneinfo/Australia/Sydney", Some("Australia/Sydney"))]
#[case::not_zoneinfo("/etc/localtime", None)]
#[case::directory("/usr/share/zoneinfo/", None)]
fn zoneinfo_paths_name_iana_zones(#[case] path: &str, #[case] expected: Option<&str>) {
    assert_eq!(iana_name_from_zoneinfo_path(path), expected);
}

/// A TZif file of `version` with one transition, one local time type, one leap second record and a four-byte
/// designation in each data block, followed by `footer`.
// oracle: spec RFC 8536 §3 (header, version 1 data block, version 2 header and data block, footer)
fn tzif(version: u8, footer: &[u8]) -> Vec<u8> {
    let mut tzif = header(version);
    tzif.extend(data_block(4));
    if version != 0 {
        tzif.extend(header(version));
        tzif.extend(data_block(8));
        tzif.extend_from_slice(footer);
    }
    return tzif;

    fn header(version: u8) -> Vec<u8> {
        let mut header = b"TZif".to_vec();
        header.push(version);
        header.extend_from_slice(&[0; 15]); // unused
        for count in [0u32, 0, 1, 1, 1, 4] {
            // isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt
            header.extend_from_slice(&count.to_be_bytes());
        }
        header
    }

    fn data_block(time_size: usize) -> Vec<u8> {
        let mut data = vec![0x11; time_size]; // transition time
        data.push(0); // transition type
        data.extend_from_slice(&[0xFF, 0xFF, 0xB9, 0xB0, 0x00, 0x00]); // local time type: -18000, standard, "EST"
        data.extend_from_slice(b"EST\0"); // time zone designations
        data.extend(vec![0x22; time_size]); // leap second occurrence
        data.extend_from_slice(&[0, 0, 0, 1]); // leap second correction
        data
    }
}

// oracle: spec RFC 8536 §3.3 (the footer is a POSIX TZ string between two newlines, after the version 2 data block)
#[rstest]
#[case::version_2(b'2')]
#[case::version_3(b'3')]
#[case::version_4(b'4')]
fn tzif_footer_is_the_posix_tz_string(#[case] version: u8) {
    let tzif = tzif(version, b"\nEST5EDT,M3.2.0,M11.1.0\n");

    assert_eq!(posix_tz_from_tzif(&tzif), Some("EST5EDT,M3.2.0,M11.1.0"));
}

// oracle: spec RFC 8536 §3.3 (version 1 files have no footer; an empty footer states no rule)
#[test]
fn tzif_without_a_rule_has_no_posix_tz_string() {
    assert_eq!(posix_tz_from_tzif(&tzif(0, b"")), None);
    assert_eq!(posix_tz_from_tzif(&tzif(b'2', b"\n\n")), None);
}

// oracle: spec RFC 8536 §3 (a file without the TZif magic or cut short is not a TZif file)
#[test]
fn malformed_tzif_has_no_posix_tz_string() {
    let mut wrong_magic = tzif(b'2', b"\nUTC0\n");
    wrong_magic[0] = b'X';
    assert_eq!(posix_tz_from_tzif(&wrong_magic), None);

    let mut truncated = tzif(b'2', b"\nUTC0\n");
    truncated.truncate(100);
    assert_eq!(posix_tz_from_tzif(&truncated), None);
}

/// A version 2 TZif file of a zone with `local_time_types`, as offsets in seconds east of UTC and whether each is
/// daylight saving time, and `transitions` to them, as Unix times and indices, followed by `footer`.
///
/// The version 1 data block is the minimal one RFC 8536 allows a version 2 file to carry.
// oracle: spec RFC 8536 §3 (header, version 1 data block, version 2 header and data block, footer)
// oracle: spec RFC 8536 §3.2 (transition times, transition types, local time type records)
fn zone_tzif(local_time_types: &[(i32, bool)], transitions: &[(i64, u8)], footer: &str) -> Vec<u8> {
    let mut tzif = header(0, 1);
    tzif.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // local time type: UTC, standard, designation 0
    tzif.push(0); // time zone designations

    tzif.extend(header(transitions.len(), local_time_types.len()));
    for (time, _) in transitions {
        tzif.extend_from_slice(&time.to_be_bytes());
    }
    for (_, index) in transitions {
        tzif.push(*index);
    }
    for (offset, is_dst) in local_time_types {
        tzif.extend_from_slice(&offset.to_be_bytes());
        tzif.push(u8::from(*is_dst));
        tzif.push(0); // designation index
    }
    tzif.push(0); // time zone designations

    tzif.extend_from_slice(format!("\n{footer}\n").as_bytes());
    return tzif;

    fn header(timecnt: usize, typecnt: usize) -> Vec<u8> {
        let mut header = b"TZif2".to_vec();
        header.extend_from_slice(&[0; 15]); // unused
        for count in [0, 0, 0, timecnt, typecnt, 1] {
            // isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt
            header.extend_from_slice(&u32::try_from(count).unwrap().to_be_bytes());
        }
        header
    }
}

/// Eastern time: EST and EDT.
const EASTERN_TYPES: &[(i32, bool)] = &[(-18_000, false), (-14_400, true)];

/// America/Toronto from November 2025 to March 2027, as a TZif file that stores transitions decades ahead holds them.
// oracle: reference zdump -v of America/Toronto, Ubuntu 24.04 tzdata (2025-11-02T06:00Z EST, 2026-03-08T07:00Z EDT, 2026-11-01T06:00Z EST, 2027-03-14T07:00Z EDT)
const EASTERN_TRANSITIONS: &[(i64, u8)] = &[
    (1_762_063_200, 0),
    (1_772_953_200, 1),
    (1_793_512_800, 0),
    (1_805_007_600, 1),
];

fn eastern_info() -> TimezoneInfo {
    TimezoneInfo {
        bias: 300,
        standard_name: "Eastern Standard Time".into(),
        standard_date: transition(Month::November, DayOfWeek::Sunday, DayOfWeekOccurrence::First, 2),
        standard_bias: 0,
        daylight_name: "Eastern Daylight Time".into(),
        daylight_date: transition(Month::March, DayOfWeek::Sunday, DayOfWeekOccurrence::Second, 2),
        daylight_bias: -60,
    }
}

/// Stored transitions that the footer's rules also give that year are sent as those rules.
// oracle: spec RFC 8536 §3.3 (the footer states the transitions after the last stored one)
// oracle: reference zdump -v of America/Toronto, Ubuntu 24.04 tzdata
#[test]
fn stored_transitions_that_follow_the_footer_are_sent_as_its_rules() {
    let tzif = zone_tzif(EASTERN_TYPES, EASTERN_TRANSITIONS, "EST5EDT,M3.2.0,M11.1.0");

    assert_eq!(
        timezone_info_from_tzif(&tzif, Some("Eastern Standard Time"), JUNE_2026),
        Some(eastern_info())
    );
}

/// The footer only holds after the last stored transition, so stored transitions it does not give decide the year,
/// stated in the local time before each one, as Windows states them.
// oracle: spec RFC 8536 §3.3 (the footer states the transitions after the last stored one)
// oracle: reference Windows 11 26200 time zone data for "Eastern Standard Time" and "AUS Eastern Standard Time" (read through .NET TimeZoneInfo)
// oracle: reference zdump -v of Australia/Sydney, Ubuntu 24.04 tzdata (2025-10-04T16:00Z AEDT, 2026-04-04T16:00Z AEST, 2026-10-03T16:00Z AEDT, 2027-04-03T16:00Z AEST)
#[test]
fn stored_transitions_decide_a_year_the_footer_does_not_describe() {
    let eastern = zone_tzif(EASTERN_TYPES, EASTERN_TRANSITIONS, "EST5");
    assert_eq!(
        timezone_info_from_tzif(&eastern, Some("Eastern Standard Time"), JUNE_2026),
        Some(eastern_info())
    );

    let sydney = zone_tzif(
        &[(36_000, false), (39_600, true)],
        &[
            (1_759_593_600, 1),
            (1_775_318_400, 0),
            (1_791_043_200, 1),
            (1_806_768_000, 0),
        ],
        "AEST-10",
    );
    assert_eq!(
        timezone_info_from_tzif(&sydney, Some("AUS Eastern Standard Time"), JUNE_2026),
        Some(TimezoneInfo {
            bias: -600,
            standard_name: "AUS Eastern Standard Time".into(),
            standard_date: transition(Month::April, DayOfWeek::Sunday, DayOfWeekOccurrence::First, 3),
            standard_bias: 0,
            daylight_name: "AUS Eastern Daylight Time".into(),
            daylight_date: transition(Month::October, DayOfWeek::Sunday, DayOfWeekOccurrence::First, 2),
            daylight_bias: -60,
        })
    );
}

/// Morocco leaves +01 for Ramadan and, in 2026, for good in September: three transitions, more than one period of
/// daylight saving time can state, so the offset in effect is sent, rather than the footer's +00.
// oracle: reference zdump -v of Africa/Casablanca, Ubuntu 24.04 tzdata (2025-02-23T02:00Z +00, 2025-04-06T02:00Z +01, 2026-02-15T02:00Z +00, 2026-03-22T02:00Z +01, 2026-09-20T01:00Z +00, footer <+00>0)
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (one StandardDate and one DaylightDate a year)
#[rstest]
#[case::ramadan(1_771_545_600 /* 2026-02-20 */, 0)]
#[case::summer(JUNE_2026, -60)]
#[case::after_september(1_791_763_200 /* 2026-10-12 */, 0)]
fn year_with_more_transitions_than_windows_rules_hold_is_sent_as_the_offset_in_effect(
    #[case] unix_time: i64,
    #[case] bias: i32,
) {
    let tzif = zone_tzif(
        &[(0, false), (3_600, true)],
        &[
            (1_740_276_000, 0),
            (1_743_904_800, 1),
            (1_771_120_800, 0),
            (1_774_144_800, 1),
            (1_789_866_000, 0),
            (2_147_483_647, 0),
        ],
        "<+00>0",
    );

    assert_eq!(
        timezone_info_from_tzif(&tzif, Some("Morocco Standard Time"), unix_time),
        Some(without_daylight_time(
            bias,
            "Morocco Standard Time",
            "Morocco Daylight Time"
        ))
    );
}

/// When the stored transitions end before the year does, the footer decides it, and without a footer the offset of
/// the last transition holds.
// oracle: spec RFC 8536 §3.3 (the footer states the transitions after the last stored one; an empty footer states none)
#[test]
fn year_after_the_stored_transitions_follows_the_footer() {
    // A file that stores transitions only up to 2007, as one built with `zic -b slim` does.
    let slim = zone_tzif(EASTERN_TYPES, &[(1_194_156_000, 0)], "EST5EDT,M3.2.0,M11.1.0");
    assert_eq!(
        timezone_info_from_tzif(&slim, Some("Eastern Standard Time"), JUNE_2026),
        Some(eastern_info())
    );

    let without_footer = zone_tzif(EASTERN_TYPES, &[(1_194_156_000, 0)], "");
    assert_eq!(
        timezone_info_from_tzif(&without_footer, Some("Eastern Standard Time"), JUNE_2026),
        Some(without_daylight_time(
            300,
            "Eastern Standard Time",
            "Eastern Daylight Time"
        ))
    );
}

// oracle: spec RFC 8536 §3 (a version 1 file has no version 2 data block; a transition names an existing local time type)
#[test]
fn unusable_tzif_has_no_time_zone() {
    assert_eq!(timezone_info_from_tzif(&tzif(0, b""), None, JUNE_2026), None);

    let missing_type = zone_tzif(EASTERN_TYPES, &[(1_762_063_200, 2)], "EST5EDT,M3.2.0,M11.1.0");
    assert_eq!(timezone_info_from_tzif(&missing_type, None, JUNE_2026), None);
}

/// A footer that is not a POSIX TZ string, such as `EST` without its offset, counts as no footer, so the stored
/// transitions still decide the years they cover.
// oracle: spec POSIX.1-2017 §8.3 ("EST" has no offset, so it is not a TZ string)
// oracle: spec RFC 8536 §3.2 (the stored transitions state local time up to the last one)
#[test]
fn invalid_footer_counts_as_no_footer() {
    let stored = zone_tzif(EASTERN_TYPES, EASTERN_TRANSITIONS, "EST");
    assert_eq!(
        timezone_info_from_tzif(&stored, Some("Eastern Standard Time"), JUNE_2026),
        Some(eastern_info())
    );

    let slim = zone_tzif(EASTERN_TYPES, &[(1_194_156_000, 0)], "EST");
    assert_eq!(
        timezone_info_from_tzif(&slim, Some("Eastern Standard Time"), JUNE_2026),
        Some(without_daylight_time(
            300,
            "Eastern Standard Time",
            "Eastern Daylight Time"
        ))
    );
}

/// The year runs from local midnight to local midnight in the offsets in effect there, not in the offset of now, so a
/// change of local time type 30 minutes before New Year in standard time stays in the year before, even in summer.
// oracle: reference zdump -v of Europe/London, Ubuntu 24.04 tzdata (2025-03-30T01:00Z BST, 2025-10-26T01:00Z GMT, 2026-03-29T01:00Z BST, 2026-10-25T01:00Z GMT)
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (transitions in the local time in effect before them)
#[test]
fn transition_before_new_year_in_standard_time_stays_in_the_year_before() {
    const JUNE_2025: i64 = 1_748_736_000;
    let london = zone_tzif(
        &[(0, false), (3_600, true), (0, false)],
        &[
            (1_717_200_000, 2), // 2024-06-01T00:00Z
            (1_735_687_800, 0), // 2024-12-31T23:30Z, the same offset under another local time type
            (1_743_296_400, 1),
            (1_761_440_400, 0),
            (1_774_746_000, 1),
            (1_792_890_000, 0),
        ],
        "GMT0BST,M3.5.0/1,M10.5.0",
    );

    assert_eq!(
        timezone_info_from_tzif(&london, None, JUNE_2025),
        Some(TimezoneInfo {
            bias: 0,
            standard_name: "Client Local Time".into(),
            standard_date: transition(Month::October, DayOfWeek::Sunday, DayOfWeekOccurrence::Last, 2),
            standard_bias: 0,
            daylight_name: "".into(),
            daylight_date: transition(Month::March, DayOfWeek::Sunday, DayOfWeekOccurrence::Last, 1),
            daylight_bias: -60,
        })
    );
}

// oracle: reference Windows 11 26200 time zone data for "Eastern Standard Time" (read through .NET TimeZoneInfo)
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (Bias in minutes with UTC = local time + bias; DaylightBias added to Bias)
#[test]
fn northern_hemisphere_daylight_saving_time() {
    let info = timezone_info_from_posix_tz("EST5EDT,M3.2.0,M11.1.0", Some("Eastern Standard Time"), JUNE_2026);

    assert_eq!(
        info,
        Some(TimezoneInfo {
            bias: 300,
            standard_name: "Eastern Standard Time".into(),
            standard_date: transition(Month::November, DayOfWeek::Sunday, DayOfWeekOccurrence::First, 2),
            standard_bias: 0,
            daylight_name: "Eastern Daylight Time".into(),
            daylight_date: transition(Month::March, DayOfWeek::Sunday, DayOfWeekOccurrence::Second, 2),
            daylight_bias: -60,
        })
    );
}

// oracle: reference Windows 11 26200 time zone data for "AUS Eastern Standard Time" (read through .NET TimeZoneInfo)
#[test]
fn southern_hemisphere_daylight_saving_time() {
    let info = timezone_info_from_posix_tz(
        "AEST-10AEDT,M10.1.0,M4.1.0/3",
        Some("AUS Eastern Standard Time"),
        JUNE_2026,
    );

    assert_eq!(
        info,
        Some(TimezoneInfo {
            bias: -600,
            standard_name: "AUS Eastern Standard Time".into(),
            standard_date: transition(Month::April, DayOfWeek::Sunday, DayOfWeekOccurrence::First, 3),
            standard_bias: 0,
            daylight_name: "AUS Eastern Daylight Time".into(),
            daylight_date: transition(Month::October, DayOfWeek::Sunday, DayOfWeekOccurrence::First, 2),
            daylight_bias: -60,
        })
    );
}

// oracle: reference Windows 11 26200 time zone data for "Tokyo Standard Time" and "India Standard Time" (read through .NET TimeZoneInfo)
#[rstest]
#[case::whole_hours("JST-9", "Tokyo Standard Time", -540, "Tokyo Daylight Time")]
#[case::half_hour("IST-5:30", "India Standard Time", -330, "India Daylight Time")]
fn standard_time_only(
    #[case] posix_tz: &str,
    #[case] windows_id: &str,
    #[case] bias: i32,
    #[case] daylight_name: &str,
) {
    assert_eq!(
        timezone_info_from_posix_tz(posix_tz, Some(windows_id), JUNE_2026),
        Some(without_daylight_time(bias, windows_id, daylight_name))
    );
}

// oracle: reference Windows 11 26200 time zone data for "Israel Standard Time" (read through .NET TimeZoneInfo)
#[test]
fn windows_names_that_differ_from_the_key_name() {
    let info = timezone_info_from_posix_tz("IST-2IDT,M3.4.4/26,M10.5.0", Some("Israel Standard Time"), JUNE_2026)
        .expect("a valid TZ string");

    assert_eq!(info.standard_name.to_native().unwrap(), "Jerusalem Standard Time");
    assert_eq!(info.daylight_name.to_native().unwrap(), "Jerusalem Daylight Time");
}

/// The day after the fourth Thursday of March 2026, March 27, is its last Friday.
// oracle: reference Windows 11 26200 time zone data for "Israel Standard Time" (read through .NET TimeZoneInfo)
// oracle: spec RFC 8536 §3.3.1 (transition hours from -167 to 167)
#[test]
fn transition_past_midnight_becomes_the_weekday_it_falls_on() {
    let info = timezone_info_from_posix_tz("IST-2IDT,M3.4.4/26,M10.5.0", Some("Israel Standard Time"), JUNE_2026)
        .expect("a valid TZ string");

    assert_eq!(info.bias, -120);
    assert_eq!(
        info.daylight_date,
        transition(Month::March, DayOfWeek::Friday, DayOfWeekOccurrence::Last, 2)
    );
    assert_eq!(
        info.standard_date,
        transition(Month::October, DayOfWeek::Sunday, DayOfWeekOccurrence::Last, 2)
    );
}

/// The day before the last Sunday of March 2026, March 28, is its last Saturday.
// oracle: reference Windows 11 26200 time zone data for "Greenland Standard Time" (read through .NET TimeZoneInfo)
// oracle: spec RFC 8536 §3.3.1 (transition hours from -167 to 167)
#[test]
fn transition_before_midnight_becomes_the_weekday_it_falls_on() {
    let info = timezone_info_from_posix_tz(
        "<-02>2<-01>,M3.5.0/-1,M10.5.0/0",
        Some("Greenland Standard Time"),
        JUNE_2026,
    )
    .expect("a valid TZ string");

    assert_eq!(info.bias, 120);
    assert_eq!(
        info.daylight_date,
        transition(Month::March, DayOfWeek::Saturday, DayOfWeekOccurrence::Last, 23)
    );
    assert_eq!(
        info.standard_date,
        transition(Month::October, DayOfWeek::Sunday, DayOfWeekOccurrence::Last, 0)
    );
}

#[rstest]
// oracle: reference Windows 11 26200 time zone data for "Pacific SA Standard Time" (read through .NET TimeZoneInfo)
#[case::santiago(
    "<-04>4<-03>,M9.1.6/24,M4.1.6/24",
    "Pacific SA Standard Time",
    end_of_day(Month::September, DayOfWeek::Saturday, DayOfWeekOccurrence::First),
    end_of_day(Month::April, DayOfWeek::Saturday, DayOfWeekOccurrence::First)
)]
// oracle: reference Windows 11 26200 time zone data for "Egypt Standard Time" (read through .NET TimeZoneInfo)
#[case::cairo(
    "EET-2EEST,M4.5.5/0,M10.5.4/24",
    "Egypt Standard Time",
    transition(Month::April, DayOfWeek::Friday, DayOfWeekOccurrence::Last, 0),
    end_of_day(Month::October, DayOfWeek::Thursday, DayOfWeekOccurrence::Last)
)]
fn transition_at_midnight_ending_a_day_is_the_last_millisecond_of_that_day(
    #[case] posix_tz: &str,
    #[case] windows_id: &str,
    #[case] daylight_date: OptionalSystemTime,
    #[case] standard_date: OptionalSystemTime,
) {
    let info = timezone_info_from_posix_tz(posix_tz, Some(windows_id), JUNE_2026).expect("a valid TZ string");

    assert_eq!(info.daylight_date, daylight_date);
    assert_eq!(info.standard_date, standard_date);
}

// oracle: spec RFC 8536 §3.3.1 ("EST5EDT,0/0,J365/25" is daylight saving time all year)
#[test]
fn daylight_saving_time_all_year_is_a_fixed_bias() {
    let info = timezone_info_from_posix_tz("EST5EDT,0/0,J365/25", Some("Eastern Standard Time"), JUNE_2026);

    assert_eq!(
        info,
        Some(without_daylight_time(
            240,
            "Eastern Standard Time",
            "Eastern Daylight Time"
        ))
    );
}

/// Without rules, daylight time follows the default rules: from the second Sunday of March to the first Sunday of
/// November, both at 02:00.
// oracle: reference IANA tz code localtime.c (TZDEFRULESTRING is ",M3.2.0,M11.1.0")
// oracle: spec POSIX.1-2017 §8.3 (a rule without a time is at 02:00)
#[test]
fn daylight_time_without_rules_uses_the_default_rules() {
    assert_eq!(
        timezone_info_from_posix_tz("EST5EDT", None, JUNE_2026),
        Some(TimezoneInfo {
            bias: 300,
            standard_name: "Client Local Time".into(),
            standard_date: transition(Month::November, DayOfWeek::Sunday, DayOfWeekOccurrence::First, 2),
            standard_bias: 0,
            daylight_name: "".into(),
            daylight_date: transition(Month::March, DayOfWeek::Sunday, DayOfWeekOccurrence::Second, 2),
            daylight_bias: -60,
        })
    );
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:winpr/libwinpr/timezone/timezone.c (GetDynamicTimeZoneInformation names an unmapped zone "Client Local Time")
#[test]
fn zone_without_windows_key_name_keeps_its_bias() {
    assert_eq!(
        timezone_info_from_posix_tz("<+0330>-3:30", None, JUNE_2026),
        Some(without_daylight_time(-210, "Client Local Time", ""))
    );
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (wDay is the occurrence of wDayOfWeek in wMonth, 5 for the last one)
// oracle: reference Python 3 datetime.date.strftime("%A") (the weekday of each date)
#[rstest]
#[case::first_week(2026, 11, 1, Month::November, DayOfWeek::Sunday, DayOfWeekOccurrence::First)]
#[case::second_week(2026, 3, 8, Month::March, DayOfWeek::Sunday, DayOfWeekOccurrence::Second)]
#[case::fourth_week(2026, 4, 22, Month::April, DayOfWeek::Wednesday, DayOfWeekOccurrence::Fourth)]
#[case::fourth_and_last_week(2026, 10, 25, Month::October, DayOfWeek::Sunday, DayOfWeekOccurrence::Last)]
#[case::leap_day(2024, 2, 29, Month::February, DayOfWeek::Thursday, DayOfWeekOccurrence::Last)]
#[case::end_of_year(2026, 12, 31, Month::December, DayOfWeek::Thursday, DayOfWeekOccurrence::Last)]
fn absolute_date_becomes_the_weekday_it_falls_on(
    #[case] year: u16,
    #[case] month: u16,
    #[case] day: u16,
    #[case] expected_month: Month,
    #[case] expected_day_of_week: DayOfWeek,
    #[case] expected_occurrence: DayOfWeekOccurrence,
) {
    assert_eq!(
        day_in_month_date(year, month, day),
        Some((expected_month, expected_day_of_week, expected_occurrence))
    );
}

// oracle: reference Gregorian calendar (no February 29 in 2025, no month 13, no day 0 or 31 in April)
#[rstest]
#[case::not_a_leap_year(2025, 2, 29)]
#[case::month_0(2026, 0, 1)]
#[case::month_13(2026, 13, 1)]
#[case::day_0(2026, 4, 0)]
#[case::day_31_of_april(2026, 4, 31)]
fn nonexistent_date_has_no_day_in_month_date(#[case] year: u16, #[case] month: u16, #[case] day: u16) {
    assert_eq!(day_in_month_date(year, month, day), None);
}

// oracle: spec POSIX.1-2017 §8.3 (TZ) and RFC 8536 §3.3.1 (its extensions)
#[rstest]
#[case::empty("")]
#[case::missing_offset("EST")]
#[case::short_name("ES5")]
#[case::unterminated_quoted_name("<+03-3")]
#[case::offset_beyond_24_hours("EST25")]
#[case::one_rule("EST5EDT,M3.2.0")]
#[case::month_13("EST5EDT,M13.2.0,M11.1.0")]
#[case::week_6("EST5EDT,M3.6.0,M11.1.0")]
#[case::weekday_7("EST5EDT,M3.2.7,M11.1.0")]
#[case::julian_day_0("EST5EDT,J0,J365")]
#[case::zero_based_day_366("EST5EDT,0,366")]
#[case::time_beyond_167_hours("EST5EDT,M3.2.0/168,M11.1.0")]
#[case::minutes_60("EST5:60")]
#[case::trailing_text("EST5EDT,M3.2.0,M11.1.0 ")]
fn invalid_posix_tz_strings_are_rejected(#[case] posix_tz: &str) {
    assert_eq!(timezone_info_from_posix_tz(posix_tz, None, JUNE_2026), None);
}

/// Unix times around 2026, where generated transitions fall in the year being read, or anywhere.
fn unix_time() -> impl Strategy<Value = i64> {
    prop_oneof![1_700_000_000i64..1_900_000_000, any::<i64>()]
}

/// POSIX TZ strings, valid or close to valid.
fn posix_tz() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("EST5EDT,M3.2.0,M11.1.0".to_owned()),
        Just("<+00>0".to_owned()),
        "[A-Z<>+0-9,.:/MJ-]{0,32}",
    ]
}

// oracle: mutant panicking on a crafted TZif file or POSIX TZ string, or overflowing on a time outside years 1 to 9999 (TZif files come from the file system, and TZ can name any file or string)
proptest! {
    #[test]
    fn any_tzif_is_read_without_panicking(
        local_time_types in prop::collection::vec((any::<i32>(), any::<bool>()), 1..4),
        transitions in prop::collection::vec((unix_time(), 0u8..5), 0..8),
        footer in posix_tz(),
        unix_time in unix_time(),
    ) {
        let tzif = zone_tzif(&local_time_types, &transitions, &footer);

        let _ = timezone_info_from_tzif(&tzif, Some("Eastern Standard Time"), unix_time);
    }

    #[test]
    fn any_posix_tz_is_read_without_panicking(posix_tz in posix_tz(), unix_time in unix_time()) {
        let _ = timezone_info_from_posix_tz(&posix_tz, None, unix_time);
    }

    #[test]
    fn any_bytes_are_read_without_panicking(bytes in prop::collection::vec(any::<u8>(), 0..256), unix_time in unix_time()) {
        let mut tzif = b"TZif2".to_vec();
        tzif.extend(bytes);

        let _ = posix_tz_from_tzif(&tzif);
        let _ = timezone_info_from_tzif(&tzif, None, unix_time);
    }
}
