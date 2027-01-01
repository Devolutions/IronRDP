//! The high-level client engine of `ironrdp-client`: one object connects, runs the session with its redirections on
//! threads of its own, reports what happens as events, and takes the input of the user.
//!
//! Only Windows, Linux and macOS have the engine: elsewhere a session cannot be created, and the device lists are
//! empty. The bridge itself has no conditional compilation, so the bindings are the same everywhere.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp::graphics::pointer::DecodedPointer;
use ironrdp::input::{Database, Operation, WheelRotations};
use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use ironrdp::pdu::input::mouse_rel::{MouseRelPdu, PointerRelFlags};

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod engine;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
#[path = "unsupported.rs"]
mod engine;

#[diplomat::bridge]
pub mod ffi {
    use core::fmt::Write as _;
    use std::sync::Mutex;

    use diplomat_runtime::DiplomatWrite;
    use ironrdp::input::{MouseButton, MousePosition, Operation, Scancode, synchronize_event};
    use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
    use ironrdp::pdu::input::mouse_rel::PointerRelFlags;

    use super::{ConfigState, EventData, InputState, Monitor};
    use crate::error::ffi::IronRdpError;
    use crate::input::ffi::MouseButtonType;

    /// The kind of session of VMConnect, the console of Hyper-V virtual machines.
    pub enum ClientVmConnectMode {
        /// The screen, keyboard and mouse of the virtual machine, without redirections.
        Basic,
        /// A Remote Desktop session of the guest, through the VMBus, with redirections.
        Enhanced,
    }

    /// Where the sound of the session plays.
    pub enum ClientAudioMode {
        RedirectToClient,
        PlayOnServer,
        Disabled,
    }

    /// The settings of a session.
    ///
    /// What is not set keeps the default of `ironrdp-client`.
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct ClientConfig(pub(super) ConfigState);

    impl ClientConfig {
        pub fn new() -> Box<ClientConfig> {
            Box::new(ClientConfig(ConfigState::default()))
        }

        /// The server: a host name or address, and a port.
        pub fn set_destination(&mut self, host: &str, port: u16) {
            self.0.host = host.to_owned();
            self.0.port = port;
        }

        /// Connects to the console of the Hyper-V virtual machine `vm_id`, on the VMConnect port (2179) of the host.
        pub fn set_vmconnect(&mut self, vm_id: &str, mode: ClientVmConnectMode) {
            self.0.vmconnect = Some((vm_id.to_owned(), matches!(mode, ClientVmConnectMode::Enhanced)));
        }

        pub fn set_username(&mut self, username: &str) {
            self.0.username = Some(username.to_owned());
        }

        pub fn set_password(&mut self, password: &str) {
            self.0.password = Some(password.to_owned());
        }

        pub fn set_domain(&mut self, domain: &str) {
            self.0.domain = Some(domain.to_owned());
        }

        /// Authenticates to a VMConnect host as the Windows user running this process, without a password.
        ///
        /// Only Windows can: elsewhere creating the session fails.
        pub fn set_vmconnect_current_user(&mut self, enabled: bool) {
            self.0.current_user = enabled;
        }

        /// Uses Kerberos through this Key Distribution Center, such as `tcp://dc.example.com:88`.
        pub fn set_kdc_url(&mut self, url: &str) {
            self.0.kdc_url = Some(url.to_owned());
        }

        /// The name of this computer for the server; also the client name of Kerberos.
        pub fn set_client_name(&mut self, name: &str) {
            self.0.client_name = Some(name.to_owned());
        }

        /// The client build number sent to the server; 0 by default.
        pub fn set_client_build(&mut self, build: u32) {
            self.0.client_build = Some(build);
        }

        /// The client directory sent to the server; "ironrdp" by default.
        pub fn set_client_dir(&mut self, dir: &str) {
            self.0.client_dir = Some(dir.to_owned());
        }

        /// The keyboard layout, such as 0x409 for US English.
        pub fn set_keyboard_layout(&mut self, layout: u32) {
            self.0.keyboard_layout = Some(layout);
        }

        /// The window above which Windows shows its WebAuthn prompts. Ignored elsewhere.
        pub fn set_webauthn_parent_hwnd(&mut self, hwnd: isize) {
            self.0.webauthn_parent_hwnd = Some(hwnd);
        }

        /// The size of the desktop, in pixels. An odd width is made even.
        pub fn set_desktop_size(&mut self, width: u16, height: u16) {
            self.0.desktop_size = Some((width & !1, height));
        }

