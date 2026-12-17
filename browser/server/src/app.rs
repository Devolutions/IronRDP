use std::cell::RefCell;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use cef::{ImplBrowser as _, ImplBrowserHost as _, ImplFrame as _};
use clap::builder::BoolishValueParser;
use clap::{ArgAction, Parser};
#[cfg(unix)]
use nix::sys::signal::{SigSet, SigmaskHow, Signal};
use tokio::sync::watch;

use crate::audio::AudioInput;
use crate::camera::CameraInput;
use crate::clipboard::{Clipboard, ClipboardItem, Snapshot};
use crate::cursor::{CursorShape, NamedCursor};
use crate::download::{Limits, runtime::Downloads};
use crate::files::{self, Chooser};
use crate::frames::FrameStore;
use crate::location::{LocationInput, SessionViewConfig};
use crate::model::{Action, ChromeHover, Model, PasskeyChoice, PrinterChoice};
use crate::origin::{AllowedOrigin, OriginPolicy};
use crate::print::runtime::Printers;
use crate::private_clipboard::PrivateClipboard;
use crate::prompt::Request;
use crate::prompt_channel::{DownloadAction, Outcome as PromptOutcome, PromptChannel};
use crate::pump::Pump;
use crate::remote_devices::{RemoteAuthenticator, RemoteMedia};
use crate::save::Saves;
use crate::sound::AudioOutput;
use crate::upload::runtime::{Outcome, Uploads};
use crate::webauthn::{PasskeyOffer, WebAuthnInput};
use crate::{input, native, rdp};

#[cfg(windows)]
static STARTUP_INTERRUPT: AtomicBool = AtomicBool::new(false);

/// Environment variable holding the logon password; startup removes it so CEF's child processes do not inherit it.
const PASSWORD_ENV: &str = "IRONRDP_BROWSER_PASSWORD";
/// The page a tab the user opens shows until they type an address.
const BLANK_PAGE: &str = "about:blank";

/// The logon password taken from [`PASSWORD_ENV`] at startup, if it was set.
static ENV_PASSWORD: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();

/// Takes the logon password out of the environment before CEF can start child processes that would inherit it.
///
/// # Safety
///
/// No other thread may read or write the environment while this runs.
pub(crate) unsafe fn take_env_password() {
    let password = std::env::var_os(PASSWORD_ENV);
    // SAFETY: the caller guarantees no other thread uses the environment.
    unsafe { std::env::remove_var(PASSWORD_ENV) };
    let _ = ENV_PASSWORD.set(password);
}

#[derive(Parser)]
#[command(
    about = "A native CEF browser served over RDP",
    after_help = "Each option can also come from the environment variable shown with it; a command-line option takes                   precedence. Flags read 1/0, true/false, yes/no or on/off, and lists are comma-separated.                   IRONRDP_BROWSER_PASSWORD sets the logon password in place of --password-file."
)]
struct Args {
    /// Address to accept RDP connections on, such as 0.0.0.0:3399 in a container; port 0 picks a free port, which
    /// `server.addr` records.
    #[arg(
        long,
        value_name = "ADDR",
        default_value = "127.0.0.1:3399",
        env = "IRONRDP_BROWSER_BIND_ADDR"
    )]
    bind_addr: SocketAddr,
    /// Accept RDP connections on this named pipe (Windows, `\\.\pipe\<NAME>`) or Unix socket path instead of
    /// --bind-addr, for a client on the same machine. Only the user running the server can open it; TLS and NLA
    /// still apply. `server.pipe` in the artifact directory records the endpoint once the server is ready.
    #[arg(long, value_name = "NAME", env = "IRONRDP_BROWSER_LOCAL_PIPE")]
    local_pipe: Option<String>,
    /// User name clients log on with over NLA.
    #[arg(
        long,
        value_name = "NAME",
        default_value = "browser",
        env = "IRONRDP_BROWSER_USERNAME"
    )]
    username: String,
    /// File holding the password clients log on with. The password can instead come from the
    /// IRONRDP_BROWSER_PASSWORD environment variable, but not from both. Without either, each run generates a
    /// password and writes it to `server.password` in the artifact directory.
    #[arg(long, value_name = "FILE", env = "IRONRDP_BROWSER_PASSWORD_FILE")]
    password_file: Option<PathBuf>,
    /// PEM certificate chain the server presents over TLS, leaf first; requires --tls-key. Without it, each run
    /// generates a self-signed certificate for `localhost` and `127.0.0.1`. Either way the leaf certificate is written
    /// to `server.pem` in the artifact directory.
    #[arg(long, value_name = "FILE", requires = "tls_key", env = "IRONRDP_BROWSER_TLS_CERT")]
    tls_cert: Option<PathBuf>,
    /// PEM private key (PKCS#8, PKCS#1 or SEC1) of the --tls-cert leaf certificate.
    #[arg(long, value_name = "FILE", requires = "tls_cert", env = "IRONRDP_BROWSER_TLS_KEY")]
    tls_key: Option<PathBuf>,
    #[arg(long, default_value = "about:blank", env = "IRONRDP_BROWSER_URL")]
    url: String,
    #[arg(long, default_value_t = 1280, env = "IRONRDP_BROWSER_WIDTH")]
    width: u16,
    #[arg(long, default_value_t = 800, env = "IRONRDP_BROWSER_HEIGHT")]
    height: u16,
    /// Directory for this run's files (`server.addr`, `server.pem`, `server.password`, `profile.path`, logs and the
    /// browser profile), which must not hold an earlier run's. Defaults to a new directory in the temporary directory.
    /// Must be absolute on Windows.
    #[arg(long, value_name = "DIR", env = "IRONRDP_BROWSER_ARTIFACTS")]
    artifacts: Option<PathBuf>,
    /// Keep the browser profile (cookies, site storage, history, permissions, cache) in this directory across runs,
    /// creating it if needed. One server uses a profile at a time; a second one fails, and the profile's
    /// `ironrdp-browser.host.json` names the running server's artifact directory. Without it, each run uses a fresh
    /// profile that is removed on exit. Must be absolute on Windows.
    #[arg(long, value_name = "DIR", env = "IRONRDP_BROWSER_PROFILE_DIR")]
    profile_dir: Option<PathBuf>,
    /// Directory in which each run creates a new `run-<unix seconds>-<random>` artifact directory, such as a
    /// container volume that outlives restarts. Must be absolute on Windows.
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with = "artifacts",
        env = "IRONRDP_BROWSER_ARTIFACTS_ROOT"
    )]
    artifacts_root: Option<PathBuf>,
    /// TrueType font for the browser chrome; defaults to the system's UI font. Must be absolute on Windows.
    #[arg(long, value_name = "FILE", env = "IRONRDP_BROWSER_FONT")]
    font: Option<PathBuf>,
    #[arg(long, env = "IRONRDP_BROWSER_EXIT_AFTER_SECONDS")]
    exit_after_seconds: Option<u64>,
    /// Stop the server when a logged-on client disconnects, so each container serves one session. The client
    /// cannot auto-reconnect afterwards.
    #[arg(long, env = "IRONRDP_BROWSER_EXIT_ON_DISCONNECT", value_parser = BoolishValueParser::new())]
    exit_on_disconnect: bool,
    /// Stop the server once no client has been logged on for this many seconds, counted from startup and from each
    /// disconnect.
    #[arg(long, value_name = "SECONDS", env = "IRONRDP_BROWSER_IDLE_TIMEOUT_SECONDS")]
    idle_timeout_seconds: Option<u64>,
    /// Proxy for browser traffic, in Chromium's --proxy-server form, such as http://proxy:3128,
    /// socks5://proxy:1080 or "http=proxy:3128;https=proxy:3128". Proxies that ask for credentials are not supported.
    #[arg(long, value_name = "PROXY", env = "IRONRDP_BROWSER_PROXY_SERVER")]
    proxy_server: Option<String>,
    /// Hosts that bypass --proxy-server, in Chromium's --proxy-bypass-list form, such as
    /// "localhost;*.internal.example".
    #[arg(
        long,
        value_name = "HOSTS",
        requires = "proxy_server",
        env = "IRONRDP_BROWSER_PROXY_BYPASS_LIST"
    )]
    proxy_bypass_list: Option<String>,
    /// Format of the server's log lines on standard output.
    #[arg(long, value_enum, default_value_t = LogFormat::Text, env = "IRONRDP_BROWSER_LOG_FORMAT")]
    log_format: LogFormat,
    /// Save browser downloads to the client's restricted download drive. On by default; `--downloads=false` turns
    /// it off. Each download still needs a client that redirects that drive.
    #[arg(long, env = "IRONRDP_BROWSER_DOWNLOADS", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    downloads: bool,
    #[arg(long, default_value_t = 1024 * 1024 * 1024, env = "IRONRDP_BROWSER_DOWNLOAD_MAX_FILE_BYTES")]
    download_max_file_bytes: u64,
    #[arg(long, default_value_t = 4 * 1024 * 1024 * 1024, env = "IRONRDP_BROWSER_DOWNLOAD_MAX_SESSION_BYTES")]
    download_max_session_bytes: u64,
    #[arg(long, default_value_t = 2, env = "IRONRDP_BROWSER_DOWNLOAD_MAX_CONCURRENT")]
    download_max_concurrent: usize,
    /// Let pages' file choosers upload files from the drives the client redirects. On by default; `--uploads=false`
    /// turns it off, and file choosers then give pages no file.
    #[arg(long, env = "IRONRDP_BROWSER_UPLOADS", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    uploads: bool,
    #[arg(long, default_value_t = 1024 * 1024 * 1024, env = "IRONRDP_BROWSER_UPLOAD_MAX_FILE_BYTES")]
    upload_max_file_bytes: u64,
    #[arg(long, default_value_t = 4 * 1024 * 1024 * 1024, env = "IRONRDP_BROWSER_UPLOAD_MAX_SESSION_BYTES")]
    upload_max_session_bytes: u64,
    /// The most files one upload takes.
    #[arg(long, default_value_t = 100, env = "IRONRDP_BROWSER_UPLOAD_MAX_FILES")]
    upload_max_files: usize,
    /// Let Ctrl+P print pages on the printers the client redirects. On by default; `--printers=false` turns it off,
    /// and Ctrl+P then saves pages as PDF downloads.
    #[arg(long, env = "IRONRDP_BROWSER_PRINTERS", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    printers: bool,
    /// Redirect clipboard content; the private-clipboard CEF runtime is always required. On by default;
    /// `--clipboard=false` turns it off.
    #[arg(long, env = "IRONRDP_BROWSER_CLIPBOARD", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    clipboard: bool,
    /// Redirect browser audio playback to the client over RDPSND without playing on the host. On by default;
    /// `--audio=false` turns it off.
    #[arg(long, env = "IRONRDP_BROWSER_AUDIO", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    audio: bool,
    /// Let this website origin (such as https://meet.example.com) use the client's camera and microphone without
    /// prompting. Repeat for more origins, or pass `*` for every website. No website gets them by default.
    #[arg(
        long = "allow-media",
        value_name = "ORIGIN",
        env = "IRONRDP_BROWSER_ALLOW_MEDIA",
        value_delimiter = ','
    )]
    allow_media: Vec<AllowedOrigin>,
    /// Redirect the client's location over MS-RDPEL and let this website origin read it without prompting. Repeat
    /// for more origins, or pass `*` for every website. The host's location is never exposed.
    #[arg(
        long = "allow-location",
        value_name = "ORIGIN",
        env = "IRONRDP_BROWSER_ALLOW_LOCATION",
        value_delimiter = ','
    )]
    allow_location: Vec<AllowedOrigin>,
    /// Redirect Web Authentication ceremonies to the client over RDPEWA. On by default; `--webauthn=false` turns it
    /// off.
    #[arg(long, env = "IRONRDP_BROWSER_WEBAUTHN", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    webauthn: bool,
    /// Hand the questions pages ask, such as JavaScript dialogs and permission requests, to clients that draw them
    /// themselves over the NOW-BROWSER channel. On by default; `--client-prompts=false` keeps them in the remote
    /// desktop's bottom bar for every client.
    #[arg(long, env = "IRONRDP_BROWSER_CLIENT_PROMPTS", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    client_prompts: bool,
    /// Let clients that draw the tab strip and toolbar themselves, such as Devolutions Browser, do so over the
    /// NOW-BROWSER channel, leaving the remote desktop to the page. On by default; `--client-chrome=false` keeps the
    /// chrome in the remote desktop for every client.
    #[arg(long, env = "IRONRDP_BROWSER_CLIENT_CHROME", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    client_chrome: bool,
    /// Feed a synthetic camera, microphone and authenticator in place of the client's devices.
    #[cfg(feature = "device-simulator")]
    #[arg(long, env = "IRONRDP_BROWSER_SIMULATE_DEVICES", value_parser = BoolishValueParser::new())]
    simulate_devices: bool,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum LogFormat {
    /// Human-readable lines.
    Text,
    /// One JSON object per line, for log collectors.
    Json,
}

