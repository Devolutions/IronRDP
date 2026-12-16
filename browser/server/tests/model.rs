use ironrdp_browser::damage::Rect;
use ironrdp_browser::model::{Action, CHROME_HEIGHT, Key, KeyResult, Model, Modifiers};

fn model() -> Model {
    Model::new(320, 240).unwrap()
}

fn pixel(frame: &[u8], x: usize, y: usize) -> &[u8] {
    let offset = (y * 320 + x) * 4;
    &frame[offset..offset + 4]
}

#[test]
fn view_paints_copy_bgra_rows_without_swapping_channels() {
    // oracle: mutant swapping BGRA channels or retaining the borrowed paint buffer.
    let mut model = model();
    let id = model.active_id();
    let mut source = vec![0; 320 * 160 * 4];
    source[..8].copy_from_slice(&[255, 0, 0, 255, 0, 0, 255, 255]);
    source[1280..1288].copy_from_slice(&[0, 255, 0, 255, 255, 255, 255, 255]);
    model.paint_view(id, model.generation(), 320, 160, &source).unwrap();
    source.fill(17);
    let frame = model.compose();
    assert_eq!(pixel(&frame, 0, 80), [255, 0, 0, 255]);
    assert_eq!(pixel(&frame, 1, 80), [0, 0, 255, 255]);
    assert_eq!(pixel(&frame, 0, 81), [0, 255, 0, 255]);
    assert_eq!(pixel(&frame, 1, 81), [255, 255, 255, 255]);
}

#[test]
fn popup_clips_signed_offsets_and_hiding_restores_the_base() {
    // oracle: mutant clipping the wrong popup column or retaining a hidden popup.
    let mut model = model();
    let id = model.active_id();
    let generation = model.generation();
    let base = vec![73; 320 * 160 * 4];
    model.paint_view(id, generation, 320, 160, &base).unwrap();
    let popup = [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255];
    model.paint_popup(id, generation, (-1, 0), 2, 2, &popup).unwrap();
    let frame = model.compose();
    assert_eq!(pixel(&frame, 0, 80), [4, 5, 6, 255]);
    assert_eq!(pixel(&frame, 0, 81), [10, 11, 12, 255]);
    assert_eq!(pixel(&frame, 1, 80), [73; 4]);
    model.hide_popup(id).unwrap();
    assert_eq!(pixel(&model.compose(), 0, 80), [73; 4]);
    model.paint_popup(id, generation, (319, 159), 2, 2, &popup).unwrap();
    assert_eq!(pixel(&model.compose(), 319, 239), [1, 2, 3, 255]);
    model
        .paint_popup(id, generation, (i32::MAX, i32::MIN), 2, 2, &popup)
        .unwrap();
    assert_eq!(pixel(&model.compose(), 319, 239), [73; 4]);
}

#[test]
fn tab_surfaces_are_isolated_and_closed_ids_never_reused() {
    // oracle: mutant sharing tab pixels or accepting paints for a closed tab.
    let mut model = model();
    let first = model.active_id();
    let generation = model.generation();
    model
        .paint_view(first, generation, 320, 160, &vec![31; 320 * 160 * 4])
        .unwrap();
    let second = model.new_tab("https://second.test").unwrap();
    model
        .paint_view(second, generation, 320, 160, &vec![92; 320 * 160 * 4])
        .unwrap();
    assert_eq!(pixel(&model.compose(), 0, 80), [92; 4]);
    model.activate(first).unwrap();
    assert_eq!(pixel(&model.compose(), 0, 80), [31; 4]);
    model.close_tab(second).unwrap();
    assert!(
        model
            .paint_view(second, generation, 320, 160, &vec![92; 320 * 160 * 4])
            .is_err()
    );
    assert!(model.paint_popup(second, generation, (0, 0), 1, 1, &[1; 4]).is_err());
    assert_ne!(model.new_tab("about:blank").unwrap(), second);
}

#[test]
fn resize_rejects_old_frames_even_after_returning_to_the_old_dimensions() {
    // oracle: mutant accepting an old frame after resizing back to its original dimensions.
    let mut model = model();
    let id = model.active_id();
    let old = model.generation();
    model.resize(640, 480).unwrap();
    assert!(model.paint_view(id, old, 320, 160, &vec![1; 320 * 160 * 4]).is_err());
    model.resize(320, 240).unwrap();
    assert!(model.paint_view(id, old, 320, 160, &vec![1; 320 * 160 * 4]).is_err());
    assert!(model.paint_view(id, model.generation(), 320, 160, &[1; 4]).is_err());
    assert!(
        model
            .paint_popup(id, model.generation(), (0, 0), 2, 2, &[1; 4])
            .is_err()
    );
    assert_eq!(model.compose().len(), 320 * 240 * 4);
}

