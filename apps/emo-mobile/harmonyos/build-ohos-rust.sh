#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MOBILE_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CORE_DIR="$MOBILE_ROOT/core"
SHARED_UI_DIR="$MOBILE_ROOT/shared-ui"
OHOS_TARGET="aarch64-unknown-linux-ohos"

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

usage() {
    cat <<'EOF'
Usage: build-ohos-rust.sh [--sync-ui-only | --check-env | --help]

Builds `apps/emo-mobile/core` for `aarch64-unknown-linux-ohos` using the
HarmonyOS NEXT NDK (`OHOS_NDK_HOME`), stages `libemo_mobile_core.so` under
`entry/libs/arm64-v8a/`, stages `emo_mobile_core.h` under
`entry/src/main/cpp/include/`, and mirrors `apps/emo-mobile/shared-ui/` into
`entry/src/main/resources/rawfile/shared-ui/`.

Environment variables:
  OHOS_NDK_HOME   Path to HarmonyOS NEXT native NDK (e.g. .../sdk/default/openharmony/native)
EOF
}

sync_ui_and_header() {
    local rawfile_dir="$SCRIPT_DIR/entry/src/main/resources/rawfile/shared-ui"
    local cpp_inc_dir="$SCRIPT_DIR/entry/src/main/cpp/include"
    mkdir -p "$rawfile_dir" "$cpp_inc_dir"
    cp "$SHARED_UI_DIR/index.html" "$rawfile_dir/index.html"
    cp "$SHARED_UI_DIR/mobile-bridge.js" "$rawfile_dir/mobile-bridge.js"
    cp "$CORE_DIR/include/emo_mobile_core.h" "$cpp_inc_dir/emo_mobile_core.h"
    echo "Synced shared-ui -> $rawfile_dir and emo_mobile_core.h -> $cpp_inc_dir"
}

check_env() {
    echo "==> Checking HarmonyOS NEXT Rust cross-compilation prerequisites"
    command -v rustc >/dev/null && rustc --version || echo "missing: rustc"
    if rustup target list --installed | grep -qx "$OHOS_TARGET"; then
        echo "rustup target installed: $OHOS_TARGET"
    else
        echo "missing rustup target: $OHOS_TARGET (install with: rustup target add $OHOS_TARGET)"
    fi
    if [[ -n "${OHOS_NDK_HOME:-}" && -d "${OHOS_NDK_HOME}/llvm/bin" ]]; then
        echo "OHOS_NDK_HOME=$OHOS_NDK_HOME"
    else
        echo "missing: OHOS_NDK_HOME (point to DevEco Studio HarmonyOS NEXT native NDK)"
    fi
    command -v hvigorw >/dev/null 2>&1 && echo "hvigorw: found" || echo "missing: hvigorw (DevEco Studio CLI)"
}

case "${1:-}" in
    -h|--help)
        usage
        exit 0
        ;;
    --check-env)
        check_env
        exit 0
        ;;
    --sync-ui-only)
        sync_ui_and_header
        exit 0
        ;;
    "")
        ;;
    *)
        echo "error: unknown argument '$1'" >&2
        usage >&2
        exit 2
        ;;
esac

if [[ -z "${OHOS_NDK_HOME:-}" ]]; then
    echo "error: OHOS_NDK_HOME is not set. Point it to the HarmonyOS NEXT native NDK directory." >&2
    exit 1
fi

CLANG_BIN="$OHOS_NDK_HOME/llvm/bin/clang"
SYSROOT="$OHOS_NDK_HOME/sysroot"
if [[ ! -x "$CLANG_BIN" || ! -d "$SYSROOT" ]]; then
    echo "error: invalid OHOS_NDK_HOME ($OHOS_NDK_HOME); expected llvm/bin/clang and sysroot/" >&2
    exit 1
fi

if ! rustup target list --installed | grep -qx "$OHOS_TARGET"; then
    echo "Adding rustup target $OHOS_TARGET..."
    rustup target add "$OHOS_TARGET"
fi

LINKER_WRAPPER="$(mktemp "${TMPDIR:-/tmp}/ohos-aarch64-clang.XXXXXX")"
trap 'rm -f "$LINKER_WRAPPER"' EXIT
cat > "$LINKER_WRAPPER" <<EOF
#!/usr/bin/env bash
exec "$CLANG_BIN" --target=aarch64-linux-ohos --sysroot="$SYSROOT" -fuse-ld=lld "\$@"
EOF
chmod 0755 "$LINKER_WRAPPER"

echo "==> Building emo-mobile-core ($OHOS_TARGET, --release)"
(
    cd "$CORE_DIR"
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_OHOS_LINKER="$LINKER_WRAPPER" \
    CC_aarch64_unknown_linux_ohos="$CLANG_BIN" \
    AR_aarch64_unknown_linux_ohos="$OHOS_NDK_HOME/llvm/bin/llvm-ar" \
    cargo build --release --target "$OHOS_TARGET"
)

OUT_LIB_DIR="$SCRIPT_DIR/entry/libs/arm64-v8a"
mkdir -p "$OUT_LIB_DIR"
cp "$CORE_DIR/target/$OHOS_TARGET/release/libemo_mobile_core.so" "$OUT_LIB_DIR/libemo_mobile_core.so"
sync_ui_and_header

echo "==> Staged $OUT_LIB_DIR/libemo_mobile_core.so"
ls -lh "$OUT_LIB_DIR/libemo_mobile_core.so"
