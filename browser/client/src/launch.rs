//! Finding or starting the browser server that owns a profile on this machine.
//!
//! Each profile is a directory the server keeps its browser data in, and one server at a time can use it. The server
//! holds `ironrdp-browser.lock` in the profile while it runs and names its artifact directory in
//! `ironrdp-browser.host.json`; the artifact directory holds the endpoint to connect to and the credentials to log
//! on with, readable only by the user who started it. A client either finds that server or starts one, which then
//! outlives the window for a while so that reopening it brings back the same pages.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;

/// The lock and host files the server keeps in a profile it uses.
const LOCK_FILE: &str = "ironrdp-browser.lock";
const HOST_FILE: &str = "ironrdp-browser.host.json";
/// The user name the server accepts with its generated password.
const USERNAME: &str = "browser";
/// How long a server started for a window keeps its pages after the last window closes.
const IDLE_SECONDS: u32 = 120;
/// How long CEF gets to start before the client gives up.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// Where a client reaches a running server and how it logs on.
#[derive(Debug)]
pub struct Host {
    pub endpoint: Endpoint,
    pub username: String,
    pub password: String,
    /// The DER leaf certificate the server presents, pinned instead of trusted.
    pub certificate: Vec<u8>,
    /// The server's artifact directory, holding its log.
    pub artifacts: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// A named pipe only this user can open.
    Pipe(String),
    /// A TCP address, loopback for a local server.
    Tcp(String),
}

/// The directories profiles and server runs live in.
pub struct Layout {
    pub root: PathBuf,
    pub profiles: PathBuf,
    pub runs: PathBuf,
}

impl Layout {
    pub fn new(root: Option<PathBuf>) -> anyhow::Result<Self> {
        let root = match root {
            Some(root) => root,
            None => dirs::data_local_dir()
                .context("no local data directory for this user")?
                .join("Devolutions")
                .join("Browser"),
        };
        Ok(Self {
            profiles: root.join("Profiles"),
            runs: root.join("Runs"),
            root,
        })
    }

    pub fn profile(&self, name: &str) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(
            valid_profile_name(name),
            "profile names use letters, digits, spaces, '-' and '_'"
        );
        Ok(self.profiles.join(name))
    }

    /// The profiles that exist, sorted by name.
    pub fn profiles(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.profiles)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| valid_profile_name(name))
            .collect();
        names.sort_unstable();
        names
    }
}

/// A name that is one plain path component on every platform.
fn valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.trim() == name
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
}

/// The artifact directory of the server using `profile`, if one is running.
fn running_server(profile: &Path) -> anyhow::Result<Option<PathBuf>> {
    let Ok(file) = OpenOptions::new().write(true).open(profile.join(LOCK_FILE)) else {
        return Ok(None);
    };
    match file.try_lock() {
        // Nobody holds it: no server, and the lock is let go when `file` drops.
        Ok(()) => Ok(None),
        Err(TryLockError::WouldBlock) => {
            let host =
                std::fs::read_to_string(profile.join(HOST_FILE)).context("profile is locked without a host file")?;
            let host: serde_json::Value = serde_json::from_str(&host).context("malformed host file")?;
            let artifacts = host["artifacts"]
                .as_str()
                .context("host file names no artifact directory")?;
            Ok(Some(PathBuf::from(artifacts)))
        }
        Err(TryLockError::Error(error)) => Err(error).context("failed to check the profile lock"),
    }
}

/// The websites a local server lets use redirected devices; each gets them without a prompt.
#[derive(Clone, Debug, Default)]
pub struct DevicePolicy {
    /// Origins that may use the camera and microphone, or `*` for every website.
    pub media: Vec<String>,
    /// Origins that may read the location, or `*` for every website.
    pub location: Vec<String>,
}

