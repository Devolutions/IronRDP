//! The Rustolonia shell: the connection dialog, the connecting panel, and the session window that hosts the control.

use core::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use rustolonia::{
    AppScope, Border, ComboBox, ControlKeyDownEventArgs, El, Key, KeyModifiers, NavigationMethod, NodeRef, Show,
    Signal, Style, ThemeVariant, UiSender, Window, WindowCloseReason, WindowClosingEventArgs, WindowState, color,
};
use windows::Win32::Foundation::{E_HANDLE, HWND, RECT};

use crate::activex::Control;
use crate::bar::{self, Bar, Step};
use crate::cli::{self, Start};
use crate::credentials::Credentials;
use crate::engine::Engine;
use crate::events::{Event, NetworkStatus};
use crate::form::Form;
use crate::profile::{self, Profile};
use crate::resize::{self, Follower, Layout};
use crate::saved::{self, Saved, SignIn};
use crate::win::{self, Command, MenuItem, Message};
use crate::{credentials, dialog, dialogs, files, session, store, tsc};

pub(crate) const TITLE: &str = "Remote Desktop Connection";

/// The preference that records whether ending a session asks first.
const CONFIRM_END: &str = "ConfirmEnd";

/// The preference that records which control hosts the session.
const ENGINE_PREFERENCE: &str = "Engine";

/// How often the connection bar checks the pointer, in milliseconds.
const BAR_POLL_MS: u32 = 50;

/// What the window shows: the connection dialog, a panel that waits for the server, or the remote desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Dialog,
    Connecting,
    Session,
}

struct Session {
    control: Control,
    generation: u64,
    address: String,
    /// The computer the saved credentials belong to: the address without its port.
    host: String,
    /// What to remember once the server accepts the sign-in, taken by the first sign-in; `None` in public mode.
    after_login: Option<AfterLogin>,
    /// Whether the session signs in with saved credentials rather than ones typed for it.
    used_saved: bool,
    /// Whether the server has accepted the sign-in.
    signed_in: bool,
    /// The desktop size requested from the server, in physical pixels.
    desktop: (i32, i32),
    /// The remote desktop's current size, in physical pixels, which smart sizing fits into the window.
    remote: (i32, i32),
    /// Whether the dialog asked for the whole screen.
    full_screen: bool,
    /// Whether the dialog asked for the connection bar in full screen mode.
    show_bar: bool,
    /// Whether the remote desktop is scaled to the window.
    smart_sizing: bool,
    /// Whether the session spans every monitor.
    multimon: bool,
    /// What the session last asked for while its desktop follows the window; `None` when the size stays fixed.
    follow: Option<Follower>,
    /// Settings the control refused, reported once the session is up.
    notes: Vec<String>,
    /// Errors the control reported before the session ended, kept to qualify the final disconnect message.
    errors: Vec<String>,
}

/// What a successful sign-in records, as `mstsc` does: the computer in the recent list, and the credentials if the user chose to save them.
struct AfterLogin {
    address: String,
    host: String,
    save: Option<Credentials>,
}

/// What an event changes in the window, decided while the session is borrowed and applied after it is released.
enum Outcome {
    Nothing,
    Status(String),
    /// The connection or sign-in progressed: the window shows the session if it is not shown yet, and what a completed sign-in records is written.
    Progressed {
        enter: bool,
        after: Option<AfterLogin>,
    },
    FullScreen(bool),
    Minimize,
    /// The control waits to be told whether it may close, so the shell asks as it does for its own close button.
    ConfirmClose,
    ConnectionBar,
    NetworkStatus(NetworkStatus),
    /// The remote desktop should take the window's size again.
    Resync,
    /// The control's placement in the window should be worked out again.
    Relayout,
    Reconnecting {
        attempt: i32,
        maximum: i32,
    },
    /// The control ended the session at the local user's request, so the application ends with it.
    Leave(Box<Session>),
    Ended(Option<String>, Box<Session>),
}

pub(crate) struct Shell {
    pub(crate) scope: AppScope,
    pub(crate) window: NodeRef<Window>,
    pub(crate) form: Form,
    /// The box that shows the computer name, while the dialog shows one.
    pub(crate) address_field: NodeRef<ComboBox>,
    pub(crate) recent: Signal<Vec<String>>,
    pub(crate) mode: Signal<Mode>,
    pub(crate) status: Signal<String>,
    pub(crate) connecting_to: Signal<String>,
    pub(crate) network: Signal<Option<NetworkStatus>>,
    pub(crate) profile_path: RefCell<Option<PathBuf>>,
    /// `Default.rdp` in the user's Documents folder when the dialog started from it, which closing the window and **Save** update.
    pub(crate) default_path: Option<PathBuf>,
    /// The `mstsc` settings in the current user's registry: the recent computers and the user name hints.
    tsc: tsc::Registry,
    /// Whether nothing is remembered: no recent computers, user name hints, saved credentials, certificate exceptions, bitmap cache, or default settings.
    pub(crate) public: bool,
    /// Whether `/prompt` asks for credentials even when some are saved.
    force_prompt: bool,
    /// Computers whose saved credentials ended a connection before the sign-in completed, so the next attempt asks instead, in lowercase.
    failed_saved: RefCell<HashSet<String>>,
    session: RefCell<Option<Session>>,
    bar: RefCell<Option<Bar>>,
    /// Whether the timer that polls the pointer for the connection bar is running.
    bar_timer: Cell<bool>,
    /// Whether a polling failure has already been reported while the bar waits to recover.
    bar_error_shown: Cell<bool>,
    /// Whether the window is in full screen mode.
    full_screen: Cell<bool>,
    generation: Cell<u64>,
    events: UiSender<(u64, Event)>,
    /// Control events waiting for their turn, so a dialog that pumps messages cannot run one inside another.
    pending: RefCell<VecDeque<(u64, Event)>>,
    draining: Cell<bool>,
    /// Whether the user already heard that the control could not take the keyboard focus.
    focus_error_shown: Cell<bool>,
    /// The control that hosts the next connection.
    pub(crate) engine: Cell<Engine>,
}

thread_local! {
    /// The shell of the running window, kept so `run` can release its control before returning.
    static SHELL: RefCell<Option<Rc<Shell>>> = const { RefCell::new(None) };
}

