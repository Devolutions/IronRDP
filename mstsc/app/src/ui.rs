//! The Rustolonia shell: a connection form, and a session view whose toolbar sits above the control's window.

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use std::rc::{Rc, Weak};

use rustolonia::{
    AppScope, Border, Button, CheckBox, Dock, DockPanel, HorizontalAlignment, NodeRef, Orientation, Signal, StackPanel,
    TextBlock, TextBox, TextWrapping, UiSender, VerticalAlignment, Window, color, rsx,
};
use windows::Win32::Foundation::{E_HANDLE, E_INVALIDARG, HWND, RECT};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

use crate::activex::{Control, Settings};
use crate::events::Event;

const TOOLBAR_HEIGHT_DIP: u32 = 52;
const MIN_DESKTOP_SIZE: i32 = 200;

struct Session {
    control: Control,
    generation: u64,
    server: String,
    /// Errors the control reported before the session ended, kept to qualify the final disconnect message.
    errors: Vec<String>,
}

/// What an event changes in the window, decided while the session is borrowed and applied after it is released.
enum Update {
    Status(String),
    Ended(String, Session),
}

struct Shell {
    scope: AppScope,
    window: NodeRef<Window>,
    server: Signal<String>,
    user_name: Signal<String>,
    domain: Signal<String>,
    password: Signal<String>,
    play_audio: Signal<bool>,
    status: Signal<String>,
    notice: Signal<String>,
    in_session: Signal<bool>,
    session: RefCell<Option<Session>>,
    generation: Cell<u64>,
    events: UiSender<(u64, Event)>,
}

thread_local! {
    /// The shell of the running window, kept so `run` can release its control before returning.
    static SHELL: RefCell<Option<Rc<Shell>>> = const { RefCell::new(None) };
}

pub(crate) fn run() -> rustolonia::Result<()> {
    let result = rustolonia::App::load_from_env()?.run(|scope| {
        let shell = Rc::new_cyclic(|weak: &Weak<Shell>| {
            let weak = Weak::clone(weak);
            Shell {
                scope: scope.clone(),
                window: scope.node_ref::<Window>(),
                server: scope.signal(String::new()),
                user_name: scope.signal(String::new()),
                domain: scope.signal(String::new()),
                password: scope.signal(String::new()),
                play_audio: scope.signal(true),
                status: scope.signal(String::new()),
                notice: scope.signal(String::new()),
                in_session: scope.signal(false),
                session: RefCell::new(None),
                generation: Cell::new(0),
                events: scope.channel(move |(generation, event): (u64, Event)| {
                    if let Some(shell) = weak.upgrade() {
                        shell.on_event(generation, event);
                    }
                }),
            }
        });
        let has_notice = {
            let notice = shell.notice;
            scope.memo(move || !notice.get().is_empty())
        };

        let connect = Rc::clone(&shell);
        let disconnect = Rc::clone(&shell);
        let resize = Rc::clone(&shell);
        let closing = Rc::clone(&shell);
        let (server, user_name, domain, password) = (shell.server, shell.user_name, shell.domain, shell.password);
        let play_audio = shell.play_audio;
        let (status, notice, in_session) = (shell.status, shell.notice, shell.in_session);

        let window = rsx! {
            Window {
                ref: shell.window,
                title: "IronRDP Remote Desktop Connection",
                width: 1024.0,
                height: 768.0,
                min_width: 640.0,
                min_height: 480.0,
                on_size_changed: move |_| resize.on_resized(),
                on_closing: move |_| closing.teardown(),
                show in_session {
                    DockPanel {
                        Border {
                            dock_panel_dock: Dock::Top,
                            height: f64::from(TOOLBAR_HEIGHT_DIP),
                            padding: 8.0,
                            StackPanel {
                                orientation: Orientation::Horizontal,
                                spacing: 12.0,
                                Button {
                                    on_click: { let shell = Rc::clone(&disconnect); move |_| shell.user_disconnect() },
                                    "Disconnect"
                                }
                                TextBlock {
                                    vertical_alignment: VerticalAlignment::Center,
                                    text: status,
                                }
                            }
                        }
                        Border { background: color!("#000000") }
                    }
                } else {
                    StackPanel {
                        orientation: Orientation::Vertical,
                        horizontal_alignment: HorizontalAlignment::Center,
                        vertical_alignment: VerticalAlignment::Center,
                        width: 420.0,
                        spacing: 8.0,
                        margin: 24.0,
                        TextBlock { font_size: 22.0, "Remote Desktop Connection" }
                        TextBlock { "Computer" }
                        TextBox { placeholder_text: "host or host:port", text: server.two_way() }
                        TextBlock { "User name" }
                        TextBox { text: user_name.two_way() }
                        TextBlock { "Domain (optional)" }
                        TextBox { text: domain.two_way() }
                        TextBlock { "Password" }
                        TextBox { password_char: u16::from(b'*'), text: password.two_way() }
                        CheckBox { content: "Play remote audio on this computer", checked: play_audio.two_way() }
                        Button {
                            on_click: { let shell = Rc::clone(&connect); move |_| shell.connect() },
                            "Connect"
                        }
                        show has_notice {
                            TextBlock {
                                text_wrapping: TextWrapping::Wrap,
                                foreground: color!("#b42318"),
                                text: notice,
                            }
                        } else {
                            TextBlock { "" }
                        }
                    }
                }
            }
        };
        scope.mount_view(window)?;
        SHELL.with_borrow_mut(|slot| *slot = Some(shell));
        Ok(())
    });
    // The control must be released before the caller uninitialises COM.
    if let Some(shell) = SHELL.with_borrow_mut(Option::take) {
        shell.teardown();
    }
    result
}

