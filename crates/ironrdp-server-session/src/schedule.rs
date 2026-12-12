//! The periodic work of a server connection, and when it is next due.
//!
//! The stage reads no clock: The driver passes the current instant in and asks [`ServerActiveStage::poll_timeout`]
//! when to call [`ServerActiveStage::handle_timeout`] next, as `ironrdp-rdpeudp` does for its connection.
//!
//! [`ServerActiveStage::poll_timeout`]: crate::ServerActiveStage::poll_timeout
//! [`ServerActiveStage::handle_timeout`]: crate::ServerActiveStage::handle_timeout

use core::time::Duration;

use ironrdp_core::MonotonicInstant;

use crate::heartbeat::{HeartbeatConfig, HeartbeatGate};

/// The periodic work a connection runs, set when the driver starts its loop.
///
/// Build one with [`Default`] and the `with_` methods for the timers it should run: A timer left out runs nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TimerConfig {
    /// Server Heartbeat PDUs ([MS-RDPBCGR] 2.2.16.1 Server Heartbeat PDU), sent while the connection is otherwise idle.
    ///
    /// Nothing runs when the client did not advertise heartbeat support.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub heartbeat: Option<HeartbeatConfig>,
    /// How often the Auto-Reconnect cookie ([MS-RDPBCGR] 2.2.4.2 Server Auto-Reconnect Packet) is due for rotation,
    /// which the stage reports as
    /// [`ServerActiveStageOutput::RotateAutoReconnectCookie`](crate::ServerActiveStageOutput::RotateAutoReconnectCookie).
    ///
    /// A period under one second counts as one second.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub cookie_rotation: Option<Duration>,
}

impl TimerConfig {
    /// Runs the heartbeat in `heartbeat`.
    #[must_use]
    pub fn with_heartbeat(mut self, heartbeat: HeartbeatConfig) -> Self {
        self.heartbeat = Some(heartbeat);
        self
    }

    /// Rotates the Auto-Reconnect cookie every `period`.
    #[must_use]
    pub fn with_cookie_rotation(mut self, period: Duration) -> Self {
        self.cookie_rotation = Some(period);
        self
    }
}

/// What the driver knows about its writes when it calls the stage.
///
/// The heartbeat is sent only when nothing else was, so the stage needs the driver's count of successful writes, and
/// it waits out a write that is still queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct LinkState {
    /// Successful writes to the client so far on this connection.
    pub writes: u64,
    /// Whether every queued write has reached the wire.
    pub queue_idle: bool,
}

impl LinkState {
    /// The state of the driver's writes.
    pub fn new(writes: u64, queue_idle: bool) -> Self {
        Self { writes, queue_idle }
    }
}

/// What a timeout asks the stage to do.
#[derive(Debug, Default)]
pub(crate) struct Due {
    pub(crate) heartbeat: Option<HeartbeatConfig>,
    pub(crate) cookie: bool,
}

#[derive(Debug)]
struct HeartbeatTimer {
    config: HeartbeatConfig,
    period: Duration,
    due: MonotonicInstant,
    /// Whether the last tick fell while a write was queued, so that it was skipped.
    ///
    /// The timer keeps its deadline meanwhile, so a driver that never reports the queue drained still gets its next
    /// heartbeat.
    stalled: bool,
    gate: HeartbeatGate,
}

impl HeartbeatTimer {
    /// Starts a full idle period from `now`, counting only the writes made after `writes`.
    fn restart(&mut self, now: MonotonicInstant, writes: u64) {
        self.gate = HeartbeatGate::new(writes);
        self.due = now.saturating_add(self.period);
        self.stalled = false;
    }
}

#[derive(Debug)]
struct CookieTimer {
    period: Duration,
    due: MonotonicInstant,
}

/// The deadlines of one connection's periodic work.
#[derive(Debug, Default)]
pub(crate) struct Schedule {
    heartbeat: Option<HeartbeatTimer>,
    cookie: Option<CookieTimer>,
}

