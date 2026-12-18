//! The short-lived CLI: parse arguments, build a request (merging a `.rdp` file with overrides for
//! `connect`), send it to the daemon, and print the response.
//!
//! The CLI operates purely at the [`PropertySet`] level for connection config — it never calls
//! typed `ConfigBuilder` setters.
//!
//! For `connect`, property precedence from low to high is: `.rdp` file → `--prop` overrides →
//! named flags (`--server`/`--username`/…). The daemon's own overlay (`daemon-start --overlay`,
//! itself built from a `.rdp` file with `--prop` overrides layered on top) wins over all of that —
//! see `Daemon::connect` in `daemon.rs`.

#![allow(clippy::print_stdout, clippy::print_stderr)]

use core::fmt;
use core::str::FromStr;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::{ArgGroup, Args, CommandFactory as _, Parser, Subcommand, ValueEnum};
use ironrdp_cfg::{PropertySetExt as _, TargetAddr, TargetHost};
use ironrdp_input::MouseButton;
use ironrdp_propertyset::{PropertySet, Value};
use ironrdp_rpc::ipc::{
    AgentError, KeyFilter, MAX_CLIPBOARD_HTML_BYTES, MAX_CLIPBOARD_IMAGE_BYTES, MAX_UNICODE_TEXT_CHARS,
    NowExecutionKind, NowExecutionRequest, NowStream, OperationEvent, OperationEventKind, OperationInfo,
    OperationState, Payload, PenContactRequest, PenFrameRequest, PropValue, RailEvent, RailEventKind,
    RailExecuteRequest, RailWindowAction, RailWindowControlRequest, RailWindowInfo, RailWindowList, Request, Response,
    TouchContactRequest, TouchFrameRequest,
};
use ironrdp_rpc::transport::{self, Endpoint};

use crate::terminal_image;

/// IronRDP agent: a CLI-driven, daemon-backed RDP client.
#[derive(Parser, Debug)]
#[command(name = "ironrdp-agent", version, about, long_about = None)]
pub struct Cli {
    /// Print a structured, LLM-friendly guide to every operation and exit.
    #[arg(long, global = true)]
    help_agent: bool,

    /// Override the IPC endpoint (defaults to the per-user socket/pipe).
    #[arg(long, global = true)]
    endpoint: Option<String>,

    /// Select the local RPC backend.
    #[arg(long, global = true, value_enum, default_value_t = Backend::Daemon)]
    backend: Backend,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Manage the daemon that owns the RDP session.
    #[command(subcommand)]
    Daemon(DaemonCommand),
    /// List or disconnect the RDP session (the daemon keeps running).
    #[command(subcommand)]
    Session(SessionCommand),
    /// Legacy foreground alias for `daemon start --foreground`.
    #[command(hide = true)]
    DaemonStart(DaemonArgs),
    /// Internal child entry point; startup settings arrive over a private IPC endpoint.
    #[command(hide = true)]
    DaemonChild {
        #[arg(long)]
        bootstrap: String,
    },
    /// Open an RDP session from a .rdp file and/or CLI overrides.
    Connect(ConnectArgs),
    /// Forward TCP through an RD Gateway tunnel without an RDP session: a fixed local
    /// port forward (SSH `-L`-style) or a SOCKS5 proxy a generic program can use.
    GwForward(GwForwardArgs),
    /// Manage server certificates trusted despite failing validation (known-certificates store).
    #[command(subcommand)]
    Cert(CertCommand),
    /// Disconnect the current RDP session, optionally checking the server first.
    Disconnect(DisconnectArgs),
    /// Log the user off the remote session through the NOW agent, ending the session on the host.
    Logoff(LogoffArgs),
    /// Report the current session status.
    Status,
    /// Wait without polling for a frame newer than one already seen, then report the session status.
    WaitFrame {
        /// The `frame: N` number from a status read before the action being waited on, or 0 for the first frame.
        #[arg(long)]
        after_frame: u64,
        /// Maximum wait time in milliseconds, capped at 60,000.
        #[arg(long, default_value_t = 30_000)]
        timeout_ms: u32,
    },
    /// Query the live session properties.
    QueryProps(QueryPropsArgs),
    /// Print the RDP session's captured log lines (from the daemon's in-memory ring buffer).
    QueryLogs(QueryLogsArgs),
    /// Capture the current frame (cursor included) as a PNG written to disk or rendered inline in the terminal.
    Screenshot(ScreenshotArgs),
    /// Show the live session in this terminal and forward mouse and keyboard input to it (Ctrl+] detaches).
    Attach(AttachArgs),
    /// Move the mouse pointer to an absolute position.
    MouseMove {
        #[arg(long)]
        x: u16,
        #[arg(long)]
        y: u16,
    },
    /// Press or release a mouse button.
    MouseButton {
        #[arg(long, value_enum)]
        button: CliMouseButton,
        #[arg(long, action = clap::ArgAction::Set)]
        pressed: bool,
    },
    /// Rotate the mouse wheel (negative delta scrolls down/left).
    Wheel {
        #[arg(long, allow_hyphen_values = true)]
        delta: i16,
        #[arg(long)]
        horizontal: bool,
    },
    /// Press or release a key identified by its RDP scancode.
    KeyScancode {
        #[arg(long, value_parser = parse_scancode)]
        scancode: u16,
        #[arg(long, action = clap::ArgAction::Set)]
        pressed: bool,
    },
    /// Press or release a key identified by a Unicode character.
    KeyUnicode {
        #[arg(long = "char")]
        character: char,
        #[arg(long, action = clap::ArgAction::Set)]
        pressed: bool,
    },
    /// Type bounded Unicode text without exposing a bulk-input operation to ActiveX.
    TypeUnicode {
        #[arg(long, value_parser = parse_unicode_text)]
        text: String,
    },
    /// Print the last text received from the remote clipboard, if any.
    ClipboardGet,
    /// Set the local clipboard text and advertise it to the remote (`CF_UNICODETEXT` only).
    ClipboardSet {
        #[arg(long)]
        text: String,
    },
    /// Write the last image received from the remote clipboard to disk as a PNG, if any.
    ClipboardGetImage(ClipboardGetImageArgs),
    /// Set the local clipboard image from a PNG file and advertise it to the remote
    /// (`CF_DIB`/`CF_DIBV5`).
    ClipboardSetImage(ClipboardSetImageArgs),
    /// Print the last HTML fragment received from the remote clipboard, if any.
    ClipboardGetHtml,
    /// Set the local clipboard HTML fragment and advertise it to the remote (`HTML Format`).
    ClipboardSetHtml {
        #[arg(long, value_parser = parse_clipboard_html)]
        html: String,
    },
    /// Offer local files to the remote via the clipboard file-list mechanism. Each path names a
    /// single regular file; a directory is rejected.
    ClipboardSetFiles(ClipboardSetFilesArgs),
    /// List the remote's currently offered files, if any (metadata only; nothing is fetched).
    ClipboardListFiles,
    /// Fetch one file's full contents from the remote by its position in the last
    /// `clipboard-list-files` listing.
    ClipboardGetFile(ClipboardGetFileArgs),
    /// Send one MS-RDPEI touch contact sample (legal flag sets only).
    Touch {
        #[arg(long, default_value_t = 0)]
        contact_id: u8,
        #[arg(long, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, allow_hyphen_values = true)]
        y: i32,
        #[arg(long, value_enum)]
        action: CliTouchAction,
        #[arg(long, default_value_t = 0)]
        encode_time: u32,
        #[arg(long, default_value_t = 0)]
        frame_offset: u64,
    },
    /// Tap once via MS-RDPEI (one touch PDU: DOWN then out-of-range UP).
    TouchTap {
        #[arg(long, default_value_t = 0)]
        contact_id: u8,
        #[arg(long, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, allow_hyphen_values = true)]
        y: i32,
    },
    /// Send one multi-contact MS-RDPEI touch frame (`id:x:y:action` entries).
    TouchFrame {
        /// Contacts as `id:x:y:action` (action uses the same names as `touch --action`).
        #[arg(long = "contact", required = true, num_args = 1..)]
        contacts: Vec<String>,
        #[arg(long, default_value_t = 0)]
        encode_time: u32,
        #[arg(long, default_value_t = 0)]
        frame_offset: u64,
    },
    /// Send one MS-RDPEI pen contact sample (legal flag sets only).
    Pen {
        #[arg(long, default_value_t = 0)]
        device_id: u8,
        #[arg(long, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, allow_hyphen_values = true)]
        y: i32,
        #[arg(long, value_enum)]
        action: CliPenAction,
        #[arg(long, default_value_t = 0)]
        encode_time: u32,
        #[arg(long, default_value_t = 0)]
        frame_offset: u64,
        #[arg(long)]
        pressure: Option<u32>,
        #[arg(long)]
        rotation: Option<u16>,
        #[arg(long, allow_hyphen_values = true)]
        tilt_x: Option<i16>,
        #[arg(long, allow_hyphen_values = true)]
        tilt_y: Option<i16>,
        #[arg(long, default_value_t = false)]
        eraser: bool,
        #[arg(long, default_value_t = false)]
        inverted: bool,
    },
    /// Tap once via MS-RDPEI pen (one pen PDU: DOWN then out-of-range UP).
    PenTap {
        #[arg(long, default_value_t = 0)]
        device_id: u8,
        #[arg(long, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, allow_hyphen_values = true)]
        y: i32,
        #[arg(long)]
        pressure: Option<u32>,
    },
    /// Dismiss a hovering MS-RDPEI touch contact.
    DismissHovering {
        #[arg(long, default_value_t = 0)]
        contact_id: u8,
    },
    /// Resize the remote desktop.
    Resize {
        #[arg(long)]
        width: u16,
        #[arg(long)]
        height: u16,
    },
    /// Execute commands over the session's NOW DVC endpoint.
    Now(NowArgs),
    /// Inspect and exercise the validated, headless RemoteApp/RAIL audit plane.
    Rail(RailArgs),
    /// List and answer the questions a remote browser asks through its NOW-BROWSER channel.
    Browser(BrowserArgs),
    /// Windows Sandbox lifecycle helpers via WindowsSandboxServer gRPC.
    #[cfg(windows)]
    Sandbox(SandboxArgs),
}

#[derive(Subcommand, Debug)]
enum DaemonCommand {
    /// Launch the daemon in the background; use --foreground to keep it in this terminal.
    Start(DaemonStartArgs),
    /// Show whether the selected daemon is running and its session state.
    Status,
    /// List the selected daemon if it is running.
    List,
    /// Gracefully shut down the selected daemon.
    Stop,
}

#[derive(Subcommand, Debug)]
enum SessionCommand {
    /// Show the active RDP session and how to disconnect it.
    List,
    /// Disconnect the current RDP session without stopping the daemon.
    Disconnect(DisconnectArgs),
    /// Log the user off the remote session through the NOW agent, ending the session on the host.
    Logoff(LogoffArgs),
    /// Report what the server sent about the session: its ID, the logon, the network and the monitors.
    Info(SessionInfoArgs),
}

#[derive(Args, Debug)]
struct SessionInfoArgs {
    /// Output format for the session facts.
    #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
    format: OutputFormat,
}

#[derive(Args, Debug)]
struct DisconnectArgs {
    /// Disconnect only if the current session belongs to this host[:port].
    #[arg(long)]
    server: Option<String>,
}

#[derive(Args, Debug)]
struct LogoffArgs {
    /// Seconds to wait for the host to end the session after the logoff request.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=3600))]
    timeout_secs: u64,
}

#[derive(Args, Debug)]
struct DaemonStartArgs {
    #[command(flatten)]
    daemon: DaemonArgs,
    /// Run in this terminal rather than launching a background process.
    #[arg(long)]
    foreground: bool,
}

#[cfg(windows)]
#[derive(Args, Debug)]
struct SandboxArgs {
    #[command(subcommand)]
    command: SandboxCommand,
}

#[cfg(windows)]
#[derive(Subcommand, Debug)]
enum SandboxCommand {
    /// Start a sandbox through the running WindowsSandboxServer.
    Start {
        /// Optional sandbox ID. The server generates one when omitted.
        #[arg(long, value_name = "GUID")]
        id: Option<String>,
        /// Read Windows Sandbox configuration XML from this file.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
    },
    /// List running sandbox ids (`EnumerateSandboxVMs`).
    List,
    /// Show RDP config for a sandbox (password redacted).
    Config {
        /// Sandbox id from `wsb start` / `sandbox list`.
        id: String,
    },
    /// Shut down a running sandbox (`ShutdownSandbox`).
    Stop { id: String },
}

