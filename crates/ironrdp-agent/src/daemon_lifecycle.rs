//! Starting and stopping the per-user daemon without tying it to a terminal.

#![allow(clippy::print_stdout)]

use core::time::Duration;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};

use anyhow::Context as _;
use ironrdp_daemon::daemon::{DaemonOptions, RdpdrDriveConfig};
use ironrdp_pdu::rdp::server_error_info::ProtocolIndependentCode;
use ironrdp_propertyset::{PropertySet, Value};
use ironrdp_rpc::ipc::{ConnState, Payload, Request, Response, StatusInfo};
use ironrdp_rpc::transport::{self, Endpoint, Listener};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_STARTUP_BYTES: u64 = 1024 * 1024;
const MAX_LOG_BYTES: u64 = ironrdp_daemon::daemon::MAX_DAEMON_LOG_BYTES;

#[derive(Default)]
pub(crate) struct Settings {
    pub(crate) overlay: PropertySet,
    pub(crate) skip_certificate_check: bool,
    pub(crate) rdpdr_drives: Vec<RdpdrDriveConfig>,
    pub(crate) rdpdr_download_dir: Option<PathBuf>,
    pub(crate) smartcard: bool,
    pub(crate) no_browser_channel: bool,
}

impl Settings {
    fn into_parts(self) -> (PropertySet, DaemonOptions) {
        let options = DaemonOptions::default()
            .with_certificate_check_skipped(self.skip_certificate_check)
            .with_rdpdr_drives(self.rdpdr_drives)
            .with_rdpdr_download_dir(self.rdpdr_download_dir)
            .with_smartcard(self.smartcard)
            .with_browser_channel(!self.no_browser_channel);
        (self.overlay, options)
    }

    pub(crate) async fn run(self, endpoint: Endpoint) -> anyhow::Result<()> {
        let (overlay, options) = self.into_parts();
        ironrdp_daemon::daemon::run(endpoint, overlay, options).await
    }

    fn is_default(&self) -> bool {
        self.overlay.iter().next().is_none()
            && !self.skip_certificate_check
            && self.rdpdr_drives.is_empty()
            && self.rdpdr_download_dir.is_none()
            && !self.smartcard
            && !self.no_browser_channel
    }

    pub(crate) async fn run_child(endpoint: Endpoint, bootstrap: String) -> anyhow::Result<()> {
        use std::io::{Seek as _, Write as _};

        let mut log = open_log(&log_path()?)?;
        let result = async {
            let (settings, mut stream) = Settings::read_bootstrap(bootstrap).await?;
            let (overlay, options) = settings.into_parts();
            transport::prepare_endpoint(&endpoint).await?;
            let listener = Listener::bind(&endpoint).with_context(|| format!("bind IPC endpoint {endpoint}"))?;
            // A status reply alone could come from a competing daemon with different settings.
            stream
                .write_u8(1)
                .await
                .context("acknowledge daemon endpoint ownership")?;
            stream.flush().await.context("flush daemon startup acknowledgement")?;
            drop(stream);
            ironrdp_daemon::daemon::run_with_log(
                endpoint,
                listener,
                overlay,
                options,
                log.try_clone().context("clone daemon log handle")?,
            )
            .await
        }
        .await;
        if let Err(error) = &result {
            let _ = log.seek(io::SeekFrom::End(0));
            let _ = writeln!(&log, "daemon failed: {error:#}");
        }
        result
    }

    async fn read_bootstrap(bootstrap: String) -> anyhow::Result<(Self, transport::ClientStream)> {
        let endpoint = transport::endpoint_from_string(bootstrap);
        let mut stream = transport::connect(&endpoint)
            .await
            .context("connect to daemon bootstrap endpoint")?;
        let length = u64::from(stream.read_u32_le().await.context("read daemon startup length")?);
        anyhow::ensure!(
            length <= MAX_STARTUP_BYTES,
            "daemon startup settings exceed {MAX_STARTUP_BYTES} bytes"
        );
        let mut bytes = vec![0; usize::try_from(length)?];
        stream
            .read_exact(&mut bytes)
            .await
            .context("read daemon startup settings")?;
        let config: StartupConfig = serde_json::from_slice(&bytes).context("decode daemon startup settings")?;
        Ok((config.into_settings()?, stream))
    }
}