pub(crate) fn run(command: cli::Command) -> rustolonia::Result<()> {
    let result = rustolonia::App::load_from_env()?.run_with_styles(styles(), move |scope| {
        let command = &command;
        // The dialog is drawn in a fixed light palette, whatever the system theme is.
        scope.set_requested_theme_variant(ThemeVariant::Light)?;
        let (default_path, default_error) = match store::default_profile_path() {
            Ok(path) => (Some(path), None),
            Err(error) => (
                None,
                Some(format!(
                    "The Documents folder could not be found, so the default settings are not used: {error}"
                )),
            ),
        };
        let mut initial = initial_profile(command, default_path.as_deref());
        let default_path = default_path.filter(|_| initial.from_default);
        command.apply(&mut initial.profile);
        // A file that cannot be read leaves nothing worth connecting with.
        let start = if initial.readable {
            command.start()
        } else {
            Start::Dialog
        };
        let registry = tsc::Registry::current_user();
        // Public mode still shows the recent computers, as `mstsc` does, but never adds to them.
        let (recent, recent_error) = match registry.recent() {
            Ok(recent) => (recent, None),
            Err(error) => (
                Vec::new(),
                Some(format!("The list of recent computers could not be read: {error}")),
            ),
        };
        let (engine, engine_error) = initial_engine(command);
        let messages = default_error
            .into_iter()
            .chain(initial.messages)
            .chain(recent_error)
            .chain(engine_error)
            .collect::<Vec<_>>();
        let profile = initial.profile;
        let shell = Rc::new_cyclic(|weak: &Weak<Shell>| {
            let weak = Weak::clone(weak);
            Shell {
                scope: scope.clone(),
                window: scope.node_ref::<Window>(),
                form: Form::new(&profile, win::primary_screen(), command.public),
                address_field: scope.node_ref::<ComboBox>(),
                recent: scope.signal(recent),
                mode: scope.signal(Mode::Dialog),
                status: scope.signal(String::new()),
                connecting_to: scope.signal(String::new()),
                network: scope.signal(None),
                profile_path: RefCell::new(initial.path),
                default_path,
                tsc: registry,
                public: command.public,
                force_prompt: command.prompt,
                failed_saved: RefCell::new(HashSet::new()),
                session: RefCell::new(None),
                bar: RefCell::new(None),
                bar_timer: Cell::new(false),
                bar_error_shown: Cell::new(false),
                full_screen: Cell::new(false),
                generation: Cell::new(0),
                events: scope.channel(move |(generation, event): (u64, Event)| match weak.upgrade() {
                    Some(shell) => shell.queue_event(generation, event),
                    None => Ok(()),
                }),
                pending: RefCell::new(VecDeque::new()),
                draining: Cell::new(false),
                focus_error_shown: Cell::new(false),
                engine: Cell::new(engine),
            }
        });
        let field = shell.address_field;
        shell.form.read_address_from(move || match field.get() {
            Some(field) => field.text().map(|text| Some(text.unwrap_or_default())),
            None => Ok(None),
        });

        let closing = Rc::clone(&shell);
        let resized = Rc::clone(&shell);
        let keys = Rc::clone(&shell);
        let window = Window::el()
            .node_ref(shell.window)
            .title(TITLE)
            .background(color!("#F0F0F0"))
            .width(dialog::WIDTH)
            .height(dialog::COLLAPSED_HEIGHT)
            .can_resize(false)
            .can_maximize(false)
            .on_size_changed(move |_| resized.on_resized())
            .on_closing(move |args: &mut WindowClosingEventArgs| closing.on_closing(args))
            .on_key_down(move |args: &mut ControlKeyDownEventArgs| keys.on_key(args))
            .rsx_child(content(&shell));
        scope.mount_view(window)?;
        SHELL.with_borrow_mut(|slot| *slot = Some(Rc::clone(&shell)));
        shell.install_native();
        shell.refresh_saved();
        for text in messages {
            dialogs::message(&shell, &text);
        }
        if start == Start::Connect {
            let task = Rc::clone(&shell);
            // The window must be on screen before the sign-in prompt can be shown over it.
            if let Err(error) = shell.scope.spawn_local(async move { task.connect() }) {
                dialogs::message(&shell, &format!("The connection could not be started: {error}"));
            }
        }
        Ok(())
    });
    // The control must be released before the caller uninitialises COM.
    if let Some(shell) = SHELL.with_borrow_mut(Option::take) {
        shell.teardown();
    }
    result
}

/// The settings the program starts from, before the command line switches are laid over them.
struct Initial {
    profile: Profile,
    /// The file the settings came from, so saving writes back to it.
    path: Option<PathBuf>,
    /// Problems with reading them, to tell the user once the window is up.
    messages: Vec<String>,
    /// Whether a file that was asked for was read, or none was asked for.
    readable: bool,
    /// Whether the settings came from `Default.rdp`, or from the built-in defaults because there is none.
    from_default: bool,
}

/// The control to host: the one the command line names, otherwise the saved choice, otherwise the linked IronRDP control.
///
/// A saved choice that cannot be read or understood falls back to the default and comes back as a message for the user.
fn initial_engine(command: &cli::Command) -> (Engine, Option<String>) {
    if let Some(engine) = command.engine {
        return (engine, None);
    }
    match store::preference_text(ENGINE_PREFERENCE) {
        Ok(None) => (Engine::default(), None),
        Ok(Some(name)) => match Engine::from_switch_value(&name) {
            Some(engine) => (engine, None),
            None => (
                Engine::default(),
                Some(format!(
                    "The saved control \"{name}\" is not known, so the {} is used.",
                    Engine::default().label()
                )),
            ),
        },
        Err(error) => (
            Engine::default(),
            Some(format!(
                "The saved choice of control could not be read, so the {} is used: {error}",
                Engine::default().label()
            )),
        ),
    }
}

/// The computer whose saved credentials apply to `address`: the address without its port, or `None` when there is no computer.
fn credential_host(address: &str) -> Option<String> {
    let host = profile::split_server_address(address).0;
    (!host.is_empty()).then_some(host)
}

fn initial_profile(command: &cli::Command, default_path: Option<&Path>) -> Initial {
    if let Some(path) = command.source() {
        return match store::read_rdp(path) {
            Ok(loaded) => Initial {
                messages: files::notes(&loaded),
                profile: loaded.profile,
                path: Some(path.clone()),
                readable: true,
                from_default: false,
            },
            Err(error) => Initial {
                profile: Profile::default(),
                path: None,
                messages: vec![format!("{} could not be opened: {error}", path.display())],
                readable: false,
                from_default: false,
            },
        };
    }
    let Some(default_path) = default_path else {
        return Initial {
            profile: Profile::default(),
            path: None,
            messages: Vec::new(),
            readable: true,
            from_default: false,
        };
    };
    match store::load_default(default_path) {
        Ok(loaded) => Initial {
            messages: files::notes(&loaded),
            profile: loaded.profile,
            path: None,
            readable: true,
            from_default: true,
        },
        // The file that could not be read is left as it is rather than replaced with the built-in defaults.
        Err(error) => Initial {
            profile: Profile::default(),
            path: None,
            messages: vec![format!("The saved connection settings could not be read: {error}")],
            readable: true,
            from_default: false,
        },
    }
}

/// The window's content for the current mode.
fn content(shell: &Rc<Shell>) -> El<Border> {
    let mode = shell.mode;
    let in_dialog = shell.scope.memo(move || mode.get() == Mode::Dialog);
    let connecting = shell.scope.memo(move || mode.get() == Mode::Connecting);
    let dialog_shell = Rc::clone(shell);
    let panel_shell = Rc::clone(shell);
    Show::when_else(
        in_dialog,
        move || dialog::view(&dialog_shell),
        move || {
            let panel_shell = Rc::clone(&panel_shell);
            Show::when_else(
                connecting,
                move || session::connecting_view(&panel_shell),
                || Border::el().background(color!("#000000")),
            )
        },
    )
}

