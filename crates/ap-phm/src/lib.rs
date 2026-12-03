//! Platform health management.
//!
//! A [`Supervisor`] watches checkpoints reported by applications and judges them against three
//! kinds of [`Supervision`]:
//!
//! * **Alive**: a checkpoint must be reported between `min` and `max` times per reference cycle.
//! * **Deadline**: the time between a start and an end checkpoint must lie within `[min, max]`.
//! * **Logical**: checkpoints must be reported in an order allowed by a transition graph.
//!
//! Each supervision tolerates a number of consecutive failed evaluations before it *expires*.
//! Expiry is latched until [`Supervisor::reset`] and triggers the recovery callback exactly once.
//! Time comes from an injected [`Clock`], so every rule is testable without sleeping.
//!
//! [`platform`] supervises other processes: they report checkpoints to the `ap-phm` daemon, which
//! forwards expired supervisions to state management.
//!
//! ```
//! use std::{sync::Arc, time::Duration};
//! use ap_core::ManualClock;
//! use ap_phm::{CheckpointId, Status, Supervision, Supervisor};
//!
//! let clock = Arc::new(ManualClock::new());
//! let mut phm = Supervisor::new(clock.clone());
//! let alive = phm.add("sensor_alive", Supervision::Alive {
//!     checkpoint: CheckpointId(1),
//!     cycle: Duration::from_millis(100),
//!     min: 1,
//!     max: 3,
//! }, 0);
//!
//! phm.report(CheckpointId(1));
//! clock.advance(Duration::from_millis(100));
//! phm.tick();
//! assert_eq!(phm.status(alive), Some(Status::Ok));
//!
//! clock.advance(Duration::from_millis(100)); // nothing reported in this cycle
//! phm.tick();
//! assert_eq!(phm.status(alive), Some(Status::Expired));
//! ```

pub mod platform;
pub mod service;

use std::sync::Arc;
use std::time::Duration;

use ap_core::Clock;

/// Identifies a checkpoint within an application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CheckpointId(pub u32);

/// Identifies a supervision registered with a [`Supervisor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SupervisionId(usize);

/// Health of one supervision, or of the whole system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    /// All evaluations passed.
    Ok,
    /// Recent evaluations failed but the tolerance is not exhausted.
    Failed,
    /// The tolerance was exhausted; latched until reset.
    Expired,
}

/// What a supervision checks.
#[derive(Debug, Clone)]
pub enum Supervision {
    /// Between `min` and `max` reports of `checkpoint` per `cycle`.
    Alive {
        /// Checkpoint that must be reported.
        checkpoint: CheckpointId,
        /// Length of the reference cycle.
        cycle: Duration,
        /// Minimum reports per cycle.
        min: u32,
        /// Maximum reports per cycle.
        max: u32,
    },
    /// `end` must follow `start` after at least `min` and at most `max`.
    Deadline {
        /// Starting checkpoint.
        start: CheckpointId,
        /// Ending checkpoint.
        end: CheckpointId,
        /// Shortest allowed duration.
        min: Duration,
        /// Longest allowed duration.
        max: Duration,
    },
    /// Checkpoints must follow the allowed transitions.
    Logical {
        /// The first checkpoint of a sequence.
        initial: CheckpointId,
        /// Allowed `(from, to)` pairs.
        transitions: Vec<(CheckpointId, CheckpointId)>,
    },
}

/// Information passed to the recovery callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expired {
    /// Name given when the supervision was added.
    pub name: String,
    /// Its id.
    pub id: SupervisionId,
}

#[derive(Debug)]
enum State {
    Alive { window_start: Duration, count: u32 },
    Deadline { started_at: Option<Duration> },
    Logical { current: Option<CheckpointId> },
}

type RecoveryCallback = Box<dyn FnMut(&Expired) + Send>;

/// Failure bookkeeping, kept apart from the supervision state so both can be borrowed at once.
struct Health {
    tolerance: u32,
    consecutive_failures: u32,
    status: Status,
}

