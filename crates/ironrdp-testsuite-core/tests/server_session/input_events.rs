use ironrdp_ainput::{MouseEventFlags, MousePdu as AinputMousePdu};
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent};
use ironrdp_pdu::input::scan_code::ScanCodePdu;
use ironrdp_server_session::{KeyboardEvent, MouseButton, MouseEvent};
use rstest::rstest;

fn fast_path_keys(pdu: &[u8]) -> Vec<KeyboardEvent> {
    let input: FastPathInput<'_> = ironrdp_core::decode(pdu).expect("fast-path input PDU");
    input
        .input_events()
        .iter()
        .map(|event| match *event {
            FastPathInputEvent::KeyboardEvent(flags, key) => (key, flags).into(),
            other => panic!("unexpected event {other:?}"),
        })
        .collect()
}

fn key(code: u8, released: bool, extended: bool, extended1: bool) -> KeyboardEvent {
    if released {
        KeyboardEvent::Released {
            code,
            extended,
            extended1,
        }
    } else {
        KeyboardEvent::Pressed {
            code,
            extended,
            extended1,
        }
    }
}

fn pressed(code: u8, extended1: bool) -> KeyboardEvent {
    key(code, false, false, extended1)
}

fn released(code: u8, extended1: bool) -> KeyboardEvent {
    key(code, true, false, extended1)
}

// oracle: regression #2376
// oracle: spec MS-RDPBCGR §2.2.8.1.2.2.1 (eventFlags RELEASE = 0x01, EXTENDED1 = 0x04)
#[test]
fn fast_path_pause_keeps_the_e1_prefix() {
    // Header 0x10: fast-path action, four events; length 10.
    // Then E1 1D down, 45 down, E1 1D up, 45 up, each as eventHeader and keyCode.
    let events = fast_path_keys(&[0x10, 0x0a, 0x04, 0x1d, 0x00, 0x45, 0x05, 0x1d, 0x01, 0x45]);

    assert_eq!(
        events,
        [
            pressed(0x1d, true),
            pressed(0x45, false),
            released(0x1d, true),
            released(0x45, false)
        ]
    );
}

// oracle: spec MS-RDPBCGR §2.2.8.1.2.2.1 (eventFlags RELEASE = 0x01, EXTENDED1 = 0x04)
#[test]
fn fast_path_ctrl_and_num_lock_have_no_e1_prefix() {
    // The Pause sequence above without EXTENDED1: Ctrl down, Num Lock down, Ctrl up, Num Lock up.
    let events = fast_path_keys(&[0x10, 0x0a, 0x00, 0x1d, 0x00, 0x45, 0x01, 0x1d, 0x01, 0x45]);

    assert_eq!(
        events,
        [
            pressed(0x1d, false),
            pressed(0x45, false),
            released(0x1d, false),
            released(0x45, false)
        ]
    );
}

// oracle: spec MS-RDPBCGR §2.2.8.1.2.2.1 (eventFlags RELEASE = 0x01, EXTENDED = 0x02, EXTENDED1 = 0x04)
#[rstest]
fn fast_path_keyboard_flags_decode_independently(
    #[values(false, true)] released: bool,
    #[values(false, true)] extended: bool,
    #[values(false, true)] extended1: bool,
) {
    let event_flags = u8::from(released) | (u8::from(extended) << 1) | (u8::from(extended1) << 2);

    // Header 0x04: fast-path action, one event; length 4.
    let events = fast_path_keys(&[0x04, 0x04, event_flags, 0x1d]);

    assert_eq!(events, [key(0x1d, released, extended, extended1)]);
}

// oracle: regression #2376
// oracle: spec MS-RDPBCGR §2.2.8.1.1.3.1.1.1 (keyboardFlags KBDFLAGS_EXTENDED = 0x0100, KBDFLAGS_EXTENDED1 = 0x0200, KBDFLAGS_RELEASE = 0x8000)
#[rstest]
fn slow_path_keyboard_flags_decode_independently(
    #[values(false, true)] released: bool,
    #[values(false, true)] extended: bool,
    #[values(false, true)] extended1: bool,
) {
    let flags = (u16::from(extended) << 8) | (u16::from(extended1) << 9) | (u16::from(released) << 15);
    let mut pdu = [0u8; 6];
    pdu[..2].copy_from_slice(&flags.to_le_bytes());
    pdu[2] = 0x1d;

    let decoded: ScanCodePdu = ironrdp_core::decode(&pdu).expect("slow-path keyboard event");
    let event: KeyboardEvent = (decoded.key_code, decoded.flags).into();

    assert_eq!(event, key(0x1d, released, extended, extended1));
}

