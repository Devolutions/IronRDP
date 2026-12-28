#![allow(clippy::print_stderr, clippy::print_stdout)] // allowed in this module only

use core::error::Error as _;
use core::num::NonZeroU32;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context as _;
use ironrdp::client::rail::{RailControlEvent, RailInputEvent};
use ironrdp::client::rdp::{
    AutoReconnectDecision, RDPEI_MAX_TOUCH_CONTACTS, RdpInputEvent, RdpInputSender, RdpOutputEvent, TextInputArea,
};
#[cfg(feature = "teams")]
use ironrdp::client::teams::overlay::TeamsVideoOverlay;
use ironrdp::rdpei::RdpeiInputState;
use ironrdp::rdpei::contact::{TouchFrameBuilder, TouchPhase};
use ironrdp_daemon::daemon::{Daemon, FrameOrigin, ResizeError};
use ironrdp_rail::pdu::{ActivatePdu, LocalMoveSizePdu, SystemCommand, SystemCommandPdu};
#[cfg(windows)]
use ironrdp_rail::pdu::{LanguageImeInfoPdu, LanguageProfileType, RailGuid};
use raw_window_handle::{DisplayHandle, HasDisplayHandle as _};
use smallvec::SmallVec;
use tracing::{debug, error, info, trace, warn};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, PhysicalPosition, PhysicalSize};
use winit::event::{self, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey, PhysicalKey};
use winit::window::{Cursor, CursorIcon, CustomCursor, Window, WindowAttributes};

use crate::keymap::{is_modifier, map_key_code};
use crate::rail::{RailWindows, bounded_window_size, window_point_to_desktop};

/// Emulated mouse operations kept while the session input queue is full; beyond this, moves are dropped.
const MAX_PENDING_TOUCH_MOUSE: usize = 256;

/// RAIL controls kept while the session input queue is full; beyond this, the oldest is dropped.
const MAX_PENDING_RAIL_INPUTS: usize = 64;

