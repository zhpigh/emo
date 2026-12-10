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

# The forms, read out of the control suite. The controls are the single
# source of truth for which forms matter, so they are read from there and
# not duplicated here.
forms=$(sed -n "s/^report [A-Z]* '\(.*\)' .\$/\1/p" "$controls")
[ -n "$forms" ] || { echo "FAIL: no controls found in $controls" >&2; exit 2; }

# aborts FORM -> returns 0 (success) when the form ABORTS in SOME state,
# and 1 when it never aborts.
aborts() {
    local form="$1"
    local tstate other setup other_name
    local -a setups
    # The other variable is named after the one the form actually uses, so
    # that a form naming BASE_ENV gets BASE_ENV in the four states.
    other_name=$(printf '%s' "$form" | tr -c 'A-Z_' '\n' | grep -E '^[A-Z_]+$' | grep -v '^COLLECTED_ENV$' | head -1)
    [ -n "$other_name" ] || other_name=OTHER
    for tstate in "${target_states[@]}"; do
        case "$tstate" in
            empty)     setups+=("COLLECTED_ENV=()") ;;
            oneword)   setups+=("COLLECTED_ENV=(EMO_TOKEN=abc123)") ;;
            twowords)  setups+=("COLLECTED_ENV=(EMO_TOKEN=abc123 EMO_HOME=/usr/bin)") ;;
            onenumber) setups+=("COLLECTED_ENV=(7)") ;;
        esac
    done
    for other in "${other_states[@]}"; do
        case "$other" in
            unset)   setups+=("") ;;
            empty)   setups+=("${other_name}=()") ;;
            oneword) setups+=("${other_name}=(ELEMA)") ;;
            twowords) setups+=("${other_name}=(ELEMA ELEMA2)") ;;
        esac
    done
    for setup in "${setups[@]}"; do
        {
            echo '#!/usr/bin/env bash'
            echo 'set -euo pipefail'
            [ -n "$setup" ] && echo "$setup"
            printf 'printf "%%s\\n" %s\n' "$form"
            echo 'echo __REACHED__'
        } > "$work/case.sh"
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

fail=0
while IFS= read -r form; do
    [ -n "$form" ] || continue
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
    else
        printf '  safe    %s\n' "$form"
    fi
done <<EOF
$forms
EOF

exit "$fail"
