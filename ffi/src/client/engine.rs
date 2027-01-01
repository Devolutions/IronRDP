//! The engine of `ironrdp-client` behind `ffi::RdpClientSession`, on Windows, Linux and macOS.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp::connector::credssp::KerberosConfig;
use ironrdp::pdu::gcc::{ClientMonitorData, Monitor, MonitorFlags};
use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use ironrdp::pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp::pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp::pdu::rdp::server_notifications::InputMode;
use ironrdp::session::GracefulDisconnectReason;
use ironrdp_client::config::{ClipboardType, Config, ConfigBuilder, Destination, VmConnectMode};
use ironrdp_client::output_channel::{OutputEventReceiver, output_channel};
use ironrdp_client::rdp::{AutoReconnectDecision, RdpClient, RdpInputEvent, RdpInputSender, RdpOutputEvent};
use ironrdp_client::usb::{UsbDeviceMatch, UsbRedirectionConfig};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use super::{AudioMode, Close, ConfigState, End, Ended, EventData, Frame, LocalDevice};
use crate::error::GenericError;
use crate::error::ffi::IronRdpError;

/// How many events wait for the caller before the session waits for it.
const EVENTS: usize = 64;
/// How long input waits when the session is busy, before it is sent again.
const RETRY: Duration = Duration::from_millis(5);

type LastError = Arc<Mutex<Option<ErrorInfo>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What waits for `start`.
struct Pending {
    /// Always there: `None` only while it is being changed.
    client: Option<RdpClient>,
    state: ConfigState,
    /// Whether a clipboard of this computer is attached.
    has_clipboard: bool,
    clipboard_enabled: bool,
}

impl Pending {
    fn change_client(&mut self, change: impl FnOnce(RdpClient) -> RdpClient) {
        self.client = self.client.take().map(change);
    }
}

pub(crate) struct Session {
    runtime: Arc<Runtime>,
    pending: Mutex<Option<Pending>>,
    session: RdpInputSender,
    input: mpsc::UnboundedSender<RdpInputEvent>,
    output: Mutex<OutputEventReceiver>,
    last_error: LastError,
    ended: AtomicBool,
    /// Lives as long as the session.
    #[cfg(windows)]
    drives: Mutex<Option<ironrdp_rdpdr_native::LogicalDriveWatcher>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.session.request_close();
    }
}

impl Session {
    pub(crate) fn new(state: &ConfigState) -> Result<Self, Box<IronRdpError>> {
        let config = configure(state).map_err(GenericError)?;
        let clipboard_enabled = !matches!(config.channels().clipboard, ClipboardType::Disable);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ironrdp-client-worker")
            .enable_all()
            .build()?;
        let (output_sender, output) = output_channel(EVENTS);
        let last_error = LastError::default();
        let mut client = RdpClient::new(config, output_sender)
            .with_desktop_updates()
            .with_server_error_info_handler({
                let last_error = Arc::clone(&last_error);
                Box::new(move |info| *lock(&last_error) = Some(info))
            });
        if let Some(attempts) = state.auto_reconnect.filter(|attempts| *attempts > 0) {
            client = client.with_auto_reconnect(attempts);
        }
        let session = client.input_sender();
        let (input, input_events) = mpsc::unbounded_channel();
        runtime.spawn(forward(input_events, session.clone()));
        Ok(Self {
            runtime: Arc::new(runtime),
            pending: Mutex::new(Some(Pending {
                client: Some(client),
                state: state.clone(),
                has_clipboard: false,
                clipboard_enabled,
            })),
            session,
            input,
            output: Mutex::new(output),
            last_error,
            ended: AtomicBool::new(false),
            #[cfg(windows)]
            drives: Mutex::new(None),
        })
    }

    pub(crate) fn attach_native_clipboard(&self) -> Result<NativeClipboard, Box<IronRdpError>> {
        let mut pending = lock(&self.pending);
        let pending = pending.as_mut().ok_or("the session is started")?;
        if pending.has_clipboard {
            return Err("a clipboard is attached already".into());
        }
        if !pending.clipboard_enabled {
            return Err("the clipboard is disabled".into());
        }
        let clipboard = NativeClipboard::new(ClipboardProxy(self.session.clone()))?;
        if let Some(factory) = clipboard.backend_factory() {
            pending.change_client(|client| client.with_cliprdr_backend_factory(factory));
        }
        pending.has_clipboard = true;
        Ok(clipboard)
    }

