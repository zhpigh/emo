#!/usr/bin/env bash
# Hermetic contract tests for the read-only recovery helper.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
helper="$root/scripts/dev/worker-recovery.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"
export ORCA_CALL_LOG="$tmp/orca-calls"
export ORCA_FIXTURE="$tmp/fixture.json"
export ORCA_SHOW_EXIT=0 ORCA_READ_EXIT=0 DF_LAYOUT=gnu
export PATH="$tmp/bin:$PATH"

cat >"$tmp/bin/orca" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"$ORCA_CALL_LOG"
case "$*" in
    'orchestration worker-show --dispatch ctx_test --full --json')
        cat "$ORCA_FIXTURE"
        if [[ "$ORCA_SHOW_EXIT" != 0 ]]; then
            printf '%s\n' 'authorization: Bearer TEST_SHOW_STDERR' >&2
        fi
        exit "$ORCA_SHOW_EXIT"
        ;;
    'orchestration worker-read --dispatch ctx_test --source auto --limit 1 --json')
        printf '%s\n' '{"diagnostic":"token=TEST_READ_STDOUT"}'
        printf '%s\n' 'password=TEST_READ_STDERR' >&2
        exit "$ORCA_READ_EXIT"
        ;;
    *) exit 90 ;;
esac
MOCK

cat >"$tmp/bin/df" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
[[ "$*" == '-Pk .' && "$LC_ALL" == C ]]
case "$DF_LAYOUT" in
    gnu)
        printf '%s\n' 'Filesystem     1024-blocks Used Available Capacity Mounted on' \
            '/dev/sda1          1024000 1000   1023000       1% /work'
        ;;
    overfull)
        printf '%s\n' 'Filesystem     1024-blocks Used Available Capacity Mounted on' \
            '/dev/sda1          1024000 1026000   -2048     101% /work'
        ;;
    macos)
        printf '%s\n' 'Filesystem   1024-blocks      Used Available Capacity  Mounted on' \
            '/dev/disk3s1   482797652 433316188  23386604    95%    /Volumes/Build Cache'
        ;;
    unavailable) exit 1 ;;
    *) exit 90 ;;
esac
MOCK
chmod +x "$tmp/bin/orca" "$tmp/bin/df"

cat >"$tmp/base.json" <<'FIXTURE'
{"ok":true,"result":{
    "dispatch":{"taskId":"task_test","runId":"run_test","status":"failed",
                "completedAt":"2026-12-05T13:00:00Z","hostScope":{"kind":"local","hostId":"local"},
                "failureCount":1,"retryOfDispatchId":null},
    "worker":{"state":"failed","stage":"terminal_create"},
    "projection":{"liveness":{"verdict":"exited"},
                  "resource":{"ownerDispatchId":"ctx_test","terminalState":"reclaimable"}}
}}
FIXTURE

fixture() {
    jq "$1" "$tmp/base.json" >"$ORCA_FIXTURE"
}

no_command() {
    grep -Fxq 'suggested next command (not executed): none' "$tmp/output"
}

check_sanitized() {
    if grep -Eq 'TEST_[A-Z_]+|^unexpected service error' "$tmp/output" "$tmp/error"; then
        printf '%s\n' 'recovery output contains raw diagnostics' >&2
        exit 1
    fi
}

inspect() {
    fixture "$1"
    : >"$ORCA_CALL_LOG"
    "$helper" --dispatch ctx_test >"$tmp/output" 2>"$tmp/error"
    printf '%s\n' \
        'orchestration worker-show --dispatch ctx_test --full --json' \
        'orchestration worker-read --dispatch ctx_test --source auto --limit 1 --json' >"$tmp/expected-calls"
    diff -u "$tmp/expected-calls" "$ORCA_CALL_LOG"
    check_sanitized
}

argument_failure() {
    expected=$1
    shift
    actual=0
    "$helper" "$@" >"$tmp/output" 2>"$tmp/error" || actual=$?
    [[ "$actual" == "$expected" ]]
    [[ ! -s "$tmp/output" ]]
    check_sanitized
}

missing_orca_failure() {
    local no_orca_bin="$tmp/no-orca-bin"
    local command_name actual=0
    mkdir -p "$no_orca_bin"
    for command_name in bash jq awk; do
        ln -s "$(command -v "$command_name")" "$no_orca_bin/$command_name"
    done
    ln -s "$tmp/bin/df" "$no_orca_bin/df"

    PATH="$no_orca_bin" /bin/bash "$helper" ctx_test >"$tmp/output" 2>"$tmp/error" || actual=$?
    [[ "$actual" == 1 ]]
    grep -Fxq 'disk available (CLI cwd): 1023000 KiB (capacity 1%, mount /work)' "$tmp/output"
    grep -Fxq 'worker-recovery: required command not found: orca' "$tmp/error"
    [[ ! -e "$ORCA_CALL_LOG" ]]
    check_sanitized
}

