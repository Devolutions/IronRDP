use std::borrow::Cow;

use ironrdp_connector::timezone::{timezone_info_from_offset_probe, windows_zone_names};
use ironrdp_connector::{ClientConnector, ClientConnectorState, Sequence as _};
use ironrdp_core::{WriteBuf, decode, encode_vec};
use ironrdp_pdu::gcc::{ClientEarlyCapabilityFlags, ConferenceCreateResponse, ServerEarlyCapabilityFlags};
use ironrdp_pdu::mcs::{ConnectInitial, ConnectResponse, SendDataRequest};
use ironrdp_pdu::nego::SecurityProtocol;
use ironrdp_pdu::rdp::ClientInfoPdu;
use ironrdp_pdu::rdp::client_info::{
    DayOfWeek, DayOfWeekOccurrence, DynamicTimeZone, Month, OptionalSystemTime, SystemTime,
};
use ironrdp_pdu::x224::{X224, X224Data};
use ironrdp_testsuite_core::gcc::SERVER_GCC_WITHOUT_OPTIONAL_FIELDS;
use ironrdp_testsuite_core::mcs::CONNECT_RESPONSE;
use ironrdp_testsuite_core::security_data::SERVER_SECURITY_DATA_WITHOUT_OPTIONAL_FIELDS;

fn eastern() -> DynamicTimeZone {
    DynamicTimeZone {
        key_name: "Eastern Standard Time".to_owned(),
        daylight_time_disabled: false,
    }
}

/// A connector configured with `dynamic_time_zone` that has sent its MCS Connect Initial, with the client early
/// capability flags it sent.
fn connector_after_connect_initial(
    dynamic_time_zone: Option<DynamicTimeZone>,
) -> (ClientConnector, ClientEarlyCapabilityFlags) {
    let mut config = super::test_config();
    config.dynamic_time_zone = dynamic_time_zone;

    let mut connector = ClientConnector::new(config, "127.0.0.1:3389".parse().unwrap());
    connector.state = ClientConnectorState::BasicSettingsExchangeSendInitial {
        selected_protocol: SecurityProtocol::SSL,
    };

    let mut output = WriteBuf::new();
    connector.step(&[], None, &mut output).unwrap();
    let x224 = decode::<X224<X224Data<'_>>>(output.filled()).unwrap().0;
    let early_capability_flags = decode::<ConnectInitial>(x224.data.as_ref())
        .unwrap()
        .conference_create_request
        .into_gcc_blocks()
        .core
        .optional_data
        .early_capability_flags
        .expect("the connector emits early capability flags");

    (connector, early_capability_flags)
}

/// The Client Info PDU of a connector configured with Eastern Standard Time, after a server answering with
/// `server_flags` in its Server Core Data.
fn client_info_after_server_flags(server_flags: ServerEarlyCapabilityFlags) -> ClientInfoPdu {
    let (mut connector, _) = connector_after_connect_initial(Some(eastern()));

    let connect_response = {
        let mut gcc_blocks = SERVER_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
        gcc_blocks.core.optional_data.client_requested_protocols = Some(SecurityProtocol::SSL);
        gcc_blocks.core.optional_data.early_capability_flags = Some(server_flags);
        gcc_blocks.security = SERVER_SECURITY_DATA_WITHOUT_OPTIONAL_FIELDS.clone();

        let response = ConnectResponse {
            conference_create_response: ConferenceCreateResponse::new(0x79f3, gcc_blocks).unwrap(),
            ..CONNECT_RESPONSE.clone()
        };
        encode_vec(&X224(X224Data {
            data: Cow::Owned(encode_vec(&response).unwrap()),
        }))
        .unwrap()
    };
    connector.step(&connect_response, None, &mut WriteBuf::new()).unwrap();

    // The channel joins do not involve the time zone.
    connector.state = ClientConnectorState::SecureSettingsExchange {
        io_channel_id: 1003,
        user_channel_id: 1002,
    };
    let mut output = WriteBuf::new();
    connector.step_no_input(&mut output).unwrap();
    let data = decode::<X224<SendDataRequest<'_>>>(output.filled()).unwrap().0;
    decode::<ClientInfoPdu>(&data.user_data).unwrap()
}

