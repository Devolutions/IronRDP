#![cfg_attr(
    not(feature = "__test"),
    expect(
        unreachable_pub,
        reason = "only the shared integration tests can name the retry policy"
    )
)]

use core::time::Duration;
use std::time::Instant;

/// Retry quickly after an active device disconnects, then once a second.
/// A device that never opened starts at the normal cadence.
#[derive(Default)]
pub struct DeviceRetry {
    disconnected_at: Option<Instant>,
    reported: bool,
}

impl DeviceRetry {
    /// Start a new retry window when an active stream closes.
    pub fn after_disconnect(now: Instant) -> Self {
        Self {
            disconnected_at: Some(now),
            reported: false,
        }
    }

    /// Report the first error and return the delay until this stream should retry.
    pub fn failed(&mut self, now: Instant, report: impl FnOnce()) -> Duration {
        if !self.reported {
            report();
            self.reported = true;
        }

        match self.disconnected_at.map(|at| now.saturating_duration_since(at)) {
            Some(age) if age < Duration::from_millis(500) => Duration::from_millis(100),
            Some(age) if age < Duration::from_secs(2) => Duration::from_millis(250),
            _ => Duration::from_secs(1),
        }
    }
}
