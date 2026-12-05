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
export PATH="$tmp/bin:$PATH"

printf '%s\n' \
    '#!/usr/bin/env bash' \
    'set -euo pipefail' \
    'printf "%s\n" "$*" >>"$ORCA_CALL_LOG"' \
    'if [[ "$*" == "orchestration worker-show --dispatch ctx_test --full --json" ]]; then' \
    '    cat "$ORCA_FIXTURE"' \
    '    exit 0' \
    'fi' \
    'if [[ "$*" == "orchestration worker-read --dispatch ctx_test --source auto --limit 40 --json" ]]; then' \
    '    printf "%s\n" "{\"ok\":false,\"error\":\"worker_never_started\"}"' \
    '    exit 1' \
    'fi' \
    'printf "unexpected mutating or unsupported command: %s\n" "$*" >&2' \
    'exit 90' >"$tmp/bin/orca"
chmod +x "$tmp/bin/orca"

printf '%s\n' '{"ok":true,"result":{"dispatch":{"taskId":"task_test","runId":"run_test","status":"failed"},"worker":{"state":"failed","stage":"worktree_create","taskId":"task_test","lastError":"never started: ENOSPC: No space left on device","worktreeId":"id:test-workspace","startOptions":{"launch":{"effective":{"agent":"claude"}}}},"projection":{"liveness":{"verdict":"unverifiable"},"resource":{"terminalState":"none"}}}}' >"$tmp/fixture.json"

"$helper" --help >"$tmp/help"
grep -qi 'read-only' "$tmp/help"
[[ ! -e "$ORCA_CALL_LOG" ]]

if "$helper" >"$tmp/missing-out" 2>"$tmp/missing-err"; then
    printf 'expected missing dispatch to fail\n' >&2
    exit 1
fi
[[ ! -e "$ORCA_CALL_LOG" ]]
if "$helper" --dispatch 'ctx_bad;echo nope' >"$tmp/bad-out" 2>"$tmp/bad-err"; then
    printf 'expected unsafe dispatch to fail\n' >&2
    exit 1
fi
[[ ! -e "$ORCA_CALL_LOG" ]]

"$helper" --dispatch ctx_test >"$tmp/output"
grep -qx 'dispatch: ctx_test' "$tmp/output"
grep -qx 'task: task_test' "$tmp/output"
grep -qx 'state: failed' "$tmp/output"
grep -qx 'liveness: unverifiable' "$tmp/output"
grep -qx 'terminalState: none' "$tmp/output"
grep -q 'lastError: .*ENOSPC' "$tmp/output"
grep -q 'worker-read: unavailable' "$tmp/output"
grep -q '^disk available: ' "$tmp/output"
grep -q '^disk warning: ENOSPC reported' "$tmp/output"
grep -q '^suggested next command (not executed): none$' "$tmp/output"
grep -q '^mode: read-only; no recovery action was executed$' "$tmp/output"
[[ $(wc -l <"$ORCA_CALL_LOG") -eq 2 ]]
grep -qx 'orchestration worker-show --dispatch ctx_test --full --json' "$ORCA_CALL_LOG"
grep -qx 'orchestration worker-read --dispatch ctx_test --source auto --limit 40 --json' "$ORCA_CALL_LOG"

printf '%s\n' '{"ok":true,"result":{"dispatch":{"taskId":"task_test","runId":"run_test","status":"ready"},"worker":{"state":"ready","stage":"input_accepted","taskId":"task_test","worktreeId":"id:test-workspace","startOptions":{"launch":{"effective":{"agent":"claude"}}}},"projection":{"liveness":{"verdict":"exited"},"resource":{"terminalState":"released"}}}}' >"$tmp/fixture.json"
: >"$ORCA_CALL_LOG"
"$helper" ctx_test >"$tmp/continued"
grep -qx 'state: ready' "$tmp/continued"
grep -qx 'liveness: exited' "$tmp/continued"
grep -q '^suggested next command (not executed): orca orchestration send --to dispatch:ctx_test ' "$tmp/continued"
[[ $(wc -l <"$ORCA_CALL_LOG") -eq 2 ]]

printf '%s\n' '{"ok":true,"result":{"dispatch":{"taskId":"task_test","runId":"run_test","status":"failed"},"worker":{"state":"failed","stage":"terminal_create","taskId":"task_test","lastError":"start failed","worktreeId":"id:test-workspace","startOptions":{"launch":{"effective":{"agent":"claude"}}}},"projection":{"liveness":{"verdict":"exited"},"resource":{"terminalState":"reclaimable"}}}}' >"$tmp/fixture.json"
: >"$ORCA_CALL_LOG"
"$helper" ctx_test >"$tmp/reclaimable"
grep -qx 'terminalState: reclaimable' "$tmp/reclaimable"
grep -qx 'suggested next command (not executed): orca orchestration worker-release --dispatch ctx_test' "$tmp/reclaimable"
[[ $(wc -l <"$ORCA_CALL_LOG") -eq 2 ]]

printf '%s\n' '{"ok":true,"result":{"dispatch":{"taskId":"task_test","runId":"run_test","status":"failed"},"worker":{"state":"failed","stage":"worktree_create","taskId":"task_test","lastError":"start failed","worktreeId":"id:test-workspace","startOptions":{"launch":{"effective":{"agent":"claude"}}}},"projection":{"liveness":{"verdict":"exited"},"resource":{"terminalState":"released"}}}}' >"$tmp/fixture.json"
: >"$ORCA_CALL_LOG"
"$helper" ctx_test >"$tmp/retry"
grep -q '^suggested next command (not executed): orca orchestration worker-start --task task_test --retry-of ctx_test --worktree id:test-workspace --agent claude --environment local$' "$tmp/retry"
[[ $(wc -l <"$ORCA_CALL_LOG") -eq 2 ]]

printf 'worker recovery helper tests passed\n'
