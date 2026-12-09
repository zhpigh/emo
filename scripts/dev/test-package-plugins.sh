#!/usr/bin/env bash
# Offline contract test for the plugin packaging script's output ownership
# rules.
#
# The script decides whether --rebuild may replace an existing output
# directory. That decision is what the documented upgrade recovery path
# depends on, so it is pinned here rather than only described in prose.
#
# The test never builds a real plugin. It puts a stub `cargo` and a stub
# SHA-256 tool on PATH, so the script runs offline and never touches the
# workspace's own target directory.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
script="$root/scripts/package-plugins.sh"
tmp=$(mktemp -d)
# macOS /var and /tmp are symlinks. Test the real path, not a symlink alias.
tmp=$(cd "$tmp" && pwd -P)
trap 'rm -rf "$tmp"' EXIT

fail() {
    printf 'plugin packaging ownership test: FAIL — %s\n' "$1" >&2
    exit 1
}

# A stub cargo that writes the three plugin executables into the target
# directory the script asks for, and a stub sha256 tool. Neither ever runs
# real code.
stub="$tmp/stub"
mkdir -p "$stub"
cat >"$stub/cargo" <<'STUB'
#!/bin/sh
set -eu
# The script calls cargo build --release --locked -p emo-plugin-<id> ...
# The package name follows each -p flag.
packages=""
previous=""
for argument in "$@"; do
    if [ "$previous" = "-p" ]; then
        packages="$packages $argument"
    fi
    previous=$argument
done
target=${CARGO_TARGET_DIR:-target}
mkdir -p "$target/release"
for package in $packages; do
    printf '#!/bin/sh\nexit 0\n' >"$target/release/$package"
    chmod +x "$target/release/$package"
done
STUB
cat >"$stub/shasum" <<'STUB'
#!/bin/sh
set -eu
# shasum -a 256 FILE
printf '%064d\n' 0
STUB
chmod +x "$stub/cargo" "$stub/shasum"

export PATH="$stub:$PATH"

# Run the packaging script against a private target directory. The stub cargo
# fills it, so the script never builds a real plugin.
run_packaging() {
    local output=$1
    shift
    CARGO_TARGET_DIR="$tmp/target" "$script" "$@" "$output" >/dev/null
}

# A package directory with the layout this script produces: the manifest and
# the executable it names, and nothing else.
make_package() {
    local directory=$1
    local id=$2
    mkdir -p "$directory/bin"
    printf '#!/bin/sh\nexit 0\n' >"$directory/bin/emo-plugin-$id"
    chmod +x "$directory/bin/emo-plugin-$id"
    cat >"$directory/plugin.json" <<EOF
{
  "manifest_version": 1,
  "id": "$id",
  "entrypoint": "bin/emo-plugin-$id"
}
EOF
}

# 1. A directory this script produced can be rebuilt.
owned="$tmp/owned"
mkdir -p "$owned"
make_package "$owned/feishu" feishu
run_packaging "$owned" --rebuild || fail 'a directory holding this script'"'"'s own packages must be rebuildable'
[ -d "$owned/feishu" ] || fail 'the rebuild must leave the packages in place'

# 2. A directory an older release of this script produced has the same layout
#    and no ownership marker. It must still be rebuildable, because this is
#    the machine the documented recovery path is written for.
legacy="$tmp/legacy"
mkdir -p "$legacy"
make_package "$legacy/feishu" feishu
make_package "$legacy/wecom" wecom
[ ! -e "$legacy/.emo-plugin-packages" ] ||
    fail 'the legacy fixture must have no ownership marker'
run_packaging "$legacy" --rebuild ||
    fail 'a marker-free directory holding this script'"'"'s own packages must be rebuildable'

# 3. A directory the operator filled with their own content is refused, and
#    it is left untouched.
foreign="$tmp/foreign"
mkdir -p "$foreign"
make_package "$foreign/feishu" feishu
printf 'operator notes\n' >"$foreign/README.txt"
if run_packaging "$foreign" --rebuild 2>/dev/null; then
    fail 'a directory holding foreign content must be refused'
fi
[ -f "$foreign/README.txt" ] ||
    fail 'a refused rebuild must not delete operator content'
[ -d "$foreign/feishu" ] ||
    fail 'a refused rebuild must not delete the packages it found'

# 4. A directory that holds a package whose manifest names another package
#    is refused.
mismatched="$tmp/mismatched"
mkdir -p "$mismatched"
make_package "$mismatched/feishu" feishu
sed 's/"id": "feishu"/"id": "wecom"/' "$mismatched/feishu/plugin.json" \
    >"$mismatched/feishu/plugin.json.new"
mv "$mismatched/feishu/plugin.json.new" "$mismatched/feishu/plugin.json"
if run_packaging "$mismatched" --rebuild 2>/dev/null; then
    fail 'a package whose manifest names another package must be refused'
fi

# 5. A plain run still refuses to overwrite an existing directory.
if run_packaging "$owned" 2>/dev/null; then
    fail 'a plain run must refuse an existing output directory'
fi
[ -d "$owned/feishu" ] ||
    fail 'a refused plain run must not delete the packages it found'

# 6. A plain run into a new directory succeeds and produces the packages.
fresh="$tmp/fresh"
run_packaging "$fresh" || fail 'a plain run into a new directory must succeed'
for id in feishu wecom codex; do
    [ -f "$fresh/$id/plugin.json" ] || fail "the fresh output must hold the $id package"
done
[ -f "$fresh/.emo-plugin-packages" ] ||
    fail 'the fresh output must carry the ownership marker'

printf 'plugin packaging ownership test: PASS\n'
