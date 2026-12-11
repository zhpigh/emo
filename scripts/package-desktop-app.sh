#!/usr/bin/env bash
set -euo pipefail

# Build and assemble the standalone macOS emo.app bundle from apps/emo-desktop.
# Portable macOS /bin/bash 3.2 safe (zero bash arrays).

SCRIPT_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
REPO_ROOT="$(CDPATH='' cd -- "${SCRIPT_DIR}/.." && pwd)"
APP_CRATE_DIR="${REPO_ROOT}/apps/emo-desktop"

OUT_DIR="${REPO_ROOT}/target/dist"
APP_NAME="emo.app"
EMO_BIN=""
BUNDLE_EMO=1
SKIP_BUILD=0
DO_INSTALL=0
INSTALL_DIR="${HOME}/Applications"
CARGO_JOBS="${CARGO_BUILD_JOBS:-2}"

usage() {
  cat <<'EOF'
Usage: scripts/package-desktop-app.sh [OPTIONS]

Build apps/emo-desktop (release) and assemble a standalone macOS emo.app bundle.

Options:
  --out-dir <dir>       Output directory for emo.app (default: target/dist)
  --emo-bin <path>      Explicit path to emo CLI binary to bundle into Contents/MacOS/emo
  --no-bundle-emo       Do not copy sibling emo CLI binary into Contents/MacOS/emo
  --skip-build          Skip cargo build; require prebuilt apps/emo-desktop/target/release/emo-desktop
  --install             Atomically install the built emo.app into ~/Applications/emo.app
  --install-dir <dir>   Override destination directory for --install (default: ~/Applications)
  -h, --help            Show this help
EOF
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

read_desktop_version() {
  awk '
    /^\[package\]/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^[[:space:]]*version[[:space:]]*=/ {
      sub(/^[^"]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' "${APP_CRATE_DIR}/Cargo.toml"
}

file_bytes() {
  wc -c < "$1" | tr -d '[:space:]'
}

format_mib() {
  awk -v b="$1" 'BEGIN { printf "%.2f MiB", b / 1048576.0 }'
}

resolve_emo_bin() {
  if [ -n "${EMO_BIN}" ]; then
    [ -f "${EMO_BIN}" ] || die "--emo-bin does not exist: ${EMO_BIN}"
    printf '%s\n' "${EMO_BIN}"
    return 0
  fi
  if [ -x "${REPO_ROOT}/target/release/emo" ]; then
    printf '%s\n' "${REPO_ROOT}/target/release/emo"
    return 0
  fi
  if [ -x "${HOME}/.emo/bin/emo" ]; then
    printf '%s\n' "${HOME}/.emo/bin/emo"
    return 0
  fi
  return 1
}

generate_app_icon() {
  local out_icns="$1"
  local work_dir="$2"
  local base_png="${work_dir}/icon_1024.png"
  local iconset_dir="${work_dir}/AppIcon.iconset"

  command -v python3 >/dev/null 2>&1 || die "python3 is required to generate AppIcon.icns"
  command -v sips >/dev/null 2>&1 || die "sips is required to generate AppIcon.icns"
  command -v iconutil >/dev/null 2>&1 || die "iconutil is required to generate AppIcon.icns"

  # Render a crisp 1024x1024 emerald/teal rounded-square "e" icon using pure Python stdlib.
  python3 - "${base_png}" <<'PY'
import math
import struct
import sys
import zlib

out_path = sys.argv[1]
SIZE = 512  # Render at 512x512 then scale cleanly to 1024 via sips for fast crisp output.

def clamp01(x):
    return 0.0 if x < 0.0 else (1.0 if x > 1.0 else x)

def smoothstep(edge0, edge1, x):
    t = clamp01((x - edge0) / (edge1 - edge0))
    return t * t * (3.0 - 2.0 * t)

def sd_rounded_box(px, py, bx, by, r):
    qx = abs(px) - bx + r
    qy = abs(py) - by + r
    return math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - r

def sd_segment(px, py, ax, ay, bx, by):
    pax, pay = px - ax, py - ay
    bax, bay = bx - ax, by - ay
    denom = bax * bax + bay * bay
    h = clamp01((pax * bax + pay * bay) / denom) if denom > 0.0 else 0.0
    return math.hypot(pax - bax * h, pay - bay * h)

def sd_letter_e(px, py):
    # Centered geometric lowercase 'e' in normalized [-1, 1] icon coordinates.
    # Outer ring with an open lower-right gap + crisp horizontal crossbar.
    r_mid = 0.345
    half_stroke = 0.072
    cx, cy = 0.0, 0.02
    dx = px - cx
    dy = py - cy
    dist_c = math.hypot(dx, dy)
    ang = math.atan2(dy, dx)  # +x right (0), +y down (+pi/2)

    # Gap sits in lower-right quadrant: between +0.16 rad and +0.86 rad.
    gap_start = 0.14
    gap_end = 0.88
    if gap_start < ang < gap_end:
        # Distance to the two rounded arc caps at gap_start and gap_end.
        d1 = math.hypot(dx - r_mid * math.cos(gap_start), dy - r_mid * math.sin(gap_start)) - half_stroke
        d2 = math.hypot(dx - r_mid * math.cos(gap_end), dy - r_mid * math.sin(gap_end)) - half_stroke
        d_ring = min(d1, d2)
    else:
        d_ring = abs(dist_c - r_mid) - half_stroke

    # Horizontal crossbar from left inner ring to right outer ring, slightly above center.
    bar_y = cy + 0.005
    d_bar = sd_segment(px, py, cx - r_mid + 0.01, bar_y, cx + r_mid, bar_y) - (half_stroke * 0.88)

    # Cap right side of bar cleanly along the outer circle boundary.
    d_outer_clip = dist_c - (r_mid + half_stroke)
    d_bar_clipped = max(d_bar, d_outer_clip)

    return min(d_ring, d_bar_clipped)

rows = bytearray()
inv_half = 2.0 / SIZE
aa = 2.2 / SIZE

for y in range(SIZE):
    rows.append(0)  # PNG filter type 0 (None)
    ny = (y + 0.5) * inv_half - 1.0
    for x in range(SIZE):
        nx = (x + 0.5) * inv_half - 1.0

        # macOS HIG icon canvas inset (~82% rounded square).
        d_bg = sd_rounded_box(nx, ny, 0.82, 0.82, 0.37)
        bg_alpha = 1.0 - smoothstep(-aa, aa, d_bg)

        if bg_alpha <= 0.001:
            rows.extend((0, 0, 0, 0))
            continue

        # Subtle emerald-to-teal diagonal gradient matching emo brand palette.
        t = clamp01(0.5 + 0.38 * nx + 0.45 * ny)
        r = 0.0 + 0.0 * t
        g = 196.0 * (1.0 - t) + 142.0 * t
        b = 154.0 * (1.0 - t) + 114.0 * t

        # Subtle top-left specular highlight inside the rounded square.
        hl = clamp01(1.0 - math.hypot(nx + 0.42, ny + 0.48) * 0.95)
        r = min(255.0, r + 26.0 * hl)
        g = min(255.0, g + 28.0 * hl)
        b = min(255.0, b + 22.0 * hl)

        # Subtle inner rim highlight.
        rim = smoothstep(-0.045, -0.008, d_bg) * (1.0 - smoothstep(-0.008, 0.005, d_bg))
        r = min(255.0, r + 18.0 * rim)
        g = min(255.0, g + 24.0 * rim)
        b = min(255.0, b + 20.0 * rim)

        # Soft shadow behind glyph.
        d_shadow = sd_letter_e(nx, ny - 0.028)
        shadow = (1.0 - smoothstep(-0.01, 0.055, d_shadow)) * 0.16
        r *= (1.0 - shadow)
        g *= (1.0 - shadow)
        b *= (1.0 - shadow)

        # Crisp white geometric 'e'.
        d_e = sd_letter_e(nx, ny)
        e_cov = 1.0 - smoothstep(-aa, aa, d_e)
        r = r * (1.0 - e_cov) + 255.0 * e_cov
        g = g * (1.0 - e_cov) + 255.0 * e_cov
        b = b * (1.0 - e_cov) + 255.0 * e_cov

        a = int(round(bg_alpha * 255.0))
        rows.extend((int(round(r)), int(round(g)), int(round(b)), a))

def png_chunk(tag, payload):
    return (
        struct.pack(">I", len(payload))
        + tag
        + payload
        + struct.pack(">I", zlib.crc32(tag + payload) & 0xFFFFFFFF)
    )

ihdr = struct.pack(">IIBBBBB", SIZE, SIZE, 8, 6, 0, 0, 0)
idat = zlib.compress(bytes(rows), level=6)
png_bytes = (
    b"\x89PNG\r\n\x1a\n"
    + png_chunk(b"IHDR", ihdr)
    + png_chunk(b"IDAT", idat)
    + png_chunk(b"IEND", b"")
)
with open(out_path, "wb") as f:
    f.write(png_bytes)
PY

  mkdir -p "${iconset_dir}"
  sips -z 16 16     "${base_png}" --out "${iconset_dir}/icon_16x16.png"      >/dev/null
  sips -z 32 32     "${base_png}" --out "${iconset_dir}/icon_16x16@2x.png"   >/dev/null
  sips -z 32 32     "${base_png}" --out "${iconset_dir}/icon_32x32.png"      >/dev/null
  sips -z 64 64     "${base_png}" --out "${iconset_dir}/icon_32x32@2x.png"   >/dev/null
  sips -z 128 128   "${base_png}" --out "${iconset_dir}/icon_128x128.png"    >/dev/null
  sips -z 256 256   "${base_png}" --out "${iconset_dir}/icon_128x128@2x.png" >/dev/null
  sips -z 256 256   "${base_png}" --out "${iconset_dir}/icon_256x256.png"    >/dev/null
  sips -z 512 512   "${base_png}" --out "${iconset_dir}/icon_256x256@2x.png" >/dev/null
  sips -z 512 512   "${base_png}" --out "${iconset_dir}/icon_512x512.png"    >/dev/null
  sips -z 1024 1024 "${base_png}" --out "${iconset_dir}/icon_512x512@2x.png" >/dev/null

  iconutil -c icns "${iconset_dir}" -o "${out_icns}"
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --out-dir)
      [ "$#" -ge 2 ] || die "--out-dir requires a value"
      OUT_DIR="$2"
      shift 2
      ;;
    --emo-bin)
      [ "$#" -ge 2 ] || die "--emo-bin requires a value"
      EMO_BIN="$2"
      shift 2
      ;;
    --no-bundle-emo)
      BUNDLE_EMO=0
      shift
      ;;
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    --install)
      DO_INSTALL=1
      shift
      ;;
    --install-dir)
      [ "$#" -ge 2 ] || die "--install-dir requires a value"
      INSTALL_DIR="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unrecognized argument: $1"
      ;;
  esac
