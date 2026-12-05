default:
    @just --list

# Build release binaries and run the one-command Harness onboarding.
install:
    cargo build --release --workspace
    ./target/release/emo setup

# The single completion gate.
check: fmt clippy test architecture docs worker-recovery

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
