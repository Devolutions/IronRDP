#![cfg_attr(
    not(feature = "__test"),
    expect(
        unreachable_pub,
        reason = "only the integration tests name the stream worker directly"
    )
)]

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::mpsc::SyncSender;
use std::thread::{self, JoinHandle};
use std::time::Instant;

/// Wake a worker even if the selected device is absent and it is waiting to retry.
pub fn stop(ended: &AtomicBool, handle: JoinHandle<()>) -> thread::Result<()> {
    ended.store(true, Ordering::Release);
    handle.thread().unpark();
    handle.join()
}

/// Capture reports its first open through `ready` and ends on failure.
/// Playback waits for the first available device.
pub fn run<S, E>(
    ready: Option<SyncSender<Result<(), E>>>,
    stopped: impl Fn() -> bool,
    open: impl FnMut() -> Result<S, E>,
    watch: impl FnMut(S),
    report: impl FnMut(E),
) {
    run_with_timer(ready, stopped, open, watch, report, Instant::now, thread::park_timeout);
}

pub fn run_with_timer<S, E>(
    mut ready: Option<SyncSender<Result<(), E>>>,
    stopped: impl Fn() -> bool,
    mut open: impl FnMut() -> Result<S, E>,
    mut watch: impl FnMut(S),
    mut report: impl FnMut(E),
    now: impl Fn() -> Instant,
    mut wait: impl FnMut(Duration),
) {
    let mut disconnected_at = None;
    let mut reported = false;
    while !stopped() {
        match open() {
            Ok(stream) => {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Ok(()));
                }
                watch(stream);
                // Start the short retry window only after the active stream has been dropped.
                disconnected_at = Some(now());
                reported = false;
            }
            Err(error) => {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(error));
                    return;
                }
                if !reported {
                    report(error);
                    reported = true;
                }
                let delay = match disconnected_at.map(|at| now().saturating_duration_since(at)) {
                    Some(age) if age < Duration::from_millis(500) => Duration::from_millis(100),
                    Some(age) if age < Duration::from_secs(2) => Duration::from_millis(250),
                    _ => Duration::from_secs(1),
                };
                wait(delay);
            }
        }
    }
}
