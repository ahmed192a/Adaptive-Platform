# Rust rewrite

Branch `rust/rewrite` re-implements the platform as a Cargo workspace. The C++ tree is untouched and
stays the reference until the Rust side reaches parity; nothing in `crates/` depends on it.

```sh
cargo test --workspace        # 100+ tests, doc tests included
cargo clippy --workspace --all-targets
cargo run --release -p ap-exec --bin ap-em -- --root . --autostart < /dev/null
```

## Principles

* **No `unsafe`.** `unsafe_code = "forbid"` is set for the whole workspace.
* **Total decoders.** Everything that parses bytes from a network, file or tester (`ap-com`, `ap-diag`,
  `ap-per`, `ap-nm`, `ap-core::json`) returns an error on malformed input. Each has tests that feed
  every truncation, forged lengths and pseudo-random bytes, and the lints `indexing_slicing`,
  `unwrap_used`, `expect_used` and `panic` are on for library code.
* **Errors are values.** Each crate has one error enum implementing `std::error::Error`, plus
  `AutosarError` to flatten it to the numeric `(domain, value)` pair AUTOSAR uses on the wire.
* **Time is injected.** State machines (`ap-nm`, `ap-phm`, `ap-tsync`, `ap-diag`, the service registry)
  take an `Arc<dyn Clock>`; tests drive a `ManualClock` and never sleep.
* **Logic apart from I/O.** `ap-exec` is generic over a `ProcessLauncher`, `ap-diag` and `ap-nm` have no
  transport, so the behaviour is tested without sockets or processes.
* **No dependencies yet.** Every crate uses only `std`. See "Why no crates" below.

## Status against the C++ clusters

| C++ cluster | Rust crate | State |
|---|---|---|
| `ara::core` | `ap-core` | Done. `Result`/`Optional`/`Future` are native Rust; the crate keeps only what std lacks: error codes, `InstanceSpecifier`, `Clock`, a strict JSON parser. |
| `ara::log` | `ap-log` | Console, file and memory sinks, level filtering, lazy formatting. **Missing:** DLT remote sink. |
| `ara::per` | `ap-per` | Key-value storage (CRC-32, atomic write, `.bak` recovery, quota) and file storage. **Missing:** redundancy/update handling, `ap_per_tool` CLI. |
| `ara::com` | `ap-com` | SOME/IP header and stream framing, SOME/IP-SD entries and options, payload serialization, TTL service registry, reboot detection. **Missing:** sockets/proxy/skeleton, event buffers, E2E, SOME/IP-TP. |
| `ara::diag` | `ap-diag` | UDS server: sessions + S3, 0x10 0x11 0x14 0x19(02) 0x22 0x27 0x2E 0x31 0x3E, DTC memory. **Missing:** DoIP/ISO-TP transports, remaining services. |
| `ara::phm` | `ap-phm` | Alive, deadline and logical supervision with tolerance, latched expiry, recovery callback, global status. **Missing:** cross-process checkpoint channel. |
| `ara::nm` | `ap-nm` | NM state machine, 8-byte PDU codec, repeat-message handling. **Missing:** bus drivers, partial networks, coordinator. |
| `ara::tsync` | `ap-tsync` | Time base with slew/step, leap and timeout flags, rate deviation. **Missing:** real time providers. |
| `ara::exec` + EM | `ap-exec` | Manifests (reads the existing JSON files unchanged), function-group state machine, process start/stop in dependency order, execution errors, `ap-em` binary. **Missing:** state/execution client IPC, resource limits, restart policy. |
| `ara::crypto` | not started | See below. |
| `ara::sm`, `ara::ucm` | not started | Depend on `com` transports and `crypto`. |
| OTA, Cloud, dashboard, demos, Java tools | not started | |

## Why no crates

The environment this branch was written in could not reach crates.io, so every crate is `std`-only.
That is a constraint, not a design goal. The first dependencies to add once it is possible:

* **`ara::crypto`**: wrap RustCrypto (`sha2`, `hmac`, `aes-gcm`, `ed25519-dalek`, `p256`) with `zeroize`;
  hand-rolling cryptography is not acceptable, so the cluster was left out rather than faked.
* **Transports**: `tokio` for the SOME/IP and DoIP sockets, `socket2` for multicast, and `nix` or
  `rustix` to replace the `kill(1)` call `ap-exec` uses to send SIGTERM.
* **Tooling**: `clap`, `serde`/`serde_json` (replacing `ap-core::json`), `cargo-fuzz` targets for the
  parsers, `proptest` for round-trip properties.

## Differences from the C++ API

`ara::` is a C++ API defined by the AUTOSAR specification. These crates follow the specification's
behaviour but use Rust idioms (`Result`, enums, traits) instead of its C++ signatures, so they are not
source compatible with C++ applications. AUTOSAR's own proposal for Rust applications
(*Explanation of ARA Applications in Rust*) is a separate, application-side API and is not
implemented here. Error-domain ids are implementation choices, as in the C++ tree, and still need
checking against the SWS tables.

## Suggested order for the rest

1. Add dependencies, then `ap-crypto` and the sockets for `ap-com` (proxy/skeleton over UDP, TCP and
   Unix sockets).
2. DoIP for `ap-diag`, and the SD daemon on top of the registry.
3. `ap-sm`, `ap-ucm`, then OTA/Cloud with signed packages.
4. Port the dashboard and demos, then retire the C++ tree and the Java tools.
