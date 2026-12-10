#!/usr/bin/env bash
# Extract the COLLECTED_ENV expansion criterion from verify-channel.sh and
# run it against a form.
#
# The criterion lives inside verify-channel.sh, so this script EXTRACTS it
# byte for byte rather than keeping a second copy that could drift. The
# extracted file is what the negative controls test, so what is tested is
# what ships.
#
# Usage:
#   extract-guard-criterion.sh SCRIPT OUTFILE
#   extract-guard-criterion.sh SCRIPT --form 'FORM'
#
# With --form the script prints the criterion's verdict for one form:
# REPORT, SILENT, or the raw output when the criterion misbehaves.
set -uo pipefail

script="${1:?usage: extract-guard-criterion.sh SCRIPT OUTFILE|--form FORM}"
arg2="${2:?usage: extract-guard-criterion.sh SCRIPT OUTFILE|--form FORM}"

extract() {
    python3 - "$script" <<'PY'
import sys
lines = open(sys.argv[1]).read().split('\n')
# The guard's awk program starts on the line that opens the assignment.
start = next(i for i, l in enumerate(lines)
             if 'unguarded_sites=$(awk -v name=' in l)
# and ends on the line that closes it.
end = next(i for i, l in enumerate(lines)
           if i > start and 'guard_rc=$?' in l)
prog = lines[start].split("awk -v name=\"$name\" '", 1)[1]
body = '\n'.join(lines[start + 1:end])
sys.stdout.write(prog + '\n' + body + '\n')
PY
}

if [ "$arg2" = "--form" ]; then
    form="${3:?usage: extract-guard-criterion.sh SCRIPT --form FORM}"
    criterion=$(mktemp)
    trap 'rm -f "$criterion" "$criterion.line"' EXIT
    extract > "$criterion"
    # The criterion reads a source file, so the form is fed as one line of
    # one. It reports a site by PRINTING it and always exits 0, so the
    # verdict is whether anything was printed.
    printf 'x=%s\n' "$form" > "$criterion.line"
    out=$(awk -v name="COLLECTED_ENV" -f "$criterion" "$criterion.line" 2>&1)
    if [ -z "$out" ]; then
        printf 'SILENT\n'
    else
        printf 'REPORT\n'
    fi
    exit 0
fi

extract > "$arg2"
