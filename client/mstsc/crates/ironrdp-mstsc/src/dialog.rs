//! The connection dialog: the banner, the collapsed form, and the five option tabs.
//!
//! Positions are in device-independent pixels of the dialog's client area.

use std::rc::Rc;

use rustolonia::{
    Border, Button, Canvas, CheckBox, ComboBox, ComboBoxItem, El, FontWeight, HorizontalAlignment, Key, KeyModifiers,
    NavigationMethod, NodeRef, Show, Signal, Slider, Style, TextAlignment, TextBlock, TextBox, TextWrapping,
    TickPlacement, VerticalAlignment, WrapPanel, color,
};

use crate::art;
use crate::dialogs;
use crate::files;
use crate::form::Form;
use crate::ui::Shell;

pub(crate) const WIDTH: f64 = 432.0;
pub(crate) const COLLAPSED_HEIGHT: f64 = 212.0;
pub(crate) const EXPANDED_HEIGHT: f64 = 449.0;

pub(crate) const TABS: [&str; 5] = ["General", "Display", "Local Resources", "Experience", "Advanced"];

const COLOR_LABELS: [&str; 5] = [
    "Highest Quality (32 bit)",
    "True Color (24 bit)",
    "High Color (16 bit)",
    "High Color (15 bit)",
    "256 Colors",
];

const KEYBOARD_LABELS: [&str; 3] = [
    "On this computer",
    "On the remote computer",
    "Only when using the full screen",
];

const CONNECTION_LABELS: [&str; 7] = [
    "Modem (56 kbps)",
    "Low-speed broadband (256 kbps - 2 Mbps)",
    "Satellite (2 Mbps - 16 Mbps with high latency)",
    "High-speed broadband (2 Mbps - 10 Mbps)",
    "WAN (10 Mbps or higher with high latency)",
    "LAN (10 Mbps or higher)",
    "Detect connection quality automatically",
];

const AUTHENTICATION_LABELS: [&str; 3] = ["Connect and don't warn me", "Warn me", "Do not connect"];

const UNSUPPORTED_TIP: &str = "This client's remote desktop control does not support this setting.";
const PUBLIC_TIP: &str = "Public mode keeps the bitmap cache off.";

pub(crate) fn view(shell: &Rc<Shell>) -> El<Canvas> {
    let form = &shell.form;
    let expanded = form.expanded;
    let bottom = shell.scope.memo(move || {
        if expanded.get() {
            EXPANDED_HEIGHT - 31.0
        } else {
            COLLAPSED_HEIGHT - 31.0
        }
    });
    let height = shell.scope.memo(move || {
        if expanded.get() {
            EXPANDED_HEIGHT
        } else {
            COLLAPSED_HEIGHT
        }
    });

    let tab = form.tab;
    let pages: [El<Border>; 5] = [
        Show::when(shell.scope.memo(move || expanded.get() && tab.get() == 0), {
            let shell = Rc::clone(shell);
            move || general_page(&shell)
        }),
        Show::when(shell.scope.memo(move || expanded.get() && tab.get() == 1), {
            let shell = Rc::clone(shell);
            move || display_page(&shell)
        }),
        Show::when(shell.scope.memo(move || expanded.get() && tab.get() == 2), {
            let shell = Rc::clone(shell);
            move || resources_page(&shell)
        }),
        Show::when(shell.scope.memo(move || expanded.get() && tab.get() == 3), {
            let shell = Rc::clone(shell);
            move || experience_page(&shell)
        }),
        Show::when(shell.scope.memo(move || expanded.get() && tab.get() == 4), {
            let shell = Rc::clone(shell);
            move || advanced_page(&shell)
        }),
    ];

    let mut root = Canvas::el()
        .on_loaded({
            let shell = Rc::clone(shell);
            move |_| shell.focus_address()
        })
        .width(WIDTH)
        .height(height)
        .background(color!("#F0F0F0"))
        .child(banner())
        .child(
            Show::when(expanded, {
                let shell = Rc::clone(shell);
                move || tabs(&shell)
            })
            .canvas_left(0.0)
            .canvas_top(0.0)
            .width(WIDTH)
            .height(EXPANDED_HEIGHT),
        )
        .child(
            Show::when_else(expanded, || Canvas::el().width(WIDTH).height(EXPANDED_HEIGHT), {
                let shell = Rc::clone(shell);
                move || collapsed_form(&shell)
            })
            .canvas_left(0.0)
            .canvas_top(0.0)
            .width(WIDTH)
            .height(EXPANDED_HEIGHT),
        );
    for page in pages {
        root = root.child(
            page.canvas_left(0.0)
                .canvas_top(0.0)
                .width(WIDTH)
                .height(EXPANDED_HEIGHT),
        );
    }
    root.child(bottom_row(shell, bottom))
}

