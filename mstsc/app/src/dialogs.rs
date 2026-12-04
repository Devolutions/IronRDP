//! Message boxes and the small modal windows opened from the connection dialog.

use std::rc::Rc;

use rustolonia::{
    AppScope, Canvas, ComboBox, ComboBoxItem, El, KeyModifiers, NavigationMethod, NodeRef, Signal, TextBox, Window,
    WindowStartupLocation,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Controls::{
    TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TD_WARNING_ICON, TDCBF_CANCEL_BUTTON, TDCBF_OK_BUTTON,
    TDF_POSITION_RELATIVE_TO_WINDOW, TaskDialogIndirect,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IDOK, IDYES, MB_ICONERROR, MB_ICONQUESTION, MB_OK, MB_YESNO, MESSAGEBOX_STYLE, MessageBoxW,
};
use windows_core::{BOOL, HSTRING, PCWSTR};

use crate::dialog::{check, dropdown, frame, push, text, unsupported_check, wrapped};
use crate::profile::{AudioPlayback, is_valid_server_name};
use crate::ui::{Mode, Shell, TITLE};
use crate::win;

fn show(shell: &Shell, content: &str, style: MESSAGEBOX_STYLE) -> bool {
    show_over(shell.window_handle().unwrap_or_default(), content, style)
}

fn show_over(owner: HWND, content: &str, style: MESSAGEBOX_STYLE) -> bool {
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

pub(crate) fn connection_info(shell: &Rc<Shell>, details: String) {
    let network = shell.network;
    let mode = shell.mode;
    let content = shell.scope.memo(move || {
        if mode.get() != Mode::Session {
            return String::from("This session has ended.");
        }
        let measurements = network.get().map_or_else(
            || String::from("Network measurements have not been reported."),
            |status| status.description(),
        );
        format!("{details}\n\nLast reported network status:\n{measurements}")
    });
    let body = panel(440.0, 260.0).child(wrapped("", 16.0, 16.0, 408.0).text(content));
    modal(shell, "Connection information", 440.0, 300.0, body, None);
}

/// Asks a yes or no question.
pub(crate) fn confirm(shell: &Shell, content: &str) -> bool {
    show(shell, content, MB_YESNO | MB_ICONQUESTION)
}

/// What the user chose when asked to end the session.
pub(crate) struct EndChoice {
    pub(crate) end: bool,
    pub(crate) stop_asking: bool,
}

/// Asks whether to end the session with `address`, with a box that turns the question off.
///
/// Where the task dialog cannot be shown, a plain yes or no question is asked, which has no such box.
pub(crate) fn confirm_end_session(shell: &Shell, address: &str) -> EndChoice {
    let title = HSTRING::from(TITLE);
    let instruction = HSTRING::from("End this remote session?");
    let content = HSTRING::from(format!(
        "Closing the window disconnects you from {address}. Programs that are running there stay open."
    ));
    let verification = HSTRING::from("Don't ask me again");
    let config = TASKDIALOGCONFIG {
        cbSize: u32::try_from(size_of::<TASKDIALOGCONFIG>()).unwrap_or_default(),
        hwndParent: shell.window_handle().unwrap_or_default(),
        dwFlags: TDF_POSITION_RELATIVE_TO_WINDOW,
        dwCommonButtons: TDCBF_OK_BUTTON | TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: TD_WARNING_ICON,
        },
        pszMainInstruction: PCWSTR(instruction.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        nDefaultButton: IDOK.0,
        pszVerificationText: PCWSTR(verification.as_ptr()),
        ..TASKDIALOGCONFIG::default()
    };
    let mut button = 0;
    let mut checked = BOOL::default();
    // SAFETY: the configuration and every string it points to outlive the call, and both outputs are live locals.
    let shown = unsafe { TaskDialogIndirect(&config, Some(&mut button), None, Some(&mut checked)) };
    match shown {
        Ok(()) => EndChoice {
            end: button == IDOK.0,
            stop_asking: checked.as_bool(),
        },
        Err(_) => EndChoice {
            end: confirm(shell, &format!("End the session with {address}?")),
            stop_asking: false,
        },
    }
}

/// Decides whether a dialog's edited copy may be kept.
/// It runs when OK is chosen and returns `false` to keep the dialog open.
type Commit = Box<dyn Fn(&ModalHandle) -> bool>;

/// What a dialog's commit needs to talk to the user without leaving its window.
pub(crate) struct ModalHandle {
    window: NodeRef<Window>,
    scope: AppScope,
}

impl ModalHandle {
    /// Shows a failure above the dialog rather than above the window behind it.
    fn message(&self, content: &str) {
        let owner = self
            .window
            .get()
            .and_then(|window| self.scope.platform_handle(&window).ok())
            .and_then(win::hwnd_from)
            .unwrap_or_default();
        show_over(owner, content, MB_OK | MB_ICONERROR);
    }
}

/// Opens a window over the application window.
/// With a `commit`, the window offers OK and Cancel and changes nothing until OK is chosen and the commit accepts.
/// Without one, it only offers OK.
fn modal(shell: &Rc<Shell>, title: &str, width: f64, height: f64, body: El<Canvas>, commit: Option<Commit>) {
    let Some(owner) = shell.window.get() else {
        return;
    };
    let node: NodeRef<Window> = shell.scope.node_ref();
    let handle = ModalHandle {
        window: node,
        scope: shell.scope.clone(),
    };
    let close = {
        let shell = Rc::clone(shell);
        move |result: &'static str| {
            if let Some(Err(error)) = node.get().map(|window| window.close_with_object(result)) {
                message(&shell, &format!("The window could not be closed: {error}"));
            }
        }
    };
    let has_commit = commit.is_some();
    let ok = {
        let close = close.clone();
        move |()| {
            if commit.as_ref().is_none_or(|commit| commit(&handle)) {
                close("ok");
            }
        }
    };
    let mut content = body;
    if has_commit {
        content = content.child(
            push("Cancel", width - 90.0, height - 66.0, 78.0)
                .cancel(true)
                .on_click(move |_| close("cancel")),
        );
    }
    content = content.child(
        push(
            "OK",
            if has_commit { width - 174.0 } else { width - 90.0 },
            height - 66.0,
            78.0,
        )
        .default(true)
        .on_click(ok),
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
    // The icon goes on before the window is shown, because showing the window clears it.
    let icon = shell
        .scope
        .platform_handle(&dialog)
        .map_err(|error| error.to_string())
        .and_then(|handle| win::hwnd_from(handle).ok_or_else(|| "the window has no handle".to_owned()))
        .and_then(|window| win::keep_icon(window).map_err(|error| error.message()));
    if let Err(error) = icon {
        message(shell, &format!("The window's icon could not be set: {error}"));
    }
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
    let body = panel(360.0, 170.0)
        .child(text(TITLE, 16.0, 16.0))
        .child(text(&format!("Version {}", env!("CARGO_PKG_VERSION")), 16.0, 38.0))
        .child(wrapped(
            &format!(
                "A Windows-only connection client. The remote session is drawn by an ActiveX control hosted inside \
                 this window. Next connection: {}.",
                shell.engine.get().label()
            ),
            16.0,
            66.0,
            328.0,
        ));
    modal(shell, "About", 360.0, 200.0, body, None);
}

pub(crate) fn help(shell: &Rc<Shell>) {
    let body = panel(400.0, 240.0)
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
            "Keys: F1 help, Ctrl+Tab and Ctrl+Shift+Tab switch tabs. The system menu chooses the IronRDP control or \
             the Windows mstscax.dll for the next connection.",
            16.0,
            158.0,
            368.0,
        ));
    modal(shell, "Help", 400.0, 270.0, body, None);
}

