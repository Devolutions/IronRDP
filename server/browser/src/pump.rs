//! Wakes the browser thread when CEF asks for its message loop to run or the RDP side queues a command, so the thread
//! sleeps while nothing happens and reacts at once when something does.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Pump {
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Default)]
struct State {
    woken: bool,
    /// When CEF asked for its message loop to run next.
    due: Option<Instant>,
}

impl Pump {
    /// Wakes the browser thread now.
    pub fn wake(&self) {
        self.state.lock().expect("pump poisoned").woken = true;
        self.wake.notify_one();
    }

    /// Handles CEF's `OnScheduleMessagePumpWork`, which replaces any earlier request.
    pub fn schedule(&self, delay_ms: i64) {
        let mut state = self.state.lock().expect("pump poisoned");
        if delay_ms <= 0 {
            state.woken = true;
            state.due = None;
        } else {
            state.due = Some(Instant::now() + Duration::from_millis(delay_ms.unsigned_abs()));
        }
        drop(state);
        self.wake.notify_one();
    }

    /// Sleeps until woken, until CEF's requested work is due, or at most `max`.
    pub fn wait(&self, max: Duration) {
        let deadline = Instant::now() + max;
        let mut state = self.state.lock().expect("pump poisoned");
        loop {
            let now = Instant::now();
            let until = state.due.map_or(deadline, |due| due.min(deadline));
            if state.woken || until <= now {
                break;
            }
            state = self.wake.wait_timeout(state, until - now).expect("pump poisoned").0;
        }
        state.woken = false;
        // The caller runs CEF's message loop next, which does whatever work is due.
        if state.due.is_some_and(|due| due <= Instant::now()) {
            state.due = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn wakes_on_request_on_schedule_and_on_timeout() {
        let pump = Arc::new(Pump::default());
        let start = Instant::now();
        pump.wait(Duration::from_millis(20));
        assert!(Duration::from_millis(20) <= start.elapsed());

        pump.wake();
        let start = Instant::now();
        pump.wait(Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_secs(1));

        pump.schedule(10);
        let start = Instant::now();
        pump.wait(Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_secs(1));

        let waker = Arc::clone(&pump);
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            waker.schedule(0);
        });
        let start = Instant::now();
        pump.wait(Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_secs(1));
        thread.join().unwrap();
    }
}
