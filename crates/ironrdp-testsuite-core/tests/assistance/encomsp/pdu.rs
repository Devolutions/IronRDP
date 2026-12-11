use ironrdp_assistance::encomsp::pdu::{
    ApplicationCreatedPdu, ApplicationFlags, ApplicationRemovedPdu, ChangeParticipantControlLevelPdu,
    ChangeParticipantControlLevelResponsePdu, ControlLevelFlags, DisconnectType, EncomspOrder, FilterFlags,
    FilterStateUpdatedPdu, GraphicsStreamPausedPdu, GraphicsStreamResumedPdu, OrderBatch, ParticipantCreatedPdu,
    ParticipantFlags, ParticipantRemovedPdu, ShowWindowPdu, UnicodeString, UnknownOrder, WindowCreatedPdu, WindowFlags,
    WindowRegionUpdatePdu, WindowRemovedPdu, decode_orders,
};
use ironrdp_core::{Decode, Encode, decode, encode_vec};
use rstest::rstest;

use super::unicode;

/// Encodes `pdu`, checks the bytes against `expected`, and checks that both the concrete type and
/// [`EncomspOrder`] decode them back to `pdu`.
fn assert_wire<T>(pdu: T, expected: &[u8])
where
    T: Encode + for<'de> Decode<'de> + Into<EncomspOrder> + Clone + PartialEq + core::fmt::Debug,
{
    let bytes = encode_vec(&pdu).expect("encode order");
    assert_eq!(bytes, expected);
    assert_eq!(pdu.size(), expected.len());

    let typed: T = decode(expected).expect("decode concrete order");
    assert_eq!(typed, pdu);

    let order: EncomspOrder = decode(expected).expect("decode order");
    assert_eq!(order, pdu.into());
    assert_eq!(encode_vec(&order).expect("encode order enum"), expected);
}

fn utf16le(value: &str) -> impl Iterator<Item = u8> + '_ {
    value.encode_utf16().flat_map(u16::to_le_bytes)
}

fn all_orders() -> Vec<EncomspOrder> {
    vec![
        FilterStateUpdatedPdu {
            flags: FilterFlags::ENABLED,
        }
        .into(),
        ApplicationCreatedPdu {
            flags: ApplicationFlags::SHARED,
            app_id: 7,
            name: unicode("notepad"),
        }
        .into(),
        ApplicationRemovedPdu { app_id: 7 }.into(),
        WindowCreatedPdu {
            flags: WindowFlags::empty(),
            app_id: 7,
            wnd_id: 0x1234,
            name: unicode("Untitled - Notepad"),
        }
        .into(),
        WindowRemovedPdu { wnd_id: 0x1234 }.into(),
        ShowWindowPdu { wnd_id: 0x1234 }.into(),
        WindowRegionUpdatePdu {
            left: 1,
            top: 2,
            right: 3,
            bottom: 4,
        }
        .into(),
        ParticipantCreatedPdu {
            participant_id: 2,
            group_id: 0,
            flags: ParticipantFlags::MAY_VIEW | ParticipantFlags::MAY_INTERACT,
            friendly_name: unicode("alice"),
        }
        .into(),
        ParticipantRemovedPdu {
            participant_id: 2,
            disc_type: DisconnectType::PARTICIPANT,
            disc_code: 0x8007_0005,
        }
        .into(),
        ChangeParticipantControlLevelPdu {
            flags: ControlLevelFlags::REQUEST_VIEW,
            participant_id: 2,
        }
        .into(),
        ChangeParticipantControlLevelResponsePdu {
            flags: ControlLevelFlags::REQUEST_VIEW | ControlLevelFlags::REQUEST_INTERACT,
            participant_id: 2,
            reason_code: 5,
        }
        .into(),
        GraphicsStreamPausedPdu.into(),
        GraphicsStreamResumedPdu.into(),
        UnknownOrder {
            order_type: 0x00FF,
            payload: vec![0xAA, 0xBB, 0xCC],
        }
        .into(),
    ]
}

