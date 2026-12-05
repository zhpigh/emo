default:
    @just --list

# Build release binaries and run the one-command Harness onboarding.
install:
    cargo build --release --workspace
    ./target/release/emo setup

# The single completion gate.
check: fmt clippy test architecture docs worker-recovery merge-readiness

fmt:
    cargo fmt --all -- --check

clippy:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

test:
    cargo test --workspace --all-features

architecture:
    cargo test -p emo-store --test architecture

docs:
    cargo test -p emo-core --test docs_index

# Hermetic contract tests for the read-only Orca recovery helper.
worker-recovery:
    ./scripts/dev/test-worker-recovery.sh

# Hermetic contract tests for the read-only merge gate helper and pinned CI context.
merge-readiness:
    ./scripts/dev/test-merge-readiness.sh

# Offline benchmark (CI: recorded; SLO violations are reported but not blocking).
bench:
    cargo run -p emo-bench -- --mode offline --samples 1000 --out docs/performance/benchmark.json

# Guard-threshold comparison against perf-guard.json (CI: blocking).
bench-guard:
    cargo run -p emo-bench -- --mode offline --samples 1000 --guard docs/performance/perf-guard.json

# Online mode: real channels with owner test accounts (manual; observation-only).
bench-online:
    cargo run -p emo-bench -- --mode online --samples 200 --out docs/performance/benchmark-online.json

# End-to-end with a real Harness (manual; observation-only in this slice).
bench-e2e:
    cargo run -p emo-bench -- --mode e2e --samples 20 --out docs/performance/benchmark-e2e.json

# Performance PR completion gate.
perf: check bench-guard
