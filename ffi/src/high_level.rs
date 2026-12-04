use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use ironrdp_client::output_channel::OutputEventReceiver;
use ironrdp_client::rdp::RdpInputSender;

#[derive(Default)]
struct Options {
    certificate_timeout_ms: u32,
    desktop_updates: bool,
    raw_transport_addr: Option<std::net::SocketAddr>,
    kdc_forwarding: bool,
    playback: bool,
    capture: bool,
    output_device: String,
    input_device: String,
    cameras: bool,
    webauthn: bool,
    webauthn_parent: isize,
    #[cfg(all(windows, feature = "high-level-devices"))]
    drives: Vec<Drive>,
}

#[cfg(all(windows, feature = "high-level-devices"))]
struct Drive {
    name: String,
    path: String,
    read_only: bool,
}

#[derive(Clone)]
struct CertificateRequest {
    id: u64,
    der: Vec<u8>,
    endpoint: String,
    failure: String,
}

struct PendingCertificate {
    request: CertificateRequest,
    deadline: Instant,
    delivered: bool,
    decision: Option<bool>,
}

#[derive(Default)]
struct CertificateState {
    stopped: bool,
    pending: Option<PendingCertificate>,
}

static NEXT_CERTIFICATE_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct CertificateBroker {
    state: Mutex<CertificateState>,
    changed: Condvar,
}

impl CertificateBroker {
    fn request(&self, der: &[u8], endpoint: &str, failure: &str, timeout: Duration) -> bool {
        let Ok(mut state) = self.state.lock() else { return false };
        if state.stopped || state.pending.is_some() {
            return false;
        }
        let Ok(id) =
            NEXT_CERTIFICATE_REQUEST_ID.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        else {
            return false;
        };
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return false;
        };
        state.pending = Some(PendingCertificate {
            request: CertificateRequest {
                id,
                der: der.to_vec(),
                endpoint: endpoint.to_owned(),
                failure: failure.to_owned(),
            },
            deadline,
            delivered: false,
            decision: None,
        });
        loop {
            let Some(pending) = state.pending.as_ref() else {
                return false;
            };
            if state.stopped || Instant::now() >= pending.deadline {
                state.pending = None;
                return false;
            }
            if let Some(decision) = pending.decision {
                state.pending = None;
                return decision;
            }
            let remaining = pending.deadline.saturating_duration_since(Instant::now());
            let Ok((next, _)) = self.changed.wait_timeout(state, remaining) else {
                return false;
            };
            state = next;
        }
    }

    fn take_request(&self) -> Option<CertificateRequest> {
        let mut state = self.state.lock().ok()?;
        if state.stopped {
            return None;
        }
        let pending = state.pending.as_mut()?;
        if pending.delivered || pending.decision.is_some() || Instant::now() >= pending.deadline {
            return None;
        }
        pending.delivered = true;
        Some(pending.request.clone())
    }

    fn respond(&self, id: u64, approve: bool) -> bool {
        let Ok(mut state) = self.state.lock() else { return false };
        if state.stopped {
            return false;
        }
        let Some(pending) = state.pending.as_mut() else {
            return false;
        };
        if pending.request.id != id
            || !pending.delivered
            || pending.decision.is_some()
            || Instant::now() >= pending.deadline
        {
            return false;
        }
        pending.decision = Some(approve);
        self.changed.notify_one();
        true
    }

    fn stop(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.stopped = true;
            state.pending = None;
            self.changed.notify_all();
        }
    }
}

struct Session {
    input: RdpInputSender,
    receiver: OutputEventReceiver,
    poll_runtime: tokio::runtime::Runtime,
    certificates: Arc<CertificateBroker>,
    raw_transport: Option<ironrdp_client::rdp::raw_transport::RawTransportHost>,
    kdc: Option<ironrdp_client::external_kdc::ExternalKdcHost>,
    kdc_ids: std::collections::HashMap<u64, ironrdp_client::external_kdc::ExternalKdcRequestId>,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Session {
    fn stop(&mut self) -> std::thread::Result<()> {
        self.certificates.stop();
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(thread) = self.thread.take() {
            thread.join()?;
        }
        self.kdc.take();
        self.kdc_ids.clear();
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.stop().is_err() {
            tracing::error!("High-level session thread panicked");
        }
    }
}

#[diplomat::bridge]
pub mod ffi {
    use core::fmt::Write as _;
    use core::time::Duration;

    use diplomat_runtime::DiplomatWrite;
    use ironrdp_client::config::{ConfigBuilder, Destination};
    use ironrdp_client::rdp::{RdpClient, RdpInputEvent, RdpOutputEvent};

    use crate::error::GenericError;
    use crate::error::ffi::{IronRdpError, IronRdpErrorKind};
    use crate::graphics::ffi::DecodedPointer;
    use crate::pdu::ffi::FastPathInputEventIterator;

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct HighLevelSession(pub(super) super::Session);

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct HighLevelEvent(pub(super) RdpOutputEvent);

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct HighLevelOptions(super::Options);

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct HighLevelCertificateRequest(pub(super) super::CertificateRequest);

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct HighLevelKdcRequest(pub(super) ironrdp_client::external_kdc::ExternalKdcRequest);

    pub enum HighLevelKdcProtocol {
        Tcp,
        Udp,
        Http,
        Https,
    }

    pub enum HighLevelEventType {
        Connected,
        Image,
        ConnectionFailure,
        Terminated,
        LoginComplete,
        RemoteSessionId,
        ServerRedirected,
        PointerDefault,
        PointerHidden,
        PointerPosition,
        PointerBitmap,
        ResizeFallback,
        MonitorLayoutRejected,
        Other,
        DesktopUpdate,
    }

    pub enum HighLevelDisconnectReason {
        User,
        Server,
        Other,
        Error,
    }

