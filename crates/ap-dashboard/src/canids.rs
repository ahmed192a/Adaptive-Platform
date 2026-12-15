//! The console's CAN intrusion detection demo: a simulated vehicle bus runs in real time, the
//! self-supervised detector (`ap-canids`) scores it, and alarms become IdsM security events.
//! Attacks are injected from the console and stop by themselves after a few seconds.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ap_canids::{Attack, Detector, Model, Scoring, Simulator};
use ap_core::json::Json;
use ap_log::Logger;

/// How long an injected attack lasts.
pub(crate) const ATTACK_SECONDS: f64 = 4.0;
/// Score history kept for the chart (one point per 100 ms).
const HISTORY: usize = 150;

/// A request from the console to the bus thread.
#[derive(Debug, Clone, Copy)]
enum Request {
    Start(Attack),
    Stop,
}

#[derive(Debug, Default)]
struct State {
    request: Option<Request>,
    attack: Option<(Attack, f64)>,
    frames: u64,
    windows: u64,
    episodes: u64,
    alarm: bool,
    score: f64,
    peak: f64,
    history: VecDeque<(f64, bool)>,
    rate: f64,
    events: Vec<String>,
}

pub(crate) struct CanIdsDemo {
    state: Arc<Mutex<State>>,
    model: Arc<Model>,
}

/// The most frequent ID among `ids`, with its count.
fn dominant(ids: &VecDeque<u32>) -> (u32, usize) {
    let mut best = (0, 0);
    for &id in ids {
        let n = ids.iter().filter(|&&x| x == id).count();
        if n > best.1 {
            best = (id, n);
        }
    }
    best
}

fn params(m: &Model) -> usize {
    let e = &m.encoder;
    e.proj.w.len()
        + e.proj.b.len()
        + e.emb.len()
        + e.layers
            .iter()
            .map(|l| {
                [&l.in_proj, &l.out_proj, &l.linear1, &l.linear2]
                    .iter()
                    .map(|x| x.w.len() + x.b.len())
                    .sum::<usize>()
                    + 4 * e.d
            })
            .sum::<usize>()
}

impl CanIdsDemo {
    /// Starts the bus and the detector with `model`.
    pub(crate) fn start(model: Model, log: &Logger) -> Result<Self, String> {
        let model = Arc::new(model);
        let mut detector = Detector::new(Arc::clone(&model), Scoring::Embedding, None)
            .map_err(|e| e.to_string())?;
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let bus_log = log.clone();
        let window = model.encoder.window;
        thread::spawn(move || {
            let mut sim = Simulator::new(7);
            let started = Instant::now();
            let mut recent: VecDeque<u32> = VecDeque::with_capacity(window);
            let mut rate_mark = (0.0f64, 0u64);
            let mut point = (0.0f64, false);
            let mut next_point = 0.1;
            loop {
                thread::sleep(Duration::from_millis(20));
                let now = started.elapsed().as_secs_f64();
                {
                    let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    match s.request.take() {
                        Some(Request::Start(a)) => {
                            sim.start_attack(a);
                            s.attack = Some((a, now + ATTACK_SECONDS));
                        }
                        Some(Request::Stop) => {
                            sim.stop_attack();
                            s.attack = None;
                        }
                        None => {}
                    }
                    if s.attack.is_some_and(|(_, until)| now >= until) {
                        sim.stop_attack();
                        s.attack = None;
                    }
                }
                let frames = sim.run_until(now);
                let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                for f in &frames {
                    if recent.len() == window {
                        recent.pop_front();
                    }
                    recent.push_back(f.frame.id);
                    s.frames += 1;
                    let Some(v) = detector.push(&f.frame) else {
                        continue;
                    };
                    s.windows += 1;
                    s.score = v.score;
                    point = (point.0.max(v.score), point.1 || v.alarm);
                    if v.alarm {
                        let (id, n) = dominant(&recent);
                        s.events.push(format!(
                            "window score {:.0} (threshold {:.0}); ID {id:#05x} in {n} of {window} frames",
                            v.score, v.threshold
                        ));
                        if !s.alarm {
                            s.episodes += 1;
                            bus_log.warn(format_args!(
                                "CAN IDS: anomaly, window score {:.0} over threshold {:.0} (ID {id:#05x} in {n} of {window} frames)",
                                v.score, v.threshold
                            ));
                        }
                    } else if s.alarm {
                        bus_log.info(format_args!("CAN IDS: traffic normal again"));
                    }
                    s.alarm = v.alarm;
                }
                while now >= next_point {
                    next_point += 0.1;
                    s.peak = point.0;
                    s.history.push_back(point);
                    if s.history.len() > HISTORY {
                        s.history.pop_front();
                    }
                    point = (0.0, false);
                }
                if now - rate_mark.0 >= 1.0 {
                    #[allow(clippy::cast_precision_loss)]
                    let rate = (s.frames - rate_mark.1) as f64 / (now - rate_mark.0);
                    s.rate = rate;
                    rate_mark = (now, s.frames);
                }
            }
        });
        log.info(format_args!(
            "CAN IDS: {} encoder ({} parameters, {}) watching a simulated vehicle bus",
            model.name,
            params(&model),
            if model.pretrained {
                "pre-trained"
            } else {
                "untrained control"
            }
        ));
        Ok(Self { state, model })
    }

    /// Starts `attack` (`None` stops the running one).
    pub(crate) fn inject(&self, attack: Option<Attack>) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .request = Some(attack.map_or(Request::Stop, Request::Start));
    }

    /// Alarm contexts since the last call, for IdsM.
    pub(crate) fn take_events(&self) -> Vec<String> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .events,
        )
    }

    pub(crate) fn json(&self) -> Json {
        let s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let n = |v: u64| Json::from(u32::try_from(v).unwrap_or(u32::MAX));
        let threshold = self.model.scorer.as_ref().map_or(0.0, |sc| sc.threshold);
        Json::object([
            ("model", Json::from(self.model.name.as_str())),
            ("pretrained", Json::from(self.model.pretrained)),
            (
                "parameters",
                Json::from(u32::try_from(params(&self.model)).unwrap_or(u32::MAX)),
            ),
            ("threshold", Json::from(threshold)),
            ("frames", n(s.frames)),
            ("windows", n(s.windows)),
            ("rate", Json::from(s.rate)),
            ("score", Json::from(s.score)),
            ("peak", Json::from(s.peak)),
            ("alarm", Json::from(s.alarm)),
            ("episodes", n(s.episodes)),
            (
                "attack",
                s.attack.map_or(Json::Null, |(a, _)| Json::from(a.name())),
            ),
            (
                "history",
                Json::Array(s.history.iter().map(|(p, _)| Json::from(*p)).collect()),
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dominant_id() {
        let ids: VecDeque<u32> = [1, 2, 2, 3, 2].into_iter().collect();
        assert_eq!(dominant(&ids), (2, 3));
        assert_eq!(dominant(&VecDeque::new()), (0, 0));
    }
}
