//! The long-lived daemon: owns the [`RdpClient`] engine and one RDP session, and serves IPC
//! requests until shut down.
//!
//! One daemon serves one RDP session (multi-session is out of scope for V1).
//! The agent starts it in the background on demand or explicitly with `daemon start`.
//! On a clean shutdown the Unix socket file is removed (see [`crate::transport`]).

use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::collections::VecDeque;
use std::io::{self, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use ironrdp_cfg::PropertySetExt as _;
use ironrdp_client::config::{ConfigBuilder, MissingField};
use ironrdp_client::output_channel::{OutputEventReceiver, output_channel};
use ironrdp_client::rail::{RailControlEvent, RailInputEvent};
use ironrdp_client::rdp::{
    RailExecuteFailureReason as ClientRailExecuteFailureReason, RdpClient, RdpInputEvent, RdpInputSender,
    RdpOutputEvent,
};
use ironrdp_cliprdr::backend::ClipboardMessage;
use ironrdp_cliprdr::chunked_fetch::{ChunkedFetch, ChunkedFetchProgress};
use ironrdp_cliprdr::pdu::{ClipboardFileAttributes, ClipboardGeneralCapabilityFlags, FileDescriptor};
use ironrdp_input::{Database, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_propertyset::{PropertySet, Value};
use ironrdp_rail::pdu::{
    ActivatePdu, ExecutePdu, RailPdu, Rectangle as RailRectangle, SystemCommand, SystemCommandPdu, WindowMovePdu,
};
use ironrdp_tls::CertificateValidation;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tracing::instrument::WithSubscriber as _;
use tracing::{debug, error, info, trace, warn};

#[cfg(windows)]
use std::collections::BTreeSet;

#[cfg(windows)]
use ironrdp_rdpdr_native::{
    FIRST_NAMED_DRIVE_DEVICE_ID, LogicalDriveWatcher, RedirectedDrive, WindowsRdpdrBackendFactory,
};

use crate::browser::BrowserEndpoint;
use crate::ipc::{
    ClipboardFileEntry, ConnState, KeyFilter, KeyInput, MAX_CLIPBOARD_FILE_BYTES, MAX_CLIPBOARD_FILE_LIST_ENTRIES,
    MAX_KEY_BATCH_EVENTS, MAX_RAIL_RETAINED_EVENTS, MAX_UNICODE_TEXT_CHARS, NowDiagnostics, Payload, PenFrameRequest,
    PropValue, PropertyDump, PropertyEntry, RailEvent, RailEventDump, RailEventKind, RailExecuteFailureReason,
    RailExecuteRequest, RailLaunchInfo, RailStatusInfo, RailWindowAction, RailWindowControlRequest, RailWindowList,
    Request, Response, SessionInfo, StatusInfo, TouchFrameRequest, pen_event_from_request, touch_event_from_request,
};
use crate::known_certificates::{
    ACCEPT_CERTIFICATE_PROPERTY, CertificateRejection, Fingerprint, KnownCertificates, normalize_endpoint,
};
use crate::logbuf::{self, LogBuffer};
use crate::now::NowEndpoint;
use crate::operations::{OperationAttachment, OperationManager};
use crate::transport::{Endpoint, Listener, read_message, write_message};

/// Binds the IPC endpoint and serves requests until a shutdown signal is received.
///
/// `overlay` is an operator-provided [`PropertySet`] layered on top of every `Connect` request
/// (overlay wins), so any setting — credentials in particular — can be preconfigured without the
/// caller ever supplying it.
pub async fn run(endpoint: Endpoint, overlay: PropertySet, options: DaemonOptions) -> anyhow::Result<()> {
    init_daemon_logging(None);
    let daemon = Arc::new(Daemon::with_options(overlay, options)?);
    serve(endpoint, daemon).await
}

/// Runs a detached daemon on a caller-bound listener with operational logging written to `log`.
///
/// Binding before calling lets the launcher acknowledge ownership of `endpoint` through its private bootstrap connection.
pub async fn run_with_log(
    endpoint: Endpoint,
    listener: Listener,
    overlay: PropertySet,
    options: DaemonOptions,
    log: std::fs::File,
) -> anyhow::Result<()> {
    init_daemon_logging(Some(log));
    let daemon = Arc::new(Daemon::with_options(overlay, options)?);
    serve_listener(endpoint, listener, daemon).await
}

/// Maximum size of the detached daemon's operational log.
pub const MAX_DAEMON_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct BoundedLog {
    file: std::fs::File,
    limit: u64,
}

impl io::Write for BoundedLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let length = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if self.file.metadata()?.len().saturating_add(length) > self.limit {
            self.file.set_len(0)?;
        }
        self.file.seek(io::SeekFrom::End(0))?;
        if length > self.limit {
            let kept = usize::try_from(self.limit).unwrap_or(usize::MAX);
            self.file.write_all(&buf[buf.len() - kept..])?;
            Ok(buf.len())
        } else {
            self.file.write(buf)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Serves `daemon` on `endpoint` until its owner requests shutdown.
///
/// The caller owns the daemon so it can share the same session state with another frontend, such
/// as the viewer window.
///
/// # Panics
///
/// Panics if the daemon or session state mutex is poisoned while awaiting a graceful shutdown.
pub async fn serve(endpoint: Endpoint, daemon: Arc<Daemon>) -> anyhow::Result<()> {
    crate::transport::prepare_endpoint(&endpoint).await?;
    let listener = Listener::bind(&endpoint).with_context(|| format!("bind IPC endpoint {endpoint}"))?;
    serve_listener(endpoint, listener, daemon).await
}

async fn serve_listener(endpoint: Endpoint, mut listener: Listener, daemon: Arc<Daemon>) -> anyhow::Result<()> {
    info!(%endpoint, "Daemon listening");
    let mut shutdown = daemon.shutdown_receiver();
    let mut requested_shutdown = false;
    loop {
        tokio::select! {
            result = listener.accept() => {
                let stream = result.context("accept IPC connection")?;
                let daemon = Arc::clone(&daemon);
                tokio::spawn(async move {
                    if let Err(error) = handle_connection(stream, daemon.as_ref()).await {
                        debug!(error = format!("{error:#}"), "IPC connection error");
                    }
                });
            }
            result = shutdown.changed() => {
                result.context("wait for shutdown signal")?;
                info!("Received shutdown request, stopping");
                requested_shutdown = true;
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                info!("Received shutdown signal, stopping");
                break;
            }
        }
    }

    if requested_shutdown {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let finished = {
                    let guard = daemon.state.lock().expect("daemon state poisoned");
                    guard.as_ref().is_none_or(|session| {
                        matches!(
                            session.live.lock().expect("session live state poisoned").state,
                            ConnState::Disconnected | ConnState::Failed
                        )
                    })
                };
                if finished {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    }

    Ok(())
}

async fn handle_connection<S>(mut stream: S, daemon: &Daemon) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request: Request = read_message(&mut stream).await?;
    let stopping = matches!(request, Request::DaemonStop);
    trace!(?request, "Handling IPC request");
    let response = daemon.handle(request).await;
    trace!(ok = response.response().is_ok(), "Replying to IPC request");
    match response {
        DaemonResponse::Single(response) => write_message(&mut stream, &response).await?,
        DaemonResponse::Stream(response, mut attachment) => {
            write_message(&mut stream, &response).await?;
            for event in attachment.replay {
                write_message(&mut stream, &Response::Ok(Payload::NowEvent(event))).await?;
            }
            while let Some(event) = attachment.live.recv().await {
                write_message(&mut stream, &Response::Ok(Payload::NowEvent(event))).await?;
            }
        }
    }
    if stopping {
        let _ = daemon.disconnect();
        daemon.shutdown();
    }
    Ok(())
}

enum DaemonResponse {
    Single(Response),
    Stream(Response, OperationAttachment),
}

impl DaemonResponse {
    fn response(&self) -> &Response {
        match self {
            Self::Single(response) | Self::Stream(response, _) => response,
        }
    }
}

/// The reason a resize could not be queued for the active RDP session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeError {
    /// The requested dimensions are invalid.
    InvalidDimensions,
    /// No RDP session is active.
    NoSession,
    /// The bounded RDP input channel is temporarily full.
    Full,
    /// The active RDP session has stopped accepting input.
    Closed,
}

/// Windows volume definition exposed as one static RDPDR filesystem drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdpdrDriveConfig {
    root_path: PathBuf,
    display_name: String,
}

impl RdpdrDriveConfig {
    /// Creates a filesystem-drive definition.
    pub fn new(root_path: PathBuf, display_name: String) -> anyhow::Result<Self> {
        if root_path.as_os_str().is_empty() {
            anyhow::bail!("rdpdr volume root must not be empty");
        }
        if display_name.is_empty() {
            anyhow::bail!("rdpdr drive name must not be empty");
        }
        if display_name.len() > 7 || !display_name.is_ascii() {
            anyhow::bail!("rdpdr drive name must contain at most seven ASCII characters");
        }
        if !display_name.chars().enumerate().all(|(index, character)| {
            character.is_ascii_alphanumeric()
                || matches!(character, ' ' | '_' | '-' | '.')
                || (character == ':' && index + 1 == display_name.len())
        }) {
            anyhow::bail!("rdpdr drive name contains an invalid DOS device-name character");
        }

        Ok(Self {
            root_path,
            display_name,
        })
    }

    /// Returns the volume root selected for redirection.
    #[must_use]
    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    /// Returns the protocol-visible drive name.
    #[must_use]
    pub fn display_name(&self) -> &str {
        &self.display_name
    }
}

/// Startup-only settings that are deliberately unavailable through session IPC.
#[derive(Clone, Debug)]
pub struct DaemonOptions {
    skip_certificate_check: bool,
    rdpdr_drives: Vec<RdpdrDriveConfig>,
    rdpdr_download_dir: Option<PathBuf>,
    /// Enables Windows WinSCard smartcard redirection when the connect property is unset.
    smartcard: bool,
    /// Composites the remote cursor into decoded frames when `true`, or emits separate pointer
    /// state updates for a frontend overlay when `false`.
    pointer_software_rendering: bool,
    /// Accepts a remote browser's NOW-BROWSER channel, so that its prompts reach this daemon
    /// instead of being drawn in the remote desktop.
    browser_channel: bool,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            skip_certificate_check: false,
            rdpdr_drives: Vec::new(),
            rdpdr_download_dir: None,
            smartcard: false,
            pointer_software_rendering: true,
            browser_channel: true,
        }
    }
}

impl DaemonOptions {
    /// Skips TLS certificate and hostname validation for this daemon.
    #[must_use]
    pub fn with_certificate_check_skipped(mut self, skip: bool) -> Self {
        self.skip_certificate_check = skip;
        self
    }

    fn certificate_validation(&self) -> CertificateValidation {
        if self.skip_certificate_check {
            CertificateValidation::DangerouslyAcceptInvalidCertificate
        } else {
            CertificateValidation::Strict
        }
    }

    /// Configures fixed local volumes for filesystem redirection.
    #[must_use]
    pub fn with_rdpdr_drives(mut self, rdpdr_drives: Vec<RdpdrDriveConfig>) -> Self {
        self.rdpdr_drives = rdpdr_drives;
        self
    }

    /// Exposes one Windows, macOS, or Linux directory as the download-only RDPDR filesystem device `DL`.
    ///
    /// The directory must already exist and its path must be absolute.
    #[must_use]
    pub fn with_rdpdr_download_dir(mut self, directory: Option<PathBuf>) -> Self {
        self.rdpdr_download_dir = directory;
        self
    }

    /// Enables WinSCard smartcard redirection for this daemon (Windows only).
    ///
    /// When `true`, smartcard is used unless a connect/`--prop`/`overlay` value of
    /// `ironrdp_smartcard:i:0` explicitly disables it. Connect-time `ironrdp_smartcard:i:1`
    /// can also enable smartcard without this startup flag.
    #[must_use]
    pub fn with_smartcard(mut self, enabled: bool) -> Self {
        self.smartcard = enabled;
        self
    }

    /// Configures whether sessions accept a remote browser's NOW-BROWSER channel.
    ///
    /// Defaults to `true`. Without it the browser draws its prompts in the remote desktop.
    #[must_use]
    pub fn with_browser_channel(mut self, enabled: bool) -> Self {
        self.browser_channel = enabled;
        self
    }

    /// Configures whether the RDP session composites the remote cursor into decoded frames.
    ///
    /// Defaults to `true` so headless callers see the cursor in screenshots.
    /// Set to `false` when a frontend renders the pointer independently via
    /// [`Daemon::current_cursor`].
    #[must_use]
    pub fn with_pointer_software_rendering(mut self, enabled: bool) -> Self {
        self.pointer_software_rendering = enabled;
        self
    }
}

/// Why a daemon or connection with a download directory refuses other device redirection.
const DOWNLOAD_COMBINATION_ERROR: &str = "rdpdr download directory cannot be combined with other device redirection";

/// The factory of the download-only `DL` device on this platform.
#[cfg(windows)]
type DownloadFactory = ironrdp_rdpdr_native::WindowsDownloadSinkFactory;
/// The factory of the download-only `DL` device on this platform.
#[cfg(any(target_os = "macos", target_os = "linux"))]
type DownloadFactory = ironrdp_rdpdr_native::backend::NixRdpdrBackendFactory;

/// The daemon's mutable state: the (single) current session, plus the shared log buffer.
pub struct Daemon {
    state: Mutex<Option<Session>>,
    /// Serializes synchronous RDP session construction so concurrent IPC `connect` requests cannot
    /// both observe an empty session slot before either one installs its session.
    connect_lock: Mutex<()>,
    logs: Arc<LogBuffer>,
    /// Operator-provided overlay layered on top of every `Connect` (overlay wins). Holds any
    /// preconfigured settings, credentials in particular.
    overlay: PropertySet,
    /// Whether [`Self::overlay`] contributes any secret (password/token) value, i.e. whether the
    /// caller can omit credentials of its own.
    credentials_loaded: bool,
    /// Assigns unique session IDs and RAIL ledger generations within this daemon.
    next_rail_generation: Arc<AtomicU64>,
    /// Assigns RAIL launch IDs across every session so they remain unambiguous with their generation.
    next_rail_launch_id: AtomicU64,
    /// Numbers the sessions, so a caller waiting on one can tell it from a session that replaced it.
    next_session_id: AtomicU64,
    certificate_validation: CertificateValidation,
    /// Default smartcard enablement when `ironrdp_smartcard` is absent from connect properties.
    smartcard_default: bool,
    /// Whether the RDP session composites the remote cursor into decoded frames.
    pointer_software_rendering: bool,
    /// Whether sessions accept a remote browser's NOW-BROWSER channel.
    browser_channel: bool,
    #[cfg(windows)]
    rdpdr_backend_factory: Option<WindowsRdpdrBackendFactory>,
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    download_backend_factory: Option<DownloadFactory>,
    /// Clipboard text, daemon-lifetime so it survives a reconnect. Read and written by
    /// `Request::ClipboardGet` / `Request::ClipboardSet`; read and written by the `CLIPRDR`
    /// backend built fresh for each session (see `crate::clipboard`).
    clipboard: Arc<Mutex<crate::clipboard::ClipboardState>>,
    /// Notifies an optional GUI frontend whenever retained live state changes.
    notification: Option<mpsc::Sender<()>>,
    shutdown: tokio::sync::watch::Sender<()>,
}

/// Per-session state owned by the request handler.
struct Session {
    /// Number of this session, unique within the daemon; see [`StatusInfo::session_id`].
    id: u64,
    input_tx: RdpInputSender,
    input_db: Database,
    destination: String,
    rail_enabled: bool,
    live: Arc<Mutex<Live>>,
    rail_notify: Arc<tokio::sync::Notify>,
    /// Woken after every output event and at session end, for [`Daemon::wait_frame`].
    /// The wait re-checks `live` on each wake-up.
    frame_notify: Arc<tokio::sync::Notify>,
    /// Woken by the `CLIPRDR` backend whenever an in-progress `clipboard_get_file` fetch
    /// advances or finishes; see `crate::clipboard::AgentCliprdrBackend`.
    clipboard_file_notify: Arc<tokio::sync::Notify>,
    now_endpoint: Arc<NowEndpoint>,
    /// The remote browser's prompt channel, unless the daemon declines it.
    browser_endpoint: Option<Arc<BrowserEndpoint>>,
    operations: OperationManager,
    /// Announces drives connected during the session (`DynamicDrives`) until the session ends.
    #[cfg(windows)]
    _drive_watcher: Option<LogicalDriveWatcher>,
}

/// Converts a [`std::time::SystemTime`] to a Windows FILETIME (100-nanosecond intervals since
/// 1601-01-01), for [`FileDescriptor::with_last_write_time`].
///
/// Saturates rather than panics on a time far enough in the future to overflow; a wrong-but-huge
/// last-write-time is a display nit; a panic on a legitimate file is not.
fn system_time_to_filetime(time: std::time::SystemTime) -> u64 {
    /// Seconds between the FILETIME epoch (1601-01-01) and the Unix epoch (1970-01-01).
    const EPOCH_DIFFERENCE_SECS: u64 = 11_644_473_600;
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => {
            let secs = duration.as_secs().saturating_add(EPOCH_DIFFERENCE_SECS);
            secs.saturating_mul(10_000_000)
                .saturating_add(u64::from(duration.subsec_nanos()) / 100)
        }
        // Before the Unix epoch: not expected for a real file; encode as "unknown" via 0 rather
        // than guess.
        Err(_) => 0,
    }
}

/// Converts a Windows FILETIME back to Unix seconds, for display in `Payload::ClipboardFileList`.
///
/// `None` if the value predates the Unix epoch (a remote-controlled field; treat as absent rather
/// than let the subtraction wrap).
fn filetime_to_unix_secs(filetime: u64) -> Option<u64> {
    const EPOCH_DIFFERENCE_SECS: u64 = 11_644_473_600;
    (filetime / 10_000_000).checked_sub(EPOCH_DIFFERENCE_SECS)
}

/// Takes `active_fetch_result` if `clipboard_get_file`'s fetch has finished, materializing the
/// response and clearing the (now-finished) fetch's slot. `None` means the fetch has not yet
/// resolved (or resolved for a different `stream_id` than the caller's own) and the caller should
/// keep waiting. Shared by the wait loop's per-iteration check and its post-timeout recheck in
/// `Daemon::clipboard_get_file`, which must resolve a same-instant race identically rather than
/// risk the two copies drifting apart.
///
/// Guarded by `stream_id` rather than taking whatever `active_fetch_result` holds: an aborted
/// fetch clears `active_fetch` in the same step it sets `active_fetch_result`, so a later,
/// unrelated fetch can start and finish in the same slot before the first call's own waiter gets
/// scheduled. Without this guard that waiter would consume the later fetch's bytes.
fn take_finished_fetch_result(clipboard: &mut crate::clipboard::ClipboardState, stream_id: u32) -> Option<Response> {
    if clipboard.active_fetch_result_stream_id != Some(stream_id) {
        return None;
    }
    let result = clipboard.active_fetch_result.take()?;
    clipboard.active_fetch_result_stream_id = None;
    let fetch = clipboard.active_fetch.take();
    clipboard.active_fetch_lock_id = None;
    Some(match (result, fetch) {
        (ChunkedFetchProgress::Complete, Some(fetch)) => Response::Ok(Payload::ClipboardFile(fetch.into_data())),
        _ => Response::typed_error(crate::ipc::AgentErrorCategory::Internal, "file fetch failed"),
    })
}

fn operation_from_key_input(input: KeyInput) -> Operation {
    match input {
        KeyInput::Scancode { scancode, pressed } => {
            let scancode = Scancode::from_u16(scancode);
            if pressed {
                Operation::KeyPressed(scancode)
            } else {
                Operation::KeyReleased(scancode)
            }
        }
        KeyInput::Unicode { ch, pressed } => {
            if pressed {
                Operation::UnicodeKeyPressed(ch)
            } else {
                Operation::UnicodeKeyReleased(ch)
            }
        }
    }
}

fn enqueue_unicode_text(input_tx: &RdpInputSender, input_db: &mut Database, text: &str) -> Response {
    // Reserve every queue slot before changing keyboard state. A full queue therefore sends no
    // prefix of the requested text.
    let mut permits = Vec::with_capacity(text.chars().count());
    for _ in text.chars() {
        let permit = match input_tx.try_reserve() {
            Ok(permit) => permit,
            Err(_) => {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "session input channel is unavailable",
                );
            }
        };
        permits.push(permit);
    }

    for (permit, ch) in permits.into_iter().zip(text.chars()) {
        let events = input_db.apply([Operation::UnicodeKeyPressed(ch), Operation::UnicodeKeyReleased(ch)]);
        if !events.is_empty() {
            permit.send(RdpInputEvent::FastPath(events));
        }
    }

    Response::ok()
}

/// Per-session state shared with the output-consumer task.
struct Live {
    /// Live property bag, seeded from `Config::properties` and updated on (re)negotiation.
    properties: PropertySet,
    state: ConnState,
    error: Option<String>,
    /// Most recent frame (with the cursor already composited in when software pointer rendering is
    /// enabled).
    /// Replaced on every graphics update; `None` until the first frame arrives.
    frame: Option<Frame>,
    /// Number of frames received in this session, which is also the number of the frame in `frame`.
    ///
    /// INVARIANT: `frame` is `Some` exactly when `0 < frame_number`.
    frame_number: u64,
    /// Number of `Connected` events in this session: the first logon, then each fresh logon after an automatic
    /// reconnect whose cookie the server rejected, which can bring another desktop size.
    logons: u64,
    /// The logon that drew `frame`: a frame kept from before a fresh logon still belongs to the desktop before it.
    frame_logon: u64,
    /// Monotonically incremented each time `cursor` changes in this session.
    cursor_generation: u64,
    /// Most recent remote pointer appearance for frontends that render the cursor independently.
    cursor: PointerState,
    /// Prevents in-flight pointer updates from restoring a cursor after shutdown begins.
    cursor_closed: bool,
    pending_pointer_position: Option<MousePosition>,
    rail_initial_execute: Option<(u16, String)>,
    rail: RailLedger,
    /// RemoteApp windows composed into `frame` when the server presents them as graphics pipeline
    /// surfaces instead of sending a desktop image.
    rail_desktop: crate::rail_desktop::RailDesktop,
    /// Teams call video drawn into `frame`.
    ///
    /// UNTESTED: every new session frame goes through `present`, and `consume_output` hands `TeamsVideo` events and
    /// the events ending a connection to it, bumping `frame_number` when it redraws `frame`. Keep them wired together,
    /// or RPC consumers see video over a stale frame, or a removed element frozen in place.
    #[cfg(feature = "teams")]
    teams_video: crate::teams_video::TeamsFrames,
    /// Set by the certificate callback when strict validation rejects an untrusted certificate, so
    /// the connection failure can tell the caller which fingerprint to trust.
    certificate_rejection: Arc<Mutex<Option<CertificateRejection>>>,
    /// What the server has reported about the session so far.
    session_info: SessionInfo,
    /// What the server has reported since an automatic reconnect began, while that reconnect is in progress.
    ///
    /// The reconnect ends with `AutoReconnected` when the server accepts the cookie and returns to the same session.
    /// It ends with `Connected` when the server rejects the cookie and logs on afresh, and then only these facts hold.
    ///
    /// INVARIANT: While this is `Some`, `record_fact` records every fact into it as well as into `session_info`, so it
    /// holds only what the server reported since the reconnect began.
    since_reconnecting: Option<SessionInfo>,
}

const MAX_PENDING_RAIL_LAUNCHES: usize = 64;

/// Frame and RAIL waits reject a timeout longer than this.
const MAX_WAIT_TIMEOUT_MS: u32 = 60_000;

#[derive(Debug)]
enum RailLaunchQueueError {
    LimitReached,
    DuplicateResponse,
}

/// Session-local RAIL evidence. The daemon records only client-validated outputs; it never reparses
/// static-channel payloads or drawing orders.
struct RailLedger {
    generation: u64,
    next_sequence: u64,
    handshake_complete: bool,
    desktop_synchronized: bool,
    events: VecDeque<RailEvent>,
    pending_launches: VecDeque<PendingRailLaunch>,
}

/// A client Execute request awaiting its server result.
enum PendingRailLaunch {
    /// The Execute request configured before the RDP session becomes active.
    Initial { flags: u16, executable: String },
    /// An Execute request explicitly submitted through the agent IPC API.
    Agent(RailLaunchInfo),
}

impl RailLedger {
    fn new(generation: u64, next_sequence: u64, initial_execute: Option<(u16, String)>) -> Self {
        Self {
            generation,
            next_sequence,
            handshake_complete: false,
            desktop_synchronized: false,
            events: VecDeque::new(),
            pending_launches: initial_execute
                .into_iter()
                .map(|(flags, executable)| PendingRailLaunch::Initial { flags, executable })
                .collect(),
        }
    }

    fn record(&mut self, kind: RailEventKind) {
        let event = RailEvent {
            sequence: self.next_sequence,
            kind,
        };
        self.next_sequence = self.next_sequence.saturating_add(1);
        if self.events.len() == MAX_RAIL_RETAINED_EVENTS {
            let _ = self.events.pop_front();
        }
        self.events.push_back(event);
    }

    fn status(&self) -> RailStatusInfo {
        RailStatusInfo {
            generation: self.generation,
            next_sequence: self.next_sequence,
            handshake_complete: self.handshake_complete,
            desktop_synchronized: self.desktop_synchronized,
            pending_launches: self
                .pending_launches
                .iter()
                .filter_map(|launch| match launch {
                    PendingRailLaunch::Initial { .. } => None,
                    PendingRailLaunch::Agent(launch) => Some(launch.clone()),
                })
                .collect(),
        }
    }

    fn events_after(&self, after_sequence: Option<u64>) -> RailEventDump {
        let after_sequence = after_sequence.unwrap_or(0);
        let mut events = Vec::new();
        if let Some(first) = self.events.front() {
            let lost_through = first.sequence.saturating_sub(1);
            if after_sequence < lost_through {
                events.push(RailEvent {
                    sequence: lost_through,
                    kind: RailEventKind::Gap { lost_through },
                });
            }
        }
        events.extend(
            self.events
                .iter()
                .filter(|event| event.sequence > after_sequence)
                .cloned(),
        );
        RailEventDump {
            generation: self.generation,
            events,
        }
    }

    fn queue_launch(&mut self, launch: RailLaunchInfo) -> Result<(), RailLaunchQueueError> {
        if self.pending_launches.len() >= MAX_PENDING_RAIL_LAUNCHES {
            return Err(RailLaunchQueueError::LimitReached);
        }
        if self.pending_launches.iter().any(|pending| match pending {
            PendingRailLaunch::Initial { flags, executable } => {
                *flags == launch.flags && executable == &launch.executable
            }
            PendingRailLaunch::Agent(pending) => {
                pending.flags == launch.flags && pending.executable == launch.executable
            }
        }) {
            return Err(RailLaunchQueueError::DuplicateResponse);
        }
        self.record(RailEventKind::ExecuteQueued(launch.clone()));
        self.pending_launches.push_back(PendingRailLaunch::Agent(launch));
        Ok(())
    }

    fn take_launch(&mut self, flags: u16, executable: &str) -> Option<u64> {
        let index = self.pending_launches.iter().position(|launch| match launch {
            PendingRailLaunch::Initial {
                flags: initial_flags,
                executable: initial_executable,
            } => *initial_flags == flags && initial_executable == executable,
            PendingRailLaunch::Agent(launch) => launch.flags == flags && launch.executable == executable,
        })?;
        match self.pending_launches.remove(index) {
            Some(PendingRailLaunch::Initial { .. }) | None => None,
            Some(PendingRailLaunch::Agent(launch)) => Some(launch.launch_id),
        }
    }

