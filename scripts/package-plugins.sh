#!/bin/sh
set -eu

# Package independently built plugin executables with verified SHA-256
# manifests. This script is maintainer tooling, not a plugin install hook.
# Usage: scripts/package-plugins.sh [new-empty-output-directory]

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
output=${1:-"$root/target/plugin-packages"}

case "$output" in
    /*) ;;
    *) output="$root/$output" ;;
esac

if [ -e "$output" ]; then
    echo "refusing to overwrite existing output: $output" >&2
    echo "pass a new empty output directory" >&2
    exit 1
fi

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
cd "$root"
cargo build --release --locked \
    -p emo-plugin-feishu \
    -p emo-plugin-wecom \
    -p emo-plugin-codex

sha256() {
    if command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    elif command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d ' ' -f 1
    else
        echo "no SHA-256 tool found" >&2
        exit 1
    fi
}

package() {
    id=$1
    binary=$2
    template="$root/packaging/plugins/$id/plugin.json.in"
    executable="$root/target/release/$binary"
    destination="$output/$id"

    test -f "$executable"
    digest=$(sha256 "$executable")
    mkdir -p "$destination/bin"
    cp "$executable" "$destination/bin/$binary"
    chmod 700 "$destination/bin/$binary"
    sed "s/@SHA256@/$digest/g" "$template" > "$destination/plugin.json"
    chmod 600 "$destination/plugin.json"
}

package feishu emo-plugin-feishu
package wecom emo-plugin-wecom
package codex emo-plugin-codex

printf 'plugin packages written to %s\n' "$output"
