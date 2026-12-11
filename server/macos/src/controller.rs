//! The single actor owning the shared desktop's RemoteApp state.
//!
//! Published applications outlive RDP connections; each connection rebuilds its window and surface state from the
//! applications that are still running.

use core::cmp::Reverse;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use ironrdp_dvc::encode_dvc_messages;
use ironrdp_egfx::pdu::PixelFormat;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp_pdu::window::{
    DesktopOrder, MonitoredDesktop, ShowState, WindowOrder, WindowOrderBody, WindowPoint, WindowSize, WindowState,
    WindowStyle, WindowingOrder,
};
use ironrdp_rail::{ExecutePdu, ExecuteResult, ExecuteResultPdu, RailPdu, SystemCommand};
use ironrdp_server::{
    EgfxServerMessage, GfxServerHandle, KeyboardEvent, MouseButton, MouseEvent, ServerEvent, WindowingOrders,
};
use ironrdp_svc::ChannelFlags;
use tokio::sync::{Semaphore, mpsc};
use tokio::time::Instant;
use tracing::{debug, info, trace, warn};

use crate::config::{Config, Publication};
use crate::keymap::mac_keycode;
use crate::native::{self, Bounds, Button, Capture, InputEvent, NativeWindow, Permissions, WindowAction};
use crate::test_pattern::{self, TestPattern};

/// Time after the last application window closes before the connection ends, as Windows RemoteApp does.
const LAST_WINDOW_GRACE: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Captures run on every n-th poll.
const CAPTURE_EVERY: u32 = 2;
/// Most bytes of window pixels in one graphics pipeline update, so a frame fits one uncompressed ZGFX segment.
const MAX_REGION_BYTES: usize = 60 * 1024;
/// Most windows tracked at once; further windows are ignored until others close.
const MAX_WINDOWS: usize = 64;
/// `WS_VISIBLE | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX`.
const STYLE_DOCUMENT: u32 = 0x10CF_0000;
/// `WS_VISIBLE | WS_POPUP`.
const STYLE_POPUP: u32 = 0x9000_0000;
/// `WS_EX_TOOLWINDOW | WS_EX_TOPMOST`.
const EX_STYLE_POPUP: u32 = 0x0000_0088;
/// `E_ACCESSDENIED`, reported when macOS privacy permissions are missing.
const RAW_ACCESS_DENIED: u32 = 0x8007_0005;
/// `E_INVALIDARG`, reported for launch arguments the server does not accept.
const RAW_INVALID_ARGUMENT: u32 = 0x8007_0057;

/// Messages delivered to the controller.
pub(crate) enum ControllerEvent {
    ServerEvents(mpsc::UnboundedSender<ServerEvent>),
    Rail {
        generation: u64,
        pdu: RailPdu,
    },
    Graphics {
        generation: u64,
        handle: Option<GfxServerHandle>,
    },
    Keyboard(KeyboardEvent),
    Mouse(MouseEvent),
    Disconnected {
        generation: u64,
    },
    Launched {
        generation: u64,
        request: ExecutePdu,
        alias: String,
        result: anyhow::Result<i32>,
    },
}

/// Connection generations: each accepted connection gets the next value.
pub(crate) static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn current_generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

struct RemoteWindow {
    native: NativeWindow,
    surface: Option<(u16, u32, u32)>,
    /// Pixels last sent, for damage detection.
    sent: Vec<u8>,
    /// Whether each horizontal strip of `sent` reached the client.
    valid: Vec<bool>,
    announced: bool,
}

#[derive(Default)]
struct PressedKeys(BTreeSet<u16>);

impl PressedKeys {
    fn record(&mut self, keycode: u16, pressed: bool) {
        if pressed {
            self.0.insert(keycode);
        } else {
            self.0.remove(&keycode);
        }
    }

    fn release_events(&self) -> Vec<InputEvent> {
        self.0
            .iter()
            .copied()
            .map(|keycode| InputEvent::Key {
                keycode,
                pressed: false,
            })
            .collect()
    }
}

