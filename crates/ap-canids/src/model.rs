//! The model file: encoder weights exported from PyTorch, the CAN ID vocabulary, the fitted
//! scorers and golden vectors for checking the Rust inference against PyTorch.
//!
//! ```json
//! {"format": "ap-canids/1", "name": "micro", "pretrained": true, "description": "...",
//!  "window": 20, "architecture": {"d": 32, "heads": 2, "ff": 64, "blocks": 2},
//!  "can_ids": [688, 790, ...],
//!  "tensors": {"enc.proj.weight": {"shape": [32, 11], "data": [...]}, ...},
//!  "golden": [{"x": [...], "ids": [...], "embedding": [...]}],
//!  "scorer": {"kind": "mahalanobis", "mean": [...], "precision": [...], "shrinkage": 0.01,
//!             "threshold": 412.7, "percentile": 99.9, "k": 2, "n": 3, "stride": 1},
//!  "context": {"byte_norm": [...], "global": 0.004, "id": [mu, sd], "byte": [mu, sd],
//!              "threshold": 3.1, "percentile": 99.9}}
//! ```
//!
//! Tensor names are those of the training script's `MMM` module (`enc.*`, `tok`, `hc.*`, `hi.*`);
//! `scorer`, `context` and `golden` are optional.

use std::fmt;
use std::fmt::Write as _;

use ap_core::json::Json;

use crate::features::{FEATURES, FeatureExtractor, FrameFeatures, Vocab};
use crate::frame::Labelled;
use crate::nn::{
    ContextScores, Encoder, EncoderLayer, Heads, LayerNorm, Linear, positional_encoding,
};
use crate::stats::{Mahalanobis, par_map, percentile};

/// Format identifier of the model file.
pub const FORMAT: &str = "ap-canids/1";

/// Errors of loading or fitting a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelError(pub String);

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ModelError {}

fn err<T>(what: impl Into<String>) -> Result<T, ModelError> {
    Err(ModelError(what.into()))
}

/// The embedding scorer: squared Mahalanobis distance against a percentile threshold, with k-of-n
/// smoothing over windows taken every `stride` frames.
#[derive(Debug, Clone, PartialEq)]
pub struct Scorer {
    /// Mean and precision of normal embeddings.
    pub maha: Mahalanobis,
    /// Alarm threshold on the distance.
    pub threshold: f64,
    /// Percentile of normal validation scores the threshold was taken at.
    pub percentile: f64,
    /// Windows over the threshold needed among the last `n`.
    pub k: usize,
    /// Smoothing span in windows.
    pub n: usize,
    /// Frames between scored windows.
    pub stride: usize,
}

/// The context scorer for masquerades: the larger of the log-standardized masked-ID likelihood and
/// byte reconstruction error.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextScorer {
    /// Mean byte error per ID token on normal traffic.
    pub byte_norm: Vec<f32>,
    /// Overall mean byte error.
    pub global: f32,
    /// Mean and standard deviation of `ln(id score)` on normal windows.
    pub id: (f64, f64),
    /// Mean and standard deviation of `ln(byte score)` on normal windows.
    pub byte: (f64, f64),
    /// Alarm threshold on the combined score.
    pub threshold: f64,
    /// Percentile the threshold was taken at.
    pub percentile: f64,
}

impl ContextScorer {
    /// The two window scores before standardization: `(max ID NLL, max normalized byte error)`.
    #[must_use]
    pub fn raw(&self, c: &ContextScores, ids: &[usize]) -> (f64, f64) {
        let id = c.id_nll.iter().copied().fold(0.0f32, f32::max);
        let byte = c
            .byte_error
            .iter()
            .zip(ids)
            .map(|(e, &t)| {
                e / (self.byte_norm.get(t).copied().unwrap_or(self.global) + 0.1 * self.global)
            })
            .fold(0.0f32, f32::max);
        (f64::from(id), f64::from(byte))
    }

    /// The two standardized scores `(z of ID NLL, z of byte error)` of raw window scores.
    #[must_use]
    pub fn standardize(&self, (id, byte): (f64, f64)) -> (f64, f64) {
        let z = |v: f64, (mu, sd): (f64, f64)| ((v + 1e-6).ln() - mu) / sd;
        (z(id, self.id), z(byte, self.byte))
    }

    /// The combined score of a window.
    #[must_use]
    pub fn score(&self, c: &ContextScores, ids: &[usize]) -> f64 {
        let (id, byte) = self.standardize(self.raw(c, ids));
        id.max(byte)
    }
}