#[derive(Subcommand, Debug)]
enum CertCommand {
    /// Trust one certificate for an endpoint, replacing any certificate trusted for it before.
    ///
    /// Copy both values from the `status` message of a connection that failed certificate
    /// validation, after verifying the fingerprint out of band.
    Trust {
        /// Server endpoint as `HOST[:PORT]` (port defaults to 3389).
        endpoint: String,
        /// SHA-256 fingerprint of the certificate (64 hex digits, `:` separators allowed).
        fingerprint: ironrdp_daemon::known_certificates::Fingerprint,
    },
    /// List trusted certificates.
    List,
    /// Stop trusting the certificate for an endpoint.
    Remove {
        /// Server endpoint as `HOST[:PORT]` (port defaults to 3389).
        endpoint: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Backend {
    Daemon,
    ActiveX,
}

#[derive(Args, Debug)]
struct NowArgs {
    /// Output format for NOW metadata and events. Human output preserves stdout/stderr bytes.
    #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
    format: OutputFormat,
    #[command(subcommand)]
    command: NowCommand,
}

#[derive(Subcommand, Debug)]
enum NowCommand {
    /// Negotiate and display supported NOW capabilities.
    Capabilities,
    /// Submit an untracked generic Run request.
    Run(NowRunArgs),
    /// Execute a Windows PowerShell command.
    Powershell(PowerShellArgs),
    /// Execute a PowerShell 7 command.
    Pwsh(PowerShellArgs),
    /// Execute a Process or Batch request.
    Exec(NowExecArgs),
    /// Cancel an active tracked operation.
    Cancel { operation_id: u64 },
    /// List retained daemon-owned operations.
    List,
    /// Show one retained operation.
    Status { operation_id: u64 },
    /// Replay retained output and follow a running operation.
    Attach {
        operation_id: u64,
        /// Only replay events with a sequence greater than this value.
        #[arg(long)]
        after_sequence: Option<u64>,
    },
    /// Forward a raw stdin chunk to an active operation.
    Stdin(NowStdinArgs),
    /// Display the local NOW endpoint state without making a new connection.
    Diagnostics,
}

#[derive(Args, Debug)]
struct BrowserArgs {
    /// Output format for browser prompts.
    #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
    format: OutputFormat,
    #[command(subcommand)]
    command: BrowserCommand,
}

#[derive(Subcommand, Debug)]
enum BrowserCommand {
    /// List the open prompts: permission requests and JavaScript dialogs.
    Prompts,
    /// Answer an open prompt.
    Answer {
        /// The prompt, as `browser prompts` lists it.
        #[arg(long)]
        id: u32,
        #[arg(long, value_enum)]
        decision: CliBrowserDecision,
        /// How long a permission answer lasts; defaults to the shortest the prompt offers.
        #[arg(long, value_enum)]
        scope: Option<CliBrowserScope>,
        /// The text to return from a JavaScript prompt answered with `allow`; defaults to its
        /// default text.
        #[arg(long)]
        text: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliBrowserDecision {
    Allow,
    Deny,
    Dismiss,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliBrowserScope {
    Once,
    Session,
    Persistent,
}

#[derive(Args, Debug)]
struct RailArgs {
    /// Output format for RAIL evidence.
    #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
    format: OutputFormat,
    #[command(subcommand)]
    command: RailCommand,
}

#[derive(Subcommand, Debug)]
enum RailCommand {
    /// Display the current RAIL handshake and pending-launch state.
    Status,
    /// Display validated RAIL events retained by the daemon.
    Events {
        /// Only show events with a sequence greater than this value.
        #[arg(long)]
        after_sequence: Option<u64>,
    },
    /// Wait for the next validated RAIL event without polling.
    Wait {
        /// Only return events with a sequence greater than this value.
        #[arg(long)]
        after_sequence: Option<u64>,
        /// Maximum wait time in milliseconds, capped at 60,000.
        #[arg(long, default_value_t = 30_000)]
        timeout_ms: u32,
    },
    /// Queue a RemoteApp launch without exposing raw protocol injection.
    Execute {
        /// Remote executable path or alias.
        executable: String,
        /// Initial remote working directory.
        #[arg(long)]
        working_directory: Option<String>,
        /// Command-line arguments for the executable.
        #[arg(long)]
        arguments: Option<String>,
        /// RAIL Execute flags.
        #[arg(long, default_value_t = 0)]
        flags: u16,
    },
    /// List the RemoteApp windows the server announced.
    Windows,
    /// Ask the server to act on one announced RemoteApp window.
    Window {
        /// Window ID, decimal or `0x`-prefixed hexadecimal.
        #[arg(value_parser = parse_u32)]
        window_id: u32,
        #[command(subcommand)]
        action: RailWindowCommand,
    },
}

#[derive(Subcommand, Debug)]
enum RailWindowCommand {
    /// Bring the window to the foreground.
    Activate,
    /// Close the window (`SC_CLOSE`).
    Close,
    /// Minimize the window (`SC_MINIMIZE`).
    Minimize,
    /// Maximize the window (`SC_MAXIMIZE`).
    Maximize,
    /// Restore the window (`SC_RESTORE`).
    Restore,
    /// Move or resize the window to a rectangle in server desktop coordinates, right and bottom exclusive.
    Move {
        #[arg(long, allow_negative_numbers = true)]
        left: i16,
        #[arg(long, allow_negative_numbers = true)]
        top: i16,
        #[arg(long, allow_negative_numbers = true)]
        right: i16,
        #[arg(long, allow_negative_numbers = true)]
        bottom: i16,
    },
    /// Send a raw `SC_*` system command value, decimal or `0x`-prefixed hexadecimal.
    Command {
        #[arg(value_parser = parse_scancode)]
        command: u16,
    },
}

#[derive(Args, Debug)]
struct NowRunArgs {
    /// Remote file or URI to open, without command-line arguments.
    command: String,
    /// Optional remote working directory.
    #[arg(long)]
    directory: Option<String>,
}

#[derive(Args, Debug)]
struct NowExecArgs {
    #[command(subcommand)]
    command: NowExecCommand,
}

#[derive(Subcommand, Debug)]
enum NowExecCommand {
    /// Execute a program via Windows CreateProcess.
    Process(ProcessArgs),
    /// Execute a Windows batch command.
    Batch(CommandArgs),
}

#[derive(Args, Debug)]
struct ProcessArgs {
    /// Program filename.
    filename: String,
    /// Command-line parameters passed to the program.
    #[arg(long)]
    parameters: Option<String>,
    #[command(flatten)]
    common: CommonExecutionArgs,
}

#[derive(Args, Debug)]
struct PowerShellArgs {
    /// PowerShell script or command.
    command: String,
    /// Opt out of the default `-NoProfile` behavior.
    #[arg(long)]
    profile: bool,
    /// Opt out of the default `-NonInteractive` behavior.
    #[arg(long)]
    interactive: bool,
    #[command(flatten)]
    common: CommonExecutionArgs,
}

#[derive(Args, Debug)]
struct CommandArgs {
    /// Batch command.
    command: String,
    #[command(flatten)]
    common: CommonExecutionArgs,
}

#[derive(Args, Debug)]
struct CommonExecutionArgs {
    /// Optional remote working directory.
    #[arg(long)]
    directory: Option<String>,
    /// Read initial stdin bytes from this file. Use `-` for this CLI's standard input.
    #[arg(long, value_name = "FILE")]
    stdin: Option<PathBuf>,
    /// Remote execution timeout in seconds.
    #[arg(long)]
    timeout: Option<u64>,
    /// Submit the command detached. Detached commands cannot receive stdin, output, or results.
    #[arg(long)]
    detached: bool,
    /// Write the daemon-owned operation ID to this file after local submission.
    #[arg(long)]
    operation_id_file: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct NowStdinArgs {
    /// Daemon-owned operation identity.
    operation_id: u64,
    /// Read raw bytes from this file. Use `-` for this CLI's standard input.
    #[arg(long, value_name = "FILE")]
    input: PathBuf,
    /// Mark this chunk as the final stdin chunk.
    #[arg(long)]
    last: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OutputFormat {
    /// Human-readable metadata; raw stdout/stderr are written unchanged.
    Human,
    /// One JSON document for the reply or completed stream.
    Json,
    /// One JSON object per reply/event.
    Ndjson,
}

const MAX_JSON_STREAM_EVENTS: usize = 8 * 1024;
const MAX_JSON_STREAM_OUTPUT: usize = 2 * 1024 * 1024;

/// A daemon-provided error that must be rendered according to the selected output format.
#[derive(Debug)]
struct DaemonRequestError(AgentError);

impl fmt::Display for DaemonRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl core::error::Error for DaemonRequestError {}

#[derive(Args, Debug)]
struct DaemonArgs {
    /// Path to a .rdp file whose properties are preloaded as an overlay applied to every `connect`
    /// (overlay wins). Use this to provision any setting out of band â€” credentials in particular
    /// (e.g. `ClearTextPassword`), so a caller never needs to supply them; `status` then reports
    /// `credentials loaded: true`.
    #[arg(long)]
    overlay: Option<PathBuf>,
    /// Arbitrary overlay property override (repeatable): `KEY:TYPE:VALUE`, the same grammar as one
    /// `.rdp` file line (`TYPE` is `i` for integer or `s` for string), e.g.
    /// `--prop ironrdp_autologon:i:1`. Applied on top of `--overlay`, so it lets an operator set any
    /// property without a dedicated flag existing for it.
    #[arg(long = "prop", value_name = "KEY:TYPE:VALUE")]
    prop: Vec<PropOverride>,
    /// Skip TLS certificate and hostname validation for this daemon.
    ///
    /// Use only for an explicitly authorized test endpoint. This startup-only flag accepts any
    /// certificate and is vulnerable to on-path attacks.
    #[arg(long)]
    skip_certificate_check: bool,
    /// Named local Windows volume exposed as an RDPDR filesystem drive.
    ///
    /// Repeat this flag to redirect multiple volumes. `NAME` is protocol-visible
    /// and must be unique.
    #[cfg(windows)]
    #[arg(long = "rdpdr-drive", value_name = "NAME=VOLUME_ROOT", value_parser = parse_rdpdr_drive)]
    rdpdr_drives: Vec<ironrdp_daemon::daemon::RdpdrDriveConfig>,
    /// Existing absolute directory exposed as the download-only RDPDR device DL.
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    #[arg(long, value_name = "DIRECTORY", value_parser = parse_rdpdr_download_dir)]
    rdpdr_download_dir: Option<PathBuf>,
    /// Enable Windows WinSCard smartcard redirection for every connect (Windows only).
    ///
    /// Equivalent to preloading `ironrdp_smartcard:i:1`. Connect can still disable with
    /// `--prop ironrdp_smartcard:i:0`, or enable without this flag via that property / sandbox
    /// `SmartCardRedirection`.
    #[cfg(windows)]
    #[arg(long)]
    smartcard: bool,
    /// Decline a remote browser's NOW-BROWSER channel, so the browser draws its prompts in the
    /// remote desktop instead of handing them to `ironrdp-agent browser`.
    #[arg(long)]
    no_browser_channel: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum RemoteGuardArg {
    Negotiate,
    Ntlm,
    Kerberos,
}

#[derive(Args, Debug)]
struct ConnectArgs {
    /// Path to a .rdp file to read the base configuration from.
    #[arg(long)]
    rdp_file: Option<PathBuf>,
    /// Arbitrary property override (repeatable): `KEY:TYPE:VALUE`, the same grammar as one `.rdp`
    /// file line (`TYPE` is `i` for integer or `s` for string), e.g. `--prop
    /// ironrdp_autologon:i:1 --prop username:s:admin`. Applied on top of `--rdp-file` but under the
    /// named flags below (e.g. `--username`), which always win for the same key. Use this to set
    /// any property without a dedicated flag existing for it.
    #[arg(long = "prop", value_name = "KEY:TYPE:VALUE")]
    prop: Vec<PropOverride>,
    /// RDP server address (host[:port]). Overrides the .rdp file.
    #[arg(long, env = "RDP_HOSTNAME")]
    server: Option<String>,
    /// RDP account user name. Overrides the .rdp file.
    #[arg(short, long, env = "RDP_USERNAME")]
    username: Option<String>,
    /// RDP account password. Overrides the .rdp file.
    #[arg(short, long, env = "RDP_PASSWORD", hide_env_values = true)]
    password: Option<String>,
    /// RDP account domain. Overrides the .rdp file.
    #[arg(short, long)]
    domain: Option<String>,
    /// Require experimental Remote Credential Guard; restricts credential redirection to one
    /// package with `kerberos` or `ntlm`, and defaults to `negotiate` (both, target picks).
    #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "negotiate")]
    remote_guard: Option<RemoteGuardArg>,
    /// Require Restricted Admin Mode: authenticate with CredSSP but delegate no credentials, so
    /// the remote session runs as the target computer's network identity. Fails if the server
    /// does not support it.
    #[arg(long, conflicts_with = "remote_guard")]
    restricted_admin: bool,
    /// Tracing filter directive applied to this session's log capture (e.g.
    /// `ironrdp_connector=trace`), layered on top of the default `debug` level. Use it to raise
    /// verbosity up-front when troubleshooting a connection.
    #[arg(long)]
    log_directive: Option<String>,
    /// Connect to a running Windows Sandbox by id (fetches pipe path + creds via gRPC).
    /// Prefer creating the VM with `wsb start` first.
    #[cfg(windows)]
    #[arg(long, value_name = "GUID", conflicts_with_all = ["server", "sandbox_pipe"])]
    sandbox_id: Option<String>,
    /// Low-level escape hatch: connect over a Windows Sandbox named pipe path
    /// (`\\.\pipe\{VMId}` or bare VMId). Requires `--username` / `--password`.
    #[cfg(windows)]
    #[arg(long, value_name = "PIPE", conflicts_with = "server")]
    sandbox_pipe: Option<String>,
    /// Connect to a Hyper-V VM console by VM ID. Defaults the Hyper-V host to localhost.
    #[cfg(windows)]
    #[arg(long, value_name = "VM_ID", conflicts_with_all = ["sandbox_id", "sandbox_pipe"])]
    vmconnect: Option<String>,
    /// Use the Hyper-V basic console instead of Enhanced Session mode.
    #[cfg(windows)]
    #[arg(long, requires = "vmconnect")]
    vmconnect_basic: bool,
    /// Authenticate the Hyper-V host with the current Windows logon token.
    #[cfg(windows)]
    #[arg(long, requires = "vmconnect")]
    vmconnect_current_user: bool,
    /// Connect over a Hyper-V socket to this service ID inside the VM that `--server` names by its
    /// VM ID, like `mstsc /v:{VMId} /hvsocketserviceid:{ServiceId}` does for WSLg.
    /// Uses standard RDP security; credentials are optional.
    #[cfg(windows)]
    #[arg(long, value_name = "GUID", conflicts_with_all = ["sandbox_id", "sandbox_pipe", "vmconnect"])]
    hvsocket_service_id: Option<String>,
    /// Object directory of WSLg's shared memory sections, such as `WSL\{VMId}\wslg`, like
    /// `msrdc /wslgsharedmemorypath:`. RemoteApp windows are then presented from shared memory.
    #[cfg(windows)]
    #[arg(long, value_name = "DIRECTORY")]
    wslg_shared_memory_path: Option<String>,
    /// Load the dynamic virtual channel plugin registered as NAME under
    /// `Software\Microsoft\Terminal Server Client\Default\OptionalAddIns` (current user first, then the
    /// machine), like `mstsc /plugin:NAME`. Repeatable. WSLg's start-menu plugin is `WSLDVC_PACKAGE`.
    #[cfg(windows)]
    #[arg(long = "plugin", value_name = "NAME")]
    plugins: Vec<String>,
    /// Never prompt to accept an untrusted server certificate. Without it, an interactive terminal
    /// waits for the connection outcome and, like mstsc, offers to accept a certificate that failed
    /// validation once or permanently.
    #[arg(long)]
    no_prompt: bool,
    /// Stay until the session ends, the way an RDP client window does: exit with success when the
    /// session ends gracefully and with an error when it fails. When the daemon already has an
    /// active session to the same server and port, wait on that session instead of refusing to connect, so
    /// a supervisor that restarts this command does not lose a live session.
    #[arg(long)]
    wait: bool,
    /// Require a running daemon instead of starting the default one automatically.
    #[arg(long, conflicts_with = "auto_start")]
    no_auto_start: bool,
    /// Start a daemon at an explicit --endpoint when none is running.
    #[arg(long, conflicts_with = "no_auto_start")]
    auto_start: bool,
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("forward_mode").required(true).args(["socks5", "target"])))]
struct GwForwardArgs {
    /// Local listen address (host:port) for the forwarder / proxy.
    #[arg(long, default_value = "127.0.0.1:1080")]
    listen: String,
    /// SOCKS5 proxy mode: each client CONNECT names its own destination. Conflicts
    /// with `--target`.
    #[arg(long)]
    socks5: bool,
    /// Fixed forward target (host:port). Conflicts with `--socks5`. IPv6 must be
    /// bracketed (`[2001:db8::1]:22`).
    #[arg(long, value_name = "HOST:PORT")]
    target: Option<String>,
    /// RD Gateway server address (host[:port]). Enables the gateway tunnel.
    #[arg(long, env = "RDG_HOSTNAME")]
    gateway: Option<String>,
    /// RD Gateway user name. Defaults to the RDP username when unset, matching mstsc's
    /// shared-credential behavior.
    #[arg(long, env = "RDG_USERNAME")]
    gateway_username: Option<String>,
    /// RD Gateway password. Defaults to the RDP password when unset.
    #[arg(long, env = "RDG_PASSWORD", hide_env_values = true)]
    gateway_password: Option<String>,
    /// RDP account user name, used as the default gateway username.
    #[arg(short, long, env = "RDP_USERNAME")]
    username: Option<String>,
    /// RDP account password, used as the default gateway password.
    #[arg(short, long, env = "RDP_PASSWORD", hide_env_values = true)]
    password: Option<String>,
}

#[derive(Args, Debug)]
struct QueryPropsArgs {
    /// Only show keys containing this substring (case-insensitive).
    #[arg(long, conflicts_with = "prefix")]
    filter: Option<String>,
    /// Only show keys starting with this prefix (case-insensitive).
    #[arg(long)]
    prefix: Option<String>,
}

#[derive(Args, Debug)]
struct QueryLogsArgs {
    /// Only show lines containing this substring.
    #[arg(long)]
    substring: Option<String>,
    /// Only show the last N retained lines.
    #[arg(long)]
    last: Option<u32>,
}

#[derive(Args, Debug)]
struct ScreenshotArgs {
    /// Destination PNG path (defaults to `screenshot.png` in the current directory).
    #[arg(conflicts_with = "terminal")]
    path: Option<PathBuf>,
    /// Render the frame inline in the terminal instead of writing a file.
    #[arg(short, long)]
    terminal: bool,
    /// Terminal graphics protocol used with `--terminal`.
    #[arg(long, value_enum, default_value_t = terminal_image::Protocol::Auto, requires = "terminal")]
    protocol: terminal_image::Protocol,
    /// Maximum image width in terminal columns with `--terminal` (defaults to the terminal width).
    #[arg(long, requires = "terminal")]
    columns: Option<u16>,
}

#[derive(Args, Debug)]
struct AttachArgs {
    /// Terminal graphics protocol.
    #[arg(long, value_enum, default_value_t = terminal_image::Protocol::Auto)]
    protocol: terminal_image::Protocol,
    /// Frame refresh interval in milliseconds.
    #[arg(long, default_value_t = 250, value_parser = clap::value_parser!(u64).range(50..=10_000))]
    interval_ms: u64,
    /// Terminal cell size in pixels as `WIDTHxHEIGHT`, for mapping clicks when the terminal does
    /// not report it (defaults to 10x20, the cell Windows Terminal uses for Sixel).
    #[arg(long, value_parser = parse_cell_size)]
    cell_size: Option<(u32, u32)>,
    /// Legacy flag; automatic fitting is now enabled by default.
    #[arg(long, hide = true, conflicts_with = "no_fit")]
    fit: bool,
    /// Do not automatically resize the remote desktop on attach or terminal resize.
    /// Use Ctrl+\ or the Fit button to resize once.
    #[arg(long)]
    no_fit: bool,
}

fn parse_cell_size(input: &str) -> Result<(u32, u32), String> {
    let (width, height) = input
        .split_once(['x', 'X'])
        .ok_or_else(|| "expected WIDTHxHEIGHT, for example 10x20".to_owned())?;
    let parse = |value: &str| match value.trim().parse::<u32>() {
        Ok(value @ 1..=1000) => Ok(value),
        _ => Err(format!("invalid cell dimension `{value}`")),
    };
    Ok((parse(width)?, parse(height)?))
}

#[derive(Args, Debug)]
struct ClipboardGetImageArgs {
    /// Destination PNG path (defaults to `clipboard.png` in the current directory).
    path: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct ClipboardSetImageArgs {
    /// Source PNG path.
    path: PathBuf,
}

#[derive(Args, Debug)]
struct ClipboardSetFilesArgs {
    /// One or more local file paths to offer. A directory is rejected; folders are not supported.
    #[arg(required = true)]
    paths: Vec<PathBuf>,
}

#[derive(Args, Debug)]
struct ClipboardGetFileArgs {
    /// Position in the last `clipboard-list-files` listing.
    index: i32,
    /// Destination path. Required rather than defaulted from the remote's own file name, which
    /// is untrusted input (the same reasoning `ironrdp_cliprdr`'s own docs give for not writing
    /// a remote-supplied name straight to disk).
    #[arg(long = "out")]
    out: PathBuf,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliMouseButton {
    Left,
    Middle,
    Right,
    X1,
    X2,
}

impl CliMouseButton {
    fn into_button(self) -> MouseButton {
        match self {
            Self::Left => MouseButton::Left,
            Self::Middle => MouseButton::Middle,
            Self::Right => MouseButton::Right,
            Self::X1 => MouseButton::X1,
            Self::X2 => MouseButton::X2,
        }
    }
}

/// A single `--prop KEY:TYPE:VALUE` override, parsed with the same grammar as one `.rdp` file line
/// (see `ironrdp_rdpfile::load`): `TYPE` is `i` for integer or `s` for string.
#[derive(Clone, Debug)]
struct PropOverride {
    key: String,
    value: Value,
}

impl FromStr for PropOverride {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let mut parts = input.splitn(3, ':');
        let (Some(key), Some(ty), Some(value)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("malformed --prop '{input}', expected KEY:TYPE:VALUE"));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(format!("empty key in --prop '{input}', expected KEY:TYPE:VALUE"));
        }
        let value = match ty {
            "i" => value
                .parse::<i64>()
                .map(Value::from)
                .map_err(|_| format!("invalid integer value in --prop '{input}'"))?,
            "s" => Value::from(value),
            other => {
                return Err(format!(
                    "unknown type '{other}' in --prop '{input}', expected 'i' or 's'"
                ));
            }
        };
        Ok(Self {
            key: key.to_owned(),
            value,
        })
    }
}

/// Applies `--prop` overrides onto `properties`, in argument order (last one for a given key wins).
fn apply_prop_overrides(properties: &mut PropertySet, overrides: Vec<PropOverride>) {
    for over in overrides {
        properties.insert(over.key, over.value);
    }
}

/// Parses an RDP scancode in decimal or `0x`-prefixed hexadecimal.
fn parse_scancode(input: &str) -> Result<u16, core::num::ParseIntError> {
    if let Some(hex) = input.strip_prefix("0x").or_else(|| input.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16)
    } else {
        input.parse()
    }
}

fn parse_u32(input: &str) -> Result<u32, core::num::ParseIntError> {
    if let Some(hex) = input.strip_prefix("0x").or_else(|| input.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16)
    } else {
        input.parse()
    }
}

fn parse_unicode_text(input: &str) -> Result<String, String> {
    let char_count = input.chars().count();
    if char_count == 0 {
        return Err("text must not be empty".to_owned());
    }
    if char_count > MAX_UNICODE_TEXT_CHARS {
        return Err(format!(
            "text must contain at most {MAX_UNICODE_TEXT_CHARS} Unicode characters"
        ));
    }
    Ok(input.to_owned())
}

fn parse_clipboard_html(input: &str) -> Result<String, String> {
    if input.len() > MAX_CLIPBOARD_HTML_BYTES {
        return Err(format!(
            "html must be at most {MAX_CLIPBOARD_HTML_BYTES} bytes, got {}",
            input.len()
        ));
    }
    Ok(input.to_owned())
}

#[cfg(windows)]
fn parse_rdpdr_drive(input: &str) -> Result<ironrdp_daemon::daemon::RdpdrDriveConfig, String> {
    let (display_name, root_path) = input
        .split_once('=')
        .ok_or_else(|| "rdpdr drive must use NAME=VOLUME_ROOT syntax".to_owned())?;
    ironrdp_daemon::daemon::RdpdrDriveConfig::new(PathBuf::from(root_path), display_name.to_owned())
        .map_err(|error| error.to_string())
}

/// Legal MS-RDPEI pen contact transitions for agent testing.
#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliPenAction {
    /// DOWN | INRANGE | INCONTACT
    Down,
    /// UPDATE | INRANGE | INCONTACT
    Move,
    /// UP | INRANGE
    Up,
    /// UP
    OutOfRange,
    /// UPDATE | CANCELED
    Cancel,
    /// UPDATE | INRANGE
    Hover,
}

impl CliPenAction {
    fn flags(self) -> u16 {
        const DOWN: u16 = 0x0001;
        const UPDATE: u16 = 0x0002;
        const UP: u16 = 0x0004;
        const INRANGE: u16 = 0x0008;
        const INCONTACT: u16 = 0x0010;
        const CANCELED: u16 = 0x0020;

        match self {
            Self::Down => DOWN | INRANGE | INCONTACT,
            Self::Move => UPDATE | INRANGE | INCONTACT,
            Self::Up => UP | INRANGE,
            Self::OutOfRange => UP,
            Self::Cancel => UPDATE | CANCELED,
            Self::Hover => UPDATE | INRANGE,
        }
    }

    fn pen_flags(eraser: bool, inverted: bool) -> Option<u32> {
        // MS-RDPEI penFlags: ERASER_PRESSED=0x2, INVERTED=0x4
        let mut flags = 0u32;
        if eraser {
            flags |= 0x0002;
        }
        if inverted {
            flags |= 0x0004;
        }
        if flags == 0 { None } else { Some(flags) }
    }
}

fn pen_request(encode_time: u32, frame_offset: u64, contact: PenContactRequest) -> Request {
    Request::Pen {
        encode_time,
        frames: vec![PenFrameRequest {
            frame_offset,
            contacts: vec![contact],
        }],
    }
}

fn parse_touch_contact_spec(spec: &str) -> anyhow::Result<TouchContactRequest> {
    let mut parts = spec.splitn(4, ':');
    let (Some(id), Some(x), Some(y), Some(action)) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        anyhow::bail!("malformed contact '{spec}', expected id:x:y:action");
    };
    Ok(TouchContactRequest {
        contact_id: id.parse().with_context(|| format!("contact id in '{spec}'"))?,
        x: x.parse().with_context(|| format!("contact x in '{spec}'"))?,
        y: y.parse().with_context(|| format!("contact y in '{spec}'"))?,
        flags: action.parse::<CliTouchAction>().map_err(anyhow::Error::msg)?.flags(),
    })
}

/// Legal MS-RDPEI touch contact transitions for agent testing.
#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliTouchAction {
    /// DOWN | INRANGE | INCONTACT (engage)
    Down,
    /// UPDATE | INRANGE | INCONTACT (engaged move)
    Move,
    /// UP | INRANGE (leave contact while still in range / hover)
    Up,
    /// UP (leave range / out of range)
    OutOfRange,
    /// UPDATE | CANCELED
    Cancel,
    /// UPDATE | INRANGE (hover move)
    Hover,
}

impl CliTouchAction {
    fn flags(self) -> u16 {
        // Matches `ironrdp_rdpei::pdu::TouchContactFlags` / MS-RDPEI 2.2.3.3.1.1.
        const DOWN: u16 = 0x0001;
        const UPDATE: u16 = 0x0002;
        const UP: u16 = 0x0004;
        const INRANGE: u16 = 0x0008;
        const INCONTACT: u16 = 0x0010;
        const CANCELED: u16 = 0x0020;

        match self {
            Self::Down => DOWN | INRANGE | INCONTACT,
            Self::Move => UPDATE | INRANGE | INCONTACT,
            Self::Up => UP | INRANGE,
            Self::OutOfRange => UP,
            Self::Cancel => UPDATE | CANCELED,
            Self::Hover => UPDATE | INRANGE,
        }
    }
}

impl FromStr for CliTouchAction {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ValueEnum::from_str(s, true)
    }
}

