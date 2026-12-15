//! Statistics of the scorer: the Ledoit-Wolf covariance estimate and Mahalanobis distance (as
//! scikit-learn computes them), percentiles (`numpy.percentile`'s linear interpolation) and the
//! detection metrics of the paper.

/// A fitted Mahalanobis scorer.
#[derive(Debug, Clone, PartialEq)]
pub struct Mahalanobis {
    /// Mean of the normal embeddings.
    pub mean: Vec<f64>,
    /// Inverse of the shrunk covariance, row-major `p × p`.
    pub precision: Vec<f64>,
    /// Ledoit-Wolf shrinkage that was used.
    pub shrinkage: f64,
}

impl Mahalanobis {
    /// Fits the scorer to `samples` (rows of equal length) with Ledoit-Wolf shrinkage, exactly as
    /// `sklearn.covariance.LedoitWolf().fit(samples)`. `None` for fewer than two samples.
    #[must_use]
    pub fn fit(samples: &[Vec<f32>]) -> Option<Self> {
        let p = samples.first()?.len();
        if samples.len() < 2 || p == 0 || samples.iter().any(|s| s.len() != p) {
            return None;
        }
        #[allow(clippy::cast_precision_loss)]
        let n = samples.len() as f64;
        let mut mean = vec![0.0f64; p];
        for s in samples {
            for (m, v) in mean.iter_mut().zip(s) {
                *m += f64::from(*v);
            }
        }
        for m in &mut mean {
            *m /= n;
        }
        let centred: Vec<Vec<f64>> = samples
            .iter()
            .map(|s| {
                s.iter()
                    .zip(&mean)
                    .map(|(v, m)| f64::from(*v) - m)
                    .collect()
            })
            .collect();
        // Empirical covariance S = XᵀX / n.
        let mut cov = vec![0.0f64; p * p];
        for x in &centred {
            for i in 0..p {
                let xi = x.get(i).copied().unwrap_or(0.0);
                for (j, c) in cov
                    .get_mut(i * p..(i + 1) * p)
                    .unwrap_or_default()
                    .iter_mut()
                    .enumerate()
                {
                    *c += xi * x.get(j).copied().unwrap_or(0.0);
                }
            }
        }
        for c in &mut cov {
            *c /= n;
        }
        // Shrinkage (sklearn.covariance.ledoit_wolf_shrinkage).
        let trace: f64 = (0..p)
            .map(|i| cov.get(i * p + i).copied().unwrap_or(0.0))
            .sum();
        #[allow(clippy::cast_precision_loss)]
        let pf = p as f64;
        let mu = trace / pf;
        let mut beta_sum = 0.0; // Σᵢⱼ Σₖ x²ₖᵢ x²ₖⱼ
        let mut delta_sum = 0.0; // Σᵢⱼ (Σₖ xₖᵢ xₖⱼ)²
        let mut x2 = vec![0.0f64; p * p];
        for x in &centred {
            for i in 0..p {
                let a = x.get(i).copied().unwrap_or(0.0).powi(2);
                for (j, c) in x2
                    .get_mut(i * p..(i + 1) * p)
                    .unwrap_or_default()
                    .iter_mut()
                    .enumerate()
                {
                    *c += a * x.get(j).copied().unwrap_or(0.0).powi(2);
                }
            }
        }
        beta_sum += x2.iter().sum::<f64>();
        delta_sum += cov.iter().map(|c| (c * n).powi(2)).sum::<f64>();
        let delta_ = delta_sum / (n * n);
        let beta = (beta_sum / n - delta_) / (pf * n);
        let delta = (delta_ - 2.0 * mu * trace + pf * mu * mu) / pf;
        let beta = beta.min(delta);
        let shrinkage = if beta == 0.0 { 0.0 } else { beta / delta };
        let mut shrunk = cov;
        for (k, c) in shrunk.iter_mut().enumerate() {
            *c *= 1.0 - shrinkage;
            if k % (p + 1) == 0 {
                *c += shrinkage * mu;
            }
        }
        Some(Self {
            precision: invert_spd(&shrunk, p)?,
            mean,
            shrinkage,
        })
    }

    /// Squared Mahalanobis distance of `x` (what scikit-learn's `mahalanobis` returns).
    #[must_use]
    pub fn distance(&self, x: &[f32]) -> f64 {
        let p = self.mean.len();
        let diff: Vec<f64> = x
            .iter()
            .zip(&self.mean)
            .map(|(v, m)| f64::from(*v) - m)
            .collect();
        let mut total = 0.0;
        for (i, di) in diff.iter().enumerate() {
            let row = self.precision.get(i * p..(i + 1) * p).unwrap_or_default();
            total += di * row.iter().zip(&diff).map(|(a, b)| a * b).sum::<f64>();
        }
        total
    }
}