pub(crate) struct Controller {
    config: Arc<Config>,
    tx: mpsc::Sender<ControllerEvent>,
    events: Option<mpsc::UnboundedSender<ServerEvent>>,
    generation: u64,
    rail_ready: bool,
    gfx: Option<GfxServerHandle>,
    permits: Arc<Semaphore>,
    /// Published applications started by clients, kept across connections.
    apps: HashMap<String, i32>,
    test_pattern: Option<TestPattern>,
    windows: BTreeMap<u32, RemoteWindow>,
    z_order: Vec<u32>,
    /// Document windows of published applications that have been on screen, across connections.
    shown_windows: BTreeSet<u32>,
    /// Active window last reported to the client.
    active_window: u32,
    desktop_hooked: bool,
    had_window: bool,
    grace_deadline: Option<Instant>,
    pressed_buttons: u8,
    pressed_keys: PressedKeys,
    high_surrogate: Option<u16>,
    pointer: (u16, u16),
    reported_missing_input: bool,
    poll_count: u32,
    desktop_size: (u16, u16),
}

impl Controller {
    pub(crate) fn new(config: Arc<Config>, tx: mpsc::Sender<ControllerEvent>) -> Self {
        Self {
            config,
            tx,
            events: None,
            generation: 0,
            rail_ready: false,
            gfx: None,
            permits: Arc::new(Semaphore::new(4)),
            apps: HashMap::new(),
            test_pattern: None,
            windows: BTreeMap::new(),
            z_order: Vec::new(),
            active_window: MonitoredDesktop::NO_ACTIVE_WINDOW,
            shown_windows: BTreeSet::new(),
            desktop_hooked: false,
            had_window: false,
            grace_deadline: None,
            pressed_buttons: 0,
            pressed_keys: PressedKeys::default(),
            high_surrogate: None,
            pointer: (0, 0),
            reported_missing_input: false,
            poll_count: 0,
            desktop_size: native::main_display_size(),
        }
    }