done

[ "$(uname -s)" = "Darwin" ] || die "package-desktop-app.sh builds a macOS .app bundle and must run on macOS"

VERSION="$(read_desktop_version)"
[ -n "${VERSION}" ] || die "unable to read version from ${APP_CRATE_DIR}/Cargo.toml"

if [ "${SKIP_BUILD}" -eq 0 ]; then
  printf '==> Building apps/emo-desktop (release, CARGO_BUILD_JOBS=%s)\n' "${CARGO_JOBS}"
  (
    cd "${APP_CRATE_DIR}"
    CARGO_BUILD_JOBS="${CARGO_JOBS}" cargo build --release
  )
fi

DESKTOP_BIN="${APP_CRATE_DIR}/target/release/emo-desktop"
[ -x "${DESKTOP_BIN}" ] || die "release binary not found: ${DESKTOP_BIN}"

mkdir -p "${OUT_DIR}"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/emo-desktop-pkg.XXXXXX")"
STAGING_APP="${OUT_DIR}/.${APP_NAME}.staging.$$"
FINAL_APP="${OUT_DIR}/${APP_NAME}"

cleanup() {
  rm -rf "${WORK_DIR}" "${STAGING_APP}"
}
trap cleanup EXIT

rm -rf "${STAGING_APP}"
mkdir -p "${STAGING_APP}/Contents/MacOS" "${STAGING_APP}/Contents/Resources"