#[test]
fn dimensions_and_tab_count_are_bounded_without_partial_mutation() {
    // oracle: mutant accepting out-of-range dimensions or more than eight tabs.
    assert!(Model::new(319, 240).is_err());
    assert!(Model::new(320, 239).is_err());
    assert!(Model::new(3841, 2160).is_err());
    assert!(Model::new(3840, 2161).is_err());
    let mut model = model();
    assert!(model.resize(u32::MAX, u32::MAX).is_err());
    assert_eq!(model.dimensions(), (320, 240));
    for _ in 1..8 {
        model.new_tab("about:blank").unwrap();
    }
    let active = model.active_id();
    assert!(model.new_tab("about:blank").is_err());
    assert_eq!(model.active_id(), active);
    assert_eq!(model.tabs().len(), 8);
}

#[test]
fn address_editing_handles_surrogate_pairs_and_unicode_boundaries() {
    // oracle: mutant splitting a UTF-16 surrogate pair or deleting part of a Unicode scalar.
    let mut model = model();
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    assert_eq!(model.key(Key::Character('l'), ctrl), KeyResult::Consumed);
    assert!(model.address_focused());
    model.text("https://example.test/");
    model.text_utf16(0xd83d);
    model.text_utf16(0xde00);
    assert_eq!(model.address(), "https://example.test/😀");
    model.key(Key::Backspace, Modifiers::default());
    assert_eq!(model.address(), "https://example.test/");
    model.text("é");
    model.key(Key::Left, Modifiers::default());
    model.key(Key::Delete, Modifiers::default());
    assert_eq!(model.address(), "https://example.test/");
    assert_eq!(
        model.key(Key::Enter, Modifiers::default()),
        KeyResult::Action(Action::Navigate {
            tab: model.active_id(),
            url: "https://example.test/".into()
        })
    );
    assert!(!model.address_focused());
    assert_eq!(model.key(Key::Backspace, Modifiers::default()), KeyResult::Unhandled);
}

#[test]
fn address_character_keys_leave_text_insertion_to_the_caller() {
    // oracle: mutant consuming ordinary character keys before the caller can insert text.
    let mut model = model();
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    assert_eq!(model.key(Key::Character('l'), ctrl), KeyResult::Consumed);
    assert!(model.address_focused());
    assert_eq!(
        model.key(Key::Character('x'), Modifiers::default()),
        KeyResult::Unhandled
    );
    assert_eq!(model.address(), "about:blank");
    assert!(model.text_utf16(u16::from(b'x')));
    assert_eq!(model.address(), "x");
    assert_eq!(model.key(Key::Character('a'), ctrl), KeyResult::Consumed);
    assert!(model.text("replacement"));
    assert_eq!(model.address(), "replacement");
}

#[test]
fn address_copies_cuts_and_pastes_through_the_clipboard() {
    // oracle: Chromium's omnibox: Ctrl+C copies the selection, Ctrl+X also removes it, and Ctrl+V pastes over it.
    let mut model = model();
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    // An unfocused address leaves the shortcuts to the page.
    assert_eq!(model.key(Key::Character('c'), ctrl), KeyResult::Unhandled);
    assert_eq!(model.key(Key::Character('v'), ctrl), KeyResult::Unhandled);
    model.key(Key::Character('l'), ctrl);
    model.text("https://a.test/😀");
    // Nothing selected: nothing to copy, and the address stays.
    assert_eq!(model.key(Key::Character('c'), ctrl), KeyResult::Consumed);
    model.key(Key::Left, shift);
    assert_eq!(
        model.key(Key::Character('C'), ctrl),
        KeyResult::Action(Action::Copy {
            text: "😀".to_owned()
        })
    );
    assert_eq!(model.address(), "https://a.test/😀");
    assert_eq!(
        model.key(Key::Character('x'), ctrl),
        KeyResult::Action(Action::Copy {
            text: "😀".to_owned()
        })
    );
    assert_eq!(model.address(), "https://a.test/");
    model.key(Key::Character('a'), ctrl);
    assert_eq!(model.key(Key::Character('v'), ctrl), KeyResult::Action(Action::Paste));
    // The caller pastes the clipboard's text over the selection, without its line breaks.
    assert!(model.text("https://b.test/\r\n"));
    assert_eq!(model.address(), "https://b.test/");
}

