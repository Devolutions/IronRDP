#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
// The `cpal` example's dev-dependencies are unused by the normal library build,
// so the suppression must also apply when `cfg(test)` is not set.
#![allow(unused_crate_dependencies)]

#[cfg(all(windows, feature = "aac"))]
mod aac;
#[cfg(feature = "capture")]
pub mod capture;
pub mod cpal;
pub mod device;
#[cfg(feature = "endpoints")]
pub mod endpoints;
pub mod error;
mod retry;
#[cfg(windows)]
mod session_volume;

#[cfg(feature = "capture")]
pub use capture::{CaptureStopSignal, RdpeaiCaptureBackend, is_pcm_capture_format, take_capture_packets};
pub use cpal::{PlaybackControl, VolumeMode};
pub use device::{AudioDeviceInfo, DeviceSelector, Direction, list_devices};
pub use error::{RdpsndNativeError, RdpsndNativeErrorKind, RdpsndNativeResult};
#[cfg(feature = "__test")]
#[doc(hidden)]
pub use retry::{run as run_audio_worker, run_with_timer as run_audio_worker_with_timer, stop as stop_audio_worker};
