//! The browser window: the remote page fills a pixel surface, and keyboard and pointer input goes back to it.
//!
//! When the server agrees over the NOW-BROWSER channel, the window draws the tab strip and toolbar itself, as a layer
//! above the remote desktop, which is then the page alone. Otherwise the server draws them into the remote desktop,
//! and the window only shows the session. A status line floats over it while it is not connected, and the questions
//! pages ask float over the page in a card when the server hands them over, as do the status text, the find bar, the
//! downloads and the history menus.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp_input::{Database, MouseButton as RdpButton, MousePosition, Operation, WheelRotations};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use now_browser_pdu::{NowBrowserTabCommand as Command, NowBrowserTabCommandMsg};
use rustolonia::pixel_surface::{
    Cursor, Interpolation, MouseButton, PixelFormat, Placement, PointerInput, PointerKind, SurfaceMetrics,
};
use rustolonia::{
    AppScope, Border, Color, Paint, Panel, PixelSurface, SurfaceInput, TextBlock, Thickness, VerticalAlignment, Window,
    WindowState,
};
use smallvec::SmallVec;

use crate::chrome::{Chrome, KeyOutcome, Mode, TabMenu, TabMenuEntry, chrome_key};
use crate::keymap;
use crate::launch::Host;
use crate::now;
use crate::panels::{
    Corner, DownloadsPanel, FindBar, FindEvent, FullscreenHint, HistoryMenu, StatusBubble, history_entries,
};
use crate::prompts::{self, Card, Pick, Prompts};
use crate::session::{self, Event, Pointer};

/// The layers of the surface: the desktop, the chrome above it, and the server's pointer drawn over the desktop.
const DESKTOP: usize = 0;
const CHROME: usize = 1;
const POINTER: usize = 2;
/// How long a window size must hold before the desktop follows it, so a drag resizes once.
const RESIZE_SETTLE: Duration = Duration::from_millis(300);
/// How long after connecting the window waits for the server to take its chrome before showing the server's.
const CHROME_WAIT: Duration = Duration::from_secs(5);
/// How often the chrome's loading indicators step.
const CHROME_FRAME: Duration = Duration::from_millis(33);
/// How long the note that a page went fullscreen shows, as Chrome shows it.
const FULLSCREEN_HINT: Duration = Duration::from_secs(4);

/// Messages to the UI thread.
enum Message {
    Session(Event),
    Ready(RdpInputSender),
    Failed(String),
    /// What the server says on the NOW-BROWSER channel.
    Browser(now::Update),
    /// The server did not take the chrome in time.
    ChromeTimeout,
    /// Time for the chrome's next frame.
    Tick,
    /// Time to hide the fullscreen note this many notes ago.
    HideHint(u64),
    /// Puts the window in this state, which resizes it and so must not hold the window's state.
    WindowState(WindowState),
}

/// How the window starts.
#[derive(Clone, Copy)]
pub struct Options {
    /// Share the device's location with the session.
    pub share_location: bool,
    /// Offer to draw the chrome in the window.
    pub client_chrome: bool,
    /// Offer to show the questions pages ask in the window.
    pub client_prompts: bool,
}

thread_local! {
    /// The window's chrome, which lives on the UI thread like the toolkit it draws with.
    static WINDOW_CHROME: RefCell<Option<WindowChrome>> = const { RefCell::new(None) };
}

/// The chrome, the window whose title follows it, and what the window shows over the page.
struct WindowChrome {
    chrome: Chrome,
    window: Option<Window>,
    title: String,
    prompts: Prompts,
    card: Option<Card>,
    /// What the server leaves to the window.
    granted: now::Granted,
    /// Each tab's status text.
    status: BTreeMap<u32, String>,
    bubble: StatusBubble,
    find: FindBar,
    downloads: crate::panels::Downloads,
    downloads_panel: DownloadsPanel,
    /// Holds the find bar and the downloads.
    corner: Corner,
    history: HistoryMenu,
    /// The history request awaiting its answer, and the button whose menu it fills.
    history_request: Option<(u32, devolutions_browser_chrome::HistoryButton)>,
    last_request: u32,
    tab_menu: HistoryMenu,
    /// The tab whose menu is open.
    tab_menu_target: Option<TabMenu>,
    /// The connection of the active tab's page, shown from the lock or information icon.
    site_info: HistoryMenu,
    hint: FullscreenHint,
    /// The tab whose page is fullscreen, and the window state to go back to.
    fullscreen: Option<(u32, WindowState)>,
    /// Counts fullscreen notes, so a timer hides only its own.
    hints: u64,
}

fn with_chrome<R>(action: impl FnOnce(&mut WindowChrome) -> R) -> Option<R> {
    WINDOW_CHROME.with_borrow_mut(|chrome| chrome.as_mut().map(action))
}

#[derive(Default)]
struct State {
    surface: Option<PixelSurface>,
    metrics: SurfaceMetrics,
    desktop: (u32, u32),
    input: Option<RdpInputSender>,
    keyboard: Database,
    started: bool,
    /// What the session redirects, handed over when it starts.
    devices: Option<session::Devices>,
    pointer: Option<(u32, u32, u32, u32)>,
    mouse: (f64, f64),
    /// The rows at the top of the window the chrome takes, in device pixels; 0 while the server draws it.
    chrome_height: u32,
    /// The pointer is over the chrome, which shows its own cursor.
    over_chrome: bool,
    /// A button went down on the desktop, which takes the pointer until it comes up.
    desktop_capture: bool,
    /// Keys whose press the chrome took, so their release stays from the page too.
    chrome_keys: Vec<rustolonia::PhysicalKey>,
    link: now::Link,
    resizes: Option<mpsc::Sender<(u16, u16, u32)>>,
    /// The chrome needs frames for its animations.
    animating: Arc<AtomicBool>,
    /// The window's own messages, for timers.
    messages: Option<rustolonia::UiSender<Message>>,
}

impl State {
    fn send(&self, events: SmallVec<[FastPathInputEvent; 2]>) {
        if events.is_empty() {
            return;
        }
        if let Some(input) = &self.input
            && let Err(error) = input.try_send(RdpInputEvent::FastPath(events))
        {
            tracing::debug!(%error, "Dropped input the session could not take");
        }
    }

