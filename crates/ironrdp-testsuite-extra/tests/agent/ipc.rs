use core::time::Duration;
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::LazyLock;
use std::time::Instant;

use rstest::rstest;

static AGENT: LazyLock<PathBuf> = LazyLock::new(|| {
    if let Some(path) = std::env::var_os("IRONRDP_AGENT_EXE") {
        let path = PathBuf::from(path);
        assert!(
            path.is_absolute() && path.is_file(),
            "invalid IRONRDP_AGENT_EXE: {path:?}"
        );
        return path;
    }

    assert!(std::env::var_os("CI").is_none(), "CI must set IRONRDP_AGENT_EXE");
    escargot::CargoBuild::new()
        .manifest_path(concat!(env!("CARGO_MANIFEST_DIR"), "/../ironrdp-agent/Cargo.toml"))
        .bin("ironrdp-agent")
        .arg("--locked")
        .run()
        .expect("build ironrdp-agent")
        .path()
        .to_owned()
});

struct Agent {
    endpoint: String,
    state: PathBuf,
}

impl Agent {
    fn new() -> Self {
        let id = uuid::Uuid::new_v4().simple();
        #[cfg(windows)]
        let (state, endpoint) = (
            std::env::temp_dir().join(format!("ir-{id}")),
            format!(r"\\.\pipe\ironrdp-agent-{id}"),
        );
        // Keep the daemon's bootstrap and NOW socket paths short even on systems with a long TMPDIR.
        #[cfg(unix)]
        let (state, endpoint) = {
            use std::os::unix::fs::DirBuilderExt as _;

            let state = PathBuf::from(format!("/tmp/{id}"));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&state)
                .expect("create test directory");
            let endpoint = state.join("ipc").display().to_string();
            (state, endpoint)
        };
        #[cfg(windows)]
        fs::create_dir(&state).expect("create test directory");

        Self { endpoint, state }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&*AGENT);
        command
            .env_clear()
            .env("XDG_CONFIG_HOME", &self.state)
            .env("XDG_RUNTIME_DIR", &self.state)
            .env("XDG_STATE_HOME", &self.state)
            .env("APPDATA", &self.state)
            .env("LOCALAPPDATA", &self.state)
            .env("TOKIO_WORKER_THREADS", "2")
            .args(["--endpoint", &self.endpoint])
            .args(args)
            .stdin(Stdio::null());
        #[cfg(windows)]
        command.env("SystemRoot", std::env::var_os("SystemRoot").expect("SystemRoot"));
        command
    }

    fn start(&self, args: &[&str]) -> Process {
        let log = fs::File::create(self.state.join("foreground.log")).expect("capture daemon log");
        let daemon = Process(
            self.command(args)
                .stdout(log.try_clone().expect("clone daemon log"))
                .stderr(log)
                .spawn()
                .expect("spawn daemon"),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let output = self.run(&["status"]);
            if output.status.success() {
                return daemon;
            }
            assert!(Instant::now() < deadline, "daemon did not become ready: {output:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        self.output(self.spawn(args))
    }

    fn spawn(&self, args: &[&str]) -> Process {
        // File-backed output keeps the wait bounded even if a child fills a pipe or passes it to a daemon.
        let stdout = self.state.join("stdout");
        let stderr = self.state.join("stderr");
        Process(
            self.command(args)
                .stdout(fs::File::create(&stdout).expect("capture stdout"))
                .stderr(fs::File::create(&stderr).expect("capture stderr"))
                .spawn()
                .expect("run ironrdp-agent"),
        )
    }

    fn output(&self, mut child: Process) -> Output {
        Output {
            status: child.wait(Duration::from_secs(30)),
            stdout: fs::read(self.state.join("stdout")).expect("read stdout"),
            stderr: fs::read(self.state.join("stderr")).expect("read stderr"),
        }
    }
}

impl Drop for Agent {
    #[expect(
        clippy::print_stderr,
        reason = "include child diagnostics in the failing test's captured output"
    )]
    fn drop(&mut self) {
        if std::thread::panicking() {
            for name in ["stdout", "stderr", "foreground.log", "ironrdp-agent/daemon.log"] {
                if let Ok(text) = fs::read_to_string(self.state.join(name)) {
                    eprintln!("{name}: {text}");
                }
            }
        }
        let _ = fs::remove_dir_all(&self.state);
    }
}

