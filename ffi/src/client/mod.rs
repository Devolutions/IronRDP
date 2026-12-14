mod clipboard;

use core::time::Duration;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};

use ironrdp::pdu::geometry::Rectangle as _;
use ironrdp_client::rdp::{AutoReconnectDecision, RdpOutputEvent};
use tracing::{debug, trace};

#[cfg(windows)]
use self::clipboard::WindowsClipboardPump;
use self::clipboard::{ChannelCliprdrBackendFactory, ClipboardEvent, dispatch_clipboard_event};
use crate::error::ffi::CallbackError;

#[derive(Default)]
struct EventQueuesInner {
    output: VecDeque<RdpOutputEvent>,
    clipboard: VecDeque<ClipboardEvent>,
    closed: bool,
}

#[derive(Default)]
pub(super) struct EventQueues {
    inner: Mutex<EventQueuesInner>,
    ready: Condvar,
}

impl core::fmt::Debug for EventQueues {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EventQueues").finish_non_exhaustive()
    }
}

impl EventQueues {
    fn push_output(&self, event: RdpOutputEvent) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.output.push_back(event);
        self.ready.notify_all();
    }

    fn push_clipboard(&self, event: ClipboardEvent) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clipboard.push_back(event);
        self.ready.notify_all();
    }

    fn mark_closed(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.closed = true;
        self.ready.notify_all();
    }

    fn pop_output(&self) -> Option<RdpOutputEvent> {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.output.pop_front()
    }

    fn pop_clipboard(&self) -> Option<ClipboardEvent> {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clipboard.pop_front()
    }

    fn is_closed(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.closed
    }

    /// Waits until either queue has an event, the worker exits, or `timeout` elapses.
    ///
    /// Returns `true` when at least one output or clipboard event is ready to be polled.
    fn wait_for_events(&self, timeout: Duration) -> bool {
        let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let has_events = |state: &EventQueuesInner| !state.output.is_empty() || !state.clipboard.is_empty();
        if has_events(&guard) || guard.closed {
            return has_events(&guard);
        }
        let (guard, _) = self
            .ready
            .wait_timeout_while(guard, timeout, |state| !has_events(state) && !state.closed)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        has_events(&guard)
    }
}

fn dispatch_output_event(
    event: RdpOutputEvent,
    handler: &impl ffi::RdpClientEventHandler,
) -> Result<(), CallbackError> {
    match event {
        RdpOutputEvent::Connected => handler.on_connected(),
        RdpOutputEvent::DesktopSize(size) => handler.on_desktop_size(size.width, size.height),
        RdpOutputEvent::DesktopUpdate(update) => {
            let region = update.region();
            let info = ffi::DesktopFrameUpdate {
                left: region.left,
                top: region.top,
                right: region.right,
                bottom: region.bottom,
                region_width: region.width(),
                region_height: region.height(),
                desktop_width: update.width().get(),
                desktop_height: update.height().get(),
            };
            handler.on_desktop_update(info, update.buffer())
        }
        RdpOutputEvent::Image { buffer, width, height } => {
            let desktop_width = width.get();
            let desktop_height = height.get();
            let info = ffi::DesktopFrameUpdate {
                left: 0,
                top: 0,
                right: desktop_width.saturating_sub(1),
                bottom: desktop_height.saturating_sub(1),
                region_width: desktop_width,
                region_height: desktop_height,
                desktop_width,
                desktop_height,
            };
            handler.on_desktop_update(info, &buffer)
        }
        RdpOutputEvent::PointerDefault => handler.on_pointer_default(),
        RdpOutputEvent::PointerHidden => handler.on_pointer_hidden(),
        RdpOutputEvent::PointerPosition { x, y } => handler.on_pointer_position(x, y),
        RdpOutputEvent::PointerBitmap(pointer) => {
            let info = ffi::PointerBitmapInfo {
                width: pointer.width,
                height: pointer.height,
                hotspot_x: pointer.hotspot_x,
                hotspot_y: pointer.hotspot_y,
            };
            handler.on_pointer_bitmap(info, &pointer.bitmap_data)
        }
        RdpOutputEvent::ServerRedirected { target } => handler.on_server_redirected(&target),
        RdpOutputEvent::KeyboardIndicators(indicators) => handler.on_keyboard_indicators(indicators.bits()),
        RdpOutputEvent::ConnectionFailure(error) => handler.on_connection_failure(&error.report().to_string()),
        RdpOutputEvent::Terminated(Ok(reason)) => {
            let kind = match &reason {
                ironrdp::session::GracefulDisconnectReason::UserInitiated => ffi::DisconnectReasonKind::UserInitiated,
                ironrdp::session::GracefulDisconnectReason::ServerInitiated => {
                    ffi::DisconnectReasonKind::ServerInitiated
                }
                ironrdp::session::GracefulDisconnectReason::Other(_) => ffi::DisconnectReasonKind::Other,
            };
            handler.on_terminated(kind, &reason.description())
        }
        RdpOutputEvent::Terminated(Err(error)) => {
            handler.on_terminated(ffi::DisconnectReasonKind::Error, &error.report().to_string())
        }
        RdpOutputEvent::AutoReconnecting { response, .. } => {
            let _ = response.send(AutoReconnectDecision::Stop);
            Ok(())
        }
        other => {
            trace!(?other, "Ignoring unhandled RdpOutputEvent in high-level FFI handler");
            Ok(())
        }
    }
}