cp "${DESKTOP_BIN}" "${STAGING_APP}/Contents/MacOS/emo-desktop"
chmod 0755 "${STAGING_APP}/Contents/MacOS/emo-desktop"

BUNDLED_EMO_PATH=""
if [ "${BUNDLE_EMO}" -eq 1 ]; then
  if BUNDLED_EMO_PATH="$(resolve_emo_bin)"; then
    cp "${BUNDLED_EMO_PATH}" "${STAGING_APP}/Contents/MacOS/emo"
    chmod 0755 "${STAGING_APP}/Contents/MacOS/emo"
  else
    printf 'note: no prebuilt `emo` binary found (checked target/release/emo and ~/.emo/bin/emo); bundling emo-desktop only\n'
  fi
fi

generate_app_icon "${STAGING_APP}/Contents/Resources/AppIcon.icns" "${WORK_DIR}"

cat > "${STAGING_APP}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>emo</string>
  <key>CFBundleExecutable</key>
  <string>emo-desktop</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>io.emo.desktop</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>emo</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>12.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSAppTransportSecurity</key>
  <dict>
    <key>NSAllowsLocalNetworking</key>
    <true/>
  </dict>
</dict>
</plist>
EOF

sign_app_bundle() {
  local app_dir="$1"
  command -v codesign >/dev/null 2>&1 || die "codesign is required to sign emo.app"
  if [ -f "${app_dir}/Contents/MacOS/emo" ]; then
    codesign --force --sign - --identifier io.emo.desktop "${app_dir}/Contents/MacOS/emo"
  fi
  codesign --force --sign - --identifier io.emo.desktop "${app_dir}/Contents/MacOS/emo-desktop"
  codesign --force --deep --sign - --identifier io.emo.desktop "${app_dir}"
  codesign --verify --deep --strict "${app_dir}"
  local cs_info=""
  cs_info="$(codesign -dv "${app_dir}" 2>&1)" || die "codesign -dv failed for ${app_dir}"
  printf '%s\n' "${cs_info}" | grep -q '^Identifier=io\.emo\.desktop$' \
    || die "expected codesign Identifier=io.emo.desktop for ${app_dir}"
}

