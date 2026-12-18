use ironrdp_core::{decode, encode_vec};
use ironrdp_pdu::rdp::server_notifications::{
    KeyboardIndicators, PlaySoundPdu, SetKeyboardImeStatusPdu, SetKeyboardIndicatorsPdu, StatusCode, StatusInfoPdu,
};

// oracle: spec MS-RDPBCGR §2.2.8.2.1.1 (unitId, ledFlags; TS_SYNC_NUM_LOCK 0x2, TS_SYNC_CAPS_LOCK 0x4)
#[test]
fn keyboard_indicators_round_trip() {
    let bytes = [0x00, 0x00, 0x06, 0x00];
    let pdu = decode::<SetKeyboardIndicatorsPdu>(&bytes).unwrap();
    assert_eq!(pdu.unit_id, 0);
    assert_eq!(
        pdu.led_flags,
        KeyboardIndicators::NUM_LOCK | KeyboardIndicators::CAPS_LOCK
    );
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: spec MS-RDPBCGR §2.2.8.2.1.1 (TS_SYNC_SCROLL_LOCK 0x1)
// oracle: mutant guard against dropping ledFlags bits the spec does not define
#[test]
fn keyboard_indicators_keep_unknown_bits() {
    let bytes = [0x00, 0x00, 0x11, 0x80];
    let pdu = decode::<SetKeyboardIndicatorsPdu>(&bytes).unwrap();
    assert!(pdu.led_flags.contains(KeyboardIndicators::SCROLL_LOCK));
    assert_eq!(pdu.led_flags.bits(), 0x8011);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: spec MS-RDPBCGR §2.2.8.2.2.1 (unitId, imeState with IME_STATE_OPEN 1, imeConvMode)
#[test]
fn keyboard_ime_status_round_trip() {
    let bytes = [0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00];
    let pdu = decode::<SetKeyboardImeStatusPdu>(&bytes).unwrap();
    assert_eq!(
        pdu,
        SetKeyboardImeStatusPdu {
            unit_id: 0,
            ime_state: 1, // IME_STATE_OPEN
            ime_conv_mode: 9,
        }
    );
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: spec MS-RDPBCGR §2.2.9.1.1.5.1 (duration in milliseconds, frequency in hertz)
#[test]
fn play_sound_round_trip() {
    let bytes = [0xF4, 0x01, 0x00, 0x00, 0x20, 0x03, 0x00, 0x00];
    let pdu = decode::<PlaySoundPdu>(&bytes).unwrap();
    assert_eq!(
        pdu,
        PlaySoundPdu {
            duration: 500,
            frequency: 800,
        }
    );
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: spec MS-RDPBCGR §2.2.5.2 (statusCode TS_STATUS_BRINGING_SESSION_ONLINE 0x0403)
#[test]
fn status_info_round_trip() {
    let bytes = [0x03, 0x04, 0x00, 0x00];
    let pdu = decode::<StatusInfoPdu>(&bytes).unwrap();
    assert_eq!(pdu.status_code, StatusCode::BRINGING_SESSION_ONLINE);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: spec MS-RDPBCGR §2.2.5.2 (0x0600 is not a defined statusCode; 0x0505 is the last one)
// oracle: mutant guard against describing a status code the spec does not define, or none of the defined ones
#[test]
fn unknown_status_code_has_no_description() {
    assert_eq!(StatusCode(0x0600).description(), None);
    assert!(StatusCode::VM_RETRYING_MONITORING.description().is_some());
}

// oracle: spec MS-RDPBCGR §2.2.8.2.1.1 (4-byte body)
#[test]
fn truncated_keyboard_indicators_are_rejected() {
    decode::<SetKeyboardIndicatorsPdu>(&[0; 3]).unwrap_err();
}

// oracle: spec MS-RDPBCGR §2.2.8.2.2.1 (10-byte body)
#[test]
fn truncated_keyboard_ime_status_is_rejected() {
    decode::<SetKeyboardImeStatusPdu>(&[0; 9]).unwrap_err();
}

// oracle: spec MS-RDPBCGR §2.2.9.1.1.5.1 (8-byte body)
#[test]
fn truncated_play_sound_is_rejected() {
    decode::<PlaySoundPdu>(&[0; 7]).unwrap_err();
}

// oracle: spec MS-RDPBCGR §2.2.5.2 (4-byte body)
#[test]
fn truncated_status_info_is_rejected() {
    decode::<StatusInfoPdu>(&[0; 3]).unwrap_err();
}
