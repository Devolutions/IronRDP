//! Linux CLIPRDR backend with clipboard change events and delayed rendering.
//!
//! Wayland uses the shared [`crate::data_control`] client. X11/XWayland uses
//! XFixes selection notifications and selection ownership. Both advertise
//! remote formats immediately and request data only when an application pastes.
//! Plain text (`CF_UNICODETEXT`) and PNG images (`CF_DIB`/`CF_DIBV5`) travel in
//! both directions; file clipboard transfer and HTML are not supported.

pub mod os;
pub mod worker;
pub mod x11;

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use core::time::Duration;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;

use ironrdp_cliprdr::backend::{ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
use ironrdp_core::impl_as_any;
use tracing::{debug, warn};

use self::worker::{Command, Worker};
use crate::ClipboardSyncPolicy;

const fn policy_to_u8(policy: ClipboardSyncPolicy) -> u8 {
    match policy {
        ClipboardSyncPolicy::Disabled => 0,
        ClipboardSyncPolicy::LocalToRemote => 1,
        ClipboardSyncPolicy::RemoteToLocal => 2,
        ClipboardSyncPolicy::Bidirectional => 3,
    }
}

const fn policy_from_u8(raw: u8) -> ClipboardSyncPolicy {
    match raw {
        0 => ClipboardSyncPolicy::Disabled,
        1 => ClipboardSyncPolicy::LocalToRemote,
        2 => ClipboardSyncPolicy::RemoteToLocal,
        _ => ClipboardSyncPolicy::Bidirectional,
    }
}

/// How long [`LinuxClipboard::new`] waits for the OS clipboard to open. A stale
/// `DISPLAY` or an unresponsive compositor must not stall the session setup.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum LinuxCliprdrError {
    /// No usable clipboard: neither a Wayland data-control clipboard nor an X11
    /// display could be opened.
    Clipboard(String),
    Spawn(std::io::Error),
    /// The clipboard thread stopped before reporting whether it could start.
    WorkerStopped,
    /// The OS clipboard did not open within the startup timeout.
    TimedOut,
}

impl fmt::Display for LinuxCliprdrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Clipboard(error) => write!(f, "cannot open the OS clipboard: {error}"),
            Self::Spawn(error) => write!(f, "cannot start the clipboard thread: {error}"),
            Self::WorkerStopped => f.write_str("the clipboard thread stopped unexpectedly"),
            Self::TimedOut => f.write_str("the OS clipboard did not open in time"),
        }
    }
}

impl core::error::Error for LinuxCliprdrError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Clipboard(_) => None,
            Self::Spawn(error) => Some(error),
            Self::WorkerStopped | Self::TimedOut => None,
        }
    }
}

/// The Linux clipboard bridge. Owns the thread that talks to the OS clipboard;
/// keep it alive for as long as the connection it serves, and build one
/// [`CliprdrBackend`] per channel initialization through
/// [`backend_factory`](Self::backend_factory).
pub struct LinuxClipboard {
    commands: Sender<Command>,
    shared_policy: Arc<AtomicU8>,
    owns_remote: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for LinuxClipboard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinuxClipboard").finish_non_exhaustive()
    }
}