    pub(crate) fn start(&self) -> Result<(), Box<IronRdpError>> {
        let mut pending = lock(&self.pending).take().ok_or("the session is started")?;
        if cfg!(any(windows, target_os = "macos")) && pending.clipboard_enabled && !pending.has_clipboard {
            // Created on this thread, the clipboard of the system would have no message loop.
            tracing::info!("No clipboard is attached: the session goes without it");
            let factory = ironrdp_cliprdr_native::StubClipboard::new().backend_factory();
            pending.change_client(|client| client.with_cliprdr_backend_factory(factory));
        }
        let client = pending.client.take().ok_or("the session is started")?;
        let client = self.attach_devices(client, &pending.state);
        let runtime = Arc::clone(&self.runtime);
        std::thread::Builder::new()
            .name("ironrdp-client".to_owned())
            .spawn(move || {
                runtime.block_on(client.run());
                tracing::debug!("The session is over");
            })?;
        Ok(())
    }

    pub(crate) fn next_event(&self, timeout: Duration) -> Option<EventData> {
        let mut output = lock(&self.output);
        loop {
            if self.ended.load(Ordering::Acquire) {
                return None;
            }
            let received = self
                .runtime
                .block_on(async { tokio::time::timeout(timeout, output.recv()).await });
            let event = match received {
                Err(_elapsed) => return None,
                Ok(Some(event)) => translate(event, &self.last_error),
                Ok(None) => Some(EventData::Ended(Ended {
                    end: End::Lost,
                    error_info: None,
                    message: "The session ended unexpectedly.".to_owned(),
                })),
            };
            if let Some(event) = event {
                if matches!(event, EventData::Ended(_)) {
                    self.ended.store(true, Ordering::Release);
                }
                return Some(event);
            }
        }
    }

    pub(crate) fn is_ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    pub(crate) fn close(&self, gracefully: bool) {
        if gracefully {
            self.session.request_graceful_close();
        } else {
            self.session.request_close();
        }
    }

    pub(crate) fn send_fast_path(&self, events: Vec<FastPathInputEvent>) {
        let _ = self.input.send(RdpInputEvent::FastPath(events.into_iter().collect()));
    }

    pub(crate) fn resize(&self, width: u16, height: u16, scale_factor: u32) {
        let _ = self.input.send(RdpInputEvent::Resize {
            width,
            height,
            scale_factor,
            physical_size: None,
        });
    }

    #[cfg(windows)]
    fn attach_devices(&self, client: RdpClient, state: &ConfigState) -> RdpClient {
        use ironrdp_rdpdr_native::{
            LogicalDriveSelection, WindowsPrinterRedirection, WindowsPrinterSelection, WindowsRdpdrBackendFactory,
        };

        let printers = state.printers.unwrap_or(false);
        let smartcard = state.smartcard.unwrap_or(false);
        if !state
            .rdpdr
            .unwrap_or_else(|| state.has_drives() || printers || smartcard)
        {
            return client;
        }
        let selection = LogicalDriveSelection::from_letters(false, state.drive_letters.iter().copied());
        let factory = WindowsRdpdrBackendFactory::from_drives(Vec::new())
            .and_then(|factory| factory.with_logical_drives(selection.clone()));
        let factory = match factory {
            Ok(factory) => factory,
            Err(err) => {
                tracing::warn!(%err, "The session goes without the devices of this computer");
                return client;
            }
        };
        let printer_redirection = if printers {
            WindowsPrinterRedirection::new(WindowsPrinterSelection::All)
        } else {
            WindowsPrinterRedirection::default()
        };
        let factory = factory
            .with_dynamic_drives(state.later_drives)
            .with_smartcard(smartcard)
            .with_printer_redirection(printer_redirection);
        if state.later_drives {
            match watch_drives(selection, self.session.clone()) {
                Ok(watcher) => *lock(&self.drives) = Some(watcher),
                Err(err) => tracing::warn!(%err, "The session goes without the drives that are plugged in later"),
            }
        }
        client.with_rdpdr_backend_factory(Box::new(factory))
    }

