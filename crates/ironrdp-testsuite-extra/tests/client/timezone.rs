//! The local time zone the client sends, from what the operating system reports.

#[cfg(windows)]
mod windows_time_zone {
    use ironrdp_client::timezone::convert;
    use ironrdp_pdu::rdp::client_info::{
        DayOfWeek, DayOfWeekOccurrence, DynamicTimeZone, Month, OptionalSystemTime, SystemTime, TimezoneInfo,
    };
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION;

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
    #[rstest::rstest]
    #[case::standard_date_in_month_13(eastern(system_time(0, 13, 0, 1, 2), system_time(0, 3, 0, 2, 2)))]
    #[case::daylight_date_in_month_13(eastern(system_time(0, 11, 0, 1, 2), system_time(0, 13, 0, 1, 2)))]
    #[case::standard_date_on_february_29_of_a_common_year(eastern(
        system_time(2026, 2, 0, 29, 2),
        system_time(0, 3, 0, 2, 2)
    ))]
    #[case::daylight_date_on_february_29_of_a_common_year(eastern(
        system_time(0, 11, 0, 1, 2),
        system_time(2026, 2, 0, 29, 2)
    ))]
    #[case::no_standard_date(eastern(system_time(0, 0, 0, 0, 0), system_time(0, 3, 0, 2, 2)))]
    #[case::no_daylight_date(eastern(system_time(0, 11, 0, 1, 2), system_time(0, 0, 0, 0, 0)))]
    fn zone_with_one_invalid_transition_is_sent_without_daylight_saving_time(
        #[case] info: DYNAMIC_TIME_ZONE_INFORMATION,
    ) {
        let (timezone_info, _) = convert(&info);

        assert_eq!(timezone_info.standard_date, OptionalSystemTime(None));
        assert_eq!(timezone_info.daylight_date, OptionalSystemTime(None));
        assert_eq!(timezone_info.daylight_bias, 0);
        assert_eq!(timezone_info.bias, 300);
    }
}

#[cfg(unix)]
mod tz_variable {
    use ironrdp_client::timezone::time_zone_from_tz;
    use ironrdp_pdu::rdp::client_info::{DynamicTimeZone, TimezoneInfo};

    /// An empty `TZ` selects UTC rather than the system time zone, so the client sends the time zone its clock uses.
    // oracle: reference glibc tzset (an empty TZ is UTC; `TZ= date` prints "Universal+0000" on Ubuntu 24.04)
    // oracle: reference Windows 11 26200 time zone data for "UTC" (read through .NET TimeZoneInfo)
    #[test]
    fn empty_tz_is_utc() {
        assert_eq!(
            time_zone_from_tz(Some("")),
            Some((
                TimezoneInfo {
                    bias: 0,
                    standard_name: "Coordinated Universal Time".to_owned(),
                    daylight_name: "Coordinated Universal Time".to_owned(),
                    ..TimezoneInfo::default()
                },
                Some(DynamicTimeZone {
                    key_name: "UTC".to_owned(),
                    daylight_time_disabled: false,
                }),
            ))
        );
    }

    /// A `TZ` value that names no zoneinfo file is a POSIX TZ string, which has no Windows key name.
    // oracle: spec POSIX.1-2017 §8.3 (TZ)
    // oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:winpr/libwinpr/timezone/timezone.c (an unmapped zone is "Client Local Time")
    #[test]
    fn posix_tz_value_is_sent_without_key_name() {
        assert_eq!(
            time_zone_from_tz(Some("<+0330>-3:30")),
            Some((
                TimezoneInfo {
                    bias: -210,
                    standard_name: "Client Local Time".to_owned(),
                    ..TimezoneInfo::default()
                },
                None,
            ))
        );
    }
}