command_failure() {
    : >"$ORCA_CALL_LOG"
    actual=0
    "$helper" ctx_test >"$tmp/output" 2>"$tmp/error" || actual=$?
    [[ "$actual" == 1 ]]
    [[ $(<"$ORCA_CALL_LOG") == 'orchestration worker-show --dispatch ctx_test --full --json' ]]
    grep -Fxq 'disk available (CLI cwd): 1023000 KiB (capacity 1%, mount /work)' "$tmp/output"
    grep -Fxq 'suggested next command (not executed): none' "$tmp/output"
    grep -Fq 'do not clean or delete anything without explicit owner approval' "$tmp/output"
    check_sanitized
}

"$helper" --help >"$tmp/help"
grep -qi 'read-only' "$tmp/help"
argument_failure 2
argument_failure 2 --dispatch
argument_failure 2 --TEST_UNKNOWN_OPTION
argument_failure 2 --dispatch 'ctx_bad;echo nope'
argument_failure 2 ctx_test extra
argument_failure 2 --dispatch ctx_test extra
argument_failure 2 --help extra
[[ ! -e "$ORCA_CALL_LOG" ]]
missing_orca_failure

ORCA_READ_EXIT=1 inspect '
    .result.worker.lastError = "token=TEST_LAST_ERROR: startup failed" |
    .result.dispatch.lastFailure = "ENOSPC password=TEST_LAST_FAILURE" |
    .result.projection.liveness.verdict = "unverifiable" |
    .result.projection.resource.terminalState = "none"'
grep -Fxq 'dispatch: ctx_test' "$tmp/output"
grep -Fxq 'task: task_test' "$tmp/output"
grep -Fxq 'run: run_test' "$tmp/output"
grep -Fxq 'worker state: failed' "$tmp/output"
grep -Fxq 'dispatch status: failed' "$tmp/output"
grep -Fxq 'liveness: unverifiable' "$tmp/output"
grep -Fxq 'terminalState: none' "$tmp/output"
grep -Fxq 'error category: ENOSPC' "$tmp/output"
grep -Fxq 'worker-read: unavailable' "$tmp/output"
grep -Fxq 'disk available (CLI cwd): 1023000 KiB (capacity 1%, mount /work)' "$tmp/output"
grep -Fq 'disk warning: ENOSPC reported; check the failing host and filesystem' "$tmp/output"
grep -Fq 'do not clean or delete anything without explicit owner approval' "$tmp/output"
grep -Fxq 'mode: read-only; no recovery action was executed' "$tmp/output"
no_command

DF_LAYOUT=macos inspect '.result.worker.lastError = "token=TEST_LAST_ERROR"'
grep -Fxq 'disk available (CLI cwd): 23386604 KiB (capacity 95%, mount /Volumes/Build Cache)' "$tmp/output"
grep -Fxq 'error category: reported (details withheld)' "$tmp/output"
grep -Fq 'disk warning: reported (details withheld) reported; check the failing host and filesystem' "$tmp/output"
grep -Fxq 'worker-read: available' "$tmp/output"
grep -Fxq 'suggested next command (not executed): orca orchestration worker-release --dispatch ctx_test' "$tmp/output"

DF_LAYOUT=overfull ORCA_READ_EXIT=1 inspect '
    .result.dispatch.lastFailure = "device full" |
    .result.projection.liveness.verdict = "unverifiable" |
    .result.projection.resource.terminalState = "none"'
grep -Fxq 'disk available (CLI cwd): -2048 KiB (capacity 101%, mount /work)' "$tmp/output"
grep -Fq 'disk warning: reported (details withheld) reported; check the failing host and filesystem' "$tmp/output"
no_command

DF_LAYOUT=unavailable inspect '.result.projection.liveness.verdict = "unverifiable"'
grep -Fxq 'disk available (CLI cwd): unavailable' "$tmp/output"
no_command

inspect '.result.dispatch.lastFailure = "token=TEST_HOST_TOKEN hostFault on host-7" |
    .result.projection.resource.terminalState = "none"'
