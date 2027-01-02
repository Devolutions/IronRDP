//! Tests against the real Windows clipboard.
//!
//! A `CliprdrClient` backed by [`WinClipboard`] talks to an in-memory `CliprdrServer` playing the
//! remote, so both directions go through the actual OLE and Win32 clipboard, and remote files are
//! pasted by Explorer itself. They replace the clipboard contents and briefly open an Explorer
//! window, so they are ignored by default and do nothing unless `IRONRDP_WIN_CLIPBOARD_LIVE=1` is
//! set. Run them one at a time, as they share the clipboard:
//!
//! ```text
//! IRONRDP_WIN_CLIPBOARD_LIVE=1 cargo test -p ironrdp-testsuite-extra -- --ignored --test-threads=1 cliprdr_native::windows_live
//! ```
//!
//! They need `powershell.exe` (Windows PowerShell), which they use to set the clipboard and paste.
//!
//! The monitor-lifetime tests run by default on Windows, without reading or writing clipboard contents.

use core::ffi::c_void;
use core::time::Duration;
use std::collections::VecDeque;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;
use std::{fs, thread};

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
    FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId, OwnedFormatDataResponse, PackedFileList,
};
use ironrdp_cliprdr::{CliprdrClient, CliprdrServer};
use ironrdp_cliprdr_native::windows_file_list::{is_directory, is_file_list_format};
use ironrdp_cliprdr_native::{ClipboardSyncPolicy, WinClipboard};
use ironrdp_core::{IntoOwned as _, impl_as_any};
use ironrdp_svc::{SvcMessage, SvcProcessor as _};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HGLOBAL, HWND, LPARAM, SetLastError, WIN32_ERROR, WPARAM};
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, GetClipboardOwner, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{OleGetClipboard, OleInitialize, OleUninitialize, ReleaseStgMedium};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, DispatchMessageW, EnumThreadWindows, GetClassNameA, GetMessageW, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, MSG, PostMessageW, PostThreadMessageW, SendMessageW, TranslateMessage, WM_ACTIVATEAPP, WM_APP,
    WM_CLIPBOARDUPDATE, WM_QUIT, WM_RENDERFORMAT,
};
use windows::core::{BOOL, w};

use super::TempDir;

const TIMEOUT: Duration = Duration::from_secs(20);

fn enabled() -> bool {
    std::env::var("IRONRDP_WIN_CLIPBOARD_LIVE").as_deref() == Ok("1")
}

/// A file the in-memory server offers, with generated contents.
#[derive(Debug, Clone)]
struct ServedFile {
    descriptor: FileDescriptor,
    seed: u64,
}

impl ServedFile {
    fn file(relative_path: Option<&str>, name: &str, size: u64, seed: u64) -> Self {
        let mut descriptor = FileDescriptor::new(name)
            .with_attributes(ClipboardFileAttributes::ARCHIVE)
            .with_file_size(size);
        if let Some(relative_path) = relative_path {
            descriptor = descriptor.with_relative_path(relative_path);
        }
        Self { descriptor, seed }
    }

    fn directory(relative_path: Option<&str>, name: &str) -> Self {
        let mut descriptor = FileDescriptor::new(name).with_attributes(ClipboardFileAttributes::DIRECTORY);
        if let Some(relative_path) = relative_path {
            descriptor = descriptor.with_relative_path(relative_path);
        }
        Self { descriptor, seed: 0 }
    }

    fn is_directory(&self) -> bool {
        is_directory(&self.descriptor)
    }

    fn size(&self) -> u64 {
        self.descriptor.file_size.unwrap_or(0)
    }

    fn bytes(&self, position: u64, len: u64) -> Vec<u8> {
        let end = position.saturating_add(len).min(self.size());
        (position..end).map(|position| pattern(self.seed, position)).collect()
    }

    fn local_path(&self, root: &Path) -> PathBuf {
        let mut path = root.to_path_buf();
        if let Some(relative_path) = &self.descriptor.relative_path {
            path.extend(relative_path.split('\\'));
        }
        path.join(&self.descriptor.name)
    }
}

fn pattern(seed: u64, position: u64) -> u8 {
    let value = position
        .wrapping_mul(31)
        .wrapping_add(position >> 11)
        .wrapping_add(seed)
        % 251;
    u8::try_from(value).unwrap()
}

#[derive(Debug)]
enum ServerEvent {
    RemoteCopy(Vec<ClipboardFormat>),
    FileList(Vec<FileDescriptor>, Option<u32>),
    FormatDataRequest(FormatDataRequest),
    FormatDataResponse(OwnedFormatDataResponse),
    FileContentsRequest(FileContentsRequest),
    FileContentsResponse(FileContentsResponse<'static>),
}

/// Backend of the in-memory server: forwards everything to the loopback thread.
#[derive(Debug)]
struct ServerBackend(mpsc::Sender<ServerEvent>);

impl_as_any!(ServerBackend);

impl ServerBackend {
    fn send(&self, event: ServerEvent) {
        let _ = self.0.send(event);
    }
}

impl CliprdrBackend for ServerBackend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {}

    fn on_request_format_list(&mut self) {}

    fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.send(ServerEvent::RemoteCopy(available_formats.to_vec()));
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.send(ServerEvent::FormatDataRequest(request));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.send(ServerEvent::FormatDataResponse(response.into_owned()));
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.send(ServerEvent::FileContentsRequest(request));
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.send(ServerEvent::FileContentsResponse(response.into_owned()));
    }

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        self.send(ServerEvent::FileList(files.to_vec(), clip_data_id));
    }
}

#[derive(Debug)]
struct Proxy(mpsc::Sender<ClipboardMessage>);

impl ClipboardMessageProxy for Proxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        let _ = self.0.send(message);
    }
}

enum LoopbackCommand {
    CopyFiles(Vec<ServedFile>),
    CopyFormats(Vec<ClipboardFormat>, String),
    Paste(ClipboardFormatId),
    RequestFileContents(FileContentsRequest),
    Synchronize(mpsc::Sender<()>),
}

#[derive(Clone, Copy)]
enum Side {
    Client,
    Server,
}

/// The "session" thread: carries PDUs between the client and the server, and plays the server.
struct Loopback {
    client: CliprdrClient,
    server: CliprdrServer,
    served_files: Vec<ServedFile>,
    served_text: String,
    errors: Arc<Mutex<Vec<String>>>,
    to_test: mpsc::Sender<ServerEvent>,
}

impl Loopback {
    fn deliver(&mut self, to: Side, messages: Vec<SvcMessage>) {
        let mut queue = messages
            .into_iter()
            .map(|message| (to, message.encode_unframed_pdu().unwrap()))
            .collect::<VecDeque<_>>();

        while let Some((side, payload)) = queue.pop_front() {
            let (result, other) = match side {
                Side::Client => (self.client.process(&payload), Side::Server),
                Side::Server => (self.server.process(&payload), Side::Client),
            };

            match result {
                Ok(responses) => queue.extend(
                    responses
                        .into_iter()
                        .map(|message| (other, message.encode_unframed_pdu().unwrap())),
                ),
                Err(error) => self.error(format!("processing a PDU failed: {error}")),
            }
        }
    }

    fn error(&self, error: String) {
        self.errors.lock().unwrap().push(error);
    }

    /// What `ironrdp-client` does with the messages of its clipboard backend; errors are
    /// session-fatal there, so any one fails the test.
    fn on_client_message(&mut self, message: ClipboardMessage) {
        let result = match message {
            ClipboardMessage::SendInitiateCopy(formats) => self.client.initiate_copy(&formats),
            ClipboardMessage::SendInitiateFileCopy(files) => self.client.initiate_file_copy(files),
            ClipboardMessage::SendFormatData(response) => self.client.submit_format_data(response),
            ClipboardMessage::SendInitiatePaste(format) => self.client.initiate_paste(format),
            ClipboardMessage::SendFileContentsRequest(request) => self.client.request_file_contents(request),
            ClipboardMessage::SendFileContentsResponse(response) => self.client.submit_file_contents(response),
            ClipboardMessage::Error(error) => {
                self.error(format!("clipboard backend error: {error}"));
                return;
            }
        };

        match result {
            Ok(messages) => self.deliver(Side::Server, messages.into()),
            Err(error) => self.error(format!("client rejected a backend message: {error}")),
        }
    }

    fn on_server_event(&mut self, event: ServerEvent) {
        match event {
            ServerEvent::FileContentsRequest(request) => {
                let index = usize::try_from(request.index).unwrap();
                let response = match self.served_files.get(index) {
                    Some(file) if file.is_directory() => FileContentsResponse::new_error(request.stream_id),
                    Some(file) if request.flags.contains(FileContentsFlags::SIZE) => {
                        FileContentsResponse::new_size_response(request.stream_id, file.size())
                    }
                    Some(file) => FileContentsResponse::new_data_response(
                        request.stream_id,
                        file.bytes(request.position, u64::from(request.requested_size)),
                    ),
                    None => FileContentsResponse::new_error(request.stream_id),
                };
                let messages = self.server.submit_file_contents(response).unwrap();
                self.deliver(Side::Client, messages.into());
            }
            ServerEvent::FormatDataRequest(request) => {
                let response = if request.format == ClipboardFormatId::CF_UNICODETEXT {
                    FormatDataResponse::new_unicode_string(&self.served_text).into_owned()
                } else {
                    FormatDataResponse::new_error()
                };
                let messages = self.server.submit_format_data(response).unwrap();
                self.deliver(Side::Client, messages.into());
            }
            event => {
                let _ = self.to_test.send(event);
            }
        }
    }

