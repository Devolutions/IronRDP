//! The native Win32 shell: the connection dialog, the connecting panel, and the session window that hosts the control.

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::ptr;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use windows::Win32::Foundation::{COLORREF, E_HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{FillRect, HDC, InvalidateRect, SetBkMode, TRANSPARENT};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, NM_CLICK, NM_RETURN, NMHDR, NMLINK, TCN_SELCHANGE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, SetActiveWindow, SetFocus, VK_CONTROL, VK_F1, VK_NEXT, VK_PRIOR, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DM_GETDEFID, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_STYLE, GetMessageW,
    GetNextDlgTabItem, GetWindowLongPtrW, IsChild, IsDialogMessageW, IsWindow, IsWindowVisible, MSG, PostMessageW,
    PostQuitMessage, SW_MAXIMIZE, SW_RESTORE, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_DRAWITEM, WM_ERASEBKGND, WM_HSCROLL, WM_KEYDOWN, WM_KEYUP, WM_NOTIFY, WM_SIZE, WNDCLASS_STYLES,
    WS_CAPTION, WS_CLIPCHILDREN, WS_DISABLED, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU,
    WS_VISIBLE,
};
use windows_core::{HSTRING, PCWSTR, Result, w};

use crate::activex::Control;
use crate::bar::{self, Bar, Step};
use crate::cli::{self, Start};
use crate::credentials::Credentials;
use crate::dialog::{self, DialogAction, DialogView};
use crate::engine::Engine;
use crate::events::{Event, NetworkStatus};
use crate::form::Form;
use crate::profile::{self, Profile};
use crate::resize::{self, Follower, Layout};
use crate::saved::{self, Saved, SignIn};
use crate::session::ConnectingView;
use crate::win::{self, Command, MenuItem, Message};
use crate::winui::{self, OwnedBrush, OwnedFont, scale};
use crate::{credentials, dialogs, files, store, tsc};

pub(crate) const TITLE: &str = "Remote Desktop Connection";

const MAIN_CLASS: PCWSTR = w!("IronRdpMstscMain");

const DIALOG_STYLE: WINDOW_STYLE =
    WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_CLIPCHILDREN.0);
const SESSION_STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | WS_CLIPCHILDREN.0);
const FULLSCREEN_STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_VISIBLE.0 | WS_CLIPCHILDREN.0);

const WM_APP_DRAIN_EVENTS: u32 = WM_APP + 1;
const WM_APP_START_CONNECT: u32 = WM_APP + 2;
const WM_APP_REFRESH_SAVED: u32 = WM_APP + 3;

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
    hwnd: Cell<HWND>,
    dpi: Cell<u32>,
    font: RefCell<OwnedFont>,
    bold_font: RefCell<OwnedFont>,
    dialog_brush: OwnedBrush,
    page_brush: OwnedBrush,
    black_brush: OwnedBrush,
    dialog: RefCell<Option<DialogView>>,
    connecting: RefCell<Option<ConnectingView>>,
    pub(crate) form: Form,
    recent: RefCell<Vec<String>>,
    pub(crate) mode: Cell<Mode>,
    pub(crate) network: Cell<Option<NetworkStatus>>,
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
    /// Control events waiting for their turn, so a dialog that pumps messages cannot run one inside another.
    pending: RefCell<VecDeque<(u64, Event)>>,
    draining: Cell<bool>,
    /// Whether the user already heard that the control could not take the keyboard focus.
    focus_error_shown: Cell<bool>,
    /// Whether the next `WM_CLOSE` was triggered programmatically and skips end-session confirmation.
    programmatic_close: Cell<bool>,
    /// The control that hosts the next connection.
    pub(crate) engine: Cell<Engine>,
    /// Last focused child control in dialog mode, restored after Alt+Tab reactivation.
    last_dialog_focus: Cell<HWND>,
}

thread_local! {
    /// The shell of the running window, kept for window procedures and released before COM uninitialises.
    static SHELL: RefCell<Option<Rc<Shell>>> = const { RefCell::new(None) };
}