#[test]
fn metadata_updates_do_not_overwrite_address_edits() {
    // oracle: mutant overwriting an address draft with a navigation update.
    let mut model = model();
    let id = model.active_id();
    model
        .update_tab(id, Some("A title"), Some("https://a.test"), Some(true), Some("failed"))
        .unwrap();
    assert_eq!(model.address(), "https://a.test");
    model.key(
        Key::Character('l'),
        Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    );
    model.text("https://draft.test");
    model
        .update_tab(id, None, Some("https://redirect.test"), Some(false), None)
        .unwrap();
    assert_eq!(model.address(), "https://draft.test");
    assert_eq!(model.tabs()[0].title, "A title");
    assert_eq!(model.tabs()[0].url, "https://redirect.test");
    assert!(!model.tabs()[0].loading);
    assert_eq!(model.tabs()[0].error.as_deref(), Some("failed"));
    model.key(Key::Escape, Modifiers::default());
    assert_eq!(model.address(), "https://redirect.test");
}

#[test]
fn mouse_hit_regions_and_shortcuts_route_to_the_right_tab() {
    // oracle: mutant routing shell clicks into browser content or the wrong tab.
    let mut model = model();
    let first = model.active_id();
    assert_eq!(CHROME_HEIGHT, 80);
    assert_eq!(model.chrome_height(), CHROME_HEIGHT);
    assert_eq!(model.click(23, 64), Some(Action::Back { id: first }));
    assert_eq!(model.click(59, 64), Some(Action::Forward { id: first }));
    assert_eq!(model.click(95, 64), Some(Action::Reload { id: first }));
    model.update_tab(first, None, None, Some(true), None).unwrap();
    assert_eq!(model.click(95, 64), Some(Action::Stop { id: first }));
    model.update_tab(first, None, None, Some(false), None).unwrap();
    assert_eq!(model.click(268, 18), Some(Action::NewTab));
    assert_eq!(model.click(232, 23), Some(Action::CloseTab { id: first }));
    // Pressing a button and releasing it elsewhere clicks nothing.
    assert_eq!(model.pointer_button(23, 64, true), None);
    assert_eq!(model.pointer_button(23, 200, false), None);
    assert_eq!(model.click(200, 64), None);
    assert!(model.address_focused());
    assert_eq!(model.content_point(23, 80), Some((23, 0)));
    assert_eq!(model.content_point(320, 80), None);
    assert_eq!(model.content_point(-1, 80), None);
    assert_eq!(model.content_point(i32::MIN, i32::MIN), None);
    model.click(23, 80);
    assert!(!model.address_focused());
    let second = model.new_tab("about:blank").unwrap();
    // Tabs activate as they are pressed.
    assert_eq!(model.pointer_button(30, 23, true), Some(Action::Activate { id: first }));
    assert_eq!(model.pointer_button(30, 23, false), None);
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    assert_eq!(model.key(Key::Character('t'), ctrl), KeyResult::Action(Action::NewTab));
    assert_eq!(
        model.key(Key::Character('w'), ctrl),
        KeyResult::Action(Action::CloseTab { id: second })
    );
    assert_eq!(
        model.key(Key::Tab, ctrl),
        KeyResult::Action(Action::Activate { id: first })
    );
}

#[test]
fn popup_never_overwrites_chrome_and_restores_the_latest_view() {
    // oracle: mutant clipping the wrong popup pixels at the top-left corner.
    let mut model = model();
    let id = model.active_id();
    let generation = model.generation();
    let chrome = model.compose()[..320 * 80 * 4].to_vec();
    let mut popup = [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255];
    model.paint_popup(id, generation, (-1, -1), 2, 2, &popup).unwrap();
    popup.fill(99);
    model
        .paint_view(id, generation, 320, 160, &vec![53; 320 * 160 * 4])
        .unwrap();
    let frame = model.compose();
    assert_eq!(&frame[..320 * 80 * 4], chrome);
    assert_eq!(pixel(&frame, 0, 80), [10, 11, 12, 255]);
    assert_eq!(pixel(&frame, 1, 80), [53; 4]);
    model.hide_popup(id).unwrap();
    assert_eq!(pixel(&model.compose(), 0, 80), [53; 4]);
}

