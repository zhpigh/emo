#!/usr/bin/env bash
set -euo pipefail

# Build and package the standalone Linux desktop bundle for emo:
#   emo-app-<version>-<platform>.tar.gz
# (e.g. emo-app-0.3.0-linux-x64.tar.gz)
# containing emo-desktop, optional sibling emo binary, official Plan-1 Flat 2D
# Swiss Interlock PNG/SVG icons, Freedesktop .desktop entry, and user installer.
#
# Portable across macOS /bin/bash 3.2 and Linux bash 5.x (zero bash arrays).

SCRIPT_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
REPO_ROOT="$(CDPATH='' cd -- "${SCRIPT_DIR}/.." && pwd)"
APP_CRATE_DIR="${REPO_ROOT}/apps/emo-desktop"

VERSION=""
TARGET=""
OUT_DIR="${REPO_ROOT}/target/dist"
EMO_BIN=""
DESKTOP_BIN=""
BUNDLE_EMO=1
SKIP_BUILD=0
DO_INSTALL=0
INSTALL_PREFIX="${HOME}/.local"
CARGO_JOBS="${CARGO_BUILD_JOBS:-2}"

usage() {
  cat <<'EOF'
Usage: scripts/package-desktop-linux.sh [OPTIONS]

Build apps/emo-desktop (release) and package a standalone Linux desktop tarball:
  emo-app-<version>-<platform>.tar.gz   (e.g. emo-app-0.3.0-linux-x64.tar.gz)

Options:
  --version <ver>            Release version (default: apps/emo-desktop/Cargo.toml version)
  --target <platform|triple> Platform slug or Rust triple (default: host slug, e.g. linux-x64)
  --out-dir <dir>       Output directory for the tarball (default: target/dist)
  --desktop-bin <path>  Explicit prebuilt emo-desktop binary path
  --emo-bin <path>      Explicit emo CLI binary path to bundle alongside emo-desktop
  --no-bundle-emo       Do not bundle the sibling emo CLI binary
  --skip-build          Skip cargo build; require prebuilt emo-desktop binary
  --install             Also install into ~/.local (override with --install-prefix)
  --install-prefix <d>  Destination prefix for --install (default: ~/.local)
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

normalize_platform_slug() {
  case "$1" in
    x86_64-unknown-linux-gnu|x86_64-unknown-linux-musl|linux-x64)
      printf 'linux-x64\n' ;;
    aarch64-unknown-linux-gnu|aarch64-unknown-linux-musl|linux-arm64)
      printf 'linux-arm64\n' ;;
    aarch64-apple-darwin|arm64-apple-darwin|macos-arm64)
      printf 'macos-arm64\n' ;;
    x86_64-apple-darwin|macos-x64)
      printf 'macos-x64\n' ;;
    x86_64-pc-windows-msvc|x86_64-pc-windows-gnu|windows-x64)
      printf 'windows-x64\n' ;;
    aarch64-pc-windows-msvc|aarch64-pc-windows-gnu|windows-arm64)
      printf 'windows-arm64\n' ;;
    *)
      printf '%s\n' "$1" ;;
  esac
}

detect_target() {
  if command -v rustc >/dev/null 2>&1; then
    local host=""
    host="$(rustc -vV | awk '/^host: / { h = $2 } END { if (h != "") print h }')"
    if [ -n "${host}" ]; then
      normalize_platform_slug "${host}"
      return 0
    fi
  fi
  local arch=""
  arch="$(uname -m)"
  case "${arch}" in
    x86_64|amd64)   printf 'linux-x64\n' ;;
    aarch64|arm64)  printf 'linux-arm64\n' ;;
    *)              die "unable to detect Linux platform slug for arch=${arch}; pass --target" ;;
  esac
}

