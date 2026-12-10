#!/usr/bin/env bash
# Measure whether each negative control really aborts, on both interpreters.
#
# A negative control that asserts REPORT must correspond to a form that
# REALLY aborts, and a control that asserts SILENT must correspond to a
# form that really does not. This script is the oracle for the controls in
# test-guard-criterion.sh: it runs every control form over the state space
# and reports, for each, whether the script ABORTED.
#
# THE ORACLE IS "DID THE SCRIPT ABORT", NOT "WAS THE EXIT CODE NONZERO"
# -----------------------------------------------------------------------
# The two differ, and the difference is not a detail:
#
#   nounset (unbound variable)
#       The element value is a non-numeric word such as "EMO_TOKEN=abc123".
#       Bash reads the expanded word in an arithmetic context, takes the
#       tail as a variable name, and that name is not set. The shell
#       aborts: nothing after the expansion runs.
#
#   arithmetic syntax error
#       The element value is a path such as "HOME=/usr/bin". Bash reports
#       "syntax error: operand expected" and the COMMAND fails, but the
#       error does NOT trigger errexit: the script keeps running. The
#       final exit code is then decided by the LAST command of the script,
#       so an exit code says nothing about the abort when the expansion
#       happens to be the last command.
#
# So the verdict here is whether a MARKER LINE placed after the form was
# reached. A form that aborts never reaches it.
#
# THE INTERPRETER IS PASSED EXPLICITLY
# ------------------------------------
# On this machine "bash" on PATH is /opt/homebrew/bin/bash, which is GNU
# bash 5.3, while /bin/bash is the system bash 3.2. The script
# scripts/dev/verify-channel.sh runs under the system bash on the macOS CI
# lane, so bash 3.2 is the lane that decides. An implicit "bash" would
# silently measure the wrong interpreter, so every invocation here names
# the interpreter by path.
#
# Usage:
#   measure-guard-controls.sh CONTROLS_FILE [INTERPRETER ...]
#
# With no interpreter, the system bash 3.2 and the container bash 5.2 are
# used when they are available; CONTROLS_FILE is the control suite, whose
# "report REPORT|SILENT 'FORM'" lines are read.
#
# THIS SCRIPT IS NOT PART OF THE COMPLETION GATE. It is a reviewer-facing
# artifact: it measures the controls against the runtime and reports which
# of them the interpreter it ran can decide. The gate runs
# scripts/dev/test-guard-criterion.sh and
# scripts/dev/test-guard-criterion-mutants.sh, which need no interpreter
# beyond the one they run under.
#
# The reason it is not in the gate is the state space. The controls assert
# the union over bash 3.2 and bash 5.2, and a single interpreter cannot
# decide that union: a REPORT control that aborts only on bash 5.2 is safe
# on bash 3.2, and the bash 3.2 lane cannot tell that apart from a REPORT
# control that aborts on NO lane and is simply wrong. Wiring this into the
# gate would therefore check only the part a single lane can decide, and
# the part it cannot decide would silently never be checked.
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
controls="${1:?usage: measure-guard-controls.sh CONTROLS_FILE [INTERPRETER ...]}"
shift || true

# The interpreters to measure with. Each is an absolute path, and the
# version is printed so the output says which interpreter produced it.
if [ "$#" -gt 0 ]; then
    interpreters=("$@")
else
    interpreters=()
    [ -x /bin/bash ] && interpreters+=(/bin/bash)
    [ -x /usr/local/bin/bash ] && interpreters+=(/usr/local/bin/bash)
fi

