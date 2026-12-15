//! Client heartbeat policy.
//!
//! The client sends an HTTP GET to the heartbeat URI the rendezvous service returns, once per interval, and reacts to
//! the status code.
//! The caller performs the requests; this module decides what follows each one.
//! See [`PROTOCOL.md`] for the endpoint contract.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#client-heartbeat

/// What the caller does after a heartbeat request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeartbeatAction {
    /// Send the next heartbeat after this many milliseconds.
    Wait { ms: u64 },
    /// Refresh the token, then send the next heartbeat after this many milliseconds.
    RefreshToken { ms: u64 },
    /// Stop sending heartbeats; the session continues.
    Stop,
    /// Stop sending heartbeats and disconnect the session.
    Disconnect,
}

/// Heartbeat scheduling state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatPolicy {
    interval_ms: u64,
}

impl HeartbeatPolicy {
    /// Returns `None`, meaning no heartbeat, when the URI is empty or the interval is 0.
    pub fn new(uri: &str, interval_ms: u64) -> Option<Self> {
        (!uri.is_empty() && 0 < interval_ms).then_some(Self { interval_ms })
    }

    /// Current interval, which a 429 response can change.
    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }

    /// Decides what follows a heartbeat response.
    ///
    /// `retry_after_ms` is the parsed `Retry-After` header, `backoff_ms` the delay after a server error, and
    /// `can_disconnect` whether the session registered a disconnect callback.
    pub fn on_response(
        &mut self,
        status: u16,
        retry_after_ms: Option<u64>,
        backoff_ms: u64,
        can_disconnect: bool,
    ) -> HeartbeatAction {
        match status {
            200..=299 => HeartbeatAction::Wait { ms: self.interval_ms },
            401 => HeartbeatAction::RefreshToken { ms: self.interval_ms },
            403 if can_disconnect => HeartbeatAction::Disconnect,
            403 | 404 => HeartbeatAction::Stop,
            429 => {
                if let Some(retry_after_ms) = retry_after_ms.filter(|ms| 0 < *ms) {
                    self.interval_ms = retry_after_ms;
                }
                HeartbeatAction::Wait { ms: self.interval_ms }
            }
            500.. => HeartbeatAction::Wait { ms: backoff_ms },
            _ => HeartbeatAction::Wait { ms: self.interval_ms },
        }
    }

    /// Decides what follows a request that failed below HTTP: retry after the interval.
    pub fn on_transport_error(&self) -> HeartbeatAction {
        HeartbeatAction::Wait { ms: self.interval_ms }
    }
}
