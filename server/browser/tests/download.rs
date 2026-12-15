use ironrdp_browser::download::{Budget, Limits, collision_name, safe_name};

// oracle: mutant accepting unsafe filenames or omitting collision suffixes.
#[test]
fn unsafe_names_are_rejected_without_rewriting() {
    for name in [
        "",
        "..",
        ".hidden",
        "../escape",
        "a\\b",
        "C:foo",
        "a/b",
        "a\nb",
        "NUL.txt",
        "COM1",
        "tail.",
        "tail ",
        "spoof\u{202e}.txt",
    ] {
        assert!(safe_name(name).is_err(), "{name:?}");
    }
    assert_eq!(safe_name("été 🌍.bin").unwrap(), "été 🌍.bin");
    assert_eq!(collision_name("a.bin", 1), "a (1).bin");
    assert_eq!(collision_name("no-extension", 2), "no-extension (2)");
}

// oracle: mutant refunding observed bytes after a failed download.
#[test]
fn limits_count_growth_once_and_never_refund_failed_downloads() {
    let mut budget = Budget::new(Limits {
        file_bytes: 4,
        session_bytes: 6,
        concurrent: 2,
    })
    .unwrap();
    budget.start(1).unwrap();
    budget.observe(1, 3).unwrap();
    budget.observe(1, 2).unwrap();
    budget.observe(1, 4).unwrap();
    assert_eq!(budget.used(), 4);
    assert!(budget.observe(1, 5).is_err());
    assert_eq!(budget.used(), 5);
    budget.finish(1);
    budget.start(2).unwrap();
    budget.observe(2, 1).unwrap();
    assert!(budget.observe(2, 2).is_err());
    assert_eq!(budget.used(), 7);
}

// oracle: mutant changing the download defaults or accepting invalid resource limits.
#[test]
fn concurrency_and_configuration_are_bounded() {
    let defaults = Limits::default();
    assert_eq!(
        (defaults.file_bytes, defaults.session_bytes, defaults.concurrent),
        (1 << 30, 4 << 30, 2)
    );
    let mut budget = Budget::new(defaults).unwrap();
    budget.start(1).unwrap();
    assert!(budget.start(1).is_err());
    budget.start(2).unwrap();
    assert!(budget.start(3).is_err());
    budget.finish(1);
    budget.start(3).unwrap();
    assert!(
        Limits {
            concurrent: 0,
            ..defaults
        }
        .validate()
        .is_err()
    );
    assert!(
        Limits {
            file_bytes: 0,
            ..defaults
        }
        .validate()
        .is_err()
    );
    assert!(
        Limits {
            file_bytes: 2,
            session_bytes: 1,
            ..defaults
        }
        .validate()
        .is_err()
    );
}

// oracle: mutant routing download controls into browser content.
#[test]
fn download_status_and_cancel_hit_region_are_owned_by_the_shell() {
    use ironrdp_browser::model::{Action, Model};
    let mut model = Model::new(640, 480).unwrap();
    assert_eq!(model.content_point(639, 479), Some((639, 399)));
    let generation = model.generation();
    assert!(
        model
            .set_download_status("Delivering: browser 4 B / client 0 B")
            .unwrap()
    );
    assert_eq!(model.content_dimensions(), (640, 364));
    assert!(generation < model.generation());
    assert!(
        !model
            .set_download_status("Delivering: browser 4 B / client 0 B")
            .unwrap()
    );
    assert_eq!(model.content_point(639, 479), None);
    // The status text takes the bar's left, and "Cancel all" sits at its right end.
    assert_eq!(model.click(100, 462), None);
    assert_eq!(model.click(600, 462), Some(Action::CancelDownloads));
    assert_eq!(model.click(639, 480), None);
    assert!(model.set_download_status("").unwrap());
    assert_eq!(model.content_dimensions(), (640, 400));
    assert_eq!(model.content_point(639, 479), Some((639, 399)));
}