    pub enum HighLevelResizeFallbackReason {
        DisplayControlUnavailable,
        CapabilitiesTimedOut,
        ReactivationTimedOut,
    }

    impl HighLevelOptions {
        pub fn new() -> Box<Self> {
            Box::new(Self(super::Options::default()))
        }

        pub fn desktop_updates(&mut self, enabled: bool) {
            self.0.desktop_updates = enabled;
        }

        pub fn raw_transport(&mut self, local_address: &str) -> Result<(), Box<IronRdpError>> {
            self.0.raw_transport_addr = Some(
                local_address
                    .parse()
                    .map_err(|error| GenericError(anyhow::anyhow!("invalid local socket address: {error}")))?,
            );
            Ok(())
        }

        pub fn kdc_forwarding(&mut self, enabled: bool) {
            self.0.kdc_forwarding = enabled;
        }

        pub fn certificate_trust(&mut self, timeout_ms: u32) -> Result<(), Box<IronRdpError>> {
            if timeout_ms == 0 {
                return Err("certificate trust timeout must be nonzero".into());
            }
            self.0.certificate_timeout_ms = timeout_ms;
            Ok(())
        }

        pub fn audio(
            &mut self,
            playback: bool,
            capture: bool,
            output_device: &str,
            input_device: &str,
        ) -> Result<(), Box<IronRdpError>> {
            if (playback || capture) && !cfg!(feature = "high-level-devices") {
                return Err("native library was built without high-level devices".into());
            }
            if (playback || capture) && cfg!(target_os = "android") {
                return Err("audio is unavailable on Android".into());
            }
            self.0.playback = playback;
            self.0.capture = capture;
            self.0.output_device = output_device.to_owned();
            self.0.input_device = input_device.to_owned();
            Ok(())
        }

        pub fn cameras(&mut self, enabled: bool) -> Result<(), Box<IronRdpError>> {
            if enabled && (!cfg!(feature = "high-level-devices") || !cfg!(windows)) {
                return Err("camera redirection requires Windows and high-level devices".into());
            }
            self.0.cameras = enabled;
            Ok(())
        }

        pub fn webauthn(&mut self, enabled: bool, parent_hwnd: isize) -> Result<(), Box<IronRdpError>> {
            if enabled && (!cfg!(feature = "high-level-devices") || !cfg!(windows)) {
                return Err("WebAuthn redirection requires Windows and high-level devices".into());
            }
            self.0.webauthn = enabled;
            self.0.webauthn_parent = parent_hwnd;
            Ok(())
        }

        pub fn add_drive(&mut self, name: &str, path: &str, read_only: bool) -> Result<(), Box<IronRdpError>> {
            #[cfg(all(windows, feature = "high-level-devices"))]
            {
                let id = u32::try_from(self.0.drives.len())
                    .ok()
                    .and_then(|n| n.checked_add(ironrdp_rdpdr_native::FIRST_NAMED_DRIVE_DEVICE_ID))
                    .ok_or("too many redirected drives")?;
                let drive = ironrdp_rdpdr_native::RedirectedDrive::new(id, name, path, read_only)
                    .map_err(|error| GenericError(error.into()))?;
                let wire_name = ironrdp::rdpdr::pdu::efs::DeviceAnnounceHeader::announced_drive_name(name);
                let wire_name = wire_name.strip_suffix(':').unwrap_or(&wire_name).to_uppercase();
                if self.0.drives.iter().any(|existing| {
                    let name = ironrdp::rdpdr::pdu::efs::DeviceAnnounceHeader::announced_drive_name(&existing.name);
                    name.strip_suffix(':').unwrap_or(&name).to_uppercase() == wire_name
                }) {
                    return Err("redirected drive names must be distinct".into());
                }
                let _ = drive;
                self.0.drives.push(super::Drive {
                    name: name.to_owned(),
                    path: path.to_owned(),
                    read_only,
                });
                Ok(())
            }
            #[cfg(not(all(windows, feature = "high-level-devices")))]
            {
                let _ = (name, path, read_only);
                Err("drive redirection requires Windows and high-level devices".into())
            }
        }
    }

    impl HighLevelSession {
        pub fn connect(
            host: &str,
            port: u16,
            username: &str,
            password: &str,
            width: u16,
            height: u16,
        ) -> Result<Box<Self>, Box<IronRdpError>> {
            Self::connect_with_options(
                host,
                port,
                username,
                password,
                width,
                height,
                &HighLevelOptions(super::Options::default()),
            )
        }