    #[cfg(not(windows))]
    #[expect(clippy::unused_self, reason = "the same as on Windows")]
    fn attach_devices(&self, client: RdpClient, state: &ConfigState) -> RdpClient {
        const DRIVE_ID: u32 = 1;

        let Some((folder, name)) = &state.shared_folder else {
            return client;
        };
        let name = if name.is_empty() {
            std::path::Path::new(folder)
                .file_name()
                .map_or_else(|| "Files".to_owned(), |name| name.to_string_lossy().into_owned())
        } else {
            name.clone()
        };
        let factory =
            ironrdp_rdpdr_native::backend::NixRdpdrBackendFactory::new(folder.clone()).with_drive(DRIVE_ID, name);
        client.with_rdpdr_backend_factory(Box::new(factory))
    }
}

#[cfg(windows)]
fn watch_drives(
    selection: ironrdp_rdpdr_native::LogicalDriveSelection,
    session: RdpInputSender,
) -> std::io::Result<ironrdp_rdpdr_native::LogicalDriveWatcher> {
    use ironrdp_rdpdr_native::{LogicalDriveChange, LogicalDriveWatcher};

    LogicalDriveWatcher::spawn(selection, move |change| {
        let event = match change {
            LogicalDriveChange::Arrived(drive) => RdpInputEvent::AddRdpdrDrive {
                device_id: drive.device_id(),
                name: drive.display_name(),
            },
            LogicalDriveChange::Removed(drive) => RdpInputEvent::RemoveRdpdrDrive {
                device_id: drive.device_id(),
            },
        };
        // The watcher tries again later when the session is busy.
        !matches!(session.try_send(event), Err(TrySendError::Full(_)))
    })
}

/// Sends the input to the session in order, waiting while it is busy.
async fn forward(mut events: mpsc::UnboundedReceiver<RdpInputEvent>, session: RdpInputSender) {
    while let Some(mut event) = events.recv().await {
        loop {
            match session.try_send(event) {
                Ok(()) => break,
                Err(TrySendError::Full(refused)) => event = refused,
                Err(TrySendError::Closed(_)) => return,
            }
            tokio::time::sleep(RETRY).await;
        }
    }
}

