//! Teams call video drawn over the session image, as the viewer and the RPC daemon do: element lifecycle, placement
//! at the session's geometry, corner tile layout, object fit, mirroring, and RemoteApp windows.

use ironrdp_client::rdp::RdpOutputEvent;
use ironrdp_client::teams::overlay::{Rect, TeamsVideoOverlay, ends_elements, fit, holding_window, tiles};
use ironrdp_client::teams::{ElementGeometry, ElementState, ObjectFit, SessionRect, TeamsVideoEvent, VideoFrame};
use ironrdp_viewer::cli::parse_config_from;
use proptest::prelude::*;

const RED: [u8; 4] = [0xff, 0, 0, 0xff];
const BLUE: [u8; 4] = [0, 0, 0xff, 0xff];
const RED_0RGB: u32 = 0x00ff_0000;
const BLUE_0RGB: u32 = 0x0000_00ff;
/// The session image under the tiles.
const SESSION_PIXEL: u32 = 0x0012_3456;
const BLACK: u32 = 0;

/// 640 by 360 session pixels: a 160 by 90 tile whose top-left corner is 8 pixels away from the bottom-right corner.
const SESSION: (u16, u16) = (640, 360);
const FIRST_TILE: Rect = Rect {
    x: 640 - 8 - 160,
    y: 360 - 8 - 90,
    width: 160,
    height: 90,
};

fn frame(width: u32, height: u32, pixels: &[[u8; 4]]) -> VideoFrame {
    VideoFrame {
        width,
        height,
        rgba: pixels.concat(),
    }
}

fn state(visible: bool, mirrored: bool, object_fit: ObjectFit) -> ElementState {
    ElementState {
        video_id: None,
        stream: None,
        playing: true,
        visible,
        mirrored,
        object_fit,
        render_hint_id: None,
        geometry: None,
    }
}

fn changed(element_id: u64, state: ElementState) -> TeamsVideoEvent {
    TeamsVideoEvent::ElementChanged { element_id, state }
}

fn picture(element_id: u64, frame: VideoFrame) -> TeamsVideoEvent {
    TeamsVideoEvent::Frame { element_id, frame }
}

fn composite(overlay: &TeamsVideoOverlay) -> Vec<u32> {
    let mut target = vec![SESSION_PIXEL; usize::from(SESSION.0) * usize::from(SESSION.1)];
    overlay.composite(&mut target, SESSION, None);
    target
}

fn pixel(target: &[u32], x: i64, y: i64) -> u32 {
    let index = usize::try_from(y * i64::from(SESSION.0) + x).expect("pixel inside the session image");
    target[index]
}

/// An overlay with one visible element showing a red pixel left of a blue one, stretched over its tile.
fn red_blue_overlay(mirrored: bool) -> TeamsVideoOverlay {
    let mut overlay = TeamsVideoOverlay::default();
    overlay.apply(changed(1, state(true, mirrored, ObjectFit::Fill)));
    overlay.apply(picture(1, frame(2, 1, &[RED, BLUE])));
    overlay
}

// oracle: spec CSS Images Module Level 3 §5.5 (`fill` stretches the picture over the whole box)
#[test]
fn fill_stretches_the_picture_over_the_tile() {
    let target = composite(&red_blue_overlay(false));

    let right = FIRST_TILE.x + i64::from(FIRST_TILE.width) - 1;
    let bottom = FIRST_TILE.y + i64::from(FIRST_TILE.height) - 1;
    assert_eq!(pixel(&target, FIRST_TILE.x, FIRST_TILE.y), RED_0RGB);
    assert_eq!(pixel(&target, FIRST_TILE.x + 79, bottom), RED_0RGB);
    assert_eq!(pixel(&target, FIRST_TILE.x + 80, FIRST_TILE.y), BLUE_0RGB);
    assert_eq!(pixel(&target, right, bottom), BLUE_0RGB);
    // oracle: mutant the tile drawn one pixel too wide or too tall
    assert_eq!(pixel(&target, right + 1, bottom), SESSION_PIXEL);
    assert_eq!(pixel(&target, right, bottom + 1), SESSION_PIXEL);
}

