use std::sync::Arc;
#[cfg(windows)]
use std::thread::JoinHandle;

#[cfg(windows)]
use ironrdp::cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy};
use ironrdp::cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory};
use ironrdp::cliprdr::pdu::{
    ClipboardFormat, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
#[cfg(windows)]
use ironrdp_client::rdp::RdpInputSender;
#[cfg(windows)]
use tracing::debug;

use super::EventQueues;
use super::ffi::RdpClipboardHandler;
use crate::error::ffi::CallbackError;

#[derive(Debug)]
pub(super) enum ClipboardEvent {
    Ready,
    RequestFormatList,
    FormatListResponse { accepted: bool },
    RemoteCopy(Vec<ClipboardFormat>),
    FormatDataRequest { format_id: u32 },
    FormatDataResponse { is_error: bool, data: Vec<u8> },
}

/// `Send` clipboard backend plugged into `ironrdp_client::rdp::RdpClient`.
///
/// Diplomat .NET traits are strictly `!Send + !Sync`, so every backend callback from the
/// background Tokio thread is queued here and later dispatched synchronously on the .NET
/// thread calling `RdpClientSession::poll_clipboard_events`.
#[derive(Debug)]
pub(super) struct ChannelCliprdrBackend {
    queues: Arc<EventQueues>,
    temporary_directory: String,
}

ironrdp_core::impl_as_any!(ChannelCliprdrBackend);

impl CliprdrBackend for ChannelCliprdrBackend {
    fn temporary_directory(&self) -> &str {
        &self.temporary_directory
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
    }

    fn on_ready(&mut self) {
        self.queues.push_clipboard(ClipboardEvent::Ready);
    }

    fn on_request_format_list(&mut self) {
        self.queues.push_clipboard(ClipboardEvent::RequestFormatList);
    }

    fn on_format_list_response(&mut self, ok: bool) {
        self.queues
            .push_clipboard(ClipboardEvent::FormatListResponse { accepted: ok });
    }

    fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.queues
            .push_clipboard(ClipboardEvent::RemoteCopy(available_formats.to_vec()));
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.queues.push_clipboard(ClipboardEvent::FormatDataRequest {
            format_id: request.format.value(),
        });
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.queues.push_clipboard(ClipboardEvent::FormatDataResponse {
            is_error: response.is_error(),
            data: response.data().to_vec(),
        });
    }

    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}

    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

pub(super) struct ChannelCliprdrBackendFactory {
    queues: Arc<EventQueues>,
}

impl ChannelCliprdrBackendFactory {
    pub(super) fn new(queues: Arc<EventQueues>) -> Self {
        Self { queues }
    }
}

impl CliprdrBackendFactory for ChannelCliprdrBackendFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(ChannelCliprdrBackend {
            queues: Arc::clone(&self.queues),
            temporary_directory: String::new(),
        })
    }
}

pub(super) fn dispatch_clipboard_event(
    event: &ClipboardEvent,
    handler: &impl RdpClipboardHandler,
) -> Result<(), CallbackError> {
    match event {
        ClipboardEvent::Ready => handler.on_ready(),
        ClipboardEvent::RequestFormatList => handler.on_request_format_list(),
        ClipboardEvent::FormatListResponse { accepted } => handler.on_format_list_response(*accepted),
        ClipboardEvent::RemoteCopy(formats) => {
            let count = u32::try_from(formats.len()).unwrap_or(u32::MAX);
            handler.on_remote_copy_start(count)?;
            for format in formats {
                let name = format.name().map_or("", |n| n.value());
                handler.on_remote_format(format.id().value(), name)?;
            }
            handler.on_remote_copy_end()
        }
        ClipboardEvent::FormatDataRequest { format_id } => handler.on_format_data_request(*format_id),
        ClipboardEvent::FormatDataResponse { is_error, data } => handler.on_format_data_response(*is_error, data),
    }
}

#[cfg(windows)]
#[derive(Debug)]
struct InputClipboardMessageProxy(RdpInputSender);

#[cfg(windows)]
impl ClipboardMessageProxy for InputClipboardMessageProxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        if let Err(error) = self.0.send_clipboard(message) {
            debug!(?error, "Dropping clipboard message after RDP client stopped");
        }
    }
}

#[cfg(windows)]
#[derive(Debug)]
struct ShutdownAwareCliprdrBackend {
    inner: Box<dyn CliprdrBackend>,
}

#[cfg(windows)]
ironrdp_core::impl_as_any!(ShutdownAwareCliprdrBackend);

#[cfg(windows)]
impl Drop for ShutdownAwareCliprdrBackend {
    fn drop(&mut self) {
        // Wake any `WM_RENDERFORMAT` wait blocked in `WinClipboard`'s 10s `recv_timeout` so the
        // clipboard pump thread can exit promptly on session close.
        self.inner.on_format_data_response(FormatDataResponse::new_error());
    }
}

#[cfg(windows)]
impl CliprdrBackend for ShutdownAwareCliprdrBackend {
    fn temporary_directory(&self) -> &str {
        self.inner.temporary_directory()
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        self.inner.client_capabilities()
    }

    fn on_ready(&mut self) {
        self.inner.on_ready();
    }

    fn on_request_format_list(&mut self) {
        self.inner.on_request_format_list();
    }

    fn on_format_list_response(&mut self, ok: bool) {
        self.inner.on_format_list_response(ok);
    }