type WindowSurface = (Arc<Window>, softbuffer::Surface<DisplayHandle<'static>, Arc<Window>>);

/// Events delivered from the viewer-hosted RPC server to the window.
pub enum ViewerEvent {
    FrameAvailable,
    Shutdown,
}

/// Where local window input is sent.
enum InputTarget {
    Direct(RdpInputSender),
    Rpc(Arc<Daemon>),
}

/// A viewer application driven by the RDP client's native output events.
pub struct App {
    inner: RpcApp,
    #[cfg(target_os = "macos")]
    clipboard: Option<ironrdp_cliprdr_native::MacClipboard>,
}

/// A viewer application driven by a viewer-hosted RPC daemon.
pub struct RpcApp {
    input_target: InputTarget,
    frame_wakeup: Option<Arc<AtomicBool>>,
    context: softbuffer::Context<DisplayHandle<'static>>,
    initial_window_size: PhysicalSize<u32>,
    window: Option<WindowSurface>,
    buffer: Vec<u32>,
    buffer_size: (u16, u16),
    input_database: ironrdp::input::Database,
    last_size: Option<PhysicalSize<u32>>,
    resize_timeout: Option<Instant>,
    /// Where the last frame compared with the window came from; a new origin may bring another desktop size.
    rpc_frame_origin: Option<FrameOrigin>,
    /// Whether the user gave the window a size of its own. Until then, a session keeps the desktop size its client
    /// configured: a resize without a session is dropped and a new desktop is not compared with the window.
    size_chosen: bool,
    /// What the server's RDPEI channel accepts; touch is emulated as mouse input otherwise.
    rdpei_input_state: RdpeiInputState,
    touch_frames: TouchFrameBuilder,
    /// The touch point that drives the emulated mouse.
    mouse_touch: Option<u64>,
    /// Emulated mouse input from touch that waits for room in the session input queue.
    pending_touch_mouse: Vec<ironrdp::input::Operation>,
    /// Origin of the touch frame timestamps.
    touch_epoch: Instant,
    /// Whether the user requested closing the local desktop window for the active session.
    ///
    /// INVARIANT: set on `CloseRequested`, cleared on `Connected` and `AutoReconnected`, and read by `Terminated`.
    ///
    /// UNTESTED: `CloseRequested` sets `close_requested` and `Terminated` reads it on a running winit event loop.
    /// Keep `close_requested`, `Connected`, `AutoReconnected`, and `Terminated` wired together so close exits cleanly.
    close_requested: bool,
    /// RemoteApp mode: server windows open as local windows and no desktop window is shown.
    remote_app: bool,
    rail_windows: RailWindows,
    /// Activate and Close requests that wait for room in the session input queue, in order.
    pending_rail_inputs: std::collections::VecDeque<RailInputEvent>,
    /// Whether releasing every held key and button after a focus loss waits for room in the
    /// session input queue.
    release_pending: bool,
    /// Text the local input method committed, which waits for room in the session input queue:
    /// the input method already took the keys it was typed with.
    pending_ime_text: String,
    /// Where the server's focused edit control takes text, in the server's screen coordinates.
    text_input_area: Option<TextInputArea>,
    /// The RemoteApp window holding local keyboard focus.
    focused_rail_window: Option<u32>,
    /// The local keyboard layout the server last heard of, which RemoteApp windows report again
    /// when it changes.
    #[cfg(windows)]
    keyboard_layout: Option<u32>,
    /// The event loop thread's MMCSS registration while the session host raises the composition priority over
    /// RemoteApp auxiliary redirection; the thread presents the session frames.
    #[cfg(windows)]
    presentation_mmcss: Option<ironrdp::client::rdsredir::MmcssThread>,
    /// Teams call video drawn over the session image.
    ///
    /// UNTESTED: `draw` and the RemoteApp windows' `draw` composite the overlay after copying the session image, and
    /// `TeamsVideo` events and the events ending a connection request a redraw of the desktop and RemoteApp windows.
    /// Keep them wired together, or video freezes or stays on screen after its element is gone.
    #[cfg(feature = "teams")]
    teams_video: TeamsVideoOverlay,
}

impl App {
    /// Tags RemoteApp windows for WSLg's client plug-in with `provider`, the first field of WSLg's
    /// service ID, as msrdc does.
    #[must_use]
    pub fn with_server_window_tag(mut self, provider: Option<u32>) -> Self {
        self.inner.rail_windows.set_server_window_tag(provider);
        self
    }

    /// Lets RemoteApp windows take text from the local input method, which goes to the server as
    /// Unicode input instead of the keys typed into the input method.
    #[must_use]
    pub fn with_local_ime(mut self, enabled: bool) -> Self {
        self.inner.rail_windows.set_local_ime(enabled);
        self
    }

    /// Creates the viewer; with `remote_app`, each RemoteApp window opens as a local window
    /// instead of a desktop window.
    pub fn new(
        event_loop: &EventLoop<RdpOutputEvent>,
        input_event_sender: &RdpInputSender,
        initial_window_size: PhysicalSize<u32>,
        remote_app: bool,
    ) -> anyhow::Result<Self> {
        #[cfg(windows)]
        if remote_app {
            crate::rail::system_commands::set_sender(input_event_sender.clone());
        }
        let inner = RpcApp::new_inner(
            event_loop,
            InputTarget::Direct(input_event_sender.clone()),
            None,
            initial_window_size,
            remote_app,
        )?;
        Ok(Self {
            inner,
            #[cfg(target_os = "macos")]
            clipboard: None,
        })
    }

    /// Sets the top-left corner of the client desktop from the primary monitor's: pointer
    /// positions are relative to it, and RemoteApp window positions and Teams video placements
    /// to the primary monitor.
    #[must_use]
    pub fn with_desktop_origin(mut self, origin: (i32, i32)) -> Self {
        self.inner.rail_windows.set_desktop_origin(origin);
        #[cfg(feature = "teams")]
        self.inner.teams_video.set_desktop_origin(origin);
        self
    }

    /// Attaches a macOS clipboard bridge owned by the window event loop.
    #[cfg(target_os = "macos")]
    #[must_use]
    pub fn with_clipboard(mut self, clipboard: ironrdp_cliprdr_native::MacClipboard) -> Self {
        self.clipboard = Some(clipboard);
        self
    }
}

impl RpcApp {
    pub fn new(
        event_loop: &EventLoop<ViewerEvent>,
        daemon: Arc<Daemon>,
        frame_wakeup: Arc<AtomicBool>,
        initial_window_size: PhysicalSize<u32>,
    ) -> anyhow::Result<Self> {
        // RemoteApp windows need the client's RAIL output, which the RPC daemon does not expose.
        Self::new_inner(
            event_loop,
            InputTarget::Rpc(daemon),
            Some(frame_wakeup),
            initial_window_size,
            false,
        )
    }

    fn new_inner<T: 'static>(
        event_loop: &EventLoop<T>,
        input_target: InputTarget,
        frame_wakeup: Option<Arc<AtomicBool>>,
        initial_window_size: PhysicalSize<u32>,
        remote_app: bool,
    ) -> anyhow::Result<Self> {
        // SAFETY: We drop the softbuffer context right before the event loop is stopped, thus making this safe.
        // FIXME: This is not a sufficient proof and the API is actually unsound as-is.
        let display_handle = unsafe {
            core::mem::transmute::<DisplayHandle<'_>, DisplayHandle<'static>>(
                event_loop.display_handle().context("get display handle")?,
            )
        };
        let context = softbuffer::Context::new(display_handle)
            .map_err(|e| anyhow::anyhow!("unable to initialize softbuffer context: {e}"))?;

        let input_database = ironrdp::input::Database::new();
        Ok(Self {
            input_target,
            frame_wakeup,
            context,
            initial_window_size,
            window: None,
            buffer: Vec::new(),
            buffer_size: (0, 0),
            input_database,
            last_size: None,
            resize_timeout: None,
            rpc_frame_origin: None,
            size_chosen: false,
            rdpei_input_state: RdpeiInputState::default(),
            touch_frames: TouchFrameBuilder::new(RDPEI_MAX_TOUCH_CONTACTS),
            mouse_touch: None,
            pending_touch_mouse: Vec::new(),
            touch_epoch: Instant::now(),
            close_requested: false,
            remote_app,
            rail_windows: RailWindows::default(),
            pending_rail_inputs: std::collections::VecDeque::new(),
            release_pending: false,
            pending_ime_text: String::new(),
            text_input_area: None,
            focused_rail_window: None,
            // The connection advertised the layout active at startup in Client Core Data.
            #[cfg(windows)]
            keyboard_layout: crate::desktop::keyboard_layout(),
            #[cfg(windows)]
            presentation_mmcss: None,
            #[cfg(feature = "teams")]
            teams_video: TeamsVideoOverlay::default(),
        })
    }

    /// Whether `error` is a transport EOF, abort, reset, or broken pipe expected after a local close request.
    pub fn is_expected_shutdown_error(error: &ironrdp::session::SessionError) -> bool {
        use std::io::ErrorKind;

        let mut source = error.source();
        while let Some(err) = source {
            if let Some(io) = err.downcast_ref::<std::io::Error>()
                && matches!(
                    io.kind(),
                    ErrorKind::UnexpectedEof
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::ConnectionReset
                        | ErrorKind::BrokenPipe
                )
            {
                return true;
            }
            source = err.source();
        }
        false
    }

    fn touch_timestamp_us(&self) -> u64 {
        u64::try_from(self.touch_epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    /// Sends the touch frames gathered since the last call as one RDPEI touch event.
    fn send_touch_frames(&mut self) {
        let InputTarget::Direct(input_event_sender) = &self.input_target else {
            return;
        };
        // A suspended server keeps its contacts, so their frames wait for the resume.
        if !self.touch_frames.has_pending_frames() || self.rdpei_input_state.suspended {
            return;
        }
        // Frames stay pending while the queue is full, so no contact transition is lost.
        let Ok(permit) = input_event_sender.try_reserve() else {
            return;
        };
        let now_us = self.touch_timestamp_us();
        if let Some(event) = self.touch_frames.take_event(now_us) {
            permit.send(RdpInputEvent::Touch(event));
        }
    }

    /// Routes one touch point to RDPEI, or to the emulated mouse when the server does not accept touch.
    ///
    /// winit on Windows also reports pen input as touch points, with pressure but without hover, tilt,
    /// rotation or buttons, so pens drive RDPEI touch contacts here.
    fn handle_touch(&mut self, touch: event::Touch) {
        let Some((window, _)) = self.window.as_ref() else {
            return;
        };
        let position = desktop_position(window.inner_size(), self.buffer_size, touch.location);
        let phase = match touch.phase {
            event::TouchPhase::Started => TouchPhase::Started,
            event::TouchPhase::Moved => TouchPhase::Moved,
            event::TouchPhase::Ended => TouchPhase::Ended,
            event::TouchPhase::Cancelled => TouchPhase::Canceled,
        };

        // A touch point that started on the emulated mouse stays there, so its button is released.
        let rdpei = matches!(self.input_target, InputTarget::Direct(_)) && self.rdpei_input_state.touch;
        if rdpei && self.mouse_touch != Some(touch.id) {
            #[expect(clippy::as_conversions, reason = "casting a normalized f64 force to u32")]
            let pressure = touch.force.map(|force| (force.normalized() * 1024.0).round() as u32);
            let timestamp_us = self.touch_timestamp_us();
            self.touch_frames.push(
                touch.id,
                phase,
                i32::from(position.x),
                i32::from(position.y),
                pressure,
                timestamp_us,
            );
            return;
        }

        // The first touch point drives the left mouse button, the way Windows promotes touch to mouse.
        // Moves without a touching point move the pointer, which follows a hovering pen.
        {
            use ironrdp::input::{MouseButton, Operation};

            let operations: SmallVec<[Operation; 2]> = match (phase, self.mouse_touch) {
                (TouchPhase::Started, None) => {
                    self.mouse_touch = Some(touch.id);
                    smallvec::smallvec![
                        Operation::MouseMove(position),
                        Operation::MouseButtonPressed(MouseButton::Left)
                    ]
                }
                (TouchPhase::Moved, None) => smallvec::smallvec![Operation::MouseMove(position)],
                (TouchPhase::Moved, Some(primary)) if primary == touch.id => {
                    smallvec::smallvec![Operation::MouseMove(position)]
                }
                (TouchPhase::Ended | TouchPhase::Canceled, Some(primary)) if primary == touch.id => {
                    self.mouse_touch = None;
                    smallvec::smallvec![
                        Operation::MouseMove(position),
                        Operation::MouseButtonReleased(MouseButton::Left)
                    ]
                }
                _ => SmallVec::new(),
            };
            self.pending_touch_mouse.extend(operations);
        }
        // While the queue stays full, only the oldest pointer moves are dropped; button changes are kept.
        if MAX_PENDING_TOUCH_MOUSE < self.pending_touch_mouse.len()
            && let Some(index) = self
                .pending_touch_mouse
                .iter()
                .position(|operation| matches!(operation, ironrdp::input::Operation::MouseMove(_)))
        {
            self.pending_touch_mouse.remove(index);
        }
        self.send_touch_mouse();
    }

    /// Sends the emulated mouse input from touch, keeping it while the session input queue is full.
    fn send_touch_mouse(&mut self) {
        if !self.pending_touch_mouse.is_empty()
            && apply_and_send_fast_path_events(
                &self.input_target,
                &mut self.input_database,
                self.pending_touch_mouse.iter().cloned(),
            )
        {
            self.pending_touch_mouse.clear();
        }
    }

    /// Lifts every touch contact and the emulated mouse button, for when the window loses focus.
    fn release_touch(&mut self) {
        let now_us = self.touch_timestamp_us();
        self.touch_frames.cancel_all(now_us);
        self.send_touch_frames();
        if self.mouse_touch.take().is_some() {
            self.pending_touch_mouse
                .push(ironrdp::input::Operation::MouseButtonReleased(
                    ironrdp::input::MouseButton::Left,
                ));
            self.send_touch_mouse();
        }
    }

    fn send_resize_event(&mut self) {
        let Some(size) = self.last_size else {
            return;
        };
        // A minimized window has no client area.
        // The session keeps its size rather than shrinking to the smallest monitor the layout allows,
        // and the restored window's Resized event sends its size.
        //
        // UNTESTED: no automated test checks that minimizing sends no layout, so the server keeps its
        // desktop size instead of shrinking it to 200x200 and squeezing the windows on it.
        // It was checked by hand against a running server, since only a live winit window reports the
        // empty client area.
        // When changing this, check that minimizing logs no server resize, restoring resends the
        // window's size, and dragging the window to a new size still resizes the session.
        if size.width == 0 || size.height == 0 {
            return;
        }
        let Some((window, _)) = self.window.as_mut() else {
            return;
        };
        // The viewer window spans a single monitor, so the session gets one primary monitor at the
        // window DPI. A scale outside 100..=500 percent is clamped when the layout is encoded.
        #[expect(clippy::as_conversions, reason = "casting f64 to u32")]
        let scale_factor = (window.scale_factor() * 100.0).round() as u32;

        let width = u16::try_from(size.width).expect("reasonable width");
        let height = u16::try_from(size.height).expect("reasonable height");

        match &self.input_target {
            InputTarget::Direct(input_event_sender) => match input_event_sender.try_send(RdpInputEvent::Resize {
                width,
                height,
                scale_factor,
                // TODO: it should be possible to get the physical size here, however winit doesn't make it straightforward.
                // FreeRDP does it based on DPI reading grabbed via [`SDL_GetDisplayDPI`](https://wiki.libsdl.org/SDL2/SDL_GetDisplayDPI):
                // https://github.com/FreeRDP/FreeRDP/blob/ba8cf8cf2158018fb7abbedb51ab245f369be813/client/SDL/sdl_monitor.cpp#L250-L262
                // See also: https://github.com/rust-windowing/winit/issues/826
                physical_size: None,
            }) {
                Ok(()) => self.last_size = None,
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    self.resize_timeout = Some(Instant::now() + Duration::from_millis(10));
                }
                Err(_) => {
                    self.last_size = None;
                    warn!("Unable to enqueue resize event because the RDP session is closed");
                }
            },
            InputTarget::Rpc(daemon) => match daemon.try_resize(width, height, scale_factor) {
                Ok(()) => self.last_size = None,
                Err(ResizeError::Full) => self.resize_timeout = Some(Instant::now() + Duration::from_millis(10)),
                Err(ResizeError::NoSession) if self.size_chosen => {
                    trace!(width, height, "Deferring resize until a session is available");
                }
                Err(error) => {
                    self.last_size = None;
                    warn!(?error, "Unable to resize the RPC-backed RDP session");
                }
            },
        }
    }

    fn update_rpc_frame(&mut self) {
        let InputTarget::Rpc(daemon) = &self.input_target else {
            return;
        };
        let Some((frame, origin)) = daemon.current_frame_with_origin() else {
            return;
        };
        let (Some(width), Some(height)) = (
            NonZeroU32::new(u32::from(frame.width)),
            NonZeroU32::new(u32::from(frame.height)),
        ) else {
            return;
        };
        // A new session, or a fresh logon in one, is compared with the window once a window exists, so a frame that
        // arrives before the window does not use up the comparison. A resize that then fails needs no new comparison:
        // `Full` retries, and `Closed` or `NoSession` end this origin, so the next one is compared.
        //
        // UNTESTED: this wiring needs a winit window; `resize_for_new_session` holds the decision and is tested.
        if self.rpc_frame_origin != Some(origin)
            && let Some((window, _)) = &self.window
        {
            self.rpc_frame_origin = Some(origin);
            if let Some(size) = resize_for_new_session(
                self.size_chosen,
                self.last_size,
                window.inner_size(),
                PhysicalSize::new(width.get(), height.get()),
            ) {
                self.last_size = Some(size);
            }
        }
        self.update_frame(frame.pixels, width, height);
        if self.resize_timeout.is_none() {
            self.send_resize_event();
        }
    }

    fn update_frame(&mut self, buffer: Vec<u32>, width: NonZeroU32, height: NonZeroU32) {
        let Some((window, surface)) = self.window.as_mut() else {
            return;
        };
        trace!(?width, ?height, "Received RPC-backed image");
        self.buffer_size = (
            u16::try_from(width.get()).expect("frame width fits in u16"),
            u16::try_from(height.get()).expect("frame height fits in u16"),
        );
        self.buffer = buffer;
        surface.resize(width, height).expect("surface resize");
        window.request_redraw();
    }

    fn draw(&mut self) {
        if self.buffer.is_empty() {
            return;
        }
        let Some((_, surface)) = self.window.as_mut() else {
            return;
        };
        let mut sb_buffer = surface.buffer_mut().expect("surface buffer");
        sb_buffer.copy_from_slice(self.buffer.as_slice());
        #[cfg(feature = "teams")]
        self.teams_video.composite(&mut sb_buffer, self.buffer_size, None);
        sb_buffer.present().expect("buffer present");
    }
    fn on_about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.send_touch_frames();
        self.send_touch_mouse();
        self.send_pending_rail_input();
        self.send_ime_text();
        // Input that found the session input queue full is retried shortly, since draining the queue
        // does not wake the event loop.
        // Frames held for a suspended server wait for the resume event, which wakes the loop.
        let touch_pending = (self.touch_frames.has_pending_frames() && !self.rdpei_input_state.suspended)
            || !self.pending_touch_mouse.is_empty()
            || self.release_pending
            || !self.pending_rail_inputs.is_empty()
            || !self.pending_ime_text.is_empty();
        let touch_retry = touch_pending.then(|| Instant::now() + Duration::from_millis(10));
        let deadline = touch_retry.into_iter().chain(self.resize_deadline()).min();
        event_loop.set_control_flow(deadline.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    /// Sends a resize that is due and returns when the next one is.
    fn resize_deadline(&mut self) -> Option<Instant> {
        let timeout = self.resize_timeout?;
        if Instant::now() < timeout {
            return Some(timeout);
        }
        self.resize_timeout = None;
        self.send_resize_event();
        self.resize_timeout
    }

    fn on_resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.remote_app || self.window.is_some() {
            return;
        }
        let window_attributes = WindowAttributes::default()
            .with_title("IronRDP")
            .with_inner_size(self.initial_window_size);
        match event_loop.create_window(window_attributes) {
            Ok(window) => {
                let window = Arc::new(window);
                if matches!(&self.input_target, InputTarget::Rpc(_)) {
                    window.set_cursor_visible(false);
                }
                let surface = softbuffer::Surface::new(&self.context, Arc::clone(&window)).expect("surface");
                self.window = Some((window, surface));
            }
            Err(error) => {
                error!(%error, "Failed to create window");
                event_loop.exit();
            }
        }
    }

    fn on_window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        let Some((window, _)) = self.window.as_mut().filter(|(window, _)| window.id() == window_id) else {
            if let Some(rail_window_id) = self.rail_windows.find(window_id) {
                self.on_rail_window_event(rail_window_id, event);
            }
            return;
        };

        match event {
            WindowEvent::Resized(size) => {
                // The window opens at `initial_window_size`, and a minimized one has no client area, so neither is a
                // size the user chose.
                //
                // UNTESTED: winit reports `Resized` only for a live window; keep `size_chosen` set here and read by
                // `send_resize_event` and `update_rpc_frame`, so a desktop follows only a window the user sized.
                if size.width != 0 && size.height != 0 && size != self.initial_window_size {
                    self.size_chosen = true;
                }
                self.last_size = Some(size);
                self.resize_timeout = Some(Instant::now() + Duration::from_secs(1));
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                // The window moved to a monitor with another DPI, or the monitor DPI changed.
                // Send the layout again with the matching desktop scale factor; winit usually
                // follows with a `Resized` event, which refreshes the size within the same debounce.
                self.last_size = Some(window.inner_size());
                self.resize_timeout = Some(Instant::now() + Duration::from_secs(1));
            }
            WindowEvent::CloseRequested => {
                self.close_requested = true;
                match &self.input_target {
                    InputTarget::Direct(input_event_sender) => input_event_sender.request_graceful_close(),
                    InputTarget::Rpc(daemon) => {
                        let _ = daemon.disconnect();
                        daemon.shutdown();
                    }
                }
            }
            WindowEvent::DroppedFile(_) => {
                // TODO(#110): File upload
            }
            // WindowEvent::ReceivedCharacter(_) => {
            // Sadly, we can't use this winit event to send RDP unicode events because
            // of the several reasons:
            // 1. `ReceivedCharacter` event doesn't provide a way to distinguish between
            //    key press and key release, therefore the only way to use it is to send
            //    a key press + release events sequentially, which will not allow to
            //    handle long press and key repeat events.
            // 2. This event do not fire for non-printable keys (e.g. Control, Alt, etc.)
            // 3. This event fies BEFORE `KeyboardInput` event, so we can't make a
            //    reasonable workaround for `1` and `2` by collecting physical key press
            //    information first via `KeyboardInput` before processing `ReceivedCharacter`.
            //
            // However, all of these issues can be solved by updating `winit` to the
            // newer version.
            //
            // TODO(#376): Update winit
            // TODO(#376): Implement unicode input in native client
            // }
            input @ (WindowEvent::KeyboardInput { .. }
            | WindowEvent::ModifiersChanged(_)
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::MouseInput { .. }) => {
                if matches!(input, WindowEvent::CursorMoved { .. } | WindowEvent::MouseInput { .. })
                    && is_touch_or_pen_mouse_message()
                {
                    return;
                }
                let win_size = window.inner_size();
                let buffer_size = self.buffer_size;
                // The desktop window scales the session frame to its client area.
                let to_session =
                    |x: f64, y: f64| Some(desktop_position(win_size, buffer_size, PhysicalPosition::new(x, y)));
                forward_input_event(&self.input_target, &mut self.input_database, &input, &to_session);
            }
            WindowEvent::RedrawRequested => {
                self.draw();
            }
            WindowEvent::Touch(touch) => self.handle_touch(touch),
            WindowEvent::Focused(false) => self.release_touch(),
            WindowEvent::ActivationTokenDone { .. }
            | WindowEvent::Moved(_)
            | WindowEvent::Destroyed
            | WindowEvent::HoveredFile(_)
            | WindowEvent::HoveredFileCancelled
            | WindowEvent::Focused(true)
            | WindowEvent::Ime(_)
            | WindowEvent::CursorEntered { .. }
            | WindowEvent::CursorLeft { .. }
            | WindowEvent::PinchGesture { .. }
            | WindowEvent::PanGesture { .. }
            | WindowEvent::DoubleTapGesture { .. }
            | WindowEvent::RotationGesture { .. }
            | WindowEvent::TouchpadPressure { .. }
            | WindowEvent::AxisMotion { .. }
            | WindowEvent::ThemeChanged(_)
            | WindowEvent::Occluded(_) => {
                // ignore
            }
        }
    }

    fn handle_viewer_event(&mut self, event_loop: &ActiveEventLoop, event: ViewerEvent) {
        match event {
            ViewerEvent::FrameAvailable => {
                if let Some(frame_wakeup) = &self.frame_wakeup {
                    frame_wakeup.store(false, Ordering::Release);
                }
                self.update_rpc_frame();
            }
            ViewerEvent::Shutdown => event_loop.exit(),
        }
    }

    /// Registers the event loop thread, which presents the session frames, with MMCSS while the session host raises
    /// the composition priority.
    #[cfg_attr(
        not(windows),
        expect(clippy::unused_self, reason = "the priority is only adjusted on Windows")
    )]
    fn set_presentation_priority(&mut self, raised: bool) {
        #[cfg(windows)]
        {
            if !raised {
                self.presentation_mmcss = None;
            } else if self.presentation_mmcss.is_none() {
                use ironrdp::client::rdsredir::{MmcssThread, PRESENTATION_TASK};
                match MmcssThread::join(PRESENTATION_TASK) {
                    Ok(registration) => self.presentation_mmcss = Some(registration),
                    Err(error) => debug!(%error, "Unable to raise the presentation thread's priority"),
                }
            }
        }
        #[cfg(not(windows))]
        debug!(raised, "Not adjusting the presentation thread's priority off Windows");
    }

    /// Handles input and painting for a local RemoteApp window.
    fn on_rail_window_event(&mut self, rail_window_id: u32, event: WindowEvent) {
        match event {
            WindowEvent::RedrawRequested | WindowEvent::Resized(_) => {
                #[cfg(feature = "teams")]
                self.rail_windows
                    .draw(&self.teams_video, rail_window_id, &self.buffer, self.buffer_size);
                #[cfg(not(feature = "teams"))]
                self.rail_windows.draw(rail_window_id, &self.buffer, self.buffer_size);
            }
            WindowEvent::ScaleFactorChanged {
                mut inner_size_writer, ..
            } => {
                // A RemoteApp window maps the server's pixels 1:1, so it keeps its physical
                // size on a monitor with another DPI instead of the size winit would scale it to.
                if let Some(model) = self.rail_windows.model(rail_window_id)
                    && let (width, height) = bounded_window_size(model.width, model.height)
                    && let Err(error) = inner_size_writer.request_inner_size(PhysicalSize::new(width, height))
                {
                    debug!(%error, rail_window_id, "Unable to keep a RemoteApp window size");
                }
            }
            WindowEvent::CloseRequested => {
                // The server owns the window's lifetime and answers with a Deleted Window order.
                self.send_rail_input(RailInputEvent::SystemCommand(SystemCommandPdu {
                    window_id: rail_window_id,
                    command: SystemCommand::Close,
                }));
            }
            WindowEvent::Focused(focused) => {
                // Windows keeps a layout per app or thread, so focus may bring another one.
                #[cfg(windows)]
                if focused {
                    self.sync_keyboard_layout();
                }
                if focused {
                    self.focused_rail_window = Some(rail_window_id);
                    self.place_ime_area();
                } else if self.focused_rail_window == Some(rail_window_id) {
                    self.focused_rail_window = None;
                }
                self.send_rail_input(RailInputEvent::Activate(ActivatePdu {
                    window_id: rail_window_id,
                    enabled: focused,
                }));
                if !focused {
                    // Keys and buttons held when focus moves away would otherwise stay
                    // pressed on the server, because their release goes to another window.
                    self.release_pending = true;
                    self.send_pending_rail_input();
                }
            }
            // The local input method took this key; its text comes as a commit.
            WindowEvent::KeyboardInput { event, .. }
                if self.rail_windows.local_ime() && event.logical_key == Key::Named(NamedKey::Process) => {}
            WindowEvent::Ime(event::Ime::Commit(text)) => {
                self.send_pending_rail_input();
                self.pending_ime_text.push_str(&text);
                self.send_ime_text();
            }
            input if is_input_event(&input) => {
                // A layout switch reaches the server before the keys typed with it.
                #[cfg(windows)]
                if matches!(input, WindowEvent::KeyboardInput { .. }) {
                    self.sync_keyboard_layout();
                }
                // A pending release and committed text go out before any later input.
                self.send_pending_rail_input();
                self.send_ime_text();
                // A RemoteApp window shows its server rectangle 1:1 at the server position.
                let origin = self.rail_windows.session_origin(rail_window_id);
                let to_session = |x: f64, y: f64| origin.and_then(|origin| window_point_to_desktop(origin, x, y));
                forward_input_event(&self.input_target, &mut self.input_database, &input, &to_session);
            }
            _ => {}
        }
    }

    /// Moves or resizes a local window for the server (MS-RDPERP 3.2.5.2.7).
    ///
    /// At a Move/Size Start, as when an app with client-side decorations is dragged by its title
    /// bar, the local window manager runs its own move or size loop until the user lets go. The
    /// window's new place then goes back in a Client Window Move PDU, and the button release the
    /// loop took goes to the server, which needs it to end the move. At a Move/Size End, the
    /// window goes where the server puts it.
    fn on_local_move_size(&mut self, pdu: LocalMoveSizePdu) {
        let (x, y) = (i32::from(pdu.x), i32::from(pdu.y));
        if !pdu.is_start {
            if let Some(window) = self.rail_windows.local_window(pdu.window_id) {
                window.set_outer_position(PhysicalPosition::new(x, y));
            }
            self.rail_windows.set_origin(pdu.window_id, x, y);
            self.place_ime_area();
            return;
        }
        #[cfg(windows)]
        {
            let Some(window) = self.rail_windows.local_window(pdu.window_id) else {
                return;
            };
            let Some(rectangle) = win32::run_move_size_loop(&window, pdu.move_size_type) else {
                debug!(?pdu, "Unable to run a local move or resize");
                return;
            };
            self.rail_windows
                .set_origin(pdu.window_id, i32::from(rectangle.left), i32::from(rectangle.top));
            // The area stays where it is on the screen when the window holding it moves.
            self.place_ime_area();
            self.send_rail_input(RailInputEvent::WindowMove(ironrdp_rail::pdu::WindowMovePdu {
                window_id: pdu.window_id,
                rectangle,
            }));
            self.release_pending = true;
            self.send_pending_rail_input();
        }
        #[cfg(not(windows))]
        debug!(?pdu, x, y, "Local move and resize are only supported on Windows");
    }

    /// Reports a switch of the local keyboard layout to the server (MS-RDPERP 3.2.5.2.6.2), which
    /// reads scan codes with it.
    #[cfg(windows)]
    fn sync_keyboard_layout(&mut self) {
        let Some(layout) = crate::desktop::keyboard_layout() else {
            return;
        };
        if self.keyboard_layout.replace(layout) == Some(layout) {
            return;
        }
        debug!(layout = format_args!("{layout:08X}"), "Local keyboard layout changed");
        self.send_rail_input(RailInputEvent::LanguageImeInfo(LanguageImeInfoPdu {
            profile_type: LanguageProfileType::KeyboardLayout,
            language_id: u16::try_from(layout & 0xFFFF).expect("masked to 16 bits"),
            language_profile_clsid: RailGuid::NULL,
            profile_guid: RailGuid::NULL,
            keyboard_layout: layout,
        }));
    }

    /// Opens the local input method's windows at the server's focused edit control, over the
    /// RemoteApp window holding keyboard focus.
    ///
    /// The area is left in place when no remote edit control has focus, since the input method
    /// then has no composition to show.
    ///
    /// UNTESTED: that the input method's windows open at the area, which only a real input method
    /// over a real window shows.
    fn place_ime_area(&self) {
        if let (Some(area), Some(window_id)) = (self.text_input_area, self.focused_rail_window) {
            self.rail_windows.set_ime_cursor_area(window_id, area);
        }
    }

    /// Sends the text the local input method committed as Unicode keyboard events, keeping it while
    /// the session input queue is full.
    fn send_ime_text(&mut self) {
        if self.pending_ime_text.is_empty() {
            return;
        }
        let operations = self.pending_ime_text.chars().flat_map(|c| {
            [
                ironrdp::input::Operation::UnicodeKeyPressed(c),
                ironrdp::input::Operation::UnicodeKeyReleased(c),
            ]
        });
        if apply_and_send_fast_path_events(&self.input_target, &mut self.input_database, operations) {
            self.pending_ime_text.clear();
        }
    }

    /// Sends a RAIL control, or queues it behind earlier ones while the session input queue
    /// is full, so an Activate or Close is never lost to an input burst.
    fn send_rail_input(&mut self, event: RailInputEvent) {
        if MAX_PENDING_RAIL_INPUTS <= self.pending_rail_inputs.len() {
            debug!(?event, "Dropping the oldest pending RAIL input");
            self.pending_rail_inputs.pop_front();
        }
        self.pending_rail_inputs.push_back(event);
        self.send_pending_rail_input();
    }

    /// Sends the queued RAIL controls and the pending input release, in order, until the
    /// session input queue is full.
    ///
    /// UNTESTED: a pending control or release is retried from `on_about_to_wait` until it is
    /// sent, which needs a running event loop to exercise; keep it in the retry deadline there.
    fn send_pending_rail_input(&mut self) {
        let InputTarget::Direct(input_event_sender) = &self.input_target else {
            self.pending_rail_inputs.clear();
            self.release_pending = false;
            return;
        };
        while let Some(&event) = self.pending_rail_inputs.front() {
            match input_event_sender.try_send_rail_input(event) {
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => return,
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) | Ok(()) => {
                    self.pending_rail_inputs.pop_front();
                }
            }
        }
        if self.release_pending && release_all_input(&self.input_target, &mut self.input_database) {
            self.release_pending = false;
        }
    }

    /// Redraws the Teams call video: the desktop window, or the RemoteApp windows, which show the session image.
    #[cfg(feature = "teams")]
    fn request_teams_video_redraw(&self) {
        if let Some((window, _)) = &self.window {
            window.request_redraw();
        }
        self.rail_windows.request_redraw_all();
    }

    /// Applies a server pointer shape to every local window and shows the pointer.
    fn set_cursor(&mut self, cursor: Cursor) {
        if let Some((window, _)) = &self.window {
            window.set_cursor(cursor.clone());
            window.set_cursor_visible(true);
        }
        self.rail_windows.set_cursor(cursor);
    }

    fn handle_output_event(&mut self, event_loop: &ActiveEventLoop, event: RdpOutputEvent) {
        #[cfg(feature = "teams")]
        if ironrdp::client::teams::overlay::ends_elements(&event) && self.teams_video.clear() {
            self.request_teams_video_redraw();
        }
        match event {
            RdpOutputEvent::Authentication { .. } => {}
            RdpOutputEvent::Connected => {
                self.close_requested = false;
                info!("RDP session connected");
            }
            RdpOutputEvent::MonitorLayout(monitors) => {
                debug!(monitor_count = monitors.len(), "Received remote monitor layout");
            }
            RdpOutputEvent::MonitorLayoutRejected => {
                warn!("The server cannot accept the requested monitor layout");
            }
            RdpOutputEvent::LoginComplete => info!("RDP login complete"),
            // The viewer sends absolute pointer events only, so no input depends on these flags.
            RdpOutputEvent::ServerInputFlags(_) => {}
            // The window follows the desktop image, which carries its own size.
            RdpOutputEvent::DesktopSize(_) => {}
            RdpOutputEvent::RemoteSessionId(session_id) => debug!(session_id, "Remote session ID"),
            RdpOutputEvent::PostLogonDisplayRedraw => info!("Requested post-logon display redraw"),
            RdpOutputEvent::MalformedBitmapDisplayRedraw => {
                warn!("Requested display redraw after discarding a malformed bitmap update");
            }
            RdpOutputEvent::Image { buffer, width, height } => {
                trace!(width = ?width, height = ?height, "Received image with size");
                self.buffer_size = (width.get(), height.get());
                self.buffer = buffer;
                if let Some((window, surface)) = self.window.as_mut() {
                    trace!(window_physical_size = ?window.inner_size(), "Drawing image to the window with size");
                    surface
                        .resize(NonZeroU32::from(width), NonZeroU32::from(height))
                        .expect("surface resize");
                    window.request_redraw();
                }
                self.rail_windows.request_redraw_all();
            }
            RdpOutputEvent::ConnectionFailure(error) => {
                error!(?error);
                eprintln!("Connection error: {}", error.report().with_locations());
                // TODO set proc_exit::sysexits::PROTOCOL_ERR.as_raw());
                event_loop.exit();
            }
            RdpOutputEvent::Terminated(result) => {
                let _exit_code = match result {
                    Ok(reason) => {
                        println!("Terminated gracefully: {reason}");
                        proc_exit::sysexits::OK
                    }
                    Err(error) => {
                        if self.close_requested && Self::is_expected_shutdown_error(&error) {
                            println!(
                                "Terminated gracefully: {}",
                                ironrdp::session::GracefulDisconnectReason::UserInitiated
                            );
                            proc_exit::sysexits::OK
                        } else {
                            error!(?error);
                            eprintln!("Active session error: {}", error.report().with_locations());
                            proc_exit::sysexits::PROTOCOL_ERR
                        }
                    }
                };
                // TODO set exit_code.as_raw());
                event_loop.exit();
            }
            RdpOutputEvent::PointerHidden => {
                if let Some((window, _)) = &self.window {
                    window.set_cursor_visible(false);
                }
                self.rail_windows.set_cursor_visible(false);
            }
            RdpOutputEvent::PointerDefault => {
                self.set_cursor(Cursor::from(CursorIcon::default()));
            }
            RdpOutputEvent::PointerPosition { x, y } => {
                // A RemoteApp session has no single window the desktop position maps into.
                if let Some((window, _)) = &self.window
                    && let Err(error) = window.set_cursor_position(LogicalPosition::new(x, y))
                {
                    error!(?error, "Failed to set cursor position");
                }
            }
            RdpOutputEvent::PointerBitmap(pointer) => {
                debug!(width = ?pointer.width, height = ?pointer.height, "Received pointer bitmap");
                match CustomCursor::from_rgba(
                    pointer.bitmap_data.clone(),
                    pointer.width,
                    pointer.height,
                    pointer.hotspot_x,
                    pointer.hotspot_y,
                ) {
                    Ok(cursor) => self.set_cursor(Cursor::from(event_loop.create_custom_cursor(cursor))),
                    Err(error) => error!(?error, "Failed to set cursor bitmap"),
                }
            }
            RdpOutputEvent::DisplayResizeFallback(reason) => {
                warn!(
                    ?reason,
                    "Reconnecting because dynamic display resize could not complete"
                );
            }
            RdpOutputEvent::AutoReconnecting {
                attempt,
                maximum_attempts,
                response,
                ..
            } => {
                warn!(attempt, maximum_attempts, "Stopping unsupported automatic reconnect");
                let _ = response.send(AutoReconnectDecision::Stop);
            }
            RdpOutputEvent::AutoReconnected => {
                self.close_requested = false;
                info!("RDP session automatically reconnected");
            }
            RdpOutputEvent::LogonError(errors) => {
                debug!(?errors, "Server logon error notification");
            }
            RdpOutputEvent::KeyboardIndicators(indicators) => {
                debug!(?indicators, "Remote keyboard indicators");
            }
            RdpOutputEvent::KeyboardImeStatus(status) => debug!(?status, "Remote IME status"),
            RdpOutputEvent::PlaySound(sound) => {
                debug!(
                    duration_ms = sound.duration,
                    frequency_hz = sound.frequency,
                    "Server requested a beep"
                );
            }
            RdpOutputEvent::ServerStatus(status) => {
                debug!(
                    code = status.0,
                    description = status.description().unwrap_or("unknown status"),
                    "Server status"
                );
            }
            RdpOutputEvent::ServiceMessage(message) => {
                info!(%message, "RD Gateway service message");
            }
            RdpOutputEvent::UdpTransportConnected(connected) => {
                debug!(connected, "UDP transport status changed");
            }
            RdpOutputEvent::GatewayTransportUsed(used) => {
                debug!(used, "RD Gateway transport status updated");
            }
            RdpOutputEvent::NetworkCharacteristics {
                base_rtt_ms,
                bandwidth_kbps,
                average_rtt_ms,
            } => {
                debug!(
                    ?base_rtt_ms,
                    ?bandwidth_kbps,
                    average_rtt_ms,
                    "Network characteristics received"
                );
            }
            RdpOutputEvent::ServerRedirected { target } => {
                info!(%target, "Server redirected the connection");
            }
            RdpOutputEvent::RdpeiInputState(state) => {
                debug!(?state, "RDPEI input state changed");
                // The server dropped the contacts with the channel state, so they are forgotten unsent.
                // Suspension keeps them: their frames go out when the server resumes input.
                if !state.touch {
                    self.touch_frames.reset();
                }
                self.rdpei_input_state = state;
                self.send_touch_frames();
            }
            RdpOutputEvent::RailHandshake {
                handshake_ex_flags,
                initialization_message_count,
                queued_execute_count,
            } => {
                debug!(
                    ?handshake_ex_flags,
                    initialization_message_count, queued_execute_count, "RAIL static channel initialized"
                );
            }
            RdpOutputEvent::RailDesktopSynchronized { released_execute_count } => {
                debug!(
                    released_execute_count,
                    "RAIL queued input released after desktop synchronization"
                );
            }
            RdpOutputEvent::RailPostHandshakeQueueReleased { released_execute_count } => {
                debug!(
                    released_execute_count,
                    "RAIL queued input released after handshake fallback"
                );
            }
            RdpOutputEvent::RailExecuteResult(result) => {
                debug!(?result, "RAIL execute completed");
            }
            RdpOutputEvent::RailExecuteFailed { flags, reason, .. } => {
                warn!(flags, ?reason, "RAIL execute could not be processed");
            }
            RdpOutputEvent::RailApplicationId {
                window_id,
                application_id,
                process_id,
                process_image_name,
            } => {
                debug!(
                    window_id,
                    %application_id,
                    ?process_id,
                    ?process_image_name,
                    "RAIL application identity received"
                );
                self.rail_windows.set_app_id(window_id, &application_id);
            }
            RdpOutputEvent::RailControl(RailControlEvent::PowerDisplayRequest(pdu)) => {
                debug!(active = pdu.active, "RAIL power display request");
                keep_display_on(pdu.active);
            }
            RdpOutputEvent::RailControl(RailControlEvent::LocalMoveSize(pdu)) => self.on_local_move_size(pdu),
            RdpOutputEvent::RailControl(control) => {
                debug!(?control, "RAIL control received");
            }
            RdpOutputEvent::WindowingOrders(orders) => {
                if self.remote_app {
                    self.rail_windows.apply_orders(event_loop, &self.context, orders);
                    // The area stays where it is on the screen when the window holding it moves.
                    self.place_ime_area();
                } else {
                    debug!("Ignoring windowing orders outside RemoteApp mode");
                }
            }
            RdpOutputEvent::WindowSurfaceUpdates(updates) => {
                for update in updates {
                    self.rail_windows.apply_surface_update(
                        update.window_id,
                        (update.width, update.height),
                        &update.region,
                        &update.data,
                    );
                }
            }
            // Only produced when the client is built with `.with_desktop_updates()`, which the
            // viewer does not opt into: it always presents full-frame `Image` snapshots instead.
            RdpOutputEvent::DesktopUpdate(_) => {}
            #[cfg(feature = "teams")]
            RdpOutputEvent::TeamsVideo(event) => {
                trace!(?event, "Teams call video");
                if self.teams_video.apply(event) {
                    self.request_teams_video_redraw();
                }
            }
            // Only produced when Teams WebRTC redirection is offered, which needs the `teams` feature.
            #[cfg(not(feature = "teams"))]
            RdpOutputEvent::TeamsVideo(_) => {}
            // Only produced when the virtual desktop control channel is configured, which the viewer does not do.
            RdpOutputEvent::SwitchToLocalRequested => debug!("Cloud PC requested a switch to the local desktop"),
            RdpOutputEvent::LocalActionRequested(action) => debug!(?action, "Cloud PC requested a local action"),
            RdpOutputEvent::SwitchToCloudCompleted { hresult } => {
                debug!(hresult, "Cloud PC answered the switch to the cloud desktop")
            }
            RdpOutputEvent::VirtualDesktopSwitchUnavailable { version } => {
                debug!(
                    version,
                    "Cloud PC selected an unsupported virtual desktop control version"
                )
            }
            // Only produced when the Windows 365 redirection channels are enabled, which the viewer does not do.
            RdpOutputEvent::BatteryStatusRequested => debug!("Cloud PC requested the battery status"),
            RdpOutputEvent::PowerRequestsChanged { active } => debug!(active, "Cloud PC power requests changed"),
            RdpOutputEvent::ScreenCaptureReady => debug!("Cloud PC accepts screen capture uploads"),
            RdpOutputEvent::ScreenCaptureUploaded { capture_id } => debug!(?capture_id, "Screen capture uploaded"),
            RdpOutputEvent::ScreenCaptureSaved(result) => debug!(?result, "Cloud PC saved a screen capture"),
            // Only produced when the interactive Entra channel is enabled, which the viewer does not do; it has no
            // sign-in flow, so dropping the request reports the sign-in as cancelled.
            RdpOutputEvent::InteractiveEntraAuthRequested(request) => {
                debug!(?request, "Declining an interactive Entra sign-in request");
            }
            RdpOutputEvent::InteractiveEntraAuthCompleted { hresult } => {
                debug!(hresult, "Interactive Entra sign-in completed");
            }
            // Only produced when the MultiPoint persistence channels are configured, which the viewer does not do.
            RdpOutputEvent::MultipointSettingsChanged => debug!("MultiPoint session settings changed"),
            RdpOutputEvent::RemoteAssistance(event) => debug!(?event, "Remote Assistance event"),
            RdpOutputEvent::TextInputArea(area) => {
                trace!(?area, "Text input area changed");
                self.text_input_area = area;
                self.place_ime_area();
            }
            // The viewer leaves `UriRedirectionConfig::confirm` off: like Windows App, it opens a URI the `.rdp` file's
            // allow-list covers without asking, so the request only reports the launch.
            RdpOutputEvent::UriRedirectionRequested(request) => {
                debug!(request_id = request.request_id(), state = ?request.state(), "Session host asked to open a URI");
            }
            RdpOutputEvent::PresentationPriorityChanged { raised } => self.set_presentation_priority(raised),
        }
    }
}

