#!/usr/bin/env bash
# Shared helpers for the scripts/dev verification harness.
#
# Runtime output may contain temporary paths and synthetic markers. It must
# never contain credential values: none of these helpers read a credential and
# print it.

timestamp_utc() {
    date -u +"%Y-%m-%dT%H:%M:%SZ"
}

# Print one citable evidence line. Callers pass key=value fields.
evidence() {
    local fields=""
    local field
    for field in "$@"; do
        fields="$fields $field"
    done
    printf '[%s]%s\n' "$(timestamp_utc)" "$fields"
}

die() {
    local code="$1"
    shift
    printf '[%s] FAIL %s\n' "$(timestamp_utc)" "$*" >&2
    exit "$code"
}

require_command() {
    local name="$1"
    command -v "$name" >/dev/null 2>&1
}

# Read an environment variable by name without logging its value.
var_value() {
    local name="$1"
    eval "printf '%s' \"\${$name:-}\""
}

var_nonempty() {
    local name="$1"
    [ -n "$(var_value "$name")" ]
}

# Resolve a binary from an explicit environment override, a --bin-dir, or PATH.
# Prints the path and returns 0, or returns 1 without printing anything.
resolve_binary() {
    local name="$1"
    local env_name="$2"
    local bin_dir="${3:-}"
    local candidate
    candidate=$(var_value "$env_name")
    if [ -n "$candidate" ]; then
        [ -x "$candidate" ] || return 1
        printf '%s\n' "$candidate"
        return 0
    fi
    if [ -n "$bin_dir" ] && [ -x "$bin_dir/$name" ]; then
        printf '%s\n' "$bin_dir/$name"
        return 0
    fi
    candidate=$(command -v "$name" 2>/dev/null || true)
    if [ -n "$candidate" ] && [ -x "$candidate" ]; then
        printf '%s\n' "$candidate"
        return 0
    fi
    return 1
}