// oracle: spec CSS Transforms Module Level 1 §2D Transform Functions (`scaleX(-1)` flips the element horizontally)
#[test]
fn mirrored_element_flips_its_picture() {
    let target = composite(&red_blue_overlay(true));

    let right = FIRST_TILE.x + i64::from(FIRST_TILE.width) - 1;
    assert_eq!(pixel(&target, FIRST_TILE.x, FIRST_TILE.y), BLUE_0RGB);
    assert_eq!(pixel(&target, right, FIRST_TILE.y), RED_0RGB);
}

// oracle: spec CSS Images Module Level 3 §5.5 (`contain` letterboxes, centered by the default `object-position`)
#[test]
fn contain_centers_the_picture_between_black_bars() {
    let mut overlay = TeamsVideoOverlay::default();
    overlay.apply(changed(1, state(true, false, ObjectFit::Contain)));
    overlay.apply(picture(1, frame(1, 1, &[RED])));

    let target = composite(&overlay);

    // A square picture in a 160 by 90 tile is 90 pixels wide, with 35-pixel bars on each side.
    assert_eq!(pixel(&target, FIRST_TILE.x + 34, FIRST_TILE.y), BLACK);
    assert_eq!(pixel(&target, FIRST_TILE.x + 35, FIRST_TILE.y), RED_0RGB);
    assert_eq!(pixel(&target, FIRST_TILE.x + 124, FIRST_TILE.y + 89), RED_0RGB);
    assert_eq!(pixel(&target, FIRST_TILE.x + 125, FIRST_TILE.y), BLACK);
}

// oracle: spec CSS Images Module Level 3 §5.5 (each `object-fit` value; hand-derived for a 4:3 picture in a 16:9 box)
#[test]
fn fit_places_a_4_3_picture_in_a_16_9_tile() {
    let tile = Rect {
        x: 100,
        y: 50,
        width: 160,
        height: 90,
    };

    assert_eq!(fit((640, 480), tile, ObjectFit::Fill), tile);
    // 640 * 90 / 480 = 120 wide, centered: (160 - 120) / 2 = 20.
    assert_eq!(
        fit((640, 480), tile, ObjectFit::Contain),
        Rect {
            x: 120,
            y: 50,
            width: 120,
            height: 90,
        }
    );
    // 480 * 160 / 640 = 120 tall, centered: (90 - 120) / 2 = -15.
    assert_eq!(
        fit((640, 480), tile, ObjectFit::Cover),
        Rect {
            x: 100,
            y: 35,
            width: 160,
            height: 120,
        }
    );
}

// oracle: spec CSS Images Module Level 3 §5.5 (`contain` fits the whole picture inside the box)
#[test]
fn contained_picture_stays_inside_its_tile() {
    proptest!(|(frame_size in (1u32..4096, 1u32..4096), tile_size in (1u32..4096, 1u32..4096))| {
        let tile = Rect { x: -7, y: 13, width: tile_size.0, height: tile_size.1 };

        let picture = fit(frame_size, tile, ObjectFit::Contain);

        prop_assert_eq!(picture.intersection(tile), Some(picture));
    });
}

// oracle: spec CSS Images Module Level 3 §5.5 (`cover` fills the whole box)
#[test]
fn covering_picture_covers_its_tile() {
    proptest!(|(frame_size in (1u32..4096, 1u32..4096), tile_size in (1u32..4096, 1u32..4096))| {
        let tile = Rect { x: -7, y: 13, width: tile_size.0, height: tile_size.1 };

        let picture = fit(frame_size, tile, ObjectFit::Cover);

        prop_assert_eq!(picture.intersection(tile), Some(tile));
    });
}

// oracle: mutant tiles not scaled with the session size, or placed from the wrong corner
#[test]
fn tiles_scale_with_the_session_and_stack_up_from_the_bottom_right() {
    let mut full_hd = tiles((1920, 1080));

    assert_eq!(
        full_hd.next(),
        Some(Rect {
            x: 1920 - 8 - 480,
            y: 1080 - 8 - 270,
            width: 480,
            height: 270,
        })
    );
    assert_eq!(
        full_hd.next(),
        Some(Rect {
            x: 1920 - 8 - 480,
            y: 1080 - 2 * (8 + 270),
            width: 480,
            height: 270,
        })
    );
}

// oracle: mutant a full column not continued to its left, stacking tiles off the top of the session image
#[test]
fn tiles_fill_the_next_column_when_a_column_is_full() {
    // 360 pixels hold three 90-pixel rows with their margins.
    let third_column_start = tiles(SESSION).nth(3).expect("tiles never end");

    assert_eq!(
        third_column_start,
        Rect {
            x: FIRST_TILE.x - (8 + 160),
            y: FIRST_TILE.y,
            width: 160,
            height: 90,
        }
    );
}