pub(crate) fn audio_settings(shell: &Rc<Shell>) {
    const ORDER: [AudioPlayback; 3] = [AudioPlayback::Local, AudioPlayback::Off, AudioPlayback::Remote];
    let form = &shell.form;
    let playback = form.audio_playback;
    let capture = form.audio_capture;
    let selected: Signal<i32> = shell.scope.signal(
        ORDER
            .iter()
            .position(|&mode| mode == playback.get_untracked())
            .map_or(0, |position| i32::try_from(position).unwrap_or_default()),
    );
    let recording = shell.scope.signal(capture.get_untracked());
    let combo: El<ComboBox> = dropdown(&["Play on this computer", "Do not play"], selected, 16.0, 34.0, 328.0)
        .item(ComboBoxItem::el().content("Play on the remote computer").enabled(false));
    let body = panel(360.0, 190.0)
        .child(frame("Remote audio playback", 8.0, 14.0, 344.0, 62.0))
        .child(combo)
        .child(frame("Remote audio recording", 8.0, 90.0, 344.0, 48.0))
        .child(check("Record from this computer", recording, 16.0, 106.0));
    let commit: Commit = Box::new(move |_| {
        let index = usize::try_from(selected.get_untracked()).unwrap_or_default();
        if let Some(&mode) = ORDER.get(index) {
            playback.set(mode);
        }
        capture.set(recording.get_untracked());
        true
    });
    modal(shell, "Remote Audio", 360.0, 220.0, body, Some(commit));
}