fn touch_request(encode_time: u32, frame_offset: u64, contact_id: u8, x: i32, y: i32, flags: u16) -> Request {
    Request::Touch {
        encode_time,
        frames: vec![TouchFrameRequest {
            frame_offset,
            contacts: vec![TouchContactRequest {
                contact_id,
                x,
                y,
                flags,
            }],
        }],
    }
}

/// Entry point shared by the binary: dispatches the parsed [`Cli`].
pub async fn run(cli: Cli) -> anyhow::Result<()> {
    if cli.help_agent {
        print!("{}", crate::help::AGENT_GUIDE);
        return Ok(());
    }

    let explicit_endpoint = cli.endpoint.is_some();
    let endpoint = endpoint_from_arg(cli.endpoint, cli.backend);

    let Some(command) = cli.command else {
        let _ = Cli::command().print_help();
        println!();
        return Ok(());
    };

    if matches!(&command, Command::Attach(_)) && cli.backend != Backend::Daemon {
        anyhow::bail!("attach requires --backend daemon");
    }

    if cli.backend == Backend::ActiveX
        && !matches!(
            &command,
            Command::Daemon(_)
                | Command::DaemonStart(_)
                | Command::Session(_)
                | Command::DaemonChild { .. }
                | Command::GwForward(_)
                | Command::Cert(_)
                | Command::Connect(_)
        )
    {
        ensure_activex_backend(&endpoint).await?;
    }

    let request = match command {
        Command::Daemon(command) => {
            if cli.backend != Backend::Daemon {
                anyhow::bail!("daemon commands require --backend daemon");
            }
            return match command {
                DaemonCommand::Start(args) => {
                    if args.foreground {
                        run_daemon_foreground(endpoint, args.daemon).await
                    } else {
                        let settings = daemon_settings(args.daemon)?;
                        let started = crate::daemon_lifecycle::ensure_started(&endpoint, settings).await?;
                        println!(
                            "daemon {} at {endpoint}",
                            if started { "started" } else { "already running" }
                        );
                        Ok(())
                    }
                }
                DaemonCommand::Status => crate::daemon_lifecycle::status(&endpoint).await,
                DaemonCommand::List => crate::daemon_lifecycle::list(&endpoint).await,
                DaemonCommand::Stop => crate::daemon_lifecycle::stop(&endpoint).await,
            };
        }
        Command::Session(command) => {
            if cli.backend != Backend::Daemon && !matches!(&command, SessionCommand::Info(_)) {
                anyhow::bail!("session commands require --backend daemon");
            }
            return match command {
                SessionCommand::List => list_sessions(&endpoint).await,
                SessionCommand::Disconnect(args) => disconnect_session(&endpoint, args, cli.backend).await,
                SessionCommand::Logoff(args) => logoff_session(&endpoint, args).await,
                SessionCommand::Info(args) => {
                    let format = args.format;
                    session_info(&endpoint, args)
                        .await
                        .map_err(|error| exit_on_daemon_error(error, format))
                }
            };
        }
        Command::DaemonChild { bootstrap } => {
            if cli.backend != Backend::Daemon {
                anyhow::bail!("daemon child requires --backend daemon");
            }
            return crate::daemon_lifecycle::Settings::run_child(endpoint, bootstrap).await;
        }
        Command::Cert(command) => {
            use ironrdp_daemon::known_certificates::KnownCertificates;

            let path = KnownCertificates::default_path()?;
            match command {
                CertCommand::Trust { endpoint, fingerprint } => {
                    let endpoint = KnownCertificates::update(&path, |store| store.trust(&endpoint, fingerprint))?;
                    println!("trusted {endpoint} {fingerprint} in {}", path.display());
                }
                CertCommand::List => {
                    let store = KnownCertificates::load(&path)?;
                    for (endpoint, fingerprint) in store.entries() {
                        println!("{endpoint} {fingerprint}");
                    }
                }
                CertCommand::Remove { endpoint } => {
                    KnownCertificates::update(&path, |store| {
                        anyhow::ensure!(store.remove(&endpoint)?, "no certificate is trusted for {endpoint}");
                        Ok(())
                    })?;
                    println!("removed {endpoint} from {}", path.display());
                }
            }
            return Ok(());
        }
        Command::DaemonStart(args) => {
            if cli.backend != Backend::Daemon {
                anyhow::bail!("daemon-start requires --backend daemon");
            }
            return run_daemon_foreground(endpoint, args).await;
        }
        Command::Now(args) => {
            let format = args.format;
            let exit_code = run_now(&endpoint, args)
                .await
                .map_err(|error| exit_on_daemon_error(error, format))?;
            if let Some(exit_code) = exit_code {
                if exit_code != 0 {
                    std::process::exit(remote_exit_status(exit_code));
                }
            }
            return Ok(());
        }
        Command::Rail(args) => {
            let format = args.format;
            return run_rail(&endpoint, args)
                .await
                .map_err(|error| exit_on_daemon_error(error, format));
        }
        Command::Browser(args) => {
            let format = args.format;
            return run_browser(&endpoint, args)
                .await
                .map_err(|error| exit_on_daemon_error(error, format));
        }
        Command::Connect(args) => {
            use std::io::IsTerminal as _;

            if args.auto_start && !explicit_endpoint {
                anyhow::bail!("--auto-start requires --endpoint");
            }
            if args.auto_start && cli.backend != Backend::Daemon {
                anyhow::bail!("--auto-start requires --backend daemon");
            }
            let should_start = should_auto_start(cli.backend, explicit_endpoint, args.no_auto_start, args.auto_start);
            let wait = args.wait;
            if wait && cli.backend != Backend::Daemon {
                anyhow::bail!("--wait requires --backend daemon");
            }
            let interactive = !wait
                && !args.no_prompt
                && cli.backend == Backend::Daemon
                && std::io::stdin().is_terminal()
                && std::io::stderr().is_terminal();
            let request = build_connect_request(args)?;
            if let Request::Connect { properties, .. } = &request
                && cli.backend == Backend::ActiveX
            {
                anyhow::ensure!(
                    !properties.remote_guard_mode()?.unwrap_or_default().is_enabled(),
                    "remote credential guard requires --backend daemon"
                );
                anyhow::ensure!(
                    !properties.restricted_admin().unwrap_or(false),
                    "Restricted Admin Mode requires --backend daemon"
                );
                ensure_activex_backend(&endpoint).await?;
            }
            if should_start {
                crate::daemon_lifecycle::ensure_started(&endpoint, crate::daemon_lifecycle::Settings::default())
                    .await?;
            }
            if wait {
                return connect_and_wait(&endpoint, request).await;
            }
            if interactive {
                return connect_interactively(&endpoint, request).await;
            }
            request
        }

        Command::GwForward(args) => {
            return run_gw_forward(args).await;
        }
        #[cfg(windows)]
        Command::Sandbox(args) => {
            return run_sandbox_command(args);
        }
        Command::Disconnect(args) => return disconnect_session(&endpoint, args, cli.backend).await,
        Command::Logoff(args) => return logoff_session(&endpoint, args).await,
        Command::Status => Request::Status,
        Command::WaitFrame {
            after_frame,
            timeout_ms,
        } => Request::WaitFrame {
            after_frame,
            timeout_ms,
        },
        Command::QueryProps(args) => Request::QueryProps {
            filter: args
                .filter
                .map(KeyFilter::Substring)
                .or_else(|| args.prefix.map(KeyFilter::Prefix)),
        },
        Command::QueryLogs(args) => Request::QueryLogs {
            substring: args.substring,
            last: args.last,
        },
        Command::Screenshot(args) => {
            let response = transport::send_request(&endpoint, &Request::Screenshot).await?;
            let payload = match response {
                Response::Ok(payload) => payload,
                Response::Err(message) => anyhow::bail!("{message}"),
            };
            let Payload::Screenshot { width, height, png } = payload else {
                anyhow::bail!("unexpected response to screenshot request");
            };
            if args.terminal {
                return terminal_image::render(&mut std::io::stdout().lock(), &png, args.protocol, args.columns);
            }
            let path = args.path.unwrap_or_else(|| PathBuf::from("screenshot.png"));
            return write_screenshot(width, height, &png, &path);
        }
        Command::Attach(args) => {
            let options = crate::attach::Options {
                protocol: args.protocol,
                interval: core::time::Duration::from_millis(args.interval_ms),
                cell_size: args.cell_size,
                fit: args.fit || !args.no_fit,
            };
            return crate::attach::run(&endpoint, options).await;
        }
        Command::ClipboardGetImage(args) => {
            let response = transport::send_request(&endpoint, &Request::ClipboardGetImage).await?;
            let payload = match response {
                Response::Ok(payload) => payload,
                Response::Err(message) => anyhow::bail!("{message}"),
            };
            let Payload::ClipboardImage(png) = payload else {
                anyhow::bail!("unexpected response to clipboard-get-image request");
            };
            let Some(png) = png else {
                println!("no image on the remote clipboard");
                return Ok(());
            };
            let path = args.path.unwrap_or_else(|| PathBuf::from("clipboard.png"));
            std::fs::write(&path, &png).with_context(|| format!("write {}", path.display()))?;
            println!("wrote {} ({} bytes)", path.display(), png.len());
            return Ok(());
        }
        Command::ClipboardSetImage(args) => {
            let file = std::fs::File::open(&args.path).with_context(|| format!("open {}", args.path.display()))?;
            let mut png = Vec::new();
            file.take(
                u64::try_from(MAX_CLIPBOARD_IMAGE_BYTES)
                    .unwrap_or(u64::MAX)
                    .saturating_add(1),
            )
            .read_to_end(&mut png)
            .with_context(|| format!("read {}", args.path.display()))?;
            if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                anyhow::bail!(
                    "{} exceeds the {MAX_CLIPBOARD_IMAGE_BYTES}-byte clipboard image limit",
                    args.path.display(),
                );
            }
            Request::ClipboardSetImage { png }
        }
        Command::ClipboardSetFiles(args) => {
            let paths = args
                .paths
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            Request::ClipboardSetFiles { paths }
        }
        Command::ClipboardListFiles => Request::ClipboardListFiles,
        Command::ClipboardGetFile(args) => {
            let response = transport::send_request(&endpoint, &Request::ClipboardGetFile { index: args.index }).await?;
            let payload = match response {
                Response::Ok(payload) => payload,
                Response::Err(message) => anyhow::bail!("{message}"),
            };
            let Payload::ClipboardFile(data) = payload else {
                anyhow::bail!("unexpected response to clipboard-get-file request");
            };
            std::fs::write(&args.out, &data).with_context(|| format!("write {}", args.out.display()))?;
            println!("wrote {} ({} bytes)", args.out.display(), data.len());
            return Ok(());
        }
        Command::MouseMove { x, y } => Request::MouseMove { x, y },
        Command::MouseButton { button, pressed } => Request::MouseButton {
            button: button.into_button(),
            pressed,
        },
        Command::Wheel { delta, horizontal } => Request::Wheel { delta, horizontal },
        Command::KeyScancode { scancode, pressed } => Request::KeyScancode { scancode, pressed },
        Command::KeyUnicode { character, pressed } => Request::KeyUnicode { ch: character, pressed },
        Command::TypeUnicode { text } => Request::UnicodeText { text },
        Command::ClipboardGet => Request::ClipboardGet,
        Command::ClipboardSet { text } => Request::ClipboardSet { text },
        Command::ClipboardGetHtml => Request::ClipboardGetHtml,
        Command::ClipboardSetHtml { html } => Request::ClipboardSetHtml { html },
        Command::Touch {
            contact_id,
            x,
            y,
            action,
            encode_time,
            frame_offset,
        } => touch_request(encode_time, frame_offset, contact_id, x, y, action.flags()),
        Command::TouchTap { contact_id, x, y } => Request::Touch {
            encode_time: 0,
            frames: vec![
                TouchFrameRequest {
                    frame_offset: 0,
                    contacts: vec![TouchContactRequest {
                        contact_id,
                        x,
                        y,
                        flags: CliTouchAction::Down.flags(),
                    }],
                },
                TouchFrameRequest {
                    // 16 ms between engage and release, matching a short physical tap.
                    frame_offset: 16_000,
                    contacts: vec![TouchContactRequest {
                        contact_id,
                        x,
                        y,
                        // Bare UP ends the contact lifecycle (out of range), not hover-up.
                        flags: CliTouchAction::OutOfRange.flags(),
                    }],
                },
            ],
        },
        Command::TouchFrame {
            contacts,
            encode_time,
            frame_offset,
        } => {
            let mut parsed = Vec::with_capacity(contacts.len());
            for spec in contacts {
                parsed.push(parse_touch_contact_spec(&spec)?);
            }
            Request::Touch {
                encode_time,
                frames: vec![TouchFrameRequest {
                    frame_offset,
                    contacts: parsed,
                }],
            }
        }
        Command::Pen {
            device_id,
            x,
            y,
            action,
            encode_time,
            frame_offset,
            pressure,
            rotation,
            tilt_x,
            tilt_y,
            eraser,
            inverted,
        } => pen_request(
            encode_time,
            frame_offset,
            PenContactRequest {
                device_id,
                x,
                y,
                flags: action.flags(),
                pressure,
                rotation,
                tilt_x,
                tilt_y,
                pen_flags: CliPenAction::pen_flags(eraser, inverted),
            },
        ),
        Command::PenTap {
            device_id,
            x,
            y,
            pressure,
        } => Request::Pen {
            encode_time: 0,
            frames: vec![
                PenFrameRequest {
                    frame_offset: 0,
                    contacts: vec![PenContactRequest {
                        device_id,
                        x,
                        y,
                        flags: CliPenAction::Down.flags(),
                        pressure,
                        rotation: None,
                        tilt_x: None,
                        tilt_y: None,
                        pen_flags: None,
                    }],
                },
                PenFrameRequest {
                    // 16 ms between engage and release, matching a short physical tap.
                    frame_offset: 16_000,
                    contacts: vec![PenContactRequest {
                        device_id,
                        x,
                        y,
                        flags: CliPenAction::OutOfRange.flags(),
                        pressure,
                        rotation: None,
                        tilt_x: None,
                        tilt_y: None,
                        pen_flags: None,
                    }],
                },
            ],
        },
        Command::DismissHovering { contact_id } => Request::DismissHoveringTouchContact { contact_id },
        Command::Resize { width, height } => Request::Resize { width, height },
    };

    let response = transport::send_request(&endpoint, &request).await?;
    print_response(response)
}