/// The look of the dialog's controls, which follow the size and spacing of a classic Windows dialog.
fn styles() -> Vec<Style> {
    let text = |name: &str| Style::select(name).font_size(12.0);
    vec![
        text("TextBlock"),
        text("CheckBox").padding((4.0, 0.0, 0.0, 0.0)),
        text("RadioButton"),
        text("ComboBox"),
        text("ComboBoxItem"),
        text("TextBox"),
        text("Button")
            .min_height(21.0)
            .padding((8.0, 0.0, 8.0, 0.0))
            .background(color!("#FDFDFD"))
            .foreground(color!("#000000"))
            .border_brush(color!("#ADADAD"))
            .border_thickness(1.0)
            .corner_radius(4.0),
        Style::select("Button:pointerover").background(color!("#F3F3F3")),
        Style::select("Button:pressed").background(color!("#E6E6E6")),
    ]
}

impl Shell {
    pub(crate) fn window_handle(&self) -> Option<HWND> {
        let window = self.window.get()?;
        let handle = self.scope.platform_handle(&window).ok()?;
        win::hwnd_from(handle)
    }

    /// Reports the error of a window change, which has no other place to go.
    fn check(self: &Rc<Self>, what: &str, result: rustolonia::Result<()>) {
        if let Err(error) = result {
            dialogs::message(self, &format!("{what}: {error}"));
        }
    }

    pub(crate) fn toggle_options(self: &Rc<Self>) {
        let expanded = !self.form.expanded.get_untracked();
        if !self.commit_address() {
            return;
        }
        self.form.expanded.set(expanded);
        self.size_dialog_window();
        self.check("The computer field could not be focused", self.focus_address());
    }

    pub(crate) fn focus_address(self: &Rc<Self>) -> rustolonia::Result<()> {
        let shell = Rc::clone(self);
        self.scope.spawn_local(async move {
            if shell.mode.get_untracked() != Mode::Dialog
                || (shell.form.expanded.get_untracked() && shell.form.tab.get_untracked() != 0)
            {
                return Ok(());
            }
            let field = shell
                .address_field
                .get()
                .ok_or_else(|| rustolonia::Error::InvalidValue("computer field is not ready".into()))?;
            // An editable ComboBox redirects focus to its TextBox, so focusing the ComboBox returns false.
            field
                .focus_with_navigation_method_and_key_modifiers(NavigationMethod::Tab, KeyModifiers::NONE)
                .map(|_| ())
        })
    }

    /// Shows the tab at `index`, keeping the computer name typed on the tab it leaves.
    pub(crate) fn select_tab(self: &Rc<Self>, index: i32) {
        if !self.commit_address() {
            return;
        }
        self.form.tab.set(index);
    }

    fn commit_address(self: &Rc<Self>) -> bool {
        match self.form.commit_address() {
            Ok(()) => true,
            Err(error) => {
                dialogs::message(self, &format!("The computer name could not be read: {error}"));
                false
            }
        }
    }

    fn dialog_height(&self) -> f64 {
        if self.form.expanded.get_untracked() {
            dialog::EXPANDED_HEIGHT
        } else {
            dialog::COLLAPSED_HEIGHT
        }
    }

    fn size_dialog_window(self: &Rc<Self>) {
        let Some(window) = self.window.get() else {
            return;
        };
        self.check(
            "The dialog could not change its size",
            window.set_height(self.dialog_height()),
        );
    }

    pub(crate) fn connect(self: &Rc<Self>) {
        if self.mode.get_untracked() != Mode::Dialog {
            return;
        }
        // The dialog makes way for the connecting panel, and draws its box again from the form if the connection fails.
        if !self.commit_address() {
            return;
        }
        let profile = match self.form.connection_profile() {
            Ok(profile) => profile,
            Err(error) => {
                dialogs::message(self, &format!("The computer name could not be read: {error}"));
                return;
            }
        };
        if profile.address.is_empty() {
            dialogs::message(
                self,
                "Type the name or the address of the computer you want to connect to.",
            );
            return;
        }
        let Some(parent) = self.window_handle() else {
            dialogs::message(self, "The application window is not ready yet.");
            return;
        };
        let host = profile::split_server_address(&profile.address).0;
        let request = saved::Request {
            public: self.public,
            must_ask: self.force_prompt
                || profile.always_prompt
                || self.failed_saved.borrow().contains(&host.to_lowercase()),
            allow_saving: self.form.allow_saving.get_untracked(),
            user_name: &profile.user_name,
        };
        let plan = saved::sign_in(
            &request,
            || {
                saved::read(&host).unwrap_or_else(|error| {
                    dialogs::message(
                        self,
                        &format!("The saved credentials could not be read: {}", error.message()),
                    );
                    Saved::Nothing
                })
            },
            || self.tsc.username_hint(&host).ok().flatten(),
        );
        let (credentials, remember, used_saved) = match plan {
            SignIn::Saved(credentials) => (credentials, false, true),
            SignIn::Ask { account, offer_saving } => {
                match credentials::prompt(parent, &profile.address, &account, offer_saving) {
                    Ok(Some(answer)) => (answer.credentials, answer.remember, false),
                    Ok(None) => return,
                    Err(error) => {
                        dialogs::message(
                            self,
                            &format!("The sign-in window could not be shown: {}", error.message()),
                        );
                        return;
                    }
                }
            }
        };

        let wanted = if profile.full_screen {
            win::primary_screen()
        } else {
            (profile.desktop_width, profile.desktop_height)
        };
        let desktop = Profile::desktop_size_for(wanted.0, wanted.1);
        // The desktop follows a single window only; a session across several monitors keeps its layout.
        let follows = profile.dynamic_resolution() && !profile.use_multimon;
        let connected_layout = follows.then(|| Layout::new(desktop, win::dpi_of(parent).unwrap_or(96)));
        let smart_sizing = profile.smart_sizing();
        let generation = self.generation.get() + 1;
        self.network.set(None);
        self.generation.set(generation);
        let sender = self.events.clone();
        // The control stays out of sight until the server has accepted the sign-in.
        let started = Control::new(self.engine.get(), parent, RECT::default(), move |event| {
            // The control calls this from inside its own methods, where an error cannot be reported or acted on.
            // A closed channel means the window is already shutting down.
            let _ = sender.send((generation, event));
        })
        .and_then(|control| {
            let scale = connected_layout.map(|layout| (layout.desktop_scale, layout.device_scale));
            let notes = control.configure(&profile, &credentials, desktop, scale, smart_sizing, self.public)?;
            control.activate()?;
            control.connect()?;
            Ok((control, notes))
        });

        match started {
            Ok((control, notes)) => {
                self.connecting_to.set(profile.address.clone());
                self.status.set("Connecting".to_owned());
                // UNTESTED: nothing is recorded before the server accepts the sign-in, and nothing at all in public mode.
                // An entry written earlier would outlive a cancelled or failed connection and replace valid saved credentials.
                // Keep these writes in `record_sign_in`, reachable only through the first `LoginComplete`.
                let after_login = (!self.public).then(|| AfterLogin {
                    address: profile.address.clone(),
                    host: host.clone(),
                    save: remember.then_some(credentials),
                });
                *self.session.borrow_mut() = Some(Session {
                    control,
                    generation,
                    address: profile.address,
                    host,
                    after_login,
                    used_saved,
                    signed_in: false,
                    desktop,
                    remote: desktop,
                    full_screen: profile.full_screen,
                    show_bar: profile.show_connection_bar && self.engine.get().shell_draws_connection_bar(),
                    smart_sizing,
                    multimon: profile.use_multimon,
                    follow: connected_layout.map(Follower::new),
                    notes,
                    errors: Vec::new(),
                });
                self.mode.set(Mode::Connecting);
            }
            Err(error) => dialogs::message(
                self,
                &format!("The connection could not be started: {}", error.message()),
            ),
        }
    }