impl Schedule {
    /// Starts the timers in `config` from `now`, each first due one period later.
    ///
    /// Starting them again, as a driver does when its loop begins anew after a Deactivation-Reactivation Sequence,
    /// restarts the heartbeat, whose write counter belongs to the loop, and keeps the cookie rotation's deadline, which
    /// belongs to the connection.
    ///
    /// `heartbeat_supported` is whether the client advertised heartbeat support.
    pub(crate) fn start(
        &mut self,
        now: MonotonicInstant,
        link: LinkState,
        config: TimerConfig,
        heartbeat_supported: bool,
    ) {
        self.heartbeat = config.heartbeat.filter(|_| heartbeat_supported).map(|heartbeat| {
            // The Heartbeat PDU advertises the period, so it has to be the one the timer runs at.
            let heartbeat = HeartbeatConfig {
                period_secs: heartbeat.period_secs.max(1),
                ..heartbeat
            };
            let period = Duration::from_secs(u64::from(heartbeat.period_secs));
            HeartbeatTimer {
                config: heartbeat,
                period,
                due: now.saturating_add(period),
                stalled: false,
                gate: HeartbeatGate::new(link.writes),
            }
        });
        let running = self.cookie.take();
        self.cookie = config.cookie_rotation.map(|period| {
            let period = period.max(Duration::from_secs(1));
            match running {
                Some(timer) if timer.period == period => timer,
                _ => CookieTimer {
                    period,
                    due: now.saturating_add(period),
                },
            }
        });
    }

    /// The earliest instant the stage wants to be called, or `None` when no timer is waiting.
    pub(crate) fn poll_timeout(&self) -> Option<MonotonicInstant> {
        let heartbeat = self.heartbeat.as_ref().map(|timer| timer.due);
        let cookie = self.cookie.as_ref().map(|timer| timer.due);
        heartbeat.into_iter().chain(cookie).min()
    }

    /// Runs every timer that is due at `now` and moves each one past `now`.
    ///
    /// INVARIANT: The next [`poll_timeout`](Self::poll_timeout) is `None` or later than `now`.
    pub(crate) fn expire(&mut self, now: MonotonicInstant, link: LinkState) -> Due {
        let mut due = Due::default();

        if let Some(timer) = self.heartbeat.as_mut()
            && timer.due <= now
        {
            if !link.queue_idle {
                // Skip the tick: A write that spans it is not an idle interval.
                timer.due = next_after(now, timer.due, timer.period);
                timer.stalled = true;
            } else if timer.stalled {
                // The queue drained without `note_queue_idle`, so the idle period starts at the first tick that finds
                // it idle.
                timer.restart(now, link.writes);
            } else {
                timer.due = next_after(now, timer.due, timer.period);
                if timer.gate.tick(link.writes) {
                    due.heartbeat = Some(timer.config);
                }
            }
        }

        if let Some(timer) = self.cookie.as_mut()
            && timer.due <= now
        {
            timer.due = next_after(now, timer.due, timer.period);
            due.cookie = true;
        }

        due
    }

    /// The driver's queue has drained: A heartbeat that was waiting for it starts a full idle period from `now`.
    pub(crate) fn note_queue_idle(&mut self, now: MonotonicInstant, writes: u64) {
        if let Some(timer) = self.heartbeat.as_mut()
            && timer.stalled
        {
            timer.restart(now, writes);
        }
    }
}

/// The first instant after `now` that is `at` plus a whole number of periods, so that ticks missed while the
/// driver was busy are skipped rather than run in a burst.
fn next_after(now: MonotonicInstant, at: MonotonicInstant, period: Duration) -> MonotonicInstant {
    let period_ms = u64::try_from(period.as_millis()).unwrap_or(u64::MAX).max(1);
    let missed = now.as_millis().saturating_sub(at.as_millis()) / period_ms;
    let periods = missed.saturating_add(1);
    MonotonicInstant::from_millis(at.as_millis().saturating_add(periods.saturating_mul(period_ms)))
}