/// A window and the encoder output PyTorch computed for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Golden {
    /// Features, `window × 11`.
    pub x: Vec<FrameFeatures>,
    /// ID tokens.
    pub ids: Vec<usize>,
    /// Expected window embedding.
    pub embedding: Vec<f32>,
}

/// A window of consecutive frames.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    /// Features of the frames.
    pub x: Vec<FrameFeatures>,
    /// ID tokens of the frames.
    pub ids: Vec<usize>,
    /// Whether any frame in the window is injected, when the capture is labelled.
    pub attack: Option<bool>,
}

/// Longest warm-up of a stream, in seconds.
pub const WARMUP_LIMIT: f64 = 2.0;

/// Tracks the start of a stream. Until every vocabulary ID has appeared once (or
/// [`WARMUP_LIMIT`] has passed), windows still contain first frames of IDs, whose same-ID gap is
/// the 10 s placeholder, and score far above normal; they are not scored.
#[derive(Debug, Clone, Default)]
pub struct Warmup {
    start: Option<f64>,
    seen: std::collections::HashSet<u32>,
    done: bool,
}

impl Warmup {
    /// Notes a frame; returns whether the stream is warmed up.
    pub fn push(&mut self, vocab: &Vocab, id: u32, time: f64) -> bool {
        if self.done {
            return true;
        }
        let start = *self.start.get_or_insert(time);
        if vocab.token(id) >= 2 {
            self.seen.insert(id);
        }
        self.done = self.seen.len() >= vocab.ids().len() || time - start >= WARMUP_LIMIT;
        self.done
    }
}

/// Like [`windows`], but only windows that start after the warm-up (see [`Warmup`]): what the
/// fitting and the evaluation use, and what the detector scores.
#[must_use]
pub fn windows_after_warmup(
    frames: &[Labelled],
    vocab: &Vocab,
    window: usize,
    stride: usize,
) -> Vec<Window> {
    let sorted = sorted_by_time(frames);
    let mut w = Warmup::default();
    let first_warm = sorted
        .iter()
        .position(|l| w.push(vocab, l.frame.id, l.frame.time))
        .unwrap_or(sorted.len());
    cut(&sorted, vocab, window, stride, first_warm + 1)
}

/// Cuts a capture into windows every `stride` frames, after sorting it by time as the training
/// scripts do.
#[must_use]
pub fn windows(frames: &[Labelled], vocab: &Vocab, window: usize, stride: usize) -> Vec<Window> {
    cut(&sorted_by_time(frames), vocab, window, stride, 0)
}

fn sorted_by_time(frames: &[Labelled]) -> Vec<&Labelled> {
    let mut sorted: Vec<&Labelled> = frames.iter().collect();
    sorted.sort_by(|a, b| a.frame.time.total_cmp(&b.frame.time));
    sorted
}

/// Windows starting at `first` and every `stride` frames after it.
fn cut(
    sorted: &[&Labelled],
    vocab: &Vocab,
    window: usize,
    stride: usize,
    first: usize,
) -> Vec<Window> {
    let mut fx = FeatureExtractor::new();
    let feats: Vec<FrameFeatures> = sorted.iter().map(|l| fx.push(&l.frame)).collect();
    let toks: Vec<usize> = sorted.iter().map(|l| vocab.token(l.frame.id)).collect();
    let stride = stride.max(1);
    let mut out = Vec::new();
    let mut start = first;
    while start + window <= sorted.len() && window > 0 {
        let labels = sorted.get(start..start + window).unwrap_or_default();
        let attack = if labels.iter().any(|l| l.attack.is_none()) {
            None
        } else {
            Some(labels.iter().any(|l| l.attack == Some(true)))
        };
        out.push(Window {
            x: feats
                .get(start..start + window)
                .unwrap_or_default()
                .to_vec(),
            ids: toks.get(start..start + window).unwrap_or_default().to_vec(),
            attack,
        });
        start += stride;
    }
    out
}

/// A complete detector model.
#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    /// Short name (`micro`, `tiny`, `base`, ...).
    pub name: String,
    /// Whether the encoder was pre-trained (masked message modeling) or is randomly initialized.
    pub pretrained: bool,
    /// Free text: data set, training run.
    pub description: String,
    /// CAN ID vocabulary.
    pub vocab: Vocab,
    /// Encoder.
    pub encoder: Encoder,
    /// Pre-training heads, needed for context scores.
    pub heads: Option<Heads>,
    /// Windows with PyTorch's embeddings.
    pub golden: Vec<Golden>,
    /// Embedding scorer, once fitted.
    pub scorer: Option<Scorer>,
    /// Context scorer, once fitted.
    pub context: Option<ContextScorer>,
}

