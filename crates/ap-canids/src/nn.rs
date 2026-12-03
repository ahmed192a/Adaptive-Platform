//! Inference of the masked-message-modeling encoder, with PyTorch's semantics.
//!
//! The encoder of the training scripts: `proj(x) + emb(id) + pe` (sinusoidal positions), then
//! `blocks` × `nn.TransformerEncoderLayer` (post-norm, ReLU, `LayerNorm` eps 1e-5, dropout off in
//! evaluation). The window embedding concatenates the mean over the window's frames after the
//! input and after every layer, `(blocks + 1) · d` numbers. The pre-training heads (`tok`, `hc`,
//! `hi`) give the context scores used for masquerade attacks.

use crate::features::{FEATURES, FrameFeatures, MASK, UNKNOWN};

/// A dense layer `y = W x + b`, `W` stored row-major as PyTorch does (`[out][in]`).
#[derive(Debug, Clone, PartialEq)]
pub struct Linear {
    /// Output size.
    pub out: usize,
    /// Input size.
    pub inp: usize,
    /// Weights, `out · inp`.
    pub w: Vec<f32>,
    /// Bias, `out`.
    pub b: Vec<f32>,
}

/// Dot product with eight independent partial sums, so the compiler can use SIMD (a single running
/// sum is a dependency chain it may not reorder). The summation order differs from a plain loop by
/// rounding only, as PyTorch's own blocked kernels do.
#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    let (ca, cb) = (a.chunks_exact(8), b.chunks_exact(8));
    let tail: f32 = ca
        .remainder()
        .iter()
        .zip(cb.remainder())
        .map(|(x, y)| x * y)
        .sum();
    for (x, y) in ca.zip(cb) {
        for ((s, u), v) in acc.iter_mut().zip(x).zip(y) {
            *s += u * v;
        }
    }
    acc.iter().sum::<f32>() + tail
}

impl Linear {
    /// Applies the layer to `x` (length `inp`), writing `y` (length `out`).
    pub fn apply(&self, x: &[f32], y: &mut [f32]) {
        for ((yo, row), bias) in y.iter_mut().zip(self.w.chunks_exact(self.inp)).zip(&self.b) {
            *yo = bias + dot(row, x);
        }
    }

    fn check(&self, out: usize, inp: usize) -> bool {
        self.out == out && self.inp == inp && self.w.len() == out * inp && self.b.len() == out
    }
}

/// Layer normalization over the last dimension.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerNorm {
    /// Scale.
    pub w: Vec<f32>,
    /// Shift.
    pub b: Vec<f32>,
}

impl LayerNorm {
    fn apply(&self, x: &mut [f32]) {
        #[allow(clippy::cast_precision_loss)]
        let n = x.len() as f32;
        let mean = x.iter().sum::<f32>() / n;
        let var = x.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / n;
        let inv = 1.0 / (var + 1e-5).sqrt();
        for ((v, w), b) in x.iter_mut().zip(&self.w).zip(&self.b) {
            *v = (*v - mean) * inv * w + b;
        }
    }
}

/// One `nn.TransformerEncoderLayer` (`norm_first = false`, ReLU).
#[derive(Debug, Clone, PartialEq)]
pub struct EncoderLayer {
    /// `self_attn.in_proj` (`3d × d`: query, key, value rows).
    pub in_proj: Linear,
    /// `self_attn.out_proj`.
    pub out_proj: Linear,
    /// `linear1` (`ff × d`).
    pub linear1: Linear,
    /// `linear2` (`d × ff`).
    pub linear2: Linear,
    /// `norm1`.
    pub norm1: LayerNorm,
    /// `norm2`.
    pub norm2: LayerNorm,
}

/// The encoder.
#[derive(Debug, Clone, PartialEq)]
pub struct Encoder {
    /// Model width.
    pub d: usize,
    /// Attention heads.
    pub heads: usize,
    /// Frames per window.
    pub window: usize,
    /// Tokens (IDs + 2).
    pub vocab: usize,
    /// Feature projection (`d × 11`).
    pub proj: Linear,
    /// ID embedding (`vocab × d`).
    pub emb: Vec<f32>,
    /// Positional encoding (`window × d`).
    pub pe: Vec<f32>,
    /// Encoder layers.
    pub layers: Vec<EncoderLayer>,
}

/// The pre-training heads.
#[derive(Debug, Clone, PartialEq)]
pub struct Heads {
    /// Values that replace masked features.
    pub tok: Vec<f32>,
    /// Feature reconstruction (`11 × d`).
    pub hc: Linear,
    /// ID logits (`vocab × d`).
    pub hi: Linear,
}