pub(crate) fn run(command: cli::Command) -> Result<()> {
    let dialog_brush = OwnedBrush::solid(winui::DIALOG_BG);
    let page_brush = OwnedBrush::solid(winui::PAGE_BG);
    let black_brush = OwnedBrush::solid(COLORREF(0x0000_0000));
    winui::register_class(
        MAIN_CLASS,
        Some(main_proc),
        WNDCLASS_STYLES::default(),
        windows::Win32::Graphics::Gdi::HBRUSH::default(),
    )?;

    let (default_path, default_error) = match store::default_profile_path() {
        Ok(path) => (Some(path), None),
        Err(error) => (
            None,
            Some(format!(
                "The Documents folder could not be found, so the default settings are not used: {error}"
            )),
        ),
    };
    let mut initial = initial_profile(&command, default_path.as_deref());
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
    let (engine, engine_error) = initial_engine(&command);
    let messages = default_error
        .into_iter()
        .chain(initial.messages)
        .chain(recent_error)
        .chain(engine_error)
        .collect::<Vec<_>>();

    let module = winui::instance()?;
    let title = HSTRING::from(TITLE);
    let screen = win::primary_screen();
    let (init_w, init_h) = Shell::dialog_window_size_at(dialog::COLLAPSED_HEIGHT, 96);
    let init_x = ((screen.0 - init_w) / 2).max(0);
    let init_y = ((screen.1 - init_h) / 2).max(0);

    // SAFETY: `MAIN_CLASS` is registered and all parameters are valid.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            MAIN_CLASS,
            &title,
            DIALOG_STYLE,
            init_x,
            init_y,
            init_w,
            init_h,
            None,
            None,
            Some(module),
            None,
        )?
    };
    let dpi = win::dpi_of(hwnd).unwrap_or(96);
    let font = OwnedFont::new(dpi, 12.0, false);
    let bold_font = OwnedFont::new(dpi, 12.0, true);

    let profile = initial.profile;
    let shell = Rc::new_cyclic(|weak: &Weak<Shell>| {
        let _ = weak;
        Shell {
            hwnd: Cell::new(hwnd),
            dpi: Cell::new(dpi),
            font: RefCell::new(font),
            bold_font: RefCell::new(bold_font),
            dialog_brush,
            page_brush,
            black_brush,
            dialog: RefCell::new(None),
            connecting: RefCell::new(None),
            form: Form::new(&profile, screen, command.public),
            recent: RefCell::new(recent),
            mode: Cell::new(Mode::Dialog),
            network: Cell::new(None),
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
            pending: RefCell::new(VecDeque::new()),
            draining: Cell::new(false),
            focus_error_shown: Cell::new(false),
            programmatic_close: Cell::new(false),
            engine: Cell::new(engine),
            last_dialog_focus: Cell::new(HWND::default()),
        }
    });

    {
        let font_handle = shell.font.borrow().handle();
        let bold_handle = shell.bold_font.borrow().handle();
        let dialog_view = DialogView::create(hwnd, dpi, font_handle, &shell.recent.borrow(), &shell.form)?;
        let connecting_view = ConnectingView::create(hwnd, dpi, font_handle, bold_handle)?;
        *shell.dialog.borrow_mut() = Some(dialog_view);
        *shell.connecting.borrow_mut() = Some(connecting_view);
    }

    let weak_shell = Rc::downgrade(&shell);
    shell.form.read_address_from(move || {
        let Some(shell) = weak_shell.upgrade() else {
            return Ok(None);
        };
        let dialog = shell.dialog.borrow();
        match dialog.as_ref().and_then(DialogView::active_address_box) {
            Some(combo) => winui::get_text(combo).map(Some),
            None => Ok(None),
        }
    });

    SHELL.with_borrow_mut(|slot| *slot = Some(Rc::clone(&shell)));
    shell.size_dialog_window_centered();
    shell.install_native();
    shell.refresh_saved();

    // SAFETY: shows the main window on screen.
    let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
    shell.focus_address();

    for text in messages {
        dialogs::message(&shell, &text);
    }
    shell.focus_address();
    if start == Start::Connect {
        // The window must be on screen before the sign-in prompt can be shown over it.
        // SAFETY: posts our own application message to our own live window.
        let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_START_CONNECT, WPARAM(0), LPARAM(0)) };
    }

    let mut msg = MSG::default();
    loop {
        // SAFETY: standard Win32 message loop for this thread.
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) }.0;
        if status <= 0 {
            break;
        }
        if shell.handle_message(&mut msg) {
            continue;
        }
        // SAFETY: standard message translation.
        let _ = unsafe { TranslateMessage(&msg) };
        // SAFETY: standard message dispatch.
        unsafe { DispatchMessageW(&msg) };
    }

    // The control must be released before the caller uninitialises COM.
    if let Some(shell) = SHELL.with_borrow_mut(Option::take) {
        shell.teardown();
    }
    Ok(())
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
        Err(error) => Initial {
            profile: Profile::default(),
            path: None,
            messages: vec![format!("The saved connection settings could not be read: {error}")],
            readable: true,
            from_default: false,
        },
    }
}

impl Shell {
    pub(crate) fn window_handle(&self) -> Option<HWND> {
        let hwnd = self.hwnd.get();
        (!hwnd.is_invalid()).then_some(hwnd)
    }

    /// Pre-processes dialog navigation, keyboard shortcuts, and connection bar focus routing in the message loop.
    fn handle_message(self: &Rc<Self>, msg: &mut MSG) -> bool {
        let Some(main_hwnd) = self.window_handle() else {
            return false;
        };
        let mode = self.mode.get();
        if mode == Mode::Dialog {
            if msg.message == WM_KEYDOWN {
                let vkey = u16::try_from(msg.wParam.0 & 0xFFFF).unwrap_or(0);
                if self.handle_dialog_shortcut(vkey) {
                    return true;
                }
            }
            // If an external driver posts keystrokes directly to the top-level dialog HWND, route them to the focused child.
            if msg.hwnd == main_hwnd && (msg.message == WM_KEYDOWN || msg.message == WM_KEYUP) {
                // SAFETY: querying thread focus has no preconditions.
                let focused = unsafe { GetFocus() };
                // SAFETY: checking parent-child relation of live windows.
                if !focused.is_invalid() && unsafe { IsChild(main_hwnd, focused) }.as_bool() {
                    msg.hwnd = focused;
                }
            }
            // SAFETY: processes Tab, Shift+Tab, Enter (IDOK), and mnemonics for the dialog window.
            return unsafe { IsDialogMessageW(main_hwnd, msg) }.as_bool();
        }
        if mode == Mode::Connecting {
            // SAFETY: processes Tab, Enter, and Escape (IDCANCEL) for the connecting panel.
            return unsafe { IsDialogMessageW(main_hwnd, msg) }.as_bool();
        }
        false
    }

    fn handle_dialog_shortcut(self: &Rc<Self>, vkey: u16) -> bool {
        let down = |vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| {
            // SAFETY: querying key state has no preconditions.
            let state = unsafe { GetKeyState(i32::from(vk.0)) };
            state < 0
        };
        if vkey == VK_F1.0 {
            dialogs::help(self);
            return true;
        }
        let control = down(VK_CONTROL);
        let shift = down(VK_SHIFT);
        let step = if vkey == VK_TAB.0 && control && shift {
            -1
        } else if (vkey == VK_TAB.0 || vkey == VK_NEXT.0) && control {
            1
        } else if vkey == VK_PRIOR.0 && control {
            -1
        } else {
            return false;
        };
        if !self.form.expanded.get() {
            return true;
        }
        let count = i32::try_from(dialog::TABS.len()).unwrap_or(1);
        let next = (self.form.tab.get() + step).rem_euclid(count);
        self.select_tab(next);
        if self.form.tab.get() == next
            && let Some(dialog) = self.dialog.borrow().as_ref()
        {
            // SAFETY: `tab_hwnd` is a live visible child control of our dialog window.
            let _ = unsafe { SetFocus(Some(dialog.tab_hwnd())) };
        }
        true
    }