    /// Stops a connection that has not completed, or ends the session.
    pub(crate) fn disconnect(self: &Rc<Self>) {
        let session = self.session.borrow_mut().take();
        let failure = session.and_then(|session| session.control.disconnect().err());
        self.show_dialog_mode();
        if let Some(error) = failure {
            dialogs::message(
                self,
                &format!("The remote session reported an error while ending: {}", error.message()),
            );
        }
    }

    /// Asks before ending the session from a connection bar, then leaves the application as the window's close button does.
    pub(crate) fn confirm_disconnect(self: &Rc<Self>) {
        let address = match self.session.borrow().as_ref() {
            Some(session) => session.address.clone(),
            None => return,
        };
        if !self.confirm_end(&address) {
            return;
        }
        self.leave();
    }

    /// Closes the window, which tears the session down without asking again.
    fn leave(self: &Rc<Self>) {
        let closed = match self.window.get() {
            Some(window) => window.close().map_err(|error| error.to_string()),
            None => Err(String::from("the window is not ready")),
        };
        if let Err(error) = closed {
            self.disconnect();
            dialogs::message(self, &format!("The window could not be closed: {error}"));
        }
    }

    /// Asks whether to end the session, unless the user chose not to be asked.
    fn confirm_end(self: &Rc<Self>, address: &str) -> bool {
        let asking = store::preference_flag(CONFIRM_END, true).unwrap_or_else(|error| {
            dialogs::message(self, &format!("The saved preferences could not be read: {error}"));
            true
        });
        if !asking {
            return true;
        }
        let choice = dialogs::confirm_end_session(self, address);
        if choice.end
            && choice.stop_asking
            && let Err(error) = store::set_preference_flag(CONFIRM_END, false)
        {
            dialogs::message(
                self,
                &format!("The choice not to be asked again could not be saved: {error}"),
            );
        }
        choice.end
    }

    /// Drops the control, if there is one, outside of any borrow of the session slot.
    pub(crate) fn teardown(&self) {
        let session = self.session.borrow_mut().take();
        drop(session);
    }

    fn on_closing(self: &Rc<Self>, args: &mut WindowClosingEventArgs) {
        let by_user = !args.is_programmatic && matches!(args.close_reason, WindowCloseReason::WindowClosing);
        if by_user && self.mode.get_untracked() == Mode::Session {
            let address = self
                .session
                .borrow()
                .as_ref()
                .map(|session| session.address.clone())
                .unwrap_or_default();
            if !self.confirm_end(&address) {
                args.cancel = true;
                return;
            }
        }
        self.close_bar();
        self.teardown();
        self.save_default();
    }

    /// Writes the dialog's settings to `Default.rdp` when the program ends, as `mstsc` does when it started from that file.
    fn save_default(self: &Rc<Self>) {
        // UNTESTED: public mode and settings that did not come from `Default.rdp` leave it unchanged.
        // Stock `mstsc` reads the same file, so a stray write changes what both clients start from.
        if self.public || self.profile_path.borrow().is_some() {
            return;
        }
        let Some(path) = self.default_path.as_deref() else {
            return;
        };
        let written = self
            .form
            .to_profile()
            .map_err(|error| error.to_string())
            .and_then(|profile| store::write_default(path, &profile).map_err(|error| error.to_string()));
        if let Err(error) = written {
            dialogs::message(
                self,
                &format!("The default settings could not be saved to {}: {error}", path.display()),
            );
        }
    }

    /// Records what a successful sign-in leaves behind in `mstsc`: the computer first in the recent list, and the credentials the user chose to save.
    fn record_sign_in(self: &Rc<Self>, after: AfterLogin) {
        self.failed_saved.borrow_mut().remove(&after.host.to_lowercase());
        match self.tsc.remember(&after.address) {
            Ok(recent) => self.recent.set(recent),
            Err(error) => dialogs::message(
                self,
                &format!("The list of recent computers could not be saved: {error}"),
            ),
        }
        if let Some(credentials) = after.save
            && let Err(error) = saved::save(&after.host, &credentials)
        {
            dialogs::message(
                self,
                &format!("The credentials could not be saved: {}", error.message()),
            );
        }
    }

    /// Shows whether credentials are saved for the computer the dialog shows; public mode never looks.
    pub(crate) fn refresh_saved(&self) {
        let account = if self.public {
            None
        } else {
            self.form
                .current_address()
                .ok()
                .and_then(|address| credential_host(&address))
                .and_then(|host| saved::read(&host).ok())
                .and_then(|saved| saved.account())
        };
        self.form.saved_account.set_if_changed(account);
    }

    /// Refreshes the saved credentials once the computer box has taken the edit that triggered it.
    pub(crate) fn refresh_saved_later(self: &Rc<Self>) {
        if self.public {
            return;
        }
        let shell = Rc::clone(self);
        if self.scope.spawn_local(async move { shell.refresh_saved() }).is_err() {
            self.refresh_saved();
        }
    }

    /// Asks for new credentials for the computer the dialog shows and saves them in place of the old ones, as the dialog's edit link does in `mstsc`.
    pub(crate) fn edit_saved(self: &Rc<Self>) {
        let Some(host) = self.dialog_host() else {
            return;
        };
        let Some(parent) = self.window_handle() else {
            return;
        };
        let account = self.form.saved_account.get_untracked().unwrap_or_default();
        match credentials::prompt(parent, &host, &account, None) {
            Ok(Some(answer)) => {
                if let Err(error) = saved::save(&host, &answer.credentials) {
                    dialogs::message(
                        self,
                        &format!("The credentials could not be saved: {}", error.message()),
                    );
                }
            }
            Ok(None) => {}
            Err(error) => dialogs::message(
                self,
                &format!("The sign-in window could not be shown: {}", error.message()),
            ),
        }
        self.refresh_saved();
    }