/// The sinusoidal positional encoding of the training scripts.
#[must_use]
pub fn positional_encoding(window: usize, d: usize) -> Vec<f32> {
    let mut pe = vec![0.0f32; window * d];
    for (pos, row) in pe.chunks_exact_mut(d).enumerate() {
        for (i, pair) in row.chunks_mut(2).enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let div = ((2 * i) as f32 * (-(10000f32.ln()) / d as f32)).exp();
            #[allow(clippy::cast_precision_loss)]
            let angle = pos as f32 * div;
            if let Some(s) = pair.first_mut() {
                *s = angle.sin();
            }
            if let Some(c) = pair.get_mut(1) {
                *c = angle.cos();
            }
        }
    }
    pe
}

/// A consistency error in the weights.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeError(pub String);

impl std::fmt::Display for ShapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "inconsistent model weights: {}", self.0)
    }
}

impl std::error::Error for ShapeError {}

impl Encoder {
    /// Checks that every tensor has the size the architecture needs.
    pub fn validate(&self) -> Result<(), ShapeError> {
        let (d, w) = (self.d, self.window);
        let err = |what: &str| Err(ShapeError(what.to_owned()));
        if d == 0 || self.heads == 0 || d % self.heads != 0 {
            return err("width must be a positive multiple of the head count");
        }
        if !self.proj.check(d, FEATURES) {
            return err("proj");
        }
        if self.emb.len() != self.vocab * d || self.vocab < 3 {
            return err("emb");
        }
        if self.pe.len() != w * d || w == 0 {
            return err("pe");
        }
        for (i, l) in self.layers.iter().enumerate() {
            let ff = l.linear1.out;
            let ok = l.in_proj.check(3 * d, d)
                && l.out_proj.check(d, d)
                && l.linear1.check(ff, d)
                && l.linear2.check(d, ff)
                && [&l.norm1, &l.norm2]
                    .iter()
                    .all(|n| n.w.len() == d && n.b.len() == d);
            if !ok {
                return Err(ShapeError(format!("layer {i}")));
            }
        }
        Ok(())
    }

    /// Length of the window embedding.
    #[must_use]
    pub fn embedding_len(&self) -> usize {
        (self.layers.len() + 1) * self.d
    }

    fn add_mean(h: &[f32], d: usize, out: &mut Vec<f32>) {
        #[allow(clippy::cast_precision_loss)]
        let n = (h.len() / d) as f32;
        let mut mean = vec![0.0f32; d];
        for row in h.chunks_exact(d) {
            for (m, v) in mean.iter_mut().zip(row) {
                *m += v;
            }
        }
        out.extend(mean.iter().map(|m| m / n));
    }

    /// Token states after the last layer (`window × d`); with `pooled`, also the window embedding.
    #[must_use]
    pub fn forward(
        &self,
        x: &[FrameFeatures],
        ids: &[usize],
        mut pooled: Option<&mut Vec<f32>>,
    ) -> Vec<f32> {
        let d = self.d;
        let n = x.len().min(ids.len()).min(self.window);
        let mut h = vec![0.0f32; n * d];
        for (t, row) in h.chunks_exact_mut(d).enumerate() {
            let (Some(xt), Some(&id)) = (x.get(t), ids.get(t)) else {
                continue;
            };
            self.proj.apply(xt, row);
            let id = if id < self.vocab { id } else { UNKNOWN };
            let emb = self.emb.get(id * d..(id + 1) * d).unwrap_or_default();
            let pe = self.pe.get(t * d..(t + 1) * d).unwrap_or_default();
            for ((v, e), p) in row.iter_mut().zip(emb).zip(pe) {
                *v += e + p;
            }
        }
        if let Some(p) = pooled.as_deref_mut() {
            p.clear();
            Self::add_mean(&h, d, p);
        }
        for layer in &self.layers {
            self.layer(layer, &mut h, n);
            if let Some(p) = pooled.as_deref_mut() {
                Self::add_mean(&h, d, p);
            }
        }
        h
    }

    /// The window embedding used by the Mahalanobis scorer.
    #[must_use]
    pub fn embed(&self, x: &[FrameFeatures], ids: &[usize]) -> Vec<f32> {
        let mut pooled = Vec::with_capacity(self.embedding_len());
        let _ = self.forward(x, ids, Some(&mut pooled));
        pooled
    }