pub(crate) fn run(main_args: &cef::MainArgs, sandbox_info: *mut u8) -> anyhow::Result<()> {
    #[cfg(windows)]
    install_startup_interrupt_handler()?;
    // UNTESTED: Native initializers must not leave SIGINT unblocked on another thread before this mask.
    // Such a thread can receive an interrupt before cleanup is ready; check startup threads when changing linked frameworks.
    #[cfg(unix)]
    let (interrupt, previous_mask) = {
        let interrupt = SigSet::from(Signal::SIGINT);
        let previous_mask = interrupt
            .thread_swap_mask(SigmaskHow::SIG_BLOCK)
            .context("failed to defer startup interrupt")?;
        (interrupt, previous_mask)
    };
    let args = Args::parse();
    anyhow::ensure!(
        args.password_file.is_none() || ENV_PASSWORD.get().is_none_or(Option::is_none),
        "pass the password with --password-file or {PASSWORD_ENV}, not both"
    );
    anyhow::ensure!(native::allowed_url(&args.url), "unsupported initial URL");
    let download_limits = Limits {
        file_bytes: args.download_max_file_bytes,
        session_bytes: args.download_max_session_bytes,
        concurrent: args.download_max_concurrent,
    }
    .validate()?;
    let upload_limits = crate::upload::Limits {
        file_bytes: args.upload_max_file_bytes,
        session_bytes: args.upload_max_session_bytes,
        files: args.upload_max_files,
    }
    .validate()?;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    match args.log_format {
        LogFormat::Text => tracing_subscriber::fmt().with_env_filter(filter).try_init(),
        LogFormat::Json => tracing_subscriber::fmt().json().with_env_filter(filter).try_init(),
    }
    .map_err(|error| anyhow::anyhow!("failed to initialize logging: {error}"))?;
    let proxy = match &args.proxy_server {
        Some(server) => {
            anyhow::ensure!(!server.trim().is_empty(), "--proxy-server must not be empty");
            Some(native::Proxy {
                server: server.clone(),
                bypass_list: args.proxy_bypass_list.clone(),
            })
        }
        None => None,
    };
    let mut model = Model::new(u32::from(args.width), u32::from(args.height))?;
    // The CEF bootstrap changes the working directory before this runs, so a relative path would not mean what the
    // caller meant.
    #[cfg(windows)]
    for (flag, path) in [
        ("--artifacts", &args.artifacts),
        ("--artifacts-root", &args.artifacts_root),
        ("--font", &args.font),
        ("--password-file", &args.password_file),
        ("--tls-cert", &args.tls_cert),
        ("--tls-key", &args.tls_key),
    ] {
        if let Some(path) = path {
            anyhow::ensure!(
                path.is_absolute(),
                "{flag} must be an absolute path on Windows, where the CEF bootstrap changes the working directory: {}",
                path.display()
            );
        }
    }
    let identity = match (&args.tls_cert, &args.tls_key) {
        (Some(cert), Some(key)) => rdp::TlsIdentity::load(cert, key)?,
        _ => rdp::TlsIdentity::generate()?,
    };
    if let Some(font) = &args.font {
        model
            .set_font(std::fs::read(font).with_context(|| format!("failed to read chrome font {}", font.display()))?)?;
    }
    let artifacts = match (&args.artifacts, &args.artifacts_root) {
        (Some(path), _) => {
            std::fs::create_dir_all(path)
                .with_context(|| format!("failed to create artifact directory {}", path.display()))?;
            path.clone()
        }
        (None, Some(root)) => {
            std::fs::create_dir_all(root)
                .with_context(|| format!("failed to create artifact root {}", root.display()))?;
            let started = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .context("system clock is before the Unix epoch")?
                .as_secs();
            tempfile::Builder::new()
                .prefix(&format!("run-{started}-"))
                .tempdir_in(root)
                .with_context(|| format!("failed to create an artifact directory in {}", root.display()))?
                .keep()
        }
        (None, None) => tempfile::Builder::new()
            .prefix("ironrdp-browser-")
            .tempdir()
            .context("failed to create an artifact directory")?
            .keep(),
    };
    let artifacts = artifacts.canonicalize()?;
    #[cfg(windows)]
    let artifacts = {
        // UNTESTED: Converted UNC paths must name the same directory without a verbatim prefix.
        // Check a network share when changing Windows path handling.
        let canonical = artifacts.to_str().context("CEF artifact path must be valid Unicode")?;
        let path = if let Some(path) = canonical.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{path}"))
        } else if let Some(path) = canonical.strip_prefix(r"\\?\") {
            anyhow::ensure!(
                path.as_bytes().get(1) == Some(&b':'),
                "CEF artifact path must resolve to a drive or UNC path"
            );
            PathBuf::from(path)
        } else {
            PathBuf::from(canonical)
        };
        anyhow::ensure!(
            path.canonicalize().context("failed to resolve CEF artifact path")? == artifacts,
            "CEF artifact path changes when removing its verbatim prefix"
        );
        path
    };
    anyhow::ensure!(
        !artifacts.join("server.addr").exists() && !artifacts.join("server.password").exists(),
        "artifact directory {} holds an earlier run's files; pass a new or empty directory",
        artifacts.display()
    );
    tracing::info!(path = %artifacts.display(), "Writing this run's files to the artifact directory");
    let credentials = logon_credentials(&args, &artifacts)?;
    // A persistent profile keeps CEF's data; this run's staging files (downloads, uploads, prints, clipboard) stay in
    // the temporary profile below either way.
    let _profile_lock = match &args.profile_dir {
        Some(directory) => {
            anyhow::ensure!(directory.is_absolute(), "--profile-dir must be an absolute path");
            let lock = crate::local::ProfileLock::acquire(directory, &artifacts)?;
            tracing::info!(path = %directory.display(), "Using persistent browser profile");
            Some(lock)
        }
        None => None,
    };
    let profile = tempfile::Builder::new().prefix("profile-").tempdir_in(&artifacts)?;
    std::fs::write(
        artifacts.join("profile.path"),
        profile.path().to_string_lossy().as_bytes(),
    )?;
    tracing::info!(path = %profile.path().display(), "Created fresh browser profile");
    #[cfg(windows)]
    if STARTUP_INTERRUPT.load(Ordering::Acquire) {
        return finish_profile(profile, true);
    }
    #[cfg(windows)]
    let cef_log = {
        let path = artifacts.join("cef.log");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .context("failed to create CEF log")?;
        path
    };
    #[cfg(not(windows))]
    let cef_log = profile.path().join("cef.log");
    let (downloads, download_worker) = Downloads::new(profile.path(), args.downloads, download_limits)?;
    let uploads = Uploads::new(profile.path(), args.uploads, upload_limits)?;
    let saves = native::SaveDownloads::new(
        Rc::new(RefCell::new(Saves::new(profile.path().join("saves"))?)),
        downloads.file_limit(),
    );
    let printers = Printers::new(args.printers, crate::print::runtime::DPI);
    let print_root = profile.path().join("prints");
    std::fs::create_dir_all(&print_root)?;
    let sound = AudioOutput::new(args.audio);
    #[cfg(feature = "device-simulator")]
    let media = if args.simulate_devices {
        OriginPolicy::any()
    } else {
        OriginPolicy::new(args.allow_media.clone())
    };
    #[cfg(not(feature = "device-simulator"))]
    let media = OriginPolicy::new(args.allow_media.clone());
    let location_policy = OriginPolicy::new(args.allow_location.clone());
    let pump = Arc::new(Pump::default());
    let engine = native::Engine::new(
        main_args,
        sandbox_info,
        args.profile_dir.as_deref().unwrap_or(profile.path()),
        args.profile_dir.is_some(),
        &cef_log,
        downloads.clone(),
        saves.clone(),
        native::Permissions {
            media,
            location: location_policy.clone(),
        },
        sound.clone(),
        proxy,
        Arc::clone(&pump),
    );
    let mut engine = match engine {
        Ok(engine) => engine,
        Err(error) => {
            tracing::error!(%error, "CEF browser initialization failed");
            downloads.stop();
            let worker = download_worker
                .join()
                .map_err(|_| anyhow::anyhow!("download worker panicked during browser startup"));
            finish_profile(profile, worker.is_ok())?;
            worker?;
            return Err(error);
        }
    };
    #[cfg(windows)]
    if STARTUP_INTERRUPT.load(Ordering::Acquire) {
        let closed = engine.shutdown();
        downloads.stop();
        let worker = download_worker
            .join()
            .map_err(|_| anyhow::anyhow!("download worker panicked during browser startup"));
        let log = verify_cef_log(&cef_log);
        let cleanup = finish_profile(profile, closed.is_ok() && worker.is_ok() && log.is_ok());
        for (phase, outcome) in [
            ("CEF shutdown", &closed),
            ("download worker", &worker),
            ("CEF log", &log),
            ("profile removal", &cleanup),
        ] {
            if let Err(error) = outcome {
                tracing::error!(phase, %error, "Browser cleanup failed");
            }
        }
        worker?;
        closed?;
        log?;
        return cleanup;
    }
    let content = model.content_dimensions();
    let started = private_clipboard().and_then(|private| {
        let devices = remote_devices(&args)?;
        engine.create(
            model.active_id(),
            &args.url,
            u16::try_from(content.0)?,
            u16::try_from(content.1)?,
            model.generation(),
        )?;
        Ok((private, devices))
    });
    let (private, devices) = match started {
        Ok(started) => started,
        Err(error) => {
            tracing::error!(%error, "CEF browser startup failed");
            let closed = engine.shutdown();
            if let Err(error) = &closed {
                tracing::error!(%error, "CEF shutdown failed");
            }
            downloads.stop();
            let worker = download_worker
                .join()
                .map_err(|_| anyhow::anyhow!("download worker panicked during browser startup"));
            finish_profile(profile, closed.is_ok() && worker.is_ok())?;
            worker?;
            closed?;
            return Err(error);
        }
    };
    engine.activate(model.active_id());
    let runtime = rdp::Runtime::new();
    #[cfg(unix)]
    let runtime = runtime.and_then(|runtime| {
        if previous_mask.contains(Signal::SIGINT) {
            interrupt.thread_block()
        } else {
            interrupt.thread_unblock()
        }
        .context("failed to restore interrupt mask")?;
        Ok(runtime)
    });
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "RDP signal initialization failed");
            let closed = engine.shutdown();
            if let Err(error) = &closed {
                tracing::error!(%error, "CEF shutdown failed");
            }
            downloads.stop();
            let worker = download_worker
                .join()
                .map_err(|_| anyhow::anyhow!("download worker panicked during browser startup"));
            finish_profile(profile, closed.is_ok() && worker.is_ok())?;
            worker?;
            closed?;
            return Err(error);
        }
    };
    let mut pixels = Vec::new();
    model.compose_into(&mut pixels);
    let store = Arc::new(FrameStore::new(args.width, args.height, pixels));
    let (frames, receiver) = watch::channel(rdp::Frame {
        width: args.width,
        height: args.height,
    });
    let (cursors, cursor_receiver) = watch::channel(CursorShape::Default);
    let (location, location_receiver) = LocationInput::new(location_policy.is_enabled());
    let prompt_channel = PromptChannel::new(args.client_prompts, args.client_chrome, Arc::clone(&pump));
    let (session_view_tx, session_view_rx) = watch::channel(SessionViewConfig::default());
    let (sender, commands) = mpsc::sync_channel(256);
    let clipboard = BrowserClipboard {
        private,
        redirect: args.clipboard.then(|| {
            let (bridge, incoming) = Clipboard::new();
            ClipboardLink {
                bridge: bridge.with_staging_dir(profile.path().join("clipboard")),
                incoming,
            }
        }),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let server = rdp::start(
        runtime,
        rdp::Listener {
            addr: args.bind_addr,
            local: args.local_pipe.as_deref().map(crate::local::endpoint),
            identity,
            credentials,
            lifetime: rdp::Lifetime {
                exit_on_disconnect: args.exit_on_disconnect,
                idle_timeout: args.idle_timeout_seconds.map(Duration::from_secs),
            },
        },
        artifacts.clone(),
        sender,
        rdp::DisplayOutput {
            frames: receiver,
            store: Arc::clone(&store),
            cursors: cursor_receiver,
            pump: Arc::clone(&pump),
        },
        Arc::clone(&stop),
        rdp::Redirection {
            downloads: downloads.clone(),
            uploads: uploads.clone(),
            printers: printers.clone(),
            clipboard: clipboard.redirect.as_ref().map(|link| link.bridge.clone()),
            sound,
            audio: AudioInput::new(devices.media),
            camera: CameraInput::new(devices.media),
            location,
            session_view: session_view_tx,
            webauthn: devices.webauthn.clone(),
            prompts: prompt_channel.clone(),
        },
    );
    let mut input = input::Input::default();
    let channels = Channels {
        frames: &frames,
        store: &store,
        pump: &pump,
        cursors: &cursors,
        location: location_receiver,
        session_view: session_view_rx,
        commands,
        clipboard,
        webauthn: devices.webauthn.clone(),
        prompts: Prompts {
            channel: prompt_channel,
            pending: Vec::new(),
        },
        uploads: uploads.clone(),
        saves,
        printing: Printing {
            printers,
            offered: Vec::new(),
            root: print_root,
            next: 1,
            latest: None,
            save_pdf: args.downloads,
        },
    };
    let result = run_browser(&args, &mut model, &mut engine, &mut input, channels, &stop);
    drop(devices);
    stop.store(true, Ordering::Release);
    input.release_content(&engine);
    downloads.cancel_all();
    let closed = engine.shutdown();
    downloads.stop();
    let worker = download_worker
        .join()
        .map_err(|_| anyhow::anyhow!("download worker panicked"));
    let network = server
        .join()
        .map_err(|_| anyhow::anyhow!("RDP thread panicked"))
        .and_then(|result| result);
    #[cfg(not(windows))]
    let log_preservation = if cef_log.is_file() {
        std::fs::copy(&cef_log, artifacts.join("cef.log"))
            .map(|_| ())
            .context("failed to preserve CEF log")
    } else {
        Ok(())
    };
    #[cfg(windows)]
    let log_preservation = verify_cef_log(&cef_log);
    let profile_cleanup = finish_profile(
        profile,
        closed.is_ok() && worker.is_ok() && network.is_ok() && log_preservation.is_ok(),
    );
    for (phase, outcome) in [
        ("CEF shutdown", &closed),
        ("download worker", &worker),
        ("RDP thread", &network),
        ("CEF log", &log_preservation),
        ("profile removal", &profile_cleanup),
    ] {
        if let Err(error) = outcome {
            tracing::error!(phase, %error, "Browser cleanup failed");
        }
    }
    worker?;
    log_preservation?;
    result?;
    closed?;
    network?;
    profile_cleanup?;
    tracing::info!("Browser server stopped");
    Ok(())
}