#[test]
fn download_status_keeps_new_and_resized_tab_surfaces_inside_the_viewport() {
    // oracle: mutant sizing new or resized tab surfaces over the download bar.
    use ironrdp_browser::model::Model;
    let mut model = Model::new(640, 480).unwrap();
    model.set_download_status("Delivering").unwrap();
    let first = model.active_id();
    let second = model.new_tab("about:blank").unwrap();
    for tab in [first, second] {
        model
            .paint_view(tab, model.generation(), 640, 364, &vec![17; 640 * 364 * 4])
            .unwrap();
        model.activate(tab).unwrap();
        assert_eq!(model.compose().len(), 640 * 480 * 4);
    }
    model.resize(320, 240).unwrap();
    assert_eq!(model.content_dimensions(), (320, 124));
    for tab in [first, second] {
        model
            .paint_view(tab, model.generation(), 320, 124, &vec![53; 320 * 124 * 4])
            .unwrap();
        model.activate(tab).unwrap();
        let frame = model.compose();
        assert_eq!(frame.len(), 320 * 240 * 4);
        assert_eq!(&frame[320 * 203 * 4..320 * 203 * 4 + 4], &[53; 4]);
    }
}

#[test]
fn popup_pixels_cannot_overwrite_the_download_bar() {
    // oracle: mutant drawing a browser popup over the download bar.
    use ironrdp_browser::model::Model;
    let mut model = Model::new(320, 240).unwrap();
    model.set_download_status("Delivering").unwrap();
    let tab = model.active_id();
    model
        .paint_view(tab, model.generation(), 320, 124, &vec![73; 320 * 124 * 4])
        .unwrap();
    let before = model.compose();
    model
        .paint_popup(tab, model.generation(), (0, 123), 2, 2, &[1, 2, 3, 255].repeat(4))
        .unwrap();
    let frame = model.compose();
    assert_eq!(&frame[320 * 203 * 4..320 * 203 * 4 + 4], &[1, 2, 3, 255]);
    assert_eq!(&frame[320 * 204 * 4..], &before[320 * 204 * 4..]);
    model.hide_popup(tab).unwrap();
    assert_eq!(model.compose(), before);
}

// oracle: mutant routing passkey buttons into browser content, signing in with a passkey the bar does not show, or
// hiding downloads for good once an offer ends.
#[test]
fn passkey_offer_takes_the_bottom_bar_and_its_buttons_sign_in() {
    use ironrdp_browser::model::{Action, ChromeHover, Model, PasskeyChoice};
    let mut model = Model::new(640, 480).unwrap();
    let choice = PasskeyChoice {
        rp_id: "ctap.dev".to_owned(),
        accounts: vec!["bob@example.com (Windows Hello)".to_owned()],
    };
    let generation = model.generation();
    assert!(model.set_passkey_offer(Some((7, choice.clone()))).unwrap());
    assert!(!model.set_passkey_offer(Some((7, choice.clone()))).unwrap());
    assert!(generation < model.generation());
    assert_eq!(model.content_dimensions(), (640, 364));
    assert_eq!(model.content_point(639, 479), None);

    // The bar holds two buttons: the passkey, then dismiss at its right end.
    let buttons: Vec<i32> = (0..640)
        .filter(|&x| model.chrome_hover(x, 462) == ChromeHover::Interactive)
        .collect();
    let first = *buttons.first().expect("a passkey button");
    let last = *buttons.last().expect("a dismiss button");
    assert!(first < 320 && 600 < last, "{first}..{last}");
    assert_eq!(model.click(first + 4, 462), Some(Action::SignIn { offer: 7, index: 0 }));
    assert_eq!(model.click(last, 462), Some(Action::DismissPasskeys { offer: 7 }));

    // A download in progress keeps the bar when the offer ends, back on its status and "Cancel all".
    model.set_download_status("Delivering").unwrap();
    let generation = model.generation();
    assert!(model.set_passkey_offer(None).unwrap());
    assert_eq!(model.generation(), generation);
    assert_eq!(model.content_dimensions(), (640, 364));
    assert_eq!(model.click(600, 462), Some(Action::CancelDownloads));
    model.set_download_status("").unwrap();
    assert_eq!(model.content_dimensions(), (640, 400));
}