        /// The scale of the desktop in percent, from 100 to 500.
        pub fn set_desktop_scale_factor(&mut self, scale: u32) {
            self.0.desktop_scale_factor = Some(scale.clamp(100, 500));
        }

        /// Adds a monitor to the layout that is sent when there are two or more.
        pub fn add_monitor(&mut self, left: i32, top: i32, width: u16, height: u16, is_primary: bool) {
            self.0.monitors.push(Monitor {
                left,
                top,
                width,
                height,
                is_primary,
            });
        }

        pub fn set_connection_timeout_ms(&mut self, timeout: u32) {
            self.0.connection_timeout_ms = Some(timeout);
        }

        /// Sends the movements of the mouse without position when the server asks for them
        /// (`ClientEventKind::InputMode`).
        pub fn set_relative_mouse_input(&mut self, enabled: bool) {
            self.0.relative_mouse = Some(enabled);
        }

        pub fn set_audio_mode(&mut self, mode: ClientAudioMode) {
            self.0.audio_mode = Some(match mode {
                ClientAudioMode::RedirectToClient => super::AudioMode::RedirectToClient,
                ClientAudioMode::PlayOnServer => super::AudioMode::PlayOnServer,
                ClientAudioMode::Disabled => super::AudioMode::Disabled,
            });
        }

        /// Redirects the default microphone.
        pub fn set_audio_capture(&mut self, enabled: bool) {
            self.0.audio_capture = Some(enabled);
        }

        /// Shares the clipboard. On Windows and macOS, attach it with `RdpClientSession::attach_native_clipboard`.
        pub fn set_clipboard(&mut self, enabled: bool) {
            self.0.clipboard = Some(enabled);
        }

        /// Enables device redirection (RDPDR). By default, it is enabled when drives, printers or smart cards are.
        pub fn set_rdpdr(&mut self, enabled: bool) {
            self.0.rdpdr = Some(enabled);
        }

        /// Redirects a drive of this computer by its letter, such as `C`. Windows only.
        pub fn add_drive_letter(&mut self, letter: &str) {
            if let Some(letter) = letter.chars().next() {
                self.0.drive_letters.push(letter);
            }
        }

        /// Also redirects the drives plugged in during the session. Windows only.
        pub fn set_later_drives(&mut self, enabled: bool) {
            self.0.later_drives = enabled;
        }

        /// Redirects a folder as a drive with the given name, or that of the folder when `name` is empty.
        /// Linux and macOS only: on Windows, redirect drives by letter.
        pub fn set_shared_folder(&mut self, path: &str, name: &str) {
            self.0.shared_folder = Some((path.to_owned(), name.to_owned()));
        }

        /// Redirects the printers of this computer. Windows only.
        pub fn set_printers(&mut self, enabled: bool) {
            self.0.printers = Some(enabled);
        }

        /// Prints through the XPS drivers of this computer (Easy Print). Windows only.
        pub fn set_easy_print(&mut self, enabled: bool) {
            self.0.easy_print = Some(enabled);
        }

        pub fn set_smartcard(&mut self, enabled: bool) {
            self.0.smartcard = Some(enabled);
        }

        pub fn set_webauthn(&mut self, enabled: bool) {
            self.0.webauthn = Some(enabled);
        }

        /// Redirects the USB device with this instance ID, from `LocalDeviceList::usb_devices`.
        pub fn add_usb_device(&mut self, instance_id: &str) {
            self.0.usb_devices.push(instance_id.to_owned());
        }

        /// Also redirects the USB devices plugged in during the session.
        pub fn set_later_usb_devices(&mut self, enabled: bool) {
            self.0.later_usb_devices = enabled;
        }

        /// Redirects the Plug and Play device with this instance ID, from `LocalDeviceList::pnp_devices`. Windows only.
        pub fn add_pnp_device(&mut self, instance_id: &str) {
            self.0.pnp_devices.push(instance_id.to_owned());
        }

        /// Connects again, up to `maximum_attempts` times, when the network fails during the session. 0 does not.
        pub fn set_auto_reconnect(&mut self, maximum_attempts: u32) {
            self.0.auto_reconnect = Some(maximum_attempts);
        }
    }

