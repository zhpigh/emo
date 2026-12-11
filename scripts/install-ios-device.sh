#!/usr/bin/env bash
# Build, sign, install, and launch the native iOS `emo` app (linked with shared Rust
# `apps/emo-mobile/core` `libemo_mobile_core.a`) onto a connected physical iPhone.
#
# Usage:
#   scripts/install-ios-device.sh [--build-only] [--sim-only] [--device-id <devicectl-id>] [--udid <hw-udid>]
#
# Environment overrides:
#   EMO_IOS_TEAM_ID        Apple Development Team ID (default: 356AA8M2D4)
#   EMO_IOS_BUNDLE_ID      Bundle identifier (default: com.zhanping.emo)
#   EMO_IOS_DEVICE_ID      devicectl device identifier (auto-detected if omitted)
#   EMO_IOS_HW_UDID        xcodebuild destination hardware UDID (auto-detected if omitted)
#   CARGO_BUILD_JOBS       Parallel rustc jobs (default: 2)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CORE_DIR="${REPO_ROOT}/apps/emo-mobile/core"
IOS_DIR="${REPO_ROOT}/apps/emo-mobile/ios"
XCFRAMEWORK_PATH="${IOS_DIR}/Frameworks/EmoMobileCore.xcframework"
DERIVED_DATA="${IOS_DIR}/build/DerivedData"

TEAM_ID="${EMO_IOS_TEAM_ID:-356AA8M2D4}"
BUNDLE_ID="${EMO_IOS_BUNDLE_ID:-com.zhanping.emo}"
DEVICE_ID="${EMO_IOS_DEVICE_ID:-}"
HW_UDID="${EMO_IOS_HW_UDID:-}"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

BUILD_ONLY=0
SIM_ONLY=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --build-only) BUILD_ONLY=1; shift ;;
    --sim-only) SIM_ONLY=1; shift ;;
    --device-id) DEVICE_ID="$2"; shift 2 ;;
    --udid) HW_UDID="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,15p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

echo "==> [1/5] Cross-compiling shared Rust emo-mobile-core (libemo_mobile_core.a)..."
# Use fat LTO + embed-bitcode=no so rustc emits compact, pure Mach-O ARM64 object code
# with zero LLVM bitcode version skew against Apple Xcode's linker.
RUSTFLAGS_IOS="-C embed-bitcode=no"
export CARGO_PROFILE_RELEASE_LTO="fat"

if [[ "${SIM_ONLY}" -eq 0 ]]; then
  RUSTFLAGS="${RUSTFLAGS_IOS}" cargo build \
    --release \
    --manifest-path "${CORE_DIR}/Cargo.toml" \
    --target aarch64-apple-ios
fi

RUSTFLAGS="${RUSTFLAGS_IOS}" cargo build \
  --release \
  --manifest-path "${CORE_DIR}/Cargo.toml" \
  --target aarch64-apple-ios-sim

echo "==> [2/5] Packaging EmoMobileCore.xcframework..."
rm -rf "${XCFRAMEWORK_PATH}"
mkdir -p "${IOS_DIR}/Frameworks"

XC_ARGS=()
if [[ -f "${CORE_DIR}/target/aarch64-apple-ios/release/libemo_mobile_core.a" ]]; then
  XC_ARGS+=(
    -library "${CORE_DIR}/target/aarch64-apple-ios/release/libemo_mobile_core.a"
    -headers "${CORE_DIR}/include"
  )
fi
if [[ -f "${CORE_DIR}/target/aarch64-apple-ios-sim/release/libemo_mobile_core.a" ]]; then
  XC_ARGS+=(
    -library "${CORE_DIR}/target/aarch64-apple-ios-sim/release/libemo_mobile_core.a"
    -headers "${CORE_DIR}/include"
  )
fi

xcodebuild -create-xcframework "${XC_ARGS[@]}" -output "${XCFRAMEWORK_PATH}" >/dev/null

