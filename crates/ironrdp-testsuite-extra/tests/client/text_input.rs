//! Text input area reported to the front end, and where a RemoteApp window shows it.

use ironrdp::pdu::window::{WindowPoint, WindowState};
use ironrdp_client::rdp::TextInputArea;
use ironrdp_viewer::rail::RailWindowModel;

// oracle: spec MS-RDPETXT §2.2.1.13 (left, top, right, bottom of the rectangle)
#[test]
fn area_spans_from_the_left_top_corner_to_the_right_bottom_one() {
    assert_eq!(
        TextInputArea::from_bounds(150, 205, 152, 225),
        TextInputArea {
            x: 150,
            y: 205,
            width: 2,
            height: 20,
        }
    );
}

// oracle: reference a monitor left of the primary one has negative screen coordinates
#[test]
fn bounds_left_of_the_primary_monitor_stay_negative() {
    let left = (-300i32).cast_unsigned();
    let right = (-200i32).cast_unsigned();

    assert_eq!(
        TextInputArea::from_bounds(left, 10, right, 30),
        TextInputArea {
            x: -300,
            y: 10,
            width: 100,
            height: 20,
        }
    );
}

// oracle: mutant wrapping an inverted rectangle to a huge size
#[test]
fn inverted_bounds_are_empty() {
    let area = TextInputArea::from_bounds(200, 50, 100, 40);

    assert_eq!((area.width, area.height), (0, 0));
}

// oracle: spec MS-RDPERP §2.2.1.3.1.2.1 (WindowOffset places the window on the server's screen)
#[test]
fn area_is_placed_relative_to_the_window_origin() {
    let mut model = RailWindowModel::default();
    model.apply(&WindowState {
        window_offset: Some(WindowPoint { x: -1000, y: 40 }),
        ..WindowState::default()
    });

    assert_eq!(model.window_relative(-850, 140), (150, 100));
}
