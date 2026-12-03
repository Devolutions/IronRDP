use std::thread::JoinHandle;

use ironrdp_client::output_channel::OutputEventReceiver;
use ironrdp_client::rdp::RdpInputSender;

#[derive(Default)]
struct Options {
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

struct Session {
    input: RdpInputSender,
    receiver: OutputEventReceiver,
    runtime: tokio::runtime::Handle,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Session {
    fn stop(&mut self) -> std::thread::Result<()> {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(thread) = self.thread.take() {
            thread.join()?;
        }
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
                // UNTESTED: The FFI connection rejects untrusted or mismatched server certificates.
                // Check a real TLS handshake when changing this policy, because credentials depend on peer identity.
                .with_certificate_validation(ironrdp_tls::CertificateValidation::Strict);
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
            let handle = runtime.handle().clone();
            let (output, receiver) = ironrdp_client::output_channel::output_channel(64);
            let client = RdpClient::new(config, output);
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
                runtime: handle,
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
                self.0.runtime.block_on(async {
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
            self.0.input.request_graceful_close();
            Ok(())
        }

        pub fn close(&mut self) -> Result<(), Box<IronRdpError>> {
            self.0
                .stop()
                .map_err(|_| -> Box<IronRdpError> { "session thread panicked".into() })
        }
    }

    impl HighLevelEvent {
        #[diplomat::attr(auto, getter = "event_type")]
        pub fn get_event_type(&self) -> HighLevelEventType {
            match self.0 {
                RdpOutputEvent::Connected => HighLevelEventType::Connected,
                RdpOutputEvent::Image { .. } => HighLevelEventType::Image,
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
    use std::num::NonZeroU16;
    use std::sync::Arc;

    use ironrdp_client::rdp::{DisplayResizeFallbackReason, RdpInputEvent, RdpOutputEvent};

    use super::ffi::{HighLevelDisconnectReason, HighLevelEvent, HighLevelEventType, HighLevelResizeFallbackReason};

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
            runtime: runtime.handle().clone(),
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