pub(crate) fn banner() -> El<Canvas> {
    Canvas::el()
        .width(WIDTH)
        .height(67.0)
        .child(
            Border::el()
                .width(WIDTH)
                .height(67.0)
                .background(rustolonia::Paint::LinearGradient(rustolonia::LinearGradientBrush::new(
                    vec![
                        rustolonia::GradientStop::new(0.0, color!("#DCE6F4")),
                        rustolonia::GradientStop::new(1.0, color!("#F8FBFC")),
                    ],
                    rustolonia::RelativePoint::new(0.0, 0.0, rustolonia::RelativeUnit::Relative),
                    rustolonia::RelativePoint::new(0.0, 1.0, rustolonia::RelativeUnit::Relative),
                ))),
        )
        .child(art::remote_monitor(56.0).canvas_left(12.0).canvas_top(4.0))
        .child(
            TextBlock::el()
                .text("Remote Desktop")
                .font_size(20.0)
                .foreground(color!("#0F3B91"))
                .canvas_left(76.0)
                .canvas_top(7.0),
        )
        .child(
            TextBlock::el()
                .text("Connection")
                .font_size(22.0)
                .font_weight(FontWeight::Bold)
                .foreground(color!("#0F3B91"))
                .canvas_left(76.0)
                .canvas_top(28.0),
        )
}

fn collapsed_form(shell: &Rc<Shell>) -> El<Canvas> {
    let form = &shell.form;
    let user_name = form.user_name;
    let saved = form.saved_account;
    let always = form.always_prompt;
    let shown_name = shell.scope.memo(move || {
        if let Some(account) = saved.get().filter(|_| !always.get()) {
            return account;
        }
        let name = user_name.get();
        if name.trim().is_empty() {
            "None specified".to_owned()
        } else {
            name
        }
    });
    Canvas::el()
        .width(WIDTH)
        .height(EXPANDED_HEIGHT)
        .child(text("Computer:", 11.0, 81.5))
        .child(address_box(shell, 87.0, 78.0, 252.0))
        .child(text("User name:", 11.0, 110.5))
        .child(
            TextBlock::el()
                .text(shown_name)
                .font_size(12.0)
                .canvas_left(85.0)
                .canvas_top(110.5),
        )
        .child(credentials_notice(shell, 410.0).canvas_left(11.0).canvas_top(134.0))
}

fn address_box(shell: &Rc<Shell>, x: f64, y: f64, width: f64) -> El<ComboBox> {
    // The box does not report its edits, so the form reads its text through `address_field`.
    let mut combo = ComboBox::el()
        .styles(Style::select("TextBox").min_height(0.0))
        .is_editable(true)
        .node_ref(shell.address_field)
        .text(shell.form.address)
        .width(width)
        .height(22.0)
        .min_height(22.0)
        .padding((6.0, 0.0, 0.0, 0.0))
        .canvas_left(x)
        .canvas_top(y)
        // The credentials section follows the computer as it is typed or picked, as in `mstsc`.
        .on_key_up({
            let shell = Rc::clone(shell);
            move |_| shell.refresh_saved_later()
        })
        .on_selection_changed({
            let shell = Rc::clone(shell);
            move |_| shell.refresh_saved_later()
        })
        .on_drop_down_closed({
            let shell = Rc::clone(shell);
            move |_| shell.refresh_saved_later()
        })
        .on_lost_focus({
            let shell = Rc::clone(shell);
            move |_| shell.refresh_saved_later()
        });
    for recent in shell.recent.get_untracked() {
        combo = combo.item(ComboBoxItem::el().content(recent));
    }
    combo
}

