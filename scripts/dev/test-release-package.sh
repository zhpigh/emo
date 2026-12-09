#!/usr/bin/env bash
# Offline contract test for the read-only release-package content check.
#
# The test builds synthetic package layouts in a temporary directory and
# asserts that the check distinguishes a complete package from a package that
# is missing one of the required binaries. It never builds, runs or installs a
# real emo binary.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
checker="$root/scripts/dev/check-release-package.sh"
tmp=$(mktemp -d)
# macOS /var and /tmp are symlinks. Test the real path, not a symlink alias.
tmp=$(cd "$tmp" && pwd -P)
trap 'rm -rf "$tmp"' EXIT

fail() {
    printf 'release package check offline test: FAIL — %s\n' "$1" >&2
    exit 1
}

# A complete package directory passes.
mkdir -p "$tmp/complete/bin"
for name in emo emo-mcp emo-daemon; do
    printf '#!/bin/sh\n' >"$tmp/complete/bin/$name"
    chmod +x "$tmp/complete/bin/$name"
done
"$checker" "$tmp/complete" >/dev/null ||
    fail 'a complete package directory must pass'

"$checker" "$tmp/complete" --json | jq -e '
    .ok == true and
    (.missing | length) == 0 and
    (.present | sort) == (["emo", "emo-daemon", "emo-mcp"] | sort)
' >/dev/null || fail 'the JSON report must record a complete package'

# A package missing the daemon fails, and the report names the daemon.
mkdir -p "$tmp/no-daemon/bin"
for name in emo emo-mcp; do
    printf '#!/bin/sh\n' >"$tmp/no-daemon/bin/$name"
    chmod +x "$tmp/no-daemon/bin/$name"
done
if "$checker" "$tmp/no-daemon" >/dev/null 2>&1; then
    fail 'a package without emo-daemon must fail'
fi
report=$("$checker" "$tmp/no-daemon" --json 2>/dev/null || true)
printf '%s\n' "$report" | jq -e '.ok == false and .missing == ["emo-daemon"]' >/dev/null ||
    fail 'the JSON report must name the missing daemon'

# A package missing the MCP server fails, and the report names it.
mkdir -p "$tmp/no-mcp/bin"
for name in emo emo-daemon; do
    printf '#!/bin/sh\n' >"$tmp/no-mcp/bin/$name"
    chmod +x "$tmp/no-mcp/bin/$name"
done
if "$checker" "$tmp/no-mcp" >/dev/null 2>&1; then
    fail 'a package without emo-mcp must fail'
fi
report=$("$checker" "$tmp/no-mcp" --json 2>/dev/null || true)
printf '%s\n' "$report" | jq -e '.ok == false and .missing == ["emo-mcp"]' >/dev/null ||
    fail 'the JSON report must name the missing MCP server'

# An empty directory is not a complete package.
mkdir -p "$tmp/empty"
if "$checker" "$tmp/empty" >/dev/null 2>&1; then
    fail 'an empty directory must fail'
fi

# A tarball is inspected without being extracted.
COPYFILE_DISABLE=1 tar --format=ustar -czf "$tmp/complete.tar.gz" -C "$tmp/complete" .
"$checker" "$tmp/complete.tar.gz" >/dev/null ||
    fail 'a complete tarball must pass'
"$checker" "$tmp/complete.tar.gz" --json | jq -e '.ok == true' >/dev/null ||
    fail 'the JSON report must pass for a complete tarball'

COPYFILE_DISABLE=1 tar --format=ustar -czf "$tmp/no-daemon.tar.gz" -C "$tmp/no-daemon" .
if "$checker" "$tmp/no-daemon.tar.gz" >/dev/null 2>&1; then
    fail 'a tarball without emo-daemon must fail'
fi
report=$("$checker" "$tmp/no-daemon.tar.gz" --json 2>/dev/null || true)
printf '%s\n' "$report" | jq -e '.ok == false and .missing == ["emo-daemon"]' >/dev/null ||
    fail 'the JSON report must name the missing daemon in a tarball'

# A zip is inspected without being extracted.
if command -v zip >/dev/null 2>&1; then
    (cd "$tmp/complete" && zip -qr "$tmp/complete.zip" .)
    "$checker" "$tmp/complete.zip" >/dev/null ||
        fail 'a complete zip must pass'
    (cd "$tmp/no-mcp" && zip -qr "$tmp/no-mcp.zip" .)
    if "$checker" "$tmp/no-mcp.zip" >/dev/null 2>&1; then
        fail 'a zip without emo-mcp must fail'
    fi
fi

# A missing path is a usage error, not a silent pass.
if "$checker" "$tmp/does-not-exist" >/dev/null 2>&1; then
    fail 'a missing package path must fail'
fi

# The check is read-only: it must not modify the inspected package.
before=$(find "$tmp/complete" -type f -exec stat -f '%N %m' {} \; 2>/dev/null |
    sort || find "$tmp/complete" -type f -exec stat -c '%n %Y' {} \; | sort)
"$checker" "$tmp/complete" >/dev/null
after=$(find "$tmp/complete" -type f -exec stat -f '%N %m' {} \; 2>/dev/null |
    sort || find "$tmp/complete" -type f -exec stat -c '%n %Y' {} \; | sort)
[[ $before == "$after" ]] || fail 'the check must not modify the inspected package'

python3 -I "$root/scripts/dev/lib/test-release-package.py"
printf 'release package check offline test: PASS\n'