// oracle: property round-trip
#[test]
fn every_order_round_trips() {
    for order in all_orders() {
        let bytes = encode_vec(&order).expect("encode order");
        assert_eq!(bytes.len(), order.size());
        assert_eq!(u16::from_le_bytes([bytes[0], bytes[1]]), order.order_type());
        assert_eq!(usize::from(u16::from_le_bytes([bytes[2], bytes[3]])), bytes.len());

        let decoded: EncomspOrder = decode(&bytes).expect("decode order");
        assert_eq!(decoded, order);
    }
}

// oracle: property round-trip
#[test]
fn every_order_round_trips_in_one_message() {
    let batch = OrderBatch { orders: all_orders() };
    let bytes = encode_vec(&batch).expect("encode batch");
    assert_eq!(decode_orders(&bytes).expect("decode batch"), batch.orders);
}

// oracle: spec MS-RDPEMC §4.1.1 and §4.1.4 (Filter-Updated captures, enabled and disabled)
#[test]
fn filter_state_updated_matches_spec_capture() {
    assert_wire(
        FilterStateUpdatedPdu {
            flags: FilterFlags::ENABLED,
        },
        &[0x01, 0x00, 0x05, 0x00, 0x01],
    );
    assert_wire(
        FilterStateUpdatedPdu {
            flags: FilterFlags::empty(),
        },
        &[0x01, 0x00, 0x05, 0x00, 0x00],
    );
}

// oracle: spec MS-RDPEMC §4.1.5 (Application-Created capture)
#[test]
fn application_created_matches_spec_capture() {
    let mut expected = vec![
        0x03, 0x00, 0x14, 0x00, // ORDER_HDR
        0x01, 0x00, // Flags
        0xEC, 0x0A, 0x00, 0x00, // AppId
        0x04, 0x00, // cchString
    ];
    expected.extend(utf16le("calc"));
    assert_wire(
        ApplicationCreatedPdu {
            flags: ApplicationFlags::SHARED,
            app_id: 2796,
            name: unicode("calc"),
        },
        &expected,
    );
}

// oracle: spec MS-RDPEMC §4.1.6 (Application-Removed capture)
#[test]
fn application_removed_matches_spec_capture() {
    assert_wire(
        ApplicationRemovedPdu { app_id: 3216 },
        &[0x02, 0x00, 0x08, 0x00, 0x90, 0x0C, 0x00, 0x00],
    );
}

// oracle: spec MS-RDPEMC §4.1.7 (Window-Created capture)
#[test]
fn window_created_matches_spec_capture() {
    let mut expected = vec![
        0x05, 0x00, 0x24, 0x00, // ORDER_HDR
        0x00, 0x00, // Flags
        0xEC, 0x0A, 0x00, 0x00, // AppId
        0x96, 0x03, 0x1C, 0x00, // WndId
        0x0A, 0x00, // cchString
    ];
    expected.extend(utf16le("Calculator"));
    assert_wire(
        WindowCreatedPdu {
            flags: WindowFlags::empty(),
            app_id: 2796,
            wnd_id: 1_835_926,
            name: unicode("Calculator"),
        },
        &expected,
    );
}

// oracle: spec MS-RDPEMC §4.1.8 (Window-Removed capture)
#[test]
fn window_removed_matches_spec_capture() {
    assert_wire(
        WindowRemovedPdu { wnd_id: 1_835_926 },
        &[0x04, 0x00, 0x08, 0x00, 0x96, 0x03, 0x1C, 0x00],
    );
}

// oracle: spec MS-RDPEMC §4.2.2 (Request Show Window capture)
#[test]
fn show_window_matches_spec_capture() {
    assert_wire(
        ShowWindowPdu { wnd_id: 1_835_926 },
        &[0x06, 0x00, 0x08, 0x00, 0x96, 0x03, 0x1C, 0x00],
    );
}