/// Reads the logon password from `--password-file` or `IRONRDP_BROWSER_PASSWORD`, or generates one and writes it to
/// `server.password` in the artifact directory, readable only by its owner on Unix.
fn logon_credentials(args: &Args, artifacts: &std::path::Path) -> anyhow::Result<ironrdp_server::Credentials> {
    anyhow::ensure!(!args.username.is_empty(), "--username must not be empty");
    let env_password = ENV_PASSWORD.get().cloned().flatten();
    let password = match (&args.password_file, env_password) {
        (Some(_), Some(_)) => unreachable!("startup rejects a password from both a file and the environment"),
        (None, Some(password)) => {
            let password = password
                .into_string()
                .map_err(|_| anyhow::anyhow!("{PASSWORD_ENV} is not valid Unicode"))?;
            anyhow::ensure!(!password.is_empty(), "{PASSWORD_ENV} is empty");
            password
        }
        (Some(path), None) => {
            let password = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read password file {}", path.display()))?;
            let password = password.trim_end_matches(['\r', '\n']).to_owned();
            anyhow::ensure!(!password.is_empty(), "password file {} is empty", path.display());
            password
        }
        (None, None) => {
            let mut random = [0u8; 16];
            tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()
                .secure_random
                .fill(&mut random)
                .map_err(|_| anyhow::anyhow!("failed to generate a logon password"))?;
            let password: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
            let path = artifacts.join("server.password");
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            std::io::Write::write_all(
                &mut options
                    .open(&path)
                    .with_context(|| format!("failed to create {}", path.display()))?,
                password.as_bytes(),
            )
            .with_context(|| format!("failed to write {}", path.display()))?;
            password
        }
    };
    Ok(ironrdp_server::Credentials {
        username: args.username.clone(),
        password,
        domain: None,
    })
}

#[cfg(windows)]
fn verify_cef_log(path: &std::path::Path) -> anyhow::Result<()> {
    let metadata = std::fs::metadata(path).context("failed to preserve CEF log")?;
    anyhow::ensure!(metadata.is_file(), "CEF log is not a file");
    Ok(())
}

/// Connections between the browser loop and the RDP thread.
struct Channels<'a> {
    frames: &'a watch::Sender<rdp::Frame>,
    store: &'a FrameStore,
    pump: &'a Pump,
    cursors: &'a watch::Sender<CursorShape>,
    location: watch::Receiver<Option<ironrdp_rdpel::server::LocationFix>>,
    session_view: watch::Receiver<SessionViewConfig>,
    commands: mpsc::Receiver<rdp::Command>,
    clipboard: BrowserClipboard,
    webauthn: WebAuthnInput,
    prompts: Prompts,
    uploads: Uploads,
    saves: native::SaveDownloads,
    printing: Printing,
}

/// What the browser uses of the client's devices to carry out an action.
struct Client<'a> {
    webauthn: &'a WebAuthnInput,
    choosers: &'a mut FileChoosers,
    printing: &'a mut Printing,
    prompts: &'a mut Prompts,
}

/// The questions pages asked that await the user's answer.
struct Prompts {
    channel: PromptChannel,
    /// Each open question, oldest first, and whether the client holds it.
    pending: Vec<(Request, bool)>,
}

impl Prompts {
    /// Puts `request` to the client, or else keeps it for the bottom bar.
    fn ask(&mut self, engine: &native::Engine, request: Request) {
        let client = self.channel.offer(&request);
        if !client {
            if needs_client(&request) {
                // The bar has no field for a user name and password.
                tracing::info!(id = request.id, "Sign-in refused: no client to ask");
                engine.finish_prompt(request.id, &crate::prompt::Answer::Deny);
                return;
            }
            tracing::info!(id = request.id, "Prompt shown in the bottom bar");
        }
        self.pending.push((request, client));
    }

    /// Forgets question `id`, and takes it back from the client for `reason`.
    fn forget(&mut self, id: u64, reason: now_browser_pdu::NowBrowserCancelReason) {
        if let Some(index) = self.pending.iter().position(|(request, _)| request.id == id) {
            let (_, client) = self.pending.remove(index);
            if client {
                self.channel.withdraw(id, reason);
            }
        }
    }

    /// Closes the questions of tab `tab` unanswered, as the user is leaving its page.
    fn close_tab(&mut self, engine: &native::Engine, tab: i32) {
        let ids: Vec<u64> = self
            .pending
            .iter()
            .filter(|(request, _)| request.tab == tab)
            .map(|(request, _)| request.id)
            .collect();
        for id in ids {
            tracing::info!(id, "Prompt closed by leaving its page");
            engine.finish_prompt(id, &crate::prompt::Answer::Dismiss);
            self.forget(id, now_browser_pdu::NowBrowserCancelReason::NAVIGATION);
        }
    }

    /// Applies what the client did with its questions.
    fn exchange(&mut self, engine: &native::Engine) {
        for (id, outcome) in self.channel.take_outcomes() {
            match outcome {
                PromptOutcome::Answered(answer) => {
                    if let Some(index) = self.pending.iter().position(|(request, _)| request.id == id) {
                        self.pending.remove(index);
                        engine.finish_prompt(id, &answer);
                    }
                }
                PromptOutcome::Returned => {
                    let Some(index) = self.pending.iter().position(|(request, _)| request.id == id) else {
                        continue;
                    };
                    if needs_client(&self.pending[index].0) {
                        tracing::info!(id, "Sign-in refused: the client gave it back");
                        self.pending.remove(index);
                        engine.finish_prompt(id, &crate::prompt::Answer::Deny);
                    } else {
                        tracing::info!(id, "Prompt came back from the client to the bottom bar");
                        self.pending[index].1 = false;
                    }
                }
            }
        }
    }

    /// The question the bottom bar shows: the oldest the client does not hold, of the active tab.
    fn shown(&self, active: i32) -> Option<(u64, crate::prompt::PromptChoice)> {
        self.pending
            .iter()
            .find(|(request, client)| !client && request.tab == active)
            .map(|(request, _)| (request.id, request.choice()))
    }
}

/// Whether only a client can answer `request`, as the bottom bar cannot.
fn needs_client(request: &Request) -> bool {
    matches!(request.kind, crate::prompt::Kind::HttpAuth { .. })
}

/// Printing pages on the client's printers.
struct Printing {
    printers: Printers,
    /// The printers the bottom bar offers, in its order.
    offered: Vec<crate::print::Printer>,
    /// Where the PDFs of print jobs are written until they render.
    root: std::path::PathBuf,
    /// Numbers the PDFs of print jobs.
    next: u64,
    /// What the last print job came to, and when.
    latest: Option<(String, Instant)>,
    /// Whether the offer may save the page as a PDF download instead.
    save_pdf: bool,
}

impl Printing {
    /// How long the bar shows what a print job came to.
    const LATEST: Duration = Duration::from_secs(15);

    /// What the bottom bar shows of printing, if anything.
    fn status(&self) -> Option<String> {
        self.printers.status().or_else(|| {
            self.latest
                .as_ref()
                .filter(|(_, at)| at.elapsed() < Self::LATEST)
                .map(|(text, _)| text.clone())
        })
    }
}

/// Page file choosers and the uploads that answer them, and saves to the client's drives.
struct FileChoosers {
    uploads: Uploads,
    saves: native::SaveDownloads,
    /// Whether files may go to the client: downloads, and files saved on its drives.
    downloads: bool,
    /// The client connection the saves are for, as their drives belong to it.
    connection: Option<u64>,
    /// Choosers pages opened since the panel was last updated.
    opened: Vec<files::Request>,
    /// The shown chooser was answered, so the panel closes.
    answered: bool,
    /// The upload job the shown chooser awaits.
    job: Option<u64>,
    /// The upload progress last shown.
    progress: Option<(u64, u64)>,
}

/// The browser's private clipboard, owned by the CEF UI thread, and its redirection to the client when enabled.
struct BrowserClipboard {
    private: PrivateClipboard,
    redirect: Option<ClipboardLink>,
}

/// Browser side of clipboard redirection.
struct ClipboardLink {
    bridge: Clipboard,
    incoming: watch::Receiver<Option<ClipboardItem>>,
}

impl BrowserClipboard {
    fn exchange(&mut self) -> anyhow::Result<()> {
        let Some(link) = &mut self.redirect else {
            return Ok(());
        };
        if link.incoming.has_changed()? {
            let item = link.incoming.borrow_and_update().clone();
            if let Some(item) = item {
                let paths: Vec<_> = item.files.iter().map(std::path::PathBuf::as_path).collect();
                self.private.write(&item.snapshot, &paths)?;
            }
        }
        if let Some(snapshot) = self.private.take_change()? {
            link.bridge.offer(snapshot);
        }
        Ok(())
    }

    /// Puts text the chrome copied on the browser's clipboard, where pages paste it, and offers it to the client.
    fn copy_text(&mut self, text: String) -> anyhow::Result<()> {
        let snapshot = Snapshot {
            text: Some(text),
            ..Snapshot::default()
        };
        self.private.write(&snapshot, &[])?;
        if let Some(link) = &self.redirect {
            link.bridge.offer(snapshot);
        }
        Ok(())
    }

    /// Clears what the last session left on the browser's clipboard, when that came from or went to its client.
    fn reset(&mut self) -> anyhow::Result<()> {
        if self.redirect.is_some() {
            self.private.write(&Snapshot::default(), &[])?;
        }
        Ok(())
    }
}

/// Loads the private clipboard, which is required to keep pages off the host clipboard.
fn private_clipboard() -> anyhow::Result<PrivateClipboard> {
    PrivateClipboard::load().context("browser startup requires the private-clipboard CEF runtime")
}