    /// Deletes the credentials saved for the computer the dialog shows, after asking, as the dialog's delete link does in `mstsc`.
    pub(crate) fn delete_saved(self: &Rc<Self>) {
        let Some(host) = self.dialog_host() else {
            return;
        };
        if !dialogs::confirm(self, &format!("Delete the credentials saved for {host}?")) {
            return;
        }
        if let Err(error) = saved::delete(&host) {
            dialogs::message(
                self,
                &format!("The saved credentials could not be deleted: {}", error.message()),
            );
        }
        self.refresh_saved();
    }

    /// The computer whose saved credentials the dialog shows, outside public mode.
    fn dialog_host(self: &Rc<Self>) -> Option<String> {
        if self.public {
            return None;
        }
        match self.form.current_address() {
            Ok(address) => credential_host(&address),
            Err(error) => {
                dialogs::message(self, &format!("The computer name could not be read: {error}"));
                None
            }
        }
    }

    fn show_dialog_mode(self: &Rc<Self>) {
        self.close_bar();
        if let Some(handle) = self.window_handle() {
            win::stop_resize_timer(handle);
        }
        self.full_screen.set(false);
        self.mode.set(Mode::Dialog);
        self.refresh_menu();
        self.refresh_saved();
        let Some(window) = self.window.get() else {
            return;
        };
        let height = self.dialog_height();
        let restore = || -> rustolonia::Result<()> {
            window.set_window_state(WindowState::Normal)?;
            window.set_can_resize(false)?;
            window.set_can_maximize(false)?;
            window.set_title(TITLE)?;
            window.set_width(dialog::WIDTH)?;
            window.set_height(height)
        };
        self.check("The dialog could not be restored", restore());
    }

    fn on_resized(self: &Rc<Self>) {
        if self.mode.get_untracked() == Mode::Session {
            self.place_control();
            self.follow_later();
        }
    }

    /// Restarts the wait after which the remote desktop takes the window's size, unless the size is fixed or the window is minimized.
    fn follow_later(self: &Rc<Self>) {
        let Some(handle) = self.window_handle() else {
            return;
        };
        {
            let mut slot = self.session.borrow_mut();
            let Some(follow) = slot
                .as_mut()
                .filter(|session| session.signed_in)
                .and_then(|session| session.follow.as_mut())
            else {
                return;
            };
            if win::is_minimized(handle) {
                return;
            }
            follow.changed();
        }
        if let Err(error) = win::arm_resize_timer(handle, resize::SETTLE_MS) {
            dialogs::message(
                self,
                &format!("The remote desktop cannot follow the window size: {}", error.message()),
            );
        }
    }

    /// Asks the session for a desktop the size of the window's client area once the window has settled.
    fn follow_window(self: &Rc<Self>) {
        let Some(handle) = self.window_handle() else {
            return;
        };
        if win::is_minimized(handle) {
            return;
        }
        let target = win::client_rect(handle).ok().and_then(|rect| {
            let dpi = win::dpi_of(handle).ok()?;
            Layout::for_window((rect.right - rect.left, rect.bottom - rect.top), dpi)
        });
        let retry = {
            let mut slot = self.session.borrow_mut();
            let Some(session) = slot.as_mut().filter(|session| session.signed_in) else {
                return;
            };
            let Some(follow) = session.follow.as_mut() else {
                return;
            };
            let Some(layout) = follow.due(target) else {
                return;
            };
            match session.control.update_display(layout) {
                Ok(()) => {
                    follow.sent(layout);
                    false
                }
                // The control refuses until the session can change its display, and a server without that ability keeps refusing.
                Err(_) => follow.refused(),
            }
        };
        if retry {
            // A timer that cannot start leaves the desktop at its last size until the next size change.
            let _ = win::arm_resize_timer(handle, resize::SETTLE_MS);
        }
    }

    /// Fits the control to the window's client area.
    ///
    /// While smart sizing a window, the control covers only the part of it that shows the remote desktop without distortion, as in `msrdc.exe`.
    /// Full screen, a session spanning every monitor, and a session without smart sizing fill the client area.
    fn place_control(self: &Rc<Self>) {
        let full_screen = self.full_screen.get();
        let placed = {
            let session = self.session.borrow();
            let Some(session) = session.as_ref() else {
                return;
            };
            self.window_handle()
                .ok_or_else(|| windows_core::Error::from(E_HANDLE))
                .and_then(win::client_rect)
                .map(|rect| {
                    if !resize::letterboxes(session.smart_sizing, full_screen, session.multimon) {
                        return rect;
                    }
                    let (x, y, width, height) =
                        resize::letterbox((rect.right - rect.left, rect.bottom - rect.top), session.remote);
                    RECT {
                        left: rect.left + x,
                        top: rect.top + y,
                        right: rect.left + x + width,
                        bottom: rect.top + y + height,
                    }
                })
                .and_then(|rect| session.control.resize(rect))
        };
        if let Err(error) = placed {
            dialogs::message(
                self,
                &format!("The remote desktop could not be resized: {}", error.message()),
            );
        }
    }

    /// Hands an event to a task of its own.
    /// The channel handler stays short because a message box shown from it would run the next event inside the channel's own callback.
    fn queue_event(self: &Rc<Self>, generation: u64, event: Event) -> rustolonia::Result<()> {
        self.pending.borrow_mut().push_back((generation, event));
        let shell = Rc::clone(self);
        self.scope.spawn_local(async move { shell.drain_events() })
    }

    fn drain_events(self: &Rc<Self>) {
        // A dialog shown while handling an event pumps messages, which start another drain; the first one picks up what it queued.
        if self.draining.replace(true) {
            return;
        }
        loop {
            let next = self.pending.borrow_mut().pop_front();
            let Some((generation, event)) = next else {
                break;
            };
            self.on_event(generation, event);
        }
        self.draining.set(false);
    }

    fn on_event(self: &Rc<Self>, generation: u64, event: Event) {
        match self.apply_event(generation, event) {
            Outcome::Nothing => {}
            Outcome::Status(text) => self.status.set(text),
            Outcome::Progressed { enter, after } => {
                if enter {
                    self.enter_session();
                }
                if let Some(after) = after {
                    self.record_sign_in(after);
                }
            }
            Outcome::FullScreen(on) => self.set_full_screen(on),
            Outcome::Minimize => self.minimize(),
            Outcome::ConfirmClose => self.confirm_disconnect(),
            Outcome::ConnectionBar => self.connection_bar_request(),
            Outcome::NetworkStatus(status) => self.network.set(Some(status)),
            Outcome::Resync => self.follow_later(),
            Outcome::Relayout => self.place_control(),
            Outcome::Reconnecting { attempt, maximum } => {
                self.network.set(None);
                self.status.set(format!("Reconnecting, attempt {attempt} of {maximum}"));
            }
            Outcome::Leave(session) => {
                drop(session);
                self.leave();
            }
            Outcome::Ended(notice, session) => {
                // Closing the control runs outside the session borrow, because its window teardown can re-enter the shell.
                drop(session);
                self.show_dialog_mode();
                if let Some(notice) = notice {
                    dialogs::message(self, &notice);
                }
            }
        }
    }