    /// A session of the engine of `ironrdp-client`.
    ///
    /// 1. Create it with a `ClientConfig`.
    /// 2. On Windows and macOS, with the clipboard enabled, call `attach_native_clipboard` on the thread of the user
    ///    interface, and keep the clipboard until the session ends.
    /// 3. Call `start`: the session runs on threads of its own.
    /// 4. Call `next_event` in a loop on a thread of your own, until an event of kind `Ended`.
    ///
    /// The input methods can be called from any thread at any time, also concurrently with `next_event`; before
    /// `start`, the input waits. Disposing of the session closes it.
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct RdpClientSession(super::Client);

    impl RdpClientSession {
        /// Fails when the configuration is not valid, and on systems other than Windows, Linux and macOS.
        pub fn new(config: &ClientConfig) -> Result<Box<RdpClientSession>, Box<IronRdpError>> {
            Ok(Box::new(RdpClientSession(super::Client {
                engine: super::engine::Session::new(&config.0)?,
                input: Mutex::new(InputState::default()),
            })))
        }

        /// Connects the clipboard of this computer to the session, before `start`.
        ///
        /// Call it on the thread of the user interface, which runs a message loop, and keep the returned clipboard
        /// until the session ends; dispose of it on the same thread. On macOS, that is the main thread, and
        /// `NativeClipboard::poll` has to be called there every few tens of milliseconds.
        ///
        /// Without it, a session with the clipboard goes without it on Windows and macOS, and uses the desktop
        /// clipboard on Linux.
        pub fn attach_native_clipboard(&self) -> Result<Box<NativeClipboard>, Box<IronRdpError>> {
            Ok(Box::new(NativeClipboard(self.0.engine.attach_native_clipboard()?)))
        }

        /// Starts the session: connecting, then the session itself, with its redirections.
        ///
        /// Fails when it is called twice.
        pub fn start(&self) -> Result<(), Box<IronRdpError>> {
            self.0.engine.start()
        }

        /// Waits for the next event, for up to `timeout_ms` milliseconds; `None` when none came.
        ///
        /// The last event is of kind `Ended`; afterwards there are no more.
        pub fn next_event(&self, timeout_ms: u32) -> Option<Box<ClientEvent>> {
            self.0
                .engine
                .next_event(core::time::Duration::from_millis(u64::from(timeout_ms)))
                .map(|event| Box::new(ClientEvent(event)))
        }

        /// Whether the event of kind `Ended` was returned.
        #[diplomat::attr(auto, getter = "is_ended")]
        pub fn is_ended(&self) -> bool {
            self.0.engine.is_ended()
        }

        /// Closes the session right away. It ends with an event of kind `Ended`.
        pub fn close(&self) {
            self.0.engine.close(false);
        }

        /// Asks the server to end the session, as the user would.
        pub fn close_gracefully(&self) {
            self.0.engine.close(true);
        }

        /// Moves the mouse to a position of the desktop.
        pub fn mouse_move(&self, x: u16, y: u16) {
            self.0.apply(Operation::MouseMove(MousePosition { x, y }));
        }

        /// Moves a mouse without position by a distance, when the server asks for it (`ClientEventKind::InputMode`).
        pub fn mouse_move_relative(&self, x: i16, y: i16) {
            if (x, y) != (0, 0) {
                self.0
                    .engine
                    .send_fast_path(vec![super::relative(PointerRelFlags::MOVE, x, y)]);
            }
        }

        pub fn mouse_button(&self, button: MouseButtonType, pressed: bool) {
            let button = MouseButton::from(button);
            self.0.apply(if pressed {
                Operation::MouseButtonPressed(button)
            } else {
                Operation::MouseButtonReleased(button)
            });
        }

        /// As `mouse_button`, for a mouse without position.
        pub fn mouse_button_relative(&self, button: MouseButtonType, pressed: bool) {
            let mut flags = match MouseButton::from(button) {
                MouseButton::Left => PointerRelFlags::BUTTON1,
                MouseButton::Right => PointerRelFlags::BUTTON2,
                MouseButton::Middle => PointerRelFlags::BUTTON3,
                MouseButton::X1 => PointerRelFlags::XBUTTON1,
                MouseButton::X2 => PointerRelFlags::XBUTTON2,
            };
            flags.set(PointerRelFlags::DOWN, pressed);
            self.0.engine.send_fast_path(vec![super::relative(flags, 0, 0)]);
        }

        /// Turns the wheels by notches; touchpads turn them by parts of one, which add up.
        pub fn mouse_wheel(&self, vertical: f64, horizontal: f64) {
            let events = self.0.lock_input().wheel(vertical, horizontal);
            self.0.send(events);
        }