fn floats(j: &Json, what: &str) -> Result<Vec<f32>, ModelError> {
    let arr = j
        .as_array()
        .ok_or_else(|| ModelError(format!("{what} must be an array")))?;
    arr.iter()
        .map(|v| {
            #[allow(clippy::cast_possible_truncation)]
            let f = v.as_f64().map(|f| f as f32);
            f.ok_or_else(|| ModelError(format!("{what} holds a non-number")))
        })
        .collect()
}

fn doubles(j: Option<&Json>, what: &str) -> Result<Vec<f64>, ModelError> {
    let arr = j
        .and_then(Json::as_array)
        .ok_or_else(|| ModelError(format!("{what} must be an array")))?;
    arr.iter()
        .map(|v| {
            v.as_f64()
                .ok_or_else(|| ModelError(format!("{what} holds a non-number")))
        })
        .collect()
}

fn number(j: &Json, key: &str) -> Result<f64, ModelError> {
    j.get(key)
        .and_then(Json::as_f64)
        .ok_or_else(|| ModelError(format!("`{key}` must be a number")))
}

fn count(j: &Json, key: &str) -> Result<usize, ModelError> {
    j.get(key)
        .and_then(Json::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| ModelError(format!("`{key}` must be a non-negative integer")))
}

struct Tensors<'a>(&'a Json);

impl Tensors<'_> {
    fn get(&self, name: &str, shape: &[usize]) -> Result<Vec<f32>, ModelError> {
        let t = self
            .0
            .get(name)
            .ok_or_else(|| ModelError(format!("tensor `{name}` is missing")))?;
        let s: Vec<usize> = doubles(t.get("shape"), name)?
            .iter()
            .map(|v| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let u = *v as usize;
                u
            })
            .collect();
        if s != shape {
            return err(format!(
                "tensor `{name}` has shape {s:?}, expected {shape:?}"
            ));
        }
        let data = floats(t.get("data").unwrap_or(&Json::Null), name)?;
        if data.len() != shape.iter().product::<usize>() {
            return err(format!("tensor `{name}` has {} values", data.len()));
        }
        Ok(data)
    }

    fn linear(&self, name: &str, out: usize, inp: usize) -> Result<Linear, ModelError> {
        Ok(Linear {
            out,
            inp,
            w: self.get(&format!("{name}.weight"), &[out, inp])?,
            b: self.get(&format!("{name}.bias"), &[out])?,
        })
    }

    fn norm(&self, name: &str, d: usize) -> Result<LayerNorm, ModelError> {
        Ok(LayerNorm {
            w: self.get(&format!("{name}.weight"), &[d])?,
            b: self.get(&format!("{name}.bias"), &[d])?,
        })
    }
}

fn push_floats<T: fmt::Display>(out: &mut String, v: &[T]) {
    out.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{x}");
    }
    out.push(']');
}

fn push_tensor(out: &mut String, name: &str, shape: &[usize], data: &[f32]) {
    let _ = write!(out, "\"{name}\":{{\"shape\":");
    push_floats(out, shape);
    out.push_str(",\"data\":");
    push_floats(out, data);
    out.push_str("},");
}

fn json_string(s: &str) -> String {
    Json::from(s).to_string()
}

impl Model {
    /// Parses a model file and checks every tensor shape.
    pub fn from_json(text: &str) -> Result<Self, ModelError> {
        let root = Json::parse(text).map_err(|e| ModelError(format!("model file: {e}")))?;
        if root.get("format").and_then(Json::as_str) != Some(FORMAT) {
            return err(format!("not an {FORMAT} model file"));
        }
        let (vocab, encoder, heads) = Self::parse_network(&root)?;
        let golden = Self::parse_golden(&root, encoder.window)?;
        let scorer = Self::parse_scorer(&root, encoder.embedding_len())?;
        let context = Self::parse_context(&root, encoder.vocab)?;
        if context.is_some() && heads.is_none() {
            return err("a context scorer needs the pre-training heads");
        }
        Ok(Self {
            name: root
                .get("name")
                .and_then(Json::as_str)
                .unwrap_or("model")
                .to_owned(),
            pretrained: root
                .get("pretrained")
                .and_then(Json::as_bool)
                .unwrap_or(false),
            description: root
                .get("description")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned(),
            vocab,
            encoder,
            heads,
            golden,
            scorer,
            context,
        })
    }