/// Finds the server using `profile`, or starts `server_bin` on it with `policy`, and waits until it accepts
/// connections. A server already using the profile keeps the policy it started with.
pub fn local_host(
    server_bin: &Path,
    profile: &Path,
    runs: &Path,
    size: (u16, u16),
    policy: &DevicePolicy,
) -> anyhow::Result<Host> {
    if let Some(artifacts) = running_server(profile)? {
        tracing::info!(artifacts = %artifacts.display(), "Joining the server already using this profile");
        return wait_for_host(&artifacts, None);
    }
    std::fs::create_dir_all(runs).with_context(|| format!("failed to create {}", runs.display()))?;
    let suffix = random_suffix()?;
    let artifacts = runs.join(format!("run-{suffix}"));
    std::fs::create_dir(&artifacts).with_context(|| format!("failed to create {}", artifacts.display()))?;
    let log = File::create(artifacts.join("server.log")).context("failed to create the server log")?;
    let mut command = Command::new(server_bin);
    command
        .arg("--profile-dir")
        .arg(profile)
        .arg("--artifacts")
        .arg(&artifacts)
        .arg(format!("--idle-timeout-seconds={IDLE_SECONDS}"))
        .arg(format!("--width={}", size.0))
        .arg(format!("--height={}", size.1))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    for origin in &policy.media {
        command.arg(format!("--allow-media={origin}"));
    }
    for origin in &policy.location {
        command.arg(format!("--allow-location={origin}"));
    }
    if cfg!(windows) {
        command.arg(format!("--local-pipe=devolutions-browser-{suffix}"));
    } else {
        // The client crates have no Unix socket transport yet, so a local server listens on a loopback port that
        // the system picks; NLA with the generated password still keeps other local users out.
        command.arg("--bind-addr=127.0.0.1:0");
    }
    let child = command
        .spawn()
        .with_context(|| format!("failed to start {}", server_bin.display()))?;
    tracing::info!(pid = child.id(), artifacts = %artifacts.display(), "Started a browser server for this profile");
    wait_for_host(&artifacts, Some(child))
}

/// Waits for the server writing to `artifacts` to accept connections, then reads how to log on.
fn wait_for_host(artifacts: &Path, mut child: Option<std::process::Child>) -> anyhow::Result<Host> {
    let started = Instant::now();
    let endpoint = loop {
        if let Ok(pipe) = std::fs::read_to_string(artifacts.join("server.pipe")) {
            break Endpoint::Pipe(pipe.trim().to_owned());
        }
        if let Ok(addr) = std::fs::read_to_string(artifacts.join("server.addr")) {
            break Endpoint::Tcp(addr.trim().to_owned());
        }
        if let Some(child) = child.as_mut()
            && let Some(status) = child.try_wait()?
        {
            anyhow::bail!(
                "the browser server exited ({status}) before accepting connections; see {}",
                artifacts.join("server.log").display()
            );
        }
        anyhow::ensure!(
            started.elapsed() < START_TIMEOUT,
            "the browser server did not start within {} seconds; see {}",
            START_TIMEOUT.as_secs(),
            artifacts.join("server.log").display()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let password = std::fs::read_to_string(artifacts.join("server.password"))
        .context("failed to read the server's password")?
        .trim()
        .to_owned();
    let certificate = std::fs::read_to_string(artifacts.join("server.pem")).context("failed to read server.pem")?;
    Ok(Host {
        endpoint,
        username: USERNAME.to_owned(),
        password,
        certificate: leaf_certificate(&certificate)?,
        artifacts: artifacts.to_owned(),
    })
}

/// The DER bytes of the first certificate in `pem`.
pub fn leaf_certificate(pem: &str) -> anyhow::Result<Vec<u8>> {
    let block = pem::parse_many(pem)?
        .into_iter()
        .find(|block| block.tag() == "CERTIFICATE")
        .context("no certificate in the PEM file")?;
    Ok(block.into_contents())
}

fn random_suffix() -> anyhow::Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("no random source: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: a profile name becomes one directory under Profiles, so it must not escape it or differ by platform
    // mutant: names with separators or dots accepted, reaching outside the profiles directory
    #[test]
    fn profile_names_stay_inside_the_profiles_directory() {
        for name in ["Default", "Work 2", "banking_eu", "é-profil"] {
            assert!(valid_profile_name(name), "{name}");
        }
        for name in ["", "..", "a/b", r"a\b", " lead", "trail ", "c:", "x.y"] {
            assert!(!valid_profile_name(name), "{name}");
        }
    }

    // oracle: the server holds the lock while it runs and names its artifact directory in the host file
    // mutant: an unlocked profile with a stale host file treated as running, or a locked one as free
    #[test]
    fn a_locked_profile_names_its_server() {
        let profile = tempfile::tempdir().expect("profile");
        assert_eq!(running_server(profile.path()).expect("no lock file"), None);

        std::fs::write(profile.path().join(HOST_FILE), r#"{"artifacts":"C:/stale"}"#).expect("host file");
        let lock = File::create(profile.path().join(LOCK_FILE)).expect("lock file");
        assert_eq!(running_server(profile.path()).expect("unlocked"), None);

        lock.lock().expect("lock");
        assert_eq!(
            running_server(profile.path()).expect("locked"),
            Some(PathBuf::from("C:/stale"))
        );
    }

    // oracle: the server writes its leaf certificate first in server.pem, and the client pins its DER bytes
    // mutant: the PEM text compared instead, or another block taken
    #[test]
    fn the_pinned_certificate_is_the_first_one() {
        let pem = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nBAUG\n-----END CERTIFICATE-----\n";
        assert_eq!(leaf_certificate(pem).expect("leaf"), vec![1, 2, 3]);
        assert!(leaf_certificate("no pem").is_err());
    }
}
