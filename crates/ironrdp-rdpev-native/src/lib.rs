#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]

use std::sync::Arc;

#[cfg(feature = "audio")]
mod audio_output;
pub mod clock;
pub mod engine;
#[cfg(windows)]
mod media_foundation;
pub mod picture;
pub mod tsmf;

#[cfg(feature = "audio")]
pub use audio_output::NativeAudioOutput;
#[cfg(windows)]
pub use media_foundation::MediaFoundationBackend;

/// Returns the platform's decoder backend: Media Foundation on Windows, when it starts.
///
/// Returns `None` where no backend exists; the handlers then report every format as unsupported, so that the server
/// keeps rendering the media itself.
pub fn platform_backend() -> Option<Arc<dyn engine::DecoderBackend>> {
    #[cfg(windows)]
    {
        MediaFoundationBackend::new().map(|backend| -> Arc<dyn engine::DecoderBackend> { Arc::new(backend) })
    }
    #[cfg(not(windows))]
    {
        None
    }
}
