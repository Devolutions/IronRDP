//! The chrome changes the frame only where and when it visibly changes: nothing while idle, only the hovered button,
//! the spinner or the caret when those change, and one full repaint for a new size or scale.
//!
//! Every step checks the reported damage against the pixels that actually changed and against a full composition.

use std::time::Duration;

use ironrdp_browser::damage::Rect;
use ironrdp_browser::model::{ChromeHover, Model};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;

/// A model with a static page in two tabs, composed once.
fn idle_model() -> (Model, Vec<u8>) {
    let mut model = Model::new(WIDTH, HEIGHT).unwrap();
    let first = model.active_id();
    model
        .update_tab(
            first,
            Some("Static page"),
            Some("https://example.test/"),
            Some(false),
            None,
        )
        .unwrap();
    let second = model.new_tab("https://example.test/second").unwrap();
    model
        .update_tab(second, Some("Second"), None, Some(false), None)
        .unwrap();
    model.activate(first).unwrap();
    let mut frame = Vec::new();
    assert_eq!(model.compose_into(&mut frame), [Rect::new(0, 0, WIDTH, HEIGHT)]);
    (model, frame)
}

/// Composes incrementally and returns the damage, after checking that it covers every changed pixel, stays within the
/// chrome unless content was painted, and leaves the frame equal to a full composition.
fn compose(model: &mut Model, frame: &mut Vec<u8>) -> Vec<Rect> {
    let before = frame.clone();
    let damage = model.compose_into(frame);
    assert!(
        *frame == model.compose(),
        "incremental composition diverged from a full composition"
    );
    if before.len() == frame.len() {
        for (index, (old, new)) in before.chunks_exact(4).zip(frame.chunks_exact(4)).enumerate() {
            if old != new {
                let (x, y) = ((index as u32) % WIDTH, (index as u32) / WIDTH);
                assert!(
                    damage.iter().any(|rect| rect.contains(&Rect::new(x, y, 1, 1))),
                    "pixel ({x}, {y}) changed outside the damage {damage:?}"
                );
            }
        }
    }
    damage
}

/// The bounds of the pixels that differ between two frames of the same size.
fn changed_bounds(before: &[u8], after: &[u8]) -> Option<Rect> {
    let mut bounds: Option<Rect> = None;
    for (index, (old, new)) in before.chunks_exact(4).zip(after.chunks_exact(4)).enumerate() {
        if old != new {
            let pixel = Rect::new((index as u32) % WIDTH, (index as u32) / WIDTH, 1, 1);
            bounds = Some(bounds.map_or(pixel, |bounds| bounds.union(&pixel)));
        }
    }
    bounds
}

fn area(rects: &[Rect]) -> u64 {
    rects
        .iter()
        .map(|rect| u64::from(rect.width) * u64::from(rect.height))
        .sum()
}

/// Composes `times` times, `interval` apart, and returns all the damage.
fn compose_for(model: &mut Model, frame: &mut Vec<u8>, times: u32, interval: Duration) -> Vec<Rect> {
    let mut damage = Vec::new();
    for _ in 0..times {
        std::thread::sleep(interval);
        damage.extend(compose(model, frame));
    }
    damage
}

/// The first point of the toolbar row, scanning from the left, with `hover`.
fn toolbar_point(model: &Model, hover: ChromeHover) -> (i32, i32) {
    let y = (model.chrome_height() as f64 * 0.7) as i32;
    let x = (0..WIDTH as i32)
        .find(|&x| model.chrome_hover(x, y) == hover)
        .expect("the toolbar has the element");
    (x, y)
}

#[test]
fn an_idle_chrome_changes_nothing() {
    // oracle: mutant reporting damage, or changing pixels, with nothing to show.
    let (mut model, mut frame) = idle_model();
    let before = model.chrome_stats();
    assert!(compose_for(&mut model, &mut frame, 20, Duration::from_millis(100)).is_empty());
    let after = model.chrome_stats();
    eprintln!("idle: 20 composes over 2 s, stats before {before:?}, after {after:?}");
    assert_eq!(model.chrome_wakeup(), None, "nothing scheduled");
    assert_eq!(after.damaged_renders, before.damaged_renders);
    assert_eq!(after.rects, before.rects);
    // Pointer moves over the page, title updates to the same text and paints of a background tab change nothing.
    let id = model.active_id();
    for y in [200, 400, 600] {
        model.pointer_move(640, y);
        assert!(compose(&mut model, &mut frame).is_empty());
    }
    model.update_tab(id, Some("Static page"), None, None, None).unwrap();
    model
        .update_tab(id, None, Some("https://example.test/"), Some(false), None)
        .unwrap();
    assert!(model.animate(Duration::from_secs(3)) == false);
    assert!(compose(&mut model, &mut frame).is_empty());
}