        /// Presses or releases a key by its scan code: `0xE0xx` for the extended ones.
        pub fn key(&self, scancode: u16, pressed: bool) {
            let scancode = Scancode::from_u16(scancode);
            self.0.apply(if pressed {
                Operation::KeyPressed(scancode)
            } else {
                Operation::KeyReleased(scancode)
            });
        }

        /// Types a character. Fails when `character` is not a Unicode scalar value.
        pub fn unicode_key(&self, character: u32, pressed: bool) -> Result<(), Box<IronRdpError>> {
            let character = char::from_u32(character).ok_or("not a Unicode scalar value")?;
            self.0.apply(if pressed {
                Operation::UnicodeKeyPressed(character)
            } else {
                Operation::UnicodeKeyReleased(character)
            });
            Ok(())
        }

        /// The Pause key, which has no release of its own.
        pub fn pause_key(&self) {
            const CONTROL: u8 = 0x1D;
            const NUM_LOCK: u8 = 0x45;

            let up = KeyboardFlags::RELEASE;
            self.0.engine.send_fast_path(vec![
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1, CONTROL),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), NUM_LOCK),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1 | up, CONTROL),
                FastPathInputEvent::KeyboardEvent(up, NUM_LOCK),
            ]);
        }

        /// Whether the session was told that a key is pressed.
        pub fn is_key_pressed(&self, scancode: u16) -> bool {
            self.0
                .lock_input()
                .database
                .is_key_pressed(Scancode::from_u16(scancode))
        }

        /// Releases all keys and buttons, when the session loses the focus.
        pub fn release_all(&self) {
            let events = self.0.lock_input().database.release_all();
            self.0.send(events.into_vec());
        }

        /// Tells which lock keys are on.
        pub fn set_lock_keys(&self, scroll_lock: bool, num_lock: bool, caps_lock: bool) {
            self.0
                .engine
                .send_fast_path(vec![synchronize_event(scroll_lock, num_lock, caps_lock, false)]);
        }

        /// Asks for another size of the desktop. A session without Display Control connects again for it.
        pub fn resize(&self, width: u16, height: u16, scale_factor: u32) {
            self.0.engine.resize(width & !1, height, scale_factor.clamp(100, 500));
        }
    }

    /// The clipboard of this computer, connected to a session.
    ///
    /// Dispose of it on the thread that created it, after the session ended.
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct NativeClipboard(super::engine::NativeClipboard);

    impl NativeClipboard {
        /// Processes the pending work of the clipboard of macOS, on the main thread. Does nothing elsewhere.
        pub fn poll(&self) {
            self.0.poll();
        }
    }

    pub enum ClientEventKind {
        /// How the server proved its identity.
        Authentication,
        /// The session is connected.
        Connected,
        /// The session is connected again after a failure of the network.
        AutoReconnected,
        /// The server takes, or stops taking, the movements of a mouse without position.
        InputMode,
        /// The desktop has a new size.
        DesktopSize,
        /// The user is logged on.
        LoginComplete,
        /// A region of the desktop changed.
        Frame,
        PointerDefault,
        PointerHidden,
        /// The server moved the pointer.
        PointerPosition,
        /// The pointer has a new shape.
        PointerBitmap,
        /// The desktop cannot be resized during the session: a resize connects again.
        DisplayResizeFallback,
        /// The network failed and the session tries to connect again.
        AutoReconnecting,
        /// The session ended. It is the last event.
        Ended,
    }

    /// How a session ended.
    pub enum ClientSessionEnd {
        /// The session never started.
        NotConnected,
        /// One side closed the session; see `ClientCloseReason`.
        Closed,
        /// The network failed, or the server did.
        Lost,
    }

    /// Why a session was closed.
    pub enum ClientCloseReason {
        /// This side closed it.
        Local,
        /// Another client connected to the same session.
        TakenOver,
        /// The user of the server disconnected.
        Disconnected,
        /// The user of the server logged off.
        LoggedOff,
        /// The server shuts down or restarts.
        ServerStops,
        /// Another reason, in the message.
        Other,
    }

    /// An event of a session. What does not apply to its kind is zero, false or empty.
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct ClientEvent(pub(super) EventData);

    impl ClientEvent {
        #[diplomat::attr(auto, getter = "kind")]
        pub fn get_kind(&self) -> ClientEventKind {
            match &self.0 {
                EventData::Authentication { .. } => ClientEventKind::Authentication,
                EventData::Connected => ClientEventKind::Connected,
                EventData::AutoReconnected => ClientEventKind::AutoReconnected,
                EventData::InputMode { .. } => ClientEventKind::InputMode,
                EventData::DesktopSize { .. } => ClientEventKind::DesktopSize,
                EventData::LoginComplete => ClientEventKind::LoginComplete,
                EventData::Frame(_) => ClientEventKind::Frame,
                EventData::PointerDefault => ClientEventKind::PointerDefault,
                EventData::PointerHidden => ClientEventKind::PointerHidden,
                EventData::PointerPosition { .. } => ClientEventKind::PointerPosition,
                EventData::PointerBitmap(_) => ClientEventKind::PointerBitmap,
                EventData::DisplayResizeFallback => ClientEventKind::DisplayResizeFallback,
                EventData::AutoReconnecting { .. } => ClientEventKind::AutoReconnecting,
                EventData::Ended(_) => ClientEventKind::Ended,
            }
        }

        /// `Authentication`: the server proved its identity with its certificate.
        #[diplomat::attr(auto, getter = "certificate")]
        pub fn get_certificate(&self) -> bool {
            matches!(self.0, EventData::Authentication { certificate: true, .. })
        }

        /// `Authentication`: the server proved its identity with Kerberos.
        #[diplomat::attr(auto, getter = "kerberos")]
        pub fn get_kerberos(&self) -> bool {
            matches!(self.0, EventData::Authentication { kerberos: true, .. })
        }

        /// `InputMode`: the server takes the movements of a mouse without position.
        #[diplomat::attr(auto, getter = "relative_mouse")]
        pub fn get_relative_mouse(&self) -> bool {
            matches!(self.0, EventData::InputMode { relative_mouse: true })
        }

        /// The width of the desktop (`DesktopSize`, `Frame`) or of the pointer (`PointerBitmap`).
        #[diplomat::attr(auto, getter = "width")]
        pub fn get_width(&self) -> u16 {
            match &self.0 {
                EventData::DesktopSize { width, .. } => *width,
                EventData::Frame(frame) => frame.desktop_width,
                EventData::PointerBitmap(pointer) => pointer.width,
                _ => 0,
            }
        }

        /// The height of the desktop (`DesktopSize`, `Frame`) or of the pointer (`PointerBitmap`).
        #[diplomat::attr(auto, getter = "height")]
        pub fn get_height(&self) -> u16 {
            match &self.0 {
                EventData::DesktopSize { height, .. } => *height,
                EventData::Frame(frame) => frame.desktop_height,
                EventData::PointerBitmap(pointer) => pointer.height,
                _ => 0,
            }
        }

        /// The left of the changed region (`Frame`), the position of the pointer (`PointerPosition`), or its hot
        /// spot (`PointerBitmap`).
        #[diplomat::attr(auto, getter = "x")]
        pub fn get_x(&self) -> u16 {
            match &self.0 {
                EventData::Frame(frame) => frame.left,
                EventData::PointerPosition { x, .. } => *x,
                EventData::PointerBitmap(pointer) => pointer.hotspot_x,
                _ => 0,
            }
        }

        /// The top of the changed region (`Frame`), the position of the pointer (`PointerPosition`), or its hot spot
        /// (`PointerBitmap`).
        #[diplomat::attr(auto, getter = "y")]
        pub fn get_y(&self) -> u16 {
            match &self.0 {
                EventData::Frame(frame) => frame.top,
                EventData::PointerPosition { y, .. } => *y,
                EventData::PointerBitmap(pointer) => pointer.hotspot_y,
                _ => 0,
            }
        }

        /// `Frame`: the width of the changed region.
        #[diplomat::attr(auto, getter = "region_width")]
        pub fn get_region_width(&self) -> u16 {
            match &self.0 {
                EventData::Frame(frame) => frame.width,
                _ => 0,
            }
        }

        /// `Frame`: the height of the changed region.
        #[diplomat::attr(auto, getter = "region_height")]
        pub fn get_region_height(&self) -> u16 {
            match &self.0 {
                EventData::Frame(frame) => frame.height,
                _ => 0,
            }
        }

        /// `Frame`: writes the changed region, as opaque BGRA (the `Bgra8888` of Skia and `Format32bppArgb` of GDI+),
        /// into `buffer`, which holds the whole desktop with `stride` bytes per row. The rest of `buffer` is left.
        ///
        /// Fails when `buffer` is too small.
        pub fn copy_frame_to_desktop(&self, buffer: &mut [u8], stride: usize) -> Result<(), Box<IronRdpError>> {
            let EventData::Frame(frame) = &self.0 else {
                return Err("the event is not a frame".into());
            };
            frame.copy_into(buffer, stride, usize::from(frame.left), usize::from(frame.top))?;
            Ok(())
        }

        /// `Frame`: writes the changed region alone, as opaque BGRA, with `4 × region_width` bytes per row.
        ///
        /// Fails when `buffer` is too small.
        pub fn copy_frame_region(&self, buffer: &mut [u8]) -> Result<(), Box<IronRdpError>> {
            let EventData::Frame(frame) = &self.0 else {
                return Err("the event is not a frame".into());
            };
            frame.copy_into(buffer, usize::from(frame.width) * 4, 0, 0)?;
            Ok(())
        }

        /// `PointerBitmap`: the size of the image of the pointer, in bytes.
        #[diplomat::attr(auto, getter = "pointer_size")]
        pub fn get_pointer_size(&self) -> usize {
            match &self.0 {
                EventData::PointerBitmap(pointer) => pointer.bitmap_data.len(),
                _ => 0,
            }
        }

        /// `PointerBitmap`: copies the image of the pointer, as RGBA with premultiplied alpha, `4 × width` bytes per
        /// row, into the start of `buffer`.
        pub fn copy_pointer(&self, buffer: &mut [u8]) -> Result<(), Box<IronRdpError>> {
            let EventData::PointerBitmap(pointer) = &self.0 else {
                return Err("the event is not a pointer bitmap".into());
            };
            crate::utils::fill_prefix(buffer, &pointer.bitmap_data)
        }

        /// `AutoReconnecting`: the number of this attempt, from 1.
        #[diplomat::attr(auto, getter = "attempt")]
        pub fn get_attempt(&self) -> u32 {
            match &self.0 {
                EventData::AutoReconnecting { attempt, .. } => *attempt,
                _ => 0,
            }
        }

        /// `AutoReconnecting`: the number of attempts before the session ends.
        #[diplomat::attr(auto, getter = "maximum_attempts")]
        pub fn get_maximum_attempts(&self) -> u32 {
            match &self.0 {
                EventData::AutoReconnecting { maximum_attempts, .. } => *maximum_attempts,
                _ => 0,
            }
        }

        /// `Ended`: how the session ended.
        #[diplomat::attr(auto, getter = "end")]
        pub fn get_end(&self) -> ClientSessionEnd {
            match &self.0 {
                EventData::Ended(ended) => match ended.end {
                    super::End::NotConnected => ClientSessionEnd::NotConnected,
                    super::End::Closed(_) => ClientSessionEnd::Closed,
                    super::End::Lost => ClientSessionEnd::Lost,
                },
                _ => ClientSessionEnd::Lost,
            }
        }

        /// `Ended` with `Closed`: why.
        #[diplomat::attr(auto, getter = "close_reason")]
        pub fn get_close_reason(&self) -> ClientCloseReason {
            match &self.0 {
                EventData::Ended(super::Ended {
                    end: super::End::Closed(reason),
                    ..
                }) => match reason {
                    super::Close::Local => ClientCloseReason::Local,
                    super::Close::TakenOver => ClientCloseReason::TakenOver,
                    super::Close::Disconnected => ClientCloseReason::Disconnected,
                    super::Close::LoggedOff => ClientCloseReason::LoggedOff,
                    super::Close::ServerStops => ClientCloseReason::ServerStops,
                    super::Close::Other => ClientCloseReason::Other,
                },
                _ => ClientCloseReason::Other,
            }
        }

        /// `Ended`: the Set Error Info code of the server (MS-RDPBCGR 2.2.5.1.1), or 0.
        #[diplomat::attr(auto, getter = "error_info")]
        pub fn get_error_info(&self) -> u32 {
            match &self.0 {
                EventData::Ended(ended) => ended.error_info.unwrap_or(0),
                _ => 0,
            }
        }

        /// `Ended`: what happened, in English.
        pub fn message(&self, writeable: &mut DiplomatWrite) {
            if let EventData::Ended(ended) = &self.0 {
                let _ = write!(writeable, "{}", ended.message);
            }
        }
    }

    /// Devices of this computer that a session can redirect.
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct LocalDeviceList(pub(super) Vec<super::LocalDevice>);

    impl LocalDeviceList {
        /// The USB devices. It can take a while.
        pub fn usb_devices() -> Result<Box<LocalDeviceList>, Box<IronRdpError>> {
            Ok(Box::new(LocalDeviceList(super::engine::usb_devices()?)))
        }

        /// The Plug and Play devices: media players, phones (MTP) and cameras (PTP). Windows only; it can take a
        /// while.
        pub fn pnp_devices() -> Result<Box<LocalDeviceList>, Box<IronRdpError>> {
            Ok(Box::new(LocalDeviceList(super::engine::pnp_devices()?)))
        }

        #[diplomat::attr(auto, getter = "count")]
        pub fn get_count(&self) -> usize {
            self.0.len()
        }

        /// The instance ID, to pass to `ClientConfig::add_usb_device` or `ClientConfig::add_pnp_device`.
        pub fn instance_id(&self, index: usize, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            let _ = write!(writeable, "{}", super::device(&self.0, index)?.instance_id);
            Ok(())
        }

        pub fn name(&self, index: usize, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            let _ = write!(writeable, "{}", super::device(&self.0, index)?.name);
            Ok(())
        }

        /// Whether the device can be redirected: a USB device on Windows needs the WinUSB driver.
        pub fn is_available(&self, index: usize) -> Result<bool, Box<IronRdpError>> {
            Ok(super::device(&self.0, index)?.available)
        }

        /// The vendor ID of a USB device, or 0.
        pub fn vendor_id(&self, index: usize) -> Result<u16, Box<IronRdpError>> {
            Ok(super::device(&self.0, index)?.vendor_id)
        }

        /// The product ID of a USB device, or 0.
        pub fn product_id(&self, index: usize) -> Result<u16, Box<IronRdpError>> {
            Ok(super::device(&self.0, index)?.product_id)
        }
    }
}