    fn apply_event(&self, generation: u64, event: Event) -> Outcome {
        let mut slot = self.session.borrow_mut();
        let Some(session) = slot.as_mut().filter(|session| session.generation == generation) else {
            return Outcome::Nothing;
        };
        match event {
            Event::Connecting => Outcome::Status("Connecting".to_owned()),
            // The logon screen can wait for input, such as a notice or a password change, so it is shown before logon completes.
            Event::Connected if self.mode.get_untracked() == Mode::Connecting => Outcome::Progressed {
                enter: true,
                after: None,
            },
            Event::Connected => Outcome::Nothing,
            Event::LoginComplete => {
                session.signed_in = true;
                let enter = self.mode.get_untracked() == Mode::Connecting;
                let after = session.after_login.take();
                if enter || after.is_some() {
                    Outcome::Progressed { enter, after }
                } else {
                    Outcome::Nothing
                }
            }
            Event::CertificateWarningShown => {
                Outcome::Status("Waiting for a response to the security prompt".to_owned())
            }
            Event::FatalError { code } => {
                session.errors.push(format!("fatal error {code}"));
                Outcome::Nothing
            }
            Event::LogonError { code } => {
                session.errors.push(format!("logon error {code}"));
                Outcome::Nothing
            }
            Event::Disconnected { reason } => {
                let ending = session.control.describe_disconnect(reason);
                if session.used_saved && !session.signed_in && !ending.unreached {
                    // Saved credentials that may no longer work are not tried again without asking.
                    self.failed_saved.borrow_mut().insert(session.host.to_lowercase());
                }
                let mut text = ending.text;
                let reported = !session.errors.is_empty();
                // A fatal error that repeats the disconnect reason adds nothing to the numeric codes already shown.
                let repeated = format!("fatal error {reason}");
                let others: Vec<&str> = session
                    .errors
                    .iter()
                    .map(String::as_str)
                    .filter(|error| *error != repeated)
                    .collect();
                if !others.is_empty() {
                    text = format!("{text}\n\nThe control also reported: {}.", others.join(", "));
                }
                // A session that the user or this client ended needs no message, unless the control also reported an error.
                let notice = (!ending.requested || reported).then_some(text);
                let leaves = ending.local && !reported && self.mode.get_untracked() == Mode::Session;
                match slot.take() {
                    Some(ended) if leaves => Outcome::Leave(Box::new(ended)),
                    Some(ended) => Outcome::Ended(notice, Box::new(ended)),
                    None => Outcome::Nothing,
                }
            }
            Event::RequestGoFullScreen => Outcome::FullScreen(true),
            Event::RequestLeaveFullScreen => Outcome::FullScreen(false),
            Event::RequestMinimize => Outcome::Minimize,
            Event::CloseRequested => Outcome::ConfirmClose,
            Event::ConnectionBarPullDown => Outcome::ConnectionBar,
            Event::NetworkStatusChanged(status) => Outcome::NetworkStatus(status),
            Event::Reconnecting { attempt, maximum } => Outcome::Reconnecting { attempt, maximum },
            Event::Reconnected => {
                // A reconnected session may come back at another size, so the window size is requested again.
                match session.follow.as_mut() {
                    Some(follow) => {
                        follow.forget();
                        Outcome::Resync
                    }
                    None => Outcome::Nothing,
                }
            }
            Event::DesktopSizeChanged { width, height } => {
                let remote = (width, height);
                if session.remote == remote || !(0 < width && 0 < height) {
                    return Outcome::Nothing;
                }
                session.remote = remote;
                if session.smart_sizing {
                    Outcome::Relayout
                } else {
                    Outcome::Nothing
                }
            }
        }
    }

    /// Sizes the window around a desktop of `desktop` pixels and centres it, for when it is not full screen.
    fn place_session_window(&self, window: &Window, desktop: (i32, i32)) -> rustolonia::Result<()> {
        let handle = self
            .window_handle()
            .ok_or_else(|| rustolonia::Error::InvalidValue("the window is not ready".into()))?;
        let scale = win::scale_of(handle).map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        let monitor = win::monitor_bounds(handle).map_err(|error| rustolonia::Error::InvalidValue(error.message()))?;
        let screen = (monitor.right - monitor.left, monitor.bottom - monitor.top);
        // The window chrome and the taskbar take part of the screen, so the client area stays well inside it.
        let client = (desktop.0.min(screen.0 / 10 * 8), desktop.1.min(screen.1 / 10 * 8));
        window.set_width(f64::from(client.0) / scale)?;
        window.set_height(f64::from(client.1) / scale)?;
        window.set_position((
            monitor.left + (screen.0 - client.0) / 2,
            monitor.top + (screen.1 - client.1) / 2,
        ))
    }

    fn set_full_screen(self: &Rc<Self>, on: bool) {
        let Some(window) = self.window.get() else {
            return;
        };
        self.full_screen.set(on);
        let state = if on {
            WindowState::FullScreen
        } else {
            WindowState::Normal
        };
        self.check("The window could not change its state", window.set_window_state(state));
        let multimon = self.session.borrow().as_ref().is_some_and(|session| session.multimon);
        if let (true, true, Some(handle)) = (on, multimon, self.window_handle()) {
            // UNTESTED: a multi-monitor session must cover every monitor, not only the window's; check with two or more monitors after changing full screen handling.
            self.check(
                "The window could not cover all monitors",
                win::span_monitors(handle).map_err(|error| rustolonia::Error::InvalidValue(error.message())),
            );
        }
        let desktop = self.session.borrow().as_ref().map(|session| session.desktop);
        if let (false, Some(desktop)) = (on, desktop) {
            // The size set before entering full screen is not kept as the size to return to.
            self.check(
                "The window could not be resized",
                self.place_session_window(&window, desktop),
            );
        }
        let applied = self
            .session
            .borrow()
            .as_ref()
            .map_or(Ok(()), |session| session.control.set_full_screen(on));
        if let Err(error) = applied {
            dialogs::message(
                self,
                &format!("The session could not switch full screen mode: {}", error.message()),
            );
        }
        if on {
            self.open_bar();
        } else {
            self.close_bar();
        }
        self.refresh_menu();
        self.focus_control();
    }

    pub(crate) fn leave_full_screen(self: &Rc<Self>) {
        self.set_full_screen(false);
    }

    fn connection_bar_request(self: &Rc<Self>) {
        if !self.full_screen.get() || self.mode.get_untracked() != Mode::Session {
            return;
        }
        if self.engine.get().shell_draws_connection_bar() {
            if self.bar.borrow().is_none() {
                let address = self.session.borrow().as_ref().map(|session| session.address.clone());
                if let Some(address) = address
                    && let Err(error) = self.start_bar(&address)
                {
                    dialogs::message(self, &format!("The connection bar could not be shown: {error}"));
                    return;
                }
            }
            let result = match (self.bar.borrow().as_ref(), self.window.get()) {
                (Some(bar), Some(owner)) => bar.reveal(&self.scope, &owner).and_then(|()| bar.focus()),
                _ => return,
            };
            self.check("The connection bar could not take focus", result);
        } else {
            self.pull_down_session(None);
        }
    }

