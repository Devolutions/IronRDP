//! The bound on the requests of one channel that wait for its worker thread.
//!
//! The worker thread runs one request at a time, and `MSG_ENABLEDS` holds it for as long as the data source shows
//! its user interface. A server normally waits for each response, but nothing in the channel stops one that does not,
//! so the bound keeps such a server from queuing requests without limit.

use std::sync::{Mutex, PoisonError};

/// Most requests one channel may have waiting for its worker thread.
pub const MAX_PENDING_REQUESTS: usize = 64;

/// Most encoded request bytes one channel may have waiting for its worker thread.
pub const MAX_PENDING_BYTES: usize = 64 * 1024 * 1024;

/// Counts the requests, and their bytes, that wait for a worker thread.
#[derive(Debug, Default)]
pub struct PendingRequests {
    /// The number of waiting requests and their total size in bytes.
    waiting: Mutex<(usize, usize)>,
}

impl PendingRequests {
    /// Admits a request of `size` bytes, or returns `false` when it would take the waiting requests past
    /// [`MAX_PENDING_REQUESTS`] or [`MAX_PENDING_BYTES`].
    pub fn try_admit(&self, size: usize) -> bool {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        let (count, bytes) = *waiting;
        match bytes.checked_add(size) {
            Some(total) if count < MAX_PENDING_REQUESTS && total <= MAX_PENDING_BYTES => {
                *waiting = (count + 1, total);
                true
            }
            _ => false,
        }
    }

    /// Releases an admitted request of `size` bytes, once the worker thread takes it or it could not be queued.
    pub fn release(&self, size: usize) {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        let (count, bytes) = *waiting;
        *waiting = (count.saturating_sub(1), bytes.saturating_sub(size));
    }
}
