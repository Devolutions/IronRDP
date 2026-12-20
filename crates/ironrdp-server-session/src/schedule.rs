//! The timed work of a server connection, and when it is next due.
//!
//! The stage reads no clock: The driver passes the current instant in and asks [`ServerActiveStage::poll_timeout`]
//! when to call [`ServerActiveStage::handle_timeout`] next, as `ironrdp-rdpeudp` does for its connection.
//!
//! [`ServerActiveStage::poll_timeout`]: crate::ServerActiveStage::poll_timeout
//! [`ServerActiveStage::handle_timeout`]: crate::ServerActiveStage::handle_timeout

use core::time::Duration;

use ironrdp_core::MonotonicInstant;
use ironrdp_pdu::geometry::{InclusiveRectangle, Rectangle as _};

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
    /// The least time from one redraw the client asks for to the next, as
    /// [`ServerActiveStageOutput::Redraw`](crate::ServerActiveStageOutput::Redraw) reports them.
    ///
    /// Requests are Refresh Rect PDUs ([MS-RDPBCGR] 2.2.11.2.1 Refresh Rect PDU Data) and Suppress Output PDUs
    /// ([MS-RDPBCGR] 2.2.11.3.1 Suppress Output PDU Data) that resume display updates for an area, so a resume can
    /// wait up to one interval too.
    /// A request inside the interval waits for its end, joined with any others into the rectangle that bounds them,
    /// and comes from [`ServerActiveStage::handle_timeout`](crate::ServerActiveStage::handle_timeout) once the queue
    /// is idle, or one more interval later whatever the queue holds.
    /// A request after it is reported at once, even while a write is queued: The interval bounds how often the stage
    /// redraws, and only a request it holds back waits for the queue.
    /// A Suppress Output PDU that stops display updates drops a waiting request.
    /// Without it, the stage reports each request at once.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub redraw_interval: Option<Duration>,
    /// How often the server probes the round-trip time of the connection.
    /// Each probe is the Auto-Detect requests that
    /// [`ServerActiveStage::drive_autodetect`](crate::ServerActiveStage::drive_autodetect) encodes, which
    /// [`ServerActiveStage::handle_timeout`](crate::ServerActiveStage::handle_timeout) returns as
    /// [`ServerActiveStageOutput::ResponseFrame`](crate::ServerActiveStageOutput::ResponseFrame)s.
    ///
    /// The server sends these for as long as the connection lasts ([MS-RDPBCGR] 1.3.9 Connect-Time and Continuous
    /// Network Characteristics Detection).
    /// Nothing runs when the stage has auto-detect off, or no message channel to send the requests on
    /// ([MS-RDPBCGR] 2.2.14.3 Server Auto-Detect Request PDU).
    /// A tick that falls while a write is queued is skipped, as the heartbeat's is, so a client that stops reading is
    /// not sent a burst of probes, and the round trip a probe times doesn't include the wait in the queue.
    /// The probes count as traffic for the heartbeat, so a period shorter than the heartbeat's leaves it no idle
    /// interval.
    /// A period of zero counts as one millisecond.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub rtt_probe_interval: Option<Duration>,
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

    /// Spaces the redraws the client asks for by at least `interval`.
    #[must_use]
    pub fn with_redraw_interval(mut self, interval: Duration) -> Self {
        self.redraw_interval = Some(interval);
        self
    }

    /// Probes the round-trip time every `interval`.
    #[must_use]
    pub fn with_rtt_probe_interval(mut self, interval: Duration) -> Self {
        self.rtt_probe_interval = Some(interval);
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
    pub(crate) rtt_probe: bool,
    pub(crate) redraw: Option<InclusiveRectangle>,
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

#[derive(Debug)]
struct RttProbeTimer {
    period: Duration,
    due: MonotonicInstant,
}

/// Spaces the redraws the client asks for.
#[derive(Debug, Default)]
struct RedrawPacer {
    interval: Duration,
    /// When the last redraw was reported.
    last: Option<MonotonicInstant>,
    /// The area that waits, and when it is next due.
    pending: Option<(InclusiveRectangle, MonotonicInstant)>,
    /// Whether the waiting area came due while a write was queued, so its next deadline delivers it whatever the queue
    /// holds.
    stalled: bool,
}

/// The deadlines of one connection's timed work.
#[derive(Debug, Default)]
pub(crate) struct Schedule {
    heartbeat: Option<HeartbeatTimer>,
    cookie: Option<CookieTimer>,
    rtt_probe: Option<RttProbeTimer>,
    redraw: Option<RedrawPacer>,
}

impl Schedule {
    /// Starts the timers in `config` from `now`, each first due one period later.
    ///
    /// Starting them again, as a driver does when its loop begins anew after a Deactivation-Reactivation Sequence,
    /// restarts the heartbeat, whose write counter belongs to the loop, and keeps the deadlines of the cookie rotation
    /// and the RTT probes, and the redraw pacing, which belong to the connection.
    /// A redraw that waits keeps its deadline, so a new interval applies from the next request on, and a `config`
    /// without a redraw interval drops it.
    ///
    /// `heartbeat_supported` is whether the client advertised heartbeat support, and `autodetect_active` whether the
    /// stage can send Auto-Detect requests.
    pub(crate) fn start(
        &mut self,
        now: MonotonicInstant,
        link: LinkState,
        config: TimerConfig,
        heartbeat_supported: bool,
        autodetect_active: bool,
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
        let running = self.rtt_probe.take();
        self.rtt_probe = config.rtt_probe_interval.filter(|_| autodetect_active).map(|period| {
            let period = period.max(Duration::from_millis(1));
            match running {
                Some(timer) if timer.period == period => timer,
                _ => RttProbeTimer {
                    period,
                    due: now.saturating_add(period),
                },
            }
        });
        let running = self.redraw.take();
        self.redraw = config.redraw_interval.map(|interval| RedrawPacer {
            interval,
            ..running.unwrap_or_default()
        });
    }

    /// The earliest instant the stage wants to be called, or `None` when no timer is waiting.
    pub(crate) fn poll_timeout(&self) -> Option<MonotonicInstant> {
        let heartbeat = self.heartbeat.as_ref().map(|timer| timer.due);
        let cookie = self.cookie.as_ref().map(|timer| timer.due);
        let rtt_probe = self.rtt_probe.as_ref().map(|timer| timer.due);
        let redraw = self
            .redraw
            .as_ref()
            .and_then(|pacer| pacer.pending.as_ref())
            .map(|(_, due)| *due);
        heartbeat.into_iter().chain(cookie).chain(rtt_probe).chain(redraw).min()
    }

    /// Runs every timer that is due at `now` and moves each one past `now`.
    ///
    /// INVARIANT: The next [`poll_timeout`](Self::poll_timeout) is `None` or later than `now`, until a
    /// [`note_queue_idle`](Self::note_queue_idle) sets a waiting redraw due at its own `now`.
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

        if let Some(timer) = self.rtt_probe.as_mut()
            && timer.due <= now
        {
            timer.due = next_after(now, timer.due, timer.period);
            // Skip the tick while a write is queued: The requests would wait behind it, and the round trip they time
            // would include that wait.
            due.rtt_probe = link.queue_idle;
        }

        if let Some(pacer) = self.redraw.as_mut()
            && let Some((_, at)) = pacer.pending.as_mut()
            && *at <= now
        {
            if link.queue_idle || pacer.stalled {
                pacer.stalled = false;
                pacer.last = Some(now);
                due.redraw = pacer.pending.take().map(|(area, _)| area);
            } else {
                // Wait for the queue to drain, which `note_queue_idle` reports, but no longer than one interval: A
                // queue that is rarely idle would otherwise put the redraw off for good.
                *at = now.saturating_add(pacer.interval);
                pacer.stalled = true;
            }
        }

        due
    }

    /// The client asked for `area` again at `now`: Returns the area to redraw now, or `None` when it waits.
    ///
    /// Without a redraw interval, every area is redrawn at once. With one, an area asked for inside the interval waits
    /// for its end, joined with any area already waiting, and a returned area takes a waiting one along.
    pub(crate) fn admit_redraw(
        &mut self,
        now: MonotonicInstant,
        area: InclusiveRectangle,
    ) -> Option<InclusiveRectangle> {
        let Some(pacer) = self.redraw.as_mut() else {
            return Some(area);
        };
        let (area, due) = match pacer.pending.take() {
            Some((waiting, due)) => (waiting.union(&area), Some(due)),
            None => (area, None),
        };
        match pacer.last.map(|last| last.saturating_add(pacer.interval)) {
            Some(end) if now < end => {
                pacer.pending = Some((area, due.unwrap_or(end)));
                None
            }
            _ => {
                pacer.stalled = false;
                pacer.last = Some(now);
                Some(area)
            }
        }
    }

    /// The client stopped display updates, so a waiting redraw is no longer wanted.
    pub(crate) fn drop_waiting_redraw(&mut self) {
        if let Some(pacer) = self.redraw.as_mut() {
            pacer.pending = None;
            pacer.stalled = false;
        }
    }

    /// The driver's queue has drained: A heartbeat that was waiting for it starts a full idle period from `now`, and a
    /// redraw that was waiting for it is due at `now`, for the driver's next [`expire`](Self::expire) to deliver.
    pub(crate) fn note_queue_idle(&mut self, now: MonotonicInstant, writes: u64) {
        if let Some(timer) = self.heartbeat.as_mut()
            && timer.stalled
        {
            timer.restart(now, writes);
        }
        if let Some(pacer) = self.redraw.as_mut()
            && pacer.stalled
            && let Some((_, due)) = pacer.pending.as_mut()
        {
            *due = now;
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