// oracle: spec MS-RDPEMC §4.1.10 (Window Region Update capture)
#[test]
fn window_region_update_matches_spec_capture() {
    assert_wire(
        WindowRegionUpdatePdu {
            left: 305,
            top: 91,
            right: 723,
            bottom: 701,
        },
        &[
            0x0C, 0x00, 0x14, 0x00, // ORDER_HDR
            0x31, 0x01, 0x00, 0x00, // left
            0x5B, 0x00, 0x00, 0x00, // top
            0xD3, 0x02, 0x00, 0x00, // right
            0xBD, 0x02, 0x00, 0x00, // bottom
        ],
    );
}

// oracle: spec MS-RDPEMC §4.1.2 (Participant-Created capture)
#[test]
fn participant_created_matches_spec_capture() {
    let mut expected = vec![
        0x08, 0x00, 0x24, 0x00, // ORDER_HDR
        0x00, 0x00, 0x00, 0x00, // ParticipantId
        0x00, 0x00, 0x00, 0x00, // GroupId
        0x04, 0x00, // Flags
        0x0A, 0x00, // cchString
    ];
    expected.extend(utf16le("TESTUSER02"));
    assert_wire(
        ParticipantCreatedPdu {
            participant_id: 0,
            group_id: 0,
            flags: ParticipantFlags::IS_PARTICIPANT,
            friendly_name: unicode("TESTUSER02"),
        },
        &expected,
    );
}

// oracle: spec MS-RDPEMC §4.1.3 (Participant-Removed capture)
#[test]
fn participant_removed_matches_spec_capture() {
    assert_wire(
        ParticipantRemovedPdu {
            participant_id: 0,
            disc_type: DisconnectType::HOST,
            disc_code: 0xD00A_0006,
        },
        &[
            0x07, 0x00, 0x10, 0x00, // ORDER_HDR
            0x00, 0x00, 0x00, 0x00, // ParticipantId
            0x00, 0x00, 0x00, 0x00, // DiscType
            0x06, 0x00, 0x0A, 0xD0, // DiscCode
        ],
    );
}

// oracle: spec MS-RDPEMC §4.2.1 (Request Control Level Change capture)
#[test]
fn change_participant_control_level_matches_spec_capture() {
    assert_wire(
        ChangeParticipantControlLevelPdu {
            flags: ControlLevelFlags::REQUEST_VIEW | ControlLevelFlags::REQUEST_INTERACT,
            participant_id: 0,
        },
        &[0x09, 0x00, 0x0A, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00],
    );
}

// oracle: spec MS-RDPEMC §4.1.9 (Request Control Level Change Response capture bytes); reference FreeRDP
// encomsp_main.c (ParticipantId read and written with Stream_Read_UINT32 and Stream_Write_UINT32, little-endian)
#[test]
fn change_participant_control_level_response_matches_spec_capture() {
    // The capture shows ParticipantId as the bytes 00 00 00 01 and annotates it "ParticipantId = 1".
    // The bytes are authoritative: every other multi-byte field of the captures (Type, Length, Flags) is little-endian,
    // and FreeRDP reads this field little-endian, so the bytes are 0x01000000 and the annotation is wrong.
    assert_wire(
        ChangeParticipantControlLevelResponsePdu {
            flags: ControlLevelFlags::REQUEST_VIEW | ControlLevelFlags::REQUEST_INTERACT,
            participant_id: 0x0100_0000,
            reason_code: 0,
        },
        &[
            0x0D, 0x00, 0x0E, 0x00, // ORDER_HDR
            0x03, 0x00, // Flags
            0x00, 0x00, 0x00, 0x01, // ParticipantId
            0x00, 0x00, 0x00, 0x00, // ReasonCode
        ],
    );
}

// oracle: spec MS-RDPEMC §2.2.5.1 (the order is an ORDER_HDR alone)
#[test]
fn graphics_stream_paused_matches_spec_layout() {
    assert_wire(GraphicsStreamPausedPdu, &[0x0A, 0x00, 0x04, 0x00]);
}

// oracle: spec MS-RDPEMC §2.2.5.2 (the order is an ORDER_HDR alone)
#[test]
fn graphics_stream_resumed_matches_spec_layout() {
    assert_wire(GraphicsStreamResumedPdu, &[0x0B, 0x00, 0x04, 0x00]);
}

