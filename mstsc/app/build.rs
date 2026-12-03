//! Embeds the application manifest with the MSVC linker, so the executable needs no resource compiler.
//!
//! UNTESTED: the manifest selects common controls version 6, which the control's certificate warning needs.
//! Without it the control cannot create that task dialog, and the failure only appears when connecting to a host with an untrusted certificate.
//! When changing the link arguments, check that the embedded manifest still contains the dependency and that such a connection still shows the dialog.

fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").expect("Cargo sets CARGO_MANIFEST_DIR for build scripts");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{dir}\\app.manifest");
    }
}
