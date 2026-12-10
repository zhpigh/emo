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
# directory. It replaces the output rather than failing, but it only does so
# when the directory holds nothing but the packages this script produces. A
# directory an older release of this script created has exactly that layout,
# so the recovery path works on a machine whose packages were built before
# this script grew an ownership marker.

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

# Cargo honors CARGO_TARGET_DIR, so the built executables live there too.
target_dir=${CARGO_TARGET_DIR:-$root/target}

case "$target_dir" in
    /*) ;;
    *) target_dir="$root/$target_dir" ;;
esac

# The package ids this script produces.
package_ids="feishu wecom codex"

# Count the immediate entries of a directory. A name containing a newline
# inflates the count, which only makes the ownership check stricter.
count_entries() {
    find "$1" -mindepth 1 -maxdepth 1 | wc -l | tr -d ' \t'
}

# A package directory belongs to this script when it holds a manifest that
# names the package and points at an executable that exists, and nothing else.
# The variables are prefixed because a POSIX shell function shares the
# caller's namespace.
valid_package() {
    package_directory=$1
    package_id=$2
    package_manifest="$package_directory/plugin.json"
    [ -f "$package_manifest" ] || return 1
    package_manifest_id=$(sed -n \
        's/^[[:space:]]*"id"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$package_manifest")
    [ "$package_manifest_id" = "$package_id" ] || return 1
    package_entrypoint=$(sed -n \
        's/^[[:space:]]*"entrypoint"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$package_manifest")
    [ -n "$package_entrypoint" ] || return 1
    [ -f "$package_directory/$package_entrypoint" ] || return 1
    # The package directory holds exactly the manifest and the entrypoint.
    [ "$(count_entries "$package_directory")" -eq 2 ] || return 1
    # The entrypoint directory holds exactly the entrypoint.
    [ "$(count_entries "$package_directory/$(dirname "$package_entrypoint")")" -eq 1 ] || return 1
    return 0
}

# The directory belongs to this script when every entry it holds is one of the
# packages this script produces, or its own ownership marker. Ownership is
# decided by the layout rather than by the marker alone, because a release
# that predates the marker produced exactly the same layout. Anything else in
# the directory means it holds content this script did not create, and it is
# left alone.
owned_by_script() {
    owned_directory=$1
    [ -d "$owned_directory" ] || return 1
    owned_packages=0
    for owned_id in $package_ids; do
        if [ -e "$owned_directory/$owned_id" ]; then
            [ -d "$owned_directory/$owned_id" ] || return 1
            valid_package "$owned_directory/$owned_id" "$owned_id" || return 1
            owned_packages=$((owned_packages + 1))
        fi
    done
    owned_marker=0
    if [ -e "$owned_directory/.emo-plugin-packages" ]; then
        owned_marker=1
    fi
    # A directory with neither a package nor the marker is not ours.
    [ "$owned_packages" -gt 0 ] || [ "$owned_marker" -eq 1 ] || return 1
    owned_expected=$((owned_packages + owned_marker))
    [ "$(count_entries "$owned_directory")" -eq "$owned_expected" ] || return 1
    return 0
}

if [ -e "$output" ]; then
    if [ "$rebuild" -ne 1 ]; then
        echo "refusing to overwrite existing output: $output" >&2
        echo "pass a new empty output directory, or rerun with --rebuild" >&2
        exit 1
    fi
    # Only a directory that holds nothing but this script's own packages is
    # replaced. A directory with any other content is left alone, so --rebuild
    # cannot destroy operator content.
    if ! owned_by_script "$output"; then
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
    executable="$target_dir/release/$binary"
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