/// What the dialog says about the credentials for the computer it shows.
///
/// Saved credentials come with links that edit or delete them, as in `mstsc`.
fn credentials_notice(shell: &Rc<Shell>, width: f64) -> El<Border> {
    let saved = shell.form.saved_account;
    let always = shell.form.always_prompt;
    let using_saved = shell.scope.memo(move || saved.with(Option::is_some) && !always.get());
    let asking = shell.scope.memo(move || {
        if saved.with(Option::is_some) {
            "You will be asked for credentials when you connect. To use saved credentials, clear the following check box."
        } else {
            "You will be asked for credentials when you connect."
        }
        .to_owned()
    });
    let links = Rc::clone(shell);
    Show::when_else(
        using_saved,
        move || {
            let mut panel = WrapPanel::el().width(width);
            for word in "Saved credentials will be used to connect to this computer.  You can".split_whitespace() {
                panel = panel.child(word_block(word));
            }
            let edit = Rc::clone(&links);
            let delete = Rc::clone(&links);
            panel
                .child(link("edit", move || edit.edit_saved()))
                .child(word_block("or"))
                .child(link("delete", move || delete.delete_saved()))
                .child(word_block("these"))
                .child(word_block("credentials."))
        },
        move || {
            TextBlock::el()
                .text(asking)
                .font_size(12.0)
                .width(width)
                .text_wrapping(TextWrapping::Wrap)
        },
    )
}

/// One word of a sentence laid out in a `WrapPanel`, followed by the width of a space.
fn word_block(word: &str) -> El<TextBlock> {
    TextBlock::el()
        .text(String::from(word))
        .font_size(12.0)
        .margin((0.0, 0.0, 3.5, 0.0))
}

/// A link inside a sentence, which the keyboard reaches as it reaches a button.
fn link(content: &str, action: impl Fn() + 'static) -> El<Button> {
    Button::el()
        .content(
            TextBlock::el()
                .text(String::from(content))
                .font_size(12.0)
                .foreground(color!("#0066CC"))
                .text_decorations("Underline"),
        )
        .padding(0.0)
        .min_width(0.0)
        .min_height(0.0)
        .border_thickness(0.0)
        .background(color!("#00000000"))
        .cursor("Hand")
        .margin((0.0, 0.0, 3.5, 0.0))
        .on_click(move |_| action())
}

fn tabs(shell: &Rc<Shell>) -> El<Canvas> {
    let tab = shell.form.tab;
    let headers: [NodeRef<Button>; TABS.len()] = core::array::from_fn(|_| shell.scope.node_ref());
    let mut strip = Canvas::el().width(WIDTH).height(EXPANDED_HEIGHT);
    strip = strip.child(
        Border::el()
            .canvas_left(6.0)
            .canvas_top(91.0)
            .width(420.0)
            .height(312.0)
            .background(color!("#F9F9F9"))
            .border_brush(color!("#E5E5E5"))
            .border_thickness(1.0),
    );
    let mut x = 8.0;
    for (index, label) in TABS.iter().enumerate() {
        let index = i32::try_from(index).unwrap_or_default();
        let width = tab_width(label);
        let selected = shell.scope.memo(move || tab.get() == index);
        let top = shell.scope.memo(move || if selected.get() { 73.0 } else { 76.0 });
        let height = shell.scope.memo(move || if selected.get() { 19.0 } else { 16.0 });
        let fill = shell.scope.memo(move || {
            if selected.get() {
                color!("#F9F9F9")
            } else {
                color!("#F0F0F0")
            }
        });
        strip = strip.child(
            Button::el()
                .node_ref(headers[usize::try_from(index).expect("tab index")])
                .focusable(selected)
                .padding(0.0)
                .min_width(0.0)
                .min_height(0.0)
                .canvas_left(x)
                .canvas_top(top)
                .width(width)
                .height(height)
                .background(fill)
                .border_brush(color!("#E5E5E5"))
                .border_thickness((1.0, 1.0, 1.0, 0.0))
                .on_click({
                    let shell = Rc::clone(shell);
                    move |_| shell.select_tab(index)
                })
                .on_key_down({
                    let shell = Rc::clone(shell);
                    move |args| {
                        let count = i32::try_from(TABS.len()).expect("tab count");
                        let next = match args.key {
                            Key::Left => (tab.get_untracked() - 1).rem_euclid(count),
                            Key::Right => (tab.get_untracked() + 1).rem_euclid(count),
                            Key::Home => 0,
                            Key::End => count - 1,
                            _ => return Ok(()),
                        };
                        args.handled = true;
                        shell.select_tab(next);
                        shell.scope.spawn_local(async move {
                            let header = headers[usize::try_from(next).expect("tab index")]
                                .get()
                                .ok_or_else(|| rustolonia::Error::InvalidValue("tab header is not ready".into()))?;
                            if header.focus_with_navigation_method_and_key_modifiers(
                                NavigationMethod::Directional,
                                KeyModifiers::NONE,
                            )? {
                                Ok(())
                            } else {
                                Err(rustolonia::Error::InvalidValue(
                                    "tab header refused keyboard focus".into(),
                                ))
                            }
                        })
                    }
                })
                .content(
                    TextBlock::el()
                        .text(*label)
                        .font_size(12.0)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .margin((0.0, 1.0, 0.0, 0.0)),
                ),
        );
        x += width;
    }
    strip
}

