#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    doc,
    doc(
        html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg"
    )
)]
#![allow(clippy::new_without_default)] // Default trait can’t be used by wasm consumer anyway.

// Silence the unused_crate_dependencies lint.
// These crates are added just to enable additional WASM features.
extern crate chrono as _;
extern crate getrandom as _;
extern crate getrandom2 as _;
extern crate getrandom4 as _;
extern crate time as _;

mod audio;
mod audio_input;
mod camera;
mod canvas;
mod clipboard;
mod credentials;
mod cursor;
mod display_scale;
mod drive;
mod entra;
mod error;
mod h264;
mod held_layout;
mod image;
mod input;
mod network_client;
mod printer;
mod rail;
mod rdp_file;
mod rdpdr;
mod session;
mod stats;
mod timezone;

mod wasm_bridge {
    use tracing::debug;

    struct Api;

    impl iron_remote_desktop::RemoteDesktopApi for Api {
        type Session = crate::session::Session;
        type SessionBuilder = crate::session::SessionBuilder;
        type SessionTerminationInfo = crate::session::SessionTerminationInfo;
        type DeviceEvent = crate::input::DeviceEvent;
        type InputTransaction = crate::input::InputTransaction;
        type ClipboardData = crate::clipboard::ClipboardData;
        type ClipboardItem = crate::clipboard::ClipboardItem;
        type Error = crate::error::IronError;

        fn post_setup() {
            debug!("IronRDP is ready");
        }
    }

    iron_remote_desktop::make_bridge!(Api);
}
