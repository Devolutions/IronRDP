//! Embeds the application manifest and icon with the MSVC linker, so the build needs no resource compiler.
//!
//! UNTESTED: the manifest selects common controls version 6, which the control's certificate warning needs.
//! Without it the control cannot create that task dialog, and the failure only appears when connecting to a host with an untrusted certificate.
//! When changing the link arguments, check that the embedded manifest still contains the dependency and that such a connection still shows the dialog.

use std::path::Path;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const ICON_GROUP_ID: u16 = 1;
const ICO_HEADER_SIZE: usize = 6;
const ICO_ENTRY_SIZE: usize = 16;

fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=../../assets/app.ico");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").expect("Cargo sets CARGO_MANIFEST_DIR for build scripts");
        let out = std::env::var("OUT_DIR").expect("Cargo sets OUT_DIR for build scripts");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{dir}\\app.manifest");

        let icon = std::fs::read(Path::new(&dir).join("../../assets/app.ico")).expect("the icon must be readable");
        let resource = Path::new(&out).join("icon.res");
        std::fs::write(&resource, icon_resource(&icon)).expect("the icon resource must be writable");
        println!("cargo:rustc-link-arg-bins={}", resource.display());
    }
}

/// Converts an `.ico` file to a `.res` file that the linker embeds as the application icon.
fn icon_resource(ico: &[u8]) -> Vec<u8> {
    let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
    let mut out = Vec::new();
    // The empty first entry marks the file as a 32-bit resource file.
    push_entry(&mut out, 0, 0, &[]);

    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(
        &u16::try_from(count)
            .expect("an icon file holds at most 65535 images")
            .to_le_bytes(),
    );
    for index in 0..count {
        let entry = &ico[ICO_HEADER_SIZE + index * ICO_ENTRY_SIZE..][..ICO_ENTRY_SIZE];
        let size =
            usize::try_from(u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]])).expect("32-bit size");
        let offset =
            usize::try_from(u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]])).expect("32-bit offset");
        let id = u16::try_from(index + 1).expect("an icon file holds at most 65535 images");
        push_entry(&mut out, RT_ICON, id, &ico[offset..offset + size]);
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    push_entry(&mut out, RT_GROUP_ICON, ICON_GROUP_ID, &group);
    out
}

fn push_entry(out: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    const HEADER_SIZE: u32 = 32;
    let size = u32::try_from(data.len()).expect("a resource is smaller than 4 GiB");
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&HEADER_SIZE.to_le_bytes());
    for numeric_id in [kind, id] {
        out.extend_from_slice(&0xFFFFu16.to_le_bytes());
        out.extend_from_slice(&numeric_id.to_le_bytes());
    }
    out.extend_from_slice(&0u32.to_le_bytes());
    // Moveable, pure and discardable, with the neutral language.
    out.extend_from_slice(&0x1030u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
