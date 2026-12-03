//! The Rust pipeline against the independent NumPy/pandas/scikit-learn reference
//! (`Tools/canids/reference.py fixtures`), which follows the training scripts and PyTorch.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use ap_canids::features::Vocab;
use ap_canids::frame::parse_capture;
use ap_canids::model::{Model, windows};
use ap_canids::stats::Mahalanobis;
use ap_core::json::Json;

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn floats(j: &Json) -> Vec<f64> {
    j.as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap())
        .collect()
}

#[test]
fn features_and_tokens_match_the_training_scripts() {
    let doc = Json::parse(&fixture("features.json")).unwrap();
    let (frames, skipped) = parse_capture(doc.get("capture").unwrap().as_str().unwrap());
    assert_eq!(skipped, 0);
    let ids: Vec<u32> = floats(doc.get("can_ids").unwrap())
        .iter()
        .map(|v| *v as u32)
        .collect();
    let vocab = Vocab::new(ids);
    let expected = doc.get("features").unwrap().as_array().unwrap();
    let tokens = floats(doc.get("tokens").unwrap());
    // Windows of one frame at stride 1 give every frame's features in time order.
    let w = windows(&frames, &vocab, 1, 1);
    assert_eq!(w.len(), expected.len());
    let mut worst = 0.0f64;
    for ((win, exp), tok) in w.iter().zip(expected).zip(&tokens) {
        for (a, b) in win.x[0].iter().zip(floats(exp)) {
            worst = worst.max((f64::from(*a) - b).abs());
        }
        assert_eq!(win.ids[0], *tok as usize);
    }
    assert!(worst < 1e-6, "largest feature difference {worst:e}");
}

#[test]
fn encoder_matches_the_reference_forward_pass() {
    let m = Model::from_json(&fixture("reference_micro.json")).unwrap();
    assert_eq!(
        (
            m.encoder.d,
            m.encoder.heads,
            m.encoder.layers.len(),
            m.encoder.vocab
        ),
        (32, 2, 2, 29)
    );
    assert_eq!(m.encoder.embedding_len(), 96);
    let worst = m.verify().unwrap();
    assert!(worst < 2e-5, "largest embedding difference {worst:e}");
    let heads = m.heads.as_ref().unwrap();
    let expected = Json::parse(&fixture("context_scores.json")).unwrap();
    for (k, g) in m.golden.iter().take(2).enumerate() {
        let c = heads.context_scores(&m.encoder, &g.x, &g.ids);
        let row = |key: &str| floats(&expected.get(key).unwrap().as_array().unwrap()[k]);
        for (a, b) in c.id_nll.iter().zip(row("id_nll")) {
            assert!(
                (f64::from(*a) - b).abs() < 1e-4 * b.abs().max(1.0),
                "ID NLL {a} vs {b}"
            );
        }
        for (a, b) in c.byte_error.iter().zip(row("byte_error")) {
            assert!(
                (f64::from(*a) - b).abs() < 1e-4 * b.abs().max(1e-3),
                "byte error {a} vs {b}"
            );
        }
    }
}

#[test]
fn ledoit_wolf_matches_scikit_learn() {
    let doc = Json::parse(&fixture("ledoit_wolf.json")).unwrap();
    let samples: Vec<Vec<f32>> = doc
        .get("samples")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|r| floats(r).iter().map(|v| *v as f32).collect())
        .collect();
    let m = Mahalanobis::fit(&samples).unwrap();
    let shrinkage = doc.get("shrinkage").unwrap().as_f64().unwrap();
    assert!(
        (m.shrinkage - shrinkage).abs() < 1e-9,
        "{} vs {shrinkage}",
        m.shrinkage
    );
    for (a, b) in m.mean.iter().zip(floats(doc.get("location").unwrap())) {
        assert!((a - b).abs() < 1e-9);
    }
    let precision = floats(doc.get("precision").unwrap());
    let scale = precision.iter().fold(0.0f64, |a, b| a.max(b.abs()));
    for (a, b) in m.precision.iter().zip(&precision) {
        assert!((a - b).abs() < 1e-8 * scale, "{a} vs {b}");
    }
    for (s, d) in samples.iter().zip(floats(doc.get("distances").unwrap())) {
        let r = m.distance(s);
        assert!((r - d).abs() < 1e-7 * d.max(1.0), "{r} vs {d}");
    }
}
