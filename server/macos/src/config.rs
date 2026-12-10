//! Command-line and environment configuration.

use core::net::SocketAddr;
use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context as _, bail};

pub(crate) const USERNAME_ENV: &str = "IRONRDP_MACOS_USERNAME";
pub(crate) const PASSWORD_ENV: &str = "IRONRDP_MACOS_PASSWORD";
pub(crate) const TEST_PATTERN_ALIAS: &str = "test-pattern";

pub(crate) const HELP: &str = "\
USAGE:
  ironrdp-macos-server --cert <PEM> --key <PEM> [--bind <ADDR>] [--credentials-file <PATH>]
                       [--publish <ALIAS>=<BUNDLE ID>]... [--publish-test-pattern]
  ironrdp-macos-server --check-permissions

Without --credentials-file, credentials come from the IRONRDP_MACOS_USERNAME and IRONRDP_MACOS_PASSWORD environment
variables. A credentials file holds the username and password on its first two lines and must be private to its owner.
The listener defaults to 127.0.0.1:3389.
";

/// What a published alias launches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Publication {
    Bundle(String),
    TestPattern,
}

pub(crate) enum Action {
    Help,
    CheckPermissions,
    Serve(Config),
}

pub(crate) struct Config {
    pub(crate) bind: SocketAddr,
    pub(crate) cert: PathBuf,
    pub(crate) key: PathBuf,
    pub(crate) username: String,
    pub(crate) password: String,
    /// Keyed by lowercase alias.
    pub(crate) publications: BTreeMap<String, Publication>,
}

pub(crate) fn parse() -> anyhow::Result<Action> {
    let mut args = pico_args::Arguments::from_env();
    if args.contains(["-h", "--help"]) {
        return Ok(Action::Help);
    }
    if args.contains("--check-permissions") {
        return Ok(Action::CheckPermissions);
    }

    let bind = args
        .opt_value_from_str("--bind")?
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 3389)));
    let cert: PathBuf = args.value_from_str("--cert").context("--cert is required")?;
    let key: PathBuf = args.value_from_str("--key").context("--key is required")?;

    let mut publications = BTreeMap::new();
    if args.contains("--publish-test-pattern") {
        publications.insert(TEST_PATTERN_ALIAS.to_owned(), Publication::TestPattern);
    }
    for value in args.values_from_str::<_, String>("--publish")? {
        let Some((alias, bundle_id)) = value.split_once('=') else {
            bail!("--publish expects ALIAS=BUNDLE_ID, got `{value}`");
        };
        let alias = alias.trim().to_ascii_lowercase();
        if alias.is_empty() || bundle_id.trim().is_empty() {
            bail!("--publish expects a non-empty alias and bundle identifier");
        }
        if publications
            .insert(alias.clone(), Publication::Bundle(bundle_id.trim().to_owned()))
            .is_some()
        {
            bail!("alias `{alias}` is published twice");
        }
    }
    if publications.is_empty() {
        bail!("publish at least one application");
    }

    let (username, password) = match args.opt_value_from_str::<_, PathBuf>("--credentials-file")? {
        Some(path) => read_credentials(&path)?,
        None => (
            std::env::var(USERNAME_ENV).with_context(|| format!("{USERNAME_ENV} is not set"))?,
            std::env::var(PASSWORD_ENV).with_context(|| format!("{PASSWORD_ENV} is not set"))?,
        ),
    };
    if username.is_empty() || password.is_empty() {
        bail!("the username and password must be non-empty");
    }

    let remaining = args.finish();
    if !remaining.is_empty() {
        bail!("unexpected arguments: {remaining:?}");
    }

    Ok(Action::Serve(Config {
        bind,
        cert,
        key,
        username,
        password,
        publications,
    }))
}

/// Reads a username and password from the first two lines of a file only its owner can read.
fn read_credentials(path: &std::path::Path) -> anyhow::Result<(String, String)> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = std::fs::metadata(path).with_context(|| format!("read {}", path.display()))?;
    if metadata.mode() & 0o077 != 0 {
        bail!("{} must not be readable by group or others", path.display());
    }
    let contents = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut lines = contents.lines();
    let username = lines.next().unwrap_or_default().to_owned();
    let password = lines.next().unwrap_or_default().to_owned();
    Ok((username, password))
}
