#![allow(clippy::unnecessary_box_returns)] // Diplomat requires returning Boxed types
#![allow(clippy::should_implement_trait)] // Implementing extra traits is not useful for FFI
#![allow(clippy::needless_lifetimes)] // Diplomat requires lifetimes to be specified even if they can be elided in regular Rust code

pub mod audio;
pub mod clipboard;
pub mod connector;
pub mod credssp;
pub mod dvc;
pub mod error;
pub mod graphics;
#[cfg(feature = "high-level-prototype")]
pub mod high_level;
#[cfg(feature = "high-level-prototype")]
mod high_level_framebuffer;
pub mod input;
pub mod log;
pub mod pcb;
pub mod pdu;
pub mod rdcleanpath;
pub mod session;
pub mod svc;
pub mod utils;