    fn pull_down_session(self: &Rc<Self>, point: Option<(i32, i32)>) {
        // UNTESTED: Drag-out must keep tracking the restored caption; check an input desktop with window arrangement on and off.
        let move_window = || -> Result<(), String> {
            if !win::window_arranging().map_err(|error| error.message())? {
                return Ok(());
            }
            let point = point.map_or_else(win::cursor, Ok).map_err(|error| error.message())?;
            self.set_full_screen(false);
            let window = self.window.get().ok_or("the window is not ready")?;
            let handle = self.window_handle().ok_or("the window is not ready")?;
            let offset = win::caption_drag_offset(handle).map_err(|error| error.message())?;
            window
                .set_position((point.0 - offset.0, point.1 - offset.1))
                .map_err(|error| error.to_string())?;
            win::begin_window_move(handle).map_err(|error| error.message())
        };
        if let Err(error) = move_window() {
            dialogs::message(self, &format!("The session window could not be dragged: {error}"));
        }
    }

    pub(crate) fn minimize(self: &Rc<Self>) {
        // The toolkit's own minimize leaves full screen, whereas the system minimize keeps the window state for the restore.
        match self.window_handle() {
            Some(handle) => win::minimize(handle),
            None => dialogs::message(self, "The window could not be minimized because it is not ready."),
        }
    }

    /// Returns the keyboard focus to the session after the connection bar took it.
    pub(crate) fn focus_session(self: &Rc<Self>) {
        if let Some(window) = self.window.get() {
            self.check("The window could not be activated", self.scope.activate_window(&window));
        }
        self.focus_control();
    }

    /// Hands the keyboard focus to the control whenever the window is active, as a container does for its in-place object.
    fn focus_control(self: &Rc<Self>) {
        // The activation can arrive while a control call holds the session, in which case the call itself leaves the focus alone.
        let Ok(slot) = self.session.try_borrow() else {
            return;
        };
        let Some(session) = slot.as_ref() else {
            return;
        };
        let focused = session.control.focus();
        drop(slot);
        // A message box would reactivate the window and fail again, so the failure is reported once per session.
        if let Err(error) = focused
            && !self.focus_error_shown.replace(true)
        {
            dialogs::message(
                self,
                &format!("The session could not take the keyboard focus: {}", error.message()),
            );
        }
    }

    pub(crate) fn show_connection_info(self: &Rc<Self>) {
        let text = match self.session.borrow().as_ref() {
            Some(session) => format!(
                "Connected to {}.\nControl: {}.\nRequested desktop size: {} by {} pixels.\nSmart sizing: {}.\nDesktop follows the window size: {}.",
                session.address,
                session.control.describe(),
                session.desktop.0,
                session.desktop.1,
                if session.smart_sizing { "on" } else { "off" },
                if session.follow.is_some() { "yes" } else { "no" },
            ),
            None => return,
        };
        dialogs::connection_info(self, text);
    }

    /// Hooks the window's system menu and timer up to the shell and gives the window its icon.
    fn install_native(self: &Rc<Self>) {
        let Some(handle) = self.window_handle() else {
            dialogs::message(
                self,
                "The system menu could not be set up because the window is not ready.",
            );
            return;
        };
        if let Err(error) = win::install(handle, native).and_then(|()| win::keep_icon(handle)) {
            dialogs::message(
                self,
                &format!(
                    "The window's system menu and icon could not be set up: {}",
                    error.message()
                ),
            );
        }
        self.refresh_menu();
    }

    /// Rebuilds the system menu for the current mode.
    fn refresh_menu(self: &Rc<Self>) {
        let Some(handle) = self.window_handle() else {
            return;
        };
        let smart_sizing = self
            .session
            .borrow()
            .as_ref()
            .is_some_and(|session| session.smart_sizing);
        let mut items = Vec::new();
        if self.mode.get_untracked() == Mode::Session {
            items.push(MenuItem {
                command: Command::SmartSizing,
                label: "Smart si&zing",
                checked: smart_sizing,
            });
            items.push(MenuItem {
                command: Command::FullScreen,
                label: "&Full screen",
                checked: self.full_screen.get(),
            });
        }
        if self.mode.get_untracked() == Mode::Dialog {
            // The control is fixed for the life of a session, so it is chosen between sessions.
            items.extend(Engine::ALL.into_iter().map(|engine| MenuItem {
                command: Command::UseEngine(engine),
                label: engine.menu_label(),
                checked: self.engine.get() == engine,
            }));
        }
        items.push(MenuItem {
            command: Command::About,
            label: "&About",
            checked: false,
        });
        items.push(MenuItem {
            command: Command::Help,
            label: "&Help",
            checked: false,
        });
        if let Err(error) = win::set_system_menu(handle, &items) {
            dialogs::message(
                self,
                &format!("The system menu could not be updated: {}", error.message()),
            );
        }
    }

    fn on_native(self: &Rc<Self>, message: Message) {
        match message {
            Message::Command(Command::SmartSizing) => self.toggle_smart_sizing(),
            Message::Command(Command::FullScreen) => {
                let on = !self.full_screen.get();
                self.set_full_screen(on);
            }
            Message::Command(Command::About) => dialogs::about(self),
            Message::Command(Command::Help) => dialogs::help(self),
            Message::Command(Command::UseEngine(engine)) => self.choose_engine(engine),
            Message::Tick => self.bar_tick(),
            Message::ResizeSettled => self.follow_window(),
            Message::Activated => self.focus_control(),
        }
    }

    /// Picks the control for the next connection and remembers the choice for the next run.
    fn choose_engine(self: &Rc<Self>, engine: Engine) {
        if self.mode.get_untracked() != Mode::Dialog {
            return;
        }
        self.engine.set(engine);
        self.refresh_menu();
        if let Err(error) = store::set_preference_text(ENGINE_PREFERENCE, engine.switch_value()) {
            dialogs::message(
                self,
                &format!("The choice of control is used now but could not be saved: {error}"),
            );
        }
    }