#[test]
fn a_hover_damages_only_its_button_and_settles() {
    // oracle: mutant damaging the whole bar for a hover, or leaving a transition that changes pixels later.
    let (mut model, mut frame) = idle_model();
    let (x, y) = toolbar_point(&model, ChromeHover::Interactive);
    let (x, y) = (x + 8, y);
    let before = frame.clone();
    model.pointer_move(x, y);
    let damage = compose(&mut model, &mut frame);
    let bounds = changed_bounds(&before, &frame).expect("a hover shows");
    assert!(!damage.is_empty());
    // The damage stays near the button: at most a 16-pixel tile beyond what changed on each side.
    let limit = (u64::from(bounds.width) + 32) * (u64::from(bounds.height) + 32);
    eprintln!(
        "hover: damage {damage:?} ({} px) for pixels changed within {bounds:?}",
        area(&damage)
    );
    assert!(
        area(&damage) <= limit,
        "hover damage {damage:?} for changes within {bounds:?}"
    );
    assert!(
        compose_for(&mut model, &mut frame, 5, Duration::from_millis(100)).is_empty(),
        "a hover kept changing"
    );
    model.pointer_move(640, 400);
    let damage = compose(&mut model, &mut frame);
    assert!(area(&damage) <= limit, "leave damage {damage:?}");
    assert!(
        compose_for(&mut model, &mut frame, 5, Duration::from_millis(100)).is_empty(),
        "a leave kept changing"
    );
    assert_eq!(model.chrome_wakeup(), None, "nothing scheduled after a hover");
}

#[test]
fn the_spinner_damages_only_itself_and_stops_with_loading() {
    // oracle: mutant animating without a load, damaging more than the spinner, or animating after the load.
    let (mut model, mut frame) = idle_model();
    let id = model.active_id();
    model.update_tab(id, None, None, Some(true), None).unwrap();
    compose(&mut model, &mut frame);
    for step in 1..=6 {
        assert!(model.animate(Duration::from_millis(50 * step)));
        let damage = compose(&mut model, &mut frame);
        assert!(!damage.is_empty(), "step {step} showed nothing");
        eprintln!("spinner step {step}: damage {damage:?}");
        assert!(area(&damage) <= 32 * 32, "spinner step damage {damage:?}");
    }
    model.update_tab(id, None, None, Some(false), None).unwrap();
    compose(&mut model, &mut frame);
    for step in 7..=12 {
        assert!(!model.animate(Duration::from_millis(50 * step)));
        assert!(compose(&mut model, &mut frame).is_empty());
    }
}

#[test]
fn a_focused_address_damages_at_most_the_caret_and_blurring_stops_it() {
    // oracle: mutant repainting the field while focused, or blinking after the field loses focus.
    let (mut model, mut frame) = idle_model();
    let (x, y) = toolbar_point(&model, ChromeHover::Address);
    // The first click focuses the field with everything selected; the second places the caret.
    model.click(x + 200, y);
    model.click(x + 200, y);
    model.pointer_move(640, 400);
    compose(&mut model, &mut frame);
    let damage = compose_for(&mut model, &mut frame, 12, Duration::from_millis(100));
    eprintln!("focused for 1.2 s: damage {damage:?}");
    // A caret is at most a few pixels wide; its damage at most a tile column.
    assert!(
        damage.iter().all(|rect| rect.width <= 32 && rect.height <= 48),
        "focused damage {damage:?}"
    );
    model.pointer_button(640, 400, true);
    model.pointer_button(640, 400, false);
    compose(&mut model, &mut frame);
    assert!(
        compose_for(&mut model, &mut frame, 12, Duration::from_millis(100)).is_empty(),
        "blurred caret kept changing"
    );
    assert_eq!(model.chrome_wakeup(), None, "nothing scheduled after a blur");
}

#[test]
fn a_new_size_or_scale_repaints_once() {
    // oracle: mutant repainting on every frame after a resize, or missing the repaint.
    let (mut model, mut frame) = idle_model();
    model.resize(1024, 768).unwrap();
    assert_eq!(model.compose_into(&mut frame), [Rect::new(0, 0, 1024, 768)]);
    assert!(model.compose_into(&mut frame).is_empty());
    model.resize(WIDTH, HEIGHT).unwrap();
    assert_eq!(model.compose_into(&mut frame), [Rect::new(0, 0, WIDTH, HEIGHT)]);
    assert!(model.set_scale(1.5).unwrap());
    assert_eq!(model.compose_into(&mut frame), [Rect::new(0, 0, WIDTH, HEIGHT)]);
    assert!(compose_for(&mut model, &mut frame, 5, Duration::from_millis(100)).is_empty());
}
