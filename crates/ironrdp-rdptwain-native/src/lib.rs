#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![warn(unsafe_op_in_unsafe_fn)]
#![warn(clippy::undocumented_unsafe_blocks)]
#![warn(clippy::multiple_unsafe_ops_per_block)]

// The platform-independent parts of the Windows backend; the `__test` feature exposes them to the test suite.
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

#[cfg(windows)]
mod ansi;
#[cfg(windows)]
mod dsm;
#[cfg(windows)]
mod window;
#[cfg(windows)]
mod worker;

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

/// TWAIN redirection settings.
///
/// Requests run through the 64-bit TWAIN 2 data source manager (`TWAINDSM.dll`), loaded into this process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TwainRedirectionConfig {
    /// Product name of the scanner to redirect; `None` picks the data source manager's default source.
    pub scanner: Option<String>,
}

/// Creates the TWAIN handler of one channel.
///
/// Requests run on a worker thread, and `responder` sends each response; the handler itself returns none.
/// Where no backend is available, as on platforms other than Windows, every request fails with `TWRC_FAILURE`.
pub fn create_handler(config: &TwainRedirectionConfig, responder: TwainResponder) -> Box<dyn TwainHandler> {
    #[cfg(windows)]
    {
        if dsm::Dsm::available() {
            let scanner = config.scanner.clone();
            return Box::new(WorkerHandler::spawn(responder, move |stop| {
                let backend: Box<dyn Backend> = Box::new(dsm::Dsm::new(scanner, stop));
                backend
            }));
        }
        info!("The TWAIN data source manager TWAINDSM.dll is not available");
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
