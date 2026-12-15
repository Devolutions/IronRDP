//! The worker thread that runs the requests of one channel on a backend.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};

use ironrdp_rdptwain::TwainHandler;
use ironrdp_rdptwain::twain::{TwainRequest, TwainResponse};
use tracing::{debug, warn};

use crate::TwainResponder;

/// Runs requests in order on the worker thread.
pub(crate) trait Backend {
    /// Runs one request; `None` sends no response, as the Windows client does for some requests.
    fn run(&mut self, request: TwainRequest) -> Option<TwainResponse>;

    /// Called between requests, for work such as pumping window messages.
    fn idle(&mut self) {}
}

/// Interval at which the worker thread runs [`Backend::idle`] while no request arrives.
const IDLE_INTERVAL: Duration = Duration::from_millis(20);

/// A [`TwainHandler`] that runs requests on a worker thread and answers through a [`TwainResponder`].
pub(crate) struct WorkerHandler {
    requests: Option<Sender<(u32, TwainRequest)>>,
    stop: Arc<AtomicBool>,
}

impl WorkerHandler {
    pub(crate) fn spawn(
        responder: TwainResponder,
        backend: impl FnOnce(Arc<AtomicBool>) -> Box<dyn Backend> + Send + 'static,
    ) -> Self {
        let (requests, request_rx) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let spawned = std::thread::Builder::new()
            .name("ironrdp-twain".to_owned())
            .spawn(move || {
                let backend = backend(Arc::clone(&worker_stop));
                worker_loop(backend, &request_rx, &responder, &worker_stop);
            });
        match spawned {
            Ok(_) => Self {
                requests: Some(requests),
                stop,
            },
            Err(error) => {
                warn!(%error, "Failed to start the TWAIN worker thread");
                Self { requests: None, stop }
            }
        }
    }
}

impl TwainHandler for WorkerHandler {
    fn handle_request(&mut self, channel_id: u32, request: TwainRequest) -> Option<TwainResponse> {
        let operation = request.operation();
        match &self.requests {
            Some(requests) if requests.send((channel_id, request)).is_ok() => None,
            _ => Some(TwainResponse::failure(operation)),
        }
    }
}

impl Drop for WorkerHandler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.requests.take();
    }
}

fn worker_loop(
    mut backend: Box<dyn Backend>,
    requests: &Receiver<(u32, TwainRequest)>,
    responder: &TwainResponder,
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::Acquire) {
        match requests.recv_timeout(IDLE_INTERVAL) {
            Ok((channel_id, request)) => {
                let operation = request.operation();
                let msg = request.msg;
                match backend.run(request) {
                    Some(response) if !stop.load(Ordering::Acquire) => responder(channel_id, response),
                    Some(_) => {}
                    None => debug!(?operation, msg, "Sending no response to a TWAIN request"),
                }
            }
            Err(RecvTimeoutError::Timeout) => backend.idle(),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    debug!("TWAIN worker stopped");
}