/// Inverts a symmetric positive-definite matrix by Cholesky decomposition.
fn invert_spd(a: &[f64], p: usize) -> Option<Vec<f64>> {
    let at = |m: &[f64], i: usize, j: usize| m.get(i * p + j).copied().unwrap_or(0.0);
    let mut l = vec![0.0f64; p * p];
    for i in 0..p {
        for j in 0..=i {
            let s: f64 = (0..j).map(|k| at(&l, i, k) * at(&l, j, k)).sum();
            let v = if i == j {
                let d = at(a, i, i) - s;
                if d <= 0.0 || !d.is_finite() {
                    return None;
                }
                d.sqrt()
            } else {
                (at(a, i, j) - s) / at(&l, j, j)
            };
            if let Some(c) = l.get_mut(i * p + j) {
                *c = v;
            }
        }
    }
    // inv(A) = inv(L)ᵀ inv(L)
    let mut li = vec![0.0f64; p * p];
    for i in 0..p {
        if let Some(c) = li.get_mut(i * p + i) {
            *c = 1.0 / at(&l, i, i);
        }
        for j in 0..i {
            let s: f64 = (j..i).map(|k| at(&l, i, k) * at(&li, k, j)).sum();
            if let Some(c) = li.get_mut(i * p + j) {
                *c = -s / at(&l, i, i);
            }
        }
    }
    let mut inv = vec![0.0f64; p * p];
    for i in 0..p {
        for j in 0..p {
            let s: f64 = (i.max(j)..p).map(|k| at(&li, k, i) * at(&li, k, j)).sum();
            if let Some(c) = inv.get_mut(i * p + j) {
                *c = s;
            }
        }
    }
    Some(inv)
}

/// The `q`-th percentile (0-100) with linear interpolation, as `numpy.percentile`. `None` when
/// `values` is empty.
#[must_use]
pub fn percentile(values: &[f64], q: f64) -> Option<f64> {
    let mut v: Vec<f64> = values.iter().copied().filter(|x| !x.is_nan()).collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    #[allow(clippy::cast_precision_loss)]
    let pos = q.clamp(0.0, 100.0) / 100.0 * (v.len() - 1) as f64;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(v.len() - 1);
    #[allow(clippy::cast_precision_loss)]
    let frac = pos - lo as f64;
    let (a, b) = (v.get(lo).copied()?, v.get(hi).copied()?);
    Some(a + (b - a) * frac)
}

/// Area under the ROC curve (ties count half). `None` without both classes.
#[must_use]
pub fn auroc(labels: &[bool], scores: &[f64]) -> Option<f64> {
    let mut idx: Vec<usize> = (0..labels.len().min(scores.len())).collect();
    idx.sort_by(|&a, &b| {
        scores
            .get(a)
            .unwrap_or(&0.0)
            .total_cmp(scores.get(b).unwrap_or(&0.0))
    });
    let (mut rank_sum, mut pos, mut i) = (0.0f64, 0usize, 0usize);
    while i < idx.len() {
        let s = idx
            .get(i)
            .and_then(|&k| scores.get(k))
            .copied()
            .unwrap_or(0.0);
        let mut j = i;
        while j < idx.len() && idx.get(j).and_then(|&k| scores.get(k)).copied() == Some(s) {
            j += 1;
        }
        #[allow(clippy::cast_precision_loss)]
        let avg = (i + j + 1) as f64 / 2.0; // ranks i+1 ..= j
        for &k in idx.get(i..j).unwrap_or_default() {
            if labels.get(k).copied().unwrap_or(false) {
                rank_sum += avg;
                pos += 1;
            }
        }
        i = j;
    }
    let neg = idx.len() - pos;
    if pos == 0 || neg == 0 {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let (p, n) = (pos as f64, neg as f64);
    Some((rank_sum - p * (p + 1.0) / 2.0) / (p * n))
}

/// Confusion counts and the derived metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Metrics {
    /// True positives.
    pub tp: u64,
    /// False positives.
    pub fp: u64,
    /// True negatives.
    pub tn: u64,
    /// False negatives.
    pub fn_: u64,
}

impl Metrics {
    /// Counts `predicted` against `labels`.
    #[must_use]
    pub fn count(labels: &[bool], predicted: &[bool]) -> Self {
        let mut m = Self::default();
        for (&y, &p) in labels.iter().zip(predicted) {
            match (y, p) {
                (true, true) => m.tp += 1,
                (false, true) => m.fp += 1,
                (false, false) => m.tn += 1,
                (true, false) => m.fn_ += 1,
            }
        }
        m
    }

    #[allow(clippy::cast_precision_loss)]
    fn ratio(a: u64, b: u64) -> f64 {
        if b == 0 { 0.0 } else { a as f64 / b as f64 }
    }

    /// Precision.
    #[must_use]
    pub fn precision(&self) -> f64 {
        Self::ratio(self.tp, self.tp + self.fp)
    }

    /// Recall (true positive rate).
    #[must_use]
    pub fn recall(&self) -> f64 {
        Self::ratio(self.tp, self.tp + self.fn_)
    }

    /// F1 score.
    #[must_use]
    pub fn f1(&self) -> f64 {
        let (p, r) = (self.precision(), self.recall());
        if p + r == 0.0 {
            0.0
        } else {
            2.0 * p * r / (p + r)
        }
    }