// oracle: mutant elements stacked in another order than the session created them
#[test]
fn elements_take_tiles_in_creation_order() {
    let mut overlay = TeamsVideoOverlay::default();
    for element_id in [9, 4] {
        overlay.apply(changed(element_id, state(true, false, ObjectFit::Fill)));
        overlay.apply(picture(element_id, frame(1, 1, &[RED])));
    }
    // A later change keeps the element's place.
    overlay.apply(changed(9, state(true, true, ObjectFit::Fill)));

    let layout = overlay.__test_layout(SESSION);

    let placed: Vec<_> = layout
        .iter()
        .map(|placement| (placement.element_id, placement.tile))
        .collect();
    let mut expected = tiles(SESSION);
    assert_eq!(
        placed,
        [
            (9, expected.next().expect("first tile")),
            (4, expected.next().expect("second tile"))
        ]
    );
}

// oracle: mutant an element drawn before it has a picture, or while the session hides it
#[test]
fn only_visible_elements_with_a_picture_are_drawn() {
    let mut overlay = TeamsVideoOverlay::default();
    overlay.apply(changed(1, state(true, false, ObjectFit::Fill)));
    assert!(overlay.__test_layout(SESSION).is_empty());

    overlay.apply(picture(1, frame(1, 1, &[RED])));
    overlay.apply(changed(1, state(false, false, ObjectFit::Fill)));
    assert!(overlay.__test_layout(SESSION).is_empty());
    assert_eq!(pixel(&composite(&overlay), FIRST_TILE.x, FIRST_TILE.y), SESSION_PIXEL);

    // The last picture shows again when the element does.
    overlay.apply(changed(1, state(true, false, ObjectFit::Fill)));
    assert_eq!(pixel(&composite(&overlay), FIRST_TILE.x, FIRST_TILE.y), RED_0RGB);
}

// oracle: mutant a removed element left on screen, or its tile not given to the next element
#[test]
fn removed_element_frees_its_tile() {
    let mut overlay = TeamsVideoOverlay::default();
    for element_id in [1, 2] {
        overlay.apply(changed(element_id, state(true, false, ObjectFit::Fill)));
    }
    overlay.apply(picture(1, frame(1, 1, &[RED])));
    overlay.apply(picture(2, frame(1, 1, &[BLUE])));

    assert!(overlay.apply(TeamsVideoEvent::ElementRemoved { element_id: 1 }));

    assert_eq!(overlay.element_ids().collect::<Vec<_>>(), [2]);
    assert_eq!(pixel(&composite(&overlay), FIRST_TILE.x, FIRST_TILE.y), BLUE_0RGB);
    assert!(!overlay.apply(TeamsVideoEvent::ElementRemoved { element_id: 1 }));
}

// oracle: mutant a removed element brought back on screen by a picture decoded before its removal
#[test]
fn picture_after_removal_does_not_bring_the_element_back() {
    let mut overlay = red_blue_overlay(false);
    overlay.apply(TeamsVideoEvent::ElementRemoved { element_id: 1 });

    assert!(!overlay.apply(picture(1, frame(1, 1, &[BLUE]))));

    assert_eq!(overlay.element_ids().count(), 0);
    assert_eq!(pixel(&composite(&overlay), FIRST_TILE.x, FIRST_TILE.y), SESSION_PIXEL);
}

// oracle: mutant a frame whose pixels do not match its size read out of bounds
#[test]
fn malformed_picture_is_ignored() {
    let mut overlay = TeamsVideoOverlay::default();
    overlay.apply(changed(1, state(true, false, ObjectFit::Fill)));

    assert!(!overlay.apply(picture(1, frame(2, 2, &[RED]))));

    assert!(overlay.__test_layout(SESSION).is_empty());
}

// oracle: mutant elements of a previous connection kept over the session of the next one
#[test]
fn a_new_connection_ends_the_elements() {
    let mut overlay = red_blue_overlay(false);

    assert!(ends_elements(&RdpOutputEvent::Connected));
    assert!(ends_elements(&RdpOutputEvent::AutoReconnected));
    assert!(!ends_elements(&RdpOutputEvent::LoginComplete));
    assert!(overlay.clear());

    assert_eq!(overlay.element_ids().count(), 0);
    assert_eq!(pixel(&composite(&overlay), FIRST_TILE.x, FIRST_TILE.y), SESSION_PIXEL);
}