#[test]
fn rejected_paints_preserve_the_current_view_and_popup() {
    // oracle: mutant changing accepted pixels when a malformed paint is rejected.
    let mut model = model();
    let id = model.active_id();
    let generation = model.generation();
    model
        .paint_view(id, generation, 320, 160, &vec![26; 320 * 160 * 4])
        .unwrap();
    model
        .paint_popup(id, generation, (0, 0), 1, 1, &[1, 2, 3, 255])
        .unwrap();
    assert!(
        model
            .paint_view(id, generation, 160, 320, &vec![42; 320 * 160 * 4])
            .is_err()
    );
    assert!(model.paint_view(id, generation, 320, 160, &[42; 4]).is_err());
    assert!(
        model
            .paint_popup(id, generation, (0, 0), u32::MAX, u32::MAX, &[])
            .is_err()
    );
    assert!(model.paint_popup(id, generation, (0, 0), 0, 0, &[]).is_err());
    let frame = model.compose();
    assert_eq!(pixel(&frame, 0, 80), [1, 2, 3, 255]);
    assert_eq!(pixel(&frame, 1, 80), [26; 4]);
}

#[test]
fn closing_the_active_and_last_tab_keeps_a_composable_desktop() {
    // oracle: mutant reusing a closed tab ID or losing the remaining tab's composition.
    let mut model = model();
    let first = model.active_id();
    let second = model.new_tab("about:blank").unwrap();
    model.close_tab(second).unwrap();
    assert_eq!(model.active_id(), first);
    model.close_tab(first).unwrap();
    assert!(model.tabs().is_empty());
    assert!(model.close_tab(first).is_err());
    assert!(model.activate(second).is_err());
    assert_eq!(model.compose().len(), 320 * 240 * 4);
    let third = model.new_tab("about:blank").unwrap();
    assert_ne!(third, first);
    assert_ne!(third, second);
}

#[test]
fn selected_unicode_text_can_be_replaced_without_invalidating_utf8() {
    // oracle: mutant selecting or replacing only part of an emoji.
    let mut model = model();
    model.click(200, 64);
    model.text("a😀é");
    model.key(Key::Left, Modifiers::default());
    model.key(
        Key::Left,
        Modifiers {
            shift: true,
            ..Modifiers::default()
        },
    );
    model.text("Z");
    assert_eq!(model.address(), "aZé");
    model.key(Key::Home, Modifiers::default());
    model.key(Key::Delete, Modifiers::default());
    assert_eq!(model.address(), "Zé");
    model.key(Key::End, Modifiers::default());
    model.text_utf16(0xdc00);
    assert_eq!(model.address(), "Zé\u{fffd}");
    model.text_utf16(0xd800);
    model.text_utf16(u16::from(b'!'));
    assert_eq!(model.address(), "Zé\u{fffd}\u{fffd}!");
}

#[test]
fn new_tab_shortcuts_respect_the_limit_and_navigation_keys_keep_the_active_id() {
    // oracle: mutant routing navigation to an inactive tab or creating a ninth tab.
    let mut model = model();
    for _ in 1..8 {
        model.new_tab("about:blank").unwrap();
    }
    let id = model.active_id();
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    assert_eq!(model.key(Key::Character('t'), ctrl), KeyResult::Consumed);
    assert_eq!(
        model.key(Key::F5, Modifiers::default()),
        KeyResult::Action(Action::Reload { id })
    );
    let alt = Modifiers {
        alt: true,
        ..Modifiers::default()
    };
    assert_eq!(model.key(Key::Left, alt), KeyResult::Action(Action::Back { id }));
    assert_eq!(model.key(Key::Right, alt), KeyResult::Action(Action::Forward { id }));
    assert_eq!(model.tabs().len(), 8);
}

#[test]
fn address_clicks_select_everything_then_place_the_caret() {
    // oracle: mutant losing the select-all of a focusing click, or ignoring where a later click lands.
    let mut model = model();
    let id = model.active_id();
    model
        .update_tab(id, None, Some("https://example.test/"), None, None)
        .unwrap();
    assert_eq!(model.click(200, 64), None);
    model.text("x");
    assert_eq!(model.address(), "x");
    model.key(Key::Escape, Modifiers::default());
    assert_eq!(model.click(200, 64), None);
    // The text starts after the field's padding and site icon; a click at its left edge puts the caret first.
    assert_eq!(model.click(156, 64), None);
    model.text("x");
    assert_eq!(model.address(), "xhttps://example.test/");
    // Pressing content blurs the field and restores the address.
    assert_eq!(model.pointer_button(100, 150, true), None);
    assert!(!model.address_focused());
    assert!(!model.chrome_pressed());
    assert_eq!(model.address(), "https://example.test/");
}