#[derive(Serialize, Deserialize)]
struct StartupConfig {
    overlay: Vec<(String, StartupValue)>,
    skip_certificate_check: bool,
    rdpdr_drives: Vec<(PathBuf, String)>,
    #[serde(default)]
    rdpdr_download_dir: Option<PathBuf>,
    smartcard: bool,
    #[serde(default)]
    no_browser_channel: bool,
}

#[derive(Serialize, Deserialize)]
enum StartupValue {
    Int(i64),
    Str(String),
}

impl From<&Settings> for StartupConfig {
    fn from(settings: &Settings) -> Self {
        let overlay = settings
            .overlay
            .iter()
            .map(|(key, value)| {
                let value = match value {
                    Value::Int(number) => StartupValue::Int(*number),
                    Value::Str(text) => StartupValue::Str(text.clone()),
                };
                (key.to_string(), value)
            })
            .collect();
        Self {
            overlay,
            skip_certificate_check: settings.skip_certificate_check,
            rdpdr_drives: settings
                .rdpdr_drives
                .iter()
                .map(|drive| (drive.root_path().to_path_buf(), drive.display_name().to_owned()))
                .collect(),
            smartcard: settings.smartcard,
            rdpdr_download_dir: settings.rdpdr_download_dir.clone(),
            no_browser_channel: settings.no_browser_channel,
        }
    }
}

impl StartupConfig {
    fn into_settings(self) -> anyhow::Result<Settings> {
        let mut overlay = PropertySet::new();
        for (key, value) in self.overlay {
            overlay.insert(
                key,
                match value {
                    StartupValue::Int(number) => Value::Int(number),
                    StartupValue::Str(text) => Value::Str(text),
                },
            );
        }
        let rdpdr_drives = self
            .rdpdr_drives
            .into_iter()
            .map(|(root, name)| RdpdrDriveConfig::new(root, name))
            .collect::<anyhow::Result<_>>()?;
        Ok(Settings {
            overlay,
            skip_certificate_check: self.skip_certificate_check,
            rdpdr_drives,
            rdpdr_download_dir: self.rdpdr_download_dir,
            smartcard: self.smartcard,
            no_browser_channel: self.no_browser_channel,
        })
    }
}

pub(crate) async fn probe(endpoint: &Endpoint) -> anyhow::Result<Option<StatusInfo>> {
    for attempt in 0..5 {
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            transport::send_request(endpoint, &Request::Status),
        )
        .await
        .with_context(|| format!("daemon at {endpoint} did not answer status"))?;
        match response {
            Ok(Response::Ok(Payload::Status(status))) => return Ok(Some(status)),
            Ok(Response::Ok(_)) => anyhow::bail!("unexpected status response from daemon at {endpoint}"),
            Ok(Response::Err(error)) => anyhow::bail!("daemon at {endpoint} rejected status: {error}"),
            Err(error) if endpoint_absent(&error) => return Ok(None),
            Err(error) if attempt < 4 && endpoint_closing(&error) => tokio::time::sleep(POLL_INTERVAL).await,
            Err(error) => return Err(error).with_context(|| format!("check daemon at {endpoint}")),
        }
    }
    unreachable!("the probe loop returns or errors on its last attempt")
}

/// Disconnects the active session, optionally checking its destination atomically in the daemon.
/// The daemon process remains available for another connection.
pub(crate) async fn disconnect_session(endpoint: &Endpoint, server: Option<String>) -> anyhow::Result<()> {
    let initial = probe(endpoint)
        .await?
        .with_context(|| format!("daemon is not running at {endpoint}"))?;
    anyhow::ensure!(
        matches!(
            initial.state,
            ConnState::Connecting | ConnState::Connected | ConnState::Disconnecting
        ),
        "no active session (state: {:?})",
        initial.state
    );
    let request = match server {
        Some(server) => Request::DisconnectMatching { server },
        None => Request::Disconnect,
    };
    let response = transport::send_request(endpoint, &request).await.with_context(|| {
        if matches!(request, Request::DisconnectMatching { .. }) {
            "guarded disconnect requires a current daemon; use `ironrdp-agent session disconnect` without --server or restart the daemon"
        } else {
            "send disconnect request"
        }
    })?;
    expect_empty(response, "disconnect")?;
    wait_for_session_end(endpoint, Duration::from_secs(10), "disconnect")
        .await?
        .context("disconnect still in progress; check `ironrdp-agent session list`")?;
    Ok(())
}

