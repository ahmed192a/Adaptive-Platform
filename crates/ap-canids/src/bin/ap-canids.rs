//! `ap-canids`: the self-supervised CAN intrusion detector on the command line.
//!
//! ```text
//! ap-canids info     --model M                       what the model file holds
//! ap-canids verify   --model M                       compare the Rust inference with the stored golden vectors
//! ap-canids fit      --model M --train F[,F] --val F[,F] --out OUT [--percentile 99.9] [--k 2] [--n 3]
//!                    [--stride 1] [--fit-windows 20000] [--context] [--context-windows 2000]
//!                                                    fit the scorer on attack-free captures
//! ap-canids eval     --model M [--scoring embedding|context] [--stride 10] [--scores-out CSV] FILE...
//!                                                    detection metrics on labelled captures
//! ap-canids run      --model M (--replay FILE | --can ADDR --can-peer ADDR) [--scoring ...]
//!                                                    report alarms on a capture or a live virtual CAN bus
//! ap-canids simulate --seconds N --out FILE [--attack dos|fuzzy|gear|rpm|masquerade] [--seed N]
//!                                                    a simulated capture in the Car Hacking CSV format
//! ```
//!
//! Captures are `candump -l` logs or Car Hacking Dataset files; labels come from the latter.

#![allow(clippy::many_single_char_names)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ap_canids::frame::parse_capture;
use ap_canids::model::{Model, Window, windows_after_warmup};
use ap_canids::stats::{Metrics, auroc, par_map, smooth};
use ap_canids::{Attack, Detector, Frame, Labelled, Scoring, Simulator};
use ap_diag::isotp::{CanInterface, UdpCan};

type Res<T> = Result<T, String>;

struct Args {
    flags: BTreeMap<String, String>,
    switches: Vec<String>,
    files: Vec<String>,
}

impl Args {
    fn parse(raw: impl Iterator<Item = String>) -> Res<Self> {
        let mut a = Self {
            flags: BTreeMap::new(),
            switches: Vec::new(),
            files: Vec::new(),
        };
        let mut it = raw.peekable();
        while let Some(x) = it.next() {
            if let Some(name) = x.strip_prefix("--") {
                if name == "context" {
                    a.switches.push(name.to_owned());
                    continue;
                }
                let v = it.next().ok_or_else(|| format!("--{name} needs a value"))?;
                a.flags.insert(name.to_owned(), v);
            } else {
                a.files.push(x);
            }
        }
        Ok(a)
    }

    fn get(&self, k: &str) -> Option<&str> {
        self.flags.get(k).map(String::as_str)
    }

    fn need(&self, k: &str) -> Res<&str> {
        self.get(k).ok_or_else(|| format!("--{k} is required"))
    }

    fn num<T: std::str::FromStr>(&self, k: &str, default: T) -> Res<T> {
        self.get(k).map_or(Ok(default), |v| {
            v.parse()
                .map_err(|_| format!("--{k}: `{v}` is not a number"))
        })
    }
}

fn load_model(path: &str) -> Res<Model> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    Model::from_json(&text).map_err(|e| format!("{path}: {e}"))
}

fn load_capture(path: &str) -> Res<Vec<Labelled>> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let (frames, skipped) = parse_capture(&text);
    if frames.is_empty() {
        return Err(format!("{path}: no CAN frames found"));
    }
    if skipped > 0 {
        eprintln!("{path}: skipped {skipped} malformed lines");
    }
    Ok(frames)
}

fn scoring(a: &Args) -> Res<Scoring> {
    match a.get("scoring").unwrap_or("embedding") {
        "embedding" => Ok(Scoring::Embedding),
        "context" => Ok(Scoring::Context),
        other => Err(format!(
            "--scoring: unknown `{other}` (embedding or context)"
        )),
    }
}

fn info(a: &Args) -> Res<String> {
    let m = load_model(a.need("model")?)?;
    let e = &m.encoder;
    let params: usize = e.proj.w.len()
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
            .sum::<usize>();
    let mut o = format!(
        "{} ({})\n{}\nencoder: d={} heads={} blocks={} window={} vocabulary={} ({} CAN IDs), {params} parameters\n",
        m.name,
        if m.pretrained {
            "pre-trained"
        } else {
            "randomly initialized"
        },
        m.description,
        e.d,
        e.heads,
        e.layers.len(),
        e.window,
        e.vocab,
        m.vocab.ids().len()
    );
    let _ = writeln!(
        o,
        "pre-training heads: {}",
        if m.heads.is_some() { "yes" } else { "no" }
    );
    let _ = writeln!(o, "golden vectors: {}", m.golden.len());
    match &m.scorer {
        Some(s) => {
            let _ = writeln!(
                o,
                "embedding scorer: threshold {:.3} (p{}), {}-of-{} smoothing, stride {}, shrinkage {:.4}",
                s.threshold, s.percentile, s.k, s.n, s.stride, s.maha.shrinkage
            );
        }
        None => o.push_str("embedding scorer: not fitted\n"),
    }
    if let Some(c) = &m.context {
        let _ = writeln!(
            o,
            "context scorer: threshold {:.3} (p{})",
            c.threshold, c.percentile
        );
    }
    Ok(o)
}