    fn layer(&self, l: &EncoderLayer, h: &mut [f32], n: usize) {
        let d = self.d;
        let hd = d / self.heads;
        #[allow(clippy::cast_precision_loss)]
        let scale = 1.0 / (hd as f32).sqrt();
        let mut qkv = vec![0.0f32; n * 3 * d];
        for (row, out) in h.chunks_exact(d).zip(qkv.chunks_exact_mut(3 * d)) {
            l.in_proj.apply(row, out);
        }
        let mut attn = vec![0.0f32; n * d];
        let mut weights = vec![0.0f32; n];
        for head in 0..self.heads {
            let off = head * hd;
            for i in 0..n {
                let q = qkv
                    .get(i * 3 * d + off..i * 3 * d + off + hd)
                    .unwrap_or_default();
                let mut max = f32::NEG_INFINITY;
                for (j, w) in weights.iter_mut().enumerate() {
                    let k = qkv
                        .get(j * 3 * d + d + off..j * 3 * d + d + off + hd)
                        .unwrap_or_default();
                    *w = dot(q, k) * scale;
                    max = max.max(*w);
                }
                let mut sum = 0.0;
                for w in &mut weights {
                    *w = (*w - max).exp();
                    sum += *w;
                }
                let inv = 1.0 / sum;
                for w in &mut weights {
                    *w *= inv;
                }
                let out = attn
                    .get_mut(i * d + off..i * d + off + hd)
                    .unwrap_or_default();
                for (j, w) in weights.iter().enumerate() {
                    let v = qkv
                        .get(j * 3 * d + 2 * d + off..j * 3 * d + 2 * d + off + hd)
                        .unwrap_or_default();
                    for (o, vv) in out.iter_mut().zip(v) {
                        *o += w * vv;
                    }
                }
            }
        }
        let mut tmp = vec![0.0f32; d];
        let mut hidden = vec![0.0f32; l.linear1.out];
        for (row, a) in h.chunks_exact_mut(d).zip(attn.chunks_exact(d)) {
            l.out_proj.apply(a, &mut tmp);
            for (v, t) in row.iter_mut().zip(&tmp) {
                *v += t;
            }
            l.norm1.apply(row);
            l.linear1.apply(row, &mut hidden);
            for v in &mut hidden {
                *v = v.max(0.0);
            }
            l.linear2.apply(&hidden, &mut tmp);
            for (v, t) in row.iter_mut().zip(&tmp) {
                *v += t;
            }
            l.norm2.apply(row);
        }
    }
}

/// Per-frame context scores of one window.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextScores {
    /// Negative log-likelihood of each frame's ID with the whole frame masked.
    pub id_nll: Vec<f32>,
    /// Squared error of each frame's data bytes, predicted with half of them masked at a time.
    pub byte_error: Vec<f32>,
}

impl Heads {
    /// Checks the head sizes against `enc`.
    pub fn validate(&self, enc: &Encoder) -> Result<(), ShapeError> {
        if self.tok.len() == FEATURES
            && self.hc.check(FEATURES, enc.d)
            && self.hi.check(enc.vocab, enc.d)
        {
            Ok(())
        } else {
            Err(ShapeError("pre-training heads".into()))
        }
    }

    /// Context scores of a window: `3 · window` passes of the encoder, as in the ROAD experiments.
    #[must_use]
    pub fn context_scores(
        &self,
        enc: &Encoder,
        x: &[FrameFeatures],
        ids: &[usize],
    ) -> ContextScores {
        let (n, d) = (x.len().min(ids.len()).min(enc.window), enc.d);
        let mut id_nll = vec![0.0f32; n];
        let mut byte_error = vec![0.0f32; n];
        let mut logits = vec![0.0f32; enc.vocab];
        let mut rec = vec![0.0f32; FEATURES];
        let even = [1usize, 3, 5, 7];
        let odd = [2usize, 4, 6, 8];
        for j in 0..n {
            // Whole frame masked: features replaced by `tok`, ID by the mask token.
            let mut xm = x.get(..n).unwrap_or_default().to_vec();
            let mut im = ids.get(..n).unwrap_or_default().to_vec();
            if let (Some(f), Some(id)) = (xm.get_mut(j), im.get_mut(j)) {
                f.copy_from_slice(&self.tok);
                *id = MASK;
            }
            let h = enc.forward(&xm, &im, None);
            let hj = h.get(j * d..(j + 1) * d).unwrap_or_default();
            self.hi.apply(hj, &mut logits);
            let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let lse = max + logits.iter().map(|l| (l - max).exp()).sum::<f32>().ln();
            let truth = ids
                .get(j)
                .copied()
                .filter(|&t| t < enc.vocab)
                .unwrap_or(UNKNOWN);
            if let (Some(out), Some(l)) = (id_nll.get_mut(j), logits.get(truth)) {
                *out = lse - l;
            }
            // Half of the data bytes masked at a time, ID and timing kept.
            let mut total = 0.0;
            for half in [even, odd] {
                let mut xm = x.get(..n).unwrap_or_default().to_vec();
                if let Some(f) = xm.get_mut(j) {
                    for &k in &half {
                        if let (Some(v), Some(t)) = (f.get_mut(k), self.tok.get(k)) {
                            *v = *t;
                        }
                    }
                }
                let h = enc.forward(&xm, ids.get(..n).unwrap_or_default(), None);
                self.hc
                    .apply(h.get(j * d..(j + 1) * d).unwrap_or_default(), &mut rec);
                let truth = x.get(j).copied().unwrap_or([0.0; FEATURES]);
                total += half
                    .iter()
                    .map(|&k| {
                        let e = rec.get(k).copied().unwrap_or(0.0)
                            - truth.get(k).copied().unwrap_or(0.0);
                        e * e
                    })
                    .sum::<f32>()
                    / 4.0;
            }
            if let Some(out) = byte_error.get_mut(j) {
                *out = total / 2.0;
            }
        }
        ContextScores { id_nll, byte_error }
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::cast_precision_loss)]
mod tests {
    use super::*;