/// Remote capture devices and authenticator, kept on the CEF UI thread for the browser's lifetime.
struct RemoteDevices {
    #[cfg(feature = "device-simulator")]
    _simulator: Option<crate::device_simulator::DeviceSimulator>,
    _authenticator: RemoteAuthenticator,
    media: RemoteMedia,
    webauthn: WebAuthnInput,
}

/// Loads the remote devices, which are required to keep pages off host cameras, microphones and authenticators.
// UNTESTED: with `--webauthn=false` and without the simulator, no WebAuthn handler is installed, so requests fail rather than reaching host authenticators.
// Recheck with a plain bundle when changing the authenticator wiring or the WebAuthn switch.
fn remote_devices(args: &Args) -> anyhow::Result<RemoteDevices> {
    const REQUIRED: &str = "browser startup requires the remote-device CEF runtime";
    let media = RemoteMedia::load().context(REQUIRED)?;
    let mut authenticator = RemoteAuthenticator::load().context(REQUIRED)?;
    #[cfg(feature = "device-simulator")]
    let (simulator, webauthn) = if args.simulate_devices {
        (
            Some(crate::device_simulator::DeviceSimulator::start(
                media,
                &mut authenticator,
            )?),
            WebAuthnInput::disabled(),
        )
    } else if args.webauthn {
        (None, WebAuthnInput::install(&mut authenticator)?)
    } else {
        (None, WebAuthnInput::disabled())
    };
    #[cfg(not(feature = "device-simulator"))]
    let webauthn = if args.webauthn {
        WebAuthnInput::install(&mut authenticator)?
    } else {
        WebAuthnInput::disabled()
    };
    Ok(RemoteDevices {
        #[cfg(feature = "device-simulator")]
        _simulator: simulator,
        _authenticator: authenticator,
        media,
        webauthn,
    })
}

fn finish_profile(profile: tempfile::TempDir, cleanup_complete: bool) -> anyhow::Result<()> {
    if cleanup_complete {
        #[cfg(not(windows))]
        {
            profile.close().context("failed to remove the browser profile")
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_DIR_NOT_EMPTY, ERROR_SHARING_VIOLATION};

            // Antivirus scanners and search indexers open files in a closed
            // profile for a while; the deletion fails with these until they
            // let go. Retry with backoff, but never keep the profile silently.
            let path = profile.keep();
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut delay = Duration::from_millis(25);
            loop {
                match std::fs::remove_dir_all(&path) {
                    Ok(()) => break Ok(()),
                    Err(error)
                        if matches!(
                            error.raw_os_error().and_then(|code| u32::try_from(code).ok()),
                            Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED | ERROR_DIR_NOT_EMPTY)
                        ) && Instant::now() < deadline =>
                    {
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(Duration::from_secs(1));
                    }
                    Err(error) => {
                        let remaining = remaining_profile_files(&path);
                        break Err(error).with_context(|| {
                            format!(
                                "failed to remove the browser profile {} (still present: {})",
                                path.display(),
                                remaining
                            )
                        });
                    }
                }
            }
        }
    } else {
        let path = profile.keep();
        tracing::warn!(path = %path.display(), "Retained browser profile after incomplete cleanup");
        Ok(())
    }
}

/// Lists up to five files left in a profile that could not be removed, to show
/// what held it open.
#[cfg(windows)]
fn remaining_profile_files(profile: &std::path::Path) -> String {
    let mut pending = vec![profile.to_path_buf()];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(path);
            } else if files.len() < 5 {
                files.push(path.strip_prefix(profile).unwrap_or(&path).display().to_string());
            }
        }
    }
    if files.is_empty() {
        "no files".to_owned()
    } else {
        files.join(", ")
    }
}

