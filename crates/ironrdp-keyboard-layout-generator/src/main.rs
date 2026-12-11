//! Generates `crates/ironrdp-keyboard-layout/src/layouts.rs` from the keyboard layout DLLs of the
//! Windows installation it runs on.
//!
//! Each layout DLL exports `KbdLayerDescriptor`, which returns the layout's `KBDTABLES`: modifier
//! columns, scancode to virtual-key maps, characters per virtual key, dead keys and ligatures.
//! Loading a layout DLL this way only maps it into this process; it does not install the layout.
//!
//! Usage: `cargo run -p ironrdp-keyboard-layout-generator [-- OUTPUT]`.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command-line tool reports on its console"
)]

#[cfg(windows)]
mod windows_tables;

#[cfg(windows)]
fn main() -> Result<(), Box<dyn core::error::Error>> {
    let output = std::env::args().nth(1).map_or_else(
        || std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../ironrdp-keyboard-layout/src/layouts.rs"),
        std::path::PathBuf::from,
    );
    let source = windows_tables::generate()?;
    std::fs::write(&output, source)?;
    println!("wrote {}", output.display());
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("ironrdp-keyboard-layout-generator reads the keyboard layout DLLs of Windows and only runs there");
    std::process::exit(1);
}
