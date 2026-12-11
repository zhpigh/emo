#!/usr/bin/env bash
set -euo pipefail

# Package emo v2 single binary + 8 standalone plugins (7 channel plugins +
# AI harness plugin) — and on macOS the standalone emo.app bundle — into
# release tarballs, generate and verify SHA256SUMS, and smoke-run the
# extracted artifacts.
#
# Portable across macOS /bin/bash 3.2 and Linux bash 5.x (zero bash arrays).

PLUGINS="wechat whatsapp telegram feishu dingtalk slack email harness"
PLUGIN_TOTAL=8

SCRIPT_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
REPO_ROOT="$(CDPATH='' cd -- "${SCRIPT_DIR}/.." && pwd)"

VERSION=""
TARGET=""
OUT_DIR="${REPO_ROOT}/target/release-dist"
EMO_BIN=""
PLUGINS_TARGET_DIR="${REPO_ROOT}/target/plugins"
PLUGINS_DIR=""
APP_BUNDLE=""
SKIP_APP=0
DO_BUILD=0
SKIP_BUILD=0

usage() {
  cat <<'EOF'
Usage: scripts/package-release.sh [VERSION] [OPTIONS]

Package emo v2 release artifacts:
  - emo-<ver>-<platform>.tar.gz
  - emo-plugins-<ver>-<platform>.tar.gz   (all 8 standalone plugins, including harness)
  - emo-app-<ver>-<platform>.tar.gz       (macOS standalone emo.app bundle)
  - INSTALL.md
  - SHA256SUMS

Clean platform slugs:
  macos-arm64, macos-x64, linux-x64, linux-arm64, windows-x64, windows-arm64
  (Raw Rust target triples passed to --target are automatically mapped.)

Options:
  --version <ver>             Release version (default: workspace version in Cargo.toml; leading 'v' stripped)
  --target <platform|triple>  Platform slug or Rust triple (default: host platform slug)
  --out-dir <dir>             Output directory (default: target/release-dist)
  --emo-bin <path>            Path to built emo binary (default: target/release/emo)
  --plugins-target-dir <dir>  Shared CARGO_TARGET_DIR for plugins (default: target/plugins)
  --plugins-dir <dir>         Pre-staged plugin packages directory (<dir>/<id>/plugin.json + bin/emo-plugin-<id>)
  --app-bundle <path>         Prebuilt macOS emo.app bundle path (default: target/dist/emo.app on macOS)
  --skip-app                  Skip packaging macOS emo.app tarball
  --build                     Build release emo, all 8 plugins, and (on macOS) emo.app before packaging
  --skip-build, --no-build    Do not run cargo; require prebuilt binaries
  -h, --help                  Show this help
EOF
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

read_workspace_version() {
  awk '
    /^\[workspace\.package\]/ { in_ws = 1; next }
    /^\[/ { in_ws = 0 }
    in_ws && /^[[:space:]]*version[[:space:]]*=/ {
      sub(/^[^"]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' "${REPO_ROOT}/Cargo.toml"
}

normalize_platform_slug() {
  case "$1" in
    aarch64-apple-darwin|arm64-apple-darwin|macos-arm64)
      printf 'macos-arm64\n' ;;
    x86_64-apple-darwin|macos-x64)
      printf 'macos-x64\n' ;;
    x86_64-unknown-linux-gnu|x86_64-unknown-linux-musl|linux-x64)
      printf 'linux-x64\n' ;;
    aarch64-unknown-linux-gnu|aarch64-unknown-linux-musl|linux-arm64)
      printf 'linux-arm64\n' ;;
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
    local host
    host="$(rustc -vV | awk '/^host: / { h = $2 } END { if (h != "") print h }')"
    if [ -n "${host}" ]; then
      normalize_platform_slug "${host}"
      return 0
    fi
  fi
  local arch os
  arch="$(uname -m)"
  os="$(uname -s)"
  case "${os}:${arch}" in
    Darwin:arm64|Darwin:aarch64) printf 'macos-arm64\n' ;;
    Darwin:x86_64)               printf 'macos-x64\n' ;;
    Linux:x86_64)                printf 'linux-x64\n' ;;
    Linux:aarch64|Linux:arm64)   printf 'linux-arm64\n' ;;
    *) die "unable to detect platform slug for ${os}/${arch}; pass --target" ;;
  esac
}