    /// The window's area the desktop shows in, in device pixels, below the chrome.
    fn desktop_area(&self) -> (u32, u32) {
        let (width, height) = self.metrics.physical_size();
        (width, height.saturating_sub(self.chrome_height))
    }

    /// Where a surface position in device-independent pixels falls on the remote desktop.
    fn desktop_position(&self, x: f64, y: f64) -> MousePosition {
        let (width, height) = self.desktop_area();
        let top = f64::from(self.chrome_height);
        let scale = |value: f64, offset: f64, physical: u32, desktop: u32| -> u16 {
            if physical == 0 || desktop == 0 {
                return 0;
            }
            let position = (value * self.metrics.scaling - offset) * f64::from(desktop) / f64::from(physical);
            // Clamped to the desktop, so the cast cannot truncate.
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped to the desktop"
            )]
            let position = position.clamp(0.0, f64::from(desktop - 1)) as u16;
            position
        };
        MousePosition {
            x: scale(x, 0.0, width, self.desktop.0),
            y: scale(y, top, height, self.desktop.1),
        }
    }

    /// The desktop size for the window's area below the chrome, and the scale factor to report with it.
    fn desktop_request(&self) -> (u16, u16, u32) {
        let (width, height) = desktop_size(self.desktop_area());
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "scaling is 1 to 4"
        )]
        let scale_factor = (self.metrics.scaling * 100.0).round() as u32;
        (width, height, scale_factor)
    }

    /// Places the desktop below the chrome and, while the window shows it, the chrome above.
    fn place(&mut self, surface: &PixelSurface, chrome: &mut Chrome) -> rustolonia::Result<()> {
        let scaling = self.metrics.scaling.max(0.1);
        let (width, _) = self.metrics.physical_size();
        chrome.resize(width, scaling);
        self.chrome_height = chrome.height();
        let top = f64::from(self.chrome_height) / scaling;
        if chrome.shown() {
            let (width, height) = chrome.size();
            surface.set_layer_pixels(CHROME, width, height, PixelFormat::Bgra8, chrome.snapshot())?;
            surface.place_layer(
                CHROME,
                Placement::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: f64::from(width) / scaling,
                    height: top,
                },
                Interpolation::None,
                1.0,
            )?;
        } else {
            surface.set_layer(CHROME, 0, 0, PixelFormat::Bgra8)?;
        }
        self.place_desktop(surface)?;
        self.place_pointer(surface)
    }

    /// Places the desktop in the window's area below the chrome.
    fn place_desktop(&self, surface: &PixelSurface) -> rustolonia::Result<()> {
        let top = f64::from(self.chrome_height) / self.metrics.scaling.max(0.1);
        surface.place_layer(
            DESKTOP,
            Placement::Rect {
                x: 0.0,
                y: top,
                width: self.metrics.width,
                height: (self.metrics.height - top).max(0.0),
            },
            Interpolation::None,
            1.0,
        )
    }

    /// Asks for the desktop the window's area now has room for.
    fn request_desktop(&self) {
        if let Some(resizes) = &self.resizes {
            let _ = resizes.send(self.desktop_request());
        }
    }

    /// Changes who draws the chrome, moving the desktop to match.
    fn set_mode(&mut self, surface: &PixelSurface, chrome: &mut WindowChrome, mode: Mode) -> rustolonia::Result<()> {
        if chrome.chrome.mode() == mode {
            return Ok(());
        }
        tracing::info!(?mode, "Chrome");
        if chrome.chrome.set_mode(mode) {
            if !chrome.chrome.shown() {
                self.over_chrome = false;
                self.chrome_keys.clear();
            }
            self.place(surface, &mut chrome.chrome)?;
            self.request_desktop();
        }
        self.refresh_prompt(chrome)?;
        self.retitle(chrome)
    }

    /// Shows what changed in the chrome, and names the window after the active tab.
    fn draw(&self, surface: &PixelSurface, chrome: &mut WindowChrome) -> rustolonia::Result<()> {
        if chrome.chrome.shown() {
            for (rect, pixels) in chrome.chrome.render() {
                surface.write_layer(
                    CHROME,
                    i32::try_from(rect.x).unwrap_or(i32::MAX),
                    i32::try_from(rect.y).unwrap_or(i32::MAX),
                    rect.width,
                    rect.height,
                    &pixels,
                    rect.width as usize * 4,
                )?;
            }
        }
        self.animating.store(chrome.chrome.animating(), Ordering::Release);
        self.retitle(chrome)
    }

    fn retitle(&self, chrome: &WindowChrome) -> rustolonia::Result<()> {
        let Some(window) = &chrome.window else {
            return Ok(());
        };
        match chrome.chrome.title().filter(|_| chrome.chrome.shown()) {
            Some(tab) => window.set_title(format!("{tab} - {}", chrome.title)),
            None => window.set_title(&chrome.title),
        }
    }

    /// Sends what the user did with the chrome to the server.
    fn send_commands(&self, commands: Vec<now_browser_pdu::NowBrowserTabCommandMsg>) {
        let Some(input) = &self.input else {
            return;
        };
        for command in commands {
            self.link.send(input, command);
        }
    }

    /// The top of the page, in device-independent pixels.
    fn page_top(&self) -> f64 {
        f64::from(self.chrome_height) / self.metrics.scaling.max(0.1)
    }

    /// Shows the active tab's status text, and keeps the find bar on its tab: another tab becoming active ends it.
    fn refresh_overlays(&self, window: &mut WindowChrome) -> rustolonia::Result<()> {
        let active = window.chrome.active_tab();
        let text = active
            .filter(|_| window.granted.status_text)
            .and_then(|tab| window.status.get(&tab))
            .map_or("", String::as_str);
        window.bubble.show(text)?;
        if let Some(tab) = window.find.tab()
            && Some(tab) != active
        {
            self.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::STOP_FINDING)]);
            window.find.close()?;
        }
        window.corner.place(self.page_top())
    }

    /// Opens the find bar on the active tab, finding what it holds again.
    fn open_find(&mut self, window: &mut WindowChrome) -> rustolonia::Result<()> {
        let (true, Some(tab)) = (window.granted.find, window.chrome.active_tab()) else {
            return Ok(());
        };
        // Keys held for the page come up there before the find bar takes the keyboard.
        let events = self.keyboard.release_all();
        self.send(events);
        window.find.open(tab)?;
        let query = window.find.query()?;
        if !query.is_empty() {
            self.send_commands(vec![
                NowBrowserTabCommandMsg::new(tab, Command::FIND)
                    .with_value(NowBrowserTabCommandMsg::FIND_FORWARD)
                    .with_text(query),
            ]);
        }
        Ok(())
    }

    /// Does what the user asked of the find bar.
    fn find_event(&self, window: &mut WindowChrome, event: FindEvent) -> rustolonia::Result<()> {
        let Some(tab) = window.find.tab() else {
            return Ok(());
        };
        tracing::debug!(tab, ?event, "Find in page");
        let find = |query: String, value: u32| {
            NowBrowserTabCommandMsg::new(tab, Command::FIND)
                .with_value(value)
                .with_text(query)
        };
        match event {
            FindEvent::Search(query) if query.is_empty() => {
                self.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::STOP_FINDING)]);
                window.find.found(0, 0)?;
            }
            FindEvent::Search(query) => self.send_commands(vec![find(query, NowBrowserTabCommandMsg::FIND_FORWARD)]),
            FindEvent::Next { forward } => {
                let query = window.find.query()?;
                if !query.is_empty() {
                    let way = if forward {
                        NowBrowserTabCommandMsg::FIND_FORWARD
                    } else {
                        0
                    };
                    self.send_commands(vec![find(query, NowBrowserTabCommandMsg::FIND_NEXT | way)]);
                }
            }
            FindEvent::Close => {
                self.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::STOP_FINDING)]);
                window.find.close()?;
                if let Some(surface) = &self.surface {
                    surface.focus()?;
                }
            }
        }
        Ok(())
    }

    /// Asks for the active tab's history behind `button`, whose menu opens once it arrives.
    fn request_history(&self, window: &mut WindowChrome, tab: u32, button: devolutions_browser_chrome::HistoryButton) {
        let Some(input) = &self.input else {
            return;
        };
        window.last_request = window.last_request.wrapping_add(1).max(1);
        window.history_request = Some((window.last_request, button));
        self.link.history(input, window.last_request, tab);
    }

    /// Shows the active tab's first question below the chrome, or hides the card, giving the keyboard back to the page
    /// once no question is left.
    fn refresh_prompt(&self, window: &mut WindowChrome) -> rustolonia::Result<()> {
        let WindowChrome {
            chrome, prompts, card, ..
        } = window;
        let Some(card) = card else {
            return Ok(());
        };
        let current = prompts.current(chrome.active_tab(), |tab| chrome.knows_tab(tab));
        let top = f64::from(self.chrome_height) / self.metrics.scaling.max(0.1);
        let hidden = current.is_none();
        if card.show(current, top)?
            && hidden
            && let Some(surface) = &self.surface
        {
            surface.focus()?;
        }
        Ok(())
    }

    /// Answers the question the card shows as `pick` says, and shows the next one.
    fn answer_prompt(&self, window: &mut WindowChrome, pick: Pick) -> rustolonia::Result<()> {
        let Some(picked) = window
            .card
            .as_ref()
            .map(|card| card.picked(pick))
            .transpose()?
            .flatten()
        else {
            return Ok(());
        };
        let (id, choice, typed) = picked;
        if let Some(request) = window.prompts.take(id) {
            let (decision, answer) = prompts::answer(&request, choice, typed);
            tracing::info!(id, ?decision, "Answered a page's question");
            match &self.input {
                Some(input) => self.link.answer(input, id, decision, &answer),
                None => tracing::debug!(id, "The answer has no session to go to"),
            }
        }
        self.refresh_prompt(window)
    }

    /// Takes the window fullscreen with tab `tab`'s page, hiding the chrome, and says so for a few seconds.
    fn enter_fullscreen(
        &mut self,
        surface: &PixelSurface,
        window: &mut WindowChrome,
        tab: u32,
        site: &str,
    ) -> rustolonia::Result<()> {
        let Some(frame) = window.window.clone() else {
            return Ok(());
        };
        if window.fullscreen.is_none() {
            let restore = frame.window_state().unwrap_or(WindowState::Normal);
            window.fullscreen = Some((tab, restore));
            self.set_window_state(WindowState::FullScreen);
        }
        tracing::info!(tab, "Page went fullscreen");
        if window.chrome.set_fullscreen(true) {
            self.over_chrome = false;
            self.chrome_keys.clear();
            self.place(surface, &mut window.chrome)?;
            self.request_desktop();
        }
        window.hints += 1;
        window.hint.show(Some(site))?;
        if let Some(messages) = self.messages.clone() {
            let hint = window.hints;
            std::thread::spawn(move || {
                std::thread::sleep(FULLSCREEN_HINT);
                let _ = messages.send(Message::HideHint(hint));
            });
        }
        Ok(())
    }

    /// Changes the window's state once the window's state is no longer held, as the change resizes it.
    fn set_window_state(&self, next: WindowState) {
        if let Some(messages) = &self.messages {
            let _ = messages.send(Message::WindowState(next));
        }
    }

    /// Puts the window back as it was before the page went fullscreen.
    fn leave_fullscreen(&mut self, surface: &PixelSurface, window: &mut WindowChrome) -> rustolonia::Result<()> {
        let Some((tab, restore)) = window.fullscreen.take() else {
            return Ok(());
        };
        tracing::info!(tab, "Page left fullscreen");
        window.hint.show(None)?;
        self.set_window_state(restore);
        if window.chrome.set_fullscreen(false) {
            self.place(surface, &mut window.chrome)?;
            self.request_desktop();
        }
        Ok(())
    }

    fn place_pointer(&self, surface: &PixelSurface) -> rustolonia::Result<()> {
        let Some((width, height, hotspot_x, hotspot_y)) = self.pointer.filter(|_| !self.over_chrome) else {
            return surface.place_layer(POINTER, Placement::Fill, Interpolation::None, 0.0);
        };
        let scaling = self.metrics.scaling.max(0.1);
        surface.place_layer(
            POINTER,
            Placement::Rect {
                x: self.mouse.0 - f64::from(hotspot_x) / scaling,
                y: self.mouse.1 - f64::from(hotspot_y) / scaling,
                width: f64::from(width) / scaling,
                height: f64::from(height) / scaling,
            },
            Interpolation::Default,
            1.0,
        )
    }
}

