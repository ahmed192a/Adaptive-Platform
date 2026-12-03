//! Real vehicle traffic for the console's CAN intrusion detection: labelled captures (excerpts of
//! the ROAD dataset) are replayed in real time through a pre-trained model, and the detector's
//! verdict is shown next to the ground truth of each window. Alarms become IdsM security events,
//! like those of the simulated bus.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ap_canids::frame::parse_capture;
use ap_canids::{Detector, Labelled, Model, Scoring};
use ap_core::json::Json;
use ap_log::Logger;

/// Score history kept for the chart (one point per 100 ms of capture time).
const HISTORY: usize = 300;
/// Frames between scored windows: context scores cost 3 × window encoder passes.
const CONTEXT_STRIDE: usize = 50;

/// A labelled capture to replay.
pub(crate) struct Capture {
    /// File stem, used in requests.
    pub(crate) name: String,
    /// What the capture holds, for the console.
    pub(crate) title: String,
    frames: Vec<Labelled>,
}

impl Capture {
    fn duration(&self) -> f64 {
        match (self.frames.first(), self.frames.last()) {
            (Some(a), Some(b)) => b.frame.time - a.frame.time,
            _ => 0.0,
        }
    }
}

/// Window counts against the labels of the capture being replayed.
#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    /// Windows with injected frames that raised the alarm.
    hits: u64,
    /// Windows with injected frames.
    attack: u64,
    /// Attack-free windows that raised the alarm.
    false_alarms: u64,
    /// Attack-free windows.
    normal: u64,
}

/// A request from the console to the replay thread.
#[derive(Debug, Clone, Copy)]
enum Request {
    Play(usize),
    Stop,
}

#[derive(Default)]
struct State {
    request: Option<Request>,
    playing: Option<usize>,
    last: Option<usize>,
    position: f64,
    frames: u64,
    windows: u64,
    score: f64,
    alarm: bool,
    injected: bool,
    tally: Tally,
    history: VecDeque<(f64, bool)>,
    events: Vec<String>,
}

pub(crate) struct CanReplayDemo {
    state: Arc<Mutex<State>>,
    model: Arc<Model>,
    captures: Arc<Vec<Capture>>,
    scoring: Scoring,
}

/// Title of a capture from its file stem (`road_masquerade_max_engine_coolant_temp` →
/// "masquerade: max engine coolant temp").
fn title(stem: &str) -> String {
    let s = stem.strip_prefix("road_").unwrap_or(stem);
    match s.split_once('_') {
        Some((kind, rest)) => format!("{kind}: {}", rest.replace('_', " ")),
        None => s.replace('_', " "),
    }
}