// oracle: mutant guard against flag bits this crate does not name being dropped on decode
#[test]
fn unknown_flag_bits_are_kept() {
    let pdu: ParticipantCreatedPdu = decode(&[
        0x08, 0x00, 0x10, 0x00, // ORDER_HDR
        0x01, 0x00, 0x00, 0x00, // ParticipantId
        0x00, 0x00, 0x00, 0x00, // GroupId
        0x81, 0x00, // Flags
        0x00, 0x00, // cchString
    ])
    .expect("decode participant created");
    assert_eq!(pdu.flags.bits(), 0x0081);
    assert!(pdu.flags.contains(ParticipantFlags::MAY_VIEW));
}

// oracle: spec MS-RDPEMC §3.1.5.1 (one channel payload can hold several concatenated orders)
#[test]
fn multi_order_message_decodes_in_order() {
    let mut message = vec![0x0A, 0x00, 0x04, 0x00]; // OD_GRAPHICS_STREAM_PAUSED
    message.extend([0x02, 0x00, 0x08, 0x00, 0x90, 0x0C, 0x00, 0x00]); // OD_APP_REMOVED
    message.extend([0x01, 0x00, 0x05, 0x00, 0x01]); // OD_FILTER_STATE_UPDATED
    message.extend([0x0B, 0x00, 0x04, 0x00]); // OD_GRAPHICS_STREAM_RESUMED

    let expected: [EncomspOrder; 4] = [
        GraphicsStreamPausedPdu.into(),
        ApplicationRemovedPdu { app_id: 3216 }.into(),
        FilterStateUpdatedPdu {
            flags: FilterFlags::ENABLED,
        }
        .into(),
        GraphicsStreamResumedPdu.into(),
    ];
    assert_eq!(decode_orders(&message).expect("decode orders"), expected);
}

// oracle: mutant guard against an empty channel payload being rejected
#[test]
fn empty_message_has_no_order() {
    assert!(decode_orders(&[]).expect("decode empty message").is_empty());
}

// oracle: spec MS-RDPEMC §3.1.5.1 (a PDU of unknown type SHOULD be ignored)
#[test]
fn unknown_order_is_kept_and_skipped() {
    let message = [
        0x42, 0x00, 0x07, 0x00, 0x01, 0x02, 0x03, // order type 0x42
        0x0B, 0x00, 0x04, 0x00, // OD_GRAPHICS_STREAM_RESUMED
    ];
    let expected: [EncomspOrder; 2] = [
        UnknownOrder {
            order_type: 0x42,
            payload: vec![0x01, 0x02, 0x03],
        }
        .into(),
        GraphicsStreamResumedPdu.into(),
    ];
    assert_eq!(decode_orders(&message).expect("decode orders"), expected);
}

// oracle: spec MS-RDPEMC §3.2.5.1.1 (the part of a PDU past its last field is reserved and SHOULD be ignored)
#[test]
fn reserved_bytes_past_the_last_field_are_ignored() {
    let message = [
        0x02, 0x00, 0x0A, 0x00, 0x90, 0x0C, 0x00, 0x00, 0xEE, 0xEE, // OD_APP_REMOVED with 2 reserved bytes
        0x0A, 0x00, 0x04, 0x00, // OD_GRAPHICS_STREAM_PAUSED
    ];
    let expected: [EncomspOrder; 2] = [
        ApplicationRemovedPdu { app_id: 3216 }.into(),
        GraphicsStreamPausedPdu.into(),
    ];
    assert_eq!(decode_orders(&message).expect("decode orders"), expected);
}

// oracle: spec MS-RDPEMC §3.2.5.1.1, note 10 (in Windows implementations, the Application-Created Name is optional)
#[test]
fn application_created_without_name_decodes_as_empty() {
    let pdu: ApplicationCreatedPdu = decode(&[
        0x03, 0x00, 0x0A, 0x00, // ORDER_HDR
        0x01, 0x00, // Flags
        0x05, 0x00, 0x00, 0x00, // AppId
    ])
    .expect("decode application created without name");
    assert_eq!(pdu.app_id, 5);
    assert!(pdu.name.is_empty());
}

