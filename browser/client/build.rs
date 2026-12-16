//! Gives the Windows executable the application icon and its product name.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon("assets/icon.ico")
        .set("ProductName", "Devolutions Browser")
        .set("FileDescription", "Devolutions Browser");
    resource.compile().expect("failed to embed the Windows resources");
}