fn verify(a: &Args) -> Res<String> {
    let m = load_model(a.need("model")?)?;
    let worst = m.verify().map_err(|e| e.to_string())?;
    if worst > 2e-4 {
        return Err(format!(
            "largest difference to the stored embeddings {worst:.2e} is above 2e-4"
        ));
    }
    Ok(format!(
        "{} golden windows match the stored embeddings (largest difference {worst:.2e})\n",
        m.golden.len()
    ))
}

fn gather(paths: &str, m: &Model, target: usize) -> Res<Vec<Window>> {
    let mut all = Vec::new();
    for p in paths.split(',').filter(|p| !p.is_empty()) {
        let frames = load_capture(p)?;
        if frames.iter().any(|f| f.attack == Some(true)) {
            return Err(format!(
                "{p} contains injected frames; fit on attack-free captures only"
            ));
        }
        all.push(frames);
    }
    let total: usize = all.iter().map(Vec::len).sum();
    let stride = (total / target.max(1)).max(1);
    Ok(all
        .iter()
        .flat_map(|f| windows_after_warmup(f, &m.vocab, m.encoder.window, stride))
        .collect())
}

fn fit(a: &Args) -> Res<String> {
    let mut m = load_model(a.need("model")?)?;
    let target = a.num("fit-windows", 20_000usize)?;
    let train = gather(a.need("train")?, &m, target)?;
    let val = gather(a.need("val")?, &m, target / 2)?;
    let pct = a.num("percentile", 99.9f64)?;
    let (k, n, stride) = (
        a.num("k", 2usize)?,
        a.num("n", 3usize)?,
        a.num("stride", 1usize)?,
    );
    let started = Instant::now();
    m.fit_scorer(&train, &val, pct, (k, n), stride)
        .map_err(|e| e.to_string())?;
    let mut o = format!(
        "embedding scorer fitted on {} windows, threshold p{pct} of {} validation windows = {:.3} ({:.1} s)\n",
        train.len(),
        val.len(),
        m.scorer.as_ref().map_or(0.0, |s| s.threshold),
        started.elapsed().as_secs_f64()
    );
    if a.switches.iter().any(|s| s == "context") {
        let few = |w: &[Window], n: usize| -> Vec<Window> {
            w.iter()
                .step_by((w.len() / n).max(1))
                .take(n)
                .cloned()
                .collect()
        };
        let many = a.num("context-windows", 2000usize)?;
        m.fit_context(&few(&train, many), &few(&val, many), pct)
            .map_err(|e| e.to_string())?;
        let _ = writeln!(
            o,
            "context scorer threshold {:.3}",
            m.context.as_ref().map_or(0.0, |c| c.threshold)
        );
    }
    let out = a.need("out")?;
    std::fs::write(out, m.to_json()).map_err(|e| format!("{out}: {e}"))?;
    let _ = writeln!(o, "wrote {out}");
    Ok(o)
}

/// Scores of the windows of one labelled capture: `(label, score, components)`, where the
/// components are the standardized ID and byte scores of the context scorer.
type Scored = (bool, f64, Option<(f64, f64)>);

fn score_windows(m: &Model, ws: &[Window], scoring: Scoring) -> Res<Vec<Scored>> {
    if ws.iter().any(|w| w.attack.is_none()) {
        return Err("the capture has no labels (use the Car Hacking CSV format)".into());
    }
    let label = |w: &Window| w.attack.unwrap_or(false);
    match scoring {
        Scoring::Embedding => {
            let s = m
                .scorer
                .as_ref()
                .ok_or("the model has no fitted embedding scorer")?;
            Ok(par_map(ws, |w| {
                (
                    label(w),
                    s.maha.distance(&m.encoder.embed(&w.x, &w.ids)),
                    None,
                )
            }))
        }
        Scoring::Context => {
            let (Some(h), Some(c)) = (m.heads.as_ref(), m.context.as_ref()) else {
                return Err("the model has no fitted context scorer".into());
            };
            Ok(par_map(ws, |w| {
                let z = c.standardize(c.raw(&h.context_scores(&m.encoder, &w.x, &w.ids), &w.ids));
                (label(w), z.0.max(z.1), Some(z))
            }))
        }
    }
}

