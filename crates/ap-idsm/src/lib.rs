//! Intrusion detection system manager (IdsM, AUTOSAR AP R25-11).
//!
//! Security sensors (the firewall, diagnostics, communication) report *security events* (SEvs).
//! Each event type runs through a filter chain, in this order:
//!
//! 1. **machine state filter**: events are dropped in the listed machine states;
//! 2. **sampling filter**: only every n-th event passes;
//! 3. **aggregation filter**: events within an interval are merged into one whose count is the
//!    sum and whose context data is the last event's;
//! 4. **threshold filter**: within each interval, events only pass once their count reaches the
//!    threshold.
//!
//! Events that pass are *qualified* (QSEvs). Global **rate and traffic limitation** caps the
//! qualified events and context bytes forwarded per interval. The reporting mode of each event
//! type decides whether context data is kept (`Detailed`) or dropped (`Brief`), whether the
//! filters are bypassed, or whether the event type is off.
//!
//! [`IdsManager`] is free of I/O: report events, call [`poll`](IdsManager::poll) regularly and
//! forward what it returns to the reporter (a log, a security event memory, a back end).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ap_core::Clock;

/// How qualified events of a type are reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportingMode {
    /// Not reported at all.
    Off,
    /// Without context data.
    Brief,
    /// With context data.
    Detailed,
    /// Without context data, filters bypassed.
    BriefBypassingFilters,
    /// With context data, filters bypassed.
    DetailedBypassingFilters,
}

/// The filter chain of one event type; `None` disables a filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterChain {
    /// Machine states in which events are dropped.
    pub blocked_states: Vec<String>,
    /// Pass only every n-th event (1: all).
    pub sampling: Option<u32>,
    /// Merge the events of each interval into one.
    pub aggregation: Option<Duration>,
    /// Within each interval, pass events once their summed count reaches the threshold.
    pub threshold: Option<(u32, Duration)>,
}

/// One security event type (a security event definition).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventType {
    /// Event definition id.
    pub id: u16,
    /// Short name for logs.
    pub name: String,
    /// Reporting mode.
    pub mode: ReportingMode,
    /// Filter chain.
    pub filters: FilterChain,
}

/// Global rate and traffic limitation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    /// At most this many qualified events per interval.
    pub events: Option<(u32, Duration)>,
    /// At most this many bytes of context data per interval.
    pub context_bytes: Option<(u64, Duration)>,
}

/// A qualified security event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualifiedEvent {
    /// Event definition id.
    pub id: u16,
    /// Event type name.
    pub name: String,
    /// Number of occurrences this event stands for.
    pub count: u32,
    /// Context data (empty in the brief reporting modes).
    pub context: Vec<u8>,
    /// Time of the (last) occurrence on the manager's clock.
    pub timestamp: Duration,
}

/// Counters of one event type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Statistics {
    /// Occurrences reported by sensors.
    pub reported: u64,
    /// Occurrences forwarded in qualified events.
    pub qualified: u64,
    /// Occurrences dropped by the filters or the limits.
    pub dropped: u64,
}

#[derive(Debug, Default)]
struct Aggregate {
    started: Duration,
    count: u32,
    context: Vec<u8>,
    last: Duration,
}

#[derive(Debug)]
struct TypeState {
    config: EventType,
    sampled: u64,
    aggregate: Option<Aggregate>,
    threshold_window: Option<(Duration, u32)>,
    stats: Statistics,
}

/// Why a report was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdsmError {
    /// No event type with this id is configured.
    UnknownEvent(u16),
}

impl std::fmt::Display for IdsmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownEvent(id) => write!(f, "unknown security event {id:#06x}"),
        }
    }
}

impl std::error::Error for IdsmError {}

#[derive(Debug, Default)]
struct Window {
    started: Option<Duration>,
    used: u64,
}