fn default_platform() -> ironrdp::pdu::rdp::capability_sets::MajorPlatformType {
    use ironrdp::pdu::rdp::capability_sets::MajorPlatformType;

    if cfg!(target_os = "windows") {
        MajorPlatformType::WINDOWS
    } else if cfg!(target_os = "macos") {
        MajorPlatformType::MACINTOSH
    } else if cfg!(target_os = "ios") {
        MajorPlatformType::IOS
    } else if cfg!(target_os = "android") {
        MajorPlatformType::ANDROID
    } else if cfg!(unix) {
        MajorPlatformType::UNIX
    } else {
        MajorPlatformType::UNSPECIFIED
    }
}

fn build_client_config(
    properties: &ironrdp_propertyset::PropertySet,
    certificate_validation: ffi::CertificateValidationMode,
) -> Result<ironrdp_client::config::Config, Box<crate::error::ffi::IronRdpError>> {
    let validation = match certificate_validation {
        ffi::CertificateValidationMode::Strict => ironrdp_tls::CertificateValidation::Strict,
        ffi::CertificateValidationMode::DangerouslyAcceptInvalidCertificate => {
            ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate
        }
    };
    let builder = ironrdp_client::config::ConfigBuilder::new()
        .with_client_build(0)
        .with_client_dir("C:\\Windows\\System32\\mstscax.dll")
        .with_platform(default_platform())
        .with_client_name("IronRDP")
        .with_property_set(properties)
        .map_err(crate::error::GenericError)?
        .with_certificate_validation(validation);
    builder
        .build()
        .map_err(|error| Box::from(crate::error::GenericError(error)))
}

fn scancode_from_u16_and_flag(scancode: u16, extended: bool) -> ironrdp::input::Scancode {
    let (is_ext, code) = ironrdp::input::Scancode::from_u16(scancode).as_u8();
    ironrdp::input::Scancode::from_u8(extended || is_ext, code)
}