fn daemon_settings(args: DaemonArgs) -> anyhow::Result<crate::daemon_lifecycle::Settings> {
    let overlay = load_overlay(args.overlay.as_deref(), args.prop)?;
    #[cfg(windows)]
    let drives = args.rdpdr_drives;
    #[cfg(not(windows))]
    let drives = Vec::new();
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    let download_dir = args.rdpdr_download_dir;
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    let download_dir = None;
    #[cfg(windows)]
    let smartcard = args.smartcard;
    #[cfg(not(windows))]
    let smartcard = false;
    Ok(crate::daemon_lifecycle::Settings {
        overlay,
        skip_certificate_check: args.skip_certificate_check,
        rdpdr_drives: drives,
        rdpdr_download_dir: download_dir,
        smartcard,
        no_browser_channel: args.no_browser_channel,
    })
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn parse_rdpdr_download_dir(input: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(input);
    if !path.is_absolute() || !path.is_dir() {
        return Err("rdpdr download directory must be an existing absolute directory".to_owned());
    }
    Ok(path)
}

async fn run_daemon_foreground(endpoint: Endpoint, args: DaemonArgs) -> anyhow::Result<()> {
    daemon_settings(args)?.run(endpoint).await
}

async fn session_info(endpoint: &Endpoint, args: SessionInfoArgs) -> anyhow::Result<()> {
    let info = match transport::send_request(endpoint, &Request::SessionInfo).await? {
        Response::Ok(Payload::SessionInfo(info)) => info,
        Response::Ok(_) => anyhow::bail!("unexpected response to session info request"),
        Response::Err(error) => return Err(DaemonRequestError(error).into()),
    };
    match args.format {
        OutputFormat::Human => print_payload(Payload::SessionInfo(info)),
        OutputFormat::Json | OutputFormat::Ndjson => {
            use ironrdp_rpc::ipc::{LogonErrorInfo, MonitorInfo, NetworkCharacteristicsInfo, SessionInfo};
            use serde_json::json;

            // Every type is destructured without `..`, so a field added to one fails to compile here until it's written.
            let SessionInfo {
                remote_session_id,
                logon_complete,
                network,
                monitors,
                logon_error,
            } = info;
            let network = network.map(
                |NetworkCharacteristicsInfo {
                     base_rtt_ms,
                     bandwidth_kbps,
                     average_rtt_ms,
                 }| {
                    json!({
                        "base_rtt_ms": base_rtt_ms,
                        "bandwidth_kbps": bandwidth_kbps,
                        "average_rtt_ms": average_rtt_ms,
                    })
                },
            );
            let monitors = monitors
                .into_iter()
                .map(
                    |MonitorInfo {
                         left,
                         top,
                         right,
                         bottom,
                         primary,
                     }| {
                        json!({ "left": left, "top": top, "right": right, "bottom": bottom, "primary": primary })
                    },
                )
                .collect::<Vec<_>>();
            let logon_error = logon_error.map(
                |LogonErrorInfo {
                     notification_type,
                     notification_data,
                 }| {
                    json!({ "notification_type": notification_type, "notification_data": notification_data })
                },
            );
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "type": "session_info",
                    "remote_session_id": remote_session_id,
                    "logon_complete": logon_complete,
                    "network": network,
                    "monitors": monitors,
                    "logon_error": logon_error,
                }))?
            );
        }
    }
    Ok(())
}

async fn list_sessions(endpoint: &Endpoint) -> anyhow::Result<()> {
    use ironrdp_rpc::ipc::ConnState;

    let Some(status) = crate::daemon_lifecycle::probe(endpoint).await? else {
        println!("no active sessions (daemon not running at {endpoint})");
        return Ok(());
    };
    if matches!(
        status.state,
        ConnState::Connecting | ConnState::Connected | ConnState::Disconnecting
    ) {
        let destination = status.destination.context("active session has no destination")?;
        println!("session: {destination}");
        println!("state: {:?}", status.state);
        println!("daemon: {endpoint}");
        println!("disconnect with: ironrdp-agent session disconnect");
    } else {
        println!("no active sessions (daemon state: {:?})", status.state);
    }
    Ok(())
}

async fn disconnect_session(endpoint: &Endpoint, args: DisconnectArgs, backend: Backend) -> anyhow::Result<()> {
    if args.server.is_some() && backend != Backend::Daemon {
        anyhow::bail!("--server requires --backend daemon");
    }
    crate::daemon_lifecycle::disconnect_session(endpoint, args.server).await?;
    println!("session disconnected; daemon remains running");
    Ok(())
}

async fn logoff_session(endpoint: &Endpoint, args: LogoffArgs) -> anyhow::Result<()> {
    crate::daemon_lifecycle::logoff_session(endpoint, core::time::Duration::from_secs(args.timeout_secs)).await?;
    println!("user logged off; daemon remains running");
    Ok(())
}

fn should_auto_start(backend: Backend, explicit_endpoint: bool, no_auto_start: bool, auto_start: bool) -> bool {
    backend == Backend::Daemon && !no_auto_start && (!explicit_endpoint || auto_start)
}

/// Loads an operator-provided overlay [`PropertySet`] from an optional `.rdp` file, then layers
/// `--prop` overrides on top. Returns an empty set when neither is given.
fn load_overlay(path: Option<&Path>, prop_overrides: Vec<PropOverride>) -> anyhow::Result<PropertySet> {
    let mut properties = PropertySet::new();
    if let Some(path) = path {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        if let Err(errors) = ironrdp_rdpfile::load(&mut properties, &text) {
            for error in &errors {
                eprintln!("warning: skipped entry in {}: {error}", path.display());
            }
        }
    }
    apply_prop_overrides(&mut properties, prop_overrides);
    Ok(properties)
}

/// Builds a `Connect` request by merging an optional `.rdp` file with CLI overrides into one
/// [`PropertySet`]. Configuration validation happens daemon-side (via
/// `ConfigBuilder::from_property_set`); this only parses and merges the inputs.
fn build_connect_request(args: ConnectArgs) -> anyhow::Result<Request> {
    let mut properties = PropertySet::new();

    if let Some(path) = &args.rdp_file {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        if let Err(errors) = ironrdp_rdpfile::load(&mut properties, &text) {
            for error in &errors {
                eprintln!("warning: skipped entry in {}: {error}", path.display());
            }
        }
        ironrdp_daemon::apply_rdp_launch_companion(path, &mut properties);
    }

    // `--prop` overrides win over the .rdp file but lose to the named flags below.
    apply_prop_overrides(&mut properties, args.prop);

    // Named CLI flags win over everything above.
    if let Some(server) = args.server {
        let address: TargetAddr = server
            .parse()
            .with_context(|| format!("invalid server address: {server}"))?;
        properties.set_full_address(&address);
    }
    if let Some(username) = args.username {
        properties.set_username(username);
    }
    if let Some(password) = args.password {
        properties.set_clear_text_password(password);
    }
    if let Some(domain) = args.domain {
        properties.set_domain(domain);
    }
    if let Some(mode) = args.remote_guard {
        properties.set_remote_guard_mode(match mode {
            RemoteGuardArg::Negotiate => ironrdp_cfg::RemoteGuardMode::Negotiate,
            RemoteGuardArg::Ntlm => ironrdp_cfg::RemoteGuardMode::Ntlm,
            RemoteGuardArg::Kerberos => ironrdp_cfg::RemoteGuardMode::Kerberos,
        });
    }
    if args.restricted_admin {
        properties.set_restricted_admin(true);
    }

    #[cfg(windows)]
    {
        if let Some(service_id) = args.hvsocket_service_id {
            properties.clear_named_pipe();
            properties.set_hvsocket_enabled(true);
            properties.set_hvsocket_service_id(service_id);
        }

        if let Some(directory) = args.wslg_shared_memory_path {
            properties.set_wslg_shared_memory_path(directory);
        }

        if !args.plugins.is_empty() {
            // The connection resolves the names through the registry, as msrdc does.
            let mut names: Vec<String> = properties.optional_addins().map(str::to_owned).collect();
            names.extend(args.plugins.iter().cloned());
            properties.set_optional_addins(names.iter().map(String::as_str));
        }

        if let Some(vm_id) = args.vmconnect {
            properties.clear_named_pipe();
            properties.set_vmconnect_id(vm_id);
            properties.set_vmconnect_basic(args.vmconnect_basic);
            properties.set_vmconnect_current_user(args.vmconnect_current_user);
            if properties.full_address().context("invalid 'full address'")?.is_none()
                && properties
                    .alternate_full_address()
                    .context("invalid 'alternate full address'")?
                    .is_none()
            {
                properties.set_full_address(&"localhost".parse().expect("localhost is a valid target address"));
            }
        }

        // Sandbox defaults are the base; explicit .rdp / --prop / named flags win on conflict.
        // Transport/security invariants from the sandbox path are re-applied last so a file
        // cannot force TLS/CredSSP onto a NamedPipe session.
        if let Some(sandbox_id) = args.sandbox_id {
            let sandbox_props =
                crate::sandbox::properties_for_sandbox_id(&sandbox_id).context("resolve Windows Sandbox RDP config")?;
            let mut merged = sandbox_props;
            merged.merge(&properties);
            crate::sandbox::reassert_named_pipe_security(&mut merged);
            properties = merged;
        } else if let Some(pipe) = args.sandbox_pipe {
            let user = properties
                .username()
                .map(str::to_owned)
                .context("--sandbox-pipe requires --username (or username in the .rdp file)")?;
            let pass = properties
                .clear_text_password()
                .map(str::to_owned)
                .context("--sandbox-pipe requires --password (or ClearTextPassword in the .rdp file)")?;
            let mut merged = crate::sandbox::properties_for_pipe(&pipe, &user, &pass);
            merged.merge(&properties);
            // Keep the explicit pipe path and plain-security defaults after user overrides.
            merged.set_named_pipe(if pipe.starts_with(r"\\.\pipe\") || pipe.starts_with(r"\\?\pipe\") {
                pipe
            } else {
                format!(r"\\.\pipe\{pipe}")
            });
            crate::sandbox::reassert_named_pipe_security(&mut merged);
            properties = merged;
        }
    }

    Ok(Request::Connect {
        properties,
        log_directive: args.log_directive,
    })
}

/// Connects and returns only once the session ends: `Ok` for a graceful end, an error otherwise.
///
/// A session already active at this endpoint to the same server and port is waited on rather than
/// refused, so a supervisor that restarts this command (as WSLGd restarts its RDP client) keeps the
/// session. The wait follows that one session by its number, never a session that replaces it.
async fn connect_and_wait(endpoint: &Endpoint, request: Request) -> anyhow::Result<()> {
    use ironrdp_rpc::ipc::AgentErrorCategory;

    const POLL_INTERVAL: core::time::Duration = core::time::Duration::from_secs(1);

    let Request::Connect { properties, .. } = &request else {
        anyhow::bail!("expected a connect request");
    };
    let requested = requested_endpoint(properties)?;

    let mut status = match transport::send_request(endpoint, &request).await? {
        // The daemon refuses every other connect while this session is connecting, so the session
        // it reports now is the one this request started.
        Response::Ok(_) => query_status(endpoint).await?,
        Response::Err(error) if error.category == AgentErrorCategory::Conflict => {
            let status = query_status(endpoint).await?;
            let active = status
                .destination
                .as_deref()
                .and_then(|destination| ironrdp_daemon::known_certificates::normalize_endpoint(destination).ok());
            anyhow::ensure!(requested.is_some() && requested == active, "{}", error.message);
            eprintln!(
                "waiting on the session already active at {}",
                status.destination.as_deref().unwrap_or_default()
            );
            status
        }
        Response::Err(error) => anyhow::bail!("{error}"),
    };
    let session_id = status
        .session_id
        .context("the daemon does not number its sessions; restart it with this version to use --wait")?;

    loop {
        if let Some(outcome) = session_outcome(session_id, &status) {
            return outcome;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
        status = query_status(endpoint).await?;
    }
}

/// The outcome of session `session_id` according to `status`, or `None` while it lasts.
fn session_outcome(session_id: u64, status: &ironrdp_rpc::ipc::StatusInfo) -> Option<anyhow::Result<()>> {
    use ironrdp_rpc::ipc::ConnState;

    if status.state == ConnState::NoSession {
        return Some(Err(anyhow::anyhow!("the daemon no longer has the session")));
    }
    if status.session_id != Some(session_id) {
        return Some(Err(anyhow::anyhow!(
            "the session ended and the daemon started another one in its place"
        )));
    }
    match status.state {
        ConnState::Connecting | ConnState::Connected | ConnState::Disconnecting => None,
        ConnState::Disconnected => Some(Ok(())),
        ConnState::Failed => Some(Err(anyhow::anyhow!(
            "{}",
            status.message.as_deref().unwrap_or("connection failed")
        ))),
        ConnState::NoSession => Some(Err(anyhow::anyhow!("the daemon no longer has the session"))),
    }
}

async fn query_status(endpoint: &Endpoint) -> anyhow::Result<ironrdp_rpc::ipc::StatusInfo> {
    match transport::send_request(endpoint, &Request::Status).await? {
        Response::Ok(Payload::Status(status)) => Ok(status),
        Response::Ok(_) => anyhow::bail!("unexpected status response"),
        Response::Err(error) => anyhow::bail!("{error}"),
    }
}

/// The normalized `host:port` endpoint a connect request names, chosen as the client chooses its
/// destination: `full address`, else `alternate full address`, with `server port` when the address
/// has no port, and the default port otherwise.
///
/// `None` when the request names no server, as when the daemon's overlay supplies it, and for
/// VMConnect, whose endpoint is the Hyper-V host rather than the VM: an endpoint that does not
/// identify the session never matches an active one.
fn requested_endpoint(properties: &PropertySet) -> anyhow::Result<Option<String>> {
    if properties.vmconnect_id().is_some() {
        return Ok(None);
    }
    let address = match properties.full_address().context("invalid 'full address'")? {
        Some(address) => Some(address),
        None => properties
            .alternate_full_address()
            .context("invalid 'alternate full address'")?,
    };
    let Some(address) = address else {
        return Ok(None);
    };
    let port = match address.port {
        Some(port) => Some(port),
        None => properties.server_port().context("invalid 'server port'")?,
    };
    let endpoint = TargetAddr {
        host: address.host,
        port,
    }
    .to_string();
    ironrdp_daemon::known_certificates::normalize_endpoint(&endpoint).map(Some)
}

/// Connects, waits for the outcome, and, like mstsc, offers to accept a server certificate that
/// failed validation for this connection only or permanently (in the known-certificates store).
async fn connect_interactively(endpoint: &Endpoint, request: Request) -> anyhow::Result<()> {
    use ironrdp_daemon::known_certificates::{ACCEPT_CERTIFICATE_PROPERTY, KnownCertificates};
    use ironrdp_rpc::ipc::ConnState;

    const POLL_INTERVAL: core::time::Duration = core::time::Duration::from_millis(250);
    const OUTCOME_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(120);

    let Request::Connect {
        mut properties,
        log_directive,
    } = request
    else {
        anyhow::bail!("expected a connect request");
    };
    // Certificates accepted for this connection only, one `host:port <sha256>` line each (a
    // gateway and the target may both need one).
    let mut accepted_once = String::new();

    loop {
        let request = Request::Connect {
            properties: properties.clone(),
            log_directive: log_directive.clone(),
        };
        if let Response::Err(error) = transport::send_request(endpoint, &request).await? {
            anyhow::bail!("{error}");
        }

        let deadline = tokio::time::Instant::now() + OUTCOME_TIMEOUT;
        let status = loop {
            let status = match transport::send_request(endpoint, &Request::Status).await? {
                Response::Ok(Payload::Status(status)) => status,
                Response::Ok(_) => anyhow::bail!("unexpected status response"),
                Response::Err(error) => anyhow::bail!("{error}"),
            };
            if status.state != ConnState::Connecting || tokio::time::Instant::now() >= deadline {
                break status;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        };

        let certificate = match status.state {
            ConnState::Failed => match status.untrusted_certificate {
                Some(certificate) => certificate,
                None => anyhow::bail!("{}", status.message.as_deref().unwrap_or("connection failed")),
            },
            ConnState::Connecting => {
                println!("still connecting; check progress with `ironrdp-agent status`");
                return Ok(());
            }
            state => {
                println!("state: {state:?}");
                return Ok(());
            }
        };

        eprintln!("The identity of the remote computer cannot be verified.");
        eprintln!("  endpoint: {}", certificate.endpoint);
        eprintln!("  problem:  {}", certificate.reason);
        eprintln!("  SHA-256:  {}", certificate.sha256);
        let answer = loop {
            eprint!("Connect anyway? [y]es once, [a]lways trust this certificate, [N]o: ");
            std::io::stderr().flush()?;
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            match line.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => break Some(false),
                "a" | "always" => break Some(true),
                "" | "n" | "no" => break None,
                _ => {}
            }
        };
        let fingerprint = certificate.sha256.parse()?;
        match answer {
            Some(true) => {
                let path = KnownCertificates::default_path()?;
                let endpoint =
                    KnownCertificates::update(&path, |store| store.trust(&certificate.endpoint, fingerprint))?;
                eprintln!("Trusted {endpoint} in {}", path.display());
            }
            Some(false) => {
                accepted_once.push_str(&format!("{} {fingerprint}\n", certificate.endpoint));
                properties.insert(ACCEPT_CERTIFICATE_PROPERTY, accepted_once.clone());
            }
            None => anyhow::bail!("server certificate for {} was not trusted", certificate.endpoint),
        }
    }
}

#[cfg(windows)]
fn run_sandbox_command(args: SandboxArgs) -> anyhow::Result<()> {
    match args.command {
        SandboxCommand::Start { id, config } => {
            let recipe = config
                .as_deref()
                .map(|path| std::fs::read_to_string(path).with_context(|| format!("read {}", path.display())))
                .transpose()?;
            let cfg =
                crate::sandbox::start_sandbox(recipe.as_deref(), id.as_deref()).context("start Windows Sandbox")?;
            println!("{}", cfg.sandbox_id);
            Ok(())
        }
        SandboxCommand::List => {
            let ids = crate::sandbox::list_sandbox_ids().context("list Windows sandboxes")?;
            if ids.is_empty() {
                println!("(no running sandboxes)");
            } else {
                for id in ids {
                    println!("{id}");
                }
            }
            Ok(())
        }
        SandboxCommand::Config { id } => {
            let cfg = crate::sandbox::get_rdp_config(&id).context("get sandbox RDP config")?;
            crate::sandbox::print_config_summary(&cfg);
            Ok(())
        }
        SandboxCommand::Stop { id } => {
            crate::sandbox::stop_sandbox(&id).context("stop sandbox")?;
            println!("stopped {id}");
            Ok(())
        }
    }
}

/// Forward TCP through an RD Gateway tunnel without an RDP session: a fixed local port
/// forward, or a SOCKS5 proxy that opens a tunnel per requested destination.
async fn run_gw_forward(args: GwForwardArgs) -> anyhow::Result<()> {
    use crate::gw_forward::{GatewayTunnelConfig, run_port_forward, run_socks5};

    let gateway = args
        .gateway
        .context("gateway endpoint: set RDG_HOSTNAME or pass --gateway")?;
    // Reuse the RDP credentials for the gateway by default (mstsc shared-credential
    // behavior); explicit RDG_USERNAME / RDG_PASSWORD win.
    let username = args
        .gateway_username
        .or(args.username)
        .context("gateway username: set RDG_USERNAME or RDP_USERNAME")?;
    let password = args
        .gateway_password
        .or(args.password)
        .context("gateway password: set RDG_PASSWORD or RDP_PASSWORD")?;
    let config = GatewayTunnelConfig {
        gateway_endpoint: gateway,
        username,
        password,
        client_name: "ironrdp-agent".to_owned(),
    };

    if args.socks5 {
        println!(
            "socks5 proxy listening on {} (RD Gateway {})",
            args.listen, config.gateway_endpoint
        );
        run_socks5(config, &args.listen).await?;
    } else {
        let target = args
            .target
            .context("fixed forward requires --target HOST:PORT (or use --socks5)")?;
        let (host, port) = parse_host_port(&target)?;
        println!(
            "forwarding {} to {}:{} via RD Gateway {}",
            args.listen, host, port, config.gateway_endpoint
        );
        run_port_forward(config, &args.listen, &host, port).await?;
    }
    Ok(())
}

/// Parse a required `HOST:PORT` target.
///
/// Reuses [`TargetAddr`] so bare IPv6 is not split on the last colon and bracketed
/// IPv6 is accepted. The host passed to the gateway is unbracketed.
fn parse_host_port(target: &str) -> anyhow::Result<(String, u16)> {
    let addr = TargetAddr::from_str(target).context("invalid target address")?;
    let port = addr.port.context("target requires an explicit port (HOST:PORT)")?;
    let host = match addr.host {
        TargetHost::Ip(ip) => ip.to_string(),
        TargetHost::Domain(host) => host,
    };
    if host.is_empty() {
        anyhow::bail!("target host is empty");
    }
    Ok((host, port))
}

async fn run_browser(endpoint: &Endpoint, args: BrowserArgs) -> anyhow::Result<()> {
    use ironrdp_rpc::ipc::{BrowserDecision, BrowserPrompt, BrowserPrompts, BrowserScope};

    let BrowserArgs { format, command } = args;
    let request = match command {
        BrowserCommand::Prompts => Request::BrowserPrompts,
        BrowserCommand::Answer {
            id,
            decision,
            scope,
            text,
        } => Request::BrowserAnswer {
            id,
            decision: match decision {
                CliBrowserDecision::Allow => BrowserDecision::Allow,
                CliBrowserDecision::Deny => BrowserDecision::Deny,
                CliBrowserDecision::Dismiss => BrowserDecision::Dismiss,
            },
            scope: scope.map(|scope| match scope {
                CliBrowserScope::Once => BrowserScope::Once,
                CliBrowserScope::Session => BrowserScope::Session,
                CliBrowserScope::Persistent => BrowserScope::Persistent,
            }),
            text,
        },
    };
    let prompts = match transport::send_request(endpoint, &request).await? {
        Response::Ok(Payload::BrowserPrompts(prompts)) => prompts,
        Response::Ok(Payload::Empty) => return Ok(()),
        Response::Ok(_) => anyhow::bail!("unexpected response to browser request"),
        Response::Err(error) => return Err(DaemonRequestError(error).into()),
    };
    let BrowserPrompts {
        connected,
        client_ui,
        prompts,
    } = prompts;
    match format {
        OutputFormat::Human => {
            let channel = match (connected, client_ui) {
                (false, _) => "not open",
                (true, false) => "open; the browser draws its prompts",
                (true, true) => "open; prompts come here",
            };
            println!("browser channel: {channel}");
            for prompt in &prompts {
                let mut line = format!("#{} {} tab {} {}", prompt.id, prompt.kind, prompt.tab, prompt.origin);
                if !prompt.permissions.is_empty() {
                    line.push_str(&format!(": {}", prompt.permissions.join(", ")));
                }
                if !prompt.message.is_empty() {
                    line.push_str(&format!(": {:?}", prompt.message));
                }
                if !prompt.default_value.is_empty() {
                    line.push_str(&format!(" (default {:?})", prompt.default_value));
                }
                if !prompt.scopes.is_empty() {
                    let scopes: Vec<_> = prompt.scopes.iter().map(|scope| scope.name()).collect();
                    line.push_str(&format!(" [scopes: {}]", scopes.join(", ")));
                }
                println!("{line}");
            }
        }
        OutputFormat::Json | OutputFormat::Ndjson => {
            use serde_json::json;

            let prompts: Vec<_> = prompts
                .into_iter()
                .map(
                    |BrowserPrompt {
                         id,
                         tab,
                         kind,
                         origin,
                         title,
                         message,
                         default_value,
                         permissions,
                         scopes,
                     }| {
                        let scopes: Vec<_> = scopes.iter().map(|scope| scope.name()).collect();
                        json!({
                            "id": id,
                            "tab": tab,
                            "kind": kind,
                            "origin": origin,
                            "title": title,
                            "message": message,
                            "default_value": default_value,
                            "permissions": permissions,
                            "scopes": scopes,
                        })
                    },
                )
                .collect();
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "connected": connected,
                    "client_ui": client_ui,
                    "prompts": prompts,
                }))?
            );
        }
    }
    Ok(())
}