    fn fail_pending_launches(&mut self) -> bool {
        let pending_launches = core::mem::take(&mut self.pending_launches);
        let mut recorded_failure = false;
        for launch in pending_launches {
            if let PendingRailLaunch::Agent(launch) = launch {
                self.record(RailEventKind::ExecuteFailed {
                    launch_id: Some(launch.launch_id),
                    executable: launch.executable,
                    flags: launch.flags,
                    reason: RailExecuteFailureReason::RailUnavailable,
                });
                recorded_failure = true;
            }
        }
        recorded_failure
    }
}

/// Where a frame comes from: the daemon session and the logon within it.
///
/// Two frames with the same origin belong to one desktop. A new session, or a fresh logon after a rejected automatic
/// reconnect, gives a new origin, whose desktop may have another size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameOrigin {
    /// Number of the session, unique within the daemon; see [`StatusInfo::session_id`].
    pub session_id: u64,
    /// Number of the logon within the session that drew the frame, from 1.
    pub logon: u64,
}

/// A decoded frame retained for screenshots. `pixels` are `0x00RRGGBB` (`to_be_bytes()` yields
/// `[0, R, G, B]`), row-major, `width * height` entries, with the remote cursor blended in when
/// software pointer rendering is enabled.
#[derive(Clone)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u32>,
}

/// A decoded remote pointer bitmap in non-premultiplied RGBA order.
///
/// Decoded from [2.2.9.1.1.4.4] Color Pointer Update (`TS_COLORPOINTERATTRIBUTE`) and
/// [2.2.9.1.2.1.11] Fast-Path Large Pointer Update (`TS_FP_LARGEPOINTERATTRIBUTE`).
///
/// [2.2.9.1.1.4.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/09cb545c-6947-4090-a7bd-9a9ab4c2a225
/// [2.2.9.1.2.1.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/f2bfd2bc-cb5f-416a-8c80-acbf14a6f4fd
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointerBitmap {
    /// Width of the pointer image in pixels.
    pub width: u16,
    /// Height of the pointer image in pixels.
    pub height: u16,
    /// Horizontal offset of the pointer hotspot in pixels.
    pub hotspot_x: u16,
    /// Vertical offset of the pointer hotspot in pixels.
    pub hotspot_y: u16,
    /// Row-major RGBA pixel bytes (`width * height * 4`).
    pub rgba: Vec<u8>,
}

/// The remote pointer appearance retained for frontends that render the cursor independently.
///
/// Mirrors the system default, hidden, and bitmap pointer updates from [MS-RDPBCGR] section
/// 2.2.9.1.1.4 ("Server Pointer Update PDU (TS_POINTER_PDU)") and [2.2.9.1.1.4.4] Color Pointer
/// Update (`TS_COLORPOINTERATTRIBUTE`).
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
/// [2.2.9.1.1.4.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/09cb545c-6947-4090-a7bd-9a9ab4c2a225
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PointerState {
    /// The system default pointer should be shown.
    #[default]
    Default,
    /// The pointer should be hidden.
    Hidden,
    /// A custom remote pointer bitmap should be shown.
    Bitmap(PointerBitmap),
}

impl Live {
    /// Presents `frame`, a new session frame, with the Teams call video drawn over it.
    fn present(&mut self, frame: Frame) {
        #[cfg(feature = "teams")]
        let frame = {
            let windows = self.rail_desktop.teams_video_windows();
            self.teams_video.present(frame, windows.as_deref())
        };
        self.frame = Some(frame);
        self.frame_number = self.frame_number.saturating_add(1);
        self.frame_logon = self.logons;
    }

    fn set_cursor(&mut self, cursor: PointerState) -> bool {
        if self.cursor == cursor {
            return false;
        }
        self.cursor = cursor;
        self.cursor_generation = self.cursor_generation.saturating_add(1);
        true
    }

    fn reset_cursor(&mut self) -> bool {
        self.set_cursor(PointerState::Default)
    }

    fn close_cursor(&mut self) -> bool {
        self.cursor_closed = true;
        self.reset_cursor()
    }
}

struct PreparedConnect {
    config: ironrdp_client::config::Config,
    now_endpoint: Arc<NowEndpoint>,
    browser_endpoint: Option<Arc<BrowserEndpoint>>,
    certificate_rejection: Arc<Mutex<Option<CertificateRejection>>>,
    #[cfg(windows)]
    rdpdr_factory: Option<WindowsRdpdrBackendFactory>,
    #[cfg(windows)]
    drive_selection: Option<ironrdp_rdpdr_native::LogicalDriveSelection>,
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    download_factory: Option<DownloadFactory>,
}

impl Daemon {
    fn new(logs: Arc<LogBuffer>, overlay: PropertySet, options: DaemonOptions) -> anyhow::Result<Self> {
        // Credentials are considered "loaded" when the overlay provides at least one secret value,
        // which is what frees the caller from supplying a password.
        let credentials_loaded = overlay.iter().any(|(key, _)| ironrdp_cfg::is_secret_key(key));
        let (shutdown, _) = tokio::sync::watch::channel(());
        let certificate_validation = options.certificate_validation();
        if certificate_validation == CertificateValidation::DangerouslyAcceptInvalidCertificate {
            warn!("TLS certificate and hostname validation are disabled by explicit daemon configuration");
        }
        let DaemonOptions {
            rdpdr_drives,
            rdpdr_download_dir,
            smartcard,
            pointer_software_rendering,
            browser_channel,
            ..
        } = options;
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        if rdpdr_download_dir.is_some() {
            anyhow::bail!("rdpdr download directories are only available on Windows, macOS, and Linux");
        }
        // Overlay may pre-enable smartcard via `ironrdp_smartcard` without a dedicated CLI flag.
        let smartcard_default = smartcard || overlay.enable_smartcard().unwrap_or(false);
        // Checked before the directory is opened, so a bad combination is reported whatever the directory is.
        anyhow::ensure!(
            rdpdr_download_dir.is_none() || (rdpdr_drives.is_empty() && !smartcard_default),
            DOWNLOAD_COMBINATION_ERROR
        );
        #[cfg(windows)]
        let download_backend_factory = rdpdr_download_dir
            .as_ref()
            .map(|directory| {
                ironrdp_rdpdr_native::WindowsDownloadSinkFactory::new(directory)
                    .context("open rdpdr download directory")
            })
            .transpose()?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let download_backend_factory = rdpdr_download_dir
            .map(|directory| {
                anyhow::ensure!(directory.is_absolute(), "rdpdr download directory must be absolute");
                let path = directory.to_str().context("rdpdr download directory must be UTF-8")?;
                Ok::<_, anyhow::Error>(
                    ironrdp_rdpdr_native::backend::NixRdpdrBackendFactory::new(path.to_owned())
                        .with_download_sink()
                        .context("open rdpdr download directory")?
                        .with_drive(1, "DL".to_owned()),
                )
            })
            .transpose()?;
        #[cfg(windows)]
        let rdpdr_backend_factory = rdpdr_backend_factory(rdpdr_drives, smartcard_default)?;
        #[cfg(not(windows))]
        if !rdpdr_drives.is_empty() {
            anyhow::bail!("rdpdr filesystem redirection is only available on Windows");
        }
        #[cfg(not(windows))]
        if smartcard_default {
            anyhow::bail!("smartcard redirection is only available on Windows");
        }

        Ok(Self {
            state: Mutex::new(None),
            connect_lock: Mutex::new(()),
            logs,
            overlay,
            credentials_loaded,
            next_rail_generation: Arc::new(AtomicU64::new(1)),
            next_rail_launch_id: AtomicU64::new(1),
            next_session_id: AtomicU64::new(1),
            certificate_validation,
            smartcard_default,
            pointer_software_rendering,
            browser_channel,
            #[cfg(windows)]
            rdpdr_backend_factory,
            #[cfg(windows)]
            download_backend_factory,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            download_backend_factory,
            clipboard: Arc::new(Mutex::new(crate::clipboard::ClipboardState::default())),
            notification: None,
            shutdown,
        })
    }

    /// Creates a daemon with no preconfigured connection properties.
    ///
    /// # Panics
    ///
    /// Panics if the default daemon configuration becomes invalid.
    pub fn with_overlay(overlay: PropertySet) -> Self {
        Self::with_options(overlay, DaemonOptions::default()).expect("default daemon configuration is valid")
    }

    /// Creates a daemon with startup-only settings that are not available to IPC callers.
    pub fn with_options(overlay: PropertySet, options: DaemonOptions) -> anyhow::Result<Self> {
        Self::new(LogBuffer::new(), overlay, options)
    }

    /// Creates a daemon with fixed Windows filesystem drives for every connection.
    pub fn with_rdpdr_drives(overlay: PropertySet, rdpdr_drives: Vec<RdpdrDriveConfig>) -> anyhow::Result<Self> {
        Self::with_options(overlay, DaemonOptions::default().with_rdpdr_drives(rdpdr_drives))
    }

    /// Adds a capacity-one notification channel for frontends that render retained live state.
    ///
    /// The caller must provide a channel with capacity one. Notifications are coalesced because a
    /// frontend always reads the latest retained framebuffer.
    #[must_use]
    pub fn with_notification(mut self, notification: mpsc::Sender<()>) -> Self {
        self.notification = Some(notification);
        self
    }

    /// Returns a receiver that is notified when the server should stop.
    pub fn shutdown_receiver(&self) -> tokio::sync::watch::Receiver<()> {
        self.shutdown.subscribe()
    }

    /// Returns the latest cursor-composited framebuffer, if one is available.
    ///
    /// # Panics
    ///
    /// Panics if the daemon or session state mutex is poisoned.
    #[deprecated(note = "use `current_frame_with_origin`, which also tells a new desktop from a new frame")]
    pub fn current_frame(&self) -> Option<Frame> {
        self.current_frame_with_origin().map(|(frame, _)| frame)
    }

    /// Returns the latest framebuffer and where it comes from.
    ///
    /// # Panics
    ///
    /// Panics if the daemon or session state mutex is poisoned.
    pub fn current_frame_with_origin(&self) -> Option<(Frame, FrameOrigin)> {
        let guard = self.state.lock().expect("daemon state poisoned");
        guard.as_ref().and_then(|session| {
            let live = session.live.lock().expect("session live state poisoned");
            let origin = FrameOrigin {
                session_id: session.id,
                logon: live.frame_logon,
            };
            live.frame.clone().map(|frame| (frame, origin))
        })
    }

    /// Returns the latest remote pointer generation and state.
    ///
    /// Returns `(0, PointerState::Default)` when no session is active.
    ///
    /// # Panics
    ///
    /// Panics if the daemon or session state mutex is poisoned.
    #[must_use]
    pub fn current_cursor(&self) -> (u64, PointerState) {
        let guard = self.state.lock().expect("daemon state poisoned");
        guard
            .as_ref()
            .map(|session| {
                let live = session.live.lock().expect("session live state poisoned");
                (live.cursor_generation, live.cursor.clone())
            })
            .unwrap_or_default()
    }

    async fn handle(&self, request: Request) -> DaemonResponse {
        match request {
            Request::Connect {
                properties,
                log_directive,
            } => DaemonResponse::Single(self.connect(properties, log_directive)),
            Request::Disconnect => DaemonResponse::Single(self.disconnect()),
            Request::DisconnectMatching { server } => DaemonResponse::Single(self.disconnect_matching(Some(&server))),
            Request::Logoff => DaemonResponse::Single(self.logoff().await),
            Request::BrowserPrompts => DaemonResponse::Single(self.browser_prompts()),
            Request::BrowserAnswer {
                id,
                decision,
                scope,
                text,
            } => DaemonResponse::Single(self.browser_answer(id, decision, scope, text)),
            Request::DaemonStop => DaemonResponse::Single(Response::ok()),
            Request::Status => DaemonResponse::Single(self.status()),
            Request::SessionInfo => DaemonResponse::Single(self.session_info()),
            Request::QueryProps { filter } => DaemonResponse::Single(self.query_props(filter.as_ref())),
            Request::QueryLogs { substring, last } => {
                DaemonResponse::Single(self.query_logs(substring.as_deref(), last))
            }
            Request::Screenshot => DaemonResponse::Single(self.screenshot()),
            Request::WaitFrame {
                after_frame,
                timeout_ms,
            } => DaemonResponse::Single(self.wait_frame(after_frame, timeout_ms).await),
            Request::ClipboardGet => DaemonResponse::Single(self.clipboard_get()),
            Request::ClipboardSet { text } => DaemonResponse::Single(self.clipboard_set(text)),
            Request::ClipboardGetImage => DaemonResponse::Single(self.clipboard_get_image()),
            Request::ClipboardSetImage { png } => DaemonResponse::Single(self.clipboard_set_image(png)),
            Request::ClipboardGetHtml => DaemonResponse::Single(self.clipboard_get_html()),
            Request::ClipboardSetHtml { html } => DaemonResponse::Single(self.clipboard_set_html(html)),
            Request::ClipboardSetFiles { paths } => DaemonResponse::Single(self.clipboard_set_files(paths)),
            Request::ClipboardListFiles => DaemonResponse::Single(self.clipboard_list_files()),
            Request::ClipboardGetFile { index } => DaemonResponse::Single(self.clipboard_get_file(index).await),
            Request::MouseMove { x, y } => {
                DaemonResponse::Single(self.input(Operation::MouseMove(MousePosition { x, y })))
            }
            Request::MouseButton { button, pressed } => DaemonResponse::Single(self.input(if pressed {
                Operation::MouseButtonPressed(button)
            } else {
                Operation::MouseButtonReleased(button)
            })),
            Request::Wheel { delta, horizontal } => {
                DaemonResponse::Single(self.input(Operation::WheelRotations(WheelRotations {
                    is_vertical: !horizontal,
                    rotation_units: delta,
                })))
            }
            Request::KeyScancode { scancode, pressed } => {
                DaemonResponse::Single(self.input(operation_from_key_input(KeyInput::Scancode { scancode, pressed })))
            }
            Request::KeyUnicode { ch, pressed } => {
                DaemonResponse::Single(self.input(operation_from_key_input(KeyInput::Unicode { ch, pressed })))
            }
            Request::KeyBatch { events } => {
                if events.is_empty() || events.len() > MAX_KEY_BATCH_EVENTS {
                    DaemonResponse::Single(Response::typed_error(
                        crate::ipc::AgentErrorCategory::InvalidRequest,
                        "invalid key batch event count",
                    ))
                } else {
                    DaemonResponse::Single(self.input_operations(events.into_iter().map(operation_from_key_input)))
                }
            }
            Request::UnicodeText { text } => DaemonResponse::Single(self.unicode_text(&text)),
            Request::Resize { width, height } => DaemonResponse::Single(self.resize(width, height)),
            Request::NowCapabilities => DaemonResponse::Single(self.now_capabilities().await),
            Request::NowRun { command, directory } => DaemonResponse::Single(self.now_run(command, directory).await),
            Request::NowExecute(request) => self.now_execute(request).await,
            Request::NowCancel { operation_id } => DaemonResponse::Single(self.now_cancel(operation_id).await),
            Request::NowList => DaemonResponse::Single(self.now_list()),
            Request::NowStatus { operation_id } => DaemonResponse::Single(self.now_status(operation_id)),
            Request::NowAttach {
                operation_id,
                after_sequence,
            } => self.now_attach(operation_id, after_sequence),
            Request::NowStdin {
                operation_id,
                data,
                last,
            } => DaemonResponse::Single(self.now_stdin(operation_id, data, last).await),
            Request::NowDiagnostics => DaemonResponse::Single(self.now_diagnostics()),
            Request::Touch { encode_time, frames } => DaemonResponse::Single(self.touch(encode_time, frames)),
            Request::Pen { encode_time, frames } => DaemonResponse::Single(self.pen(encode_time, frames)),
            Request::DismissHoveringTouchContact { contact_id } => {
                DaemonResponse::Single(self.dismiss_hovering_touch_contact(contact_id))
            }
            Request::RailStatus => DaemonResponse::Single(self.rail_status()),
            Request::RailEvents { after_sequence } => DaemonResponse::Single(self.rail_events(after_sequence)),
            Request::RailWait {
                after_sequence,
                timeout_ms,
            } => DaemonResponse::Single(self.rail_wait(after_sequence, timeout_ms).await),
            Request::RailExecute(request) => DaemonResponse::Single(self.rail_execute(request)),
            Request::RailWindows => DaemonResponse::Single(self.rail_windows()),
            Request::RailWindowControl(request) => DaemonResponse::Single(self.rail_window_control(request)),
        }
    }

    fn prepare_connect(&self, mut properties: PropertySet) -> Result<PreparedConnect, Response> {
        // Layer the operator-provided overlay on top (overlay wins), so any setting — credentials
        // in particular — can be preconfigured without the (possibly untrusted) caller supplying it.
        properties.merge(&self.overlay);

        // Each RDP session receives a distinct DVC endpoint.
        // The negotiator started below connects to it once the remote host opens the channel.
        let now_endpoint = NowEndpoint::new().map(Arc::new).map_err(|error| {
            Response::typed_error(
                crate::ipc::AgentErrorCategory::Internal,
                format!("failed to allocate NOW endpoint: {error}"),
            )
        })?;
        let browser_endpoint = if self.browser_channel {
            Some(BrowserEndpoint::new().map(Arc::new).map_err(|error| {
                Response::typed_error(
                    crate::ipc::AgentErrorCategory::Internal,
                    format!("failed to allocate browser endpoint: {error}"),
                )
            })?)
        } else {
            None
        };
        let certificate_validation = match properties.get::<&str>("ironrdp_certificate_validation") {
            None | Some("strict") => self.certificate_validation,
            Some(value) => {
                return Err(Response::typed_error(
                    crate::ipc::AgentErrorCategory::InvalidRequest,
                    format!("invalid certificate validation policy '{value}'; configure it when starting the daemon"),
                ));
            }
        };

        let builder = ConfigBuilder::from_property_set(&properties).map_err(|error| {
            Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                format!("invalid configuration: {error:#}"),
            )
        })?;