grep -Fxq 'error category: hostFault' "$tmp/output"
grep -Fq 'disk warning: hostFault reported; check the failing host and filesystem' "$tmp/output"
grep -Fq 'do not clean or delete anything without explicit owner approval' "$tmp/output"
no_command

inspect '.result.projection.attention.categories = ["hostFault", "TEST_CATEGORY_SECRET"] |
    .result.projection.resource.terminalState = "none"'
grep -Fxq 'error category: hostFault' "$tmp/output"
grep -Fq 'disk warning: hostFault reported; check the failing host and filesystem' "$tmp/output"
no_command

inspect '.result.worker.state = "ready" | .result.dispatch.status = "dispatched" |
    .result.projection.resource.terminalState = "released" |
    del(.result.worker.lastError, .result.dispatch.lastFailure) |
    .result.dispatch.completedAt = null |
    .result.projection.attention = {}'
grep -Fq 'suggested next command (not executed): orca orchestration send --to dispatch:ctx_test ' "$tmp/output"
ORCA_READ_EXIT=1 inspect '.result.worker.state = "ready" | .result.dispatch.status = "dispatched" |
    .result.projection.resource.terminalState = "released" |
    del(.result.worker.lastError, .result.dispatch.lastFailure) |
    .result.dispatch.completedAt = null |
    .result.projection.attention = {}'
no_command

for change in \
    '.result.worker.state = "ready" | .result.projection.liveness.verdict = "live"' \
    '.result.worker.state = "ready"' \
    '.result.worker.state = "ready" | .result.dispatch.status = "failed" | .result.projection.resource.terminalState = "released"' \
    '.result.projection.liveness.verdict = "live"' \
    '.result.projection.liveness.verdict = "future_unknown_verdict"' \
    'del(.result.dispatch.completedAt)' \
    '.result.dispatch.status = "dispatched"' \
    '.result.projection.resource.ownerDispatchId = "ctx_other"' \
    '.result.worker.stage = "settled"' \
    '.result.dispatch.hostScope = {kind:"remote", hostId:"paired-2"}' \
    '.result.dispatch.failureCount = 3'; do
    inspect "$change"
    no_command
done

inspect '.result.projection.resource.terminalState = "released"'
grep -Fxq 'hostScope: kind=local hostId=local' "$tmp/output"
grep -Fxq 'failureCount: 1' "$tmp/output"
grep -Fxq 'retryOfDispatchId: none' "$tmp/output"
grep -Fxq 'retry-chain breaker: below-limit' "$tmp/output"
grep -Fq 'coordinator must verify the cause changed' "$tmp/output"
no_command

inspect '.result.projection.resource.terminalState = "released" |
    .result.dispatch.retryOfDispatchId = "ctx_previous" |
    .result.dispatch.hostScope = {kind:"remote", hostId:"paired-2"} |
    .result.worker.lastError = "ENOSPC token=TEST_LAST_ERROR"'
grep -Fxq 'hostScope: kind=remote hostId=paired-2' "$tmp/output"
grep -Fxq 'retryOfDispatchId: ctx_previous' "$tmp/output"
no_command

inspect '.result.projection.resource.terminalState = "released" | .result.dispatch.failureCount = 3'
grep -Fxq 'retry-chain breaker: open' "$tmp/output"
grep -Fq 'Stop and report: the retry-chain breaker is open.' "$tmp/output"
no_command

inspect '.result.projection.resource.terminalState = "released" |
    del(.result.dispatch.hostScope, .result.dispatch.retryOfDispatchId) |
    .result.dispatch.failureCount = "3"'
grep -Fxq 'hostScope: kind=unknown hostId=unknown' "$tmp/output"
grep -Fxq 'failureCount: unknown' "$tmp/output"
grep -Fxq 'retryOfDispatchId: unknown' "$tmp/output"
grep -Fxq 'retry-chain breaker: unknown' "$tmp/output"
no_command

show_failure() {
    command_failure
    grep -Fxq 'worker-recovery: worker-show failed for ctx_test' "$tmp/error"
}

printf '%s\n' '{"ok":false,"error":"token=TEST_SHOW_STDOUT"}' >"$ORCA_FIXTURE"
ORCA_SHOW_EXIT=1 show_failure
command_failure
grep -Fxq 'worker-recovery: worker-show returned an unexpected response for ctx_test' "$tmp/error"
printf '%s\n' 'unexpected service error token=TEST_MALFORMED_JSON' >"$ORCA_FIXTURE"
command_failure
grep -Fxq 'worker-recovery: worker-show returned an unexpected response for ctx_test' "$tmp/error"

printf 'worker recovery helper tests passed\n'