absolute_path() {
    local path="$1"
    case "$path" in
        /*) printf '%s\n' "$path" ;;
        *)
            printf '%s/%s\n' "$(CDPATH= cd -- "$(dirname -- "$path")" && pwd)" "$(basename -- "$path")"
            ;;
    esac
}

random_hex() {
    local bytes="${1:-16}"
    if require_command openssl; then
        openssl rand -hex "$bytes"
    else
        od -An -N "$bytes" -tx1 /dev/urandom | tr -d ' \n'
    fi
}

make_marker() {
    printf 'EMO-VERIFY-%s-%s-%s\n' "$1" "$(date +%s)" "$(random_hex 8)"
}

file_mode() {
    case "$(uname -s)" in
        Darwin) stat -f '%Lp' "$1" ;;
        *) stat -c '%a' "$1" ;;
    esac
}

sha256_hex() {
    local value="$1"
    if require_command sha256sum; then
        printf '%s' "$value" | sha256sum | awk '{print $1}'
    elif require_command shasum; then
        printf '%s' "$value" | shasum -a 256 | awk '{print $1}'
    else
        printf '%s' "$value" | openssl dgst -sha256 -r | awk '{print $1}'
    fi
}

# Scan every regular file under $1 for any of the remaining literal markers.
# Regular files only: sockets, FIFOs, and symlinks are skipped. Sets
# SCAN_FILE_COUNT, SCAN_HIT_COUNT, and SCAN_HIT_PATHS.
#
# An empty marker list matches nothing. Bash 3.2 with nounset expands an
# empty array as an unbound variable, so the grep call is short-circuited on
# the pattern count instead of being guarded with the `${arr[@]+...}` form
# that run_constructed uses: here the array holds grep's arguments, and an
# empty expansion changes what grep matches rather than what it reads.
# In scan_tree and scan_file the path is the only operand left, so grep would
# take that path as its pattern, open no file, and search stdin instead; on the
# scan_tree path stdin is the find pipe, which grep consumes. scan_text has no
# path operand, so grep would be left with no pattern at all and fail with a
# usage error instead of matching.
scan_tree() {
    local root="$1"
    shift
    SCAN_FILE_COUNT=0
    SCAN_HIT_COUNT=0
    SCAN_HIT_PATHS=""
    [ -d "$root" ] || return 0
    local patterns=()
    local marker
    for marker in "$@"; do
        patterns+=(-e "$marker")
    done
    local path
    while IFS= read -r -d '' path; do
        SCAN_FILE_COUNT=$((SCAN_FILE_COUNT + 1))
        if [ "${#patterns[@]}" -gt 0 ] \
            && grep -a -q -F "${patterns[@]}" -- "$path" 2>/dev/null; then
            SCAN_HIT_COUNT=$((SCAN_HIT_COUNT + 1))
            SCAN_HIT_PATHS="${SCAN_HIT_PATHS}${path}"$'\n'
        fi
    done < <(find "$root" -type f -print0 2>/dev/null)
}

# Scan one regular file for any of the remaining literal markers. Sets
# SCAN_HIT_COUNT and SCAN_HIT_PATHS; leaves SCAN_FILE_COUNT untouched.
scan_file() {
    local label="$1"
    local path="$2"
    shift 2
    SCAN_HIT_COUNT=0
    SCAN_HIT_PATHS=""
    [ -f "$path" ] || return 0
    local patterns=()
    local marker
    for marker in "$@"; do
        patterns+=(-e "$marker")
    done
    if [ "${#patterns[@]}" -gt 0 ] \
        && grep -a -q -F "${patterns[@]}" -- "$path" 2>/dev/null; then
        SCAN_HIT_COUNT=1
        SCAN_HIT_PATHS="${SCAN_HIT_PATHS}${label}:${path}"$'\n'
    fi
}

# Scan an in-memory diagnostic string (for example CLI stdout) for markers.
scan_text() {
    local label="$1"
    local text="$2"
    shift 2
    local patterns=()
    local marker
    for marker in "$@"; do
        patterns+=(-e "$marker")
    done
    if [ "${#patterns[@]}" -gt 0 ] \
        && printf '%s' "$text" | grep -a -q -F "${patterns[@]}"; then
        SCAN_HIT_COUNT=$((SCAN_HIT_COUNT + 1))
        SCAN_HIT_PATHS="${SCAN_HIT_PATHS}${label}"$'\n'
    fi
}

start_scan_totals() {
    TOTAL_HITS=0
    TOTAL_FILES=0
    ALL_HIT_PATHS=""
    SCAN_FILE_COUNT=0
    SCAN_HIT_COUNT=0
    SCAN_HIT_PATHS=""
    SCAN_FILES_THIS_PASS=0
}

add_scan_results() {
    TOTAL_HITS=$((TOTAL_HITS + SCAN_HIT_COUNT))
    TOTAL_FILES=$((TOTAL_FILES + SCAN_FILE_COUNT))
    ALL_HIT_PATHS="${ALL_HIT_PATHS}${SCAN_HIT_PATHS}"
    SCAN_FILE_COUNT=0
    SCAN_HIT_COUNT=0
    SCAN_HIT_PATHS=""
}

# Launch a command with a constructed environment. Leading `NAME=value`
# arguments are exported into the child; the first argument that is not an
# assignment begins the command. Inherited exported variables are all removed
# first, so this has the isolation of `env -i` without putting any value into a
# process argv: the values exist only in this shell's memory and in the child's
# environment. The final step is `exec`, so call this from a context that
# already owns a process (`&`, `$(...)`, a pipeline, or `run_isolated`).
run_constructed() {
    local -a assignments=()
    local -a command=()
    local seen_command=0
    local argument name
    for argument in "$@"; do
        if [ "$seen_command" -eq 0 ] && [[ "$argument" == *=* ]]; then
            assignments+=("$argument")
        else
            seen_command=1
            command+=("$argument")
        fi
    done
    if compgen -e >/dev/null 2>&1; then
        while IFS= read -r name; do
            [ -n "$name" ] && unset "$name" 2>/dev/null || true
        done < <(compgen -e)
    else
        while IFS= read -r name; do
            [ -n "$name" ] && unset "$name" 2>/dev/null || true
        done < <(env | sed 's/=.*//')
    fi
    # Bash 3.2 with nounset requires guarding an empty array expansion. Both
    # arrays are empty whenever the caller passes no assignments or no command,
    # so the unguarded form would abort on a call the helper still accepts.
    # The guarded form yields zero words for an empty array and every element
    # otherwise, which is the construct verify-channel.sh uses for
    # COLLECTED_ENV.
    for argument in ${assignments[@]+"${assignments[@]}"}; do
        export "$argument"
    done
    # `exec` with no arguments is a silent no-op that returns 0 on bash 3.2, so
    # `set -e` does not catch an empty command. The call then returns to the
    # caller instead of replacing the process: the assignments exported above
    # stay in the caller's shell, and the inherited exported variables this
    # function unset stay unset there too. Callers must always pass a command.
    exec ${command[@]+"${command[@]}"}
}

# Synchronous form for callers that must keep running afterwards.
run_isolated() {
    ( run_constructed "$@" )
}

# Stop a child process with TERM, then KILL after the grace period. Returns 0
# on a clean exit and 1 when it had to be killed.
stop_pid() {
    local pid="$1"
    local grace="${2:-10}"
    local waited=0
    kill -TERM "$pid" 2>/dev/null || return 0
    while kill -0 "$pid" 2>/dev/null; do
        waited=$((waited + 1))
        if [ "$waited" -ge "$grace" ]; then
            kill -KILL "$pid" 2>/dev/null || true
            sleep 1
            wait "$pid" 2>/dev/null || true
            return 1
        fi
        sleep 1
    done
    wait "$pid" 2>/dev/null || true
    return 0
}
