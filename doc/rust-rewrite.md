# Rust implementation

Branch `rust/rewrite` implements the platform as a Cargo workspace of 21 crates (about 34 000 lines,
320 tests) written in safe Rust with only the standard library. The C++ tree is untouched and stays
as the reference; nothing under `crates/` depends on it except the manifests in `App/Manifests`, which
both implementations read.

[![Rust platform demo](img/rust-platform-demo.gif)](img/rust-platform-demo.mp4)

The video is recorded by `Tools/demo/record_rust_demo.py` (`python3 -I Tools/demo/record_rust_demo.py --gif`
after `cargo build --release --workspace`). It starts the whole platform, drives the console in Chrome,
asserts the outcome of every step and re-encodes the recording to `doc/img/rust-platform-demo.mp4` and `.gif`.

## Quick start

```sh
cargo test --workspace                       # every crate, plus end-to-end tests over real sockets
cargo run --release -p ap-diag --bin ap-uds-tester -- --self-test   # 103 UDS checks over DoIP and ISO-TP
scripts/rust-platform-demo.sh                # the whole platform, see below
```

`scripts/rust-platform-demo.sh` builds everything, generates a signing key, an execution manifest and
a PHM manifest, and starts execution management, which launches state management, health management
(`ap-phm`), UCM, the OTA client, a DoIP and CAN ECU, the radar service and the web console
(http://127.0.0.1:8080) as separate processes; each reports `Running`, and the radar runs with resource
limits and a restart policy. The script then kills the radar to show the restart, runs the scripted UDS
session over DoIP and reads the ECU over ISO-TP, calls the radar service, publishes two signed packages
that the OTA client installs through UCM (A/B slots), lets a supervised process hang until health and
state management give up on its function group, and shuts the machine down.

The video shows the same platform through the console, plus the parts the console hosts itself: the
firewall judging probes and a port scan, the intrusion detection manager aggregating and qualifying the
resulting security events, the self-supervised CAN intrusion detector catching a spoofing attack (and,
as the paper predicts for an untrained encoder, missing a masquerade), and a raw data stream whose
corrupted frame becomes a security event.

## Crates

| C++ cluster / tool | Rust crate | What it provides |
|---|---|---|
| `ara::core` | `ap-core` | `AutosarError`/`ErrorCode` (domain + value), validated `InstanceSpecifier`, injectable `Clock`, strict depth-limited JSON parser and writer. `Result`, `Optional` and `Future` are native Rust. |
| `ara::log` | `ap-log` | Logger with lazy formatting; console, file, memory and tee sinks; **DLT v1 remote sink** for DLT Viewer, answering **control messages** (`SetLogLevel`, `SetDefaultLogLevel`, `GetDefaultLogLevel`, `GetSoftwareVersion`) that change thresholds at run time through a shared `LevelControl` (per application and context). |
| `ara::per` | `ap-per` | Key-value storage (CRC-32, atomic write, quota) with **redundancy** (several backup generations and a mirror directory, newest intact copy wins) and **schema migration** on update with a snapshot for rollback; file storage (name validation, quota). |
| `ara::com` | `ap-com` | SOME/IP header, stream framing and payload serialization; SOME/IP-SD entries and options; TTL service registry; **TCP, UDP and Unix-socket transport** with concurrent calls and events, **SOME/IP-TP** segmentation over UDP, **fields** (getter, setter, notifier); **E2E profile 4**; **`service!` macro** generating typed proxies, skeletons and service traits; SD offers, find and eventgroup subscription over UDP with reboot detection. |
| `ara::diag` | `ap-diag` | UDS server (0x10 0x11 0x14 0x19/01 02 06 0A 0x22 0x27 0x28 0x2C 0x2E 0x31 0x3E 0x85 0x87, sessions, S3, security lock-out); fault memory with operation cycles, confirmation, occurrence counters and **persistence through `ap-per`**; **DoIP** server, client and vehicle identification; **ISO-TP** (single, first, consecutive and flow-control frames, block size, STmin, wait frames, 32-bit lengths, functional addressing) over a UDP virtual CAN bus; `ap-diag-ecu`, `ap-uds-tester`. |
| `ara::crypto` | `ap-crypto` | SHA-256/512, HMAC, HKDF, PBKDF2, ChaCha20-Poly1305, **AES-128/192/256 (GCM, CTR, CBC)**, Ed25519, X25519, **ECDSA P-256** (RFC 6979), **RSA** (PKCS#1 v1.5 and PSS, key generation), **X.509** parsing and chain validation, OS random numbers, zeroizing secrets; key slots with usage policy (Ed25519, X25519, ECDSA, ChaCha20-Poly1305, AES-GCM, HMAC), persisted sealed and bound to slot name and policy. Checked against RFC and NIST vectors and OpenSSL-generated vectors and certificates. |
| `ara::phm` | `ap-phm` | Alive, deadline and logical supervision; tolerance, latched expiry, recovery callback, global status; **`ap-phm` daemon** supervising other processes from the checkpoints they report (PHM manifest, supervised entities active between start and stop), forwarding expiries to state management and offering its status as a SOME/IP service. |
| `ara::nm` | `ap-nm` | NM state machine, 8-byte PDU codec, UDP bus driver, **partial networking** (PNC requests in the PDU, PN filter, active PNCs with reset time), **NM coordinator** keeping several buses awake together and putting them to sleep at the same time. |
| `ara::tsync` | `ap-tsync` | Time base with slewing, stepping, leap and timeout flags, rate deviation; **providers**: system clock, **SNTP client** (RFC 4330, round trip on the monotonic clock, echo and synchronization checks) and **SNTP server** from any time source. |
| `ara::exec`, EM process | `ap-exec` | Machine and execution manifests (with optional `Executable`, `Arguments`, start-up and termination timeouts, restart policy and resources), function-group state machine, process start/stop in dependency order, execution errors, **execution state reporting** (`report_running`, start-up timeouts), **restart policy** with a budget per window, **resource limits** (nice, CPU affinity, scheduling policy, cgroup v2 memory and CPU quotas or an address-space limit), **control socket** (`StateClient`); `ap-em`. |
| `ara::sm`, SM process | `ap-sm` | Start-up, recovery policy with a restart budget and escalation (expired supervisions restart the whole function group, since the process still runs), update sessions (`UpdateRequest`), SOME/IP service; `ap-sm`. |
| `ara::ucm`, UCM process | `ap-ucm` | Ed25519-signed package format, package manager state machine (transfer, process, activate, finish, rollback, cancel), A/B slots, automatic rollback after repeated failed starts, SOME/IP service, update hooks through state management; `ap-ucm`. |
| OTA client, Cloud server | `ap-ota` | Package index, resumable download with size and SHA-256 checks, installation through UCM; `ap-ota`, `ap-cloud`. |
| `ap_dashboard` | `ap-dashboard` | Web console: health (with the `ap-phm` daemon's supervisions and expiries), diagnostics with persistent DTCs, NM, time sync, persistency, key slots, software update, function groups, firewall probes, IdsM qualified events, the CAN intrusion detector on a simulated bus with attack injection, a raw data stream, live log over server-sent events. |
| demo apps | `ap-demos` | `radar`, `supervised-service`, `nm-bus-monitor`, `time-sync-clock`, `persist-logger`, `secure-vault`. |
| `ap_per_tool`, Java Manifest Builder, Java Service Generator | `ap-tools`, `ap_com::service!` | `apctl`: manifests, keys, packages, persistency, EM, UCM, DoIP, SD. Services are declared in Rust with `service!` instead of generated. |
| — | `ap-http` | Minimal HTTP/1.1 server and client (limits, ranges, event streams) for the console and the update server. |
| `ara::idsm` (new) | `ap-idsm` | Intrusion detection system manager: security event types with reporting modes, filter chain (machine state, sampling, aggregation, threshold), qualification, global rate and traffic limitation, statistics. |
| Firewall (new) | `ap-fw` | Rule sets per machine state, stateful evaluation (replies to accepted flows), CIDR and port-range matching, rules that report security events, hit counters, JSON configuration, `nftables` script generation. |
| IdsM sensor (new) | `ap-canids` | The self-supervised CAN intrusion detector of the SSL paper (masked message modeling): the paper's features, the Transformer encoder with PyTorch semantics, Ledoit-Wolf Mahalanobis scoring, k-of-n smoothing, context scores for masquerades, a streaming detector reporting to IdsM, a model format with golden vectors, and the `ap-canids` command. See below. |
| `ara::rds` (new) | `ap-rds` | Raw data stream server and client over TCP: `WaitForConnection`, `Connect`, `ReadData`, `WriteData` with timeouts, `Shutdown`, statistics. |

## CAN intrusion detection (SSL model)

`ap-canids` runs the model of *Self-Supervised Masked Message Modeling for Label-Free and Real-Time
Intrusion Detection on Automotive CAN Bus* inside the platform, as a sensor
of the intrusion detection manager. Training stays in PyTorch; inference is safe Rust:

| Step | Where |
|---|---|
| 11 features per frame (`dlc/8`, bytes/255, log gaps overall and per ID), ID tokens, 20-frame windows | `features`, `model::windows` |
| Encoder: `proj + emb + pe`, `TransformerEncoderLayer` × blocks (post-norm, ReLU), mean-pooled after every block | `nn::Encoder` |
| Ledoit-Wolf mean and precision of normal embeddings, squared Mahalanobis distance, percentile threshold | `stats::Mahalanobis`, `Model::fit_scorer` |
| 2-of-3 smoothing, scoring every 10th window, no scoring until every ID has appeared once | `detector::Detector` |
| Masked-ID likelihood and byte reconstruction for masquerades (3 × 20 encoder passes per window) | `nn::Heads::context_scores`, `Model::fit_context` |

The Rust code is checked against an independent NumPy, pandas and scikit-learn reference
(`Tools/canids/reference.py`, written from the training scripts and PyTorch's definitions): features
match to 1e-6, embeddings to 2e-5, context scores to 1e-4 and the Ledoit-Wolf estimate to 1e-9
(`crates/ap-canids/tests/parity.rs`). A model exported from PyTorch carries golden vectors that
`ap-canids verify` compares the same way.

**Using a trained model.** At the end of a training script (for example `ssl_can_ids_v5_road.py` on
Kaggle), call `export_mmm` from `Tools/canids/export_model.py`, or export a saved `state_dict` with its
command line. Then:

```sh
ap-canids verify --model model_micro.json
ap-canids fit --model model_micro.json --train ambient_a.log,ambient_b.log --val ambient_c.log \
    --percentile 99.9 --k 2 --n 3 --stride 10 [--context] --out fitted.json
ap-canids eval --model fitted.json [--scoring context] attack_capture.csv
ap-dashboard --canids-model fitted.json        # the console's CAN card uses it
ap-canids run --model fitted.json --can 127.0.0.1:13502 --can-peer 127.0.0.1:13503   # a live bus
```

Captures are `candump -l` logs (ROAD) or Car Hacking Dataset files, whose `T`/`R` flags label the frames.

**The bundled demo model** (`crates/ap-canids/models/demo-micro.json`, rebuilt by
`Tools/canids/build_demo_model.sh`) is the paper's *untrained* control: the micro encoder (18,400
parameters) with PyTorch's default initialization, because no PyTorch training was possible where this
was written. Its scorer is fitted on 120 s of the simulated bus (27 IDs, about 1,900 frames/s). On
separate simulated captures (windows every 10 frames, threshold p99.9):

| Capture | AUROC | F1 at threshold | F1 with 2-of-3 |
|---|---|---|---|
| DoS (ID 0x000 every 0.3 ms) | 1.0000 | 1.0000 | 0.9995 |
| Fuzzy (random IDs and data every 0.5 ms) | 1.0000 | 1.0000 | 0.9994 |
| Gear spoofing (0x43F every 1 ms) | 0.9999 | 0.9997 | 0.9989 |
| RPM spoofing (0x316 every 1 ms) | 1.0000 | 0.9997 | 0.9989 |
| Masquerade (real 0x43F frames replaced, timing kept) | 0.51 | 0 | 0 |
| 120 s of normal traffic | — | FPR 0.04 % | no alarm |

This reproduces the paper's own finding: flooding, fuzzing and spoofing change timing and ID rates, so
an untrained encoder already separates them; masquerades do not, and need the pre-trained model's
context scores. These numbers are for the simulator, not for the Car Hacking or ROAD data.

Speed, one thread, release build: about 7,000 frames/s when every window is scored (stride 1,
including feature extraction) and about 70,000 frames/s at stride 10, against bus budgets of about
4,000 (500 kbit/s) and 9,000 frames/s (1 Mbit/s).

## Principles

* **No `unsafe`.** `unsafe_code = "forbid"` for the whole workspace.
* **Total decoders.** Every parser of external input (SOME/IP, SD, DoIP, UDS, NM PDUs, DLT, HTTP,
  JSON, packages, key blobs, storage files) returns an error on malformed input. Tests feed each one
  every truncation, forged lengths and pseudo-random bytes. `indexing_slicing`, `unwrap_used`,
  `expect_used` and `panic` are denied in library code by clippy.
* **Errors are values.** One error enum per crate, implementing `std::error::Error` and
  `AutosarError` for the numeric (domain, value) pair used on the wire.
* **Time is injected.** State machines take an `Arc<dyn Clock>`; tests drive a `ManualClock`.
* **Logic apart from I/O.** EM is generic over a `ProcessLauncher`, SM over a `StateControl`, UCM over
  `UpdateHooks`; the UDS server, NM and PHM have no transport. Behaviour is tested without processes,
  and the same code runs behind sockets in the binaries.
* **Updates are authenticated end to end.** UCM accepts only packages signed by a trusted key and
  never a downgrade; the update server and transport are not trusted.

## Differences from the C++ implementation and the specification

* The crates follow the SWS behaviour but use Rust idioms, so they are not source compatible with C++
  `ara::` applications. AUTOSAR's *Explanation of ARA Applications in Rust* describes a separate,
  application-side API, which is not implemented.
* Error-domain ids and values are implementation choices and still need checking against the SWS
  tables (the same open item as in the C++ tree).
* Event subscription on stream transports uses an in-band `SubscribeEventgroup` entry; over UDP,
  clients subscribe through SD (`subscribe_eventgroup`) as the specification describes.
* Resource limits are applied by starting processes through `nice`, `taskset`, `chrt`, `prlimit` and a
  `sh` wrapper that joins the cgroup, for the same reason; memory and CPU quotas need a delegated
  cgroup v2 directory (`ap-em --cgroup`).
* EM stops processes with `SIGTERM` through `kill(1)`, then `SIGKILL`, because the standard library
  cannot send other signals without `unsafe`.
* The cryptographic primitives avoid secret-dependent branches and table lookups but have not had an
  independent side-channel review. Where dependencies are allowed, replace them with audited crates
  (`RustCrypto`, `ring`); the `ap-crypto` API does not need to change.
* Everything is `std`-only because the environment it was written in could not reach crates.io. With
  dependencies, `serde`/`serde_json`, `clap`, `tokio`, `socket2` and `nix` would replace hand-written
  parts.

## Not implemented yet

| Area | Missing |
|---|---|
| crypto | Hardware key storage (HSM/TPM), certificate revocation lists |
| com | vsomeip interoperability tests, E2E profiles other than 4 |
| diag | A `SocketCAN` interface (needs `libc`; the `CanInterface` trait is ready for it), services 0x2A and 0x86, snapshot records |
| exec | Deterministic client (cyclic execution with deadlines) |
| phm | Health channels, supervision of the platform processes themselves |
| nm / tsync | CAN bus driver for NM; gPTP and PTP hardware clocks |
| log / per | DLT `GetLogInfo` and trace status; encrypted storage |
| CAN IDS | A pre-trained model in the repository (needs a PyTorch run on the Car Hacking or ROAD data, see above); context scoring is slow (60 encoder passes per window) |
| new clusters | IdsM daemon with a sensor socket and a reporter to a back end; firewall applied to the kernel automatically (`nft -f` needs root); raw data stream over TLS |

## Repository clean-up left to decide

The C++ sources, the CMake build and the Java tools (`Tools/lib`, `Tools/jar`, the `.exe` files) are
still on this branch. Once the gaps above that matter to you are closed, they can be removed, which
also removes the binaries listed in `claude/adaptive-platform-plan.md`.