/// Finds the server to connect to, given the desktop size the window starts at.
pub type Connect = Box<dyn FnOnce((u16, u16)) -> anyhow::Result<Host> + Send>;

/// The smallest desktop the browser server draws.
const MIN_DESKTOP: (u32, u32) = (320, 240);

/// A desktop size both the browser server and the Display Control channel accept: at least 320 x 240, at most
/// 8192 on each side ([MS-RDPEDISP] 2.2.2.2.1), with an even width.
pub fn desktop_size((width, height): (u32, u32)) -> (u16, u16) {
    let clamp = |value: u32, min: u32| u16::try_from(value.clamp(min, 8192)).expect("clamped to 8192");
    (clamp(width, MIN_DESKTOP.0) & !1, clamp(height, MIN_DESKTOP.1))
}

/// Whether the surface has been laid out at a size worth starting a session at; the first sizes arrive before layout.
fn laid_out((width, height): (u32, u32)) -> bool {
    width >= MIN_DESKTOP.0 && height >= MIN_DESKTOP.1
}

/// Builds the window; the session starts once the surface knows its size.
pub fn build(
    scope: &AppScope,
    title: &str,
    icon: Option<&Path>,
    options: Options,
    connect: Connect,
) -> rustolonia::Result<()> {
    let state = Arc::new(Mutex::new(State {
        link: now::Link::new(
            if options.client_chrome {
                now::CHROME_CAPS
            } else {
                // Tab states still place questions over their tabs.
                now_browser_pdu::NowBrowserTabCaps::STATE
            },
            if options.client_prompts {
                now::PROMPT_CAPS
            } else {
                now_browser_pdu::NowBrowserPromptCaps::empty()
            },
            if options.client_chrome {
                now::DOWNLOAD_CAPS
            } else {
                now_browser_pdu::NowBrowserDownloadCaps::empty()
            },
        ),
        ..State::default()
    }));
    let mut chrome = Chrome::new(1280, 1.0).map_err(|error| {
        tracing::error!(error = format!("{error:#}"), "The chrome could not be drawn");
        rustolonia::Error::InvalidAsyncValue
    })?;
    if !options.client_chrome {
        chrome.set_mode(Mode::Server);
    }
    let card = {
        let state = Arc::clone(&state);
        let picked: Rc<dyn Fn(Pick)> = Rc::new(move |pick| {
            let state = state.lock().expect("window state lock poisoned");
            if let Some(Err(error)) = with_chrome(|window| state.answer_prompt(window, pick)) {
                tracing::warn!(%error, "The answer could not be sent");
            }
        });
        Card::new(scope, picked)?
    };
    let card_root = card.root().clone();
    let find = {
        let state = Arc::clone(&state);
        let events: Rc<dyn Fn(FindEvent)> = Rc::new(move |event| {
            let state = state.lock().expect("window state lock poisoned");
            if let Some(Err(error)) = with_chrome(|window| state.find_event(window, event)) {
                tracing::warn!(%error, "Find in page failed");
            }
        });
        FindBar::new(scope, events)?
    };
    let downloads_panel = {
        let state = Arc::clone(&state);
        let act: Rc<dyn Fn(u32, now_browser_pdu::NowBrowserDownloadAction)> = Rc::new(move |id, action| {
            let state = state.lock().expect("window state lock poisoned");
            tracing::info!(id, action = action.0, "Asked the server to act on a download");
            if let Some(input) = &state.input {
                state.link.download(input, id, action);
            }
        });
        DownloadsPanel::new(scope, act)?
    };
    let history = {
        let state = Arc::clone(&state);
        let picked: Rc<dyn Fn(i32)> = Rc::new(move |offset| {
            let state = state.lock().expect("window state lock poisoned");
            with_chrome(|window| {
                if let Some(tab) = window.chrome.active_tab() {
                    tracing::info!(tab, offset, "Going through the tab's history");
                    state.send_commands(vec![
                        NowBrowserTabCommandMsg::new(tab, Command::GO_TO_HISTORY_ENTRY)
                            .with_value(offset.cast_unsigned()),
                    ]);
                }
            });
        });
        HistoryMenu::new(scope, picked)?
    };
    let tab_menu = {
        let state = Arc::clone(&state);
        let picked: Rc<dyn Fn(i32)> = Rc::new(move |entry| {
            let state = state.lock().expect("window state lock poisoned");
            with_chrome(|window| {
                let entry = usize::try_from(entry)
                    .ok()
                    .and_then(|entry| TabMenuEntry::ALL.get(entry));
                if let (Some(entry), Some(menu)) = (entry, window.tab_menu_target.take()) {
                    tracing::info!(tab = menu.tab, ?entry, "Picked from a tab's menu");
                    state.send_commands(vec![entry.command(&menu)]);
                }
            });
        });
        HistoryMenu::new(scope, picked)?
    };
    // The connection summary is only read.
    let site_info = HistoryMenu::new(scope, Rc::new(|_| {}))?;
    let hint = FullscreenHint::new()?;
    let bubble = StatusBubble::new()?;
    let corner = Corner::new(&find, &downloads_panel)?;
    let (bubble_root, corner_root, hint_root) = (bubble.root().clone(), corner.root().clone(), hint.root().clone());
    WINDOW_CHROME.set(Some(WindowChrome {
        chrome,
        window: None,
        title: title.to_owned(),
        prompts: Prompts::default(),
        card: Some(card),
        granted: now::Granted::default(),
        status: BTreeMap::new(),
        bubble,
        find,
        downloads: crate::panels::Downloads::default(),
        downloads_panel,
        corner,
        history,
        history_request: None,
        last_request: 0,
        tab_menu,
        tab_menu_target: None,
        site_info,
        hint,
        fullscreen: None,
        hints: 0,
    }));
    let status = TextBlock::new()?;
    status.set_text("Starting the browser…")?;
    status.set_foreground(Some(Paint::from(Color::rgb(0xFF, 0xFF, 0xFF))))?;
    // The status floats over the surface, so showing or hiding it never resizes the desktop.
    let banner = Border::new()?;
    banner.set_child(&status)?;
    banner.set_padding(Thickness::uniform(8.0))?;
    banner.set_background(Some(Paint::from(Color::rgb(0, 0, 0))))?;
    banner.set_vertical_alignment(VerticalAlignment::Top)?;

    // Window sizes go to a thread that waits for them to settle before resizing the desktop.
    let (resizes, settled) = mpsc::channel::<(u16, u16, u32)>();
    {
        let state = Arc::clone(&state);
        std::thread::spawn(move || {
            while let Ok(mut size) = settled.recv() {
                while let Ok(newer) = settled.recv_timeout(RESIZE_SETTLE) {
                    size = newer;
                }
                let (width, height, scale_factor) = size;
                let state = state.lock().expect("window state lock poisoned");
                if let Some(input) = &state.input {
                    let _ = input.try_send(RdpInputEvent::Resize {
                        width,
                        height,
                        scale_factor,
                        physical_size: None,
                    });
                }
            }
        });
    }

    let messages = {
        let state = Arc::clone(&state);
        let status = status.clone();
        let banner = banner.clone();
        scope.channel(move |message: Message| -> rustolonia::Result<()> {
            if let Message::WindowState(next) = message {
                if let Some(frame) = with_chrome(|window| window.window.clone()).flatten() {
                    frame.set_window_state(next)?;
                }
                return Ok(());
            }
            let mut state = state.lock().expect("window state lock poisoned");
            let Some(surface) = state.surface.clone() else {
                return Ok(());
            };
            match message {
                Message::Ready(input) => state.input = Some(input),
                Message::Failed(reason) => {
                    status.set_text(&reason)?;
                    banner.set_visible(true)?;
                }
                Message::Browser(update) => {
                    with_chrome(|window| -> rustolonia::Result<()> {
                        match update {
                            now::Update::Joined(granted) => {
                                window.granted = granted;
                                let mode = if granted.chrome { Mode::Client } else { Mode::Server };
                                state.set_mode(&surface, window, mode)?;
                            }
                            now::Update::Gone => {
                                // The server takes back the questions it handed over, and the rest.
                                window.prompts.clear();
                                window.granted = now::Granted::default();
                                window.status.clear();
                                window.find.close()?;
                                window.downloads.clear();
                                window.downloads_panel.show(&window.downloads)?;
                                window.history_request = None;
                                state.leave_fullscreen(&surface, window)?;
                                state.set_mode(&surface, window, Mode::Server)?;
                            }
                            now::Update::StatusText { tab, text } => {
                                if text.is_empty() {
                                    window.status.remove(&tab);
                                } else {
                                    window.status.insert(tab, text);
                                }
                            }
                            now::Update::Found(found) => {
                                if window.find.tab() == Some(found.tab_id) {
                                    window.find.found(found.matches, found.active_ordinal)?;
                                }
                            }
                            now::Update::History(response) => {
                                tracing::debug!(request = response.request_id(), awaited = ?window.history_request, "History");
                                if let Some((id, button)) = window.history_request
                                    && id == response.request_id()
                                {
                                    window.history_request = None;
                                    match response.to_result() {
                                        Ok(()) => window
                                            .history
                                            .open(surface.control(), &history_entries(&response, button))?,
                                        Err(error) => tracing::debug!(%error, "The tab has no history to show"),
                                    }
                                }
                            }
                            now::Update::Download(download) => {
                                window.downloads.update(*download);
                                window.downloads_panel.show(&window.downloads)?;
                            }
                            now::Update::DownloadGone(id) => {
                                window.downloads.remove(id);
                                window.downloads_panel.show(&window.downloads)?;
                            }
                            now::Update::Tab(tab) => {
                                window.chrome.tab(tab);
                                // Another tab becoming active ends the fullscreen of the page that took it.
                                if let Some((shown, _)) = window.fullscreen
                                    && window.chrome.active_tab().is_some_and(|active| active != shown)
                                {
                                    state.leave_fullscreen(&surface, window)?;
                                }
                            }
                            now::Update::Closed(id) => {
                                window.status.remove(&id);
                                window.chrome.closed(id);
                                if window.fullscreen.is_some_and(|(tab, _)| tab == id) {
                                    state.leave_fullscreen(&surface, window)?;
                                }
                            }
                            now::Update::Fullscreen { tab, entered, origin } => {
                                if entered && window.granted.fullscreen && window.chrome.active_tab() == Some(tab) {
                                    state.enter_fullscreen(&surface, window, tab, &origin)?;
                                } else if !entered && window.fullscreen.is_some_and(|(shown, _)| shown == tab) {
                                    state.leave_fullscreen(&surface, window)?;
                                }
                            }
                            now::Update::Resync => window.chrome.forget_tabs(),
                            now::Update::Prompt(request) => {
                                tracing::info!(
                                    id = request.request_id,
                                    tab = request.context.tab_id,
                                    "A page asks a question"
                                );
                                window.prompts.add(*request);
                            }
                            now::Update::PromptGone(id) => {
                                window.prompts.take(id);
                            }
                        }
                        state.refresh_prompt(window)?;
                        state.refresh_overlays(window)?;
                        state.draw(&surface, window)
                    })
                    .transpose()?;
                }
                Message::ChromeTimeout => {
                    with_chrome(|window| -> rustolonia::Result<()> {
                        if window.chrome.mode() == Mode::Waiting {
                            tracing::info!("The server did not take the chrome; it draws its own");
                            state.set_mode(&surface, window, Mode::Server)?;
                        }
                        Ok(())
                    })
                    .transpose()?;
                }
                // Taken before the state is locked.
                Message::WindowState(_) => {}
                Message::HideHint(hint) => {
                    with_chrome(|window| {
                        if window.hints == hint {
                            window.hint.show(None)?;
                        }
                        rustolonia::Result::Ok(())
                    })
                    .transpose()?;
                }
                Message::Tick => {
                    with_chrome(|window| {
                        window.chrome.animate();
                        state.draw(&surface, window)
                    })
                    .transpose()?;
                }
                Message::Session(event) => match event {
                    Event::Connected => banner.set_visible(false)?,
                    Event::Ended(reason) => {
                        state.input = None;
                        status.set_text(&reason)?;
                        banner.set_visible(true)?;
                    }
                    Event::Frame {
                        desktop_width,
                        desktop_height,
                        x,
                        y,
                        width,
                        height,
                        pixels,
                    } => {
                        if state.desktop != (desktop_width, desktop_height) {
                            state.desktop = (desktop_width, desktop_height);
                            surface.set_layer(DESKTOP, desktop_width, desktop_height, PixelFormat::Bgra8)?;
                            // A layer is placed once it exists.
                            state.place_desktop(&surface)?;
                        }
                        let stride = usize::try_from(width).expect("u32 fits usize") * 4;
                        surface.write_layer(DESKTOP, x, y, width, height, &pixels, stride)?;
                    }
                    Event::Pointer(Some(Pointer {
                        width,
                        height,
                        hotspot_x,
                        hotspot_y,
                        pixels,
                    })) => {
                        surface.set_layer_pixels(POINTER, width, height, PixelFormat::Rgba8, &pixels)?;
                        state.pointer = Some((width, height, hotspot_x, hotspot_y));
                        if !state.over_chrome {
                            surface.set_cursor(Cursor::None)?;
                        }
                        state.place_pointer(&surface)?;
                    }
                    Event::Pointer(None) => {
                        state.pointer = None;
                        if !state.over_chrome {
                            surface.set_cursor(Cursor::Arrow)?;
                        }
                        state.place_pointer(&surface)?;
                    }
                    Event::PointerHidden => {
                        state.pointer = None;
                        if !state.over_chrome {
                            surface.set_cursor(Cursor::None)?;
                        }
                        state.place_pointer(&surface)?;
                    }
                },
            }
            Ok(())
        })
    };

    // The chrome's loading indicators move while a tab loads.
    {
        let animating = Arc::clone(&state.lock().expect("window state lock poisoned").animating);
        let messages = messages.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(CHROME_FRAME);
                if animating.load(Ordering::Acquire) && messages.send(Message::Tick).is_err() {
                    break;
                }
            }
        });
    }

    {
        let mut state = state.lock().expect("window state lock poisoned");
        state.resizes = Some(resizes);
        state.messages = Some(messages.clone());
        let chrome = (options.client_chrome || options.client_prompts).then(|| {
            let messages = messages.clone();
            let deliver: now::Deliver = Arc::new(move |update| {
                // Fails only once the window is gone.
                let _ = messages.send(Message::Browser(update));
            });
            (state.link.clone(), deliver)
        });
        state.devices = Some(session::Devices {
            // The clipboard opens here, on the UI thread, whose message loop serves it.
            #[cfg(windows)]
            clipboard: crate::devices::clipboard()
                .inspect_err(|error| tracing::warn!(error = format!("{error:#}"), "Clipboard redirection is off"))
                .ok(),
            location: options.share_location,
            chrome,
            ..session::Devices::default()
        });
    }

    let mut connect = Some(connect);
    let surface = {
        let state = Arc::clone(&state);
        scope.create_pixel_surface(move |input| {
            let mut state = state.lock().expect("window state lock poisoned");
            let Some(surface) = state.surface.clone() else {
                return Ok(false);
            };
            match input {
                SurfaceInput::Resize(metrics) => {
                    state.metrics = *metrics;
                    if !state.started && !laid_out(metrics.physical_size()) {
                        return Ok(true);
                    }
                    with_chrome(|window| state.place(&surface, &mut window.chrome)).transpose()?;
                    let (width, height, scale_factor) = state.desktop_request();
                    if !state.started {
                        state.started = true;
                        let connect = connect.take().expect("starts once");
                        let messages = messages.clone();
                        let mut devices = state.devices.take().unwrap_or_default();
                        let waits = devices.chrome.is_some();
                        // Read on the UI thread, whose keyboard layout is the one the user types with.
                        #[cfg(windows)]
                        {
                            devices.keyboard_layout = crate::devices::keyboard_layout();
                        }
                        std::thread::spawn(move || {
                            let started = connect((width, height)).and_then(|host| {
                                let session_messages = messages.clone();
                                session::start(&host, width, height, scale_factor, devices, move |event| {
                                    let connected = matches!(event, Event::Connected);
                                    // Fails only once the window is gone.
                                    let _ = session_messages.send(Message::Session(event));
                                    if connected && waits {
                                        let messages = session_messages.clone();
                                        std::thread::spawn(move || {
                                            std::thread::sleep(CHROME_WAIT);
                                            let _ = messages.send(Message::ChromeTimeout);
                                        });
                                    }
                                })
                            });
                            let _ = messages.send(match started {
                                Ok(input) => Message::Ready(input),
                                Err(error) => Message::Failed(format!("{error:#}")),
                            });
                        });
                    } else {
                        state.request_desktop();
                    }
                    Ok(true)
                }
                SurfaceInput::Pointer(pointer) => {
                    let taken = with_chrome(|window| chrome_pointer(&mut state, &surface, window, pointer))
                        .transpose()?
                        .unwrap_or(false);
                    if !taken {
                        pointer_input(&mut state, &surface, pointer)?;
                    }
                    Ok(true)
                }
                SurfaceInput::Key {
                    down,
                    key,
                    physical_key,
                    modifiers,
                    ..
                } => {
                    // Alt+F4 closes this window rather than the remote page.
                    if *physical_key == Some(rustolonia::PhysicalKey::F4) && modifiers.alt() {
                        return Ok(false);
                    }
                    // Escape leaves a page's fullscreen, and the page does not see it.
                    if *down && *key == Some(rustolonia::Key::Escape) {
                        let exited = with_chrome(|window| {
                            let tab = window.fullscreen.map(|(tab, _)| tab)?;
                            state.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::EXIT_FULLSCREEN)]);
                            Some(())
                        })
                        .flatten()
                        .is_some();
                        if exited {
                            return Ok(true);
                        }
                    }
                    if *down {
                        let found = with_chrome(|window| find_key(&mut state, window, *key, *modifiers))
                            .transpose()?
                            .unwrap_or(false);
                        if found {
                            return Ok(true);
                        }
                    }
                    let taken = with_chrome(|window| {
                        chrome_key_input(&mut state, &surface, window, *down, *key, *physical_key, *modifiers)
                    })
                    .transpose()?
                    .unwrap_or(false);
                    if taken {
                        return Ok(true);
                    }
                    let Some(scancode) = physical_key.and_then(keymap::scancode) else {
                        return Ok(false);
                    };
                    let operation = if *down {
                        Operation::KeyPressed(scancode)
                    } else {
                        Operation::KeyReleased(scancode)
                    };
                    let events = state.keyboard.apply([operation]);
                    state.send(events);
                    Ok(true)
                }
                // Keys carry the text: the server types them with the client's keyboard layout. The address field
                // takes typed text while it has focus.
                SurfaceInput::Text(text) => {
                    with_chrome(|window| {
                        if window.chrome.takes_keys() {
                            window.chrome.text(text);
                            state.draw(&surface, window)?;
                        }
                        rustolonia::Result::Ok(())
                    })
                    .transpose()?;
                    Ok(true)
                }
            }
        })?
    };
    surface.set_background(Some(0xFF20_2124))?;
    state.lock().expect("window state lock poisoned").surface = Some(surface.clone());

    let layers = Panel::new()?;
    layers.children()?.add(surface.control().clone())?;
    layers.children()?.add(banner)?;
    layers.children()?.add(bubble_root)?;
    layers.children()?.add(corner_root)?;
    layers.children()?.add(hint_root)?;
    layers.children()?.add(card_root)?;
    let window = Window::new()?;
    window.set_title(title)?;
    if let Some(icon) = icon {
        window.set_icon(icon.to_string_lossy())?;
    }
    window.set_width(1280.0)?;
    window.set_height(800.0)?;
    window.set_content(&layers)?;
    scope.mount(window.clone())?;
    with_chrome(|chrome| chrome.window = Some(window.clone()));
    // WebAuthn prompts are shown over the window; the session starts once the window is laid out, after this.
    let handle = scope.platform_handle(&window)?;
    if let Some(devices) = state.lock().expect("window state lock poisoned").devices.as_mut() {
        devices.window = handle;
    }
    surface.focus()?;
    Ok(())
}