        // Derive the headless client identity. These fields are never representable as `.rdp`
        // properties and are never prompted; the daemon supplies them itself.
        let builder = builder
            .with_client_build(client_build())
            .with_client_dir("C:\\Windows\\System32\\mstscax.dll")
            .with_platform(current_platform())
            .with_client_name(client_name())
            .with_dvc_pipe_proxy(now_endpoint.dvc_proxy_info())
            .with_certificate_validation(certificate_validation)
            // The headless agent observes validated RAIL state but does not implement local
            // move/size, taskbar, cloak, z-order, or display-power behavior.
            .with_rail_client_status_flags(0)
            // Composite the remote cursor into the framebuffer by default so headless screenshots
            // include it, or emit separate pointer events when software rendering is disabled.
            .with_pointer_software_rendering(self.pointer_software_rendering);
        let builder = match &browser_endpoint {
            Some(endpoint) => builder.with_dvc_pipe_proxy(endpoint.dvc_proxy_info()),
            None => builder,
        };
        // Under strict validation, a certificate that fails is still accepted when the user has
        // pinned its exact fingerprint for this endpoint in the known-certificates store.
        // Entra RDS AAD connections forbid caller certificate-validation callbacks (AVD pins
        // `redirectedServerCert` internally during gateway orchestration).
        let certificate_rejection = Arc::new(Mutex::new(None));
        let entra_auth_enabled = properties.get::<bool>("enablerdsaadauth").unwrap_or(false);
        let builder = if certificate_validation == CertificateValidation::Strict
            && (!entra_auth_enabled || properties.get::<&str>(ACCEPT_CERTIFICATE_PROPERTY).is_some())
        {
            let mut store = KnownCertificates::default_path()
                .and_then(|path| KnownCertificates::load(&path))
                .map_err(|error| {
                    Response::typed_error(
                        crate::ipc::AgentErrorCategory::InvalidRequest,
                        format!("invalid known-certificates store: {error:#}"),
                    )
                })?;
            // A caller may accept one pinned certificate for this connection only (like mstsc's
            // "Yes" without "Don't ask me again"). It is no broader than an entry in the store.
            if let Some(entry) = properties.get::<&str>(ACCEPT_CERTIFICATE_PROPERTY) {
                let accepted = KnownCertificates::parse(entry).map_err(|error| {
                    Response::typed_error(
                        crate::ipc::AgentErrorCategory::InvalidRequest,
                        format!("invalid {ACCEPT_CERTIFICATE_PROPERTY} property: {error:#}"),
                    )
                })?;
                for (endpoint, fingerprint) in accepted.entries() {
                    let _ = store.trust(endpoint, fingerprint);
                }
            }
            let rejection = Arc::clone(&certificate_rejection);
            let callback: ironrdp_tls::CertificateValidationCallback = Arc::new(move |der, endpoint, reason| {
                if store.is_trusted(endpoint, der) {
                    info!(%endpoint, "Accepted a server certificate pinned in the known-certificates store");
                    return true;
                }
                let fingerprint = Fingerprint::of_certificate(der);
                warn!(%endpoint, %fingerprint, %reason, "Rejected an untrusted server certificate");
                *rejection.lock().expect("certificate rejection poisoned") = Some(CertificateRejection {
                    endpoint: endpoint.to_owned(),
                    fingerprint,
                    reason: reason.to_owned(),
                });
                false
            });
            builder.with_certificate_validation_callback(callback)
        } else {
            builder
        };
        // Prefer an explicit connect/overlay property; otherwise use the daemon startup default.
        // Always set smartcard explicitly so the client feature default (`true`) cannot announce a
        // smartcard device without a matching WinSCard backend.
        let smartcard = properties.enable_smartcard().unwrap_or(self.smartcard_default);
        // Printer redirection is opt-in: an absent `redirectprinters` leaves it disabled. mstsc writes
        // `redirectprinters:i:1` by default, so an explicit `ironrdp_rdpdr:i:0` takes precedence.
        let redirect_printers =
            properties.redirect_printers().unwrap_or(false) && properties.enable_rdpdr() != Some(false);
        // mstsc only writes `redirectcomports:i:1` when the user selected ports; it redirects all of them.
        let redirect_ports =
            properties.redirect_com_ports().unwrap_or(false) && properties.enable_rdpdr() != Some(false);
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        let download_factory = self
            .download_backend_factory
            .as_ref()
            .filter(|_| properties.enable_rdpdr() != Some(false));
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        if download_factory.is_some()
            && (smartcard
                || redirect_printers
                || redirect_ports
                || properties.drive_redirection().is_some_and(|drives| !drives.is_empty()))
        {
            return Err(Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                DOWNLOAD_COMBINATION_ERROR,
            ));
        }
        #[cfg(windows)]
        let rdpdr_factory = resolve_rdpdr_factory(
            self.rdpdr_backend_factory.as_ref(),
            smartcard,
            redirect_printers,
            redirect_ports,
        )
        .map_err(|error| {
            Response::typed_error(
                crate::ipc::AgentErrorCategory::Internal,
                format!("invalid rdpdr configuration: {error:#}"),
            )
        })?;
        if let Some(value) = properties.drives_to_redirect() {
            for entry in ironrdp_cfg::DriveRedirection::unrecognized_entries(value) {
                warn!(entry, "Ignoring unsupported drivestoredirect entry");
            }
        }
        // Like printers, an explicit `ironrdp_rdpdr:i:0` disables `drivestoredirect`.
        #[cfg(windows)]
        let drive_redirection = properties
            .drive_redirection()
            .filter(|_| properties.enable_rdpdr() != Some(false))
            .unwrap_or_default();
        #[cfg(windows)]
        let (rdpdr_factory, drive_selection) = crate::drives::logical_drive_factory(rdpdr_factory, drive_redirection)
            .map_err(|error| {
            Response::typed_error(
                crate::ipc::AgentErrorCategory::Internal,
                format!("invalid rdpdr configuration: {error:#}"),
            )
        })?;
        #[cfg(not(windows))]
        if properties.drive_redirection().is_some_and(|drives| !drives.is_empty()) {
            warn!("Ignoring drive redirection request; it is only available on Windows");
        }
        #[cfg(windows)]
        let builder = if download_factory.is_some() || rdpdr_factory.is_some() {
            builder.with_rdpdr(true).with_smartcard(smartcard)
        } else {
            builder.with_smartcard(false)
        };
        #[cfg(not(windows))]
        let builder = if smartcard {
            return Err(Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                "smartcard redirection is only available on Windows",
            ));
        } else {
            if redirect_printers {
                // Unlike `ironrdp_smartcard`, stock `.rdp` files commonly carry this property.
                warn!("Ignoring printer redirection request; it is only available on Windows");
            }
            if redirect_ports {
                warn!("Ignoring port redirection request; it is only available on Windows");
            }
            // Client feature defaults smartcard on; never announce without a WinSCard backend.
            builder.with_smartcard(false)
        };
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let builder = if download_factory.is_some() {
            builder.with_rdpdr(true)
        } else {
            builder
        };

        #[cfg(feature = "teams")]
        let builder = match properties.get::<&str>(crate::teams_video::TEAMS_PROPERTY) {
            Some(value) => {
                let (teams, unrecognized) = crate::teams_video::teams_config(value);
                for entry in unrecognized {
                    warn!(entry, "Ignoring an unsupported ironrdp_teams entry");
                }
                builder.with_teams(teams)
            }
            None => builder,
        };
        #[cfg(not(feature = "teams"))]
        if properties.get::<&str>("ironrdp_teams").is_some() {
            warn!("Ignoring ironrdp_teams; this build has no Teams media optimization");
        }

        let missing = builder.missing();
        if !missing.is_empty() {
            return Err(Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                format!(
                    "missing required fields: {}",
                    missing
                        .iter()
                        .map(MissingField::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }

        let config = builder.build().map_err(|error| {
            Response::typed_error(crate::ipc::AgentErrorCategory::InvalidRequest, format!("{error:#}"))
        })?;

        Ok(PreparedConnect {
            config,
            now_endpoint,
            browser_endpoint,
            certificate_rejection,
            #[cfg(windows)]
            rdpdr_factory,
            #[cfg(windows)]
            drive_selection,
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            download_factory: download_factory.cloned(),
        })
    }

    fn connect(&self, properties: PropertySet, log_directive: Option<String>) -> Response {
        let _connect_guard = self.connect_lock.lock().expect("connect state poisoned");
        debug!(?log_directive, "Received connect request");
        // Refuse to clobber a live session: the previous RDP engine runs on its own thread and is
        // not torn down by simply replacing the session slot. Require an explicit `disconnect` first.
        {
            let guard = self.state.lock().expect("daemon state poisoned");
            if let Some(session) = guard.as_ref() {
                let state = session.live.lock().expect("session live state poisoned").state;
                if matches!(
                    state,
                    ConnState::Connecting | ConnState::Connected | ConnState::Disconnecting
                ) {
                    debug!("Refusing connect: a session is already active");
                    return Response::typed_error(
                        crate::ipc::AgentErrorCategory::Conflict,
                        format!(
                            "a session is already active at {}; run `ironrdp-agent session list` or `ironrdp-agent session disconnect`",
                            session.destination
                        ),
                    );
                }
            }
        }

        let PreparedConnect {
            config,
            now_endpoint,
            browser_endpoint,
            certificate_rejection,
            #[cfg(windows)]
            rdpdr_factory,
            #[cfg(windows)]
            drive_selection,
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            download_factory,
        } = match self.prepare_connect(properties) {
            Ok(prepared) => prepared,
            Err(response) => return response,
        };

        // `ConfigBuilder::build` strips every secret property, so the live bag carries no secrets.
        let live_seed = config.properties().clone();
        let destination = config.destination().to_string();
        #[cfg(windows)]
        let printer_cache_server = destination.clone();
        let rail_enabled = live_seed.remote_application_mode().unwrap_or(false);
        let initial_rail_execute = if rail_enabled {
            live_seed
                .remote_application_program()
                .filter(|program| !program.is_empty())
                .or_else(|| live_seed.alternate_shell().filter(|shell| !shell.is_empty()))
                .map(|executable| (0, executable.to_owned()))
        } else {
            None
        };

        let (output_tx, output_rx) = output_channel(16);
        let desktop_size = config.connector().desktop_size;
        // The client desktop's top-left corner, which a monitor left of or above the primary moves.
        #[cfg(feature = "teams")]
        let desktop_origin = config.connector().monitor_layout.as_ref().map_or((0, 0), |layout| {
            let left = layout.monitors.iter().map(|monitor| monitor.left).min().unwrap_or(0);
            let top = layout.monitors.iter().map(|monitor| monitor.top).min().unwrap_or(0);
            (left.min(0), top.min(0))
        });
        let client = RdpClient::new(config, output_tx);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let client = match download_factory {
            Some(factory) => client.with_rdpdr_backend_factory(Box::new(factory)),
            None => client,
        };
        #[cfg(windows)]
        let client = if let Some(factory) = download_factory {
            client.with_rdpdr_backend_factory(Box::new(factory))
        } else {
            match rdpdr_factory {
                Some(factory) => client.with_rdpdr_backend_factory(Box::new(crate::printer_cache::with_store(
                    factory,
                    &printer_cache_server,
                ))),
                None => client,
            }
        };
        let input_tx = client.input_sender();
        #[cfg(windows)]
        let drive_watcher = drive_selection.and_then(|selection| {
            crate::drives::watch_logical_drives(selection, input_tx.clone())
                .inspect_err(|error| warn!(%error, "Drive hotplug is unavailable; redirecting only the drives present at connect"))
                .ok()
        });
        let clipboard_file_notify = Arc::new(tokio::sync::Notify::new());
        // State left over from an abruptly-ended previous session is meaningless against this
        // new one, and the remote file list plus its lock id are actively dangerous to keep: a
        // `clipboard_get_file` call between sessions could otherwise fetch against a
        // `remote_file_lock_id` that names a lock on a `CLIPRDR` channel that no longer exists.
        // `local`/`local_file_paths` are deliberately left alone: an offer made before or between
        // sessions is meant to survive and be advertised on the next connection.
        {
            let mut clipboard = self.clipboard.lock().expect("clipboard state poisoned");
            clipboard.remote = None;
            clipboard.remote_file_lock_id = None;
            clipboard.negotiated_capabilities = ClipboardGeneralCapabilityFlags::empty();
            // Marks the outgoing fetch Failed (keyed by its own stream_id) rather than silently
            // clearing it: a waiter woken just below must actually resolve promptly through
            // `take_finished_fetch_result`, not find nothing and fall through to its own 60s
            // FETCH_TIMEOUT despite being woken here specifically to avoid that.
            clipboard.abort_active_fetch();
        }
        // Wake a `clipboard_get_file` waiter left over from the outgoing session (if any) so it
        // re-checks promptly instead of running out its own FETCH_TIMEOUT: its fetch was just
        // cleared above, and without this it would otherwise only find out at its own deadline
        // (see the stream_id-guarded clear in `clipboard_get_file`'s timeout path, which this
        // pairs with: this is what lets that waiter wake up and leave promptly rather than
        // silently sitting on a slot the next session has already reused).
        if let Some(outgoing_session) = self.state.lock().expect("daemon state poisoned").as_ref() {
            outgoing_session.clipboard_file_notify.notify_waiters();
        }
        let client = client.with_cliprdr_backend_factory(Box::new(crate::clipboard::AgentCliprdrBackendFactory::new(
            Arc::clone(&self.clipboard),
            input_tx.clone(),
            Arc::clone(&clipboard_file_notify),
        )));

        let rail_notify = Arc::new(tokio::sync::Notify::new());
        let frame_notify = Arc::new(tokio::sync::Notify::new());
        let live = Arc::new(Mutex::new(Live {
            properties: live_seed,
            state: ConnState::Connecting,
            error: None,
            frame: None,
            frame_number: 0,
            logons: 0,
            frame_logon: 0,
            cursor_generation: 0,
            cursor: PointerState::Default,
            cursor_closed: false,
            pending_pointer_position: None,
            rail_initial_execute: initial_rail_execute.clone(),
            rail: RailLedger::new(
                self.next_rail_generation.fetch_add(1, Ordering::Relaxed),
                1,
                initial_rail_execute,
            ),
            rail_desktop: crate::rail_desktop::RailDesktop::new(desktop_size.width, desktop_size.height),
            #[cfg(feature = "teams")]
            teams_video: crate::teams_video::TeamsFrames::new(desktop_origin),
            certificate_rejection,
            session_info: SessionInfo::default(),
            since_reconnecting: None,
        }));

        // Capture this session's logs into the ring buffer (queryable via `Request::QueryLogs`)
        // instead of the daemon's terminal, refined by the caller-supplied directive. The dispatch
        // is installed as the session thread's thread-local default below.
        let dispatch = logbuf::session_dispatch(Arc::clone(&self.logs), log_directive.as_deref());
        let negotiator_dispatch = dispatch.clone();

        // The RDP client engine runs on its own thread with a current-thread runtime, mirroring
        // `ironrdp-viewer`. This sidesteps any `Send` requirement on the connection future.
        let spawn_result = std::thread::Builder::new()
            .name("ironrdp-agent-session".to_owned())
            .spawn(move || {
                tracing::dispatcher::with_default(&dispatch, || {
                    match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        Ok(runtime) => runtime.block_on(client.run()),
                        Err(error) => error!(%error, "Failed to build the session runtime"),
                    }
                });
            });
        if let Err(error) = spawn_result {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::Internal,
                format!("failed to spawn session thread: {error}"),
            );
        }

        let session = Session {
            id: self.next_session_id.fetch_add(1, Ordering::Relaxed),
            input_tx,
            input_db: Database::new(),
            destination,
            rail_enabled,
            live,
            rail_notify,
            frame_notify,
            clipboard_file_notify,
            operations: OperationManager::new(Arc::clone(&now_endpoint)),
            now_endpoint,
            browser_endpoint,
            #[cfg(windows)]
            _drive_watcher: drive_watcher,
        };
        let consumer = spawn_output_consumer(
            &session,
            output_rx,
            self.notification.clone(),
            Arc::clone(&self.next_rail_generation),
        );

        // The NOW host abandons a channel whose client stays silent, so negotiation cannot wait
        // for a request.
        // The negotiator runs under the session's dispatch so its logs reach the session's log
        // buffer.
        tokio::spawn(
            negotiate_until_session_ends(
                Arc::clone(&session.now_endpoint),
                session.browser_endpoint.clone(),
                consumer,
            )
            .with_subscriber(negotiator_dispatch),
        );

        info!(destination = %session.destination, "Started RDP session");

        *self.state.lock().expect("daemon state poisoned") = Some(session);

        Response::ok()
    }

    /// Tears down the active RDP session.
    ///
    /// # Panics
    ///
    /// Panics if the connect lock, daemon state, or session state mutex is poisoned.
    pub fn disconnect(&self) -> Response {
        self.disconnect_matching(None)
    }

    fn disconnect_matching(&self, server: Option<&str>) -> Response {
        let expected = match server.map(normalize_endpoint).transpose() {
            Ok(expected) => expected,
            Err(error) => {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::InvalidRequest,
                    format!("invalid server: {error}"),
                );
            }
        };
        let _connect_guard = self.connect_lock.lock().expect("connect state poisoned");
        let mut guard = self.state.lock().expect("daemon state poisoned");
        match guard.as_mut() {
            None => {
                debug!("Disconnect requested but no session is active");
                Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session")
            }
            Some(session) => {
                if let Some(expected) = &expected {
                    let actual = match normalize_endpoint(&session.destination) {
                        Ok(actual) => actual,
                        Err(error) => {
                            return Response::typed_error(
                                crate::ipc::AgentErrorCategory::Internal,
                                format!("invalid active destination: {error}"),
                            );
                        }
                    };
                    if actual != *expected {
                        return Response::typed_error(
                            crate::ipc::AgentErrorCategory::Conflict,
                            format!(
                                "active session is {}, not {expected}; run `ironrdp-agent session list`",
                                session.destination
                            ),
                        );
                    }
                }
                let mut live = session.live.lock().expect("session live state poisoned");
                match live.state {
                    ConnState::Connecting => {
                        info!(destination = %session.destination, "Cancelling RDP connection");
                        session.input_tx.request_close();
                        live.state = ConnState::Disconnecting;
                        if live.close_cursor() {
                            notify(&self.notification);
                        }
                        Response::ok()
                    }
                    ConnState::Connected => {
                        info!(destination = %session.destination, "Disconnecting RDP session");
                        session.input_tx.request_graceful_close();
                        live.state = ConnState::Disconnecting;
                        if live.close_cursor() {
                            notify(&self.notification);
                        }
                        Response::ok()
                    }
                    // Already shutting down or terminated: nothing to do (idempotent).
                    _ => Response::ok(),
                }
            }
        }
    }

    fn status(&self) -> Response {
        let guard = self.state.lock().expect("daemon state poisoned");
        let info = match guard.as_ref() {
            None => StatusInfo {
                state: ConnState::NoSession,
                destination: None,
                width: None,
                height: None,
                message: None,
                credentials_loaded: self.credentials_loaded,
                untrusted_certificate: None,
                frame_number: None,
                session_id: None,
            },
            Some(session) => {
                let live = session.live.lock().expect("session live state poisoned");
                self.session_status(session.id, &session.destination, &live)
            }
        };
        Response::Ok(Payload::Status(info))
    }

    fn session_status(&self, session_id: u64, destination: &str, live: &Live) -> StatusInfo {
        let (width, height, frame_number) = match &live.frame {
            Some(frame) => (Some(frame.width), Some(frame.height), Some(live.frame_number)),
            None => (None, None, None),
        };
        let untrusted_certificate = if live.state == ConnState::Failed {
            live.certificate_rejection
                .lock()
                .expect("certificate rejection poisoned")
                .as_ref()
                .map(|rejection| {
                    Box::new(crate::ipc::UntrustedCertificate {
                        endpoint: rejection.endpoint.clone(),
                        sha256: rejection.fingerprint.to_string(),
                        reason: rejection.reason.clone(),
                    })
                })
        } else {
            None
        };
        StatusInfo {
            state: live.state,
            destination: Some(destination.to_owned()),
            width,
            height,
            message: live.error.clone(),
            credentials_loaded: self.credentials_loaded,
            untrusted_certificate,
            frame_number,
            session_id: Some(session_id),
        }
    }

    /// Replies with the session status once a frame newer than `after_frame` has arrived.
    ///
    /// The reply is an error when the session ends or the timeout elapses first, so neither can pass for the frame.
    ///
    /// INVARIANT: An `Ok` reply carries `frame_number: Some(n)` with `after_frame < n`.
    async fn wait_frame(&self, after_frame: u64, timeout_ms: u32) -> Response {
        if MAX_WAIT_TIMEOUT_MS < timeout_ms {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                format!("frame wait timeout exceeds {MAX_WAIT_TIMEOUT_MS} ms"),
            );
        }
        let (session_id, destination, live, frame_notify) = {
            let guard = self.state.lock().expect("daemon state poisoned");
            let Some(session) = guard.as_ref() else {
                return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
            };
            (
                session.id,
                session.destination.clone(),
                Arc::clone(&session.live),
                Arc::clone(&session.frame_notify),
            )
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            let notified = frame_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            {
                // A frame that arrives with the session's end or the deadline still counts, so it is checked first.
                let live = live.lock().expect("session live state poisoned");
                if after_frame < live.frame_number {
                    return Response::Ok(Payload::Status(self.session_status(session_id, &destination, &live)));
                }
                let failure = if matches!(live.state, ConnState::Disconnected | ConnState::Failed) {
                    Some("session ended")
                } else if deadline <= tokio::time::Instant::now() {
                    Some("frame wait timed out")
                } else {
                    None
                };
                if let Some(failure) = failure {
                    return Response::typed_error(
                        crate::ipc::AgentErrorCategory::Unavailable,
                        format!("{failure} at frame {}", live.frame_number),
                    );
                }
            }

            // The check above decides whether the deadline has passed, so the outcome here isn't needed.
            let _ = tokio::time::timeout_at(deadline, &mut notified).await;
        }
    }

    fn query_props(&self, filter: Option<&KeyFilter>) -> Response {
        let guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_ref() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        let live = session.live.lock().expect("session live state poisoned");

        let mut entries = Vec::new();
        for (key, value) in live.properties.iter() {
            let key = key.as_ref();
            if filter.is_some_and(|filter| !filter.matches(key)) {
                continue;
            }
            let value = match value {
                Value::Int(value) => PropValue::Int(*value),
                Value::Str(value) => PropValue::Str(value.clone()),
            };
            entries.push(PropertyEntry {
                key: key.to_owned(),
                value,
            });
        }

        Response::Ok(Payload::Properties(PropertyDump { entries }))
    }

    fn query_logs(&self, substring: Option<&str>, last: Option<u32>) -> Response {
        let mut lines = self.logs.query(substring);
        if let Some(last) = last {
            let last = usize::try_from(last).unwrap_or(usize::MAX);
            if last < lines.len() {
                lines.drain(0..lines.len() - last);
            }
        }
        Response::Ok(Payload::Logs(lines))
    }

    fn session_info(&self) -> Response {
        let guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_ref() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        let live = session.live.lock().expect("session live state poisoned");
        Response::Ok(Payload::SessionInfo(live.session_info.clone()))
    }

    fn rail_status(&self) -> Response {
        let guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_ref() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        let live = session.live.lock().expect("session live state poisoned");
        Response::Ok(Payload::RailStatus(live.rail.status()))
    }

    fn rail_events(&self, after_sequence: Option<u64>) -> Response {
        let guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_ref() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        let live = session.live.lock().expect("session live state poisoned");
        Response::Ok(Payload::RailEvents(live.rail.events_after(after_sequence)))
    }

    async fn rail_wait(&self, after_sequence: Option<u64>, timeout_ms: u32) -> Response {
        if MAX_WAIT_TIMEOUT_MS < timeout_ms {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                format!("RAIL wait timeout exceeds {MAX_WAIT_TIMEOUT_MS} ms"),
            );
        }
        let (live, rail_notify) = {
            let guard = self.state.lock().expect("daemon state poisoned");
            let Some(session) = guard.as_ref() else {
                return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
            };
            (Arc::clone(&session.live), Arc::clone(&session.rail_notify))
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            let notified = rail_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            let events = {
                let live = live.lock().expect("session live state poisoned");
                live.rail.events_after(after_sequence)
            };
            if !events.events.is_empty() || timeout_ms == 0 {
                return Response::Ok(Payload::RailEvents(events));
            }

            if tokio::time::timeout_at(deadline, &mut notified).await.is_err() {
                let live = live.lock().expect("session live state poisoned");
                return Response::Ok(Payload::RailEvents(live.rail.events_after(after_sequence)));
            }
        }
    }

    fn rail_execute(&self, request: RailExecuteRequest) -> Response {
        let execute = ExecutePdu {
            executable: request.executable,
            working_directory: request.working_directory,
            arguments: request.arguments,
            flags: request.flags,
        };
        if let Err(error) = RailPdu::Execute(execute.clone()).validate() {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                format!("invalid RAIL Execute request: {error}"),
            );
        }

        let guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_ref() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        if !session.rail_enabled {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::Unavailable,
                "RAIL is not enabled for this session",
            );
        }
        let mut live = session.live.lock().expect("session live state poisoned");
        if !matches!(live.state, ConnState::Connecting | ConnState::Connected) {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::Unavailable,
                "RAIL session is not accepting launch requests",
            );
        }
        let permit = match session.input_tx.try_reserve() {
            Ok(permit) => permit,
            Err(_) => {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "session input channel is unavailable",
                );
            }
        };
        let launch = RailLaunchInfo {
            launch_id: self.next_rail_launch_id.fetch_add(1, Ordering::Relaxed),
            executable: execute.executable.clone(),
            flags: execute.flags,
        };
        match live.rail.queue_launch(launch.clone()) {
            Ok(()) => {}
            Err(RailLaunchQueueError::LimitReached) => {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "too many pending RAIL launch requests",
                );
            }
            Err(RailLaunchQueueError::DuplicateResponse) => {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Conflict,
                    "an indistinguishable RAIL launch request is already pending",
                );
            }
        }
        drop(live);
        permit.send(RdpInputEvent::RailExecute(execute));
        session.rail_notify.notify_waiters();
        Response::Ok(Payload::RailLaunch(launch))
    }

    fn rail_windows(&self) -> Response {
        let guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_ref() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        let live = session.live.lock().expect("session live state poisoned");
        Response::Ok(Payload::RailWindows(RailWindowList {
            generation: live.rail.generation,
            windows: live.rail_desktop.window_infos(),
        }))
    }

    fn rail_window_control(&self, request: RailWindowControlRequest) -> Response {
        let RailWindowControlRequest { window_id, action } = request;
        let event = match action {
            RailWindowAction::Activate => RailInputEvent::Activate(ActivatePdu {
                window_id,
                enabled: true,
            }),
            RailWindowAction::Move {
                left,
                top,
                right,
                bottom,
            } => {
                if right <= left || bottom <= top {
                    return Response::typed_error(
                        crate::ipc::AgentErrorCategory::InvalidRequest,
                        "RAIL window rectangle is empty",
                    );
                }
                RailInputEvent::WindowMove(WindowMovePdu {
                    window_id,
                    rectangle: RailRectangle {
                        left,
                        top,
                        right,
                        bottom,
                    },
                })
            }
            RailWindowAction::SystemCommand(raw) => match SystemCommand::try_from(raw) {
                Ok(command) => RailInputEvent::SystemCommand(SystemCommandPdu { window_id, command }),
                Err(_) => {
                    return Response::typed_error(
                        crate::ipc::AgentErrorCategory::InvalidRequest,
                        format!("unsupported RAIL system command 0x{raw:04X}"),
                    );
                }
            },
        };

        let guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_ref() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        if !session.rail_enabled {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::Unavailable,
                "RAIL is not enabled for this session",
            );
        }
        let live = session.live.lock().expect("session live state poisoned");
        if !matches!(live.state, ConnState::Connected) || !live.rail.handshake_complete {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::Unavailable,
                "RAIL session is not ready for window control",
            );
        }
        if !live.rail_desktop.knows_window(window_id) {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                format!("unknown RAIL window 0x{window_id:08X}"),
            );
        }
        drop(live);
        match session.input_tx.try_reserve() {
            Ok(permit) => {
                permit.send(RdpInputEvent::Rail(event));
                Response::ok()
            }
            Err(_) => Response::typed_error(
                crate::ipc::AgentErrorCategory::Unavailable,
                "session input channel is unavailable",
            ),
        }
    }

    fn screenshot(&self) -> Response {
        let guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_ref() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        let live = session.live.lock().expect("session live state poisoned");
        let Some(frame) = live.frame.as_ref() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no frame available yet");
        };
        match encode_png(frame.width, frame.height, &frame.pixels) {
            Ok(png) => {
                debug!(
                    width = frame.width,
                    height = frame.height,
                    bytes = png.len(),
                    "Encoded screenshot"
                );
                Response::Ok(Payload::Screenshot {
                    width: frame.width,
                    height: frame.height,
                    png,
                })
            }
            Err(error) => Response::typed_error(
                crate::ipc::AgentErrorCategory::Internal,
                format!("failed to encode screenshot: {error:#}"),
            ),
        }
    }

    /// Returns the last text received from the remote clipboard, if any.
    ///
    /// `None` when nothing has been received yet, or when the last remote copy was an image, HTML,
    /// or files, not text; the cases are indistinguishable from this call alone. Use
    /// `clipboard_get_image`, `clipboard_get_html`, or `clipboard_list_files` for those cases.
    ///
    /// # Panics
    ///
    /// Panics if the clipboard state mutex is poisoned.
    fn clipboard_get(&self) -> Response {
        let text = match self.clipboard.lock().expect("clipboard state poisoned").remote.clone() {
            Some(crate::clipboard::ClipboardContent::Text(text)) => Some(text),
            Some(
                crate::clipboard::ClipboardContent::Image(_)
                | crate::clipboard::ClipboardContent::Html(_)
                | crate::clipboard::ClipboardContent::Files(_),
            )
            | None => None,
        };
        Response::Ok(Payload::ClipboardText(text))
    }

    /// Sets the local clipboard text and, if a session is connected, advertises it to the remote.
    ///
    /// Replaces any image previously set with `clipboard_set_image`: local content is a single
    /// logical item, not a per-format set.
    ///
    /// # Panics
    ///
    /// Panics if the clipboard state mutex is poisoned.
    fn clipboard_set(&self, text: String) -> Response {
        self.set_local_and_advertise(crate::clipboard::ClipboardContent::Text(text));
        Response::ok()
    }

    /// Returns the last image received from the remote clipboard as PNG bytes, if any.
    ///
    /// `None` when nothing has been received yet, or when the last remote copy was text, HTML, or
    /// files, not an image. Use `clipboard_get`, `clipboard_get_html`, or `clipboard_list_files`
    /// for those cases.
    ///
    /// # Panics
    ///
    /// Panics if the clipboard state mutex is poisoned.
    fn clipboard_get_image(&self) -> Response {
        let png = match self.clipboard.lock().expect("clipboard state poisoned").remote.clone() {
            Some(crate::clipboard::ClipboardContent::Image(png)) => Some(png),
            Some(
                crate::clipboard::ClipboardContent::Text(_)
                | crate::clipboard::ClipboardContent::Html(_)
                | crate::clipboard::ClipboardContent::Files(_),
            )
            | None => None,
        };
        Response::Ok(Payload::ClipboardImage(png))
    }

    /// Sets the local clipboard image (PNG bytes) and, if a session is connected, advertises it
    /// to the remote as `CF_DIB`/`CF_DIBV5`.
    ///
    /// Rejects `png` up front if it is not decodable, so a bad set fails immediately rather than
    /// only once the remote actually asks for it. Replaces any text previously set with
    /// `clipboard_set`: local content is a single logical item, not a per-format set.
    ///
    /// # Panics
    ///
    /// Panics if the clipboard state mutex is poisoned.
    fn clipboard_set_image(&self, png: Vec<u8>) -> Response {
        if let Err(error) = ironrdp_cliprdr_format::bitmap::png_to_cf_dib(&png) {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                format!("not a decodable PNG: {error}"),
            );
        }
        self.set_local_and_advertise(crate::clipboard::ClipboardContent::Image(png));
        Response::ok()
    }

    /// Returns the last HTML fragment received from the remote clipboard, if any.
    ///
    /// `None` when nothing has been received yet, or when the last remote copy was text, an image,
    /// or files, not HTML.
    ///
    /// # Panics
    ///
    /// Panics if the clipboard state mutex is poisoned.
    fn clipboard_get_html(&self) -> Response {
        let html = match self.clipboard.lock().expect("clipboard state poisoned").remote.clone() {
            Some(crate::clipboard::ClipboardContent::Html(html)) => Some(html),
            Some(
                crate::clipboard::ClipboardContent::Text(_)
                | crate::clipboard::ClipboardContent::Image(_)
                | crate::clipboard::ClipboardContent::Files(_),
            )
            | None => None,
        };
        Response::Ok(Payload::ClipboardHtml(html))
    }

    /// Sets the local clipboard HTML fragment and, if a session is connected, advertises it to
    /// the remote as the registered `HTML Format`.
    ///
    /// Replaces any text or image previously set with `clipboard_set`/`clipboard_set_image`:
    /// local content is a single logical item, not a per-format set.
    ///
    /// # Panics
    ///
    /// Panics if the clipboard state mutex is poisoned.
    fn clipboard_set_html(&self, html: String) -> Response {
        self.set_local_and_advertise(crate::clipboard::ClipboardContent::Html(html));
        Response::ok()
    }

    /// Sets `local` to `content` and, if a session is connected, advertises it to the remote, as
    /// one atomic step under the clipboard mutex.
    ///
    /// Held across both the write and the advertise call so concurrent `clipboard_set*` calls from
    /// different IPC connections cannot interleave their state write and their advertisement: Each
    /// caller's write and send happen together, so the last one to acquire the lock is consistently
    /// both the final `local` value and the last thing advertised.
    ///
    /// Only a connected session can advertise the change immediately; an unconnected daemon still
    /// remembers it and advertises it once `CLIPRDR` initializes on the next connect (see
    /// `AgentCliprdrBackend::on_request_format_list`).
    ///
    /// # Panics
    ///
    /// Panics if the clipboard state mutex is poisoned.
    fn set_local_and_advertise(&self, content: crate::clipboard::ClipboardContent) {
        let mut clipboard = self.clipboard.lock().expect("clipboard state poisoned");
        clipboard.local = Some(content.clone());
        if let Some(session) = self.state.lock().expect("daemon state poisoned").as_ref() {
            let _ = session.input_tx.send_clipboard(ClipboardMessage::SendInitiateCopy(
                crate::clipboard::advertised_formats(&content),
            ));
        }
    }

    /// Offers local files to the remote via the `CLIPRDR` file-list mechanism, replacing any
    /// other local clipboard content.
    ///
    /// Each path must name a single regular file: a directory is rejected outright rather than
    /// silently skipped or partially handled, since this daemon does not (yet) support recursive
    /// folder copy. Unlike `clipboard_set`/`clipboard_set_image`, a connected session that has not
    /// negotiated file transfer support fails the whole call instead of storing the offer anyway:
    /// `Cliprdr::initiate_file_copy` itself hard-errors without `STREAM_FILECLIP_ENABLED`, and
    /// that error is session-fatal by the time it reaches `ironrdp-client`'s dispatcher, so this
    /// must be caught here rather than risk sending the message at all.
    ///
    /// # Panics
    ///
    /// Panics if the clipboard or daemon state mutex is poisoned.
    fn clipboard_set_files(&self, paths: Vec<String>) -> Response {
        if paths.is_empty() {
            return Response::typed_error(crate::ipc::AgentErrorCategory::InvalidRequest, "no files given");
        }
        if paths.len() > MAX_CLIPBOARD_FILE_LIST_ENTRIES {
            return Response::typed_error(crate::ipc::AgentErrorCategory::InvalidRequest, "too many files");
        }

        let mut descriptors = Vec::with_capacity(paths.len());
        let mut local_paths = Vec::with_capacity(paths.len());
        for path in paths {
            let path = PathBuf::from(path);
            let metadata = match std::fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    return Response::typed_error(
                        crate::ipc::AgentErrorCategory::InvalidRequest,
                        format!("{}: {error}", path.display()),
                    );
                }
            };
            if !metadata.is_file() {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::InvalidRequest,
                    format!(
                        "{}: not a regular file (directories are not supported, name individual files)",
                        path.display()
                    ),
                );
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::InvalidRequest,
                    format!("{}: not a valid file name", path.display()),
                );
            };
            let mut descriptor = FileDescriptor::new(name)
                .with_attributes(ClipboardFileAttributes::NORMAL)
                .with_file_size(metadata.len());
            if let Ok(modified) = metadata.modified() {
                descriptor = descriptor.with_last_write_time(system_time_to_filetime(modified));
            }
            descriptors.push(descriptor);
            local_paths.push(path);
        }

        let mut clipboard = self.clipboard.lock().expect("clipboard state poisoned");
        if let Some(session) = self.state.lock().expect("daemon state poisoned").as_ref() {
            if !clipboard
                .negotiated_capabilities
                .contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED)
            {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "the connected session's server does not support file transfer",
                );
            }
            clipboard.local = Some(crate::clipboard::ClipboardContent::Files(descriptors.clone()));
            clipboard.local_file_paths = local_paths;
            let _ = session
                .input_tx
                .send_clipboard(ClipboardMessage::SendInitiateFileCopy(descriptors));
        } else {
            clipboard.local = Some(crate::clipboard::ClipboardContent::Files(descriptors));
            clipboard.local_file_paths = local_paths;
        }
        Response::ok()
    }

    /// Lists the remote's currently offered files, if any. Metadata only: nothing is fetched.
    ///
    /// # Panics
    ///
    /// Panics if the clipboard state mutex is poisoned.
    fn clipboard_list_files(&self) -> Response {
        let clipboard = self.clipboard.lock().expect("clipboard state poisoned");
        let files = match clipboard.remote.as_ref() {
            Some(crate::clipboard::ClipboardContent::Files(files)) => Some(
                files
                    .iter()
                    .map(|descriptor| ClipboardFileEntry {
                        name: descriptor.name.clone(),
                        relative_path: descriptor.relative_path.clone(),
                        is_directory: descriptor
                            .attributes
                            .is_some_and(|attributes| attributes.contains(ClipboardFileAttributes::DIRECTORY)),
                        size: descriptor.file_size,
                        last_write_time: descriptor.last_write_time.and_then(filetime_to_unix_secs),
                    })
                    .collect(),
            ),
            _ => None,
        };
        Response::Ok(Payload::ClipboardFileList(files))
    }

    /// Fetches one file's full contents from the remote by its position in the last file list
    /// `clipboard_list_files` returned, bounded at `MAX_CLIPBOARD_FILE_BYTES`.
    ///
    /// Drives `ChunkedFetch` to completion, issuing successive `FileContentsRequest`s and waiting
    /// on `Session::clipboard_file_notify` for `AgentCliprdrBackend::on_file_contents_response` to
    /// advance it, the same wait-and-recheck shape `rail_wait` uses for RAIL evidence.
    ///
    /// # Panics
    ///
    /// Panics if the clipboard or daemon state mutex is poisoned.
    async fn clipboard_get_file(&self, index: i32) -> Response {
        // Idle timeout, not a total-transfer budget: recomputed on every loop iteration below so
        // it resets on each chunk's progress, matching `Cliprdr`'s own per-request
        // `transfer_timeout`. A fixed total-transfer deadline would time out a large file over a
        // slow-but-healthy link even though each individual chunk arrives well within its own
        // allowance.
        const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

        // `clipboard_set_files` and `set_local_and_advertise` lock `clipboard` before `state`;
        // taking the two in the opposite order here would deadlock against either racing on
        // another IPC connection. Clone what this function needs from the session while `state`
        // is held, then release it before `clipboard` is ever locked.
        let (input_tx, clipboard_file_notify) = {
            let guard = self.state.lock().expect("daemon state poisoned");
            let Some(session) = guard.as_ref() else {
                return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
            };
            (session.input_tx.clone(), Arc::clone(&session.clipboard_file_notify))
        };

        let (notify, stream_id) = {
            let mut clipboard = self.clipboard.lock().expect("clipboard state poisoned");
            if !clipboard
                .negotiated_capabilities
                .contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED)
            {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "the connected session's server does not support file transfer",
                );
            }
            if clipboard.active_fetch.is_some() {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Conflict,
                    "another clipboard file fetch is already in progress",
                );
            }
            let Some(crate::clipboard::ClipboardContent::Files(files)) = clipboard.remote.as_ref() else {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "the remote clipboard has no files",
                );
            };
            let Ok(list_index) = usize::try_from(index) else {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::InvalidRequest,
                    "index must not be negative",
                );
            };
            let Some(descriptor) = files.get(list_index) else {
                return Response::typed_error(crate::ipc::AgentErrorCategory::InvalidRequest, "index out of range");
            };
            if descriptor
                .attributes
                .is_some_and(|attributes| attributes.contains(ClipboardFileAttributes::DIRECTORY))
            {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::InvalidRequest,
                    "index names a directory, not a file",
                );
            }

            // A declared zero-size file is legitimately already complete: ChunkedFetch::new
            // starts it in the Complete state with an empty buffer, so its next_request() is
            // None immediately, indistinguishable from the oversized-Failed case below by that
            // signal alone. Short-circuit here instead of letting it fall into the "exceeds the
            // transport limit" branch, which would misreport an empty file as too large.
            let file_size = descriptor.file_size;
            if file_size == Some(0) {
                return Response::Ok(Payload::ClipboardFile(Vec::new()));
            }

            let clip_data_id = clipboard.remote_file_lock_id;
            let max_total_size = u64::try_from(MAX_CLIPBOARD_FILE_BYTES).unwrap_or(u64::MAX);
            let stream_id = clipboard.next_file_stream_id();
            let mut fetch = match file_size {
                Some(size) => ChunkedFetch::new(
                    stream_id,
                    index,
                    size,
                    crate::clipboard::FILE_FETCH_CHUNK_SIZE,
                    clip_data_id,
                    max_total_size,
                ),
                None => ChunkedFetch::new_with_size_query(
                    stream_id,
                    index,
                    crate::clipboard::FILE_FETCH_CHUNK_SIZE,
                    clip_data_id,
                    max_total_size,
                ),
            };
            // Past the zero-size short-circuit above, a None here can only be the oversized-Failed
            // case (a same-call SIZE query completing synchronously is not a real path: `Fetching`
            // and `AwaitingSize` both always have a request to issue next).
            let Some(first_request) = fetch.next_request() else {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::InvalidRequest,
                    "file exceeds the clipboard RPC transport limit",
                );
            };

            clipboard.active_fetch = Some(fetch);
            clipboard.active_fetch_lock_id = clip_data_id;
            clipboard.active_fetch_result = None;
            clipboard.active_fetch_result_stream_id = None;
            let _ = input_tx.send_clipboard(ClipboardMessage::SendFileContentsRequest(first_request));
            (clipboard_file_notify, stream_id)
        };

        loop {
            // Recomputed each iteration: an idle timeout since the last progress notification,
            // not a fixed budget for the whole (possibly multi-chunk) transfer.
            let deadline = tokio::time::Instant::now() + FETCH_TIMEOUT;
            let notified = notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();

            {
                let mut clipboard = self.clipboard.lock().expect("clipboard state poisoned");
                if let Some(response) = take_finished_fetch_result(&mut clipboard, stream_id) {
                    return response;
                }
            }

            if tokio::time::timeout_at(deadline, &mut notified).await.is_err() {
                // The wait itself timed out, but the result could have landed in the same
                // instant the deadline elapsed (`on_file_contents_response` and this timeout race
                // on the same clock); re-check once more under the lock before concluding the
                // fetch is genuinely stuck, the same way `rail_wait` re-checks live state after
                // its own timeout rather than assuming nothing arrived.
                let mut clipboard = self.clipboard.lock().expect("clipboard state poisoned");
                if let Some(response) = take_finished_fetch_result(&mut clipboard, stream_id) {
                    return response;
                }
                // Only clear the shared fetch slot if it is still this call's own fetch: a
                // session transition (`connect`) may have already cleared it, or a later call
                // may have started a new fetch in the interim after finding the slot empty, and
                // this stale timeout must not clobber that unrelated, still-in-progress fetch.
                if clipboard
                    .active_fetch
                    .as_ref()
                    .is_some_and(|fetch| fetch.stream_id() == stream_id)
                {
                    clipboard.active_fetch = None;
                    clipboard.active_fetch_lock_id = None;
                }
                return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "file fetch timed out");
            }
        }
    }

    /// Requests that the active RDP session resize.
    pub fn resize(&self, width: u16, height: u16) -> Response {
        // No window/DPI concept in a headless agent: request the plain pixel size unscaled.
        match self.try_resize(width, height, 100) {
            Ok(()) => Response::ok(),
            Err(ResizeError::InvalidDimensions) => Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                "width and height must be non-zero",
            ),
            Err(ResizeError::NoSession) => {
                Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session")
            }
            Err(ResizeError::Closed) => Response::typed_error(
                crate::ipc::AgentErrorCategory::Unavailable,
                "session input channel is unavailable",
            ),
            Err(ResizeError::Full) => Response::typed_error(
                crate::ipc::AgentErrorCategory::Unavailable,
                "session input channel is full",
            ),
        }
    }

    /// Attempts to enqueue a resize without flattening temporary input-channel backpressure.
    ///
    /// `scale_factor` is the desktop scale factor in percent: 100 for a headless agent, or the
    /// DPI scale of the window presenting the session.
    ///
    /// # Panics
    ///
    /// Panics if the daemon state mutex is poisoned.
    pub fn try_resize(&self, width: u16, height: u16, scale_factor: u32) -> Result<(), ResizeError> {
        if width == 0 || height == 0 {
            return Err(ResizeError::InvalidDimensions);
        }
        let guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_ref() else {
            return Err(ResizeError::NoSession);
        };
        match session.input_tx.try_send(RdpInputEvent::Resize {
            width,
            height,
            scale_factor,
            physical_size: None,
        }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err(ResizeError::Full),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(ResizeError::Closed),
        }
    }

    /// Sends an input operation to the active RDP session.
    ///
    /// # Panics
    ///
    /// Panics if the daemon state mutex is poisoned.
    pub fn input(&self, operation: Operation) -> Response {
        self.input_operations([operation])
    }

    /// Sends one MS-RDPEI touch event to the active RDP session.
    ///
    /// # Panics
    ///
    /// Panics if the daemon state mutex is poisoned.
    fn touch(&self, encode_time: u32, frames: Vec<TouchFrameRequest>) -> Response {
        let event = match touch_event_from_request(encode_time, frames) {
            Ok(event) => event,
            Err(response) => return response,
        };

        let mut guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_mut() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        let permit = match session.input_tx.try_reserve() {
            Ok(permit) => permit,
            Err(_) => {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "session input channel is unavailable",
                );
            }
        };
        permit.send(RdpInputEvent::Touch(event));
        Response::ok()
    }

    /// Sends one MS-RDPEI pen event to the active RDP session.
    ///
    /// # Panics
    ///
    /// Panics if the daemon state mutex is poisoned.
    fn pen(&self, encode_time: u32, frames: Vec<PenFrameRequest>) -> Response {
        let event = match pen_event_from_request(encode_time, frames) {
            Ok(event) => event,
            Err(response) => return response,
        };

        let mut guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_mut() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        let permit = match session.input_tx.try_reserve() {
            Ok(permit) => permit,
            Err(_) => {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "session input channel is unavailable",
                );
            }
        };
        permit.send(RdpInputEvent::Pen(event));
        Response::ok()
    }

    /// Dismisses a hovering MS-RDPEI touch contact on the active RDP session.
    ///
    /// # Panics
    ///
    /// Panics if the daemon state mutex is poisoned.
    fn dismiss_hovering_touch_contact(&self, contact_id: u8) -> Response {
        let mut guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_mut() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        let permit = match session.input_tx.try_reserve() {
            Ok(permit) => permit,
            Err(_) => {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "session input channel is unavailable",
                );
            }
        };
        permit.send(RdpInputEvent::DismissHoveringTouchContact { contact_id });
        Response::ok()
    }

    fn unicode_text(&self, text: &str) -> Response {
        let char_count = text.chars().count();
        if char_count > MAX_UNICODE_TEXT_CHARS {
            return Response::typed_error(
                crate::ipc::AgentErrorCategory::InvalidRequest,
                format!("text exceeds the {MAX_UNICODE_TEXT_CHARS}-character limit"),
            );
        }

        let mut guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_mut() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };

        enqueue_unicode_text(&session.input_tx, &mut session.input_db, text)
    }

    /// Sends input operations to the active RDP session in one FastPath message.
    ///
    /// # Panics
    ///
    /// Panics if the daemon state mutex is poisoned.
    pub fn input_operations(&self, operations: impl IntoIterator<Item = Operation>) -> Response {
        let mut guard = self.state.lock().expect("daemon state poisoned");
        let Some(session) = guard.as_mut() else {
            return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active session");
        };
        let permit = match session.input_tx.try_reserve() {
            Ok(permit) => permit,
            Err(_) => {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "session input channel is unavailable",
                );
            }
        };
        if let Some(position) = session
            .live
            .lock()
            .expect("session live state poisoned")
            .pending_pointer_position
            .take()
        {
            // Update click coordinates without echoing the server's movement.
            let _ = session.input_db.apply([Operation::MouseMove(position)]);
        }
        let events = session.input_db.apply(operations);
        if events.is_empty() {
            return Response::ok();
        }
        permit.send(RdpInputEvent::FastPath(events));
        Response::ok()
    }

    /// Stops an in-process RPC server that shares this daemon.
    pub fn shutdown(&self) {
        let _ = self.shutdown.send(());
    }

    fn operations(&self) -> Result<OperationManager, Response> {
        self.state
            .lock()
            .expect("daemon state poisoned")
            .as_ref()
            .map(|session| session.operations.clone())
            .ok_or_else(|| Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active RDP session"))
    }

    async fn now_capabilities(&self) -> Response {
        let operations = match self.operations() {
            Ok(operations) => operations,
            Err(response) => return response,
        };
        match operations.capabilities().await {
            Ok(capabilities) => Response::Ok(Payload::NowCapabilities(capabilities)),
            Err(error) => Response::Err(error),
        }
    }

    async fn logoff(&self) -> Response {
        let operations = match self.operations() {
            Ok(operations) => operations,
            Err(response) => return response,
        };
        match operations.session_logoff().await {
            Ok(()) => {
                info!("Requested a logoff through the NOW agent");
                Response::ok()
            }
            Err(error) => Response::Err(error),
        }
    }

    async fn now_run(&self, command: String, directory: Option<String>) -> Response {
        let operations = match self.operations() {
            Ok(operations) => operations,
            Err(response) => return response,
        };
        match operations.run(command, directory).await {
            Ok(()) => Response::ok(),
            Err(error) => Response::Err(error),
        }
    }

    async fn now_execute(&self, request: crate::ipc::NowExecutionRequest) -> DaemonResponse {
        let operations = match self.operations() {
            Ok(operations) => operations,
            Err(response) => return DaemonResponse::Single(response),
        };
        match operations.execute(request).await {
            Ok(info) if info.detached => DaemonResponse::Single(Response::Ok(Payload::NowOperation(info))),
            Ok(info) => match operations.attach(info.id, None) {
                Ok(attachment) => DaemonResponse::Stream(Response::Ok(Payload::NowOperation(info)), attachment),
                Err(error) => DaemonResponse::Single(Response::Err(error)),
            },
            Err(error) => DaemonResponse::Single(Response::Err(error)),
        }
    }

    async fn now_cancel(&self, operation_id: u64) -> Response {
        let operations = match self.operations() {
            Ok(operations) => operations,
            Err(response) => return response,
        };
        match operations.cancel(operation_id).await {
            Ok(()) => Response::ok(),
            Err(error) => Response::Err(error),
        }
    }

    fn now_list(&self) -> Response {
        match self.operations() {
            Ok(operations) => Response::Ok(Payload::NowOperations(operations.list())),
            Err(response) => response,
        }
    }

    fn now_status(&self, operation_id: u64) -> Response {
        match self.operations().and_then(|operations| {
            operations
                .status(operation_id)
                .map(|operation| Response::Ok(Payload::NowOperation(operation)))
                .map_err(Response::Err)
        }) {
            Ok(response) | Err(response) => response,
        }
    }

    fn now_attach(&self, operation_id: u64, after_sequence: Option<u64>) -> DaemonResponse {
        match self.operations().and_then(|operations| {
            operations
                .attach(operation_id, after_sequence)
                .map(|attachment| (attachment.info.clone(), attachment))
                .map_err(Response::Err)
        }) {
            Ok((info, attachment)) => DaemonResponse::Stream(Response::Ok(Payload::NowOperation(info)), attachment),
            Err(response) => DaemonResponse::Single(response),
        }
    }

    async fn now_stdin(&self, operation_id: u64, data: Vec<u8>, last: bool) -> Response {
        let operations = match self.operations() {
            Ok(operations) => operations,
            Err(response) => return response,
        };
        match operations.send_stdin(operation_id, data, last).await {
            Ok(()) => Response::ok(),
            Err(error) => Response::Err(error),
        }
    }

    /// The session's browser endpoint, or the reply to send when there is none.
    fn browser_endpoint(&self) -> Result<Option<Arc<BrowserEndpoint>>, Response> {
        let state = self.state.lock().expect("daemon state poisoned");
        let session = state.as_ref().ok_or_else(|| {
            Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active RDP session")
        })?;
        Ok(session.browser_endpoint.clone())
    }

    fn browser_prompts(&self) -> Response {
        match self.browser_endpoint() {
            Ok(endpoint) => Response::Ok(Payload::BrowserPrompts(
                endpoint.map(|endpoint| endpoint.prompts()).unwrap_or_default(),
            )),
            Err(response) => response,
        }
    }

    fn browser_answer(
        &self,
        id: u32,
        decision: crate::ipc::BrowserDecision,
        scope: Option<crate::ipc::BrowserScope>,
        text: Option<String>,
    ) -> Response {
        let endpoint = match self.browser_endpoint() {
            Ok(Some(endpoint)) => endpoint,
            Ok(None) => {
                return Response::typed_error(
                    crate::ipc::AgentErrorCategory::Unavailable,
                    "the daemon was started without the browser channel",
                );
            }
            Err(response) => return response,
        };
        match endpoint.answer(id, decision, scope, text) {
            Ok(()) => Response::ok(),
            Err(error @ crate::browser::AnswerError::Disconnected) => {
                Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, error.to_string())
            }
            Err(error) => Response::typed_error(crate::ipc::AgentErrorCategory::InvalidRequest, error.to_string()),
        }
    }

    fn now_diagnostics(&self) -> Response {
        let endpoint = match self
            .state
            .lock()
            .expect("daemon state poisoned")
            .as_ref()
            .map(|session| Arc::clone(&session.now_endpoint))
        {
            Some(endpoint) => endpoint,
            None => {
                return Response::typed_error(crate::ipc::AgentErrorCategory::Unavailable, "no active RDP session");
            }
        };
        let (connected, capabilities) = endpoint.diagnostic_snapshot();
        let capabilities = capabilities.map(|capabilities| NowDiagnostics {
            endpoint_allocated: true,
            connected,
            capabilities: Some(crate::ipc::NowCapabilities {
                version_major: capabilities.version_major,
                version_minor: capabilities.version_minor,
                heartbeat_ms: capabilities.heartbeat_ms,
                run: capabilities.run,
                process: capabilities.process,
                batch: capabilities.batch,
                powershell: capabilities.powershell,
                pwsh: capabilities.pwsh,
                io_redirection: capabilities.io_redirection,
                unicode_console: capabilities.unicode_console,
            }),
        });
        Response::Ok(Payload::NowDiagnostics(capabilities.unwrap_or(NowDiagnostics {
            endpoint_allocated: true,
            connected,
            capabilities: None,
        })))
    }
}