impl CanReplayDemo {
    /// Loads `model` and the labelled captures (`*.csv`) of `dir`, and starts the replay thread.
    pub(crate) fn start(model: Model, dir: &Path, log: &Logger) -> Result<Self, String> {
        let mut captures = Vec::new();
        let mut paths: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "csv"))
            .collect();
        paths.sort();
        for p in paths {
            let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let (frames, _skipped) = parse_capture(&text);
            if frames.is_empty() {
                return Err(format!("{}: no CAN frames", p.display()));
            }
            let name = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            captures.push(Capture {
                title: title(&name),
                name,
                frames,
            });
        }
        if captures.is_empty() {
            return Err(format!("{}: no labelled captures (*.csv)", dir.display()));
        }
        let scoring = if model.context.is_some() && model.heads.is_some() {
            Scoring::Context
        } else {
            Scoring::Embedding
        };
        let model = Arc::new(model);
        // Checks the model and the scoring before the thread starts.
        Detector::new(Arc::clone(&model), scoring, Some(CONTEXT_STRIDE))
            .map_err(|e| e.to_string())?;
        let captures = Arc::new(captures);
        let state = Arc::new(Mutex::new(State::default()));
        let (shared, caps, m, replay_log) = (
            Arc::clone(&state),
            Arc::clone(&captures),
            Arc::clone(&model),
            log.clone(),
        );
        thread::spawn(move || replay(&shared, &caps, &m, scoring, &replay_log));
        log.info(format_args!(
            "CAN replay: {} with {} scores, {} recorded captures",
            model.name,
            if scoring == Scoring::Context {
                "context"
            } else {
                "embedding"
            },
            captures.len()
        ));
        Ok(Self {
            state,
            model,
            captures,
            scoring,
        })
    }

    /// Plays the capture called `name`, or stops with `None`.
    pub(crate) fn play(&self, name: Option<&str>) -> Result<String, String> {
        let index = match name {
            Some(n) => Some(
                self.captures
                    .iter()
                    .position(|c| c.name == n)
                    .ok_or_else(|| format!("unknown capture `{n}`"))?,
            ),
            None => None,
        };
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .request = Some(index.map_or(Request::Stop, Request::Play));
        Ok(index.and_then(|i| self.captures.get(i)).map_or_else(
            || "replay stopped".to_owned(),
            |c| format!("replaying {}", c.title),
        ))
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
        let threshold = match self.scoring {
            Scoring::Context => self.model.context.as_ref().map_or(0.0, |c| c.threshold),
            Scoring::Embedding => self.model.scorer.as_ref().map_or(0.0, |c| c.threshold),
        };
        let current = s.playing.or(s.last).and_then(|i| self.captures.get(i));
        Json::object([
            ("model", Json::from(self.model.name.as_str())),
            ("description", Json::from(self.model.description.as_str())),
            (
                "scoring",
                Json::from(if self.scoring == Scoring::Context {
                    "context"
                } else {
                    "embedding"
                }),
            ),
            ("threshold", Json::from(threshold)),
            (
                "captures",
                Json::Array(
                    self.captures
                        .iter()
                        .map(|c| {
                            Json::object([
                                ("name", Json::from(c.name.as_str())),
                                ("title", Json::from(c.title.as_str())),
                                ("seconds", Json::from(c.duration())),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("playing", Json::from(s.playing.is_some())),
            (
                "capture",
                current.map_or(Json::Null, |c| Json::from(c.title.as_str())),
            ),
            (
                "seconds",
                Json::from(current.map_or(0.0, Capture::duration)),
            ),
            ("position", Json::from(s.position)),
            ("frames", n(s.frames)),
            ("windows", n(s.windows)),
            ("score", Json::from(s.score)),
            ("alarm", Json::from(s.alarm)),
            ("injected", Json::from(s.injected)),
            ("hits", n(s.tally.hits)),
            ("attack_windows", n(s.tally.attack)),
            ("false_alarms", n(s.tally.false_alarms)),
            ("normal_windows", n(s.tally.normal)),
            (
                "history",
                Json::Array(
                    s.history
                        .iter()
                        .map(|(score, injected)| {
                            Json::Array(vec![Json::from(*score), Json::from(*injected)])
                        })
                        .collect(),
                ),
            ),
        ])
    }
}

/// The replay thread's position in the capture being played.
struct Player {
    detector: Detector,
    capture: usize,
    cursor: usize,
    started: Instant,
    labels: VecDeque<bool>,
    point: (f64, bool),
    next_point: f64,
}

impl Player {
    fn new(model: &Arc<Model>, scoring: Scoring, capture: usize) -> Option<Self> {
        Some(Self {
            detector: Detector::new(Arc::clone(model), scoring, Some(CONTEXT_STRIDE)).ok()?,
            capture,
            cursor: 0,
            started: Instant::now(),
            labels: VecDeque::with_capacity(model.encoder.window),
            point: (0.0, false),
            next_point: 0.1,
        })
    }

    /// Feeds the frames of `c` up to the current replay time; returns `false` at the end.
    fn advance(&mut self, c: &Capture, st: &mut State, window: usize, log: &Logger) -> bool {
        let t0 = c.frames.first().map_or(0.0, |f| f.frame.time);
        let now = self.started.elapsed().as_secs_f64();
        while let Some(f) = c.frames.get(self.cursor) {
            let at = f.frame.time - t0;
            if at > now {
                break;
            }
            self.cursor += 1;
            st.frames += 1;
            if self.labels.len() == window {
                self.labels.pop_front();
            }
            self.labels.push_back(f.attack == Some(true));
            if let Some(verdict) = self.detector.push(&f.frame) {
                let injected = self.labels.iter().any(|l| *l);
                self.point = (self.point.0.max(verdict.score), self.point.1 || injected);
                record(st, &c.title, at, injected, &verdict, log);
            }
        }
        st.position = now.min(c.duration());
        while now >= self.next_point {
            self.next_point += 0.1;
            st.history.push_back(self.point);
            if st.history.len() > HISTORY {
                st.history.pop_front();
            }
            self.point = (0.0, false);
        }
        self.cursor < c.frames.len()
    }
}

/// Updates the state with one verdict, against the window's labels.
fn record(
    st: &mut State,
    title: &str,
    at: f64,
    injected: bool,
    verdict: &ap_canids::Verdict,
    log: &Logger,
) {
    st.windows += 1;
    st.score = verdict.score;
    st.injected = injected;
    let tally = &mut st.tally;
    if injected {
        tally.attack += 1;
        tally.hits += u64::from(verdict.alarm);
    } else {
        tally.normal += 1;
        tally.false_alarms += u64::from(verdict.alarm);
    }
    if verdict.alarm {
        st.events.push(format!(
            "recorded traffic ({title}): window score {:.2} (threshold {:.2}) at t={at:.1} s",
            verdict.score, verdict.threshold
        ));
        if !st.alarm {
            log.warn(format_args!(
                "CAN replay: anomaly at t={at:.1} s, window score {:.2} over threshold {:.2}{}",
                verdict.score,
                verdict.threshold,
                if injected {
                    " (injected frames in the window)"
                } else {
                    " (no injected frame in the window)"
                }
            ));
        }
    }
    st.alarm = verdict.alarm;
}

/// The replay thread: plays the requested capture in real time.
fn replay(
    shared: &Mutex<State>,
    captures: &[Capture],
    model: &Arc<Model>,
    scoring: Scoring,
    log: &Logger,
) {
    let window = model.encoder.window;
    let mut player: Option<Player> = None;
    loop {
        thread::sleep(Duration::from_millis(20));
        let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
        match st.request.take() {
            Some(Request::Play(i)) => {
                player = Player::new(model, scoring, i);
                let last = Some(i);
                *st = State {
                    playing: player.as_ref().map(|_| i),
                    last,
                    ..State::default()
                };
                if let Some(c) = captures.get(i) {
                    log.info(format_args!("CAN replay: {} started", c.title));
                }
            }
            Some(Request::Stop) => {
                player = None;
                st.playing = None;
                st.alarm = false;
            }
            None => {}
        }
        let Some(pl) = player.as_mut() else {
            continue;
        };
        let Some(c) = captures.get(pl.capture) else {
            player = None;
            st.playing = None;
            continue;
        };
        if !pl.advance(c, &mut st, window, log) {
            let t = st.tally;
            log.info(format_args!(
                "CAN replay: {} finished: alarms in {} of {} windows with injected frames, false alarms in {} of {} attack-free windows",
                c.title, t.hits, t.attack, t.false_alarms, t.normal
            ));
            player = None;
            st.playing = None;
            st.alarm = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_titles() {
        assert_eq!(
            title("road_masquerade_max_engine_coolant_temp"),
            "masquerade: max engine coolant temp"
        );
        assert_eq!(title("road_ambient_dyno"), "ambient: dyno");
        assert_eq!(title("plain"), "plain");
    }
}