/// Hands pointer input over the chrome, or that started there, to the chrome; returns whether it took it.
fn chrome_pointer(
    state: &mut State,
    surface: &PixelSurface,
    window: &mut WindowChrome,
    pointer: &PointerInput,
) -> rustolonia::Result<bool> {
    let chrome = &mut window.chrome;
    if !chrome.shown() {
        return Ok(false);
    }
    let scaling = state.metrics.scaling.max(0.1);
    let (x, y) = (pointer.x * scaling, pointer.y * scaling);
    let over = y < f64::from(chrome.height()) && pointer.kind != PointerKind::Exited;
    if state.desktop_capture || !(over || chrome.has_capture()) {
        if state.over_chrome {
            state.over_chrome = false;
            chrome.pointer_leave();
            surface.set_cursor(if state.pointer.is_some() {
                Cursor::None
            } else {
                Cursor::Arrow
            })?;
        }
        if pointer.kind == PointerKind::Pressed {
            state.desktop_capture = true;
            // A click on the page takes the keyboard back from the address field.
            if chrome.takes_keys() {
                chrome.blur();
            }
        } else if pointer.kind == PointerKind::Released || pointer.kind == PointerKind::CaptureLost {
            state.desktop_capture = [MouseButton::Left, MouseButton::Right, MouseButton::Middle]
                .into_iter()
                .any(|button| pointer.is_pressed(button));
        }
        state.draw(surface, window)?;
        return Ok(false);
    }
    if pointer.kind == PointerKind::Pressed && pointer.button == MouseButton::Right {
        // A secondary press on back or forward lists the history that way, and on a tab opens its menu.
        if let Some((tab, button)) = chrome.history_button(x, y).filter(|_| window.granted.history) {
            state.request_history(window, tab, button);
        } else if let Some(menu) = chrome.tab_menu(x, y) {
            let entries: Vec<(String, i32)> = TabMenuEntry::ALL
                .iter()
                .zip(0..)
                .map(|(entry, index)| (entry.label(menu.muted).to_owned(), index))
                .collect();
            window.tab_menu_target = Some(menu);
            window.tab_menu.open(surface.control(), &entries)?;
        }
        return Ok(true);
    }
    let typing = chrome.takes_keys();
    let commands = match (pointer.kind, pointer.button) {
        (PointerKind::Pressed, MouseButton::Left) => chrome.pointer_button(x, y, true),
        (PointerKind::Released, MouseButton::Left) => chrome.pointer_button(x, y, false),
        (PointerKind::CaptureLost, _) if chrome.has_capture() => chrome.pointer_button(x, y, false),
        (PointerKind::Moved | PointerKind::Entered | PointerKind::Pressed | PointerKind::Released, _) => {
            chrome.pointer_move(x, y);
            Vec::new()
        }
        _ => Vec::new(),
    };
    if !typing && chrome.takes_keys() {
        // Keys held for the page come up there before the address field takes the keyboard.
        let events = state.keyboard.release_all();
        state.send(events);
    }
    let cursor = match chrome.hit(x, y) {
        devolutions_browser_chrome::Hit::Address => Cursor::Ibeam,
        devolutions_browser_chrome::Hit::Button => Cursor::Hand,
        devolutions_browser_chrome::Hit::Background => Cursor::Arrow,
    };
    surface.set_cursor(cursor)?;
    if !state.over_chrome {
        state.over_chrome = true;
        state.place_pointer(surface)?;
    }
    state.send_commands(commands);
    if let Some(summary) = window.chrome.take_site_info() {
        window.site_info.open(surface.control(), &[(summary, 0)])?;
    }
    state.draw(surface, window)?;
    Ok(true)
}