/// Keeps the endpoints serving until the session's output consumer ends, which is when the
/// session ends.
async fn negotiate_until_session_ends(
    endpoint: Arc<NowEndpoint>,
    browser: Option<Arc<BrowserEndpoint>>,
    consumer: tokio::task::JoinHandle<()>,
) {
    let browser = async {
        match browser {
            Some(browser) => browser.keep_connected().await,
            None => core::future::pending().await,
        }
    };
    tokio::select! {
        () = endpoint.keep_negotiated() => {}
        () = browser => {}
        _ = consumer => {}
    }
}

/// Spawns the output consumer for `session`, which signals the session's own wake-up handles.
fn spawn_output_consumer(
    session: &Session,
    output_rx: OutputEventReceiver,
    notification: Option<mpsc::Sender<()>>,
    next_rail_generation: Arc<AtomicU64>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(consume_output(
        output_rx,
        Arc::clone(&session.live),
        notification,
        Arc::clone(&session.rail_notify),
        Arc::clone(&session.frame_notify),
        next_rail_generation,
    ))
}

/// Records a fact the server reported, and notes it as reported since an automatic reconnect began when one has.
fn record_fact(live: &mut Live, apply: impl Fn(&mut SessionInfo)) {
    apply(&mut live.session_info);
    if let Some(reported_since) = live.since_reconnecting.as_mut() {
        apply(reported_since);
    }
}

/// Consumes the bounded output-event stream, keeping the live state current.
async fn consume_output(
    mut output_rx: OutputEventReceiver,
    live: Arc<Mutex<Live>>,
    notification: Option<mpsc::Sender<()>>,
    rail_notify: Arc<tokio::sync::Notify>,
    frame_notify: Arc<tokio::sync::Notify>,
    next_rail_generation: Arc<AtomicU64>,
) {
    while let Some(event) = output_rx.recv().await {
        let mut guard = live.lock().expect("session live state poisoned");
        let previous = guard.state;
        #[cfg(feature = "teams")]
        if ironrdp_client::teams::overlay::ends_elements(&event) {
            let live = &mut *guard;
            let windows = live.rail_desktop.teams_video_windows();
            if live
                .teams_video
                .end_elements(&event, &mut live.frame, windows.as_deref())
            {
                live.frame_number = live.frame_number.saturating_add(1);
            }
        }
        let rail_changed = match event {
            RdpOutputEvent::Authentication { .. } => false,
            RdpOutputEvent::Connected => {
                guard.logons = guard.logons.saturating_add(1);
                // A `Connected` that ends an automatic reconnect means the server rejected the cookie and logged on
                // afresh, so the facts from before belong to a session this connection didn't return to.
                if let Some(reported_since) = guard.since_reconnecting.take() {
                    guard.session_info = reported_since;
                    let _ = guard.reset_cursor();
                    guard.rail_desktop.reset();
                }
                guard.state = ConnState::Connected;
                guard.error = None;
                if previous != ConnState::Connected {
                    info!("Session connected");
                }
                false
            }
            RdpOutputEvent::AutoReconnecting { .. } => {
                // The facts so far stay reported until the reconnect ends and says whether they still hold.
                guard.since_reconnecting = Some(SessionInfo::default());
                false
            }
            RdpOutputEvent::DesktopSize(size) => {
                // RemoteApp windows may be all the session presents, with no desktop image to say
                // the desktop changed size.
                guard.rail_desktop.resize(size.width, size.height);
                if let Some(frame) = guard.rail_desktop.compose() {
                    guard.present(frame);
                }
                false
            }
            RdpOutputEvent::AutoReconnected => {
                // The server accepted the cookie and returned to the same session, so every fact still holds.
                guard.since_reconnecting = None;
                false
            }
            RdpOutputEvent::LoginComplete => {
                record_fact(&mut guard, |info| info.logon_complete = true);
                false
            }
            RdpOutputEvent::RemoteSessionId(session_id) => {
                record_fact(&mut guard, |info| info.remote_session_id = Some(session_id));
                false
            }
            RdpOutputEvent::MonitorLayout(monitors) => {
                let monitors: Vec<_> = monitors
                    .iter()
                    .map(|monitor| crate::ipc::MonitorInfo {
                        left: monitor.left,
                        top: monitor.top,
                        right: monitor.right,
                        bottom: monitor.bottom,
                        primary: monitor.flags.contains(ironrdp_pdu::gcc::MonitorFlags::PRIMARY),
                    })
                    .collect();
                record_fact(&mut guard, |info| info.monitors = monitors.clone());
                false
            }
            RdpOutputEvent::NetworkCharacteristics {
                base_rtt_ms,
                bandwidth_kbps,
                average_rtt_ms,
            } => {
                // [MS-RDPBCGR] 2.2.14.1.5 makes baseRTT and bandwidth optional in each result.
                // A result without one keeps the value reported before.
                record_fact(&mut guard, |info| {
                    let previous = info.network;
                    info.network = Some(crate::ipc::NetworkCharacteristicsInfo {
                        base_rtt_ms: base_rtt_ms.or_else(|| previous.and_then(|network| network.base_rtt_ms)),
                        bandwidth_kbps: bandwidth_kbps.or_else(|| previous.and_then(|network| network.bandwidth_kbps)),
                        average_rtt_ms,
                    });
                });
                false
            }
            RdpOutputEvent::LogonError(error) => {
                let logon_error = crate::ipc::LogonErrorInfo {
                    notification_type: error.error_type.as_u32(),
                    notification_data: error.error_data.to_u32(),
                };
                record_fact(&mut guard, |info| info.logon_error = Some(logon_error));
                false
            }
            // The daemon has no keyboard, IME, speaker or status display to update.
            RdpOutputEvent::KeyboardIndicators(_)
            | RdpOutputEvent::KeyboardImeStatus(_)
            | RdpOutputEvent::PlaySound(_)
            | RdpOutputEvent::ServerStatus(_) => false,
            RdpOutputEvent::WindowingOrders(orders) => {
                guard.rail_desktop.apply_orders(&orders);
                // Moving, hiding or closing a window changes the composed desktop too.
                if let Some(frame) = guard.rail_desktop.compose() {
                    guard.present(frame);
                }
                guard.rail.record(RailEventKind::WindowingOrders {
                    byte_count: u32::try_from(ironrdp_pdu::window::slow_path_windowing_orders_update_size(&orders))
                        .unwrap_or(u32::MAX),
                });
                true
            }
            RdpOutputEvent::RailHandshake {
                handshake_ex_flags,
                initialization_message_count,
                queued_execute_count,
            } => {
                guard.rail.handshake_complete = true;
                guard.rail.desktop_synchronized = false;
                guard.rail.record(RailEventKind::Handshake {
                    handshake_ex_flags,
                    initialization_message_count: u16::try_from(initialization_message_count).unwrap_or(u16::MAX),
                    queued_execute_count: u16::try_from(queued_execute_count).unwrap_or(u16::MAX),
                });
                true
            }
            RdpOutputEvent::RailDesktopSynchronized { released_execute_count } => {
                guard.rail.desktop_synchronized = true;
                guard.rail.record(RailEventKind::DesktopSynchronized {
                    released_execute_count: u16::try_from(released_execute_count).unwrap_or(u16::MAX),
                });
                true
            }
            RdpOutputEvent::RailPostHandshakeQueueReleased { released_execute_count } => {
                guard.rail.record(RailEventKind::PostHandshakeQueueReleased {
                    released_execute_count: u16::try_from(released_execute_count).unwrap_or(u16::MAX),
                });
                true
            }
            RdpOutputEvent::RailExecuteResult(result) => {
                let launch_id = guard.rail.take_launch(result.flags, &result.executable);
                guard.rail.record(RailEventKind::ExecuteResult {
                    launch_id,
                    executable: result.executable,
                    flags: result.flags,
                    result: u16::from(result.result),
                    raw_result: result.raw_result,
                });
                true
            }
            RdpOutputEvent::RailExecuteFailed {
                executable,
                flags,
                reason,
            } => {
                let launch_id = guard.rail.take_launch(flags, &executable);
                let reason = match reason {
                    ClientRailExecuteFailureReason::RailUnavailable => RailExecuteFailureReason::RailUnavailable,
                    ClientRailExecuteFailureReason::QueueRejected => RailExecuteFailureReason::QueueRejected,
                    ClientRailExecuteFailureReason::MessageProcessingFailed => {
                        RailExecuteFailureReason::MessageProcessingFailed
                    }
                };
                guard.rail.record(RailEventKind::ExecuteFailed {
                    launch_id,
                    executable,
                    flags,
                    reason,
                });
                true
            }
            RdpOutputEvent::RailApplicationId {
                window_id,
                application_id,
                process_id,
                process_image_name,
            } => {
                guard.rail.record(RailEventKind::ApplicationId {
                    window_id,
                    application_id,
                    process_id,
                    process_image_name,
                });
                true
            }
            RdpOutputEvent::RailControl(control) => {
                let kind = match control {
                    RailControlEvent::SystemParameters(_) => "system-parameters",
                    RailControlEvent::LanguageBar(_) => "language-bar",
                    RailControlEvent::Compartment(_) => "compartment",
                    RailControlEvent::ZOrderSync(_) => "z-order-sync",
                    RailControlEvent::Cloak(_) => "cloak",
                    RailControlEvent::PowerDisplayRequest(_) => "power-display-request",
                    RailControlEvent::MinMaxInfo(_) => "min-max-info",
                    RailControlEvent::LocalMoveSize(_) => "local-move-size",
                    RailControlEvent::TaskbarInfo(_) => "taskbar-info",
                };
                guard.rail.record(RailEventKind::Control { kind: kind.to_owned() });
                true
            }
            RdpOutputEvent::DisplayResizeFallback(_) => {
                guard.session_info = SessionInfo::default();
                guard.since_reconnecting = None;
                let _ = guard.reset_cursor();
                guard.rail_desktop.reset();
                let next_sequence = guard.rail.next_sequence;
                guard.rail = RailLedger::new(
                    next_rail_generation.fetch_add(1, Ordering::Relaxed),
                    next_sequence,
                    guard.rail_initial_execute.clone(),
                );
                true
            }
            RdpOutputEvent::Image { buffer, width, height } => {
                let width = width.get();
                let height = height.get();
                guard.properties.insert("desktopwidth", width);
                guard.properties.insert("desktopheight", height);
                // Once RemoteApp windows show content, the frame is composed from them: the
                // session's own desktop image, which the server leaves blank, would hide them.
                guard.rail_desktop.resize(width, height);
                let frame = guard.rail_desktop.compose().unwrap_or(Frame {
                    width,
                    height,
                    pixels: buffer,
                });
                guard.present(frame);
                guard.state = ConnState::Connected;
                guard.error = None;
                if previous != ConnState::Connected {
                    info!(width, height, "Session connected");
                }
                false
            }
            RdpOutputEvent::PointerPosition { x, y } => {
                guard.pending_pointer_position = Some(MousePosition { x, y });
                false
            }
            RdpOutputEvent::PointerDefault => {
                if !guard.cursor_closed {
                    let _ = guard.set_cursor(PointerState::Default);
                }
                false
            }
            RdpOutputEvent::PointerHidden => {
                if !guard.cursor_closed {
                    let _ = guard.set_cursor(PointerState::Hidden);
                }
                false
            }
            RdpOutputEvent::PointerBitmap(pointer) => {
                if !guard.cursor_closed {
                    let _ = guard.set_cursor(PointerState::Bitmap(PointerBitmap {
                        width: pointer.width,
                        height: pointer.height,
                        hotspot_x: pointer.hotspot_x,
                        hotspot_y: pointer.hotspot_y,
                        rgba: pointer.bitmap_data.clone(),
                    }));
                }
                false
            }
            RdpOutputEvent::ConnectionFailure(error) => {
                guard.state = ConnState::Failed;
                let _ = guard.close_cursor();
                let error = error.report();
                let rejection = guard
                    .certificate_rejection
                    .lock()
                    .expect("certificate rejection poisoned")
                    .clone();
                guard.error = Some(match rejection {
                    Some(rejection) => format!("{error}; {rejection}"),
                    None => error.to_string(),
                });
                let rail_changed = guard.rail.fail_pending_launches();
                error!(%error, "Session connection failed");
                rail_changed
            }
            RdpOutputEvent::Terminated(Ok(reason)) => {
                guard.state = ConnState::Disconnected;
                let _ = guard.close_cursor();
                // `ironrdp-agent session logoff` recognizes a logoff by finding the Set Error Info
                // description from `ironrdp-pdu` in this message, so it must keep embedding the
                // reason's description (`terminated_status_embeds_the_host_disconnect_description`).
                guard.error = Some(format!("{reason:?}"));
                let rail_changed = guard.rail.fail_pending_launches();
                info!(?reason, "Session terminated");
                rail_changed
            }
            RdpOutputEvent::Terminated(Err(error)) => {
                guard.state = ConnState::Failed;
                let _ = guard.close_cursor();
                let error = error.report();
                guard.error = Some(error.to_string());
                let rail_changed = guard.rail.fail_pending_launches();
                warn!(%error, "Session terminated with an error");
                rail_changed
            }
            RdpOutputEvent::ServerRedirected { target } => {
                info!(%target, "Session redirected by the server");
                // What was reported so far describes the server that redirected, not the target.
                guard.session_info = SessionInfo::default();
                guard.since_reconnecting = None;
                let _ = guard.reset_cursor();
                guard.rail_desktop.reset();
                false
            }
            RdpOutputEvent::WindowSurfaceUpdates(updates) => {
                if guard.rail_desktop.apply_surface_updates(&updates)
                    && let Some(frame) = guard.rail_desktop.compose()
                {
                    guard.present(frame);
                }
                false
            }
            #[cfg(feature = "teams")]
            RdpOutputEvent::TeamsVideo(event) => {
                let live = &mut *guard;
                let windows = live.rail_desktop.teams_video_windows();
                if live.teams_video.apply(event, &mut live.frame, windows.as_deref()) {
                    live.frame_number = live.frame_number.saturating_add(1);
                }
                false
            }
            // Remaining output events (such as desktop diffs) carry no live state tracked by the daemon.
            _ => false,
        };
        drop(guard);
        if rail_changed {
            rail_notify.notify_waiters();
        }
        frame_notify.notify_waiters();
        notify(&notification);
    }

    // The engine thread has ended (channel closed). Resolve any transient state so a subsequent
    // `connect` is not blocked indefinitely, even if no explicit `Terminated` event was emitted.
    let mut guard = live.lock().expect("session live state poisoned");
    if matches!(
        guard.state,
        ConnState::Connecting | ConnState::Connected | ConnState::Disconnecting
    ) {
        guard.state = ConnState::Disconnected;
    }
    let _ = guard.close_cursor();
    let rail_changed = guard.rail.fail_pending_launches();
    drop(guard);
    if rail_changed {
        rail_notify.notify_waiters();
    }
    frame_notify.notify_waiters();
    notify(&notification);
}