/// Asks the NOW agent inside the remote session to log the user off, then waits up to `timeout`
/// for the host to end the session with a logoff reason.
///
/// The NOW logoff message has no response, so the end of the session is the only confirmation,
/// and only the host's disconnect reason tells a logoff apart from an unrelated disconnect. A
/// session that ends without that reason is an error because the user's session may still be
/// running on the host.
pub(crate) async fn logoff_session(endpoint: &Endpoint, timeout: Duration) -> anyhow::Result<()> {
    let initial = probe(endpoint)
        .await?
        .with_context(|| format!("daemon is not running at {endpoint}"))?;
    anyhow::ensure!(
        initial.state == ConnState::Connected,
        "logoff requires a connected session (state: {:?})",
        initial.state
    );
    let response = transport::send_request(endpoint, &Request::Logoff)
        .await
        .context("logoff requires a current daemon; restart the daemon")?;
    expect_empty(response, "logoff")?;

    let status = wait_for_session_end(endpoint, timeout, "logoff")
        .await?
        .with_context(|| {
            format!(
                "logoff requested but the session is still connected after {}s; an application may be blocking sign-out on the remote desktop",
                timeout.as_secs()
            )
        })?;
    let reason = status.message.as_deref().unwrap_or("no reason reported");
    anyhow::ensure!(
        status.state != ConnState::Failed,
        "the session failed after the logoff request, so the host may not have logged off: {reason}"
    );
    anyhow::ensure!(
        reports_logoff(reason),
        "the session ended, but the host did not report a logoff, so the user's session may still be running: {reason}"
    );
    Ok(())
}

/// Returns whether a session-end reason carries one of the logoff codes of the [2.2.5.1.1] Set
/// Error Info PDU Data.
///
/// The daemon reports a graceful termination as the formatted disconnect reason, which embeds the
/// error description from `ironrdp-pdu`.
///
/// [2.2.5.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/a21a1bd9-2303-49c1-90ec-3932435c248c
fn reports_logoff(reason: &str) -> bool {
    [
        ProtocolIndependentCode::LogoffByUser,
        ProtocolIndependentCode::RpcInitiatedLogoff,
    ]
    .iter()
    .any(|code| reason.contains(code.description()))
}

/// Fails unless `response` acknowledges a `request` that returns no payload.
fn expect_empty(response: Response, request: &str) -> anyhow::Result<()> {
    match response {
        Response::Ok(Payload::Empty) => Ok(()),
        Response::Ok(_) => anyhow::bail!("unexpected {request} response"),
        Response::Err(error) => anyhow::bail!("{error}"),
    }
}

/// Polls the daemon until its session reaches a terminal state, or returns `None` once `timeout`
/// elapses first.
async fn wait_for_session_end(
    endpoint: &Endpoint,
    timeout: Duration,
    waiting_for: &str,
) -> anyhow::Result<Option<StatusInfo>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let status = probe(endpoint)
            .await?
            .with_context(|| format!("session endpoint stopped while waiting for {waiting_for}"))?;
        if matches!(
            status.state,
            ConnState::NoSession | ConnState::Disconnected | ConnState::Failed
        ) {
            return Ok(Some(status));
        }
        if deadline <= tokio::time::Instant::now() {
            return Ok(None);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn endpoint_absent(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|error| {
        error.kind() == io::ErrorKind::NotFound || cfg!(unix) && error.kind() == io::ErrorKind::ConnectionRefused
    })
}

fn endpoint_closing(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|error| {
        // A connection the daemon drops while closing its listener fails the peer owner check with
        // `NotConnected` on macOS, where reading the peer process ID needs a live peer.
        matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::NotConnected
        ) || cfg!(windows) && matches!(error.raw_os_error(), Some(232 | 233))
    })
}

pub(crate) async fn status(endpoint: &Endpoint) -> anyhow::Result<()> {
    let status = probe(endpoint)
        .await?
        .with_context(|| format!("daemon is not running at {endpoint}"))?;
    println!("daemon running at {endpoint}");
    print_status(&status);
    Ok(())
}

pub(crate) async fn list(endpoint: &Endpoint) -> anyhow::Result<()> {
    if let Some(status) = probe(endpoint).await? {
        println!("daemon running at {endpoint}");
        print_status(&status);
        if matches!(
            status.state,
            ConnState::Connecting | ConnState::Connected | ConnState::Disconnecting
        ) {
            println!("disconnect session: ironrdp-agent session disconnect");
        }
    } else {
        println!("no daemon running at {endpoint}");
    }
    Ok(())
}