impl Window {
    /// Starts a new window when the current one is over; then whether `amount` still fits.
    fn fits(&mut self, now: Duration, amount: u64, limit: u64, interval: Duration) -> bool {
        if self
            .started
            .is_none_or(|s| now.saturating_sub(s) >= interval)
        {
            self.started = Some(now);
            self.used = 0;
        }
        self.used + amount <= limit
    }
}

/// The intrusion detection system manager.
pub struct IdsManager {
    clock: Arc<dyn Clock>,
    types: BTreeMap<u16, TypeState>,
    machine_state: String,
    limits: Limits,
    event_window: Window,
    traffic_window: Window,
    pending: Vec<QualifiedEvent>,
}

impl std::fmt::Debug for IdsManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdsManager")
            .field("types", &self.types.len())
            .field("machine_state", &self.machine_state)
            .finish_non_exhaustive()
    }
}

impl IdsManager {
    /// A manager for `types` with global `limits`.
    pub fn new(types: Vec<EventType>, limits: Limits, clock: Arc<dyn Clock>) -> Self {
        let types = types
            .into_iter()
            .map(|config| {
                (
                    config.id,
                    TypeState {
                        config,
                        sampled: 0,
                        aggregate: None,
                        threshold_window: None,
                        stats: Statistics::default(),
                    },
                )
            })
            .collect();
        Self {
            clock,
            types,
            machine_state: String::new(),
            limits,
            event_window: Window::default(),
            traffic_window: Window::default(),
            pending: Vec::new(),
        }
    }

    /// Sets the machine state the machine state filter compares against.
    pub fn set_machine_state(&mut self, state: &str) {
        state.clone_into(&mut self.machine_state);
    }

    /// Reports one occurrence of event `id` with context data.
    pub fn report(&mut self, id: u16, context: &[u8]) -> Result<(), IdsmError> {
        self.report_count(id, 1, context)
    }

    /// Reports `count` occurrences (a smart sensor that counts itself).
    pub fn report_count(&mut self, id: u16, count: u32, context: &[u8]) -> Result<(), IdsmError> {
        let now = self.clock.now();
        let t = self.types.get_mut(&id).ok_or(IdsmError::UnknownEvent(id))?;
        t.stats.reported += u64::from(count);
        let detailed = matches!(
            t.config.mode,
            ReportingMode::Detailed | ReportingMode::DetailedBypassingFilters
        );
        let context = if detailed {
            context.to_vec()
        } else {
            Vec::new()
        };
        let event = QualifiedEvent {
            id,
            name: t.config.name.clone(),
            count,
            context,
            timestamp: now,
        };
        match t.config.mode {
            ReportingMode::Off => {
                t.stats.dropped += u64::from(count);
                return Ok(());
            }
            ReportingMode::BriefBypassingFilters | ReportingMode::DetailedBypassingFilters => {
                self.qualify(event);
                return Ok(());
            }
            ReportingMode::Brief | ReportingMode::Detailed => {}
        }
        let f = &t.config.filters;
        if f.blocked_states.contains(&self.machine_state) {
            t.stats.dropped += u64::from(count);
            return Ok(());
        }
        if let Some(n) = f.sampling.filter(|&n| n > 1) {
            t.sampled += 1;
            if (t.sampled - 1) % u64::from(n) != 0 {
                t.stats.dropped += u64::from(count);
                return Ok(());
            }
        }
        if f.aggregation.is_some() {
            let a = t.aggregate.get_or_insert_with(|| Aggregate {
                started: now,
                ..Aggregate::default()
            });
            a.count = a.count.saturating_add(count);
            a.context = event.context;
            a.last = now;
            return Ok(());
        }
        self.after_aggregation(event);
        Ok(())
    }

    /// The threshold filter, then qualification.
    fn after_aggregation(&mut self, event: QualifiedEvent) {
        let now = self.clock.now();
        let Some(t) = self.types.get_mut(&event.id) else {
            return;
        };
        if let Some((threshold, interval)) = t.config.filters.threshold {
            let w = t.threshold_window.get_or_insert((now, 0));
            if now.saturating_sub(w.0) >= interval {
                *w = (now, 0);
            }
            w.1 = w.1.saturating_add(event.count);
            if w.1 < threshold {
                t.stats.dropped += u64::from(event.count);
                return;
            }
        }
        self.qualify(event);
    }