struct Process(Child);

impl Process {
    fn wait(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait().expect("wait for agent") {
                return status;
            }
            assert!(Instant::now() < deadline, "agent did not exit within {timeout:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
}

/// A detached daemon outlives its launcher, so request shutdown even if an assertion failed.
fn with_background_daemon(test: impl FnOnce(&Agent) + core::panic::UnwindSafe) {
    use ironrdp_rpc::ipc::Request;
    use ironrdp_rpc::transport;

    let agent = Agent::new();
    let runtime = runtime();
    let result = std::panic::catch_unwind(|| test(&agent));
    // Stop over IPC directly so a broken CLI cannot strand the detached child or overwrite diagnostics.
    let endpoint = transport::endpoint_from_string(agent.endpoint.clone());
    // UNTESTED: A detached daemon must honor IPC shutdown because the launcher retains no process handle.
    // When changing shutdown, check that a failed assertion leaves no daemon running at the test endpoint.
    let cleanup = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            // Several scenarios deliberately leave no daemon to stop.
            let _ = transport::send_request(&endpoint, &Request::DaemonStop).await;
            loop {
                use std::io::ErrorKind;
                if let Err(error) = transport::connect(&endpoint).await
                    && matches!(error.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
    });
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
    assert!(cleanup.is_ok(), "detached daemon did not shut down at {endpoint}");
}

// oracle: mutant a daemon reporting a session before any connect request
#[test]
fn daemon_reports_no_active_session() {
    let agent = Agent::new();
    let _daemon = agent.start(&["daemon-start"]);
    let output = agent.run(&["status"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    let stdout = String::from_utf8(output.stdout).expect("stdout");
    assert!(stdout.contains("state: NoSession"), "{stdout}");
}

// oracle: mutant a command line without `wait-frame`, or a daemon that waits with no session
#[test]
fn wait_frame_reports_no_active_session() {
    let agent = Agent::new();
    let _daemon = agent.start(&["daemon-start"]);
    let started = Instant::now();
    let output = agent.run(&["wait-frame", "--after-frame", "3", "--timeout-ms", "60000"]);
    assert!(!output.status.success());
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());

    let stderr = String::from_utf8(output.stderr).expect("stderr");
    assert!(stderr.contains("no active session"), "{stderr}");
}

// oracle: mutant foreground mode detaches or ignores IPC shutdown
#[test]
fn daemon_start_foreground_stops_after_ipc_shutdown() {
    let agent = Agent::new();
    let mut daemon = agent.start(&["daemon", "start", "--foreground"]);
    let stop = agent.run(&["daemon", "stop"]);
    assert!(stop.status.success(), "{}", String::from_utf8_lossy(&stop.stderr));
    let exit = daemon.wait(Duration::from_secs(5));
    assert!(exit.success(), "{exit}");
}

// oracle: mutant daemon lifecycle commands ignore the selected endpoint or silently replace startup settings
#[test]
fn daemon_start_status_list_and_stop_use_the_selected_endpoint() {
    with_background_daemon(|agent| {
        let start = agent.run(&["daemon", "start"]);
        assert!(start.status.success(), "{}", String::from_utf8_lossy(&start.stderr));
        assert!(String::from_utf8_lossy(&start.stdout).contains("daemon started"));

        let status = agent.run(&["daemon", "status"]);
        assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
        assert!(String::from_utf8_lossy(&status.stdout).contains("state: NoSession"));

        let start_again = agent.run(&["daemon", "start"]);
        assert!(
            start_again.status.success(),
            "{}",
            String::from_utf8_lossy(&start_again.stderr)
        );
        assert!(String::from_utf8_lossy(&start_again.stdout).contains("already running"));

        let incompatible = agent.run(&["daemon", "start", "--prop", "desktopwidth:i:1234"]);
        assert!(!incompatible.status.success());
        assert!(String::from_utf8_lossy(&incompatible.stderr).contains("startup-only options"));

        let list = agent.run(&["daemon", "list"]);
        assert!(list.status.success(), "{}", String::from_utf8_lossy(&list.stderr));
        assert!(String::from_utf8_lossy(&list.stdout).contains("daemon running"));

        let stop = agent.run(&["daemon", "stop"]);
        assert!(stop.status.success(), "{}", String::from_utf8_lossy(&stop.stderr));
        assert!(String::from_utf8_lossy(&stop.stdout).contains("daemon stopped"));

        let absent = agent.run(&["daemon", "list"]);
        assert!(absent.status.success(), "{}", String::from_utf8_lossy(&absent.stderr));
        assert!(String::from_utf8_lossy(&absent.stdout).contains("no daemon running"));
    });
}

// oracle: mutant a background daemon ignores the supplied password
#[test]
fn background_daemon_receives_overlay() {
    with_background_daemon(|agent| {
        let start = agent.run(&["daemon", "start", "--prop", "ClearTextPassword:s:example-secret"]);
        assert!(start.status.success(), "{}", String::from_utf8_lossy(&start.stderr));

        let status = agent.run(&["status"]);
        assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
        assert!(String::from_utf8_lossy(&status.stdout).contains("credentials loaded: true"));
    });
}

// oracle: mutant a background child acknowledges startup after losing the bind race
#[tokio::test]
async fn background_child_does_not_acknowledge_a_competing_daemon() {
    use ironrdp_rpc::transport::{self, Listener};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let agent = Agent::new();
    let _daemon = agent.start(&["daemon-start", "--skip-certificate-check"]);
    let bootstrap = transport::endpoint_from_string(format!("{}-bootstrap", agent.endpoint));
    let mut listener = Listener::bind(&bootstrap).expect("bind private bootstrap");
    let mut child = agent.spawn(&["daemon-child", "--bootstrap", &bootstrap.to_string()]);

    tokio::time::timeout(Duration::from_secs(10), async {
        let mut stream = listener.accept().await.expect("accept child");
        let config = br#"{"overlay":[],"skip_certificate_check":false,"rdpdr_drives":[],"smartcard":false}"#;
        stream.write_u32_le(u32::try_from(config.len()).unwrap()).await.unwrap();
        stream.write_all(config).await.unwrap();
        stream.flush().await.unwrap();
        let acknowledgement = stream.read_u8().await;
        assert_eq!(acknowledgement.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    })
    .await
    .expect("child must fail instead of adopting the competing daemon");
    let exit = child.wait(Duration::from_secs(5));
    assert!(!exit.success(), "losing startup must fail");

    let status = agent.run(&["status"]);
    assert!(status.status.success(), "the competing daemon must remain running");
    assert!(String::from_utf8_lossy(&status.stdout).contains("state: NoSession"));
}

// oracle: mutant an explicit endpoint starts a daemon without opt-in
#[test]
fn connect_with_explicit_endpoint_does_not_start_daemon() {
    with_background_daemon(|agent| {
        let output = agent.run(&["connect", "--no-prompt"]);
        assert!(!output.status.success());
        let list = agent.run(&["daemon", "list"]);
        assert!(String::from_utf8_lossy(&list.stdout).contains("no daemon running"));
    });
}

// oracle: mutant an opted-in connect skips daemon startup when credentials are absent
#[test]
fn connect_can_start_a_selected_daemon_without_a_valid_rdp_configuration() {
    with_background_daemon(|agent| {
        let connect = agent.run(&["connect", "--auto-start", "--no-prompt"]);
        assert!(!connect.status.success());
        assert!(
            String::from_utf8_lossy(&connect.stderr).contains("missing required fields"),
            "{}",
            String::from_utf8_lossy(&connect.stderr)
        );

        let status = agent.run(&["daemon", "status"]);
        assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
        assert!(String::from_utf8_lossy(&status.stdout).contains("state: NoSession"));
    });
}

// oracle: mutant disconnect stops the daemon or reports success with no session
#[test]
fn session_list_and_disconnect_distinguish_session_from_daemon() {
    with_background_daemon(|agent| {
        let absent = agent.run(&["session", "list"]);
        assert!(absent.status.success(), "{}", String::from_utf8_lossy(&absent.stderr));
        assert!(String::from_utf8_lossy(&absent.stdout).contains("no active sessions"));

        let start = agent.run(&["daemon", "start"]);
        assert!(start.status.success(), "{}", String::from_utf8_lossy(&start.stderr));
        let empty = agent.run(&["session", "list"]);
        assert!(empty.status.success(), "{}", String::from_utf8_lossy(&empty.stderr));
        assert!(String::from_utf8_lossy(&empty.stdout).contains("no active sessions"));

        let disconnect = agent.run(&["session", "disconnect"]);
        assert!(!disconnect.status.success());
        assert!(String::from_utf8_lossy(&disconnect.stderr).contains("no active session"));

        let guarded = agent.run(&["disconnect", "--server", "IT-HELP-RDM"]);
        assert!(!guarded.status.success());
        assert!(String::from_utf8_lossy(&guarded.stderr).contains("no active session"));

        let still_running = agent.run(&["daemon", "status"]);
        assert!(
            still_running.status.success(),
            "{}",
            String::from_utf8_lossy(&still_running.stderr)
        );
        assert!(String::from_utf8_lossy(&still_running.stdout).contains("state: NoSession"));
    });
}

/// Runs the agent against a stand-in daemon that checks the command's one request and answers it.
fn answer_one_request(args: &[&str], expected: ironrdp_rpc::ipc::Request, reply: ironrdp_rpc::ipc::Response) -> Output {
    use ironrdp_rpc::ipc::Request;
    use ironrdp_rpc::transport::{self, Listener};

    let agent = Agent::new();
    runtime().block_on(async {
        let mut listener =
            Listener::bind(&transport::endpoint_from_string(agent.endpoint.clone())).expect("bind mock daemon");
        let command = agent.spawn(args);
        let _stream = tokio::time::timeout(Duration::from_secs(30), async {
            let mut stream = listener.accept().await.expect("accept request");
            let request: Request = transport::read_message(&mut stream).await.expect("read request");
            assert_eq!(request, expected);
            transport::write_message(&mut stream, &reply).await.expect("send reply");
            stream
        })
        .await
        .expect("command timeout");
        agent.output(command)
    })
}

fn run_session_info(info: ironrdp_rpc::ipc::SessionInfo, args: &[&str]) -> Output {
    use ironrdp_rpc::ipc::{Payload, Request, Response};

    answer_one_request(args, Request::SessionInfo, Response::Ok(Payload::SessionInfo(info)))
}

fn run_session_info_without_active_session(args: &[&str]) -> Output {
    let agent = Agent::new();
    let _daemon = agent.start(&["daemon-start"]);
    agent.run(args)
}

/// Builds a connected session's status reply at `frame_number`, reporting nothing else.
fn status_at_frame(frame_number: u64) -> ironrdp_rpc::ipc::Response {
    use ironrdp_rpc::ipc::{ConnState, Payload, Response, StatusInfo};

    Response::Ok(Payload::Status(StatusInfo {
        state: ConnState::Connected,
        destination: None,
        width: None,
        height: None,
        message: None,
        credentials_loaded: false,
        untrusted_certificate: None,
        frame_number: Some(frame_number),
        session_id: None,
    }))
}

// oracle: mutant a status printer that drops the frame number or prints it under another label
#[test]
fn status_prints_the_frame_number() {
    use ironrdp_rpc::ipc::Request;

    let output = answer_one_request(&["status"], Request::Status, status_at_frame(7));

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(stdout.lines().any(|line| line == "frame: 7"), "{stdout}");
}

// oracle: mutant a command line that drops, swaps or zeroes the wait's options, or a wait that doesn't print its report
#[test]
fn wait_frame_sends_its_options_and_prints_the_report() {
    use ironrdp_rpc::ipc::Request;

    let output = answer_one_request(
        &["wait-frame", "--after-frame", "3", "--timeout-ms", "60000"],
        Request::WaitFrame {
            after_frame: 3,
            timeout_ms: 60_000,
        },
        status_at_frame(13),
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(stdout.lines().any(|line| line == "frame: 13"), "{stdout}");
}

// oracle: mutant a command line without `session info`, or a daemon that reports facts for a session it does not have
#[test]
fn session_info_reports_no_active_session_in_human_format() {
    let output = run_session_info_without_active_session(&["session", "info"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr");
    assert!(stderr.contains("no active session"), "{stderr}");
}

// oracle: mutant a command line without `session info`, or a daemon that reports facts for a session it does not have
#[test]
fn session_info_reports_no_active_session_in_json_format() {
    let output = run_session_info_without_active_session(&["session", "info", "--format", "json"]);
    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("stdout");
    assert_eq!(
        stdout.trim_end(),
        r#"{"category":"unavailable","message":"no active session","type":"error"}"#
    );
}

// oracle: mutant an agent that replaces the ActiveX host's session info error with its own
#[test]
fn session_info_for_activex_prints_the_backend_error() {
    use ironrdp_rpc::ipc::{AgentErrorCategory, Request, Response};

    let output = answer_one_request(
        &["--backend", "active-x", "session", "info", "--format", "json"],
        Request::SessionInfo,
        Response::typed_error(
            AgentErrorCategory::Unavailable,
            "session info is unavailable through ActiveX",
        ),
    );

    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        r#"{"category":"unavailable","message":"session info is unavailable through ActiveX","type":"error"}"#
    );
}

/// A session whose server reported every fact, the network characteristics only in part.
fn reported_session() -> ironrdp_rpc::ipc::SessionInfo {
    ironrdp_rpc::ipc::SessionInfo {
        remote_session_id: Some(2),
        logon_complete: true,
        network: Some(ironrdp_rpc::ipc::NetworkCharacteristicsInfo {
            base_rtt_ms: Some(3),
            bandwidth_kbps: None,
            average_rtt_ms: 4,
        }),
        monitors: vec![
            ironrdp_rpc::ipc::MonitorInfo {
                left: 0,
                top: 0,
                right: 1919,
                bottom: 1079,
                primary: true,
            },
            ironrdp_rpc::ipc::MonitorInfo {
                left: -1280,
                top: 0,
                right: -1,
                bottom: 1023,
                primary: false,
            },
        ],
        logon_error: Some(ironrdp_rpc::ipc::LogonErrorInfo {
            notification_type: 0xFFFF_FFFE,
            notification_data: 3,
        }),
    }
}

// oracle: mutant a report that drops a fact, prints an absent one, or mislabels a monitor
// oracle: mutant a report that labels a logon notification as an error
#[rstest]
#[case::reported_facts(
    reported_session(),
    &[
        "remote session id: 2",
        "logon complete: true",
        "network: average rtt 4 ms, base rtt 3 ms",
        "monitor 0: 0,0 to 1919,1079 (primary)",
        "monitor 1: -1280,0 to -1,1023",
        "logon notification: type 0xfffffffe, data 0x00000003",
    ],
)]
#[case::empty_facts(
    ironrdp_rpc::ipc::SessionInfo::default(),
    &["logon complete: false"],
)]
fn session_info_prints_human_facts(#[case] info: ironrdp_rpc::ipc::SessionInfo, #[case] expected_lines: &[&str]) {
    let output = run_session_info(info, &["session", "info"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.lines().collect::<Vec<_>>(), expected_lines);
}

// oracle: mutant a JSON document that omits an absent fact instead of writing null, or renames a field
#[rstest]
#[case::reported_facts(
    reported_session(),
    serde_json::json!({
        "type": "session_info",
        "remote_session_id": 2,
        "logon_complete": true,
        "network": { "base_rtt_ms": 3, "bandwidth_kbps": null, "average_rtt_ms": 4 },
        "monitors": [
            { "left": 0, "top": 0, "right": 1919, "bottom": 1079, "primary": true },
            { "left": -1280, "top": 0, "right": -1, "bottom": 1023, "primary": false },
        ],
        "logon_error": { "notification_type": 4_294_967_294u32, "notification_data": 3 },
    }),
)]
#[case::empty_facts(
    ironrdp_rpc::ipc::SessionInfo::default(),
    serde_json::json!({
        "type": "session_info",
        "remote_session_id": null,
        "logon_complete": false,
        "network": null,
        "monitors": [],
        "logon_error": null,
    }),
)]
fn session_info_prints_json_facts(#[case] info: ironrdp_rpc::ipc::SessionInfo, #[case] expected: serde_json::Value) {
    let output = run_session_info(info, &["session", "info", "--format", "json"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).expect("session info JSON");
    assert_eq!(document, expected);
}
