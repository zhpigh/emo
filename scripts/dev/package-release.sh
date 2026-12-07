#!/usr/bin/env bash
# Stage the three real release binaries (built by
# `cargo build --release --workspace`) into an output directory and a
# `.tar.gz` archive, then let the caller verify both with
# scripts/dev/check-release-package.sh.
#
# Usage:
#   scripts/dev/package-release.sh <output-dir>
#
# This never runs a packaged binary, never inspects credentials or message
# content, and never publishes a release. It only copies the artifacts the
# workspace build already produced.
set -euo pipefail

[[ $# -eq 1 ]] || {
    printf 'usage: %s <output-dir>\n' "${BASH_SOURCE[0]}" >&2
    exit 2
}

out=$1
build=target/release

mkdir -p "$out"
for name in emo emo-mcp emo-daemon; do
    src="$build/$name"
    if [[ ! -x $src ]]; then
        printf 'missing built binary: %s (run cargo build --release --workspace)\n' "$src" >&2
        exit 1
    fi
    cp "$src" "$out/$name"
    chmod 0755 "$out/$name"
done

archive="${out%/}.tar.gz"
tar -czf "$archive" -C "$(dirname "$out")" "$(basename "$out")"
printf 'staged %s and %s\n' "$out" "$archive"
