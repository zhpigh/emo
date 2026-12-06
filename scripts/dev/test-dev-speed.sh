#!/usr/bin/env bash
# Offline: Bash exports fixture commands to the collector's child shell.
set -euo pipefail

git() {
    [[ $* == 'rev-parse --verify HEAD' ]] || return 2
    printf '%s\n' aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
}
gh() {
    if [[ $1 == pr && $2 == view ]]; then
        [[ $# == 9 && $3 == 91 && $4 == --repo && $5 == example/emo && $6 == --json \
            && $7 == statusCheckRollup && $8 == --jq ]] || return 2
        jq -nc '{statusCheckRollup:[
            {detailsUrl:"https://github.com/example/emo/actions/runs/4/job/1"},
            {detailsUrl:"https://greptile.com/"}]}' \
            | jq -c "$9"
        return
    fi
    [[ $# -ge 6 && $1 == api && $2 == --method && $3 == GET ]] || return 2
    local endpoint filter
    if [[ $4 == --paginate ]]; then
        [[ $# == 7 && $6 == --jq ]] || return 2
        endpoint=$5
        filter=$7
    else
        [[ $# == 6 && $5 == --jq ]] || return 2
        endpoint=$4
        filter=$6
    fi
    local head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
    local sha=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
    case $endpoint in
        "repos/example/emo/commits/$head")
            [[ ${FAIL_HEAD_OWNERSHIP:-0} != 1 ]] || exit 3
            jq -nc --arg sha "$head" '{sha:$sha}' | jq -r "$filter"
            ;;
        'search/issues?q='*'&per_page=100')
            if [[ -n ${SEARCH_SEQUENCE_FD:-} ]]; then
                local response
                IFS= read -r response <&"$SEARCH_SEQUENCE_FD" || return 2
                printf '%s\n' "$response" | jq -c "$filter"
                return
            fi
            if [[ ${EMPTY_SEARCH:-0} == 1 ]]; then
                jq -nc '{total_count:0,incomplete_results:false,items:[]}' | jq -c "$filter"
            elif [[ ${DUPLICATE_SEARCH:-0} == 1 ]]; then
                jq -nc '{total_count:2,incomplete_results:false,items:[{number:91},{number:91}]}' | jq -c "$filter"
            elif [[ ${FAIL_SEARCH_COUNT:-0} == 1 ]]; then
                jq -nc '{total_count:2,incomplete_results:false,items:[{number:91}]}' | jq -c "$filter"
            elif [[ ${INCOMPLETE_SEARCH:-0} == 1 ]]; then
                jq -nc '{total_count:1,incomplete_results:true,items:[{number:91}]}' | jq -c "$filter"
            else
                jq -nc '{total_count:1,incomplete_results:false,items:[{number:91}]}' | jq -c "$filter"
            fi
            ;;
        'repos/example/emo/pulls/91')
            if [[ ${INVALID_PR_LIFECYCLE:-0} == 1 ]]; then
                jq -nc --arg sha "$sha" '{number:91, created_at:"2026-12-01T12:00:00Z",
                    merged_at:"2026-12-01T11:00:00Z", head:{sha:$sha}, user:{id:42}}' | jq -c "$filter"
            else
                jq -nc --arg sha "$sha" '{number:91, created_at:"2026-12-01T10:00:00Z",
                    merged_at:"2026-12-01T11:00:00Z", head:{sha:$sha}, user:{id:42}, body:"SYNTHETIC_CANARY"}' \
                    | jq -c "$filter"
            fi
            ;;
        'repos/example/emo/pulls/91/commits?per_page=100')
            if [[ ${FAIL_COMMIT_CAP:-0} == 1 ]]; then
                jq -nr '[range(0;250) | {parents:[{}], commit:{author:{date:"2026-12-01T09:45:00Z"}}}]' \
                    | jq -c "$filter"
            else
                jq -nr '[{parents:[{}], commit:{author:{date:"2026-12-01T09:45:00Z"}}},
                    {parents:[{}, {}], commit:{author:{date:"2026-12-01T10:45:00Z"}}}]' | jq -c "$filter"
            fi
            ;;
        'repos/example/emo/pulls/91/reviews?per_page=100')
            [[ ${FAIL_REVIEWS:-0} != 1 ]] || exit 3
            [[ $filter != *'42'* ]] || { printf 'Author ID leaked into gh argv\n' >&2; return 2; }
            if [[ ${MISSING_REVIEW_TIMESTAMP:-0} == 1 ]]; then
                jq -nc '[{user:{id:2,type:"User"}, state:"CHANGES_REQUESTED"}]' | jq -c "$filter"
            elif [[ ${MALFORMED_REVIEW_TIMESTAMP:-0} == 1 ]]; then
                jq -nc '[{user:{id:2,type:"User"}, submitted_at:"not-a-date", state:"CHANGES_REQUESTED"}]' | jq -c "$filter"
            elif [[ ${LATER_CHANGE_REQUEST:-0} == 1 ]]; then
                jq -nc '[
                    {user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED"},
                    {user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:55:00Z", state:"CHANGES_REQUESTED"}]' | jq -c "$filter"
            else
                jq -nc '[
                    {user:{id:42,type:"User"}, submitted_at:"2026-12-01T10:01:00Z", state:"COMMENTED"},
                    {user:{id:1,type:"Bot"}, submitted_at:"2026-12-01T10:02:00Z", state:"COMMENTED"},
                    {user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:15:00Z", state:"COMMENTED", body:"SYNTHETIC_CANARY"},
                    {user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED"}]' \
                    | jq -c "$filter"
            fi
            ;;
        "repos/example/emo/actions/workflows/ci.yml/runs?event=pull_request&head_sha=$sha&per_page=100")
            jq -nc --arg sha "$sha" '{workflow_runs:[
                {id:1, head_sha:"stale", status:"completed", run_attempt:1, created_at:"2026-12-01T10:01:00Z", updated_at:"2026-12-01T10:05:00Z", pull_requests:[{number:91}]},
                {id:2, head_sha:$sha, status:"completed", run_attempt:2, created_at:"2026-12-01T10:02:00Z", updated_at:"2026-12-01T10:06:00Z", pull_requests:[{number:91}]},
                {id:3, head_sha:$sha, status:"in_progress", run_attempt:1, created_at:"2026-12-01T10:03:00Z", updated_at:"2026-12-01T10:07:00Z", pull_requests:[{number:91}]},
                {id:4, head_sha:$sha, status:"completed", run_attempt:1, created_at:"2026-12-01T10:04:00Z", updated_at:"2026-12-01T10:07:00Z", pull_requests:[]},
                {id:5, head_sha:$sha, status:"completed", run_attempt:1, created_at:"2026-12-01T10:03:30Z", updated_at:"2026-12-01T10:06:30Z", pull_requests:[{number:92}]},
                {id:6, head_sha:$sha, status:"completed", run_attempt:1, created_at:"2026-12-01T10:03:45Z", updated_at:"2026-12-01T10:06:45Z", pull_requests:[]}]}' \
                | jq -c "$filter"
            ;;
        *) printf 'Unexpected fixture endpoint: %s\n' "$endpoint" >&2; exit 2 ;;
    esac
}
export -f git gh

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
collector=$script_dir/collect-dev-speed.sh
roster=$script_dir/../../docs/engineering/dev-speed-pilot.json
window=(example/emo 2026-12-01T00:00:00Z 2026-12-02T00:00:00Z)