fn configure(state: &ConfigState) -> anyhow::Result<Config> {
    let name = state.client_name.clone().unwrap_or_else(|| {
        std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "ironrdp".to_owned())
    });
    let platform = if cfg!(windows) {
        MajorPlatformType::WINDOWS
    } else if cfg!(target_os = "macos") {
        MajorPlatformType::MACINTOSH
    } else {
        MajorPlatformType::UNIX
    };
    let host = state.host.trim();
    anyhow::ensure!(!host.is_empty(), "no destination");
    let mut builder = ConfigBuilder::new()
        .with_destination(Destination::from_parts(host, state.port))
        .with_client_name(name.clone())
        .with_platform(platform);
    if let Some((vm_id, enhanced)) = &state.vmconnect {
        let mode = if *enhanced {
            VmConnectMode::Enhanced
        } else {
            VmConnectMode::Basic
        };
        builder = builder.with_vmconnect_mode(vm_id.clone(), mode);
    }
    if state.current_user {
        #[cfg(windows)]
        {
            builder = builder.with_vmconnect_current_user(true);
        }
        #[cfg(not(windows))]
        anyhow::bail!("only Windows can connect as the current user");
    }
    if let Some(username) = &state.username {
        builder = builder.with_username(username.clone());
    }
    if let Some(password) = &state.password {
        builder = builder.with_password(password.clone());
    }
    if let Some(domain) = &state.domain {
        builder = builder.with_domain(domain.clone());
    }
    if let Some(kdc) = state.kdc_url.as_deref().map(str::trim).filter(|url| !url.is_empty()) {
        builder = builder.with_kerberos_config(KerberosConfig::new_with_kdc_url(Some(kdc.to_owned()), name)?);
    }
    builder = builder
        .with_client_build(state.client_build.unwrap_or(0))
        .with_client_dir(state.client_dir.clone().unwrap_or_else(|| "ironrdp".to_owned()));
    if let Some(layout) = state.keyboard_layout {
        builder = builder.with_keyboard_layout(layout);
    }
    #[cfg(windows)]
    if let Some(hwnd) = state.webauthn_parent_hwnd {
        builder = builder.with_webauthn_parent_hwnd(hwnd);
    }
    if let Some((width, height)) = state.desktop_size {
        builder = builder.with_desktop_width(width).with_desktop_height(height);
    }
    if let Some(scale) = state.desktop_scale_factor {
        builder = builder.with_desktop_scale_factor(scale);
    }
    if state.monitors.len() >= 2 {
        let monitors = state.monitors.iter().map(|monitor| Monitor {
            left: monitor.left,
            top: monitor.top,
            right: monitor.left + i32::from(monitor.width) - 1,
            bottom: monitor.top + i32::from(monitor.height) - 1,
            flags: if monitor.is_primary {
                MonitorFlags::PRIMARY
            } else {
                MonitorFlags::empty()
            },
        });
        builder = builder.with_monitor_layout(ClientMonitorData {
            monitors: monitors.collect(),
        });
    }
    if let Some(timeout) = state.connection_timeout_ms {
        builder = builder.with_connection_timeout(Duration::from_millis(u64::from(timeout)));
    }
    if let Some(enabled) = state.relative_mouse {
        builder = builder.with_relative_mouse_input(enabled);
    }
    if let Some(mode) = state.audio_mode {
        builder = builder.with_audio_mode(match mode {
            AudioMode::RedirectToClient => ironrdp_cfg::AudioMode::RedirectToClient,
            AudioMode::PlayOnServer => ironrdp_cfg::AudioMode::PlayOnServer,
            AudioMode::Disabled => ironrdp_cfg::AudioMode::Disabled,
        });
    }
    if let Some(enabled) = state.audio_capture {
        builder = builder.with_audio_capture(enabled);
    }
    if let Some(enabled) = state.clipboard {
        builder = builder.with_clipboard(if enabled {
            ClipboardType::Enable
        } else {
            ClipboardType::Disable
        });
    }
    let printers = state.printers.unwrap_or(false);
    let smartcard = state.smartcard.unwrap_or(false);
    if let Some(enabled) = state
        .rdpdr
        .or_else(|| (state.has_drives() || printers || smartcard).then_some(true))
    {
        builder = builder.with_rdpdr(enabled);
    }
    if let Some(enabled) = state.printers {
        builder = builder.with_printers(enabled);
    }
    if let Some(enabled) = state.easy_print {
        builder = builder.with_easy_print(enabled);
    }
    if let Some(enabled) = state.smartcard {
        builder = builder.with_smartcard(enabled);
    }
    if let Some(enabled) = state.webauthn {
        builder = builder.with_webauthn(enabled);
    }
    if !state.usb_devices.is_empty() || state.later_usb_devices {
        builder = builder.with_usb_redirection(Some(UsbRedirectionConfig {
            devices: state
                .usb_devices
                .iter()
                .cloned()
                .map(UsbDeviceMatch::InstanceId)
                .collect(),
            auto: state.later_usb_devices,
            ..UsbRedirectionConfig::default()
        }));
    }
    if !state.pnp_devices.is_empty() {
        builder = builder.with_pnp_redirection(ironrdp_client::pnp::PnpConfig::native(&state.pnp_devices));
    }
    builder.build()
}