    /// False positive rate.
    #[must_use]
    pub fn fpr(&self) -> f64 {
        Self::ratio(self.fp, self.fp + self.tn)
    }
}

/// k-of-n smoothing over consecutive windows: an alarm when at least `k` of the last `n` windows
/// (this one included) are over the threshold, as `numpy.convolve(pred, ones(n))[:len] >= k`.
#[must_use]
pub fn smooth(over: &[bool], k: usize, n: usize) -> Vec<bool> {
    let mut out = Vec::with_capacity(over.len());
    let mut count = 0usize;
    for (i, &o) in over.iter().enumerate() {
        count += usize::from(o);
        if i >= n && over.get(i - n).copied().unwrap_or(false) {
            count -= 1;
        }
        out.push(count >= k);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_like_numpy() {
        let v = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile(&v, 50.0), Some(2.5));
        assert_eq!(percentile(&v, 100.0), Some(4.0));
        assert!((percentile(&v, 99.0).unwrap() - 3.97).abs() < 1e-12);
        assert_eq!(percentile(&[], 50.0), None);
    }

    #[test]
    fn auroc_with_ties() {
        assert_eq!(
            auroc(&[false, false, true, true], &[0.1, 0.2, 0.8, 0.9]),
            Some(1.0)
        );
        assert_eq!(auroc(&[false, true], &[0.5, 0.5]), Some(0.5));
        assert_eq!(
            auroc(&[true, false, true, false], &[0.1, 0.9, 0.2, 0.8]),
            Some(0.0)
        );
        assert_eq!(auroc(&[true, true], &[0.1, 0.2]), None);
    }

    #[test]
    fn metrics_and_smoothing() {
        let m = Metrics::count(
            &[true, true, false, false, true],
            &[true, false, true, false, true],
        );
        assert_eq!((m.tp, m.fp, m.tn, m.fn_), (2, 1, 1, 1));
        assert!((m.f1() - 2.0 / 3.0).abs() < 1e-12);
        assert!((m.fpr() - 0.5).abs() < 1e-12);
        let over = [true, false, true, false, false, true, true];
        assert_eq!(
            smooth(&over, 2, 3),
            [false, false, true, false, false, false, true]
        );
        assert_eq!(smooth(&over, 1, 1), over);
    }

    #[test]
    fn mahalanobis_of_independent_axes() {
        // Two axes with variances 1 and 4 and many samples: little shrinkage, distance ≈ x²/σ².
        let mut s = 7u64;
        let mut gauss = || {
            let mut u = || {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                #[allow(clippy::cast_precision_loss)]
                let v = (s >> 11) as f64 / (1u64 << 53) as f64;
                v
            };
            (-2.0 * u().max(1e-12).ln()).sqrt() * (2.0 * std::f64::consts::PI * u()).cos()
        };
        #[allow(clippy::cast_possible_truncation)]
        let samples: Vec<Vec<f32>> = (0..20_000)
            .map(|_| vec![gauss() as f32, (2.0 * gauss()) as f32])
            .collect();
        let m = Mahalanobis::fit(&samples).unwrap();
        assert!(m.shrinkage < 0.05, "{}", m.shrinkage);
        let d = m.distance(&[3.0, 0.0]);
        assert!((d - 9.0).abs() < 1.0, "{d}");
        let d = m.distance(&[0.0, 4.0]);
        assert!((d - 4.0).abs() < 0.6, "{d}");
        assert!(Mahalanobis::fit(&[vec![1.0]]).is_none());
        assert!(
            invert_spd(&[1.0, 2.0, 2.0, 1.0], 2).is_none(),
            "not positive definite"
        );
    }
}

/// Applies `f` to every item on all available cores and returns the results in order.
///
/// Scoring real captures means hundreds of thousands of encoder passes; windows are independent,
/// so they are split into one contiguous chunk per core.
pub fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    if threads <= 1 || items.len() < 2 * threads {
        return items.iter().map(&f).collect();
    }
    let f = &f;
    std::thread::scope(|s| {
        let handles: Vec<_> = items
            .chunks(items.len().div_ceil(threads))
            .map(|chunk| s.spawn(move || chunk.iter().map(f).collect::<Vec<R>>()))
            .collect();
        let mut out = Vec::with_capacity(items.len());
        for h in handles {
            match h.join() {
                Ok(part) => out.extend(part),
                Err(e) => std::panic::resume_unwind(e),
            }
        }
        out
    })
}

#[cfg(test)]
mod par_tests {
    use super::par_map;

    #[test]
    fn par_map_keeps_order() {
        let v: Vec<u64> = (0..1000).collect();
        assert_eq!(
            par_map(&v, |x| x * 2),
            v.iter().map(|x| x * 2).collect::<Vec<_>>()
        );
        let out = par_map(&[] as &[u64], |x| *x);
        assert!(out.is_empty(), "{out:?}");
    }
}