// oracle: mutant pixels written past a buffer that does not match the session size
#[test]
fn buffer_of_another_size_is_left_alone() {
    let overlay = red_blue_overlay(false);
    let mut target = vec![SESSION_PIXEL; 16];

    overlay.composite(&mut target, SESSION, None);

    assert!(target.iter().all(|&pixel| pixel == SESSION_PIXEL));
}

/// An element the session places in `rect`, showing `visible` of it, given as left, top, right, and bottom.
fn placed(rect: (i32, i32, i32, i32), visible: &[(i32, i32, i32, i32)]) -> ElementState {
    let session_rect = |(left, top, right, bottom): (i32, i32, i32, i32)| SessionRect::new(left, top, right, bottom);
    ElementState {
        render_hint_id: Some(77),
        geometry: Some(ElementGeometry {
            rect: session_rect(rect),
            visible: visible.iter().copied().map(session_rect).collect(),
        }),
        ..state(true, false, ObjectFit::Fill)
    }
}

/// An overlay with one element the session places in `state`, showing a red pixel left of a blue one.
fn placed_overlay(state: ElementState) -> TeamsVideoOverlay {
    let mut overlay = TeamsVideoOverlay::default();
    overlay.apply(changed(1, state));
    overlay.apply(picture(1, frame(2, 1, &[RED, BLUE])));
    overlay
}

// oracle: reference Windows App MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Video element placement (the element fills the mapping's tracked rectangle)
#[test]
fn placed_element_is_drawn_in_its_session_rectangle() {
    let overlay = placed_overlay(placed((100, 50, 300, 150), &[(100, 50, 300, 150)]));

    let target = composite(&overlay);

    assert_eq!(pixel(&target, 100, 50), RED_0RGB);
    assert_eq!(pixel(&target, 199, 149), RED_0RGB);
    assert_eq!(pixel(&target, 200, 50), BLUE_0RGB);
    assert_eq!(pixel(&target, 299, 149), BLUE_0RGB);
    assert_eq!(pixel(&target, 99, 50), SESSION_PIXEL);
    assert_eq!(pixel(&target, 300, 50), SESSION_PIXEL);
    assert_eq!(pixel(&target, 100, 49), SESSION_PIXEL);
    assert_eq!(pixel(&target, 100, 150), SESSION_PIXEL);
    // oracle: mutant a placed element also drawn in a corner tile
    assert_eq!(pixel(&target, FIRST_TILE.x, FIRST_TILE.y), SESSION_PIXEL);
}

// oracle: spec MS-RDPEGT 2.2.1.1 (the region lists the visible parts of the tracked rectangle) and reference Windows App as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Video element placement (the mapped renderer takes the region as its clip region)
#[test]
fn placed_element_shows_only_its_visible_region() {
    // A window covers the right half of the element, and another the bottom-left corner.
    let overlay = placed_overlay(placed(
        (100, 50, 300, 150),
        &[(100, 50, 200, 100), (150, 100, 200, 150)],
    ));

    let target = composite(&overlay);

    assert_eq!(pixel(&target, 100, 50), RED_0RGB);
    assert_eq!(pixel(&target, 199, 99), RED_0RGB);
    assert_eq!(pixel(&target, 150, 149), RED_0RGB);
    assert_eq!(pixel(&target, 149, 100), SESSION_PIXEL);
    assert_eq!(pixel(&target, 200, 50), SESSION_PIXEL);
    assert_eq!(pixel(&target, 299, 149), SESSION_PIXEL);
}

// oracle: spec MS-RDPEGT 2.2.1.1 (the region lists the visible parts of the tracked rectangle; with none inside it, no part shows)
#[test]
fn placed_element_without_visible_parts_is_not_drawn() {
    let overlay = placed_overlay(placed((100, 50, 300, 150), &[]));

    assert!(overlay.__test_layout(SESSION).is_empty());
    assert!(composite(&overlay).iter().all(|&pixel| pixel == SESSION_PIXEL));
}