// oracle: spec MS-RDPBCGR §2.2.1.3.2 (RNS_UD_CS_SUPPORT_DYNAMIC_TIME_ZONE: the client supports Dynamic DST)
#[test]
fn support_dynamic_time_zone_flag_follows_the_config() {
    let flag = ClientEarlyCapabilityFlags::SUPPORT_DYNAMIC_TIME_ZONE;
    let (_, without) = connector_after_connect_initial(None);
    let (_, with) = connector_after_connect_initial(Some(eastern()));

    assert!(!without.contains(flag));
    assert_eq!(with, without | flag);
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (product behavior notes 21 and 22: sent only when the server announces RNS_UD_SC_DYNAMIC_DST_SUPPORTED)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/gcc.c (updateEarlyServerCaps)
#[test]
fn dynamic_time_zone_is_sent_to_a_server_that_supports_it() {
    let client_info = client_info_after_server_flags(ServerEarlyCapabilityFlags::DYNAMIC_DST_SUPPORTED);

    assert_eq!(
        client_info.client_info.extra_info.optional_data.dynamic_time_zone(),
        Some(&eastern())
    );
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (product behavior notes 21 and 22: sent only when the server announces RNS_UD_SC_DYNAMIC_DST_SUPPORTED)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/gcc.c (updateEarlyServerCaps)
#[test]
fn dynamic_time_zone_is_withheld_from_a_server_without_support() {
    let client_info = client_info_after_server_flags(ServerEarlyCapabilityFlags::SKIP_CHANNELJOIN_SUPPORTED);

    assert!(
        client_info
            .client_info
            .extra_info
            .optional_data
            .dynamic_time_zone()
            .is_none()
    );
}

#[test]
fn windows_zone_names_resolves_standard_and_daylight_names() {
    // oracle: reference Windows TimeZoneNameMap (UTC maps to Coordinated Universal Time; standard zones replace Standard Time with Daylight Time).
    assert_eq!(
        windows_zone_names("Pacific Standard Time"),
        ("Pacific Standard Time".to_owned(), "Pacific Daylight Time".to_owned())
    );
    assert_eq!(
        windows_zone_names("UTC"),
        (
            "Coordinated Universal Time".to_owned(),
            "Coordinated Universal Time".to_owned()
        )
    );
}

#[test]
fn offset_probe_rejects_out_of_range_year_or_bias() {
    // oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1; year 0/10000 and offsets beyond UTC+14:00/UTC-14:00 are rejected.
    assert_eq!(timezone_info_from_offset_probe(0, 0, None, "UTC", |_| Some(0)), None);
    assert_eq!(
        timezone_info_from_offset_probe(10_000, 0, None, "UTC", |_| Some(0)),
        None
    );
    assert_eq!(
        timezone_info_from_offset_probe(2026, 841, None, "Bad", |_| Some(0)),
        None
    );
    assert_eq!(
        timezone_info_from_offset_probe(2026, -841, None, "Bad", |_| Some(0)),
        None
    );
}

#[test]
fn offset_probe_uses_local_midnight_boundaries_for_year() {
    // oracle: a transition at 2025-12-31 12:00Z is 2026-01-01 01:00 local in UTC+13 (inside local year 2026),
    // and 2026-12-31 12:00Z is 2027-01-01 01:00 local (outside local year 2026).
    const SECONDS_PER_HOUR: i64 = 3_600;
    const SECONDS_PER_DAY: i64 = 86_400;
    // 2026-01-01 00:00Z is day 20_454 since 1970-01-01.
    let jan_1_2026_utc = 20_454 * SECONDS_PER_DAY;
    let spring_in_2026_local = jan_1_2026_utc - 12 * SECONDS_PER_HOUR;
    let fall_in_2026_local = jan_1_2026_utc + 180 * SECONDS_PER_DAY;
    let next_year_local_transition = jan_1_2026_utc + 365 * SECONDS_PER_DAY - 12 * SECONDS_PER_HOUR;

    let info = timezone_info_from_offset_probe(2026, -780, None, "Extreme/East", |utc| {
        let is_daylight =
            (spring_in_2026_local..fall_in_2026_local).contains(&utc) || utc >= next_year_local_transition;
        Some(if is_daylight { -840 } else { -780 })
    })
    .expect("valid probe");

    assert_eq!(info.bias, -780);
    assert_eq!(info.daylight_bias, -60);
    assert_eq!(
        info.daylight_date,
        OptionalSystemTime(Some(SystemTime {
            month: Month::January,
            day_of_week: DayOfWeek::Thursday,
            day: DayOfWeekOccurrence::First,
            hour: 1,
            minute: 0,
            second: 0,
            milliseconds: 0,
        }))
    );
    assert_eq!(
        info.standard_date,
        OptionalSystemTime(Some(SystemTime {
            month: Month::June,
            day_of_week: DayOfWeek::Tuesday,
            day: DayOfWeekOccurrence::Last,
            hour: 14,
            minute: 0,
            second: 0,
            milliseconds: 0,
        }))
    );
}

#[test]
fn offset_probe_falls_back_on_multiple_dst_periods_or_three_offsets() {
    // oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 allows at most one DST period per year.
    const SECONDS_PER_DAY: i64 = 86_400;
    let jan_1_2026_utc = 20_454 * SECONDS_PER_DAY;
    let p1_start = jan_1_2026_utc + 30 * SECONDS_PER_DAY;
    let p1_end = jan_1_2026_utc + 60 * SECONDS_PER_DAY;
    let p2_start = jan_1_2026_utc + 150 * SECONDS_PER_DAY;
    let p2_end = jan_1_2026_utc + 240 * SECONDS_PER_DAY;

    let multi = timezone_info_from_offset_probe(2026, -60, Some("Morocco Standard Time"), "Africa/Casablanca", |utc| {
        let paused = (p1_start..p1_end).contains(&utc) || (p2_start..p2_end).contains(&utc);
        Some(if paused { 0 } else { -60 })
    })
    .expect("valid fallback");
    assert_eq!(multi.bias, -60);
    assert_eq!(multi.daylight_bias, 0);
    assert_eq!(multi.standard_date, OptionalSystemTime(None));
    assert_eq!(multi.daylight_date, OptionalSystemTime(None));

    let three = timezone_info_from_offset_probe(2026, 300, None, "Test/Three", |utc| {
        Some(if utc < p1_start {
            360
        } else if utc < p2_start {
            300
        } else {
            240
        })
    })
    .expect("valid fallback");
    assert_eq!(three.bias, 300);
    assert_eq!(three.daylight_bias, 0);
    assert_eq!(three.standard_date, OptionalSystemTime(None));
    assert_eq!(three.daylight_date, OptionalSystemTime(None));
}
