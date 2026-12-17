//! The browser window: the remote page fills a pixel surface, and keyboard and pointer input goes back to it.
//!
//! When the server agrees over the NOW-BROWSER channel, the window draws the tab strip and toolbar itself, as a layer
//! above the remote desktop, which is then the page alone. Otherwise the server draws them into the remote desktop,
//! and the window only shows the session. A status line floats over it while it is not connected, and the questions
//! pages ask float over the page in a card when the server hands them over.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp_input::{Database, MouseButton as RdpButton, MousePosition, Operation, WheelRotations};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use rustolonia::pixel_surface::{
    Cursor, Interpolation, MouseButton, PixelFormat, Placement, PointerInput, PointerKind, SurfaceMetrics,
};
use rustolonia::{
    AppScope, Border, Color, Paint, Panel, PixelSurface, SurfaceInput, TextBlock, Thickness, VerticalAlignment, Window,
};
use smallvec::SmallVec;

use crate::chrome::{Chrome, KeyOutcome, Mode, chrome_key};
use crate::keymap;
use crate::launch::Host;
use crate::now;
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

/// The chrome, the window whose title follows it, and the questions the window shows.
struct WindowChrome {
    chrome: Chrome,
    window: Option<Window>,
    title: String,
    prompts: Prompts,
    card: Option<Card>,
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
        let (id, choice, text) = picked;
        if let Some(request) = window.prompts.take(id) {
            let (decision, answer) = prompts::answer(&request, choice, text);
            tracing::info!(id, ?decision, "Answered a page's question");
            match &self.input {
                Some(input) => self.link.answer(input, id, decision, &answer),
                None => tracing::debug!(id, "The answer has no session to go to"),
            }
        }
        self.refresh_prompt(window)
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
    WINDOW_CHROME.set(Some(WindowChrome {
        chrome,
        window: None,
        title: title.to_owned(),
        prompts: Prompts::default(),
        card: Some(card),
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
                            now::Update::Chrome(granted) => {
                                let mode = if granted { Mode::Client } else { Mode::Server };
                                state.set_mode(&surface, window, mode)?;
                            }
                            now::Update::Gone => {
                                // The server takes back the questions it handed over.
                                window.prompts.clear();
                                state.set_mode(&surface, window, Mode::Server)?;
                            }
                            now::Update::Tab(tab) => window.chrome.tab(tab),
                            now::Update::Closed(id) => window.chrome.closed(id),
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
    state.draw(surface, window)?;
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