impl ApplicationHandler<ViewerEvent> for RpcApp {
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.on_about_to_wait(event_loop);
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.on_resumed(event_loop);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: winit::window::WindowId, event: WindowEvent) {
        self.on_window_event(event_loop, window_id, event);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: ViewerEvent) {
        self.handle_viewer_event(event_loop, event);
    }
}

impl ApplicationHandler<RdpOutputEvent> for App {
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "macos")]
        if let Some(clipboard) = &mut self.clipboard {
            clipboard.poll();
        }

        self.inner.on_about_to_wait(event_loop);

        #[cfg(target_os = "macos")]
        if let Some(clipboard) = &self.clipboard {
            // Pasteboard changes and clipboard callbacks do not wake the window loop.
            // UNTESTED: The winit loop must wake for idle and active polls; verify its sleep behavior when changing this.
            match event_loop.control_flow() {
                ControlFlow::Poll => {}
                ControlFlow::Wait => event_loop.set_control_flow(ControlFlow::WaitUntil(clipboard_deadline(
                    Instant::now(),
                    clipboard.needs_poll(),
                    None,
                ))),
                ControlFlow::WaitUntil(deadline) => {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(clipboard_deadline(
                        Instant::now(),
                        clipboard.needs_poll(),
                        Some(deadline),
                    )));
                }
            }
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.inner.on_resumed(event_loop);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: winit::window::WindowId, event: WindowEvent) {
        self.inner.on_window_event(event_loop, window_id, event);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: RdpOutputEvent) {
        self.inner.handle_output_event(event_loop, event);
    }
}