fn notify(notification: &Option<mpsc::Sender<()>>) {
    // A single queued signal is sufficient: the frontend always reads the latest frame.
    if let Some(notification) = notification {
        let _ = notification.try_send(());
    }
}

/// Encodes a retained framebuffer to PNG bytes.
///
/// `pixels` are `0x00RRGGBB` (`to_be_bytes()` yields `[0, R, G, B]`); the leading byte is the unused
/// alpha placeholder, so we emit opaque 8-bit RGB.
fn encode_png(width: u16, height: u16, pixels: &[u32]) -> anyhow::Result<Vec<u8>> {
    let mut rgb = Vec::with_capacity(pixels.len() * 3 /* RGB */);
    for pixel in pixels {
        let [_, r, g, b] = pixel.to_be_bytes();
        rgb.extend_from_slice(&[r, g, b]);
    }

    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, u32::from(width), u32::from(height));
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().context("write PNG header")?;
    writer.write_image_data(&rgb).context("write PNG image data")?;
    writer.finish().context("finish PNG stream")?;
    Ok(png)
}

/// Installs the daemon's global tracing subscriber: a compact formatter to stderr, defaulting to
/// `INFO` and tunable via `IRONRDP_LOG`.
///
/// This is the daemon's *own* operational logging (IPC handling, lifecycle), mirroring
/// `ironrdp-viewer` but quieter by default. The RDP session's logs are captured separately into a
/// ring buffer (see [`logbuf::session_dispatch`]). Best-effort: a no-op if a global subscriber is
/// already set.
fn init_daemon_logging(log: Option<std::fs::File>) {
    use tracing::level_filters::LevelFilter;
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::fmt::writer::BoxMakeWriter;
    use tracing_subscriber::prelude::*;

    let env_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .with_env_var("IRONRDP_LOG")
        .from_env_lossy();

    let writer = match log {
        Some(file) => BoxMakeWriter::new(Mutex::new(BoundedLog {
            file,
            limit: MAX_DAEMON_LOG_BYTES,
        })),
        None => BoxMakeWriter::new(io::stderr),
    };
    let fmt_layer = tracing_subscriber::fmt::layer().compact().with_writer(writer);

    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .try_init();
}

/// Derives a build number from the crate version (`major*100 + minor*10 + patch`).
fn client_build() -> u32 {
    let mut parts = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    major
        .saturating_mul(100)
        .saturating_add(minor.saturating_mul(10))
        .saturating_add(patch)
}

fn client_name() -> String {
    whoami::hostname().unwrap_or_else(|_| "ironrdp-agent".to_owned())
}

fn current_platform() -> MajorPlatformType {
    match whoami::platform() {
        whoami::Platform::Windows => MajorPlatformType::WINDOWS,
        whoami::Platform::Linux => MajorPlatformType::UNIX,
        whoami::Platform::Mac => MajorPlatformType::MACINTOSH,
        whoami::Platform::Ios => MajorPlatformType::IOS,
        whoami::Platform::Android => MajorPlatformType::ANDROID,
        _ => MajorPlatformType::UNSPECIFIED,
    }
}

