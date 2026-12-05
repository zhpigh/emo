default:
    @just --list

# Build release binaries and run the one-command Harness onboarding.
install:
    cargo build --release --workspace
    ./target/release/emo setup

# Build independently distributable plugin packages in a new empty directory.
plugin-packages:
    ./scripts/package-plugins.sh

# The single completion gate.
check: fmt clippy test architecture docs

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