#[cfg(target_os = "macos")]
fn clipboard_deadline(now: Instant, active: bool, existing: Option<Instant>) -> Instant {
    let interval = if active {
        Duration::from_millis(10)
    } else {
        Duration::from_millis(250)
    };
    existing.map_or(now + interval, |deadline| deadline.min(now + interval))
}

#[cfg(all(target_os = "macos", feature = "__test"))]
#[doc(hidden)]
pub fn test_clipboard_deadline(now: Instant, active: bool, existing: Option<Instant>) -> Instant {
    clipboard_deadline(now, active, existing)
}

/// Maps a window position onto the remote desktop, which the viewer stretches over the client area.
fn desktop_position(
    window_size: PhysicalSize<u32>,
    desktop_size: (u16, u16),
    position: PhysicalPosition<f64>,
) -> ironrdp::input::MousePosition {
    let scale = |position: f64, window: u32, desktop: u16| {
        let scaled = position / f64::from(window.max(1)) * f64::from(desktop);
        #[expect(clippy::as_conversions, reason = "casting a clamped f64 to u16")]
        let scaled = scaled.clamp(0.0, f64::from(desktop.saturating_sub(1))) as u16;
        scaled
    };
    ironrdp::input::MousePosition {
        x: scale(position.x, window_size.width, desktop_size.0),
        y: scale(position.y, window_size.height, desktop_size.1),
    }
}