fn translate(event: RdpOutputEvent, last_error: &LastError) -> Option<EventData> {
    let last_error = || lock(last_error).take();
    Some(match event {
        RdpOutputEvent::Authentication { certificate, kerberos } => EventData::Authentication { certificate, kerberos },
        RdpOutputEvent::Connected => EventData::Connected,
        RdpOutputEvent::AutoReconnected => EventData::AutoReconnected,
        RdpOutputEvent::InputModeChange(mode) => EventData::InputMode {
            relative_mouse: mode.contains(InputMode::RELATIVE_MOUSE),
        },
        RdpOutputEvent::DesktopSize(size) => EventData::DesktopSize {
            width: size.width,
            height: size.height,
        },
        RdpOutputEvent::LoginComplete => EventData::LoginComplete,
        RdpOutputEvent::DesktopUpdate(update) => {
            let (pixels, width, height, region) = update.into_parts();
            EventData::Frame(Frame {
                pixels,
                desktop_width: width.get(),
                desktop_height: height.get(),
                left: region.left,
                top: region.top,
                width: region.right - region.left + 1,
                height: region.bottom - region.top + 1,
            })
        }
        RdpOutputEvent::Image { buffer, width, height } => EventData::Frame(Frame {
            pixels: buffer,
            desktop_width: width.get(),
            desktop_height: height.get(),
            left: 0,
            top: 0,
            width: width.get(),
            height: height.get(),
        }),
        RdpOutputEvent::PointerDefault => EventData::PointerDefault,
        RdpOutputEvent::PointerHidden => EventData::PointerHidden,
        RdpOutputEvent::PointerPosition { x, y } => EventData::PointerPosition { x, y },
        RdpOutputEvent::PointerBitmap(pointer) => EventData::PointerBitmap(pointer),
        RdpOutputEvent::DisplayResizeFallback(reason) => {
            tracing::debug!(?reason, "The desktop keeps its size");
            EventData::DisplayResizeFallback
        }
        RdpOutputEvent::AutoReconnecting {
            attempt,
            maximum_attempts,
            response,
            ..
        } => {
            // An error means that the session does not wait for the answer anymore.
            let _ = response.send(AutoReconnectDecision::Continue);
            EventData::AutoReconnecting {
                attempt,
                maximum_attempts,
            }
        }
        RdpOutputEvent::LogonError(info) => {
            tracing::warn!(?info, "The server reports a problem of the logon");
            return None;
        }
        RdpOutputEvent::ConnectionFailure(err) => {
            let info = last_error();
            EventData::Ended(Ended {
                end: End::NotConnected,
                error_info: info.map(ErrorInfo::as_u32),
                message: info.map_or_else(|| err.report().to_string(), ErrorInfo::description),
            })
        }
        RdpOutputEvent::Terminated(Ok(reason)) => {
            let info = last_error();
            let close = close_of(&reason, info);
            let message = match info {
                Some(info) if close != Close::Local => info.description(),
                _ => reason.description(),
            };
            EventData::Ended(Ended {
                end: End::Closed(close),
                error_info: info.map(ErrorInfo::as_u32),
                message,
            })
        }
        RdpOutputEvent::Terminated(Err(err)) => {
            let info = last_error();
            EventData::Ended(Ended {
                end: info.map_or(End::Lost, |info| End::Closed(close_of_info(info))),
                error_info: info.map(ErrorInfo::as_u32),
                message: info.map_or_else(|| err.report().to_string(), ErrorInfo::description),
            })
        }
        _ => return None,
    })
}

fn close_of(reason: &GracefulDisconnectReason, info: Option<ErrorInfo>) -> Close {
    match (reason, info) {
        (GracefulDisconnectReason::UserInitiated, _) => Close::Local,
        (_, Some(info)) => close_of_info(info),
        (_, None) => Close::Other,
    }
}

fn close_of_info(info: ErrorInfo) -> Close {
    use ProtocolIndependentCode as Code;

    let ErrorInfo::ProtocolIndependentCode(code) = info else {
        return Close::Other;
    };
    match code {
        Code::DisconnectedByOtherconnection => Close::TakenOver,
        Code::RpcInitiatedDisconnect | Code::RpcInitiatedDisconnectByuser => Close::Disconnected,
        Code::RpcInitiatedLogoff | Code::LogoffByUser => Close::LoggedOff,
        Code::ServerShutdown | Code::ServerReboot => Close::ServerStops,
        _ => Close::Other,
    }
}

#[derive(Debug, Clone)]
struct ClipboardProxy(RdpInputSender);