fn run_browser(
    args: &Args,
    model: &mut Model,
    engine: &mut native::Engine,
    input: &mut input::Input,
    channels: Channels<'_>,
    stop: &AtomicBool,
) -> anyhow::Result<()> {
    let Channels {
        frames,
        store,
        pump,
        cursors,
        mut location,
        mut session_view,
        commands,
        mut clipboard,
        webauthn,
        mut prompts,
        uploads,
        saves,
        mut printing,
    } = channels;
    let mut choosers = FileChoosers {
        uploads,
        saves,
        downloads: args.downloads,
        connection: None,
        opened: Vec::new(),
        answered: false,
        job: None,
        progress: None,
    };
    let mut popup_positions = BTreeMap::new();
    // How far each loading tab got, in thousandths.
    let mut load_progress: BTreeMap<i32, u16> = BTreeMap::new();
    let mut tab_cursors: BTreeMap<i32, CursorShape> = BTreeMap::new();
    let mut dirty = true;
    let start = Instant::now();
    // IRONRDP_BROWSER_CHROME_STATS logs what composition did every few seconds, to check that an idle desktop sends
    // nothing.
    let stats = std::env::var_os("IRONRDP_BROWSER_CHROME_STATS").is_some();
    let (mut stats_at, mut composes, mut frames_sent) = (Instant::now(), 0_u64, 0_u64);
    while !stop.load(Ordering::Acquire) {
        #[cfg(windows)]
        if STARTUP_INTERRUPT.load(Ordering::Acquire) {
            stop.store(true, Ordering::Release);
            break;
        }
        if args
            .exit_after_seconds
            .is_some_and(|seconds| start.elapsed() >= Duration::from_secs(seconds))
        {
            break;
        }
        if location.has_changed().unwrap_or(false) {
            let fix = *location.borrow_and_update();
            engine.set_location(fix)?;
        }
        if session_view.has_changed().unwrap_or(false) {
            let view = session_view.borrow_and_update().clone();
            let (layout, keyboard_type, keyboard_subtype) = view.keyboard;
            input.set_keyboard_layout(layout, keyboard_type, keyboard_subtype);
            let scale = view.scale();
            engine.set_session_view(view)?;
            if model.set_scale(scale)? {
                resize_content(model, engine)?;
                popup_positions.clear();
                dirty = true;
            }
        }
        for command in commands.try_iter().take(256) {
            match &command {
                rdp::Command::Keyboard(_) => crate::stats::input(0),
                rdp::Command::Mouse(_) => crate::stats::input(1),
                rdp::Command::Touch(_) => crate::stats::input(2),
                rdp::Command::Pen(_) => crate::stats::input(3),
                _ => {}
            }
            let action = match command {
                rdp::Command::Keyboard(event) => input.keyboard(model, engine, event),
                rdp::Command::Mouse(event) => input.mouse(model, engine, event),
                rdp::Command::Touch(pdu) => input.touch(model, engine, pdu),
                rdp::Command::Pen(pdu) => input.pen(model, engine, pdu),
                rdp::Command::CancelTouches => {
                    input.cancel_touches(engine);
                    None
                }
                rdp::Command::Resize(width, height) => {
                    if model.dimensions() != (u32::from(width), u32::from(height)) {
                        model.resize(u32::from(width), u32::from(height))?;
                        resize_content(model, engine)?;
                        popup_positions.clear();
                    }
                    None
                }
                rdp::Command::Reset(completion) => {
                    input.release_content(engine);
                    input.clear_position();
                    input.forget_keys();
                    let _ = location.borrow_and_update();
                    let _ = session_view.borrow_and_update();
                    engine.reset_session_overrides()?;
                    if model.set_scale(1.0)? {
                        resize_content(model, engine)?;
                        popup_positions.clear();
                    }
                    clipboard.reset()?;
                    if completion.send(()).is_err() {
                        tracing::trace!("RDP server stopped waiting for CEF reset");
                    }
                    None
                }
            };
            if let Some(action) = action {
                // An action can show or hide a bottom-bar offer, which resizes the content area.
                let content = model.content_dimensions();
                perform(
                    model,
                    engine,
                    input,
                    &mut clipboard,
                    Client {
                        webauthn: &webauthn,
                        choosers: &mut choosers,
                        printing: &mut printing,
                        prompts: &mut prompts,
                    },
                    action,
                )?;
                if content != model.content_dimensions() {
                    resize_content(model, engine)?;
                    popup_positions.clear();
                }
            }
            dirty = true;
        }
        clipboard.exchange()?;
        for event in engine.poll()? {
            match event {
                native::Event::Paint {
                    tab,
                    popup,
                    generation,
                    width,
                    height,
                    rects,
                    pixels,
                } => {
                    if !model.tabs().iter().any(|entry| entry.id == tab) {
                        continue;
                    }
                    if generation != model.generation() {
                        tracing::debug!(tab, generation, "Discarded stale-generation CEF paint");
                        continue;
                    }
                    let result = if popup {
                        model.paint_popup(
                            tab,
                            generation,
                            popup_positions.get(&tab).copied().unwrap_or((0, 0)),
                            u32::from(width),
                            u32::from(height),
                            &pixels,
                        )
                    } else {
                        if model.content_dimensions() != (u32::from(width), u32::from(height)) {
                            tracing::debug!(tab, width, height, "Discarded stale-size CEF paint");
                            continue;
                        }
                        model.paint_view_rects(tab, generation, u32::from(width), u32::from(height), &rects, &pixels)
                    };
                    engine.recycle(pixels);
                    result?;
                    dirty |= tab == model.active_id();
                }
                native::Event::Popup { tab, rect } => {
                    popup_positions.insert(tab, (rect.x, rect.y));
                }
                native::Event::HidePopup(tab) => {
                    if model.tabs().iter().any(|entry| entry.id == tab) {
                        model.hide_popup(tab)?;
                        dirty = true;
                    }
                }
                native::Event::Cursor(tab, cursor) => {
                    if model.tabs().iter().any(|entry| entry.id == tab) {
                        tab_cursors.insert(tab, cursor);
                    }
                }
                native::Event::Url(tab, url) => {
                    if model.tabs().iter().any(|entry| entry.id == tab) {
                        model.update_tab(tab, None, Some(&url), None, None)?;
                        engine.refresh_security(tab);
                        dirty = true;
                    }
                }
                native::Event::Title(tab, title) => {
                    if model.tabs().iter().any(|entry| entry.id == tab) {
                        model.update_tab(tab, Some(&title), None, None, None)?;
                        dirty = true;
                    }
                }
                native::Event::Loading(tab, loading, back, forward) => {
                    if model.tabs().iter().any(|entry| entry.id == tab) {
                        model.update_tab(tab, None, None, Some(loading), None)?;
                        model.set_history(tab, back, forward)?;
                        engine.refresh_tab_zoom(tab);
                        engine.refresh_security(tab);
                        if loading {
                            load_progress.insert(tab, 0);
                        } else {
                            load_progress.remove(&tab);
                        }
                        dirty = true;
                    }
                }
                native::Event::Error(tab, error) => {
                    tracing::warn!(tab, %error, "Browser operation failed");
                    if model.tabs().iter().any(|entry| entry.id == tab) {
                        model.set_error(tab, Some(&error))?;
                        dirty = true;
                    }
                }
                native::Event::Open(url) => {
                    open_tab(model, engine, input, &url)?;
                    dirty = true;
                }
                native::Event::Closed(tab) => {
                    popup_positions.remove(&tab);
                    load_progress.remove(&tab);
                    tab_cursors.remove(&tab);
                    let closed: Vec<u64> = prompts
                        .pending
                        .iter()
                        .filter(|(request, _)| request.tab == tab)
                        .map(|(request, _)| request.id)
                        .collect();
                    for id in closed {
                        engine.forget_prompt(id);
                        prompts.forget(id, now_browser_pdu::NowBrowserCancelReason::TAB_CLOSED);
                    }
                    // A download or PDF outlives its tab, so the panel asking where it goes stays.
                    let saves = &choosers.saves.saves;
                    if let Some(chooser) = model.chooser().filter(|chooser| {
                        chooser.request().tab == tab && saves.borrow().for_request(chooser.request().id).is_none()
                    }) {
                        engine.finish_file_chooser(chooser.request().id, None);
                        choosers.uploads.cancel();
                        choosers.answered = true;
                    }
                    if model.print_offer().is_some_and(|(offered, _)| *offered == tab) {
                        printing.offered.clear();
                        if model.set_print_offer(None)? {
                            resize_content(model, engine)?;
                            popup_positions.clear();
                        }
                        dirty = true;
                    }
                }
                native::Event::FileChooser(request) => choosers.opened.push(request),
                native::Event::Prompt(request) => {
                    prompts.ask(engine, request);
                    dirty = true;
                }
                native::Event::PromptGone(id) => {
                    prompts.forget(id, now_browser_pdu::NowBrowserCancelReason::NAVIGATION);
                    dirty = true;
                }
                native::Event::LoadProgress(tab, thousandths) => {
                    if let Some(progress) = load_progress.get_mut(&tab) {
                        *progress = thousandths;
                    }
                }
                native::Event::Fullscreen(tab, entered) => {
                    tracing::info!(tab, entered, "Page fullscreen changed");
                    let origin = model
                        .tabs()
                        .iter()
                        .find(|entry| entry.id == tab)
                        .map(|entry| url_origin(&entry.url))
                        .unwrap_or_else(|| {
                            now_browser_pdu::NowBrowserOrigin::new(now_browser_pdu::NowBrowserOrigin::OPAQUE, "")
                        });
                    if let Ok(tab) = u32::try_from(tab) {
                        prompts.channel.fullscreen(tab, entered, origin);
                    }
                }
                native::Event::StatusText(tab, text) => {
                    if let Ok(tab) = u32::try_from(tab) {
                        prompts.channel.status_text(tab, &text);
                    }
                }
                native::Event::Found(tab, found) => {
                    if let Ok(tab) = u32::try_from(tab) {
                        prompts.channel.find_result(find_result(tab, found));
                    }
                }
                native::Event::PrinterPdf {
                    device,
                    title,
                    path,
                    ok,
                } => {
                    let Some(device) = device else {
                        let saves = &choosers.saves.saves;
                        let save = saves.borrow().for_pdf(&path);
                        if let Some(save) = save {
                            let result = if ok {
                                Ok(())
                            } else {
                                Err("the page did not print to PDF".to_owned())
                            };
                            saves.borrow_mut().finished(save, result);
                        }
                        dirty = true;
                        continue;
                    };
                    if ok {
                        printing.printers.print(device, title, path);
                    } else {
                        let _ = std::fs::remove_file(&path);
                        tracing::warn!("Page did not print to PDF for a client printer");
                        printing.latest =
                            Some((format!("Failed: \u{201c}{title}\u{201d} did not print"), Instant::now()));
                    }
                    dirty = true;
                }
            }
        }
        let active_cursor = match input.position().map(|(x, y)| model.chrome_hover(x, y)) {
            Some(ChromeHover::Content) => tab_cursors.get(&model.active_id()).cloned().unwrap_or_default(),
            Some(ChromeHover::Address) => CursorShape::Named(NamedCursor::IBeam),
            Some(ChromeHover::Interactive) => CursorShape::Named(NamedCursor::Hand),
            Some(ChromeHover::Arrow) | None => CursorShape::Default,
        };
        cursors.send_if_modified(|current| {
            if *current == active_cursor {
                false
            } else {
                *current = active_cursor;
                true
            }
        });
        let previous_content = model.content_dimensions();
        for outcome in printing.printers.poll() {
            let text = match &outcome.result {
                Ok(()) => format!("Printed \u{201c}{}\u{201d} on {}", outcome.title, outcome.printer),
                Err(error) => format!("Failed: \u{201c}{}\u{201d} did not print. {error}", outcome.title),
            };
            printing.latest = Some((text, Instant::now()));
        }
        let (saving, dismissable) = {
            let saves = choosers.saves.saves.borrow();
            (saves.status(choosers.uploads.save_progress()), saves.dismissable())
        };
        dirty |= model.set_save_status(&saving, dismissable)?;
        dirty |= model.set_print_status(&printing.status().unwrap_or_default())?;
        let download_status = if prompts.channel.shows_downloads() {
            String::new()
        } else {
            engine.download_status()
        };
        dirty |= model.set_download_status(&download_status)?;
        let offer = engine
            .browser_id(model.active_id())
            .and_then(|browser| webauthn.passkey_offer(browser));
        dirty |= model.set_passkey_offer(offer.map(|offer| (offer.id, passkey_choice(&offer))))?;
        prompts.exchange(engine);
        let client_chrome = prompts.channel.client_chrome();
        if model.set_client_chrome(client_chrome)? {
            if client_chrome {
                tracing::info!("The client draws the tab strip and toolbar");
            } else {
                tracing::info!("The tab strip and toolbar are drawn in the remote desktop");
            }
            dirty = true;
        }
        for command in prompts.channel.take_tab_commands() {
            for step in tab_steps(model, &command) {
                let action = match step {
                    TabStep::Act(action) => action,
                    TabStep::Find {
                        id,
                        text,
                        forward,
                        match_case,
                        next,
                    } => {
                        engine.find(id, &text, forward, match_case, next);
                        continue;
                    }
                    TabStep::StopFinding { id, keep_selection } => {
                        engine.stop_finding(id, !keep_selection);
                        continue;
                    }
                    TabStep::History { id, offset } => {
                        if let Err(error) = engine.go_to_history(id, offset) {
                            tracing::warn!(%error, tab = id, offset, "Could not move through the tab's history");
                        }
                        continue;
                    }
                    TabStep::Zoom { id, percent } => {
                        engine.set_zoom_percent(id, percent);
                        continue;
                    }
                    TabStep::Mute { id, muted } => {
                        engine.set_muted(id, muted);
                        continue;
                    }
                    TabStep::ReloadBypassingCache { id } => {
                        if let Some(browser) = engine.browser(id) {
                            browser.reload_ignore_cache();
                        }
                        continue;
                    }
                    TabStep::ExitFullscreen { id } => {
                        engine.exit_fullscreen(id);
                        continue;
                    }
                    TabStep::Edit { id, edit } => {
                        engine.edit(id, edit);
                        continue;
                    }
                    TabStep::Open(url) => {
                        let before = model.active_id();
                        perform(
                            model,
                            engine,
                            input,
                            &mut clipboard,
                            Client {
                                webauthn: &webauthn,
                                choosers: &mut choosers,
                                printing: &mut printing,
                                prompts: &mut prompts,
                            },
                            Action::NewTab,
                        )?;
                        match url {
                            Some(url) if model.active_id() != before => Action::Navigate {
                                tab: model.active_id(),
                                url,
                            },
                            _ => continue,
                        }
                    }
                };
                perform(
                    model,
                    engine,
                    input,
                    &mut clipboard,
                    Client {
                        webauthn: &webauthn,
                        choosers: &mut choosers,
                        printing: &mut printing,
                        prompts: &mut prompts,
                    },
                    action,
                )?;
            }
            dirty = true;
        }
        for request in prompts.channel.take_history_requests() {
            let response = history_response(engine, &request);
            tracing::debug!(
                tab = request.tab_id,
                request = request.request_id,
                entries = response.entries().len(),
                "Answered a history request"
            );
            prompts.channel.answer_history(response);
        }
        let shows_downloads = prompts.channel.shows_downloads();
        choosers.saves.saves.borrow_mut().set_downloads_listed(shows_downloads);
        if shows_downloads {
            for (id, action) in prompts.channel.take_download_actions() {
                match action {
                    DownloadAction::Cancel => cancel_download(model, engine, &mut choosers, id)?,
                    DownloadAction::Pause(pause) => {
                        tracing::info!(id, pause, "The client paused or resumed a download");
                        engine.pause_download(id, pause);
                    }
                }
            }
            let mut downloads = choosers.saves.saves.borrow().downloads();
            downloads.extend(engine.listed_downloads());
            for download in &mut downloads {
                if download.progress == crate::download::Progress::Running && engine.download_paused(download.id) {
                    download.progress = crate::download::Progress::Paused;
                }
            }
            prompts.channel.publish_downloads(&downloads);
        }
        dirty |= model.set_prompt(prompts.shown(model.active_id()))?;
        dirty |= update_choosers(model, engine, &mut choosers)?;
        if previous_content != model.content_dimensions() {
            resize_content(model, engine)?;
            popup_positions.clear();
        }
        if prompts.channel.follows_tabs() {
            prompts.channel.publish_tabs(&tab_states(model, &|id| {
                (engine.tab_info(id), load_progress.get(&id).copied())
            }));
        }
        dirty |= model.animate(start.elapsed());
        // The chrome's own timers and animations change it without an event.
        let wakeup = model.chrome_wakeup();
        dirty |= wakeup == Some(Duration::ZERO);
        if dirty {
            // Composition is incremental, so every change goes out as soon as it lands: the encoder thread takes
            // whatever accumulated while it was busy with the previous frame.
            let (width, height) = model.dimensions();
            let (width, height) = (u16::try_from(width)?, u16::try_from(height)?);
            let mut state = store.lock();
            let composing = Instant::now();
            let changed = model.compose_into(&mut state.pixels);
            crate::stats::compose(changed.iter().map(|rect| rect.area()).sum(), composing.elapsed());
            composes += 1;
            frames_sent += u64::from(!changed.is_empty());
            if !changed.is_empty() {
                state.width = width;
                state.height = height;
                state.publish(&changed);
            }
            drop(state);
            if !changed.is_empty() {
                store.notify();
                frames.send_replace(rdp::Frame { width, height });
            }
            dirty = false;
        }
        if stats && stats_at.elapsed() >= Duration::from_secs(5) {
            let chrome = model.chrome_stats();
            tracing::info!(
                composes,
                frames_sent,
                chrome_renders = chrome.renders,
                chrome_damaged = chrome.damaged_renders,
                chrome_rects = chrome.rects,
                chrome_pixels = chrome.pixels,
                "Composition stats"
            );
            stats_at = Instant::now();
        }
        // CEF asks for its message loop to run when it has work, and the RDP side wakes the thread for each command.
        // Everything else polled here, such as clipboard and location changes, waits at most a frame at 30 Hz.
        pump.wait(wakeup.map_or(Duration::from_millis(33), |due| {
            due.clamp(Duration::from_millis(1), Duration::from_millis(33))
        }));
    }
    Ok(())
}

#[cfg(windows)]
fn install_startup_interrupt_handler() -> anyhow::Result<()> {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};

    // UNTESTED: CEF must not discard this handler before the Tokio handler is installed.
    // Interrupt throughout CEF startup when changing the bootstrap.
    // SAFETY: The handler uses only a static atomic and remains valid for the process lifetime.
    if unsafe { SetConsoleCtrlHandler(Some(handler), 1) } == 0 {
        return Err(std::io::Error::last_os_error()).context("failed to install Windows console interrupt handler");
    }

    return Ok(());

    unsafe extern "system" fn handler(event: u32) -> i32 {
        if event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT {
            STARTUP_INTERRUPT.store(true, Ordering::Release);
            1
        } else {
            0
        }
    }
}

/// What a tab command from a client that draws the chrome comes to.
#[derive(Debug, PartialEq, Eq)]
enum TabStep {
    Act(Action),
    /// Open a tab, then go to this address in it.
    Open(Option<String>),
    /// Find text in a tab's page.
    Find {
        id: i32,
        text: String,
        forward: bool,
        match_case: bool,
        next: bool,
    },
    /// End find in page in a tab, clearing the selected match unless kept.
    StopFinding {
        id: i32,
        keep_selection: bool,
    },
    /// Move through a tab's history by this many entries.
    History {
        id: i32,
        offset: i32,
    },
    /// Zoom a tab's page to this percent, 0 meaning 100%.
    Zoom {
        id: i32,
        percent: u32,
    },
    Mute {
        id: i32,
        muted: bool,
    },
    ReloadBypassingCache {
        id: i32,
    },
    ExitFullscreen {
        id: i32,
    },
    Edit {
        id: i32,
        edit: native::Edit,
    },
}