/// Whether the mouse message being handled is one Windows synthesized from touch or pen input.
///
/// The viewer handles touch and pen through `WindowEvent::Touch`, so these duplicates are dropped.
#[cfg(windows)]
fn is_touch_or_pen_mouse_message() -> bool {
    // `MI_WP_SIGNATURE` in the message extra info marks mouse input promoted from touch or pen.
    const MI_WP_SIGNATURE: isize = 0xFF51_5700;
    const SIGNATURE_MASK: isize = 0xFFFF_FF00;

    // UNTESTED: winit dispatches mouse messages to the handler synchronously, so the extra info belongs to
    // the message being handled.
    // If touch input moves or clicks the remote mouse twice, check that winit still does so.
    // SAFETY: `GetMessageExtraInfo` has no preconditions.
    let extra_info = unsafe { windows::Win32::UI::WindowsAndMessaging::GetMessageExtraInfo() };
    extra_info.0 & SIGNATURE_MASK == MI_WP_SIGNATURE
}

#[cfg(not(windows))]
fn is_touch_or_pen_mouse_message() -> bool {
    false
}

/// Returns false when the session input queue is full and nothing was applied.
fn apply_and_send_fast_path_events(
    input_target: &InputTarget,
    input_database: &mut ironrdp::input::Database,
    operations: impl IntoIterator<Item = ironrdp::input::Operation>,
) -> bool {
    match input_target {
        InputTarget::Direct(input_event_sender) => {
            let permit = match input_event_sender.try_reserve() {
                Ok(permit) => permit,
                Err(tokio::sync::mpsc::error::TrySendError::Full(())) => return false,
                Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => return true,
            };
            let input_events = input_database.apply(operations);
            if !input_events.is_empty() {
                permit.send(RdpInputEvent::FastPath(input_events));
            }
            true
        }
        InputTarget::Rpc(daemon) => {
            let _ = daemon.input_operations(operations);
            true
        }
    }
}

