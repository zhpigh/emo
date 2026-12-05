#!/usr/bin/env bash
# Read-only Orca worker interruption triage. This script never changes Orca state.
set -euo pipefail

usage() {
    printf '%s\n' \
        'Usage: worker-recovery.sh <dispatch-id>' \
        '       worker-recovery.sh --dispatch <dispatch-id>' \
        '' \
        'Read-only inspection of one Orca worker dispatch: print recovery evidence' \
        'plus a suggested next command. The command is never executed. Requires orca and jq.' \
        '' \
        'Options:' \
        '  --dispatch <id>  Dispatch to inspect (for example, ctx_123)' \
        '  -h, --help       Show this help' \
        '' \
        'Safety: no deletion, cleanup, retry, release, stop, send, or breaker bypass.'
}

fail_usage() {
    printf 'worker-recovery: %s\n\n' "$1" >&2
    usage >&2
    exit 2
}

valid_id() {
    [[ "$1" =~ ^[A-Za-z0-9][A-Za-z0-9_-]*$ ]]
}

dispatch=''
case "${1:-}" in
    -h|--help)
        if [[ $# -ne 1 ]]; then
            fail_usage '--help does not accept other arguments'
        fi
        usage
        exit 0
        ;;
    --dispatch)
        [[ $# -eq 2 ]] || fail_usage '--dispatch requires exactly one dispatch id'
        dispatch=$2
        ;;
    '')
        fail_usage 'a dispatch id is required'
        ;;
    -*)
        fail_usage "unknown option: $1"
        ;;
    *)
        [[ $# -eq 1 ]] || fail_usage 'expected exactly one dispatch id'
        dispatch=$1
        ;;
esac
valid_id "$dispatch" || fail_usage 'dispatch id contains unsupported characters'

for dependency in orca jq df; do
    command -v "$dependency" >/dev/null 2>&1 || {
        printf 'worker-recovery: required command not found: %s\n' "$dependency" >&2
        exit 1
    }
done

if ! show_json=$(orca orchestration worker-show --dispatch "$dispatch" --full --json); then
    printf 'worker-recovery: worker-show failed for %s\n' "$dispatch" >&2
    printf '%s\n' "$show_json" >&2
    exit 1
fi
if ! printf '%s\n' "$show_json" | jq -e '.ok == true and (.result | type == "object")' >/dev/null 2>&1; then
    printf 'worker-recovery: worker-show returned an unexpected response for %s\n' "$dispatch" >&2
    exit 1
fi

json_field() {
    printf '%s\n' "$show_json" | jq -r "$1 // \"unknown\""
}

state=$(json_field '.result.worker.state // .result.dispatch.status')
stage=$(json_field '.result.worker.stage // .result.stage.detail')
liveness=$(json_field '.result.projection.liveness.verdict // .result.liveness')
terminal_state=$(json_field '.result.projection.resource.terminalState // .result.terminalState // "none"')
task_id=$(json_field '.result.worker.taskId // .result.dispatch.taskId // .result.taskId')
run_id=$(json_field '.result.dispatch.runId // .result.runId')
workspace=$(json_field '.result.worker.worktreeId // .result.workspace')
agent=$(json_field '.result.worker.startOptions.launch.effective.agent // .result.worker.startOptions.agent // "unknown"')
last_error=$(printf '%s\n' "$show_json" | jq -r '.result.worker.lastError // .result.dispatch.lastFailure // "" | @json')

if worker_read=$(orca orchestration worker-read --dispatch "$dispatch" --source auto --limit 40 --json 2>&1); then
    worker_read_status='available'
else
    worker_read_status='unavailable'
    worker_read_error=$(printf '%s\n' "$worker_read" | jq -Rrs 'split("\n")[0] | @json')
fi

disk_row=$(df -h .)
disk_available=$(printf '%s\n' "$disk_row" | awk 'NR == 2 { print $4 }')
disk_capacity=$(printf '%s\n' "$disk_row" | awk 'NR == 2 { print $5 }')
disk_mount=$(printf '%s\n' "$disk_row" | awk 'NR == 2 { print $9 }')

printf 'dispatch: %s\n' "$dispatch"
printf 'task: %s\n' "$task_id"
printf 'run: %s\n' "$run_id"
printf 'state: %s\n' "$state"
printf 'stage: %s\n' "$stage"
printf 'liveness: %s\n' "$liveness"
printf 'terminalState: %s\n' "$terminal_state"
printf 'lastError: %s\n' "$last_error"
printf 'worker-read: %s' "$worker_read_status"
if [[ "$worker_read_status" == unavailable ]]; then
    printf ' (%s)' "$worker_read_error"
fi
printf '\n'
printf 'disk available: %s (capacity %s, mount %s; cwd %s)\n' \
    "$disk_available" "$disk_capacity" "$disk_mount" "$PWD"
printf 'mode: read-only; no recovery action was executed\n'

suggestion=''
reason='No automatic action is justified by this state; inspect the full dispatch record and ask the owner.'
if [[ "$state" == ready && "$liveness" == exited ]]; then
    suggestion=$(printf 'orca orchestration send --to dispatch:%q --subject %q --body %q' \
        "$dispatch" 'Continue interrupted task' 'Continue the original task from the last verified state; do not repeat completed work.')
    reason='Confirmed exited dispatch can continue the original task. Verify evidence before sending.'
elif [[ "$terminal_state" == reclaimable ]]; then
    suggestion=$(printf 'orca orchestration worker-release --dispatch %q' "$dispatch")
    reason='Failed start has reclaimable resources. Inspect ownership, then release before retrying.'
elif [[ "$state" == failed && "$liveness" == exited && "$terminal_state" == released ]]; then
    suggestion=$(printf 'orca orchestration worker-start --task %q --retry-of %q --worktree %q --agent %q --environment local' \
        "$task_id" "$dispatch" "$workspace" "$agent")
    reason='Retry the same Task only after its failure cause changes and the retry-chain breaker is not open.'
elif [[ "$liveness" == unverifiable || "$liveness" == unknown ]]; then
    reason='Silence or unverifiable liveness does not prove exit; do not stop, release, or retry automatically.'
elif [[ "$liveness" == live || "$state" == ready ]]; then
    reason='Worker is live or ready; do not start a duplicate. Read its evidence and use escalation if intervention is needed.'
fi
printf 'suggested next command (not executed): %s\n' "${suggestion:-none}"
printf 'reason: %s\n' "$reason"
printf 'breaker guard: one --retry-of chain permits at most three failed starts; after it opens, stop and report.\n'
if [[ "$last_error" == *ENOSPC* || "$last_error" == *"No space left on device"* ]]; then
    printf 'disk warning: ENOSPC reported; inspect df -h before any owner-approved emo-generated cache cleanup.\n'
fi
