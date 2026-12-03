//! Time synchronization.
//!
//! A [`TimeBase`] follows a global time from a provider (gPTP, NTP, a gateway) using the local
//! monotonic clock in between updates:
//!
//! * a small difference is **slewed**: corrected linearly over a configurable window so the time
//!   never jumps and never runs backwards;
//! * a difference above the leap threshold is **stepped**: the time jumps and the
//!   [`Status::time_leap`] flag is raised until the next normal update;
//! * if no update arrives for `timeout`, [`Status::timeout`] is raised.
//!
//! [`provider`] has the time sources that feed it: the system clock and an SNTP client, plus an
//! SNTP server for handing a synchronized time on to other machines.

pub mod provider;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use ap_core::Clock;

/// Why the time cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeError {
    /// No update has been received yet.
    NotSynchronized,
}

impl fmt::Display for TimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("time base has not been synchronized yet")
    }
}

impl std::error::Error for TimeError {}

/// Tuning parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Differences up to this size are slewed, larger ones stepped.
    pub leap_threshold: Duration,
    /// Time over which a slewed correction is applied.
    pub slew_window: Duration,
    /// Time without an update after which the base is flagged as timed out.
    pub timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            leap_threshold: Duration::from_millis(500),
            slew_window: Duration::from_secs(1),
            timeout: Duration::from_secs(5),
        }
    }
}

/// Status flags of a time base.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Status {
    /// At least one update was received.
    pub synchronized: bool,
    /// No update arrived within the configured timeout.
    pub timeout: bool,
    /// The last update stepped the time.
    pub time_leap: bool,
}

#[derive(Debug, Clone, Copy)]
struct Slew {
    start: Duration,
    delta_ns: i128,
}

/// A synchronized time base.
pub struct TimeBase {
    cfg: Config,
    clock: Arc<dyn Clock>,
    /// Global time (ns since the epoch) at local time `base_local`, before slew correction.
    base_global_ns: i128,
    base_local: Duration,
    slew: Option<Slew>,
    synchronized: bool,
    time_leap: bool,
    last_update: Option<(Duration, i128)>,
    rate_deviation: f64,
}

fn ns(d: Duration) -> i128 {
    i128::try_from(d.as_nanos()).unwrap_or(i128::MAX)
}

impl TimeBase {
    /// An unsynchronized time base.
    pub fn new(cfg: Config, clock: Arc<dyn Clock>) -> Self {
        Self {
            cfg,
            clock,
            base_global_ns: 0,
            base_local: Duration::ZERO,
            slew: None,
            synchronized: false,
            time_leap: false,
            last_update: None,
            rate_deviation: 0.0,
        }
    }

    fn correction_ns(&self, now: Duration) -> i128 {
        let Some(s) = self.slew else {
            return 0;
        };
        let window = ns(self.cfg.slew_window).max(1);
        let elapsed = ns(now.saturating_sub(s.start)).min(window);
        s.delta_ns * elapsed / window
    }

    fn current_ns(&self, now: Duration) -> i128 {
        self.base_global_ns + ns(now.saturating_sub(self.base_local)) + self.correction_ns(now)
    }

    /// The current global time as nanoseconds since the epoch.
    pub fn now_ns(&self) -> Result<i128, TimeError> {
        if !self.synchronized {
            return Err(TimeError::NotSynchronized);
        }
        Ok(self.current_ns(self.clock.now()))
    }

    /// The current global time as a duration since the epoch.
    pub fn now(&self) -> Result<Duration, TimeError> {
        let n = self.now_ns()?;
        Ok(Duration::from_nanos(
            u64::try_from(n.max(0)).unwrap_or(u64::MAX),
        ))
    }

    /// Provider side: the global time is now `global`.
    pub fn update(&mut self, global: Duration) {
        let now = self.clock.now();
        let new_ns = ns(global);
        let previous = self.last_update.replace((now, new_ns));
        if let Some((prev_local, prev_global)) = previous {
            let local_dt = ns(now.saturating_sub(prev_local));
            if local_dt > 0 {
                #[allow(clippy::cast_precision_loss)] // a rate needs no more than f64 precision
                {
                    self.rate_deviation = (new_ns - prev_global) as f64 / local_dt as f64 - 1.0;
                }
            }
        }

        if !self.synchronized {
            self.base_global_ns = new_ns;
            self.base_local = now;
            self.slew = None;
            self.synchronized = true;
            self.time_leap = false;
            return;
        }
        let current = self.current_ns(now);
        let delta = new_ns - current;
        // Re-base at the current reading so any slew in progress is folded in.
        self.base_global_ns = current;
        self.base_local = now;
        if delta.unsigned_abs() > self.cfg.leap_threshold.as_nanos() {
            self.base_global_ns = new_ns;
            self.slew = None;
            self.time_leap = true;
        } else {
            self.slew = Some(Slew {
                start: now,
                delta_ns: delta,
            });
            self.time_leap = false;
        }
    }