async fn run_rail(endpoint: &Endpoint, args: RailArgs) -> anyhow::Result<()> {
    let RailArgs { format, command } = args;
    let request = match command {
        RailCommand::Status => Request::RailStatus,
        RailCommand::Events { after_sequence } => Request::RailEvents { after_sequence },
        RailCommand::Wait {
            after_sequence,
            timeout_ms,
        } => Request::RailWait {
            after_sequence,
            timeout_ms,
        },
        RailCommand::Execute {
            executable,
            working_directory,
            arguments,
            flags,
        } => Request::RailExecute(RailExecuteRequest {
            executable,
            working_directory: working_directory.unwrap_or_default(),
            arguments: arguments.unwrap_or_default(),
            flags,
        }),
        RailCommand::Windows => Request::RailWindows,
        RailCommand::Window { window_id, action } => {
            let action = match action {
                RailWindowCommand::Activate => RailWindowAction::Activate,
                RailWindowCommand::Close => RailWindowAction::SystemCommand(SC_CLOSE),
                RailWindowCommand::Minimize => RailWindowAction::SystemCommand(SC_MINIMIZE),
                RailWindowCommand::Maximize => RailWindowAction::SystemCommand(SC_MAXIMIZE),
                RailWindowCommand::Restore => RailWindowAction::SystemCommand(SC_RESTORE),
                RailWindowCommand::Move {
                    left,
                    top,
                    right,
                    bottom,
                } => RailWindowAction::Move {
                    left,
                    top,
                    right,
                    bottom,
                },
                RailWindowCommand::Command { command } => RailWindowAction::SystemCommand(command),
            };
            Request::RailWindowControl(RailWindowControlRequest { window_id, action })
        }
    };
    let response = transport::send_request(endpoint, &request).await?;
    let payload = match response {
        Response::Ok(payload) => payload,
        Response::Err(error) => return Err(DaemonRequestError(error).into()),
    };
    print_rail_payload(payload, format)
}

// [MS-RDPERP] 2.2.2.6.3 system command values.
const SC_MINIMIZE: u16 = 0xF020;
const SC_MAXIMIZE: u16 = 0xF030;
const SC_CLOSE: u16 = 0xF060;
const SC_RESTORE: u16 = 0xF120;

fn rail_window_json(window: &RailWindowInfo) -> serde_json::Value {
    serde_json::json!({
        "window_id": window.window_id,
        "owner_window_id": window.owner_window_id,
        "title": window.title,
        "x": window.x,
        "y": window.y,
        "width": window.width,
        "height": window.height,
        "visible": window.visible,
        "z_index": window.z_index,
        "active": window.active,
    })
}

fn print_rail_windows(list: &RailWindowList) {
    println!("generation: {}", list.generation);
    for window in &list.windows {
        let title = window.title.as_deref().unwrap_or("");
        // Window titles come from the remote peer.
        // `escape_debug` keeps printable Unicode readable while escaping terminal control sequences and newlines.
        let escaped_title = title.escape_debug();
        println!(
            "0x{:08x}{} z={} owner={} {} {},{} {}x{}{}{escaped_title}",
            window.window_id,
            if window.active { " active" } else { "" },
            window.z_index.map_or_else(|| "-".to_owned(), |z| z.to_string()),
            window
                .owner_window_id
                .map_or_else(|| "-".to_owned(), |owner| format!("0x{owner:08x}")),
            if window.visible { "visible" } else { "hidden" },
            window.x,
            window.y,
            window.width,
            window.height,
            if title.is_empty() { "" } else { " " },
        );
    }
}

fn print_rail_payload(payload: Payload, format: OutputFormat) -> anyhow::Result<()> {
    use serde_json::json;

    match format {
        OutputFormat::Human => match payload {
            Payload::RailStatus(status) => {
                println!("generation: {}", status.generation);
                println!("next sequence: {}", status.next_sequence);
                println!("handshake complete: {}", status.handshake_complete);
                println!("desktop synchronized: {}", status.desktop_synchronized);
                for launch in status.pending_launches {
                    println!(
                        "pending launch {}: {} (flags 0x{:04x})",
                        launch.launch_id, launch.executable, launch.flags
                    );
                }
            }
            Payload::RailEvents(events) => {
                println!("generation: {}", events.generation);
                for event in events.events {
                    print_rail_event(&event);
                }
            }
            Payload::RailLaunch(launch) => {
                println!(
                    "queued launch {}: {} (flags 0x{:04x})",
                    launch.launch_id, launch.executable, launch.flags
                );
            }
            Payload::RailWindows(list) => print_rail_windows(&list),
            Payload::Empty => println!("ok"),
            _ => anyhow::bail!("unexpected response to RAIL request"),
        },
        OutputFormat::Json => {
            let value = match payload {
                Payload::RailStatus(status) => json!({
                    "type": "rail_status",
                    "generation": status.generation,
                    "next_sequence": status.next_sequence,
                    "handshake_complete": status.handshake_complete,
                    "desktop_synchronized": status.desktop_synchronized,
                    "pending_launches": status.pending_launches.iter().map(rail_launch_json).collect::<Vec<_>>(),
                }),
                Payload::RailEvents(events) => json!({
                    "type": "rail_events",
                    "generation": events.generation,
                    "events": events.events.iter().map(rail_event_json).collect::<Vec<_>>(),
                }),
                Payload::RailLaunch(launch) => json!({
                    "type": "rail_launch",
                    "launch": rail_launch_json(&launch),
                }),
                Payload::RailWindows(list) => json!({
                    "type": "rail_windows",
                    "generation": list.generation,
                    "windows": list.windows.iter().map(rail_window_json).collect::<Vec<_>>(),
                }),
                Payload::Empty => json!({ "type": "ok" }),
                _ => anyhow::bail!("unexpected response to RAIL request"),
            };
            println!("{}", serde_json::to_string(&value)?);
        }
        OutputFormat::Ndjson => match payload {
            Payload::RailEvents(events) => {
                for event in events.events {
                    println!(
                        "{}",
                        serde_json::to_string(&json!({
                            "type": "rail_event",
                            "generation": events.generation,
                            "event": rail_event_json(&event),
                        }))?
                    );
                }
            }
            Payload::RailStatus(status) => println!(
                "{}",
                serde_json::to_string(&json!({
                    "type": "rail_status",
                    "generation": status.generation,
                    "next_sequence": status.next_sequence,
                    "handshake_complete": status.handshake_complete,
                    "desktop_synchronized": status.desktop_synchronized,
                    "pending_launches": status.pending_launches.iter().map(rail_launch_json).collect::<Vec<_>>(),
                }))?
            ),
            Payload::RailLaunch(launch) => println!(
                "{}",
                serde_json::to_string(&json!({
                    "type": "rail_launch",
                    "launch": rail_launch_json(&launch),
                }))?
            ),
            Payload::RailWindows(list) => {
                for window in &list.windows {
                    let mut value = rail_window_json(window);
                    value["type"] = json!("rail_window");
                    value["generation"] = json!(list.generation);
                    println!("{}", serde_json::to_string(&value)?);
                }
            }
            Payload::Empty => println!("{}", serde_json::to_string(&json!({ "type": "ok" }))?),
            _ => anyhow::bail!("unexpected response to RAIL request"),
        },
    }
    Ok(())
}

fn print_rail_event(event: &RailEvent) {
    match &event.kind {
        RailEventKind::Handshake {
            handshake_ex_flags,
            initialization_message_count,
            queued_execute_count,
        } => println!(
            "{}: handshake flags={handshake_ex_flags:?} initialization_messages={initialization_message_count} queued_executes={queued_execute_count}",
            event.sequence
        ),
        RailEventKind::DesktopSynchronized { released_execute_count } => println!(
            "{}: desktop synchronized released_executes={released_execute_count}",
            event.sequence
        ),
        RailEventKind::PostHandshakeQueueReleased { released_execute_count } => println!(
            "{}: post-handshake queue released executes={released_execute_count}",
            event.sequence
        ),
        RailEventKind::ExecuteQueued(launch) => println!(
            "{}: queued launch {} {} flags=0x{:04x}",
            event.sequence, launch.launch_id, launch.executable, launch.flags
        ),
        RailEventKind::ExecuteResult {
            launch_id,
            executable,
            flags,
            result,
            raw_result,
        } => println!(
            "{}: execute result launch={launch_id:?} executable={executable} flags=0x{flags:04x} result=0x{result:04x} raw=0x{raw_result:08x}",
            event.sequence
        ),
        RailEventKind::ExecuteFailed {
            launch_id,
            executable,
            flags,
            reason,
        } => println!(
            "{}: execute failed launch={launch_id:?} executable={executable} flags=0x{flags:04x} reason={}",
            event.sequence,
            reason.as_str()
        ),
        RailEventKind::ApplicationId {
            window_id,
            application_id,
            process_id,
            process_image_name,
        } => println!(
            "{}: application ID window=0x{window_id:08x} application={application_id} process={process_id:?} image={process_image_name:?}",
            event.sequence
        ),
        RailEventKind::Control { kind } => println!("{}: control {kind}", event.sequence),
        RailEventKind::WindowingOrders { byte_count } => {
            println!("{}: validated windowing orders ({byte_count} bytes)", event.sequence)
        }
        RailEventKind::Gap { lost_through } => {
            println!("{}: history gap through sequence {lost_through}", event.sequence)
        }
    }
}

fn rail_launch_json(launch: &ironrdp_rpc::ipc::RailLaunchInfo) -> serde_json::Value {
    serde_json::json!({
        "launch_id": launch.launch_id,
        "executable": launch.executable,
        "flags": launch.flags,
    })
}

fn rail_event_json(event: &RailEvent) -> serde_json::Value {
    use serde_json::json;

    let kind = match &event.kind {
        RailEventKind::Handshake {
            handshake_ex_flags,
            initialization_message_count,
            queued_execute_count,
        } => json!({
            "kind": "handshake",
            "handshake_ex_flags": handshake_ex_flags,
            "initialization_message_count": initialization_message_count,
            "queued_execute_count": queued_execute_count,
        }),
        RailEventKind::DesktopSynchronized { released_execute_count } => {
            json!({"kind": "desktop_synchronized", "released_execute_count": released_execute_count})
        }
        RailEventKind::PostHandshakeQueueReleased { released_execute_count } => {
            json!({"kind": "post_handshake_queue_released", "released_execute_count": released_execute_count})
        }
        RailEventKind::ExecuteQueued(launch) => json!({"kind": "execute_queued", "launch": rail_launch_json(launch)}),
        RailEventKind::ExecuteResult {
            launch_id,
            executable,
            flags,
            result,
            raw_result,
        } => json!({
            "kind": "execute_result",
            "launch_id": launch_id,
            "executable": executable,
            "flags": flags,
            "result": result,
            "raw_result": raw_result,
        }),
        RailEventKind::ExecuteFailed {
            launch_id,
            executable,
            flags,
            reason,
        } => json!({
            "kind": "execute_failed",
            "launch_id": launch_id,
            "executable": executable,
            "flags": flags,
            "reason": reason.as_str(),
        }),
        RailEventKind::ApplicationId {
            window_id,
            application_id,
            process_id,
            process_image_name,
        } => json!({
            "kind": "application_id",
            "window_id": window_id,
            "application_id": application_id,
            "process_id": process_id,
            "process_image_name": process_image_name,
        }),
        RailEventKind::Control { kind } => json!({"kind": "control", "control": kind}),
        RailEventKind::WindowingOrders { byte_count } => json!({"kind": "windowing_orders", "byte_count": byte_count}),
        RailEventKind::Gap { lost_through } => json!({"kind": "gap", "lost_through": lost_through}),
    };
    json!({
        "sequence": event.sequence,
        "event": kind,
    })
}