/// Whether `forward_input_event` handles `event`.
fn is_input_event(event: &WindowEvent) -> bool {
    matches!(
        event,
        WindowEvent::KeyboardInput { .. }
            | WindowEvent::ModifiersChanged(_)
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::MouseInput { .. }
    )
}

/// Forwards the events `is_input_event` accepts: keyboard, modifier, pointer and wheel input
/// from a local window.
///
/// `to_session` maps a position in the window to session desktop coordinates, or rejects it.
fn forward_input_event(
    input_target: &InputTarget,
    input_database: &mut ironrdp::input::Database,
    event: &WindowEvent,
    to_session: &dyn Fn(f64, f64) -> Option<ironrdp::input::MousePosition>,
) {
    match event {
        WindowEvent::KeyboardInput { event, .. }
            if matches!(input_target, InputTarget::Direct(_)) && is_connection_bar_shortcut(input_database, event) =>
        {
            // Without the notify channel, the session drops the notification.
            if let InputTarget::Direct(input_event_sender) = input_target
                && let Err(error) = input_event_sender.try_send(RdpInputEvent::UiAutomationNotify)
            {
                debug!(%error, "Dropping the UI Automation notification");
            }
        }
        WindowEvent::KeyboardInput { event, .. } => {
            if let Some(operations) = keyboard_operations(event) {
                apply_and_send_fast_path_events(input_target, input_database, operations);
            }
        }
        WindowEvent::ModifiersChanged(modifiers) => {
            const SHIFT_LEFT: ironrdp::input::Scancode = ironrdp::input::Scancode::from_u8(false, 0x2A);
            const CONTROL_LEFT: ironrdp::input::Scancode = ironrdp::input::Scancode::from_u8(false, 0x1D);
            const ALT_LEFT: ironrdp::input::Scancode = ironrdp::input::Scancode::from_u8(false, 0x38);
            const LOGO_LEFT: ironrdp::input::Scancode = ironrdp::input::Scancode::from_u8(true, 0x5B);

            // NOTE: https://docs.rs/winit/0.30.12/src/winit/keyboard.rs.html#1737-1744
            //
            // We can’t use state.lshift_state(), state.lcontrol_state(), etc, because on some platforms such as
            // Linux, the modifiers change is hidden.
            //
            // > The exact modifier key is not used to represent modifiers state in the
            // > first place due to a fact that modifiers state could be changed without any
            // > key being pressed and on some platforms like Wayland/X11 which key resulted
            // > in modifiers change is hidden, also, not that it really matters.
            let state = modifiers.state();
            let operations = [
                (state.shift_key(), SHIFT_LEFT),
                (state.control_key(), CONTROL_LEFT),
                (state.alt_key(), ALT_LEFT),
                (state.super_key(), LOGO_LEFT),
            ]
            .map(|(pressed, scancode)| {
                if pressed {
                    ironrdp::input::Operation::KeyPressed(scancode)
                } else {
                    ironrdp::input::Operation::KeyReleased(scancode)
                }
            });
            apply_and_send_fast_path_events(input_target, input_database, operations);
        }
        WindowEvent::CursorMoved { position, .. } => {
            if let Some(position) = to_session(position.x, position.y) {
                apply_and_send_fast_path_events(
                    input_target,
                    input_database,
                    core::iter::once(ironrdp::input::Operation::MouseMove(position)),
                );
            }
        }
        WindowEvent::MouseWheel { delta, .. } => {
            // Each axis is `(raw delta, rotation units)`; line deltas are scaled to roughly match a
            // wheel notch, and the dead band applies to the raw delta.
            let axes = match *delta {
                event::MouseScrollDelta::LineDelta(delta_x, delta_y) => [
                    (f64::from(delta_x), f64::from(delta_x) * 100.),
                    (f64::from(delta_y), f64::from(delta_y) * 100.),
                ],
                event::MouseScrollDelta::PixelDelta(delta) => [(delta.x, delta.x), (delta.y, delta.y)],
            };
            let operations = [false, true]
                .into_iter()
                .zip(axes)
                .filter(|(_, (raw, _))| 0.001 < raw.abs())
                .map(|(is_vertical, (_, units))| {
                    ironrdp::input::Operation::WheelRotations(ironrdp::input::WheelRotations {
                        is_vertical,
                        #[expect(clippy::as_conversions, reason = "casting f64 to i16")]
                        rotation_units: units as i16,
                    })
                });
            apply_and_send_fast_path_events(input_target, input_database, operations);
        }
        WindowEvent::MouseInput { state, button, .. } => {
            if let Some(operation) = mouse_button_operation(*state, *button) {
                apply_and_send_fast_path_events(input_target, input_database, core::iter::once(operation));
            }
        }
        _ => {}
    }
}

