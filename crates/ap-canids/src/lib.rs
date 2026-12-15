//! Self-supervised intrusion detection on the CAN bus, as a sensor of the intrusion detection
//! system manager.
//!
//! This is the inference side of *Self-Supervised Masked Message Modeling for Label-Free and
//! Real-Time Intrusion Detection on Automotive CAN Bus* (B. Magdy, A. Abdelhamed). A small
//! Transformer is pre-trained in PyTorch on attack-free traffic by masking parts of 20-frame
//! windows and predicting them; no attack label is used. Here the trained encoder runs in safe Rust:
//!
//! 1. [`features`]: each frame becomes the paper's 11 features plus an ID token;
//! 2. [`nn`]: the encoder embeds every window (PyTorch `TransformerEncoderLayer` semantics);
//! 3. [`stats`]: a Ledoit-Wolf Mahalanobis distance from normal traffic scores the window, and a
//!    percentile of normal validation scores is the threshold; k-of-n smoothing lowers false alarms;
//! 4. [`detector`]: the streaming detector turns frames into verdicts, which the platform reports
//!    to IdsM as security events.
//!
//! For masquerade attacks, where forged frames replace real ones and timing stays normal, the
//! pre-training heads give *context scores* (masked-ID likelihood and byte reconstruction).
//!
//! The model file ([`model`]) holds the PyTorch weights (exported by
//! `Tools/canids/export_model.py`), golden vectors to check this inference against PyTorch, and
//! the fitted scorers. [`frame`] reads `candump` logs (ROAD) and the Car Hacking Dataset; [`sim`]
//! is a simulated vehicle bus with that data set's attacks.

// Linear algebra and the model code use the usual one-letter names (d, h, k, n, x, ...).
#![allow(clippy::many_single_char_names)]

pub mod detector;
pub mod features;
pub mod frame;
pub mod model;
pub mod nn;
pub mod sim;
pub mod stats;

pub use detector::{Detector, Scoring, Verdict};
pub use frame::{Frame, Labelled};
pub use model::{Model, ModelError, Window, windows};
pub use sim::{Attack, Simulator};

/// The model bundled for demos (`models/demo-micro.json`, rebuilt by
/// `Tools/canids/build_demo_model.sh`): the micro encoder *without* pre-training, which the paper
/// shows is enough for flooding, fuzzing and spoofing but not for masquerades, with a scorer fitted
/// on the simulated bus of [`sim`].
pub const DEMO_MODEL: &str = include_str!("../models/demo-micro.json");

/// Loads [`DEMO_MODEL`].
pub fn demo_model() -> Result<Model, ModelError> {
    Model::from_json(DEMO_MODEL)
}