async fn run_now(endpoint: &Endpoint, args: NowArgs) -> anyhow::Result<Option<u32>> {
    let NowArgs { format, command } = args;
    match command {
        NowCommand::Capabilities => now_single(endpoint, Request::NowCapabilities, format).await,
        NowCommand::Run(args) => {
            now_single(
                endpoint,
                Request::NowRun {
                    command: args.command,
                    directory: args.directory,
                },
                format,
            )
            .await
        }
        NowCommand::Powershell(args) => {
            let operation_id_file = args.common.operation_id_file.clone();
            let request = build_now_execution(
                NowExecutionKind::PowerShell,
                args.command,
                None,
                args.common,
                !args.profile,
                !args.interactive,
            )?;
            now_execution(endpoint, request, format, operation_id_file).await
        }
        NowCommand::Pwsh(args) => {
            let operation_id_file = args.common.operation_id_file.clone();
            let request = build_now_execution(
                NowExecutionKind::Pwsh,
                args.command,
                None,
                args.common,
                !args.profile,
                !args.interactive,
            )?;
            now_execution(endpoint, request, format, operation_id_file).await
        }
        NowCommand::Exec(NowExecArgs {
            command: NowExecCommand::Process(args),
        }) => {
            let operation_id_file = args.common.operation_id_file.clone();
            let request = build_now_execution(
                NowExecutionKind::Process,
                args.filename,
                args.parameters,
                args.common,
                false,
                false,
            )?;
            now_execution(endpoint, request, format, operation_id_file).await
        }
        NowCommand::Exec(NowExecArgs {
            command: NowExecCommand::Batch(args),
        }) => {
            let operation_id_file = args.common.operation_id_file.clone();
            let request = build_now_execution(NowExecutionKind::Batch, args.command, None, args.common, false, false)?;
            now_execution(endpoint, request, format, operation_id_file).await
        }
        NowCommand::Cancel { operation_id } => now_single(endpoint, Request::NowCancel { operation_id }, format).await,
        NowCommand::List => now_single(endpoint, Request::NowList, format).await,
        NowCommand::Status { operation_id } => now_single(endpoint, Request::NowStatus { operation_id }, format).await,
        NowCommand::Attach {
            operation_id,
            after_sequence,
        } => {
            now_stream(
                endpoint,
                Request::NowAttach {
                    operation_id,
                    after_sequence,
                },
                format,
                None,
                true,
            )
            .await
        }
        NowCommand::Stdin(args) => {
            now_single(
                endpoint,
                Request::NowStdin {
                    operation_id: args.operation_id,
                    data: read_input(&args.input)?,
                    last: args.last,
                },
                format,
            )
            .await
        }
        NowCommand::Diagnostics => now_single(endpoint, Request::NowDiagnostics, format).await,
    }
}

fn build_now_execution(
    kind: NowExecutionKind,
    command: String,
    parameters: Option<String>,
    args: CommonExecutionArgs,
    no_profile: bool,
    non_interactive: bool,
) -> anyhow::Result<NowExecutionRequest> {
    let timeout_ms = args
        .timeout
        .map(|seconds| {
            seconds
                .checked_mul(1_000)
                .ok_or_else(|| anyhow::anyhow!("timeout is too large"))
        })
        .transpose()?;
    Ok(NowExecutionRequest {
        kind,
        command,
        parameters,
        directory: args.directory,
        stdin: args.stdin.as_deref().map(read_input).transpose()?,
        timeout_ms,
        detached: args.detached,
        no_profile,
        non_interactive,
    })
}

fn read_input(path: &Path) -> anyhow::Result<Vec<u8>> {
    if path == Path::new("-") {
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut data).context("read standard input")?;
        Ok(data)
    } else {
        std::fs::read(path).with_context(|| format!("read {}", path.display()))
    }
}

async fn now_execution(
    endpoint: &Endpoint,
    request: NowExecutionRequest,
    format: OutputFormat,
    operation_id_file: Option<PathBuf>,
) -> anyhow::Result<Option<u32>> {
    if request.detached {
        if let Some(path) = operation_id_file {
            let response = transport::send_request(endpoint, &Request::NowExecute(request)).await?;
            let payload = match response {
                Response::Ok(payload) => payload,
                Response::Err(error) => return Err(DaemonRequestError(error).into()),
            };
            let Payload::NowOperation(operation) = &payload else {
                anyhow::bail!("unexpected response while writing operation ID");
            };
            std::fs::write(&path, format!("{}\n", operation.id))
                .with_context(|| format!("write {}", path.display()))?;
            print_now_payload(&payload, format)?;
            return Ok(payload_remote_exit(&payload));
        }
        return now_single(endpoint, Request::NowExecute(request), format).await;
    }
    now_stream(endpoint, Request::NowExecute(request), format, operation_id_file, false).await
}

async fn now_single(endpoint: &Endpoint, request: Request, format: OutputFormat) -> anyhow::Result<Option<u32>> {
    let response = transport::send_request(endpoint, &request).await?;
    let payload = match response {
        Response::Ok(payload) => payload,
        Response::Err(error) => return Err(DaemonRequestError(error).into()),
    };
    print_now_payload(&payload, format)?;
    Ok(payload_remote_exit(&payload))
}

async fn now_stream(
    endpoint: &Endpoint,
    request: Request,
    format: OutputFormat,
    operation_id_file: Option<PathBuf>,
    print_initial_human: bool,
) -> anyhow::Result<Option<u32>> {
    let mut stream = transport::open_stream(endpoint, &request).await?;
    let first: Response = transport::read_message(&mut stream).await?;
    let first = match first {
        Response::Ok(payload) => payload,
        Response::Err(error) => return Err(DaemonRequestError(error).into()),
    };

    let mut exit_code = payload_remote_exit(&first);
    let mut terminal_observed = payload_is_terminal_operation(&first);
    if let Some(path) = operation_id_file {
        let Payload::NowOperation(operation) = &first else {
            anyhow::bail!("unexpected response while writing operation ID");
        };
        std::fs::write(&path, format!("{}\n", operation.id)).with_context(|| format!("write {}", path.display()))?;
    }
    let mut json_values = Vec::new();
    let mut json_output_bytes = 0;
    match format {
        OutputFormat::Human if print_initial_human => print_now_human(&first)?,
        OutputFormat::Human => {}
        OutputFormat::Ndjson => print_now_ndjson(&first)?,
        OutputFormat::Json => push_json_payload(&mut json_values, &mut json_output_bytes, &first)?,
    }

    loop {
        let response: Response = match transport::read_message(&mut stream).await {
            Ok(response) => response,
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                    )
                }) =>
            {
                if !terminal_observed {
                    anyhow::bail!("NOW operation stream closed before a terminal event");
                }
                break;
            }
            Err(error) => return Err(error),
        };
        let payload = match response {
            Response::Ok(payload) => payload,
            Response::Err(error) => return Err(DaemonRequestError(error).into()),
        };
        if let Payload::NowEvent(event) = &payload {
            match &event.kind {
                OperationEventKind::Completed { exit_code: code } => {
                    terminal_observed = true;
                    exit_code = Some(*code);
                }
                OperationEventKind::Cancelled | OperationEventKind::Failed(_) => {
                    terminal_observed = true;
                    exit_code = Some(1);
                }
                OperationEventKind::Started
                | OperationEventKind::Output { .. }
                | OperationEventKind::CancelAccepted => {}
            }
        }
        match format {
            OutputFormat::Human => print_now_human(&payload)?,
            OutputFormat::Ndjson => print_now_ndjson(&payload)?,
            OutputFormat::Json => push_json_payload(&mut json_values, &mut json_output_bytes, &payload)?,
        }
    }

    if matches!(format, OutputFormat::Json) {
        println!(
            "{}",
            serde_json::to_string(&json_values).context("serialize JSON output")?
        );
    }
    Ok(exit_code)
}

fn print_request_error(error: &AgentError, format: OutputFormat) -> anyhow::Result<()> {
    match format {
        OutputFormat::Human => {
            eprintln!("{}", error.message);
            Ok(())
        }
        OutputFormat::Json | OutputFormat::Ndjson => {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "type": "error",
                    "category": error.category.as_str(),
                    "message": error.message,
                }))
                .context("serialize daemon request error")?
            );
            Ok(())
        }
    }
}

/// Prints a daemon's error in `format` and exits with status 1.
/// Any other error, or a failure to print, is returned to the caller.
fn exit_on_daemon_error(error: anyhow::Error, format: OutputFormat) -> anyhow::Error {
    if let Some(daemon_error) = error.downcast_ref::<DaemonRequestError>() {
        if let Err(print_error) = print_request_error(&daemon_error.0, format) {
            return print_error;
        }
        std::process::exit(1);
    }
    error
}

fn push_json_payload(
    values: &mut Vec<serde_json::Value>,
    output_bytes: &mut usize,
    payload: &Payload,
) -> anyhow::Result<()> {
    if values.len() == MAX_JSON_STREAM_EVENTS {
        anyhow::bail!("JSON stream exceeds the {MAX_JSON_STREAM_EVENTS}-event limit; use --format ndjson");
    }
    let bytes = payload_output_size(payload);
    *output_bytes = output_bytes
        .checked_add(bytes)
        .ok_or_else(|| anyhow::anyhow!("JSON stream output length overflow"))?;
    if *output_bytes > MAX_JSON_STREAM_OUTPUT {
        anyhow::bail!("JSON stream exceeds the {MAX_JSON_STREAM_OUTPUT}-byte output limit; use --format ndjson");
    }
    values.push(now_payload_json(payload));
    Ok(())
}

fn payload_output_size(payload: &Payload) -> usize {
    match payload {
        Payload::NowEvent(OperationEvent {
            kind: OperationEventKind::Output { data, .. },
            ..
        }) => data.len(),
        _ => 0,
    }
}

fn payload_is_terminal_operation(payload: &Payload) -> bool {
    matches!(
        payload,
        Payload::NowOperation(OperationInfo {
            state: OperationState::Completed
                | OperationState::Cancelled
                | OperationState::Failed
                | OperationState::Detached,
            ..
        })
    )
}

fn print_now_payload(payload: &Payload, format: OutputFormat) -> anyhow::Result<()> {
    match format {
        OutputFormat::Human => print_now_human(payload),
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string(&now_payload_json(payload)).context("serialize JSON output")?
            );
            Ok(())
        }
        OutputFormat::Ndjson => print_now_ndjson(payload),
    }
}

fn print_now_human(payload: &Payload) -> anyhow::Result<()> {
    match payload {
        Payload::Empty => println!("ok"),
        Payload::NowCapabilities(capabilities) => {
            println!("version: {}.{}", capabilities.version_major, capabilities.version_minor);
            println!("run: {}", capabilities.run);
            println!("process: {}", capabilities.process);
            println!("batch: {}", capabilities.batch);
            println!("powershell: {}", capabilities.powershell);
            println!("pwsh: {}", capabilities.pwsh);
            println!("io redirection: {}", capabilities.io_redirection);
        }
        Payload::NowOperation(operation) => print_operation_info(operation),
        Payload::NowOperations(operations) => {
            for operation in operations {
                print_operation_info(operation);
            }
        }
        Payload::NowEvent(event) => print_operation_event(event)?,
        Payload::NowDiagnostics(diagnostics) => {
            println!("endpoint allocated: {}", diagnostics.endpoint_allocated);
            println!("connected: {}", diagnostics.connected);
            if let Some(capabilities) = &diagnostics.capabilities {
                println!("version: {}.{}", capabilities.version_major, capabilities.version_minor);
            }
        }
        _ => print_payload(payload.clone()),
    }
    Ok(())
}

fn print_operation_info(operation: &OperationInfo) {
    println!(
        "operation {}: {:?} ({:?})",
        operation.id, operation.kind, operation.state
    );
    if let Some(exit_code) = operation.exit_code {
        println!("exit code: {exit_code}");
    }
    if let Some(error) = &operation.error {
        eprintln!("{}", error.message);
    }
}

fn print_operation_event(event: &OperationEvent) -> anyhow::Result<()> {
    match &event.kind {
        OperationEventKind::Output {
            stream: NowStream::Stdout,
            data,
            ..
        } => {
            let mut stdout = std::io::stdout();
            stdout.write_all(data).context("write remote stdout")?;
            stdout.flush().context("flush remote stdout")?;
        }
        OperationEventKind::Output {
            stream: NowStream::Stderr,
            data,
            ..
        } => {
            let mut stderr = std::io::stderr();
            stderr.write_all(data).context("write remote stderr")?;
            stderr.flush().context("flush remote stderr")?;
        }
        OperationEventKind::Failed(error) => eprintln!("{}", error.message),
        _ => {}
    }
    Ok(())
}

fn print_now_ndjson(payload: &Payload) -> anyhow::Result<()> {
    println!(
        "{}",
        serde_json::to_string(&now_payload_json(payload)).context("serialize NDJSON output")?
    );
    Ok(())
}

fn now_payload_json(payload: &Payload) -> serde_json::Value {
    use serde_json::json;

    match payload {
        Payload::Empty => json!({"type": "ok"}),
        Payload::NowCapabilities(capabilities) => json!({
            "type": "capabilities",
            "version": {"major": capabilities.version_major, "minor": capabilities.version_minor},
            "heartbeat_ms": capabilities.heartbeat_ms,
            "run": capabilities.run,
            "process": capabilities.process,
            "batch": capabilities.batch,
            "powershell": capabilities.powershell,
            "pwsh": capabilities.pwsh,
            "io_redirection": capabilities.io_redirection,
            "unicode_console": capabilities.unicode_console,
        }),
        Payload::NowOperation(operation) => operation_json(operation),
        Payload::NowOperations(operations) => {
            json!({"type": "operations", "operations": operations.iter().map(operation_json).collect::<Vec<_>>()})
        }
        Payload::NowEvent(event) => match &event.kind {
            OperationEventKind::Output { stream, data, last } => json!({
                "type": "output",
                "operation_id": event.operation_id,
                "sequence": event.sequence,
                "stream": format!("{stream:?}").to_ascii_lowercase(),
                "data": data,
                "last": last,
            }),
            OperationEventKind::Completed { exit_code } => json!({
                "type": "completed", "operation_id": event.operation_id, "sequence": event.sequence, "exit_code": exit_code
            }),
            OperationEventKind::Started => {
                json!({"type": "started", "operation_id": event.operation_id, "sequence": event.sequence})
            }
            OperationEventKind::CancelAccepted => {
                json!({"type": "cancel_accepted", "operation_id": event.operation_id, "sequence": event.sequence})
            }
            OperationEventKind::Cancelled => {
                json!({"type": "cancelled", "operation_id": event.operation_id, "sequence": event.sequence})
            }
            OperationEventKind::Failed(error) => json!({
                "type": "failed",
                "operation_id": event.operation_id,
                "sequence": event.sequence,
                "error": {"category": format!("{:?}", error.category).to_ascii_lowercase(), "message": error.message},
            }),
        },
        Payload::NowDiagnostics(diagnostics) => json!({
            "type": "diagnostics",
            "endpoint_allocated": diagnostics.endpoint_allocated,
            "connected": diagnostics.connected,
            "capabilities": diagnostics.capabilities.as_ref().map(|capabilities| json!({
                "version": {"major": capabilities.version_major, "minor": capabilities.version_minor}
            })),
        }),
        _ => json!({"type": "unsupported_payload"}),
    }
}

fn operation_json(operation: &OperationInfo) -> serde_json::Value {
    serde_json::json!({
        "type": "operation",
        "id": operation.id,
        "kind": format!("{:?}", operation.kind).to_ascii_lowercase(),
        "state": format!("{:?}", operation.state).to_ascii_lowercase(),
        "detached": operation.detached,
        "exit_code": operation.exit_code,
        "retained_output_bytes": operation.retained_output_bytes,
        "next_sequence": operation.next_sequence,
        "error": operation.error.as_ref().map(|error| serde_json::json!({
            "category": format!("{:?}", error.category).to_ascii_lowercase(),
            "message": error.message,
        })),
    })
}

fn payload_remote_exit(payload: &Payload) -> Option<u32> {
    match payload {
        Payload::NowOperation(operation) => operation.exit_code,
        _ => None,
    }
}

/// Maps a remote `u32` process code to the CLI's platform process code contract.
pub fn remote_exit_status(exit_code: u32) -> i32 {
    match exit_code {
        0 => 0,
        1..=255 => i32::try_from(exit_code).unwrap_or(255),
        _ => 255,
    }
}

fn print_response(response: Response) -> anyhow::Result<()> {
    match response {
        Response::Ok(payload) => {
            print_payload(payload);
            Ok(())
        }
        Response::Err(message) => anyhow::bail!("{message}"),
    }
}