        pub fn connect_with_options(
            host: &str,
            port: u16,
            username: &str,
            password: &str,
            width: u16,
            height: u16,
            options: &HighLevelOptions,
        ) -> Result<Box<Self>, Box<IronRdpError>> {
            if host.is_empty() || port == 0 || width == 0 || height == 0 {
                return Err("host, port and desktop dimensions must be nonempty".into());
            }
            let certificates = std::sync::Arc::new(super::CertificateBroker::default());
            let builder = ConfigBuilder::new()
                .with_destination(Destination::from_parts(host, port))
                .with_username(username)
                .with_password(password)
                .with_client_build(1)
                .with_client_dir("C:\\")
                .with_client_name("IronRDP")
                .with_platform(ironrdp::pdu::rdp::capability_sets::MajorPlatformType::UNSPECIFIED)
                .with_desktop_width(width)
                .with_desktop_height(height)
                .with_server_pointer(true)
                .with_pointer_software_rendering(false)
                // UNTESTED: A platform-trusted certificate completes validation without prompting.
                // Check a trusted TLS handshake when changing this policy, because valid servers must connect normally.
                .with_certificate_validation(ironrdp_tls::CertificateValidation::Strict);
            let builder = if options.0.certificate_timeout_ms == 0 {
                builder
            } else {
                let certificates = std::sync::Arc::clone(&certificates);
                let timeout = Duration::from_millis(u64::from(options.0.certificate_timeout_ms));
                builder.with_certificate_validation_callback(std::sync::Arc::new(move |der, endpoint, failure| {
                    certificates.request(der, endpoint, failure, timeout)
                }))
            };
            #[cfg(feature = "high-level-devices")]
            let builder = {
                let mut cameras = ironrdp_client::camera::CameraConfig::default();
                if options.0.cameras {
                    cameras.apply_rdp_value("*");
                }
                let builder = builder
                    // UNTESTED: Enabled devices must attach to this client's session without changing low-level sessions.
                    // Check audio, cameras, drives and WebAuthn against a real server when changing this configuration.
                    .with_sound(options.0.playback)
                    .with_audio_capture(options.0.capture)
                    .with_audio_output_device(
                        (!options.0.output_device.is_empty()).then(|| options.0.output_device.clone()),
                    )
                    .with_audio_input_device(
                        (!options.0.input_device.is_empty()).then(|| options.0.input_device.clone()),
                    )
                    .with_cameras(cameras)
                    .with_webauthn(options.0.webauthn);
                #[cfg(windows)]
                let builder = builder
                    .with_webauthn_parent_hwnd(options.0.webauthn_parent)
                    .with_rdpdr(!options.0.drives.is_empty());
                builder
            };
            #[cfg(not(feature = "high-level-devices"))]
            let _ = options;
            let config = builder.build().map_err(GenericError)?;
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            let poll_runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            let (output, receiver) = ironrdp_client::output_channel::output_channel(64);
            let client = RdpClient::new(config, output);
            let client = if options.0.desktop_updates {
                client.with_desktop_updates()
            } else {
                client
            };
            let (client, raw_transport) = if let Some(address) = options.0.raw_transport_addr {
                let (transport, host) = ironrdp_client::rdp::raw_transport::RawTransport::new(address);
                (client.with_raw_transport(transport)?, Some(host))
            } else {
                (client, None)
            };
            let (client, kdc) = if options.0.kdc_forwarding {
                let (forwarder, host) = ironrdp_client::external_kdc::ExternalKdcClient::new(Default::default())?;
                (client.with_external_kdc_client(forwarder)?, Some(host))
            } else {
                (client, None)
            };
            #[cfg(all(windows, feature = "high-level-devices"))]
            let client = if options.0.drives.is_empty() {
                client
            } else {
                let drives = options
                    .0
                    .drives
                    .iter()
                    .enumerate()
                    .map(|(index, drive)| {
                        let id = u32::try_from(index)
                            .ok()
                            .and_then(|n| n.checked_add(ironrdp_rdpdr_native::FIRST_NAMED_DRIVE_DEVICE_ID))
                            .ok_or("too many redirected drives")?;
                        ironrdp_rdpdr_native::RedirectedDrive::new(id, &drive.name, &drive.path, drive.read_only)
                            .map_err(|error| -> Box<IronRdpError> { GenericError(error.into()).into() })
                    })
                    .collect::<Result<Vec<_>, Box<IronRdpError>>>()?;
                let factory = ironrdp_rdpdr_native::WindowsRdpdrBackendFactory::from_drives(drives)
                    .map_err(|error| GenericError(error.into()))?;
                client.with_rdpdr_backend_factory(Box::new(factory))
            };
            let input = client.input_sender();
            let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
            let thread = std::thread::Builder::new()
                .name("ironrdp-high-level".to_owned())
                .spawn(move || {
                    runtime.block_on(async move {
                        tokio::select! {
                            () = client.run() => { let _ = cancelled.await; },
                            _ = &mut cancelled => {},
                        }
                    });
                })?;
            Ok(Box::new(Self(super::Session {
                input,
                receiver,
                poll_runtime,
                certificates,
                raw_transport,
                kdc,
                kdc_ids: Default::default(),
                cancel: Some(cancel),
                thread: Some(thread),
            })))
        }