// oracle: mutant routing printer buttons into browser content, printing on a printer the bar does not show, offering
// "Save as PDF" when downloads are off, or leaving the passkey offer hidden once the printers go.
#[test]
fn printer_offer_takes_the_bottom_bar_over_passkeys_and_its_buttons_print() {
    use ironrdp_browser::model::{Action, ChromeHover, Model, PasskeyChoice, PrinterChoice};
    let mut model = Model::new(640, 480).unwrap();
    let tab = model.active_id();
    let choice = PrinterChoice {
        title: "Report".to_owned(),
        printers: vec!["Office".to_owned(), "Lobby".to_owned()],
        save_pdf: true,
    };
    assert!(model.set_print_offer(Some((tab, choice.clone()))).unwrap());
    assert!(!model.set_print_offer(Some((tab, choice))).unwrap());
    assert_eq!(model.content_dimensions(), (640, 364));
    let interactive = |model: &Model| -> Vec<i32> {
        (0..640)
            .filter(|&x| model.chrome_hover(x, 462) == ChromeHover::Interactive)
            .collect()
    };
    // The bar holds the two printers left to right, then "Save as PDF" and dismiss at its right end.
    let buttons = interactive(&model);
    let first = *buttons.first().expect("a printer button");
    let last = *buttons.last().expect("a dismiss button");
    assert_eq!(model.click(first + 4, 462), Some(Action::PrintOn { tab, index: 0 }));
    assert_eq!(model.click(last, 462), Some(Action::DismissPrint));
    let actions: Vec<Action> = buttons.iter().filter_map(|&x| model.click(x, 462)).collect();
    assert!(actions.contains(&Action::PrintOn { tab, index: 1 }));
    assert!(actions.contains(&Action::SavePdf { tab }));

    // Without downloads, the offer has no "Save as PDF".
    let choice = PrinterChoice {
        title: "Report".to_owned(),
        printers: vec!["Office".to_owned()],
        save_pdf: false,
    };
    assert!(model.set_print_offer(Some((tab, choice))).unwrap());
    let actions: Vec<Action> = interactive(&model)
        .into_iter()
        .filter_map(|x| model.click(x, 462))
        .collect();
    assert!(!actions.contains(&Action::SavePdf { tab }));
    assert!(!actions.contains(&Action::PrintOn { tab, index: 1 }));

    // A passkey offer waits under the printers and shows again once they go.
    let passkeys = PasskeyChoice {
        rp_id: "ctap.dev".to_owned(),
        accounts: vec!["bob@example.com".to_owned()],
    };
    model.set_passkey_offer(Some((7, passkeys))).unwrap();
    let actions: Vec<Action> = interactive(&model)
        .into_iter()
        .filter_map(|x| model.click(x, 462))
        .collect();
    assert!(actions.contains(&Action::PrintOn { tab, index: 0 }));
    assert!(!actions.iter().any(|action| matches!(action, Action::SignIn { .. })));
    assert!(model.set_print_offer(None).unwrap());
    let actions: Vec<Action> = interactive(&model)
        .into_iter()
        .filter_map(|x| model.click(x, 462))
        .collect();
    assert!(actions.contains(&Action::SignIn { offer: 7, index: 0 }));
    model.set_passkey_offer(None).unwrap();
    assert_eq!(model.content_dimensions(), (640, 400));
}

// oracle: mutant replacing the download status with the print status, or offering "Cancel all" with no download to
// cancel.
#[test]
fn print_status_shares_the_bottom_bar_without_cancelling_downloads() {
    use ironrdp_browser::model::{Action, ChromeHover, Model};
    let mut model = Model::new(640, 480).unwrap();
    assert!(
        model
            .set_print_status("Printing \u{201c}Report\u{201d} on Office (40%)")
            .unwrap()
    );
    assert_eq!(model.content_dimensions(), (640, 364));
    assert!((0..640).all(|x| model.chrome_hover(x, 462) != ChromeHover::Interactive));
    assert_eq!(model.click(600, 462), None);

    model.set_download_status("Delivering").unwrap();
    assert_eq!(model.click(600, 462), Some(Action::CancelDownloads));
    model.set_download_status("").unwrap();
    assert_eq!(model.content_dimensions(), (640, 364));
    model.set_print_status("").unwrap();
    assert_eq!(model.content_dimensions(), (640, 400));
}