    fn toggle_smart_sizing(self: &Rc<Self>) {
        let applied = {
            let mut slot = self.session.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return;
            };
            let enabled = !session.smart_sizing;
            session.control.set_smart_sizing(enabled).map(|()| {
                session.smart_sizing = enabled;
                enabled
            })
        };
        match applied {
            Ok(enabled) => {
                // The choice becomes the default for the next connection, as in msrdc.exe.
                self.form
                    .unmodeled
                    .borrow_mut()
                    .insert("smart sizing", i32::from(enabled));
                self.place_control();
                self.refresh_menu();
            }
            Err(error) => dialogs::message(self, &format!("Smart sizing could not be changed: {}", error.message())),
        }
    }

    /// Handles the shortcuts of the connection dialog.
    fn on_key(self: &Rc<Self>, args: &mut ControlKeyDownEventArgs) {
        if self.mode.get_untracked() != Mode::Dialog {
            return;
        }
        let control = args.key_modifiers.contains(KeyModifiers::CONTROL);
        let shift = args.key_modifiers.contains(KeyModifiers::SHIFT);
        let step = match args.key {
            Key::F1 => {
                args.handled = true;
                dialogs::help(self);
                return;
            }
            Key::Tab if control && shift => -1,
            Key::Tab | Key::PageDown if control => 1,
            Key::PageUp if control => -1,
            _ => return,
        };
        args.handled = true;
        if !self.form.expanded.get_untracked() {
            return;
        }
        let count = i32::try_from(dialog::TABS.len()).unwrap_or(1);
        self.select_tab((self.form.tab.get_untracked() + step).rem_euclid(count));
    }

    fn open_bar(self: &Rc<Self>) {
        if self.bar.borrow().is_some() {
            return;
        }
        let address = match self.session.borrow().as_ref() {
            Some(session) if session.show_bar => session.address.clone(),
            _ => return,
        };
        if let Err(reason) = self.start_bar(&address) {
            self.close_bar();
            dialogs::message(self, &format!("The connection bar could not be shown: {reason}"));
        }
    }

    fn start_bar(self: &Rc<Self>, address: &str) -> Result<(), String> {
        let window = self.window.get().ok_or("the window is not ready")?;
        let handle = self.window_handle().ok_or("the window is not ready")?;
        let scale = win::scale_of(handle).map_err(|error| error.message())?;
        let monitor = win::monitor_bounds(handle).map_err(|error| error.message())?;
        let pinned = store::preference_flag(bar::PIN_BAR, true).unwrap_or_else(|error| {
            dialogs::message(self, &format!("The saved preferences could not be read: {error}"));
            true
        });
        let controls = self.session.borrow().as_ref().is_none_or(|session| session.show_bar);
        let bar = Bar::create(self, address, scale, monitor, pinned, controls).map_err(|error| error.to_string())?;
        let revealed = bar.reveal(&self.scope, &window);
        *self.bar.borrow_mut() = Some(bar);
        revealed.map_err(|error| error.to_string())?;
        win::start_timer(handle, BAR_POLL_MS).map_err(|error| error.message())?;
        self.bar_timer.set(true);
        self.bar_error_shown.set(false);
        Ok(())
    }

    /// Removes the connection bar and its timer, reporting what could not be undone.
    fn close_bar(&self) {
        self.bar_error_shown.set(false);
        let mut problems = Vec::new();
        if self.bar_timer.replace(false) {
            let stopped = self
                .window_handle()
                .ok_or_else(|| windows_core::Error::from(E_HANDLE))
                .and_then(win::stop_timer);
            if let Err(error) = stopped {
                problems.push(error.message());
            }
        }
        let bar = self.bar.borrow_mut().take();
        if let Some(Err(error)) = bar.map(Bar::close) {
            problems.push(error.to_string());
        }
        if !problems.is_empty() {
            dialogs::message(
                self,
                &format!("The connection bar could not be removed: {}", problems.join("; ")),
            );
        }
    }

    fn bar_tick(self: &Rc<Self>) {
        match self.poll_bar() {
            Ok(()) => self.bar_error_shown.set(false),
            Err(reason) => {
                if !self.bar_error_shown.replace(true) {
                    dialogs::message(
                        self,
                        &format!("The connection bar could not be updated and will retry: {reason}"),
                    );
                }
            }
        }
    }

    fn poll_bar(self: &Rc<Self>) -> Result<(), String> {
        let bar = self.bar.borrow();
        let Some(bar) = bar.as_ref() else {
            return Ok(());
        };
        bar.refresh_colors(self).map_err(|error| error.to_string())?;
        let handle = self.window_handle().ok_or("the window is not ready")?;
        if win::is_minimized(handle) || !win::is_foreground_process(handle) {
            return bar.conceal().map_err(|error| error.to_string());
        }
        let window = self.window.get().ok_or("the window is not ready")?;
        let monitor = win::monitor_bounds(handle).map_err(|error| error.message())?;
        let scale = win::scale_of(handle).map_err(|error| error.message())?;
        // UNTESTED: Physical monitor/DPI changes must move the bar and reveal edge together; check mixed-DPI monitors.
        bar.place(monitor, scale).map_err(|error| error.to_string())?;
        let pointer = win::cursor().map_err(|error| error.message())?;
        match bar.step(pointer, true, !win::is_enabled(handle)) {
            Step::Reveal => bar.reveal(&self.scope, &window),
            Step::Conceal => bar.conceal(),
            Step::Stay => Ok(()),
        }
        .map_err(|error| error.to_string())
    }

    /// Switches from the connecting panel to the remote desktop.
    fn enter_session(self: &Rc<Self>) {
        self.focus_error_shown.set(false);
        let Some(window) = self.window.get() else {
            return;
        };
        let (address, desktop, full_screen, notes) = {
            let mut slot = self.session.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return;
            };
            (
                session.address.clone(),
                session.desktop,
                session.full_screen,
                core::mem::take(&mut session.notes),
            )
        };
        let screen = win::primary_screen();
        let fits = desktop.0 <= screen.0 && desktop.1 <= screen.1;
        let enter = || -> rustolonia::Result<()> {
            window.set_title(format!("{address} - {TITLE}"))?;
            window.set_can_resize(true)?;
            window.set_can_maximize(true)?;
            self.place_session_window(&window, desktop)?;
            if !full_screen && !fits {
                window.set_window_state(WindowState::Maximized)?;
            }
            Ok(())
        };
        self.check("The session window could not be shown", enter());
        self.mode.set(Mode::Session);
        if full_screen {
            self.set_full_screen(true);
        } else {
            self.refresh_menu();
        }
        self.place_control();
        // The window may not match the desktop the connection asked for, as when it is maximized to fit the screen.
        self.follow_later();
        if !notes.is_empty() {
            dialogs::message(
                self,
                &format!(
                    "The remote desktop control did not accept some settings: {}.",
                    notes.join("; ")
                ),
            );
        }
        self.focus_session();
    }
}

/// Receives the system menu commands and timer ticks of the application window.
fn native(message: Message) {
    if let Some(shell) = SHELL.with_borrow(Clone::clone) {
        shell.on_native(message);
    }
}

pub(crate) fn bar_native(input: win::BarInput) -> bool {
    let Some(shell) = SHELL.with_borrow(Clone::clone) else {
        return false;
    };
    let result = shell.bar.borrow().as_ref().map(|bar| bar.input(input));
    match result {
        None | Some(Ok(bar::Action::Pass)) => false,
        Some(Ok(bar::Action::Handled)) => true,
        Some(Ok(bar::Action::FocusOwner)) => {
            shell.focus_session();
            true
        }
        Some(Ok(bar::Action::Restore)) => {
            shell.leave_full_screen();
            true
        }
        Some(Ok(bar::Action::PullDown(point))) => {
            shell.pull_down_session(Some(point));
            true
        }
        Some(Err(error)) => {
            dialogs::message(&shell, &format!("The connection bar could not be manipulated: {error}"));
            true
        }
    }
}