    pub(crate) async fn run(mut self, mut rx: mpsc::Receiver<ControllerEvent>) {
        let mut poll = tokio::time::interval(POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                event = rx.recv() => match event {
                    Some(event) => self.handle(event).await,
                    None => return,
                },
                _ = poll.tick() => self.poll().await,
            }
        }
    }

    async fn handle(&mut self, event: ControllerEvent) {
        match event {
            ControllerEvent::ServerEvents(sender) => self.events = Some(sender),
            ControllerEvent::Rail { generation, pdu } => {
                self.adopt(generation);
                if generation == self.generation {
                    self.on_rail(pdu).await;
                }
            }
            ControllerEvent::Graphics { generation, handle } => {
                self.adopt(generation);
                if generation == self.generation {
                    if let Some(handle) = &handle {
                        let (width, height) = self.desktop_size;
                        let mut gfx = handle.lock().expect("graphics pipeline lock poisoned");
                        gfx.set_output_dimensions(width, height);
                    }
                    self.gfx = handle;
                    for window in self.windows.values_mut() {
                        window.surface = None;
                        window.valid.clear();
                    }
                }
            }
            ControllerEvent::Keyboard(event) => self.on_keyboard(event),
            ControllerEvent::Mouse(event) => self.on_mouse(event),
            ControllerEvent::Disconnected { generation } => {
                if generation == self.generation {
                    info!(generation, "Client disconnected; published applications keep running");
                    self.reset_connection();
                }
            }
            ControllerEvent::Launched {
                generation,
                request,
                alias,
                result,
            } => self.on_launched(generation, request, alias, result),
        }
    }

    /// Switches to a newer connection, discarding state that belonged to the previous one.
    fn adopt(&mut self, generation: u64) {
        if generation > self.generation {
            self.generation = generation;
            self.reset_connection();
        }
    }

    fn reset_connection(&mut self) {
        for release in self.pressed_keys.release_events() {
            self.post(release);
        }
        for release in mouse_button_release_events(self.pressed_buttons, self.pointer) {
            self.post(release);
        }
        self.rail_ready = false;
        self.gfx = None;
        self.desktop_hooked = false;
        self.grace_deadline = None;
        self.windows.clear();
        self.z_order.clear();
        self.active_window = MonitoredDesktop::NO_ACTIVE_WINDOW;
        self.high_surrogate = None;
        self.reported_missing_input = false;
    }

    async fn on_rail(&mut self, pdu: RailPdu) {
        match pdu {
            RailPdu::Handshake(handshake) => {
                debug!(build = handshake.build_number, "RAIL client handshake");
                self.rail_ready = true;
            }
            RailPdu::ClientStatus(status) => debug!(flags = status.flags, "RAIL client status"),
            RailPdu::ClientSystemParameters(_) => {}
            RailPdu::Execute(request) => self.on_execute(request),
            RailPdu::Activate(activate) => {
                if activate.enabled {
                    self.apply_window_action(activate.window_id, WindowAction::Raise).await;
                }
            }
            RailPdu::SystemCommand(command) => {
                let action = match command.command {
                    SystemCommand::Close => WindowAction::Close,
                    SystemCommand::Minimize => WindowAction::Minimize,
                    SystemCommand::Restore => WindowAction::Restore,
                    SystemCommand::Maximize => WindowAction::Zoom,
                    other => {
                        warn!(?other, "Unsupported RAIL system command");
                        return;
                    }
                };
                self.apply_window_action(command.window_id, action).await;
            }
            RailPdu::WindowMove(window_move) => {
                let rect = window_move.rectangle;
                let (Ok(width), Ok(height)) = (
                    u32::try_from(i32::from(rect.right) - i32::from(rect.left)),
                    u32::try_from(i32::from(rect.bottom) - i32::from(rect.top)),
                ) else {
                    warn!(
                        window_id = window_move.window_id,
                        "Ignoring an inverted window move rectangle"
                    );
                    return;
                };
                if width == 0 || height == 0 {
                    warn!(
                        window_id = window_move.window_id,
                        "Ignoring an empty window move rectangle"
                    );
                    return;
                }
                // A window larger than the desktop serves no purpose and costs memory per frame.
                let bounds = Bounds {
                    x: i32::from(rect.left),
                    y: i32::from(rect.top),
                    width: width.min(u32::from(self.desktop_size.0)),
                    height: height.min(u32::from(self.desktop_size.1)),
                };
                self.apply_window_action(window_move.window_id, WindowAction::Move(bounds))
                    .await;
            }
            other => debug!(?other, "Ignoring RAIL PDU"),
        }
    }

    async fn apply_window_action(&mut self, window_id: u32, action: WindowAction) {
        if let Some(pattern) = self
            .test_pattern
            .as_mut()
            .filter(|_| window_id == test_pattern::WINDOW_ID)
        {
            match action {
                WindowAction::Raise => {}
                WindowAction::Move(bounds) => pattern.set_bounds(bounds),
                WindowAction::Minimize => pattern.set_minimized(true),
                WindowAction::Restore => pattern.set_minimized(false),
                WindowAction::Close => self.test_pattern = None,
                WindowAction::Zoom => pattern.set_bounds(Bounds {
                    x: 0,
                    y: 0,
                    width: u32::from(self.desktop_size.0),
                    height: u32::from(self.desktop_size.1),
                }),
            }
            return;
        }
        let Some(window) = self.windows.get(&window_id).map(|window| window.native.clone()) else {
            warn!(window_id, ?action, "RAIL request names an unknown window");
            return;
        };
        if let Err(error) = native::window_action(&window, action).await {
            warn!(window_id, ?action, %error, "Window control failed");
        }
    }

    fn on_execute(&mut self, request: ExecutePdu) {
        let alias = request.executable.trim_start_matches("||").to_owned();
        let Some(publication) = self.config.publications.get(&alias.to_ascii_lowercase()).cloned() else {
            warn!(alias, "Rejecting an unpublished application");
            self.send_execute_result(&request, ExecuteResult::NotInAllowlist, 0);
            return;
        };
        if !request.arguments.is_empty() || !request.working_directory.is_empty() || request.flags != 0 {
            warn!(alias, "Rejecting launch arguments, working directory, or flags");
            self.send_execute_result(&request, ExecuteResult::Fail, RAW_INVALID_ARGUMENT);
            return;
        }
        match publication {
            Publication::TestPattern => {
                if let Some(pattern) = &mut self.test_pattern {
                    pattern.set_minimized(false);
                    info!(alias, "Reusing the open test pattern window");
                } else {
                    self.test_pattern = Some(TestPattern::new());
                    info!(alias, "Opened the test pattern window");
                }
                self.send_execute_result(&request, ExecuteResult::Ok, 0);
            }
            Publication::Bundle(bundle_id) => {
                let permissions = Permissions::query();
                if !permissions.screen_capture {
                    warn!(
                        alias,
                        ?permissions,
                        "Refusing to launch without Screen Recording permission"
                    );
                    self.send_execute_result(&request, ExecuteResult::Fail, RAW_ACCESS_DENIED);
                    return;
                }
                let tx = self.tx.clone();
                let generation = self.generation;
                tokio::spawn(async move {
                    let result = native::launch(&bundle_id).await;
                    let _ = tx
                        .send(ControllerEvent::Launched {
                            generation,
                            request,
                            alias,
                            result,
                        })
                        .await;
                });
            }
        }
    }

    fn on_launched(&mut self, generation: u64, request: ExecutePdu, alias: String, result: anyhow::Result<i32>) {
        match result {
            Ok(pid) => {
                info!(alias, pid, "Launched published application");
                self.apps.insert(alias, pid);
                if generation == self.generation {
                    self.send_execute_result(&request, ExecuteResult::Ok, 0);
                }
            }
            Err(error) => {
                warn!(alias, %error, "Launch failed");
                if generation == self.generation {
                    self.send_execute_result(&request, ExecuteResult::Fail, 0);
                }
            }
        }
    }

    fn send_execute_result(&self, request: &ExecutePdu, result: ExecuteResult, raw_result: u32) {
        let pdu = RailPdu::ExecuteResult(ExecuteResultPdu {
            flags: request.flags,
            result,
            raw_result,
            executable: request.executable.clone(),
        });
        self.send_rail(pdu);
    }

    fn send_rail(&self, pdu: RailPdu) {
        let Some(events) = &self.events else {
            warn!("Server events are unavailable");
            return;
        };
        let payload = match ironrdp_core::encode_vec(&pdu) {
            Ok(payload) => payload,
            Err(error) => {
                warn!(%error, "Failed to encode RAIL PDU");
                return;
            }
        };
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            warn!("RAIL output is backlogged; dropping PDU");
            return;
        };
        let generation = self.generation;
        let (completion, written) = tokio::sync::oneshot::channel();
        let sent = events.send(ServerEvent::StaticChannelWithCompletion {
            name: ironrdp_pdu::gcc::ChannelName::from_static(&crate::rail::CHANNEL),
            payload,
            completion,
            permit,
            is_current: Box::new(move || current_generation() == generation),
        });
        if sent.is_err() {
            warn!("Server event loop is gone");
            return;
        }
        // The server cancels a write whose receiver is dropped before it starts.
        tokio::spawn(async move {
            if written.await.is_err() {
                warn!("RAIL PDU was discarded or failed");
            }
        });
    }

    fn on_keyboard(&mut self, event: KeyboardEvent) {
        let input = match event {
            KeyboardEvent::Pressed { code, extended } | KeyboardEvent::Released { code, extended } => {
                let pressed = matches!(event, KeyboardEvent::Pressed { .. });
                let Some(keycode) = mac_keycode(code, extended) else {
                    debug!(code, extended, "Unmapped scancode");
                    return;
                };
                InputEvent::Key { keycode, pressed }
            }
            KeyboardEvent::UnicodePressed(unit) | KeyboardEvent::UnicodeReleased(unit) => {
                let pressed = matches!(event, KeyboardEvent::UnicodePressed(_));
                if (0xD800..0xDC00).contains(&unit) {
                    if pressed {
                        self.high_surrogate = Some(unit);
                    }
                    return;
                }
                let (units, len) = if (0xDC00..0xE000).contains(&unit) {
                    let Some(high) = self.high_surrogate.filter(|_| pressed).or(self.high_surrogate) else {
                        warn!("Dropping an unpaired low surrogate");
                        return;
                    };
                    if !pressed {
                        self.high_surrogate = None;
                    }
                    ([high, unit], 2)
                } else {
                    ([unit, 0], 1)
                };
                InputEvent::Unicode { units, len, pressed }
            }
            KeyboardEvent::Synchronize(_) => return,
        };
        if let Some(pattern) = self.test_pattern.as_mut() {
            if pattern.is_focused() {
                pattern.on_key(input);
                return;
            }
        }
        self.post(input);
    }

    fn on_mouse(&mut self, event: MouseEvent) {
        let input = match event {
            MouseEvent::Move { x, y } => {
                self.pointer = (x, y);
                InputEvent::Move {
                    x: f64::from(x),
                    y: f64::from(y),
                }
            }
            MouseEvent::Button { x, y, button, pressed } => {
                self.pointer = (x, y);
                let button = match button {
                    MouseButton::Left => Button::Left,
                    MouseButton::Right => Button::Right,
                    MouseButton::Middle => Button::Middle,
                    _ => return,
                };
                InputEvent::Button {
                    x: f64::from(x),
                    y: f64::from(y),
                    button,
                    pressed,
                }
            }
            MouseEvent::VerticalScroll { value } => InputEvent::Scroll {
                vertical: i32::from(value),
                horizontal: 0,
            },
            MouseEvent::HorizontalScroll { value } => InputEvent::Scroll {
                vertical: 0,
                horizontal: i32::from(value),
            },
            _ => return,
        };
        let (x, y) = self.pointer;
        if let Some(pattern) = self.test_pattern.as_mut() {
            let hit = pattern.contains(i32::from(x), i32::from(y));
            if hit || matches!(input, InputEvent::Button { pressed: true, .. }) {
                pattern.set_focused(hit);
            }
            if hit {
                pattern.on_pointer(input);
                return;
            }
        }
        if let InputEvent::Button { pressed: true, .. } = input {
            if let Some(pid) = self
                .window_at(i32::from(x), i32::from(y))
                .map(|window| window.native.pid)
            {
                if let Err(error) = native::activate(pid) {
                    warn!(pid, %error, "Failed to activate the clicked application");
                }
            }
        }
        self.post(input);
    }

    fn window_at(&self, x: i32, y: i32) -> Option<&RemoteWindow> {
        self.z_order
            .iter()
            .filter_map(|id| self.windows.get(id))
            .find(|window| {
                let b = window.native.bounds;
                x >= b.x
                    && y >= b.y
                    && i64::from(x) < i64::from(b.x) + i64::from(b.width)
                    && i64::from(y) < i64::from(b.y) + i64::from(b.height)
            })
    }

    fn post(&mut self, input: InputEvent) {
        if let Err(error) = native::post_input(input, &mut self.pressed_buttons) {
            if !self.reported_missing_input {
                warn!(%error, "Input injection failed");
                self.reported_missing_input = true;
            }
        } else if let InputEvent::Key { keycode, pressed } = input {
            self.pressed_keys.record(keycode, pressed);
        }
    }

    async fn poll(&mut self) {
        self.apps.retain(|alias, pid| {
            let running = native::is_running(*pid);
            if !running {
                info!(alias, pid, "Published application exited");
            }
            running
        });
        if !self.rail_ready || self.events.is_none() {
            return;
        }

        let pids: Vec<i32> = self.apps.values().copied().collect();
        // Only a window once shown counts while off screen, as minimized; apps own many hidden windows.
        let listed = native::list_windows(&pids);
        self.shown_windows
            .retain(|id| listed.iter().any(|window| window.id == *id));
        self.shown_windows.extend(
            listed
                .iter()
                .filter(|window| !window.minimized && window.layer == 0)
                .map(|window| window.id),
        );
        let mut current: Vec<NativeWindow> = listed
            .into_iter()
            .filter(|window| !window.minimized || self.shown_windows.contains(&window.id))
            .collect();
        current.truncate(MAX_WINDOWS);
        if let Some(pattern) = &self.test_pattern {
            current.insert(0, pattern.native_window());
        }

        self.update_window_orders(&current);
        self.update_grace(!current.is_empty() || self.test_pattern.is_some());

        self.poll_count = self.poll_count.wrapping_add(1);
        if self.poll_count.is_multiple_of(CAPTURE_EVERY) {
            self.update_pixels().await;
        }
    }

    fn update_window_orders(&mut self, current: &[NativeWindow]) {
        let mut orders = Vec::new();
        if !self.desktop_hooked {
            orders.push(WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(
                MonitoredDesktop {
                    hooked: true,
                    ..MonitoredDesktop::default()
                },
            )));
            self.desktop_hooked = true;
        }

        let ids = topmost_first_window_ids(current);
        let removed: Vec<u32> = self.windows.keys().copied().filter(|id| !ids.contains(id)).collect();
        for id in removed {
            if let Some(window) = self.windows.remove(&id) {
                if let Some((surface, _, _)) = window.surface {
                    self.with_gfx(|gfx| {
                        gfx.delete_surface(surface);
                    });
                }
                orders.push(WindowingOrder::Window(WindowOrder {
                    window_id: id,
                    is_new: false,
                    body: WindowOrderBody::Deleted,
                }));
            }
        }

        let main_window = current.iter().find(|window| window.layer == 0).map(|window| window.id);
        for native in current {
            let entry = self.windows.entry(native.id).or_insert_with(|| RemoteWindow {
                native: native.clone(),
                surface: None,
                sent: Vec::new(),
                valid: Vec::new(),
                announced: false,
            });
            if entry.announced && entry.native == *native {
                continue;
            }
            let is_new = !entry.announced;
            entry.native = native.clone();
            entry.announced = true;
            let owner = (native.layer != 0)
                .then_some(main_window)
                .flatten()
                .filter(|id| *id != native.id);
            orders.push(window_state_order(native, is_new, owner));
        }

        let active = current
            .iter()
            .find(|window| !window.minimized)
            .map_or(MonitoredDesktop::NO_ACTIVE_WINDOW, |window| window.id);
        if ids != self.z_order || active != self.active_window {
            self.z_order = ids;
            self.active_window = active;
            orders.push(WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(
                MonitoredDesktop {
                    active_window_id: Some(active),
                    z_order: Some(self.z_order.clone()),
                    ..MonitoredDesktop::default()
                },
            )));
        }

        if orders.is_empty() {
            return;
        }
        let Some(events) = &self.events else { return };
        let (request, completion) = WindowingOrders::new(orders);
        if events.send(ServerEvent::WindowingOrders(request)).is_err() {
            warn!("Server event loop is gone");
        }
        tokio::spawn(async move {
            match completion.await {
                Ok(Ok(status)) => debug!(?status, "Window orders written"),
                Ok(Err(error)) => warn!(%error, "Window orders failed"),
                Err(_) => debug!("Window orders were discarded"),
            }
        });
    }

    fn update_grace(&mut self, any_window: bool) {
        if any_window {
            self.had_window = true;
            if self.grace_deadline.take().is_some() {
                info!("A window reappeared; keeping the connection");
            }
            return;
        }
        if !self.had_window {
            return;
        }
        match self.grace_deadline {
            None => {
                info!(
                    seconds = LAST_WINDOW_GRACE.as_secs(),
                    "Last application window closed; starting grace period"
                );
                self.grace_deadline = Some(Instant::now() + LAST_WINDOW_GRACE);
            }
            Some(deadline) if Instant::now() >= deadline => {
                info!("Grace period expired; disconnecting the client without ending applications");
                self.had_window = false;
                self.grace_deadline = None;
                if let Some(events) = &self.events {
                    let _ = events.send(ServerEvent::Disconnect(ErrorInfo::ProtocolIndependentCode(
                        ProtocolIndependentCode::RpcInitiatedDisconnect,
                    )));
                }
            }
            Some(_) => {}
        }
    }

    async fn update_pixels(&mut self) {
        if self
            .gfx
            .as_ref()
            .is_none_or(|gfx| !gfx.lock().expect("graphics pipeline lock poisoned").is_ready())
        {
            return;
        }
        let mut captures = Vec::new();
        if let Some(pattern) = &self.test_pattern {
            if !pattern.minimized() && self.windows.contains_key(&test_pattern::WINDOW_ID) {
                captures.push(pattern.render());
            }
        }
        let targets: Vec<(u32, u32, u32)> = self
            .windows
            .values()
            .filter(|window| window.native.id != test_pattern::WINDOW_ID && !window.native.minimized)
            .map(|window| {
                (
                    window.native.id,
                    window.native.bounds.width,
                    window.native.bounds.height,
                )
            })
            .collect();
        if !targets.is_empty() {
            match native::capture_windows(targets).await {
                Ok(native) => captures.extend(native),
                Err(error) => warn!(%error, "Window capture failed"),
            }
        }
        for capture in captures {
            self.present(capture);
        }
    }

    fn present(&mut self, capture: Capture) {
        let Some(window) = self.windows.get_mut(&capture.id) else {
            return;
        };
        let (Ok(width), Ok(height)) = (u16::try_from(capture.width), u16::try_from(capture.height)) else {
            return;
        };
        let Some(gfx) = self.gfx.clone() else { return };
        let mut gfx = gfx.lock().expect("graphics pipeline lock poisoned");

        let surface = match window.surface {
            Some((surface, w, h)) if (w, h) == (capture.width, capture.height) => surface,
            previous => {
                if let Some((surface, _, _)) = previous {
                    gfx.delete_surface(surface);
                }
                let Some(surface) = gfx.create_surface_with_format(width, height, PixelFormat::XRgb) else {
                    return;
                };
                gfx.map_surface_to_window(surface, u64::from(capture.id), capture.width, capture.height);
                window.surface = Some((surface, capture.width, capture.height));
                window.valid.clear();
                surface
            }
        };

        let row = usize::from(width) * 4;
        let rows_per_strip = (MAX_REGION_BYTES / row).max(1);
        let height_rows = usize::from(height);
        let strips = height_rows.div_ceil(rows_per_strip);
        if window.sent.len() != capture.bgrx.len() || window.valid.len() != strips {
            window.sent = vec![0; capture.bgrx.len()];
            window.valid = vec![false; strips];
        }
        let mut sent_any = false;
        for strip in 0..strips {
            let row_start = strip * rows_per_strip;
            let row_end = (row_start + rows_per_strip).min(height_rows);
            let range = row_start * row..row_end * row;
            if window.valid[strip] && window.sent[range.clone()] == capture.bgrx[range.clone()] {
                continue;
            }
            if gfx.should_backpressure() {
                break;
            }
            let region = ExclusiveRectangle {
                left: 0,
                top: u16::try_from(row_start).unwrap_or(u16::MAX),
                right: width,
                bottom: u16::try_from(row_end).unwrap_or(u16::MAX),
            };
            if let Err(error) = gfx.try_send_uncompressed_region(surface, &capture.bgrx[range.clone()], region, 0) {
                debug!(?error, "Window update deferred");
                break;
            }
            window.sent[range.clone()].copy_from_slice(&capture.bgrx[range]);
            window.valid[strip] = true;
            sent_any = true;
            trace!(window = capture.id, strip, "Sent window strip");
        }
        if sent_any {
            flush_gfx(&mut gfx, self.events.as_ref());
        }
    }

    fn with_gfx(&self, f: impl FnOnce(&mut ironrdp_egfx::server::GraphicsPipelineServer)) {
        if let Some(gfx) = &self.gfx {
            let mut gfx = gfx.lock().expect("graphics pipeline lock poisoned");
            f(&mut gfx);
            flush_gfx(&mut gfx, self.events.as_ref());
        }
    }
}

