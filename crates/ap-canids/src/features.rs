//! Per-frame features and the CAN ID vocabulary, exactly as in the training scripts.
//!
//! Each frame becomes 11 numbers: `dlc / 8`, the eight data bytes divided by 255, and the time since
//! the previous frame and since the previous frame of the same ID, both on the scale
//! `lg(x) = (clamp(log10(x + 1e-6), -6, 1) + 6) / 7`. The first frame has a gap of 0 and the first
//! frame of an ID a same-ID gap of 10 s. The ID itself is a token: 0 for an ID not seen in training,
//! 1 for the mask token, and 2 + its rank among the training IDs otherwise.

use std::collections::HashMap;

use crate::frame::Frame;

/// Numbers per frame.
pub const FEATURES: usize = 11;
/// Token of an ID not in the vocabulary.
pub const UNKNOWN: usize = 0;
/// Token used to mask an ID during pre-training and for context scores.
pub const MASK: usize = 1;

/// The features of one frame.
pub type FrameFeatures = [f32; FEATURES];

/// Logarithmic time scale of the features.
#[must_use]
pub fn lg(seconds: f64) -> f32 {
    let v = ((seconds + 1e-6).log10().clamp(-6.0, 1.0) + 6.0) / 7.0;
    #[allow(clippy::cast_possible_truncation)] // in [0, 1]
    let v = v as f32;
    v
}

/// Training IDs in sorted order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vocab {
    ids: Vec<u32>,
}

impl Vocab {
    /// A vocabulary of `ids` (sorted and deduplicated here).
    #[must_use]
    pub fn new(mut ids: Vec<u32>) -> Self {
        ids.sort_unstable();
        ids.dedup();
        Self { ids }
    }

    /// The token of `id`.
    #[must_use]
    pub fn token(&self, id: u32) -> usize {
        self.ids.binary_search(&id).map_or(UNKNOWN, |i| i + 2)
    }

    /// Tokens including the unknown and mask tokens.
    #[must_use]
    pub fn size(&self) -> usize {
        self.ids.len() + 2
    }

    /// The IDs in token order.
    #[must_use]
    pub fn ids(&self) -> &[u32] {
        &self.ids
    }
}

/// Turns a stream of frames into features, keeping the per-ID timing state.
#[derive(Debug, Clone, Default)]
pub struct FeatureExtractor {
    last: Option<f64>,
    last_by_id: HashMap<u32, f64>,
}

impl FeatureExtractor {
    /// A fresh extractor.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The features of the next frame. Frames must arrive in time order; a frame older than the
    /// previous one counts as a gap of zero.
    pub fn push(&mut self, f: &Frame) -> FrameFeatures {
        let dt = self.last.map_or(0.0, |t| (f.time - t).max(0.0));
        self.last = Some(f.time);
        let dt_id = self
            .last_by_id
            .insert(f.id, f.time)
            .map_or(10.0, |t| (f.time - t).max(0.0));
        let mut out = [0.0f32; FEATURES];
        out[0] = f32::from(f.dlc.min(8)) / 8.0;
        for (o, &b) in out[1..9].iter_mut().zip(&f.data) {
            *o = f32::from(b) / 255.0;
        }
        out[9] = lg(dt);
        out[10] = lg(dt_id);
        out
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::cast_precision_loss)]
mod tests {
    use super::*;

    #[test]
    fn time_scale() {
        assert!((lg(0.0) - 0.0).abs() < 1e-6, "1e-6 s and below map to 0");
        assert!((lg(10.0) - 1.0).abs() < 1e-6, "10 s and above map to 1");
        assert!((lg(0.001) - 3.0 / 7.0).abs() < 1e-4);
        assert_eq!(lg(1e9), 1.0);
    }

    #[test]
    fn features_follow_the_paper() {
        let mut fx = FeatureExtractor::new();
        let a = fx.push(&Frame::new(100.0, 0x316, &[255, 0, 51, 0, 0, 0, 0, 0]));
        assert_eq!(a[0], 1.0);
        assert_eq!((a[1], a[3]), (1.0, 0.2));
        assert_eq!(a[9], lg(0.0), "the first frame has no gap");
        assert_eq!(a[10], lg(10.0), "the first frame of an ID has a 10 s gap");
        let b = fx.push(&Frame::new(100.001, 0x43F, &[1, 2]));
        assert_eq!(b[0], 0.25);
        assert!((b[9] - lg(0.001)).abs() < 1e-6);
        let c = fx.push(&Frame::new(100.011, 0x316, &[]));
        assert!((c[10] - lg(0.011)).abs() < 1e-5);
        let late = fx.push(&Frame::new(99.0, 0x316, &[]));
        assert_eq!(
            (late[9], late[10]),
            (lg(0.0), lg(0.0)),
            "out-of-order frames count as no gap"
        );
    }

    #[test]
    fn vocabulary_tokens() {
        let v = Vocab::new(vec![0x43F, 0x316, 0x316, 0x2C0]);
        assert_eq!(v.ids(), [0x2C0, 0x316, 0x43F]);
        assert_eq!(
            (v.token(0x2C0), v.token(0x43F), v.token(0x123)),
            (2, 4, UNKNOWN)
        );
        assert_eq!(v.size(), 5);
    }
}
