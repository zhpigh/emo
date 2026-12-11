#!/usr/bin/env bash
set -euo pipefail

# Build the Rust-powered native Android `emo` APK (zero Gradle bloat) using:
#   - Rust `aarch64-linux-android` release cdylib (`libemo_mobile_core_jni.so`)
#   - Android SDK `aapt2`, `javac`, `d8`, `zipalign`, `apksigner`
#   - Latest `apps/emo-mobile/shared-ui/{index.html,mobile-bridge.js}` bundled into `assets/`
# Then install and launch `io.emo.mobile/.MainActivity` on connected `adb` devices.

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ANDROID_DIR="$REPO_ROOT/apps/emo-mobile/android"
RUST_JNI_DIR="$ANDROID_DIR/rust-jni"
SHARED_UI_DIR="$REPO_ROOT/apps/emo-mobile/shared-ui"
BUILD_DIR="$ANDROID_DIR/build"
APK_OUT="$BUILD_DIR/emo-android-arm64.apk"

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

BUILD_ONLY=0
NO_LAUNCH=0
TARGET_SERIALS=()

usage() {
    cat <<'EOF'
Usage: scripts/install-android-devices.sh [options]

Options:
  --build-only        Build & sign the APK without installing onto adb devices
  --serial <id>       Install/launch only on the specified adb serial (repeatable)
  --no-launch         Install the APK without launching MainActivity
  -h, --help          Show this help text

Environment overrides:
  ANDROID_SDK_ROOT    Android SDK directory (default: $HOME/Library/Android/sdk)
  ANDROID_NDK_HOME    Android NDK directory (default: /opt/homebrew/share/android-ndk)
  BUILD_TOOLS         Android build-tools directory (default: $ANDROID_SDK_ROOT/build-tools/36.0.0)
  ANDROID_JAR         Path to android.jar (default: $ANDROID_SDK_ROOT/platforms/android-37.0/android.jar)
  ADB                 Path to adb binary (default: $ANDROID_SDK_ROOT/platform-tools/adb)
  ANDROID_KEYSTORE    Signing keystore path (default: $HOME/.android/debug.keystore)
  CARGO_BUILD_JOBS    Cargo parallelism (default: 2)
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --build-only)
            BUILD_ONLY=1
            shift
            ;;
        --no-launch)
            NO_LAUNCH=1
            shift
            ;;
        --serial)
            if [[ $# -lt 2 ]]; then
                echo "error: --serial requires a device serial argument" >&2
                exit 2
            fi
            TARGET_SERIALS+=("$2")
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option '$1'" >&2
            usage >&2
            exit 2
            ;;
    esac
done

ANDROID_SDK_ROOT="${ANDROID_SDK_ROOT:-${ANDROID_HOME:-$HOME/Library/Android/sdk}}"
ADB="${ADB:-$ANDROID_SDK_ROOT/platform-tools/adb}"

if [[ -z "${BUILD_TOOLS:-}" ]]; then
    if [[ -d "$ANDROID_SDK_ROOT/build-tools/36.0.0" ]]; then
        BUILD_TOOLS="$ANDROID_SDK_ROOT/build-tools/36.0.0"
    else
        BUILD_TOOLS="$(find "$ANDROID_SDK_ROOT/build-tools" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1)"
    fi
fi

if [[ -z "${ANDROID_JAR:-}" ]]; then
    if [[ -f "$ANDROID_SDK_ROOT/platforms/android-37.0/android.jar" ]]; then
        ANDROID_JAR="$ANDROID_SDK_ROOT/platforms/android-37.0/android.jar"
    else
        ANDROID_JAR="$(find "$ANDROID_SDK_ROOT/platforms" -mindepth 2 -maxdepth 2 -name android.jar | sort -V | tail -n 1)"
    fi
fi

if [[ -z "${ANDROID_NDK_HOME:-}" ]]; then
    if [[ -d "/opt/homebrew/share/android-ndk" ]]; then
        ANDROID_NDK_HOME="/opt/homebrew/share/android-ndk"
    elif [[ -d "$ANDROID_SDK_ROOT/ndk" ]]; then
        ANDROID_NDK_HOME="$(find "$ANDROID_SDK_ROOT/ndk" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1)"
    fi
fi

NDK_PREBUILT_DIR="$(find "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
NDK_CLANG="$NDK_PREBUILT_DIR/bin/aarch64-linux-android24-clang"
NDK_AR="$NDK_PREBUILT_DIR/bin/llvm-ar"

for req in "$BUILD_TOOLS/aapt2" "$BUILD_TOOLS/d8" "$BUILD_TOOLS/zipalign" "$BUILD_TOOLS/apksigner" "$ANDROID_JAR" "$NDK_CLANG" "$NDK_AR"; do
    if [[ ! -e "$req" ]]; then
        echo "error: required Android toolchain component missing: $req" >&2
        exit 1
    fi
done

if ! rustup target list --installed | grep -qx "aarch64-linux-android"; then
    echo "==> Installing rustup target aarch64-linux-android"
    rustup target add aarch64-linux-android
fi

echo "==> [1/6] Building Rust ARM64 JNI core (libemo_mobile_core_jni.so, CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS)"
(
    cd "$RUST_JNI_DIR"
    CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$NDK_CLANG" \
    CC_aarch64_linux_android="$NDK_CLANG" \
    AR_aarch64_linux_android="$NDK_AR" \
    cargo build --release --target aarch64-linux-android
)

SO_SRC="$RUST_JNI_DIR/target/aarch64-linux-android/release/libemo_mobile_core_jni.so"
if [[ ! -f "$SO_SRC" ]]; then
    echo "error: expected native library not found: $SO_SRC" >&2
    exit 1
fi
echo "    Built native library: $(ls -lh "$SO_SRC" | awk '{print $5}') ($SO_SRC)"

echo "==> [2/6] Staging shared-ui assets & compiling Android resources (aapt2)"
rm -rf "$BUILD_DIR"
mkdir -p "$BUILD_DIR/assets" "$BUILD_DIR/gen" "$BUILD_DIR/classes" "$BUILD_DIR/dex" "$BUILD_DIR/apk_stage/lib/arm64-v8a"

cp "$SHARED_UI_DIR/index.html" "$BUILD_DIR/assets/index.html"
cp "$SHARED_UI_DIR/mobile-bridge.js" "$BUILD_DIR/assets/mobile-bridge.js"

"$BUILD_TOOLS/aapt2" compile --dir "$ANDROID_DIR/res" -o "$BUILD_DIR/compiled_res.zip"
"$BUILD_TOOLS/aapt2" link \
    -I "$ANDROID_JAR" \
    --manifest "$ANDROID_DIR/AndroidManifest.xml" \
    --min-sdk-version 24 \
    --target-sdk-version 34 \
    --version-code 1 \
    --version-name "0.3.0" \
    -A "$BUILD_DIR/assets" \
    --java "$BUILD_DIR/gen" \
    -o "$BUILD_DIR/unaligned.apk" \
    "$BUILD_DIR/compiled_res.zip"

echo "==> [3/6] Compiling Java sources (javac) & dexing (d8)"
JAVA_FILES=()
while IFS= read -r f; do
    JAVA_FILES+=("$f")
done < <(find "$BUILD_DIR/gen" "$ANDROID_DIR/src" -name '*.java' | sort)

javac -source 8 -target 8 -encoding UTF-8 \
    -classpath "$ANDROID_JAR" \
    -d "$BUILD_DIR/classes" \
    "${JAVA_FILES[@]}"

CLASS_FILES=()
while IFS= read -r f; do
    CLASS_FILES+=("$f")
done < <(find "$BUILD_DIR/classes" -name '*.class' | sort)

"$BUILD_TOOLS/d8" \
    --min-api 24 \
    --release \
    --lib "$ANDROID_JAR" \
    --output "$BUILD_DIR/dex" \
    "${CLASS_FILES[@]}"

echo "==> [4/6] Packaging classes.dex & lib/arm64-v8a/libemo_mobile_core_jni.so"
cp "$BUILD_DIR/dex/classes.dex" "$BUILD_DIR/apk_stage/classes.dex"
cp "$SO_SRC" "$BUILD_DIR/apk_stage/lib/arm64-v8a/libemo_mobile_core_jni.so"
(
    cd "$BUILD_DIR/apk_stage"
    zip -q -u "$BUILD_DIR/unaligned.apk" classes.dex
    zip -q -u "$BUILD_DIR/unaligned.apk" lib/arm64-v8a/libemo_mobile_core_jni.so
)

echo "==> [5/6] Aligning (zipalign) & signing (apksigner V1+V2+V3)"
"$BUILD_TOOLS/zipalign" -f -p 4 "$BUILD_DIR/unaligned.apk" "$APK_OUT"

KEYSTORE="${ANDROID_KEYSTORE:-$HOME/.android/debug.keystore}"
if [[ ! -f "$KEYSTORE" ]]; then
    mkdir -p "$(dirname "$KEYSTORE")"
    keytool -genkeypair -v \
        -keystore "$KEYSTORE" \
        -storepass android \
        -alias androiddebugkey \
        -keypass android \
        -keyalg RSA \
        -keysize 2048 \
        -validity 10000 \
        -dname "CN=Android Debug,O=Android,C=US"
fi

"$BUILD_TOOLS/apksigner" sign \
    --ks "$KEYSTORE" \
    --ks-pass pass:android \
    --ks-key-alias androiddebugkey \
    --key-pass pass:android \
    --v1-signing-enabled true \
    --v2-signing-enabled true \
    --v3-signing-enabled true \
    "$APK_OUT"

"$BUILD_TOOLS/apksigner" verify --print-certs "$APK_OUT" >/dev/null

echo "==> [6/6] Verified APK contents"
unzip -l "$APK_OUT" | grep -E "libemo_mobile_core_jni\.so|assets/index\.html|assets/mobile-bridge\.js|classes\.dex"
echo "    APK path: $APK_OUT"
echo "    APK size: $(ls -lh "$APK_OUT" | awk '{print $5}') ($(stat -f%z "$APK_OUT" 2>/dev/null || stat -c%s "$APK_OUT") bytes)"
echo "    .so size: $(ls -lh "$SO_SRC" | awk '{print $5}') ($(stat -f%z "$SO_SRC" 2>/dev/null || stat -c%s "$SO_SRC") bytes)"

if [[ "$BUILD_ONLY" -eq 1 ]]; then
    echo "==> --build-only specified; skipping adb installation."
    exit 0
fi

if [[ ! -x "$ADB" ]]; then
    echo "error: adb binary not found at $ADB" >&2
    exit 1
fi

if [[ "${#TARGET_SERIALS[@]}" -eq 0 ]]; then
    while IFS= read -r serial; do
        [[ -n "$serial" ]] && TARGET_SERIALS+=("$serial")
    done < <("$ADB" devices | awk 'NR>1 && $2=="device" {print $1}')
fi

if [[ "${#TARGET_SERIALS[@]}" -eq 0 ]]; then
    echo "error: no authorized Android devices connected via adb." >&2
    exit 1
fi

FAILURES=0
for serial in "${TARGET_SERIALS[@]}"; do
    model="$("$ADB" -s "$serial" shell getprop ro.product.model 2>/dev/null | tr -d '\r')"
    sdk="$("$ADB" -s "$serial" shell getprop ro.build.version.sdk 2>/dev/null | tr -d '\r')"
    echo "==> Installing onto $serial ($model, API $sdk)..."
    if "$ADB" -s "$serial" install -r -t "$APK_OUT"; then
        echo "    Installed cleanly on $serial ($model)."
        if [[ "$NO_LAUNCH" -eq 0 ]]; then
            "$ADB" -s "$serial" shell am start -W -n io.emo.mobile/.MainActivity || true
        fi
    else
        echo "    Install failed or awaiting on-device confirmation on $serial ($model)." >&2
        FAILURES=$((FAILURES + 1))
    fi
done

if [[ "$FAILURES" -gt 0 ]]; then
    exit 1
fi
