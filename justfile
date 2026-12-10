default:
    @just --list

# Build the release emo binary and loopback plugin.
build:
    cargo build --release --workspace

# Single completion gate for emo v2.
check: fmt clippy test architecture

fmt:
    cargo fmt --all -- --check

clippy:
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo test --workspace

architecture:
    cargo test -p emo-store --test architecture