/// What `ffi::RdpClientSession` holds.
pub(crate) struct Client {
    engine: engine::Session,
    input: Mutex<InputState>,
}

impl Client {
    fn lock_input(&self) -> MutexGuard<'_, InputState> {
        self.input.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn apply(&self, operation: Operation) {
        let events = self.lock_input().database.apply([operation]);
        self.send(events.into_vec());
    }

    fn send(&self, events: Vec<FastPathInputEvent>) {
        if !events.is_empty() {
            self.engine.send_fast_path(events);
        }
    }
}

fn device(devices: &[LocalDevice], index: usize) -> Result<&LocalDevice, &'static str> {
    devices.get(index).ok_or("no device at this index")
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum AudioMode {
    RedirectToClient,
    PlayOnServer,
    Disabled,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Monitor {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) is_primary: bool,
}

/// What `ffi::ClientConfig` sets; `None` keeps the default of `ironrdp-client`.
#[derive(Debug, Default, Clone)]
pub(crate) struct ConfigState {
    pub(crate) host: String,
    pub(crate) port: u16,
    /// The ID of the virtual machine, and whether the session is enhanced.
    pub(crate) vmconnect: Option<(String, bool)>,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) domain: Option<String>,
    pub(crate) current_user: bool,
    pub(crate) kdc_url: Option<String>,
    pub(crate) client_name: Option<String>,
    pub(crate) client_build: Option<u32>,
    pub(crate) client_dir: Option<String>,
    pub(crate) keyboard_layout: Option<u32>,
    pub(crate) webauthn_parent_hwnd: Option<isize>,
    pub(crate) desktop_size: Option<(u16, u16)>,
    pub(crate) desktop_scale_factor: Option<u32>,
    pub(crate) monitors: Vec<Monitor>,
    pub(crate) connection_timeout_ms: Option<u32>,
    pub(crate) relative_mouse: Option<bool>,
    pub(crate) audio_mode: Option<AudioMode>,
    pub(crate) audio_capture: Option<bool>,
    pub(crate) clipboard: Option<bool>,
    pub(crate) rdpdr: Option<bool>,
    pub(crate) drive_letters: Vec<char>,
    pub(crate) later_drives: bool,
    /// The path of the folder, and the name of its drive.
    pub(crate) shared_folder: Option<(String, String)>,
    pub(crate) printers: Option<bool>,
    pub(crate) easy_print: Option<bool>,
    pub(crate) smartcard: Option<bool>,
    pub(crate) webauthn: Option<bool>,
    pub(crate) usb_devices: Vec<String>,
    pub(crate) later_usb_devices: bool,
    pub(crate) pnp_devices: Vec<String>,
    pub(crate) auto_reconnect: Option<u32>,
}

