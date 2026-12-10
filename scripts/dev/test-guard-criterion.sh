#!/usr/bin/env bash
# Negative controls for the COLLECTED_ENV expansion criterion.
#
# The criterion is the awk program inside scripts/dev/verify-channel.sh.
# It is EXTRACTED byte for byte by scripts/dev/extract-guard-criterion.sh, so
# these controls test the criterion that ships, not a copy of it.
#
# WHAT A CONTROL ASSERTS
# -----------------------
# Every control asserts a verdict on the SHIPPED criterion's own output.
# The verdict is REPORT or SILENT, and it is read from what the criterion
# prints. A control that exercises the extraction but asserts nothing about
# the verdict would prove nothing, so every control checks the verdict.
#
# The controls come in PAIRS: a form that CAN abort must be reported, and
# the safe spelling next to it must not be. A pair that only asserts the
# positive side would let a criterion that reports everything pass.
#
# WHY THE FORMS ABORT
# -------------------
# The verdict is not a guess. Every form below was measured: the form was
# written LITERALLY into its own script file and executed under
# "set -euo pipefail", on bash 3.2.57 and on bash 5.2.37, over a state
# space that varies the array (empty, one word, two words, one number) and
# every other variable (unset, empty, one word, two words). The verdict is
# whether a MARKER LINE placed after the form was REACHED: printing an
# error is not aborting.
#
# The criterion reports a form when it aborts in SOME reachable state, so
# the oracle is the union of the two bash versions. The script runs under
# bash 3.2 on the macOS CI lane and under bash 5 on the ubuntu lane.
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
# The script whose criterion is tested. It defaults to the real one, and the
# mutant suite points it at a copy whose criterion is broken on purpose, so
# the controls can be shown to FAIL on a broken criterion.
script="${1:-${here}/verify-channel.sh}"
extractor="${here}/extract-guard-criterion.sh"

[ -f "$script" ] || { echo "FAIL: $script not found" >&2; exit 2; }
[ -x "$extractor" ] || { echo "FAIL: $extractor not found" >&2; exit 2; }

criterion=$(mktemp)
line=$(mktemp)
trap 'rm -f "$criterion" "$line"' EXIT

"$extractor" "$script" "$criterion" || {
    echo "FAIL: could not extract the criterion" >&2
    exit 2
}

pass=0
fail=0

# report FORM DESCRIPTION EXPECTED
# EXPECTED is REPORT or SILENT.
report() {
    local want="$1" form="$2" desc="$3" got
    printf 'x=%s\n' "$form" > "$line"
    local out
    out=$(awk -v name="COLLECTED_ENV" -f "$criterion" "$line" 2>&1)
    if [ -z "$out" ]; then
        got=SILENT
    else
        got=REPORT
    fi
    if [ "$got" = "$want" ]; then
        pass=$((pass + 1))
        printf '  ok   %-6s %s\n' "$got" "$desc"
    else
        fail=$((fail + 1))
        printf '  FAIL want=%-6s got=%-6s %s\n' "$want" "$got" "$desc"
        printf '         form: %s\n' "$form"
    fi
}

printf 'COLLECTED_ENV expansion criterion -- negative controls\n'
printf '\n'

# --- the canonical guard must stay SILENT ------------------------------
# The guard the script uses is ${COLLECTED_ENV[@]+"${COLLECTED_ENV[@]}"}.
# Its word is evaluated only when the array is POPULATED, and a bare
# expansion of a populated array is not unbound, so it never aborts. The
# two conditions are about the SAME variable, so they can never hold at
# once. That is what makes the guard safe, and the criterion must not
# report it.
report SILENT '${COLLECTED_ENV[@]+"${COLLECTED_ENV[@]}"}' \
    'the canonical guard itself'
report SILENT '${COLLECTED_ENV[@]:+"${COLLECTED_ENV[@]}"}' \
    'the canonical guard with a ":+" spelling'
report SILENT '${COLLECTED_ENV[*]+"${COLLECTED_ENV[*]}"}' \
    'a "[*]" guard of the same shape'

# --- the "lazy word" exemption is narrow --------------------------------
# The exemption above holds only when the word nests the SAME array as a
# BARE expansion. Two things break it, and both are measured to abort.
#
# Another variable: its state is independent of the array state, so it can
# be unset while the array is populated.
report REPORT '${COLLECTED_ENV[@]+"${OTHER[@]}"}' \
    'a "+" word nesting ANOTHER array (aborts: that array can be unset)'
# A slice: an offset is an ARITHMETIC context, so bash re-parses the
# expanded words as arithmetic and a credential value such as
# "EMO_TOKEN=abc123" has its "abc123" read as a variable name.
report REPORT '${COLLECTED_ENV[@]+${COLLECTED_ENV[@]:${COLLECTED_ENV[@]}}}' \
    'a "+" word nesting a SLICE (aborts: the offset is an arithmetic context)'

