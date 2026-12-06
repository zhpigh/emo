#!/usr/bin/env bash
# Inspect a built emo release directory or archive and report which of the
# three required binaries are present.
#
# The product contract is one resident `emo-daemon`, one stateless `emo-mcp`
# and one stateless `emo` CLI. A release package that ships fewer than all
# three is a packaging defect: `emo setup` resolves `emo-mcp` and
# `emo-daemon` next to the running `emo` binary or on PATH, so a package
# without the daemon or the MCP server cannot complete onboarding.
#
# Usage:
#   scripts/dev/check-release-package.sh <dir-or-archive> [--json]
#
# The check is read-only and offline. It never runs a packaged binary and
# never inspects message content, credentials or user configuration.
set -euo pipefail

REQUIRED=(emo emo-mcp emo-daemon)

usage() {
    printf 'usage: %s <dir-or-archive> [--json]\n' "${BASH_SOURCE[0]}" >&2
    exit 2
}

[[ $# -ge 1 && $# -le 2 ]] || usage
target=$1
json=0
if [[ $# -eq 2 ]]; then
    [[ $2 == '--json' ]] || usage
    json=1
fi
[[ -e $target ]] || {
    printf 'release package not found: %s\n' "$target" >&2
    exit 2
}

# Collect the candidate executable names. A directory is scanned recursively;
# an archive is listed without being extracted.
list_entries() {
    if [[ -d $target ]]; then
        find "$target" -type f -print
    else
        case $target in
            *.tar.gz | *.tgz) tar -tzf "$target" ;;
            *.tar) tar -tf "$target" ;;
            *.tar.xz) tar -tJf "$target" ;;
            *.tar.bz2) tar -tjf "$target" ;;
            *.zip) unzip -Z1 "$target" ;;
            *)
                printf 'unsupported archive format: %s\n' "$target" >&2
                exit 2
                ;;
        esac
    fi
}

entries=$(list_entries)

# The base name of every entry, with any directory prefix removed.
base_names=$(printf '%s\n' "$entries" | awk '
    { n = $0; sub(/\/+$/, "", n); sub(/^.*\//, "", n); if (n != "") print n }
')

found=()
missing=()
for name in "${REQUIRED[@]}"; do
    # A binary counts as present when an entry carries that exact name, with
    # or without the platform executable suffix.
    if printf '%s\n' "$base_names" | grep -Fxq "$name" ||
        printf '%s\n' "$base_names" | grep -Fxq "$name.exe"; then
        found+=("$name")
    else
        missing+=("$name")
    fi
done

if [[ $json -eq 1 ]]; then
    printf '{"package":"%s","required":[' "$target"
    separator=''
    for name in "${REQUIRED[@]}"; do
        printf '%s"%s"' "$separator" "$name"
        separator=','
    done
    printf '],"present":['
    separator=''
    for name in ${found+"${found[@]}"}; do
        printf '%s"%s"' "$separator" "$name"
        separator=','
    done
    printf '],"missing":['
    separator=''
    for name in ${missing+"${missing[@]}"}; do
        printf '%s"%s"' "$separator" "$name"
        separator=','
    done
    printf '],"ok":%s}\n' "$([[ ${#missing[@]} -eq 0 ]] && echo true || echo false)"
else
    printf 'release package: %s\n' "$target"
    for name in "${REQUIRED[@]}"; do
        if printf '%s\n' "${found[@]+"${found[@]}"}" | grep -Fxq "$name"; then
            printf '  present: %s\n' "$name"
        else
            printf '  MISSING: %s\n' "$name"
        fi
    done
    if [[ ${#missing[@]} -eq 0 ]]; then
        printf 'release package contains all required binaries: PASS\n'
    else
        printf 'release package is missing %d required binary/binaries: FAIL\n' "${#missing[@]}" >&2
    fi
fi

[[ ${#missing[@]} -eq 0 ]]