fn flush_gfx(
    gfx: &mut ironrdp_egfx::server::GraphicsPipelineServer,
    events: Option<&mpsc::UnboundedSender<ServerEvent>>,
) {
    let Some(channel_id) = gfx.channel_id() else { return };
    let output = gfx.drain_output();
    if output.is_empty() {
        return;
    }
    match encode_dvc_messages(channel_id, output, ChannelFlags::empty()) {
        Ok(messages) => {
            if let Some(events) = events {
                let _ = events.send(ServerEvent::Egfx(EgfxServerMessage::SendMessages { messages }));
            }
        }
        Err(error) => warn!(%error, "Failed to encode graphics pipeline output"),
    }
}

fn window_state_order(native: &NativeWindow, is_new: bool, owner: Option<u32>) -> WindowingOrder {
    let bounds = native.bounds;
    let offset = WindowPoint {
        x: bounds.x,
        y: bounds.y,
    };
    let size = WindowSize {
        width: bounds.width,
        height: bounds.height,
    };
    let rect = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: u16::try_from(bounds.width).unwrap_or(u16::MAX),
        bottom: u16::try_from(bounds.height).unwrap_or(u16::MAX),
    };
    let popup = native.layer != 0;
    WindowingOrder::Window(WindowOrder {
        window_id: native.id,
        is_new,
        body: WindowOrderBody::State(Box::new(WindowState {
            owner_window_id: Some(owner.unwrap_or(0)),
            style: Some(WindowStyle {
                style: if popup { STYLE_POPUP } else { STYLE_DOCUMENT },
                extended_style: if popup { EX_STYLE_POPUP } else { 0 },
            }),
            show_state: Some(if native.minimized {
                ShowState::Minimized
            } else {
                ShowState::Show
            }),
            title: Some(native.title.clone().unwrap_or_default()),
            client_offset: Some(offset),
            client_area_size: Some(size),
            window_offset: Some(offset),
            client_delta: Some(WindowPoint { x: 0, y: 0 }),
            window_size: Some(size),
            window_rects: Some(vec![rect.clone()]),
            visible_offset: Some(offset),
            visibility_rects: Some(vec![rect]),
            ..WindowState::default()
        })),
    })
}

