#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![warn(unsafe_op_in_unsafe_fn)]
#![warn(invalid_reference_casting)]
#![warn(clippy::undocumented_unsafe_blocks)]
#![warn(clippy::multiple_unsafe_ops_per_block)]
#![warn(clippy::transmute_ptr_to_ptr)]
#![warn(clippy::as_ptr_cast_mut)]
#![warn(clippy::cast_ptr_alignment)]
#![warn(clippy::fn_to_numeric_cast_any)]
#![warn(clippy::ptr_cast_constness)]

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod download_policy;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod nix;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod printer_cache;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use nix::{backend, printer};
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub use printer_cache::FileRdpdrPrinterCacheStore;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::easy_print;
#[cfg(windows)]
pub use windows::{
    FIRST_NAMED_DRIVE_DEVICE_ID, LogicalDrive, LogicalDriveChange, LogicalDriveSelection, LogicalDriveSet,
    LogicalDriveWatcher, PortSelection, RdpdrWorkerThreadGuard, RdpdrWorkerThreadGuardResult, RdpdrWorkerThreadHooks,
    RedirectedDrive, RedirectedDriveError, RedirectedDriveFactoryError, WindowsDownloadSink,
    WindowsDownloadSinkFactory, WindowsPortRedirection, WindowsPrinterRedirection, WindowsPrinterSelection,
    WindowsRdpdrBackend, WindowsRdpdrBackendFactory,
};
