#!/usr/bin/env bash
# Rebuilds the model bundled with ap-canids (crates/ap-canids/models/demo-micro.json) and evaluates it.
#
# The encoder is the paper's untrained control: the micro architecture with PyTorch's default
# initialization (written by reference.py, as no PyTorch is needed here). Its Mahalanobis scorer is
# fitted in Rust on simulated attack-free traffic. Replace it with a pre-trained encoder exported from
# the training scripts (export_model.py) and fitted on real captures for anything beyond the demo.
set -euo pipefail
REPO=$(cd "$(dirname "$0")/../.." && pwd)
B="$REPO/target/release/ap-canids"
W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
cargo build --release -q -p ap-canids --manifest-path "$REPO/Cargo.toml"
"$B" simulate --seconds 120 --seed 1 --out "$W/train.csv"
"$B" simulate --seconds 40 --seed 2 --out "$W/val.csv"
python3 -I "$REPO/Tools/canids/reference.py" demo-encoder --train "$W/train.csv" --arch micro --seed 0 \
    --out "$W/encoder.json" --description "micro encoder with PyTorch's default initialization (seed 0), the paper's untrained-encoder control; scorer fitted on 120 s of simulated attack-free traffic (Tools/canids/build_demo_model.sh). For real vehicles use a pre-trained export (Tools/canids/export_model.py)."
"$B" verify --model "$W/encoder.json"
"$B" fit --model "$W/encoder.json" --train "$W/train.csv" --val "$W/val.csv" --percentile 99.9 --k 2 --n 3 \
    --stride 10 --out "$REPO/crates/ap-canids/models/demo-micro.json"
"$B" simulate --seconds 120 --seed 5 --out "$W/normal.csv" > /dev/null
for a in dos fuzzy gear rpm masquerade; do "$B" simulate --seconds 30 --seed 3 --attack "$a" --out "$W/$a.csv" > /dev/null; done
cd "$W"
"$B" eval --model "$REPO/crates/ap-canids/models/demo-micro.json" --stride 10 dos.csv fuzzy.csv gear.csv rpm.csv masquerade.csv normal.csv
