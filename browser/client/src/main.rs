//! Devolutions Browser: a desktop browser window whose pages run in an IronRDP browser server.
//!
//! By default the window opens a profile on this machine: it joins the server already using the profile, or starts
//! one over a named pipe only this user can open. `--connect` reaches a server elsewhere instead.

mod chrome;
#[cfg(windows)]
mod clip;
#[cfg(windows)]
mod devices;
mod keymap;
mod launch;
mod now;
mod panels;
mod prompts;
mod session;
mod ui;

use std::path::PathBuf;

use anyhow::Context as _;
use clap::builder::BoolishValueParser;
use clap::{ArgAction, Parser};

#[derive(Parser)]
#[command(about = "Devolutions Browser: a browser window for pages that run in an IronRDP browser server")]
struct Args {
    /// The profile to open: its pages, cookies, history and site permissions persist across runs.
    #[arg(long, default_value = "Default", env = "DEVOLUTIONS_BROWSER_PROFILE")]
    profile: String,
    /// List the profiles on this machine and exit.
    #[arg(long)]
    list_profiles: bool,
    /// The directory profiles and server runs are kept in. Defaults to `Devolutions\Browser` in the user's local data
    /// directory.
    #[arg(long, value_name = "DIR", env = "DEVOLUTIONS_BROWSER_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// The browser server executable for local profiles. Defaults to `devolutions-browser-server` next to this program.
    #[arg(long, value_name = "FILE", env = "DEVOLUTIONS_BROWSER_SERVER")]
    server_bin: Option<PathBuf>,
    /// Let this website use the camera and microphone without asking, or every website with `*`; repeat it for more.
    /// Applies when the profile's browser server starts; with `--connect`, the remote server decides.
    #[arg(long = "allow-media", value_name = "ORIGIN", conflicts_with = "connect")]
    allow_media: Vec<String>,
    /// Let this website read the device's location from Windows location services without asking, or every website
    /// with `*`; repeat it for more. Applies when the profile's browser server starts; the location is only read
    /// while this is given.
    #[arg(long = "allow-location", value_name = "ORIGIN", conflicts_with = "connect")]
    allow_location: Vec<String>,
    /// Connect to a browser server at this address (HOST:PORT) instead of opening a local profile.
    #[arg(long, value_name = "HOST:PORT", requires_all = ["username", "password_file", "certificate"])]
    connect: Option<String>,
    /// The user name to log on to a --connect server with.
    #[arg(long, value_name = "NAME", requires = "connect")]
    username: Option<String>,
    /// A file holding the password for --connect.
    #[arg(long, value_name = "FILE", requires = "connect")]
    password_file: Option<PathBuf>,
    /// The PEM certificate the --connect server presents (its `server.pem`), pinned instead of trusted.
    #[arg(long, value_name = "FILE", requires = "connect")]
    certificate: Option<PathBuf>,
    /// Draw the tabs and toolbar in this window when the server agrees over the NOW-BROWSER channel, leaving the
    /// remote desktop to the page. On by default; `--client-chrome=false` leaves them to the server, as any RDP client
    /// without the channel sees them.
    #[arg(long, env = "DEVOLUTIONS_BROWSER_CLIENT_CHROME", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    client_chrome: bool,
    /// Show the questions pages ask (JavaScript dialogs and permission requests) in this window when the server hands
    /// them over the NOW-BROWSER channel. On by default; `--client-prompts=false` leaves them to the server's bottom
    /// bar.
    #[arg(long, env = "DEVOLUTIONS_BROWSER_CLIENT_PROMPTS", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    client_prompts: bool,
}

fn main() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let args = Args::parse();
    let layout = launch::Layout::new(args.data_dir.clone())?;
    if args.list_profiles {
        for name in layout.profiles() {
            println!("{name}");
        }
        return Ok(());
    }

    let (title, connect): (String, ui::Connect) = match &args.connect {
        Some(addr) => {
            let host = remote_host(&args, addr)?;
            (format!("{addr} - Devolutions Browser"), Box::new(move |_| Ok(host)))
        }
        None => {
            let profile = layout.profile(&args.profile)?;
            let server_bin = match &args.server_bin {
                Some(path) => path.clone(),
                None => default_server_bin()?,
            };
            let runs = layout.runs.clone();
            let policy = launch::DevicePolicy {
                media: args.allow_media.clone(),
                location: args.allow_location.clone(),
            };
            (
                format!("{} - Devolutions Browser", args.profile),
                // The server starts at the window's size, so the first frame needs no resize.
                Box::new(move |size| launch::local_host(&server_bin, &profile, &runs, size, &policy)),
            )
        }
    };

    let options = ui::Options {
        share_location: !args.allow_location.is_empty(),
        client_chrome: args.client_chrome,
        client_prompts: args.client_prompts,
    };
    let icon = window_icon(&layout.root);
    rustolonia::App::load_from_env()?
        .with_application_name("Devolutions Browser")?
        .run(move |scope| ui::build(scope, &title, icon.as_deref(), options, connect))?;
    Ok(())
}

/// The application icon, rendered from `assets/icon.svg`.
const ICON: &[u8] = include_bytes!("../assets/icon.ico");

/// Writes the window icon into the data directory, where the window can load it by path; the window keeps the
/// toolkit's default icon if that fails.
fn window_icon(root: &std::path::Path) -> Option<PathBuf> {
    let path = root.join("icon.ico");
    if std::fs::read(&path).ok().as_deref() == Some(ICON) {
        return Some(path);
    }
    let written = std::fs::create_dir_all(root).and_then(|()| std::fs::write(&path, ICON));
    match written {
        Ok(()) => Some(path),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "Failed to write the window icon");
            None
        }
    }
}

fn remote_host(args: &Args, addr: &str) -> anyhow::Result<launch::Host> {
    let password_file = args.password_file.as_ref().context("--password-file is required")?;
    let certificate = args.certificate.as_ref().context("--certificate is required")?;
    let pem =
        std::fs::read_to_string(certificate).with_context(|| format!("failed to read {}", certificate.display()))?;
    Ok(launch::Host {
        endpoint: launch::Endpoint::Tcp(addr.to_owned()),
        username: args.username.clone().context("--username is required")?,
        password: std::fs::read_to_string(password_file)
            .with_context(|| format!("failed to read {}", password_file.display()))?
            .trim()
            .to_owned(),
        certificate: launch::leaf_certificate(&pem)?,
        artifacts: PathBuf::new(),
    })
}

fn default_server_bin() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot locate this program")?;
    let dir = exe.parent().context("this program has no directory")?;
    Ok(dir.join(format!("devolutions-browser-server{}", std::env::consts::EXE_SUFFIX)))
}