fn print_payload(payload: Payload) {
    match payload {
        Payload::Empty => println!("ok"),
        Payload::Status(status) => {
            println!("state: {:?}", status.state);
            if let Some(destination) = status.destination {
                println!("destination: {destination}");
            }
            if let (Some(width), Some(height)) = (status.width, status.height) {
                println!("resolution: {width}x{height}");
            }
            if let Some(frame_number) = status.frame_number {
                println!("frame: {frame_number}");
            }
            if let Some(message) = status.message {
                println!("detail: {message}");
            }
            println!("credentials loaded: {}", status.credentials_loaded);
        }
        Payload::Properties(dump) => {
            for entry in dump.entries {
                let value = match entry.value {
                    PropValue::Int(value) => value.to_string(),
                    PropValue::Str(value) => value,
                };
                // Descriptions are derived locally from the key: they are a static function of the
                // property name, so there is no reason to carry them over the wire.
                match property_description(&entry.key) {
                    Some(description) => println!("{} = {value}  # {description}", entry.key),
                    None => println!("{} = {value}", entry.key),
                }
            }
        }
        Payload::Logs(lines) => {
            for line in lines {
                println!("{line}");
            }
        }
        // Screenshots are handled out-of-band by `write_screenshot`, never printed.
        Payload::Screenshot { width, height, .. } => println!("frame {width}x{height}"),
        Payload::NowCapabilities(capabilities) => {
            println!("NOW {}.{}", capabilities.version_major, capabilities.version_minor);
        }
        Payload::NowOperation(operation) => print_operation_info(&operation),
        Payload::NowOperations(operations) => {
            for operation in &operations {
                print_operation_info(operation);
            }
        }
        Payload::NowEvent(event) => {
            let _ = print_operation_event(&event);
        }
        Payload::NowDiagnostics(diagnostics) => {
            println!("NOW endpoint allocated: {}", diagnostics.endpoint_allocated);
            println!("NOW connected: {}", diagnostics.connected);
        }
        Payload::RailStatus(status) => {
            println!("RAIL generation: {}", status.generation);
            println!("RAIL handshake complete: {}", status.handshake_complete);
        }
        Payload::SessionInfo(info) => {
            use ironrdp_rpc::ipc::{LogonErrorInfo, MonitorInfo, NetworkCharacteristicsInfo, SessionInfo};

            // Every type is destructured without `..`, so a field added to one fails to compile here until it's printed.
            let SessionInfo {
                remote_session_id,
                logon_complete,
                network,
                monitors,
                logon_error,
            } = info;
            if let Some(remote_session_id) = remote_session_id {
                println!("remote session id: {remote_session_id}");
            }
            println!("logon complete: {logon_complete}");
            if let Some(NetworkCharacteristicsInfo {
                base_rtt_ms,
                bandwidth_kbps,
                average_rtt_ms,
            }) = network
            {
                let mut parts = vec![format!("average rtt {average_rtt_ms} ms")];
                if let Some(base_rtt_ms) = base_rtt_ms {
                    parts.push(format!("base rtt {base_rtt_ms} ms"));
                }
                if let Some(bandwidth_kbps) = bandwidth_kbps {
                    parts.push(format!("bandwidth {bandwidth_kbps} kbps"));
                }
                println!("network: {}", parts.join(", "));
            }
            for (
                index,
                MonitorInfo {
                    left,
                    top,
                    right,
                    bottom,
                    primary,
                },
            ) in monitors.into_iter().enumerate()
            {
                let primary = if primary { " (primary)" } else { "" };
                println!("monitor {index}: {left},{top} to {right},{bottom}{primary}");
            }
            if let Some(LogonErrorInfo {
                notification_type,
                notification_data,
            }) = logon_error
            {
                println!("logon notification: type 0x{notification_type:08x}, data 0x{notification_data:08x}");
            }
        }
        Payload::RailEvents(events) => {
            println!("RAIL generation: {}", events.generation);
            for event in &events.events {
                print_rail_event(event);
            }
        }
        Payload::RailLaunch(launch) => {
            println!("queued RAIL launch {}: {}", launch.launch_id, launch.executable);
        }
        Payload::RailWindows(list) => print_rail_windows(&list),
        Payload::ClipboardText(text) | Payload::ClipboardHtml(text) => match text {
            Some(text) => println!("{text}"),
            None => println!("(empty)"),
        },
        // Handled out-of-band by the `ClipboardGetImage` command, never printed here.
        Payload::ClipboardImage(png) => println!("clipboard image ({} bytes)", png.as_ref().map_or(0, Vec::len)),
        Payload::ClipboardFileList(files) => match files {
            Some(files) if files.is_empty() => println!("(no files)"),
            Some(files) => {
                for (index, file) in files.iter().enumerate() {
                    // `name`/`relative_path` come from the remote peer. `CLIPRDR` sanitization
                    // removes path traversal and null bytes but not terminal control sequences;
                    // `escape_debug` keeps printable Unicode readable while escaping the ANSI/OSC
                    // control characters an unescaped print would otherwise pass straight to the
                    // terminal.
                    let path = match &file.relative_path {
                        Some(relative_path) => {
                            format!("{}\\{}", relative_path.escape_debug(), file.name.escape_debug())
                        }
                        None => file.name.escape_debug().to_string(),
                    };
                    let kind = if file.is_directory { "dir" } else { "file" };
                    let size = file.size.map_or_else(|| "?".to_owned(), |size| size.to_string());
                    // Unix seconds, not a formatted date: keeps this crate free of a date/time
                    // dependency for what is otherwise a plain integer field.
                    let mtime = file
                        .last_write_time
                        .map_or_else(|| "?".to_owned(), |time| time.to_string());
                    println!("{index}: {kind} {size:>12} {mtime:>10} {path}");
                }
            }
            None => println!("(no files on the remote clipboard)"),
        },
        // Handled out-of-band by the `ClipboardGetFile` command, never printed here.
        Payload::ClipboardFile(data) => println!("clipboard file ({} bytes)", data.len()),
        Payload::BrowserPrompts(prompts) => println!("browser prompts: {}", prompts.prompts.len()),
    }
}

/// Writes screenshot PNG bytes to disk, defaulting to `screenshot.png`.
fn write_screenshot(width: u16, height: u16, png: &[u8], path: &Path) -> anyhow::Result<()> {
    std::fs::write(path, png).with_context(|| format!("write {}", path.display()))?;
    println!("wrote {} ({width}x{height}, {} bytes)", path.display(), png.len());
    Ok(())
}

fn endpoint_from_arg(arg: Option<String>, backend: Backend) -> Endpoint {
    match arg {
        Some(value) => transport::endpoint_from_string(value),
        None => match backend {
            Backend::Daemon => transport::default_endpoint_named("ironrdp-agent"),
            Backend::ActiveX => transport::default_endpoint_named("ironrdp-activex"),
        },
    }
}

async fn ensure_activex_backend(endpoint: &Endpoint) -> anyhow::Result<()> {
    match transport::send_request(endpoint, &Request::Status).await {
        Ok(Response::Ok(_)) => Ok(()),
        Ok(Response::Err(error)) => anyhow::bail!("ActiveX RPC endpoint at {endpoint} rejected status: {error}"),
        Err(_) => anyhow::bail!(
            "ActiveX RPC endpoint is unavailable at {endpoint}; start an ActiveX host with IRONRDP_ACTIVEX_RPC=1"
        ),
    }
}