jq -e '
    def utc: type == "string" and test("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$")
        and (. as $s | try ((fromdateiso8601 | todateiso8601) == $s) catch false);
    .schema == "emo.dev-speed-pilot-roster/v1"
    and .pilot.target_size == 5
    and .pilot.enrolled_record_fields == ["enrollment_order", "number", "enrolled_at", "scope_class"]
    and (.pilot.evaluation_status | IN("not_started", "in_progress", "complete"))
    and (if .pilot.evaluation_status == "not_started" then (.enrolled | length) == 0 else true end)
    and (if .pilot.evaluation_status == "in_progress" then (.enrolled | length) >= 1 else true end)
    and (if .pilot.evaluation_status == "complete" then (.enrolled | length) == 5 else true end)
    and (.enrolled | type == "array" and length <= 5)
    and all(.enrolled[];
        type == "object" and keys == ["enrolled_at", "enrollment_order", "number", "scope_class"]
        and (.enrollment_order | type == "number" and . > 0 and floor == .)
        and (.number | type == "number" and . > 0 and floor == .)
        and (.enrolled_at | utc) and (.scope_class | IN("docs", "code", "security_ci")))
    and ((.enrolled | map(.enrollment_order)) as $orders
        | $orders == [range(1; ($orders | length) + 1)])
    and ((.enrolled | map(.enrolled_at)) as $times
        | $times == ($times | sort))
    and ((.enrolled | map(.number)) as $numbers | ($numbers | length) == ($numbers | unique | length))