sign_app_bundle "${STAGING_APP}"

rm -rf "${FINAL_APP}"
mv "${STAGING_APP}" "${FINAL_APP}"

DESKTOP_BYTES="$(file_bytes "${FINAL_APP}/Contents/MacOS/emo-desktop")"
ICON_BYTES="$(file_bytes "${FINAL_APP}/Contents/Resources/AppIcon.icns")"
BUNDLE_KB="$(du -sk "${FINAL_APP}" | awk '{ print $1 }')"

printf '==> Assembled %s (version %s)\n' "${FINAL_APP}" "${VERSION}"
printf '    emo-desktop:  %s bytes (%s)\n' "${DESKTOP_BYTES}" "$(format_mib "${DESKTOP_BYTES}")"
if [ -f "${FINAL_APP}/Contents/MacOS/emo" ]; then
  EMO_BYTES="$(file_bytes "${FINAL_APP}/Contents/MacOS/emo")"
  printf '    bundled emo:  %s bytes (%s) [from %s]\n' "${EMO_BYTES}" "$(format_mib "${EMO_BYTES}")" "${BUNDLED_EMO_PATH}"
fi
printf '    AppIcon.icns: %s bytes\n' "${ICON_BYTES}"
printf '    Bundle disk:  %s KiB\n' "${BUNDLE_KB}"
printf '    Codesign ID:  io.emo.desktop (verified)\n'

stop_pid_gracefully() {
  local pid="$1"
  [ -n "${pid}" ] || return 0
  kill -0 "${pid}" 2>/dev/null || return 0
  kill -TERM "${pid}" 2>/dev/null || true
  local tries=0
  while [ "${tries}" -lt 30 ]; do
    kill -0 "${pid}" 2>/dev/null || return 0
    sleep 0.1
    tries=$((tries + 1))
  done
  kill -KILL "${pid}" 2>/dev/null || true
}