if [[ "${SIM_ONLY}" -eq 1 ]]; then
  echo "==> [3/5] Building emo.app for iOS Simulator..."
  xcodebuild \
    -project "${IOS_DIR}/emo.xcodeproj" \
    -scheme emo \
    -configuration Debug \
    -sdk iphonesimulator \
    -destination "generic/platform=iOS Simulator" \
    -derivedDataPath "${DERIVED_DATA}" \
    PRODUCT_BUNDLE_IDENTIFIER="${BUNDLE_ID}" \
    CODE_SIGNING_ALLOWED=NO \
    build
  APP_PATH="${DERIVED_DATA}/Build/Products/Debug-iphonesimulator/emo.app"
  BIN_PATH="${APP_PATH}/emo.debug.dylib"
  [[ -f "${BIN_PATH}" ]] || BIN_PATH="${APP_PATH}/emo"
  echo "==> Verifying linked Rust C-ABI symbols in ${BIN_PATH}..."
  nm "${BIN_PATH}" | grep -E " T _emo_mobile_(dispatch_json|free_string|version|disk_body_bytes|parse_pairing_uri)"
  echo "==> Simulator build ready: ${APP_PATH}"
  exit 0
fi

# Auto-detect connected physical iPhone if not passed explicitly.
if [[ -z "${DEVICE_ID}" ]]; then
  DEVICE_ID="$(xcrun devicectl list devices 2>/dev/null | awk '/available \(paired\)/ { for(i=1;i<=NF;i++) if($i ~ /^[0-9A-F-]{36}$/) { print $i; exit } }')"
fi

if [[ -z "${HW_UDID}" ]]; then
  HW_UDID="$(xcrun xctrace list devices 2>/dev/null | awk '/iPhone/ && !/Simulator/ { if (match($0, /\(([0-9A-Fa-f-]+)\)$/)) { print substr($0, RSTART+1, RLENGTH-2); exit } }')"
fi

DEST="generic/platform=iOS"
if [[ -n "${HW_UDID}" ]]; then
  DEST="id=${HW_UDID}"
fi

echo "==> [3/5] Building and signing emo.app for physical iOS device (${DEST}, team=${TEAM_ID}, bundle=${BUNDLE_ID})..."
xcodebuild \
  -project "${IOS_DIR}/emo.xcodeproj" \
  -scheme emo \
  -configuration Release \
  -sdk iphoneos \
  -destination "${DEST}" \
  -derivedDataPath "${DERIVED_DATA}" \
  DEVELOPMENT_TEAM="${TEAM_ID}" \
  PRODUCT_BUNDLE_IDENTIFIER="${BUNDLE_ID}" \
  -allowProvisioningUpdates \
  build

APP_PATH="${DERIVED_DATA}/Build/Products/Release-iphoneos/emo.app"
if [[ ! -d "${APP_PATH}" ]]; then
  echo "ERROR: Built app bundle not found at ${APP_PATH}" >&2
  exit 1
fi

echo "==> Verifying linked Rust emo-mobile-core symbols in ${APP_PATH}/emo..."
if nm "${APP_PATH}/emo" | grep -q "emo_mobile_dispatch_json"; then
  nm "${APP_PATH}/emo" | grep -E "emo_mobile_(dispatch_json|free_string|version|disk_body_bytes|parse_pairing_uri)"
else
  echo "WARNING: Rust symbols stripped in release binary; verifying Mach-O load & strings..."
  strings "${APP_PATH}/emo" | grep -E "emo-mobile-e2ee-v1|emo-pair://v1|emo-v1/m2d/chacha20poly1305-key" | head -n 6
fi

if [[ "${BUILD_ONLY}" -eq 1 ]]; then
  echo "==> Build-only complete: ${APP_PATH}"
  exit 0
fi

if [[ -z "${DEVICE_ID}" ]]; then
  echo "ERROR: No paired physical iPhone detected by devicectl. Connect your iPhone and re-run." >&2
  exit 1
fi

echo "==> [4/5] Installing emo.app onto device ${DEVICE_ID}..."
xcrun devicectl device install app --device "${DEVICE_ID}" "${APP_PATH}"

echo "==> [5/5] Launching ${BUNDLE_ID} on device ${DEVICE_ID}..."
xcrun devicectl device process launch --device "${DEVICE_ID}" "${BUNDLE_ID}"