    /// Rate and traffic limitation, then hand-over.
    fn qualify(&mut self, event: QualifiedEvent) {
        let now = self.clock.now();
        let bytes = event.context.len() as u64;
        let rate_ok = self
            .limits
            .events
            .is_none_or(|(n, i)| self.event_window.fits(now, 1, u64::from(n), i));
        let traffic_ok = self
            .limits
            .context_bytes
            .is_none_or(|(n, i)| self.traffic_window.fits(now, bytes, n, i));
        let Some(t) = self.types.get_mut(&event.id) else {
            return;
        };
        if rate_ok && traffic_ok {
            // Only a forwarded event uses up the budgets.
            self.event_window.used += 1;
            self.traffic_window.used += bytes;
            t.stats.qualified += u64::from(event.count);
            self.pending.push(event);
        } else {
            t.stats.dropped += u64::from(event.count);
        }
    }

    /// Closes aggregation intervals that ended and returns the events qualified since the last
    /// call, in order.
    pub fn poll(&mut self) -> Vec<QualifiedEvent> {
        let now = self.clock.now();
        let mut closed = Vec::new();
        for (id, t) in &mut self.types {
            let Some(interval) = t.config.filters.aggregation else {
                continue;
            };
            if t.aggregate
                .as_ref()
                .is_some_and(|a| now.saturating_sub(a.started) >= interval)
            {
                if let Some(a) = t.aggregate.take() {
                    closed.push(QualifiedEvent {
                        id: *id,
                        name: t.config.name.clone(),
                        count: a.count,
                        context: a.context,
                        timestamp: a.last,
                    });
                }
            }
        }
        for event in closed {
            self.after_aggregation(event);
        }
        std::mem::take(&mut self.pending)
    }

    /// Counters of event type `id`.
    #[must_use]
    pub fn statistics(&self, id: u16) -> Option<Statistics> {
        self.types.get(&id).map(|t| t.stats)
    }

    /// The configured event types.
    pub fn event_types(&self) -> impl Iterator<Item = &EventType> {
        self.types.values().map(|t| &t.config)
    }
}

#[cfg(test)]
mod tests {
    use ap_core::ManualClock;

    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn event(id: u16, mode: ReportingMode, filters: FilterChain) -> EventType {
        EventType {
            id,
            name: format!("ev{id}"),
            mode,
            filters,
        }
    }

    fn manager(types: Vec<EventType>, limits: Limits) -> (IdsManager, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        (IdsManager::new(types, limits, clock.clone()), clock)
    }