    pub(crate) fn sync_dialog_from_form(&self) {
        if let Some(dialog) = self.dialog.borrow().as_ref() {
            dialog.sync_from_form(&self.form);
        }
    }

    pub(crate) fn toggle_options(self: &Rc<Self>) {
        let expanded = !self.form.expanded.get();
        if !self.commit_address() {
            return;
        }
        self.form.expanded.set(expanded);
        self.sync_dialog_from_form();
        self.size_dialog_window();
        self.focus_address();
    }

    pub(crate) fn focus_address(&self) {
        if self.mode.get() != Mode::Dialog {
            return;
        }
        if let Some(dialog) = self.dialog.borrow().as_ref() {
            dialog.focus_address();
        }
    }

    /// Shows the tab at `index`, keeping the computer name typed on the tab it leaves.
    pub(crate) fn select_tab(self: &Rc<Self>, index: i32) {
        if !self.commit_address() {
            return;
        }
        self.form.tab.set(index);
        self.sync_dialog_from_form();
    }

    fn commit_address(self: &Rc<Self>) -> bool {
        match self.form.commit_address() {
            Ok(()) => true,
            Err(error) => {
                dialogs::message(
                    self,
                    &format!("The computer name could not be read: {}", error.message()),
                );
                false
            }
        }
    }

    fn dialog_height(&self) -> f64 {
        if self.form.expanded.get() {
            dialog::EXPANDED_HEIGHT
        } else {
            dialog::COLLAPSED_HEIGHT
        }
    }

    fn dialog_window_size_at(height_dip: f64, dpi: u32) -> (i32, i32) {
        winui::adjust_window_size(
            scale(dialog::WIDTH, dpi),
            scale(height_dip, dpi),
            DIALOG_STYLE,
            WINDOW_EX_STYLE::default(),
            dpi,
        )
    }

    fn dialog_window_size(&self, height_dip: f64) -> (i32, i32) {
        Self::dialog_window_size_at(height_dip, self.dpi.get())
    }

    fn size_dialog_window(&self) {
        let Some(hwnd) = self.window_handle() else {
            return;
        };
        let (w, h) = self.dialog_window_size(self.dialog_height());
        // SAFETY: resizes our own live dialog window.
        let _ = unsafe { SetWindowPos(hwnd, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE) };
    }

