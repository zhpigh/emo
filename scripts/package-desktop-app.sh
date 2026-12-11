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
  local iconset_dir="${work_dir}/AppIcon.iconset"

  command -v python3 >/dev/null 2>&1 || die "python3 is required to generate AppIcon.icns"
  command -v iconutil >/dev/null 2>&1 || die "iconutil is required to generate AppIcon.icns"

  mkdir -p "${iconset_dir}"

  # Render the official emo Plan-1 Flat 2D Swiss Interlock icon directly at every
  # macOS iconset resolution (16..1024px) using pure Python stdlib:
  # - Apple macOS HIG Icon Grid continuous squircle (824/1024 = 80.5%, 100px margin, superellipse n=5.4), solid #111417
  # - Refined optical-scale 180-deg rotationally symmetric 45-deg interlocking U-arcs (#FFFFFF & #10B981)
  # - 4x4 supersampled AA for small sizes (<=128px) and exact SDF AA for large sizes.
  python3 - "${iconset_dir}" <<'PY'
import math
import os
import shutil
import struct
import sys
import zlib

iconset_dir = sys.argv[1]

# Canonical Plan-1 Swiss Interlock geometry (matches assets/emo-logo.svg 1:1)
SQ_FRAC = 824.0 / 1024.0
SQ_N = 5.4
STROKE_FRAC = 0.080
GAP_FRAC = 0.060
U_OUT_RATIO = 1.24
INV_SQRT2 = 1.0 / math.sqrt(2.0)

BG_R, BG_G, BG_B = 17.0, 20.0, 23.0     # #111417 obsidian charcoal
W_R, W_G, W_B = 255.0, 255.0, 255.0     # #FFFFFF crisp white
E_R, E_G, E_B = 16.0, 185.0, 129.0      # #10B981 flat emerald

def smoothstep(edge0, edge1, x):
    if x <= edge0:
        return 0.0
    if x >= edge1:
        return 1.0
    t = (x - edge0) / (edge1 - edge0)
    return t * t * (3.0 - 2.0 * t)

def sd_squircle(dx, dy, half_a):
    ax = abs(dx) / half_a
    ay = abs(dy) / half_a
    if ax == 0.0 and ay == 0.0:
        return -half_a
    ax_n1 = ax ** (SQ_N - 1.0)
    ay_n1 = ay ** (SQ_N - 1.0)
    f = ax_n1 * ax + ay_n1 * ay - 1.0
    g = (SQ_N / half_a) * math.hypot(ax_n1, ay_n1)
    return f / g if g > 1e-12 else -half_a

def sd_hook(u, v, h, hs, u_out):
    # Outer straight arm: (-h, -3h) -> (u_out, -3h)
    uc1 = -h if u < -h else (u_out if u > u_out else u)
    d1 = math.hypot(u - uc1, v + 3.0 * h)
    # Inner straight arm: (-h, +h) -> (+h, +h)
    uc2 = -h if u < -h else (h if u > h else u)
    d2 = math.hypot(u - uc2, v - h)
    d = d1 if d1 < d2 else d2
    # Semicircular bend centered at (-h, -h), radius 2h on half-plane u <= -h
    if u <= -h:
        d3 = abs(math.hypot(u + h, v + h) - 2.0 * h)
        if d3 < d:
            d = d3
    return d - hs

def sample_pixel(dx, dy, half_a, h, hs, u_out, aa):
    d_sq = sd_squircle(dx, dy, half_a)
    a_bg = 1.0 - smoothstep(-aa, aa, d_sq)
    if a_bg <= 0.0005:
        return (0.0, 0.0, 0.0, 0.0)
    u = (dx - dy) * INV_SQRT2
    v = (dx + dy) * INV_SQRT2
    dw = sd_hook(u, v, h, hs, u_out)
    dg = sd_hook(-u, -v, h, hs, u_out)
    cw = 1.0 - smoothstep(-aa, aa, dw)
    cg = 1.0 - smoothstep(-aa, aa, dg)
    r, g, b = BG_R, BG_G, BG_B
    if cw > 0.0:
        r = r * (1.0 - cw) + W_R * cw
        g = g * (1.0 - cw) + W_G * cw
        b = b * (1.0 - cw) + W_B * cw
    if cg > 0.0:
        r = r * (1.0 - cg) + E_R * cg
        g = g * (1.0 - cg) + E_G * cg
        b = b * (1.0 - cg) + E_B * cg
    return (r * a_bg, g * a_bg, b * a_bg, a_bg)

def write_png(path, size, rows_bytes):
    def png_chunk(tag, payload):
        return (
            struct.pack(">I", len(payload))
            + tag
            + payload
            + struct.pack(">I", zlib.crc32(tag + payload) & 0xFFFFFFFF)
        )
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(rows_bytes), level=6)
    png_bytes = (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", ihdr)
        + png_chunk(b"IDAT", idat)
        + png_chunk(b"IEND", b"")
    )
    with open(path, "wb") as f:
        f.write(png_bytes)