    /// Current status flags.
    #[must_use]
    pub fn status(&self) -> Status {
        let timeout = self
            .last_update
            .is_some_and(|(t, _)| self.clock.now().saturating_sub(t) >= self.cfg.timeout);
        Status {
            synchronized: self.synchronized,
            timeout,
            time_leap: self.time_leap,
        }
    }

    /// Relative rate difference between the provider's time and the local clock measured over the
    /// last two updates (0.0 means they agree).
    #[must_use]
    pub fn rate_deviation(&self) -> f64 {
        self.rate_deviation
    }
}

#[cfg(test)]
mod tests {
    use ap_core::ManualClock;

    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn base() -> (TimeBase, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        (TimeBase::new(Config::default(), clock.clone()), clock)
    }

    #[test]
    fn unsynchronized_until_the_first_update() {
        let (tb, _) = base();
        assert_eq!(tb.now(), Err(TimeError::NotSynchronized));
        assert!(!tb.status().synchronized);
    }

    #[test]
    fn follows_the_local_clock_between_updates() {
        let (mut tb, clock) = base();
        tb.update(Duration::from_secs(1000));
        clock.advance(MS(250));
        assert_eq!(tb.now().unwrap(), Duration::from_secs(1000) + MS(250));
        assert!(tb.status().synchronized);
    }

    #[test]
    fn small_offsets_are_slewed_linearly() {
        let (mut tb, clock) = base();
        tb.update(Duration::from_secs(1000));
        clock.advance(MS(1000));
        // Provider says it is 200 ms later than we think.
        tb.update(Duration::from_secs(1001) + MS(200));
        assert_eq!(tb.now().unwrap(), Duration::from_secs(1001)); // no jump
        clock.advance(MS(500));
        assert_eq!(
            tb.now().unwrap(),
            Duration::from_secs(1001) + MS(500) + MS(100)
        );
        clock.advance(MS(500));
        assert_eq!(tb.now().unwrap(), Duration::from_secs(1002) + MS(200)); // fully corrected
        clock.advance(MS(500));
        assert_eq!(tb.now().unwrap(), Duration::from_secs(1002) + MS(700)); // correction stays
        assert!(!tb.status().time_leap);
    }

    #[test]
    fn negative_offsets_slew_without_going_backwards() {
        let (mut tb, clock) = base();
        tb.update(Duration::from_secs(1000));
        clock.advance(MS(1000));
        tb.update(Duration::from_millis(1_000_800)); // 1000.8 s: we are 200 ms ahead
        let mut last = tb.now().unwrap();
        for _ in 0..20 {
            clock.advance(MS(50));
            let t = tb.now().unwrap();
            assert!(t >= last, "time went backwards");
            last = t;
        }
    }

    #[test]
    fn large_offsets_step_and_flag_a_leap() {
        let (mut tb, clock) = base();
        tb.update(Duration::from_secs(1000));
        clock.advance(MS(100));
        tb.update(Duration::from_secs(2000));
        assert_eq!(tb.now().unwrap(), Duration::from_secs(2000));
        assert!(tb.status().time_leap);
        // The next ordinary update clears the flag.
        clock.advance(MS(100));
        tb.update(Duration::from_secs(2000) + MS(100));
        assert!(!tb.status().time_leap);
    }

    #[test]
    fn timeout_is_detected_and_cleared_by_an_update() {
        let (mut tb, clock) = base();
        assert!(!tb.status().timeout);
        tb.update(Duration::from_secs(1));
        clock.advance(MS(4900));
        assert!(!tb.status().timeout);
        clock.advance(MS(100));
        assert!(tb.status().timeout);
        tb.update(Duration::from_secs(7));
        assert!(!tb.status().timeout);
    }

    #[test]
    fn rate_deviation_reflects_a_fast_provider() {
        let (mut tb, clock) = base();
        tb.update(Duration::from_secs(1000));
        clock.advance(Duration::from_secs(10));
        tb.update(Duration::from_secs(1000) + Duration::from_secs(10) + MS(10)); // +1 ms/s
        assert!((tb.rate_deviation() - 0.001).abs() < 1e-9);
    }

    #[test]
    fn overlapping_slews_fold_together() {
        let (mut tb, clock) = base();
        tb.update(Duration::from_secs(100));
        clock.advance(MS(100));
        tb.update(Duration::from_secs(100) + MS(100) + MS(100)); // +100 ms
        clock.advance(MS(500)); // halfway: +50 ms applied
        let mid = tb.now().unwrap();
        assert_eq!(mid, Duration::from_secs(100) + MS(600) + MS(50));
        tb.update(mid); // provider agrees with our current reading exactly: delta 0
        clock.advance(MS(500));
        assert_eq!(tb.now().unwrap(), mid + MS(500));
    }
}
