//! Presentation clock.

use std::time::Instant;

/// Media time in 100-nanosecond units, the unit of TSMF sample times.
pub type MediaTime = i64;

/// Number of [`MediaTime`] units in a second.
pub const TICKS_PER_SECOND: MediaTime = 10_000_000;

/// Maps wall-clock time to media time for one presentation.
///
/// The clock holds a media position while it is paused and advances it at the playback rate while it runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MediaClock {
    /// Media time at `anchor`, or the held position while paused.
    position: MediaTime,
    /// When the clock was last started or re-anchored, or `None` while paused.
    anchor: Option<Instant>,
    rate: f64,
}

impl Default for MediaClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaClock {
    /// Creates a paused clock at position 0 with rate 1.
    pub fn new() -> Self {
        Self {
            position: 0,
            anchor: None,
            rate: 1.0,
        }
    }

    /// Returns the media time at `now`.
    pub fn time(&self, now: Instant) -> MediaTime {
        match self.anchor {
            None => self.position,
            Some(anchor) => {
                let elapsed = now.saturating_duration_since(anchor).as_secs_f64() * self.rate;
                #[expect(clippy::as_conversions, reason = "float to integer casts saturate")]
                #[expect(clippy::cast_possible_truncation, reason = "sub-tick precision is not needed")]
                let elapsed = (elapsed * TICKS_PER_SECOND as f64) as MediaTime;
                self.position.saturating_add(elapsed)
            }
        }
    }

    /// Returns whether the clock runs.
    pub fn is_running(&self) -> bool {
        self.anchor.is_some()
    }

    /// Returns the playback rate.
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Starts the clock at `now`, from `position` when given and otherwise from where it is.
    pub fn start(&mut self, position: Option<MediaTime>, now: Instant) {
        self.position = position.unwrap_or_else(|| self.time(now));
        self.anchor = Some(now);
    }

    /// Holds the clock at its position at `now`.
    pub fn pause(&mut self, now: Instant) {
        self.position = self.time(now);
        self.anchor = None;
    }

    /// Moves a paused or running clock to `position` without changing whether it runs.
    pub fn seek(&mut self, position: MediaTime, now: Instant) {
        self.position = position;
        if self.anchor.is_some() {
            self.anchor = Some(now);
        }
    }

    /// Changes the playback rate from `now` on; a rate that is not positive pauses the clock.
    pub fn set_rate(&mut self, rate: f64, now: Instant) {
        if rate.is_nan() || rate <= 0.0 {
            self.pause(now);
            return;
        }
        self.position = self.time(now);
        if self.anchor.is_some() {
            self.anchor = Some(now);
        }
        self.rate = rate;
    }

    /// Returns when the clock reaches `target`, or `None` when it is paused or past it.
    pub fn instant_of(&self, target: MediaTime, now: Instant) -> Option<Instant> {
        self.anchor?;
        let ahead = target.saturating_sub(self.time(now));
        if ahead <= 0 {
            return Some(now);
        }
        #[expect(clippy::as_conversions, reason = "an i64 tick count fits a f64 closely enough")]
        #[expect(clippy::cast_precision_loss, reason = "sub-tick precision is not needed")]
        let seconds = ahead as f64 / TICKS_PER_SECOND as f64 / self.rate;
        now.checked_add(core::time::Duration::try_from_secs_f64(seconds).ok()?)
    }
}