impl ConfigState {
    /// Whether some drive is redirected, now or later.
    pub(crate) fn has_drives(&self) -> bool {
        !self.drive_letters.is_empty() || self.later_drives || self.shared_folder.is_some()
    }
}

/// A device of this computer.
#[derive(Debug, Clone, Default)]
pub(crate) struct LocalDevice {
    pub(crate) instance_id: String,
    pub(crate) name: String,
    pub(crate) available: bool,
    pub(crate) vendor_id: u16,
    pub(crate) product_id: u16,
}

/// A changed region of the desktop.
#[derive(Debug)]
pub(crate) struct Frame {
    /// The region, as `0x00RRGGBB`, row after row.
    pub(crate) pixels: Vec<u32>,
    pub(crate) desktop_width: u16,
    pub(crate) desktop_height: u16,
    pub(crate) left: u16,
    pub(crate) top: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
}

impl Frame {
    /// Writes the region as opaque BGRA into `buffer`, at (`x`, `y`), with `stride` bytes per row.
    pub(crate) fn copy_into(&self, buffer: &mut [u8], stride: usize, x: usize, y: usize) -> Result<(), &'static str> {
        let width = usize::from(self.width);
        let row_size = width * 4;
        if width == 0 {
            return Ok(());
        }
        if stride < (x + width) * 4 {
            return Err("the stride is smaller than a row");
        }
        for (row, pixels) in self.pixels.chunks_exact(width).enumerate() {
            let start = (y + row) * stride + x * 4;
            let target = buffer
                .get_mut(start..start + row_size)
                .ok_or("the buffer is too small for the frame")?;
            for (target, pixel) in target.chunks_exact_mut(4).zip(pixels) {
                target.copy_from_slice(&(pixel | 0xFF00_0000).to_le_bytes());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Close {
    Local,
    TakenOver,
    Disconnected,
    LoggedOff,
    ServerStops,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    NotConnected,
    Closed(Close),
    Lost,
}

#[derive(Debug)]
pub(crate) struct Ended {
    pub(crate) end: End,
    pub(crate) error_info: Option<u32>,
    pub(crate) message: String,
}

#[derive(Debug)]
pub(crate) enum EventData {
    Authentication { certificate: bool, kerberos: bool },
    Connected,
    AutoReconnected,
    InputMode { relative_mouse: bool },
    DesktopSize { width: u16, height: u16 },
    LoginComplete,
    Frame(Frame),
    PointerDefault,
    PointerHidden,
    PointerPosition { x: u16, y: u16 },
    PointerBitmap(Arc<DecodedPointer>),
    DisplayResizeFallback,
    AutoReconnecting { attempt: u32, maximum_attempts: u32 },
    Ended(Ended),
}

/// One notch of a mouse wheel.
const NOTCH: f64 = 120.0;

/// What the session was told is pressed.
#[derive(Default)]
pub(crate) struct InputState {
    database: Database,
    /// What of a wheel notch was not sent yet, vertically and horizontally.
    wheel: (f64, f64),
}

impl InputState {
    fn wheel(&mut self, vertical: f64, horizontal: f64) -> Vec<FastPathInputEvent> {
        self.wheel.0 += vertical * NOTCH;
        self.wheel.1 += horizontal * NOTCH;
        let (vertical, horizontal) = (whole(&mut self.wheel.0), whole(&mut self.wheel.1));
        let mut events = Vec::new();
        for (is_vertical, rotation_units) in [(true, vertical), (false, horizontal)] {
            if rotation_units != 0 {
                events.extend(self.database.apply([Operation::WheelRotations(WheelRotations {
                    is_vertical,
                    rotation_units,
                })]));
            }
        }
        events
    }
}

/// Takes the whole units of a rotation.
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "the value is clamped to the range of the type"
)]
fn whole(rotation: &mut f64) -> i16 {
    if !rotation.is_finite() {
        *rotation = 0.0;
    }
    let units = rotation.trunc().clamp(-f64::from(i16::MAX), f64::from(i16::MAX));
    *rotation -= units;
    units as i16
}

fn relative(flags: PointerRelFlags, x_delta: i16, y_delta: i16) -> FastPathInputEvent {
    FastPathInputEvent::MouseEventRel(MouseRelPdu {
        flags,
        x_delta,
        y_delta,
    })
}
