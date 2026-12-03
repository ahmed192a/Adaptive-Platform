#!/usr/bin/env bash
# End-to-end run of the Rust platform: execution management starts every platform process from a
# generated manifest, then the script exercises diagnostics, an over-the-air update, a crashing
# supervised process with recovery, and a clean shutdown.
#
#   scripts/rust-platform-demo.sh [RUN_DIR]
#
# PREPARE_ONLY=1 only builds and writes the run directory (key, packages, manifests); the demo video
# recorder (Tools/demo/record_rust_demo.py) uses that. SKIP_BUILD=1 skips the build.
#
# Ports used on 127.0.0.1: 8080 (dashboard), 8888 (update server), 13400 (DoIP), 13500-13501/udp
# (virtual CAN bus).
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
RUN="${1:-/tmp/ap-rust-platform}"
BIN="$REPO/target/release"
step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }

if [ "${SKIP_BUILD:-}" != 1 ]; then
  step "Building (release)"
  cargo build --release --workspace --manifest-path "$REPO/Cargo.toml" 2>&1 | tail -1
fi

rm -rf "$RUN" && mkdir -p "$RUN/manifests" "$RUN/cloud" "$RUN/build"
cd "$RUN"
cp "$REPO/App/Manifests/machine_manifest.json" manifests/

step "Provisioning the package-signing key and publishing radar_app 1.0.0"
PUB=$("$BIN/apctl" keygen "$RUN/signer.seed")
echo "trusted public key: $PUB"
publish() {
  printf '#!/bin/sh\necho "radar_app %s running"\n' "$1" > build/radar_app
  "$BIN/apctl" pkg build --name radar_app --version "$1" --fg FG_2 --key signer.seed \
    --out "cloud/radar_app-$1.apkg" build/radar_app
}
publish 1.0.0

cat > manifests/phm_manifest.json <<JSON
{"Phm_manifest": {"Supervised_entities": [
  {"Name": "supervised", "Function_group": "FG_2",
   "Alive": [{"Name": "worker_alive", "Checkpoint": 1, "Cycle_ms": 500, "Min": 3, "Max": 8, "Tolerance": 1}]}
]}}
JSON

cat > manifests/execution_manifest.json <<JSON
{"Execution_manifest": {"Execution_manifest_id": "rust_platform", "Process": [
  {"Process_name": "sm", "Executable": "$BIN/ap-sm", "Startup_timeout_ms": 5000,
   "Arguments": ["--control", "em.sock", "--service", "sm.sock", "--no-startup"],
   "Mode_dependent_startup_configs": [{"FunctionGroupDependencies": [
     {"Function_group": "MachineFG", "Modes": "Starting-up,Running"}]}]},
  {"Process_name": "phm", "Executable": "$BIN/ap-phm", "Startup_timeout_ms": 5000,
   "Arguments": ["--manifest", "manifests/phm_manifest.json", "--socket", "phm.sock", "--sm", "sm.sock",
                 "--service", "phm-svc.sock"],
   "Mode_dependent_startup_configs": [{"FunctionGroupDependencies": [
     {"Function_group": "MachineFG", "Modes": "Running"}]}]},
  {"Process_name": "ucm", "Executable": "$BIN/ap-ucm", "Startup_timeout_ms": 5000,
   "Arguments": ["--root", "ucm", "--trust", "$PUB", "--service", "ucm.sock", "--sm", "sm.sock"],
   "Mode_dependent_startup_configs": [{"FunctionGroupDependencies": [
     {"Function_group": "MachineFG", "Modes": "Running"}]}]},
  {"Process_name": "diag_ecu", "Executable": "$BIN/ap-diag-ecu", "Arguments": ["--bind", "127.0.0.1:13400",
     "--can", "127.0.0.1:13500", "--can-peer", "127.0.0.1:13501", "--dtc-store", "dtc.kv"],
   "Mode_dependent_startup_configs": [{"FunctionGroupDependencies": [
     {"Function_group": "MachineFG", "Modes": "Running"}]}]},
  {"Process_name": "radar", "Executable": "$BIN/radar", "Arguments": ["--serve", "radar.sock"],
   "Startup_timeout_ms": 3000, "Termination_timeout_ms": 1000,
   "Restart": {"Attempts": 2, "Window_ms": 60000}, "Resources": {"Nice": 5, "Cpu_affinity": [0]},
   "Mode_dependent_startup_configs": [{"FunctionGroupDependencies": [
     {"Function_group": "MachineFG", "Modes": "Running"}]}]},
  {"Process_name": "dashboard", "Executable": "$BIN/ap-dashboard",
   "Arguments": ["--bind", "127.0.0.1:8080", "--data", "dashboard", "--em-control", "em.sock", "--ucm", "ucm.sock",
                 "--phm", "phm-svc.sock"],
   "Mode_dependent_startup_configs": [{"FunctionGroupDependencies": [
     {"Function_group": "MachineFG", "Modes": "Running"}]}]},
  {"Process_name": "ota", "Executable": "$BIN/ap-ota",
   "Arguments": ["--server", "http://127.0.0.1:8888", "--ucm", "ucm.sock", "--cache", "ota-cache", "--interval", "2"],
   "Mode_dependent_startup_configs": [{"FunctionGroupDependencies": [
     {"Function_group": "MachineFG", "Modes": "Running"}, {"Function_group": "FG_1", "Modes": "on"}]}]},
  {"Process_name": "supervised", "Executable": "$BIN/supervised-service",
   "Arguments": ["--fail-after", "15", "--phm", "phm.sock"],
   "Mode_dependent_startup_configs": [{"FunctionGroupDependencies": [
     {"Function_group": "MachineFG", "Modes": "Running"}, {"Function_group": "FG_2", "Modes": "on"}]}]}
]}}
JSON
"$BIN/apctl" manifest validate manifests | tail -8
if [ "${PREPARE_ONLY:-}" = 1 ]; then exit 0; fi

