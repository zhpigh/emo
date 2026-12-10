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
#
# BSD and GNU stat do not agree on how to print a file's name and mtime, and
# the two spellings are not interchangeable: on GNU, `stat -f` means "file
# system", so `stat -f '%N %m'` prints a snapshot of the file system instead
# of the file. Two such snapshots differ whenever the file system's free
# space changes, so the comparison below reports a change on Linux even when
# nothing was modified. Probe for the GNU spelling first, then use exactly one
# of the two. The probe checks the output shape and not only the exit status,
# because a wrong spelling would otherwise compare two unrelated snapshots
# instead of the package.
stat_probe="$tmp/stat-probe"
: >"$stat_probe"
probe_stat() {
    local flag="$1" format="$2" output mtime
    output=$(stat "$flag" "$format" "$stat_probe" 2>/dev/null) || return 1
    # Exactly one line: a GNU file system snapshot spans several lines.
    [[ $(printf '%s\n' "$output" | wc -l | tr -d ' ') -eq 1 ]] || return 1
    # The line starts with the probed file's name.
    [[ "$output" == "$stat_probe "* ]] || return 1
    # The line ends in the mtime in whole seconds.
    mtime="${output##* }"
    [[ "$mtime" =~ ^[0-9]+$ ]] || return 1
    return 0
}
if probe_stat -c '%n %Y'; then
    stat_flag=-c
    stat_format='%n %Y'
elif probe_stat -f '%N %m'; then
    stat_flag=-f
    stat_format='%N %m'
else
    fail 'no usable stat format on this platform'
fi
rm -f "$stat_probe"

# Print the sorted "name mtime" listing of every file under a directory.
#
# The find invocation is deliberately not piped. Note the reason precisely:
# under `set -o pipefail` a pipeline reports the rightmost non-zero status,
# so a piped fallback does run when the left side fails. The old expression's
# fallback was unreachable because `find ... -exec ... ;` swallows the
# utility's failure and exits 0 regardless, so the left side always
# succeeded. The `+` form used here propagates that failure instead, and
# this function checks the status itself: the listing is captured, its status
# is checked, and only then is the captured text sorted.
package_state() {
    local directory="$1"
    local listing sorted
    listing=$(find "$directory" -type f -exec stat "$stat_flag" "$stat_format" {} +) ||
        return 1
    # An empty listing would make the comparison below vacuous.
    [[ -n "$listing" ]] || return 1
    sorted=$(printf '%s\n' "$listing" | sort) || return 1
    printf '%s\n' "$sorted"
}

# Run a checker against a package directory and report what it did.
# 0: the package is unchanged. 1: the package changed. 2: the check itself
# did not complete, so nothing can be concluded.
assert_package_unchanged() {
    local checker_command="$1"
    local directory="$2"
    local before after
    before=$(package_state "$directory") || return 2
    "$checker_command" "$directory" >/dev/null 2>&1 || return 2
    after=$(package_state "$directory") || return 2
    [[ $before == "$after" ]] || return 1
    return 0
}

# The real check must leave the inspected package alone.
read_only_state=0
assert_package_unchanged "$checker" "$tmp/complete" || read_only_state=$?
case "$read_only_state" in
    0) ;;
    1) fail 'the check must not modify the inspected package' ;;
    *) fail 'the release package check did not complete' ;;
esac

# Negative control: the read-only assertion must actually report a checker
# that modifies the package. Each control gets its own copy of the package,
# so one control cannot mask another.
cat >"$tmp/backdating-checker.sh" <<'EOF'
#!/bin/sh
# A deliberately non-read-only checker: it changes only an mtime.
touch -t 200001010000 "$1/bin/emo"
EOF
chmod +x "$tmp/backdating-checker.sh"

cat >"$tmp/writing-checker.sh" <<'EOF'
#!/bin/sh
# A deliberately non-read-only checker: it adds a file to the package.
printf 'tampered\n' >"$1/bin/tampered"
EOF
chmod +x "$tmp/writing-checker.sh"

for control in backdating writing; do
    rm -rf "$tmp/mutated-$control"
    cp -R "$tmp/complete" "$tmp/mutated-$control"
    read_only_state=0
    assert_package_unchanged "$tmp/$control-checker.sh" \
        "$tmp/mutated-$control" || read_only_state=$?
    case "$read_only_state" in
        1) ;;
        2) fail "the $control negative control could not be evaluated" ;;
        *) fail "the read-only assertion must report a $control checker" ;;
    esac
done

python3 -I "$root/scripts/dev/lib/test-release-package.py"
printf 'release package check offline test: PASS\n'