/// Metrics of scored windows, as in the paper (a window is an attack if any frame is): a readable
/// summary and a `RESULT {json}` line.
fn report(
    name: &str,
    scored: &[Scored],
    threshold: f64,
    (k, n): (usize, usize),
    scoring: &str,
) -> String {
    let labels: Vec<bool> = scored.iter().map(|s| s.0).collect();
    let values: Vec<f64> = scored.iter().map(|s| s.1).collect();
    let over: Vec<bool> = values.iter().map(|s| *s > threshold).collect();
    let at_threshold = Metrics::count(&labels, &over);
    let smoothed = Metrics::count(&labels, &smooth(&over, k, n));
    let attacks = labels.iter().filter(|l| **l).count();
    let auc = auroc(&labels, &values);
    let part = |pick: fn(&(f64, f64)) -> f64| -> Option<f64> {
        let v: Option<Vec<f64>> = scored.iter().map(|s| s.2.as_ref().map(pick)).collect();
        v.and_then(|v| auroc(&labels, &v))
    };
    let (auc_id, auc_byte) = (part(|z| z.0), part(|z| z.1));
    let num = |v: Option<f64>| v.map_or_else(|| "null".to_owned(), |v| format!("{v:.6}"));
    let mut o = format!(
        "{name}: {} windows ({attacks} attack), AUROC {}\n  threshold:    F1 {:.4}  precision {:.4}  recall {:.4}  FPR {:.2} %\n  {k}-of-{n}:       F1 {:.4}  precision {:.4}  recall {:.4}  FPR {:.2} %\n",
        scored.len(),
        auc.map_or_else(|| "n/a".to_owned(), |v| format!("{v:.4}")),
        at_threshold.f1(),
        at_threshold.precision(),
        at_threshold.recall(),
        100.0 * at_threshold.fpr(),
        smoothed.f1(),
        smoothed.precision(),
        smoothed.recall(),
        100.0 * smoothed.fpr()
    );
    if auc_id.is_some() {
        let _ = writeln!(
            o,
            "  AUROC of the parts: masked ID {}  masked bytes {}",
            num(auc_id),
            num(auc_byte)
        );
    }
    let _ = writeln!(
        o,
        "RESULT {{\"file\":{},\"scoring\":\"{scoring}\",\"windows\":{},\"attacks\":{attacks},\"auroc\":{},\"auroc_id\":{},\"auroc_byte\":{},\"threshold\":{threshold},\"f1\":{:.6},\"precision\":{:.6},\"recall\":{:.6},\"fpr\":{:.6},\"f1_smoothed\":{:.6},\"fpr_smoothed\":{:.6}}}",
        ap_core::json::Json::String(name.to_owned()),
        scored.len(),
        num(auc),
        num(auc_id),
        num(auc_byte),
        at_threshold.f1(),
        at_threshold.precision(),
        at_threshold.recall(),
        at_threshold.fpr(),
        smoothed.f1(),
        smoothed.fpr()
    );
    o
}

fn eval(a: &Args) -> Res<String> {
    let m = load_model(a.need("model")?)?;
    let sc = scoring(a)?;
    let stride = a.num("stride", 10usize)?;
    if a.files.is_empty() {
        return Err("eval needs at least one capture".into());
    }
    let (threshold, k, n, name) = match sc {
        Scoring::Embedding => {
            let s = m
                .scorer
                .as_ref()
                .ok_or("the model has no fitted embedding scorer")?;
            (s.threshold, s.k, s.n, "embedding")
        }
        Scoring::Context => (
            m.context
                .as_ref()
                .ok_or("the model has no fitted context scorer")?
                .threshold,
            1,
            1,
            "context",
        ),
    };
    let mut dump = String::new();
    let mut o = String::new();
    for (i, f) in a.files.iter().enumerate() {
        let frames = load_capture(f)?;
        let ws = windows_after_warmup(&frames, &m.vocab, m.encoder.window, stride);
        let scored = score_windows(&m, &ws, sc)?;
        o.push_str(&report(f, &scored, threshold, (k, n), name));
        for (j, (y, s, z)) in scored.iter().enumerate() {
            let (zi, zb) = z.unwrap_or((f64::NAN, f64::NAN));
            let _ = writeln!(dump, "{i},{j},{},{s},{zi},{zb}", u8::from(*y));
        }
    }
    if let Some(path) = a.get("scores-out") {
        let header = "file,window,attack,score,z_id,z_byte\n";
        std::fs::write(path, format!("{header}{dump}")).map_err(|e| format!("{path}: {e}"))?;
        let _ = writeln!(o, "wrote {path}");
    }
    Ok(o)
}

