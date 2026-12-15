#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![warn(unsafe_op_in_unsafe_fn)]
#![warn(clippy::undocumented_unsafe_blocks)]
#![warn(clippy::multiple_unsafe_ops_per_block)]

// The platform-independent parts of the Windows backends; the `__test` feature exposes them to the test suite.
#[cfg(feature = "__test")]
#[doc(hidden)]
pub mod file_transfer;
#[cfg(all(windows, not(feature = "__test")))]
#[expect(unreachable_pub, reason = "public only with the __test feature")]
mod file_transfer;
#[cfg(feature = "__test")]
#[doc(hidden)]
pub mod layout;
#[cfg(all(windows, not(feature = "__test")))]
#[expect(unreachable_pub, reason = "public only with the __test feature")]
mod layout;
#[cfg(feature = "__test")]
#[doc(hidden)]
pub mod pending;
#[cfg(all(windows, not(feature = "__test")))]
#[expect(unreachable_pub, reason = "public only with the __test feature")]
mod pending;
#[cfg(feature = "__test")]
#[doc(hidden)]
pub mod proxy_frame;
#[cfg(all(windows, not(feature = "__test")))]
#[expect(unreachable_pub, reason = "public only with the __test feature")]
mod proxy_frame;

#[cfg(windows)]
mod ansi;
#[cfg(windows)]
mod dsm;
#[cfg(windows)]
mod proxy;
#[cfg(windows)]
mod window;
#[cfg(windows)]
mod worker;

use std::path::PathBuf;
use std::sync::Arc;

use ironrdp_rdptwain::TwainHandler;
use ironrdp_rdptwain::twain::{TwainRequest, TwainResponse};
#[cfg(windows)]
use tracing::info;
use tracing::warn;

#[cfg(windows)]
use crate::worker::{Backend, WorkerHandler};

/// Sends a response to a request of the given channel, after the handler returned without one.
///
/// Encode it with `ironrdp_rdptwain::encode_response` and send the messages on the channel.
pub type TwainResponder = Arc<dyn Fn(u32, TwainResponse) + Send + Sync>;

/// Where TWAIN requests run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TwainBackend {
    /// The 64-bit TWAIN 2 data source manager (`TWAINDSM.dll`) when it loads, otherwise the proxy when a path is configured.
    #[default]
    Auto,
    /// The 64-bit TWAIN 2 data source manager (`TWAINDSM.dll`), loaded into this process.
    DataSourceManager,
    /// Windows App's 32-bit `RdpTwainProxy.exe`, which drives `twain_32.dll` and reaches the sources only it can load.
    Proxy,
}

/// TWAIN redirection settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TwainRedirectionConfig {
    pub backend: TwainBackend,
    /// Product name of the scanner to redirect with the data source manager; `None` picks the default source.
    ///
    /// The proxy picks its scanner itself, from policy or the user's last choice.
    pub scanner: Option<String>,
    /// Path of `RdpTwainProxy.exe`, which Windows App installs next to `rdclientax.dll`.
    ///
    /// When its pipe is missing, the handler starts the proxy and leaves it running after the channel closes, as
    /// Windows App does: the proxy serves every client of the Windows session and detaches a client process when it
    /// exits. An embedder that must not leave a process behind starts and stops the proxy itself.
    pub proxy_path: Option<PathBuf>,
}

/// Creates the TWAIN handler of one channel.
///
/// Requests run on a worker thread, and `responder` sends each response; the handler itself returns none.
/// Where no backend is available, as on platforms other than Windows, every request fails with `TWRC_FAILURE`.
pub fn create_handler(config: &TwainRedirectionConfig, responder: TwainResponder) -> Box<dyn TwainHandler> {
    #[cfg(windows)]
    {
        if matches!(config.backend, TwainBackend::Auto | TwainBackend::DataSourceManager) {
            if dsm::Dsm::available() {
                let scanner = config.scanner.clone();
                return Box::new(WorkerHandler::spawn(responder, move |stop| {
                    let backend: Box<dyn Backend> = Box::new(dsm::Dsm::new(scanner, stop));
                    backend
                }));
            }
            info!("The TWAIN data source manager TWAINDSM.dll is not available");
        }
        if matches!(config.backend, TwainBackend::Auto | TwainBackend::Proxy) {
            if let Some(path) = config.proxy_path.clone() {
                return Box::new(WorkerHandler::spawn(responder, move |stop| {
                    let backend: Box<dyn Backend> = Box::new(proxy::Proxy::new(path, stop));
                    backend
                }));
            }
            info!("No TWAIN proxy path is configured");
        }
    }
    #[cfg(not(windows))]
    let _ = (config, responder);
    warn!("TWAIN redirection has no local data source manager; scanner requests fail");
    Box::new(UnsupportedTwainHandler)
}

/// Creates a handler whose worker thread runs each request with `run`, for the test suite.
#[cfg(all(windows, feature = "__test"))]
#[doc(hidden)]
pub fn __test_worker_handler(
    responder: TwainResponder,
    run: impl FnMut(TwainRequest) -> Option<TwainResponse> + Send + 'static,
) -> Box<dyn TwainHandler> {
    struct FnBackend<F>(F);

    impl<F: FnMut(TwainRequest) -> Option<TwainResponse>> Backend for FnBackend<F> {
        fn run(&mut self, request: TwainRequest) -> Option<TwainResponse> {
            (self.0)(request)
        }
    }

    Box::new(WorkerHandler::spawn(responder, move |_| {
        let backend: Box<dyn Backend> = Box::new(FnBackend(run));
        backend
    }))
}

/// Answers every request with `TWRC_FAILURE` and zeroed data, as the Windows client does without a data source manager.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnsupportedTwainHandler;

impl TwainHandler for UnsupportedTwainHandler {
    fn handle_request(&mut self, _channel_id: u32, request: TwainRequest) -> Option<TwainResponse> {
        Some(TwainResponse::failure(request.operation()))
    }
}
