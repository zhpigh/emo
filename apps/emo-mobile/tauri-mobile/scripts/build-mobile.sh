#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

usage() {
    cat <<'EOF'
Usage: build-mobile.sh <command>

Commands:
  check-env     Check local Xcode, Android NDK, rustup targets, and cargo-tauri readiness
  ios           Build signed iOS release bundle via `cargo tauri ios build`
  ios-sim       Build iOS simulator binary via `cargo tauri ios build --target aarch64-apple-ios-sim`
  android       Build Android AAB + APK via `cargo tauri android build`
  android-apk   Build Android ARM64 APK via `cargo tauri android build --apk --target aarch64`
  -h, --help    Show this help message
EOF
}

require_cmd() {
    local cmd="$1"
    local hint="$2"
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "error: missing required tool '$cmd' ($hint)" >&2
        return 1
    fi
}

check_env() {
    echo "==> Checking emo mobile Tauri v2 build prerequisites"
    command -v rustc >/dev/null && rustc --version || echo "missing: rustc"
    command -v cargo >/dev/null && cargo --version || echo "missing: cargo"
    if command -v cargo-tauri >/dev/null 2>&1; then
        cargo tauri --version
    else
        echo "missing: cargo-tauri (install with: cargo install tauri-cli --version '^2')"
    fi
    if command -v xcodebuild >/dev/null 2>&1; then
        xcodebuild -version || true
    else
        echo "missing: xcodebuild (Xcode required for iOS builds)"
    fi
    if [[ -n "${ANDROID_HOME:-}" && -n "${NDK_HOME:-}" ]]; then
        echo "ANDROID_HOME=$ANDROID_HOME"
        echo "NDK_HOME=$NDK_HOME"
    else
        echo "missing: ANDROID_HOME and/or NDK_HOME (Android SDK + NDK required for Android builds)"
    fi
    echo "Installed rustup targets:"
    rustup target list --installed | grep -E 'ios|android|ohos' || echo "  (none)"
}

build_ios() {
    local extra_args=("$@")
    require_cmd xcodebuild "Install full Xcode from App Store and run xcode-select -s"
    require_cmd cargo-tauri "Install with: cargo install tauri-cli --version '^2'"
    rustup target add aarch64-apple-ios
    cd "$APP_DIR"
    if [[ ! -d "$APP_DIR/src-tauri/gen/apple" ]]; then
        cargo tauri ios init
    fi
    cargo tauri ios build "${extra_args[@]}"
}

build_android() {
    local extra_args=("$@")
    require_cmd cargo-tauri "Install with: cargo install tauri-cli --version '^2'"
    if [[ -z "${ANDROID_HOME:-}" || -z "${NDK_HOME:-}" ]]; then
        echo "error: ANDROID_HOME and NDK_HOME must be set for Android builds" >&2
        exit 1
    fi
    rustup target add aarch64-linux-android
    cd "$APP_DIR"
    if [[ ! -d "$APP_DIR/src-tauri/gen/android" ]]; then
        cargo tauri android init
    fi
    cargo tauri android build "${extra_args[@]}"
}

cmd="${1:-}"
case "$cmd" in
    check-env)
        check_env
        ;;
    ios)
        shift
        build_ios "$@"
        ;;
    ios-sim)
        shift
        rustup target add aarch64-apple-ios-sim
        build_ios --target aarch64-apple-ios-sim "$@"
        ;;
    android)
        shift
        build_android "$@"
        ;;
    android-apk)
        shift
        build_android --apk --target aarch64 "$@"
        ;;
    -h|--help|"")
        usage
        ;;
    *)
        echo "error: unknown command '$cmd'" >&2
        usage >&2
        exit 2
        ;;
esac