#[cfg(windows)]
fn rdpdr_backend_factory(
    drives: Vec<RdpdrDriveConfig>,
    smartcard: bool,
) -> anyhow::Result<Option<WindowsRdpdrBackendFactory>> {
    if drives.is_empty() && !smartcard {
        return Ok(None);
    }

    let mut names = BTreeSet::new();
    let mut roots = BTreeSet::new();
    let drives = drives
        .iter()
        .enumerate()
        .map(|(index, drive)| {
            if !names.insert(drive.display_name.to_ascii_uppercase()) {
                anyhow::bail!("rdpdr drive names must be unique");
            }
            if !roots.insert(validate_rdpdr_volume_root(&drive.root_path)?) {
                anyhow::bail!("rdpdr volume roots must be unique");
            }

            let device_id = u32::try_from(index)
                .ok()
                .and_then(|index| index.checked_add(FIRST_NAMED_DRIVE_DEVICE_ID))
                .ok_or_else(|| anyhow::anyhow!("too many rdpdr drive configurations"))?;
            RedirectedDrive::new(device_id, &drive.display_name, &drive.root_path, false)
                .map_err(|error| anyhow::anyhow!("invalid rdpdr drive configuration: {error}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    WindowsRdpdrBackendFactory::from_drives(drives)
        .map(|factory| factory.with_smartcard(smartcard))
        .map(Some)
        .map_err(|error| anyhow::anyhow!("invalid rdpdr drive configuration: {error}"))
}

/// Resolves the RDPDR factory for one connect: clone the startup factory (if any) and apply the
/// effective smartcard and printer flags. Smartcard- or printer-only sessions may create an
/// empty-drive factory on demand. An empty-drive factory is dropped when both are disabled so
/// RDPDR is not attached without a device to announce.
#[cfg(windows)]
fn resolve_rdpdr_factory(
    base: Option<&WindowsRdpdrBackendFactory>,
    smartcard: bool,
    redirect_printers: bool,
    redirect_ports: bool,
) -> anyhow::Result<Option<WindowsRdpdrBackendFactory>> {
    let factory = match base {
        Some(factory) => factory.clone(),
        None if smartcard || redirect_printers || redirect_ports => WindowsRdpdrBackendFactory::from_drives(Vec::new())
            .map_err(|error| anyhow::anyhow!("invalid rdpdr configuration: {error}"))?,
        None => return Ok(None),
    };
    if factory.initial_drives().is_empty() && !smartcard && !redirect_printers && !redirect_ports {
        return Ok(None);
    }
    Ok(Some(
        factory
            .with_smartcard(smartcard)
            .with_default_printer(redirect_printers)
            .with_port_redirection(ironrdp_rdpdr_native::WindowsPortRedirection::from_enabled(
                redirect_ports,
            )),
    ))
}

#[cfg(windows)]
fn validate_rdpdr_volume_root(root_path: &Path) -> anyhow::Result<String> {
    use std::os::windows::ffi::OsStrExt as _;

    let mut path = root_path.as_os_str().encode_wide();
    let is_disk_root = matches!(
        (path.next(), path.next(), path.next(), path.next()),
        (
            Some(drive_letter),
            Some(colon),
            Some(separator),
            None
        ) if matches!(drive_letter, 65..=90 | 97..=122)
            && colon == u16::from(b':')
            && separator == u16::from(b'\\')
    );
    if !is_disk_root {
        anyhow::bail!("rdpdr volume root must use the X:\\ form");
    }

    let metadata =
        std::fs::metadata(root_path).with_context(|| format!("inspect rdpdr volume root {}", root_path.display()))?;
    if !metadata.is_dir() {
        anyhow::bail!("rdpdr volume root must be a directory");
    }

    Ok(std::fs::canonicalize(root_path)
        .with_context(|| format!("canonicalize rdpdr volume root {}", root_path.display()))?
        .to_string_lossy()
        .to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::AtomicU64;
    use core::time::Duration;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use crate::known_certificates::{CertificateRejection, Fingerprint};

    use ironrdp_cfg::{GatewayUsageMethod, PropertySetExt as _};
    use tokio::sync::mpsc;

    use ironrdp_client::output_channel::{OutputEventReceiver, output_channel};
    use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
    use ironrdp_cliprdr::chunked_fetch::{ChunkedFetch, ChunkedFetchProgress};
    use ironrdp_cliprdr::pdu::{ClipboardGeneralCapabilityFlags, FileDescriptor};
    use ironrdp_input::{Database, Operation};
    use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
    use ironrdp_propertyset::PropertySet;

    use super::{
        BoundedLog, ConnState, DOWNLOAD_COMBINATION_ERROR, Daemon, DaemonOptions, Frame, Live,
        MAX_PENDING_RAIL_LAUNCHES, MAX_RAIL_RETAINED_EVENTS, MAX_UNICODE_TEXT_CHARS, NowEndpoint, OperationManager,
        PointerBitmap, PointerState, RailLedger, RdpdrDriveConfig, Request, ResizeError, Scancode, Session,
        consume_output, enqueue_unicode_text, filetime_to_unix_secs, negotiate_until_session_ends, notify,
        spawn_output_consumer, system_time_to_filetime,
    };
    use crate::ipc::{AgentErrorCategory, Payload, Response};
    use ironrdp_rpc::ipc::{
        RailEventKind, RailExecuteRequest, RailLaunchInfo, RailWindowAction, RailWindowControlRequest,
    };
    use ironrdp_tls::CertificateValidation;

    #[test]
    fn framebuffer_notifications_are_coalesced() {
        let (sender, mut receiver) = mpsc::channel(1);
        let notification = Some(sender);

        notify(&notification);
        notify(&notification);

        assert_eq!(receiver.try_recv(), Ok(()));
        assert!(matches!(receiver.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[test]
    fn filetime_round_trips_through_unix_seconds() {
        // 2026-01-15T00:00:00Z, an arbitrary post-epoch instant with no special significance
        // beyond being easy to eyeball.
        let unix_secs = 1_768_435_200u64;
        let time = std::time::UNIX_EPOCH + Duration::from_secs(unix_secs);

        let filetime = system_time_to_filetime(time);
        assert_eq!(filetime_to_unix_secs(filetime), Some(unix_secs));
    }

    #[test]
    fn filetime_before_unix_epoch_is_none() {
        // FILETIME epoch (1601-01-01) itself: representable on the wire, but converts to a
        // negative Unix time, which `filetime_to_unix_secs` reports as absent rather than wrap.
        assert_eq!(filetime_to_unix_secs(0), None);
    }

    #[test]
    fn system_time_before_unix_epoch_encodes_as_zero() {
        // `SystemTime` can represent times before the Unix epoch on this platform; not a real
        // file's mtime, but must not panic.
        let time = std::time::UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(system_time_to_filetime(time), 0);
    }

    #[test]
    fn rail_ledger_reports_history_gaps_and_correlates_launches() {
        let mut ledger = RailLedger::new(7, 1, None);
        let launch = RailLaunchInfo {
            launch_id: 1,
            executable: "notepad.exe".to_owned(),
            flags: 0,
        };
        ledger.queue_launch(launch).expect("room for launch");
        assert_eq!(ledger.take_launch(0, "notepad.exe"), Some(1));

        for byte_count in 0..=MAX_RAIL_RETAINED_EVENTS {
            ledger.record(RailEventKind::WindowingOrders {
                byte_count: u32::try_from(byte_count).expect("test count fits"),
            });
        }

        let dump = ledger.events_after(Some(0));
        assert_eq!(dump.generation, 7);
        assert!(matches!(
            dump.events.first(),
            Some(event) if matches!(event.kind, RailEventKind::Gap { .. })
        ));
        assert_eq!(dump.events.len(), MAX_RAIL_RETAINED_EVENTS + 1);
    }

    #[test]
    fn rail_ledger_reserves_capacity_for_the_initial_launch() {
        let mut ledger = RailLedger::new(7, 1, Some((0, "notepad.exe".to_owned())));
        let max_launches = u64::try_from(MAX_PENDING_RAIL_LAUNCHES).expect("launch limit fits");

        for launch_id in 1..max_launches {
            ledger
                .queue_launch(RailLaunchInfo {
                    launch_id,
                    executable: format!("application-{launch_id}.exe"),
                    flags: 0,
                })
                .expect("room for dynamic launch");
        }
        assert_eq!(ledger.status().pending_launches.len(), MAX_PENDING_RAIL_LAUNCHES - 1);
        assert!(
            ledger
                .queue_launch(RailLaunchInfo {
                    launch_id: max_launches,
                    executable: "application-final.exe".to_owned(),
                    flags: 0,
                })
                .is_err()
        );

        assert_eq!(ledger.take_launch(0, "notepad.exe"), None);
        assert!(
            ledger
                .queue_launch(RailLaunchInfo {
                    launch_id: max_launches,
                    executable: "application-final.exe".to_owned(),
                    flags: 0,
                })
                .is_ok()
        );
    }

    #[test]
    fn rail_ledger_rejects_indistinguishable_pending_launches() {
        let mut ledger = RailLedger::new(7, 1, Some((0, "notepad.exe".to_owned())));

        assert!(
            ledger
                .queue_launch(RailLaunchInfo {
                    launch_id: 1,
                    executable: "notepad.exe".to_owned(),
                    flags: 0,
                })
                .is_err()
        );
        assert!(
            ledger
                .queue_launch(RailLaunchInfo {
                    launch_id: 2,
                    executable: "notepad.exe".to_owned(),
                    flags: 1,
                })
                .is_ok()
        );
    }

    #[tokio::test]
    async fn resize_fallback_starts_a_new_rail_generation() {
        let (_, _, live, _) = active_rail_session(false);
        {
            let mut guard = live.lock().expect("session live state poisoned");
            guard.rail_initial_execute = Some((0, "notepad.exe".to_owned()));
            guard.rail = RailLedger::new(1, 1, Some((0, "notepad.exe".to_owned())));
            guard.rail.handshake_complete = true;
            guard.rail.desktop_synchronized = true;
            guard
                .rail
                .queue_launch(RailLaunchInfo {
                    launch_id: 1,
                    executable: "wordpad.exe".to_owned(),
                    flags: 0,
                })
                .expect("queue a dynamic launch");
        }

        let (output_tx, output_rx) = output_channel(1);
        let rail_notify = Arc::new(tokio::sync::Notify::new());
        let consumer = tokio::spawn(consume_output(
            output_rx,
            Arc::clone(&live),
            None,
            Arc::clone(&rail_notify),
            Arc::default(),
            Arc::new(AtomicU64::new(2)),
        ));
        output_tx
            .send(ironrdp_client::rdp::RdpOutputEvent::DisplayResizeFallback(
                ironrdp_client::rdp::DisplayResizeFallbackReason::CapabilitiesTimedOut,
            ))
            .await
            .expect("send resize fallback");
        drop(output_tx);
        consumer.await.expect("consume output");

        let mut guard = live.lock().expect("session live state poisoned");
        assert_eq!(guard.rail.generation, 2);
        assert!(!guard.rail.handshake_complete);
        assert!(!guard.rail.desktop_synchronized);
        assert!(guard.rail.status().pending_launches.is_empty());
        assert_eq!(guard.rail.status().next_sequence, 2);
        assert_eq!(guard.rail.take_launch(0, "notepad.exe"), None);
    }

    fn active_rail_session(
        rail_enabled: bool,
    ) -> (
        Daemon,
        mpsc::Receiver<RdpInputEvent>,
        Arc<Mutex<Live>>,
        Arc<tokio::sync::Notify>,
    ) {
        let daemon = Daemon::with_overlay(PropertySet::new());
        let (input_tx, input_rx) = RdpInputSender::channel(1);
        let now_endpoint = Arc::new(NowEndpoint::new().expect("create NOW endpoint"));
        let live = Arc::new(Mutex::new(Live {
            properties: PropertySet::new(),
            state: ConnState::Connected,
            error: None,
            frame: None,
            frame_number: 0,
            logons: 0,
            frame_logon: 0,
            cursor_generation: 0,
            cursor: PointerState::Default,
            cursor_closed: false,
            pending_pointer_position: None,
            rail_initial_execute: None,
            rail: RailLedger::new(1, 1, None),
            rail_desktop: crate::rail_desktop::RailDesktop::new(1024, 768),
            #[cfg(feature = "teams")]
            teams_video: crate::teams_video::TeamsFrames::new((0, 0)),
            certificate_rejection: Arc::default(),
            session_info: Default::default(),
            since_reconnecting: None,
        }));
        let rail_notify = Arc::new(tokio::sync::Notify::new());
        *daemon.state.lock().expect("daemon state poisoned") = Some(Session {
            id: 7,
            input_tx,
            input_db: Database::new(),
            destination: "server.example".to_owned(),
            rail_enabled,
            live: Arc::clone(&live),
            rail_notify: Arc::clone(&rail_notify),
            frame_notify: Arc::new(tokio::sync::Notify::new()),
            clipboard_file_notify: Arc::new(tokio::sync::Notify::new()),
            operations: OperationManager::new(Arc::clone(&now_endpoint)),
            now_endpoint,
            browser_endpoint: None,
            #[cfg(windows)]
            _drive_watcher: None,
        });
        (daemon, input_rx, live, rail_notify)
    }

    // oracle: mutant a Daemon::status that leaves out the session number
    #[test]
    fn status_reports_the_session_number() {
        let Response::Ok(Payload::Status(status)) = Daemon::with_overlay(PropertySet::new()).status() else {
            panic!("expected status response");
        };
        assert_eq!(status.session_id, None);

        let (daemon, _input_rx, _live, _) = active_rail_session(false);
        let Response::Ok(Payload::Status(status)) = daemon.status() else {
            panic!("expected status response");
        };
        assert_eq!(status.session_id, Some(7));
    }

    // oracle: mutant a frame origin that ignores the session number, or changes with each frame of one session
    #[test]
    fn frame_origin_follows_the_session() {
        assert!(
            Daemon::with_overlay(PropertySet::new())
                .current_frame_with_origin()
                .is_none()
        );

        let (daemon, live) = session_at_frame(1);
        let (frame, first) = daemon.current_frame_with_origin().expect("a frame");
        assert_eq!((frame.width, frame.height, first.session_id), (2, 2, 7));

        live.lock().expect("session live state poisoned").frame_number = 2;
        assert_eq!(daemon.current_frame_with_origin().expect("a frame").1, first);

        daemon
            .state
            .lock()
            .expect("daemon state poisoned")
            .as_mut()
            .expect("a session")
            .id = 8;
        assert_eq!(daemon.current_frame_with_origin().expect("a frame").1.session_id, 8);
    }

    // oracle: mutant a fresh logon after a rejected automatic reconnect keeping the frame origin of the logon before
    // it, an accepted reconnect, which returns to the same desktop, giving a new one, or a frame kept from before a
    // fresh logon reported as the new desktop's
    #[tokio::test]
    async fn frame_origin_changes_with_a_fresh_logon_only() {
        use ironrdp_client::rdp::RdpOutputEvent;

        let (daemon, live) = session_at_frame(1);
        let present = || {
            live.lock().expect("session live state poisoned").present(Frame {
                width: 2,
                height: 2,
                pixels: vec![0; 4],
            });
        };
        let origin = |events: Vec<RdpOutputEvent>| {
            let (daemon, live) = (&daemon, &live);
            async move {
                let _ = session_info_after(daemon, live, events).await;
                daemon.current_frame_with_origin().expect("a frame").1.logon
            }
        };
        assert_eq!(
            origin(vec![RdpOutputEvent::Connected]).await,
            0,
            "the frame predates the logon"
        );
        present();
        assert_eq!(daemon.current_frame_with_origin().expect("a frame").1.logon, 1);
        let (response, _decision) = tokio::sync::oneshot::channel();
        let reconnecting = RdpOutputEvent::AutoReconnecting {
            disconnect_reason: 0,
            attempt: 1,
            maximum_attempts: 3,
            response,
        };
        assert_eq!(origin(vec![reconnecting, RdpOutputEvent::AutoReconnected]).await, 1);
        present();
        assert_eq!(daemon.current_frame_with_origin().expect("a frame").1.logon, 1);
        let (response, _decision) = tokio::sync::oneshot::channel();
        let reconnecting = RdpOutputEvent::AutoReconnecting {
            disconnect_reason: 0,
            attempt: 1,
            maximum_attempts: 3,
            response,
        };
        // The client sends `Connected` instead of `AutoReconnected` when the server rejected the cookie. Until the new
        // desktop draws, the frame kept from before is still the old desktop's.
        assert_eq!(origin(vec![reconnecting, RdpOutputEvent::Connected]).await, 1);
        present();
        assert_eq!(daemon.current_frame_with_origin().expect("a frame").1.logon, 2);
    }

    #[test]
    fn guarded_disconnect_only_closes_the_matching_session() {
        let (daemon, _input_rx, live, _) = active_rail_session(false);
        assert!(matches!(
            daemon.disconnect_matching(Some("other.example")),
            Response::Err(error) if error.category == AgentErrorCategory::Conflict
        ));
        assert_eq!(
            live.lock().expect("session live state poisoned").state,
            ConnState::Connected
        );
        assert!(matches!(
            daemon.disconnect_matching(Some("server.example:notaport")),
            Response::Err(error) if error.category == AgentErrorCategory::InvalidRequest
        ));
        assert_eq!(
            live.lock().expect("session live state poisoned").state,
            ConnState::Connected
        );
        assert!(daemon.disconnect_matching(Some("SERVER.EXAMPLE:3389")).is_ok());
        assert_eq!(
            live.lock().expect("session live state poisoned").state,
            ConnState::Disconnecting
        );
    }

    // oracle: mutant echoing a server pointer warp as a move or overriding a later local move
    #[tokio::test]
    async fn server_pointer_position_updates_clicks_without_overriding_later_local_moves() {
        use ironrdp_client::rdp::RdpOutputEvent;
        use ironrdp_input::{MouseButton, MousePosition};
        use ironrdp_pdu::input::MousePdu;
        use ironrdp_pdu::input::mouse::PointerFlags;

        let (daemon, mut receiver, live, rail_notify) = active_rail_session(false);
        let original = MousePosition { x: 10, y: 20 };
        assert!(daemon.input(Operation::MouseMove(original)).is_ok());
        receiver.try_recv().expect("initial local movement");
        let (output_tx, output_rx) = output_channel(1);
        let (notification_tx, mut notification_rx) = mpsc::channel(1);
        let consumer = tokio::spawn(consume_output(
            output_rx,
            live,
            Some(notification_tx),
            rail_notify,
            Arc::default(),
            Arc::new(AtomicU64::new(2)),
        ));
        output_tx
            .send(RdpOutputEvent::PointerPosition { x: 713, y: 338 })
            .await
            .unwrap();
        notification_rx.recv().await.expect("server position consumed");
        assert!(matches!(receiver.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert!(daemon.input(Operation::MouseButtonPressed(MouseButton::Left)).is_ok());
        let RdpInputEvent::FastPath(events) = receiver.try_recv().expect("click after server warp") else {
            panic!("expected FastPath input");
        };
        // oracle: spec MS-RDPBCGR §2.2.9.1.1.4.2
        assert_eq!(
            events.as_slice(),
            [FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::DOWN | PointerFlags::LEFT_BUTTON,
                number_of_wheel_rotation_units: 0,
                x_position: 713,
                y_position: 338,
            })]
        );

        assert!(daemon.input(Operation::MouseMove(original)).is_ok());
        receiver.try_recv().expect("movement back to original position");
        assert!(daemon.input(Operation::MouseButtonReleased(MouseButton::Left)).is_ok());
        let RdpInputEvent::FastPath(events) = receiver.try_recv().expect("release after local movement") else {
            panic!("expected FastPath input");
        };
        assert_eq!(
            events.as_slice(),
            [FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::LEFT_BUTTON,
                number_of_wheel_rotation_units: 0,
                x_position: 10,
                y_position: 20,
            })]
        );
        drop(output_tx);
        consumer.await.unwrap();
    }

    #[tokio::test]
    async fn key_batch_count_is_checked_even_without_wire_decoding() {
        use crate::ipc::{KeyInput, MAX_KEY_BATCH_EVENTS};

        let (daemon, mut receiver, _live, _) = active_rail_session(false);
        for count in [0, MAX_KEY_BATCH_EVENTS + 1] {
            let response = daemon
                .handle(Request::KeyBatch {
                    events: vec![
                        KeyInput::Scancode {
                            scancode: 0x1D,
                            pressed: true
                        };
                        count
                    ],
                })
                .await;
            assert!(matches!(
                response.response(),
                Response::Err(error) if error.category == AgentErrorCategory::InvalidRequest
            ));
            assert!(matches!(receiver.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        }
    }

    #[tokio::test]
    async fn key_batch_is_atomic_under_input_queue_backpressure() {
        use crate::ipc::KeyInput;

        let (daemon, mut receiver, _live, _) = active_rail_session(false);
        let key = Scancode::from_u16(0x1D);
        let batch = || Request::KeyBatch {
            events: vec![
                KeyInput::Scancode {
                    scancode: 0x1D,
                    pressed: true,
                },
                KeyInput::Scancode {
                    scancode: 0x1D,
                    pressed: false,
                },
            ],
        };
        assert!(daemon.handle(batch()).await.response().is_ok());
        assert!(
            !daemon
                .state
                .lock()
                .expect("daemon state poisoned")
                .as_ref()
                .expect("session")
                .input_db
                .is_key_pressed(key)
        );
        assert!(matches!(
            daemon.handle(batch()).await.response(),
            Response::Err(error) if error.message == "session input channel is unavailable"
        ));
        let RdpInputEvent::FastPath(events) = receiver.try_recv().expect("one atomic input message") else {
            panic!("expected FastPath input");
        };
        assert_eq!(
            events.as_slice(),
            [
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1D),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1D),
            ]
        );
        assert!(matches!(receiver.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    // oracle: mutant a negotiator that outlives its session and keeps polling for a closed channel
    #[tokio::test]
    async fn the_negotiator_ends_when_the_session_output_ends() {
        let endpoint = Arc::new(NowEndpoint::new().expect("create NOW endpoint"));
        let consumer = tokio::spawn(async {});

        tokio::time::timeout(
            Duration::from_secs(10),
            negotiate_until_session_ends(endpoint, None, consumer),
        )
        .await
        .expect("the negotiator must end with the session's output consumer");
    }

    #[tokio::test]
    async fn rail_wait_ignores_non_rail_output_until_evidence_arrives() {
        let (daemon, _, live, rail_notify) = active_rail_session(true);

        let (output_tx, output_rx) = output_channel(1);
        let consumer = tokio::spawn(consume_output(
            output_rx,
            live,
            None,
            rail_notify,
            Arc::default(),
            Arc::new(AtomicU64::new(2)),
        ));
        output_tx
            .send(ironrdp_client::rdp::RdpOutputEvent::LoginComplete)
            .await
            .expect("send ignored output");

        let mut wait = Box::pin(daemon.rail_wait(None, 1_000));
        assert!(
            tokio::time::timeout(Duration::from_millis(25), wait.as_mut())
                .await
                .is_err()
        );

        output_tx
            .send(ironrdp_client::rdp::RdpOutputEvent::RailHandshake {
                handshake_ex_flags: None,
                initialization_message_count: 0,
                queued_execute_count: 0,
            })
            .await
            .expect("send RAIL evidence");
        let response = tokio::time::timeout(Duration::from_secs(1), wait.as_mut())
            .await
            .expect("RAIL event wakes wait");
        assert!(matches!(
            response,
            Response::Ok(Payload::RailEvents(events))
                if matches!(events.events.as_slice(), [event] if matches!(event.kind, RailEventKind::Handshake { .. }))
        ));

        drop(output_tx);
        consumer.await.expect("consume output");
    }

    #[tokio::test]
    async fn rail_execute_wakes_waiters_after_queueing_evidence() {
        let (daemon, mut input_rx, _, _) = active_rail_session(true);
        let mut wait = Box::pin(daemon.rail_wait(Some(0), 1_000));
        assert!(
            tokio::time::timeout(Duration::from_millis(25), wait.as_mut())
                .await
                .is_err()
        );

        let response = daemon.rail_execute(RailExecuteRequest {
            executable: "notepad.exe".to_owned(),
            working_directory: String::new(),
            arguments: String::new(),
            flags: 0,
        });
        assert!(matches!(
            response,
            Response::Ok(Payload::RailLaunch(RailLaunchInfo { launch_id: 1, .. }))
        ));
        assert!(matches!(
            input_rx.recv().await,
            Some(RdpInputEvent::RailExecute(execute)) if execute.executable == "notepad.exe"
        ));

        let response = tokio::time::timeout(Duration::from_secs(1), wait.as_mut())
            .await
            .expect("queued launch wakes wait");
        assert!(matches!(
            response,
            Response::Ok(Payload::RailEvents(events))
                if matches!(
                    events.events.as_slice(),
                    [event] if matches!(event.kind, RailEventKind::ExecuteQueued(_))
                )
        ));
    }

    // oracle: mutant a new handshake inherits desktop synchronization from the previous shell.
    #[tokio::test]
    async fn rail_reinitialization_clears_previous_desktop_synchronization() {
        use ironrdp_client::rdp::RdpOutputEvent;

        let (daemon, _, live, rail_notify) = active_rail_session(true);
        let (output_tx, output_rx) = output_channel(3);
        for event in [
            RdpOutputEvent::RailHandshake {
                handshake_ex_flags: None,
                initialization_message_count: 8,
                queued_execute_count: 0,
            },
            RdpOutputEvent::RailDesktopSynchronized {
                released_execute_count: 0,
            },
            RdpOutputEvent::RailHandshake {
                handshake_ex_flags: None,
                initialization_message_count: 8,
                queued_execute_count: 0,
            },
        ] {
            output_tx.send(event).await.expect("send RAIL output");
        }
        drop(output_tx);
        consume_output(
            output_rx,
            live,
            None,
            rail_notify,
            Arc::default(),
            Arc::new(AtomicU64::new(2)),
        )
        .await;

        assert!(matches!(
            daemon.handle(Request::RailStatus).await.response(),
            Response::Ok(Payload::RailStatus(status))
                if status.handshake_complete && !status.desktop_synchronized
        ));
    }

    #[tokio::test]
    async fn rail_cursors_resume_after_resize_generation_resets() {
        let (daemon, _, live, _) = active_rail_session(true);
        let after_sequence = {
            let mut live = live.lock().expect("session live state poisoned");
            live.rail.record(RailEventKind::WindowingOrders { byte_count: 1 });
            let after_sequence = live.rail.next_sequence.saturating_sub(1);
            let next_sequence = live.rail.next_sequence;
            live.rail = RailLedger::new(2, next_sequence, None);
            live.rail.record(RailEventKind::WindowingOrders { byte_count: 2 });
            after_sequence
        };

        let events = daemon.rail_events(Some(after_sequence));
        assert!(matches!(
            events,
            Response::Ok(Payload::RailEvents(events))
                if events.generation == 2
                    && matches!(
                        events.events.as_slice(),
                        [event] if event.sequence > after_sequence
                            && matches!(event.kind, RailEventKind::WindowingOrders { byte_count: 2 })
                    )
        ));
        let events = daemon.rail_wait(Some(after_sequence), 0).await;
        assert!(matches!(
            events,
            Response::Ok(Payload::RailEvents(events))
                if events.generation == 2
                    && matches!(
                        events.events.as_slice(),
                        [event] if event.sequence > after_sequence
                            && matches!(event.kind, RailEventKind::WindowingOrders { byte_count: 2 })
                    )
        ));
    }

    #[tokio::test]
    async fn local_rail_execute_failure_resolves_pending_launch_without_terminating() {
        let (daemon, mut input_rx, live, rail_notify) = active_rail_session(true);
        let (output_tx, output_rx) = output_channel(1);
        let consumer = tokio::spawn(consume_output(
            output_rx,
            Arc::clone(&live),
            None,
            rail_notify,
            Arc::default(),
            Arc::new(AtomicU64::new(2)),
        ));

        assert!(matches!(
            daemon.rail_execute(RailExecuteRequest {
                executable: "notepad.exe".to_owned(),
                working_directory: String::new(),
                arguments: "--token secret-token".to_owned(),
                flags: 0,
            }),
            Response::Ok(Payload::RailLaunch(RailLaunchInfo { launch_id: 1, .. }))
        ));
        assert!(matches!(input_rx.recv().await, Some(RdpInputEvent::RailExecute(_))));

        let mut wait = Box::pin(daemon.rail_wait(Some(1), 1_000));
        assert!(
            tokio::time::timeout(Duration::from_millis(25), wait.as_mut())
                .await
                .is_err()
        );
        output_tx
            .send(ironrdp_client::rdp::RdpOutputEvent::RailExecuteFailed {
                executable: "notepad.exe".to_owned(),
                flags: 0,
                reason: ironrdp_client::rdp::RailExecuteFailureReason::RailUnavailable,
            })
            .await
            .expect("send local failure");

        let response = tokio::time::timeout(Duration::from_secs(1), wait.as_mut())
            .await
            .expect("local failure wakes wait");
        assert!(matches!(
            response,
            Response::Ok(Payload::RailEvents(events))
                if matches!(
                    events.events.as_slice(),
                    [event] if matches!(
                        event.kind,
                        RailEventKind::ExecuteFailed {
                            launch_id: Some(1),
                            reason: ironrdp_rpc::ipc::RailExecuteFailureReason::RailUnavailable,
                            ..
                        }
                    )
                )
        ));
        assert!(matches!(
            daemon.rail_status(),
            Response::Ok(Payload::RailStatus(status)) if status.pending_launches.is_empty()
        ));
        assert_eq!(
            live.lock().expect("session live state poisoned").state,
            ConnState::Connected
        );

        drop(output_tx);
        consumer.await.expect("consume output");
    }

    #[tokio::test]
    async fn connection_failure_discards_pending_rail_launches() {
        let (daemon, mut input_rx, live, rail_notify) = active_rail_session(true);
        let (output_tx, output_rx) = output_channel(1);
        let consumer = tokio::spawn(consume_output(
            output_rx,
            Arc::clone(&live),
            None,
            rail_notify,
            Arc::default(),
            Arc::new(AtomicU64::new(2)),
        ));

        assert!(matches!(
            daemon.rail_execute(RailExecuteRequest {
                executable: "notepad.exe".to_owned(),
                working_directory: String::new(),
                arguments: String::new(),
                flags: 0,
            }),
            Response::Ok(Payload::RailLaunch(RailLaunchInfo { launch_id: 1, .. }))
        ));
        assert!(matches!(input_rx.recv().await, Some(RdpInputEvent::RailExecute(_))));
        let mut wait = Box::pin(daemon.rail_wait(Some(1), 1_000));
        output_tx
            .send(ironrdp_client::rdp::RdpOutputEvent::ConnectionFailure(
                ironrdp_connector::general_err!("test connection failure"),
            ))
            .await
            .expect("send connection failure");

        let response = tokio::time::timeout(Duration::from_secs(1), wait.as_mut())
            .await
            .expect("connection failure wakes wait");
        assert!(matches!(
            response,
            Response::Ok(Payload::RailEvents(events))
                if matches!(
                    events.events.as_slice(),
                    [event] if matches!(
                        event.kind,
                        RailEventKind::ExecuteFailed {
                            launch_id: Some(1),
                            reason: ironrdp_rpc::ipc::RailExecuteFailureReason::RailUnavailable,
                            ..
                        }
                    )
                )
        ));
        assert_eq!(
            live.lock().expect("session live state poisoned").state,
            ConnState::Failed
        );
        assert!(matches!(
            daemon.rail_status(),
            Response::Ok(Payload::RailStatus(status)) if status.pending_launches.is_empty()
        ));

        drop(output_tx);
        consumer.await.expect("consume output");
    }

    #[tokio::test]
    async fn connection_failure_status_preserves_gateway_error_sources() {
        let (daemon, _, live, rail_notify) = active_rail_session(false);
        let (output_tx, output_rx) = output_channel(1);
        let consumer = tokio::spawn(consume_output(
            output_rx,
            live,
            None,
            rail_notify,
            Arc::default(),
            Arc::new(AtomicU64::new(2)),
        ));
        output_tx
            .send(ironrdp_client::rdp::RdpOutputEvent::ConnectionFailure(
                ironrdp_connector::custom_err!(
                    "GW connect",
                    ironrdp_connector::custom_err!(
                        "send rdg authentication request",
                        std::io::Error::other("connection reset")
                    )
                ),
            ))
            .await
            .expect("send connection failure");
        drop(output_tx);
        consumer.await.expect("consume output");

        let Response::Ok(Payload::Status(status)) = daemon.status() else {
            panic!("expected status response");
        };
        let message = status.message.expect("connection failure message");

        assert_eq!(
            message,
            "[GW connect] custom error, caused by: [send rdg authentication request] custom error, caused by: connection reset"
        );
    }

    #[tokio::test]
    async fn certificate_rejection_explains_how_to_trust_the_certificate() {
        let (daemon, _, live, rail_notify) = active_rail_session(false);
        let fingerprint = Fingerprint::of_certificate(b"certificate");
        *live
            .lock()
            .expect("session live state poisoned")
            .certificate_rejection
            .lock()
            .expect("certificate rejection poisoned") = Some(CertificateRejection {
            endpoint: "it-help-rdm:3389".to_owned(),
            fingerprint,
            reason: "name mismatch".to_owned(),
        });
        let (output_tx, output_rx) = output_channel(1);
        let consumer = tokio::spawn(consume_output(
            output_rx,
            live,
            None,
            rail_notify,
            Arc::default(),
            Arc::new(AtomicU64::new(2)),
        ));
        output_tx
            .send(ironrdp_client::rdp::RdpOutputEvent::ConnectionFailure(
                ironrdp_connector::custom_err!("TLS upgrade", std::io::Error::other("invalid peer certificate")),
            ))
            .await
            .expect("send connection failure");
        drop(output_tx);
        consumer.await.expect("consume output");

        let Response::Ok(Payload::Status(status)) = daemon.status() else {
            panic!("expected status response");
        };
        let message = status.message.expect("connection failure message");

        assert!(message.starts_with("[TLS upgrade] custom error, caused by: invalid peer certificate; "));
        assert!(message.contains(&format!("ironrdp-agent cert trust it-help-rdm:3389 {fingerprint}")));
        assert_eq!(
            status.untrusted_certificate,
            Some(Box::new(crate::ipc::UntrustedCertificate {
                endpoint: "it-help-rdm:3389".to_owned(),
                sha256: fingerprint.to_string(),
                reason: "name mismatch".to_owned(),
            }))
        );
    }

    #[tokio::test]
    async fn terminated_error_status_preserves_session_error_sources() {
        let (daemon, _, live, rail_notify) = active_rail_session(false);
        let (output_tx, output_rx) = output_channel(1);
        let consumer = tokio::spawn(consume_output(
            output_rx,
            live,
            None,
            rail_notify,
            Arc::default(),
            Arc::new(AtomicU64::new(2)),
        ));
        output_tx
            .send(ironrdp_client::rdp::RdpOutputEvent::Terminated(Err(
                ironrdp_session::custom_err!(
                    "read frame",
                    ironrdp_session::custom_err!("decode transport", std::io::Error::other("connection reset"))
                ),
            )))
            .await
            .expect("send terminated error");
        drop(output_tx);
        consumer.await.expect("consume output");

        let Response::Ok(Payload::Status(status)) = daemon.status() else {
            panic!("expected status response");
        };
        let message = status.message.expect("terminated error message");

        assert_eq!(
            message,
            "[read frame] custom error, caused by: [decode transport] custom error, caused by: connection reset"
        );
    }

    /// A 2 x 2 red RemoteApp window surface for window 1.
    fn red_window_surface() -> ironrdp_client::rdp::RdpOutputEvent {
        let region = ironrdp_pdu::geometry::ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 2,
            bottom: 2,
        };
        ironrdp_client::rdp::RdpOutputEvent::WindowSurfaceUpdates(vec![ironrdp_egfx::compositor::WindowUpdate::new(
            1,
            2,
            2,
            region,
            [0xFF, 0x00, 0x00, 0xFF].repeat(4),
        )])
    }

    /// Feeds `events` to the output consumer of a fresh session and returns the frame it ends with.
    async fn frame_after(events: Vec<ironrdp_client::rdp::RdpOutputEvent>) -> Frame {
        let (_daemon, _input_rx, live, rail_notify) = active_rail_session(false);
        let (output_tx, output_rx) = output_channel(16);
        for event in events {
            output_tx.send(event).await.expect("queue output event");
        }
        drop(output_tx);
        consume_output(
            output_rx,
            Arc::clone(&live),
            None,
            rail_notify,
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(AtomicU64::new(2)),
        )
        .await;
        let mut guard = live.lock().expect("session live state poisoned");
        guard.frame.take().expect("a frame")
    }

    fn desktop_image() -> ironrdp_client::rdp::RdpOutputEvent {
        let side = core::num::NonZeroU16::new(2).expect("nonzero frame side");
        ironrdp_client::rdp::RdpOutputEvent::Image {
            buffer: vec![0x0012_3456; 4],
            width: side,
            height: side,
        }
    }

    // oracle: mutant a daemon that keeps composing RemoteApp windows from before a fresh connection
    #[tokio::test]
    async fn a_fresh_connection_presents_its_desktop_image_again() {
        use ironrdp_client::rdp::{DisplayResizeFallbackReason, RdpOutputEvent};

        let rejected_reconnect = || {
            let (response, _decision) = tokio::sync::oneshot::channel();
            vec![
                RdpOutputEvent::AutoReconnecting {
                    disconnect_reason: 0,
                    attempt: 1,
                    maximum_attempts: 3,
                    response,
                },
                RdpOutputEvent::Connected,
            ]
        };
        let boundaries = [
            vec![RdpOutputEvent::ServerRedirected {
                target: "target.example:3389".to_owned(),
            }],
            vec![RdpOutputEvent::DisplayResizeFallback(
                DisplayResizeFallbackReason::CapabilitiesTimedOut,
            )],
            rejected_reconnect(),
        ];
        for boundary in boundaries {
            let mut events = vec![red_window_surface()];
            events.extend(boundary);
            events.push(desktop_image());

            let frame = frame_after(events).await;

            assert_eq!(frame.pixels, [0x0012_3456; 4]);
        }

        // A resumed session keeps its windows, which the server presents again.
        let (response, _decision) = tokio::sync::oneshot::channel();
        let frame = frame_after(vec![
            red_window_surface(),
            RdpOutputEvent::AutoReconnecting {
                disconnect_reason: 0,
                attempt: 1,
                maximum_attempts: 3,
                response,
            },
            RdpOutputEvent::AutoReconnected,
            desktop_image(),
        ])
        .await;
        assert_eq!(frame.pixels, [0x00FF_0000; 4]);
    }

    // oracle: mutant a daemon that sizes the composed RemoteApp desktop only from desktop images
    #[tokio::test]
    async fn the_composed_desktop_follows_the_session_desktop_size() {
        let frame = frame_after(vec![
            red_window_surface(),
            ironrdp_client::rdp::RdpOutputEvent::DesktopSize(ironrdp_connector::DesktopSize { width: 3, height: 2 }),
        ])
        .await;

        assert_eq!((frame.width, frame.height), (3, 2));
        assert_eq!(frame.pixels, [0x00FF_0000, 0x00FF_0000, 0, 0x00FF_0000, 0x00FF_0000, 0]);
    }

    fn frame_event() -> ironrdp_client::rdp::RdpOutputEvent {
        let side = core::num::NonZeroU16::new(2).expect("nonzero frame side");
        ironrdp_client::rdp::RdpOutputEvent::Image {
            buffer: vec![0; 4],
            width: side,
            height: side,
        }
    }

    async fn frame_status(wait: impl Future<Output = Response>) -> crate::ipc::StatusInfo {
        let response = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("frame wait returns");
        let Response::Ok(Payload::Status(status)) = response else {
            panic!("expected status response");
        };
        status
    }

    async fn frame_wait_error(wait: impl Future<Output = Response>) -> crate::ipc::AgentError {
        let response = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("frame wait returns");
        let Response::Err(error) = response else {
            panic!("expected error response");
        };
        error
    }

    /// Starts the output consumer for the daemon's session the way `connect` does.
    fn spawn_session_consumer(daemon: &Daemon, output_rx: OutputEventReceiver) -> tokio::task::JoinHandle<()> {
        let guard = daemon.state.lock().expect("daemon state poisoned");
        let session = guard.as_ref().expect("active session");
        spawn_output_consumer(session, output_rx, None, Arc::new(AtomicU64::new(2)))
    }

    fn session_at_frame(frame_number: u64) -> (Daemon, Arc<Mutex<Live>>) {
        let (daemon, _, live, _) = active_rail_session(false);
        let mut guard = live.lock().expect("session live state poisoned");
        guard.frame = Some(Frame {
            width: 2,
            height: 2,
            pixels: vec![0; 4],
        });
        guard.frame_number = frame_number;
        drop(guard);
        (daemon, live)
    }

    // oracle: mutant an output consumer that counts a frame without storing it, or stores one without counting it
    #[tokio::test]
    async fn frame_and_frame_number_change_together() {
        let (daemon, _, live, _) = active_rail_session(false);
        let (output_tx, output_rx) = output_channel(1);
        let consumer = spawn_session_consumer(&daemon, output_rx);
        let pointer_move = || ironrdp_client::rdp::RdpOutputEvent::PointerPosition { x: 713, y: 338 };
        let frame_state = || {
            let guard = live.lock().expect("session live state poisoned");
            (guard.frame.is_some(), guard.frame_number)
        };
        assert_eq!(frame_state(), (false, 0));

        // Each wait returns only once the consumer has handled its frame and the pointer move sent before it.
        for expected in 1..=2 {
            output_tx.send(pointer_move()).await.expect("send pointer move");
            output_tx.send(frame_event()).await.expect("send frame");
            frame_status(daemon.wait_frame(expected - 1, 60_000)).await;
            assert_eq!(frame_state(), (true, expected));
        }

        output_tx.send(pointer_move()).await.expect("send pointer move");
        drop(output_tx);
        consumer.await.expect("consume output");
        assert_eq!(frame_state(), (true, 2));
    }

    // oracle: mutant an output consumer that stores a frame without counting it or waking frame waiters
    // oracle: mutant an output consumer that counts a non-frame event (a pointer move) as a frame
    // oracle: mutant a session whose output consumer signals a wake-up handle other than the session's
    #[tokio::test]
    async fn wait_frame_returns_the_next_frame_with_its_number() {
        let (daemon, ..) = active_rail_session(false);
        let (output_tx, output_rx) = output_channel(1);
        let consumer = spawn_session_consumer(&daemon, output_rx);

        // Each wait's timeout is far beyond the second `frame_status` allows, so only the frame can end it in time.
        let mut wait = Box::pin(daemon.wait_frame(0, 60_000));
        assert!(
            tokio::time::timeout(Duration::from_millis(25), wait.as_mut())
                .await
                .is_err()
        );

        output_tx.send(frame_event()).await.expect("send frame");
        let status = frame_status(wait).await;
        assert_eq!(status.frame_number, Some(1));
        assert_eq!((status.width, status.height), (Some(2), Some(2)));

        let mut wait = Box::pin(daemon.wait_frame(1, 60_000));
        assert!(
            tokio::time::timeout(Duration::from_millis(25), wait.as_mut())
                .await
                .is_err()
        );

        // A pointer move changes live state but isn't a frame, so the wait goes on.
        output_tx
            .send(ironrdp_client::rdp::RdpOutputEvent::PointerPosition { x: 713, y: 338 })
            .await
            .expect("send pointer move");
        assert!(
            tokio::time::timeout(Duration::from_millis(25), wait.as_mut())
                .await
                .is_err()
        );

        output_tx.send(frame_event()).await.expect("send second frame");
        let status = frame_status(wait).await;
        assert_eq!(status.frame_number, Some(2));

        drop(output_tx);
        consumer.await.expect("consume output");
    }

    // oracle: mutant a frame wait that misses a frame that arrived between the caller's status and its wait
    #[tokio::test]
    async fn wait_frame_returns_at_once_for_a_frame_that_already_arrived() {
        let (daemon, _) = session_at_frame(5);

        let status = frame_status(daemon.wait_frame(4, 60_000)).await;
        assert_eq!(status.frame_number, Some(5));
    }

    // oracle: mutant a frame wait that applies a zero timeout before checking for the frame
    #[tokio::test]
    async fn wait_frame_without_a_timeout_returns_a_frame_that_already_arrived() {
        let (daemon, _) = session_at_frame(5);

        let status = frame_status(daemon.wait_frame(4, 0)).await;
        assert_eq!(status.frame_number, Some(5));
    }

    // oracle: mutant a frame wait that checks the session's end before the frame
    #[tokio::test]
    async fn wait_frame_returns_a_frame_that_arrived_before_the_session_ended() {
        let (daemon, live) = session_at_frame(5);
        live.lock().expect("session live state poisoned").state = ConnState::Disconnected;

        let status = frame_status(daemon.wait_frame(4, 60_000)).await;
        assert_eq!(status.frame_number, Some(5));
    }

    // oracle: mutant a frame wait whose timeout reads as success, so a caller takes it for the frame
    #[tokio::test]
    async fn wait_frame_fails_when_no_newer_frame_arrives_in_time() {
        let (daemon, _) = session_at_frame(5);

        let started = tokio::time::Instant::now();
        let error = frame_wait_error(daemon.wait_frame(5, 50)).await;
        assert!(Duration::from_millis(50) <= started.elapsed());
        assert_eq!(error.category, AgentErrorCategory::Unavailable);
        assert!(error.message.contains("timed out"), "{}", error.message);
    }

    // oracle: mutant a request dispatch that doesn't forward `after_frame` to the wait
    #[tokio::test]
    async fn wait_frame_request_forwards_after_frame() {
        let (daemon, _) = session_at_frame(5);

        // A dispatch that dropped `after_frame` would take frame 5 as newer and return it.
        let request = Request::WaitFrame {
            after_frame: 5,
            timeout_ms: 0,
        };
        let error = frame_wait_error(async { daemon.handle(request).await.response().clone() }).await;
        assert_eq!(error.category, AgentErrorCategory::Unavailable);
        assert!(error.message.contains("timed out"), "{}", error.message);
    }

    // oracle: mutant a frame wait woken only by frames, or one that reports the end of the session as success
    #[tokio::test]
    async fn wait_frame_fails_when_the_session_ends() {
        let (daemon, ..) = active_rail_session(false);
        let (output_tx, output_rx) = output_channel(1);
        let consumer = spawn_session_consumer(&daemon, output_rx);

        let mut wait = Box::pin(daemon.wait_frame(0, 60_000));
        assert!(
            tokio::time::timeout(Duration::from_millis(25), wait.as_mut())
                .await
                .is_err()
        );

        drop(output_tx);
        let error = frame_wait_error(wait).await;
        assert_eq!(error.category, AgentErrorCategory::Unavailable);
        assert!(error.message.contains("session ended"), "{}", error.message);

        consumer.await.expect("consume output");
    }

    // oracle: mutant a frame wait with no upper bound on its timeout
    // oracle: mutant a request dispatch that doesn't forward the timeout to the wait
    #[tokio::test]
    async fn wait_frame_rejects_a_timeout_over_the_cap() {
        let (daemon, ..) = active_rail_session(false);
        let request = Request::WaitFrame {
            after_frame: 0,
            timeout_ms: 60_001,
        };
        assert!(matches!(
            daemon.handle(request).await.response(),
            Response::Err(error) if error.category == AgentErrorCategory::InvalidRequest
        ));
    }

    // oracle: mutant a RAIL wait with no upper bound on its timeout
    // oracle: mutant a request dispatch that doesn't forward the RAIL wait's timeout
    #[tokio::test]
    async fn rail_wait_rejects_a_timeout_over_the_cap() {
        let (daemon, ..) = active_rail_session(false);
        let request = Request::RailWait {
            after_sequence: None,
            timeout_ms: 60_001,
        };
        assert!(matches!(
            daemon.handle(request).await.response(),
            Response::Err(error) if error.category == AgentErrorCategory::InvalidRequest
        ));
    }

    // oracle: mutant a RAIL wait that rejects a timeout at the cap
    #[tokio::test]
    async fn rail_wait_accepts_a_timeout_at_the_cap() {
        let (daemon, _, live, _) = active_rail_session(false);
        // An event is already recorded, so a wait that accepts the timeout answers at once.
        live.lock()
            .expect("session live state poisoned")
            .rail
            .record(RailEventKind::WindowingOrders { byte_count: 1 });
        let request = Request::RailWait {
            after_sequence: None,
            timeout_ms: 60_000,
        };
        assert!(matches!(
            daemon.handle(request).await.response(),
            Response::Ok(Payload::RailEvents(_))
        ));
    }

    // oracle: mutant a frame wait that waits with no session
    #[tokio::test]
    async fn wait_frame_without_a_session_is_unavailable() {
        let daemon = Daemon::with_overlay(PropertySet::new());
        // The wait asks for far longer than `frame_wait_error` allows, so only an immediate answer passes.
        let error = frame_wait_error(daemon.wait_frame(0, 60_000)).await;
        assert_eq!(error.category, AgentErrorCategory::Unavailable);
    }

    // oracle: mutant a status message that drops the host's Set Error Info description, which `ironrdp-agent session logoff` relies on
    #[tokio::test]
    async fn terminated_status_embeds_the_host_disconnect_description() {
        use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};

        let (daemon, _, live, rail_notify) = active_rail_session(false);
        let (output_tx, output_rx) = output_channel(1);
        let consumer = tokio::spawn(consume_output(
            output_rx,
            live,
            None,
            rail_notify,
            Arc::default(),
            Arc::new(AtomicU64::new(2)),
        ));
        let description = ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::LogoffByUser).description();
        output_tx
            .send(ironrdp_client::rdp::RdpOutputEvent::Terminated(Ok(
                ironrdp_session::GracefulDisconnectReason::Other(description.clone()),
            )))
            .await
            .expect("send graceful termination");
        drop(output_tx);
        consumer.await.expect("consume output");

        let Response::Ok(Payload::Status(status)) = daemon.status() else {
            panic!("expected status response");
        };
        assert_eq!(status.state, ConnState::Disconnected);
        let message = status.message.expect("graceful termination message");
        assert!(message.contains(&description), "{message}");
    }

    #[test]
    fn rail_launch_ids_do_not_repeat_after_a_session_reconnects() {
        let (daemon, mut input_rx, live, _) = active_rail_session(true);

        assert!(matches!(
            daemon.rail_execute(RailExecuteRequest {
                executable: "notepad.exe".to_owned(),
                working_directory: String::new(),
                arguments: String::new(),
                flags: 0,
            }),
            Response::Ok(Payload::RailLaunch(RailLaunchInfo { launch_id: 1, .. }))
        ));
        assert!(matches!(input_rx.try_recv(), Ok(RdpInputEvent::RailExecute(_))));
        live.lock().expect("session live state poisoned").rail = RailLedger::new(2, 1, None);

        assert!(matches!(
            daemon.rail_execute(RailExecuteRequest {
                executable: "wordpad.exe".to_owned(),
                working_directory: String::new(),
                arguments: String::new(),
                flags: 0,
            }),
            Response::Ok(Payload::RailLaunch(RailLaunchInfo { launch_id: 2, .. }))
        ));
    }

    #[test]
    fn rail_execute_rejects_terminal_sessions_without_queueing_input() {
        let (daemon, mut input_rx, live, _) = active_rail_session(true);
        live.lock().expect("session live state poisoned").state = ConnState::Failed;

        let response = daemon.rail_execute(RailExecuteRequest {
            executable: "notepad.exe".to_owned(),
            working_directory: String::new(),
            arguments: String::new(),
            flags: 0,
        });

        assert!(matches!(
            response,
            Response::Err(error) if error.message == "RAIL session is not accepting launch requests"
        ));
        assert!(matches!(input_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[test]
    fn rail_execute_rejects_desktop_sessions_without_queueing_input() {
        let (daemon, mut input_rx, _, _) = active_rail_session(false);

        let response = daemon.rail_execute(RailExecuteRequest {
            executable: "notepad.exe".to_owned(),
            working_directory: String::new(),
            arguments: String::new(),
            flags: 0,
        });

        assert!(matches!(response, Response::Err(error) if error.message == "RAIL is not enabled for this session"));
        assert!(matches!(input_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    // oracle: mutant window control that skips validation or sends a different RAIL PDU
    #[test]
    fn rail_window_control_sends_only_for_announced_windows() {
        use ironrdp_client::rail::RailInputEvent;
        use ironrdp_pdu::window::{WindowOrder, WindowOrderBody, WindowingOrder};
        use ironrdp_rail::pdu::{ActivatePdu, Rectangle as RailRectangle, SystemCommand, WindowMovePdu};

        let (daemon, mut input_rx, live, _) = active_rail_session(true);
        {
            let mut live = live.lock().expect("session live state poisoned");
            live.rail.handshake_complete = true;
            live.rail_desktop.apply_orders(&[WindowingOrder::Window(WindowOrder {
                window_id: 5,
                is_new: true,
                body: WindowOrderBody::State(Box::default()),
            })]);
        }
        assert!(matches!(
            daemon.rail_windows(),
            Response::Ok(Payload::RailWindows(list))
                if list.generation == 1 && list.windows.len() == 1 && list.windows[0].window_id == 5
        ));
        let control = |window_id, action| daemon.rail_window_control(RailWindowControlRequest { window_id, action });

        assert!(matches!(
            control(6, RailWindowAction::Activate),
            Response::Err(error) if error.message == "unknown RAIL window 0x00000006"
        ));
        assert!(matches!(
            control(5, RailWindowAction::SystemCommand(0x1234)),
            Response::Err(error) if error.category == AgentErrorCategory::InvalidRequest
        ));
        assert!(matches!(
            control(
                5,
                RailWindowAction::Move {
                    left: 100,
                    top: 10,
                    right: 100,
                    bottom: 50,
                }
            ),
            Response::Err(error) if error.category == AgentErrorCategory::InvalidRequest
        ));
        assert!(matches!(
            control(
                5,
                RailWindowAction::Move {
                    left: 10,
                    top: 50,
                    right: 100,
                    bottom: 20,
                }
            ),
            Response::Err(error) if error.category == AgentErrorCategory::InvalidRequest
        ));
        assert!(matches!(input_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));

        assert_eq!(control(5, RailWindowAction::Activate), Response::ok());
        assert!(matches!(
            input_rx.try_recv(),
            Ok(RdpInputEvent::Rail(RailInputEvent::Activate(ActivatePdu {
                window_id: 5,
                enabled: true,
            })))
        ));

        assert_eq!(
            control(
                5,
                RailWindowAction::Move {
                    left: -10,
                    top: 20,
                    right: 300,
                    bottom: 400,
                }
            ),
            Response::ok()
        );
        assert!(matches!(
            input_rx.try_recv(),
            Ok(RdpInputEvent::Rail(RailInputEvent::WindowMove(WindowMovePdu {
                window_id: 5,
                rectangle: RailRectangle {
                    left: -10,
                    top: 20,
                    right: 300,
                    bottom: 400,
                },
            })))
        ));

        assert_eq!(control(5, RailWindowAction::SystemCommand(0xF060)), Response::ok());
        assert!(matches!(
            input_rx.try_recv(),
            Ok(RdpInputEvent::Rail(RailInputEvent::SystemCommand(pdu)))
                if pdu.window_id == 5 && pdu.command == SystemCommand::Close
        ));
    }

    #[test]
    fn resize_without_session_reports_no_active_session() {
        let daemon = Daemon::with_overlay(PropertySet::new());

        assert_eq!(daemon.try_resize(1024, 768, 100), Err(ResizeError::NoSession));
        assert!(matches!(daemon.resize(1024, 768), Response::Err(error) if error.message == "no active session"));
    }

    #[test]
    fn daemon_options_default_to_strict_certificate_validation() {
        let strict = DaemonOptions::default();
        let insecure = DaemonOptions::default().with_certificate_check_skipped(true);

        assert_eq!(strict.certificate_validation(), CertificateValidation::Strict);
        assert_eq!(
            insecure.certificate_validation(),
            CertificateValidation::DangerouslyAcceptInvalidCertificate
        );
    }

    #[test]
    fn daemon_log_truncates_while_running() {
        use std::io::Write as _;

        let path = std::env::temp_dir().join(format!(
            "ironrdp-bounded-log-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos(),
        ));
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .expect("create test log");
        let mut log = BoundedLog { file, limit: 12 };
        log.write_all(b"1234567890").expect("first write");
        log.write_all(b"next").expect("rotate on next write");
        log.write_all(b"xxxxxxxxxxxxxxxx").expect("oversized write");
        log.write_all(b"ok").expect("rotate again");
        assert_eq!(std::fs::read(&path).expect("read log"), b"ok");
        drop(log);
        std::fs::remove_file(path).expect("remove test log");
    }

    #[test]
    fn gateway_property_set_requires_gateway_credentials() {
        let daemon = Daemon::with_overlay(PropertySet::new());
        let mut properties = PropertySet::new();
        properties.set_gateway_hostname("gateway.example:443");
        properties.set_gateway_usage_method(GatewayUsageMethod::UseAlways);

        assert!(matches!(
            daemon.connect(properties, None),
            Response::Err(error)
                if error.message
                    == "missing required fields: server address, username, password, gateway username, gateway password"
        ));
    }

    #[tokio::test]
    async fn avd_entra_property_set_builds_without_known_certificates_callback_conflict() {
        let daemon = Daemon::with_overlay(PropertySet::new());
        let mut properties = PropertySet::new();
        properties.insert("full address", "rdgateway-r1.wvd.microsoft.com");
        properties.set_gateway_hostname("127.0.0.1:1");
        properties.set_gateway_usage_method(GatewayUsageMethod::UseAlways);
        properties.insert("gatewaybrokeringtype", 1i64);
        properties.insert("enablerdsaadauth", 1i64);

        assert!(matches!(daemon.connect(properties, None), Response::Ok(_)));
        let _ = daemon.disconnect();
    }

    #[test]
    fn unicode_text_rejects_requests_that_exceed_the_bounded_queue_capacity() {
        let daemon = Daemon::with_overlay(PropertySet::new());
        let text = "x".repeat(MAX_UNICODE_TEXT_CHARS + 1);

        assert!(
            matches!(daemon.unicode_text(&text), Response::Err(error) if error.message == "text exceeds the 96-character limit")
        );
    }

    #[test]
    fn unicode_text_enqueues_ordered_utf16_events() {
        let (sender, mut receiver) = RdpInputSender::channel(2);
        let mut database = Database::new();

        assert_eq!(
            enqueue_unicode_text(&sender, &mut database, "A\u{1f600}"),
            Response::ok()
        );
        let first = match receiver.try_recv().expect("first character is enqueued") {
            RdpInputEvent::FastPath(events) => events,
            event => panic!("expected FastPath input, got {event:?}"),
        };
        assert_eq!(
            first.as_slice(),
            [
                FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0x0041),
                FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0x0041),
            ]
        );
        let second = match receiver.try_recv().expect("second character is enqueued") {
            RdpInputEvent::FastPath(events) => events,
            event => panic!("expected FastPath input, got {event:?}"),
        };
        assert_eq!(
            second.as_slice(),
            [
                FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0xD83D),
                FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0xDE00),
                FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0xD83D),
                FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0xDE00),
            ]
        );
        assert!(matches!(receiver.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[test]
    fn unicode_text_backpressure_enqueues_no_prefix_or_input_state() {
        let (sender, mut receiver) = RdpInputSender::channel(2);
        let mut database = Database::new();
        sender
            .try_send(RdpInputEvent::Resize {
                width: 1024,
                height: 768,
                scale_factor: 100,
                physical_size: None,
            })
            .expect("the first queue slot is available");

        assert!(matches!(
            enqueue_unicode_text(&sender, &mut database, "A\u{1f600}"),
            Response::Err(error) if error.message == "session input channel is unavailable"
        ));
        assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::Resize { .. })));
        assert!(matches!(receiver.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_eq!(
            database.apply([Operation::UnicodeKeyPressed('A')]).as_slice(),
            [FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0x0041)]
        );
    }

    #[test]
    fn shutdown_notification_stops_the_server() {
        let daemon = Daemon::with_overlay(PropertySet::new());
        let shutdown = daemon.shutdown_receiver();

        daemon.shutdown();

        assert!(shutdown.has_changed().expect("shutdown sender is live"));
    }

    #[test]
    fn rdpdr_drive_configuration_rejects_invalid_names_and_roots() {
        assert!(RdpdrDriveConfig::new(PathBuf::new(), "Data".to_owned()).is_err());
        assert!(RdpdrDriveConfig::new(PathBuf::from(r"C:\"), String::new()).is_err());
        assert!(RdpdrDriveConfig::new(PathBuf::from(r"C:\"), "too-long".to_owned()).is_err());
        assert!(RdpdrDriveConfig::new(PathBuf::from(r"C:\"), "data/".to_owned()).is_err());
        assert!(RdpdrDriveConfig::new(PathBuf::from(r"C:\"), "Data".to_owned()).is_ok());
    }

    // oracle: mutant accepting an invalid download destination at daemon startup.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn download_directory_is_validated_at_daemon_startup() {
        for path in [
            PathBuf::new(),
            PathBuf::from("relative"),
            PathBuf::from("/nonexistent-ircef-download-directory"),
            PathBuf::from("Cargo.toml"),
        ] {
            assert!(
                Daemon::with_options(
                    PropertySet::new(),
                    DaemonOptions::default().with_rdpdr_download_dir(Some(path)),
                )
                .is_err()
            );
        }
        let directory = std::env::current_dir().expect("directory");
        let daemon = Daemon::with_options(
            PropertySet::new(),
            DaemonOptions::default().with_rdpdr_download_dir(Some(directory)),
        )
        .expect("valid download directory");
        use ironrdp_client::rdp::RdpdrBackendFactory as _;
        let product = daemon
            .download_backend_factory
            .as_ref()
            .expect("factory")
            .build_rdpdr_backend()
            .expect("backend");
        assert_eq!(product.initial_drives().len(), 1);
        assert_eq!(product.initial_drives()[0].name(), "DL");
    }

    // oracle: mutant rejecting an explicitly configured Windows download directory.
    #[cfg(windows)]
    #[test]
    fn windows_download_directory_can_be_configured_at_daemon_startup() {
        let directory = std::env::temp_dir();
        Daemon::with_options(
            PropertySet::new(),
            DaemonOptions::default().with_rdpdr_download_dir(Some(directory)),
        )
        .expect("valid Windows download directory");
    }

    // oracle: mutant a guard that lets smartcard, printer, port or drive redirection through, or one compiled only on
    // Windows, so macOS and Linux log and ignore those requests. Keeping `DL` the only redirected device is this
    // daemon's isolation policy (README "Download directory"), which MS-RDPEFS leaves to the client.
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    #[test]
    fn download_connections_reject_other_device_redirection() {
        #[cfg(windows)]
        let directory = std::env::temp_dir();
        #[cfg(not(windows))]
        let directory = std::env::current_dir().expect("directory");
        let daemon = Daemon::with_options(
            PropertySet::new(),
            DaemonOptions::default().with_rdpdr_download_dir(Some(directory)),
        )
        .expect("valid download directory");
        let mut properties = PropertySet::new();
        properties.insert("full address", "127.0.0.1:3389");
        properties.insert("username", "alice");
        properties.set_clear_text_password("secret");
        assert!(daemon.prepare_connect(properties.clone()).is_ok());

        let mut printers = properties.clone();
        printers.set_redirect_printers(true);
        let mut ports = properties.clone();
        ports.set_redirect_com_ports(true);
        let mut smartcard = properties.clone();
        smartcard.set_enable_smartcard(true);
        let mut drives = properties;
        drives.set_drives_to_redirect("*");
        for (case, requested) in [
            ("smartcard", smartcard),
            ("printer", printers),
            ("port", ports),
            ("drive", drives),
        ] {
            assert!(
                daemon.prepare_connect(requested).is_err(),
                "{case} redirection must be refused"
            );
        }
    }

    // oracle: mutant combining a download directory with startup drives; checked before the directory is opened.
    #[cfg(windows)]
    #[test]
    fn download_directory_rejects_startup_drives() {
        let drive = RdpdrDriveConfig::new(system_volume_root(), "System".to_owned()).expect("valid drive");
        let options = DaemonOptions::default()
            .with_rdpdr_download_dir(Some(PathBuf::from(r"Z:\not-opened")))
            .with_rdpdr_drives(vec![drive]);
        let error = Daemon::with_options(PropertySet::new(), options)
            .err()
            .expect("drives refused");
        assert_eq!(error.to_string(), DOWNLOAD_COMBINATION_ERROR);
    }

    // oracle: mutant combining a download directory with startup smartcard redirection; checked before the directory
    // is opened.
    #[test]
    fn download_directory_rejects_startup_smartcard() {
        let options = DaemonOptions::default()
            .with_rdpdr_download_dir(Some(std::env::current_dir().expect("directory").join("not-opened")))
            .with_smartcard(true);
        let error = Daemon::with_options(PropertySet::new(), options)
            .err()
            .expect("smartcard refused");
        assert_eq!(error.to_string(), DOWNLOAD_COMBINATION_ERROR);
    }

    #[cfg(windows)]
    fn system_volume_root() -> PathBuf {
        let system_drive = std::env::var("SystemDrive").expect("SystemDrive is set on Windows");
        PathBuf::from(format!(r"{system_drive}\"))
    }

    #[cfg(windows)]
    #[test]
    fn rdpdr_daemon_constructs_a_factory_for_a_volume_root() {
        let drive = RdpdrDriveConfig::new(system_volume_root(), "System".to_owned()).expect("valid drive");
        let daemon = Daemon::with_rdpdr_drives(PropertySet::new(), vec![drive]).expect("valid daemon options");

        assert!(daemon.rdpdr_backend_factory.is_some());
        assert!(!daemon.rdpdr_backend_factory.as_ref().expect("factory").smartcard());
    }

    #[cfg(windows)]
    #[test]
    fn smartcard_daemon_constructs_a_factory_without_drives() {
        let daemon = Daemon::with_options(PropertySet::new(), DaemonOptions::default().with_smartcard(true))
            .expect("valid daemon options");

        assert!(daemon.smartcard_default);
        let factory = daemon.rdpdr_backend_factory.as_ref().expect("smartcard factory");
        assert!(factory.smartcard());
        assert!(factory.initial_drives().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn smartcard_overlay_enables_factory_at_startup() {
        use ironrdp_cfg::PropertySetExt as _;

        let mut overlay = PropertySet::new();
        overlay.set_enable_smartcard(true);
        let daemon = Daemon::with_options(overlay, DaemonOptions::default()).expect("valid daemon options");

        assert!(daemon.smartcard_default);
        assert!(daemon.rdpdr_backend_factory.as_ref().expect("factory").smartcard());
    }

    #[cfg(windows)]
    #[test]
    fn resolve_rdpdr_factory_creates_smartcard_only_on_demand() {
        let factory = super::resolve_rdpdr_factory(None, true, false, false)
            .expect("smartcard-only factory")
            .expect("factory present");
        assert!(factory.smartcard());
        assert!(!factory.default_printer());
        assert!(factory.initial_drives().is_empty());
        assert!(
            super::resolve_rdpdr_factory(None, false, false, false)
                .expect("no factory")
                .is_none()
        );
        assert!(
            super::resolve_rdpdr_factory(Some(&factory), false, false, false)
                .expect("disable smartcard-only")
                .is_none()
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_rdpdr_factory_creates_printer_only_on_demand() {
        let factory = super::resolve_rdpdr_factory(None, false, true, false)
            .expect("printer-only factory")
            .expect("factory present");
        assert!(factory.default_printer());
        assert!(!factory.smartcard());
        assert!(factory.initial_drives().is_empty());
        assert!(
            super::resolve_rdpdr_factory(Some(&factory), false, false, false)
                .expect("disable printer-only")
                .is_none()
        );
        assert!(
            !super::resolve_rdpdr_factory(Some(&factory), true, false, false)
                .expect("smartcard without printer")
                .expect("factory present")
                .default_printer()
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_rdpdr_factory_creates_port_only_on_demand() {
        let factory = super::resolve_rdpdr_factory(None, false, false, true)
            .expect("port-only factory")
            .expect("factory present");
        assert_eq!(
            factory.port_redirection(),
            &ironrdp_rdpdr_native::WindowsPortRedirection::all()
        );
        assert!(!factory.smartcard());
        assert!(!factory.default_printer());
        assert!(
            !super::resolve_rdpdr_factory(Some(&factory), true, false, false)
                .expect("smartcard without ports")
                .expect("factory present")
                .port_redirection()
                .is_enabled()
        );
    }

    #[cfg(windows)]
    #[test]
    fn rdpdr_daemon_rejects_duplicate_names_and_roots() {
        let root = system_volume_root();
        let duplicate_name = Daemon::with_rdpdr_drives(
            PropertySet::new(),
            vec![
                RdpdrDriveConfig::new(root.clone(), "System".to_owned()).expect("valid drive"),
                RdpdrDriveConfig::new(root.clone(), "system".to_owned()).expect("valid drive"),
            ],
        );
        assert!(matches!(duplicate_name, Err(error) if error.to_string() == "rdpdr drive names must be unique"));

        let duplicate_root = Daemon::with_rdpdr_drives(
            PropertySet::new(),
            vec![
                RdpdrDriveConfig::new(root.clone(), "System".to_owned()).expect("valid drive"),
                RdpdrDriveConfig::new(root, "Data".to_owned()).expect("valid drive"),
            ],
        );
        assert!(matches!(duplicate_root, Err(error) if error.to_string() == "rdpdr volume roots must be unique"));
    }

    #[cfg(windows)]
    #[test]
    fn rdpdr_daemon_rejects_non_root_directories() {
        let drive = RdpdrDriveConfig::new(std::env::current_dir().expect("current directory"), "Data".to_owned())
            .expect("non-empty drive config");

        let result = Daemon::with_rdpdr_drives(PropertySet::new(), vec![drive]);

        assert!(matches!(result, Err(error) if error.to_string() == "rdpdr volume root must use the X:\\ form"));
    }

    #[cfg(windows)]
    #[test]
    fn rdpdr_daemon_rejects_noncanonical_volume_root_spellings() {
        for root in ["C:/", r"C:\.", r"\\?\C:\"] {
            let drive = RdpdrDriveConfig::new(PathBuf::from(root), "Data".to_owned()).expect("non-empty drive config");

            let result = Daemon::with_rdpdr_drives(PropertySet::new(), vec![drive]);

            assert!(matches!(
                result,
                Err(error) if error.to_string() == "rdpdr volume root must use the X:\\ form"
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_fetch_does_not_clobber_a_fetch_started_after_it() {
        // Regression test for the race the stream_id guard in `clipboard_get_file`'s timeout
        // path closes: a session transition (`connect`) can clear a stuck fetch's slot out from
        // under a still-sleeping waiter, a new call can then start a fresh fetch in that slot,
        // and the original waiter's own deadline must not clobber that unrelated fetch when it
        // finally elapses.
        let (daemon, _input_rx, _live, _rail_notify) = active_rail_session(true);
        {
            let mut clipboard = daemon.clipboard.lock().expect("clipboard state poisoned");
            clipboard.negotiated_capabilities = ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED;
            clipboard.remote = Some(crate::clipboard::ClipboardContent::Files(vec![
                FileDescriptor::new("a.bin").with_file_size(10),
            ]));
        }

        let daemon = Arc::new(daemon);
        let fetch_a = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            async move { daemon.clipboard_get_file(0).await }
        });

        // Let fetch_a register itself (stream_id 1, the first one `ClipboardState::default`
        // hands out) before simulating the session transition.
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        {
            let clipboard = daemon.clipboard.lock().expect("clipboard state poisoned");
            assert_eq!(
                clipboard.active_fetch.as_ref().map(ChunkedFetch::stream_id),
                Some(1),
                "fetch_a should have registered its fetch by now"
            );
        }

        // Simulate `connect`'s reset (clearing fetch_a's slot without resolving it) immediately
        // followed by a second, unrelated call starting a fresh fetch in the same slot: what
        // matters for this test is that a *different* stream_id now occupies the slot.
        {
            let mut clipboard = daemon.clipboard.lock().expect("clipboard state poisoned");
            clipboard.active_fetch = Some(ChunkedFetch::new_with_size_query(99, 0, 4096, None, u64::MAX));
            clipboard.active_fetch_lock_id = None;
            clipboard.active_fetch_result = None;
            clipboard.active_fetch_result_stream_id = None;
        }

        // Push past fetch_a's 60s deadline; nothing ever answers its FileContentsRequest, so it
        // times out.
        tokio::time::advance(Duration::from_secs(61)).await;
        let response = fetch_a.await.expect("fetch_a task did not panic");
        assert!(matches!(
            response,
            Response::Err(err) if err.message.contains("timed out")
        ));

        // The unrelated fetch (stream_id 99) must still be there: fetch_a's stale timeout must
        // not have cleared it.
        let clipboard = daemon.clipboard.lock().expect("clipboard state poisoned");
        assert_eq!(
            clipboard.active_fetch.as_ref().map(ChunkedFetch::stream_id),
            Some(99),
            "fetch_a's timeout must not clobber a fetch it does not own"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stale_waiter_does_not_consume_a_later_fetch_result() {
        // Regression test for the `active_fetch_result_stream_id` guard: an aborted fetch clears
        // `active_fetch` in the same step it sets `active_fetch_result`, so a later, unrelated
        // fetch can start and finish in the same slot before the first call's own waiter is
        // scheduled to consume it. Without the guard, `take_finished_fetch_result` would hand
        // fetch_a a completion meant for fetch_b, and fetch_b would then block out its own
        // timeout for a result that was already taken out from under it.
        let (daemon, _input_rx, _live, _rail_notify) = active_rail_session(true);
        {
            let mut clipboard = daemon.clipboard.lock().expect("clipboard state poisoned");
            clipboard.negotiated_capabilities = ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED;
            clipboard.remote = Some(crate::clipboard::ClipboardContent::Files(vec![
                FileDescriptor::new("a.bin").with_file_size(10),
            ]));
        }

        let daemon = Arc::new(daemon);
        let fetch_a = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            async move { daemon.clipboard_get_file(0).await }
        });
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        {
            let clipboard = daemon.clipboard.lock().expect("clipboard state poisoned");
            assert_eq!(
                clipboard.active_fetch.as_ref().map(ChunkedFetch::stream_id),
                Some(1),
                "fetch_a should have registered its fetch by now"
            );
        }

        let notify = {
            let guard = daemon.state.lock().expect("daemon state poisoned");
            Arc::clone(&guard.as_ref().expect("session installed").clipboard_file_notify)
        };

        // Simulate fetch_a's fetch being aborted and, before fetch_a's task ever gets scheduled
        // to react, a second, unrelated fetch (stream_id 99) starting and completing in the same
        // slot. A zero-size fetch starts already `Complete`, matching what a real completed fetch
        // looks like from `take_finished_fetch_result`'s perspective.
        {
            let mut clipboard = daemon.clipboard.lock().expect("clipboard state poisoned");
            clipboard.active_fetch = Some(ChunkedFetch::new(99, 1, 0, 4096, None, u64::MAX));
            clipboard.active_fetch_lock_id = None;
            clipboard.active_fetch_result = Some(ChunkedFetchProgress::Complete);
            clipboard.active_fetch_result_stream_id = Some(99);
        }
        notify.notify_waiters();
        tokio::task::yield_now().await;

        assert!(
            !fetch_a.is_finished(),
            "fetch_a must not have consumed fetch_b's result"
        );
        {
            let clipboard = daemon.clipboard.lock().expect("clipboard state poisoned");
            assert_eq!(
                clipboard.active_fetch.as_ref().map(ChunkedFetch::stream_id),
                Some(99),
                "fetch_b's still-unconsumed result must remain in the slot"
            );
            assert!(matches!(
                clipboard.active_fetch_result,
                Some(ChunkedFetchProgress::Complete)
            ));
        }

        // fetch_a eventually times out on its own; fetch_b's result is untouched by that timeout
        // (already covered by `timed_out_fetch_does_not_clobber_a_fetch_started_after_it`), and a
        // real caller for stream_id 99 would still find its own result intact.
        tokio::time::advance(Duration::from_secs(61)).await;
        let response = fetch_a.await.expect("fetch_a task did not panic");
        assert!(matches!(
            response,
            Response::Err(err) if err.message.contains("timed out")
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn steady_progress_beyond_the_total_timeout_does_not_time_out() {
        // Regression test for the idle-vs-total-transfer timeout fix: a fetch that keeps making
        // progress at intervals under FETCH_TIMEOUT must not time out just because the *total*
        // elapsed time exceeds FETCH_TIMEOUT, since each individual chunk is arriving well within
        // its own allowance (matching `Cliprdr`'s per-request `transfer_timeout` semantics).
        let (daemon, _input_rx, _live, _rail_notify) = active_rail_session(true);
        {
            let mut clipboard = daemon.clipboard.lock().expect("clipboard state poisoned");
            clipboard.negotiated_capabilities = ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED;
            clipboard.remote = Some(crate::clipboard::ClipboardContent::Files(vec![
                FileDescriptor::new("a.bin").with_file_size(10),
            ]));
        }

        let notify = {
            let guard = daemon.state.lock().expect("daemon state poisoned");
            Arc::clone(&guard.as_ref().expect("session installed").clipboard_file_notify)
        };

        let daemon = Arc::new(daemon);
        let fetch = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            async move { daemon.clipboard_get_file(0).await }
        });
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;

        // Two progress notifications 50s apart (100s cumulative, well past the old fixed 60s
        // deadline), neither leaving a 60s idle gap.
        for _ in 0..2 {
            tokio::time::advance(Duration::from_secs(50)).await;
            notify.notify_waiters();
            tokio::task::yield_now().await;
        }
        assert!(
            !fetch.is_finished(),
            "steady sub-60s progress must not have timed out the fetch"
        );

        // A genuine 60s idle gap (no further notify) still times it out.
        tokio::time::advance(Duration::from_secs(61)).await;
        let response = fetch.await.expect("fetch task did not panic");
        assert!(matches!(
            response,
            Response::Err(err) if err.message.contains("timed out")
        ));
    }

    /// Feeds `events` through the output consumer and returns what the daemon then reports about the session.
    async fn session_info_after(
        daemon: &Daemon,
        live: &Arc<Mutex<Live>>,
        events: Vec<ironrdp_client::rdp::RdpOutputEvent>,
    ) -> crate::ipc::SessionInfo {
        let (output_tx, output_rx) = output_channel(events.len().max(1));
        for event in events {
            output_tx.send(event).await.expect("send output event");
        }
        drop(output_tx);
        consume_output(
            output_rx,
            Arc::clone(live),
            None,
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(AtomicU64::new(2)),
        )
        .await;
        let Response::Ok(Payload::SessionInfo(info)) = daemon.session_info() else {
            panic!("expected session info response");
        };
        info
    }

    // oracle: mutant an output consumer that drops a fact the server reported, or keeps one across a redirection
    // oracle: mutant an output consumer that keeps the first report of a fact rather than the latest
    #[tokio::test]
    async fn session_info_reports_what_the_server_sent_until_a_redirection() {
        use ironrdp_client::rdp::RdpOutputEvent;
        use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
        use ironrdp_pdu::rdp::session_info::{
            LogonErrorNotificationData, LogonErrorNotificationDataErrorCode, LogonErrorNotificationType,
            LogonErrorsInfo,
        };

        use crate::ipc::{LogonErrorInfo, MonitorInfo, NetworkCharacteristicsInfo, SessionInfo};

        let (daemon, _, live, _) = active_rail_session(false);
        assert_eq!(
            session_info_after(&daemon, &live, Vec::new()).await,
            SessionInfo::default()
        );

        let reported = session_info_after(
            &daemon,
            &live,
            vec![
                RdpOutputEvent::RemoteSessionId(2),
                RdpOutputEvent::LoginComplete,
                RdpOutputEvent::NetworkCharacteristics {
                    base_rtt_ms: Some(3),
                    bandwidth_kbps: None,
                    average_rtt_ms: 4,
                },
                RdpOutputEvent::MonitorLayout(vec![
                    Monitor {
                        left: 0,
                        top: 0,
                        right: 1919,
                        bottom: 1079,
                        flags: MonitorFlags::PRIMARY,
                    },
                    Monitor {
                        left: -1280,
                        top: 0,
                        right: -1,
                        bottom: 1023,
                        flags: MonitorFlags::empty(),
                    },
                ]),
                RdpOutputEvent::LogonError(LogonErrorsInfo {
                    error_type: LogonErrorNotificationType::NtStatus(0xC000_006D),
                    error_data: LogonErrorNotificationData::ErrorCode(LogonErrorNotificationDataErrorCode::FailedOther),
                }),
            ],
        )
        .await;
        assert_eq!(
            reported,
            SessionInfo {
                remote_session_id: Some(2),
                logon_complete: true,
                network: Some(NetworkCharacteristicsInfo {
                    base_rtt_ms: Some(3),
                    bandwidth_kbps: None,
                    average_rtt_ms: 4,
                }),
                monitors: vec![
                    MonitorInfo {
                        left: 0,
                        top: 0,
                        right: 1919,
                        bottom: 1079,
                        primary: true,
                    },
                    MonitorInfo {
                        left: -1280,
                        top: 0,
                        right: -1,
                        bottom: 1023,
                        primary: false,
                    },
                ],
                // oracle: spec MS-RDPBCGR §2.2.10.1.1.4.1.1
                logon_error: Some(LogonErrorInfo {
                    notification_type: 0xC000_006D,
                    notification_data: 0x0000_0002, // LOGON_FAILED_OTHER
                }),
            }
        );

        // A fact the server reports again replaces the earlier report.
        let rereported = session_info_after(
            &daemon,
            &live,
            vec![
                RdpOutputEvent::NetworkCharacteristics {
                    base_rtt_ms: None,
                    bandwidth_kbps: Some(10_000),
                    average_rtt_ms: 7,
                },
                RdpOutputEvent::MonitorLayout(vec![Monitor {
                    left: 0,
                    top: 0,
                    right: 1279,
                    bottom: 1023,
                    flags: MonitorFlags::PRIMARY,
                }]),
                RdpOutputEvent::LogonError(LogonErrorsInfo {
                    error_type: LogonErrorNotificationType::SessionTerminate,
                    error_data: LogonErrorNotificationData::SessionId(2),
                }),
            ],
        )
        .await;
        assert_eq!(
            rereported,
            SessionInfo {
                remote_session_id: Some(2),
                logon_complete: true,
                // The second result leaves out the base RTT, so the one the first reported still stands.
                network: Some(NetworkCharacteristicsInfo {
                    base_rtt_ms: Some(3),
                    bandwidth_kbps: Some(10_000),
                    average_rtt_ms: 7,
                }),
                monitors: vec![MonitorInfo {
                    left: 0,
                    top: 0,
                    right: 1279,
                    bottom: 1023,
                    primary: true,
                }],
                // oracle: spec MS-RDPBCGR §2.2.10.1.1.4.1.1
                logon_error: Some(LogonErrorInfo {
                    notification_type: 0xFFFF_FFFD, // LOGON_MSG_SESSION_TERMINATE
                    notification_data: 2,
                }),
            }
        );

        let redirected = session_info_after(
            &daemon,
            &live,
            vec![RdpOutputEvent::ServerRedirected {
                target: "target.example:3389".to_owned(),
            }],
        )
        .await;
        assert_eq!(redirected, SessionInfo::default());
    }

    // oracle: mutant an output consumer that clears the session facts on an automatic reconnect
    #[tokio::test]
    async fn session_info_survives_an_auto_reconnect() {
        use ironrdp_client::rdp::RdpOutputEvent;

        let (daemon, _, live, _) = active_rail_session(false);
        let reported = session_info_after(
            &daemon,
            &live,
            vec![RdpOutputEvent::RemoteSessionId(2), RdpOutputEvent::LoginComplete],
        )
        .await;
        assert_eq!(reported.remote_session_id, Some(2));

        let (response, _decision) = tokio::sync::oneshot::channel();
        let reconnected = session_info_after(
            &daemon,
            &live,
            vec![
                RdpOutputEvent::AutoReconnecting {
                    disconnect_reason: 0,
                    attempt: 1,
                    maximum_attempts: 3,
                    response,
                },
                RdpOutputEvent::AutoReconnected,
            ],
        )
        .await;
        assert_eq!(reconnected, reported);
    }

    // oracle: mutant an output consumer that keeps the session facts across a resize fallback's new connection
    #[tokio::test]
    async fn session_info_is_cleared_by_a_resize_fallback() {
        use ironrdp_client::rdp::{DisplayResizeFallbackReason, RdpOutputEvent};

        let (daemon, _, live, _) = active_rail_session(false);
        let cleared = session_info_after(
            &daemon,
            &live,
            vec![
                RdpOutputEvent::RemoteSessionId(2),
                RdpOutputEvent::LoginComplete,
                RdpOutputEvent::DisplayResizeFallback(DisplayResizeFallbackReason::CapabilitiesTimedOut),
            ],
        )
        .await;
        assert_eq!(cleared, crate::ipc::SessionInfo::default());
    }

    // oracle: mutant an output consumer whose network fact a result without a bandwidth replaces whole
    #[tokio::test]
    async fn session_info_keeps_the_bandwidth_a_later_rtt_only_result_leaves_out() {
        use ironrdp_client::rdp::RdpOutputEvent;

        let (daemon, _, live, _) = active_rail_session(false);
        let reported = session_info_after(
            &daemon,
            &live,
            vec![
                RdpOutputEvent::NetworkCharacteristics {
                    base_rtt_ms: Some(3),
                    bandwidth_kbps: Some(10_000),
                    average_rtt_ms: 4,
                },
                RdpOutputEvent::NetworkCharacteristics {
                    base_rtt_ms: Some(2),
                    bandwidth_kbps: None,
                    average_rtt_ms: 5,
                },
            ],
        )
        .await;
        let network = crate::ipc::NetworkCharacteristicsInfo {
            base_rtt_ms: Some(2),
            bandwidth_kbps: Some(10_000),
            average_rtt_ms: 5,
        };
        assert_eq!(reported.network, Some(network));
    }

    // oracle: mutant an output consumer that restores the redirecting server's facts when a reconnect is redirected
    #[tokio::test]
    async fn session_info_is_cleared_by_a_redirect_during_a_reconnect() {
        use ironrdp_client::rdp::RdpOutputEvent;

        let (daemon, _, live, _) = active_rail_session(false);
        let (response, _decision) = tokio::sync::oneshot::channel();
        let redirected = session_info_after(
            &daemon,
            &live,
            vec![
                RdpOutputEvent::AutoReconnecting {
                    disconnect_reason: 0,
                    attempt: 1,
                    maximum_attempts: 3,
                    response,
                },
                RdpOutputEvent::RemoteSessionId(3),
                RdpOutputEvent::ServerRedirected {
                    target: "target.example:3389".to_owned(),
                },
                RdpOutputEvent::Connected,
            ],
        )
        .await;
        assert_eq!(redirected, crate::ipc::SessionInfo::default());
    }

    // oracle: mutant an output consumer that restores the facts from before a resize fallback during a reconnect
    #[tokio::test]
    async fn session_info_is_cleared_by_a_resize_fallback_during_a_reconnect() {
        use ironrdp_client::rdp::{DisplayResizeFallbackReason, RdpOutputEvent};

        let (daemon, _, live, _) = active_rail_session(false);
        let (response, _decision) = tokio::sync::oneshot::channel();
        let cleared = session_info_after(
            &daemon,
            &live,
            vec![
                RdpOutputEvent::AutoReconnecting {
                    disconnect_reason: 0,
                    attempt: 1,
                    maximum_attempts: 3,
                    response,
                },
                RdpOutputEvent::RemoteSessionId(3),
                RdpOutputEvent::DisplayResizeFallback(DisplayResizeFallbackReason::CapabilitiesTimedOut),
                RdpOutputEvent::Connected,
            ],
        )
        .await;
        assert_eq!(cleared, crate::ipc::SessionInfo::default());
    }

    // oracle: mutant an output consumer that still tracks a reconnect the server accepted
    #[tokio::test]
    async fn session_info_survives_a_connected_after_an_accepted_reconnect() {
        use ironrdp_client::rdp::RdpOutputEvent;

        let (daemon, _, live, _) = active_rail_session(false);
        let (response, _decision) = tokio::sync::oneshot::channel();
        let reported = session_info_after(
            &daemon,
            &live,
            vec![
                RdpOutputEvent::RemoteSessionId(2),
                RdpOutputEvent::LoginComplete,
                RdpOutputEvent::AutoReconnecting {
                    disconnect_reason: 0,
                    attempt: 1,
                    maximum_attempts: 3,
                    response,
                },
                RdpOutputEvent::AutoReconnected,
                RdpOutputEvent::Connected,
            ],
        )
        .await;
        assert_eq!(
            reported,
            crate::ipc::SessionInfo {
                remote_session_id: Some(2),
                logon_complete: true,
                ..crate::ipc::SessionInfo::default()
            }
        );
    }

    // oracle: mutant an output consumer that keeps the earlier session's facts after the server rejects the cookie
    // oracle: mutant an output consumer that clears what the rejected reconnect's new connection reported
    #[tokio::test]
    async fn session_info_after_a_rejected_reconnect_keeps_only_what_the_new_connection_reported() {
        use ironrdp_client::rdp::RdpOutputEvent;

        let (daemon, _, live, _) = active_rail_session(false);
        let (response, _decision) = tokio::sync::oneshot::channel();
        let fresh_logon = session_info_after(
            &daemon,
            &live,
            vec![
                RdpOutputEvent::RemoteSessionId(2),
                RdpOutputEvent::LoginComplete,
                RdpOutputEvent::AutoReconnecting {
                    disconnect_reason: 0,
                    attempt: 1,
                    maximum_attempts: 3,
                    response,
                },
                RdpOutputEvent::NetworkCharacteristics {
                    base_rtt_ms: Some(4),
                    bandwidth_kbps: None,
                    average_rtt_ms: 5,
                },
                // The client sends `Connected` instead of `AutoReconnected` when the server rejected the cookie.
                RdpOutputEvent::Connected,
            ],
        )
        .await;
        let network = crate::ipc::NetworkCharacteristicsInfo {
            base_rtt_ms: Some(4),
            bandwidth_kbps: None,
            average_rtt_ms: 5,
        };
        assert_eq!(
            fresh_logon,
            crate::ipc::SessionInfo {
                network: Some(network),
                ..crate::ipc::SessionInfo::default()
            }
        );
    }

    // oracle: mutant a Daemon::connect path that hardcodes pointer_software_rendering instead of forwarding DaemonOptions
    #[test]
    fn daemon_connect_config_applies_pointer_software_rendering_option() {
        let mut properties = PropertySet::new();
        properties.insert("full address", "127.0.0.1:3389");
        properties.insert("username", "alice");
        properties.set_clear_text_password("secret");

        let default_daemon =
            Daemon::with_options(PropertySet::new(), DaemonOptions::default()).expect("valid default daemon options");
        let default_prepared = default_daemon
            .prepare_connect(properties.clone())
            .expect("default connect config builds");
        assert!(default_prepared.config.connector().pointer_software_rendering);

        let hardware_cursor_daemon = Daemon::with_options(
            PropertySet::new(),
            DaemonOptions::default().with_pointer_software_rendering(false),
        )
        .expect("valid hardware-cursor daemon options");
        let hardware_cursor_prepared = hardware_cursor_daemon
            .prepare_connect(properties)
            .expect("hardware-cursor connect config builds");
        assert!(!hardware_cursor_prepared.config.connector().pointer_software_rendering);
    }

    // oracle: mutant a Daemon::current_cursor that fails to report the default state when no session exists
    #[test]
    fn current_cursor_without_session_is_default() {
        let daemon = Daemon::with_overlay(PropertySet::new());
        assert_eq!(daemon.current_cursor(), (0, PointerState::Default));
    }

    // oracle: mutant an output consumer that drops pointer updates, fails to advance generation on change, or churns generation on unchanged cursor state
    #[tokio::test]
    async fn pointer_events_update_current_cursor_deduplicate_and_notify() {
        use ironrdp_client::rdp::RdpOutputEvent;
        use ironrdp_graphics::pointer::DecodedPointer;

        let (daemon, _input_rx, live, rail_notify) = active_rail_session(false);
        let (notify_tx, mut notify_rx) = mpsc::channel(1);
        let (output_tx, output_rx) = output_channel(4);

        let consumer = tokio::spawn(consume_output(
            output_rx,
            Arc::clone(&live),
            Some(notify_tx),
            rail_notify,
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(AtomicU64::new(2)),
        ));

        let (g0, state0) = daemon.current_cursor();
        assert_eq!(state0, PointerState::Default);

        // Repeating Default while already Default must not advance cursor_generation.
        output_tx
            .send(RdpOutputEvent::PointerDefault)
            .await
            .expect("send redundant pointer default");
        assert_eq!(notify_rx.recv().await, Some(()));
        assert_eq!(daemon.current_cursor(), (g0, PointerState::Default));

        let rgba = vec![
            0xFF, 0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0x80, 0x00, 0x00, 0xFF, 0x40, 0xFF, 0xFF, 0xFF, 0x00,
        ];
        let expected_bitmap = PointerState::Bitmap(PointerBitmap {
            width: 2,
            height: 2,
            hotspot_x: 1,
            hotspot_y: 0,
            rgba: rgba.clone(),
        });
        output_tx
            .send(RdpOutputEvent::PointerBitmap(Arc::new(DecodedPointer {
                width: 2,
                height: 2,
                hotspot_x: 1,
                hotspot_y: 0,
                bitmap_data: rgba.clone(),
            })))
            .await
            .expect("send pointer bitmap");
        assert_eq!(notify_rx.recv().await, Some(()));
        let (g1, state1) = daemon.current_cursor();
        assert!(g0 < g1);
        assert_eq!(state1, expected_bitmap);

        // Repeating an identical bitmap must not advance cursor_generation.
        output_tx
            .send(RdpOutputEvent::PointerBitmap(Arc::new(DecodedPointer {
                width: 2,
                height: 2,
                hotspot_x: 1,
                hotspot_y: 0,
                bitmap_data: rgba,
            })))
            .await
            .expect("send identical pointer bitmap");
        assert_eq!(notify_rx.recv().await, Some(()));
        assert_eq!(daemon.current_cursor(), (g1, expected_bitmap));

        output_tx
            .send(RdpOutputEvent::PointerHidden)
            .await
            .expect("send pointer hidden");
        assert_eq!(notify_rx.recv().await, Some(()));
        let (g2, state2) = daemon.current_cursor();
        assert!(g1 < g2);
        assert_eq!(state2, PointerState::Hidden);

        // Repeating Hidden while already Hidden must not advance cursor_generation.
        output_tx
            .send(RdpOutputEvent::PointerHidden)
            .await
            .expect("send redundant pointer hidden");
        assert_eq!(notify_rx.recv().await, Some(()));
        assert_eq!(daemon.current_cursor(), (g2, PointerState::Hidden));

        output_tx
            .send(RdpOutputEvent::PointerDefault)
            .await
            .expect("send pointer default");
        assert_eq!(notify_rx.recv().await, Some(()));
        let (g3, state3) = daemon.current_cursor();
        assert!(g2 < g3);
        assert_eq!(state3, PointerState::Default);

        // Channel close when cursor is already Default must not bump generation.
        drop(output_tx);
        consumer.await.expect("consume output");
        assert_eq!(daemon.current_cursor(), (g3, PointerState::Default));
    }

    // oracle: mutant a disconnect path that notifies on no-op default reset or lets in-flight pointer updates overwrite shutdown reset
    #[tokio::test]
    async fn disconnect_resets_cursor_idempotently_and_rejects_subsequent_pointer_updates() {
        use ironrdp_client::rdp::RdpOutputEvent;
        use ironrdp_graphics::pointer::DecodedPointer;

        // Disconnecting while cursor is already Default must not bump generation or notify.
        let (daemon_default, _input_rx, _live, _rail_notify) = active_rail_session(false);
        let (notify_tx, mut notify_rx) = mpsc::channel(1);
        let daemon_default = daemon_default.with_notification(notify_tx);
        let (g0, _) = daemon_default.current_cursor();
        assert!(daemon_default.disconnect().is_ok());
        assert_eq!(daemon_default.current_cursor(), (g0, PointerState::Default));
        assert!(matches!(notify_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));

        // Disconnecting with a non-default cursor resets it, notifies, and ignores pending pointer updates.
        let (daemon, _input_rx, live, rail_notify) = active_rail_session(false);
        let (notify_tx, mut notify_rx) = mpsc::channel(1);
        let daemon = daemon.with_notification(notify_tx.clone());
        {
            let mut guard = live.lock().expect("session live state poisoned");
            assert!(guard.set_cursor(PointerState::Hidden));
        }
        let (before_disconnect, state_before) = daemon.current_cursor();
        assert_eq!(state_before, PointerState::Hidden);

        assert!(daemon.disconnect().is_ok());
        let (after_disconnect, state_after) = daemon.current_cursor();
        assert!(before_disconnect < after_disconnect);
        assert_eq!(state_after, PointerState::Default);
        assert_eq!(notify_rx.try_recv(), Ok(()));

        // Queue an in-flight frame and pointer appearance while shutting down; consume_output must
        // keep cursor_closed and reject the pointer appearance even if a frame arrives first.
        let (output_tx, output_rx) = output_channel(4);
        output_tx
            .send(frame_event())
            .await
            .expect("queue in-flight frame during disconnect");
        output_tx
            .send(RdpOutputEvent::PointerBitmap(Arc::new(DecodedPointer {
                width: 1,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
                bitmap_data: vec![0xFF, 0x00, 0x00, 0xFF],
            })))
            .await
            .expect("queue pointer bitmap during disconnect");
        drop(output_tx);
        consume_output(
            output_rx,
            Arc::clone(&live),
            Some(notify_tx),
            rail_notify,
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(AtomicU64::new(2)),
        )
        .await;
        assert_eq!(daemon.current_cursor(), (after_disconnect, PointerState::Default));
    }

    // oracle: mutant a cursor reset path that misses a boundary event or lets a pre-boundary queued pointer appearance restore the old cursor
    #[tokio::test]
    async fn cursor_resets_across_connection_and_termination_boundaries_without_stale_appearances() {
        use ironrdp_client::rdp::{DisplayResizeFallbackReason, RdpOutputEvent};
        use ironrdp_graphics::pointer::DecodedPointer;

        // DisplayResizeFallback alone and followed immediately by Connected.
        assert_boundary_resets_without_stale_appearance(vec![RdpOutputEvent::DisplayResizeFallback(
            DisplayResizeFallbackReason::CapabilitiesTimedOut,
        )])
        .await;
        assert_boundary_resets_without_stale_appearance(vec![
            RdpOutputEvent::DisplayResizeFallback(DisplayResizeFallbackReason::CapabilitiesTimedOut),
            RdpOutputEvent::Connected,
        ])
        .await;

        // ServerRedirected alone and followed immediately by Connected.
        assert_boundary_resets_without_stale_appearance(vec![RdpOutputEvent::ServerRedirected {
            target: "target.example:3389".to_owned(),
        }])
        .await;
        assert_boundary_resets_without_stale_appearance(vec![
            RdpOutputEvent::ServerRedirected {
                target: "target.example:3389".to_owned(),
            },
            RdpOutputEvent::Connected,
        ])
        .await;

        // Terminated (Ok and Err) and ConnectionFailure.
        assert_boundary_resets_without_stale_appearance(vec![RdpOutputEvent::Terminated(Ok(
            ironrdp_session::GracefulDisconnectReason::UserInitiated,
        ))])
        .await;
        assert_boundary_resets_without_stale_appearance(vec![RdpOutputEvent::Terminated(Err(
            ironrdp_session::custom_err!("test", std::io::Error::other("boom")),
        ))])
        .await;
        assert_boundary_resets_without_stale_appearance(vec![RdpOutputEvent::ConnectionFailure(
            ironrdp_connector::custom_err!("test", std::io::Error::other("boom")),
        )])
        .await;

        // Rejected automatic reconnect (AutoReconnecting -> Connected) resets cursor and drops stale bitmap.
        let (response, _decision) = tokio::sync::oneshot::channel();
        assert_boundary_resets_without_stale_appearance(vec![
            RdpOutputEvent::AutoReconnecting {
                disconnect_reason: 0,
                attempt: 1,
                maximum_attempts: 3,
                response,
            },
            RdpOutputEvent::Connected,
        ])
        .await;

        // Channel close without explicit Terminated event still resets a non-default cursor.
        let (daemon, _input_rx, live, rail_notify) = active_rail_session(false);
        let before_gen = {
            let mut guard = live.lock().expect("session live state poisoned");
            assert!(guard.set_cursor(PointerState::Hidden));
            guard.cursor_generation
        };
        let (output_tx, output_rx) = output_channel(1);
        drop(output_tx);
        consume_output(
            output_rx,
            Arc::clone(&live),
            None,
            rail_notify,
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(AtomicU64::new(2)),
        )
        .await;
        let (after_gen, state) = daemon.current_cursor();
        assert!(before_gen < after_gen);
        assert_eq!(state, PointerState::Default);

        return;

        /// Installs a non-default cursor, queues a stale pointer bitmap before `boundary_events`
        /// without waiting for consumption, and asserts the reset happens while the channel is
        /// still open (not masked by channel-close cleanup) and holds after close.
        async fn assert_boundary_resets_without_stale_appearance(boundary_events: Vec<RdpOutputEvent>) {
            let (daemon, _input_rx, live, rail_notify) = active_rail_session(false);
            let before_gen = {
                let mut guard = live.lock().expect("session live state poisoned");
                assert!(guard.set_cursor(PointerState::Hidden));
                guard.cursor_generation
            };

            let (output_tx, output_rx) = output_channel(boundary_events.len().max(1) + 2);
            output_tx
                .send(RdpOutputEvent::PointerBitmap(Arc::new(DecodedPointer {
                    width: 1,
                    height: 1,
                    hotspot_x: 0,
                    hotspot_y: 0,
                    bitmap_data: vec![0xAA, 0x00, 0x00, 0xFF],
                })))
                .await
                .expect("queue stale pointer bitmap before boundary");
            for event in boundary_events {
                output_tx.send(event).await.expect("queue boundary event");
            }

            let (notify_tx, mut notify_rx) = mpsc::channel(1);
            let consumer = tokio::spawn(consume_output(
                output_rx,
                Arc::clone(&live),
                Some(notify_tx),
                rail_notify,
                Arc::new(tokio::sync::Notify::new()),
                Arc::new(AtomicU64::new(2)),
            ));

            // Send a sentinel `MustDeliver` event (`LoginComplete`) that does not touch the cursor
            // and wait until it is observed, proving all prior boundary events (and any stale
            // pointer slot) have been processed while `output_tx` is still open.
            output_tx
                .send(RdpOutputEvent::LoginComplete)
                .await
                .expect("queue synchronization sentinel");
            loop {
                let _ = notify_rx.recv().await;
                if live
                    .lock()
                    .expect("session live state poisoned")
                    .session_info
                    .logon_complete
                {
                    break;
                }
            }

            let (after_boundary_gen, state_while_open) = daemon.current_cursor();
            assert!(before_gen < after_boundary_gen);
            assert_eq!(state_while_open, PointerState::Default);

            drop(output_tx);
            consumer.await.expect("consume output");
            assert_eq!(daemon.current_cursor(), (after_boundary_gen, PointerState::Default));
        }
    }
}
