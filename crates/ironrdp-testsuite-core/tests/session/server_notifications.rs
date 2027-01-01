use ironrdp_core::encode_vec;
use ironrdp_pdu::mcs::SendDataIndication;
use ironrdp_pdu::rdp::client_info::CompressionType;
use ironrdp_pdu::rdp::headers::{
    CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
};
use ironrdp_pdu::rdp::server_notifications::{
    InputMode, InputModeChangePdu, KeyboardIndicators, PlaySoundPdu, SetKeyboardImeStatusPdu, SetKeyboardIndicatorsPdu,
    StatusCode, StatusInfoPdu,
};
use ironrdp_pdu::x224::X224;
use ironrdp_session::ActiveStageOutput;
use ironrdp_session::x224::{Processor, ProcessorOutput};
use ironrdp_svc::StaticChannelSet;
use rstest::rstest;

const USER_CHANNEL_ID: u16 = 1002;
const IO_CHANNEL_ID: u16 = 1003;

fn process(pdu: ShareDataPdu) -> ironrdp_session::SessionResult<Vec<ProcessorOutput>> {
    // MS-RDPBCGR 2.2.5.2: the Status Info PDU travels under a zero pduSource.
    let pdu_source = if matches!(pdu, ShareDataPdu::StatusInfoPdu(_)) {
        0
    } else {
        USER_CHANNEL_ID
    };
    let control = ShareControlHeader {
        share_id: 0,
        pdu_source,
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: pdu,
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: CompressionType::K8,
        }),
    };
    let indication = SendDataIndication {
        initiator_id: USER_CHANNEL_ID,
        channel_id: IO_CHANNEL_ID,
        user_data: encode_vec(&control).unwrap().into(),
    };
    let frame = encode_vec(&X224(indication)).unwrap();

    Processor::new(StaticChannelSet::new(), USER_CHANNEL_ID, IO_CHANNEL_ID, None, 0).process(&frame, &mut None, None)
}

fn single_output(pdu: ShareDataPdu) -> ActiveStageOutput {
    let mut outputs = process(pdu).unwrap();
    assert_eq!(outputs.len(), 1, "{outputs:?}");
    ActiveStageOutput::try_from(outputs.remove(0)).unwrap()
}

// oracle: spec MS-RDPBCGR §2.2.8.2.1.1
#[test]
fn keyboard_indicators_are_surfaced() {
    let pdu = SetKeyboardIndicatorsPdu {
        unit_id: 0,
        led_flags: KeyboardIndicators::CAPS_LOCK,
    };
    let output = single_output(ShareDataPdu::SetKeyboardIndicators(encode_vec(&pdu).unwrap()));
    assert!(matches!(output, ActiveStageOutput::KeyboardIndicators(flags) if flags == KeyboardIndicators::CAPS_LOCK));
}

// oracle: spec MS-RDPBCGR §2.2.8.2.2.1
#[test]
fn ime_status_is_surfaced() {
    let pdu = SetKeyboardImeStatusPdu {
        unit_id: 0,
        ime_state: 1, // IME_STATE_OPEN
        ime_conv_mode: 0x19,
    };
    let output = single_output(ShareDataPdu::SetKeyboardImeStatus(encode_vec(&pdu).unwrap()));
    assert!(matches!(output, ActiveStageOutput::KeyboardImeStatus(status) if status == pdu));
}

// oracle: spec MS-RDPBCGR §2.2.9.1.1.5.1
#[test]
fn play_sound_is_surfaced() {
    let pdu = PlaySoundPdu {
        duration: 200,
        frequency: 750,
    };
    let output = single_output(ShareDataPdu::PlaySound(encode_vec(&pdu).unwrap()));
    assert!(matches!(output, ActiveStageOutput::PlaySound(sound) if sound == pdu));
}

// oracle: spec MS-RDPBCGR §2.2.5.2
#[test]
fn status_info_is_surfaced() {
    let pdu = StatusInfoPdu {
        status_code: StatusCode::VM_STARTING,
    };
    let output = single_output(ShareDataPdu::StatusInfoPdu(encode_vec(&pdu).unwrap()));
    assert!(matches!(output, ActiveStageOutput::ServerStatus(code) if code == StatusCode::VM_STARTING));
}

// oracle: reference mstscax.dll (bit 0 of TS_INPUT_MODE_CHANGE_PDU is the relative mode, the other bits are ignored)
#[test]
fn input_mode_change_is_surfaced() {
    let pdu = InputModeChangePdu {
        input_mode: InputMode::RELATIVE_MOUSE,
    };
    let output = single_output(ShareDataPdu::InputModeChange(encode_vec(&pdu).unwrap()));
    assert!(matches!(output, ActiveStageOutput::InputModeChange(mode) if mode == InputMode::RELATIVE_MOUSE));
}

/// These are client-to-server PDUs that a server has no reason to send; one that arrives anyway is
/// logged and the session goes on.
// oracle: spec MS-RDPEGDI §2.2.2.3 (the cache error PDUs are sent by the client)
// oracle: spec MS-RDPBCGR §2.2.1.17 (the Persistent Key List PDU is sent by the client)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/rdp.c (an unexpected data PDU is logged and skipped)
// oracle: mutant guard against ending the session on an unexpected client-to-server PDU
#[rstest]
#[case::bitmap_cache_error(ShareDataPdu::BitmapCacheErrorPdu(vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]))]
#[case::offscreen_cache_error(ShareDataPdu::OffscreenCacheErrorPdu(vec![0, 0, 0, 0]))]
#[case::draw_nine_grid_error(ShareDataPdu::DrawNineGridErrorPdu(vec![0, 0, 0, 0]))]
#[case::draw_gdiplus_error(ShareDataPdu::DrawGdiPusErrorPdu(vec![0, 0, 0, 0]))]
#[case::bitmap_cache_persistent_list(ShareDataPdu::BitmapCachePersistentList(vec![0; 24]))]
fn cache_error_notifications_do_not_end_the_session(#[case] pdu: ShareDataPdu) {
    let outputs = process(pdu).expect("a cache notification does not end the session");
    assert!(outputs.is_empty(), "{outputs:?}");
}

/// Server notifications only inform the client, so a malformed one is skipped and the session goes on.
// oracle: spec MS-RDPBCGR §2.2.8.2.1.1, §2.2.8.2.2.1, §2.2.9.1.1.5.1 and §2.2.5.2 (body sizes)
// oracle: mutant guard against ending the session on a malformed notification
#[rstest]
#[case::keyboard_indicators(ShareDataPdu::SetKeyboardIndicators(vec![0, 0, 2]))]
#[case::keyboard_ime_status(ShareDataPdu::SetKeyboardImeStatus(vec![0; 9]))]
#[case::play_sound(ShareDataPdu::PlaySound(vec![0; 7]))]
#[case::status_info(ShareDataPdu::StatusInfoPdu(vec![0; 3]))]
#[case::input_mode_change(ShareDataPdu::InputModeChange(vec![0; 3]))]
fn truncated_notifications_are_skipped(#[case] pdu: ShareDataPdu) {
    let outputs = process(pdu).expect("a malformed notification does not end the session");
    assert!(outputs.is_empty(), "{outputs:?}");
}