// oracle: mutant elements without geometry skipping the corner tile that a placed element would have taken
#[test]
fn elements_without_geometry_keep_the_corner_tiles() {
    let mut overlay = TeamsVideoOverlay::default();
    overlay.apply(changed(1, placed((0, 0, 100, 100), &[(0, 0, 100, 100)])));
    overlay.apply(changed(2, state(true, false, ObjectFit::Fill)));
    for element_id in [1, 2] {
        overlay.apply(picture(element_id, frame(1, 1, &[RED])));
    }

    let layout = overlay.__test_layout(SESSION);

    let tiles_by_element: Vec<_> = layout
        .iter()
        .map(|placement| (placement.element_id, placement.tile))
        .collect();
    assert_eq!(
        tiles_by_element,
        [
            (
                1,
                Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100
                }
            ),
            (2, FIRST_TILE)
        ]
    );
}

// oracle: mutant an element kept in its corner tile after the session places it
#[test]
fn element_moves_from_its_corner_tile_when_the_session_places_it() {
    let mut overlay = red_blue_overlay(false);
    assert_eq!(pixel(&composite(&overlay), FIRST_TILE.x, FIRST_TILE.y), RED_0RGB);

    overlay.apply(changed(1, placed((10, 20, 30, 40), &[(10, 20, 30, 40)])));

    let target = composite(&overlay);
    assert_eq!(pixel(&target, 10, 20), RED_0RGB);
    assert_eq!(pixel(&target, FIRST_TILE.x, FIRST_TILE.y), SESSION_PIXEL);
}

// oracle: spec MS-RDPEGT 2.2.1.1 (rectangles are in virtual desktop coordinates, whose top-left corner a monitor left of the primary one makes negative)
#[test]
fn placement_follows_the_desktop_origin() {
    let mut overlay = placed_overlay(placed((-200, 10, 0, 110), &[(-200, 10, 0, 110)]));
    overlay.set_desktop_origin((-300, 0));

    let target = composite(&overlay);

    assert_eq!(pixel(&target, 100, 10), RED_0RGB);
    assert_eq!(pixel(&target, 299, 109), BLUE_0RGB);
    assert_eq!(pixel(&target, 99, 10), SESSION_PIXEL);
    assert_eq!(pixel(&target, 300, 10), SESSION_PIXEL);
}

// oracle: spec CSS Images Module Level 3 §5.5 and CSS Transforms Module Level 1 §2D Transform Functions (fit and mirroring apply in the session's box as in a corner tile)
#[test]
fn placed_element_keeps_its_fit_and_mirroring() {
    let overlay = placed_overlay(ElementState {
        mirrored: true,
        object_fit: ObjectFit::Contain,
        ..placed((100, 50, 300, 150), &[(100, 50, 300, 150)])
    });

    let target = composite(&overlay);

    // A 2:1 picture in a 200 by 100 box fills it; mirrored, blue comes first.
    assert_eq!(pixel(&target, 100, 50), BLUE_0RGB);
    assert_eq!(pixel(&target, 299, 149), RED_0RGB);
}

fn teams_config(extra_args: &[&str]) -> ironrdp_client::teams::TeamsConfig {
    let args = [
        "ironrdp-viewer",
        "rdp.example.com",
        "--username",
        "user",
        "--password",
        "secret",
    ];
    let config = parse_config_from(args.iter().chain(extra_args)).expect("valid viewer arguments");
    config.channels().teams.clone()
}

// oracle: mutant a Teams channel offered without being asked for
#[test]
fn teams_channels_are_off_by_default() {
    let teams = teams_config(&[]);

    assert!(!teams.webrtc);
    assert!(!teams.webview);
    assert!(!teams.slimcore);
}

// oracle: mutant `--teams` values mapped to the wrong channel
#[test]
fn teams_option_selects_the_listed_channels() {
    let teams = teams_config(&["--teams", "webrtc,slimcore"]);

    assert!(teams.webrtc);
    assert!(!teams.webview);
    assert!(teams.slimcore);
}

/// Window 1 at (100, 100) and window 2 at (300, 100), each 200 by 200 session pixels, as their rectangle in the session
/// image.
const WINDOWS: [(u32, Rect); 2] = [
    (
        1,
        Rect {
            x: 100,
            y: 100,
            width: 200,
            height: 200,
        },
    ),
    (
        2,
        Rect {
            x: 300,
            y: 100,
            width: 200,
            height: 200,
        },
    ),
];

/// The pixels of window `window_id` of [`WINDOWS`] after compositing `overlay` into them, each starting as
/// [`SESSION_PIXEL`].
fn window_pixels(overlay: &TeamsVideoOverlay, window_id: u32, alpha: u8) -> Vec<u32> {
    let mut target = vec![SESSION_PIXEL; 200 * 200];
    overlay.composite_window(&mut target, &WINDOWS, window_id, alpha);
    target
}