        pub fn poll(&mut self, timeout_ms: u32) -> Result<Option<Box<HighLevelEvent>>, Box<IronRdpError>> {
            if self.0.cancel.is_none() {
                return Err("session has stopped".into());
            }
            if self.0.thread.as_ref().is_some_and(std::thread::JoinHandle::is_finished) {
                return Err("session thread stopped unexpectedly".into());
            }
            let result = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
                self.0.poll_runtime.block_on(async {
                    tokio::time::timeout(Duration::from_millis(u64::from(timeout_ms)), self.0.receiver.recv()).await
                })
            }))
            .map_err(|_| -> Box<IronRdpError> { "session runtime stopped unexpectedly".into() })?;
            match result {
                Ok(Some(event)) => Ok(Some(Box::new(HighLevelEvent(event)))),
                Ok(None) => Err("session has stopped".into()),
                Err(_) => Ok(None),
            }
        }

        pub fn poll_certificate_request(&mut self) -> Option<Box<HighLevelCertificateRequest>> {
            self.0
                .certificates
                .take_request()
                .map(|request| Box::new(HighLevelCertificateRequest(request)))
        }

        pub fn respond_certificate(&mut self, id: u64, approve: bool) -> Result<(), Box<IronRdpError>> {
            if !self.0.certificates.respond(id, approve) {
                return Err("certificate request is no longer pending".into());
            }
            Ok(())
        }

        pub fn transport_read(&mut self, buffer: &mut [u8], timeout_ms: u32) -> Result<i32, Box<IronRdpError>> {
            if buffer.is_empty() || buffer.len() > ironrdp_client::rdp::raw_transport::RAW_TRANSPORT_CAPACITY {
                return Err("invalid transport buffer length".into());
            }
            let host = self.0.raw_transport.as_ref().ok_or("raw transport is not enabled")?;
            match self.0.poll_runtime.block_on(async {
                tokio::time::timeout(Duration::from_millis(u64::from(timeout_ms)), host.read(buffer)).await
            }) {
                Ok(result) => Ok(i32::try_from(result?).map_err(|_| "transport read length overflow")?),
                Err(_) => Ok(-1),
            }
        }

        pub fn transport_write(&mut self, buffer: &[u8], timeout_ms: u32) -> Result<i32, Box<IronRdpError>> {
            if buffer.is_empty() || buffer.len() > ironrdp_client::rdp::raw_transport::RAW_TRANSPORT_CAPACITY {
                return Err("invalid transport buffer length".into());
            }
            let host = self.0.raw_transport.as_ref().ok_or("raw transport is not enabled")?;
            match self.0.poll_runtime.block_on(async {
                tokio::time::timeout(Duration::from_millis(u64::from(timeout_ms)), host.write(buffer)).await
            }) {
                Ok(result) => Ok(i32::try_from(result?).map_err(|_| "transport write length overflow")?),
                Err(_) => Ok(-1),
            }
        }

        pub fn transport_end_input(&mut self) -> Result<(), Box<IronRdpError>> {
            let host = self.0.raw_transport.as_ref().ok_or("raw transport is not enabled")?;
            self.0.poll_runtime.block_on(host.shutdown_write())?;
            Ok(())
        }

        pub fn poll_kdc_request(
            &mut self,
            timeout_ms: u32,
        ) -> Result<Option<Box<HighLevelKdcRequest>>, Box<IronRdpError>> {
            let host = self.0.kdc.as_ref().ok_or("KDC forwarding is not enabled")?;
            self.0.kdc_ids.retain(|_, id| host.is_pending(*id));
            let result = self.0.poll_runtime.block_on(async {
                tokio::time::timeout(Duration::from_millis(u64::from(timeout_ms)), host.next_request()).await
            });
            match result {
                Ok(Some(request)) => {
                    self.0.kdc_ids.insert(request.id.get(), request.id);
                    Ok(Some(Box::new(HighLevelKdcRequest(request))))
                }
                Ok(None) => Ok(None),
                Err(_) => Ok(None),
            }
        }

        pub fn kdc_request_pending(&self, id: u64) -> bool {
            self.0
                .kdc
                .as_ref()
                .is_some_and(|host| self.0.kdc_ids.get(&id).is_some_and(|id| host.is_pending(*id)))
        }

        pub fn respond_kdc(&mut self, id: u64, response: &[u8]) -> Result<(), Box<IronRdpError>> {
            use ironrdp_client::external_kdc::{ExternalKdcLimits, ExternalKdcResponse};

            let host = self.0.kdc.as_ref().ok_or("KDC forwarding is not enabled")?;
            let request_id = self.0.kdc_ids.remove(&id).ok_or("KDC request is not pending")?;
            if response.len() > ExternalKdcLimits::default().max_response_bytes {
                host.respond(request_id, ExternalKdcResponse::Error(std::io::ErrorKind::InvalidData))?;
                return Err("KDC response exceeds byte limit".into());
            }
            host.respond(request_id, ExternalKdcResponse::Bytes(response.to_vec()))?;
            Ok(())
        }

        pub fn fail_kdc(&mut self, id: u64, cancelled: bool) -> Result<(), Box<IronRdpError>> {
            use ironrdp_client::external_kdc::ExternalKdcResponse;

            let host = self.0.kdc.as_ref().ok_or("KDC forwarding is not enabled")?;
            let request_id = self.0.kdc_ids.remove(&id).ok_or("KDC request is not pending")?;
            let response = if cancelled {
                ExternalKdcResponse::Cancelled
            } else {
                ExternalKdcResponse::Error(std::io::ErrorKind::Other)
            };
            host.respond(request_id, response)?;
            Ok(())
        }

        pub fn send_input(&self, events: &FastPathInputEventIterator) -> Result<(), Box<IronRdpError>> {
            self.0
                .input
                .try_send(RdpInputEvent::FastPath(events.0.iter().copied().collect()))
                .map_err(|error| GenericError(anyhow::anyhow!("input queue: {error}")))?;
            Ok(())
        }

        pub fn resize(&self, width: u16, height: u16, scale_factor: u32) -> Result<(), Box<IronRdpError>> {
            if width == 0 || height == 0 {
                return Err("desktop dimensions must be nonzero".into());
            }
            self.0
                .input
                .try_send(RdpInputEvent::Resize {
                    width,
                    height,
                    scale_factor,
                    physical_size: None,
                })
                .map_err(|error| GenericError(anyhow::anyhow!("input queue: {error}")))?;
            Ok(())
        }

        pub fn request_graceful_close(&self) -> Result<(), Box<IronRdpError>> {
            if self.0.cancel.is_none() {
                return Err("session has stopped".into());
            }
            self.0.certificates.stop();
            self.0.input.request_graceful_close();
            Ok(())
        }

        pub fn close(&mut self) -> Result<(), Box<IronRdpError>> {
            self.0
                .stop()
                .map_err(|_| -> Box<IronRdpError> { "session thread panicked".into() })
        }
    }

    impl HighLevelKdcRequest {
        pub fn id(&self) -> u64 {
            self.0.id.get()
        }

        pub fn protocol(&self) -> HighLevelKdcProtocol {
            use ironrdp_client::external_kdc::KdcProtocol;
            match self.0.protocol {
                KdcProtocol::Tcp => HighLevelKdcProtocol::Tcp,
                KdcProtocol::Udp => HighLevelKdcProtocol::Udp,
                KdcProtocol::Http => HighLevelKdcProtocol::Http,
                KdcProtocol::Https => HighLevelKdcProtocol::Https,
            }
        }

        pub fn url(&self, writeable: &mut DiplomatWrite) {
            let _ = write!(writeable, "{}", self.0.url);
            writeable.flush();
        }

        pub fn data_len(&self) -> usize {
            self.0.data.len()
        }

        pub fn copy_data(&self, destination: &mut [u8]) -> Result<(), Box<IronRdpError>> {
            let Some(destination) = destination.get_mut(..self.0.data.len()) else {
                return Err("KDC request buffer is too short".into());
            };
            destination.copy_from_slice(&self.0.data);
            Ok(())
        }
    }

    impl HighLevelCertificateRequest {
        pub fn id(&self) -> u64 {
            self.0.id
        }

        pub fn der_len(&self) -> usize {
            self.0.der.len()
        }

        pub fn copy_der(&self, destination: &mut [u8]) -> Result<(), Box<IronRdpError>> {
            let Some(destination) = destination.get_mut(..self.0.der.len()) else {
                return Err("certificate buffer is too short".into());
            };
            destination.copy_from_slice(&self.0.der);
            Ok(())
        }

        pub fn endpoint(&self, writeable: &mut DiplomatWrite) {
            let _ = write!(writeable, "{}", self.0.endpoint);
            writeable.flush();
        }

        pub fn failure(&self, writeable: &mut DiplomatWrite) {
            let _ = write!(writeable, "{}", self.0.failure);
            writeable.flush();
        }
    }

    impl HighLevelEvent {
        #[diplomat::attr(auto, getter = "event_type")]
        pub fn get_event_type(&self) -> HighLevelEventType {
            match self.0 {
                RdpOutputEvent::Connected => HighLevelEventType::Connected,
                RdpOutputEvent::Image { .. } => HighLevelEventType::Image,
                RdpOutputEvent::DesktopUpdate(_) => HighLevelEventType::DesktopUpdate,
                RdpOutputEvent::ConnectionFailure(_) => HighLevelEventType::ConnectionFailure,
                RdpOutputEvent::Terminated(_) => HighLevelEventType::Terminated,
                RdpOutputEvent::LoginComplete => HighLevelEventType::LoginComplete,
                RdpOutputEvent::RemoteSessionId(_) => HighLevelEventType::RemoteSessionId,
                RdpOutputEvent::ServerRedirected { .. } => HighLevelEventType::ServerRedirected,
                RdpOutputEvent::PointerDefault => HighLevelEventType::PointerDefault,
                RdpOutputEvent::PointerHidden => HighLevelEventType::PointerHidden,
                RdpOutputEvent::PointerPosition { .. } => HighLevelEventType::PointerPosition,
                RdpOutputEvent::PointerBitmap(_) => HighLevelEventType::PointerBitmap,
                RdpOutputEvent::DisplayResizeFallback(_) => HighLevelEventType::ResizeFallback,
                RdpOutputEvent::MonitorLayoutRejected => HighLevelEventType::MonitorLayoutRejected,
                _ => HighLevelEventType::Other,
            }
        }

        pub fn failure_kind(&self) -> Result<IronRdpErrorKind, Box<IronRdpError>> {
            use ironrdp::connector::ConnectorErrorKind;
            use ironrdp::session::SessionErrorKind;

            match &self.0 {
                RdpOutputEvent::ConnectionFailure(error) => Ok(match error.kind() {
                    ConnectorErrorKind::Encode(_) => IronRdpErrorKind::EncodeError,
                    ConnectorErrorKind::Decode(_) => IronRdpErrorKind::DecodeError,
                    ConnectorErrorKind::Credssp(_) => IronRdpErrorKind::CredsspError,
                    ConnectorErrorKind::AccessDenied => IronRdpErrorKind::AccessDenied,
                    _ => IronRdpErrorKind::Generic,
                }),
                RdpOutputEvent::Terminated(Err(error)) => Ok(match error.kind() {
                    SessionErrorKind::Pdu(_) => IronRdpErrorKind::PduError,
                    SessionErrorKind::Encode(_) => IronRdpErrorKind::EncodeError,
                    SessionErrorKind::Decode(_) => IronRdpErrorKind::DecodeError,
                    _ => IronRdpErrorKind::Generic,
                }),
                _ => Err("event is not a failure".into()),
            }
        }

        pub fn disconnect_reason(&self) -> Result<HighLevelDisconnectReason, Box<IronRdpError>> {
            use ironrdp::session::GracefulDisconnectReason;

            match &self.0 {
                RdpOutputEvent::Terminated(Ok(GracefulDisconnectReason::UserInitiated)) => {
                    Ok(HighLevelDisconnectReason::User)
                }
                RdpOutputEvent::Terminated(Ok(GracefulDisconnectReason::ServerInitiated)) => {
                    Ok(HighLevelDisconnectReason::Server)
                }
                RdpOutputEvent::Terminated(Ok(GracefulDisconnectReason::Other(_))) => {
                    Ok(HighLevelDisconnectReason::Other)
                }
                RdpOutputEvent::Terminated(Err(_)) => Ok(HighLevelDisconnectReason::Error),
                _ => Err("event is not a termination".into()),
            }
        }

        pub fn resize_fallback_reason(&self) -> Result<HighLevelResizeFallbackReason, Box<IronRdpError>> {
            use ironrdp_client::rdp::DisplayResizeFallbackReason;

            match &self.0 {
                RdpOutputEvent::DisplayResizeFallback(reason) => Ok(match reason {
                    DisplayResizeFallbackReason::DisplayControlUnavailable => {
                        HighLevelResizeFallbackReason::DisplayControlUnavailable
                    }
                    DisplayResizeFallbackReason::CapabilitiesTimedOut => {
                        HighLevelResizeFallbackReason::CapabilitiesTimedOut
                    }
                    DisplayResizeFallbackReason::ReactivationTimedOut => {
                        HighLevelResizeFallbackReason::ReactivationTimedOut
                    }
                }),
                _ => Err("event is not a resize fallback".into()),
            }
        }

        pub fn remote_session_id(&self) -> Result<u32, Box<IronRdpError>> {
            match self.0 {
                RdpOutputEvent::RemoteSessionId(id) => Ok(id),
                _ => Err("event has no remote session ID".into()),
            }
        }

        pub fn pointer_x(&self) -> Result<u16, Box<IronRdpError>> {
            match self.0 {
                RdpOutputEvent::PointerPosition { x, .. } => Ok(x),
                _ => Err("event is not a pointer position".into()),
            }
        }

        pub fn pointer_y(&self) -> Result<u16, Box<IronRdpError>> {
            match self.0 {
                RdpOutputEvent::PointerPosition { y, .. } => Ok(y),
                _ => Err("event is not a pointer position".into()),
            }
        }

        pub fn pointer_bitmap(&self) -> Result<Box<DecodedPointer>, Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::PointerBitmap(pointer) => Ok(Box::new(DecodedPointer(std::sync::Arc::clone(pointer)))),
                _ => Err("event is not a pointer bitmap".into()),
            }
        }

        pub fn image_width(&self) -> Result<u16, Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::Image { width, .. } => Ok(width.get()),
                _ => Err("event is not an image".into()),
            }
        }

        pub fn image_height(&self) -> Result<u16, Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::Image { height, .. } => Ok(height.get()),
                _ => Err("event is not an image".into()),
            }
        }

        pub fn copy_image(&self, pixels: &mut [u32]) -> Result<(), Box<IronRdpError>> {
            let RdpOutputEvent::Image { buffer, .. } = &self.0 else {
                return Err("event is not an image".into());
            };
            let Some(destination) = pixels.get_mut(..buffer.len()) else {
                return Err("image buffer is too short".into());
            };
            destination.copy_from_slice(buffer);
            Ok(())
        }

        pub fn desktop_width(&self) -> Result<u16, Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::DesktopUpdate(update) => Ok(update.width().get()),
                _ => Err("event is not a desktop update".into()),
            }
        }

        pub fn desktop_height(&self) -> Result<u16, Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::DesktopUpdate(update) => Ok(update.height().get()),
                _ => Err("event is not a desktop update".into()),
            }
        }

        pub fn desktop_left(&self) -> Result<u16, Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::DesktopUpdate(update) => Ok(update.region().left),
                _ => Err("event is not a desktop update".into()),
            }
        }

        pub fn desktop_top(&self) -> Result<u16, Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::DesktopUpdate(update) => Ok(update.region().top),
                _ => Err("event is not a desktop update".into()),
            }
        }

        pub fn desktop_right(&self) -> Result<u16, Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::DesktopUpdate(update) => Ok(update.region().right),
                _ => Err("event is not a desktop update".into()),
            }
        }

        pub fn desktop_bottom(&self) -> Result<u16, Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::DesktopUpdate(update) => Ok(update.region().bottom),
                _ => Err("event is not a desktop update".into()),
            }
        }

        pub fn copy_desktop_update(&self, pixels: &mut [u32], stride: usize) -> Result<(), Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::DesktopUpdate(update) => {
                    crate::high_level_framebuffer::copy_update(update, pixels, stride).map_err(Into::into)
                }
                _ => Err("event is not a desktop update".into()),
            }
        }

        pub fn detail(&self, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            match &self.0 {
                RdpOutputEvent::ConnectionFailure(error) => {
                    let _ = write!(writeable, "{}", error.report());
                }
                RdpOutputEvent::Terminated(Ok(reason)) => {
                    let _ = write!(writeable, "{reason}");
                }
                RdpOutputEvent::Terminated(Err(error)) => {
                    let _ = write!(writeable, "{}", error.report());
                }
                RdpOutputEvent::ServerRedirected { target } => {
                    let _ = write!(writeable, "{target}");
                }
                _ => return Err("event has no detail".into()),
            }
            writeable.flush();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;
    use std::num::NonZeroU16;
    use std::sync::Arc;
    use std::time::Instant;

    use ironrdp_client::rdp::{DisplayResizeFallbackReason, RdpInputEvent, RdpOutputEvent};

    use super::ffi::{HighLevelDisconnectReason, HighLevelEvent, HighLevelEventType, HighLevelResizeFallbackReason};

    // oracle: mutant lose, misroute, or silently accept failed KDC requests
    #[test]
    fn kdc_forwarding_delivers_response_failure_and_cancellation() {
        use ironrdp_client::external_kdc::{ExternalKdcClient, KdcProtocol};
        use ironrdp_tokio::NetworkClient as _;

        let (mut client, host) = ExternalKdcClient::new(Default::default()).unwrap();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                for _ in 0..3 {
                    let request = sspi::generator::NetworkRequest {
                        protocol: KdcProtocol::Https,
                        url: "https://kdc.invalid/KdcProxy".parse().unwrap(),
                        data: vec![1, 2],
                    };
                    let result = client.send(&request).await;
                    result_tx.send(result.map_err(|_| ())).unwrap();
                }
            });
        });
        let (input, _incoming) = ironrdp_client::rdp::RdpInputSender::channel(1);
        let (_, receiver) = ironrdp_client::output_channel::output_channel(1);
        let mut session = super::ffi::HighLevelSession(super::Session {
            input,
            receiver,
            poll_runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
            certificates: Arc::default(),
            raw_transport: None,
            kdc: Some(host),
            kdc_ids: Default::default(),
            cancel: None,
            thread: None,
        });
        for index in 0..3 {
            let request = session.poll_kdc_request(1000).ok().flatten().expect("KDC request");
            let id = request.id();
            assert!(matches!(request.protocol(), super::ffi::HighLevelKdcProtocol::Https));
            let mut short = [7];
            assert!(request.copy_data(&mut short).is_err());
            assert_eq!(short, [7]);
            let mut data = [0; 3];
            assert!(request.copy_data(&mut data).is_ok());
            assert_eq!(data, [1, 2, 0]);
            assert!(session.kdc_request_pending(id));
            match index {
                0 => assert!(session.respond_kdc(id, &[9, 8]).is_ok()),
                1 => assert!(session.fail_kdc(id, false).is_ok()),
                _ => assert!(session.fail_kdc(id, true).is_ok()),
            }
            let result = result_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            if index == 0 {
                assert_eq!(result.unwrap(), [9, 8]);
            } else {
                assert!(result.is_err());
            }
            assert!(!session.kdc_request_pending(id));
            assert!(session.respond_kdc(id, &[1]).is_err());
        }
        producer.join().unwrap();
    }

    // oracle: mutant lose region geometry or corrupt a managed framebuffer
    #[test]
    fn desktop_update_copies_only_its_region() {
        let update = ironrdp_client::rdp::DesktopUpdate::new(
            vec![1, 2],
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(2).unwrap(),
            ironrdp::pdu::geometry::InclusiveRectangle {
                left: 1,
                top: 1,
                right: 2,
                bottom: 1,
            },
        )
        .unwrap();
        let event = HighLevelEvent(RdpOutputEvent::DesktopUpdate(update));
        assert!(matches!(event.get_event_type(), HighLevelEventType::DesktopUpdate));
        assert!(matches!(event.desktop_width(), Ok(4)));
        assert!(matches!(event.desktop_height(), Ok(2)));
        assert!(matches!(event.desktop_left(), Ok(1)));
        assert!(matches!(event.desktop_top(), Ok(1)));
        assert!(matches!(event.desktop_right(), Ok(2)));
        assert!(matches!(event.desktop_bottom(), Ok(1)));
        let mut pixels = [9; 8];
        assert!(event.copy_desktop_update(&mut pixels, 4).is_ok());
        assert_eq!(pixels, [9, 9, 9, 9, 9, 1, 2, 9]);
    }

    fn wait_for_certificate(broker: &super::CertificateBroker) -> super::CertificateRequest {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(request) = broker.take_request() {
                return request;
            }
            assert!(Instant::now() < deadline, "certificate request was not delivered");
            std::thread::yield_now();
        }
    }

    // oracle: explicit per-handshake approval must not approve a different or later request
    #[test]
    fn certificate_response_is_scoped_to_the_pending_request() {
        let broker = Arc::new(super::CertificateBroker::default());
        let worker = Arc::clone(&broker);
        let thread = std::thread::spawn(move || {
            worker.request(&[1, 2, 3], "host:3389", "invalid certificate", Duration::from_secs(5))
        });
        let request = wait_for_certificate(&broker);
        assert_eq!(request.der, [1, 2, 3]);
        assert_eq!(request.endpoint, "host:3389");
        assert_eq!(request.failure, "invalid certificate");
        assert!(broker.take_request().is_none());
        assert!(!broker.respond(request.id + 1, true));

        let other_broker = Arc::new(super::CertificateBroker::default());
        let worker = Arc::clone(&other_broker);
        let other_thread = std::thread::spawn(move || worker.request(&[5], "other", "invalid", Duration::from_secs(5)));
        let other = wait_for_certificate(&other_broker);
        assert_ne!(request.id, other.id);
        assert!(!other_broker.respond(request.id, true));
        assert!(!broker.respond(other.id, true));
        assert!(other_broker.respond(other.id, false));
        assert!(!other_thread.join().unwrap());

        assert!(broker.respond(request.id, true));
        assert!(!broker.respond(request.id, true));
        assert!(thread.join().unwrap());
        assert!(!broker.respond(request.id, true));

        let worker = Arc::clone(&broker);
        let thread = std::thread::spawn(move || worker.request(&[4], "host:3389", "invalid", Duration::from_secs(5)));
        let next = wait_for_certificate(&broker);
        assert_ne!(request.id, next.id);
        assert!(!broker.respond(request.id, true));
        assert!(broker.respond(next.id, false));
        assert!(!thread.join().unwrap());
    }

    // oracle: a timeout or disposal rejects the unanswered handshake and any late response
    #[test]
    fn certificate_timeout_and_stop_reject_pending_requests() {
        let broker = Arc::new(super::CertificateBroker::default());
        let worker = Arc::clone(&broker);
        let thread = std::thread::spawn(move || worker.request(&[1], "host", "invalid", Duration::from_millis(100)));
        let request = wait_for_certificate(&broker);
        assert!(!thread.join().unwrap());
        assert!(!broker.respond(request.id, true));

        let worker = Arc::clone(&broker);
        let thread = std::thread::spawn(move || worker.request(&[1], "host", "invalid", Duration::from_secs(30)));
        let request = wait_for_certificate(&broker);
        broker.stop();
        assert!(!thread.join().unwrap());
        assert!(!broker.respond(request.id, true));
        assert!(!broker.request(&[1], "host", "invalid", Duration::from_secs(1)));
    }

    // oracle: ffi/INTENT.md §Copying into caller buffers
    #[test]
    fn certificate_copy_rejects_short_buffers_without_writing() {
        let request = super::ffi::HighLevelCertificateRequest(super::CertificateRequest {
            id: 1,
            der: vec![1, 2, 3],
            endpoint: "host".to_owned(),
            failure: "invalid".to_owned(),
        });
        let mut short = [9, 9];
        assert!(request.copy_der(&mut short).is_err());
        assert_eq!(short, [9, 9]);
        let mut bytes = [9, 9, 9, 9];
        assert!(request.copy_der(&mut bytes).is_ok());
        assert_eq!(bytes, [1, 2, 3, 9]);
    }

    // oracle: polling must time out and close must interrupt a verifier blocked on the worker
    #[test]
    fn session_poll_and_close_work_while_verifier_waits() {
        let (input, _incoming) = ironrdp_client::rdp::RdpInputSender::channel(1);
        let (output, receiver) = ironrdp_client::output_channel::output_channel(1);
        let (cancel, _) = tokio::sync::oneshot::channel();
        let broker = Arc::new(super::CertificateBroker::default());
        let worker = Arc::clone(&broker);
        let thread = std::thread::spawn(move || {
            let _output = output;
            assert!(!worker.request(&[1], "host", "invalid", Duration::from_secs(30)));
        });
        let mut session = super::ffi::HighLevelSession(super::Session {
            input,
            receiver,
            poll_runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
            certificates: Arc::clone(&broker),
            raw_transport: None,
            kdc: None,
            kdc_ids: Default::default(),
            cancel: Some(cancel),
            thread: Some(thread),
        });
        let request = wait_for_certificate(&broker);
        let started = Instant::now();
        assert!(matches!(session.poll(10), Ok(None)));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(session.close().is_ok());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(session.respond_certificate(request.id, true).is_err());
    }

    // oracle: intent ffi/INTENT.md §Copying into caller buffers
    #[test]
    fn image_copy_preserves_pixels_and_rejects_short_buffers_without_writing() {
        let event = HighLevelEvent(RdpOutputEvent::Image {
            buffer: vec![0x0011_2233, 0x0044_5566],
            width: NonZeroU16::new(2).unwrap(),
            height: NonZeroU16::new(1).unwrap(),
        });
        let mut short = [7];
        assert!(event.copy_image(&mut short).is_err());
        assert_eq!(short, [7]);
        let mut pixels = [0, 0, 7];
        assert!(event.copy_image(&mut pixels).is_ok());
        assert_eq!(pixels, [0x0011_2233, 0x0044_5566, 7]);
    }

    // oracle: mutant permit copying a non-image event
    #[test]
    fn non_image_cannot_be_copied() {
        let event = HighLevelEvent(RdpOutputEvent::Connected);
        let mut pixels = [7];
        assert!(event.copy_image(&mut pixels).is_err());
        assert_eq!(pixels, [7]);
    }

    // oracle: mutant flatten lifecycle, pointer and resize events into Other
    #[test]
    fn event_variants_keep_their_payloads() {
        let session_id = HighLevelEvent(RdpOutputEvent::RemoteSessionId(42));
        assert!(matches!(
            session_id.get_event_type(),
            HighLevelEventType::RemoteSessionId
        ));
        assert!(matches!(session_id.remote_session_id(), Ok(42)));
        let position = HighLevelEvent(RdpOutputEvent::PointerPosition { x: 7, y: 9 });
        assert!(matches!(position.get_event_type(), HighLevelEventType::PointerPosition));
        assert!(matches!(position.pointer_x(), Ok(7)));
        assert!(matches!(position.pointer_y(), Ok(9)));
        let pointer = Arc::new(ironrdp::graphics::pointer::DecodedPointer::new_invisible());
        let bitmap = HighLevelEvent(RdpOutputEvent::PointerBitmap(Arc::clone(&pointer)));
        assert!(matches!(bitmap.get_event_type(), HighLevelEventType::PointerBitmap));
        assert!(bitmap.pointer_bitmap().is_ok());
        let fallback = HighLevelEvent(RdpOutputEvent::DisplayResizeFallback(
            DisplayResizeFallbackReason::CapabilitiesTimedOut,
        ));
        assert!(matches!(
            fallback.resize_fallback_reason(),
            Ok(HighLevelResizeFallbackReason::CapabilitiesTimedOut)
        ));
        let terminated = HighLevelEvent(RdpOutputEvent::Terminated(Ok(
            ironrdp::session::GracefulDisconnectReason::UserInitiated,
        )));
        assert!(matches!(
            terminated.disconnect_reason(),
            Ok(HighLevelDisconnectReason::User)
        ));
        assert!(terminated.failure_kind().is_err());
    }

    // oracle: mutant queue an invalid resize or change its dimensions
    #[test]
    fn resize_validates_and_enqueues_requested_dimensions() {
        let (input, mut incoming) = ironrdp_client::rdp::RdpInputSender::channel(1);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_, receiver) = ironrdp_client::output_channel::output_channel(1);
        let (cancel, _) = tokio::sync::oneshot::channel();
        let session = super::ffi::HighLevelSession(super::Session {
            input,
            receiver,
            poll_runtime: runtime,
            certificates: Arc::default(),
            raw_transport: None,
            kdc: None,
            kdc_ids: Default::default(),
            cancel: Some(cancel),
            thread: None,
        });
        assert!(session.resize(0, 100, 100).is_err());
        assert!(incoming.try_recv().is_err());
        assert!(session.resize(800, 600, 100).is_ok());
        assert!(matches!(
            incoming.try_recv(),
            Ok(RdpInputEvent::Resize {
                width: 800,
                height: 600,
                scale_factor: 100,
                ..
            })
        ));
    }

    // oracle: mutant accept Windows-only devices on other platforms
    #[cfg(not(windows))]
    #[test]
    fn windows_devices_are_rejected_on_other_platforms() {
        let mut options = super::ffi::HighLevelOptions::new();
        assert!(options.cameras(true).is_err());
        assert!(options.webauthn(true, 0).is_err());
        assert!(options.add_drive("Shared", "C:\\", true).is_err());
    }

    // oracle: mutant accept audio that the native build cannot provide
    #[cfg(not(feature = "high-level-devices"))]
    #[test]
    fn audio_is_rejected_without_device_support() {
        let mut options = super::ffi::HighLevelOptions::new();
        assert!(options.audio(true, false, "", "").is_err());
        assert!(options.audio(false, true, "", "").is_err());
        assert!(options.audio(false, false, "", "").is_ok());
    }
}