' "$roster" >/dev/null

# The malformed number-1 row is unrelated to this cohort and must be ignored.
report=$(jq -n '[
    {number:1, requested_at:"not-a-date", unexpected:true},
    {number:91, enrollment_order:1, enrolled_at:"2026-12-01T09:00:00Z", scope_class:"code",
     requested_at:"2026-12-01T09:00:00Z", spec_ready_at:"2026-12-01T09:10:00Z",
     queued_at:"2026-12-01T09:10:00Z", dispatch_at:"2026-12-01T09:15:00Z", worker_started_at:"2026-12-01T09:20:00Z", first_handoff_at:"2026-12-01T10:00:00Z",
     review_started_at:"2026-12-01T10:05:00Z", first_review_pass:false, rework_rounds:1,
     base_sync_count:0, base_sync_equivalence:true, base_sync_evidence:[],
     reviewed_at:"2026-12-01T10:10:00Z", fix_ready_at:"2026-12-01T10:40:00Z",
     ready_to_merge_at:"2026-12-01T10:50:00Z", defect_categories:["correctness"],
     ci_observations:[{run_id:4,job_id:1,head_sha:"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",conclusion:"success"}],
     ci_flake_observations:[],
     blocked:[{start:"2026-12-01T10:25:00Z", end:"2026-12-01T10:26:00Z"}]}]' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}")
[[ $report != *SYNTHETIC_CANARY* && $report != *author_id* ]]
printf '%s\n' "$report" | jq -e '
    .schema == "emo.dev-speed-baseline/v1" and .cohort.merged_pr_count == 1
    and .summary.throughput_merged_prs_per_utc_day == 1
    and .summary.rework == {classified:1, requested_changes:1, rate:1}
    and .prs[0].ci_run_id == 4 and .prs[0].number == 91
    and .summary.metrics.ready_to_merge_time_seconds == {sample_size:1,p50_seconds:3000,p90_seconds:3000}
    and .prs[0].pilot == {enrollment_order:1, enrolled_at:"2026-12-01T09:00:00Z", scope_class:"code",
        dispatch_at:"2026-12-01T09:15:00Z", worker_started_at:"2026-12-01T09:20:00Z",
        first_handoff_at:"2026-12-01T10:00:00Z", review_started_at:"2026-12-01T10:05:00Z",
        first_review_pass:false, rework_rounds:1, base_sync_count:0, base_sync_equivalence:true,
        base_sync_evidence:[], reviewed_at:"2026-12-01T10:10:00Z", fix_ready_at:"2026-12-01T10:40:00Z",
        ready_to_merge_at:"2026-12-01T10:50:00Z", defect_categories:["correctness"],
        ci_observations:[{run_id:4,job_id:1,head_sha:"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",conclusion:"success"}],
        ci_flake_observations:[]}
    and .prs[0].metrics == {
        request_to_spec_seconds:600, worker_queue_wait_seconds:600, implementation_time_seconds:2400,
        first_review_latency_seconds:600, fix_latency_seconds:1200, ci_wait_seconds:180,
        ready_to_merge_time_seconds:3000, merge_lead_time_seconds:3600, rework:true,
        blocked_time_seconds:60, commit_span_proxy_seconds:0
    }' >/dev/null