/// Prints the start and end of each alarm.
struct AlarmPrinter {
    active: bool,
    alarms: usize,
}

impl AlarmPrinter {
    fn feed(&mut self, v: Option<ap_canids::Verdict>) {
        let Some(v) = v else { return };
        if v.alarm && !self.active {
            self.alarms += 1;
            println!(
                "ALARM  t={:.3}s frame {} score {:.1} > {:.1}",
                v.time, v.frame, v.score, v.threshold
            );
        } else if !v.alarm && self.active {
            println!("clear  t={:.3}s frame {}", v.time, v.frame);
        }
        self.active = v.alarm;
    }
}

fn run(a: &Args) -> Res<String> {
    let m = Arc::new(load_model(a.need("model")?)?);
    let stride = a
        .get("stride")
        .map(str::parse)
        .transpose()
        .map_err(|_| "--stride must be a number".to_owned())?;
    let mut d = Detector::new(Arc::clone(&m), scoring(a)?, stride).map_err(|e| e.to_string())?;
    let mut p = AlarmPrinter {
        active: false,
        alarms: 0,
    };
    if let Some(path) = a.get("replay") {
        let mut frames = load_capture(path)?;
        frames.sort_by(|x, y| x.frame.time.total_cmp(&y.frame.time));
        let started = Instant::now();
        for f in &frames {
            p.feed(d.push(&f.frame));
        }
        let secs = started.elapsed().as_secs_f64();
        #[allow(clippy::cast_precision_loss)]
        let rate = frames.len() as f64 / secs.max(1e-9);
        return Ok(format!(
            "{} frames, {} alarms, {rate:.0} frames/s\n",
            frames.len(),
            p.alarms
        ));
    }
    let bind = a.need("can")?;
    let peer = a
        .need("can-peer")?
        .parse()
        .map_err(|e| format!("--can-peer: {e}"))?;
    let bus = UdpCan::bind(bind, vec![peer]).map_err(|e| format!("--can {bind}: {e}"))?;
    println!("listening on the virtual CAN bus at {bind}");
    let epoch = Instant::now();
    loop {
        match bus.recv(Duration::from_secs(1)) {
            Ok(Some(f)) => {
                let frame = Frame::new(epoch.elapsed().as_secs_f64(), f.id, f.data());
                p.feed(d.push(&frame));
            }
            Ok(None) => {}
            Err(e) => return Err(format!("CAN bus: {e}")),
        }
    }
}

fn simulate(a: &Args) -> Res<String> {
    let seconds = a.num("seconds", 30.0f64)?;
    let attack = a
        .get("attack")
        .map(|s| Attack::parse(s).ok_or_else(|| format!("--attack: unknown `{s}`")))
        .transpose()?;
    let frames = Simulator::capture(a.num("seed", 1u64)?, seconds, attack);
    let mut text = String::with_capacity(frames.len() * 48);
    for f in &frames {
        let _ = write!(
            text,
            "{:.6},{:04x},{}",
            f.frame.time, f.frame.id, f.frame.dlc
        );
        for b in f.frame.data.iter().take(usize::from(f.frame.dlc)) {
            let _ = write!(text, ",{b:02x}");
        }
        text.push_str(if f.attack == Some(true) {
            ",T\n"
        } else {
            ",R\n"
        });
    }
    let out = a.need("out")?;
    std::fs::write(out, text).map_err(|e| format!("{out}: {e}"))?;
    let injected = frames.iter().filter(|f| f.attack == Some(true)).count();
    Ok(format!(
        "wrote {} frames ({injected} injected) to {out}\n",
        frames.len()
    ))
}

const USAGE: &str = "usage: ap-canids info|verify|fit|eval|run|simulate --model FILE ... (see the crate documentation)";

fn main() -> ExitCode {
    let mut raw = std::env::args().skip(1);
    let cmd = raw.next().unwrap_or_default();
    let result = Args::parse(raw).and_then(|a| match cmd.as_str() {
        "info" => info(&a),
        "verify" => verify(&a),
        "fit" => fit(&a),
        "eval" => eval(&a),
        "run" => run(&a),
        "simulate" => simulate(&a),
        _ => Err(USAGE.into()),
    });
    match result {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("ap-canids: {e}");
            ExitCode::FAILURE
        }
    }
}
