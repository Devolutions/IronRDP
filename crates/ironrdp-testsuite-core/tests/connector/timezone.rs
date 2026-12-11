use ironrdp_connector::timezone::{
    day_in_month_date, iana_name_from_zoneinfo_path, posix_tz_from_tzif, timezone_info_from_posix_tz, windows_zone_id,
};
use ironrdp_pdu::rdp::client_info::{
    DayOfWeek, DayOfWeekOccurrence, Month, OptionalSystemTime, SystemTime, TimezoneInfo,
};
use rstest::rstest;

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
        standard_name: standard_name.to_owned(),
        standard_date: OptionalSystemTime(None),
        standard_bias: 0,
        daylight_name: daylight_name.to_owned(),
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

    let mut tzif = header(version);
    tzif.extend(data_block(4));
    if version != 0 {
        tzif.extend(header(version));
        tzif.extend(data_block(8));
        tzif.extend_from_slice(footer);
    }
    tzif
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

// oracle: reference Windows 11 26200 time zone data for "Eastern Standard Time" (read through .NET TimeZoneInfo)
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (Bias in minutes with UTC = local time + bias; DaylightBias added to Bias)
#[test]
fn northern_hemisphere_daylight_saving_time() {
    let info = timezone_info_from_posix_tz("EST5EDT,M3.2.0,M11.1.0", Some("Eastern Standard Time"), JUNE_2026);

    assert_eq!(
        info,
        Some(TimezoneInfo {
            bias: 300,
            standard_name: "Eastern Standard Time".to_owned(),
            standard_date: transition(Month::November, DayOfWeek::Sunday, DayOfWeekOccurrence::First, 2),
            standard_bias: 0,
            daylight_name: "Eastern Daylight Time".to_owned(),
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
            standard_name: "AUS Eastern Standard Time".to_owned(),
            standard_date: transition(Month::April, DayOfWeek::Sunday, DayOfWeekOccurrence::First, 3),
            standard_bias: 0,
            daylight_name: "AUS Eastern Daylight Time".to_owned(),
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

    assert_eq!(info.standard_name, "Jerusalem Standard Time");
    assert_eq!(info.daylight_name, "Jerusalem Daylight Time");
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

// oracle: reference Windows 11 26200 time zone data for "Pacific SA Standard Time" and "Egypt Standard Time" (read through .NET TimeZoneInfo)
#[test]
fn transition_at_midnight_ending_a_day_is_the_last_millisecond_of_that_day() {
    let santiago = timezone_info_from_posix_tz(
        "<-04>4<-03>,M9.1.6/24,M4.1.6/24",
        Some("Pacific SA Standard Time"),
        JUNE_2026,
    )
    .expect("a valid TZ string");
    assert_eq!(
        santiago.daylight_date,
        end_of_day(Month::September, DayOfWeek::Saturday, DayOfWeekOccurrence::First)
    );
    assert_eq!(
        santiago.standard_date,
        end_of_day(Month::April, DayOfWeek::Saturday, DayOfWeekOccurrence::First)
    );

    let cairo = timezone_info_from_posix_tz("EET-2EEST,M4.5.5/0,M10.5.4/24", Some("Egypt Standard Time"), JUNE_2026)
        .expect("a valid TZ string");
    assert_eq!(
        cairo.daylight_date,
        transition(Month::April, DayOfWeek::Friday, DayOfWeekOccurrence::Last, 0)
    );
    assert_eq!(
        cairo.standard_date,
        end_of_day(Month::October, DayOfWeek::Thursday, DayOfWeekOccurrence::Last)
    );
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

// oracle: reference IANA tz code localtime.c (TZDEFRULESTRING is ",M3.2.0,M11.1.0")
#[test]
fn daylight_time_without_rules_uses_the_default_rules() {
    assert_eq!(
        timezone_info_from_posix_tz("EST5EDT", None, JUNE_2026),
        timezone_info_from_posix_tz("EST5EDT,M3.2.0,M11.1.0", None, JUNE_2026)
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
