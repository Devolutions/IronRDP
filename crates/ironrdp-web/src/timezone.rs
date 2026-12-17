//! The time zone the client sends in its Client Info PDU: the browser's, as it is at connect.
//!
//! The zone goes in [2.2.1.11.1.1.1.1 Time Zone Information (TS_TIME_ZONE_INFORMATION)][MS-RDPBCGR].
//! A server that redirects the client's time zone (the `fEnableTimeZoneRedirection` policy) gives the session this zone, so the session's clock and file times read as the user's own.
//! The connector's default is UTC, which such a server would impose on every browser session.
//!
//! The browser gives its current offset (`Date.getTimezoneOffset()`) and its zone's IANA name (`Intl.DateTimeFormat().resolvedOptions().timeZone`), but not the zone's daylight saving rules.
//! The client therefore sends no transition dates (every field zero), so the session keeps the offset the browser had at connect, and a daylight saving change during the session shows at the next connect.
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/526ed635-d7a9-4d3c-bbe1-4e3fb17585f4

use ironrdp::pdu::rdp::client_info::{OptionalSystemTime, TimezoneInfo};

/// UTF-16 code units a zone name may take: the field holds 32, with the null that ends it.
const MAX_NAME_UNITS: usize = 31;

/// The largest offset from UTC any zone has, in minutes (UTC+14:00; the westmost is UTC-12:00).
const MAX_BIAS_MINUTES: f64 = 14.0 * 60.0;

/// The browser's time zone now.
pub(crate) fn browser_timezone_info() -> TimezoneInfo {
    let offset_minutes = js_sys::Date::new_0().get_timezone_offset();
    let options = js_sys::Intl::DateTimeFormat::new(&js_sys::Array::new(), &js_sys::Object::new()).resolved_options();
    let name = js_sys::Reflect::get(&options, &wasm_bindgen::JsValue::from_str("timeZone"))
        .ok()
        .and_then(|value| value.as_string());
    timezone_info(offset_minutes, name.as_deref())
}

/// A zone `offset_minutes` behind UTC, with no daylight saving.
/// `Date.getTimezoneOffset()` and Windows' Bias share that sign (UTC = local time + bias).
/// An offset that is not a number, or beyond any zone's, is sent as UTC.
fn timezone_info(offset_minutes: f64, name: Option<&str>) -> TimezoneInfo {
    let bias = if offset_minutes.is_finite() && offset_minutes.abs() <= MAX_BIAS_MINUTES {
        whole_minutes(offset_minutes)
    } else {
        0
    };
    let name = name.map(truncate_name).unwrap_or_default();

    TimezoneInfo {
        bias,
        standard_name: name.clone().into(),
        standard_date: OptionalSystemTime(None),
        standard_bias: 0,
        daylight_name: name.into(),
        daylight_date: OptionalSystemTime(None),
        daylight_bias: 0,
    }
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "called with a finite offset within MAX_BIAS_MINUTES"
)]
fn whole_minutes(minutes: f64) -> i32 {
    minutes.round() as i32
}

fn truncate_name(name: &str) -> String {
    let mut units = 0;
    name.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= MAX_NAME_UNITS
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn bias_has_the_browsers_sign() {
        // oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (UTC = local time + Bias), with ECMA-262 §21.4.4.11 (getTimezoneOffset is UTC minus local time, in minutes).
        // Pacific Standard Time: UTC-08:00, getTimezoneOffset() 480.
        assert_eq!(timezone_info(480.0, None).bias, 480);
        // India: UTC+05:30, getTimezoneOffset() -330.
        assert_eq!(timezone_info(-330.0, None).bias, -330);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn no_daylight_saving_rules_are_sent() {
        let info = timezone_info(-60.0, Some("Europe/Berlin"));
        // oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 (dates with every field zero mean the client does not support daylight saving time).
        assert_eq!(info.standard_date, OptionalSystemTime(None));
        assert_eq!(info.daylight_date, OptionalSystemTime(None));
        // oracle: mutant names other than the browser's zone.
        assert_eq!(info.standard_name.to_native().unwrap(), "Europe/Berlin");
        assert_eq!(info.daylight_name.to_native().unwrap(), "Europe/Berlin");
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn an_offset_no_zone_has_is_sent_as_utc() {
        // oracle: mutant an offset that is not a number, or beyond any zone's, sent as it is.
        assert_eq!(timezone_info(f64::NAN, None).bias, 0);
        assert_eq!(timezone_info(100_000.0, None).bias, 0);
        // oracle: reference IANA time zone database (Pacific/Kiritimati, UTC+14:00, the largest offset).
        assert_eq!(timezone_info(-840.0, None).bias, -840);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_long_name_leaves_room_for_the_null() {
        // oracle: mutant a name cut past 31 UTF-16 code units, leaving no null in the 32-unit field.
        let info = timezone_info(180.0, Some("America/Argentina/ComodRivadavia"));
        assert_eq!(
            info.standard_name.to_native().unwrap(),
            "America/Argentina/ComodRivadavi"
        );
    }
}