impl ironrdp::cliprdr::backend::ClipboardMessageProxy for ClipboardProxy {
    fn send_clipboard_message(&self, message: ironrdp::cliprdr::backend::ClipboardMessage) {
        if self.0.send_clipboard(message).is_err() {
            tracing::warn!("The session ended before a change of the clipboard");
        }
    }
}

/// The clipboard of this computer, on the thread that created it.
pub(crate) struct NativeClipboard {
    #[cfg(windows)]
    _clipboard: ironrdp_cliprdr_native::WinClipboard,
    #[cfg(target_os = "macos")]
    clipboard: core::cell::RefCell<ironrdp_cliprdr_native::MacClipboard>,
}

impl NativeClipboard {
    #[cfg(windows)]
    fn new(proxy: ClipboardProxy) -> Result<Self, Box<IronRdpError>> {
        Ok(Self {
            _clipboard: ironrdp_cliprdr_native::WinClipboard::with_file_transfer(proxy, true)?,
        })
    }

    #[cfg(target_os = "macos")]
    fn new(proxy: ClipboardProxy) -> Result<Self, Box<IronRdpError>> {
        // `MacClipboard::new` panics elsewhere, and a panic cannot cross the FFI boundary.
        if !crate::clipboard::macos::on_main_thread() {
            return Err("the clipboard must be attached on the main thread".into());
        }
        Ok(Self {
            clipboard: core::cell::RefCell::new(ironrdp_cliprdr_native::MacClipboard::new(proxy)?),
        })
    }

    /// The client makes the clipboard of Linux itself.
    #[cfg(target_os = "linux")]
    fn new(_: ClipboardProxy) -> Result<Self, Box<IronRdpError>> {
        Ok(Self {})
    }

    #[cfg(windows)]
    fn backend_factory(&self) -> Option<Box<dyn ironrdp::cliprdr::backend::CliprdrBackendFactory + Send>> {
        Some(self._clipboard.backend_factory())
    }

    #[cfg(target_os = "macos")]
    fn backend_factory(&self) -> Option<Box<dyn ironrdp::cliprdr::backend::CliprdrBackendFactory + Send>> {
        Some(self.clipboard.borrow().backend_factory())
    }

    #[cfg(target_os = "linux")]
    #[expect(clippy::unused_self, reason = "the same as on Windows and macOS")]
    fn backend_factory(&self) -> Option<Box<dyn ironrdp::cliprdr::backend::CliprdrBackendFactory + Send>> {
        None
    }

    #[cfg_attr(
        not(target_os = "macos"),
        expect(clippy::unused_self, reason = "only macOS has work to do")
    )]
    pub(crate) fn poll(&self) {
        #[cfg(target_os = "macos")]
        if let Ok(mut clipboard) = self.clipboard.try_borrow_mut() {
            clipboard.poll();
        }
    }
}

pub(crate) fn usb_devices() -> Result<Vec<LocalDevice>, Box<IronRdpError>> {
    let devices = ironrdp_client::usb::local_devices()?;
    let describe = |device: ironrdp_client::usb::LocalUsbDevice| {
        let identity = device.identity;
        let model = format!("USB device {:04X}:{:04X}", identity.vendor_id, identity.product_id);
        let words: Vec<String> = [device.manufacturer, device.product].into_iter().flatten().collect();
        let is_usable = |driver: &str| {
            let driver = driver.to_ascii_lowercase();
            driver == "winusb" || driver == "usbccgp"
        };
        Some(LocalDevice {
            instance_id: identity.instance_id?,
            name: if words.is_empty() { model } else { words.join(" ") },
            available: !cfg!(windows) || device.driver.as_deref().is_some_and(is_usable),
            vendor_id: identity.vendor_id,
            product_id: identity.product_id,
        })
    };
    Ok(devices.into_iter().filter_map(describe).collect())
}

pub(crate) fn pnp_devices() -> Result<Vec<LocalDevice>, Box<IronRdpError>> {
    let devices = ironrdp_client::pnp::local_devices()?;
    Ok(devices
        .into_iter()
        .map(|device| LocalDevice {
            instance_id: device.instance_id,
            name: device.name,
            available: true,
            ..LocalDevice::default()
        })
        .collect())
}