    fn size_dialog_window_centered(&self) {
        let Some(hwnd) = self.window_handle() else {
            return;
        };
        let (w, h) = self.dialog_window_size(self.dialog_height());
        let monitor = win::monitor_bounds(hwnd).unwrap_or_else(|_| {
            let screen = win::primary_screen();
            RECT {
                left: 0,
                top: 0,
                right: screen.0,
                bottom: screen.1,
            }
        });
        let x = monitor.left + (monitor.right - monitor.left - w) / 2;
        let y = monitor.top + (monitor.bottom - monitor.top - h) / 2;
        // SAFETY: centres and sizes our own live dialog window.
        let _ = unsafe { SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) };
    }

    fn set_mode(&self, next: Mode) {
        self.mode.set(next);
        if let Some(dialog) = self.dialog.borrow().as_ref() {
            dialog.set_visible(next == Mode::Dialog, next != Mode::Session, &self.form);
        }
        if let Some(connecting) = self.connecting.borrow().as_ref() {
            connecting.set_visible(next == Mode::Connecting);
        }
        if let Some(hwnd) = self.window_handle() {
            // SAFETY: forces a clean background repaint after switching modes.
            let _ = unsafe { InvalidateRect(Some(hwnd), None, true) };
        }
    }

    fn set_status(&self, text: &str) {
        if let Some(connecting) = self.connecting.borrow().as_ref() {
            connecting.set_status(text);
        }
    }

    pub(crate) fn connect(self: &Rc<Self>) {
        if self.mode.get() != Mode::Dialog {
            return;
        }
        if !self.commit_address() {
            return;
        }
        let profile = match self.form.connection_profile() {
            Ok(profile) => profile,
            Err(error) => {
                dialogs::message(
                    self,
                    &format!("The computer name could not be read: {}", error.message()),
                );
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
            allow_saving: self.form.allow_saving.get(),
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
        let follows = profile.dynamic_resolution() && !profile.use_multimon;
        let connected_layout = follows.then(|| Layout::new(desktop, win::dpi_of(parent).unwrap_or(96)));
        let smart_sizing = profile.smart_sizing();
        let generation = self.generation.get() + 1;
        self.network.set(None);
        self.generation.set(generation);
        let weak = Rc::downgrade(self);
        // The control stays out of sight until the server has accepted the sign-in.
        let started = Control::new(self.engine.get(), parent, RECT::default(), move |event| {
            if let Some(shell) = weak.upgrade() {
                shell.queue_event(generation, event);
            }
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
                if let Some(connecting) = self.connecting.borrow().as_ref() {
                    connecting.set_address(&profile.address);
                    connecting.set_status("Connecting");
                }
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
                self.set_mode(Mode::Connecting);
                let (w, h) = self.dialog_window_size(dialog::COLLAPSED_HEIGHT);
                // SAFETY: sizes the window to fit the connecting panel.
                let _ = unsafe { SetWindowPos(parent, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE) };
                if let Some(connecting) = self.connecting.borrow().as_ref() {
                    connecting.focus_cancel();
                }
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
        self.programmatic_close.set(true);
        if let Some(hwnd) = self.window_handle() {
            // SAFETY: posts `WM_CLOSE` to our own live main window.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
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

    fn on_close(self: &Rc<Self>) -> bool {
        let by_user = !self.programmatic_close.replace(false);
        if by_user && self.mode.get() == Mode::Session {
            let address = self
                .session
                .borrow()
                .as_ref()
                .map(|session| session.address.clone())
                .unwrap_or_default();
            if !self.confirm_end(&address) {
                return false;
            }
        }
        self.close_bar();
        self.teardown();
        self.save_default();
        true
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
            .map_err(|error| error.message())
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
            Ok(recent) => {
                *self.recent.borrow_mut() = recent;
                if let Some(dialog) = self.dialog.borrow().as_ref() {
                    dialog.set_recent(&self.recent.borrow(), &self.form.address.borrow());
                }
            }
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
        if self.form.set_saved_account(account)
            && let Some(dialog) = self.dialog.borrow().as_ref()
        {
            dialog.sync_credentials_section(&self.form);
        }
    }

    pub(crate) fn refresh_saved_later(&self) {
        if self.public {
            return;
        }
        if let Some(hwnd) = self.window_handle() {
            // SAFETY: posts our own deferred refresh message to our live window.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_REFRESH_SAVED, WPARAM(0), LPARAM(0)) };
        }
    }

    /// Asks for new credentials for the computer the dialog shows and saves them in place of the old ones.
    pub(crate) fn edit_saved(self: &Rc<Self>) {
        let Some(host) = self.dialog_host() else {
            return;
        };
        let Some(parent) = self.window_handle() else {
            return;
        };
        let account = self.form.saved_account.borrow().clone().unwrap_or_default();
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

    /// Deletes the credentials saved for the computer the dialog shows, after asking.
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

    fn dialog_host(self: &Rc<Self>) -> Option<String> {
        if self.public {
            return None;
        }
        match self.form.current_address() {
            Ok(address) => credential_host(&address),
            Err(error) => {
                dialogs::message(
                    self,
                    &format!("The computer name could not be read: {}", error.message()),
                );
                None
            }
        }
    }

    fn apply_window_style(hwnd: HWND, style: WINDOW_STYLE) {
        // SAFETY: reads the current window style to preserve `WS_DISABLED` while an owned modal is open.
        let current = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) }.cast_unsigned();
        let disabled = u32::try_from(current & usize::try_from(WS_DISABLED.0).unwrap_or(0)).unwrap_or(0);
        let value = isize::try_from(style.0 | disabled).expect("window style fits isize");
        // SAFETY: updates the style of our own live window.
        unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, value) };
        // SAFETY: applies the frame change without moving or resizing yet.
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            )
        };
    }

    fn show_dialog_mode(self: &Rc<Self>) {
        self.close_bar();
        let Some(hwnd) = self.window_handle() else {
            return;
        };
        win::stop_resize_timer(hwnd);
        self.full_screen.set(false);
        self.set_mode(Mode::Dialog);
        Self::apply_window_style(hwnd, DIALOG_STYLE | WS_VISIBLE);
        // SAFETY: restores the window from maximized/minimized state if needed.
        let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        winui::set_text(hwnd, TITLE);
        self.size_dialog_window_centered();
        self.sync_dialog_from_form();
        self.refresh_menu();
        self.refresh_saved();
        self.focus_address();
    }

    fn on_resized(self: &Rc<Self>) {
        if self.mode.get() == Mode::Session {
            self.place_control();
            self.follow_later();
        }
    }

    fn refit_fullscreen(&self, hwnd: HWND) {
        let multimon = self.session.borrow().as_ref().is_some_and(|session| session.multimon);
        if multimon {
            let _ = win::span_monitors(hwnd);
        } else if let Ok(monitor) = win::monitor_bounds(hwnd) {
            // SAFETY: refits the borderless fullscreen window to physical monitor bounds.
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    monitor.left,
                    monitor.top,
                    monitor.right - monitor.left,
                    monitor.bottom - monitor.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
        }
    }

    fn on_dpi_changed(&self, new_dpi: u32, suggested: Option<RECT>) {
        let dpi = new_dpi.max(96);
        self.dpi.set(dpi);
        *self.font.borrow_mut() = OwnedFont::new(dpi, 12.0, false);
        *self.bold_font.borrow_mut() = OwnedFont::new(dpi, 12.0, true);
        let font = self.font.borrow().handle();
        let bold = self.bold_font.borrow().handle();
        if let Some(dialog) = self.dialog.borrow().as_ref() {
            dialog.apply_font(font);
            dialog.layout(dpi);
        }
        if let Some(connecting) = self.connecting.borrow().as_ref() {
            connecting.apply_fonts(font, bold);
            connecting.layout(dpi);
        }
        if let Some(hwnd) = self.window_handle() {
            let _ = win::keep_icon(hwnd);
            if self.mode.get() == Mode::Dialog {
                let (w, h) = self.dialog_window_size(self.dialog_height());
                let (x, y) = suggested.map_or((0, 0), |r| (r.left, r.top));
                let flags = if suggested.is_some() {
                    SWP_NOZORDER | SWP_NOACTIVATE
                } else {
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE
                };
                // SAFETY: repositions and resizes our own window for the new DPI.
                let _ = unsafe { SetWindowPos(hwnd, None, x, y, w, h, flags) };
            } else if self.mode.get() == Mode::Session && self.full_screen.get() {
                self.refit_fullscreen(hwnd);
            } else if let Some(rect) = suggested {
                // SAFETY: applies Windows' suggested DPI rect for windowed sessions and the connecting panel.
                let _ = unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                };
            }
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
                Err(_) => follow.refused(),
            }
        };
        if retry {
            let _ = win::arm_resize_timer(handle, resize::SETTLE_MS);
        }
    }

    /// Fits the control to the window's client area.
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

    /// Queues a control event to run outside the control's callback stack.
    fn queue_event(&self, generation: u64, event: Event) {
        self.pending.borrow_mut().push_back((generation, event));
        if let Some(hwnd) = self.window_handle() {
            // SAFETY: posts our own drain message to our live main window.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_DRAIN_EVENTS, WPARAM(0), LPARAM(0)) };
        }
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
            Outcome::Status(text) => self.set_status(&text),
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
            Outcome::NetworkStatus(status) => {
                self.network.set(Some(status));
                if let Some(bar) = self.bar.borrow().as_ref() {
                    bar.set_network(Some(status));
                }
            }
            Outcome::Resync => self.follow_later(),
            Outcome::Relayout => self.place_control(),
            Outcome::Reconnecting { attempt, maximum } => {
                self.network.set(None);
                if let Some(bar) = self.bar.borrow().as_ref() {
                    bar.set_network(None);
                }
                self.set_status(&format!("Reconnecting, attempt {attempt} of {maximum}"));
            }
            Outcome::Leave(session) => {
                drop(session);
                self.leave();
            }
            Outcome::Ended(notice, session) => {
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
            Event::Connected if self.mode.get() == Mode::Connecting => Outcome::Progressed {
                enter: true,
                after: None,
            },
            Event::Connected => Outcome::Nothing,
            Event::LoginComplete => {
                session.signed_in = true;
                let enter = self.mode.get() == Mode::Connecting;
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
                    self.failed_saved.borrow_mut().insert(session.host.to_lowercase());
                }
                let mut text = ending.text;
                let reported = !session.errors.is_empty();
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
                let notice = (!ending.requested || reported).then_some(text);
                let leaves = ending.local && !reported && self.mode.get() == Mode::Session;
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
            Event::Reconnected => match session.follow.as_mut() {
                Some(follow) => {
                    follow.forget();
                    Outcome::Resync
                }
                None => Outcome::Nothing,
            },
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
    fn place_session_window(hwnd: HWND, desktop: (i32, i32)) -> Result<()> {
        let monitor = win::monitor_bounds(hwnd)?;
        let dpi = win::dpi_of(hwnd).unwrap_or(96);
        let screen = (monitor.right - monitor.left, monitor.bottom - monitor.top);
        // The window chrome and the taskbar take part of the screen, so the client area stays well inside it.
        let client = (desktop.0.min(screen.0 / 10 * 8), desktop.1.min(screen.1 / 10 * 8));
        let (win_w, win_h) =
            winui::adjust_window_size(client.0, client.1, SESSION_STYLE, WINDOW_EX_STYLE::default(), dpi);
        let left = monitor.left + (screen.0 - win_w) / 2;
        let top = monitor.top + (screen.1 - win_h) / 2;
        // SAFETY: sizes and centres our own live window.
        unsafe { SetWindowPos(hwnd, None, left, top, win_w, win_h, SWP_NOZORDER | SWP_NOACTIVATE) }
    }

    fn set_full_screen(self: &Rc<Self>, on: bool) {
        let Some(handle) = self.window_handle() else {
            return;
        };
        self.full_screen.set(on);
        if on {
            Self::apply_window_style(handle, FULLSCREEN_STYLE);
            let multimon = self.session.borrow().as_ref().is_some_and(|session| session.multimon);
            if multimon {
                // UNTESTED: a multi-monitor session must cover every monitor, not only the window's; check with two or more monitors after changing full screen handling.
                if let Err(error) = win::span_monitors(handle) {
                    dialogs::message(
                        self,
                        &format!("The window could not cover all monitors: {}", error.message()),
                    );
                }
            } else if let Ok(monitor) = win::monitor_bounds(handle) {
                // SAFETY: sizes the borderless window to fill its monitor.
                let _ = unsafe {
                    SetWindowPos(
                        handle,
                        None,
                        monitor.left,
                        monitor.top,
                        monitor.right - monitor.left,
                        monitor.bottom - monitor.top,
                        SWP_NOZORDER | SWP_FRAMECHANGED,
                    )
                };
            }
        } else {
            Self::apply_window_style(handle, SESSION_STYLE | WS_VISIBLE);
            let desktop = self.session.borrow().as_ref().map(|session| session.desktop);
            if let Some(desktop) = desktop
                && let Err(error) = Self::place_session_window(handle, desktop)
            {
                dialogs::message(self, &format!("The window could not be resized: {}", error.message()));
            }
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
        self.place_control();
        self.focus_control();
    }

    pub(crate) fn leave_full_screen(self: &Rc<Self>) {
        self.set_full_screen(false);
    }

    fn connection_bar_request(self: &Rc<Self>) {
        if !self.full_screen.get() || self.mode.get() != Mode::Session {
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
            let Some(owner) = self.window_handle() else {
                return;
            };
            let result = match self.bar.borrow().as_ref() {
                Some(bar) => bar.reveal(owner).and_then(|()| bar.focus()),
                None => return,
            };
            if let Err(error) = result {
                dialogs::message(
                    self,
                    &format!("The connection bar could not take focus: {}", error.message()),
                );
            }
        } else {
            self.pull_down_session(None);
        }
    }

    fn pull_down_session(self: &Rc<Self>, point: Option<(i32, i32)>) {
        // UNTESTED: Drag-out must keep tracking the restored caption; check an input desktop with window arrangement on and off.
        let move_window = || -> core::result::Result<(), String> {
            if !win::window_arranging().map_err(|error| error.message())? {
                return Ok(());
            }
            let point = point.map_or_else(win::cursor, Ok).map_err(|error| error.message())?;
            self.set_full_screen(false);
            let handle = self.window_handle().ok_or("the window is not ready")?;
            let offset = win::caption_drag_offset(handle).map_err(|error| error.message())?;
            // SAFETY: positions the restored window under the pointer before initiating caption drag.
            unsafe {
                SetWindowPos(
                    handle,
                    None,
                    point.0 - offset.0,
                    point.1 - offset.1,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER,
                )
                .map_err(|error| error.message())?;
            }
            win::begin_window_move(handle).map_err(|error| error.message())
        };
        if let Err(error) = move_window() {
            dialogs::message(self, &format!("The session window could not be dragged: {error}"));
        }
    }

    pub(crate) fn minimize(self: &Rc<Self>) {
        match self.window_handle() {
            Some(handle) => win::minimize(handle),
            None => dialogs::message(self, "The window could not be minimized because it is not ready."),
        }
    }

    /// Returns the keyboard focus to the session after the connection bar took it.
    pub(crate) fn focus_session(self: &Rc<Self>) {
        if let Some(hwnd) = self.window_handle() {
            // SAFETY: activates our own main window.
            let _ = unsafe { SetForegroundWindow(hwnd) };
            // SAFETY: sets our own main window active on this thread.
            let _ = unsafe { SetActiveWindow(hwnd) };
        }
        self.focus_control();
    }

    /// Hands the keyboard focus to the control whenever the window is active.
    fn focus_control(self: &Rc<Self>) {
        let Ok(slot) = self.session.try_borrow() else {
            return;
        };
        let Some(session) = slot.as_ref() else {
            return;
        };
        let focused = session.control.focus();
        drop(slot);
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
        if self.mode.get() == Mode::Session {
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
        if self.mode.get() == Mode::Dialog {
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
            Message::Deactivated => {
                if self.mode.get() == Mode::Dialog
                    && let Some(hwnd) = self.window_handle()
                {
                    // SAFETY: querying thread focus has no preconditions.
                    let focused = unsafe { GetFocus() };
                    // SAFETY: checking parent-child relation of live windows.
                    if !focused.is_invalid() && unsafe { IsChild(hwnd, focused) }.as_bool() {
                        self.last_dialog_focus.set(focused);
                    }
                }
            }
            Message::Activated => {
                if self.mode.get() == Mode::Session {
                    self.focus_control();
                } else if self.mode.get() == Mode::Connecting {
                    if let Some(connecting) = self.connecting.borrow().as_ref() {
                        connecting.focus_cancel();
                    }
                } else if self.mode.get() == Mode::Dialog
                    && let Some(hwnd) = self.window_handle()
                {
                    // SAFETY: querying thread focus has no preconditions.
                    let focused = unsafe { GetFocus() };
                    if focused == hwnd || focused.is_invalid() {
                        let saved = self.last_dialog_focus.get();
                        // SAFETY: validating the previously focused child control before restoring focus.
                        let can_restore = !saved.is_invalid()
                            && unsafe { IsWindow(Some(saved)) }.as_bool()
                            && unsafe { IsChild(hwnd, saved) }.as_bool()
                            && unsafe { IsWindowVisible(saved) }.as_bool()
                            && win::is_enabled(saved);
                        if can_restore {
                            // SAFETY: `saved` is a live, visible, enabled child control of `hwnd`.
                            let _ = unsafe { SetFocus(Some(saved)) };
                        } else if let Ok(first) =
                            // SAFETY: finds the first visible, enabled tab-stop child of `hwnd`.
                            unsafe { GetNextDlgTabItem(hwnd, None, false) }
                            && !first.is_invalid()
                        {
                            // SAFETY: focuses the first available tab-stop control in `hwnd`.
                            let _ = unsafe { SetFocus(Some(first)) };
                        } else {
                            self.focus_address();
                        }
                    }
                }
            }
        }
    }

    fn choose_engine(self: &Rc<Self>, engine: Engine) {
        if self.mode.get() != Mode::Dialog {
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

    fn start_bar(self: &Rc<Self>, address: &str) -> core::result::Result<(), String> {
        let handle = self.window_handle().ok_or("the window is not ready")?;
        let scale = win::scale_of(handle).map_err(|error| error.message())?;
        let monitor = win::monitor_bounds(handle).map_err(|error| error.message())?;
        let pinned = store::preference_flag(bar::PIN_BAR, true).unwrap_or_else(|error| {
            dialogs::message(self, &format!("The saved preferences could not be read: {error}"));
            true
        });
        let controls = self.session.borrow().as_ref().is_none_or(|session| session.show_bar);
        let bar =
            Bar::create(self, handle, address, scale, monitor, pinned, controls).map_err(|error| error.message())?;
        let revealed = bar.reveal(handle);
        *self.bar.borrow_mut() = Some(bar);
        revealed.map_err(|error| error.message())?;
        win::start_timer(handle, BAR_POLL_MS).map_err(|error| error.message())?;
        self.bar_timer.set(true);
        self.bar_error_shown.set(false);
        Ok(())
    }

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
            problems.push(error.message());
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

    fn poll_bar(self: &Rc<Self>) -> core::result::Result<(), String> {
        let bar = self.bar.borrow();
        let Some(bar) = bar.as_ref() else {
            return Ok(());
        };
        let handle = self.window_handle().ok_or("the window is not ready")?;
        bar.refresh_colors(handle).map_err(|error| error.message())?;
        if win::is_minimized(handle) || !win::is_foreground_process(handle) {
            return bar.conceal().map_err(|error| error.message());
        }
        let monitor = win::monitor_bounds(handle).map_err(|error| error.message())?;
        let scale = win::scale_of(handle).map_err(|error| error.message())?;
        // UNTESTED: Physical monitor/DPI changes must move the bar and reveal edge together; check mixed-DPI monitors.
        bar.place(monitor, scale).map_err(|error| error.message())?;
        let pointer = win::cursor().map_err(|error| error.message())?;
        match bar.step(pointer, true, !win::is_enabled(handle)) {
            Step::Reveal => bar.reveal(handle),
            Step::Conceal => bar.conceal(),
            Step::Stay => Ok(()),
        }
        .map_err(|error| error.message())
    }

    /// Switches from the connecting panel to the remote desktop.
    fn enter_session(self: &Rc<Self>) {
        self.focus_error_shown.set(false);
        let Some(hwnd) = self.window_handle() else {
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
        winui::set_text(hwnd, &format!("{address} - {TITLE}"));
        self.set_mode(Mode::Session);
        if full_screen {
            self.set_full_screen(true);
        } else {
            Self::apply_window_style(hwnd, SESSION_STYLE | WS_VISIBLE);
            if let Err(error) = Self::place_session_window(hwnd, desktop) {
                dialogs::message(
                    self,
                    &format!("The session window could not be shown: {}", error.message()),
                );
            }
            if !fits {
                // SAFETY: maximizes our own live session window.
                let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
            }
            self.refresh_menu();
        }
        self.place_control();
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

    fn execute_dialog_action(self: &Rc<Self>, action: DialogAction) {
        match action {
            DialogAction::None => {}
            DialogAction::ToggleOptions => self.toggle_options(),
            DialogAction::Connect => self.connect(),
            DialogAction::Help => dialogs::help(self),
            DialogAction::Save => files::save(self),
            DialogAction::SaveAs => files::save_as(self),
            DialogAction::Open => files::open(self),
            DialogAction::AudioSettings => dialogs::audio_settings(self),
            DialogAction::MoreDevices => dialogs::more_devices(self),
            DialogAction::GatewaySettings => dialogs::gateway_settings(self),
            DialogAction::EditSaved => self.edit_saved(),
            DialogAction::DeleteSaved => self.delete_saved(),
            DialogAction::AddressEdited => self.refresh_saved_later(),
            DialogAction::TabChanged(index) => self.select_tab(index),
        }
    }
}

unsafe extern "system" fn main_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let shell = SHELL.with_borrow(Clone::clone);
    if let Some(shell) = shell {
        match message {
            WM_APP_DRAIN_EVENTS => {
                shell.drain_events();
                return LRESULT(0);
            }
            WM_APP_START_CONNECT => {
                shell.connect();
                return LRESULT(0);
            }
            WM_APP_REFRESH_SAVED => {
                shell.refresh_saved();
                return LRESULT(0);
            }
            DM_GETDEFID => {
                if shell.mode.get() == Mode::Dialog {
                    return winui::DEFAULT_OK_RESULT;
                }
            }
            WM_ERASEBKGND => {
                let hdc = HDC(ptr::with_exposed_provenance_mut::<c_void>(wparam.0));
                if let Ok(rect) = win::client_rect(window) {
                    let brush = if shell.mode.get() == Mode::Session {
                        shell.black_brush.handle()
                    } else {
                        shell.dialog_brush.handle()
                    };
                    // SAFETY: `hdc` and `rect` are valid during `WM_ERASEBKGND`.
                    unsafe { FillRect(hdc, &rect, brush) };
                    return LRESULT(1);
                }
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let hdc = HDC(ptr::with_exposed_provenance_mut::<c_void>(wparam.0));
                // SAFETY: `hdc` is provided by Windows for child control painting.
                unsafe { SetBkMode(hdc, TRANSPARENT) };
                let brush = shell.dialog_brush.handle();
                return LRESULT(brush.0.expose_provenance().cast_signed());
            }
            WM_DRAWITEM => {
                let item = ptr::with_exposed_provenance::<DRAWITEMSTRUCT>(lparam.0.cast_unsigned());
                if !item.is_null() {
                    // SAFETY: Windows passes a valid `DRAWITEMSTRUCT` pointer.
                    let item_ref = unsafe { &*item };
                    let handled = shell.dialog.borrow().as_ref().is_some_and(|dialog| {
                        dialog.on_draw_item(item_ref, shell.font.borrow().handle(), shell.page_brush.handle())
                    });
                    if handled {
                        return LRESULT(1);
                    }
                }
            }
            WM_COMMAND => {
                let id = u16::try_from(wparam.0 & 0xFFFF).unwrap_or(0);
                let code = u16::try_from((wparam.0 >> 16) & 0xFFFF).unwrap_or(0);
                if shell.mode.get() == Mode::Connecting {
                    if id == winui::ID_CANCEL && code == winui::NOTIFY_CLICKED {
                        shell.disconnect();
                    }
                    return LRESULT(0);
                }
                if shell.mode.get() == Mode::Dialog {
                    let action = shell
                        .dialog
                        .borrow()
                        .as_ref()
                        .map_or(DialogAction::None, |dialog| dialog.on_command(id, code, &shell.form));
                    shell.execute_dialog_action(action);
                    return LRESULT(0);
                }
            }
            WM_HSCROLL => {
                let source = HWND(ptr::with_exposed_provenance_mut::<c_void>(lparam.0.cast_unsigned()));
                if let Some(dialog) = shell.dialog.borrow().as_ref() {
                    dialog.on_hscroll(source, &shell.form);
                }
                return LRESULT(0);
            }
            WM_NOTIFY => {
                let hdr_ptr = ptr::with_exposed_provenance::<NMHDR>(lparam.0.cast_unsigned());
                if !hdr_ptr.is_null() {
                    // SAFETY: Windows passes a valid `NMHDR` pointer for `WM_NOTIFY`.
                    let hdr = unsafe { &*hdr_ptr };
                    let action = if hdr.code == TCN_SELCHANGE {
                        shell
                            .dialog
                            .borrow()
                            .as_ref()
                            .filter(|dialog| dialog.tab_hwnd() == hdr.hwndFrom)
                            .map_or(DialogAction::None, DialogView::on_tab_sel_change)
                    } else if hdr.code == NM_CLICK || hdr.code == NM_RETURN {
                        let id = u16::try_from(hdr.idFrom & 0xFFFF).unwrap_or(0);
                        if id == dialog::ID_COLLAPSED_LINK || id == dialog::ID_GENERAL_LINK {
                            let link_ptr = ptr::with_exposed_provenance::<NMLINK>(lparam.0.cast_unsigned());
                            // SAFETY: `NM_CLICK`/`NM_RETURN` from `WC_LINK` passes an `NMLINK` structure.
                            let link = unsafe { &*link_ptr };
                            let len = link
                                .item
                                .szID
                                .iter()
                                .position(|&ch| ch == 0)
                                .unwrap_or(link.item.szID.len());
                            let link_id = String::from_utf16_lossy(&link.item.szID[..len]);
                            DialogView::on_link_click(&link_id)
                        } else {
                            DialogAction::None
                        }
                    } else {
                        DialogAction::None
                    };
                    shell.execute_dialog_action(action);
                    return LRESULT(0);
                }
            }
            WM_SIZE => {
                shell.on_resized();
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                let (new_dpi, suggested) = winui::decode_dpi_changed(wparam, lparam);
                shell.on_dpi_changed(new_dpi, suggested);
                return LRESULT(0);
            }
            WM_DISPLAYCHANGE => {
                if shell.mode.get() == Mode::Session && shell.full_screen.get() {
                    shell.refit_fullscreen(window);
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                if shell.on_close() {
                    // SAFETY: destroys our own live main window.
                    let _ = unsafe { DestroyWindow(window) };
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                shell.hwnd.set(HWND::default());
                // SAFETY: exits the main thread's message loop.
                unsafe { PostQuitMessage(0) };
                return LRESULT(0);
            }
            _ => {}
        }
    }
    // SAFETY: forwards unmodified messages to the default procedure.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// Receives the system menu commands and timer ticks of the application window.
fn native(message: Message) {
    if let Some(shell) = SHELL.with_borrow(Clone::clone) {
        shell.on_native(message);
    }
}

pub(crate) fn bar_paint() {
    if let Some(shell) = SHELL.with_borrow(Clone::clone)
        && let Some(bar) = shell.bar.borrow().as_ref()
    {
        bar.on_paint();
    }
}

pub(crate) fn bar_draw_item(item: &DRAWITEMSTRUCT) -> bool {
    SHELL
        .with_borrow(Clone::clone)
        .is_some_and(|shell| shell.bar.borrow().as_ref().is_some_and(|bar| bar.on_draw_item(item)))
}

fn execute_bar_action(shell: &Rc<Shell>, action: bar::Action) -> bool {
    match action {
        bar::Action::Pass => false,
        bar::Action::Handled => true,
        bar::Action::FocusOwner => {
            shell.focus_session();
            true
        }
        bar::Action::Restore => {
            shell.leave_full_screen();
            true
        }
        bar::Action::PullDown(point) => {
            shell.pull_down_session(Some(point));
            true
        }
        bar::Action::ShowInfo => {
            shell.show_connection_info();
            true
        }
        bar::Action::Minimize => {
            shell.minimize();
            true
        }
        bar::Action::ConfirmDisconnect => {
            shell.confirm_disconnect();
            true
        }
        bar::Action::PinResult { error, focus_owner } => {
            if let Some(message) = error {
                dialogs::message(shell, &message);
            }
            if focus_owner {
                shell.focus_session();
            }
            true
        }
    }
}

pub(crate) fn bar_command(id: u16, code: u16) {
    if let Some(shell) = SHELL.with_borrow(Clone::clone) {
        let action = shell
            .bar
            .borrow()
            .as_ref()
            .map_or(bar::Action::Pass, |bar| bar.on_command(id, code));
        let _ = execute_bar_action(&shell, action);
    }
}

pub(crate) fn bar_button_hover(index: Option<usize>) {
    if let Some(shell) = SHELL.with_borrow(Clone::clone)
        && let Some(bar) = shell.bar.borrow().as_ref()
    {
        bar.on_button_hover(index);
    }
}

pub(crate) fn bar_button_focus(index: usize, gained: bool) {
    if let Some(shell) = SHELL.with_borrow(Clone::clone)
        && let Some(bar) = shell.bar.borrow().as_ref()
    {
        bar.on_button_focus(index, gained);
    }
}

pub(crate) fn bar_key(vkey: u16) -> bool {
    let Some(shell) = SHELL.with_borrow(Clone::clone) else {
        return false;
    };
    let action = shell
        .bar
        .borrow()
        .as_ref()
        .map_or(bar::Action::Pass, |bar| bar.on_key(vkey));
    execute_bar_action(&shell, action)
}

pub(crate) fn bar_native(input: win::BarInput) -> bool {
    let Some(shell) = SHELL.with_borrow(Clone::clone) else {
        return false;
    };
    let result = shell.bar.borrow().as_ref().map(|bar| bar.input(input));
    match result {
        None => false,
        Some(Ok(action)) => execute_bar_action(&shell, action),
        Some(Err(error)) => {
            dialogs::message(&shell, &format!("The connection bar could not be manipulated: {error}"));
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;

    use super::*;

    #[test]
    fn apply_window_style_preserves_ws_disabled() {
        // oracle: Win32 modal ownership disables the owner window with WS_DISABLED; replacing GWL_STYLE must not clear it.
        let module = winui::instance().expect("module handle");
        // SAFETY: creates a hidden top-level test window owned by this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                SESSION_STYLE,
                0,
                0,
                100,
                100,
                None,
                None,
                Some(module),
                None,
            )
        }
        .expect("create test window");
        // SAFETY: disables our own test window to simulate an active modal owner.
        let _ = unsafe { EnableWindow(hwnd, false) };
        Shell::apply_window_style(hwnd, DIALOG_STYLE);
        // SAFETY: queries the updated style of our own live test window.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) }.cast_unsigned();
        let disabled = usize::try_from(WS_DISABLED.0).unwrap_or(0);
        // SAFETY: destroys our own test window before asserting.
        let _ = unsafe { DestroyWindow(hwnd) };
        assert_ne!(style & disabled, 0);
    }
}