pub(crate) fn more_devices(shell: &Rc<Shell>) {
    let form = &shell.form;
    let targets = [form.redirect_smart_cards, form.redirect_ports, form.redirect_drives];
    let drafts = targets.map(|target| shell.scope.signal(target.get_untracked()));
    let [smart_cards, ports, drives] = drafts;
    let body = panel(360.0, 218.0)
        .child(text("Share these with the remote session:", 16.0, 12.0))
        .child(check("Smart cards", smart_cards, 24.0, 38.0))
        .child(check("Ports", ports, 24.0, 62.0))
        .child(check("Drives", drives, 24.0, 86.0))
        .child(unsupported_check("Video capture devices", 24.0, 110.0))
        .child(unsupported_check("Other plug and play devices", 24.0, 134.0));
    let commit: Commit = Box::new(move |_| {
        for (target, draft) in targets.into_iter().zip(drafts) {
            target.set(draft.get_untracked());
        }
        true
    });
    modal(shell, "Local Devices and Resources", 360.0, 250.0, body, Some(commit));
}

pub(crate) fn gateway_settings(shell: &Rc<Shell>) {
    let form = &shell.form;
    let (usage, address) = (form.gateway_usage, form.gateway_host);
    let enabled = shell.scope.signal(usage.get_untracked());
    let host = shell.scope.signal(address.get_untracked());
    let field: NodeRef<TextBox> = shell.scope.node_ref();
    let server = TextBox::el()
        .node_ref(field)
        .text(host.two_way())
        .width(328.0)
        .canvas_left(16.0)
        .canvas_top(62.0)
        .enabled(enabled);
    let body = panel(360.0, 170.0)
        .child(check("Use a gateway server", enabled, 16.0, 14.0))
        .child(text("Server name:", 16.0, 42.0))
        .child(server)
        .child(unsupported_check(
            "Use the gateway account for the remote computer",
            16.0,
            94.0,
        ));
    let commit: Commit = Box::new(move |handle| {
        let name = host.get_untracked().trim().to_owned();
        if enabled.get_untracked() && !is_valid_server_name(&name) {
            handle.message("Type the name or address of the gateway server.");
            host.set(name);
            let focused = field.get().map(|field| {
                field.focus_with_navigation_method_and_key_modifiers(NavigationMethod::Unspecified, KeyModifiers::NONE)
            });
            if let Some(Err(error)) = focused {
                handle.message(&format!("The server name box could not take the focus: {error}"));
            }
            return false;
        }
        usage.set(enabled.get_untracked());
        address.set(name);
        true
    });
    modal(shell, "Gateway Settings", 360.0, 200.0, body, Some(commit));
}
