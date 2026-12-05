#!/usr/bin/env bash
# Read-only Orca worker interruption triage. This script never changes Orca state.
set -euo pipefail

usage() {
    printf '%s\n' \
        'Usage: worker-recovery.sh <dispatch-id>' \
        '       worker-recovery.sh --dispatch <dispatch-id>' \
        '' \
        'Read-only inspection of one Orca worker dispatch: print recovery evidence' \
        'and, when justified, a next command. Retry commands are never generated.' \
        'Suggested commands are never executed. Requires orca and jq.' \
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
        fail_usage 'unknown option'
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

if ! show_json=$(orca orchestration worker-show --dispatch "$dispatch" --full --json 2>/dev/null); then
    printf 'worker-recovery: worker-show failed for %s\n' "$dispatch" >&2
    exit 1
fi
if ! facts=$(printf '%s\n' "$show_json" | jq -ser --arg dispatch "$dispatch" '
    def safe_label: if type == "string" and test("^[A-Za-z0-9][A-Za-z0-9_.-]*\\z") then . else "unknown" end;
    if length != 1 or (.[0].ok != true or (.[0].result | type) != "object") then
        error("unexpected response")
    else .[0].result end
    | (.worker // {}) as $worker
    | (.dispatch // {}) as $d
    | (.projection.resource // {}) as $resource
    | ($d.hostScope // {}) as $host
    | ($d.failureCount | if type == "number" and . >= 0 and floor == . then
        if . >= 3 then "open" else "below-limit" end
      else "unknown" end) as $breaker
    | [
        (($worker.state // $d.status) | safe_label),
        (($worker.stage // .stage.detail) | safe_label),
        ((.projection.liveness.verdict // .liveness) | safe_label),
        (($resource.terminalState // .terminalState // "none") | safe_label),
        (($worker.taskId // $d.taskId // .taskId) | safe_label),
        (($d.runId // .runId) | safe_label),
        ($host.kind | safe_label),
        ($host.hostId | safe_label),
        ($d.failureCount | if $breaker == "unknown" then "unknown" else tostring end),
        (if ($d | has("retryOfDispatchId")) and $d.retryOfDispatchId == null then "none"
         else ($d.retryOfDispatchId | safe_label) end),
        $breaker,
        (if ([ $worker.lastError, $d.lastFailure ] | any(type == "string" and
             test("\\bENOSPC\\b|No space left on device"; "i"))) then "ENOSPC"
         elif $worker.lastError != null or $d.lastFailure != null then "reported (details withheld)"
         else "none" end),
        (($d.status == "failed" and ($d.completedAt | type == "string" and length > 0) and
          $resource.ownerDispatchId == $dispatch) | tostring)
    ] | @tsv' 2>/dev/null); then
    printf 'worker-recovery: worker-show returned an unexpected response for %s\n' "$dispatch" >&2
    exit 1
fi
unset show_json
IFS=$'\t' read -r state stage liveness terminal_state task_id run_id host_kind host_id \
    failure_count retry_of breaker failure_kind settled_owner <<<"$facts"

# Only the exit status is needed. Never retain or print transcript or service-error text.
if orca orchestration worker-read --dispatch "$dispatch" --source auto --limit 1 --json >/dev/null 2>&1; then
    worker_read_status='available'
else
    worker_read_status='unavailable'
fi

# POSIX format drops macOS inode columns and keeps the mount in the final column.
# Preserve the whole mount path, including spaces. This is the CLI host's cwd,
# not necessarily the filesystem on which the worker ran.
if disk_row=$(LC_ALL=C df -Pk . 2>/dev/null) && disk_summary=$(printf '%s\n' "$disk_row" | awk '
    NR == 2 && $4 ~ /^[0-9]+$/ && $5 ~ /^[0-9]+%$/ && NF >= 6 {
        available = $4; capacity = $5
        for (i = 1; i <= 5; i++) sub(/^[[:space:]]*[^[:space:]]+/, "")
        sub(/^[[:space:]]+/, "")
        printf "%s KiB (capacity %s, mount %s)", available, capacity, $0
        found = 1
    }
    END { if (!found) exit 1 }'); then
    printf 'disk available (CLI cwd): %s\n' "$disk_summary"
else
    printf 'disk available (CLI cwd): unavailable\n'
fi

printf 'dispatch: %s\n' "$dispatch"
printf 'task: %s\n' "$task_id"
printf 'run: %s\n' "$run_id"
printf 'state: %s\n' "$state"
printf 'stage: %s\n' "$stage"
printf 'liveness: %s\n' "$liveness"
printf 'terminalState: %s\n' "$terminal_state"
printf 'hostScope: kind=%s hostId=%s\n' "$host_kind" "$host_id"
printf 'failureCount: %s\n' "$failure_count"
printf 'retryOfDispatchId: %s\n' "$retry_of"
printf 'retry-chain breaker: %s\n' "$breaker"
printf 'lastError: %s\n' "$failure_kind"
printf 'worker-read: %s\n' "$worker_read_status"
printf 'mode: read-only; no recovery action was executed\n'

suggestion=''
reason='No action is justified by this state; inspect the dispatch record and report uncertainty.'
if [[ "$liveness" == live ]]; then
    reason='Worker is live; do not release or duplicate it. Use escalation if intervention is needed.'
elif [[ "$liveness" != exited ]]; then
    reason='Silence or unverified liveness does not prove exit; do not stop, release, or retry.'
elif [[ "$state" == ready ]]; then
    if [[ "$worker_read_status" == available && "$terminal_state" != reclaimable ]]; then
        suggestion=$(printf 'orca orchestration send --to dispatch:%q --subject %q --body %q' \
            "$dispatch" 'Continue interrupted task' 'Continue the original task from the last verified state; do not repeat completed work.')
        reason='Confirmed exited assignment; review its recent evidence before sending a continuation.'
    else
        reason='Ready assignment has unavailable or conflicting evidence; use escalation, not release or retry.'
    fi
elif [[ "$state" == failed && "$breaker" == open ]]; then
    reason='Stop and report: the retry-chain breaker is open.'
elif [[ "$state" == failed && "$terminal_state" == reclaimable ]]; then
    # Only known startup stages qualify; a failed task report is not a failed start.
    if [[ "$settled_owner" == true && "$host_kind" == local && "$host_id" == local ]] &&
        [[ "$stage" == terminal_create || "$stage" == dispatch_input ]]; then
        suggestion=$(printf 'orca orchestration worker-release --dispatch %q' "$dispatch")
        reason='Settled failed start owns reclaimable resources. Verify ownership again before releasing.'
    else
        reason='Stop and report: a settled, locally owned failed start was not verified for release.'
    fi
elif [[ "$state" == failed && "$terminal_state" == released ]]; then
    # A single snapshot cannot prove the failure cause changed or this is the
    # newest attempt. Neither a low failure count nor free space here proves it.
    reason='Stop and report: coordinator must verify the cause changed, the newest attempt and the breaker, and the original host/worktree/agent before retrying the same Task.'
fi
printf 'suggested next command (not executed): %s\n' "${suggestion:-none}"
printf 'reason: %s\n' "$reason"
printf 'breaker guard: one --retry-of chain permits at most three failed starts; after it opens, stop and report.\n'
if [[ "$failure_kind" == ENOSPC ]]; then
    printf 'disk warning: ENOSPC reported; check space on the failing host and filesystem before any owner-approved emo-generated cache cleanup.\n'
fi
