# CAN intrusion detection tools

Tools around `crates/ap-canids`, the Rust inference of the self-supervised CAN IDS (SSL paper).

| File | Needs | What it does |
|---|---|---|
| `export_model.py` | torch, numpy | Writes an `ap-canids/1` model file from a trained `MMM` module or a saved `state_dict`, with golden vectors computed by PyTorch. |
| `reference.py` | numpy, pandas, scikit-learn | Independent reference of the pipeline: parity fixtures for the Rust tests (`fixtures DIR`) and an untrained encoder (`demo-encoder`). |
| `build_demo_model.sh` | the above, cargo | Rebuilds `crates/ap-canids/models/demo-micro.json` and evaluates it on simulated attacks. |

Workflow with a trained model, and the results of the bundled demo model: `doc/rust-rewrite.md`,
section *CAN intrusion detection (SSL model)*.
