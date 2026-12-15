//! The worker thread that runs the requests of one channel on a backend.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

use ironrdp_core::Encode as _;
use ironrdp_rdptwain::TwainHandler;
use ironrdp_rdptwain::twain::{TwainRequest, TwainResponse};
use tracing::{debug, warn};

use crate::TwainResponder;
use crate::pending::PendingRequests;

/// A request queued for the worker thread, with the channel that sent it and the size it was admitted with.
type Queued = (u32, TwainRequest, usize);

/// Runs requests in order on the worker thread.
pub(crate) trait Backend {
    /// Runs one request; `None` sends no response, as the Windows client does for some requests.
    fn run(&mut self, request: TwainRequest) -> Option<TwainResponse>;

    /// Called between requests, for work such as pumping window messages.
    fn idle(&mut self) {}
}

/// The request to stop a worker thread: backends check it between steps, and wait on its event while they block.
pub(crate) struct StopSignal {
    requested: AtomicBool,
    /// A manual-reset event, set once stopping is requested.
    event: HANDLE,
}

// SAFETY: an event handle may be used and closed from any thread; `event` is only waited on and set.
unsafe impl Send for StopSignal {}
// SAFETY: as above; `requested` is atomic.
unsafe impl Sync for StopSignal {}

impl StopSignal {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: an unnamed manual-reset event with default security, initially not set.
        let event = unsafe { CreateEventW(None, true, false, None) }?;
        Ok(Self {
            requested: AtomicBool::new(false),
            event,
        })
    }

    fn request(&self) {
        self.requested.store(true, Ordering::Release);
        // SAFETY: `event` is an open event handle until `self` drops.
        if let Err(error) = unsafe { SetEvent(self.event) } {
            warn!(%error, "Failed to signal the TWAIN worker to stop");
        }
    }

    /// Whether stopping was requested.
    pub(crate) fn is_requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    /// The event that is set once stopping is requested, to wait on with other handles.
    pub(crate) fn event(&self) -> HANDLE {
        self.event
    }
}

impl Drop for StopSignal {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed once.
        let _ = unsafe { CloseHandle(self.event) };
    }
}

/// Interval at which the worker thread runs [`Backend::idle`] while no request arrives.
const IDLE_INTERVAL: Duration = Duration::from_millis(20);

/// A [`TwainHandler`] that runs requests on a worker thread and answers through a [`TwainResponder`].
pub(crate) struct WorkerHandler {
    requests: Option<Sender<Queued>>,
    /// Bounds the requests waiting behind one the backend is still running, such as `MSG_ENABLEDS`.
    pending: Arc<PendingRequests>,
    stop: Option<Arc<StopSignal>>,
}

impl WorkerHandler {
    pub(crate) fn spawn(
        responder: TwainResponder,
        backend: impl FnOnce(Arc<StopSignal>) -> Box<dyn Backend> + Send + 'static,
    ) -> Self {
        let (requests, request_rx) = std::sync::mpsc::channel();
        let pending = Arc::new(PendingRequests::default());
        let stop = match StopSignal::new() {
            Ok(stop) => Arc::new(stop),
            Err(error) => {
                warn!(%error, "Failed to create the TWAIN worker stop event");
                return Self {
                    requests: None,
                    pending,
                    stop: None,
                };
            }
        };
        let worker_stop = Arc::clone(&stop);
        let worker_pending = Arc::clone(&pending);
        let spawned = std::thread::Builder::new()
            .name("ironrdp-twain".to_owned())
            .spawn(move || {
                let backend = backend(Arc::clone(&worker_stop));
                worker_loop(backend, &request_rx, &worker_pending, &responder, &worker_stop);
            });
        match spawned {
            Ok(_) => Self {
                requests: Some(requests),
                pending,
                stop: Some(stop),
            },
            Err(error) => {
                warn!(%error, "Failed to start the TWAIN worker thread");
                Self {
                    requests: None,
                    pending,
                    stop: None,
                }
            }
        }
    }
}

impl TwainHandler for WorkerHandler {
    fn handle_request(&mut self, channel_id: u32, request: TwainRequest) -> Option<TwainResponse> {
        let operation = request.operation();
        let Some(requests) = &self.requests else {
            return Some(TwainResponse::failure(operation));
        };
        let size = request.size();
        if !self.pending.try_admit(size) {
            warn!(
                ?operation,
                size, "Refusing a TWAIN request: too many requests wait for the data source"
            );
            return Some(TwainResponse::failure(operation));
        }
        if requests.send((channel_id, request, size)).is_ok() {
            None
        } else {
            self.pending.release(size);
            Some(TwainResponse::failure(operation))
        }
    }
}

impl Drop for WorkerHandler {
    fn drop(&mut self) {
        // Setting the event also interrupts a backend that waits on it, such as a pending proxy pipe read.
        if let Some(stop) = &self.stop {
            stop.request();
        }
        self.requests.take();
    }
}

fn worker_loop(
    mut backend: Box<dyn Backend>,
    requests: &Receiver<Queued>,
    pending: &PendingRequests,
    responder: &TwainResponder,
    stop: &StopSignal,
) {
    while !stop.is_requested() {
        match requests.recv_timeout(IDLE_INTERVAL) {
            Ok((channel_id, request, size)) => {
                pending.release(size);
                let operation = request.operation();
                let msg = request.msg;
                match backend.run(request) {
                    Some(response) if !stop.is_requested() => responder(channel_id, response),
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