    fn lin(out: usize, inp: usize, seed: u32) -> Linear {
        let mut s = seed;
        let mut next = || {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            #[allow(clippy::cast_precision_loss)]
            let v = (s >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
            v * 0.4
        };
        Linear {
            out,
            inp,
            w: (0..out * inp).map(|_| next()).collect(),
            b: (0..out).map(|_| next()).collect(),
        }
    }

    pub(crate) fn tiny_encoder() -> Encoder {
        let (d, w, vocab) = (8, 4, 5);
        let norm = || LayerNorm {
            w: vec![1.0; d],
            b: vec![0.0; d],
        };
        Encoder {
            d,
            heads: 2,
            window: w,
            vocab,
            proj: lin(d, FEATURES, 1),
            emb: lin(vocab, d, 2).w,
            pe: positional_encoding(w, d),
            layers: vec![EncoderLayer {
                in_proj: lin(3 * d, d, 3),
                out_proj: lin(d, d, 4),
                linear1: lin(16, d, 5),
                linear2: lin(d, 16, 6),
                norm1: norm(),
                norm2: norm(),
            }],
        }
    }

    #[test]
    fn positional_encoding_matches_the_formula() {
        let pe = positional_encoding(20, 32);
        assert_eq!(pe[0], 0.0);
        assert_eq!(pe[1], 1.0);
        // pos 3, pair 1: div = exp(2 · -ln(10000)/32)
        let div = (2.0f32 * (-(10000f32.ln()) / 32.0)).exp();
        assert!((pe[3 * 32 + 2] - (3.0 * div).sin()).abs() < 1e-6);
        assert!((pe[3 * 32 + 3] - (3.0 * div).cos()).abs() < 1e-6);
    }

    #[test]
    fn layer_norm_normalizes() {
        let n = LayerNorm {
            w: vec![2.0; 4],
            b: vec![1.0; 4],
        };
        let mut x = [1.0, 2.0, 3.0, 4.0];
        n.apply(&mut x);
        let mean: f32 = x.iter().sum::<f32>() / 4.0;
        assert!((mean - 1.0).abs() < 1e-5);
        assert!((x[3] - x[0] - 2.0 * 3.0 / 1.25f32.sqrt()).abs() < 1e-3);
    }

    #[test]
    fn embedding_shape_and_layer_norm_outputs() {
        let enc = tiny_encoder();
        enc.validate().unwrap();
        let x = vec![[0.5f32; FEATURES]; 4];
        let e = enc.embed(&x, &[2, 3, 4, 9]);
        assert_eq!(e.len(), enc.embedding_len());
        assert_eq!(e.len(), 16);
        // After a post-norm layer every token has mean 0 (norm weights 1, bias 0), so the pooled
        // mean of the last block does too.
        let last: f32 = e[8..].iter().sum();
        assert!(last.abs() < 1e-4);
        let mut broken = enc.clone();
        broken.layers[0].linear2.b.pop();
        assert!(broken.validate().is_err());
    }

    #[test]
    fn context_scores_have_one_value_per_frame() {
        let enc = tiny_encoder();
        let heads = Heads {
            tok: vec![0.0; FEATURES],
            hc: lin(FEATURES, 8, 7),
            hi: lin(5, 8, 8),
        };
        heads.validate(&enc).unwrap();
        let x = vec![[0.25f32; FEATURES]; 4];
        let c = heads.context_scores(&enc, &x, &[2, 3, 4, 2]);
        assert_eq!((c.id_nll.len(), c.byte_error.len()), (4, 4));
        assert!(c.id_nll.iter().all(|v| *v > 0.0 && v.is_finite()));
        assert!(c.byte_error.iter().all(|v| *v >= 0.0));
    }
}
