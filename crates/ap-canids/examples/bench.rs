//! Inference speed of a model file: `cargo run --release -p ap-canids --example bench -- MODEL`.
//!
//! Times the window embedding (one encoder pass) and the context scores (3 × window passes) on
//! the model's golden windows, on one thread.

use std::time::Instant;

use ap_canids::Model;

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: bench MODEL");
        std::process::exit(2);
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{path}: {e}");
            std::process::exit(1);
        }
    };
    let m = match Model::from_json(&text) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{path}: {e}");
            std::process::exit(1);
        }
    };
    let windows: Vec<_> = m
        .golden
        .iter()
        .map(|g| (g.x.clone(), g.ids.clone()))
        .collect();
    if windows.is_empty() {
        eprintln!("{path}: no golden windows to time");
        std::process::exit(1);
    }
    let rounds = 200;
    let t = Instant::now();
    let mut sink = 0.0f32;
    for _ in 0..rounds {
        for (x, ids) in &windows {
            sink += m.encoder.embed(x, ids).first().copied().unwrap_or(0.0);
        }
    }
    #[allow(clippy::cast_precision_loss)]
    let n = (rounds * windows.len()) as f64;
    let embed = t.elapsed().as_secs_f64() / n;
    println!(
        "embedding: {:.1} µs per window ({:.0} windows/s)",
        embed * 1e6,
        1.0 / embed
    );
    if let Some(h) = m.heads.as_ref() {
        let rounds = 10;
        let t = Instant::now();
        for _ in 0..rounds {
            for (x, ids) in &windows {
                sink += h
                    .context_scores(&m.encoder, x, ids)
                    .id_nll
                    .first()
                    .copied()
                    .unwrap_or(0.0);
            }
        }
        #[allow(clippy::cast_precision_loss)]
        let n = (rounds * windows.len()) as f64;
        let ctx = t.elapsed().as_secs_f64() / n;
        println!(
            "context scores: {:.2} ms per window ({:.0} windows/s)",
            ctx * 1e3,
            1.0 / ctx
        );
    }
    std::hint::black_box(sink);
}