impl LinuxClipboard {
    /// Opens the OS clipboard and starts the clipboard thread.
    ///
    /// `message_proxy` delivers the resulting `CLIPRDR` messages to the RDP
    /// session; it is called from the clipboard thread.
    ///
    /// Gives up with [`LinuxCliprdrError::TimedOut`] if the OS clipboard does not
    /// open within 10 seconds. A thread still blocked in the OS call is left
    /// behind and exits without starting the bridge if the call later returns.
    pub fn new(message_proxy: impl ClipboardMessageProxy + 'static) -> Result<Self, LinuxCliprdrError> {
        let (commands, receiver) = mpsc::channel();
        let (ready_sender, ready) = mpsc::channel();
        let shared_policy = Arc::new(AtomicU8::new(policy_to_u8(ClipboardSyncPolicy::Bidirectional)));
        let owns_remote = Arc::new(AtomicBool::new(false));
        let worker_owns_remote = Arc::clone(&owns_remote);

        let events = commands.clone();
        let thread = std::thread::Builder::new()
            .name("cliprdr-linux".to_owned())
            .spawn(move || {
                let os = match os::NativeClipboard::open(events) {
                    Ok(os) => os,
                    Err(error) => {
                        let _ = ready_sender.send(Err(error));
                        return;
                    }
                };
                if ready_sender.send(Ok(())).is_err() {
                    // `new` timed out and nobody holds the bridge.
                    return;
                }
                Worker::new(os, message_proxy)
                    .with_owns_remote_flag(worker_owns_remote)
                    .run(&receiver);
                debug!("Clipboard thread stopped");
            })
            .map_err(LinuxCliprdrError::Spawn)?;

        match ready.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                commands,
                shared_policy,
                owns_remote,
                thread: Some(thread),
            }),
            Ok(Err(error)) => Err(LinuxCliprdrError::Clipboard(error)),
            Err(RecvTimeoutError::Timeout) => Err(LinuxCliprdrError::TimedOut),
            Err(RecvTimeoutError::Disconnected) => Err(LinuxCliprdrError::WorkerStopped),
        }
    }

    /// Sets the active synchronization direction policy for this clipboard bridge.
    ///
    /// Defaults to [`ClipboardSyncPolicy::Bidirectional`].
    /// Disallowing local-to-remote suppresses local selection announcements and fails subsequent remote reads.
    /// Disallowing remote-to-local ignores subsequent remote copies without touching the OS clipboard; selections already published remain pasteable until replaced.
    pub fn set_sync_policy(&self, policy: ClipboardSyncPolicy) {
        self.shared_policy.store(policy_to_u8(policy), Ordering::Release);
        let _ = self.commands.send(Command::SetSyncPolicy(policy));
    }

    /// Returns the current synchronization direction policy for this clipboard bridge.
    #[must_use]
    pub fn sync_policy(&self) -> ClipboardSyncPolicy {
        policy_from_u8(self.shared_policy.load(Ordering::Acquire))
    }

    /// Returns whether the local OS clipboard currently holds a remote selection owned by this clipboard bridge.
    ///
    /// Ownership is tracked per bridge instance, so multi-session embedders that avoid cross-session forwarding should keep other sessions out of local-to-remote mode while any sibling bridge owns the OS clipboard.
    #[must_use]
    pub fn owns_os_clipboard(&self) -> bool {
        self.owns_remote.load(Ordering::Acquire)
    }

    /// Announces the current local OS clipboard contents to the remote session immediately.
    ///
    /// Does nothing when the current [`ClipboardSyncPolicy`] disallows local-to-remote synchronization or when this bridge currently owns the local OS clipboard.
    pub fn sync_local_clipboard(&self) {
        let _ = self.commands.send(Command::SyncLocal);
    }

    pub fn backend_factory(&self) -> Box<dyn CliprdrBackendFactory + Send> {
        Box::new(LinuxCliprdrBackendFactory {
            commands: self.commands.clone(),
        })
    }
}

impl Drop for LinuxClipboard {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct LinuxCliprdrBackendFactory {
    commands: Sender<Command>,
}

impl CliprdrBackendFactory for LinuxCliprdrBackendFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        let _ = self.commands.send(Command::Reset);
        Box::new(LinuxCliprdrBackend {
            commands: self.commands.clone(),
        })
    }
}

/// Forwards the `CLIPRDR` callbacks to the clipboard thread.
#[derive(Debug)]
pub struct LinuxCliprdrBackend {
    commands: Sender<Command>,
}

impl_as_any!(LinuxCliprdrBackend);

impl LinuxCliprdrBackend {
    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            warn!("The clipboard thread is gone; dropping a CLIPRDR event");
        }
    }
}

impl CliprdrBackend for LinuxCliprdrBackend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        // No file transfer: no STREAM_FILECLIP_ENABLED, no CAN_LOCK_CLIPDATA.
        ClipboardGeneralCapabilityFlags::empty()
    }

    fn on_ready(&mut self) {}

    fn on_request_format_list(&mut self) {
        self.send(Command::AdvertiseLocal);
    }

    fn on_process_negotiated_capabilities(&mut self, capabilities: ClipboardGeneralCapabilityFlags) {
        debug!(?capabilities, "CLIPRDR capabilities negotiated");
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.send(Command::RemoteCopy(available_formats.to_vec()));
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.send(Command::RenderLocal(request.format));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let data = (!response.is_error() && response.data().len() <= worker::MAX_TRANSFER_BYTES)
            .then(|| response.data().to_vec());
        self.send(Command::RemoteData(data));
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        debug!(?request, "File transfer is not supported");
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        debug!(?response, "File transfer is not supported");
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        debug!(?data_id);
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        debug!(?data_id);
    }

    fn now_ms(&self) -> u64 {
        crate::native_now_ms()
    }
}