/// A tab header is as wide as its label plus padding.
fn tab_width(label: &str) -> f64 {
    let letters = f64::from(u16::try_from(label.chars().count()).unwrap_or(0));
    letters * 5.7 + 7.0
}

fn bottom_row(shell: &Rc<Shell>, top: rustolonia::Memo<f64>) -> El<Canvas> {
    let expanded = shell.form.expanded;
    let label = shell
        .scope
        .memo(move || if expanded.get() { "Hide Options" } else { "Show Options" }.to_owned());
    let chevron = Show::when_else(expanded, || art::options_chevron(true), || art::options_chevron(false));
    Canvas::el()
        .canvas_left(0.0)
        .canvas_top(top)
        .width(WIDTH)
        .height(31.0)
        .child(
            Button::el()
                .canvas_left(4.0)
                .canvas_top(0.0)
                .width(124.0)
                .height(24.0)
                .min_height(0.0)
                .padding(0.0)
                .border_thickness(0.0)
                .background(color!("#F0F0F0"))
                .content(
                    Canvas::el()
                        .width(116.0)
                        .height(22.0)
                        .child(chevron.canvas_left(0.0).canvas_top(3.0))
                        .child(
                            TextBlock::el()
                                .text(label)
                                .font_size(12.0)
                                .canvas_left(22.0)
                                .canvas_top(3.0),
                        ),
                )
                .on_click({
                    let shell = Rc::clone(shell);
                    move |_| shell.toggle_options()
                }),
        )
        .child(push("Connect", 257.0, 0.0, 78.0).is_default(true).on_click({
            let shell = Rc::clone(shell);
            move |_| shell.connect()
        }))
        .child(push("Help", 343.0, 0.0, 78.0).on_click({
            let shell = Rc::clone(shell);
            move |_| dialogs::help(&shell)
        }))
}