// oracle: spec MS-RDPEMC §3.2.5.1.1 (the part of a PDU past the end of the Name is reserved and SHOULD be ignored)
#[test]
fn application_created_ignores_bytes_past_its_name() {
    let pdu: ApplicationCreatedPdu = decode(&[
        0x03, 0x00, 0x10, 0x00, // ORDER_HDR
        0x01, 0x00, // Flags
        0x05, 0x00, 0x00, 0x00, // AppId
        0x01, 0x00, 0x68, 0x00, // Name "h"
        0xEE, 0xEE, // reserved
    ])
    .expect("decode application created with reserved bytes");
    assert_eq!(pdu.name.as_str(), "h");
}

// oracle: mutant guard against one reserved byte after a nameless Application-Created order failing its whole message
#[test]
fn application_created_without_name_ignores_a_single_trailing_byte() {
    let pdu: ApplicationCreatedPdu = decode(&[
        0x03, 0x00, 0x0B, 0x00, // ORDER_HDR
        0x01, 0x00, // Flags
        0x05, 0x00, 0x00, 0x00, // AppId
        0xEE, // too short for a cchString
    ])
    .expect("decode application created with one trailing byte");
    assert!(pdu.name.is_empty());
}

// oracle: mutant guard against one name with an embedded null or an unpaired surrogate failing its whole channel message (MS-RDPEMC §2.2.2 defines neither)
#[test]
fn unicode_string_stops_at_first_null() {
    let pdu: ApplicationCreatedPdu = decode(&[
        0x03, 0x00, 0x12, 0x00, // ORDER_HDR
        0x00, 0x00, // Flags
        0x01, 0x00, 0x00, 0x00, // AppId
        0x03, 0x00, 0x61, 0x00, 0x00, 0x00, 0x62, 0x00, // Name "a\0b"
    ])
    .expect("decode application created");
    assert_eq!(pdu.name.as_str(), "a");
    assert_eq!(pdu.name.len_utf16(), 1);
}

// oracle: mutant guard against one name with an embedded null or an unpaired surrogate failing its whole channel message (MS-RDPEMC §2.2.2 defines neither)
#[test]
fn unicode_string_replaces_unpaired_surrogates() {
    let name: UnicodeString = decode(&[0x02, 0x00, 0x00, 0xD8, 0x78, 0x00]).expect("decode string");
    assert_eq!(name.as_str(), "\u{FFFD}x");
    assert_eq!(name.len_utf16(), 2);
}

// oracle: mutant guard against a constructed name that a receiver decodes shorter than it was encoded
#[test]
fn unicode_string_new_stops_at_first_null() {
    let name = UnicodeString::new("ab\0c".to_owned()).expect("short string");
    assert_eq!(name.as_str(), "ab");
    assert_eq!(name.len_utf16(), 2);
    let round_tripped: UnicodeString = decode(&encode_vec(&name).expect("encode string")).expect("decode string");
    assert_eq!(round_tripped, name);
}

// oracle: spec MS-RDPEMC §2.2.2 (cchString MUST NOT exceed 1,024)
#[test]
fn unicode_string_limit_is_enforced() {
    let longest = "a".repeat(UnicodeString::MAX_LEN);
    let name = UnicodeString::new(longest.clone()).expect("1024 code units are allowed");
    assert_eq!(name.size(), 2 + 2 * UnicodeString::MAX_LEN);
    let round_tripped: UnicodeString = decode(&encode_vec(&name).expect("encode string")).expect("decode string");
    assert_eq!(round_tripped.as_str(), longest);

    let error = UnicodeString::new("a".repeat(UnicodeString::MAX_LEN + 1)).expect_err("1025 code units");
    assert_eq!(error.len, UnicodeString::MAX_LEN + 1);

    // A character outside the BMP counts as two code units.
    let mut too_long = "a".repeat(UnicodeString::MAX_LEN - 1);
    too_long.push('\u{1F600}');
    assert!(UnicodeString::new(too_long).is_err());

    let mut oversized = vec![0x01, 0x04]; // cchString = 1025
    oversized.extend(core::iter::repeat_n(0x61, 2 * 1025));
    assert!(decode::<UnicodeString>(&oversized).is_err());
}

