//! The time zone the client sends in its Client Info PDU: the browser's, as it is at connect.
//!
//! The zone goes in [2.2.1.11.1.1.1.1 Time Zone Information (TS_TIME_ZONE_INFORMATION)][MS-RDPBCGR],
//! and its Windows key name goes in `dynamicDSTTimeZoneKeyName` of [2.2.1.11.1.1.1 Extended Info
//! Packet (TS_EXTENDED_INFO_PACKET)][ext-info]. A server that redirects the client's time zone
//! (`fEnableTimeZoneRedirection`) gives the session this zone, so the session's clock and file times
//! follow the user's Windows time zone and daylight saving rules instead of a raw IANA name with DST
//! disabled.
//!
//! The browser gives its offset at any instant (`Date.getTimezoneOffset()`) and its zone's IANA name
//! (`Intl.DateTimeFormat().resolvedOptions().timeZone`). The client maps the IANA name with
//! `ironrdp::connector::timezone` and probes `Date.getTimezoneOffset()` across the local calendar year
//! to derive standard bias, daylight bias, and transition dates in Windows `SYSTEMTIME` day-in-month
//! format.
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/526ed635-d7a9-4d3c-bbe1-4e3fb17585f4
//! [ext-info]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/05ada9e4-a468-494b-8694-eb806a0ecc89

use ironrdp::connector::timezone;
use ironrdp::pdu::rdp::client_info::{DynamicTimeZone, OptionalSystemTime, TimezoneInfo};

/// The largest offset from UTC any zone has, in minutes (UTC+14:00; the westmost is UTC-12:00).
const MAX_BIAS_MINUTES: f64 = 14.0 * 60.0;

/// The browser's time zone and matching Windows Dynamic DST key, if its IANA name maps to one.
pub(crate) fn browser_timezone() -> (TimezoneInfo, Option<DynamicTimeZone>) {
    // UNTESTED: Reads the browser's `Date` and `Intl` APIs directly; unit tests cover `timezone_from_probe`.
    // When changing this function, verify the redirected zone against a Windows session host with
    // `fEnableTimeZoneRedirection` enabled.
    let now = js_sys::Date::new_0();
    let now_offset = now.get_timezone_offset();
    let year = i64::from(now.get_full_year());
    let options = js_sys::Intl::DateTimeFormat::new(&js_sys::Array::new(), &js_sys::Object::new()).resolved_options();
    let name = js_sys::Reflect::get(&options, &wasm_bindgen::JsValue::from_str("timeZone"))
        .ok()
        .and_then(|value| value.as_string());

    timezone_from_probe(year, now_offset, name.as_deref(), |utc_sec| {
        sanitize_offset(offset_at_utc_sec(utc_sec))
    })
}

fn offset_at_utc_sec(utc_sec: i64) -> f64 {
    let Some(utc_ms) = utc_sec_to_ms_f64(utc_sec) else {
        return f64::NAN;
    };
    js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(utc_ms)).get_timezone_offset()
}

/// Derives `TimezoneInfo` and `DynamicTimeZone` for local calendar `year` by probing UTC offsets across the year.
///
/// `Date.getTimezoneOffset()` and Windows' `Bias` share the same sign (`UTC = local time + bias`).
/// An offset that is not a number, or beyond any zone's, is sent as UTC with no dynamic key.
fn timezone_from_probe(
    year: i64,
    now_offset: f64,
    iana: Option<&str>,
    offset_at: impl Fn(i64) -> Option<i32>,
) -> (TimezoneInfo, Option<DynamicTimeZone>) {
    let fallback_name = iana.unwrap_or_default();
    let Some(current_bias) = sanitize_offset(now_offset) else {
        let truncated = timezone::truncate_name(fallback_name);
        let info = TimezoneInfo {
            bias: 0,
            standard_name: truncated.clone(),
            standard_date: OptionalSystemTime(None),
            standard_bias: 0,
            daylight_name: truncated,
            daylight_date: OptionalSystemTime(None),
            daylight_bias: 0,
        };
        return (info, None);
    };

    let windows_id = iana.and_then(timezone::windows_zone_id);
    let info = timezone::timezone_info_from_offset_probe(year, current_bias, windows_id, fallback_name, offset_at)
        .unwrap_or_else(|| {
            let (standard_name, daylight_name) = match windows_id {
                Some(id) => {
                    let (standard, daylight) = timezone::windows_zone_names(id);
                    (timezone::truncate_name(&standard), timezone::truncate_name(&daylight))
                }
                None => {
                    let truncated = timezone::truncate_name(fallback_name);
                    (truncated.clone(), truncated)
                }
            };
            TimezoneInfo {
                bias: current_bias,
                standard_name,
                standard_date: OptionalSystemTime(None),
                standard_bias: 0,
                daylight_name,
                daylight_date: OptionalSystemTime(None),
                daylight_bias: 0,
            }
        });
    let dynamic_time_zone = windows_id.map(|id| DynamicTimeZone {
        key_name: id.to_owned(),
        daylight_time_disabled: false,
    });

    (info, dynamic_time_zone)
}

