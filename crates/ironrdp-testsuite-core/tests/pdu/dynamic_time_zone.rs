use ironrdp_core::{Encode as _, decode, encode_vec};
use ironrdp_pdu::rdp::client_info::{DynamicTimeZone, ExtendedClientOptionalInfo, PerformanceFlags, TimezoneInfo};
use proptest::prelude::*;

/// `clientTimeZone`, `clientSessionId` and `performanceFlags` of an all-zero time zone, session 0 and no flags.
const ZERO_PREFIX_SIZE: usize = 172 /* clientTimeZone */ + 4 /* clientSessionId */ + 4 /* performanceFlags */;

/// An Auto-Reconnect Packet for logon 0x12345678 with an all-0xA5 verifier.
fn reconnect_cookie() -> [u8; 28] {
    let mut cookie = [0xA5; 28];
    cookie[0..4].copy_from_slice(&[0x1C, 0x00, 0x00, 0x00]); // cbLen
    cookie[4..8].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]); // Version
    cookie[8..12].copy_from_slice(&[0x78, 0x56, 0x34, 0x12]); // LogonId
    cookie
}

fn utc_disabled() -> DynamicTimeZone {
    DynamicTimeZone {
        key_name: "UTC".into(),
        daylight_time_disabled: true,
    }
}

fn base_builder() -> ironrdp_pdu::rdp::client_info::builder::ExtendedClientOptionalInfoBuilder<
    ironrdp_pdu::rdp::client_info::builder::ExtendedClientOptionalInfoBuilderStateSetReconnectCookie,
> {
    ExtendedClientOptionalInfo::builder()
        .timezone(TimezoneInfo::default())
        .session_id(0)
        .performance_flags(PerformanceFlags::empty())
}