def render_size(size, out_path):
    sq_w = size * SQ_FRAC
    half_a = sq_w * 0.5
    cx = cy = size * 0.5
    stroke = STROKE_FRAC * sq_w
    gap = GAP_FRAC * sq_w
    h = (stroke + gap) * 0.5
    hs = stroke * 0.5
    u_out = U_OUT_RATIO * h

    rows = bytearray()
    if size <= 128:
        # 4x4 supersampled AA for crystal-clear separation at 16px..128px
        sub_offsets = (-0.375, -0.125, 0.125, 0.375)
        aa = 0.25
        for y in range(size):
            rows.append(0)
            by = (y + 0.5) - cy
            for x in range(size):
                bx = (x + 0.5) - cx
                if abs(bx) > half_a + 1.5 or abs(by) > half_a + 1.5:
                    rows.extend((0, 0, 0, 0))
                    continue
                sr = sg = sb = sa = 0.0
                for oy in sub_offsets:
                    dy = by + oy
                    for ox in sub_offsets:
                        pr, pg, pb, pa = sample_pixel(bx + ox, dy, half_a, h, hs, u_out, aa)
                        sr += pr
                        sg += pg
                        sb += pb
                        sa += pa
                sa /= 16.0
                if sa <= 0.0005:
                    rows.extend((0, 0, 0, 0))
                else:
                    inv = 1.0 / (sa * 16.0)
                    rows.extend((
                        int(round(min(255.0, max(0.0, sr * inv)))),
                        int(round(min(255.0, max(0.0, sg * inv)))),
                        int(round(min(255.0, max(0.0, sb * inv)))),
                        int(round(min(255.0, max(0.0, sa * 255.0)))),
                    ))
    else:
        # High-resolution exact SDF AA with fast-path bounds for flat interior/exterior
        aa = 0.65
        outer_lim = half_a + aa + 1.0
        # Safe flat interior square well inside n=5.4 superellipse
        inner_safe = half_a * 0.80
        mark_rx = (math.sqrt(2.0) + 2.0) * h + hs + aa + 1.0
        mark_ry = (3.0 + U_OUT_RATIO) * h * INV_SQRT2 + hs + aa + 1.0
        bg_px = bytes((17, 20, 23, 255))
        zero_px = bytes((0, 0, 0, 0))

        for y in range(size):
            rows.append(0)
            dy = (y + 0.5) - cy
            ady = abs(dy)
            if ady > outer_lim:
                rows.extend(zero_px * size)
                continue
            in_mark_y = ady <= mark_ry
            in_safe_y = ady <= inner_safe
            for x in range(size):
                dx = (x + 0.5) - cx
                adx = abs(dx)
                if adx > outer_lim:
                    rows.extend(zero_px)
                    continue
                if in_safe_y and adx <= inner_safe:
                    a_bg = 1.0
                else:
                    d_sq = sd_squircle(dx, dy, half_a)
                    if d_sq >= aa:
                        rows.extend(zero_px)
                        continue
                    a_bg = 1.0 if d_sq <= -aa else (1.0 - smoothstep(-aa, aa, d_sq))

                if not (in_mark_y and adx <= mark_rx):
                    if a_bg >= 0.999:
                        rows.extend(bg_px)
                    else:
                        rows.extend((17, 20, 23, int(round(a_bg * 255.0))))
                    continue

                u = (dx - dy) * INV_SQRT2
                v = (dx + dy) * INV_SQRT2
                dw = sd_hook(u, v, h, hs, u_out)
                dg = sd_hook(-u, -v, h, hs, u_out)
                if dw >= aa and dg >= aa:
                    if a_bg >= 0.999:
                        rows.extend(bg_px)
                    else:
                        rows.extend((17, 20, 23, int(round(a_bg * 255.0))))
                    continue

                cw = 1.0 if dw <= -aa else (0.0 if dw >= aa else 1.0 - smoothstep(-aa, aa, dw))
                cg = 1.0 if dg <= -aa else (0.0 if dg >= aa else 1.0 - smoothstep(-aa, aa, dg))
                r, g, b = BG_R, BG_G, BG_B
                if cw > 0.0:
                    r = r * (1.0 - cw) + W_R * cw
                    g = g * (1.0 - cw) + W_G * cw
                    b = b * (1.0 - cw) + W_B * cw
                if cg > 0.0:
                    r = r * (1.0 - cg) + E_R * cg
                    g = g * (1.0 - cg) + E_G * cg
                    b = b * (1.0 - cg) + E_B * cg
                rows.extend((
                    int(round(r)),
                    int(round(g)),
                    int(round(b)),
                    int(round(a_bg * 255.0)),
                ))

    write_png(out_path, size, rows)

# Render each unique size once, then copy shared 1x/@2x pairs.
unique_targets = (
    (16, "icon_16x16.png", ()),
    (32, "icon_16x16@2x.png", ("icon_32x32.png",)),
    (64, "icon_32x32@2x.png", ()),
    (128, "icon_128x128.png", ()),
    (256, "icon_128x128@2x.png", ("icon_256x256.png",)),
    (512, "icon_256x256@2x.png", ("icon_512x512.png",)),
    (1024, "icon_512x512@2x.png", ()),
)
for sz, primary, aliases in unique_targets:
    primary_path = os.path.join(iconset_dir, primary)
    render_size(sz, primary_path)
    for alias in aliases:
        shutil.copyfile(primary_path, os.path.join(iconset_dir, alias))
PY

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
  grep -q '^Identifier=io\.emo\.desktop$' <<< "${cs_info}" \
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
  INSTALLED_CS_INFO="$(codesign -dv "${INSTALL_TARGET}" 2>&1)" \
    || die "codesign -dv failed for ${INSTALL_TARGET}"
  grep -q '^Identifier=io\.emo\.desktop$' <<< "${INSTALLED_CS_INFO}" \
    || die "installed bundle failed codesign Identifier=io.emo.desktop check"
  printf '==> Installed atomically to %s (Identifier=io.emo.desktop)\n' "${INSTALL_TARGET}"
fi