    fn parse_network(root: &Json) -> Result<(Vocab, Encoder, Option<Heads>), ModelError> {
        let arch = root
            .get("architecture")
            .ok_or_else(|| ModelError("`architecture` is missing".into()))?;
        let (d, heads, ff, blocks) = (
            count(arch, "d")?,
            count(arch, "heads")?,
            count(arch, "ff")?,
            count(arch, "blocks")?,
        );
        let window = count(root, "window")?;
        let ids: Vec<u32> = doubles(root.get("can_ids"), "can_ids")?
            .iter()
            .map(|v| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let id = *v as u32;
                id
            })
            .collect();
        let vocab = Vocab::new(ids);
        let v = vocab.size();
        let t = Tensors(
            root.get("tensors")
                .ok_or_else(|| ModelError("`tensors` is missing".into()))?,
        );
        let mut layers = Vec::new();
        for i in 0..blocks {
            let p = format!("enc.layers.{i}");
            layers.push(EncoderLayer {
                in_proj: Linear {
                    out: 3 * d,
                    inp: d,
                    w: t.get(&format!("{p}.self_attn.in_proj_weight"), &[3 * d, d])?,
                    b: t.get(&format!("{p}.self_attn.in_proj_bias"), &[3 * d])?,
                },
                out_proj: t.linear(&format!("{p}.self_attn.out_proj"), d, d)?,
                linear1: t.linear(&format!("{p}.linear1"), ff, d)?,
                linear2: t.linear(&format!("{p}.linear2"), d, ff)?,
                norm1: t.norm(&format!("{p}.norm1"), d)?,
                norm2: t.norm(&format!("{p}.norm2"), d)?,
            });
        }
        let pe = if t.0.get("enc.pe").is_some() {
            t.get("enc.pe", &[window, d])?
        } else {
            positional_encoding(window, d)
        };
        let encoder = Encoder {
            d,
            heads,
            window,
            vocab: v,
            proj: t.linear("enc.proj", d, FEATURES)?,
            emb: t.get("enc.emb.weight", &[v, d])?,
            pe,
            layers,
        };
        encoder.validate().map_err(|e| ModelError(e.to_string()))?;
        let heads = if t.0.get("tok").is_some() {
            let h = Heads {
                tok: t.get("tok", &[FEATURES])?,
                hc: t.linear("hc", FEATURES, d)?,
                hi: t.linear("hi", v, d)?,
            };
            h.validate(&encoder)
                .map_err(|e| ModelError(e.to_string()))?;
            Some(h)
        } else {
            None
        };
        Ok((vocab, encoder, heads))
    }

    fn parse_golden(root: &Json, window: usize) -> Result<Vec<Golden>, ModelError> {
        Ok(match root.get("golden").and_then(Json::as_array) {
            None => Vec::new(),
            Some(list) => list
                .iter()
                .map(|g| {
                    let flat = floats(g.get("x").unwrap_or(&Json::Null), "golden x")?;
                    if flat.len() != window * FEATURES {
                        return err("golden x has the wrong length");
                    }
                    let x = flat
                        .chunks_exact(FEATURES)
                        .map(|c| {
                            let mut f = [0.0f32; FEATURES];
                            f.copy_from_slice(c);
                            f
                        })
                        .collect();
                    let ids = doubles(g.get("ids"), "golden ids")?
                        .iter()
                        .map(|v| {
                            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                            let t = *v as usize;
                            t
                        })
                        .collect();
                    let embedding = floats(
                        g.get("embedding").unwrap_or(&Json::Null),
                        "golden embedding",
                    )?;
                    Ok(Golden { x, ids, embedding })
                })
                .collect::<Result<_, _>>()?,
        })
    }

    fn parse_scorer(root: &Json, p: usize) -> Result<Option<Scorer>, ModelError> {
        Ok(match root.get("scorer") {
            None | Some(Json::Null) => None,
            Some(s) => {
                let mean = doubles(s.get("mean"), "scorer mean")?;
                let precision = doubles(s.get("precision"), "scorer precision")?;
                if mean.len() != p || precision.len() != p * p {
                    return err(format!("the scorer does not fit the {p}-number embedding"));
                }
                Some(Scorer {
                    maha: Mahalanobis {
                        mean,
                        precision,
                        shrinkage: s.get("shrinkage").and_then(Json::as_f64).unwrap_or(0.0),
                    },
                    threshold: number(s, "threshold")?,
                    percentile: number(s, "percentile")?,
                    k: count(s, "k")?.max(1),
                    n: count(s, "n")?.max(1),
                    stride: count(s, "stride")?.max(1),
                })
            }
        })
    }

    fn parse_context(root: &Json, v: usize) -> Result<Option<ContextScorer>, ModelError> {
        Ok(match root.get("context") {
            None | Some(Json::Null) => None,
            Some(c) => {
                let pair = |key: &str| -> Result<(f64, f64), ModelError> {
                    match doubles(c.get(key), key)?.as_slice() {
                        [mu, sd] if *sd > 0.0 => Ok((*mu, *sd)),
                        _ => err(format!("context `{key}` must be [mean, positive sd]")),
                    }
                };
                let byte_norm = floats(c.get("byte_norm").unwrap_or(&Json::Null), "byte_norm")?;
                if byte_norm.len() != v {
                    return err("context byte_norm must have one value per token");
                }
                #[allow(clippy::cast_possible_truncation)]
                let global = number(c, "global")? as f32;
                Some(ContextScorer {
                    byte_norm,
                    global,
                    id: pair("id")?,
                    byte: pair("byte")?,
                    threshold: number(c, "threshold")?,
                    percentile: number(c, "percentile")?,
                })
            }
        })
    }

    fn push_tensors(&self, o: &mut String) {
        let e = &self.encoder;
        let (d, v, w) = (e.d, e.vocab, e.window);
        push_tensor(o, "enc.proj.weight", &[d, FEATURES], &e.proj.w);
        push_tensor(o, "enc.proj.bias", &[d], &e.proj.b);
        push_tensor(o, "enc.emb.weight", &[v, d], &e.emb);
        push_tensor(o, "enc.pe", &[w, d], &e.pe);
        for (i, l) in e.layers.iter().enumerate() {
            let p = format!("enc.layers.{i}");
            push_tensor(
                o,
                &format!("{p}.self_attn.in_proj_weight"),
                &[3 * d, d],
                &l.in_proj.w,
            );
            push_tensor(
                o,
                &format!("{p}.self_attn.in_proj_bias"),
                &[3 * d],
                &l.in_proj.b,
            );
            for (name, lin) in [
                ("self_attn.out_proj", &l.out_proj),
                ("linear1", &l.linear1),
                ("linear2", &l.linear2),
            ] {
                push_tensor(
                    o,
                    &format!("{p}.{name}.weight"),
                    &[lin.out, lin.inp],
                    &lin.w,
                );
                push_tensor(o, &format!("{p}.{name}.bias"), &[lin.out], &lin.b);
            }
            for (name, n) in [("norm1", &l.norm1), ("norm2", &l.norm2)] {
                push_tensor(o, &format!("{p}.{name}.weight"), &[d], &n.w);
                push_tensor(o, &format!("{p}.{name}.bias"), &[d], &n.b);
            }
        }
        if let Some(h) = &self.heads {
            push_tensor(o, "tok", &[FEATURES], &h.tok);
            for (name, lin) in [("hc", &h.hc), ("hi", &h.hi)] {
                push_tensor(o, &format!("{name}.weight"), &[lin.out, lin.inp], &lin.w);
                push_tensor(o, &format!("{name}.bias"), &[lin.out], &lin.b);
            }
        }
    }

    /// Writes the model file.
    #[must_use]
    pub fn to_json(&self) -> String {
        let e = &self.encoder;
        let (d, w) = (e.d, e.window);
        let ff = e.layers.first().map_or(0, |l| l.linear1.out);
        let mut o = String::new();
        let _ = write!(
            o,
            "{{\"format\":\"{FORMAT}\",\"name\":{},\"pretrained\":{},\"description\":{},\"window\":{w},",
            json_string(&self.name),
            self.pretrained,
            json_string(&self.description)
        );
        let _ = write!(
            o,
            "\"architecture\":{{\"d\":{d},\"heads\":{},\"ff\":{ff},\"blocks\":{}}},\"can_ids\":",
            e.heads,
            e.layers.len()
        );
        push_floats(&mut o, self.vocab.ids());
        o.push_str(",\"tensors\":{");
        self.push_tensors(&mut o);
        o.pop(); // trailing comma
        o.push_str("},\"golden\":[");
        for (i, g) in self.golden.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            o.push_str("{\"x\":");
            push_floats(&mut o, &g.x.concat());
            o.push_str(",\"ids\":");
            push_floats(&mut o, &g.ids);
            o.push_str(",\"embedding\":");
            push_floats(&mut o, &g.embedding);
            o.push('}');
        }
        o.push(']');
        if let Some(s) = &self.scorer {
            o.push_str(",\"scorer\":{\"kind\":\"mahalanobis\",\"mean\":");
            push_floats(&mut o, &s.maha.mean);
            o.push_str(",\"precision\":");
            push_floats(&mut o, &s.maha.precision);
            let _ = write!(
                o,
                ",\"shrinkage\":{},\"threshold\":{},\"percentile\":{},\"k\":{},\"n\":{},\"stride\":{}}}",
                s.maha.shrinkage, s.threshold, s.percentile, s.k, s.n, s.stride
            );
        }
        if let Some(c) = &self.context {
            o.push_str(",\"context\":{\"byte_norm\":");
            push_floats(&mut o, &c.byte_norm);
            let _ = write!(
                o,
                ",\"global\":{},\"id\":[{},{}],\"byte\":[{},{}],\"threshold\":{},\"percentile\":{}}}",
                c.global, c.id.0, c.id.1, c.byte.0, c.byte.1, c.threshold, c.percentile
            );
        }
        o.push('}');
        o
    }

    /// Embeds the golden windows and returns the largest absolute difference to PyTorch's output.
    pub fn verify(&self) -> Result<f32, ModelError> {
        if self.golden.is_empty() {
            return err("the model file has no golden vectors");
        }
        let mut worst = 0.0f32;
        for g in &self.golden {
            let e = self.encoder.embed(&g.x, &g.ids);
            if e.len() != g.embedding.len() {
                return err("golden embedding has the wrong length");
            }
            for (a, b) in e.iter().zip(&g.embedding) {
                worst = worst.max((a - b).abs());
            }
        }
        Ok(worst)
    }

    /// Embedding score of a window (`None` without a fitted scorer).
    #[must_use]
    pub fn score(&self, w: &Window) -> Option<f64> {
        let s = self.scorer.as_ref()?;
        Some(s.maha.distance(&self.encoder.embed(&w.x, &w.ids)))
    }

    /// Context score of a window (`None` without heads or a fitted context scorer).
    #[must_use]
    pub fn context_score(&self, w: &Window) -> Option<f64> {
        let (h, c) = (self.heads.as_ref()?, self.context.as_ref()?);
        Some(c.score(&h.context_scores(&self.encoder, &w.x, &w.ids), &w.ids))
    }

    /// Fits the embedding scorer on attack-free windows: Ledoit-Wolf on `train`, threshold at the
    /// `pct` percentile of the scores of `val`.
    pub fn fit_scorer(
        &mut self,
        train: &[Window],
        val: &[Window],
        pct: f64,
        (k, n): (usize, usize),
        stride: usize,
    ) -> Result<(), ModelError> {
        let emb: Vec<Vec<f32>> = par_map(train, |w| self.encoder.embed(&w.x, &w.ids));
        let maha =
            Mahalanobis::fit(&emb).ok_or_else(|| ModelError("too few training windows".into()))?;
        let scores: Vec<f64> = par_map(val, |w| maha.distance(&self.encoder.embed(&w.x, &w.ids)));
        let threshold =
            percentile(&scores, pct).ok_or_else(|| ModelError("no validation windows".into()))?;
        self.scorer = Some(Scorer {
            maha,
            threshold,
            percentile: pct,
            k: k.max(1),
            n: n.max(k).max(1),
            stride: stride.max(1),
        });
        Ok(())
    }

    /// Fits the context scorer: per-ID byte error on `train`, standardization and threshold on
    /// `val`. Needs the pre-training heads.
    pub fn fit_context(
        &mut self,
        train: &[Window],
        val: &[Window],
        pct: f64,
    ) -> Result<(), ModelError> {
        let heads = self
            .heads
            .as_ref()
            .ok_or_else(|| ModelError("the model has no pre-training heads".into()))?;
        let v = self.encoder.vocab;
        let (mut sum, mut cnt) = (vec![0.0f64; v], vec![0u64; v]);
        let fitted = par_map(train, |w| heads.context_scores(&self.encoder, &w.x, &w.ids));
        for (w, c) in train.iter().zip(&fitted) {
            for (e, &t) in c.byte_error.iter().zip(&w.ids) {
                if let (Some(s), Some(n)) = (sum.get_mut(t), cnt.get_mut(t)) {
                    *s += f64::from(*e);
                    *n += 1;
                }
            }
        }
        let total: u64 = cnt.iter().sum();
        if total == 0 {
            return err("too few training windows");
        }
        #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
        let global = (sum.iter().sum::<f64>() / total as f64) as f32;
        #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
        let byte_norm: Vec<f32> = sum
            .iter()
            .zip(&cnt)
            .map(|(s, &n)| {
                if n >= 20 {
                    (s / n as f64) as f32
                } else {
                    global
                }
            })
            .collect();
        let mut scorer = ContextScorer {
            byte_norm,
            global,
            id: (0.0, 1.0),
            byte: (0.0, 1.0),
            threshold: 0.0,
            percentile: pct,
        };
        let raw: Vec<(f64, f64)> = par_map(val, |w| {
            scorer.raw(&heads.context_scores(&self.encoder, &w.x, &w.ids), &w.ids)
        });
        let stat = |vals: Vec<f64>| {
            #[allow(clippy::cast_precision_loss)]
            let n = vals.len().max(1) as f64;
            let logs: Vec<f64> = vals.iter().map(|v| (v + 1e-6).ln()).collect();
            let mu = logs.iter().sum::<f64>() / n;
            let sd = (logs.iter().map(|l| (l - mu).powi(2)).sum::<f64>() / n).sqrt() + 1e-9;
            (mu, sd)
        };
        scorer.id = stat(raw.iter().map(|r| r.0).collect());
        scorer.byte = stat(raw.iter().map(|r| r.1).collect());
        let combined: Vec<f64> = raw
            .iter()
            .map(|&r| {
                let (i, b) = scorer.standardize(r);
                i.max(b)
            })
            .collect();
        scorer.threshold =
            percentile(&combined, pct).ok_or_else(|| ModelError("no validation windows".into()))?;
        self.context = Some(scorer);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::frame::Frame;
    use crate::nn::Linear;

    fn lin(out: usize, inp: usize, seed: u32) -> Linear {
        let mut s = seed;
        let mut next = || {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            #[allow(clippy::cast_precision_loss)]
            let v = (s >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
            v * 0.5
        };
        Linear {
            out,
            inp,
            w: (0..out * inp).map(|_| next()).collect(),
            b: (0..out).map(|_| next()).collect(),
        }
    }

    /// A small random model over IDs 0x100..0x104 with heads.
    pub(crate) fn small_model() -> Model {
        let (d, w) = (8, 6);
        let vocab = Vocab::new(vec![0x100, 0x101, 0x102, 0x103]);
        let v = vocab.size();
        let norm = || LayerNorm {
            w: vec![1.0; d],
            b: vec![0.0; d],
        };
        let encoder = Encoder {
            d,
            heads: 2,
            window: w,
            vocab: v,
            proj: lin(d, FEATURES, 11),
            emb: lin(v, d, 12).w,
            pe: positional_encoding(w, d),
            layers: vec![EncoderLayer {
                in_proj: lin(3 * d, d, 13),
                out_proj: lin(d, d, 14),
                linear1: lin(16, d, 15),
                linear2: lin(d, 16, 16),
                norm1: norm(),
                norm2: norm(),
            }],
        };
        let heads = Heads {
            tok: vec![0.1; FEATURES],
            hc: lin(FEATURES, d, 17),
            hi: lin(v, d, 18),
        };
        Model {
            name: "test".into(),
            pretrained: false,
            description: "unit test".into(),
            vocab,
            encoder,
            heads: Some(heads),
            golden: Vec::new(),
            scorer: None,
            context: None,
        }
    }

    /// Periodic traffic on four IDs with a counter byte; `attack` adds a fast-repeating forged frame.
    pub(crate) fn traffic(seconds: f64, attack: bool) -> Vec<Labelled> {
        let mut out = Vec::new();
        let mut t = 0.0;
        let mut k = 0u32;
        while t < seconds {
            for (i, id) in [0x100u32, 0x101, 0x102, 0x103].iter().enumerate() {
                let counter = u8::try_from((k + u32::try_from(i).unwrap_or(0)) % 16).unwrap_or(0);
                out.push(Labelled {
                    frame: Frame::new(
                        t + 0.0007 * f64::from(u32::try_from(i).unwrap_or(0)),
                        *id,
                        &[counter, 0x40, 0x10, 0, 0, 0, 0, 0],
                    ),
                    attack: Some(false),
                });
            }
            if attack {
                out.push(Labelled {
                    frame: Frame::new(t + 0.0031, 0x101, &[0xFF; 8]),
                    attack: Some(true),
                });
                out.push(Labelled {
                    frame: Frame::new(t + 0.0062, 0x101, &[0xFF; 8]),
                    attack: Some(true),
                });
            }
            t += 0.01;
            k += 1;
        }
        out
    }

    #[test]
    fn json_round_trip_keeps_everything() {
        let mut m = small_model();
        let normal = traffic(4.0, false);
        let ws = windows(&normal, &m.vocab, 6, 3);
        let (train, val) = ws.split_at(ws.len() * 3 / 4);
        m.fit_scorer(train, val, 99.0, (2, 3), 1).unwrap();
        m.fit_context(&train[..40], &val[..30], 99.0).unwrap();
        m.golden = vec![Golden {
            x: train[0].x.clone(),
            ids: train[0].ids.clone(),
            embedding: m.encoder.embed(&train[0].x, &train[0].ids),
        }];
        let text = m.to_json();
        let back = Model::from_json(&text).unwrap();
        assert_eq!(back.encoder, m.encoder);
        assert_eq!(back.heads, m.heads);
        assert_eq!(back.vocab, m.vocab);
        assert_eq!(back.golden, m.golden);
        let (a, b) = (back.scorer.as_ref().unwrap(), m.scorer.as_ref().unwrap());
        assert!((a.threshold - b.threshold).abs() < 1e-9 * b.threshold.abs().max(1.0));
        assert_eq!((a.k, a.n, a.stride), (2, 3, 1));
        assert!(back.verify().unwrap() < 1e-6);
        assert_eq!(
            back.context.as_ref().unwrap().byte_norm,
            m.context.as_ref().unwrap().byte_norm
        );
    }

    #[test]
    fn scorer_separates_attacks_from_normal_windows() {
        let mut m = small_model();
        let normal = traffic(6.0, false);
        let ws = windows(&normal, &m.vocab, 6, 2);
        let (train, val) = ws.split_at(ws.len() * 2 / 3);
        m.fit_scorer(train, val, 99.0, (1, 1), 1).unwrap();
        let thr = m.scorer.as_ref().unwrap().threshold;
        let attack = traffic(2.0, true);
        let aw = windows(&attack, &m.vocab, 6, 1);
        let attacked: Vec<f64> = aw
            .iter()
            .filter(|w| w.attack == Some(true))
            .map(|w| m.score(w).unwrap())
            .collect();
        let over = attacked.iter().filter(|s| **s > thr).count();
        assert!(
            over * 10 > attacked.len() * 9,
            "{over} of {} attack windows over the threshold",
            attacked.len()
        );
    }

    #[test]
    fn malformed_files_are_rejected() {
        let m = small_model();
        let good = m.to_json();
        assert!(Model::from_json(&good).is_ok());
        for (bad, why) in [
            (good.replace(FORMAT, "other/1"), "not an"),
            (
                good.replace(
                    "\"enc.proj.bias\":{\"shape\":[8]",
                    "\"enc.proj.bias\":{\"shape\":[9]",
                ),
                "shape",
            ),
            (good.replace("\"d\":8", "\"d\":7"), "shape"),
            (good.replace("\"blocks\":1", "\"blocks\":2"), "missing"),
        ] {
            let e = Model::from_json(&bad).unwrap_err().0;
            assert!(e.contains(why), "{e}");
        }
        assert!(m.verify().is_err(), "no golden vectors");
    }

    #[test]
    fn windows_sort_and_label() {
        let v = Vocab::new(vec![1, 2]);
        let frames = vec![
            Labelled {
                frame: Frame::new(0.2, 1, &[]),
                attack: Some(false),
            },
            Labelled {
                frame: Frame::new(0.1, 2, &[]),
                attack: Some(true),
            },
            Labelled {
                frame: Frame::new(0.3, 9, &[]),
                attack: Some(false),
            },
        ];
        let w = windows(&frames, &v, 2, 1);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].ids, [3, 2], "sorted by time: ID 2 first");
        assert_eq!((w[0].attack, w[1].attack), (Some(true), Some(false)));
        assert_eq!(w[1].ids[1], 0, "unknown ID");
        let ws = windows(&frames, &v, 4, 1);
        assert!(ws.is_empty(), "{ws:?}");
    }

    #[test]
    fn warm_windows_skip_the_first_frames_of_ids() {
        let m = small_model();
        let normal = traffic(3.0, false);
        let all = windows(&normal, &m.vocab, 6, 1);
        let warm = windows_after_warmup(&normal, &m.vocab, 6, 1);
        // The fourth frame completes the vocabulary; windows holding a first frame are dropped.
        assert_eq!(all.len() - warm.len(), 4);
        assert_eq!(warm[0], all[4]);
        let mut w = Warmup::default();
        assert!(!w.push(&m.vocab, 0x100, 0.0));
        assert!(!w.push(&m.vocab, 0x999, 0.5), "unknown IDs do not count");
        assert!(w.push(&m.vocab, 0x100, 2.0), "the limit ends the warm-up");
    }
}