validate_token() {
  local label="$1"
  local value="$2"
  [ -n "${value}" ] || die "${label} must not be empty"
  case "${value}" in
    */*|*..*|*[[:space:]]*)
      die "${label} contains invalid characters: ${value}"
      ;;
  esac
}

file_bytes() {
  wc -c < "$1" | tr -d '[:space:]'
}

format_mib() {
  awk -v b="$1" 'BEGIN { printf "%.2f MiB", b / 1048576.0 }'
}

compute_sha256() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${file}" | awk '{ print $1 }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${file}" | awk '{ print $1 }'
  else
    die "neither sha256sum nor shasum is available on PATH"
  fi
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

render_plan1_png_icons() {
  local icon_root="$1"
  command -v python3 >/dev/null 2>&1 || die "python3 is required to render Plan-1 PNG icons"

  mkdir -p \
    "${icon_root}/64x64/apps" \
    "${icon_root}/128x128/apps" \
    "${icon_root}/256x256/apps" \
    "${icon_root}/512x512/apps"

  python3 - "${icon_root}" <<'PY'
import math
import os
import struct
import sys
import zlib

icon_root = sys.argv[1]

# Canonical Plan-1 Flat 2D Swiss Interlock geometry (matches assets/emo-logo.svg 1:1)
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
    uc1 = -h if u < -h else (u_out if u > u_out else u)
    d1 = math.hypot(u - uc1, v + 3.0 * h)
    uc2 = -h if u < -h else (h if u > h else u)
    d2 = math.hypot(u - uc2, v - h)
    d = d1 if d1 < d2 else d2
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
        aa = 0.65
        outer_lim = half_a + aa + 1.0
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

for sz in (64, 128, 256, 512):
    out_path = os.path.join(icon_root, f"{sz}x{sz}", "apps", "io.emo.desktop.png")
    render_size(sz, out_path)
PY
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      [ "$#" -ge 2 ] || die "--version requires a value"
      VERSION="$2"
      shift 2
      ;;
    --target)
      [ "$#" -ge 2 ] || die "--target requires a value"
      TARGET="$2"
      shift 2
      ;;
    --out-dir)
      [ "$#" -ge 2 ] || die "--out-dir requires a value"
      OUT_DIR="$2"
      shift 2
      ;;
    --desktop-bin)
      [ "$#" -ge 2 ] || die "--desktop-bin requires a value"
      DESKTOP_BIN="$2"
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
    --install-prefix)
      [ "$#" -ge 2 ] || die "--install-prefix requires a value"
      INSTALL_PREFIX="$2"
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

if [ -z "${VERSION}" ]; then
  VERSION="$(read_desktop_version)"
fi
VERSION="${VERSION#v}"
validate_token "version" "${VERSION}"

if [ -z "${TARGET}" ]; then
  TARGET="$(detect_target)"
else
  TARGET="$(normalize_platform_slug "${TARGET}")"
fi
validate_token "target" "${TARGET}"

if [ "${SKIP_BUILD}" -eq 0 ]; then
  [ "$(uname -s)" = "Linux" ] || die "building Linux emo-desktop requires a Linux host (or pass --skip-build --desktop-bin <path>)"
  printf '==> Building apps/emo-desktop (release, CARGO_BUILD_JOBS=%s)\n' "${CARGO_JOBS}"
  (
    cd "${APP_CRATE_DIR}"
    CARGO_BUILD_JOBS="${CARGO_JOBS}" cargo build --release --locked
  )
fi

if [ -z "${DESKTOP_BIN}" ]; then
  DESKTOP_BIN="${APP_CRATE_DIR}/target/release/emo-desktop"
fi
[ -f "${DESKTOP_BIN}" ] && [ -x "${DESKTOP_BIN}" ] || die "emo-desktop binary not found or not executable: ${DESKTOP_BIN}"

PKG_PREFIX="emo-app-${VERSION}-${TARGET}"
TARBALL_NAME="${PKG_PREFIX}.tar.gz"

mkdir -p "${OUT_DIR}"
OUT_DIR="$(CDPATH='' cd -- "${OUT_DIR}" && pwd)"

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/emo-desktop-linux-pkg.XXXXXX")"
cleanup() {
  rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

STAGE_DIR="${WORK_DIR}/${PKG_PREFIX}"
mkdir -p \
  "${STAGE_DIR}/bin" \
  "${STAGE_DIR}/share/applications" \
  "${STAGE_DIR}/share/icons/hicolor/scalable/apps"

cp "${DESKTOP_BIN}" "${STAGE_DIR}/bin/emo-desktop"
chmod 0755 "${STAGE_DIR}/bin/emo-desktop"

BUNDLED_EMO_PATH=""
if [ "${BUNDLE_EMO}" -eq 1 ]; then
  if BUNDLED_EMO_PATH="$(resolve_emo_bin)"; then
    cp "${BUNDLED_EMO_PATH}" "${STAGE_DIR}/bin/emo"
    chmod 0755 "${STAGE_DIR}/bin/emo"
  else
    printf 'note: no prebuilt `emo` binary found (checked target/release/emo and ~/.emo/bin/emo); bundling emo-desktop only\n'
  fi
fi

# Official Plan-1 Flat 2D Swiss Interlock SVG & PNG icon set
SVG_SRC="${REPO_ROOT}/assets/emo-logo.svg"
[ -f "${SVG_SRC}" ] || die "missing canonical Plan-1 logo SVG: ${SVG_SRC}"
cp "${SVG_SRC}" "${STAGE_DIR}/share/icons/hicolor/scalable/apps/io.emo.desktop.svg"
chmod 0644 "${STAGE_DIR}/share/icons/hicolor/scalable/apps/io.emo.desktop.svg"
render_plan1_png_icons "${STAGE_DIR}/share/icons/hicolor"

# Freedesktop .desktop entry
cat > "${STAGE_DIR}/share/applications/io.emo.desktop.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Version=1.5
Name=emo
GenericName=Local-First AI Messaging Plane
Comment=Unified local-first AI messaging client with zero disk message storage
Exec=emo-desktop
TryExec=emo-desktop
Icon=io.emo.desktop
Terminal=false
Categories=Network;InstantMessaging;Chat;
Keywords=emo;chat;messaging;ai;feishu;wecom;wechat;telegram;slack;
StartupNotify=true
StartupWMClass=emo-desktop
EOF
chmod 0644 "${STAGE_DIR}/share/applications/io.emo.desktop.desktop"

# Portable user installer script bundled inside the tarball
cat > "${STAGE_DIR}/install.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

PREFIX="${1:-${HOME}/.local}"
SRC_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"

mkdir -p \
  "${PREFIX}/bin" \
  "${PREFIX}/share/applications" \
  "${PREFIX}/share/icons/hicolor/scalable/apps" \
  "${PREFIX}/share/icons/hicolor/64x64/apps" \
  "${PREFIX}/share/icons/hicolor/128x128/apps" \
  "${PREFIX}/share/icons/hicolor/256x256/apps" \
  "${PREFIX}/share/icons/hicolor/512x512/apps"

install -m 0755 "${SRC_DIR}/bin/emo-desktop" "${PREFIX}/bin/emo-desktop"
if [ -f "${SRC_DIR}/bin/emo" ]; then
  install -m 0755 "${SRC_DIR}/bin/emo" "${PREFIX}/bin/emo"
fi

cp "${SRC_DIR}/share/icons/hicolor/scalable/apps/io.emo.desktop.svg" \
   "${PREFIX}/share/icons/hicolor/scalable/apps/io.emo.desktop.svg"
for sz in 64 128 256 512; do
  cp "${SRC_DIR}/share/icons/hicolor/${sz}x${sz}/apps/io.emo.desktop.png" \
     "${PREFIX}/share/icons/hicolor/${sz}x${sz}/apps/io.emo.desktop.png"
done

sed "s|^Exec=emo-desktop$|Exec=${PREFIX}/bin/emo-desktop|; s|^TryExec=emo-desktop$|TryExec=${PREFIX}/bin/emo-desktop|" \
  "${SRC_DIR}/share/applications/io.emo.desktop.desktop" \
  > "${PREFIX}/share/applications/io.emo.desktop.desktop"
chmod 0644 "${PREFIX}/share/applications/io.emo.desktop.desktop"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "${PREFIX}/share/applications" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "${PREFIX}/share/icons/hicolor" >/dev/null 2>&1 || true
fi

printf 'Installed emo-desktop into %s\n' "${PREFIX}"
printf 'Run: %s/bin/emo-desktop\n' "${PREFIX}"
EOF
chmod 0755 "${STAGE_DIR}/install.sh"

cat > "${STAGE_DIR}/README.txt" <<EOF
emo Desktop v${VERSION} (${TARGET})
===================================

Contents:
  bin/emo-desktop                              Standalone pure-Rust tao + wry WebKitGTK desktop window
  bin/emo                                      Bundled emo CLI + daemon + MCP + loopback UI server
  share/applications/io.emo.desktop.desktop    Freedesktop desktop launcher entry
  share/icons/hicolor/*/apps/io.emo.desktop.*  Official Plan-1 Flat 2D Swiss Interlock icons (SVG + PNG)
  install.sh                                   Installs binaries, icons, and launcher into ~/.local

Runtime requirements (Linux):
  - WebKitGTK 4.1 (libwebkit2gtk-4.1-0) and GTK 3 (libgtk-3-0)
  - Optional system tray indicator: libayatana-appindicator3-1

Quick start:
  ./install.sh
  ~/.local/bin/emo-desktop

Privacy guarantee:
  emo NEVER persists message bodies or avatars to disk.
EOF
chmod 0644 "${STAGE_DIR}/README.txt"

TARBALL_PATH="${OUT_DIR}/${TARBALL_NAME}"
COPYFILE_DISABLE=1 tar -czf "${TARBALL_PATH}" -C "${WORK_DIR}" "${PKG_PREFIX}"

TARBALL_SHA="$(compute_sha256 "${TARBALL_PATH}")"
printf '%s  %s\n' "${TARBALL_SHA}" "${TARBALL_NAME}" > "${TARBALL_PATH}.sha256"

# Smoke-verify extracted bundle structure
VERIFY_DIR="${WORK_DIR}/verify"
mkdir -p "${VERIFY_DIR}"
tar -xzf "${TARBALL_PATH}" -C "${VERIFY_DIR}"
EXTRACTED="${VERIFY_DIR}/${PKG_PREFIX}"
[ -x "${EXTRACTED}/bin/emo-desktop" ] || die "extracted bundle missing executable bin/emo-desktop"
[ -f "${EXTRACTED}/share/applications/io.emo.desktop.desktop" ] || die "extracted bundle missing .desktop entry"
[ -f "${EXTRACTED}/share/icons/hicolor/scalable/apps/io.emo.desktop.svg" ] || die "extracted bundle missing SVG icon"
[ -f "${EXTRACTED}/share/icons/hicolor/256x256/apps/io.emo.desktop.png" ] || die "extracted bundle missing 256x256 PNG icon"
[ -f "${EXTRACTED}/share/icons/hicolor/512x512/apps/io.emo.desktop.png" ] || die "extracted bundle missing 512x512 PNG icon"
/bin/bash -n "${EXTRACTED}/install.sh"

if [ "$(uname -s)" = "Linux" ]; then
  got_ver="$("${EXTRACTED}/bin/emo-desktop" --version)"
  [ "${got_ver}" = "emo-desktop ${VERSION}" ] \
    || die "unexpected emo-desktop --version output: got '${got_ver}', expected 'emo-desktop ${VERSION}'"
fi

if [ "${DO_INSTALL}" -eq 1 ]; then
  /bin/bash "${EXTRACTED}/install.sh" "${INSTALL_PREFIX}"
fi

DESKTOP_BYTES="$(file_bytes "${STAGE_DIR}/bin/emo-desktop")"
TARBALL_BYTES="$(file_bytes "${TARBALL_PATH}")"
printf '==> Packaged %s (version %s)\n' "${TARBALL_PATH}" "${VERSION}"
printf '    emo-desktop: %s bytes (%s)\n' "${DESKTOP_BYTES}" "$(format_mib "${DESKTOP_BYTES}")"
if [ -f "${STAGE_DIR}/bin/emo" ]; then
  EMO_BYTES="$(file_bytes "${STAGE_DIR}/bin/emo")"
  printf '    bundled emo: %s bytes (%s) [from %s]\n' "${EMO_BYTES}" "$(format_mib "${EMO_BYTES}")" "${BUNDLED_EMO_PATH}"
fi
printf '    archive:     %s bytes (%s)\n' "${TARBALL_BYTES}" "$(format_mib "${TARBALL_BYTES}")"
printf '    sha256:      %s\n' "${TARBALL_SHA}"