fn general_page(shell: &Rc<Shell>) -> El<Canvas> {
    let form = &shell.form;
    let saved = form.saved_account;
    let always = form.always_prompt;
    let allow_saving = form.allow_saving;
    let user_name = form.user_name;
    let has_saved = shell.scope.memo(move || saved.with(Option::is_some));
    let using_saved = shell.scope.memo(move || saved.with(Option::is_some) && !always.get());
    let saved_name = shell.scope.memo(move || saved.get().unwrap_or_default());
    let saving_blocked = shell.public.then_some("Public mode does not save credentials.");
    Canvas::el()
        .width(WIDTH)
        .height(EXPANDED_HEIGHT)
        .child(frame("Logon settings", 13.0, 107.0, 400.0, 170.0))
        .child(art::remote_monitor(30.0).canvas_left(29.0).canvas_top(121.0))
        .child(text("Enter the name or address of the remote computer.", 78.0, 119.0))
        .child(text("Computer:", 78.0, 146.0))
        .child(address_box(shell, 154.0, 142.0, 232.0))
        .child(text("User name:", 78.0, 178.0))
        .child(
            Show::when_else(
                using_saved,
                // The saved credentials name the account, so it cannot be changed here.
                move || user_box().text(saved_name).enabled(false),
                move || user_box().text(user_name.two_way()),
            )
            .canvas_left(154.0)
            .canvas_top(175.0),
        )
        .child(credentials_notice(shell, 320.0).canvas_left(78.0).canvas_top(204.0))
        .child(
            Show::when_else(
                has_saved,
                move || {
                    CheckBox::el()
                        .content("Always ask for credentials")
                        .checked(always.two_way())
                },
                move || {
                    let check = CheckBox::el()
                        .content("Allow me to save credentials")
                        .checked(allow_saving.two_way());
                    match saving_blocked {
                        Some(reason) => check.enabled(false).tool_tip_tip(reason),
                        None => check,
                    }
                },
            )
            .canvas_left(78.0)
            .canvas_top(246.0),
        )
        .child(frame("Connection settings", 13.0, 290.0, 400.0, 77.0))
        .child(art::folder(28.0).canvas_left(29.0).canvas_top(303.0))
        .child(wrapped(
            "Save these settings to an RDP file, or open a saved one.",
            78.0,
            301.0,
            320.0,
        ))
        .child(push("Save", 79.0, 335.0, 103.0).on_click({
            let shell = Rc::clone(shell);
            move |_| files::save(&shell)
        }))
        .child(push("Save As...", 190.0, 335.0, 102.0).on_click({
            let shell = Rc::clone(shell);
            move |_| files::save_as(&shell)
        }))
        .child(push("Open...", 300.0, 335.0, 102.0).on_click({
            let shell = Rc::clone(shell);
            move |_| files::open(&shell)
        }))
}

fn display_page(shell: &Rc<Shell>) -> El<Canvas> {
    let form = &shell.form;
    let sizes = form.sizes;
    let position = form.size_position;
    let maximum = shell
        .scope
        .memo(move || f64::from(u32::try_from(sizes.with(Vec::len)).unwrap_or(u32::MAX)));
    let label = {
        let shell = Rc::clone(shell);
        shell.scope.memo({
            let shell = Rc::clone(&shell);
            move || shell.form.size_label()
        })
    };
    Canvas::el()
        .width(WIDTH)
        .height(EXPANDED_HEIGHT)
        .child(frame("Display configuration", 13.0, 107.0, 400.0, 127.0))
        .child(art::remote_monitor(30.0).canvas_left(29.0).canvas_top(121.0))
        .child(wrapped(
            "Pick the size of the remote desktop. Move the slider to the far right to use the whole screen.",
            78.0,
            119.0,
            320.0,
        ))
        .child(text("Small", 78.0, 154.0))
        .child(
            Slider::el()
                .minimum(0.0)
                .maximum(maximum)
                .value(position.two_way())
                .tick_frequency(1.0)
                .tick_placement(TickPlacement::BottomRight)
                .is_snap_to_tick_enabled(true)
                .width(124.0)
                .canvas_left(124.0)
                .canvas_top(136.0),
        )
        .child(text("Large", 259.0, 154.0))
        .child(
            TextBlock::el()
                .text(label)
                .font_size(12.0)
                .width(140.0)
                .text_alignment(TextAlignment::Center)
                .canvas_left(112.0)
                .canvas_top(186.0),
        )
        .child(check(
            "Use all my monitors for the remote session",
            form.use_multimon,
            78.0,
            199.0,
        ))
        .child(frame("Colors", 13.0, 249.0, 400.0, 69.0))
        .child(art::gauge(30.0).canvas_left(29.0).canvas_top(262.0))
        .child(text("Pick the color depth of the remote session.", 78.0, 259.0))
        .child(dropdown(&COLOR_LABELS, form.color_index, 78.0, 280.0, 181.0))
        .child(check(
            "Display the connection bar when I use the full screen",
            form.show_connection_bar,
            14.0,
            317.0,
        ))
}

