<div align="center">

# Adaptive Platform

**An open implementation of the [AUTOSAR Adaptive Platform](https://www.autosar.org/standards/adaptive-platform) on Linux,
written in safe Rust**: functional clusters, platform processes, tools and a live web console.

[![rust](https://github.com/ahmed192a/Adaptive-Platform/actions/workflows/rust.yml/badge.svg)](https://github.com/ahmed192a/Adaptive-Platform/actions/workflows/rust.yml)
![Rust](https://img.shields.io/badge/Rust-2024%20edition%2C%20MSRV%201.85-orange)
![AUTOSAR](https://img.shields.io/badge/AUTOSAR%20AP-R25--11%20(partial)-orange)
![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)

[![Rust platform demo](doc/img/rust-platform-demo.gif)](doc/img/rust-platform-demo.mp4)

*Recorded by `Tools/demo/record_rust_demo.py`, which starts the whole platform and asserts every step.*

</div>

21 crates in safe, `std`-only Rust cover every cluster (including intrusion detection, a firewall and a
raw data stream), the self-supervised CAN intrusion detector of the SSL paper (`ap-canids`), the
platform processes, over-the-air updates, the web console, the demos and the `apctl` tool, with 326
tests and an end-to-end platform demo.

Design, the crate-by-crate status and the remaining gaps are in
**[doc/rust-rewrite.md](doc/rust-rewrite.md)**.

## Contents

[Quick start](#quick-start) · [What the demo does](#what-the-demo-does) · [Crates](#crates) ·
[Spec conformance](#spec-conformance) · [Repository layout](#repository-layout) · [The C++ version](#the-c-version) ·
[License](#license)

## Quick start

You need Linux and `rustup`. `rust-toolchain.toml` selects Rust 1.100.0, the version CI uses; the
code also builds on 1.85 (the MSRV CI checks). These are the commands CI runs:

```sh
git clone https://github.com/ahmed192a/Adaptive-Platform && cd Adaptive-Platform
cargo test --workspace                                              # every crate, plus end-to-end tests over real sockets
cargo run --release -p ap-diag --bin ap-uds-tester -- --self-test   # 103 UDS checks over DoIP and ISO-TP
scripts/rust-platform-demo.sh                                       # the whole platform, see below
```

CI (`.github/workflows/rust.yml`) also runs `cargo fmt --all --check`, `cargo clippy --workspace --all-targets`
and `cargo doc --workspace --no-deps`, all with warnings as errors.

## What the demo does

`scripts/rust-platform-demo.sh` builds everything, generates a signing key, an execution manifest and
a PHM manifest, and starts execution management, which launches state management, health management,
UCM, the OTA client, a DoIP and CAN ECU, the radar service and the web console
(http://127.0.0.1:8080) as separate processes. The script then:

- kills the radar to show the restart policy at work;
- runs a scripted UDS session over DoIP and reads the same ECU over ISO-TP on a virtual CAN bus;
- scores simulated CAN traffic with gear-spoofing, DoS and masquerade attacks using the CAN intrusion detector;
- calls the radar service from a client;
- publishes two signed packages that the OTA client installs through UCM (A/B slots);
- lets a supervised process hang until health and state management give up on its function group;
- shuts the machine down.

It uses ports 8080, 8888, 13400 and 13500-13501/udp on 127.0.0.1. Pass a directory as the first
argument to keep the run's logs somewhere other than `/tmp/ap-rust-platform`.

## Crates

| Crate | What it provides |
|---|---|
| `ap-core` | Error codes, instance specifiers, injectable clocks, a strict JSON parser and writer |
| `ap-log` | Logging with console, file, memory and DLT sinks |
| `ap-per` | Integrity-checked key-value and file storage with redundancy and schema migration |
| `ap-com` | SOME/IP and SOME/IP-SD, TCP/UDP/Unix transports, SOME/IP-TP, E2E profile 4, the `service!` macro |
| `ap-diag` | UDS server, fault memory, DoIP, ISO-TP; `ap-diag-ecu` and `ap-uds-tester` |
| `ap-crypto` | SHA-2, HMAC/HKDF/PBKDF2, ChaCha20-Poly1305, AES, Ed25519, X25519, ECDSA P-256, RSA, X.509, key slots |
| `ap-phm` | Alive, deadline and logical supervision; the `ap-phm` daemon |
| `ap-nm` | NM state machine, PDU codec, partial networking, NM coordinator |
| `ap-tsync` | Time base with slewing and stepping; SNTP client and server |
| `ap-exec` | Manifests, function groups, process lifecycle, restart policy, resource limits; `ap-em` |
| `ap-sm` | State management with recovery and update sessions; `ap-sm` |
| `ap-ucm` | Signed packages, A/B slots, rollback; `ap-ucm` |
| `ap-ota` | Package index, resumable download, installation through UCM; `ap-ota`, `ap-cloud` |
| `ap-dashboard` | The web console |
| `ap-demos` | Demo applications (radar, supervised service, NM bus monitor and more) |
| `ap-tools` | `apctl`: manifests, keys, packages, persistency, EM, UCM, DoIP, SD |
| `ap-http` | Minimal HTTP/1.1 server and client |
| `ap-idsm` | Intrusion detection system manager |
| `ap-fw` | Firewall rule sets per machine state, `nftables` generation |
| `ap-rds` | Raw data streams between sensors and applications |
| `ap-canids` | Self-supervised CAN bus intrusion detection, as an IdsM sensor |

The full table, with the matching AUTOSAR cluster for each crate, is in
[doc/rust-rewrite.md](doc/rust-rewrite.md#crates).

## Spec conformance

Every cluster has a requirement-by-requirement report in [`doc/spec-conformance/`](doc/spec-conformance/).
Each item is marked *Implemented*, *Partial*, *Missing*, *Deviation* or *Unverified*. **Unverified** means
the AUTOSAR text for that item could not be read when the audit was done; it is not a claim of
compliance. The reports were written against the C++ implementation and have not been redone for the
Rust crates yet.

## Repository layout

```
crates/          the Rust workspace (one crate per cluster, plus tools, demos and the console)
App/Manifests/   machine and execution manifests the platform starts from
scripts/         rust-platform-demo.sh, the end-to-end platform run CI uses
Tools/canids/    building and exporting the CAN IDS model
Tools/demo/      recorder for the demo video
doc/             design notes, spec-conformance reports, screenshots and videos
```

## The C++ version

The C++17 implementation this project started as is at commit
[`338d6795`](https://github.com/ahmed192a/Adaptive-Platform/tree/338d67954457739be255c7ce84e529352ccaafe6),
the last C++ version of `master`, with its CMake build, tests and Java tools. It is no longer
developed.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or https://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or https://opensource.org/licenses/MIT)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the
work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.