#[test]
fn the_desktop_scale_factor_scales_the_chrome_within_the_desktop() {
    // oracle: mutant keeping the content area or hit regions at scale 1, or letting the chrome take the desktop.
    let mut model = Model::new(1280, 800).unwrap();
    let id = model.active_id();
    let generation = model.generation();
    assert!(model.set_scale(1.5).unwrap());
    assert!(generation < model.generation());
    assert_eq!(model.chrome_height(), 120);
    assert_eq!(model.content_dimensions(), (1280, 800 - 120));
    assert_eq!(model.content_point(0, 120), Some((0, 0)));
    assert!(!model.set_scale(1.5).unwrap());
    // Back, scaled from (23, 64).
    assert_eq!(model.click(35, 96), Some(Action::Back { id }));
    assert_eq!(model.compose().len(), 1280 * 800 * 4);
    // A short desktop keeps at least half its height for content.
    model.resize(640, 240).unwrap();
    assert_eq!(model.chrome_scale(), 120.0 / (80.0 + 36.0));
    model.resize(1280, 800).unwrap();
    assert_eq!(model.chrome_height(), 120);
    assert!(model.set_scale(f64::NAN).unwrap());
    assert_eq!(model.chrome_height(), CHROME_HEIGHT);
}

#[cfg(target_os = "macos")]
#[test]
fn runtime_system_font_draws_text_only_in_chrome() {
    // oracle: mutant drawing shell text into the browser content surface.
    let mut model = model();
    model
        .update_tab(model.active_id(), Some("Browser"), None, None, None)
        .unwrap();
    let without_font = model.compose();
    let font = std::fs::read("/System/Library/Fonts/Supplemental/Arial.ttf").unwrap();
    model.set_font(font).unwrap();
    let with_font = model.compose();
    assert_ne!(&with_font[..320 * 80 * 4], &without_font[..320 * 80 * 4]);
    assert_eq!(&with_font[320 * 80 * 4..], &without_font[320 * 80 * 4..]);
    assert!(model.set_font(vec![0; 16]).is_err());
    assert_eq!(model.compose(), with_font);
}

/// Composes `model` into `frame` incrementally, checks the result against a full composition, and returns what changed.
fn compose_checked(model: &mut Model, frame: &mut Vec<u8>) -> Vec<Rect> {
    let changed = model.compose_into(frame);
    assert!(
        *frame == model.compose(),
        "incremental composition diverged from a full composition"
    );
    changed
}