fn resources_page(shell: &Rc<Shell>) -> El<Canvas> {
    let form = &shell.form;
    Canvas::el()
        .width(WIDTH)
        .height(EXPANDED_HEIGHT)
        .child(frame("Remote audio", 13.0, 107.0, 400.0, 63.0))
        .child(art::speaker(30.0).canvas_left(29.0).canvas_top(118.0))
        .child(text("Choose how sound is played and recorded.", 85.0, 118.0))
        .child(push("Settings...", 86.0, 139.0, 102.0).on_click({
            let shell = Rc::clone(shell);
            move |_| dialogs::audio_settings(&shell)
        }))
        .child(frame("Keyboard", 13.0, 181.0, 400.0, 75.0))
        .child(art::keyboard(30.0).canvas_left(29.0).canvas_top(205.0))
        .child(text("Apply Windows key combinations:", 85.0, 187.0))
        .child(dropdown(&KEYBOARD_LABELS, form.keyboard_index, 85.0, 207.0, 262.0))
        .child(text("Example: ALT+TAB", 85.0, 234.0))
        .child(frame("Local devices and resources", 13.0, 269.0, 400.0, 104.0))
        .child(art::devices(30.0).canvas_left(29.0).canvas_top(285.0))
        .child(wrapped(
            "Choose the devices to share with the remote session.",
            85.0,
            279.0,
            320.0,
        ))
        .child(check("Printers", form.redirect_printers, 85.0, 304.0))
        .child(check("Clipboard", form.redirect_clipboard, 234.0, 304.0))
        .child(push("More...", 86.0, 342.0, 102.0).on_click({
            let shell = Rc::clone(shell);
            move |_| dialogs::more_devices(&shell)
        }))
}

fn experience_page(shell: &Rc<Shell>) -> El<Canvas> {
    let form = &shell.form;
    let connection = form.connection_index;
    let manual = shell.scope.memo(move || connection.get() != 6);
    let speed = dropdown(&CONNECTION_LABELS, connection, 78.0, 138.0, 288.0).on_selection_changed({
        let shell = Rc::clone(shell);
        move |_| shell.form.apply_connection_preset()
    });
    let manual_options = {
        let shell = Rc::clone(shell);
        move || {
            let form = &shell.form;
            Canvas::el()
                .width(WIDTH)
                .height(EXPANDED_HEIGHT)
                .child(text("Allow the following:", 78.0, 169.0))
                .child(check("Desktop background", form.wallpaper, 78.0, 180.0))
                .child(check("Font smoothing", form.font_smoothing, 78.0, 201.0))
                .child(check("Desktop composition", form.composition, 78.0, 221.0))
                .child(check(
                    "Show window contents while dragging",
                    form.full_window_drag,
                    78.0,
                    242.0,
                ))
                .child(check("Menu and window animation", form.menu_animations, 78.0, 263.0))
                .child(check("Visual styles", form.themes, 78.0, 284.0))
        }
    };
    let detect_note = || {
        Canvas::el().width(WIDTH).height(EXPANDED_HEIGHT).child(wrapped(
            "The quality of the connection is measured while you are connected, and the visual features follow it.",
            78.0,
            169.0,
            320.0,
        ))
    };
    Canvas::el()
        .width(WIDTH)
        .height(EXPANDED_HEIGHT)
        .child(frame("Performance", 13.0, 107.0, 400.0, 215.0))
        .child(art::gauge(30.0).canvas_left(29.0).canvas_top(128.0))
        .child(text("Pick the speed of your connection.", 78.0, 119.0))
        .child(speed)
        .child(
            Show::when_else(manual, manual_options, detect_note)
                .canvas_left(0.0)
                .canvas_top(0.0)
                .width(WIDTH)
                .height(EXPANDED_HEIGHT),
        )
        .child(persistent_cache(form))
        .child(check(
            "Reconnect if the connection is dropped",
            form.auto_reconnect,
            14.0,
            351.0,
        ))
}