validate_token() {
  local label="$1"
  local value="$2"
  if [ -z "${value}" ]; then
    die "${label} must not be empty"
  fi
  case "${value}" in
    */*|*..*|*[[:space:]]*)
      die "${label} contains invalid characters: ${value}"
      ;;
  esac
}

compute_sha256() {
  local file="$1"
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${file}" | awk '{ print $1 }'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${file}" | awk '{ print $1 }'
  else
    die "neither shasum nor sha256sum is available on PATH"
  fi
}

verify_sha256sums() {
  local dir="$1"
  if command -v shasum >/dev/null 2>&1; then
    (cd "${dir}" && shasum -a 256 -c SHA256SUMS)
  elif command -v sha256sum >/dev/null 2>&1; then
    (cd "${dir}" && sha256sum -c SHA256SUMS)
  else
    die "neither shasum nor sha256sum is available on PATH"
  fi
}

file_bytes() {
  wc -c < "$1" | tr -d '[:space:]'
}

format_mib() {
  awk -v b="$1" 'BEGIN { printf "%.2f MiB", b / 1048576 }'
}

write_install_md() {
  local dest="$1"
  cat > "${dest}" <<EOF
# Installing emo v${VERSION}

## Release Assets

| Platform | CLI + Daemon + MCP | Native Desktop App | 8 Standalone Plugins |
| :--- | :--- | :--- | :--- |
| **macOS (Apple Silicon)** | \`emo-${VERSION}-macos-arm64.tar.gz\` | \`emo-app-${VERSION}-macos-arm64.tar.gz\` | \`emo-plugins-${VERSION}-macos-arm64.tar.gz\` |
| **Windows (x64)** | \`emo-${VERSION}-windows-x64.zip\` | \`emo-app-${VERSION}-windows-x64.zip\` | \`emo-plugins-${VERSION}-windows-x64.zip\` |
| **Linux (x64)** | \`emo-${VERSION}-linux-x64.tar.gz\` | \`emo-app-${VERSION}-linux-x64.tar.gz\` | \`emo-plugins-${VERSION}-linux-x64.tar.gz\` |

## 1. Verify download checksums

\`\`\`sh
# macOS
shasum -a 256 -c SHA256SUMS --ignore-missing

# Linux
sha256sum -c SHA256SUMS --ignore-missing
\`\`\`

\`\`\`powershell
# Windows (PowerShell)
Get-FileHash emo-${VERSION}-windows-x64.zip -Algorithm SHA256
\`\`\`

## 2. Install the \`emo\` single binary (CLI + daemon + MCP + UI)

### macOS (\`macos-arm64\`) & Linux (\`linux-x64\`)

\`\`\`sh
PLATFORM=macos-arm64   # or linux-x64
tar -xzf "emo-${VERSION}-\${PLATFORM}.tar.gz"
mkdir -p ~/.emo/bin
install -m 0755 "emo-${VERSION}-\${PLATFORM}/emo" ~/.emo/bin/emo

# Register MCP & SKILL.md for installed AI harnesses (preview first)
~/.emo/bin/emo setup --dry-run
~/.emo/bin/emo setup

# Start the single resident local daemon and verify health
~/.emo/bin/emo daemon start
~/.emo/bin/emo doctor
\`\`\`

### Windows (\`windows-x64\`, PowerShell)

\`\`\`powershell
Expand-Archive emo-${VERSION}-windows-x64.zip -DestinationPath .
New-Item -ItemType Directory -Force "\$env:USERPROFILE\\.emo\\bin" | Out-Null
Copy-Item "emo-${VERSION}-windows-x64\\emo.exe" "\$env:USERPROFILE\\.emo\\bin\\emo.exe" -Force

& "\$env:USERPROFILE\\.emo\\bin\\emo.exe" setup --dry-run
& "\$env:USERPROFILE\\.emo\\bin\\emo.exe" setup
& "\$env:USERPROFILE\\.emo\\bin\\emo.exe" daemon start
& "\$env:USERPROFILE\\.emo\\bin\\emo.exe" doctor
\`\`\`

## 3. Install standalone channel & AI Harness plugins (optional, disabled by default)

### macOS & Linux

\`\`\`sh
PLATFORM=macos-arm64   # or linux-x64
tar -xzf "emo-plugins-${VERSION}-\${PLATFORM}.tar.gz"

# Install any combination of: wechat whatsapp telegram feishu dingtalk slack email harness
for id in wechat whatsapp telegram feishu dingtalk slack email harness; do
  ~/.emo/bin/emo plugin install "emo-plugins-${VERSION}-\${PLATFORM}/\${id}"
done

# Enable the channels you want to use
~/.emo/bin/emo plugin enable feishu
~/.emo/bin/emo plugin list
\`\`\`

### Windows (PowerShell)

\`\`\`powershell
Expand-Archive emo-plugins-${VERSION}-windows-x64.zip -DestinationPath .
foreach (\$id in @("wechat","whatsapp","telegram","feishu","dingtalk","slack","email","harness")) {
  & "\$env:USERPROFILE\\.emo\\bin\\emo.exe" plugin install "emo-plugins-${VERSION}-windows-x64\\\$id"
}
& "\$env:USERPROFILE\\.emo\\bin\\emo.exe" plugin enable feishu
& "\$env:USERPROFILE\\.emo\\bin\\emo.exe" plugin list
\`\`\`

## 4. Install Native Desktop App (\`emo-app\`)

### macOS (\`macos-arm64\`)

\`\`\`sh
tar -xzf emo-app-${VERSION}-macos-arm64.tar.gz
cp -R emo-app-${VERSION}-macos-arm64/emo.app ~/Applications/emo.app
open ~/Applications/emo.app
\`\`\`

- Bundle identifier: \`io.emo.desktop\` (ad-hoc signed with stable identifier).
- For zero-focus desktop channels (WeChat, DingTalk, Slack) and source-app locate/highlight, grant **Accessibility** and **Screen Recording** to \`emo\` in macOS System Settings (accessible directly from \`emo.app\` Settings -> Permissions with 1-click relaunch).

### Windows (\`windows-x64\`)

\`\`\`powershell
Expand-Archive emo-app-${VERSION}-windows-x64.zip -DestinationPath "\$env:LOCALAPPDATA\\Programs\\emo"
Start-Process "\$env:LOCALAPPDATA\\Programs\\emo\\emo-app-${VERSION}-windows-x64\\emo-desktop.exe"
\`\`\`

### Linux (\`linux-x64\`)

\`\`\`sh
tar -xzf emo-app-${VERSION}-linux-x64.tar.gz
cd emo-app-${VERSION}-linux-x64
./install.sh
~/.local/bin/emo-desktop
\`\`\`

## Privacy & Security Guarantees

- **Zero disk message bodies & avatars**: all message content and avatar images stay strictly in bounded RAM inside \`emo-daemon\` and are cleared on exit.
- **Local-only**: private Unix socket (\`0600\`) on macOS/Linux, local-only named pipe on Windows, and \`127.0.0.1\` random-token loopback only; no public port, no relay, no telemetry.
- **Explicit human approval**: outbound sends require single-use human approval unless explicitly authorized per target with anti-loop circuit breaking.
EOF
  chmod 0644 "${dest}"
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
    --emo-bin)
      [ "$#" -ge 2 ] || die "--emo-bin requires a value"
      EMO_BIN="$2"
      shift 2
      ;;
    --plugins-target-dir)
      [ "$#" -ge 2 ] || die "--plugins-target-dir requires a value"
      PLUGINS_TARGET_DIR="$2"
      shift 2
      ;;
    --plugins-dir)
      [ "$#" -ge 2 ] || die "--plugins-dir requires a value"
      PLUGINS_DIR="$2"
      shift 2
      ;;
    --app-bundle)
      [ "$#" -ge 2 ] || die "--app-bundle requires a value"
      APP_BUNDLE="$2"
      shift 2
      ;;
    --skip-app)
      SKIP_APP=1
      shift
      ;;
    --build)
      DO_BUILD=1
      shift
      ;;
    --skip-build|--no-build)
      SKIP_BUILD=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      printf 'error: unknown option: %s\n' "$1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [ -z "${VERSION}" ]; then
        VERSION="$1"
        shift
      else
        printf 'error: unexpected argument: %s\n' "$1" >&2
        usage >&2
        exit 2
      fi
      ;;
  esac
done

if [ "${DO_BUILD}" -eq 1 ] && [ "${SKIP_BUILD}" -eq 1 ]; then
  die "--build and --skip-build are mutually exclusive"
fi

if [ -z "${VERSION}" ]; then
  VERSION="$(read_workspace_version)"
fi
VERSION="${VERSION#v}"
validate_token "version" "${VERSION}"

if [ -z "${TARGET}" ]; then
  TARGET="$(detect_target)"
else
  TARGET="$(normalize_platform_slug "${TARGET}")"
fi
validate_token "target" "${TARGET}"

if [ -z "${EMO_BIN}" ]; then
  if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    EMO_BIN="${CARGO_TARGET_DIR}/release/emo"
  else
    EMO_BIN="${REPO_ROOT}/target/release/emo"
  fi
fi

if [ "${DO_BUILD}" -eq 1 ]; then
  export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
  echo "==> Building release emo single binary (CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS})"
  cargo build --release --locked --manifest-path "${REPO_ROOT}/Cargo.toml" --bin emo

  echo "==> Building ${PLUGIN_TOTAL} standalone plugins (CARGO_TARGET_DIR=${PLUGINS_TARGET_DIR})"
  for id in ${PLUGINS}; do
    echo "    building emo-plugin-${id}"
    CARGO_TARGET_DIR="${PLUGINS_TARGET_DIR}" \
      cargo build --release --locked --manifest-path "${REPO_ROOT}/plugins/emo-plugin-${id}/Cargo.toml"
  done
fi

if [ ! -f "${EMO_BIN}" ] || [ ! -x "${EMO_BIN}" ]; then
  die "emo binary not found or not executable: ${EMO_BIN} (run with --build or build release first)"
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/emo-package-release.XXXXXX")"
cleanup() {
  rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

PACKAGE_APP=0
APP_PREFIX="emo-app-${VERSION}-${TARGET}"
APP_TARBALL="${APP_PREFIX}.tar.gz"
APP_SRC=""

if [ "$(uname -s)" = "Darwin" ] && [ "${SKIP_APP}" -eq 0 ]; then
  PACKAGE_APP=1
  if [ -n "${APP_BUNDLE}" ]; then
    APP_SRC="${APP_BUNDLE}"
  elif [ "${DO_BUILD}" -eq 1 ]; then
    echo "==> Building and assembling macOS emo.app bundle"
    /bin/bash "${SCRIPT_DIR}/package-desktop-app.sh" \
      --emo-bin "${EMO_BIN}" \
      --out-dir "${WORK_DIR}/desktop-dist"
    APP_SRC="${WORK_DIR}/desktop-dist/emo.app"
  elif [ -d "${REPO_ROOT}/target/dist/emo.app" ] && [ -x "${REPO_ROOT}/target/dist/emo.app/Contents/MacOS/emo-desktop" ]; then
    APP_SRC="${REPO_ROOT}/target/dist/emo.app"
  elif [ -x "${REPO_ROOT}/apps/emo-desktop/target/release/emo-desktop" ]; then
    echo "==> Assembling macOS emo.app from prebuilt emo-desktop"
    /bin/bash "${SCRIPT_DIR}/package-desktop-app.sh" \
      --skip-build \
      --emo-bin "${EMO_BIN}" \
      --out-dir "${WORK_DIR}/desktop-dist"
    APP_SRC="${WORK_DIR}/desktop-dist/emo.app"
  else
    die "macOS emo.app not found (checked target/dist/emo.app and apps/emo-desktop/target/release/emo-desktop); run with --build, pass --app-bundle <path>, or pass --skip-app"
  fi
  [ -d "${APP_SRC}" ] || die "macOS app bundle directory does not exist: ${APP_SRC}"
  [ -x "${APP_SRC}/Contents/MacOS/emo-desktop" ] || die "macOS app bundle missing executable Contents/MacOS/emo-desktop: ${APP_SRC}"
fi

CORE_PREFIX="emo-${VERSION}-${TARGET}"
PLUGINS_PREFIX="emo-plugins-${VERSION}-${TARGET}"
CORE_TARBALL="${CORE_PREFIX}.tar.gz"
PLUGINS_TARBALL="${PLUGINS_PREFIX}.tar.gz"

echo "==> Staging ${CORE_PREFIX}"
CORE_STAGE="${WORK_DIR}/stage-core/${CORE_PREFIX}"
mkdir -p "${CORE_STAGE}"
cp "${EMO_BIN}" "${CORE_STAGE}/emo"
chmod 0755 "${CORE_STAGE}/emo"
write_install_md "${CORE_STAGE}/INSTALL.md"

echo "==> Staging ${PLUGINS_PREFIX}"
PLUGINS_STAGE="${WORK_DIR}/stage-plugins/${PLUGINS_PREFIX}"
mkdir -p "${PLUGINS_STAGE}"
write_install_md "${PLUGINS_STAGE}/INSTALL.md"
for id in ${PLUGINS}; do
  if [ -n "${PLUGINS_DIR}" ]; then
    src_manifest="${PLUGINS_DIR}/${id}/plugin.json"
    src_bin="${PLUGINS_DIR}/${id}/bin/emo-plugin-${id}"
  else
    src_manifest="${REPO_ROOT}/plugins/emo-plugin-${id}/plugin.json"
    src_bin="${PLUGINS_TARGET_DIR}/release/emo-plugin-${id}"
  fi

  [ -f "${src_manifest}" ] || die "missing plugin manifest for ${id}: ${src_manifest}"
  if [ ! -f "${src_bin}" ] || [ ! -x "${src_bin}" ]; then
    die "missing or non-executable plugin binary for ${id}: ${src_bin} (run with --build or build plugins first)"
  fi

  pkg_dir="${PLUGINS_STAGE}/${id}"
  mkdir -p "${pkg_dir}/bin"
  cp "${src_manifest}" "${pkg_dir}/plugin.json"
  chmod 0644 "${pkg_dir}/plugin.json"
  cp "${src_bin}" "${pkg_dir}/bin/emo-plugin-${id}"
  chmod 0755 "${pkg_dir}/bin/emo-plugin-${id}"
done

if [ "${PACKAGE_APP}" -eq 1 ]; then
  echo "==> Staging ${APP_PREFIX}"
  APP_STAGE="${WORK_DIR}/stage-app/${APP_PREFIX}"
  mkdir -p "${APP_STAGE}"
  cp -R "${APP_SRC}" "${APP_STAGE}/emo.app"
  write_install_md "${APP_STAGE}/INSTALL.md"
fi

mkdir -p "${OUT_DIR}"
OUT_DIR="$(CDPATH='' cd -- "${OUT_DIR}" && pwd)"
write_install_md "${OUT_DIR}/INSTALL.md"

echo "==> Creating release tarballs in ${OUT_DIR}"
COPYFILE_DISABLE=1 tar -czf "${OUT_DIR}/${CORE_TARBALL}" -C "${WORK_DIR}/stage-core" "${CORE_PREFIX}"
COPYFILE_DISABLE=1 tar -czf "${OUT_DIR}/${PLUGINS_TARBALL}" -C "${WORK_DIR}/stage-plugins" "${PLUGINS_PREFIX}"
if [ "${PACKAGE_APP}" -eq 1 ]; then
  COPYFILE_DISABLE=1 tar -czf "${OUT_DIR}/${APP_TARBALL}" -C "${WORK_DIR}/stage-app" "${APP_PREFIX}"
fi

echo "==> Writing and verifying SHA256SUMS"
CORE_SHA="$(compute_sha256 "${OUT_DIR}/${CORE_TARBALL}")"
PLUGINS_SHA="$(compute_sha256 "${OUT_DIR}/${PLUGINS_TARBALL}")"
{
  printf '%s  %s\n' "${CORE_SHA}" "${CORE_TARBALL}"
  printf '%s  %s\n' "${PLUGINS_SHA}" "${PLUGINS_TARBALL}"
  if [ "${PACKAGE_APP}" -eq 1 ]; then
    APP_SHA="$(compute_sha256 "${OUT_DIR}/${APP_TARBALL}")"
    printf '%s  %s\n' "${APP_SHA}" "${APP_TARBALL}"
  fi
} | LC_ALL=C sort -k2,2 > "${OUT_DIR}/SHA256SUMS"

verify_sha256sums "${OUT_DIR}"

echo "==> Smoke-testing extracted release artifacts"
VERIFY_DIR="${WORK_DIR}/verify"
mkdir -p "${VERIFY_DIR}/core" "${VERIFY_DIR}/plugins" "${VERIFY_DIR}/emo-home"
chmod 0700 "${VERIFY_DIR}/emo-home"

tar -xzf "${OUT_DIR}/${CORE_TARBALL}" -C "${VERIFY_DIR}/core"
EXTRACTED_EMO="${VERIFY_DIR}/core/${CORE_PREFIX}/emo"
[ -x "${EXTRACTED_EMO}" ] || die "extracted emo binary is missing or not executable: ${EXTRACTED_EMO}"

ver_out="$(EMO_HOME="${VERIFY_DIR}/emo-home" "${EXTRACTED_EMO}" --version)"
[ "${ver_out}" = "emo ${VERSION}" ] || die "unexpected emo --version output: got '${ver_out}', expected 'emo ${VERSION}'"
[ -s "${VERIFY_DIR}/core/${CORE_PREFIX}/INSTALL.md" ] || die "extracted core tarball missing INSTALL.md"
echo "    emo --version: ${ver_out}"

skill_out="$(EMO_HOME="${VERIFY_DIR}/emo-home" "${EXTRACTED_EMO}" skill)"
case "${skill_out}" in
  *"name: emo"*) ;;
  *) die "emo skill output did not contain expected SKILL.md header" ;;
esac
skill_bytes="$(printf '%s' "${skill_out}" | wc -c | tr -d '[:space:]')"
echo "    emo skill: ok (${skill_bytes} bytes)"

schema_file="${VERIFY_DIR}/schema.json"
EMO_HOME="${VERIFY_DIR}/emo-home" "${EXTRACTED_EMO}" schema > "${schema_file}"
schema_bytes="$(file_bytes "${schema_file}")"
[ "${schema_bytes}" -gt 0 ] || die "emo schema produced empty output"
if command -v python3 >/dev/null 2>&1; then
  python3 -c '
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as f:
    doc = json.load(f)
assert isinstance(doc, dict), "schema root must be JSON object"
for key in ("emo_version", "schema_version", "ipc_commands"):
    assert key in doc, f"missing schema key: {key}"
' "${schema_file}"
else
  grep -q '"ipc_commands"' "${schema_file}" || die "emo schema output missing ipc_commands"
fi
echo "    emo schema: ok (${schema_bytes} bytes, valid JSON)"

tar -xzf "${OUT_DIR}/${PLUGINS_TARBALL}" -C "${VERIFY_DIR}/plugins"
[ -s "${VERIFY_DIR}/plugins/${PLUGINS_PREFIX}/INSTALL.md" ] || die "extracted plugins tarball missing INSTALL.md"
plugin_count=0
for id in ${PLUGINS}; do
  pdir="${VERIFY_DIR}/plugins/${PLUGINS_PREFIX}/${id}"
  [ -f "${pdir}/plugin.json" ] || die "extracted plugin manifest missing: ${pdir}/plugin.json"
  [ -x "${pdir}/bin/emo-plugin-${id}" ] || die "extracted plugin binary missing or not executable: ${pdir}/bin/emo-plugin-${id}"
  if command -v python3 >/dev/null 2>&1; then
    python3 -c '
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as f:
    doc = json.load(f)
got_id = doc.get("id")
got_ver = doc.get("version")
assert got_id == sys.argv[2], "plugin id mismatch: %r != %r" % (got_id, sys.argv[2])
assert got_ver == sys.argv[3], "plugin %s version mismatch: %r != %r" % (sys.argv[2], got_ver, sys.argv[3])
' "${pdir}/plugin.json" "${id}" "${VERSION}"
  else
    grep -q "\"version\"[[:space:]]*:[[:space:]]*\"${VERSION}\"" "${pdir}/plugin.json" \
      || die "plugin ${id} manifest version mismatch (expected ${VERSION})"
  fi
  plugin_count=$((plugin_count + 1))
done
echo "    extracted plugins verified: ${plugin_count}/${PLUGIN_TOTAL} (all version=${VERSION})"

if [ "${PACKAGE_APP}" -eq 1 ]; then
  mkdir -p "${VERIFY_DIR}/app"
  tar -xzf "${OUT_DIR}/${APP_TARBALL}" -C "${VERIFY_DIR}/app"
  EXTRACTED_APP="${VERIFY_DIR}/app/${APP_PREFIX}/emo.app"
  [ -s "${VERIFY_DIR}/app/${APP_PREFIX}/INSTALL.md" ] || die "extracted emo.app tarball missing INSTALL.md"
  [ -f "${EXTRACTED_APP}/Contents/Info.plist" ] || die "extracted emo.app missing Info.plist"
  [ -x "${EXTRACTED_APP}/Contents/MacOS/emo-desktop" ] || die "extracted emo-desktop missing or not executable"
  [ -x "${EXTRACTED_APP}/Contents/MacOS/emo" ] || die "extracted bundled emo missing or not executable"
  [ -f "${EXTRACTED_APP}/Contents/Resources/AppIcon.icns" ] || die "extracted emo.app missing AppIcon.icns"
  if command -v plutil >/dev/null 2>&1; then
    plutil -lint "${EXTRACTED_APP}/Contents/Info.plist" >/dev/null || die "extracted emo.app Info.plist failed plutil -lint"
    plist_id="$(plutil -extract CFBundleIdentifier raw "${EXTRACTED_APP}/Contents/Info.plist")"
    plist_short_ver="$(plutil -extract CFBundleShortVersionString raw "${EXTRACTED_APP}/Contents/Info.plist")"
    plist_ver="$(plutil -extract CFBundleVersion raw "${EXTRACTED_APP}/Contents/Info.plist")"
    [ "${plist_id}" = "io.emo.desktop" ] || die "Info.plist CFBundleIdentifier mismatch: ${plist_id}"
    [ "${plist_short_ver}" = "${VERSION}" ] || die "Info.plist CFBundleShortVersionString mismatch: ${plist_short_ver} != ${VERSION}"
    [ "${plist_ver}" = "${VERSION}" ] || die "Info.plist CFBundleVersion mismatch: ${plist_ver} != ${VERSION}"
  fi
  if command -v codesign >/dev/null 2>&1; then
    codesign --verify --deep --strict "${EXTRACTED_APP}" || die "extracted emo.app failed codesign --verify"
    app_cs_info="$(codesign -dv "${EXTRACTED_APP}" 2>&1)" || die "codesign -dv failed for ${EXTRACTED_APP}"
    grep -q '^Identifier=io\.emo\.desktop$' <<< "${app_cs_info}" \
      || die "extracted emo.app missing codesign Identifier=io.emo.desktop"
  fi
  desktop_ver="$("${EXTRACTED_APP}/Contents/MacOS/emo-desktop" --version)"
  [ "${desktop_ver}" = "emo-desktop ${VERSION}" ] || die "unexpected emo-desktop --version output: got '${desktop_ver}', expected 'emo-desktop ${VERSION}'"
  bundled_emo_ver="$(EMO_HOME="${VERIFY_DIR}/emo-home" "${EXTRACTED_APP}/Contents/MacOS/emo" --version)"
  [ "${bundled_emo_ver}" = "emo ${VERSION}" ] || die "unexpected bundled emo --version output: got '${bundled_emo_ver}', expected 'emo ${VERSION}'"
  echo "    extracted macOS emo.app verified: ${APP_TARBALL} (${desktop_ver}, bundled ${bundled_emo_ver}, Identifier=io.emo.desktop, Info.plist OK)"
fi

core_bytes="$(file_bytes "${OUT_DIR}/${CORE_TARBALL}")"
plugins_bytes="$(file_bytes "${OUT_DIR}/${PLUGINS_TARBALL}")"
install_bytes="$(file_bytes "${OUT_DIR}/INSTALL.md")"
sums_bytes="$(file_bytes "${OUT_DIR}/SHA256SUMS")"

echo "==> Release packaging succeeded"
printf '  %-52s %12s bytes (%s)\n' "${CORE_TARBALL}" "${core_bytes}" "$(format_mib "${core_bytes}")"
printf '  %-52s %12s bytes (%s)\n' "${PLUGINS_TARBALL}" "${plugins_bytes}" "$(format_mib "${plugins_bytes}")"
if [ "${PACKAGE_APP}" -eq 1 ]; then
  app_bytes="$(file_bytes "${OUT_DIR}/${APP_TARBALL}")"
  printf '  %-52s %12s bytes (%s)\n' "${APP_TARBALL}" "${app_bytes}" "$(format_mib "${app_bytes}")"
fi
printf '  %-52s %12s bytes\n' "INSTALL.md" "${install_bytes}"
printf '  %-52s %12s bytes\n' "SHA256SUMS" "${sums_bytes}"
