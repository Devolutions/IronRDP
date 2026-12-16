//! The browser window: the remote page fills a pixel surface, and keyboard and pointer input goes back to it.
//!
//! The server draws the browser's own chrome (tabs, toolbar, prompts) into the remote desktop, so the window only
//! shows the session, plus a status line over it while it is not connected.

use std::path::Path;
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

use crate::keymap;
use crate::launch::Host;
use crate::session::{self, Event, Pointer};

/// The layers of the surface: the desktop, and the server's pointer drawn over it.
const DESKTOP: usize = 0;
const POINTER: usize = 1;
/// How long a window size must hold before the desktop follows it, so a drag resizes once.
const RESIZE_SETTLE: Duration = Duration::from_millis(300);

/// Messages to the UI thread.
enum Message {
    Session(Event),
    Ready(RdpInputSender),
    Failed(String),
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

    /// Where a surface position in device-independent pixels falls on the remote desktop.
    fn desktop_position(&self, x: f64, y: f64) -> MousePosition {
        let (width, height) = self.metrics.physical_size();
        let scale = |value: f64, physical: u32, desktop: u32| -> u16 {
            if physical == 0 || desktop == 0 {
                return 0;
            }
            let position = value * self.metrics.scaling * f64::from(desktop) / f64::from(physical);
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
            x: scale(x, width, self.desktop.0),
            y: scale(y, height, self.desktop.1),
        }
    }

    fn place_pointer(&self, surface: &PixelSurface) -> rustolonia::Result<()> {
        let Some((width, height, hotspot_x, hotspot_y)) = self.pointer else {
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
    share_location: bool,
    connect: Connect,
) -> rustolonia::Result<()> {
    let state = Arc::new(Mutex::new(State::default()));
    state.lock().expect("window state lock poisoned").devices = Some(session::Devices {
        // The clipboard opens here, on the UI thread, whose message loop serves it.
        #[cfg(windows)]
        clipboard: crate::devices::clipboard()
            .inspect_err(|error| tracing::warn!(error = format!("{error:#}"), "Clipboard redirection is off"))
            .ok(),
        location: share_location,
        ..session::Devices::default()
    });
    let status = TextBlock::new()?;
    status.set_text("Starting the browser…")?;
    status.set_foreground(Some(Paint::from(Color::rgb(0xFF, 0xFF, 0xFF))))?;
    // The status floats over the surface, so showing or hiding it never resizes the desktop.
    let banner = Border::new()?;
    banner.set_child(&status)?;
    banner.set_padding(Thickness::uniform(8.0))?;
    banner.set_background(Some(Paint::from(Color::rgb(0, 0, 0))))?;
    banner.set_vertical_alignment(VerticalAlignment::Top)?;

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
                            surface.place_layer(DESKTOP, Placement::Fill, Interpolation::None, 1.0)?;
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
                        surface.set_cursor(Cursor::None)?;
                        state.place_pointer(&surface)?;
                    }
                    Event::Pointer(None) => {
                        state.pointer = None;
                        surface.set_cursor(Cursor::Arrow)?;
                        state.place_pointer(&surface)?;
                    }
                    Event::PointerHidden => {
                        state.pointer = None;
                        surface.set_cursor(Cursor::None)?;
                        state.place_pointer(&surface)?;
                    }
                },
            }
            Ok(())
        })
    };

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
                    let (width, height) = desktop_size(metrics.physical_size());
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "scaling is 1 to 4"
                    )]
                    let scale_factor = (metrics.scaling * 100.0).round() as u32;
                    if !state.started {
                        state.started = true;
                        let connect = connect.take().expect("starts once");
                        let messages = messages.clone();
                        let mut devices = state.devices.take().unwrap_or_default();
                        // Read on the UI thread, whose keyboard layout is the one the user types with.
                        #[cfg(windows)]
                        {
                            devices.keyboard_layout = crate::devices::keyboard_layout();
                        }
                        std::thread::spawn(move || {
                            let started = connect((width, height)).and_then(|host| {
                                let session_messages = messages.clone();
                                session::start(&host, width, height, scale_factor, devices, move |event| {
                                    // Fails only once the window is gone.
                                    let _ = session_messages.send(Message::Session(event));
                                })
                            });
                            let _ = messages.send(match started {
                                Ok(input) => Message::Ready(input),
                                Err(error) => Message::Failed(format!("{error:#}")),
                            });
                        });
                    } else {
                        let _ = resizes.send((width, height, scale_factor));
                    }
                    state.place_pointer(&surface)?;
                    Ok(true)
                }
                SurfaceInput::Pointer(pointer) => {
                    pointer_input(&mut state, &surface, pointer)?;
                    Ok(true)
                }
                SurfaceInput::Key {
                    down,
                    physical_key,
                    modifiers,
                    ..
                } => {
                    // Alt+F4 closes this window rather than the remote page.
                    if *physical_key == Some(rustolonia::PhysicalKey::F4) && modifiers.alt() {
                        return Ok(false);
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
                // Keys carry the text: the server types them with the client's keyboard layout.
                SurfaceInput::Text(_) => Ok(true),
            }
        })?
    };
    surface.set_background(Some(0xFF20_2124))?;
    state.lock().expect("window state lock poisoned").surface = Some(surface.clone());

    let layers = Panel::new()?;
    layers.children()?.add(surface.control().clone())?;
    layers.children()?.add(banner)?;
    let window = Window::new()?;
    window.set_title(title)?;
    if let Some(icon) = icon {
        window.set_icon(icon.to_string_lossy())?;
    }
    window.set_width(1280.0)?;
    window.set_height(800.0)?;
    window.set_content(&layers)?;
    scope.mount(window.clone())?;
    // WebAuthn prompts are shown over the window; the session starts once the window is laid out, after this.
    let handle = scope.platform_handle(&window)?;
    if let Some(devices) = state.lock().expect("window state lock poisoned").devices.as_mut() {
        devices.window = handle;
    }
    surface.focus()?;
    Ok(())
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