struct Entry {
    name: String,
    spec: Supervision,
    state: State,
    health: Health,
}

impl Health {
    /// Records one evaluation. Returns `true` when this evaluation made the supervision expire.
    fn record(&mut self, passed: bool) -> bool {
        if self.status == Status::Expired {
            return false;
        }
        if passed {
            self.consecutive_failures = 0;
            self.status = Status::Ok;
            return false;
        }
        self.consecutive_failures += 1;
        if self.consecutive_failures > self.tolerance {
            self.status = Status::Expired;
            true
        } else {
            self.status = Status::Failed;
            false
        }
    }
}

/// Evaluates supervisions against reported checkpoints.
pub struct Supervisor {
    clock: Arc<dyn Clock>,
    entries: Vec<Entry>,
    on_expired: Option<RecoveryCallback>,
}

impl Supervisor {
    /// A supervisor without supervisions.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            entries: Vec::new(),
            on_expired: None,
        }
    }

    /// Installs the recovery callback, called once per supervision when it expires.
    pub fn set_recovery(&mut self, f: impl FnMut(&Expired) + Send + 'static) {
        self.on_expired = Some(Box::new(f));
    }

    /// Registers a supervision that tolerates `tolerance` consecutive failures.
    pub fn add(&mut self, name: &str, spec: Supervision, tolerance: u32) -> SupervisionId {
        let now = self.clock.now();
        let state = match spec {
            Supervision::Alive { .. } => State::Alive {
                window_start: now,
                count: 0,
            },
            Supervision::Deadline { .. } => State::Deadline { started_at: None },
            Supervision::Logical { .. } => State::Logical { current: None },
        };
        self.entries.push(Entry {
            name: name.to_owned(),
            spec,
            state,
            health: Health {
                tolerance,
                consecutive_failures: 0,
                status: Status::Ok,
            },
        });
        SupervisionId(self.entries.len() - 1)
    }

    /// Status of one supervision.
    #[must_use]
    pub fn status(&self, id: SupervisionId) -> Option<Status> {
        self.entries.get(id.0).map(|e| e.health.status)
    }

    /// The worst status over all supervisions.
    #[must_use]
    pub fn global_status(&self) -> Status {
        self.entries
            .iter()
            .map(|e| e.health.status)
            .max()
            .unwrap_or(Status::Ok)
    }

    /// Clears a latched expiry and restarts the supervision from scratch.
    pub fn reset(&mut self, id: SupervisionId) {
        let now = self.clock.now();
        if let Some(e) = self.entries.get_mut(id.0) {
            e.health.status = Status::Ok;
            e.health.consecutive_failures = 0;
            e.state = match e.spec {
                Supervision::Alive { .. } => State::Alive {
                    window_start: now,
                    count: 0,
                },
                Supervision::Deadline { .. } => State::Deadline { started_at: None },
                Supervision::Logical { .. } => State::Logical { current: None },
            };
        }
    }

    /// Reports that `checkpoint` was reached.
    pub fn report(&mut self, checkpoint: CheckpointId) {
        let now = self.clock.now();
        let mut expired = Vec::new();
        for (i, e) in self.entries.iter_mut().enumerate() {
            let did_expire = match (&e.spec, &mut e.state) {
                (Supervision::Alive { checkpoint: c, .. }, State::Alive { count, .. }) => {
                    if *c == checkpoint {
                        *count = count.saturating_add(1);
                    }
                    false
                }
                (
                    Supervision::Deadline {
                        start,
                        end,
                        min,
                        max,
                    },
                    State::Deadline { started_at },
                ) => {
                    if checkpoint == *start {
                        *started_at = Some(now);
                        false
                    } else if checkpoint == *end {
                        match started_at.take() {
                            Some(t0) => {
                                let d = now.saturating_sub(t0);
                                e.health.record(d >= *min && d <= *max)
                            }
                            // An end without a start is a sequence error.
                            None => e.health.record(false),
                        }
                    } else {
                        false
                    }
                }
                (
                    Supervision::Logical {
                        initial,
                        transitions,
                    },
                    State::Logical { current },
                ) => {
                    let involved = checkpoint == *initial
                        || transitions
                            .iter()
                            .any(|&(a, b)| a == checkpoint || b == checkpoint);
                    if involved {
                        let allowed = match *current {
                            None => checkpoint == *initial,
                            Some(from) => transitions.contains(&(from, checkpoint)),
                        };
                        *current = Some(checkpoint);
                        e.health.record(allowed)
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if did_expire {
                expired.push(SupervisionId(i));
            }
        }
        self.notify(&expired);
    }

    /// Evaluates elapsed alive cycles and overdue deadlines. Call regularly (at least once per
    /// shortest cycle).
    pub fn tick(&mut self) {
        let now = self.clock.now();
        let mut expired = Vec::new();
        for (i, e) in self.entries.iter_mut().enumerate() {
            let did_expire = match (&e.spec, &mut e.state) {
                (
                    Supervision::Alive {
                        cycle, min, max, ..
                    },
                    State::Alive {
                        window_start,
                        count,
                    },
                ) if !cycle.is_zero() => {
                    let mut expired_here = false;
                    while now.saturating_sub(*window_start) >= *cycle {
                        let passed = (*min..=*max).contains(count);
                        expired_here |= e.health.record(passed);
                        *count = 0;
                        *window_start += *cycle;
                    }
                    expired_here
                }
                (Supervision::Deadline { max, .. }, State::Deadline { started_at }) => {
                    match *started_at {
                        Some(t0) if now.saturating_sub(t0) > *max => {
                            *started_at = None;
                            e.health.record(false)
                        }
                        _ => false,
                    }
                }
                _ => false,
            };
            if did_expire {
                expired.push(SupervisionId(i));
            }
        }
        self.notify(&expired);
    }

    fn notify(&mut self, expired: &[SupervisionId]) {
        let Some(callback) = self.on_expired.as_mut() else {
            return;
        };
        for &id in expired {
            if let Some(e) = self.entries.get(id.0) {
                callback(&Expired {
                    name: e.name.clone(),
                    id,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use ap_core::ManualClock;

    use super::*;

    const A: CheckpointId = CheckpointId(1);
    const B: CheckpointId = CheckpointId(2);
    const C: CheckpointId = CheckpointId(3);
    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn setup() -> (Supervisor, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        (Supervisor::new(clock.clone()), clock)
    }

    fn alive(min: u32, max: u32) -> Supervision {
        Supervision::Alive {
            checkpoint: A,
            cycle: MS(100),
            min,
            max,
        }
    }

    #[test]
    fn alive_passes_within_bounds_and_fails_outside() {
        let (mut s, clock) = setup();
        let id = s.add("alive", alive(2, 3), 1);
        for _ in 0..2 {
            s.report(A);
        }
        clock.advance(MS(100));
        s.tick();
        assert_eq!(s.status(id), Some(Status::Ok));

        // Too many reports: first failure is tolerated.
        for _ in 0..4 {
            s.report(A);
        }
        clock.advance(MS(100));
        s.tick();
        assert_eq!(s.status(id), Some(Status::Failed));

        // A good cycle heals it.
        s.report(A);
        s.report(A);
        clock.advance(MS(100));
        s.tick();
        assert_eq!(s.status(id), Some(Status::Ok));
    }

    #[test]
    fn missed_cycles_are_all_evaluated() {
        let (mut s, clock) = setup();
        let id = s.add("alive", alive(1, 1), 2);
        clock.advance(MS(350)); // three silent cycles in one tick
        s.tick();
        assert_eq!(s.status(id), Some(Status::Expired));
    }

    #[test]
    fn expiry_is_latched_and_calls_recovery_once() {
        let (mut s, clock) = setup();
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        s.set_recovery(move |e| sink.lock().unwrap().push(e.name.clone()));
        let id = s.add("alive", alive(1, 1), 0);
        for _ in 0..3 {
            clock.advance(MS(100));
            s.tick();
        }
        assert_eq!(s.status(id), Some(Status::Expired));
        assert_eq!(*log.lock().unwrap(), ["alive"]);

        s.report(A);
        clock.advance(MS(100));
        s.tick();
        assert_eq!(s.status(id), Some(Status::Expired), "latched until reset");

        s.reset(id);
        assert_eq!(s.status(id), Some(Status::Ok));
    }

    #[test]
    fn deadline_checks_duration_both_ways() {
        let (mut s, clock) = setup();
        let id = s.add(
            "deadline",
            Supervision::Deadline {
                start: A,
                end: B,
                min: MS(10),
                max: MS(50),
            },
            0,
        );
        s.report(A);
        clock.advance(MS(30));
        s.report(B);
        assert_eq!(s.status(id), Some(Status::Ok));

        s.report(A);
        clock.advance(MS(5)); // too fast
        s.report(B);
        assert_eq!(s.status(id), Some(Status::Expired));
    }

    #[test]
    fn deadline_detects_a_missing_end_checkpoint() {
        let (mut s, clock) = setup();
        let id = s.add(
            "deadline",
            Supervision::Deadline {
                start: A,
                end: B,
                min: MS(0),
                max: MS(50),
            },
            0,
        );
        s.report(A);
        clock.advance(MS(40));
        s.tick();
        assert_eq!(s.status(id), Some(Status::Ok));
        clock.advance(MS(20));
        s.tick();
        assert_eq!(s.status(id), Some(Status::Expired));
    }

    #[test]
    fn end_without_start_is_a_failure() {
        let (mut s, _) = setup();
        let id = s.add(
            "deadline",
            Supervision::Deadline {
                start: A,
                end: B,
                min: MS(0),
                max: MS(50),
            },
            0,
        );
        s.report(B);
        assert_eq!(s.status(id), Some(Status::Expired));
    }

    #[test]
    fn logical_supervision_follows_the_graph() {
        let (mut s, _) = setup();
        let id = s.add(
            "logic",
            Supervision::Logical {
                initial: A,
                transitions: vec![(A, B), (B, C), (C, A)],
            },
            0,
        );
        for cp in [A, B, C, A, B] {
            s.report(cp);
        }
        assert_eq!(s.status(id), Some(Status::Ok));
        s.report(A); // B -> A is not allowed
        assert_eq!(s.status(id), Some(Status::Expired));
    }

    #[test]
    fn logical_must_start_at_the_initial_checkpoint() {
        let (mut s, _) = setup();
        let id = s.add(
            "logic",
            Supervision::Logical {
                initial: A,
                transitions: vec![(A, B)],
            },
            0,
        );
        s.report(B);
        assert_eq!(s.status(id), Some(Status::Expired));
    }

    #[test]
    fn unrelated_checkpoints_are_ignored() {
        let (mut s, _) = setup();
        let id = s.add(
            "logic",
            Supervision::Logical {
                initial: A,
                transitions: vec![(A, B)],
            },
            0,
        );
        s.report(CheckpointId(99));
        assert_eq!(s.status(id), Some(Status::Ok));
    }

    #[test]
    fn global_status_is_the_worst_status() {
        let (mut s, clock) = setup();
        assert_eq!(s.global_status(), Status::Ok);
        s.add("ok", alive(0, 100), 0);
        let bad = s.add("bad", alive(1, 1), 1);
        clock.advance(MS(100));
        s.tick();
        assert_eq!(s.global_status(), Status::Failed);
        clock.advance(MS(100));
        s.tick();
        assert_eq!(s.global_status(), Status::Expired);
        s.reset(bad);
        assert_eq!(s.global_status(), Status::Ok);
    }

    #[test]
    fn unknown_ids_are_harmless() {
        let (mut s, _) = setup();
        let other = Supervisor::new(Arc::new(ManualClock::new()));
        let _ = other;
        s.reset(SupervisionId(7));
        assert_eq!(s.status(SupervisionId(7)), None);
    }
}