fn window_pixel(target: &[u32], x: usize, y: usize) -> u32 {
    target[y * 200 + x]
}

// oracle: mutant an element straddling two RemoteApp windows drawn in the one showing less of it, or in both
#[test]
fn remote_app_element_is_drawn_in_the_window_holding_most_of_it() {
    // A red element whose box spans x 250 to 350: 50 pixels in window 1, 50 in window 2, so the first listed holds it;
    // then moved to x 260 to 360, 40 and 60 pixels, so window 2 holds it.
    let mut overlay = placed_overlay(placed((250, 150, 350, 200), &[(250, 150, 350, 200)]));
    overlay.apply(picture(1, frame(1, 1, &[RED])));

    assert_eq!(window_pixel(&window_pixels(&overlay, 1, 0), 199, 50), RED_0RGB);
    assert!(
        window_pixels(&overlay, 2, 0)
            .iter()
            .all(|&pixel| pixel == SESSION_PIXEL)
    );

    overlay.apply(changed(1, placed((260, 150, 360, 200), &[(260, 150, 360, 200)])));

    assert!(
        window_pixels(&overlay, 1, 0)
            .iter()
            .all(|&pixel| pixel == SESSION_PIXEL)
    );
    let window_2 = window_pixels(&overlay, 2, 0);
    // Clipped to window 2, which starts at x 300: its left edge shows the element, and it ends at window x 60.
    assert_eq!(window_pixel(&window_2, 0, 50), RED_0RGB);
    assert_eq!(window_pixel(&window_2, 59, 99), RED_0RGB);
    assert_eq!(window_pixel(&window_2, 60, 50), SESSION_PIXEL);
    assert_eq!(window_pixel(&window_2, 0, 100), SESSION_PIXEL);
}

// oracle: reference Windows App MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Video element placement (an element without a mapping gets no renderer, so it is not drawn)
#[test]
fn remote_app_windows_show_no_element_without_geometry() {
    let overlay = red_blue_overlay(false);

    for (window_id, _) in WINDOWS {
        assert!(
            window_pixels(&overlay, window_id, 0)
                .iter()
                .all(|&pixel| pixel == SESSION_PIXEL)
        );
    }
    let mut frame = vec![SESSION_PIXEL; usize::from(SESSION.0) * usize::from(SESSION.1)];
    overlay.composite(&mut frame, SESSION, Some(&WINDOWS));
    assert!(frame.iter().all(|&pixel| pixel == SESSION_PIXEL));
}

// oracle: mutant a RemoteApp element drawn outside the window holding it, or outside the session image
#[test]
fn remote_app_frame_clips_each_element_to_its_window() {
    // Mostly in window 2, it spills over window 1 on the left and past the windows' bottom edge at y 300.
    let overlay = placed_overlay(placed((280, 250, 400, 350), &[(280, 250, 400, 350)]));
    let mut frame = vec![SESSION_PIXEL; usize::from(SESSION.0) * usize::from(SESSION.1)];

    overlay.composite(&mut frame, SESSION, Some(&WINDOWS));

    let shown: Vec<(i64, i64)> = (0..i64::from(SESSION.1))
        .flat_map(|y| (0..i64::from(SESSION.0)).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel(&frame, x, y) != SESSION_PIXEL)
        .collect();
    assert_eq!(shown.first(), Some(&(300, 250)));
    assert_eq!(shown.last(), Some(&(399, 299)));
    assert_eq!(shown.len(), 100 * 50);
}

// oracle: mutant video pixels left transparent in a RemoteApp window whose content has alpha
#[test]
fn remote_app_video_is_opaque_in_windows_with_alpha() {
    let overlay = placed_overlay(placed((150, 150, 250, 250), &[(150, 150, 250, 250)]));

    let pixels = window_pixels(&overlay, 1, 0xFF);

    assert_eq!(window_pixel(&pixels, 50, 50), 0xFF00_0000 | RED_0RGB);
}

// oracle: mutant a window chosen for an element it does not overlap
#[test]
fn element_outside_every_window_has_no_holder() {
    let tile = Rect {
        x: 0,
        y: 0,
        width: 100,
        height: 100,
    };

    assert_eq!(holding_window(tile, &WINDOWS), None);
}