/// The steps that carry out `command`. Commands the browser does not offer, and commands for tabs it does not have,
/// come to none.
fn tab_steps(model: &Model, command: &now_browser_pdu::NowBrowserTabCommandMsg) -> Vec<TabStep> {
    use now_browser_pdu::{NowBrowserTabCommand as Command, NowBrowserTabCommandMsg as Msg};

    let tab = i32::try_from(command.tab_id)
        .ok()
        .filter(|id| model.tabs().iter().any(|tab| tab.id == *id));
    let text = command.text.trim();
    let url = (!text.is_empty()).then(|| text.to_owned());
    let step = match (command.command, tab) {
        (Command::NAVIGATE, Some(tab)) if command.value == Msg::DISPOSITION_CURRENT => {
            url.map(|url| TabStep::Act(Action::Navigate { tab, url }))
        }
        (Command::NAVIGATE, _) if command.value != Msg::DISPOSITION_CURRENT => url.map(|url| TabStep::Open(Some(url))),
        (Command::NEW_TAB, _) => Some(TabStep::Open(url)),
        (Command::BACK, Some(id)) => Some(TabStep::Act(Action::Back { id })),
        (Command::FORWARD, Some(id)) => Some(TabStep::Act(Action::Forward { id })),
        (Command::RELOAD, Some(id)) if command.value == 1 => Some(TabStep::ReloadBypassingCache { id }),
        (Command::RELOAD, Some(id)) => Some(TabStep::Act(Action::Reload { id })),
        (Command::SET_ZOOM, Some(id)) => Some(TabStep::Zoom {
            id,
            percent: command.value,
        }),
        (Command::SET_MUTED, Some(id)) => Some(TabStep::Mute {
            id,
            muted: command.value != 0,
        }),
        // A duplicate opens the tab's address in a new tab; its history stays behind.
        (Command::DUPLICATE, Some(id)) => model
            .tabs()
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| TabStep::Open(Some(tab.url.clone()))),
        (Command::EXIT_FULLSCREEN, Some(id)) => Some(TabStep::ExitFullscreen { id }),
        (Command::EDIT, Some(id)) => edit_command(command.value).map(|edit| TabStep::Edit { id, edit }),
        (Command::STOP, Some(id)) => Some(TabStep::Act(Action::Stop { id })),
        (Command::ACTIVATE, Some(id)) => Some(TabStep::Act(Action::Activate { id })),
        (Command::CLOSE, Some(id)) => Some(TabStep::Act(Action::CloseTab { id })),
        (Command::PRINT, Some(id)) => Some(TabStep::Act(Action::Print { id })),
        (Command::FIND, Some(id)) if !command.text.is_empty() => Some(TabStep::Find {
            id,
            text: command.text.clone(),
            forward: command.value & Msg::FIND_FORWARD != 0,
            match_case: command.value & Msg::FIND_MATCH_CASE != 0,
            next: command.value & Msg::FIND_NEXT != 0,
        }),
        (Command::FIND | Command::STOP_FINDING, Some(id)) => Some(TabStep::StopFinding {
            id,
            keep_selection: command.command == Command::STOP_FINDING && command.value == 1,
        }),
        // The offset is signed on the wire.
        (Command::GO_TO_HISTORY_ENTRY, Some(id)) => match command.value.cast_signed() {
            0 => None,
            offset => Some(TabStep::History { id, offset }),
        },
        _ => {
            tracing::debug!(command = command.command.0, tab = command.tab_id, "Ignored tab command");
            None
        }
    };
    step.into_iter().collect()
}

/// The page edit an EDIT command's value names.
fn edit_command(value: u32) -> Option<native::Edit> {
    use native::Edit;

    Some(match value {
        1 => Edit::Undo,
        2 => Edit::Redo,
        3 => Edit::Cut,
        4 => Edit::Copy,
        5 => Edit::Paste,
        6 => Edit::PastePlain,
        7 => Edit::SelectAll,
        8 => Edit::Delete,
        _ => return None,
    })
}

/// The origin of `url`, without its path or user name.
fn url_origin(url: &str) -> now_browser_pdu::NowBrowserOrigin {
    use now_browser_pdu::NowBrowserOrigin;

    match url.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
            let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
            NowBrowserOrigin::new(format!("{scheme}://{host}"), host)
        }
        None => NowBrowserOrigin::new(NowBrowserOrigin::OPAQUE, url),
    }
}

/// How secure the connection of a page at `url` is, and the summary a page information view shows.
fn security(url: &str, ssl: Option<&native::SslInfo>) -> (now_browser_pdu::NowBrowserSecurity, String) {
    use now_browser_pdu::NowBrowserSecurity;

    if url.starts_with("about:") || url.starts_with("chrome:") || url.starts_with("devtools:") {
        return (NowBrowserSecurity::INTERNAL, String::new());
    }
    if !url.starts_with("https://") {
        return (
            NowBrowserSecurity::NONE,
            "Your connection to this site is not secure".to_owned(),
        );
    }
    match ssl {
        Some(ssl) if ssl.cert_errors => (
            NowBrowserSecurity::DANGEROUS,
            "The certificate of this site is not valid".to_owned(),
        ),
        Some(ssl) if !ssl.secure => (
            NowBrowserSecurity::NONE,
            "Your connection to this site is not secure".to_owned(),
        ),
        Some(ssl) if ssl.mixed_content => (
            NowBrowserSecurity::WARNING,
            "Parts of this page are not secure".to_owned(),
        ),
        Some(ssl) => {
            let mut summary = "Connection is secure".to_owned();
            if !ssl.subject.is_empty() {
                summary.push_str(&format!(". Certificate issued to {}", ssl.subject));
                if !ssl.issuer.is_empty() {
                    summary.push_str(&format!(" by {}", ssl.issuer));
                }
            }
            (NowBrowserSecurity::SECURE, summary)
        }
        // CEF refuses pages whose certificate has errors, so an HTTPS page it has not described yet is secure.
        None => (NowBrowserSecurity::SECURE, String::new()),
    }
}

/// The find result message of `found` in tab `tab`.
fn find_result(tab: u32, found: native::Found) -> now_browser_pdu::NowBrowserTabFindResultMsg {
    now_browser_pdu::NowBrowserTabFindResultMsg::new(tab, found.matches, found.active, found.rect)
        .with_final(found.last)
}

/// The answer to a client's request for a tab's history.
fn history_response(
    engine: &native::Engine,
    request: &now_browser_pdu::NowBrowserTabHistoryReqMsg,
) -> now_browser_pdu::NowBrowserTabHistoryRspMsg {
    use now_browser_pdu::{NowBrowserHistoryEntry, NowBrowserTabHistoryRspMsg as Rsp, now_proto_pdu::NowStatusError};

    let history = i32::try_from(request.tab_id).ok().and_then(|tab| engine.history(tab));
    let response = history.and_then(|(current, entries)| {
        let entries = entries
            .into_iter()
            .map(|entry| NowBrowserHistoryEntry::new(0, entry.title, entry.url))
            .collect();
        Rsp::new(request.request_id, u32::try_from(current).ok()?, entries).ok()
    });
    response.unwrap_or_else(|| Rsp::from_error(request.request_id, NowStatusError::new_generic(1)))
}

/// Cancels download `id` for a client that shows the downloads.
fn cancel_download(
    model: &mut Model,
    engine: &native::Engine,
    choosers: &mut FileChoosers,
    id: u32,
) -> anyhow::Result<()> {
    let saves = Rc::clone(&choosers.saves.saves);
    let Some(save) = saves.borrow().for_download(id) else {
        tracing::info!(id, "The client cancelled a download");
        engine.cancel_download(id);
        return Ok(());
    };
    tracing::info!(id, "The client cancelled a download it was saving");
    let request = saves.borrow().request(save);
    if let Some(download) = saves.borrow_mut().cancel(save) {
        engine.cancel_save_download(download);
    }
    if let Some(request) = request {
        // The file panel asks where no file goes now.
        if model.chooser().is_some_and(|chooser| chooser.request().id == request) {
            model.close_chooser()?;
            choosers.uploads.cancel();
        }
        choosers.opened.retain(|opened| opened.id != request);
        engine.finish_file_chooser(request, None);
    }
    Ok(())
}

/// Every tab's state, in strip order, as the client that follows tabs receives it.
///
/// `extra` gives what the engine knows of a tab beside the model: its zoom, sound and connection, and how far it
/// loaded when it is loading.
fn tab_states(
    model: &Model,
    extra: &dyn Fn(i32) -> (native::TabInfo, Option<u16>),
) -> Vec<now_browser_pdu::NowBrowserTabStateMsg> {
    use now_browser_pdu::{NowBrowserContext, NowBrowserTabFlags, NowBrowserTabStateMsg};

    model
        .tabs()
        .iter()
        .enumerate()
        .map(|(index, tab)| {
            let mut state = NowBrowserTabStateMsg::new(NowBrowserContext {
                tab_id: u32::try_from(tab.id).unwrap_or(0),
                // UNTESTED: documents are not numbered, so the client cannot tell navigations apart by them.
                document_id: 0,
            });
            state.state.set(NowBrowserTabFlags::ACTIVE, tab.id == model.active_id());
            state.state.set(NowBrowserTabFlags::LOADING, tab.loading);
            state.state.set(NowBrowserTabFlags::CAN_GO_BACK, tab.can_go_back);
            state.state.set(NowBrowserTabFlags::CAN_GO_FORWARD, tab.can_go_forward);
            let (info, progress) = extra(tab.id);
            state.state.set(NowBrowserTabFlags::AUDIBLE, info.audible);
            state.state.set(NowBrowserTabFlags::MUTED, info.muted);
            state.index = u32::try_from(index).unwrap_or(u32::MAX);
            state.load_progress = if tab.loading {
                u32::from(progress.unwrap_or(0).min(999))
            } else {
                1000
            };
            state.zoom_percent = if info.zoom_percent == 0 { 100 } else { info.zoom_percent };
            (state.security, state.security_summary) = security(&tab.url, info.ssl.as_ref());
            tab.title.clone_into(&mut state.title);
            tab.url.clone_into(&mut state.url);
            state.origin = url_origin(&tab.url);
            state
        })
        .collect()
}

/// Gives the browsers the model's content area, for a new layout generation.
fn resize_content(model: &Model, engine: &mut native::Engine) -> anyhow::Result<()> {
    let (width, height) = model.content_dimensions();
    engine.resize(u16::try_from(width)?, u16::try_from(height)?, model.generation());
    Ok(())
}

fn open_tab(model: &mut Model, engine: &mut native::Engine, input: &mut input::Input, url: &str) -> anyhow::Result<()> {
    if !native::allowed_url(url) {
        model.set_error(model.active_id(), Some("unsupported navigation URL"))?;
        return Ok(());
    }
    input.release_content(engine);
    let old = model.active_id();
    let id = match model.new_tab(url) {
        Ok(id) => id,
        Err(error) => {
            model.set_error(old, Some(&error.to_string()))?;
            return Ok(());
        }
    };
    let (width, height) = model.content_dimensions();
    if let Err(error) = engine.create(
        id,
        url,
        u16::try_from(width)?,
        u16::try_from(height)?,
        model.generation(),
    ) {
        // The engine already closed the tab's browser before it loaded anything, so only this tab fails.
        // UNTESTED: a tab whose overrides go unconfirmed closes and leaves the session and the previous tab running.
        tracing::warn!(%error, "Could not open a browser tab");
        model.close_tab(id)?;
        model.activate(old)?;
        model.set_error(old, Some(&error.to_string()))?;
        return Ok(());
    }
    engine.activate(id);
    Ok(())
}

/// Opens a blank tab for the user, as the new tab button does, ready for an address: typing goes to the address field
/// rather than to the page, as in Chrome. Pages that open tabs go through [`open_tab`] and leave the focus alone.
fn open_blank_tab(model: &mut Model, engine: &mut native::Engine, input: &mut input::Input) -> anyhow::Result<()> {
    let before = model.active_id();
    open_tab(model, engine, input, BLANK_PAGE)?;
    let id = model.active_id();
    if id != before {
        model.await_address();
        if let Some(host) = engine.browser(id).and_then(|browser| browser.host()) {
            host.set_focus(0);
        }
    }
    Ok(())
}

/// Whether a typed address names its scheme, as `https://example.com` and `about:blank` do; `example.com`,
/// `localhost:3000` and `127.0.0.1:8080/page` name none, so the address bar completes them with [`default_scheme`].
///
/// A scheme starts with a letter and continues with letters, digits, `+`, `-` or `.` (RFC 3986 3.1); what follows a
/// host's colon is its port, all digits up to the path.
fn has_scheme(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    let is_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    let port = rest.split(['/', '?', '#']).next().unwrap_or_default();
    is_scheme && (port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()))
}

/// The scheme the address bar gives a typed address that names none: `https://`, except for hosts that cannot have a
/// publicly trusted certificate, which are reached over `http://` as Chrome's own address bar does: IP addresses,
/// `localhost` and other single-label names, and `.localhost` names.
fn default_scheme(address: &str) -> &'static str {
    let authority = address.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    if authority.starts_with('[') {
        return "http://";
    }
    let host = authority.split_once(':').map_or(authority, |(host, _)| host);
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let local = !host.contains('.') || host.ends_with(".localhost") || host.parse::<std::net::Ipv4Addr>().is_ok();
    if local { "http://" } else { "https://" }
}

/// What the bottom bar shows for `offer`: each passkey's account and where it is stored.
fn passkey_choice(offer: &PasskeyOffer) -> PasskeyChoice {
    PasskeyChoice {
        rp_id: offer.rp_id.clone(),
        accounts: offer
            .passkeys
            .iter()
            .map(|passkey| {
                let account = [&passkey.user_name, &passkey.user_display_name]
                    .into_iter()
                    .find(|name| !name.is_empty())
                    .map_or("Passkey", String::as_str);
                if passkey.authenticator_name.is_empty() {
                    account.to_owned()
                } else {
                    format!("{account} ({})", passkey.authenticator_name)
                }
            })
            .collect(),
    }
}

