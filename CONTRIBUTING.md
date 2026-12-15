# Contributing

## Build and test
These are the checks CI runs (`.github/workflows/rust.yml`), all with warnings as errors:
```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets
cargo test --workspace
cargo doc --workspace --no-deps
cargo run --release -p ap-diag --bin ap-uds-tester -- --self-test
scripts/rust-platform-demo.sh
```
`rust-toolchain.toml` pins the toolchain CI uses; the code must also build on the MSRV in `Cargo.toml`.

## Conventions
- Safe Rust only (`unsafe_code` is forbidden) and only the standard library; every crate has unit tests.
- When an API changes, update its report in `doc/spec-conformance/`. Mark an item *Unverified* if the specification text could not be read; never invent requirement IDs.
- Work on a `feature/*` branch and open a pull request into `master`; CI must be green.