impl Shell {
    fn window_handle(&self) -> Option<HWND> {
        let window = self.window.get()?;
        let handle = self.scope.platform_handle(&window).ok()?;
        (handle != 0).then_some(HWND(core::ptr::with_exposed_provenance_mut::<c_void>(
            handle.cast_unsigned(),
        )))
    }

    fn connect(&self) {
        self.notice.set(String::new());
        let server = self.server.get_untracked().trim().to_owned();
        if server.is_empty() {
            self.notice
                .set("Enter the name or address of the computer to connect to.".to_owned());
            return;
        }
        let password = self.password.get_untracked();
        // Without a password the control neither connects nor reports anything, and this shell has no credential prompt.
        if password.is_empty() {
            self.notice
                .set("Enter the password; this client cannot prompt for credentials.".to_owned());
            return;
        }
        let Some(parent) = self.window_handle() else {
            self.notice.set("The application window is not ready yet.".to_owned());
            return;
        };

        let rect = match session_rect(parent) {
            Ok(rect) => rect,
            Err(error) => {
                self.notice
                    .set(format!("Could not measure the window: {}", error.message()));
                return;
            }
        };
        let settings = Settings {
            server: server.clone(),
            user_name: self.user_name.get_untracked(),
            domain: self.domain.get_untracked(),
            password,
            desktop_width: (rect.right - rect.left).max(MIN_DESKTOP_SIZE) & !3,
            desktop_height: (rect.bottom - rect.top).max(MIN_DESKTOP_SIZE) & !1,
            play_audio: self.play_audio.get_untracked(),
        };

        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        let sender = self.events.clone();
        let started = Control::new(parent, rect, move |event| {
            // The control calls this from inside its own methods, where an error cannot be reported or acted on.
            // A closed channel means the window is already shutting down.
            let _ = sender.send((generation, event));
        })
        .and_then(|control| {
            control.configure(&settings)?;
            control.activate()?;
            control.connect()?;
            Ok(control)
        });

        match started {
            Ok(control) => {
                self.password.set(String::new());
                self.status.set(format!("Connecting to {server}"));
                self.in_session.set(true);
                *self.session.borrow_mut() = Some(Session {
                    control,
                    generation,
                    server,
                    errors: Vec::new(),
                });
            }
            Err(error) => self
                .notice
                .set(format!("Could not start the connection: {}", error.message())),
        }
    }

    fn user_disconnect(&self) {
        let session = self.session.borrow_mut().take();
        let failure = session.and_then(|session| session.control.disconnect().err());
        self.in_session.set(false);
        self.status.set(String::new());
        if let Some(error) = failure {
            self.notice.set(format!(
                "The control reported an error while disconnecting: {}",
                error.message()
            ));
        }
    }

    fn teardown(&self) {
        let session = self.session.borrow_mut().take();
        drop(session);
    }

    fn on_resized(&self) {
        let session = self.session.borrow();
        let Some(session) = session.as_ref() else {
            return;
        };
        let resized = self
            .window_handle()
            .ok_or_else(|| windows_core::Error::from(E_HANDLE))
            .and_then(session_rect)
            .and_then(|rect| session.control.resize(rect));
        if let Err(error) = resized {
            self.status
                .set(format!("Could not resize the remote desktop view: {}", error.message()));
        }
    }

    fn on_event(&self, generation: u64, event: Event) {
        match self.apply_event(generation, event) {
            Some(Update::Status(text)) => self.status.set(text),
            Some(Update::Ended(notice, session)) => {
                // Closing the control runs outside the session borrow, because its window teardown can re-enter the shell.
                drop(session);
                self.in_session.set(false);
                self.status.set(String::new());
                self.notice.set(notice);
            }
            None => {}
        }
    }

    fn apply_event(&self, generation: u64, event: Event) -> Option<Update> {
        let mut slot = self.session.borrow_mut();
        let session = slot.as_mut().filter(|session| session.generation == generation)?;
        Some(match event {
            Event::Connecting => Update::Status(format!("Connecting to {}", session.server)),
            Event::Connected | Event::LoginComplete => Update::Status(format!("Connected to {}", session.server)),
            Event::CertificateWarningShown => Update::Status("Waiting for a certificate decision".to_owned()),
            Event::FatalError { code } => {
                session.errors.push(format!("fatal error {code}"));
                Update::Status(format!("Connection error (code {code})"))
            }
            Event::LogonError { code } => {
                session.errors.push(format!("logon error {code}"));
                Update::Status(format!("Logon error (code {code})"))
            }
            Event::DesktopSizeChanged { .. } => return None,
            Event::Disconnected { reason } => {
                let mut notice = session.control.describe_disconnect(reason);
                if !session.errors.is_empty() {
                    notice = format!("{notice} The control also reported: {}.", session.errors.join(", "));
                }
                let ended = slot.take()?;
                Update::Ended(notice, ended)
            }
        })
    }
}

/// The part of the window below the toolbar, in physical pixels.
fn session_rect(window: HWND) -> windows_core::Result<RECT> {
    let mut client = RECT::default();
    // SAFETY: `window` is the live top-level window and `client` is valid for writes.
    unsafe { GetClientRect(window, &mut client)? };
    // SAFETY: querying the DPI of a live window has no preconditions.
    let dpi = unsafe { GetDpiForWindow(window) };
    if dpi == 0 {
        return Err(E_INVALIDARG.into());
    }
    let toolbar = i32::try_from(TOOLBAR_HEIGHT_DIP * dpi / 96).unwrap_or(i32::MAX);
    Ok(RECT {
        left: client.left,
        top: client.top.saturating_add(toolbar).min(client.bottom),
        right: client.right,
        bottom: client.bottom,
    })
}
