//! The streaming detector: frames in, alarms out.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::features::{FeatureExtractor, FrameFeatures};
use crate::frame::Frame;
use crate::model::{Model, Warmup};

/// Which score drives the alarms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scoring {
    /// Mahalanobis distance of the window embedding (the paper's main detector).
    Embedding,
    /// Masked-ID likelihood and byte reconstruction of the pre-trained model (masquerades; about
    /// 60 encoder passes per window).
    Context,
}

/// The outcome of one scored window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Verdict {
    /// Frames seen so far, including the window's last frame.
    pub frame: u64,
    /// Time of the window's last frame.
    pub time: f64,
    /// Window score.
    pub score: f64,
    /// Threshold the score was compared with.
    pub threshold: f64,
    /// The score is over the threshold.
    pub over: bool,
    /// The k-of-n rule raised an alarm.
    pub alarm: bool,
}

/// Why a detector could not be made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectorError(pub &'static str);

impl std::fmt::Display for DetectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for DetectorError {}

/// Scores the last `window` frames every `stride` frames and applies k-of-n smoothing.
#[derive(Debug, Clone)]
pub struct Detector {
    model: Arc<Model>,
    scoring: Scoring,
    extractor: FeatureExtractor,
    features: VecDeque<FrameFeatures>,
    tokens: VecDeque<usize>,
    recent: VecDeque<bool>,
    stride: usize,
    until_next: usize,
    frames: u64,
    warmup: Warmup,
    warm_frames: usize,
}

impl Detector {
    /// A detector using `scoring`; the model must have the matching fitted scorer. `stride`
    /// overrides the model's stride when given.
    pub fn new(
        model: Arc<Model>,
        scoring: Scoring,
        stride: Option<usize>,
    ) -> Result<Self, DetectorError> {
        let default_stride = match scoring {
            Scoring::Embedding => {
                model
                    .scorer
                    .as_ref()
                    .ok_or(DetectorError("the model has no fitted embedding scorer"))?
                    .stride
            }
            Scoring::Context => {
                model
                    .context
                    .as_ref()
                    .ok_or(DetectorError("the model has no fitted context scorer"))?;
                10
            }
        };
        let w = model.encoder.window;
        Ok(Self {
            model,
            scoring,
            extractor: FeatureExtractor::new(),
            features: VecDeque::with_capacity(w),
            tokens: VecDeque::with_capacity(w),
            recent: VecDeque::new(),
            stride: stride.unwrap_or(default_stride).max(1),
            until_next: 0,
            frames: 0,
            warmup: Warmup::default(),
            warm_frames: 0,
        })
    }

    /// The model.
    #[must_use]
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Frames seen.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Whether the stream is past its warm-up and windows are being scored.
    #[must_use]
    pub fn warmed_up(&self) -> bool {
        self.warm_frames > self.model.encoder.window
    }

    /// Feeds one frame; returns a verdict when a window was scored.
    pub fn push(&mut self, f: &Frame) -> Option<Verdict> {
        let w = self.model.encoder.window;
        self.frames += 1;
        if self.features.len() == w {
            self.features.pop_front();
            self.tokens.pop_front();
        }
        self.features.push_back(self.extractor.push(f));
        self.tokens.push_back(self.model.vocab.token(f.id));
        // Score only windows that start after the warm-up, as in fitting.
        if self.warmup.push(&self.model.vocab, f.id, f.time) {
            self.warm_frames = self.warm_frames.saturating_add(1);
        }
        if self.warm_frames <= w {
            return None;
        }
        if self.until_next > 0 {
            self.until_next -= 1;
            return None;
        }
        self.until_next = self.stride - 1;
        let x: Vec<FrameFeatures> = self.features.iter().copied().collect();
        let ids: Vec<usize> = self.tokens.iter().copied().collect();
        let (score, threshold, k, n) = match self.scoring {
            Scoring::Embedding => {
                let s = self.model.scorer.as_ref()?;
                (
                    s.maha.distance(&self.model.encoder.embed(&x, &ids)),
                    s.threshold,
                    s.k,
                    s.n,
                )
            }
            Scoring::Context => {
                let (h, c) = (self.model.heads.as_ref()?, self.model.context.as_ref()?);
                (
                    c.score(&h.context_scores(&self.model.encoder, &x, &ids), &ids),
                    c.threshold,
                    1,
                    1,
                )
            }
        };
        let over = score > threshold;
        self.recent.push_back(over);
        while self.recent.len() > n {
            self.recent.pop_front();
        }
        let alarm = self.recent.iter().filter(|o| **o).count() >= k;
        Some(Verdict {
            frame: self.frames,
            time: f.time,
            score,
            threshold,
            over,
            alarm,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tests::{small_model, traffic};
    use crate::model::{windows, windows_after_warmup};

    #[test]
    fn streaming_matches_batch_windows_and_raises_alarms() {
        let mut m = small_model();
        let normal = traffic(6.0, false);
        let ws = windows(&normal, &m.vocab, 6, 2);
        let (train, val) = ws.split_at(ws.len() * 2 / 3);
        m.fit_scorer(train, val, 99.5, (2, 3), 1).unwrap();
        let m = Arc::new(m);

        let mut d = Detector::new(Arc::clone(&m), Scoring::Embedding, None).unwrap();
        let test = traffic(1.0, true);
        let batch = windows_after_warmup(&test, &m.vocab, 6, 1);
        let mut sorted = test.clone();
        sorted.sort_by(|a, b| a.frame.time.total_cmp(&b.frame.time));
        let verdicts: Vec<Verdict> = sorted.iter().filter_map(|l| d.push(&l.frame)).collect();
        assert_eq!(
            verdicts.len(),
            batch.len(),
            "one verdict per window at stride 1"
        );
        for (v, w) in verdicts.iter().zip(&batch) {
            assert!((v.score - m.score(w).unwrap()).abs() < 1e-6 * v.score.max(1.0));
        }
        assert!(verdicts.iter().filter(|v| v.alarm).count() > verdicts.len() / 2);
        assert_eq!(d.frames(), u64::try_from(sorted.len()).unwrap());

        let mut strided = Detector::new(Arc::clone(&m), Scoring::Embedding, Some(4)).unwrap();
        let n = sorted.iter().filter_map(|l| strided.push(&l.frame)).count();
        assert_eq!(n, batch.len().div_ceil(4));
        assert!(
            Detector::new(m, Scoring::Context, None).is_err(),
            "no context scorer fitted"
        );
    }

    #[test]
    fn normal_traffic_like_the_validation_data_raises_no_alarm() {
        let mut m = small_model();
        let normal = traffic(8.0, false);
        let ws = windows_after_warmup(&normal, &m.vocab, 6, 1);
        let half = ws.len() / 2;
        let (train, val) = ws.split_at(half);
        m.fit_scorer(train, val, 100.0, (2, 3), 1).unwrap();
        let mut d = Detector::new(Arc::new(m), Scoring::Embedding, None).unwrap();
        let verdicts: Vec<Verdict> = normal.iter().filter_map(|l| d.push(&l.frame)).collect();
        // The streaming windows of the second half are exactly the validation windows, whose
        // largest score is the threshold.
        assert!(verdicts[half..].iter().all(|v| !v.over));
        assert!(verdicts[half + 3..].iter().all(|v| !v.alarm));
    }
}
