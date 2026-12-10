default:
    @just --list

# Build the release emo binary and loopback plugin.
build:
    cargo build --release --workspace

# Build release emo and run the self-contained 5-dimension RSI benchmark + budget gate.
bench:
    cargo build --release --bin emo
    ./target/release/emo rsi bench --budget-binary-mib 6.0 --budget-startup-ms 50.0 --budget-rss-mib 32.0 --budget-batch-ms 50.0

# Build all 8 standalone plugins sharing one target dir and stage packages under target/dist/plugins/<id>/.
build-plugins:
    #!/usr/bin/env bash
    set -euo pipefail
    export CARGO_TARGET_DIR="$PWD/target/plugins"
    export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
    DIST_DIR="$PWD/target/dist/plugins"
    mkdir -p "$DIST_DIR"
    for id in wechat whatsapp telegram feishu dingtalk slack email harness; do
        crate_dir="$PWD/plugins/emo-plugin-$id"
        cargo build --release --manifest-path "$crate_dir/Cargo.toml"
        pkg_dir="$DIST_DIR/$id"
        rm -rf "$pkg_dir"
        mkdir -p "$pkg_dir/bin"
        cp "$crate_dir/plugin.json" "$pkg_dir/plugin.json"
        cp "$CARGO_TARGET_DIR/release/emo-plugin-$id" "$pkg_dir/bin/emo-plugin-$id"
        chmod 0755 "$pkg_dir/bin/emo-plugin-$id"
    done
    echo "Staged 8 plugin packages under $DIST_DIR"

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