    #[test]
    fn unfiltered_events_qualify_with_or_without_context() {
        let (mut m, _) = manager(
            vec![
                event(1, ReportingMode::Detailed, FilterChain::default()),
                event(2, ReportingMode::Brief, FilterChain::default()),
                event(3, ReportingMode::Off, FilterChain::default()),
            ],
            Limits::default(),
        );
        m.report(1, b"ctx").unwrap();
        m.report(2, b"ctx").unwrap();
        m.report(3, b"ctx").unwrap();
        let q = m.poll();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].context, b"ctx");
        assert!(q[1].context.is_empty(), "brief mode drops context data");
        assert_eq!(m.statistics(3).unwrap().dropped, 1);
        assert_eq!(m.report(9, b""), Err(IdsmError::UnknownEvent(9)));
    }

    #[test]
    fn machine_state_and_sampling_filters() {
        let filters = FilterChain {
            blocked_states: vec!["Update".into()],
            sampling: Some(3),
            ..FilterChain::default()
        };
        let (mut m, _) = manager(
            vec![event(1, ReportingMode::Brief, filters)],
            Limits::default(),
        );
        m.set_machine_state("Update");
        m.report(1, b"").unwrap();
        assert!(m.poll().is_empty(), "blocked while updating");
        m.set_machine_state("Running");
        for _ in 0..7 {
            m.report(1, b"").unwrap();
        }
        assert_eq!(m.poll().len(), 3, "the 1st, 4th and 7th pass");
        assert_eq!(
            m.statistics(1).unwrap(),
            Statistics {
                reported: 8,
                qualified: 3,
                dropped: 5
            }
        );
    }

    #[test]
    fn aggregation_merges_an_interval() {
        let filters = FilterChain {
            aggregation: Some(MS(1000)),
            ..FilterChain::default()
        };
        let (mut m, clock) = manager(
            vec![event(7, ReportingMode::Detailed, filters)],
            Limits::default(),
        );
        for i in 0..5u8 {
            m.report(7, &[i]).unwrap();
            clock.advance(MS(100));
        }
        assert!(m.poll().is_empty(), "the interval is still open");
        clock.advance(MS(500));
        let q = m.poll();
        assert_eq!(q.len(), 1);
        assert_eq!(
            (q[0].count, q[0].context.as_slice()),
            (5, &[4u8][..]),
            "count summed, last context"
        );
        assert_eq!(q[0].timestamp, MS(400));
        m.report_count(7, 3, b"").unwrap();
        clock.advance(MS(1000));
        assert_eq!(
            m.poll()[0].count,
            3,
            "a new interval starts with the next event"
        );
    }

    #[test]
    fn threshold_drops_until_reached_per_interval() {
        let filters = FilterChain {
            threshold: Some((3, MS(1000))),
            ..FilterChain::default()
        };
        let (mut m, clock) = manager(
            vec![event(4, ReportingMode::Brief, filters)],
            Limits::default(),
        );
        for _ in 0..4 {
            m.report(4, b"").unwrap();
        }
        assert_eq!(m.poll().len(), 2, "the 3rd and 4th reach the threshold");
        clock.advance(MS(1000));
        m.report(4, b"").unwrap();
        assert!(m.poll().is_empty(), "the count restarts each interval");
    }

    #[test]
    fn aggregation_feeds_the_threshold() {
        let filters = FilterChain {
            aggregation: Some(MS(100)),
            threshold: Some((10, MS(1000))),
            ..FilterChain::default()
        };
        let (mut m, clock) = manager(
            vec![event(5, ReportingMode::Brief, filters)],
            Limits::default(),
        );
        m.report_count(5, 4, b"").unwrap();
        clock.advance(MS(100));
        assert!(m.poll().is_empty(), "4 < 10");
        m.report_count(5, 6, b"").unwrap();
        clock.advance(MS(100));
        assert_eq!(m.poll()[0].count, 6, "4 + 6 reaches 10");
    }

    #[test]
    fn rate_and_traffic_limits_and_bypass() {
        let limits = Limits {
            events: Some((2, MS(1000))),
            context_bytes: Some((4, MS(1000))),
        };
        let (mut m, clock) = manager(
            vec![
                event(1, ReportingMode::Detailed, FilterChain::default()),
                event(
                    2,
                    ReportingMode::DetailedBypassingFilters,
                    FilterChain {
                        blocked_states: vec!["Running".into()],
                        ..FilterChain::default()
                    },
                ),
            ],
            limits,
        );
        m.set_machine_state("Running");
        m.report(1, b"abc").unwrap();
        m.report(1, b"abc").unwrap(); // 6 bytes > 4: traffic limit
        m.report(2, b"").unwrap(); // bypasses the machine state filter, not the rate limit
        m.report(1, b"").unwrap(); // third event: rate limit
        let q = m.poll();
        assert_eq!(q.iter().map(|e| e.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(m.statistics(1).unwrap().dropped, 2);
        clock.advance(MS(1000));
        m.report(1, b"abcd").unwrap();
        assert_eq!(m.poll().len(), 1, "the windows restart");
        assert_eq!(m.event_types().count(), 2);
    }
}