/// Takes the keys of find in page: Ctrl+F opens the find bar, and F3 or Ctrl+G go to the next match, with Shift the
/// previous one. Returns whether it took the key, keeping it from the page.
fn find_key(
    state: &mut State,
    window: &mut WindowChrome,
    key: Option<rustolonia::Key>,
    modifiers: rustolonia::pixel_surface::Modifiers,
) -> rustolonia::Result<bool> {
    if !window.granted.find || modifiers.alt() {
        return Ok(false);
    }
    match key {
        Some(rustolonia::Key::F) if modifiers.control() => state.open_find(window)?,
        Some(rustolonia::Key::F3) if window.find.tab().is_some() => state.find_event(
            window,
            FindEvent::Next {
                forward: !modifiers.shift(),
            },
        )?,
        Some(rustolonia::Key::G) if modifiers.control() && window.find.tab().is_some() => state.find_event(
            window,
            FindEvent::Next {
                forward: !modifiers.shift(),
            },
        )?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// Hands a key to the chrome: the address field's editing while it has focus, and the browser's shortcuts. Returns
/// whether the chrome took it, keeping it from the page.
fn chrome_key_input(
    state: &mut State,
    surface: &PixelSurface,
    window: &mut WindowChrome,
    down: bool,
    key: Option<rustolonia::Key>,
    physical_key: Option<rustolonia::PhysicalKey>,
    modifiers: rustolonia::pixel_surface::Modifiers,
) -> rustolonia::Result<bool> {
    let chrome = &mut window.chrome;
    if !chrome.shown() {
        return Ok(false);
    }
    if !down {
        let held = physical_key.and_then(|physical| state.chrome_keys.iter().position(|&key| key == physical));
        if let Some(index) = held {
            state.chrome_keys.swap_remove(index);
            return Ok(true);
        }
        return Ok(chrome.takes_keys());
    }
    let typing = chrome.takes_keys();
    let outcome = match key.and_then(chrome_key) {
        Some(key) => chrome.key(
            key,
            devolutions_browser_chrome::Modifiers {
                ctrl: modifiers.control(),
                shift: modifiers.shift(),
                alt: modifiers.alt(),
                meta: modifiers.meta(),
            },
        ),
        // Other keys type text, which arrives on its own while the address field has focus.
        None if typing => KeyOutcome::Chrome(Vec::new()),
        None => KeyOutcome::Page,
    };
    match outcome {
        KeyOutcome::Page => return Ok(false),
        KeyOutcome::Chrome(commands) => state.send_commands(commands),
        KeyOutcome::Copy(text) => {
            #[cfg(windows)]
            if let Err(error) = crate::clip::set_text(&text) {
                tracing::warn!(%error, "The address could not be copied");
            }
            #[cfg(not(windows))]
            let _ = text;
        }
        KeyOutcome::Paste =>
        {
            #[cfg(windows)]
            if let Some(text) = crate::clip::text() {
                chrome.paste(&text);
            }
        }
    }
    if let Some(physical) = physical_key {
        state.chrome_keys.push(physical);
    }
    if !typing && chrome.takes_keys() {
        // Keys held for the page come up there before the address field takes the keyboard.
        let events = state.keyboard.release_all();
        state.send(events);
    }
    state.draw(surface, window)?;
    Ok(true)
}

fn pointer_input(state: &mut State, surface: &PixelSurface, pointer: &PointerInput) -> rustolonia::Result<()> {
    state.mouse = (pointer.x, pointer.y);
    let position = state.desktop_position(pointer.x, pointer.y);
    let button = match pointer.button {
        MouseButton::Left => Some(RdpButton::Left),
        MouseButton::Right => Some(RdpButton::Right),
        MouseButton::Middle => Some(RdpButton::Middle),
        MouseButton::X1 => Some(RdpButton::X1),
        MouseButton::X2 => Some(RdpButton::X2),
        _ => None,
    };
    let mut operations = vec![Operation::MouseMove(position)];
    match pointer.kind {
        PointerKind::Pressed => operations.extend(button.map(Operation::MouseButtonPressed)),
        PointerKind::Released => operations.extend(button.map(Operation::MouseButtonReleased)),
        PointerKind::Wheel => {
            // One notch is 120 units ([MS-RDPBCGR] 2.2.8.1.1.3.1.1.3).
            #[expect(clippy::cast_possible_truncation, reason = "clamped to i16")]
            let units = |notches: f64| (notches * 120.0).round().clamp(-32768.0, 32767.0) as i16;
            if pointer.delta_y != 0.0 {
                operations.push(Operation::WheelRotations(WheelRotations {
                    is_vertical: true,
                    rotation_units: units(pointer.delta_y),
                }));
            }
            if pointer.delta_x != 0.0 {
                operations.push(Operation::WheelRotations(WheelRotations {
                    is_vertical: false,
                    rotation_units: units(pointer.delta_x),
                }));
            }
        }
        // A lost capture means the buttons came up somewhere the surface did not see.
        PointerKind::CaptureLost => {
            let events = state.keyboard.release_all();
            state.send(events);
        }
        _ => {}
    }
    let events = state.keyboard.apply(operations);
    state.send(events);
    state.place_pointer(surface)
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: [MS-RDPEDISP] 2.2.2.2.1 takes even widths up to 8192 on each side; the browser server draws nothing
    // smaller than 320 x 240 (model::MIN_WIDTH / MIN_HEIGHT), and a surface below that has not been laid out yet
    // mutant: an odd width passed through, a size below the server's minimum requested, or a pre-layout size started
    #[test]
    fn desktop_sizes_fit_server_and_display_control() {
        assert_eq!(desktop_size((1281, 801)), (1280, 801));
        assert_eq!(desktop_size((10, 10)), (320, 240));
        assert_eq!(desktop_size((10_000, 9_000)), (8192, 8192));
        assert!(!laid_out((0, 0)));
        assert!(!laid_out((319, 800)));
        assert!(laid_out((320, 240)));
    }
}