    fn on_command(&mut self, command: LoopbackCommand) {
        let result = match command {
            LoopbackCommand::CopyFiles(files) => {
                let descriptors = files.iter().map(|file| file.descriptor.clone()).collect();
                self.served_files = files;
                self.server.initiate_file_copy(descriptors)
            }
            LoopbackCommand::CopyFormats(formats, text) => {
                self.served_text = text;
                self.server.initiate_copy(&formats)
            }
            LoopbackCommand::Paste(format) => self.server.initiate_paste(format),
            LoopbackCommand::RequestFileContents(request) => self.server.request_file_contents(request),
            LoopbackCommand::Synchronize(done) => {
                done.send(()).unwrap();
                return;
            }
        };

        match result {
            Ok(messages) => self.deliver(Side::Client, messages.into()),
            Err(error) => self.error(format!("server command failed: {error}")),
        }
    }
}

enum GuiCommand {
    SetSyncPolicy(ClipboardSyncPolicy, mpsc::Sender<()>),
    OwnsOsClipboard(mpsc::Sender<bool>),
    SyncLocalClipboard(mpsc::Sender<()>),
}

/// [`WinClipboard`] on its own STA thread with a message loop, wired to an in-memory server.
struct Harness {
    gui_thread_id: u32,
    gui_commands: mpsc::Sender<GuiCommand>,
    gui_synchronized: mpsc::Receiver<()>,
    gui: Option<thread::JoinHandle<()>>,
    commands: Option<mpsc::Sender<LoopbackCommand>>,
    session: Option<thread::JoinHandle<()>>,
    events: mpsc::Receiver<ServerEvent>,
    errors: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    fn start() -> Self {
        Self::launch(None, false)
    }

    fn with_last_error(last_error: Option<WIN32_ERROR>) -> Self {
        Self::launch(last_error, false)
    }

    fn launch(last_error: Option<WIN32_ERROR>, announce_while_active: bool) -> Self {
        Self::launch_with_policy(last_error, announce_while_active, ClipboardSyncPolicy::Bidirectional)
    }

    fn launch_with_policy(
        last_error: Option<WIN32_ERROR>,
        announce_while_active: bool,
        initial_policy: ClipboardSyncPolicy,
    ) -> Self {
        // `RUST_LOG=ironrdp_cliprdr_native=trace` shows what the backend does.
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();

        let (client_tx, client_rx) = mpsc::channel();
        let (gui_tx, gui_rx) = mpsc::channel();
        let (gui_cmd_tx, gui_cmd_rx) = mpsc::channel::<GuiCommand>();
        let (synchronized_tx, gui_synchronized) = mpsc::channel();

        let gui = thread::spawn(move || {
            // SAFETY: Balanced below, on this thread.
            unsafe { OleInitialize(None) }.unwrap();

            let clipboard = WinClipboard::with_file_transfer(Proxy(client_tx), true).unwrap();
            if announce_while_active {
                clipboard.set_announce_while_active(true);
            }
            clipboard.set_sync_policy(initial_policy);
            // SAFETY: Always safe to call.
            let thread_id = unsafe { GetCurrentThreadId() };
            gui_tx.send((thread_id, clipboard.backend_factory())).unwrap();

            let mut message = MSG::default();
            // SAFETY: `message` is valid for writes; this thread owns its queue.
            while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                if message.hwnd.0.is_null() && message.message == WM_APP {
                    synchronized_tx.send(()).unwrap();
                    continue;
                }
                if message.hwnd.0.is_null() && message.message == WM_APP + 1 {
                    while let Ok(command) = gui_cmd_rx.try_recv() {
                        match command {
                            GuiCommand::SetSyncPolicy(policy, done) => {
                                clipboard.set_sync_policy(policy);
                                let _ = done.send(());
                            }
                            GuiCommand::OwnsOsClipboard(reply) => {
                                let _ = reply.send(clipboard.owns_os_clipboard());
                            }
                            GuiCommand::SyncLocalClipboard(done) => {
                                clipboard.sync_local_clipboard();
                                let _ = done.send(());
                            }
                        }
                    }
                    continue;
                }
                // SAFETY: `message` came from `GetMessageW`.
                let _ = unsafe { TranslateMessage(&message) };
                if let Some(last_error) = last_error {
                    // SAFETY: Only changes this GUI thread's last-error value.
                    unsafe { SetLastError(last_error) };
                }
                // SAFETY: Same as above.
                unsafe { DispatchMessageW(&message) };
            }

            drop(clipboard);
            // SAFETY: Balances `OleInitialize` above.
            unsafe { OleUninitialize() };
        });

        let (gui_thread_id, factory) = gui_rx.recv().unwrap();

        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let errors = Arc::new(Mutex::new(Vec::new()));
        let session_errors = Arc::clone(&errors);

        let session = thread::spawn(move || run_session(factory, client_rx, command_rx, event_tx, session_errors));

        let harness = Self {
            gui_thread_id,
            gui_commands: gui_cmd_tx,
            gui_synchronized,
            gui: Some(gui),
            commands: Some(command_tx),
            session: Some(session),
            events: event_rx,
            errors,
        };

        // The format list completing the channel initialization: the server is ready after it.
        harness.expect_event(|event| matches!(event, ServerEvent::RemoteCopy(_)).then_some(()));

