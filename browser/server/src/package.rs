use std::path::PathBuf;
use std::process::Command;

use anyhow::Context as _;

/// The server executable the bundle runs.
const SERVER: &str = "devolutions-browser-server";
/// The executable CEF runs for its subprocesses on macOS and Linux.
#[cfg(not(windows))]
const HELPER: &str = "devolutions-browser-server-helper";

/// Packages the server into the folder given as the first argument, `artifacts/bundle` by default. `--release`
/// packages an optimized build instead of a debug one.
fn main() -> anyhow::Result<()> {
    std::env::set_current_dir(env!("CARGO_MANIFEST_DIR"))?;
    let (flags, folders): (Vec<_>, Vec<_>) = std::env::args_os()
        .skip(1)
        .partition(|arg| arg.to_string_lossy().starts_with("--"));
    let release = flags.iter().any(|flag| flag == "--release");
    if let Some(flag) = flags.iter().find(|flag| *flag != "--release") {
        anyhow::bail!("unknown option {}", flag.to_string_lossy());
    }
    let output = folders
        .into_iter()
        .next()
        .map_or_else(|| PathBuf::from("artifacts/bundle"), PathBuf::from);
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    let features = if cfg!(feature = "device-simulator") {
        "runtime,device-simulator"
    } else {
        "runtime"
    };
    command.args(["build", "--locked", "--features", features]);
    if release {
        command.arg("--release");
    }
    #[cfg(windows)]
    command.arg("--lib");
    #[cfg(not(windows))]
    command.args(["--bin", SERVER, "--bin", HELPER]);
    let status = command.status().context("failed to invoke cargo")?;
    anyhow::ensure!(status.success(), "native executable build failed");
    let target = cef::build_util::metadata::get_cargo_metadata()?
        .target_directory()
        .join(if release { "release" } else { "debug" });
    #[cfg(target_os = "macos")]
    let path = bundle_mac(&output, &target)?;
    #[cfg(target_os = "linux")]
    let path = {
        let path = cef::build_util::linux::bundle(&output, &target, SERVER)?;
        std::fs::copy(target.join(HELPER), output.join(HELPER))?;
        path
    };
    #[cfg(windows)]
    let path = {
        // cef-rs names the bootstrap after the library, whose name cannot have a hyphen.
        let bundled = cef::build_util::win::bundle(&output, &target, "ironrdp_browser")?;
        let cef = cef::sys::get_cef_dir().context("CEF distribution directory is unavailable")?;
        // Keep a console so Ctrl-C can request profile cleanup.
        std::fs::copy(cef.join("bootstrapc.exe"), &bundled)?;
        // The bootstrap loads the DLL named after its executable and reads that
        // executable's manifest, so rename all three together. The PDB keeps the
        // name the DLL records for it.
        for suffix in ["exe", "dll", "exe.manifest"] {
            std::fs::rename(
                output.join(format!("ironrdp_browser.{suffix}")),
                output.join(format!("{SERVER}.{suffix}")),
            )
            .with_context(|| format!("failed to rename ironrdp_browser.{suffix}"))?;
        }
        output.join(format!("{SERVER}.exe"))
    };
    println!("{}", path.display());
    Ok(())
}

#[cfg(target_os = "macos")]
fn bundle_mac(output: &std::path::Path, target: &std::path::Path) -> anyhow::Result<PathBuf> {
    let info = cef::build_util::mac::BundleInfo::new(
        SERVER,
        "com.devolutions.browser.server",
        "Devolutions Browser Server",
        "English",
        env!("CARGO_PKG_VERSION").parse()?,
    );
    let path = cef::build_util::mac::bundle(output, target, SERVER, HELPER, None, info)?;
    let status = Command::new("plutil")
        .args(["-insert", "LSBackgroundOnly", "-bool", "YES"])
        .arg(path.join("Contents/Info.plist"))
        .status()
        .context("failed to invoke plutil")?;
    anyhow::ensure!(status.success(), "failed to mark the application as background-only");
    Ok(path)
}
