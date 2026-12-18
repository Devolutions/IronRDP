//! RDP server sharing individual applications or the logged-in macOS desktop.

#[cfg(target_os = "macos")]
mod clipboard;
#[cfg(target_os = "macos")]
mod config;
#[cfg(target_os = "macos")]
mod controller;
#[cfg(target_os = "macos")]
mod desktop;
#[cfg(target_os = "macos")]
mod geometry;
#[cfg(target_os = "macos")]
mod keymap;
#[cfg(target_os = "macos")]
mod launcher;
#[cfg(target_os = "macos")]
mod native;
#[cfg(target_os = "macos")]
mod rail;
#[cfg(target_os = "macos")]
mod server;
#[cfg(target_os = "macos")]
mod test_pattern;
#[cfg(target_os = "macos")]
mod video_encoder;

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    server::main()
}

#[cfg(not(target_os = "macos"))]
#[expect(clippy::print_stderr, reason = "the only output of the unsupported-platform stub")]
fn main() {
    eprintln!("ironrdp-macos-server runs only on macOS");
    std::process::exit(1);
}