/// Without an auto-reconnect cookie, `cbAutoReconnectCookie` is still sent, as zero, because every later field
/// requires it.
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (field order, presence rules, a key name with no terminating null)
#[test]
fn dynamic_time_zone_without_cookie_matches_the_wire_layout() {
    let expected_tail: &[u8] = &[
        0x00, 0x00, // cbAutoReconnectCookie
        0x00, 0x00, // reserved1
        0x00, 0x00, // reserved2
        0x06, 0x00, // cbDynamicDSTTimeZoneKeyName
        b'U', 0x00, b'T', 0x00, b'C', 0x00, // dynamicDSTTimeZoneKeyName
        0x01, 0x00, // dynamicDaylightTimeDisabled: TRUE
    ];
    let mut expected = vec![0; ZERO_PREFIX_SIZE];
    expected.extend_from_slice(expected_tail);

    let optional_info = base_builder().dynamic_time_zone(utc_disabled()).build();

    assert_eq!(encode_vec(&optional_info).unwrap(), expected);
    let decoded: ExtendedClientOptionalInfo = decode(&expected).unwrap();
    assert_eq!(decoded.dynamic_time_zone(), Some(&utc_disabled()));
    assert!(decoded.reconnect_cookie().is_none());
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (the Dynamic DST fields follow the 28-byte autoReconnectCookie)
#[test]
fn dynamic_time_zone_follows_the_auto_reconnect_cookie() {
    let mut expected = vec![0; ZERO_PREFIX_SIZE];
    expected.extend_from_slice(&[0x1C, 0x00]); // cbAutoReconnectCookie
    expected.extend_from_slice(&reconnect_cookie());
    expected.extend_from_slice(&[
        0x00, 0x00, // reserved1
        0x00, 0x00, // reserved2
        0x06, 0x00, // cbDynamicDSTTimeZoneKeyName
        b'U', 0x00, b'T', 0x00, b'C', 0x00, // dynamicDSTTimeZoneKeyName
        0x01, 0x00, // dynamicDaylightTimeDisabled: TRUE
    ]);

    let optional_info = base_builder()
        .reconnect_cookie(reconnect_cookie())
        .dynamic_time_zone(utc_disabled())
        .build();
    // The wire order does not depend on the order the builder is given the fields in.
    let zone_first = base_builder()
        .dynamic_time_zone(utc_disabled())
        .reconnect_cookie(reconnect_cookie())
        .build();

    assert_eq!(encode_vec(&optional_info).unwrap(), expected);
    assert_eq!(encode_vec(&zone_first).unwrap(), expected);
    let decoded: ExtendedClientOptionalInfo = decode(&expected).unwrap();
    assert_eq!(decoded.reconnect_cookie(), Some(&reconnect_cookie()));
    assert_eq!(decoded.dynamic_time_zone(), Some(&utc_disabled()));
}

/// A client that stops after the reserved fields sends no Dynamic DST time zone.
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (each field is optional after its predecessor)
#[test]
fn reserved_fields_alone_carry_no_dynamic_time_zone() {
    let mut encoded = vec![0; ZERO_PREFIX_SIZE];
    encoded.extend_from_slice(&[
        0x00, 0x00, // cbAutoReconnectCookie
        0x64, 0x00, // reserved1: 100, as Microsoft clients send it
        0x00, 0x00, // reserved2
    ]);

    let decoded: ExtendedClientOptionalInfo = decode(&encoded).unwrap();

    assert!(decoded.dynamic_time_zone().is_none());
}

/// A client without a key name sends the fields with an empty key name, as FreeRDP does, and the server sees no
/// dynamic time zone.
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (cbDynamicDSTTimeZoneKeyName is the size of the key name)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/info.c (rdp_write_extended_info_packet writes it so)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/info.c (rdp_read_extended_info_packet reads no key name)
#[test]
fn empty_key_name_carries_no_dynamic_time_zone() {
    let optional_info = base_builder()
        .dynamic_time_zone(DynamicTimeZone {
            key_name: "".into(),
            daylight_time_disabled: true,
        })
        .build();
    let expected_tail: &[u8] = &[
        0x00, 0x00, // cbAutoReconnectCookie
        0x00, 0x00, // reserved1
        0x00, 0x00, // reserved2
        0x00, 0x00, // cbDynamicDSTTimeZoneKeyName
        0x01, 0x00, // dynamicDaylightTimeDisabled: TRUE
    ];

    let encoded = encode_vec(&optional_info).unwrap();
    let decoded: ExtendedClientOptionalInfo = decode(&encoded).unwrap();

    assert_eq!(encoded.get(ZERO_PREFIX_SIZE..), Some(expected_tail));
    assert!(decoded.dynamic_time_zone().is_none());
}

/// The key name has no terminating null, but a client that sends one anyway is understood.
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/common/settings.c (freerdp_settings_set_string_from_utf16N stops at a null)
#[rstest::rstest]
#[case::name_with_terminator(&[b'U', 0x00, b'T', 0x00, b'C', 0x00, 0x00, 0x00], Some("UTC"))]
#[case::terminator_alone(&[0x00, 0x00], None)]
fn terminating_null_is_not_part_of_the_key_name(#[case] key_name: &[u8], #[case] expected: Option<&str>) {
    let mut encoded = vec![0; ZERO_PREFIX_SIZE];
    encoded.extend_from_slice(&[
        0x00, 0x00, // cbAutoReconnectCookie
        0x00, 0x00, // reserved1
        0x00, 0x00, // reserved2
    ]);
    encoded.extend_from_slice(&u16::try_from(key_name.len()).unwrap().to_le_bytes()); // cbDynamicDSTTimeZoneKeyName
    encoded.extend_from_slice(key_name); // dynamicDSTTimeZoneKeyName
    encoded.extend_from_slice(&[0x00, 0x00]); // dynamicDaylightTimeDisabled: FALSE

    let decoded: ExtendedClientOptionalInfo = decode(&encoded).unwrap();

    assert_eq!(
        decoded
            .dynamic_time_zone()
            .map(|zone| zone.key_name.to_native().unwrap())
            .as_deref(),
        expected
    );
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (dynamicDSTTimeZoneKeyName is at most 254 bytes)
#[test]
fn key_name_longer_than_254_bytes_is_not_encoded() {
    let encode_key_name = |key_name: String| {
        let optional_info = base_builder()
            .dynamic_time_zone(DynamicTimeZone {
                key_name: key_name.into(),
                daylight_time_disabled: false,
            })
            .build();
        encode_vec(&optional_info)
    };

    assert!(encode_key_name("k".repeat(127)).is_ok());
    assert!(encode_key_name("k".repeat(128)).is_err());
}

/// Sizes the specification forbids, and a flag that is neither FALSE nor TRUE, are rejected as FreeRDP rejects them.
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (at most 254 bytes of UTF-16; dynamicDaylightTimeDisabled is 0 or 1)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/info.c (rdp_read_extended_info_packet rejects them)
#[test]
fn malformed_dynamic_time_zone_fields_are_rejected() {
    let decode_tail = |tail: &[u8]| {
        let mut encoded = vec![0; ZERO_PREFIX_SIZE];
        encoded.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // cbAutoReconnectCookie, reserved1, reserved2
        encoded.extend_from_slice(tail);
        decode::<ExtendedClientOptionalInfo>(&encoded)
    };

    let mut oversized = vec![0x00, 0x01]; // cbDynamicDSTTimeZoneKeyName: 256
    oversized.extend_from_slice(&[b'k', 0x00].repeat(128));
    oversized.extend_from_slice(&[0x00, 0x00]);
    assert!(decode_tail(&oversized).is_err());

    assert!(decode_tail(&[0x03, 0x00, b'U', 0x00, b'T', 0x00, 0x00]).is_err()); // odd size

    assert!(decode_tail(&[0x02, 0x00, b'U', 0x00, 0x02, 0x00]).is_err()); // dynamicDaylightTimeDisabled: 2
}

/// A key name without the flag that must follow it still reaches the server, with Dynamic DST left enabled.
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/info.c (rdp_read_extended_info_packet accepts it)
#[test]
fn key_name_without_disabled_flag_is_accepted() {
    let mut encoded = vec![0; ZERO_PREFIX_SIZE];
    encoded.extend_from_slice(&[
        0x00, 0x00, // cbAutoReconnectCookie
        0x00, 0x00, // reserved1
        0x00, 0x00, // reserved2
        0x06, 0x00, // cbDynamicDSTTimeZoneKeyName
        b'U', 0x00, b'T', 0x00, b'C', 0x00, // dynamicDSTTimeZoneKeyName
    ]);

    let decoded: ExtendedClientOptionalInfo = decode(&encoded).unwrap();

    assert_eq!(
        decoded.dynamic_time_zone(),
        Some(&DynamicTimeZone {
            key_name: "UTC".into(),
            daylight_time_disabled: false,
        })
    );
}

// oracle: property round-trip
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (encode writes exactly the size it reports)
proptest! {
    // oracle: property round-trip
    #[test]
    fn time_zone_names_preserve_wire_units(
        standard in proptest::collection::vec(any::<u16>(), 0..=32),
        daylight in proptest::collection::vec(any::<u16>(), 0..=32),
    ) {
        let zone = TimezoneInfo {
            standard_name: ironrdp_str::unframed::UnframedString::from_wire_units(standard),
            daylight_name: ironrdp_str::unframed::UnframedString::from_wire_units(daylight),
            ..TimezoneInfo::default()
        };
        let bytes = encode_vec(&zone).unwrap();
        prop_assert_eq!(decode::<TimezoneInfo>(&bytes).unwrap(), zone);
    }

    #[test]
    fn dynamic_time_zone_round_trips(
        // ASCII and non-ASCII characters, one of them a surrogate pair in UTF-16, so at most 252 bytes.
        key_name in "[A-Za-z0-9 .()+\u{e9}\u{dc}\u{20ac}\u{65e5}\u{1f600}-]{1,63}",
        daylight_time_disabled in any::<bool>(),
        with_cookie in any::<bool>(),
    ) {
        let dynamic_time_zone = DynamicTimeZone { key_name: key_name.into(), daylight_time_disabled };
        let optional_info = if with_cookie {
            base_builder().reconnect_cookie(reconnect_cookie()).dynamic_time_zone(dynamic_time_zone).build()
        } else {
            base_builder().dynamic_time_zone(dynamic_time_zone).build()
        };

        let encoded = encode_vec(&optional_info).unwrap();
        prop_assert_eq!(encoded.len(), optional_info.size());
        prop_assert_eq!(decode::<ExtendedClientOptionalInfo>(&encoded).unwrap(), optional_info);
    }
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 defines StandardName and DaylightName as "An array of 32 Unicode characters."
#[test]
fn full_width_time_zone_names_preserve_unpaired_surrogates() {
    const NAME_BYTES: usize = 32 /* WCHARs per name */ * 2 /* bytes per WCHAR */;
    const STANDARD: usize = 4; // Bias
    const DAYLIGHT: usize = STANDARD + NAME_BYTES + 16 /* StandardDate */ + 4 /* StandardBias */;
    const PACKET_SIZE: usize = DAYLIGHT + NAME_BYTES + 16 /* DaylightDate */ + 4 /* DaylightBias */;
    let mut packet = [0; PACKET_SIZE];
    for (offset, letter) in [(STANDARD, b'S'), (DAYLIGHT, b'D')] {
        let name = &mut packet[offset..offset + NAME_BYTES];
        for unit in name.chunks_exact_mut(2) {
            unit[0] = letter;
        }
        name[NAME_BYTES - 2..].copy_from_slice(&0xd800u16.to_le_bytes());
    }
    let zone: TimezoneInfo = decode(&packet).unwrap();
    assert_eq!(encode_vec(&zone).unwrap(), packet);
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 defines StandardName and DaylightName as "An array of 32 Unicode characters."
#[rstest::rstest]
#[case::standard(33, 0)]
#[case::daylight(0, 33)]
fn oversized_time_zone_names_are_not_silently_truncated(#[case] standard: usize, #[case] daylight: usize) {
    let zone = TimezoneInfo {
        standard_name: "s".repeat(standard).into(),
        daylight_name: "d".repeat(daylight).into(),
        ..TimezoneInfo::default()
    };
    assert!(encode_vec(&zone).is_err());
}