/// Shows the file choosers pages opened, and what their uploads came to; returns whether the panel changed.
///
/// The panel opens and closes only here, as that resizes the content.
fn update_choosers(model: &mut Model, engine: &native::Engine, choosers: &mut FileChoosers) -> anyhow::Result<bool> {
    let mut changed = false;
    let saves = Rc::clone(&choosers.saves.saves);
    let connection = choosers.uploads.connection();
    if choosers
        .connection
        .replace(connection)
        .is_some_and(|known| known != connection)
    {
        // Drive identifiers belong to a connection, so saves for an earlier one cannot be written.
        for download in saves.borrow_mut().clear() {
            engine.cancel_save_download(download);
        }
    }
    let drives = choosers.uploads.drives();
    choosers
        .saves
        .enabled
        .set(choosers.downloads && choosers.uploads.enabled() && !drives.is_empty() && !engine.downloads_available());
    saves.borrow_mut().set_client(&choosers.uploads.client_name());
    if std::mem::take(&mut choosers.answered) {
        model.close_chooser()?;
        choosers.job = None;
        choosers.progress = None;
        changed = true;
    }
    let mut waiting = Vec::new();
    for request in std::mem::take(&mut choosers.opened) {
        let save = saves.borrow().for_request(request.id);
        if model.chooser().is_some() {
            // A download or PDF asks where it goes once the panel is free; a page asks again itself.
            if save.is_some() {
                waiting.push(request);
            } else {
                engine.finish_file_chooser(request.id, None);
            }
            continue;
        }
        let refusal = if !choosers.uploads.enabled() {
            Some("uploads are disabled")
        } else if request.mode == files::Mode::Save && save.is_none() && !choosers.downloads {
            Some("saving files is disabled")
        } else {
            None
        };
        if let Some(refusal) = refusal {
            if model.tabs().iter().any(|tab| tab.id == request.tab) {
                model.set_error(request.tab, Some(refusal))?;
            }
            engine.finish_file_chooser(request.id, None);
            continue;
        }
        let client = choosers.uploads.client_name();
        tracing::info!(drives = drives.len(), mode = ?request.mode, "File panel opened");
        model.open_chooser(Chooser::new(request, &client, drives.clone()))?;
        if let Some(files::Step::Browse { drive, path }) = model.chooser_mut().and_then(Chooser::start) {
            choosers.job = Some(choosers.uploads.list(drive, path));
        }
        changed = true;
    }
    choosers.opened = waiting;
    let outcomes = choosers.uploads.poll();
    let due = saves.borrow_mut().due(Instant::now());
    for due in due {
        tracing::info!(replace = due.replace, "Saving a file on a client drive");
        let job = choosers.uploads.save(due.drive, due.path, due.replace, &due.source);
        saves.borrow_mut().writing(due.save, job);
    }
    let progress = choosers.uploads.progress();
    let mut chooser_outcomes = Vec::new();
    for outcome in outcomes {
        match outcome {
            Outcome::Saved { job, result } => {
                match &result {
                    Ok(()) => tracing::info!("Saved a file on a client drive"),
                    Err(error) => tracing::info!(%error, "Could not save a file on a client drive"),
                }
                saves.borrow_mut().written(job, result);
                changed = true;
            }
            outcome => chooser_outcomes.push(outcome),
        }
    }
    let Some(chooser) = model.chooser_mut() else {
        return Ok(changed);
    };
    changed |= chooser.set_drives(drives);
    if chooser.uploading()
        && progress != choosers.progress
        && let Some((received, total)) = progress
    {
        chooser.progress(received, total);
        changed = true;
    }
    choosers.progress = progress;
    let mut uploaded = None;
    for outcome in chooser_outcomes {
        match outcome {
            Outcome::Listed { job, result } if Some(job) == choosers.job => {
                match &result {
                    Ok((entries, _)) => tracing::info!(entries = entries.len(), "Listed a client folder"),
                    Err(error) => tracing::info!(%error, "Could not list a client folder"),
                }
                chooser.listed(result);
                changed = true;
            }
            Outcome::Uploaded { job, result } if Some(job) == choosers.job => match result {
                Ok(paths) => uploaded = Some((chooser.request().id, paths)),
                Err(error) => {
                    chooser.upload_failed(error);
                    changed = true;
                }
            },
            _ => {}
        }
    }
    if let Some((id, paths)) = uploaded {
        tracing::info!(paths = paths.len(), "Uploaded what a page's chooser picked");
        engine.finish_file_chooser(id, Some(&paths));
        model.close_chooser()?;
        choosers.job = None;
        choosers.progress = None;
        changed = true;
    }
    Ok(changed)
}

/// Saves tab `tab` as a PDF: to the client's download drive when it offers one, else on the drive and under the name
/// the user chooses in the file panel.
fn save_pdf(model: &mut Model, engine: &native::Engine, choosers: &mut FileChoosers, tab: i32) -> anyhow::Result<()> {
    let title = tab_title(model, tab);
    if engine.downloads_available() || !choosers.saves.enabled.get() {
        return match engine.print_to_pdf(tab, &title) {
            Ok(()) => model.set_error(tab, None),
            Err(error) => model.set_error(tab, Some(&error.to_string())),
        };
    }
    let saves = &choosers.saves.saves;
    let name = crate::download::pdf_file_name(&title);
    let staged = saves.borrow_mut().pdf(&name);
    let (save, path) = match staged {
        Ok(staged) => staged,
        Err(error) => {
            tracing::warn!(%error, "Could not stage a PDF to save on a client drive");
            return model.set_error(tab, Some("the PDF could not be stored"));
        }
    };
    if let Err(error) = engine.print_for_printer(tab, path, None, title) {
        saves.borrow_mut().cancel(save);
        return model.set_error(tab, Some(&error.to_string()));
    }
    let request = engine.chooser_id();
    saves.borrow_mut().set_request(save, request);
    choosers.opened.push(files::Request {
        id: request,
        tab,
        mode: files::Mode::Save,
        title: String::new(),
        accept: vec![".pdf".to_owned()],
        name,
    });
    model.set_error(tab, None)
}

fn perform(
    model: &mut Model,
    engine: &mut native::Engine,
    input: &mut input::Input,
    clipboard: &mut BrowserClipboard,
    client: Client<'_>,
    action: Action,
) -> anyhow::Result<()> {
    let Client {
        webauthn,
        choosers,
        printing,
        prompts,
    } = client;
    input.release_content(engine);
    // Leaving a page closes the questions it asked, as a page blocked on a dialog cannot take them back itself.
    if let Action::Navigate { tab: id, .. }
    | Action::Back { id }
    | Action::Forward { id }
    | Action::Reload { id }
    | Action::Stop { id } = &action
    {
        prompts.close_tab(engine, *id);
    }
    match action {
        Action::PrintOn { tab, index } => {
            let printer = printing.offered.get(index).cloned();
            printing.offered.clear();
            model.set_print_offer(None)?;
            let Some(printer) = printer else {
                return Ok(());
            };
            let title = tab_title(model, tab);
            let path = printing.root.join(format!("{}.pdf", printing.next));
            printing.next += 1;
            tracing::info!(device = printer.id, "Printing a page on a client printer");
            match engine.print_for_printer(tab, path, Some(printer.id), title) {
                Ok(()) => model.set_error(tab, None)?,
                Err(error) => model.set_error(tab, Some(&error.to_string()))?,
            }
        }
        Action::SavePdf { tab } => {
            printing.offered.clear();
            model.set_print_offer(None)?;
            save_pdf(model, engine, choosers, tab)?;
        }
        Action::DismissSave => choosers.saves.saves.borrow_mut().dismiss(),
        Action::DismissPrint => {
            printing.offered.clear();
            model.set_print_offer(None)?;
        }
        Action::Browse { drive, path } => choosers.job = Some(choosers.uploads.list(drive, path)),
        Action::Upload { picks } => choosers.job = Some(choosers.uploads.upload(picks)),
        Action::UploadFolder { drive, path, name } => {
            choosers.job = Some(choosers.uploads.upload_folder(drive, path, &name));
        }
        Action::Save { target } => {
            let Some(request) = model.chooser().map(|chooser| chooser.request().clone()) else {
                return Ok(());
            };
            let saves = &choosers.saves.saves;
            let save = saves.borrow().for_request(request.id);
            if let Some(save) = save {
                saves.borrow_mut().set_target(save, target);
            } else {
                let staged = saves.borrow_mut().page(target);
                match staged {
                    Ok(path) => engine.finish_file_chooser(request.id, Some(&[path])),
                    Err(error) => {
                        tracing::warn!(%error, "Could not stage a file a page saves");
                        engine.finish_file_chooser(request.id, None);
                        model.set_error(request.tab, Some("the file could not be stored"))?;
                    }
                }
            }
            choosers.answered = true;
        }
        Action::CancelChooser => {
            tracing::info!("File chooser cancelled");
            choosers.uploads.cancel();
            if let Some(chooser) = model.chooser() {
                let id = chooser.request().id;
                let save = choosers.saves.saves.borrow().for_request(id);
                let download = save.and_then(|save| choosers.saves.saves.borrow_mut().cancel(save));
                if let Some(download) = download {
                    engine.cancel_save_download(download);
                }
                engine.finish_file_chooser(id, None);
            }
            choosers.answered = true;
        }
        Action::CancelDownloads => engine.cancel_downloads(),
        Action::SignIn { offer, index } => {
            if let Err(error) = webauthn.sign_in(offer, index) {
                tracing::warn!(%error, "Passkey sign-in did not start");
            }
        }
        Action::DismissPasskeys { offer } => webauthn.dismiss(offer),
        Action::AnswerPrompt { id, answer } => {
            tracing::info!(id, ?answer, "Prompt answered in the bottom bar");
            if let Some(index) = prompts.pending.iter().position(|(request, _)| request.id == id) {
                prompts.pending.remove(index);
                engine.finish_prompt(id, &answer);
            }
            model.set_prompt(prompts.shown(model.active_id()))?;
        }
        Action::Copy { text } => clipboard.copy_text(text)?,
        Action::Paste => {
            if let Some(text) = clipboard.private.text()? {
                model.text(&text);
            }
        }
        Action::NewTab => open_blank_tab(model, engine, input)?,
        Action::Activate { id } => {
            model.activate(id)?;
            engine.activate(id);
        }
        Action::CloseTab { id } => {
            engine.close(id)?;
            model.close_tab(id)?;
            if model.tabs().is_empty() {
                open_blank_tab(model, engine, input)?;
            } else {
                engine.activate(model.active_id());
            }
        }
        Action::Navigate { tab, mut url } => {
            if !has_scheme(&url) {
                url = format!("{}{url}", default_scheme(&url));
            }
            if !native::allowed_url(&url) {
                model.set_error(tab, Some("only HTTP, HTTPS, and about:blank URLs are supported"))?;
            } else if let Some(browser) = engine.browser(tab) {
                model.set_error(tab, None)?;
                if let Some(frame) = browser.main_frame() {
                    frame.load_url(Some(&url.as_str().into()));
                }
                if let Some(host) = browser.host() {
                    host.set_focus(1);
                }
            }
        }
        Action::Back { id } => {
            if let Some(browser) = engine.browser(id) {
                browser.go_back();
            }
        }
        Action::Forward { id } => {
            if let Some(browser) = engine.browser(id) {
                browser.go_forward();
            }
        }
        Action::Reload { id } => {
            if let Some(browser) = engine.browser(id) {
                browser.reload();
            }
        }
        Action::Stop { id } => {
            if let Some(browser) = engine.browser(id) {
                browser.stop_load();
            }
        }
        Action::Print { id } => {
            let title = tab_title(model, id);
            let mut printers = printing.printers.printers();
            printers.truncate(crate::chrome::PRINTER_SLOTS);
            if printers.is_empty() {
                save_pdf(model, engine, choosers, id)?;
            } else {
                let choice = PrinterChoice {
                    title,
                    printers: printers.iter().map(|printer| printer.name.clone()).collect(),
                    save_pdf: printing.save_pdf,
                };
                printing.offered = printers;
                model.set_print_offer(Some((id, choice)))?;
            }
        }
        Action::Zoom { id, delta } => {
            engine.adjust_zoom(id, delta);
        }
    }
    Ok(())
}

