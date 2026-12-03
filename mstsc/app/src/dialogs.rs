//! Message boxes and the small modal windows opened from the connection dialog.

use std::rc::Rc;

use rustolonia::{Canvas, ComboBox, ComboBoxItem, El, NodeRef, Signal, TextBox, Window, WindowStartupLocation};
use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO, MESSAGEBOX_STYLE, MessageBoxW,
};
use windows_core::HSTRING;

use crate::dialog::{check, dropdown, frame, push, text, unsupported_check, wrapped};
use crate::profile::AudioPlayback;
use crate::ui::{Shell, TITLE};

fn show(shell: &Shell, content: &str, style: MESSAGEBOX_STYLE) -> bool {
    let owner = shell.window_handle().unwrap_or_default();
    let content = HSTRING::from(content);
    let title = HSTRING::from(TITLE);
    // SAFETY: both strings outlive the call, and `owner` is a live window or null.
    let answer = unsafe { MessageBoxW(Some(owner), &content, &title, style) };
    answer == IDYES
}

/// Tells the user about a failure or a fact they need to act on.
pub(crate) fn message(shell: &Shell, content: &str) {
    show(shell, content, MB_OK | MB_ICONERROR);
}

/// Gives the user a piece of information.
pub(crate) fn inform(shell: &Shell, content: &str) {
    show(shell, content, MB_OK | MB_ICONINFORMATION);
}

/// Asks a yes or no question.
pub(crate) fn confirm(shell: &Shell, content: &str) -> bool {
    show(shell, content, MB_YESNO | MB_ICONQUESTION)
}

/// Opens a window over the application window and waits for its OK button.
fn modal(shell: &Rc<Shell>, title: &str, width: f64, height: f64, body: El<Canvas>) {
    let Some(owner) = shell.window.get() else {
        return;
    };
    let node: NodeRef<Window> = shell.scope.node_ref();
    let close = {
        let shell = Rc::clone(shell);
        move |()| {
            if let Some(Err(error)) = node.get().map(|window| window.close_with_object("ok")) {
                message(&shell, &format!("The window could not be closed: {error}"));
            }
        }
    };
    let content = body.child(
        push("OK", width - 90.0, height - 66.0, 78.0)
            .default(true)
            .on_click(close),
    );
    let built = Window::el()
        .node_ref(node)
        .title(String::from(title))
        .width(width)
        .height(height - 32.0)
        .can_resize(false)
        .can_minimize(false)
        .can_maximize(false)
        .show_in_taskbar(false)
        .window_startup_location(WindowStartupLocation::CenterOwner)
        .rsx_child(content)
        .build(&shell.scope);
    let dialog = match built {
        Ok(dialog) => dialog,
        Err(error) => {
            message(shell, &format!("The window could not be created: {error}"));
            return;
        }
    };
    let task = Rc::clone(shell);
    let started = shell.scope.spawn_local(async move {
        if let Err(error) = task.scope.show_modal_on(&owner, &dialog).await {
            message(&task, &format!("The window could not be shown: {error}"));
        }
    });
    if let Err(error) = started {
        message(shell, &format!("The window could not be shown: {error}"));
    }
}

fn panel(width: f64, height: f64) -> El<Canvas> {
    Canvas::el().width(width).height(height)
}

pub(crate) fn about(shell: &Rc<Shell>) {
    let body = panel(360.0, 150.0)
        .child(text(TITLE, 16.0, 16.0))
        .child(text(&format!("Version {}", env!("CARGO_PKG_VERSION")), 16.0, 38.0))
        .child(wrapped(
            "A Windows-only connection client. The remote session is drawn by the IronRDP ActiveX control hosted \
             inside this window.",
            16.0,
            66.0,
            328.0,
        ));
    modal(shell, "About", 360.0, 180.0, body);
}

pub(crate) fn help(shell: &Rc<Shell>) {
    let body = panel(400.0, 220.0)
        .child(wrapped(
            "Type the name or address of a computer and choose Connect. You are asked for an account and a \
             password when the connection starts.",
            16.0,
            14.0,
            368.0,
        ))
        .child(wrapped(
            "Show Options reveals the settings. Save and Save As write them to an .rdp file, and Open reads one \
             back.",
            16.0,
            62.0,
            368.0,
        ))
        .child(wrapped(
            "Settings the remote desktop control cannot honour are shown dimmed, and a file that asks for one \
             is reported when it is opened.",
            16.0,
            110.0,
            368.0,
        ))
        .child(wrapped(
            "Keys: F1 help, Ctrl+Tab and Ctrl+Shift+Tab switch tabs.",
            16.0,
            158.0,
            368.0,
        ));
    modal(shell, "Help", 400.0, 250.0, body);
}

pub(crate) fn audio_settings(shell: &Rc<Shell>) {
    const ORDER: [AudioPlayback; 3] = [AudioPlayback::Local, AudioPlayback::Off, AudioPlayback::Remote];
    let form = &shell.form;
    let playback = form.audio_playback;
    let selected: Signal<i32> = shell.scope.signal(
        ORDER
            .iter()
            .position(|&mode| mode == playback.get_untracked())
            .map_or(0, |position| i32::try_from(position).unwrap_or_default()),
    );
    let mut combo: El<ComboBox> = dropdown(&["Play on this computer", "Do not play"], selected, 16.0, 34.0, 328.0);
    combo = combo
        .item(ComboBoxItem::el().content("Play on the remote computer").enabled(false))
        .on_selection_changed(move |_| {
            let index = usize::try_from(selected.get_untracked()).unwrap_or_default();
            if let Some(&mode) = ORDER.get(index) {
                playback.set(mode);
            }
        });
    let body = panel(360.0, 190.0)
        .child(frame("Remote audio playback", 8.0, 14.0, 344.0, 62.0))
        .child(combo)
        .child(frame("Remote audio recording", 8.0, 90.0, 344.0, 48.0))
        .child(check("Record from this computer", form.audio_capture, 16.0, 106.0));
    modal(shell, "Remote Audio", 360.0, 220.0, body);
}

pub(crate) fn more_devices(shell: &Rc<Shell>) {
    let form = &shell.form;
    let body = panel(360.0, 190.0)
        .child(text("Share these with the remote session:", 16.0, 12.0))
        .child(check("Smart cards", form.redirect_smart_cards, 24.0, 38.0))
        .child(check("Ports", form.redirect_ports, 24.0, 62.0))
        .child(check("Drives", form.redirect_drives, 24.0, 86.0))
        .child(unsupported_check("Video capture devices", 24.0, 110.0))
        .child(unsupported_check("Other plug and play devices", 24.0, 134.0));
    modal(shell, "Local Devices and Resources", 360.0, 220.0, body);
}

pub(crate) fn gateway_settings(shell: &Rc<Shell>) {
    let form = &shell.form;
    let enabled = form.gateway_usage;
    let host = TextBox::el()
        .text(form.gateway_host.two_way())
        .width(328.0)
        .canvas_left(16.0)
        .canvas_top(62.0)
        .enabled(enabled);
    let body = panel(360.0, 150.0)
        .child(check("Use a gateway server", enabled, 16.0, 14.0))
        .child(text("Server name:", 16.0, 42.0))
        .child(host)
        .child(unsupported_check(
            "Use the gateway account for the remote computer",
            16.0,
            94.0,
        ));
    modal(shell, "Gateway Settings", 360.0, 180.0, body);
}