"$collector" "${window[@]}" | jq -e '
    .prs[0].pilot == {} and .summary.metrics.ready_to_merge_time_seconds.sample_size == 0
    and (.prs[0].metrics |
    .request_to_spec_seconds == null and .fix_latency_seconds == null and .blocked_time_seconds == null
    and .ready_to_merge_time_seconds == null and .merge_lead_time_seconds == 3600
    and .first_review_latency_seconds == 900)' >/dev/null
EMPTY_SEARCH=1 "$collector" example/emo 2026-11-01T00:00:00Z 2026-11-02T00:00:00Z \
    | jq -e '.cohort.merged_pr_count == 0 and .summary.throughput_merged_prs_per_utc_day == 0' >/dev/null

expect_failure() {
    local label=$1
    shift
    local output
    if output=$("$@" 2>/dev/null); then
        printf 'Collector accepted %s\n' "$label" >&2
        exit 1
    fi
    [[ -z $output ]]
}
event_json() {
    jq -nc --argjson event "$1" '[$event + {number:91}]'
}
expect_event_failure() {
    local label=$1 event=$2 output
    if output=$(event_json "$event" \
        | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" 2>/dev/null); then
        printf 'Collector accepted %s\n' "$label" >&2
        exit 1
    fi
    [[ -z $output ]]
}
expect_failure 'a failed metadata request' env FAIL_REVIEWS=1 "$collector" "${window[@]}"
expect_failure 'a missing review timestamp' env MISSING_REVIEW_TIMESTAMP=1 "$collector" "${window[@]}"
expect_failure 'a malformed review timestamp' env MALFORMED_REVIEW_TIMESTAMP=1 "$collector" "${window[@]}"
expect_failure 'the GitHub 250-commit cap' env FAIL_COMMIT_CAP=1 "$collector" "${window[@]}"
expect_failure 'an unverified local HEAD' env FAIL_HEAD_OWNERSHIP=1 "$collector" "${window[@]}"
expect_failure 'an incomplete merged-PR search' env FAIL_SEARCH_COUNT=1 "$collector" "${window[@]}"
expect_failure 'an incomplete-search response' env INCOMPLETE_SEARCH=1 "$collector" "${window[@]}"
expect_failure 'duplicate merged-PR search results' env DUPLICATE_SEARCH=1 "$collector" "${window[@]}"
exec 4< <(printf '%s\n' \
    '{"total_count":1,"incomplete_results":false,"items":[{"number":91}]}' \
    '{"total_count":1,"incomplete_results":false,"items":[{"number":92}]}' \
    '{"total_count":1,"incomplete_results":false,"items":[{"number":91}]}')
if output=$(SEARCH_SEQUENCE_FD=4 "$collector" "${window[@]}" 2>&1); then
    printf 'Collector accepted an unstable merged-PR search\n' >&2
    exit 1
fi
[[ $output == *'Merged-PR search did not stabilize after 3 passes'* && $output != *'"schema"'* ]]
exec 4<&-
expect_failure 'an invalid PR lifecycle' env INVALID_PR_LIFECYCLE=1 "$collector" "${window[@]}"

if "$collector" example/emo 2026-02-30T00:00:00Z 2026-12-02T00:00:00Z >/dev/null 2>&1; then
    printf 'Collector accepted an invalid UTC date\n' >&2
    exit 1
fi
if printf '%s\n' '[{"number":91,"blocked":[{"start":"2026-12-01T10:00:00Z","end":"2026-12-01T10:30:00Z"},{"start":"2026-12-01T10:20:00Z","end":"2026-12-01T10:40:00Z"}]}]' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" >/dev/null 2>&1; then
    printf 'Collector accepted overlapping blocked intervals\n' >&2
    exit 1
fi
for invalid in \
    '{"requested_at":"2026-12-01T10:00:00Z","spec_ready_at":"2026-12-01T09:00:00Z"}' \
    '{"enrolled_at":"2026-12-01T09:16:00Z","dispatch_at":"2026-12-01T09:15:00Z"}' \
    '{"spec_ready_at":"2026-12-01T09:11:00Z","queued_at":"2026-12-01T09:10:00Z"}' \
    '{"queued_at":"2026-12-01T09:16:00Z","dispatch_at":"2026-12-01T09:15:00Z"}' \
    '{"dispatch_at":"2026-12-01T09:21:00Z","worker_started_at":"2026-12-01T09:20:00Z"}' \
    '{"worker_started_at":"2026-12-01T09:20:00Z","first_handoff_at":"2026-12-01T09:19:00Z"}' \
    '{"first_handoff_at":"2026-12-01T10:06:00Z","review_started_at":"2026-12-01T10:05:00Z"}' \
    '{"review_started_at":"2026-12-01T10:11:00Z","reviewed_at":"2026-12-01T10:10:00Z"}' \
    '{"first_handoff_at":"2026-12-01T10:11:00Z","reviewed_at":"2026-12-01T10:10:00Z"}' \
    '{"reviewed_at":"2026-12-01T10:11:00Z","fix_requested_at":"2026-12-01T10:10:00Z"}' \
    '{"fix_requested_at":"2026-12-01T10:11:00Z","fix_ready_at":"2026-12-01T10:10:00Z"}' \
    '{"first_handoff_at":"2026-12-01T10:51:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    '{"review_started_at":"2026-12-01T10:51:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    '{"reviewed_at":"2026-12-01T10:51:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    '{"reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:51:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    '{"fix_ready_at":"2026-12-01T10:51:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}'; do
    expect_event_failure "reversed lifecycle ordering: $invalid" "$invalid"
done
# A GitHub change request after a ready timestamp invalidates that stale ready
# state when no verified fix handoff and later final ready timestamp exist.
expect_event_failure 'GitHub change request after stale ready timestamp' \
    '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","ready_to_merge_at":"2026-12-01T10:10:00Z"}'
# Readiness must account for the latest request, not only the first one used for
# fix latency; an earlier handoff cannot clear a later change request.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:40:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    | LATER_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" 2>/dev/null); then
    printf 'Collector accepted a ready timestamp predating the latest GitHub change request\n' >&2
    exit 1
fi
[[ -z $output ]]
# Local and authoritative GitHub change-request evidence must identify the same
# first request; neither source may be silently preferred.
expect_event_failure 'contradictory local and GitHub change-request evidence' \
    '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:25:00Z","fix_ready_at":"2026-12-01T10:40:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}'
# A verified handoff followed by a later final ready timestamp is valid. The
# stored ready timestamp is the re-ready observation, never the stale 10:10 one.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","ready_to_merge_at":"2026-12-01T10:40:00Z"}' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" \
    | jq -e '.prs[0].metrics.fix_latency_seconds == 600
        and .prs[0].metrics.ready_to_merge_time_seconds == 2400' >/dev/null; then
    printf 'Collector rejected a verified fix handoff and later re-ready timestamp\n' >&2
    exit 1
fi
if printf '%s\n' '[{"number":91,"worker_started_at":"2026-12-01T09:20:00Z","first_handoff_at":"2026-12-01T11:30:00Z"}]' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" >/dev/null 2>&1; then
    printf 'Collector accepted lifecycle events after merge\n' >&2
    exit 1
fi
if printf '%s\n' '[{"number":91,"worker_started_at":"2026-12-01T09:20:00Z","first_handoff_at":"2026-12-01T10:00:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_ready_at":"2026-12-01T10:10:00Z"}]' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" >/dev/null 2>&1; then
    printf 'Collector accepted a fix handoff before the first change request\n' >&2
    exit 1
fi
for invalid in \
    '{"first_review_pass":"yes"}' \
    '{"rework_rounds":-1}' \
    '{"base_sync_count":1.5}' \
    '{"base_sync_equivalence":null}' \
    '{"enrollment_order":0}' \
    '{"scope_class":"other"}' \
    '{"dispatch_at":"not-a-date"}' \
    '{"defect_categories":["correctness","correctness"]}' \
    '{"ci_flake_observations":[{"run_id":4,"job_id":1,"observed_at":"not-a-date","category":"retry"}]}' \
    '{"base_sync_count":1,"base_sync_equivalence":true,"base_sync_evidence":[]}' \
    '{"first_handoff_at":"2026-12-01T10:00:00Z","ready_to_merge_at":"2026-12-01T09:59:59Z"}' \
    '{"ready_to_merge_at":"2026-12-01T11:00:01Z"}' \
    '{"keep_revert_disposition":"unknown"}'; do
    expect_event_failure "invalid pilot metadata: $invalid" "$invalid"
done
if ! printf '%s\n' '[{"number":91,"first_handoff_at":"2026-12-01T10:00:00Z"}]' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" \
    | jq -e '(.prs[0].pilot | has("ready_to_merge_at") | not) and .prs[0].metrics.ready_to_merge_time_seconds == null' >/dev/null; then
    printf 'Collector did not preserve missing ready-to-merge evidence\n' >&2
    exit 1
fi
# Unknown base-sync history stays omitted; it must not become zero or false.
if ! event_json '{"enrollment_order":1}' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" \
    | jq -e '.prs[0].pilot == {enrollment_order:1}' >/dev/null; then
    printf 'Collector did not preserve missing base-sync history\n' >&2
    exit 1
fi
# A known count is a complete-history assertion and requires the matching
# evidence array and aggregate equivalence, including the vacuous zero case.
for invalid in \
    '{"base_sync_count":1}' \
    '{"base_sync_count":1,"base_sync_equivalence":true}' \
    '{"base_sync_count":1,"base_sync_evidence":[{"base_sha":"cccccccccccccccccccccccccccccccccccccccc","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","old_patch_id":"stable","new_patch_id":"stable","equivalent":true,"conflict":false}]}' \
    '{"base_sync_count":0}' \
    '{"base_sync_count":0,"base_sync_equivalence":true}' \
    '{"base_sync_count":0,"base_sync_evidence":[]}' \
    '{"base_sync_count":0,"base_sync_equivalence":false,"base_sync_evidence":[]}' \
    '{"base_sync_evidence":[]}' \
    '{"base_sync_equivalence":true}' \
    '{"base_sync_evidence":[],"base_sync_equivalence":true}'; do
    expect_event_failure "incomplete base-sync history: $invalid" "$invalid"
done
# Equivalent patch IDs without targeted review evidence must not claim equivalence.
if ! printf '%s\n' '[{"number":91,"base_sync_count":1,"base_sync_equivalence":false,"base_sync_evidence":[{"base_sha":"cccccccccccccccccccccccccccccccccccccccc","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","old_patch_id":"stable","new_patch_id":"stable","equivalent":true,"conflict":false}]}]' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" \
    | jq -e '.prs[0].pilot.base_sync_evidence[0] | (has("review_sha") | not) and .conflict == false' >/dev/null; then
    printf 'Collector did not preserve missing targeted-review evidence\n' >&2
    exit 1
fi
# Complete targeted-review evidence supports aggregate equivalence.
if ! event_json '{"base_sync_count":1,"base_sync_equivalence":true,"base_sync_evidence":[{"base_sha":"cccccccccccccccccccccccccccccccccccccccc","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","old_patch_id":"stable","new_patch_id":"stable","equivalent":true,"conflict":false,"review_sha":"dddddddddddddddddddddddddddddddddddddddd"}]}' \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" \
    | jq -e '.prs[0].pilot.base_sync_equivalence == true
        and .prs[0].pilot.base_sync_evidence[0].review_sha == "dddddddddddddddddddddddddddddddddddddddd"' >/dev/null; then
    printf 'Collector rejected complete targeted base-sync review evidence\n' >&2
    exit 1
fi
# Positive counts require distinct canonical sync identities. Outcome metadata
# cannot turn a repeated base/head/patch identity into a second sync.
sync_one='{"base_sha":"cccccccccccccccccccccccccccccccccccccccc","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","old_patch_id":"stable-one","new_patch_id":"stable-one","equivalent":true,"conflict":false,"review_sha":"dddddddddddddddddddddddddddddddddddddddd"}'
sync_two='{"base_sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","head_sha":"ffffffffffffffffffffffffffffffffffffffff","old_patch_id":"stable-two","new_patch_id":"stable-two","equivalent":true,"conflict":false,"review_sha":"dddddddddddddddddddddddddddddddddddddddd"}'
two_sync_event=$(jq -nc --argjson one "$sync_one" --argjson two "$sync_two" \
    '{base_sync_count:2,base_sync_equivalence:true,base_sync_evidence:[$one,$two]}')
if ! event_json "$two_sync_event" \
    | bash -c 'exec 3<&0; exec "$@" /dev/fd/3' bash "$collector" "${window[@]}" \
    | jq -e '.prs[0].pilot.base_sync_count == 2
        and (.prs[0].pilot.base_sync_evidence | length) == 2
        and .prs[0].pilot.base_sync_equivalence == true' >/dev/null; then
    printf 'Collector rejected two distinct complete base-sync records\n' >&2
    exit 1
fi
expect_event_failure 'the same base-sync record duplicated' \
    "$(jq -nc --argjson sync "$sync_one" '{base_sync_count:2,base_sync_equivalence:true,base_sync_evidence:[$sync,$sync]}')"
expect_event_failure 'base-sync count greater than unique evidence' \
    "$(jq -nc --argjson sync "$sync_one" '{base_sync_count:2,base_sync_equivalence:true,base_sync_evidence:[$sync]}')"
expect_event_failure 'base-sync count less than unique evidence' \
    "$(jq -nc --argjson one "$sync_one" --argjson two "$sync_two" '{base_sync_count:1,base_sync_equivalence:true,base_sync_evidence:[$one,$two]}')"
expect_event_failure 'partial base-sync evidence' \
    "$(jq -nc --argjson sync "$sync_one" '$sync | del(.new_patch_id) | {base_sync_count:1,base_sync_equivalence:true,base_sync_evidence:[.]}')"
expect_event_failure 'contradictory base-sync equivalence evidence' \
    "$(jq -nc --argjson one "$sync_one" --argjson two "$sync_two" '$two | .old_patch_id="changed" | .new_patch_id="changed-again" | .equivalent=false | {base_sync_count:2,base_sync_equivalence:true,base_sync_evidence:[$one,.]}')"
expect_event_failure 'contradictory metadata for one base-sync identity' \
    "$(jq -nc --argjson sync "$sync_one" '$sync | .conflict=true | {base_sync_count:2,base_sync_equivalence:true,base_sync_evidence:[$sync,.]}')"
for invalid in \
    '{"base_sync_count":1,"base_sync_equivalence":true,"base_sync_evidence":[{"base_sha":"cccccccccccccccccccccccccccccccccccccccc","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","old_patch_id":"stable","new_patch_id":"stable","equivalent":true,"conflict":false}]}' \
    '{"base_sync_count":1,"base_sync_equivalence":true,"base_sync_evidence":[{"base_sha":"cccccccccccccccccccccccccccccccccccccccc","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","old_patch_id":"stable","new_patch_id":"changed","equivalent":true,"conflict":true,"review_sha":"dddddddddddddddddddddddddddddddddddddddd"}]}' \
    '{"base_sync_count":1,"base_sync_equivalence":false,"base_sync_evidence":[{"base_sha":"cccccccccccccccccccccccccccccccccccccccc","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","old_patch_id":"stable","new_patch_id":"stable","equivalent":true,"conflict":false,"review_sha":"dddddddddddddddddddddddddddddddddddddddd"}]}'; do
    expect_event_failure "invalid base-sync evidence: $invalid" "$invalid"
done
printf 'development-speed collector offline test: PASS\n'