#[expect(
    clippy::partial_pub_fields,
    reason = "diplomat::bridge trait expansion generates structs with mixed pub and private fields"
)]
#[diplomat::bridge]
pub mod ffi {
    use core::fmt::Write as _;
    use core::time::Duration;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use diplomat_runtime::DiplomatWrite;
    use ironrdp::cliprdr::backend::ClipboardMessage;
    use ironrdp::cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, ClipboardFormatName, OwnedFormatDataResponse};
    use ironrdp::input::Operation;
    use ironrdp_client::output_channel::output_channel;
    use ironrdp_client::rdp::{RdpClient, RdpInputEvent, RdpInputSender};
    use ironrdp_propertyset::PropertySet;

    #[cfg(windows)]
    use super::WindowsClipboardPump;
    use super::{ChannelCliprdrBackendFactory, EventQueues, build_client_config, dispatch_clipboard_event};
    use super::{dispatch_output_event, scancode_from_u16_and_flag};
    use crate::error::ffi::{CallbackError, IronRdpError};
    use crate::input::ffi::MouseButtonType;

    /// Server TLS certificate validation policy for `RdpClientSession`.
    #[derive(Debug, PartialEq, Eq)]
    pub enum CertificateValidationMode {
        /// Validate the server certificate against the system trust store and target hostname.
        Strict,
        /// Accept any server certificate without validation.
        DangerouslyAcceptInvalidCertificate,
    }

    /// Startup options for `RdpClientSession::connect` that are not `.rdp` properties.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct RdpClientOptions {
        pub certificate_validation: CertificateValidationMode,
        /// When `true`, clipboard events are routed to `poll_clipboard_events` instead of the OS clipboard.
        pub managed_clipboard: bool,
    }

    /// Dirty rectangle and full framebuffer extent for a packed `0x00RRGGBB` desktop update.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DesktopFrameUpdate {
        pub left: u16,
        pub top: u16,
        pub right: u16,
        pub bottom: u16,
        pub region_width: u16,
        pub region_height: u16,
        pub desktop_width: u16,
        pub desktop_height: u16,
    }

    /// Geometry and hotspot of a server-supplied pointer bitmap (RGBA, 4 bytes per pixel).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PointerBitmapInfo {
        pub width: u16,
        pub height: u16,
        pub hotspot_x: u16,
        pub hotspot_y: u16,
    }

    /// Classification of how an RDP session ended.
    #[derive(Debug, PartialEq, Eq)]
    pub enum DisconnectReasonKind {
        UserInitiated,
        ServerInitiated,
        Other,
        Error,
    }

    /// .NET-implemented event sink for `RdpClientSession::poll_events`.
    ///
    /// Every borrowed span (`pixels`, `rgba`, `target`, `message`) is valid only for the duration
    /// of the callback.
    pub trait RdpClientEventHandler {
        fn on_connected(&self) -> Result<(), CallbackError>;
        fn on_desktop_size(&self, width: u16, height: u16) -> Result<(), CallbackError>;
        /// Tightly packed `0x00RRGGBB` pixels (`region_width * region_height` elements).
        fn on_desktop_update(&self, update: DesktopFrameUpdate, pixels: &[u32]) -> Result<(), CallbackError>;
        fn on_pointer_default(&self) -> Result<(), CallbackError>;
        fn on_pointer_hidden(&self) -> Result<(), CallbackError>;
        fn on_pointer_position(&self, x: u16, y: u16) -> Result<(), CallbackError>;
        /// Pointer bitmap in RGBA byte order (`width * height * 4` bytes).
        fn on_pointer_bitmap(&self, info: PointerBitmapInfo, rgba: &[u8]) -> Result<(), CallbackError>;
        fn on_server_redirected(&self, target: &str) -> Result<(), CallbackError>;
        fn on_keyboard_indicators(&self, led_flags: u16) -> Result<(), CallbackError>;
        fn on_connection_failure(&self, message: &str) -> Result<(), CallbackError>;
        fn on_terminated(&self, kind: DisconnectReasonKind, message: &str) -> Result<(), CallbackError>;
    }

    /// .NET-implemented clipboard sink for `RdpClientSession::poll_clipboard_events`.
    ///
    /// Every borrowed span (`name`, `data`) is valid only for the duration of the callback.
    pub trait RdpClipboardHandler {
        fn on_ready(&self) -> Result<(), CallbackError>;
        fn on_request_format_list(&self) -> Result<(), CallbackError>;
        fn on_format_list_response(&self, accepted: bool) -> Result<(), CallbackError>;
        fn on_remote_copy_start(&self, format_count: u32) -> Result<(), CallbackError>;
        /// Called once per advertised remote format; `name` is empty for standard unnamed formats.
        fn on_remote_format(&self, format_id: u32, name: &str) -> Result<(), CallbackError>;
        fn on_remote_copy_end(&self) -> Result<(), CallbackError>;
        fn on_format_data_request(&self, format_id: u32) -> Result<(), CallbackError>;
        fn on_format_data_response(&self, is_error: bool, data: &[u8]) -> Result<(), CallbackError>;
    }

    /// `.rdp`-style key/value configuration store backed by `ironrdp-propertyset`.
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct RdpPropertySet(pub(crate) PropertySet);

    impl RdpPropertySet {
        pub fn new() -> Box<Self> {
            Box::new(Self(PropertySet::new()))
        }

        pub fn set_string(&mut self, key: &str, value: &str) {
            self.0.insert(key.to_owned(), value.to_owned());
        }

        pub fn set_int(&mut self, key: &str, value: i64) {
            self.0.insert(key.to_owned(), value);
        }

        pub fn set_bool(&mut self, key: &str, value: bool) {
            self.0.insert(key.to_owned(), value);
        }

        pub fn remove(&mut self, key: &str) -> bool {
            self.0.remove(key).is_some()
        }

        pub fn contains(&self, key: &str) -> bool {
            self.0.get::<&str>(key).is_some() || self.0.get::<i64>(key).is_some()
        }

        pub fn get_int(&self, key: &str) -> Option<i64> {
            self.0.get::<i64>(key)
        }

        pub fn get_string(&self, key: &str, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            let value = self.0.get::<&str>(key).ok_or("property is missing or not a string")?;
            write!(writeable, "{value}")?;
            Ok(())
        }

        /// Validates that these properties build a complete `ironrdp-client` configuration.
        pub fn validate(&self, certificate_validation: CertificateValidationMode) -> Result<(), Box<IronRdpError>> {
            let _ = build_client_config(&self.0, certificate_validation)?;
            Ok(())
        }
    }

    /// Builder for a list of clipboard formats to advertise via `clipboard_copy_formats`.
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct ClipboardFormatList(pub(crate) Vec<ClipboardFormat>);

    impl ClipboardFormatList {
        pub fn new() -> Box<Self> {
            Box::new(Self(Vec::new()))
        }

        pub fn add_format(&mut self, id: u32) {
            self.0.push(ClipboardFormat::new(ClipboardFormatId::new(id)));
        }

        pub fn add_named_format(&mut self, id: u32, name: &str) {
            self.0.push(
                ClipboardFormat::new(ClipboardFormatId::new(id)).with_name(ClipboardFormatName::new(name.to_owned())),
            );
        }

        #[diplomat::attr(auto, getter = "count")]
        pub fn get_count(&self) -> usize {
            self.0.len()
        }
    }

    /// Receives session and clipboard events produced by an [`RdpClientSession`].
    ///
    /// Separated from `RdpClientSession` so input/clipboard senders and event polling stay
    /// cleanly decoupled (and to satisfy Diplomat's callback-aliasing taint analysis for `&[u8]`
    /// inputs on `RdpClientSession`).
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct RdpClientEventReceiver {
        queues: Arc<EventQueues>,
    }

    impl RdpClientEventReceiver {
        /// Blocks up to `timeout_ms` until at least one session or clipboard event is ready,
        /// or the session stops. Returns `true` if events are queued to poll.
        pub fn wait_events(&self, timeout_ms: u32) -> bool {
            self.queues
                .wait_for_events(Duration::from_millis(u64::from(timeout_ms)))
        }

        /// Drains pending session events synchronously on the calling thread.
        pub fn poll_events(&mut self, handler: impl RdpClientEventHandler) -> Result<usize, CallbackError> {
            let mut dispatched = 0usize;
            while let Some(event) = self.queues.pop_output() {
                dispatch_output_event(event, &handler)?;
                dispatched = dispatched.saturating_add(1);
            }
            Ok(dispatched)
        }

        /// Drains pending clipboard events synchronously on the calling thread.
        pub fn poll_clipboard_events(&mut self, handler: impl RdpClipboardHandler) -> Result<usize, CallbackError> {
            let mut dispatched = 0usize;
            while let Some(event) = self.queues.pop_clipboard() {
                dispatch_clipboard_event(&event, &handler)?;
                dispatched = dispatched.saturating_add(1);
            }
            Ok(dispatched)
        }

        #[diplomat::attr(auto, getter = "is_running")]
        pub fn get_is_running(&self) -> bool {
            !self.queues.is_closed()
        }
    }

    /// High-level RDP client session wrapping `ironrdp_client::rdp::RdpClient`.
    ///
    /// Owns the background OS thread running Tokio, TLS, and protocol orchestration.
    /// Send mouse, keyboard, and clipboard actions here, and drain events on your owner
    /// thread through [`Self::take_event_receiver`].
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct RdpClientSession {
        pub(super) input_sender: RdpInputSender,
        pub(super) input_database: ironrdp::input::Database,
        pub(super) queues: Arc<EventQueues>,
        pub(super) event_receiver_taken: bool,
        pub(super) worker: Option<JoinHandle<()>>,
        #[cfg(windows)]
        pub(super) clipboard_pump: Option<WindowsClipboardPump>,
    }

    impl RdpClientSession {
        /// Starts an `RdpClient` session on its own background OS thread using `properties`.
        pub fn connect(properties: &RdpPropertySet, options: RdpClientOptions) -> Result<Box<Self>, Box<IronRdpError>> {
            let config = build_client_config(&properties.0, options.certificate_validation)?;
            #[cfg(windows)]
            let use_native_clipboard = !options.managed_clipboard
                && matches!(
                    config.channels().clipboard,
                    ironrdp_client::config::ClipboardType::Enable
                );
            let queues = Arc::new(EventQueues::default());
            let (output_sender, mut output_receiver) = output_channel(32);

            let mut client = RdpClient::new(config, output_sender).with_desktop_updates();
            let input_sender = client.input_sender();

            #[cfg(windows)]
            let mut clipboard_pump = None;

            if options.managed_clipboard {
                client = client
                    .with_cliprdr_backend_factory(Box::new(ChannelCliprdrBackendFactory::new(Arc::clone(&queues))));
            } else {
                #[cfg(windows)]
                if use_native_clipboard {
                    let (factory, pump) = WindowsClipboardPump::start(input_sender.clone())?;
                    client = client.with_cliprdr_backend_factory(factory);
                    clipboard_pump = Some(pump);
                }
            }

            let worker_queues = Arc::clone(&queues);
            let worker = std::thread::Builder::new()
                .name("ironrdp-dotnet-client".to_owned())
                .spawn(move || {
                    match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        Ok(runtime) => {
                            let local = tokio::task::LocalSet::new();
                            let forwarder_queues = Arc::clone(&worker_queues);
                            runtime.block_on(local.run_until(async move {
                                let client_task = tokio::task::spawn_local(client.run());
                                while let Some(event) = output_receiver.recv().await {
                                    forwarder_queues.push_output(event);
                                }
                                let _ = client_task.await;
                            }));
                        }
                        Err(error) => {
                            worker_queues.push_output(ironrdp_client::rdp::RdpOutputEvent::ConnectionFailure(
                                ironrdp::connector::custom_err!("failed to initialize Tokio runtime", error),
                            ));
                        }
                    }
                    worker_queues.mark_closed();
                })
                .map_err(|error| Box::from(crate::error::GenericError(anyhow::Error::new(error))))?;

            Ok(Box::new(Self {
                input_sender,
                input_database: ironrdp::input::Database::new(),
                queues,
                event_receiver_taken: false,
                worker: Some(worker),
                #[cfg(windows)]
                clipboard_pump,
            }))
        }

        /// Takes the event receiver for this session. May be called once per session.
        pub fn take_event_receiver(&mut self) -> Result<Box<RdpClientEventReceiver>, Box<IronRdpError>> {
            if self.event_receiver_taken {
                return Err("event receiver was already taken".into());
            }
            self.event_receiver_taken = true;
            Ok(Box::new(RdpClientEventReceiver {
                queues: Arc::clone(&self.queues),
            }))
        }

        fn send_fastpath(&mut self, operation: Operation) -> Result<(), Box<IronRdpError>> {
            let events = self.input_database.apply(core::iter::once(operation));
            if events.is_empty() {
                return Ok(());
            }
            self.input_sender
                .try_send(RdpInputEvent::FastPath(events))
                .map_err(|error| format!("failed to enqueue RDP input: {error}").as_str().into())
        }

        pub fn mouse_move(&mut self, x: u16, y: u16) -> Result<(), Box<IronRdpError>> {
            self.send_fastpath(Operation::MouseMove(ironrdp::input::MousePosition { x, y }))
        }

        pub fn mouse_down(&mut self, button: MouseButtonType) -> Result<(), Box<IronRdpError>> {
            self.send_fastpath(Operation::MouseButtonPressed(button.into()))
        }

        pub fn mouse_up(&mut self, button: MouseButtonType) -> Result<(), Box<IronRdpError>> {
            self.send_fastpath(Operation::MouseButtonReleased(button.into()))
        }

        pub fn scroll_vertical(&mut self, rotation_units: i16) -> Result<(), Box<IronRdpError>> {
            self.send_fastpath(Operation::WheelRotations(ironrdp::input::WheelRotations {
                is_vertical: true,
                rotation_units,
            }))
        }

        pub fn scroll_horizontal(&mut self, rotation_units: i16) -> Result<(), Box<IronRdpError>> {
            self.send_fastpath(Operation::WheelRotations(ironrdp::input::WheelRotations {
                is_vertical: false,
                rotation_units,
            }))
        }

        pub fn key_down(&mut self, scancode: u16, extended: bool) -> Result<(), Box<IronRdpError>> {
            self.send_fastpath(Operation::KeyPressed(scancode_from_u16_and_flag(scancode, extended)))
        }

        pub fn key_up(&mut self, scancode: u16, extended: bool) -> Result<(), Box<IronRdpError>> {
            self.send_fastpath(Operation::KeyReleased(scancode_from_u16_and_flag(scancode, extended)))
        }

        pub fn unicode_key(&mut self, code_point: u32, pressed: bool) -> Result<(), Box<IronRdpError>> {
            let ch = char::from_u32(code_point).ok_or("invalid Unicode scalar value")?;
            let operation = if pressed {
                Operation::UnicodeKeyPressed(ch)
            } else {
                Operation::UnicodeKeyReleased(ch)
            };
            self.send_fastpath(operation)
        }

        pub fn release_all_keys(&mut self) -> Result<(), Box<IronRdpError>> {
            let events = self.input_database.release_all();
            if events.is_empty() {
                return Ok(());
            }
            self.input_sender
                .try_send(RdpInputEvent::FastPath(events))
                .map_err(|error| format!("failed to enqueue release_all input: {error}").as_str().into())
        }

        pub fn resize(&self, width: u16, height: u16, scale_factor: u32) -> Result<(), Box<IronRdpError>> {
            self.input_sender
                .try_send(RdpInputEvent::Resize {
                    width,
                    height,
                    scale_factor,
                    physical_size: None,
                })
                .map_err(|error| format!("failed to enqueue resize request: {error}").as_str().into())
        }

        pub fn clipboard_copy_unicode_text(&self) -> Result<(), Box<IronRdpError>> {
            self.input_sender
                .send_clipboard(ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(
                    ClipboardFormatId::CF_UNICODETEXT,
                )]))
                .map_err(|error| format!("failed to enqueue clipboard copy: {error}").as_str().into())
        }

        pub fn clipboard_copy_formats(&self, formats: &ClipboardFormatList) -> Result<(), Box<IronRdpError>> {
            self.input_sender
                .send_clipboard(ClipboardMessage::SendInitiateCopy(formats.0.clone()))
                .map_err(|error| format!("failed to enqueue clipboard copy: {error}").as_str().into())
        }

        pub fn clipboard_request_format_data(&self, format_id: u32) -> Result<(), Box<IronRdpError>> {
            self.input_sender
                .send_clipboard(ClipboardMessage::SendInitiatePaste(ClipboardFormatId::new(format_id)))
                .map_err(|error| {
                    format!("failed to enqueue clipboard paste request: {error}")
                        .as_str()
                        .into()
                })
        }

        pub fn clipboard_submit_format_data(&self, data: &[u8]) -> Result<(), Box<IronRdpError>> {
            self.input_sender
                .send_clipboard(ClipboardMessage::SendFormatData(OwnedFormatDataResponse::new_data(
                    data.to_vec(),
                )))
                .map_err(|error| format!("failed to enqueue clipboard data: {error}").as_str().into())
        }

        pub fn clipboard_submit_format_data_error(&self) -> Result<(), Box<IronRdpError>> {
            self.input_sender
                .send_clipboard(ClipboardMessage::SendFormatData(OwnedFormatDataResponse::new_error()))
                .map_err(|error| {
                    format!("failed to enqueue clipboard error response: {error}")
                        .as_str()
                        .into()
                })
        }

        /// Requests a graceful RDP disconnect (Shutdown Request PDU).
        pub fn request_graceful_close(&self) {
            self.input_sender.request_graceful_close();
        }

        /// Requests immediate cancellation of the connection or active session.
        pub fn request_close(&self) {
            self.input_sender.request_close();
        }

        #[diplomat::attr(auto, getter = "is_running")]
        pub fn get_is_running(&self) -> bool {
            !self.queues.is_closed()
        }
    }
}

impl Drop for ffi::RdpClientSession {
    fn drop(&mut self) {
        self.input_sender.request_close();
        // Join the Tokio worker before stopping the Win32 clipboard pump so any final
        // `WinCliprdrBackend` event sent during teardown is still drained without blocking.
        if let Some(worker) = self.worker.take() {
            debug!("Joining ironrdp-dotnet-client worker thread on drop");
            let _ = worker.join();
        }
        #[cfg(windows)]
        {
            drop(self.clipboard_pump.take());
        }
    }
}