fn topmost_first_window_ids(current: &[NativeWindow]) -> Vec<u32> {
    let mut windows: Vec<_> = current.iter().collect();
    windows.sort_by_key(|window| Reverse(window.layer));
    windows.into_iter().map(|window| window.id).collect()
}

fn mouse_button_release_events(pressed_buttons: u8, pointer: (u16, u16)) -> Vec<InputEvent> {
    let (x, y) = (f64::from(pointer.0), f64::from(pointer.1));
    [Button::Left, Button::Right, Button::Middle]
        .into_iter()
        .filter_map(|button| {
            (pressed_buttons & button.bit() != 0).then_some(InputEvent::Button {
                x,
                y,
                button,
                pressed: false,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: spec Apple Developer Documentation, NSWindow.Level §Discussion
    // oracle: spec MS-RDPERP §2.2.1.3.3.2.1 Actively Monitored Desktop
    // oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/backend-rdp/rdprail.c
    #[test]
    fn higher_level_windows_are_first_in_rail_z_order() {
        let windows = [window(1, 0), window(2, 25)];

        assert_eq!(topmost_first_window_ids(&windows), [2, 1]);
    }

    #[test]
    // oracle: scaffold
    fn pressed_key_state_generates_a_key_up_event() {
        let mut pressed = PressedKeys::default();
        pressed.record(0x38, true);

        assert_eq!(
            pressed.release_events(),
            vec![InputEvent::Key {
                keycode: 0x38,
                pressed: false,
            }]
        );
    }

    #[test]
    // oracle: scaffold
    fn pressed_mouse_buttons_generate_release_events() {
        assert_eq!(
            mouse_button_release_events(0b111, (12, 34)),
            vec![
                InputEvent::Button {
                    x: 12.0,
                    y: 34.0,
                    button: Button::Left,
                    pressed: false,
                },
                InputEvent::Button {
                    x: 12.0,
                    y: 34.0,
                    button: Button::Right,
                    pressed: false,
                },
                InputEvent::Button {
                    x: 12.0,
                    y: 34.0,
                    button: Button::Middle,
                    pressed: false,
                },
            ]
        );
    }

    fn window(id: u32, layer: i64) -> NativeWindow {
        NativeWindow {
            id,
            pid: 1,
            layer,
            bounds: Bounds {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            minimized: false,
            title: None,
        }
    }
}