        harness
    }

    fn set_sync_policy(&self, policy: ClipboardSyncPolicy) {
        let (done_tx, done_rx) = mpsc::channel();
        self.gui_commands
            .send(GuiCommand::SetSyncPolicy(policy, done_tx))
            .unwrap();
        // SAFETY: The harness owns this GUI thread.
        unsafe { PostThreadMessageW(self.gui_thread_id, WM_APP + 1, WPARAM(0), LPARAM(0)) }.unwrap();
        done_rx.recv_timeout(TIMEOUT).unwrap();
    }

    fn owns_os_clipboard(&self) -> bool {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.gui_commands.send(GuiCommand::OwnsOsClipboard(reply_tx)).unwrap();
        // SAFETY: The harness owns this GUI thread.
        unsafe { PostThreadMessageW(self.gui_thread_id, WM_APP + 1, WPARAM(0), LPARAM(0)) }.unwrap();
        reply_rx.recv_timeout(TIMEOUT).unwrap()
    }

    fn sync_local_clipboard(&self) {
        let (done_tx, done_rx) = mpsc::channel();
        self.gui_commands.send(GuiCommand::SyncLocalClipboard(done_tx)).unwrap();
        // SAFETY: The harness owns this GUI thread.
        unsafe { PostThreadMessageW(self.gui_thread_id, WM_APP + 1, WPARAM(0), LPARAM(0)) }.unwrap();
        done_rx.recv_timeout(TIMEOUT).unwrap();
    }

    fn command(&self, command: LoopbackCommand) {
        self.commands.as_ref().unwrap().send(command).unwrap();
    }

    fn synchronize(&self) {
        let (done, processed) = mpsc::channel();
        self.command(LoopbackCommand::Synchronize(done));
        processed.recv_timeout(TIMEOUT).unwrap();
        // SAFETY: The harness owns this GUI thread; preceding callbacks are already queued.
        unsafe { PostThreadMessageW(self.gui_thread_id, WM_APP, WPARAM(0), LPARAM(0)) }.unwrap();
        self.gui_synchronized.recv_timeout(TIMEOUT).unwrap();
    }

    #[track_caller]
    fn expect_event<T>(&self, mut accept: impl FnMut(ServerEvent) -> Option<T>) -> T {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.assert_no_errors();
            let remaining = deadline.saturating_duration_since(Instant::now());
            let event = self.events.recv_timeout(remaining).expect("expected server event");
            if let Some(value) = accept(event) {
                return value;
            }
        }
    }

    #[track_caller]
    fn expect_format_data_response(&self) -> OwnedFormatDataResponse {
        self.expect_event(|event| match event {
            ServerEvent::FormatDataResponse(response) => Some(response),
            _ => None,
        })
    }

    #[track_caller]
    fn expect_text_remote_copy(&self) {
        self.expect_event(|event| match event {
            ServerEvent::RemoteCopy(formats) => formats
                .iter()
                .any(|format| format.id() == ClipboardFormatId::CF_UNICODETEXT)
                .then_some(()),
            _ => None,
        });
    }

    fn assert_no_errors(&self) {
        let errors = self.errors.lock().unwrap();
        assert!(errors.is_empty(), "loopback errors: {errors:?}");
    }

    /// Whether the clipboard owner is a window of the clipboard thread: its own window for
    /// delay-rendered formats, or the OLE clipboard window for a data object.
    fn owns_clipboard(&self) -> bool {
        // SAFETY: Always safe to call.
        let Ok(owner) = (unsafe { GetClipboardOwner() }) else {
            return false;
        };
        // SAFETY: Always safe to call.
        unsafe { GetWindowThreadProcessId(owner, None) == self.gui_thread_id }
    }

    /// Makes the clipboard window believe the application lost focus, as when the user switches
    /// to another application to copy something there.
    fn deactivate(&self) {
        self.post_activation(false);
    }

    /// Makes the clipboard window believe the application is active, without changing global focus.
    fn activate(&self) {
        self.post_activation(true);
    }

    fn post_activation(&self, active: bool) {
        let window = clipboard_monitor(self.gui_thread_id);
        // SAFETY: Only the harness monitor receives this message.
        unsafe { PostMessageW(Some(window), WM_ACTIVATEAPP, WPARAM(usize::from(active)), LPARAM(0)) }.unwrap();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.commands = None;
        if let Some(session) = self.session.take() {
            let _ = session.join();
        }
        // SAFETY: Plain message post.
        let _ = unsafe { PostThreadMessageW(self.gui_thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(gui) = self.gui.take() {
            let _ = gui.join();
        }
    }
}

fn run_session(
    factory: Box<dyn CliprdrBackendFactory + Send>,
    client_rx: mpsc::Receiver<ClipboardMessage>,
    command_rx: mpsc::Receiver<LoopbackCommand>,
    to_test: mpsc::Sender<ServerEvent>,
    errors: Arc<Mutex<Vec<String>>>,
) {
    let (server_tx, server_rx) = mpsc::channel();

    let mut loopback = Loopback {
        client: CliprdrClient::new(factory.build_cliprdr_backend()),
        server: CliprdrServer::new(Box::new(ServerBackend(server_tx))),
        served_files: Vec::new(),
        served_text: String::new(),
        errors,
        to_test,
    };

    let _ = loopback.client.start().unwrap();
    let start = loopback.server.start().unwrap();
    loopback.deliver(Side::Client, start);

    let mut last_timeouts = Instant::now();

    loop {
        while let Ok(message) = client_rx.try_recv() {
            loopback.on_client_message(message);
        }
        while let Ok(event) = server_rx.try_recv() {
            loopback.on_server_event(event);
        }

        match command_rx.recv_timeout(Duration::from_millis(2)) {
            Ok(command) => loopback.on_command(command),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if Duration::from_secs(1) <= last_timeouts.elapsed() {
            last_timeouts = Instant::now();
            let messages = loopback.client.drive_timeouts().unwrap();
            loopback.deliver(Side::Server, messages.into());
            let messages = loopback.server.drive_timeouts().unwrap();
            loopback.deliver(Side::Client, messages.into());
        }
    }
}

/// Pastes the clipboard into a folder the way a user does: Explorer opens a window on it, and the
/// paste runs inside `explorer.exe` (through that window's own folder object). The window is closed
/// once the expected files are there.
///
/// Pasting from the PowerShell process instead (`Shell.Application` is in-process) doesn't reach
/// the clipboard's data object when PowerShell runs in a job, as it does under some test runners.
const EXPLORER_PASTE: &str = r#"
param([string]$Destination, [int]$ExpectedFiles, [long]$ExpectedBytes)

$shell = New-Object -ComObject Shell.Application
$target = (Resolve-Path -LiteralPath $Destination).Path
Start-Process explorer.exe -ArgumentList "`"$target`""

$window = $null
$deadline = (Get-Date).AddSeconds(20)
while (-not $window -and (Get-Date) -lt $deadline) {
    Start-Sleep -Milliseconds 200
    foreach ($candidate in @($shell.Windows())) {
        try { if ($candidate.Document.Folder.Self.Path -eq $target) { $window = $candidate } } catch {}
    }
}
if (-not $window) { throw "no Explorer window on $target" }

$window.Document.Folder.Self.InvokeVerb('Paste')

$deadline = (Get-Date).AddSeconds(60)
do {
    Start-Sleep -Milliseconds 250
    $files = @(Get-ChildItem -Recurse -File -LiteralPath $target)
    $size = ($files | Measure-Object -Property Length -Sum).Sum
} while ((Get-Date) -lt $deadline -and ($files.Count -ne $ExpectedFiles -or $size -ne $ExpectedBytes))

try { $window.Quit() } catch {}
"#;

fn explorer_paste(destination: &Path, expected_files: usize, expected_bytes: u64) {
    let scripts = TempDir::new();
    let script = scripts.path().join("paste.ps1");
    fs::write(&script, EXPLORER_PASTE).unwrap();

    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Sta",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .arg(destination)
        .arg(expected_files.to_string())
        .arg(expected_bytes.to_string())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "paste failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn powershell(script: &str) {
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Sta", "-Command", script])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "powershell failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

fn set_clipboard_files(paths: &[&Path]) {
    let paths = paths.iter().map(|path| quote(path)).collect::<Vec<_>>().join(",");
    powershell(&format!("Set-Clipboard -Path {paths}"));
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn clipboard_has(format: u32) -> bool {
    // SAFETY: Always safe to call.
    unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

fn registered_format(name: windows::core::PCWSTR) -> u32 {
    // SAFETY: `name` is a valid null-terminated string.
    unsafe { RegisterClipboardFormatW(name) }
}

/// What an OLE consumer in another apartment reads from the clipboard: the file list, and a
/// range of the `lindex`-th file through its `IStream`.
struct OleRead {
    files: Vec<FileDescriptor>,
    stream_size: u64,
    data: Vec<u8>,
}

fn read_through_ole(lindex: i32, position: u64, len: usize) -> OleRead {
    thread::spawn(move || {
        // SAFETY: Balanced below, on this thread.
        unsafe { OleInitialize(None) }.unwrap();

        let result = {
            // SAFETY: OLE is initialized on this thread.
            let data_object = unsafe { OleGetClipboard() }.unwrap();

            let descriptor_format = FORMATETC {
                cfFormat: u16::try_from(registered_format(w!("FileGroupDescriptorW"))).unwrap(),
                ptd: core::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0.cast_unsigned(),
            };
            // SAFETY: Valid FORMATETC.
            let mut medium = unsafe { data_object.GetData(&descriptor_format) }.unwrap();
            // SAFETY: `GetData` was asked for an HGLOBAL.
            let hglobal = unsafe { medium.u.hGlobal };
            let bytes = hglobal_bytes(hglobal);
            // SAFETY: Released once.
            unsafe { ReleaseStgMedium(&mut medium) };
            let files = ironrdp_core::decode::<PackedFileList>(&bytes).unwrap().files;

            let contents_format = FORMATETC {
                cfFormat: u16::try_from(registered_format(w!("FileContents"))).unwrap(),
                ptd: core::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex,
                tymed: TYMED_ISTREAM.0.cast_unsigned(),
            };
            // SAFETY: Valid FORMATETC.
            let mut medium = unsafe { data_object.GetData(&contents_format) }.unwrap();
            // SAFETY: `GetData` was asked for an IStream.
            let stream: IStream = unsafe { (*medium.u.pstm).clone() }.unwrap();
            // SAFETY: Released once; `stream` holds its own reference.
            unsafe { ReleaseStgMedium(&mut medium) };

            let mut stat = STATSTG::default();
            // SAFETY: `stat` is valid for writes; no name requested.
            unsafe { stream.Stat(&mut stat, STATFLAG_NONAME) }.unwrap();

            // SAFETY: Plain COM call.
            unsafe { stream.Seek(i64::try_from(position).unwrap(), STREAM_SEEK_SET, None) }.unwrap();

            let mut data = vec![0u8; len];
            let mut filled = 0;
            while filled < len {
                let mut read = 0u32;
                let wanted = u32::try_from(len - filled).unwrap();
                // SAFETY: The buffer is valid for `wanted` bytes from `filled`.
                unsafe {
                    stream.Read(
                        data[filled..].as_mut_ptr().cast::<c_void>(),
                        wanted,
                        Some(&raw mut read),
                    )
                }
                .ok()
                .unwrap();
                if read == 0 {
                    break;
                }
                filled += usize::try_from(read).unwrap();
            }
            data.truncate(filled);

            OleRead {
                files,
                stream_size: stat.cbSize,
                data,
            }
        };

        // SAFETY: Balances `OleInitialize` above.
        unsafe { OleUninitialize() };
        result
    })
    .join()
    .unwrap()
}

/// Copies the contents of a global memory handle that stays valid during the call.
fn hglobal_bytes(hglobal: HGLOBAL) -> Vec<u8> {
    // SAFETY: The caller keeps the handle valid.
    let size = unsafe { GlobalSize(hglobal) };
    // SAFETY: Same as above.
    let ptr = unsafe { GlobalLock(hglobal) }.cast::<u8>();
    assert!(!ptr.is_null());
    // SAFETY: The locked block holds `size` bytes.
    let bytes = unsafe { core::slice::from_raw_parts(ptr, size) }.to_vec();
    // SAFETY: Locked just above.
    let _ = unsafe { GlobalUnlock(hglobal) };
    bytes
}

fn read_clipboard_text() -> Option<String> {
    // Another application may have it open for a moment.
    wait_until("the clipboard can be opened", || {
        // SAFETY: Opened without a window, closed below.
        unsafe { OpenClipboard(None) }.is_ok()
    });

    // SAFETY: The clipboard is open; the handle stays valid until it is closed.
    let text = unsafe { GetClipboardData(ClipboardFormatId::CF_UNICODETEXT.value()) }
        .ok()
        .map(|handle| hglobal_bytes(HGLOBAL(handle.0)));

    // SAFETY: Opened above.
    let _ = unsafe { CloseClipboard() };

    let units = text?
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .take_while(|unit| *unit != 0)
        .collect::<Vec<_>>();
    String::from_utf16(&units).ok()
}

#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn remote_files_paste_into_explorer() {
    if !enabled() {
        return;
    }

    let files = vec![
        ServedFile::directory(None, "pasted"),
        ServedFile::directory(Some("pasted"), "nested"),
        ServedFile::file(Some("pasted\\nested"), "small.txt", 100, 1),
        ServedFile::file(Some("pasted"), "empty.bin", 0, 2),
        // More than one chunk and read-ahead window, not a multiple of either.
        ServedFile::file(Some("pasted"), "big.bin", 3 * 1024 * 1024 + 123, 3),
        ServedFile::file(None, "top.txt", 5000, 4),
    ];

    let harness = Harness::start();
    harness.command(LoopbackCommand::CopyFiles(files.clone()));

    let descriptor_format = registered_format(w!("FileGroupDescriptorW"));
    wait_until("remote files are on the clipboard", || {
        harness.owns_clipboard() && clipboard_has(descriptor_format)
    });
    assert!(clipboard_has(registered_format(w!("FileContents"))));

    let file_count = files.iter().filter(|file| !file.is_directory()).count();
    let total_size = files.iter().map(ServedFile::size).sum::<u64>();

    let destination = TempDir::new();
    explorer_paste(destination.path(), file_count, total_size);

    for file in &files {
        let path = file.local_path(destination.path());
        if file.is_directory() {
            assert!(path.is_dir(), "{} was not created", path.display());
        } else {
            wait_until(&format!("{} is complete", path.display()), || {
                fs::metadata(&path).is_ok_and(|metadata| metadata.len() == file.size())
            });
            assert!(
                fs::read(&path).unwrap() == file.bytes(0, file.size()),
                "{} differs",
                path.display()
            );
        }
    }

    harness.assert_no_errors();
}

#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn remote_huge_file_streams_past_4_gib() {
    if !enabled() {
        return;
    }

    let size = 5 * 1024 * 1024 * 1024 + 17;
    let files = vec![ServedFile::file(None, "huge.bin", size, 9)];

    let harness = Harness::start();
    harness.command(LoopbackCommand::CopyFiles(files.clone()));

    let descriptor_format = registered_format(w!("FileGroupDescriptorW"));
    wait_until("remote files are on the clipboard", || {
        harness.owns_clipboard() && clipboard_has(descriptor_format)
    });

    let position = 4 * 1024 * 1024 * 1024 + 1000;
    let read = read_through_ole(0, position, 300_000);

    assert_eq!(read.files.len(), 1);
    assert_eq!(read.files[0].name, "huge.bin");
    assert_eq!(read.files[0].file_size, Some(size));
    assert_eq!(read.stream_size, size);
    assert!(read.data == files[0].bytes(position, 300_000));

    // Reading the tail stops at the end of the file.
    let read = read_through_ole(0, size - 10, 100);
    assert!(read.data == files[0].bytes(size - 10, 10));

    harness.assert_no_errors();
}

#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn remote_formats_that_cannot_be_rendered_are_not_offered() {
    if !enabled() {
        return;
    }

    let harness = Harness::start();
    harness.command(LoopbackCommand::CopyFormats(
        vec![
            ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            ClipboardFormat::new(ClipboardFormatId::CF_BITMAP),
            ClipboardFormat::new(ClipboardFormatId::CF_ENHMETAFILE),
            ClipboardFormat::new(ClipboardFormatId::CF_HDROP),
            ClipboardFormat::new(ClipboardFormatId::new(0xC0A0))
                .with_name(ClipboardFormatName::new_static("FileNameW")),
        ],
        "remote text".to_owned(),
    ));

    wait_until("remote text is on the clipboard", || {
        harness.owns_clipboard() && clipboard_has(ClipboardFormatId::CF_UNICODETEXT.value())
    });

    assert!(!clipboard_has(ClipboardFormatId::CF_BITMAP.value()));
    assert!(!clipboard_has(ClipboardFormatId::CF_ENHMETAFILE.value()));
    assert!(!clipboard_has(ClipboardFormatId::CF_HDROP.value()));
    assert!(!clipboard_has(registered_format(w!("FileNameW"))));

    assert_eq!(read_clipboard_text().as_deref(), Some("remote text"));

    harness.assert_no_errors();
}

// oracle: spec SetClipboardData (winuser.h) §Parameters: NULL hMem registers delayed rendering.
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn delayed_formats_survive_a_stale_win32_error() {
    if !enabled() {
        return;
    }

    let harness = Harness::with_last_error(Some(ERROR_ACCESS_DENIED));
    harness.command(LoopbackCommand::CopyFormats(
        vec![
            ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            ClipboardFormat::new(ClipboardFormatId::new(0xC0A1))
                .with_name(ClipboardFormatName::new_static("HTML Format")),
        ],
        "delayed text".to_owned(),
    ));
    let html = registered_format(w!("HTML Format"));
    wait_until("both delayed formats are on the clipboard", || {
        harness.owns_clipboard() && clipboard_has(ClipboardFormatId::CF_UNICODETEXT.value()) && clipboard_has(html)
    });
    assert_eq!(read_clipboard_text().as_deref(), Some("delayed text"));
    harness.assert_no_errors();
}

/// Holds the Windows clipboard open on the current thread until dropped.
struct ClipboardLock;

impl ClipboardLock {
    fn acquire() -> Self {
        wait_until("clipboard can be held by the test thread", || {
            // SAFETY: Balanced by `CloseClipboard` in `Drop` on this thread.
            unsafe { OpenClipboard(None) }.is_ok()
        });
        Self
    }
}

impl Drop for ClipboardLock {
    fn drop(&mut self) {
        // SAFETY: This thread opened the clipboard in `ClipboardLock::acquire`.
        unsafe { CloseClipboard() }.unwrap();
    }
}

// oracle: spec MS-RDPECLIP §3.1.5.4.2, §3.1.5.4.3
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn replacing_a_native_retry_fails_the_displaced_format_request() {
    if !enabled() {
        return;
    }

    powershell("Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.Clipboard]::SetText('retry source')");
    let harness = Harness::start();
    harness.synchronize();
    {
        let _lock = ClipboardLock::acquire();
        harness.command(LoopbackCommand::Paste(ClipboardFormatId::CF_UNICODETEXT));
        harness.synchronize();
        harness.command(LoopbackCommand::CopyFormats(
            vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)],
            "replacement".to_owned(),
        ));
        harness.synchronize();
    }

    let response = harness.expect_format_data_response();
    assert!(response.is_error());
    wait_until("the replacement retry completes", || harness.owns_clipboard());

    harness.deactivate();
    powershell("Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.Clipboard]::SetText('next request')");
    harness.expect_event(|event| match event {
        ServerEvent::RemoteCopy(formats) => formats
            .iter()
            .any(|format| format.id() == ClipboardFormatId::CF_UNICODETEXT)
            .then_some(()),
        _ => None,
    });
    harness.command(LoopbackCommand::Paste(ClipboardFormatId::CF_UNICODETEXT));
    let response = harness.expect_format_data_response();
    assert_eq!(response.to_unicode_string().unwrap(), "next request");
    harness.assert_no_errors();
}

// oracle: spec MS-RDPECLIP §3.1.5.4.2, §3.1.5.4.3
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn subsequent_format_request_fails_an_earlier_deferred_request() {
    if !enabled() {
        return;
    }

    powershell("Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.Clipboard]::SetText('retry source')");
    let harness = Harness::start();
    harness.synchronize();
    {
        let _lock = ClipboardLock::acquire();
        harness.command(LoopbackCommand::Paste(ClipboardFormatId::CF_UNICODETEXT));
        harness.synchronize();
        harness.command(LoopbackCommand::Paste(ClipboardFormatId::CF_UNICODETEXT));
        harness.synchronize();
    }

    let first = harness.expect_format_data_response();
    assert!(first.is_error());
    let second = harness.expect_format_data_response();
    assert_eq!(second.to_unicode_string().unwrap(), "retry source");
    harness.assert_no_errors();
}

/// Fetches the file list the client advertised, then every file through SIZE and RANGE requests.
fn fetch_local_files(harness: &Harness) -> Vec<(FileDescriptor, Vec<u8>)> {
    let file_list_format = harness.expect_event(|event| match event {
        ServerEvent::RemoteCopy(formats) => formats
            .iter()
            .find(|format| is_file_list_format(format))
            .map(|format| format.id()),
        _ => None,
    });

    harness.command(LoopbackCommand::Paste(file_list_format));
    let (files, clip_data_id) = harness
        .expect_event(|event| match event {
            ServerEvent::FileList(files, clip_data_id) => Some(Ok((files, clip_data_id))),
            ServerEvent::FormatDataResponse(response) => Some(Err(response)),
            _ => None,
        })
        .expect("file list");
    assert!(
        clip_data_id.is_some(),
        "the server should have locked the client clipboard"
    );

    let mut stream_id = 100;
    let mut request = |index: usize, flags: FileContentsFlags, position: u64, requested_size: u32| {
        stream_id += 1;
        let expected_stream_id = stream_id;
        harness.command(LoopbackCommand::RequestFileContents(FileContentsRequest {
            stream_id,
            index: i32::try_from(index).unwrap(),
            flags,
            position,
            requested_size,
            data_id: None,
        }));
        harness.expect_event(|event| match event {
            ServerEvent::FileContentsResponse(response) if response.stream_id() == expected_stream_id => {
                assert!(!response.is_error(), "file contents request failed");
                Some(response.data().to_vec())
            }
            _ => None,
        })
    };

    files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            if is_directory(file) {
                return (file.clone(), Vec::new());
            }

            let size = u64::from_le_bytes(request(index, FileContentsFlags::SIZE, 0, 8).try_into().unwrap());
            assert_eq!(Some(size), file.file_size);

            let mut data = Vec::new();
            while u64::try_from(data.len()).unwrap() < size {
                let position = u64::try_from(data.len()).unwrap();
                let wanted = u32::try_from((size - position).min(512 * 1024)).unwrap();
                let chunk = request(index, FileContentsFlags::RANGE, position, wanted);
                assert!(!chunk.is_empty());
                data.extend_from_slice(&chunk);
            }

            (file.clone(), data)
        })
        .collect()
}

#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn local_files_reach_the_remote() {
    if !enabled() {
        return;
    }

    let source = TempDir::new();
    let upload = source.path().join("upload");
    fs::create_dir_all(upload.join("sub")).unwrap();
    fs::create_dir(upload.join("empty")).unwrap();
    let text_contents = (0..10_000u32)
        .map(|i| u8::try_from(i % 256).unwrap())
        .collect::<Vec<_>>();
    let binary_contents = (0..(2 * 1024 * 1024 + 7u32))
        .map(|i| u8::try_from(i % 249).unwrap())
        .collect::<Vec<_>>();
    fs::write(upload.join("a.txt"), &text_contents).unwrap();
    fs::write(upload.join("sub").join("b.bin"), &binary_contents).unwrap();
    let single = source.path().join("single.txt");
    fs::write(&single, b"single file").unwrap();

    // On the clipboard before the channel is up: offered once it is ready.
    set_clipboard_files(&[&upload, &single]);

    let harness = Harness::start();
    let fetched = fetch_local_files(&harness);

    let listed = fetched
        .iter()
        .map(|(file, data)| (file.relative_path.as_deref(), file.name.as_str(), data.as_slice()))
        .collect::<Vec<_>>();
    assert_eq!(
        listed,
        [
            (None, "upload", &[][..]),
            (Some("upload"), "a.txt", text_contents.as_slice()),
            (Some("upload"), "empty", &[][..]),
            (Some("upload"), "sub", &[][..]),
            (Some("upload\\sub"), "b.bin", binary_contents.as_slice()),
            (None, "single.txt", &b"single file"[..]),
        ]
    );

    // A copy made while connected, in another application.
    harness.deactivate();
    let second = source.path().join("second.txt");
    fs::write(&second, b"second copy").unwrap();
    set_clipboard_files(&[&second]);

    let fetched = fetch_local_files(&harness);
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].0.name, "second.txt");
    assert_eq!(fetched[0].1, b"second copy");

    harness.assert_no_errors();
}

const SET_CLIPBOARD_TEXT_WIN32: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class Win32ClipboardWriter
{
    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    static extern IntPtr CreateWindowExW(uint exStyle, string className, string name, uint style,
        int x, int y, int width, int height, IntPtr parent, IntPtr menu, IntPtr instance, IntPtr param);
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool DestroyWindow(IntPtr window);
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool OpenClipboard(IntPtr window);
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool EmptyClipboard();
    [DllImport("user32.dll", SetLastError = true)]
    static extern IntPtr SetClipboardData(uint format, IntPtr memory);
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool CloseClipboard();
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr GlobalAlloc(uint flags, UIntPtr bytes);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr GlobalLock(IntPtr memory);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GlobalUnlock(IntPtr memory);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr GlobalFree(IntPtr memory);

    static Win32Exception Failure(string api)
    {
        int error = Marshal.GetLastWin32Error();
        uint hresult = error <= 0 ? unchecked((uint)error) : 0x80070000u | ((uint)error & 0xffffu);
        return new Win32Exception(error, String.Format(
            "{0}: win32={1} hresult=0x{2:X8}", api, error, hresult));
    }

    static void CleanupFailure(string api)
    {
        Console.Error.WriteLine(Failure(api));
        Environment.ExitCode = 1;
    }

    public static void SetText(string text)
    {
        // HWND_MESSAGE keeps this owner window hidden without changing foreground focus.
        IntPtr window = CreateWindowExW(0, "STATIC", "", 0, 0, 0, 0, 0,
            new IntPtr(-3), IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
        if (window == IntPtr.Zero)
            throw Failure("CreateWindowExW");

        IntPtr memory = IntPtr.Zero;
        bool opened = false;
        try
        {
            byte[] bytes = Encoding.Unicode.GetBytes(text + "\0");
            memory = GlobalAlloc(0x0002, new UIntPtr((uint)bytes.Length));
            if (memory == IntPtr.Zero)
                throw Failure("GlobalAlloc");
            IntPtr address = GlobalLock(memory);
            if (address == IntPtr.Zero)
                throw Failure("GlobalLock");
            try
            {
                Marshal.Copy(bytes, 0, address, bytes.Length);
            }
            finally
            {
                if (!GlobalUnlock(memory) && Marshal.GetLastWin32Error() != 0)
                    CleanupFailure("GlobalUnlock");
            }

            if (!OpenClipboard(window))
                throw Failure("OpenClipboard");
            opened = true;
            if (!EmptyClipboard())
                throw Failure("EmptyClipboard");
            if (SetClipboardData(13, memory) == IntPtr.Zero)
                throw Failure("SetClipboardData");
            // Windows owns the movable allocation after a successful SetClipboardData.
            memory = IntPtr.Zero;
        }
        finally
        {
            if (opened && !CloseClipboard())
                CleanupFailure("CloseClipboard");
            if (memory != IntPtr.Zero && GlobalFree(memory) != IntPtr.Zero)
                CleanupFailure("GlobalFree");
            if (!DestroyWindow(window))
                CleanupFailure("DestroyWindow");
        }
    }
}
'@
$text = 'IRONRDP-' + [char]0xe9 + [char]0x3a9 + [char]0x6f22 +
    [char]::ConvertFromUtf32(0x1f600) + "`r`nline two"
[Win32ClipboardWriter]::SetText($text)
exit [Environment]::ExitCode
"#;

fn set_clipboard_text_win32() -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;

    use windows::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::UI::WindowsAndMessaging::{
        MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
    };

    let mut setter = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Sta", "-Command"])
        .arg(SET_CLIPBOARD_TEXT_WIN32)
        .spawn()?;
    let setter_handle = HANDLE(setter.as_raw_handle());
    let deadline = Instant::now() + TIMEOUT;

    // Clipboard replacement can send synchronous window messages, so avoid an unpumped process wait.
    let wait_error = 'setter_wait: loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break Some("timed out waiting for clipboard setter".to_owned());
        }
        // SAFETY: The child owns the valid process handle throughout this wait.
        let result = unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&[setter_handle]),
                u32::try_from(remaining.as_millis()).unwrap(),
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if result == WAIT_OBJECT_0 {
            break None;
        }
        if result == WAIT_TIMEOUT {
            break Some("timed out waiting for clipboard setter".to_owned());
        }
        if result == WAIT_FAILED {
            break Some(format!(
                "clipboard setter wait failed: {}",
                windows::core::Error::from_thread()
            ));
        }
        if result.0 != WAIT_OBJECT_0.0 + 1 {
            break Some(format!("unexpected clipboard setter wait result: {result:?}"));
        }

        let mut message = MSG::default();
        // SAFETY: The message buffer is writable and only this thread's messages are removed.
        while Instant::now() < deadline && unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.message == WM_QUIT {
                break 'setter_wait Some("quit message received while waiting for clipboard setter".to_owned());
            }
            // SAFETY: The message came from this thread's queue.
            let _ = unsafe { TranslateMessage(&message) };
            // SAFETY: The message came from this thread's queue.
            unsafe { DispatchMessageW(&message) };
        }
    };
    if let Some(error) = wait_error {
        let terminated = setter.kill();
        let reaped = setter.wait();
        return Err(std::io::Error::other(format!(
            "{error}; terminate: {terminated:?}; reap: {reaped:?}"
        )));
    }
    let status = setter.wait()?;
    if !status.success() {
        return Err(std::io::Error::other(format!("clipboard setter failed: {status}")));
    }
    Ok(())
}

// oracle: spec MS-RDPECLIP §3.1.4.1
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn opting_in_announces_local_text_while_application_is_active() {
    if !enabled() {
        return;
    }

    powershell("Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.Clipboard]::Clear()");
    let harness = Harness::launch(None, true);
    harness.command(LoopbackCommand::CopyFormats(
        vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)],
        "IRONRDP-ASCII-CLIPBOARD".to_owned(),
    ));
    let monitor = clipboard_monitor(harness.gui_thread_id);
    wait_until("the remote owns the local clipboard", || {
        // SAFETY: This queries the owner without changing clipboard contents.
        let owner = unsafe { GetClipboardOwner() }.ok();
        owner == Some(monitor) && clipboard_has(ClipboardFormatId::CF_UNICODETEXT.value())
    });
    assert_eq!(read_clipboard_text().as_deref(), Some("IRONRDP-ASCII-CLIPBOARD"));

    harness.activate();
    harness.synchronize();
    for _ in harness.events.try_iter() {}

    set_clipboard_text_win32().expect("set clipboard text using Win32");
    assert_eq!(
        read_clipboard_text().as_deref(),
        Some("IRONRDP-\u{e9}\u{3a9}\u{6f22}\u{1f600}\r\nline two"),
        "clipboard setter did not publish the replacement text"
    );

    harness.expect_text_remote_copy();
    harness.command(LoopbackCommand::Paste(ClipboardFormatId::CF_UNICODETEXT));
    let response = harness.expect_format_data_response();
    assert_eq!(
        response.to_unicode_string().unwrap(),
        "IRONRDP-\u{e9}\u{3a9}\u{6f22}\u{1f600}\r\nline two"
    );
    harness.assert_no_errors();
}

// oracle: mutant keeping the previous local text after an explicitly empty remote offer.
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn empty_remote_offer_removes_local_text() {
    if !enabled() {
        return;
    }

    let harness = Harness::start();
    set_clipboard_text_win32().expect("set clipboard text using Win32");
    assert_eq!(
        read_clipboard_text().as_deref(),
        Some("IRONRDP-\u{e9}\u{3a9}\u{6f22}\u{1f600}\r\nline two"),
        "clipboard setter did not publish the owned local text"
    );

    harness.command(LoopbackCommand::CopyFormats(Vec::new(), String::new()));
    harness.synchronize();
    harness.assert_no_errors();

    assert_eq!(read_clipboard_text(), None, "empty remote offer retained local text");
    assert!(
        !clipboard_has(ClipboardFormatId::CF_UNICODETEXT.value()),
        "empty remote offer still advertises clipboard text"
    );
}

// oracle: mutant treating a nonempty offer of only unrenderable formats as an explicit clear.
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn unrenderable_remote_offer_preserves_local_text() {
    if !enabled() {
        return;
    }

    let harness = Harness::start();
    set_clipboard_text_win32().expect("set clipboard text using Win32");
    let text = Some("IRONRDP-\u{e9}\u{3a9}\u{6f22}\u{1f600}\r\nline two");
    assert_eq!(read_clipboard_text().as_deref(), text);

    harness.command(LoopbackCommand::CopyFormats(
        vec![
            ClipboardFormat::new(ClipboardFormatId::CF_BITMAP),
            ClipboardFormat::new(ClipboardFormatId::CF_ENHMETAFILE),
        ],
        String::new(),
    ));
    harness.synchronize();
    harness.assert_no_errors();
    assert_eq!(
        read_clipboard_text().as_deref(),
        text,
        "unrenderable offer cleared local data"
    );
    assert!(!harness.owns_clipboard(), "unrenderable offer took clipboard ownership");
}

// oracle: mutant announcing local changes while active without opting in.
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn default_suppresses_local_changes_while_active() {
    const SETTLE: Duration = Duration::from_secs(2);

    if !enabled() {
        return;
    }

    powershell("Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.Clipboard]::Clear()");
    let harness = Harness::start();
    for _ in harness.events.try_iter() {}
    harness.activate();
    harness.synchronize();

    powershell(
        "Add-Type -AssemblyName System.Windows.Forms; \
         [System.Windows.Forms.Clipboard]::SetData('IronRDPSuppressedCopy', 'ironrdp-suppressed-copy')",
    );
    assert!(clipboard_has(registered_format(w!("IronRDPSuppressedCopy"))));
    // Match the test's format so unrelated clipboard updates cannot fail the assertion.
    let deadline = Instant::now() + SETTLE;
    while let Ok(event) = harness
        .events
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        assert!(
            !matches!(&event, ServerEvent::RemoteCopy(formats) if formats.iter().any(|format| {
                format.name().is_some_and(|name| name.value() == "IronRDPSuppressedCopy")
            })),
            "a change made while active was announced without opting in: {event:?}"
        );
        tracing::trace!(?event, "Ignoring unrelated clipboard test event");
    }

    harness.deactivate();
    harness.synchronize();
    powershell(
        "Add-Type -AssemblyName System.Windows.Forms; \
         [System.Windows.Forms.Clipboard]::SetText('ironrdp-announced-copy')",
    );
    // oracle: spec MS-RDPECLIP §3.1.4.1
    harness.expect_text_remote_copy();
    harness.command(LoopbackCommand::Paste(ClipboardFormatId::CF_UNICODETEXT));
    let response = harness.expect_format_data_response();
    assert_eq!(response.to_unicode_string().unwrap(), "ironrdp-announced-copy");
    harness.assert_no_errors();
}

// oracle: reference Windows clipboard text written by another process.
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn background_clipboard_reports_changes_without_activation() {
    if !enabled() {
        return;
    }

    powershell("Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.Clipboard]::Clear()");
    let harness = Harness::start();

    powershell(
        "Add-Type -AssemblyName System.Windows.Forms; \
         [System.Windows.Forms.Clipboard]::SetText('ironrdp-background-copy')",
    );
    harness.expect_text_remote_copy();
    harness.command(LoopbackCommand::Paste(ClipboardFormatId::CF_UNICODETEXT));
    let response = harness.expect_format_data_response();
    assert_eq!(response.to_unicode_string().unwrap(), "ironrdp-background-copy");
    harness.assert_no_errors();
}

// oracle: reference Windows Forms writes the four asserted colors to the Windows clipboard.
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn local_bitmap_keeps_pixels_without_synthesized_dibv5() {
    if !enabled() {
        return;
    }

    powershell("Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.Clipboard]::Clear()");
    let harness = Harness::start();
    powershell(
        "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; \
         $image = New-Object System.Drawing.Bitmap 2, 2; \
         $image.SetPixel(0, 0, [System.Drawing.Color]::Cyan); \
         $image.SetPixel(1, 0, [System.Drawing.Color]::Magenta); \
         $image.SetPixel(0, 1, [System.Drawing.Color]::Yellow); \
         $image.SetPixel(1, 1, [System.Drawing.Color]::FromArgb(255, 31, 63, 127)); \
         [System.Windows.Forms.Clipboard]::SetImage($image); $image.Dispose()",
    );
    let format = harness.expect_event(|event| match event {
        ServerEvent::RemoteCopy(formats) => [ClipboardFormatId::CF_DIBV5, ClipboardFormatId::CF_DIB]
            .into_iter()
            .find(|id| formats.iter().any(|format| format.id() == *id)),
        _ => None,
    });
    assert_eq!(format, ClipboardFormatId::CF_DIB);
    harness.command(LoopbackCommand::Paste(format));
    let response = harness.expect_format_data_response();
    let dib = response.data();
    assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), 2);
    assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 2);
    assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 32);
    let compression = u32::from_le_bytes(dib[16..20].try_into().unwrap());
    let pixel_offset = match compression {
        0 => 40,                                                                  /* BITMAPINFOHEADER */
        3 => 40 /* BITMAPINFOHEADER */ + 4 /* RedMask */ + 4 /* GreenMask */ + 4, /* BlueMask */
        other => panic!("unexpected DIB compression {other}"),
    };
    let pixels = &dib[pixel_offset..pixel_offset + 16];
    assert_eq!(
        [&pixels[0..3], &pixels[4..7], &pixels[8..11], &pixels[12..15]],
        [&[0, 255, 255][..], &[127, 63, 31], &[255, 255, 0], &[255, 0, 255]]
    );
    harness.assert_no_errors();
}

#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn local_handle_formats_are_not_advertised() {
    if !enabled() {
        return;
    }

    let harness = Harness::start();
    harness.deactivate();

    // A bitmap: Windows also offers CF_DIB and CF_DIBV5 for it, synthesized from CF_BITMAP.
    powershell(
        "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; \
         [System.Windows.Forms.Clipboard]::SetImage((New-Object System.Drawing.Bitmap 4, 4))",
    );

    let formats = harness.expect_event(|event| match event {
        ServerEvent::RemoteCopy(formats) if !formats.is_empty() => Some(formats),
        _ => None,
    });
    let ids = formats.iter().map(ClipboardFormat::id).collect::<Vec<_>>();

    assert!(ids.contains(&ClipboardFormatId::CF_DIB), "{formats:?}");
    for id in [
        ClipboardFormatId::CF_BITMAP,
        ClipboardFormatId::CF_PALETTE,
        ClipboardFormatId::CF_METAFILEPICT,
        ClipboardFormatId::CF_ENHMETAFILE,
    ] {
        assert!(!ids.contains(&id), "{id:?} advertised: {formats:?}");
    }

    harness.assert_no_errors();
}

#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn virtual_files_from_another_application_reach_the_remote() {
    if !enabled() {
        return;
    }

    // Two sessions: files copied in the first one are on the clipboard as virtual files (no
    // CF_HDROP), as when copying from another RDP client, and pasted into the second one.
    let first = Harness::start();
    let second = Harness::start();
    second.deactivate();

    let files = vec![
        ServedFile::directory(None, "virtual"),
        ServedFile::file(Some("virtual"), "a.bin", 300_000, 5),
        ServedFile::file(None, "b.txt", 10, 6),
    ];
    first.command(LoopbackCommand::CopyFiles(files.clone()));

    let fetched = fetch_local_files(&second);

    let listed = fetched
        .iter()
        .map(|(file, data)| (file.relative_path.as_deref(), file.name.as_str(), data.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        listed,
        [
            (None, "virtual", Vec::new()),
            (Some("virtual"), "a.bin", files[1].bytes(0, 300_000)),
            (None, "b.txt", files[2].bytes(0, 10)),
        ]
    );

    first.assert_no_errors();
    second.assert_no_errors();
}

struct MonitorCleanup(HWND);

impl Drop for MonitorCleanup {
    fn drop(&mut self) {
        // A failed lifetime assertion must not leave its test window behind.
        // SAFETY: This handle belongs to the test's creating thread and is never transferred.
        if unsafe { IsWindow(Some(self.0)) }.as_bool() {
            // SAFETY: The test owns the surviving window and is still on its creating thread.
            if let Err(error) = unsafe { DestroyWindow(self.0) } {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "failed to destroy clipboard monitor during test cleanup: {error}"
                );
            }
        }
    }
}

fn clipboard_monitor(thread_id: u32) -> HWND {
    let mut monitors = Vec::<HWND>::new();
    let context = LPARAM((&raw mut monitors).expose_provenance().cast_signed());
    // SAFETY: Enumeration is synchronous, and the callback only queries the supplied thread's windows.
    unsafe { EnumThreadWindows(thread_id, Some(collect), context) }
        .expect("failed to enumerate clipboard monitor windows");
    assert_eq!(monitors.len(), 1, "expected one clipboard monitor on the test thread");
    return monitors[0];

    extern "system" fn collect(window: HWND, context: LPARAM) -> BOOL {
        let mut name = [0u8; 64];
        // SAFETY: Enumeration supplies a valid window and the output buffer is writable.
        let length = unsafe { GetClassNameA(window, &mut name) };
        if usize::try_from(length).ok().and_then(|length| name.get(..length))
            == Some(b"IronRDPClipboardMonitor".as_slice())
        {
            // SAFETY: The caller keeps this vector exclusively borrowed until enumeration returns.
            let monitors =
                unsafe { &mut *core::ptr::with_exposed_provenance_mut::<Vec<HWND>>(context.0.cast_unsigned()) };
            monitors.push(window);
        }
        BOOL(1)
    }
}

fn new_monitor(proxy: impl ClipboardMessageProxy + 'static) -> (WinClipboard, MonitorCleanup) {
    // Concurrent first callers would race to register the monitor window class.
    static CONSTRUCTION: Mutex<()> = Mutex::new(());
    let _guard = CONSTRUCTION.lock().unwrap();
    let clipboard = WinClipboard::new(proxy).expect("failed to create clipboard monitor");
    // SAFETY: GetCurrentThreadId has no preconditions.
    let thread_id = unsafe { GetCurrentThreadId() };
    (clipboard, MonitorCleanup(clipboard_monitor(thread_id)))
}

// oracle: mutant dropping the clipboard owner without destroying its hidden monitor window.
#[test]
fn dropping_clipboard_destroys_its_monitor_window() {
    let (sender, receiver) = mpsc::channel();
    let (clipboard, monitor) = new_monitor(Proxy(sender));

    // SAFETY: The monitor handle belongs to this test's creating thread.
    let monitor_exists = unsafe { IsWindow(Some(monitor.0)) }.as_bool();
    assert!(monitor_exists);
    // SAFETY: The monitor handle belongs to this test's creating thread.
    let monitor_is_visible = unsafe { IsWindowVisible(monitor.0) }.as_bool();
    assert!(!monitor_is_visible);
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));

    drop(clipboard);

    // SAFETY: IsWindow accepts a handle whose window may already have been destroyed.
    let monitor_survived = unsafe { IsWindow(Some(monitor.0)) }.as_bool();
    assert!(
        !monitor_survived,
        "clipboard monitor survived its owner before the creating thread exited"
    );
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
}

// oracle: mutant leaking or double-releasing callback state after external window destruction.
#[test]
fn dropping_clipboard_after_external_window_destruction_releases_state() {
    let (sender, receiver) = mpsc::channel();
    let (clipboard, monitor) = new_monitor(Proxy(sender));

    // SAFETY: This test owns the monitor and destroys it on the creating thread.
    unsafe { DestroyWindow(monitor.0) }.expect("failed to destroy clipboard monitor externally");
    // SAFETY: IsWindow accepts a destroyed window handle.
    assert!(!unsafe { IsWindow(Some(monitor.0)) }.as_bool());
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));

    drop(clipboard);

    // SAFETY: No new window is created between destruction and this query.
    assert!(!unsafe { IsWindow(Some(monitor.0)) }.as_bool());
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
}

/// Moves a [`WinClipboard`] to another thread only to drop it there, as a .NET finalizer does.
struct DropElsewhere(WinClipboard);

// SAFETY: `WinClipboard::drop` on a foreign thread only posts its state to the creating thread, which tears it down.
unsafe impl Send for DropElsewhere {}

// oracle: mutant leaving the monitor window alive, or destroying it off its creating thread, after a cross-thread drop.
#[test]
fn dropping_clipboard_on_another_thread_destroys_its_monitor_window() {
    let (sender, receiver) = mpsc::channel();
    let (clipboard, monitor) = new_monitor(Proxy(sender));
    let clipboard = DropElsewhere(clipboard);

    thread::spawn(move || {
        // Binding the whole wrapper first keeps the closure from capturing the non-`Send` field alone.
        let wrapper = clipboard;
        let DropElsewhere(clipboard) = wrapper;
        drop(clipboard);
    })
    .join()
    .unwrap();

    // Windows fails `DestroyWindow` from any thread but the creating one, so the window must survive until this
    // thread handles the release.
    // SAFETY: The monitor handle belongs to this test's creating thread.
    let survived_foreign_drop = unsafe { IsWindow(Some(monitor.0)) }.as_bool();
    assert!(
        survived_foreign_drop,
        "clipboard monitor was destroyed off its creating thread"
    );

    pump_until_destroyed(monitor.0, "clipboard monitor survived a cross-thread drop");
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
}

/// Dispatches queued private messages for `window`, without handling clipboard updates.
#[track_caller]
fn pump_until_destroyed(window: HWND, failure: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW, WM_USER};

    let mut message = MSG::default();
    // SAFETY: The window belongs to this thread; IsWindow accepts a destroyed handle.
    while unsafe { IsWindow(Some(window)) }.as_bool() {
        // The release and backend messages are already queued when the caller reaches this loop.
        // SAFETY: The message buffer is writable and the window belongs to this thread.
        let pending = unsafe { PeekMessageW(&mut message, Some(window), WM_USER, WM_APP - 1, PM_REMOVE) }.as_bool();
        assert!(pending, "{failure}");
        // SAFETY: The message came from this thread's queue.
        unsafe { DispatchMessageW(&message) };
    }
}

std::thread_local! {
    static PARKED_FOR_CALLBACK_DROP: core::cell::RefCell<Option<(WinClipboard, HWND)>> =
        const { core::cell::RefCell::new(None) };
}

/// Drops the clipboard parked in [`PARKED_FOR_CALLBACK_DROP`] from inside its first callback, while a handler is busy,
/// and reports whether the monitor window still existed right after.
#[derive(Debug)]
struct DropFromCallback(mpsc::Sender<bool>);

impl ClipboardMessageProxy for DropFromCallback {
    fn send_clipboard_message(&self, _: ClipboardMessage) {
        let Some((clipboard, monitor)) = PARKED_FOR_CALLBACK_DROP.with(|parked| parked.borrow_mut().take()) else {
            return;
        };
        drop(clipboard);
        // SAFETY: The callback runs on the monitor's creating thread; IsWindow accepts a destroyed handle.
        let monitor_exists = unsafe { IsWindow(Some(monitor)) }.as_bool();
        let _ = self.0.send(monitor_exists);
    }
}

// oracle: mutant tearing down inside a busy handler, or never destroying the monitor window after a deferred release.
#[test]
fn dropping_clipboard_from_its_own_callback_destroys_its_monitor_window_afterwards() {
    let (sender, receiver) = mpsc::channel();
    let (clipboard, monitor) = new_monitor(DropFromCallback(sender));
    let mut backend = clipboard.backend_factory().build_cliprdr_backend();
    PARKED_FOR_CALLBACK_DROP.with(|parked| *parked.borrow_mut() = Some((clipboard, monitor.0)));

    // With no local files, this is answered through the proxy without reading or writing the clipboard.
    backend.on_file_contents_request(FileContentsRequest {
        stream_id: 1,
        index: 0,
        flags: FileContentsFlags::SIZE,
        position: 0,
        requested_size: 8,
        data_id: None,
    });

    pump_until_destroyed(
        monitor.0,
        "clipboard monitor survived a release deferred by a busy handler",
    );
    let survived_inside_handler = receiver
        .try_recv()
        .expect("the clipboard was not dropped from inside its callback");
    assert!(
        survived_inside_handler,
        "clipboard monitor was destroyed while its handler was running"
    );
    drop(backend);
}

/// Dispatches all currently queued private messages for `window` without reading or writing the clipboard.
fn pump_monitor_messages(window: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW, WM_USER};

    let mut message = MSG::default();
    // SAFETY: The window belongs to this thread and the message buffer is writable.
    while unsafe { PeekMessageW(&mut message, Some(window), WM_USER, WM_APP - 1, PM_REMOVE) }.as_bool() {
        // SAFETY: The message came from this thread's queue.
        unsafe { DispatchMessageW(&message) };
    }
}

// oracle: mutant changing default WinClipboard sync policy or losing policy updates.
#[test]
fn win_clipboard_sync_policy_defaults_to_bidirectional_and_updates() {
    let (sender, _receiver) = mpsc::channel();
    let (clipboard, _monitor) = new_monitor(Proxy(sender));

    assert_eq!(clipboard.sync_policy(), ClipboardSyncPolicy::Bidirectional);
    assert!(!clipboard.owns_os_clipboard());

    for policy in [
        ClipboardSyncPolicy::Disabled,
        ClipboardSyncPolicy::LocalToRemote,
        ClipboardSyncPolicy::RemoteToLocal,
        ClipboardSyncPolicy::Bidirectional,
    ] {
        clipboard.set_sync_policy(policy);
        assert_eq!(clipboard.sync_policy(), policy);
    }
}

// oracle: mutant touching the OS clipboard or serving local data when local-to-remote sync is disabled.
#[test]
fn win_clipboard_disabled_policy_blocks_both_directions_without_touching_os_clipboard() {
    let (sender, receiver) = mpsc::channel();
    let (clipboard, monitor) = new_monitor(Proxy(sender));
    clipboard.set_sync_policy(ClipboardSyncPolicy::Disabled);

    let mut backend = clipboard.backend_factory().build_cliprdr_backend();
    // Initialization still completes with an empty format list so `Cliprdr` transitions to `Ready`.
    backend.on_request_format_list();
    pump_monitor_messages(monitor.0);
    assert!(matches!(
        receiver.try_recv(),
        Ok(ClipboardMessage::SendInitiateCopy(formats)) if formats.is_empty()
    ));

    backend.on_ready();
    pump_monitor_messages(monitor.0);
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));

    // Local clipboard updates and explicit sync calls are suppressed without opening the OS clipboard.
    // SAFETY: The monitor belongs to this thread and handles `WM_CLIPBOARDUPDATE` synchronously.
    let _ = unsafe { SendMessageW(monitor.0, WM_CLIPBOARDUPDATE, None, None) };
    clipboard.sync_local_clipboard();
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));

    // Remote reads receive error responses promptly without opening the OS clipboard.
    backend.on_format_data_request(FormatDataRequest {
        format: ClipboardFormatId::CF_UNICODETEXT,
    });
    backend.on_file_contents_request(FileContentsRequest {
        stream_id: 42,
        index: 0,
        flags: FileContentsFlags::SIZE,
        position: 0,
        requested_size: 8,
        data_id: None,
    });
    pump_monitor_messages(monitor.0);
    assert!(matches!(
        receiver.try_recv(),
        Ok(ClipboardMessage::SendFormatData(response)) if response.is_error()
    ));
    assert!(matches!(
        receiver.try_recv(),
        Ok(ClipboardMessage::SendFileContentsResponse(response)) if response.is_error() && response.stream_id() == 42
    ));

    // Remote offers are ignored without taking OS clipboard ownership.
    backend.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]);
    backend.on_remote_empty_copy();
    pump_monitor_messages(monitor.0);
    assert!(!clipboard.owns_os_clipboard());
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));

    // A delayed render for a standard format (such as CF_UNICODETEXT) must not fetch after an ignored remote offer.
    // SAFETY: The monitor belongs to this thread and handles `WM_RENDERFORMAT` synchronously.
    let _ = unsafe {
        SendMessageW(
            monitor.0,
            WM_RENDERFORMAT,
            Some(WPARAM(
                usize::try_from(ClipboardFormatId::CF_UNICODETEXT.value()).unwrap(),
            )),
            None,
        )
    };
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

// oracle: mutant allowing remote offers to overwrite the OS clipboard under LocalToRemote policy.
#[test]
fn win_clipboard_local_to_remote_ignores_remote_offers_without_taking_ownership() {
    let (sender, receiver) = mpsc::channel();
    let (clipboard, monitor) = new_monitor(Proxy(sender));
    clipboard.set_sync_policy(ClipboardSyncPolicy::LocalToRemote);

    let mut backend = clipboard.backend_factory().build_cliprdr_backend();
    backend.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]);
    backend.on_remote_empty_copy();
    pump_monitor_messages(monitor.0);

    assert!(!clipboard.owns_os_clipboard());
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

// oracle: mutant leaking local clipboard data or announcements under RemoteToLocal policy.
#[test]
fn win_clipboard_remote_to_local_blocks_local_announcements_and_reads() {
    let (sender, receiver) = mpsc::channel();
    let (clipboard, monitor) = new_monitor(Proxy(sender));
    clipboard.set_sync_policy(ClipboardSyncPolicy::RemoteToLocal);

    let mut backend = clipboard.backend_factory().build_cliprdr_backend();
    backend.on_request_format_list();
    pump_monitor_messages(monitor.0);
    assert!(matches!(
        receiver.try_recv(),
        Ok(ClipboardMessage::SendInitiateCopy(formats)) if formats.is_empty()
    ));

    // SAFETY: The monitor belongs to this thread and handles `WM_CLIPBOARDUPDATE` synchronously.
    let _ = unsafe { SendMessageW(monitor.0, WM_CLIPBOARDUPDATE, None, None) };
    clipboard.sync_local_clipboard();
    assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));

    backend.on_format_data_request(FormatDataRequest {
        format: ClipboardFormatId::CF_UNICODETEXT,
    });
    pump_monitor_messages(monitor.0);
    assert!(matches!(
        receiver.try_recv(),
        Ok(ClipboardMessage::SendFormatData(response)) if response.is_error()
    ));
}

// oracle: mutant hanging local paste or leaking post-disable remote updates when a disabled session already owns the clipboard.
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn disabled_session_still_renders_owned_text_and_ignores_new_remote_offers() {
    if !enabled() {
        return;
    }

    let harness = Harness::start();
    harness.command(LoopbackCommand::CopyFormats(
        vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)],
        "owned-before-disable".to_owned(),
    ));
    wait_until("the session owns the local clipboard", || harness.owns_os_clipboard());

    harness.set_sync_policy(ClipboardSyncPolicy::Disabled);
    assert!(harness.owns_os_clipboard());

    // Local paste of already-offered delay-rendered text completes cleanly without hanging.
    assert_eq!(read_clipboard_text().as_deref(), Some("owned-before-disable"));

    // Re-arm a fresh delay-rendered offer while Bidirectional, then disable and supersede remotely before pasting.
    harness.set_sync_policy(ClipboardSyncPolicy::Bidirectional);
    harness.command(LoopbackCommand::CopyFormats(
        vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)],
        "unrendered-before-disable".to_owned(),
    ));
    harness.synchronize();
    assert!(harness.owns_os_clipboard());

    harness.set_sync_policy(ClipboardSyncPolicy::Disabled);
    harness.command(LoopbackCommand::CopyFormats(
        vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)],
        "secret-after-disable".to_owned(),
    ));
    harness.synchronize();

    // The ignored remote update cleared stale delayed-render mappings so local paste returns promptly without leaking it.
    assert_eq!(read_clipboard_text(), None);
    harness.assert_no_errors();
}

// oracle: mutant stalling OLE file pastes from a session whose sync policy was switched to Disabled after offering files.
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn disabled_session_still_serves_owned_ole_files_for_local_paste() {
    if !enabled() {
        return;
    }

    let harness = Harness::start();
    let file = ServedFile::file(None, "keep.bin", 4096, 9);
    harness.command(LoopbackCommand::CopyFiles(vec![file.clone()]));
    wait_until("the session owns the OLE clipboard", || harness.owns_os_clipboard());

    harness.set_sync_policy(ClipboardSyncPolicy::Disabled);
    assert!(harness.owns_os_clipboard());

    let read = read_through_ole(0, 0, 4096);
    assert_eq!(read.files.len(), 1);
    assert_eq!(read.files[0].name, "keep.bin");
    assert_eq!(read.stream_size, 4096);
    assert_eq!(read.data, file.bytes(0, 4096));
    harness.assert_no_errors();
}

// oracle: mutant suppressing explicit sync_local_clipboard while active or leaking clipboard updates to disabled sessions.
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn sync_local_clipboard_pushes_local_text_to_active_tab_while_disabled_tab_stays_silent() {
    const SETTLE: Duration = Duration::from_millis(500);

    if !enabled() {
        return;
    }

    let first = Harness::start();
    let second = Harness::launch_with_policy(None, false, ClipboardSyncPolicy::Disabled);
    first.activate();
    second.activate();
    first.synchronize();
    second.synchronize();
    for _ in first.events.try_iter() {}
    for _ in second.events.try_iter() {}

    set_clipboard_text_win32().expect("set clipboard text using Win32");

    first.set_sync_policy(ClipboardSyncPolicy::Disabled);
    second.set_sync_policy(ClipboardSyncPolicy::Bidirectional);
    assert!(!first.owns_os_clipboard());
    assert!(!second.owns_os_clipboard());

    second.sync_local_clipboard();
    second.expect_text_remote_copy();
    second.command(LoopbackCommand::Paste(ClipboardFormatId::CF_UNICODETEXT));
    let response = second.expect_format_data_response();
    assert_eq!(
        response.to_unicode_string().unwrap(),
        "IRONRDP-\u{e9}\u{3a9}\u{6f22}\u{1f600}\r\nline two"
    );

    if let Ok(event) = first.events.recv_timeout(SETTLE) {
        panic!("disabled session unexpectedly forwarded a clipboard event: {event:?}");
    }

    // Calling sync_local_clipboard while already owning the OS clipboard must not clear the remote clipboard.
    second.command(LoopbackCommand::CopyFormats(
        vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)],
        "remote-owned-by-second".to_owned(),
    ));
    wait_until("second session owns the OS clipboard", || second.owns_os_clipboard());
    for _ in second.events.try_iter() {}
    second.sync_local_clipboard();
    if let Ok(event) = second.events.recv_timeout(SETTLE) {
        panic!("sync_local_clipboard unexpectedly emitted an event while owning the OS clipboard: {event:?}");
    }

    first.assert_no_errors();
    second.assert_no_errors();
}

// oracle: mutant leaving Cliprdr's cached local_file_list readable via FileGroupDescriptorW after disabling local-to-remote.
#[test]
#[ignore = "replaces the Windows clipboard contents, set IRONRDP_WIN_CLIPBOARD_LIVE=1 to run"]
fn disabling_local_to_remote_revokes_cached_local_file_list_through_cliprdr() {
    if !enabled() {
        return;
    }

    let source = TempDir::new();
    let secret = source.path().join("secret.txt");
    fs::write(&secret, b"confidential").unwrap();

    let harness = Harness::start();
    harness.deactivate();
    harness.synchronize();
    for _ in harness.events.try_iter() {}

    set_clipboard_files(&[&secret]);
    let file_list_format = harness.expect_event(|event| match event {
        ServerEvent::RemoteCopy(formats) => formats
            .iter()
            .find(|format| is_file_list_format(format))
            .map(ClipboardFormat::id),
        _ => None,
    });

    harness.set_sync_policy(ClipboardSyncPolicy::Disabled);
    harness.expect_event(|event| match event {
        ServerEvent::RemoteCopy(formats) if formats.is_empty() => Some(()),
        _ => None,
    });

    harness.command(LoopbackCommand::Paste(file_list_format));
    let response = harness.expect_format_data_response();
    assert!(
        response.is_error(),
        "disabled session leaked cached FileGroupDescriptorW metadata"
    );
    harness.assert_no_errors();
}
