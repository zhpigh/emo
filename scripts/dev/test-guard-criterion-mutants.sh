#!/usr/bin/env bash
# Mutants of the PRE-FIX criterion, checked against the negative controls.
#
# A negative control proves nothing unless it FAILS on a broken criterion.
# This script breaks the criterion one property at a time and asserts that
# the controls catch every break.
#
# Each mutant relaxes exactly ONE property, so a control that fails names
# the property it protects. The properties are the four early returns the
# pre-fix criterion had:
#
#   plus   a "+" or ":+" word was not scanned at all
#   hash   a "#" or "##" pattern was not scanned at all
#   pct    a "%" or "%%" pattern was not scanned at all
#   slice  a ":offset" slice did not scan its offset or its length
#
# Each mutant is built by putting the pre-fix early return back into a COPY
# of the script, so the mutant IS the pre-fix behaviour for that operator
# rather than a guess at it. The controls then run against that copy.
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
script="${here}/verify-channel.sh"
controls="${here}/test-guard-criterion.sh"

[ -f "$script" ] || { echo "FAIL: $script not found" >&2; exit 2; }
[ -x "$controls" ] || { echo "FAIL: $controls not found" >&2; exit 2; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

pass=0
fail=0

# mutant NAME DESCRIPTION OPERATOR
mutant() {
    local name="$1" desc="$2" op="$3"
    local fake="$work/$name.sh"
    python3 - "$script" "$fake" "$op" <<'PY'
import sys
src, out, op = sys.argv[1], sys.argv[2], sys.argv[3]
lines = open(src).read().split('\n')

# The line the criterion is judged through, and the pre-fix early return
# that is put back just above it.
if op == 'plus':
    anchor = '            if (c_op == "plus" || c_op == "cplus") {'
    early = '            if (c_op == "plus" || c_op == "cplus") return 0'
elif op == 'hash':
    anchor = '            if (c_op == "slice") {'
    early = '            if (c_op == "hash" || c_op == "hash2") return 0'
elif op == 'pct':
    anchor = '            if (c_op == "slice") {'
    early = '            if (c_op == "pct" || c_op == "pct2") return 0'
elif op == 'slice':
    anchor = '            if (c_op == "slice") {'
    early = '            if (c_op == "slice") return 0'
else:
    print(f"FAIL: unknown operator {op}", file=sys.stderr)
    sys.exit(1)

try:
    i = lines.index(anchor)
except ValueError:
    print(f"FAIL: mutant anchor not found: {anchor}", file=sys.stderr)
    sys.exit(1)

lines.insert(i, early)
open(out, 'w').write('\n'.join(lines))
PY
    if [ $? -ne 0 ]; then
        fail=$((fail + 1))
        printf '  FAIL %-8s could not build the mutant\n' "$name"
        return
    fi
    # The controls run against the MUTANT: the mutant has to be judged by
    # the same controls that judge the real criterion, so they are pointed
    # at the mutated copy.
    local out
    out=$(bash "$controls" "$fake" 2>&1)
    if printf '%s' "$out" | grep -q 'FAIL want='; then
        pass=$((pass + 1))
        printf '  ok   %-8s caught by the controls (%s)\n' "$name" "$desc"
    else
        fail=$((fail + 1))
        printf '  FAIL %-8s NOT caught by the controls (%s)\n' "$name" "$desc"
    fi
}

printf 'COLLECTED_ENV criterion -- mutants of the pre-fix behaviour\n'
printf '\n'

mutant plus \
    'the pre-fix "+" early return: the word is not scanned' \
    plus
mutant hash \
    'the pre-fix "#" early return: the pattern is not scanned' \
    hash
mutant pct \
    'the pre-fix "%%" early return: the pattern is not scanned' \
    pct
mutant slice \
    'the pre-fix slice early return: the offset and length are not scanned' \
    slice

printf '\n'
printf 'mutants: %d caught, %d not caught\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