/// Whether `event` presses Home while Ctrl and Alt are held: the shortcut with which Windows App activates its
/// connection bar and notifies the session over the UI Automation notify channel.
///
/// For a session the viewer drives itself, the key stays local, as Ctrl+Alt+Home does in the Remote Desktop clients,
/// so the session never sees Home pressed and ignores its release. The RPC daemon cannot forward the notification, so
/// its sessions get the key.
///
/// UNTESTED: winit key events cannot be built outside winit, so no test presses the shortcut.
fn is_connection_bar_shortcut(input_database: &ironrdp::input::Database, event: &event::KeyEvent) -> bool {
    const CONTROL_LEFT: ironrdp::input::Scancode = ironrdp::input::Scancode::from_u8(false, 0x1D);
    const ALT_LEFT: ironrdp::input::Scancode = ironrdp::input::Scancode::from_u8(false, 0x38);

    event.physical_key == PhysicalKey::Code(winit::keyboard::KeyCode::Home)
        && event.state == event::ElementState::Pressed
        // `ModifiersChanged` reports both modifiers as their left keys.
        && input_database.is_key_pressed(CONTROL_LEFT)
        && input_database.is_key_pressed(ALT_LEFT)
}

/// Releases every key and mouse button the session still holds pressed.
///
/// Returns false when the session input queue is full and nothing was released.
fn release_all_input(input_target: &InputTarget, input_database: &mut ironrdp::input::Database) -> bool {
    match input_target {
        InputTarget::Direct(input_event_sender) => {
            let permit = match input_event_sender.try_reserve() {
                Ok(permit) => permit,
                Err(tokio::sync::mpsc::error::TrySendError::Full(())) => return false,
                Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => return true,
            };
            let input_events = input_database.release_all();
            if !input_events.is_empty() {
                permit.send(RdpInputEvent::FastPath(input_events));
            }
            true
        }
        // The daemon tracks its own input state, and RemoteApp windows are not shown in RPC mode.
        InputTarget::Rpc(_) => true,
    }
}