// oracle: regression #2376
// oracle: reference FreeRDP/FreeRDP@d0f30f8a1f2f:client/common/client.c (freerdp_client_send_extended_button_event sends PTR_XFLAGS_BUTTON1 and PTR_XFLAGS_BUTTON2 as AINPUT_XFLAGS_BUTTON1 and AINPUT_XFLAGS_BUTTON2, with x/y the pointer position outside relative mode)
// oracle: spec MS-RDPBCGR §2.2.8.1.1.3.1.1.4 (PTR_XFLAGS_BUTTON1 and PTR_XFLAGS_BUTTON2 are extended mouse buttons 1 and 2)
#[rstest]
#[case::x1_down(MouseEventFlags::XBUTTON1 | MouseEventFlags::DOWN, MouseButton::X1, true)]
#[case::x1_up(MouseEventFlags::XBUTTON1, MouseButton::X1, false)]
#[case::x2_down(MouseEventFlags::XBUTTON2 | MouseEventFlags::DOWN, MouseButton::X2, true)]
#[case::x2_up(MouseEventFlags::XBUTTON2, MouseButton::X2, false)]
fn ainput_side_buttons_are_x1_and_x2_at_the_pdu_position(
    #[case] flags: MouseEventFlags,
    #[case] expected_button: MouseButton,
    #[case] expected_pressed: bool,
) {
    let event: MouseEvent = AinputMousePdu {
        time: 0,
        flags,
        x: 100,
        y: 200,
    }
    .into();

    let MouseEvent::Button { x, y, button, pressed } = event else {
        panic!("{flags:?} decoded as {event:?}");
    };
    assert_eq!((x, y, button, pressed), (100, 200, expected_button, expected_pressed));
}

// oracle: reference FreeRDP/FreeRDP@d0f30f8a1f2f:client/common/client.c (freerdp_client_send_button_event and freerdp_client_send_extended_button_event set AINPUT_FLAGS_REL on a button event in relative mode, with x/y the motion delta)
#[rstest]
#[case::left_down(MouseEventFlags::BUTTON1 | MouseEventFlags::DOWN, MouseButton::Left, true)]
#[case::right_up(MouseEventFlags::BUTTON2, MouseButton::Right, false)]
#[case::middle_down(MouseEventFlags::BUTTON3 | MouseEventFlags::DOWN, MouseButton::Middle, true)]
#[case::x1_up(MouseEventFlags::XBUTTON1, MouseButton::X1, false)]
#[case::x2_down(MouseEventFlags::XBUTTON2 | MouseEventFlags::DOWN, MouseButton::X2, true)]
fn ainput_relative_buttons_carry_their_delta(
    #[case] flags: MouseEventFlags,
    #[case] expected_button: MouseButton,
    #[case] expected_pressed: bool,
) {
    let event: MouseEvent = AinputMousePdu {
        time: 0,
        flags: flags | MouseEventFlags::REL,
        x: -3,
        y: 4,
    }
    .into();

    let MouseEvent::ButtonRel { x, y, button, pressed } = event else {
        panic!("{flags:?} decoded as {event:?}");
    };
    assert_eq!((x, y, button, pressed), (-3, 4, expected_button, expected_pressed));
}

// oracle: reference FreeRDP/FreeRDP@d0f30f8a1f2f:channels/ainput/client/ainput_main.c (ainput_send_input_event writes x and y on every event, whatever its flags)
#[rstest]
#[case::no_flag(MouseEventFlags::empty())]
#[case::have_rel(MouseEventFlags::HAVE_REL)]
#[case::unknown_bit(MouseEventFlags::from_bits_retain(0x8000_0000))]
fn ainput_event_without_a_known_flag_moves_to_the_pdu_position(#[case] flags: MouseEventFlags) {
    let event: MouseEvent = AinputMousePdu {
        time: 0,
        flags,
        x: 100,
        y: 200,
    }
    .into();

    let MouseEvent::Move { x, y } = event else {
        panic!("{flags:?} decoded as {event:?}");
    };
    assert_eq!((x, y), (100, 200));
}
