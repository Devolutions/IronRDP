use core::cell::Cell;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::{Arc, mpsc};
use std::time::Instant;

use ironrdp_rdpsnd_native::{run_audio_worker, run_audio_worker_with_timer, stop_audio_worker};

// oracle: mutant polling rapidly before the first playback device has ever opened.
#[test]
fn a_device_that_never_opened_keeps_its_one_second_interval() {
    let attempts = Cell::new(0);
    let mut warnings = 0;
    let mut waits = Vec::new();
    run_audio_worker_with_timer(
        None,
        || attempts.get() == 4,
        || {
            attempts.set(attempts.get() + 1);
            Err::<(), _>("absent")
        },
        |_| unreachable!("no stream opened"),
        |_| warnings += 1,
        Instant::now,
        |delay| waits.push(delay),
    );
    assert_eq!(waits, [Duration::from_secs(1); 4]);
    assert_eq!(warnings, 1);
}

// oracle: mutant restarting the fast window on failure or failing to rearm it after a second disconnect.
#[test]
fn each_disconnect_gets_a_bounded_fast_retry_window_and_one_warning() {
    let (ready, result) = mpsc::sync_channel(1);
    let start = Instant::now();
    let now = Cell::new(start);
    let mut warnings = Vec::new();
    let mut waits = Vec::new();
    let mut closed = Vec::new();
    let step = Cell::new(0);
    let ages = [0, 499, 500, 1999, 2000, 7000];
    let mut events = [0, 10].into_iter().flat_map(|outage| {
        let lost = start + Duration::from_secs(outage);
        core::iter::once((lost, Ok(outage))).chain(
            ages.into_iter()
                .map(move |age| (lost + Duration::from_millis(age), Err(outage))),
        )
    });
    run_audio_worker_with_timer(
        Some(ready),
        || step.get() == 2 * (ages.len() + 1),
        || {
            let (when, opened) = events.next().unwrap();
            now.set(when);
            step.set(step.get() + 1);
            opened
        },
        |stream| closed.push(stream),
        |error| warnings.push(error),
        || now.get(),
        |delay| waits.push(delay.as_millis()),
    );
    assert_eq!(result.recv().unwrap(), Ok(()));
    assert_eq!(closed, [0, 10]);
    assert_eq!(warnings, [0, 10]);
    assert_eq!(waits, [100, 100, 250, 250, 1000, 1000].repeat(2));
}

// oracle: mutant hiding the first capture open failure behind playback retries.
#[test]
fn capture_reports_a_missing_device_without_retrying_the_first_open() {
    let (ready, result) = mpsc::sync_channel(1);
    let attempts = Cell::new(0);
    run_audio_worker_with_timer(
        Some(ready),
        || attempts.get() == 2,
        || {
            attempts.set(attempts.get() + 1);
            Err::<(), _>("absent")
        },
        |_| unreachable!("no stream opened"),
        |_| unreachable!("the initial error goes to the caller"),
        Instant::now,
        |_| unreachable!("initial capture failure is terminal"),
    );
    assert_eq!(result.recv().unwrap(), Err("absent"));
    assert_eq!(attempts.get(), 1);
}

// oracle: mutant sleeping for the whole retry interval or joining before waking the worker.
#[test]
fn closing_a_missing_playback_device_interrupts_the_retry_wait() {
    let ended = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ended);
    let (sender, waiting) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        run_audio_worker(
            None,
            || flag.load(Ordering::Acquire),
            || Err::<(), _>("absent"),
            |_| unreachable!("no stream opened"),
            |_| sender.send(()).unwrap(),
        );
    });
    waiting
        .recv_timeout(Duration::from_secs(5))
        .expect("the first open failed");
    let start = Instant::now();
    stop_audio_worker(&ended, worker).unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "the worker waited for the retry deadline"
    );
}