fn sanitize_offset(offset_minutes: f64) -> Option<i32> {
    (offset_minutes.is_finite() && offset_minutes.abs() <= MAX_BIAS_MINUTES).then(|| whole_minutes(offset_minutes))
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "called with a finite offset within MAX_BIAS_MINUTES"
)]
fn whole_minutes(minutes: f64) -> i32 {
    minutes.round() as i32
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "calendar years 1..=9999 in milliseconds fit within f64's exact 53-bit integer range"
)]
fn utc_sec_to_ms_f64(utc_sec: i64) -> Option<f64> {
    utc_sec.checked_mul(1_000).map(|ms| ms as f64)
}

#[cfg(test)]
mod tests {
    use ironrdp::pdu::rdp::client_info::{DayOfWeek, DayOfWeekOccurrence, Month, SystemTime};

    use super::*;

    const SECONDS_PER_HOUR: i64 = 3_600;
    const SECONDS_PER_DAY: i64 = 86_400;

    fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
        let adjusted_year = if month <= 2 { year - 1 } else { year };
        let era = adjusted_year.div_euclid(400);
        let year_of_era = adjusted_year - era * 400;
        let day_of_year = (153 * (month + if 2 < month { -3 } else { 9 }) + 2) / 5 + day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era - 719_468
    }

    fn utc_instant(year: i64, month: i64, day: i64, hour: i64) -> i64 {
        days_from_civil(year, month, day) * SECONDS_PER_DAY + hour * SECONDS_PER_HOUR
    }

    fn fixed(offset_minutes: f64, name: Option<&str>) -> (TimezoneInfo, Option<DynamicTimeZone>) {
        timezone_from_probe(2026, offset_minutes, name, |_| sanitize_offset(offset_minutes))
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn bias_has_the_browsers_sign() {
        // oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (UTC = local time + Bias), with ECMA-262 §21.4.4.11 (getTimezoneOffset is UTC minus local time, in minutes).
        // Pacific Standard Time: UTC-08:00, getTimezoneOffset() 480.
        assert_eq!(fixed(480.0, None).0.bias, 480);
        // India: UTC+05:30, getTimezoneOffset() -330.
        assert_eq!(fixed(-330.0, None).0.bias, -330);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn an_offset_no_zone_has_is_sent_as_utc() {
        // oracle: mutant an offset that is not a number, or beyond any zone's, sent as it is or paired with a dynamic key.
        assert_eq!(fixed(f64::NAN, None).0.bias, 0);
        assert_eq!(fixed(100_000.0, None).0.bias, 0);
        let (invalid_info, invalid_dynamic) = fixed(f64::NAN, Some("America/Los_Angeles"));
        assert_eq!(invalid_info.bias, 0);
        assert_eq!(invalid_dynamic, None);
        // oracle: reference IANA time zone database (Pacific/Kiritimati, UTC+14:00, the largest offset).
        assert_eq!(fixed(-840.0, None).0.bias, -840);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn northern_hemisphere_dst_maps_to_windows_zone_and_rules() {
        // oracle: reference IANA America/Los_Angeles 2026 transitions (2026-03-08 10:00Z and 2026-11-01 09:00Z).
        let spring_utc = utc_instant(2026, 3, 8, 10);
        let fall_utc = utc_instant(2026, 11, 1, 9);
        let (info, dynamic) = timezone_from_probe(2026, 480.0, Some("America/Los_Angeles"), |utc| {
            Some(if (spring_utc..fall_utc).contains(&utc) {
                420
            } else {
                480
            })
        });

        assert_eq!(info.bias, 480);
        assert_eq!(info.standard_bias, 0);
        assert_eq!(info.daylight_bias, -60);
        assert_eq!(info.standard_name, "Pacific Standard Time");
        assert_eq!(info.daylight_name, "Pacific Daylight Time");
        assert_eq!(
            info.daylight_date,
            OptionalSystemTime(Some(SystemTime {
                month: Month::March,
                day_of_week: DayOfWeek::Sunday,
                day: DayOfWeekOccurrence::Second,
                hour: 2,
                minute: 0,
                second: 0,
                milliseconds: 0,
            }))
        );
        assert_eq!(
            info.standard_date,
            OptionalSystemTime(Some(SystemTime {
                month: Month::November,
                day_of_week: DayOfWeek::Sunday,
                day: DayOfWeekOccurrence::First,
                hour: 2,
                minute: 0,
                second: 0,
                milliseconds: 0,
            }))
        );
        assert_eq!(
            dynamic,
            Some(DynamicTimeZone {
                key_name: "Pacific Standard Time".to_owned(),
                daylight_time_disabled: false,
            })
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn southern_hemisphere_dst_maps_to_windows_zone_and_rules() {
        // oracle: reference IANA Australia/Sydney 2026 transitions (2026-04-04 16:00Z and 2026-10-03 16:00Z).
        let fall_utc = utc_instant(2026, 4, 4, 16);
        let spring_utc = utc_instant(2026, 10, 3, 16);
        let (info, dynamic) = timezone_from_probe(2026, -600.0, Some("Australia/Sydney"), |utc| {
            Some(if (fall_utc..spring_utc).contains(&utc) {
                -600
            } else {
                -660
            })
        });

        assert_eq!(info.bias, -600);
        assert_eq!(info.standard_bias, 0);
        assert_eq!(info.daylight_bias, -60);
        assert_eq!(info.standard_name, "AUS Eastern Standard Time");
        assert_eq!(info.daylight_name, "AUS Eastern Daylight Time");
        assert_eq!(
            info.standard_date,
            OptionalSystemTime(Some(SystemTime {
                month: Month::April,
                day_of_week: DayOfWeek::Sunday,
                day: DayOfWeekOccurrence::First,
                hour: 3,
                minute: 0,
                second: 0,
                milliseconds: 0,
            }))
        );
        assert_eq!(
            info.daylight_date,
            OptionalSystemTime(Some(SystemTime {
                month: Month::October,
                day_of_week: DayOfWeek::Sunday,
                day: DayOfWeekOccurrence::First,
                hour: 2,
                minute: 0,
                second: 0,
                milliseconds: 0,
            }))
        );
        assert_eq!(
            dynamic,
            Some(DynamicTimeZone {
                key_name: "AUS Eastern Standard Time".to_owned(),
                daylight_time_disabled: false,
            })
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn last_weekday_and_negative_iana_dst_map_to_windows_rules() {
        // oracle: reference IANA Europe/Berlin 2026 transitions (2026-03-29 01:00Z and 2026-10-25 01:00Z).
        let berlin_spring = utc_instant(2026, 3, 29, 1);
        let berlin_fall = utc_instant(2026, 10, 25, 1);
        let (berlin, berlin_dyn) = timezone_from_probe(2026, -60.0, Some("Europe/Berlin"), |utc| {
            Some(if (berlin_spring..berlin_fall).contains(&utc) {
                -120
            } else {
                -60
            })
        });

        assert_eq!(berlin.bias, -60);
        assert_eq!(berlin.daylight_bias, -60);
        assert_eq!(berlin.standard_name, "W. Europe Standard Time");
        assert_eq!(berlin.daylight_name, "W. Europe Daylight Time");
        assert_eq!(
            berlin.daylight_date,
            OptionalSystemTime(Some(SystemTime {
                month: Month::March,
                day_of_week: DayOfWeek::Sunday,
                day: DayOfWeekOccurrence::Last,
                hour: 2,
                minute: 0,
                second: 0,
                milliseconds: 0,
            }))
        );
        assert_eq!(
            berlin.standard_date,
            OptionalSystemTime(Some(SystemTime {
                month: Month::October,
                day_of_week: DayOfWeek::Sunday,
                day: DayOfWeekOccurrence::Last,
                hour: 3,
                minute: 0,
                second: 0,
                milliseconds: 0,
            }))
        );
        assert_eq!(
            berlin_dyn,
            Some(DynamicTimeZone {
                key_name: "W. Europe Standard Time".to_owned(),
                daylight_time_disabled: false,
            })
        );

        // oracle: reference Windows GMT Standard Time (Europe/Dublin uses negative DST in IANA but Windows models GMT as standard and IST as daylight).
        let (dublin, dublin_dyn) = timezone_from_probe(2026, 0.0, Some("Europe/Dublin"), |utc| {
            Some(if (berlin_spring..berlin_fall).contains(&utc) {
                -60
            } else {
                0
            })
        });

        assert_eq!(dublin.bias, 0);
        assert_eq!(dublin.daylight_bias, -60);
        assert_eq!(dublin.standard_name, "GMT Standard Time");
        assert_eq!(dublin.daylight_name, "GMT Daylight Time");
        assert_eq!(
            dublin.daylight_date,
            OptionalSystemTime(Some(SystemTime {
                month: Month::March,
                day_of_week: DayOfWeek::Sunday,
                day: DayOfWeekOccurrence::Last,
                hour: 1,
                minute: 0,
                second: 0,
                milliseconds: 0,
            }))
        );
        assert_eq!(
            dublin.standard_date,
            OptionalSystemTime(Some(SystemTime {
                month: Month::October,
                day_of_week: DayOfWeek::Sunday,
                day: DayOfWeekOccurrence::Last,
                hour: 2,
                minute: 0,
                second: 0,
                milliseconds: 0,
            }))
        );
        assert_eq!(
            dublin_dyn,
            Some(DynamicTimeZone {
                key_name: "GMT Standard Time".to_owned(),
                daylight_time_disabled: false,
            })
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn sub_hour_dst_bias_is_preserved() {
        // oracle: reference IANA Australia/Lord_Howe 2026 transitions (30-minute DST shift).
        let fall_utc = utc_instant(2026, 4, 4, 15);
        let spring_utc = utc_instant(2026, 10, 3, 15) + 30 * 60;
        let (info, dynamic) = timezone_from_probe(2026, -630.0, Some("Australia/Lord_Howe"), |utc| {
            Some(if (fall_utc..spring_utc).contains(&utc) {
                -630
            } else {
                -660
            })
        });

        assert_eq!(info.bias, -630);
        assert_eq!(info.daylight_bias, -30);
        assert_eq!(info.standard_name, "Lord Howe Standard Time");
        assert_eq!(info.daylight_name, "Lord Howe Daylight Time");
        assert_eq!(
            dynamic,
            Some(DynamicTimeZone {
                key_name: "Lord Howe Standard Time".to_owned(),
                daylight_time_disabled: false,
            })
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn fixed_offset_windows_zones_and_aliases_map_without_dates() {
        // oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (dates with every field zero mean no daylight saving rules).
        let (phoenix, phoenix_dyn) = fixed(420.0, Some("America/Phoenix"));
        assert_eq!(phoenix.bias, 420);
        assert_eq!(phoenix.standard_name, "US Mountain Standard Time");
        assert_eq!(phoenix.standard_date, OptionalSystemTime(None));
        assert_eq!(phoenix.daylight_date, OptionalSystemTime(None));
        assert_eq!(
            phoenix_dyn,
            Some(DynamicTimeZone {
                key_name: "US Mountain Standard Time".to_owned(),
                daylight_time_disabled: false,
            })
        );

        let (utc, utc_dyn) = fixed(0.0, Some("UTC"));
        assert_eq!(utc.standard_name, "Coordinated Universal Time");
        assert_eq!(
            utc_dyn,
            Some(DynamicTimeZone {
                key_name: "UTC".to_owned(),
                daylight_time_disabled: false,
            })
        );

        let (india, india_dyn) = fixed(-330.0, Some("Asia/Kolkata"));
        assert_eq!(india.standard_name, "India Standard Time");
        assert_eq!(
            india_dyn,
            Some(DynamicTimeZone {
                key_name: "India Standard Time".to_owned(),
                daylight_time_disabled: false,
            })
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn more_than_two_transitions_or_offsets_fall_back_to_current_offset() {
        // oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 holds at most one DST period per year; extra transitions or offsets fall back.
        let t1 = utc_instant(2026, 2, 15, 2);
        let t2 = utc_instant(2026, 3, 22, 2);
        let t3 = utc_instant(2026, 6, 1, 2);
        let t4 = utc_instant(2026, 10, 25, 2);
        let (four, _) = timezone_from_probe(2026, -60.0, Some("Africa/Casablanca"), |utc| {
            let is_paused = (t1..t2).contains(&utc) || (t3..t4).contains(&utc);
            Some(if is_paused { 0 } else { -60 })
        });
        assert_eq!(four.bias, -60);
        assert_eq!(four.daylight_bias, 0);
        assert_eq!(four.standard_date, OptionalSystemTime(None));
        assert_eq!(four.daylight_date, OptionalSystemTime(None));

        let mid = utc_instant(2026, 7, 1, 0);
        let (three_offsets, _) = timezone_from_probe(2026, 300.0, Some("America/New_York"), |utc| {
            Some(if utc < t1 {
                360
            } else if utc < mid {
                300
            } else {
                240
            })
        });
        assert_eq!(three_offsets.bias, 300);
        assert_eq!(three_offsets.daylight_bias, 0);
        assert_eq!(three_offsets.standard_date, OptionalSystemTime(None));
        assert_eq!(three_offsets.daylight_date, OptionalSystemTime(None));

        let (single, _) = timezone_from_probe(2026, 420.0, Some("America/Phoenix"), |utc| {
            Some(if utc < mid { 480 } else { 420 })
        });
        assert_eq!(single.bias, 420);
        assert_eq!(single.daylight_bias, 0);
        assert_eq!(single.standard_date, OptionalSystemTime(None));
        assert_eq!(single.daylight_date, OptionalSystemTime(None));
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn probe_failure_falls_back_to_current_offset() {
        // oracle: mutant a failed offset probe drops the zone or sends partial DST dates instead of the current offset.
        let (info, dynamic) = timezone_from_probe(2026, 480.0, Some("America/Los_Angeles"), |_| None);
        assert_eq!(info.bias, 480);
        assert_eq!(info.daylight_bias, 0);
        assert_eq!(info.standard_date, OptionalSystemTime(None));
        assert_eq!(info.daylight_date, OptionalSystemTime(None));
        assert_eq!(info.standard_name, "Pacific Standard Time");
        assert_eq!(
            dynamic,
            Some(DynamicTimeZone {
                key_name: "Pacific Standard Time".to_owned(),
                daylight_time_disabled: false,
            })
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn unmapped_zone_falls_back_to_truncated_name_without_dynamic_key() {
        // oracle: mutant a name cut past 31 UTF-16 code units, leaving no null in the 32-unit field.
        let (info, dynamic) = fixed(180.0, Some("America/Argentina/ComodRivadavia"));
        assert_eq!(info.standard_name, "America/Argentina/ComodRivadavi");
        assert_eq!(info.daylight_name, "America/Argentina/ComodRivadavi");
        assert_eq!(dynamic, None);
    }
}