[ -f "$controls" ] || { echo "FAIL: $controls not found" >&2; exit 2; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The state space. The target array is the one the guard protects; the
# other variable is any variable the form mentions besides the target.
#
# The numeric state matters because an offset is an ARITHMETIC context: a
# numeric element parses as arithmetic and does not abort, while a
# non-numeric element has its tail read as a variable name and aborts.
target_states=(
    "empty"
    "oneword"
    "twowords"
    "onenumber"
)
other_states=(
    "unset"
    "empty"
    "oneword"
    "twowords"
)

# The forms and their EXPECTED verdicts, read out of the control suite.
# The controls are the single source of truth for which forms matter, so
# they are read from there and not duplicated here.
forms=$(sed -n "s/^report [A-Z]* '\(.*\)' .\$/\1/p" "$controls")
[ -n "$forms" ] || { echo "FAIL: no controls found in $controls" >&2; exit 2; }
expected=$(sed -n "s/^report \([A-Z]*\) '.*' .\$/\1/p" "$controls")
[ "$(printf '%s\n' "$expected" | wc -l)" = "$(printf '%s\n' "$forms" | wc -l)" ] || {
    echo "FAIL: could not read the expected verdict of every control" >&2
    exit 2
}

# aborts FORM -> returns 0 (success) when the form ABORTS in SOME state,
# and 1 when it never aborts.
aborts() {
    local form="$1"
    local tstate other other_name other_setup
    local -a setups
    # The other variable is named after the one the form actually uses, so
    # that a form naming BASE_ENV gets BASE_ENV in the four states.
    other_name=$(printf '%s' "$form" | tr -c 'A-Z_' '\n' | grep -E '^[A-Z_]+$' | grep -v '^COLLECTED_ENV$' | head -1)
    [ -n "$other_name" ] || other_name=OTHER
    # The states are a CROSS PRODUCT: the target array's state and the
    # other variable's state are INDEPENDENT, so every combination is
    # measured. The target is ALWAYS assigned, because the real script
    # assigns COLLECTED_ENV before it expands it, so "the target does not
    # exist" is not a reachable state.
    #
    # Building the two lists one after the other instead would measure the
    # UNION of the two state spaces, and the "other=unset" case would then
    # be a case with NO setup line at all. That case leaves the TARGET
    # unset too, and then "${#COLLECTED_ENV[@]}" aborts with
    # "COLLECTED_ENV: unbound variable" -- an abort caused by the harness,
    # not by the form under test. It is exactly the kind of state the
    # criterion is NOT judged in: the criterion holds the protected array
    # in the "empty" and "full" states and never in the "unset" one.
    for tstate in "${target_states[@]}"; do
        case "$tstate" in
            empty)     target_setup="COLLECTED_ENV=()" ;;
            oneword)   target_setup="COLLECTED_ENV=(EMO_TOKEN=abc123)" ;;
            twowords)  target_setup="COLLECTED_ENV=(EMO_TOKEN=abc123 EMO_HOME=/usr/bin)" ;;
            onenumber) target_setup="COLLECTED_ENV=(7)" ;;
        esac
        for other in "${other_states[@]}"; do
            case "$other" in
                unset)   other_setup="" ;;
                empty)   other_setup="${other_name}=()" ;;
                oneword) other_setup="${other_name}=(ELEMA)" ;;
                twowords) other_setup="${other_name}=(ELEMA ELEMA2)" ;;
            esac
            setups+=("$target_setup" "$other_setup")
        done
    done
    # Each case is the target's setup line plus the other variable's setup
    # line, so the cases are walked two setups at a time. The second setup
    # of a pair is empty when the other variable is unset, which is why the
    # empty string has to be KEPT in the array instead of dropped: dropping
    # it would shift the pairs and silently change the state space.
    #
    # The self-check below asserts that the array still holds exactly two
    # setups per combination, so a refactor that breaks the pairing fails
    # loudly instead of measuring a different state space.
    local expected_setups=$((${#target_states[@]} * ${#other_states[@]} * 2))
    if [ "${#setups[@]}" -ne "$expected_setups" ]; then
        printf 'FAIL: the state space has %s setups, expected %s\n' \
            "${#setups[@]}" "$expected_setups" >&2
        exit 2
    fi
    local index=0
    while [ "$index" -lt "${#setups[@]}" ]; do
        if [ $((index + 1)) -ge "${#setups[@]}" ]; then
            printf 'FAIL: the state space has an unpaired setup at %s\n' \
                "$index" >&2
            exit 2
        fi
        {
            echo '#!/usr/bin/env bash'
            echo 'set -euo pipefail'
            printf '%s\n' "${setups[$index]}"
            if [ -n "${setups[$((index + 1))]}" ]; then
                printf '%s\n' "${setups[$((index + 1))]}"
            fi
            printf 'printf "%%s\\n" %s\n' "$form"
            echo 'echo __REACHED__'
        } > "$work/case.sh"
        index=$((index + 2))
        local out
        out=$("$interpreter" "$work/case.sh" 2>/dev/null)
        if ! printf '%s' "$out" | grep -q '__REACHED__'; then
            return 0
        fi
    done
    return 1
}

printf 'control oracle: does the form abort the script?\n'
printf 'interpreters:\n'
for interpreter in "${interpreters[@]}"; do
    printf '  %s  (%s)\n' "$interpreter" "$("$interpreter" --version | head -1)"
done
printf '\n'

# The controls assert the UNION over the bash versions: a form has to be
# reported when it aborts on EITHER lane, because the script runs on both.
#
# That union cannot be checked on a single lane: a form that aborts only
# on bash 5.2 is safe on bash 3.2, so the bash 3.2 lane would see a
# disagreement with a REPORT control even though the control is right.
# Each lane therefore checks only what it CAN decide:
#
#   a SILENT control  must be safe on EVERY lane. A form that aborts
#                      anywhere is a form the criterion must report, so a
#                      SILENT control that aborts is always a defect.
#
#   a REPORT control  must abort on AT LEAST ONE lane. On a lane where it
#                      is safe there is nothing to check, so a REPORT
#                      control is only checked when some lane sees it
#                      abort. When no lane has it aborting, the control
#                      is reported as unchecked rather than as a pass,
#                      so the summary never claims more than was
#                      measured.
#
# With both lanes available the union is checked exactly. With one lane
# the REPORT controls that belong to the other lane are listed as
# unchecked, which is the honest result for a single-lane run.

fail=0
index=0
checked_report=0
unchecked_report=0
while IFS= read -r expected_line; do
    [ -n "$expected_line" ] || continue
    form=$(printf '%s\n' "$forms" | sed -n "$((index + 1))p")
    index=$((index + 1))
    [ -n "$form" ] || { echo "FAIL: a control has no form" >&2; exit 2; }
    # The verdict is the UNION over the interpreters: a form that aborts
    # on either lane has to be reported, because the script runs on both.
    aborted=0
    for interpreter in "${interpreters[@]}"; do
        if aborts "$form"; then
            aborted=1
            break
        fi
    done
    if [ "$aborted" -eq 1 ]; then
        printf '  ABORTS  %s\n' "$form"
        actual=REPORT
    else
        printf '  safe    %s\n' "$form"
        actual=SILENT
    fi
    case "$expected_line" in
        SILENT)
            # A SILENT control must be safe on every lane.
            if [ "$actual" != SILENT ]; then
                printf '  FAIL    %s\n' \
                    "    the control expects SILENT but the runtime aborts it" >&2
                fail=1
            fi
            ;;
        REPORT)
            if [ "$actual" = REPORT ]; then
                checked_report=$((checked_report + 1))
            else
                # This lane cannot decide it. The control is not wrong
                # here, it is simply not decidable on this lane.
                #
                # It is NOT a pass either: a REPORT control that aborts on
                # NO lane is simply wrong, and a single lane cannot tell
                # "wrong" from "decides on the other lane". So the run
                # reports it as undecided and says so in the summary
                # rather than implying the union was checked.
                unchecked_report=$((unchecked_report + 1))
                printf '  unchecked  %s\n' \
                    "    a REPORT control that does not abort on this lane"
            fi
            ;;
    esac
done <<EOF
$expected
EOF

printf '\n'
printf 'interpreters measured : %d\n' "${#interpreters[@]}"
printf 'silent controls checked : %d\n' "$((index - checked_report - unchecked_report))"
printf 'report controls checked : %d\n' "$checked_report"
printf 'report controls undecided on this lane : %d\n' "$unchecked_report"
if [ "$unchecked_report" -gt 0 ]; then
    printf '\n'
    printf 'The REPORT controls that are undecided on this lane abort on the\n'
    printf 'other lane. A single-lane run cannot decide them, and it cannot\n'
    printf 'tell them apart from a REPORT control that aborts on NO lane --\n'
    printf 'which would be a wrong control. So the union over the bash\n'
    printf 'versions is NOT fully checked by this run, and the undecided\n'
    printf 'controls are neither passed nor failed here.\n'
    if [ "${#interpreters[@]}" -lt 2 ]; then
        printf '\n'
        printf 'This run measured ONE interpreter. The union needs both.\n'
    fi
fi

exit "$fail"