fn print_status(status: &StatusInfo) {
    println!("state: {:?}", status.state);
    if let Some(destination) = &status.destination {
        println!("destination: {destination}");
    }
    if let (Some(width), Some(height)) = (status.width, status.height) {
        println!("resolution: {width}x{height}");
    }
}

pub(crate) async fn stop(endpoint: &Endpoint) -> anyhow::Result<()> {
    probe(endpoint)
        .await?
        .with_context(|| format!("daemon is not running at {endpoint}"))?;
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        transport::send_request(endpoint, &Request::DaemonStop),
    )
    .await
    .context("daemon did not acknowledge shutdown")?
    .context("request daemon shutdown; an older daemon may need to be stopped with Ctrl+C")?;
    match response {
        Response::Ok(Payload::Empty) => {}
        Response::Ok(_) => anyhow::bail!("unexpected daemon stop response"),
        Response::Err(error) => anyhow::bail!("daemon stop failed: {error}"),
    }
    let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if probe(endpoint).await?.is_none() {
            tokio::time::sleep(POLL_INTERVAL).await;
            if probe(endpoint).await?.is_none() {
                println!("daemon stopped at {endpoint}");
                return Ok(());
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    anyhow::bail!(
        "daemon at {endpoint} did not stop within {} seconds",
        STOP_TIMEOUT.as_secs()
    )
}

/// Ensures that an IPC listener exists. Returns true only when this call launched one.
pub(crate) async fn ensure_started(endpoint: &Endpoint, settings: Settings) -> anyhow::Result<bool> {
    if probe(endpoint).await?.is_some() {
        anyhow::ensure!(
            settings.is_default(),
            "daemon already running at {endpoint}; stop it before changing startup-only options"
        );
        return Ok(false);
    }

    let config = serde_json::to_vec(&StartupConfig::from(&settings)).context("encode daemon startup settings")?;
    anyhow::ensure!(
        u64::try_from(config.len())? <= MAX_STARTUP_BYTES,
        "daemon startup settings exceed {MAX_STARTUP_BYTES} bytes"
    );
    let log_path = log_path()?;
    let _ = open_log(&log_path)?;
    let boot_name = format!(
        "irboot-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .context("system clock precedes the Unix epoch")?
            .as_nanos()
    );
    #[cfg(windows)]
    let bootstrap = transport::default_endpoint_named(&boot_name);
    #[cfg(unix)]
    let bootstrap = Endpoint(
        log_path
            .parent()
            .context("daemon log has no directory")?
            .join(boot_name),
    );
    let mut listener = Listener::bind(&bootstrap).with_context(|| format!("bind bootstrap endpoint {bootstrap}"))?;
    let mut child = spawn_detached(endpoint, &bootstrap)?;
    let send_result = bootstrap_child(&mut listener, &config).await;
    drop(listener);
    if let Err(error) = send_result {
        let _ = child.kill();
        child.wait();
        return Err(error);
    }

    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if probe(endpoint).await?.is_some() {
            tokio::time::sleep(POLL_INTERVAL).await;
            if let Some(exit) = child.try_wait().context("check daemon startup")? {
                anyhow::bail!("daemon exited during startup ({exit}); see {}", log_path.display());
            }
            return Ok(true);
        }
        if let Some(exit) = child.try_wait().context("check daemon startup")? {
            anyhow::bail!("daemon exited during startup ({exit}); see {}", log_path.display());
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    let _ = child.kill();
    child.wait();
    anyhow::bail!(
        "daemon did not become ready within {} seconds; see {}",
        START_TIMEOUT.as_secs(),
        log_path.display()
    )
}

async fn bootstrap_child(listener: &mut Listener, config: &[u8]) -> anyhow::Result<()> {
    tokio::time::timeout(START_TIMEOUT, async {
        let mut stream = listener.accept().await.context("accept daemon bootstrap connection")?;
        stream.write_u32_le(u32::try_from(config.len())?).await?;
        stream.write_all(config).await.context("send daemon startup settings")?;
        stream.flush().await.context("flush daemon startup settings")?;
        anyhow::ensure!(
            stream.read_u8().await.context(
                "daemon did not acknowledge endpoint ownership; a competing daemon may have started; inspect `daemon status` and retry"
            )? == 1,
            "invalid daemon startup acknowledgement"
        );
        Ok(())
    })
    .await
    .context("daemon startup handshake timed out")?
}

#[cfg(unix)]
struct BackgroundChild(Child);

#[cfg(unix)]
fn spawn_detached(endpoint: &Endpoint, bootstrap: &Endpoint) -> anyhow::Result<BackgroundChild> {
    use std::os::unix::process::CommandExt as _;

    let mut command = Command::new(std::env::current_exe().context("find ironrdp-agent executable")?);
    command
        .arg("--endpoint")
        .arg(endpoint.to_string())
        .arg("daemon-child")
        .arg("--bootstrap")
        .arg(bootstrap.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let detach = || {
        // SAFETY: This async-signal-safe call runs in the child after fork, before exec.
        if unsafe { libc::setsid() } == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    // SAFETY: `detach` performs only the async-signal-safe setsid syscall before exec.
    unsafe {
        command.pre_exec(detach);
    }
    for name in ["RDP_PASSWORD", "RDG_PASSWORD", "RDP_USERNAME", "RDG_USERNAME"] {
        command.env_remove(name);
    }
    Ok(BackgroundChild(command.spawn().context("start background daemon")?))
}

#[cfg(unix)]
impl BackgroundChild {
    fn try_wait(&mut self) -> io::Result<Option<String>> {
        self.0.try_wait().map(|status| status.map(|status| status.to_string()))
    }

    fn kill(&mut self) -> io::Result<()> {
        self.0.kill()
    }

    fn wait(&mut self) {
        let _ = self.0.wait();
    }
}

#[cfg(windows)]
mod windows_process {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::OsStrExt as _;

    use anyhow::Context as _;
    use ironrdp_rpc::transport::Endpoint;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, GetExitCodeProcess, PROCESS_INFORMATION,
        STARTUPINFOW, TerminateProcess, WaitForSingleObject,
    };
    use windows::core::{PCWSTR, PWSTR};

    pub(super) struct BackgroundChild(HANDLE);

    impl Drop for BackgroundChild {
        fn drop(&mut self) {
            // SAFETY: CreateProcessW returned this owned handle.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    impl BackgroundChild {
        pub(super) fn try_wait(&mut self) -> anyhow::Result<Option<String>> {
            // SAFETY: self.0 is a valid process handle until this guard is dropped.
            match unsafe { WaitForSingleObject(self.0, 0) } {
                WAIT_TIMEOUT => Ok(None),
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    // SAFETY: The process handle and output pointer are valid.
                    unsafe { GetExitCodeProcess(self.0, &mut code) }?;
                    Ok(Some(format!("exit code {code}")))
                }
                _ => anyhow::bail!("wait for background daemon failed: {}", std::io::Error::last_os_error()),
            }
        }

        pub(super) fn kill(&mut self) -> anyhow::Result<()> {
            // SAFETY: self.0 is a valid handle for the child this call started.
            unsafe { TerminateProcess(self.0, 1) }.context("terminate unresponsive daemon")
        }

        pub(super) fn wait(&mut self) {
            // SAFETY: self.0 is a valid process handle until this guard is dropped.
            let _ = unsafe { WaitForSingleObject(self.0, 5000) };
        }
    }

    // Backslashes preceding a quote must be doubled in the Windows command line.
    fn quote(argument: &OsStr) -> String {
        let text = argument.to_string_lossy();
        let mut result = String::from("\"");
        let mut backslashes = 0;
        for character in text.chars() {
            match character {
                '\\' => backslashes += 1,
                '"' => {
                    result.extend(core::iter::repeat_n('\\', backslashes * 2 + 1));
                    result.push('"');
                    backslashes = 0;
                }
                _ => {
                    result.extend(core::iter::repeat_n('\\', backslashes));
                    result.push(character);
                    backslashes = 0;
                }
            }
        }
        result.extend(core::iter::repeat_n('\\', backslashes * 2));
        result.push('"');
        result
    }

    pub(super) fn spawn_detached(endpoint: &Endpoint, bootstrap: &Endpoint) -> anyhow::Result<BackgroundChild> {
        let exe = std::env::current_exe().context("find ironrdp-agent executable")?;
        let exe_wide: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
        let line = format!(
            "{} --endpoint {} daemon-child --bootstrap {}",
            quote(exe.as_os_str()),
            quote(OsStr::new(&endpoint.to_string())),
            quote(OsStr::new(&bootstrap.to_string())),
        );
        let mut line_wide: Vec<u16> = OsStr::new(&line).encode_wide().chain([0]).collect();

        let mut environment = Vec::new();
        let mut vars: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(key, _)| {
                !["RDP_PASSWORD", "RDG_PASSWORD", "RDP_USERNAME", "RDG_USERNAME"]
                    .iter()
                    .any(|sensitive| key.to_string_lossy().eq_ignore_ascii_case(sensitive))
            })
            .collect();
        vars.sort_by_key(|(key, _)| key.to_string_lossy().to_ascii_lowercase());
        for (key, value) in vars {
            environment.extend(key.encode_wide());
            environment.push(u16::from(b'='));
            environment.extend(value.encode_wide());
            environment.push(0);
        }
        environment.push(0);
        if environment.len() == 1 {
            environment.push(0);
        }

        let startup = STARTUPINFOW {
            cb: u32::try_from(size_of::<STARTUPINFOW>()).expect("STARTUPINFOW fits in u32"),
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        // SAFETY: The UTF-16 strings, environment block, and output structs remain alive for the
        // duration of CreateProcessW. No parent handles are inherited, including captured stdio.
        unsafe {
            CreateProcessW(
                PCWSTR(exe_wide.as_ptr()),
                Some(PWSTR(line_wide.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                Some(environment.as_ptr().cast()),
                PCWSTR::null(),
                &startup,
                &mut process,
            )
        }
        .context("start background daemon")?;
        // SAFETY: CreateProcessW returned owned thread and process handles; the process handle
        // stays in BackgroundChild while the thread handle is not needed after startup.
        let _ = unsafe { CloseHandle(process.hThread) };
        Ok(BackgroundChild(process.hProcess))
    }

    #[cfg(test)]
    mod tests {
        use std::ffi::OsStr;

        use super::quote;

        #[test]
        fn quotes_windows_executable_and_pipe_arguments() {
            assert_eq!(
                quote(OsStr::new("C:\\Program Files\\agent.exe")),
                "\"C:\\Program Files\\agent.exe\""
            );
            assert_eq!(quote(OsStr::new("a\\")), "\"a\\\\\"");
            assert_eq!(quote(OsStr::new("a\"b")), "\"a\\\"b\"");
        }
    }
}

#[cfg(windows)]
use windows_process::spawn_detached;

fn log_path() -> anyhow::Result<PathBuf> {
    #[cfg(windows)]
    let directory = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .context("LOCALAPPDATA is required to store the daemon log")?
        .join("ironrdp-agent");
    #[cfg(unix)]
    let directory = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("state")))
        .context("HOME or XDG_STATE_HOME is required to store the daemon log")?
        .join("ironrdp-agent");

    fs::create_dir_all(&directory).with_context(|| format!("create {}", directory.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restrict {}", directory.display()))?;
    }
    Ok(directory.join("daemon.log"))
}

fn open_log(path: &PathBuf) -> anyhow::Result<fs::File> {
    let truncate = fs::metadata(path).is_ok_and(|metadata| metadata.len() >= MAX_LOG_BYTES);
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(truncate);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(path)
        .with_context(|| format!("open daemon log {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_connected_is_classified_as_a_closing_endpoint() {
        // oracle: mutant dropping NotConnected from endpoint_closing turns a dropped probe connection into a hard daemon stop failure
        let error = anyhow::Error::new(io::Error::from(io::ErrorKind::NotConnected))
            .context("connect to daemon at /tmp/ironrdp-agent.sock");

        assert!(endpoint_closing(&error));
        assert!(!endpoint_absent(&error));
    }

    #[test]
    fn startup_settings_round_trip_values_without_logging_secrets() {
        let mut settings = Settings::default();
        settings.overlay.insert("ClearTextPassword", "example-secret");
        settings.overlay.insert("desktopwidth", 1234i64);
        settings.smartcard = true;
        settings.rdpdr_download_dir = Some(std::env::current_dir().expect("directory"));

        let serialized = serde_json::to_vec(&StartupConfig::from(&settings)).expect("serialize");
        let config: StartupConfig = serde_json::from_slice(&serialized).expect("deserialize");
        let decoded = config.into_settings().expect("restore settings");
        assert_eq!(decoded.overlay, settings.overlay);
        assert!(decoded.smartcard);
        // oracle: mutant a StartupConfig that drops the download directory, so a restarted daemon exposes no `DL`.
        assert_eq!(decoded.rdpdr_download_dir, settings.rdpdr_download_dir);
        assert!(!decoded.is_default());
    }

    #[tokio::test]
    async fn bootstrap_requires_the_child_to_acknowledge_endpoint_ownership() {
        let config = serde_json::to_vec(&StartupConfig::from(&Settings::default())).unwrap();
        for acknowledgement in [None, Some(0), Some(1)] {
            let endpoint = transport::default_endpoint_named(&format!(
                "ir-bootstrap-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let mut listener = Listener::bind(&endpoint).unwrap();
            let parent = bootstrap_child(&mut listener, &config);
            let child = async {
                let (settings, mut stream) = Settings::read_bootstrap(endpoint.to_string()).await.unwrap();
                assert!(settings.is_default());
                if let Some(byte) = acknowledgement {
                    stream.write_u8(byte).await.unwrap();
                    stream.flush().await.unwrap();
                }
            };
            let (result, ()) = tokio::join!(parent, child);
            match acknowledgement {
                None => {
                    assert!(format!("{:#}", result.unwrap_err()).contains("did not acknowledge endpoint ownership"))
                }
                Some(0) => assert_eq!(
                    result.unwrap_err().to_string(),
                    "invalid daemon startup acknowledgement"
                ),
                Some(1) => result.unwrap(),
                _ => unreachable!(),
            }
            drop(listener);
            #[cfg(unix)]
            assert!(
                !endpoint.0.exists(),
                "bootstrap socket must be removed on every outcome"
            );
        }
    }

    fn isolated_endpoint(prefix: &str) -> Endpoint {
        let name = format!(
            "{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .subsec_nanos()
        );
        transport::default_endpoint_named(&name)
    }

    /// Serves `requests` connections as a daemon whose session is connected until `trigger`
    /// arrives, answering `trigger` with `Ok` and each status poll after it with
    /// `after_trigger(poll)`; returns whether `trigger` arrived.
    async fn serve_mock_daemon(
        mut listener: Listener,
        requests: usize,
        trigger: Request,
        after_trigger: impl Fn(usize) -> (ConnState, Option<String>),
    ) -> bool {
        let mut triggered = false;
        let mut polls_after_trigger = 0;
        for _ in 0..requests {
            let mut stream = listener.accept().await.expect("accept");
            let request: Request = transport::read_message(&mut stream).await.expect("read request");
            let response = if request == trigger {
                triggered = true;
                Response::ok()
            } else if request == Request::Status {
                let (state, message) = if triggered {
                    polls_after_trigger += 1;
                    after_trigger(polls_after_trigger)
                } else {
                    (ConnState::Connected, None)
                };
                Response::Ok(Payload::Status(StatusInfo {
                    state,
                    destination: Some("server.example:3389".to_owned()),
                    width: None,
                    height: None,
                    message,
                    credentials_loaded: false,
                    untrusted_certificate: None,
                    frame_number: None,
                    session_id: None,
                }))
            } else {
                panic!("unexpected request to mock daemon: {request:?}");
            };
            transport::write_message(&mut stream, &response)
                .await
                .expect("send response");
        }
        triggered
    }

    #[tokio::test]
    async fn disconnect_waits_for_session_without_stopping_the_listener() {
        let endpoint = isolated_endpoint("ir-disconnect");
        let listener = Listener::bind(&endpoint).expect("bind isolated test endpoint");
        let server = serve_mock_daemon(listener, 5, Request::Disconnect, |poll| {
            if poll == 1 {
                (ConnState::Disconnecting, None)
            } else {
                (ConnState::Disconnected, None)
            }
        });

        let client = async {
            disconnect_session(&endpoint, None)
                .await
                .expect("disconnect active session");
            assert_eq!(
                probe(&endpoint).await.expect("still listening").expect("status").state,
                ConnState::Disconnected
            );
        };
        let ((), disconnected) = tokio::join!(client, server);
        assert!(disconnected);
    }

    /// The status message the daemon records when the host ends the session with `code`.
    fn host_ended_session_reason(code: ProtocolIndependentCode) -> String {
        let reason = ironrdp_session::GracefulDisconnectReason::Other(
            ironrdp_pdu::rdp::server_error_info::ErrorInfo::ProtocolIndependentCode(code).description(),
        );
        format!("{reason:?}")
    }

    async fn assert_logoff_succeeds_when_the_host_ends_the_session_with(code: ProtocolIndependentCode) {
        let endpoint = isolated_endpoint(&format!("ir-logoff-{code:?}"));
        let listener = Listener::bind(&endpoint).expect("bind isolated test endpoint");
        let server = serve_mock_daemon(listener, 4, Request::Logoff, |poll| {
            if poll == 1 {
                (ConnState::Connected, None)
            } else {
                (ConnState::Disconnected, Some(host_ended_session_reason(code)))
            }
        });

        let client = async {
            logoff_session(&endpoint, Duration::from_secs(10))
                .await
                .unwrap_or_else(|error| panic!("{code:?} must count as a logoff: {error}"));
        };
        let ((), logoff_requested) = tokio::join!(client, server);
        assert!(logoff_requested);
    }

    // oracle: spec MS-RDPBCGR §2.2.5.1.1 (ERRINFO_LOGOFF_BY_USER: the user logged off the session)
    #[tokio::test]
    async fn logoff_succeeds_when_the_host_ends_the_session_with_logoff_by_user() {
        assert_logoff_succeeds_when_the_host_ends_the_session_with(ProtocolIndependentCode::LogoffByUser).await;
    }

    // oracle: spec MS-RDPBCGR §2.2.5.1.1 (ERRINFO_RPC_INITIATED_LOGOFF: a forced logoff by an administrative tool)
    #[tokio::test]
    async fn logoff_succeeds_when_the_host_ends_the_session_with_rpc_initiated_logoff() {
        assert_logoff_succeeds_when_the_host_ends_the_session_with(ProtocolIndependentCode::RpcInitiatedLogoff).await;
    }

    // oracle: spec MS-RDPBCGR §2.2.5.1.1 (ERRINFO_IDLE_TIMEOUT ends the session without a logoff)
    #[tokio::test]
    async fn logoff_fails_when_the_host_ends_the_session_without_a_logoff_reason() {
        let endpoint = isolated_endpoint("ir-logoff-other");
        let listener = Listener::bind(&endpoint).expect("bind isolated test endpoint");
        let server = serve_mock_daemon(listener, 3, Request::Logoff, |_| {
            (
                ConnState::Disconnected,
                Some(host_ended_session_reason(ProtocolIndependentCode::IdleTimeout)),
            )
        });

        let client = async {
            logoff_session(&endpoint, Duration::from_secs(10))
                .await
                .expect_err("a session that ends without a logoff reason must not count as logged off")
        };
        let (error, logoff_requested) = tokio::join!(client, server);
        assert!(logoff_requested);
        assert!(error.to_string().contains("did not report a logoff"), "{error}");
    }

    // oracle: mutant a logoff_session that accepts a failed session as logged off
    #[tokio::test]
    async fn logoff_fails_when_the_session_fails() {
        let endpoint = isolated_endpoint("ir-logoff-failed");
        let listener = Listener::bind(&endpoint).expect("bind isolated test endpoint");
        let server = serve_mock_daemon(listener, 3, Request::Logoff, |_| {
            (
                ConnState::Failed,
                Some(host_ended_session_reason(ProtocolIndependentCode::LogoffByUser)),
            )
        });

        let client = async {
            logoff_session(&endpoint, Duration::from_secs(10))
                .await
                .expect_err("a failed session must not count as logged off")
        };
        let (error, logoff_requested) = tokio::join!(client, server);
        assert!(logoff_requested);
        assert!(error.to_string().contains("session failed"), "{error}");
    }

    // oracle: mutant a logoff_session that reports success, or waits past its deadline, while the session stays connected
    #[tokio::test]
    async fn logoff_times_out_while_the_session_stays_connected() {
        let endpoint = isolated_endpoint("ir-logoff-timeout");
        let listener = Listener::bind(&endpoint).expect("bind isolated test endpoint");
        let server = serve_mock_daemon(listener, usize::MAX, Request::Logoff, |_| (ConnState::Connected, None));

        let client = async {
            logoff_session(&endpoint, Duration::from_millis(1))
                .await
                .expect_err("a session that stays connected must time out")
        };
        let error = tokio::select! {
            error = client => error,
            _ = server => unreachable!("the mock daemon outlives the client"),
        };
        let message = error.to_string();
        assert!(message.contains("still connected"), "{message}");
        assert!(message.contains("blocking sign-out"), "{message}");
    }
}