/// Short, LLM-facing descriptions for the configuration keys recognized by [`ironrdp_cfg`], derived
/// locally from the key name when printing a dump (kept out of the wire protocol on purpose).
///
/// Keys are the canonical lowercase `.rdp` names. Secret keys are listed for completeness even
/// though `ConfigBuilder::build` strips them before a session starts, so they never appear in a
/// dump.
fn property_description(key: &str) -> Option<&'static str> {
    // PropertySet keys are case-sensitive and ironrdp-cfg mixes casings (e.g. `ClearTextPassword`),
    // so normalize to lowercase to match the canonical lowercase arms below.
    let description = match key.to_ascii_lowercase().as_str() {
        // â”€â”€ Standard .rdp keys â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
        "full address" => "RDP server address as host[:port]",
        "alternate full address" => "fallback RDP server address (host[:port]) tried if 'full address' fails",
        "server port" => "RDP server TCP port (default 3389)",
        "username" => "RDP account user name",
        "domain" => "RDP account domain",
        "cleartextpassword" => "plaintext RDP account password (secret)",
        "desktopwidth" => "requested remote desktop width in pixels",
        "desktopheight" => "requested remote desktop height in pixels",
        "desktopscalefactor" => "remote desktop DPI scale factor, in percent (e.g. 100, 150)",
        "compression" => "enable bulk data compression (0/1)",
        "audiomode" => "remote audio mode (0 = play on client, 1 = play on server, 2 = disabled)",
        "redirectclipboard" => "enable clipboard redirection (0/1)",
        "redirectprinters" => {
            "redirect the local default Windows printer; settings persist per server (0/1, Windows only)"
        }
        "redirectcomports" => "redirect every local serial (COM) and parallel (LPT) port (0/1, Windows only)",
        "enablecredsspsupport" => "enable CredSSP/NLA authentication (0/1)",
        "alternate shell" => "program to launch on connect instead of the desktop shell",
        "shell working directory" => "working directory for the alternate shell or RemoteApp program",
        "remoteapplicationname" => "RemoteApp display name",
        "remoteapplicationprogram" => "RemoteApp program path to launch",
        // â”€â”€ RD gateway â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
        "gatewayhostname" => "RD gateway host name",
        "gatewayusername" => "RD gateway user name",
        "gatewaypassword" => "RD gateway password (secret)",
        "gatewayusagemethod" => {
            "when to use the RD gateway (0 = direct, 1 = always, 2 = detect, 3 = default, 4 = direct, bypass for local)"
        }
        "gatewaycredentialssource" => {
            "RD gateway credential source (0 = server, 1 = user, 2 = profile, 3 = prompt, 4 = smart card, 5 = logon)"
        }
        // â”€â”€ Kerberos â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
        "kdcproxyname" => "Kerberos KDC proxy name",
        "kdcproxyurl" => "Kerberos KDC proxy URL",
        // â”€â”€ IronRDP extensions (ironrdp_ prefix) â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
        "ironrdp_autologon" => "attempt automatic logon with the supplied credentials (0/1)",
        "ironrdp_colordepth" => "color depth in bits per pixel (e.g. 16 or 32)",
        "ironrdp_compressionlevel" => "bulk compression level",
        "ironrdp_dvcpipeproxy" => "DVC pipe proxy specs, comma-separated 'channel=pipe' pairs",
        "ironrdp_dvcplugin" => "DVC plugin library paths, comma-separated",
        "ironrdp_qoi" => "enable the QOI graphics codec (0/1)",
        "ironrdp_qoiz" => "enable the QOIZ (compressed QOI) graphics codec (0/1)",
        "ironrdp_rdpdr" => "enable the RDPDR device-redirection channel (0/1)",
        "ironrdp_smartcard" => "enable smart-card device redirection (0/1)",
        "ironrdp_tls" => "use plain TLS security instead of CredSSP/Hybrid (0/1)",
        "ironrdp_certificate_validation" => "agent daemon TLS certificate validation policy set at daemon startup",
        "ironrdp_accept_certificate" => {
            "server certificate accepted for this connection only, as `host:port <sha256>` lines"
        }
        "ironrdp_fakeeventsinterval" => "interval in minutes between synthetic keep-alive input events",
        "ironrdp_rdcleanpathtoken" => "RDCleanPath authentication token (secret)",
        "ironrdp_rdcleanpathurl" => "RDCleanPath proxy URL",
        "ironrdp_gatewayrpch" => "use authenticated RPC over HTTP for the RD gateway instead of HTTP/WebSocket (0/1)",
        "ironrdp_serverpointer" => "render the server-side pointer instead of a client-drawn pointer (0/1)",
        _ => return None,
    };
    Some(description)
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::path::PathBuf;

    use clap::{CommandFactory as _, Parser as _};
    #[cfg(windows)]
    use ironrdp_cfg::PropertySetExt as _;
    use ironrdp_rpc::ipc::Request;

    #[cfg(windows)]
    use super::SandboxCommand;
    use super::{
        Backend, CertCommand, Cli, Command, CommonExecutionArgs, MAX_UNICODE_TEXT_CHARS, NowExecutionKind,
        SessionCommand, build_connect_request, build_now_execution, endpoint_from_arg, run, should_auto_start,
    };

    #[test]
    fn disconnect_commands_accept_an_optional_server_guard() {
        let cli = Cli::try_parse_from(["ironrdp-agent", "disconnect", "--server", "IT-HELP-RDM"])
            .expect("guarded disconnect");
        let Some(Command::Disconnect(args)) = cli.command else {
            panic!("expected disconnect");
        };
        assert_eq!(args.server.as_deref(), Some("IT-HELP-RDM"));

        let cli = Cli::try_parse_from(["ironrdp-agent", "session", "disconnect", "--server", "IT-HELP-RDM"])
            .expect("session disconnect");
        let Some(Command::Session(SessionCommand::Disconnect(args))) = cli.command else {
            panic!("expected session disconnect");
        };
        assert_eq!(args.server.as_deref(), Some("IT-HELP-RDM"));
    }

    #[test]
    fn only_default_daemon_connects_start_automatically() {
        assert!(should_auto_start(Backend::Daemon, false, false, false));
        assert!(should_auto_start(Backend::Daemon, true, false, true));
        assert!(!should_auto_start(Backend::Daemon, true, false, false));
        assert!(!should_auto_start(Backend::Daemon, false, true, false));
        assert!(!should_auto_start(Backend::ActiveX, false, false, true));
    }

    // oracle: mutant accepting an invalid or ambiguous download directory.
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    #[test]
    fn daemon_download_directory_is_explicit_and_unambiguous() {
        let directory = std::env::current_dir().expect("directory");
        let path = directory.to_str().expect("UTF-8");
        let cli = Cli::try_parse_from(["ironrdp-agent", "daemon", "start", "--rdpdr-download-dir", path])
            .expect("download option");
        let Some(Command::Daemon(super::DaemonCommand::Start(args))) = cli.command else {
            panic!("expected daemon start");
        };
        let settings = super::daemon_settings(args.daemon).expect("settings");
        assert_eq!(settings.rdpdr_download_dir.as_ref(), Some(&directory));
        assert!(Cli::try_parse_from(["ironrdp-agent", "daemon", "start", "--rdpdr-download-dir"]).is_err());
        assert!(
            Cli::try_parse_from([
                "ironrdp-agent",
                "daemon",
                "start",
                "--rdpdr-download-dir",
                path,
                "--rdpdr-download-dir",
                path,
            ])
            .is_err()
        );
        for invalid in ["", "relative", "/nonexistent-ircef-download-directory"] {
            assert!(
                Cli::try_parse_from(["ironrdp-agent", "daemon", "start", "--rdpdr-download-dir", invalid]).is_err()
            );
        }
    }

    #[tokio::test]
    async fn activex_attach_is_rejected_before_probing_the_host() {
        let cli = Cli::try_parse_from(["ironrdp-agent", "--backend", "active-x", "attach"])
            .expect("parse ActiveX attachment");
        let error = run(cli).await.expect_err("ActiveX attachment is unsupported");
        assert_eq!(error.to_string(), "attach requires --backend daemon");
    }

    #[test]
    fn backend_endpoint_selection_is_distinct_and_overridable() {
        let daemon = endpoint_from_arg(None, Backend::Daemon).to_string();
        let activex = endpoint_from_arg(None, Backend::ActiveX).to_string();

        assert_ne!(daemon, activex);
        assert!(daemon.contains("ironrdp-agent"));
        assert!(activex.contains("ironrdp-activex"));
        #[cfg(windows)]
        assert_eq!(
            endpoint_from_arg(Some("custom-rpc-endpoint".to_owned()), Backend::ActiveX).to_string(),
            r"\\.\pipe\custom-rpc-endpoint"
        );
        #[cfg(unix)]
        assert_eq!(
            endpoint_from_arg(Some("custom-rpc-endpoint".to_owned()), Backend::ActiveX).to_string(),
            "custom-rpc-endpoint"
        );
    }

    #[cfg(windows)]
    #[test]
    fn daemon_rdpdr_drive_flags_parse_multiple_static_volumes() {
        let cli = Cli::try_parse_from([
            "ironrdp-agent",
            "daemon-start",
            "--rdpdr-drive",
            r"System=C:\",
            "--rdpdr-drive",
            r"Data=D:\",
        ])
        .expect("valid multiple-drive configuration");

        let Some(Command::DaemonStart(args)) = cli.command else {
            panic!("expected daemon-start command");
        };
        assert_eq!(args.rdpdr_drives.len(), 2);
        assert_eq!(args.rdpdr_drives[0].display_name(), "System");
        assert_eq!(args.rdpdr_drives[0].root_path(), PathBuf::from(r"C:\"));
        assert_eq!(args.rdpdr_drives[1].display_name(), "Data");
        assert_eq!(args.rdpdr_drives[1].root_path(), PathBuf::from(r"D:\"));
    }

    #[cfg(windows)]
    #[test]
    fn daemon_rdpdr_drive_flags_reject_invalid_definitions() {
        for drive in ["C:\\", "=C:\\", "Data=", "too-long=C:\\", "Data/C:\\"] {
            assert!(Cli::try_parse_from(["ironrdp-agent", "daemon-start", "--rdpdr-drive", drive]).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn sandbox_start_parses_optional_id_and_config_file() {
        let cli = Cli::try_parse_from([
            "ironrdp-agent",
            "sandbox",
            "start",
            "--id",
            "8825f947-7d05-46e5-9efb-317ca83500ec",
            "--config",
            "sandbox.wsb",
        ])
        .expect("valid sandbox start arguments");

        let Some(Command::Sandbox(args)) = cli.command else {
            panic!("expected sandbox command");
        };
        let SandboxCommand::Start { id, config } = args.command else {
            panic!("expected sandbox start command");
        };
        assert_eq!(id.as_deref(), Some("8825f947-7d05-46e5-9efb-317ca83500ec"));
        assert_eq!(config, Some(PathBuf::from("sandbox.wsb")));
    }

    #[cfg(windows)]
    #[test]
    fn vmconnect_defaults_to_localhost_and_basic_mode_is_explicit() {
        const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
        let cli = Cli::try_parse_from([
            "ironrdp-agent",
            "connect",
            "--vmconnect",
            VM_ID,
            "--vmconnect-basic",
            "--vmconnect-current-user",
            "--prop",
            r"ironrdp_named_pipe:s:\\.\pipe\lower-precedence",
        ])
        .expect("valid VMConnect arguments");
        let Some(Command::Connect(args)) = cli.command else {
            panic!("expected connect command");
        };
        let Request::Connect { properties, .. } = build_connect_request(args).expect("valid VMConnect request") else {
            panic!("expected connect request");
        };

        assert_eq!(properties.vmconnect_id(), Some(VM_ID));
        assert_eq!(properties.vmconnect_basic(), Some(true));
        assert_eq!(properties.vmconnect_current_user(), Some(true));
        assert_eq!(properties.named_pipe(), None);
        assert_eq!(
            properties
                .full_address()
                .expect("valid full address")
                .expect("localhost default")
                .to_string(),
            "localhost"
        );
    }

    #[test]
    fn daemon_start_can_skip_certificate_check() {
        let cli = Cli::try_parse_from(["ironrdp-agent", "daemon-start", "--skip-certificate-check"])
            .expect("valid explicit certificate-validation override");

        let Some(Command::DaemonStart(args)) = cli.command else {
            panic!("expected daemon-start command");
        };
        assert!(args.skip_certificate_check);
    }

    #[cfg(windows)]
    #[test]
    fn daemon_start_can_enable_smartcard() {
        let cli = Cli::try_parse_from(["ironrdp-agent", "daemon-start", "--smartcard"])
            .expect("valid smartcard configuration");

        let Some(Command::DaemonStart(args)) = cli.command else {
            panic!("expected daemon-start command");
        };
        assert!(args.smartcard);
    }

    #[test]
    fn daemon_start_rejects_superseded_certificate_flag() {
        assert!(Cli::try_parse_from(["ironrdp-agent", "daemon-start", "--ignore-certificates"]).is_err());
    }

    #[test]
    fn attach_auto_fit_defaults_on_with_explicit_opt_out() {
        for (flags, expected) in [
            (Vec::<&str>::new(), true),
            (vec!["--fit"], true),
            (vec!["--no-fit"], false),
        ] {
            let cli =
                Cli::try_parse_from(["ironrdp-agent", "attach"].into_iter().chain(flags)).expect("valid attach flags");
            let Some(Command::Attach(args)) = cli.command else {
                panic!("expected attach command");
            };
            assert_eq!(args.fit || !args.no_fit, expected);
        }
        assert!(Cli::try_parse_from(["ironrdp-agent", "attach", "--fit", "--no-fit"]).is_err());
    }

    #[test]
    fn connection_flags_use_process_local_environment_defaults() {
        let command = Cli::command();
        let connect = command
            .get_subcommands()
            .find(|command| command.get_name() == "connect")
            .expect("connect subcommand must be registered");

        for (argument, variable) in [
            ("server", "RDP_HOSTNAME"),
            ("username", "RDP_USERNAME"),
            ("password", "RDP_PASSWORD"),
        ] {
            let environment = connect
                .get_arguments()
                .find(|candidate| candidate.get_id() == argument)
                .and_then(clap::Arg::get_env);
            assert_eq!(environment, Some(variable.as_ref()));
        }
    }

    #[test]
    fn shell_is_not_an_agent_command() {
        assert!(Cli::try_parse_from(["ironrdp-agent", "now", "shell"]).is_err());
    }

    #[test]
    fn cert_trust_parses_fingerprint_and_rejects_malformed_values() {
        let fingerprint = "ab".repeat(32);
        let cli = Cli::try_parse_from(["ironrdp-agent", "cert", "trust", "IT-HELP-RDM", &fingerprint])
            .expect("valid cert trust command");

        let Some(Command::Cert(CertCommand::Trust {
            endpoint,
            fingerprint: parsed,
        })) = cli.command
        else {
            panic!("expected cert trust command");
        };
        assert_eq!(endpoint, "IT-HELP-RDM");
        assert_eq!(parsed.to_string(), fingerprint);
        assert!(Cli::try_parse_from(["ironrdp-agent", "cert", "trust", "IT-HELP-RDM", "abcd"]).is_err());
        assert!(Cli::try_parse_from(["ironrdp-agent", "cert", "remove"]).is_err());
    }

    #[test]
    fn unicode_text_rejects_empty_and_oversized_requests() {
        assert!(Cli::try_parse_from(["ironrdp-agent", "type-unicode", "--text", ""]).is_err());
        assert!(
            Cli::try_parse_from([
                "ironrdp-agent",
                "type-unicode",
                "--text",
                &"x".repeat(MAX_UNICODE_TEXT_CHARS + 1),
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["ironrdp-agent", "type-unicode", "--text", "test"]).is_ok());
    }

    #[test]
    fn powershell_request_defaults_are_safe() {
        let request = build_now_execution(
            NowExecutionKind::PowerShell,
            "Get-Date".to_owned(),
            None,
            CommonExecutionArgs {
                directory: None,
                stdin: None,
                timeout: None,
                detached: false,
                operation_id_file: None,
            },
            true,
            true,
        )
        .expect("valid request");

        assert!(request.no_profile);
        assert!(request.non_interactive);
    }

    fn remote_guard_cli_parse(extra: &[&str]) -> Result<Cli, clap::Error> {
        let mut arguments = vec![
            "ironrdp-agent",
            "connect",
            "--server",
            "remote-guard.invalid",
            "--username",
            "remote_guard_user",
            "--password=",
            "--domain",
            "REMOTE_GUARD",
        ];
        arguments.extend_from_slice(extra);
        Cli::try_parse_from(arguments)
    }

    fn remote_guard_cli_properties(extra: &[&str]) -> ironrdp_propertyset::PropertySet {
        let cli = remote_guard_cli_parse(extra).unwrap_or_else(|_| panic!("fixed connect arguments must parse"));
        let Some(Command::Connect(args)) = cli.command else {
            panic!("expected connect arguments");
        };
        let request = build_connect_request(args).unwrap_or_else(|_| panic!("parse-only connect request must build"));
        let Request::Connect { properties, .. } = request else {
            panic!("expected connect request");
        };
        properties
    }

    fn remote_guard_assert_cli_mode(
        properties: &ironrdp_propertyset::PropertySet,
        mode: ironrdp_cfg::RemoteGuardMode,
        value: i64,
    ) {
        use ironrdp_cfg::PropertySetExt as _;

        assert_eq!(properties.remote_guard_mode(), Ok(Some(mode)));
        assert_eq!(properties.get::<i64>("ironrdp_remote_guard"), Some(value));
        assert_eq!(properties.get::<&str>("ironrdp_remote_guard"), None);
    }

    #[test]
    fn remote_guard_cli_bare_flag_defaults_to_negotiate() {
        let properties = remote_guard_cli_properties(&["--remote-guard"]);
        remote_guard_assert_cli_mode(&properties, ironrdp_cfg::RemoteGuardMode::Negotiate, 1);
    }

    #[test]
    fn remote_guard_cli_explicit_modes_use_property_values() {
        for (spelling, mode, value) in [
            ("negotiate", ironrdp_cfg::RemoteGuardMode::Negotiate, 1),
            ("ntlm", ironrdp_cfg::RemoteGuardMode::Ntlm, 2),
            ("kerberos", ironrdp_cfg::RemoteGuardMode::Kerberos, 3),
        ] {
            let properties = remote_guard_cli_properties(&["--remote-guard", spelling]);
            remote_guard_assert_cli_mode(&properties, mode, value);
        }
    }

    #[test]
    fn remote_guard_cli_omission_preserves_property() {
        use ironrdp_cfg::PropertySetExt as _;

        let properties = remote_guard_cli_properties(&[]);
        assert_eq!(properties.remote_guard_mode(), Ok(None));
        assert_eq!(properties.get::<i64>("ironrdp_remote_guard"), None);
        assert_eq!(properties.get::<&str>("ironrdp_remote_guard"), None);
        for (property, mode, value) in [
            ("ironrdp_remote_guard:i:0", ironrdp_cfg::RemoteGuardMode::Disabled, 0),
            ("ironrdp_remote_guard:i:1", ironrdp_cfg::RemoteGuardMode::Negotiate, 1),
            ("ironrdp_remote_guard:i:2", ironrdp_cfg::RemoteGuardMode::Ntlm, 2),
            ("ironrdp_remote_guard:i:3", ironrdp_cfg::RemoteGuardMode::Kerberos, 3),
        ] {
            let properties = remote_guard_cli_properties(&["--prop", property]);
            remote_guard_assert_cli_mode(&properties, mode, value);
        }
        let named = remote_guard_cli_properties(&["--prop", "ironrdp_remote_guard:s:ntlm"]);
        assert_eq!(named.remote_guard_mode(), Ok(Some(ironrdp_cfg::RemoteGuardMode::Ntlm)));
    }

    #[test]
    fn remote_guard_cli_flag_overrides_property() {
        for (flag, mode, value) in [
            (&["--remote-guard"][..], ironrdp_cfg::RemoteGuardMode::Negotiate, 1),
            (
                &["--remote-guard", "negotiate"][..],
                ironrdp_cfg::RemoteGuardMode::Negotiate,
                1,
            ),
            (&["--remote-guard", "ntlm"][..], ironrdp_cfg::RemoteGuardMode::Ntlm, 2),
            (
                &["--remote-guard", "kerberos"][..],
                ironrdp_cfg::RemoteGuardMode::Kerberos,
                3,
            ),
        ] {
            for (property, property_value) in [
                ("ironrdp_remote_guard:i:0", 0),
                ("ironrdp_remote_guard:i:1", 1),
                ("ironrdp_remote_guard:i:2", 2),
                ("ironrdp_remote_guard:i:3", 3),
                ("ironrdp_remote_guard:s:kerberos", -1),
            ] {
                if property_value == value {
                    continue;
                }
                for property_first in [true, false] {
                    let mut arguments = Vec::new();
                    if property_first {
                        arguments.extend_from_slice(&["--prop", property]);
                        arguments.extend_from_slice(flag);
                    } else {
                        arguments.extend_from_slice(flag);
                        arguments.extend_from_slice(&["--prop", property]);
                    }
                    let properties = remote_guard_cli_properties(&arguments);
                    remote_guard_assert_cli_mode(&properties, mode, value);
                }
            }
        }
    }

    #[test]
    fn remote_guard_cli_repeated_properties_are_last_writer_wins() {
        let cases = [
            ("ironrdp_remote_guard:i:0", ironrdp_cfg::RemoteGuardMode::Disabled, 0),
            ("ironrdp_remote_guard:i:1", ironrdp_cfg::RemoteGuardMode::Negotiate, 1),
            ("ironrdp_remote_guard:i:2", ironrdp_cfg::RemoteGuardMode::Ntlm, 2),
            ("ironrdp_remote_guard:i:3", ironrdp_cfg::RemoteGuardMode::Kerberos, 3),
        ];
        for (first, _, first_value) in cases {
            for (last, mode, value) in cases {
                if first_value == value {
                    continue;
                }
                let properties = remote_guard_cli_properties(&["--prop", first, "--prop", last]);
                remote_guard_assert_cli_mode(&properties, mode, value);
            }
        }
    }

    #[test]
    fn remote_guard_cli_rejects_invalid_flag_values() {
        for value in ["disabled", "kerberos-ntlm", "kerberos_ntlm"] {
            let error = match remote_guard_cli_parse(&["--remote-guard", value]) {
                Ok(_) => panic!("invalid remote guard spelling must fail"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
        }
    }

    #[test]
    fn remote_guard_cli_invalid_property_remains_explicit() {
        use ironrdp_cfg::PropertySetExt as _;

        let properties = remote_guard_cli_properties(&["--prop", "ironrdp_remote_guard:i:4"]);
        assert_eq!(properties.get::<i64>("ironrdp_remote_guard"), Some(4));
        assert_eq!(properties.get::<&str>("ironrdp_remote_guard"), None);
        assert_eq!(properties.remote_guard_mode(), Err(ironrdp_cfg::InvalidRemoteGuardMode));

        let properties = remote_guard_cli_properties(&["--prop", "ironrdp_remote_guard:s:kerberos-ntlm"]);
        assert_eq!(properties.get::<&str>("ironrdp_remote_guard"), Some("kerberos-ntlm"));
        assert_eq!(properties.get::<i64>("ironrdp_remote_guard"), None);
        assert_eq!(properties.remote_guard_mode(), Err(ironrdp_cfg::InvalidRemoteGuardMode));
    }

    fn remote_guard_cli_dispatch_error(extra: &[&str]) -> anyhow::Error {
        use core::future::Future as _;
        use core::task::{Context, Poll, Waker};

        let mut arguments = vec!["--backend", "active-x", "--endpoint", "remote-guard\0invalid"];
        arguments.extend_from_slice(extra);
        let cli = remote_guard_cli_parse(&arguments).expect("fixed ActiveX connect arguments must parse");
        let mut dispatch = std::pin::pin!(run(cli));
        match dispatch.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(Err(error)) => error,
            Poll::Ready(Ok(())) => panic!("ActiveX dispatch must not succeed"),
            Poll::Pending => panic!("ActiveX policy must finish before asynchronous I/O"),
        }
    }

    #[test]
    fn remote_guard_cli_activex_rejects_enabled_before_dispatch() {
        for arguments in [
            vec!["--remote-guard"],
            vec!["--remote-guard", "ntlm"],
            vec!["--prop", "ironrdp_remote_guard:i:1"],
            vec!["--prop", "ironrdp_remote_guard:i:2"],
        ] {
            let error = remote_guard_cli_dispatch_error(&arguments);
            assert_eq!(error.to_string(), "remote credential guard requires --backend daemon");
            assert!(error.downcast_ref::<ironrdp_cfg::InvalidRemoteGuardMode>().is_none());
        }
    }

    #[test]
    fn restricted_admin_cli_flag_sets_property() {
        use ironrdp_cfg::PropertySetExt as _;

        let properties = remote_guard_cli_properties(&["--restricted-admin"]);
        assert_eq!(properties.restricted_admin(), Some(true));
        assert_eq!(properties.get::<i64>("ironrdp_restricted_admin"), Some(1));

        let properties = remote_guard_cli_properties(&[]);
        assert_eq!(properties.restricted_admin(), None);

        let properties = remote_guard_cli_properties(&["--prop", "ironrdp_restricted_admin:i:1"]);
        assert_eq!(properties.restricted_admin(), Some(true));
    }

    #[test]
    fn restricted_admin_cli_conflicts_with_remote_guard() {
        let Err(error) = remote_guard_cli_parse(&["--restricted-admin", "--remote-guard"]) else {
            panic!("--restricted-admin and --remote-guard must conflict");
        };
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn restricted_admin_cli_activex_rejects_before_dispatch() {
        for arguments in [
            vec!["--restricted-admin"],
            vec!["--prop", "ironrdp_restricted_admin:i:1"],
        ] {
            let error = remote_guard_cli_dispatch_error(&arguments);
            assert_eq!(error.to_string(), "Restricted Admin Mode requires --backend daemon");
        }
    }

    #[test]
    fn remote_guard_cli_activex_rejects_invalid_merged_mode() {
        for property in [
            "ironrdp_remote_guard:i:-1",
            "ironrdp_remote_guard:i:4",
            "ironrdp_remote_guard:s:kerberos-ntlm",
        ] {
            let error = remote_guard_cli_dispatch_error(&["--prop", property]);
            assert_eq!(
                error.downcast_ref::<ironrdp_cfg::InvalidRemoteGuardMode>(),
                Some(&ironrdp_cfg::InvalidRemoteGuardMode)
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn remote_guard_cli_activex_disabled_keeps_backend_routing() {
        for arguments in [vec![], vec!["--prop", "ironrdp_remote_guard:i:0"]] {
            let error = remote_guard_cli_dispatch_error(&arguments);
            assert_eq!(
                error.to_string(),
                "ActiveX RPC endpoint is unavailable at \\\\.\\pipe\\remote-guard\0invalid; start an ActiveX host with IRONRDP_ACTIVEX_RPC=1"
            );
        }
    }

    /// The endpoint requested by `.rdp` file `lines`.
    fn requested(lines: &[&str]) -> Option<String> {
        let mut properties = ironrdp_propertyset::PropertySet::new();
        ironrdp_rdpfile::load(&mut properties, &lines.join("\r\n")).expect("valid .rdp lines");
        super::requested_endpoint(&properties).expect("valid properties")
    }

    // oracle: mutant a requested_endpoint that drops the port or ignores the address fallbacks
    #[rstest::rstest]
    #[case::default_port(&["full address:s:RDP.example.test"], Some("rdp.example.test:3389"))]
    #[case::own_port(&["full address:s:rdp.example.test:3390"], Some("rdp.example.test:3390"))]
    #[case::server_port(&["full address:s:rdp.example.test", "server port:i:3391"], Some("rdp.example.test:3391"))]
    #[case::alternate(&["alternate full address:s:alt.example.test"], Some("alt.example.test:3389"))]
    #[case::full_over_alternate(
        &["full address:s:rdp.example.test", "alternate full address:s:alt.example.test"],
        Some("rdp.example.test:3389")
    )]
    #[case::ipv6(&["full address:s:[fe80::1]:3389"], Some("[fe80::1]:3389"))]
    #[case::vm_id(
        &["full address:s:932101F1-54BF-4DE3-8C76-29AADF8B8B10"],
        Some("932101f1-54bf-4de3-8c76-29aadf8b8b10:3389")
    )]
    #[case::no_server(&[], None)]
    #[case::vmconnect(
        &["full address:s:hyperv.example.test", "ironrdp_vmconnect:s:932101F1-54BF-4DE3-8C76-29AADF8B8B10"],
        None
    )]
    fn requested_endpoint_identifies_the_target(#[case] lines: &[&str], #[case] expected: Option<&str>) {
        assert_eq!(requested(lines).as_deref(), expected);
    }

    fn status(state: ironrdp_rpc::ipc::ConnState, session_id: Option<u64>) -> ironrdp_rpc::ipc::StatusInfo {
        ironrdp_rpc::ipc::StatusInfo {
            state,
            destination: Some("rdp.example.test:3389".to_owned()),
            width: None,
            height: None,
            message: Some("server closed the connection".to_owned()),
            credentials_loaded: false,
            untrusted_certificate: None,
            frame_number: None,
            session_id,
        }
    }

    // oracle: mutant a session_outcome that follows whichever session the daemon reports
    #[test]
    fn the_wait_ends_with_its_own_session() {
        use ironrdp_rpc::ipc::ConnState;

        assert!(super::session_outcome(1, &status(ConnState::Connected, Some(1))).is_none());
        assert!(matches!(
            super::session_outcome(1, &status(ConnState::Disconnected, Some(1))),
            Some(Ok(()))
        ));
        let failed = super::session_outcome(1, &status(ConnState::Failed, Some(1)));
        assert!(
            matches!(&failed, Some(Err(error)) if error.to_string() == "server closed the connection"),
            "{failed:?}"
        );
        // A session that replaced this one says nothing about how this one ended.
        let replaced = super::session_outcome(1, &status(ConnState::Connected, Some(2)));
        assert!(
            matches!(&replaced, Some(Err(error)) if error.to_string().contains("another one in its place")),
            "{replaced:?}"
        );
        assert!(matches!(
            super::session_outcome(1, &status(ConnState::NoSession, None)),
            Some(Err(_))
        ));
    }
}