// oracle: spec MS-RDPEMC §3.1.5.1, §3.1.5.2 and §3.2.5 (an order too short for its fields, or longer than the data left, SHOULD end the connection)
#[rstest]
#[case::empty_header(&[0x01, 0x00, 0x05])]
#[case::truncated_body(&[0x02, 0x00, 0x08, 0x00, 0x90, 0x0C, 0x00])]
#[case::length_below_header(&[0x0A, 0x00, 0x03, 0x00])]
#[case::length_below_fixed_fields(&[0x02, 0x00, 0x06, 0x00, 0x90, 0x0C])]
#[case::length_past_message_end(&[0x0A, 0x00, 0x08, 0x00, 0x00, 0x00])]
#[case::unknown_order_length_below_header(&[0x42, 0x00, 0x02, 0x00])]
#[case::unknown_order_length_past_message_end(&[0x42, 0x00, 0x10, 0x00, 0x00])]
#[case::filter_without_flags(&[0x01, 0x00, 0x04, 0x00])]
#[case::name_past_order_length(&[
    0x03, 0x00, 0x0C, 0x00, // ORDER_HDR covering only cchString
    0x00, 0x00, 0x01, 0x00, 0x00, 0x00, // Flags, AppId
    0x02, 0x00, 0x68, 0x00, 0x69, 0x00, // Name extending past the order
])]
#[case::name_truncated(&[
    0x03, 0x00, 0x10, 0x00, // ORDER_HDR
    0x00, 0x00, 0x01, 0x00, 0x00, 0x00, // Flags, AppId
    0x04, 0x00, 0x68, 0x00, 0x69, 0x00, // cchString claims 4 characters
])]
#[case::name_too_long(&[
    0x08, 0x00, 0x10, 0x00, // ORDER_HDR
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ParticipantId, GroupId, Flags
    0x01, 0x04, // cchString = 1025
])]
#[case::valid_order_then_partial_header(&[0x0A, 0x00, 0x04, 0x00, 0x0B, 0x00])]
// MS-RDPEMC 3.2.5.1.4 and 3.2.5.2.1 require the Window-Created Name and the FriendlyName; the note that lets
// Windows omit a name covers only Application-Created (3.2.5.1.1).
#[case::window_created_without_name(&[
    0x05, 0x00, 0x0E, 0x00, // ORDER_HDR
    0x01, 0x00, // Flags
    0x05, 0x00, 0x00, 0x00, // AppId
    0x06, 0x00, 0x00, 0x00, // WndId
])]
#[case::participant_created_without_friendly_name(&[
    0x08, 0x00, 0x0E, 0x00, // ORDER_HDR
    0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, // ParticipantId 7, GroupId, Flags: IS_PARTICIPANT
])]
#[case::participant_created_without_friendly_name_then_another_order(&[
    0x08, 0x00, 0x0E, 0x00, // ORDER_HDR
    0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, // ParticipantId 7, GroupId, Flags: IS_PARTICIPANT
    0x0A, 0x00, 0x04, 0x00, // Graphics Stream Paused
])]
fn malformed_messages_are_rejected(#[case] message: &[u8]) {
    assert!(decode_orders(message).is_err());
}

// oracle: mutant guard against a concrete decoder accepting another order type
#[test]
fn concrete_decoder_rejects_other_order_types() {
    assert!(decode::<GraphicsStreamPausedPdu>(&[0x0B, 0x00, 0x04, 0x00]).is_err());
    assert!(decode::<ShowWindowPdu>(&[0x04, 0x00, 0x08, 0x00, 0x96, 0x03, 0x1C, 0x00]).is_err());
}
