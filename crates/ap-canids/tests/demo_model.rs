//! The bundled demo model on the simulated bus.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use ap_canids::{Attack, Detector, Scoring, Simulator, demo_model};

fn alarms(attack: Option<Attack>, seconds: f64) -> (usize, usize) {
    let model = Arc::new(demo_model().unwrap());
    let mut d = Detector::new(model, Scoring::Embedding, None).unwrap();
    let frames = Simulator::capture(11, seconds, attack);
    let mut alarm_frames = 0;
    let mut during_attack = 0;
    for f in &frames {
        if let Some(v) = d.push(&f.frame) {
            if v.alarm {
                alarm_frames += 1;
                if (3.0..7.1).contains(&v.time) {
                    during_attack += 1;
                }
            }
        }
    }
    (alarm_frames, during_attack)
}

#[test]
fn bundled_model_loads_and_matches_its_golden_vectors() {
    let m = demo_model().unwrap();
    assert!(!m.pretrained);
    assert_eq!(m.vocab.ids().len(), 27);
    assert!(m.verify().unwrap() < 2e-5);
    let s = m.scorer.as_ref().unwrap();
    assert_eq!((s.k, s.n, s.stride), (2, 3, 10));
}

#[test]
fn spoofing_raises_alarms_and_normal_traffic_does_not() {
    let (normal, _) = alarms(None, 8.0);
    assert_eq!(normal, 0, "no alarm on normal traffic");
    let (total, during) = alarms(Some(Attack::GearSpoofing), 8.0);
    assert!(during > 100, "{during} alarm verdicts during the attack");
    assert_eq!(total, during, "alarms only while the attack runs");
}