/// Maps a key event to fast-path operations; modifiers are reported by `ModifiersChanged` instead.
fn keyboard_operations(event: &event::KeyEvent) -> Option<SmallVec<[ironrdp::input::Operation; 2]>> {
    let key_code = match event.physical_key {
        PhysicalKey::Code(key_code) => key_code,
        PhysicalKey::Unidentified(native_key_code) => {
            warn!(?native_key_code, "Unsupported physical key; ignored");
            return None;
        }
    };

    // `ModifiersChanged` is authoritative for these keys.
    if is_modifier(key_code) {
        return None;
    }

    let Some((scancode, release_only)) = map_key_code(key_code) else {
        warn!(?key_code, "Unsupported physical key; ignored");
        return None;
    };

    Some(match event.state {
        event::ElementState::Pressed => {
            smallvec::smallvec![ironrdp::input::Operation::KeyPressed(scancode)]
        }
        event::ElementState::Released if release_only => smallvec::smallvec![
            ironrdp::input::Operation::KeyPressed(scancode),
            ironrdp::input::Operation::KeyReleased(scancode),
        ],
        event::ElementState::Released => {
            smallvec::smallvec![ironrdp::input::Operation::KeyReleased(scancode)]
        }
    })
}

/// Maps a mouse button event to a fast-path operation.
fn mouse_button_operation(state: event::ElementState, button: event::MouseButton) -> Option<ironrdp::input::Operation> {
    let mouse_button = match button {
        event::MouseButton::Left => ironrdp::input::MouseButton::Left,
        event::MouseButton::Right => ironrdp::input::MouseButton::Right,
        event::MouseButton::Middle => ironrdp::input::MouseButton::Middle,
        event::MouseButton::Back => ironrdp::input::MouseButton::X1,
        event::MouseButton::Forward => ironrdp::input::MouseButton::X2,
        event::MouseButton::Other(native_button) => ironrdp::input::MouseButton::from_native_button(native_button)?,
    };

    Some(match state {
        event::ElementState::Pressed => ironrdp::input::Operation::MouseButtonPressed(mouse_button),
        event::ElementState::Released => ironrdp::input::Operation::MouseButtonReleased(mouse_button),
    })
}

/// Keeps the local display on while the server's session is active ([MS-RDPERP] 2.2.2.13.1 Power
/// Display Request), and lets it sleep again when the session goes idle. The request belongs to the
/// event loop's thread, and ends with the process.
fn keep_display_on(active: bool) {
    #[cfg(windows)]
    {
        use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState};
        let state = if active {
            ES_CONTINUOUS | ES_DISPLAY_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: No preconditions; it only changes this thread's power request.
        if unsafe { SetThreadExecutionState(state) }.0 == 0 {
            debug!(active, "Unable to change the display power request");
        }
    }
    #[cfg(not(windows))]
    let _ = active;
}

/// The Windows move and size loops behind RAIL local move and resize.
#[cfg(windows)]
mod win32 {
    use ironrdp_rail::pdu::{MoveSizeType, Rectangle};
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, SC_MOVE, SC_SIZE, SendMessageW, WM_SYSCOMMAND};
    use winit::window::Window;

    /// `HTCAPTION`: a move with the mouse, as when the title bar is dragged.
    const HTCAPTION: usize = 2;

    /// Runs the window manager's modal move or size loop on `window`, which returns once the
    /// user lets go, and returns the window's rectangle then.
    pub(super) fn run_move_size_loop(window: &Window, kind: MoveSizeType) -> Option<Rectangle> {
        let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let hwnd = HWND(core::ptr::with_exposed_provenance_mut(
            handle.hwnd.get().cast_unsigned(),
        ));
        let (sc_move, sc_size) = (usize::try_from(SC_MOVE).ok()?, usize::try_from(SC_SIZE).ok()?);
        // SC_SIZE plus the edge, numbered as WMSZ_LEFT (1) to WMSZ_BOTTOMRIGHT (8).
        let command = match kind {
            MoveSizeType::Move => sc_move | HTCAPTION,
            MoveSizeType::KeyMove => sc_move,
            MoveSizeType::KeySize => sc_size,
            MoveSizeType::Left => sc_size + 1,
            MoveSizeType::Right => sc_size + 2,
            MoveSizeType::Top => sc_size + 3,
            MoveSizeType::TopLeft => sc_size + 4,
            MoveSizeType::TopRight => sc_size + 5,
            MoveSizeType::Bottom => sc_size + 6,
            MoveSizeType::BottomLeft => sc_size + 7,
            MoveSizeType::BottomRight => sc_size + 8,
        };
        // The window holds the mouse since the button press that led here (winit captures it),
        // and a mouse move or size loop ends at once unless the capture is released first.
        //
        // SAFETY: No preconditions; it releases this thread's mouse capture, if any.
        if let Err(error) = unsafe { ReleaseCapture() } {
            tracing::debug!(%error, "Unable to release the mouse capture");
        }
        // SAFETY: `hwnd` is a window of this thread, alive while `window` is borrowed; the loop
        // dispatches messages and returns when the move or resize ends.
        unsafe { SendMessageW(hwnd, WM_SYSCOMMAND, Some(WPARAM(command)), Some(LPARAM(0))) };
        let mut rect = RECT::default();
        // SAFETY: as above, and `rect` is a valid out pointer.
        unsafe { GetWindowRect(hwnd, &raw mut rect) }.ok()?;
        let clamp = |value: i32| i16::try_from(value).unwrap_or(if value < 0 { i16::MIN } else { i16::MAX });
        Some(Rectangle {
            left: clamp(rect.left),
            top: clamp(rect.top),
            right: clamp(rect.right),
            bottom: clamp(rect.bottom),
        })
    }
}

/// The size to send when a new desktop's first frame arrives: the window's, when the user chose it, it differs from the
/// frame and no resize is already pending.
///
/// Until the user sizes the window, a desktop keeps the size its client configured. A minimized window has no client
/// area and gets none; the restored window's `Resized` event sends its size.
fn resize_for_new_session(
    size_chosen: bool,
    pending: Option<PhysicalSize<u32>>,
    window: PhysicalSize<u32>,
    frame: PhysicalSize<u32>,
) -> Option<PhysicalSize<u32>> {
    let has_area = window.width != 0 && window.height != 0;
    (size_chosen && pending.is_none() && has_area && window != frame).then_some(window)
}

#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn test_resize_for_new_session(
    size_chosen: bool,
    pending: Option<(u32, u32)>,
    window: (u32, u32),
    frame: (u32, u32),
) -> Option<(u32, u32)> {
    let size = |(width, height)| PhysicalSize::new(width, height);
    resize_for_new_session(size_chosen, pending.map(size), size(window), size(frame))
        .map(|size| (size.width, size.height))
}