/// The title of tab `id`, empty if it has none.
fn tab_title(model: &Model, id: i32) -> String {
    model
        .tabs()
        .iter()
        .find(|tab| tab.id == id)
        .map_or("", |tab| tab.title.as_str())
        .to_owned()
}

#[cfg(test)]
mod args_tests {
    use clap::Parser as _;

    use super::Args;

    fn redirections(args: &[&str]) -> [bool; 4] {
        let args = Args::try_parse_from(std::iter::once("ironrdp-browser").chain(args.iter().copied())).unwrap();
        [args.clipboard, args.audio, args.downloads, args.webauthn]
    }

    // oracle: the --help text of each flag (on by default, `--<flag>=false` turns it off), and the earlier bare flags still turn them on
    #[test]
    fn redirections_default_to_on_and_turn_off_with_false() {
        assert_eq!(redirections(&[]), [true; 4]);
        assert_eq!(
            redirections(&["--clipboard", "--audio", "--downloads", "--webauthn"]),
            [true; 4]
        );
        assert_eq!(
            redirections(&["--clipboard=false", "--audio=0", "--downloads=no", "--webauthn=off"]),
            [false; 4]
        );
    }
}

#[cfg(test)]
mod tab_command_tests {
    use now_browser_pdu::{NowBrowserTabCommand as Command, NowBrowserTabCommandMsg as Msg};

    use super::{Action, Model, TabStep, tab_states, tab_steps};

    // oracle: NOW_BROWSER_TAB_COMMAND_MSG: Navigate's value is a disposition (current tab, foreground or background
    // tab, window); NewTab may carry an address; a command for a tab the server does not have does nothing
    // mutant: a navigation meant for a new tab replacing the current page, or a stale tab id acting on another tab
    #[test]
    fn tab_commands_become_browser_actions() {
        let model = Model::new(320, 240).unwrap();
        let id = model.active_id();
        let tab = u32::try_from(id).unwrap();
        let navigate = Msg::new(tab, Command::NAVIGATE).with_text(" a.test ");
        assert_eq!(
            tab_steps(&model, &navigate),
            [TabStep::Act(Action::Navigate {
                tab: id,
                url: "a.test".to_owned()
            })]
        );
        assert_eq!(
            tab_steps(&model, &navigate.clone().with_value(Msg::DISPOSITION_FOREGROUND_TAB)),
            [TabStep::Open(Some("a.test".to_owned()))]
        );
        assert!(
            tab_steps(&model, &Msg::new(tab, Command::NAVIGATE)).is_empty(),
            "no address"
        );
        assert_eq!(tab_steps(&model, &Msg::new(0, Command::NEW_TAB)), [TabStep::Open(None)]);
        assert_eq!(
            tab_steps(&model, &Msg::new(tab, Command::BACK)),
            [TabStep::Act(Action::Back { id })]
        );
        assert_eq!(
            tab_steps(&model, &Msg::new(tab, Command::CLOSE)),
            [TabStep::Act(Action::CloseTab { id })]
        );
        assert!(tab_steps(&model, &Msg::new(tab + 100, Command::RELOAD)).is_empty());
        assert!(tab_steps(&model, &Msg::new(tab, Command(0x7F))).is_empty());
    }

    // oracle: NOW_BROWSER_TAB_COMMAND_MSG: Find's value holds the forward (0x1), match case (0x2) and find next (0x4)
    // flags with the search in text; Stop finding's value 1 keeps the current match; Go to history entry's value is a
    // signed offset
    // mutant: flags read from the wrong bits, a backward history move read as a huge forward one, or an empty search
    // starting a find
    #[test]
    fn find_and_history_commands_become_browser_steps() {
        let model = Model::new(320, 240).unwrap();
        let id = model.active_id();
        let tab = u32::try_from(id).unwrap();
        let find = Msg::new(tab, Command::FIND).with_text("Needle");
        assert_eq!(
            tab_steps(&model, &find.clone().with_value(Msg::FIND_MATCH_CASE | Msg::FIND_NEXT)),
            [TabStep::Find {
                id,
                text: "Needle".to_owned(),
                forward: false,
                match_case: true,
                next: true,
            }]
        );
        assert_eq!(
            tab_steps(&model, &find.with_value(Msg::FIND_FORWARD)),
            [TabStep::Find {
                id,
                text: "Needle".to_owned(),
                forward: true,
                match_case: false,
                next: false,
            }]
        );
        assert_eq!(
            tab_steps(&model, &Msg::new(tab, Command::FIND)),
            [TabStep::StopFinding {
                id,
                keep_selection: false
            }]
        );
        assert_eq!(
            tab_steps(&model, &Msg::new(tab, Command::STOP_FINDING).with_value(1)),
            [TabStep::StopFinding {
                id,
                keep_selection: true
            }]
        );
        assert_eq!(
            tab_steps(
                &model,
                &Msg::new(tab, Command::GO_TO_HISTORY_ENTRY).with_value((-2_i32).cast_unsigned())
            ),
            [TabStep::History { id, offset: -2 }]
        );
        assert!(tab_steps(&model, &Msg::new(tab, Command::GO_TO_HISTORY_ENTRY)).is_empty());
    }

    // oracle: NOW_BROWSER_TAB_COMMAND_MSG: Set zoom carries a percent with 0 resetting, Set muted 1 or 0, Reload 1
    // bypasses the cache, Duplicate opens the tab's address, Edit 1 undo to 8 delete; unknown edits do nothing
    // mutant: mute inverted, a plain reload bypassing the cache, a duplicate of an empty tab, or edit values off by one
    #[test]
    fn page_commands_become_steps() {
        use crate::native::Edit;

        let mut model = Model::new(320, 240).unwrap();
        let id = model.active_id();
        model.update_tab(id, None, Some("http://a.test/x"), None, None).unwrap();
        let tab = u32::try_from(id).unwrap();
        let steps = |command, value| tab_steps(&model, &Msg::new(tab, command).with_value(value));
        assert_eq!(steps(Command::SET_ZOOM, 150), [TabStep::Zoom { id, percent: 150 }]);
        assert_eq!(steps(Command::SET_MUTED, 1), [TabStep::Mute { id, muted: true }]);
        assert_eq!(steps(Command::SET_MUTED, 0), [TabStep::Mute { id, muted: false }]);
        assert_eq!(steps(Command::RELOAD, 1), [TabStep::ReloadBypassingCache { id }]);
        assert_eq!(steps(Command::RELOAD, 0), [TabStep::Act(Action::Reload { id })]);
        assert_eq!(
            steps(Command::DUPLICATE, 0),
            [TabStep::Open(Some("http://a.test/x".to_owned()))]
        );
        assert_eq!(steps(Command::EXIT_FULLSCREEN, 0), [TabStep::ExitFullscreen { id }]);
        assert_eq!(steps(Command::EDIT, 1), [TabStep::Edit { id, edit: Edit::Undo }]);
        assert_eq!(
            steps(Command::EDIT, 6),
            [TabStep::Edit {
                id,
                edit: Edit::PastePlain
            }]
        );
        assert_eq!(steps(Command::EDIT, 8), [TabStep::Edit { id, edit: Edit::Delete }]);
        assert!(steps(Command::EDIT, 9).is_empty());
        assert!(
            steps(Command::SET_PINNED, 1).is_empty(),
            "the browser does not pin tabs"
        );
    }

    // oracle: NOW_BROWSER_TAB_STATE_MSG security values: 0 not secure, 1 secure, 2 mixed content, 3 certificate error,
    // 4 internal page
    // mutant: HTTP shown secure, a certificate error shown as a warning, or mixed content shown secure
    #[test]
    fn security_follows_the_connection() {
        use crate::native::SslInfo;
        use now_browser_pdu::NowBrowserSecurity as S;

        let valid = SslInfo {
            secure: true,
            subject: "a.test".to_owned(),
            issuer: "Test CA".to_owned(),
            ..SslInfo::default()
        };
        assert_eq!(super::security("http://a.test/", Some(&valid)).0, S::NONE);
        assert_eq!(super::security("about:blank", None).0, S::INTERNAL);
        let (level, summary) = super::security("https://a.test/", Some(&valid));
        assert_eq!(level, S::SECURE);
        assert_eq!(summary, "Connection is secure. Certificate issued to a.test by Test CA");
        let mixed = SslInfo {
            mixed_content: true,
            ..valid.clone()
        };
        assert_eq!(super::security("https://a.test/", Some(&mixed)).0, S::WARNING);
        let broken = SslInfo {
            cert_errors: true,
            ..mixed
        };
        assert_eq!(super::security("https://a.test/", Some(&broken)).0, S::DANGEROUS);
    }

    // oracle: NOW_BROWSER_TAB_STATE_MSG fields: the active and loading flags, strip index, url and origin
    // mutant: the active tab not flagged, or the origin keeping the path or user name
    #[test]
    fn tab_states_describe_every_tab() {
        let mut model = Model::new(320, 240).unwrap();
        let first = model.active_id();
        model
            .update_tab(first, Some("A"), Some("https://user@a.test:8443/x?y"), Some(true), None)
            .unwrap();
        model.set_history(first, true, false).unwrap();
        let second = model.new_tab("about:blank").unwrap();
        let states = tab_states(&model, &|id| {
            let info = crate::native::TabInfo {
                zoom_percent: if id == first { 125 } else { 0 },
                audible: id == first,
                muted: id == first,
                ssl: None,
            };
            (info, (id == first).then_some(420))
        });
        assert_eq!(states.len(), 2);
        let a = &states[0];
        assert_eq!(a.context.tab_id, u32::try_from(first).unwrap());
        assert!(a.state.contains(now_browser_pdu::NowBrowserTabFlags::LOADING));
        assert!(a.state.contains(now_browser_pdu::NowBrowserTabFlags::CAN_GO_BACK));
        assert!(!a.state.contains(now_browser_pdu::NowBrowserTabFlags::ACTIVE));
        assert_eq!(a.origin.serialized, "https://a.test:8443");
        assert_eq!(a.security, now_browser_pdu::NowBrowserSecurity::SECURE);
        assert_eq!((a.load_progress, a.zoom_percent), (420, 125));
        assert!(
            a.state
                .contains(now_browser_pdu::NowBrowserTabFlags::AUDIBLE | now_browser_pdu::NowBrowserTabFlags::MUTED)
        );
        let b = &states[1];
        assert_eq!((b.load_progress, b.zoom_percent), (1000, 100));
        assert_eq!((b.context.tab_id, b.index), (u32::try_from(second).unwrap(), 1));
        assert!(b.state.contains(now_browser_pdu::NowBrowserTabFlags::ACTIVE));
        assert_eq!(b.security, now_browser_pdu::NowBrowserSecurity::INTERNAL);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn typed_addresses_without_a_scheme_get_one() {
        for url in [
            "https://example.com",
            "http://localhost:3000/",
            "about:blank",
            "javascript:alert(1)",
            "file:///c:/",
        ] {
            assert!(super::has_scheme(url), "{url}");
        }
        for url in [
            "example.com",
            "localhost:3000",
            "127.0.0.1:8765/anim.html",
            "[::1]:80",
            "host:8080?q",
            "a.b",
        ] {
            assert!(!super::has_scheme(url), "{url}");
        }
        for (url, scheme) in [
            ("example.com", "https://"),
            ("www.example.com:8443/a?b", "https://"),
            ("user@example.com/x", "https://"),
            ("localhost:3000", "http://"),
            ("LOCALHOST", "http://"),
            ("intranet/wiki", "http://"),
            ("app.localhost:5173", "http://"),
            ("127.0.0.1:8765/anim.html", "http://"),
            ("10.0.0.1", "http://"),
            ("[::1]:80", "http://"),
        ] {
            assert_eq!(super::default_scheme(url), scheme, "{url}");
        }
    }

    #[test]
    fn profile_removal_outlasts_a_file_held_open_by_another_process() {
        let profile = tempfile::TempDir::new().expect("temporary profile");
        let path = profile.path().to_path_buf();
        let held = path.join("Default").join("History");
        std::fs::create_dir_all(held.parent().expect("profile subdirectory")).expect("profile subdirectory");
        std::fs::write(&held, b"history").expect("profile file");
        // Share nothing, as a scanner does; held longer than the old 3 s limit.
        let file = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&held)
            .expect("exclusive handle");
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_secs(4));
            drop(file);
        });

        super::finish_profile(profile, true).expect("profile removed after the handle closes");
        release.join().expect("release thread");
        assert!(!path.exists());
    }
}