#[test]
fn incremental_composition_matches_a_full_composition_and_reports_only_what_changed() {
    // oracle: mutant dropping damage, composing outside it, or missing a toolbar or download bar change.
    let mut model = model();
    for path in [
        "C:/Windows/Fonts/arial.ttf",
        "/System/Library/Fonts/Supplemental/Arial.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ] {
        if let Ok(font) = std::fs::read(path) {
            model.set_font(font).unwrap();
            break;
        }
    }
    let mut frame = Vec::new();
    assert_eq!(compose_checked(&mut model, &mut frame), [Rect::new(0, 0, 320, 240)]);
    assert!(compose_checked(&mut model, &mut frame).is_empty());

    let first = model.active_id();
    let generation = model.generation();
    let paint = vec![9; 30 * 5 * 4];
    model
        .paint_view_rects(first, generation, 320, 160, &[Rect::new(10, 20, 30, 5)], &paint)
        .unwrap();
    assert_eq!(
        compose_checked(&mut model, &mut frame),
        [Rect::new(10, 20 + CHROME_HEIGHT, 30, 5)]
    );

    model
        .paint_popup(first, generation, (300, 148), 40, 30, &vec![5; 40 * 30 * 4])
        .unwrap();
    assert_eq!(
        compose_checked(&mut model, &mut frame),
        [Rect::new(300, 148 + CHROME_HEIGHT, 20, 12)]
    );
    model
        .paint_popup(first, generation, (-5, 3), 10, 10, &[6; 400])
        .unwrap();
    compose_checked(&mut model, &mut frame);
    model.hide_popup(first).unwrap();
    compose_checked(&mut model, &mut frame);

    assert_eq!(model.click(200, 64), None);
    assert!(model.text("example.com"));
    let changed = compose_checked(&mut model, &mut frame);
    assert!(!changed.is_empty());
    assert!(changed.iter().all(|rect| rect.bottom() <= CHROME_HEIGHT), "{changed:?}");

    // The bar changes the layout, which recomposes everything; its text then changes only its rows.
    assert!(model.set_download_status("Downloading a.bin").unwrap());
    assert_eq!(compose_checked(&mut model, &mut frame), [Rect::new(0, 0, 320, 240)]);
    assert!(model.set_download_status("Downloading b.bin").unwrap());
    let changed = compose_checked(&mut model, &mut frame);
    assert!(changed.iter().all(|rect| 240 - 36 <= rect.y), "{changed:?}");

    let second = model.new_tab("about:blank").unwrap();
    assert_eq!(compose_checked(&mut model, &mut frame), [Rect::new(0, 0, 320, 240)]);
    // A background tab's paint changes nothing on the desktop.
    let generation = model.generation();
    let (width, height) = model.content_dimensions();
    let paint = vec![3; (width * height * 4) as usize];
    model.paint_view(first, generation, width, height, &paint).unwrap();
    assert!(compose_checked(&mut model, &mut frame).is_empty());
    model.activate(first).unwrap();
    compose_checked(&mut model, &mut frame);
    model.close_tab(second).unwrap();
    compose_checked(&mut model, &mut frame);
}

#[test]
fn a_tab_opened_blank_waits_for_a_typed_address() {
    let mut model = model();
    let first = model.active_id();
    model
        .update_tab(first, None, Some("https://a.test"), Some(false), None)
        .unwrap();
    model.new_tab("about:blank").unwrap();
    // Pages that open tabs leave the address field alone.
    assert!(!model.address_focused());
    model.await_address();
    // oracle: Chrome's new tab takes typing in an empty address field.
    assert!(model.address_focused());
    assert_eq!(model.address(), "");
    assert!(model.takes_text());
    model.text("example.test");
    assert_eq!(model.address(), "example.test");
    model
        .update_tab(model.active_id(), None, Some("about:blank"), Some(false), None)
        .unwrap();
    // mutant: the blank page finishing loading would put about:blank back over what was typed.
    assert_eq!(model.address(), "example.test");

    model.activate(first).unwrap();
    model.await_address();
    // Focusing a tab with a page selects its address rather than clearing it.
    assert_eq!(model.address(), "https://a.test");
}

#[test]
fn a_client_that_draws_the_chrome_gives_the_page_the_top_rows() {
    let mut model = model();
    let first = model.active_id();
    let generation = model.generation();
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };

    assert!(model.set_client_chrome(true).unwrap());
    assert!(!model.set_client_chrome(true).unwrap(), "no change, no new layout");
    // oracle: NOW_BROWSER_CAP_TAB_CLIENT_CHROME: the server draws only the page, and the remote desktop is the page
    // viewport.
    assert_eq!(model.chrome_height(), 0);
    assert_eq!(model.content_dimensions(), (320, 240));
    assert_eq!(model.content_point(23, 0), Some((23, 0)));
    // mutant: paints sized for the old layout still land.
    assert!(model.generation() > generation);
    let page = vec![91; 320 * 240 * 4];
    model.paint_view(first, model.generation(), 320, 240, &page).unwrap();
    let frame = model.compose();
    assert_eq!(
        pixel(&frame, 23, 10),
        [91; 4],
        "the page fills the rows the toolbar had"
    );
    // mutant: the toolbar still takes presses, focus or Ctrl+L from a client that has its own.
    assert_eq!(model.click(23, 64), None);
    model.await_address();
    assert!(!model.address_focused());
    assert_ne!(
        model.key(Key::Character('l'), ctrl),
        KeyResult::Consumed,
        "Ctrl+L goes to the page"
    );
    assert!(!model.address_focused());

    // The client left: the server draws the chrome again.
    assert!(model.set_client_chrome(false).unwrap());
    assert_eq!(model.chrome_height(), CHROME_HEIGHT);
    assert_eq!(model.click(23, 64), Some(Action::Back { id: first }));
}