step "Starting the update server (off-board) and execution management"
"$BIN/ap-cloud" --dir cloud --bind 127.0.0.1:8888 > cloud.log 2>&1 &
CLOUD=$!
"$BIN/ap-em" --root "$RUN" --manifests manifests --control em.sock --autostart < /dev/null > em.log 2>&1 &
EM=$!
trap 'kill $CLOUD 2>/dev/null || true; kill $EM 2>/dev/null || true' EXIT
for _ in $(seq 50); do [ -S ucm.sock ] && [ -S radar.sock ] && [ -S phm.sock ] && break; sleep 0.1; done
sleep 0.5
"$BIN/apctl" em running --control em.sock
grep "reported Running" em.log | sed 's/^/  /'
echo "radar runs with nice $(ps -o ni= -p "$(pgrep -f 'radar --serve' | head -1)" | tr -d ' ') on CPU $(taskset -cp "$(pgrep -f 'radar --serve' | head -1)" | sed 's/.*: //')"

step "Execution management restarts a crashed process under its restart policy"
pkill -KILL -f 'radar --serve'
for _ in $(seq 30); do grep -q "radar ended" em.log && [ -S radar.sock ] && break; sleep 0.1; done
grep "radar ended" em.log | sed 's/^/  /'

step "Diagnostics: scripted UDS session over DoIP"
"$BIN/ap-uds-tester" --ecu 127.0.0.1:13400 | tail -3

step "Diagnostics: the same ECU over ISO-TP on a virtual CAN bus"
can() { "$BIN/ap-uds-tester" --can 127.0.0.1:13501 --can-peer 127.0.0.1:13500 --send "$1"; }
echo "VIN (segmented response): $(can 22F190)"
echo "DTCs after the session cleared them: $(can 190A)"

step "Intrusion detection on the CAN bus: the self-supervised model (ap-canids)"
MODEL="$REPO/crates/ap-canids/models/demo-micro.json"
"$BIN/ap-canids" verify --model "$MODEL"
for a in gear dos masquerade; do "$BIN/ap-canids" simulate --seconds 20 --seed 3 --attack "$a" --out "can_$a.csv" > /dev/null; done
"$BIN/ap-canids" eval --model "$MODEL" can_gear.csv can_dos.csv can_masquerade.csv

step "Communication: radar client against the radar process"
timeout 10 "$BIN/radar" --client radar.sock

step "Over-the-air update: FG_1 on starts the OTA client"
"$BIN/apctl" em set FG_1 on --control em.sock
for _ in $(seq 50); do "$BIN/apctl" ucm info --ucm ucm.sock | grep -q "radar_app 1.0.0" && break; sleep 0.2; done
"$BIN/apctl" ucm info --ucm ucm.sock
publish 1.1.0
for _ in $(seq 50); do "$BIN/apctl" ucm info --ucm ucm.sock | grep -q "radar_app 1.1.0" && break; sleep 0.2; done
"$BIN/apctl" ucm info --ucm ucm.sock
sh "ucm/clusters/radar_app/$( "$BIN/apctl" per get ucm/ucm.db cluster.radar_app.slot )/radar_app"

step "Health: a process that stops reporting checkpoints to health management"
"$BIN/apctl" em set FG_2 on --control em.sock
for _ in $(seq 300); do grep -q "exhausted" processes/redirected/phm.txt && break; sleep 0.1; done
grep -E "expired|state management" processes/redirected/phm.txt | sed 's/^/  /'

step "Shutdown"
"$BIN/apctl" em set MachineFG off --control em.sock
wait $EM || true
tail -2 em.log
echo
echo "Logs of every process: $RUN/processes/redirected/"