# --- a slice offset and length are operands ------------------------------
# The slice does not touch the value of the array, but its offset and its
# length are operands and they are evaluated. Measured to abort when the
# array is populated with a non-numeric element.
report REPORT '${COLLECTED_ENV[@]:${COLLECTED_ENV[@]}}' \
    'a slice offset nesting a bare expansion (aborts)'
report REPORT '${COLLECTED_ENV[@]:0:${COLLECTED_ENV[@]}}' \
    'a slice length nesting a bare expansion (aborts)'
report REPORT '${COLLECTED_ENV[@]:${COLLECTED_ENV[@]}:${COLLECTED_ENV[@]}}' \
    'both a slice offset and a slice length nesting a bare expansion'
report REPORT '${COLLECTED_ENV[@]:${COLLECTED_ENV[0]}}' \
    'a slice offset nesting one element (aborts)'
report REPORT '${COLLECTED_ENV[@]:${COLLECTED_ENV[foo]}}' \
    'a slice offset nesting an unset subscript (aborts)'
# The pair: a slice with a constant offset never aborts.
report SILENT '${COLLECTED_ENV[@]:0}' \
    'a slice with a constant offset (never aborts)'

# --- a pattern operand is an operand too --------------------------------
# The pattern of a "##" or "%" modifier is evaluated when the array is
# populated, so a nested slice aborts there too.
report REPORT '${COLLECTED_ENV[@]##${COLLECTED_ENV[@]:${COLLECTED_ENV[@]}}}' \
    'a pattern operand nesting a slice (aborts)'
report REPORT '${COLLECTED_ENV[@]%${COLLECTED_ENV[@]:${COLLECTED_ENV[@]}}}' \
    'a "%%" pattern operand nesting a slice (aborts)'
report REPORT '${COLLECTED_ENV[@]//${COLLECTED_ENV[@]:${COLLECTED_ENV[@]}}/X}' \
    'a "/" replacement operand nesting a slice (aborts)'
# The pair: a pattern with no nested expansion never aborts.
report SILENT '${COLLECTED_ENV[@]##PAT}' \
    'a pattern modifier with a constant pattern (never aborts)'
report SILENT '${COLLECTED_ENV[@]%%PAT}' \
    'a "%%" pattern modifier with a constant pattern (never aborts)'

# --- a nested expansion of another variable ------------------------------
# The other variable has a state of its own, so every operand position of
# its construct is reached in SOME state.
report REPORT '${BASE_ENV[@]:${COLLECTED_ENV[@]}}' \
    'another array offset nesting the array (aborts)'
report REPORT '${BASE_ENV[${COLLECTED_ENV[@]}]}' \
    'another array subscript nesting the array (aborts)'
report REPORT '${BASE_ENV[@]-${COLLECTED_ENV[@]}}' \
    'another array word nesting the array (aborts)'
report REPORT '${BASE_ENV[@]+${COLLECTED_ENV[@]}}' \
    'another array "+" word nesting the array (aborts)'
report REPORT '${BASE_ENV[@]%${COLLECTED_ENV[@]}}' \
    'another array pattern nesting the array (aborts)'
report REPORT '${BASE_ENV[@]^^${COLLECTED_ENV[@]}}' \
    'another array transform operand nesting the array (aborts)'

# --- the subject itself --------------------------------------------------
# These abort because of the array construct itself, whatever is nested.
report REPORT '${COLLECTED_ENV[@]}' \
    'a bare expansion of the array (aborts on an empty array)'
report REPORT '${COLLECTED_ENV[@]!}' \
    'the "!" form (aborts on an empty array)'
report REPORT '${COLLECTED_ENV[foo]=x}' \
    'an assignment to an unset subscript (aborts)'
report REPORT '${COLLECTED_ENV[@]/}' \
    'a malformed "/" substitution with no pattern (aborts)'
# The pair: an assignment to a numeric subscript is a valid target.
report SILENT '${COLLECTED_ENV[0]=x}' \
    'an assignment to a numeric subscript (never aborts)'

# --- the reader forms ----------------------------------------------------
# A "#" prefix takes the LENGTH, which is a number, so it is safe even in
# an arithmetic context. A "!" prefix takes the KEYS of the array, which
# exist whenever it has elements.
report SILENT '${#COLLECTED_ENV[@]}' \
    'the length of the array (never aborts)'
report SILENT '${!COLLECTED_ENV[@]}' \
    'the keys of the array (never aborts)'
report REPORT '${!COLLECTED_ENV[0]}' \
    'the "!" form on one element (aborts: an element that is not there)'

printf '\n'
printf 'controls: %d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