stop_running_emo_instances() {
  local target_home="${EMO_HOME:-${HOME}/.emo}"
  printf '==> Stopping running emo.app / Emo.app / stale emo daemon before install\n'

  # 1. Stop any running emo-desktop / emo.app / Emo.app GUI processes cleanly.
  local pid=""
  for pid in $(ps -axo pid=,command= | awk -v self="$$" '
    $1 == self || /awk/ { next }
    /\/(emo|Emo)\.app\/Contents\/MacOS\/(emo-desktop|emo)([[:space:]]|$)/ { print $1; next }
    /(^|\/)emo-desktop([[:space:]]|$)/ { print $1; next }
  '); do
    stop_pid_gracefully "${pid}"
  done

  # 2. Cleanly stop any running emo daemon for target_home (prevent zombie old daemons).
  if [ -n "${BUNDLED_EMO_PATH}" ] && [ -x "${BUNDLED_EMO_PATH}" ]; then
    EMO_HOME="${target_home}" "${BUNDLED_EMO_PATH}" daemon stop >/dev/null 2>&1 || true
  elif [ -x "${target_home}/bin/emo" ]; then
    EMO_HOME="${target_home}" "${target_home}/bin/emo" daemon stop >/dev/null 2>&1 || true
  fi

  local pid_file="${target_home}/run/daemon.pid"
  if [ -f "${pid_file}" ]; then
    local dpid=""
    dpid="$(tr -d '[:space:]' < "${pid_file}" 2>/dev/null || true)"
    if [ -n "${dpid}" ]; then
      stop_pid_gracefully "${dpid}"
    fi
  fi

  # 3. Catch any remaining daemon process bound to target_home.
  for pid in $(ps -axo pid=,command= | awk -v self="$$" -v home="${target_home}" '
    $1 == self || /awk/ { next }
    $0 ~ /(^|\/)emo([[:space:]]|$)/ && $0 ~ /[[:space:]]daemon([[:space:]]|$)/ && (index($0, home) > 0 || index($0, "/.emo/bin/emo") > 0) { print $1 }
  '); do
    stop_pid_gracefully "${pid}"
  done
}

if [ "${DO_INSTALL}" -eq 1 ]; then
  stop_running_emo_instances
  mkdir -p "${INSTALL_DIR}"
  INSTALL_TARGET="${INSTALL_DIR}/${APP_NAME}"
  LEGACY_TARGET="${INSTALL_DIR}/Emo.app"
  INSTALL_STAGE="${INSTALL_DIR}/.${APP_NAME}.staging.$$"
  INSTALL_BACKUP="${INSTALL_DIR}/.${APP_NAME}.old.$$"
  LEGACY_BACKUP="${INSTALL_DIR}/.Emo.app.old.$$"
  rm -rf "${INSTALL_STAGE}" "${INSTALL_BACKUP}" "${LEGACY_BACKUP}"
  if command -v ditto >/dev/null 2>&1; then
    ditto "${FINAL_APP}" "${INSTALL_STAGE}"
  else
    cp -pR "${FINAL_APP}" "${INSTALL_STAGE}"
  fi
  if [ -e "${INSTALL_TARGET}" ]; then
    mv "${INSTALL_TARGET}" "${INSTALL_BACKUP}"
  fi
  if [ -e "${LEGACY_TARGET}" ]; then
    mv "${LEGACY_TARGET}" "${LEGACY_BACKUP}"
  fi
  mv "${INSTALL_STAGE}" "${INSTALL_TARGET}"
  rm -rf "${INSTALL_BACKUP}" "${LEGACY_BACKUP}"
  codesign --verify --deep --strict "${INSTALL_TARGET}"
  codesign -dv "${INSTALL_TARGET}" 2>&1 | grep -q '^Identifier=io\.emo\.desktop$' \
    || die "installed bundle failed codesign Identifier=io.emo.desktop check"
  printf '==> Installed atomically to %s (Identifier=io.emo.desktop)\n' "${INSTALL_TARGET}"
fi
