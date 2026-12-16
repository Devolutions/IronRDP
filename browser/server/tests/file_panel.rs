use ironrdp_browser::files::{Chooser, Drive, Entry, Mode, Pick, Request};
use ironrdp_browser::model::{Action, Key, KeyResult, Model, Modifiers};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;

fn chooser(tab: i32, multiple: bool) -> Chooser {
    with_mode(tab, if multiple { Mode::OpenMultiple } else { Mode::Open })
}

fn with_mode(tab: i32, mode: Mode) -> Chooser {
    Chooser::new(
        Request {
            id: 1,
            tab,
            mode,
            title: String::new(),
            accept: Vec::new(),
            name: "report.pdf".to_owned(),
        },
        "DESK",
        vec![
            Drive {
                id: 3,
                name: "C".to_owned(),
            },
            Drive {
                id: 5,
                name: "Data".to_owned(),
            },
        ],
    )
}

/// The middle of row `row` of the file panel, whose top is `top`.
fn row_point(top: u32, row: u32) -> (i32, i32) {
    // The panel's border, margin and two header lines come first.
    let y = top + 1 + 6 + 34 + 34 + row * 28 + 14;
    (200, i32::try_from(y).unwrap())
}

#[test]
fn the_panel_takes_the_bottom_and_gives_the_room_back() {
    let mut model = Model::new(WIDTH, HEIGHT).unwrap();
    let (_, full) = model.content_dimensions();
    let generation = model.generation();
    model.open_chooser(chooser(model.active_id(), false)).unwrap();
    let (_, shrunk) = model.content_dimensions();
    // oracle: half the room below the toolbar fits nine rows under the panel's header.
    assert_eq!(full - shrunk, 82 + 9 * 28);
    assert_ne!(model.generation(), generation, "the content resizes");
    // Content clicks stop above the panel.
    let top = i32::try_from(HEIGHT - (full - shrunk)).unwrap();
    assert!(model.content_point(10, top - 1).is_some());
    assert!(model.content_point(10, top).is_none());

    assert!(model.close_chooser().unwrap().is_some());
    assert_eq!(model.content_dimensions().1, full);
}

#[test]
fn rows_and_keys_browse_pick_and_cancel() {
    let mut model = Model::new(WIDTH, HEIGHT).unwrap();
    model.open_chooser(chooser(model.active_id(), true)).unwrap();
    let top = HEIGHT - (82 + 9 * 28);
    let (x, y) = row_point(top, 1);
    // mutant: an off-by-one row layout would open drive C.
    assert_eq!(
        model.click(x, y),
        Some(Action::Browse {
            drive: 5,
            path: Vec::new()
        })
    );
    model.chooser_mut().unwrap().listed(Ok((
        vec![
            Entry {
                name: "a.png".to_owned(),
                directory: false,
                size: 3,
            },
            Entry {
                name: "b.png".to_owned(),
                directory: false,
                size: 4,
            },
        ],
        false,
    )));
    let (x, y) = row_point(top, 0);
    assert_eq!(model.click(x, y), None);
    let none = Modifiers::default();
    assert_eq!(model.key(Key::Down, none), KeyResult::Consumed);
    assert_eq!(model.key(Key::Character(' '), none), KeyResult::Consumed);
    // Typing letters goes nowhere while the panel shows.
    assert_eq!(model.key(Key::Character('x'), none), KeyResult::Consumed);
    let KeyResult::Action(Action::Upload { picks }) = model.key(Key::Enter, none) else {
        panic!("Enter uploads the picked files");
    };
    assert_eq!(
        picks,
        [
            Pick {
                drive: 5,
                path: vec!["a.png".to_owned()],
                size: 3
            },
            Pick {
                drive: 5,
                path: vec!["b.png".to_owned()],
                size: 4
            },
        ]
    );
    assert_eq!(model.key(Key::Escape, none), KeyResult::Action(Action::CancelChooser));

    model.close_chooser().unwrap();
    // oracle: without the panel, arrows and space reach the page.
    assert_eq!(model.key(Key::Down, none), KeyResult::Unhandled);
    assert_eq!(model.key(Key::Character(' '), none), KeyResult::Unhandled);
}

#[test]
fn a_save_panel_takes_typed_text_for_its_file_name() {
    let mut model = Model::new(WIDTH, HEIGHT).unwrap();
    model.open_chooser(with_mode(model.active_id(), Mode::Save)).unwrap();
    let top = HEIGHT - (82 + 9 * 28);
    let (x, y) = row_point(top, 0);
    assert_eq!(
        model.click(x, y),
        Some(Action::Browse {
            drive: 3,
            path: Vec::new()
        })
    );
    model.chooser_mut().unwrap().listed(Ok((Vec::new(), false)));
    let none = Modifiers::default();
    assert!(model.takes_text());
    // oracle: letters go to the keyboard's text, which the panel then takes, rather than to the page.
    assert_eq!(model.key(Key::Character('x'), none), KeyResult::Unhandled);
    for unit in "-2".encode_utf16() {
        assert!(model.text_utf16(unit));
    }
    assert_eq!(model.key(Key::Backspace, none), KeyResult::Consumed);
    let name = |model: &Model| model.chooser().unwrap().view(10).name.unwrap();
    assert_eq!(name(&model), "report.pdf-");
    let KeyResult::Action(Action::Save { target }) = model.key(Key::Enter, none) else {
        panic!("Enter saves");
    };
    assert_eq!(target.path, ["report.pdf-"]);
    assert_eq!(target.location, "C");
    // mutant: a panel that took text in other modes would swallow the address field's shortcuts too.
    model.close_chooser().unwrap();
    model.open_chooser(chooser(model.active_id(), false)).unwrap();
    assert!(!model.takes_text());
    assert!(!model.text_utf16(u16::from(b'a')));
}

#[test]
fn the_wheel_scrolls_the_panel_and_leaves_the_page_alone() {
    let mut model = Model::new(WIDTH, HEIGHT).unwrap();
    model.open_chooser(chooser(model.active_id(), false)).unwrap();
    let top = HEIGHT - (82 + 9 * 28);
    model.click(row_point(top, 1).0, row_point(top, 1).1);
    let entries = (0..30)
        .map(|index| Entry {
            name: format!("{index:02}.png"),
            directory: false,
            size: 1,
        })
        .collect();
    model.chooser_mut().unwrap().listed(Ok((entries, false)));
    let first = |model: &Model| model.chooser().unwrap().view(9).rows[0].name.clone();
    let (x, y) = row_point(top, 4);
    // oracle: a notch toward the user scrolls three rows down the list, as Windows lists do.
    assert!(model.file_wheel(x, y, -120));
    assert_eq!(first(&model), "03.png");
    // A fine wheel adds up to whole rows.
    assert!(model.file_wheel(x, y, 40));
    assert_eq!(first(&model), "02.png");
    assert!(model.file_wheel(x, y, 20));
    assert!(model.file_wheel(x, y, 20));
    assert_eq!(first(&model), "01.png");
    // mutant: a wheel over the page above the panel would scroll the panel instead of the page.
    assert!(!model.file_wheel(x, i32::try_from(top).unwrap() - 1, -120));
    assert_eq!(first(&model), "01.png");

    model.close_chooser().unwrap();
    assert!(!model.file_wheel(x, y, -120));
}