fn advanced_page(shell: &Rc<Shell>) -> El<Canvas> {
    let form = &shell.form;
    Canvas::el()
        .width(WIDTH)
        .height(EXPANDED_HEIGHT)
        .child(frame("Server authentication", 13.0, 107.0, 400.0, 114.0))
        .child(art::shield(30.0).canvas_left(29.0).canvas_top(122.0))
        .child(wrapped(
            "Authentication confirms that you are connecting to the computer you meant to reach. \
             Your system's security policy decides how strict it is.",
            78.0,
            118.0,
            320.0,
        ))
        .child(text("If server authentication fails:", 78.0, 168.0))
        .child(dropdown(
            &AUTHENTICATION_LABELS,
            form.authentication_index,
            78.0,
            188.0,
            319.0,
        ))
        .child(frame("Connect from anywhere", 13.0, 232.0, 400.0, 78.0))
        .child(art::network(30.0).canvas_left(29.0).canvas_top(244.0))
        .child(wrapped(
            "Reach computers behind a firewall through a Remote Desktop Gateway.",
            78.0,
            242.0,
            320.0,
        ))
        .child(push("Settings...", 79.0, 279.0, 103.0).on_click({
            let shell = Rc::clone(shell);
            move |_| dialogs::gateway_settings(&shell)
        }))
        .child(frame("User authentication", 13.0, 323.0, 400.0, 59.0))
        .child(art::shield(30.0).canvas_left(29.0).canvas_top(335.0))
        .child(unsupported_check(
            "Use a web account to sign in to the remote computer",
            78.0,
            324.0,
        ))
}

pub(crate) fn text(content: &str, x: f64, y: f64) -> El<TextBlock> {
    TextBlock::el()
        .text(String::from(content))
        .font_size(12.0)
        .canvas_left(x)
        .canvas_top(y)
}

pub(crate) fn wrapped(content: &str, x: f64, y: f64, width: f64) -> El<TextBlock> {
    text(content, x, y).width(width).text_wrapping(TextWrapping::Wrap)
}

fn user_box() -> El<TextBox> {
    TextBox::el()
        .width(232.0)
        .height(22.0)
        .min_height(22.0)
        .padding((5.0, 2.0, 5.0, 2.0))
        .vertical_content_alignment(VerticalAlignment::Center)
}

pub(crate) fn check(content: &str, value: Signal<bool>, x: f64, y: f64) -> El<CheckBox> {
    CheckBox::el()
        .content(String::from(content))
        .checked(value.two_way())
        .canvas_left(x)
        .canvas_top(y)
}

/// The bitmap cache box, which public mode turns off and locks.
fn persistent_cache(form: &Form) -> El<CheckBox> {
    let cache = check("Persistent bitmap caching", form.persistent_cache, 14.0, 330.0);
    if form.public {
        cache.enabled(false).tool_tip_tip(PUBLIC_TIP)
    } else {
        cache
    }
}

pub(crate) fn unsupported_check(content: &str, x: f64, y: f64) -> El<CheckBox> {
    CheckBox::el()
        .content(String::from(content))
        .enabled(false)
        .tool_tip_tip(UNSUPPORTED_TIP)
        .canvas_left(x)
        .canvas_top(y)
}

pub(crate) fn push(content: &str, x: f64, y: f64, width: f64) -> El<Button> {
    Button::el()
        .content(String::from(content))
        .horizontal_content_alignment(HorizontalAlignment::Center)
        .vertical_content_alignment(VerticalAlignment::Center)
        .width(width)
        .height(21.0)
        .canvas_left(x)
        .canvas_top(y)
}

pub(crate) fn dropdown(labels: &[&str], selected: Signal<i32>, x: f64, y: f64, width: f64) -> El<ComboBox> {
    let mut combo = ComboBox::el()
        .width(width)
        .height(22.0)
        .min_height(22.0)
        .canvas_left(x)
        .canvas_top(y);
    for label in labels {
        combo = combo.item(ComboBoxItem::el().content(String::from(*label)));
    }
    // The selection can only land on an item that already exists.
    combo.selected_index(selected.two_way())
}

/// A group box: a thin outline with its title over the top-left corner.
pub(crate) fn frame(title: &str, x: f64, y: f64, width: f64, height: f64) -> El<Canvas> {
    Canvas::el()
        .canvas_left(x)
        .canvas_top(y)
        .width(width)
        .height(height)
        .child(
            Border::el()
                .width(width)
                .height(height)
                .border_brush(color!("#DCDCDC"))
                .border_thickness(1.0),
        )
        .child(
            TextBlock::el()
                .text(String::from(title))
                .font_size(12.0)
                .background(color!("#F9F9F9"))
                .canvas_left(8.0)
                .canvas_top(-8.0),
        )
}