    fn on_process_negotiated_capabilities(&mut self, capabilities: ClipboardGeneralCapabilityFlags) {
        self.inner.on_process_negotiated_capabilities(capabilities);
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.inner.on_remote_copy(available_formats);
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.inner.on_format_data_request(request);
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.inner.on_format_data_response(response);
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.inner.on_file_contents_request(request);
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.inner.on_file_contents_response(response);
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        self.inner.on_lock(data_id);
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        self.inner.on_unlock(data_id);
    }

    fn on_remote_file_list(&mut self, files: &[ironrdp::cliprdr::pdu::FileDescriptor], clip_data_id: Option<u32>) {
        self.inner.on_remote_file_list(files, clip_data_id);
    }

    fn on_outgoing_locks_cleared(&mut self, clip_data_ids: &[LockDataId]) {
        self.inner.on_outgoing_locks_cleared(clip_data_ids);
    }

    fn on_outgoing_locks_expired(&mut self, clip_data_ids: &[LockDataId]) {
        self.inner.on_outgoing_locks_expired(clip_data_ids);
    }
}

#[cfg(windows)]
struct ShutdownAwareCliprdrBackendFactory {
    inner: Box<dyn CliprdrBackendFactory + Send>,
}

#[cfg(windows)]
impl CliprdrBackendFactory for ShutdownAwareCliprdrBackendFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(ShutdownAwareCliprdrBackend {
            inner: self.inner.build_cliprdr_backend(),
        })
    }
}

/// Dedicated STA Win32 message-pump thread owning `WinClipboard`.
///
/// `WinClipboard` requires a pumping Win32 message loop on its owning thread because
/// `WinCliprdrBackend` sends events through a bounded `sync_channel(8)` drained by
/// `WM_CLIPRDR_BACKEND_EVENT` in the hidden window subclass.
#[cfg(windows)]
pub(super) struct WindowsClipboardPump {
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
}

#[cfg(windows)]
impl WindowsClipboardPump {
    pub(super) fn start(
        input_sender: RdpInputSender,
    ) -> Result<(Box<dyn CliprdrBackendFactory + Send>, Self), Box<crate::error::ffi::IronRdpError>> {
        use std::sync::mpsc;

        use ironrdp_cliprdr_native::WinClipboard;
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, TranslateMessage,
        };

        type InitResult = Result<(Box<dyn CliprdrBackendFactory + Send>, u32), Box<crate::error::ffi::IronRdpError>>;

        let (init_tx, init_rx) = mpsc::sync_channel::<InitResult>(1);

        let worker = std::thread::Builder::new()
            .name("ironrdp-dotnet-clipboard".to_owned())
            .spawn(move || {
                // SAFETY: Initializes a single-threaded COM apartment for this dedicated thread.
                let com_initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();

                let clipboard = match WinClipboard::with_file_transfer(InputClipboardMessageProxy(input_sender), true) {
                    Ok(clipboard) => clipboard,
                    Err(error) => {
                        let _ = init_tx.send(Err(error.into()));
                        if com_initialized {
                            // SAFETY: Balances the successful `CoInitializeEx` on this same thread.
                            unsafe { CoUninitialize() };
                        }
                        return;
                    }
                };
                // The hidden clipboard monitor runs on this background pump thread and never
                // receives `WM_ACTIVATEAPP`, so announce local clipboard updates regardless of
                // foreground state (`owns_clipboard()` still suppresses remote echoes).
                clipboard.set_announce_while_active(true);

                // Ensure the thread's Win32 message queue is instantiated before publishing `thread_id`
                // so a prompt `PostThreadMessageW(..., WM_QUIT, ...)` from `Drop` cannot race queue creation.
                let mut msg = MSG::default();
                // SAFETY: `msg` is a valid mutable pointer on the current thread.
                let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };

                // SAFETY: Always safe to call.
                let thread_id = unsafe { GetCurrentThreadId() };
                let factory: Box<dyn CliprdrBackendFactory + Send> = Box::new(ShutdownAwareCliprdrBackendFactory {
                    inner: clipboard.backend_factory(),
                });

                if init_tx.send(Ok((factory, thread_id))).is_ok() {
                    loop {
                        // SAFETY: `msg` is a valid mutable pointer and runs on the window's owning thread.
                        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                        if status.0 <= 0 {
                            break;
                        }
                        // SAFETY: `msg` was populated by `GetMessageW` on this thread.
                        let _ = unsafe { TranslateMessage(&msg) };
                        // SAFETY: `msg` was populated by `GetMessageW` on this thread.
                        unsafe { DispatchMessageW(&msg) };
                    }
                }

                // Drop `WinClipboard` on its owning thread before tearing down COM so `release()`
                // destroys the hidden window, subclass, and OLE state synchronously.
                drop(clipboard);

                if com_initialized {
                    // SAFETY: Balances `CoInitializeEx` on this same thread after `WinClipboard` released OLE.
                    unsafe { CoUninitialize() };
                }
            })
            .map_err(|error| Box::from(crate::error::GenericError(anyhow::Error::new(error))))?;

        match init_rx.recv() {
            Ok(Ok((factory, thread_id))) => Ok((
                factory,
                Self {
                    thread_id,
                    worker: Some(worker),
                },
            )),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(_) => {
                let _ = worker.join();
                Err("Windows clipboard pump thread exited during initialization".into())
            }
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsClipboardPump {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

        // SAFETY: `PostThreadMessageW` is thread-safe; posting `WM_QUIT` terminates the pump loop.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(worker) = self.worker.take() {
            debug!("Joining ironrdp-dotnet-clipboard thread on drop");
            let _ = worker.join();
        }
    }
}
