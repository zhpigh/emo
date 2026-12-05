#!/usr/bin/env bash
# Offline: Bash exports fixture commands to the collector's child shell.
set -euo pipefail

git() {
    [[ $* == 'rev-parse --verify HEAD' ]] || return 2
    printf '%s\n' aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
}
gh() {
    [[ $# == 7 && $1 == api && $2 == --method && $3 == GET && $4 == --paginate && $6 == --jq ]] || return 2
    local sha=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
    case $5 in
        'repos/example/emo/pulls?state=closed&per_page=100')
            jq -nc --arg sha "$sha" '[
                {number:91, created_at:"2026-12-01T10:00:00Z", merged_at:"2026-12-01T11:00:00Z", head:{sha:$sha}, user:{id:42}, body:"SYNTHETIC_CANARY"},
                {number:92, created_at:"2026-12-01T10:00:00Z", merged_at:"2026-12-02T00:00:00Z", head:{sha:$sha}, user:{id:42}},
                {number:93, merged_at:null}] | .[]' | jq -cs "$7"
            ;;
        'repos/example/emo/pulls/91/commits?per_page=100')
            jq -nr '[{parents:[{}], commit:{author:{date:"2026-12-01T09:45:00Z"}}},
                {parents:[{}, {}], commit:{author:{date:"2026-12-01T10:45:00Z"}}}] | '"$7"
            ;;
        'repos/example/emo/pulls/91/reviews?per_page=100')
            [[ ${FAIL_REVIEWS:-0} != 1 ]] || exit 3
            jq -nc '[
                {user:{id:42,type:"User"}, submitted_at:"2026-12-01T10:01:00Z", state:"COMMENTED"},
                {user:{id:1,type:"Bot"}, submitted_at:"2026-12-01T10:02:00Z", state:"COMMENTED"},
                {user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:15:00Z", state:"COMMENTED", body:"SYNTHETIC_CANARY"},
                {user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED"}] | '"$7"
            ;;
        "repos/example/emo/actions/workflows/ci.yml/runs?event=pull_request&head_sha=$sha&per_page=100")
            jq -nc --arg sha "$sha" '{workflow_runs:[
                {id:1, head_sha:"stale", status:"completed", run_attempt:1, created_at:"2026-12-01T10:01:00Z", updated_at:"2026-12-01T10:05:00Z"},
                {id:2, head_sha:$sha, status:"completed", run_attempt:2, created_at:"2026-12-01T10:02:00Z", updated_at:"2026-12-01T10:06:00Z"},
                {id:3, head_sha:$sha, status:"in_progress", run_attempt:1, created_at:"2026-12-01T10:03:00Z", updated_at:"2026-12-01T10:07:00Z"},
                {id:4, head_sha:$sha, status:"completed", run_attempt:1, created_at:"2026-12-01T10:04:00Z", updated_at:"2026-12-01T10:07:00Z"}]} | '"$7"
            ;;
        *) printf 'Unexpected fixture endpoint: %s\n' "$5" >&2; exit 2 ;;
    esac
}
export -f git gh

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
collector=$script_dir/collect-dev-speed.sh
window=(example/emo 2026-12-01T00:00:00Z 2026-12-02T00:00:00Z)

report=$(jq -n '[{number:91, requested_at:"2026-12-01T09:00:00Z", spec_ready_at:"2026-12-01T09:10:00Z",
    queued_at:"2026-12-01T09:10:00Z", worker_started_at:"2026-12-01T09:20:00Z", first_handoff_at:"2026-12-01T10:00:00Z",
    reviewed_at:"2026-12-01T10:10:00Z", fix_ready_at:"2026-12-01T10:40:00Z",
    blocked:[{start:"2026-12-01T10:25:00Z", end:"2026-12-01T10:26:00Z"}]}]' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}")
[[ $report != *SYNTHETIC_CANARY* && $report != *author_id* ]]
printf '%s\n' "$report" | jq -e '
    .schema == "emo.dev-speed-baseline/v1" and .cohort.merged_pr_count == 1
    and .summary.throughput_merged_prs_per_utc_day == 1
    and .summary.rework == {classified:1, requested_changes:1, rate:1}
    and .prs[0].ci_run_id == 4 and .prs[0].number == 91
    and .prs[0].metrics == {
        request_to_spec_seconds:600, worker_queue_wait_seconds:600, implementation_time_seconds:2400,
        first_review_latency_seconds:600, fix_latency_seconds:1200, ci_wait_seconds:180,
        merge_lead_time_seconds:3600, rework:true, blocked_time_seconds:60, commit_span_proxy_seconds:0
    }' >/dev/null

"$collector" "${window[@]}" | jq -e '.prs[0].metrics |
    .request_to_spec_seconds == null and .fix_latency_seconds == null and .blocked_time_seconds == null
    and .first_review_latency_seconds == 900' >/dev/null
"$collector" example/emo 2026-11-01T00:00:00Z 2026-11-02T00:00:00Z \
    | jq -e '.cohort.merged_pr_count == 0 and .summary.throughput_merged_prs_per_utc_day == 0' >/dev/null
if output=$(FAIL_REVIEWS=1 "$collector" "${window[@]}" 2>/dev/null); then
    printf 'Collector accepted a failed metadata request\n' >&2
    exit 1
fi
[[ -z $output ]]
if "$collector" example/emo 2026-02-30T00:00:00Z 2026-12-02T00:00:00Z >/dev/null 2>&1; then
    printf 'Collector accepted an invalid UTC date\n' >&2
    exit 1
fi
if printf '%s\n' '[{"number":91,"blocked":[{"start":"2026-12-01T10:00:00Z","end":"2026-12-01T10:30:00Z"},{"start":"2026-12-01T10:20:00Z","end":"2026-12-01T10:40:00Z"}]}]' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" >/dev/null 2>&1; then
    printf 'Collector accepted overlapping blocked intervals\n' >&2
    exit 1
fi
printf 'development-speed collector offline test: PASS\n'
