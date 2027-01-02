#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![warn(unsafe_op_in_unsafe_fn)]
#![warn(invalid_reference_casting)]
#![warn(clippy::undocumented_unsafe_blocks)]
#![warn(clippy::multiple_unsafe_ops_per_block)]
#![warn(clippy::transmute_ptr_to_ptr)]
#![warn(clippy::as_ptr_cast_mut)]
#![warn(clippy::cast_ptr_alignment)]
#![warn(clippy::fn_to_numeric_cast_any)]
#![warn(clippy::ptr_cast_constness)]

#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(target_os = "macos", feature = "__test"))]
pub use crate::macos::test_support as macos_test_support;
#[cfg(target_os = "macos")]
pub use crate::macos::{MacClipboard, MacCliprdrBackend, MacCliprdrError};

#[cfg(windows)]
mod windows;
#[cfg(all(windows, feature = "__test"))]
pub use crate::windows::file_list as windows_file_list;
#[cfg(windows)]
pub use crate::windows::{HWND, WinClipboard, WinCliprdrError, WinCliprdrResult};

#[cfg(target_os = "linux")]
pub mod data_control;
#[cfg(all(target_os = "linux", feature = "__test"))]
pub mod linux;
#[cfg(all(target_os = "linux", not(feature = "__test")))]
#[expect(
    unreachable_pub,
    reason = "the __test feature exposes internals to the shared test suite"
)]
pub(crate) mod linux;
#[cfg(target_os = "linux")]
pub use crate::linux::{LinuxClipboard, LinuxCliprdrBackend, LinuxCliprdrError};

mod stub;
use std::sync::OnceLock;
use std::time::Instant;

pub use crate::stub::{StubClipboard, StubCliprdrBackend};

/// Controls which directions a native clipboard bridge synchronizes with the local OS clipboard.
///
/// The default is [`ClipboardSyncPolicy::Bidirectional`], which preserves single-session behavior.
/// Multi-session embedders can switch inactive sessions to [`ClipboardSyncPolicy::Disabled`] so only the active session interacts with the OS clipboard.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ClipboardSyncPolicy {
    /// Neither local-to-remote nor remote-to-local clipboard synchronization is permitted.
    Disabled,
    /// Local OS clipboard changes and data requests may be sent to the remote session, while incoming remote clipboard updates are ignored.
    LocalToRemote,
    /// Incoming remote clipboard updates may be published to the local OS clipboard, while local clipboard changes and remote reads are blocked.
    RemoteToLocal,
    /// Clipboard data flows in both directions.
    #[default]
    Bidirectional,
}

impl ClipboardSyncPolicy {
    /// Returns `true` when local OS clipboard contents may be advertised and served to the remote session.
    #[must_use]
    pub const fn allows_local_to_remote(self) -> bool {
        matches!(self, Self::LocalToRemote | Self::Bidirectional)
    }

    /// Returns `true` when remote clipboard offers may be published to the local OS clipboard.
    #[must_use]
    pub const fn allows_remote_to_local(self) -> bool {
        matches!(self, Self::RemoteToLocal | Self::Bidirectional)
    }
}

/// Process-wide monotonic clock epoch for `CliprdrBackend::now_ms()` on native platforms.
///
/// Uses a lazily-initialized `Instant` so that all backends in the same process
/// share the same zero-point, producing comparable timestamps.
fn epoch() -> &'static Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now)
}

/// Returns monotonic milliseconds since process start, for use by native
/// `CliprdrBackend` implementations.
pub fn native_now_ms() -> u64 {
    u64::try_from(epoch().elapsed().as_millis()).unwrap_or(u64::MAX)
}
