#!/bin/sh
set -eu

# Package independently built plugin executables with verified SHA-256
# manifests. This script is maintainer tooling, not a plugin install hook.
#
# Usage:
#   scripts/package-plugins.sh [new-empty-output-directory]
#   scripts/package-plugins.sh --rebuild [new-empty-output-directory]
#
# The output directory must not exist. Refusing to overwrite it is deliberate:
# the script must never replace a package that was already reviewed and
# installed. Pass a different empty directory for each rebuild.
#
# --rebuild is the explicit regeneration intent for the same output
# directory. It replaces the output rather than failing, but it still never
# writes into a directory that holds something it did not create.

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
rebuild=0

if [ "${1:-}" = "--rebuild" ]; then
    rebuild=1
    shift
fi

output=${1:-"$root/target/plugin-packages"}

case "$output" in
    /*) ;;
    *) output="$root/$output" ;;
esac

if [ -e "$output" ]; then
    if [ "$rebuild" -ne 1 ]; then
        echo "refusing to overwrite existing output: $output" >&2
        echo "pass a new empty output directory, or rerun with --rebuild" >&2
        exit 1
    fi
    # Only a directory this script owns is replaced. Anything else is left
    # alone, so --rebuild cannot destroy operator content.
    if [ ! -d "$output" ] || [ ! -f "$output/.emo-plugin-packages" ]; then
        echo "refusing to rebuild a directory this script did not create: $output" >&2
        exit 1
    fi
    rm -rf -- "$output"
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

# Mark the output as this script's own, so a later --rebuild may replace it
# and never replaces a directory it did not create.
: > "$output/.emo-plugin-packages"

printf 'plugin packages written to %s\n' "$output"
