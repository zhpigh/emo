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
            elif [[ ${BROADER_SEARCH:-0} == 1 ]]; then
                jq -nc '{total_count:2,incomplete_results:false,items:[{number:91},{number:92}]}' | jq -c "$filter"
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
            local pr_state=closed
            [[ ${OPEN_ENROLLED:-0} != 1 ]] || pr_state=open
            if [[ ${INVALID_PR_LIFECYCLE:-0} == 1 ]]; then
                jq -nc --arg sha "$sha" --arg state "$pr_state" '{number:91, state:$state,
                    created_at:"2026-12-01T12:00:00Z", merged_at:"2026-12-01T11:00:00Z",
                    head:{sha:$sha}, user:{id:42}}' | jq -c "$filter"
            elif [[ -n ${BOUNDARY_MERGED_AT:-} ]]; then
                # A PR merged exactly at a cohort boundary. GitHub's inclusive
                # search bound returns it, and the half-open cohort decides
                # membership. The creation time precedes every boundary so the
                # PR lifecycle stays valid.
                jq -nc --arg sha "$sha" --arg state "$pr_state" --arg merged_at "$BOUNDARY_MERGED_AT" \
                    '{number:91, state:$state, created_at:"2025-12-31T23:00:00Z", merged_at:$merged_at,
                    head:{sha:$sha}, user:{id:42}}' | jq -c "$filter"
            else
                jq -nc --arg sha "$sha" --arg state "$pr_state" \
                    --argjson number "${PR_NUMBER_OVERRIDE:-91}" \
                    --arg merged_at "${INVALID_MERGED_AT:-2026-12-01T11:00:00Z}" \
                    '{number:$number, state:$state, created_at:"2026-12-01T10:00:00Z", merged_at:$merged_at,
                    head:{sha:$sha}, user:{id:42}, body:"SYNTHETIC_CANARY"}' \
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
            if [[ -n ${BOUNDARY_MERGED_AT:-} ]]; then
                # The boundary PR merges before the usual review timeline.
                jq -nc '[]' | jq -c "$filter"
            elif [[ -n ${MALFORMED_REVIEW_AUTHOR:-} ]]; then
                jq -nc --argjson review "$MALFORMED_REVIEW_AUTHOR" '[$review]' | jq -c "$filter"
            elif [[ ${MISSING_REVIEW_TIMESTAMP:-0} == 1 ]]; then
                jq -nc '[{id:104,user:{id:2,type:"User"}, state:"CHANGES_REQUESTED"}]' | jq -c "$filter"
            elif [[ ${MALFORMED_REVIEW_TIMESTAMP:-0} == 1 ]]; then
                jq -nc '[{id:104,user:{id:2,type:"User"}, submitted_at:"not-a-date", state:"CHANGES_REQUESTED"}]' | jq -c "$filter"
            elif [[ ${NO_REVIEWS:-0} == 1 ]]; then
                jq -nc '[]' | jq -c "$filter"
            elif [[ ${PENDING_REVIEW:-0} == 1 ]]; then
                # An ordinary pending GitHub review carries no submitted_at.
                jq -nc --arg sha "$sha" '[
                    {id:100,user:{id:2,type:"User"}, submitted_at:null, state:"PENDING", commit_id:$sha},
                    {id:101,user:{id:42,type:"User"}, submitted_at:"2026-12-01T10:01:00Z", state:"COMMENTED", commit_id:$sha},
                    {id:102,user:{id:1,type:"Bot"}, submitted_at:"2026-12-01T10:02:00Z", state:"COMMENTED", commit_id:$sha},
                    {id:103,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:15:00Z", state:"COMMENTED", commit_id:$sha},
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:$sha},
                    {id:105,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:45:00Z", state:"APPROVED", commit_id:$sha}]' \
                    | jq -c "$filter"
            elif [[ ${PENDING_REVIEW_TIMESTAMP:-0} == 1 ]]; then
                # A pending review that carries a submitted timestamp
                # contradicts the pending contract: it must fail the whole
                # evidence instead of being excluded while metrics continue.
                jq -nc --arg sha "$sha" '[
                    {id:100,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:05:00Z", state:"PENDING", commit_id:$sha},
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:$sha},
                    {id:105,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:45:00Z", state:"APPROVED", commit_id:$sha}]' \
                    | jq -c "$filter"
            elif [[ ${NO_CHANGE_REQUEST_REVIEWS:-0} == 1 ]]; then
                jq -nc --arg sha "$sha" \
                    '[{id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:15:00Z", state:"APPROVED", commit_id:$sha}]' \
                    | jq -c "$filter"
            elif [[ ${LATER_CHANGE_REQUEST:-0} == 1 ]]; then
                # The first request is answered by the first candidate; the
                # later request is bound to the pre-fix commit and answered by a
                # later handoff, then the exact head is approved.
                jq -nc --arg sha "$sha" \
                    --arg approval_at "${LATER_CHANGE_REQUEST_APPROVAL_AT:-2026-12-01T10:58:00Z}" '[
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:106,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:55:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:107,user:{id:2,type:"User"}, submitted_at:$approval_at, state:"APPROVED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ ${SIMULTANEOUS_CHANGE_REQUEST:-0} == 1 ]]; then
                # Two independent change requests at the same instant. Their
                # stable review IDs keep them two distinct requests, so each
                # one needs its own handoff.
                jq -nc --arg sha "$sha" '[
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:106,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:107,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:45:00Z", state:"APPROVED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ ${DUPLICATE_REVIEW_ID:-0} == 1 ]]; then
                # Two different change requests carrying the SAME stable review
                # ID. The ID is the matching key between a request and the
                # handoff that answers it, so a repeated ID makes two distinct
                # requests look like one and lets a single handoff stand in
                # for both. The reviewer layer must reject the duplicate
                # identity rather than resolve it by guessing.
                jq -nc --arg sha "$sha" '[
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:40:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:107,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:45:00Z", state:"APPROVED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ ${DUPLICATE_REVIEW_ID_COMMENTS:-0} == 1 ]]; then
                # Two different reviews carrying the SAME stable review ID.
                # Uniqueness is a property of the whole review history, not
                # only of the change requests.
                jq -nc --arg sha "$sha" '[
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:10:00Z", state:"COMMENTED", commit_id:$sha},
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:11:00Z", state:"COMMENTED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ ${NULL_REVIEW_ID:-0} == 1 ]]; then
                # A review without a stable ID. It carries no identity, so it
                # can never be matched to the handoff that answers it, and it
                # is rejected rather than kept as an unusable row.
                jq -nc --arg sha "$sha" '[
                    {id:null,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:10:00Z", state:"COMMENTED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ ${UNANSWERED_CHANGE_REQUEST:-0} == 1 ]]; then
                # Three change requests, but only the first two are handed
                # back. The third request is never answered, so a later
                # request's handoff must not be allowed to cover it: without an
                # enforced one-handoff-per-request rule, the last-handoff
                # boundary would stop implying that every request was
                # answered, and an incomplete fix lifecycle would look
                # complete.
                jq -nc --arg sha "$sha" '[
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:106,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:30:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:108,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:55:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:107,user:{id:2,type:"User"}, submitted_at:"2026-12-01T11:00:00Z", state:"APPROVED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ ${REDUNDANT_HANDOFF:-0} == 1 ]]; then
                # One request but two handoffs. A redundant handoff is
                # unresolvable evidence about the fix lifecycle and must not
                # be accepted as a normal one-to-one match.
                jq -nc --arg sha "$sha" '[
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:107,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:45:00Z", state:"APPROVED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ ${SIMULTANEOUS_LATER_REQUESTS:-0} == 1 ]]; then
                # Two later change requests that share an instant. Their stable
                # review IDs keep them two distinct requests, and the request
                # order between them is decided by that ID, so the ledger may
                # hand them back in the opposite order. The handoff order must
                # still follow the request order.
                jq -nc --arg sha "$sha" '[
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:106,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:30:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:108,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:30:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:107,user:{id:2,type:"User"}, submitted_at:"2026-12-01T11:00:00Z", state:"APPROVED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ ${REVIEW_ID_AGAINST_TIME:-0} == 1 ]]; then
                # Two later change requests whose stable review IDs run AGAINST
                # their request times. The request order is decided by request
                # time, so this ledger is written in DESCENDING review-ID
                # order, which is the correct handoff order for this history.
                # The review ID is the handoff's identity, so the ledger check
                # must not also require the IDs to be listed in ascending
                # order: that would reject a legitimate lifecycle.
                jq -nc --arg sha "$sha" '[
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:108,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:30:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:106,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:55:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:107,user:{id:2,type:"User"}, submitted_at:"2026-12-01T11:00:00Z", state:"APPROVED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ -n ${APPROVED_REVIEW_AT:-} ]]; then
                jq -nc --arg at "$APPROVED_REVIEW_AT" --arg sha "$sha" \
                    '[{id:104,user:{id:2,type:"User"}, submitted_at:$at, state:"APPROVED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ ${NULL_COMMIT_APPROVAL:-0} == 1 ]]; then
                # An approval GitHub could not bind to a commit. It can never
                # qualify as exact-head evidence.
                jq -nc --arg at "${APPROVED_REVIEW_AT:-2026-12-01T10:35:00Z}" \
                    '[{id:104,user:{id:2,type:"User"}, submitted_at:$at, state:"APPROVED", commit_id:null}]' | jq -c "$filter"
            elif [[ -n ${STALE_HEAD_REVIEW_AT:-} ]]; then
                # A review bound to an earlier commit than the final head.
                jq -nc --arg at "$STALE_HEAD_REVIEW_AT" \
                    '[{id:104,user:{id:2,type:"User"}, submitted_at:$at, state:"APPROVED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"}]' \
                    | jq -c "$filter"
            elif [[ ${OUT_OF_ORDER_REVIEWS:-0} == 1 ]]; then
                # The review history arrives in an order that is NOT its time
                # order: the later change request is listed before the earlier
                # one. GitHub's list order is not a contract, so a guard that
                # decided "the first" or "the last" request or review from a
                # list position would pick the wrong one here.
                jq -nc --arg sha "$sha" '[
                    {id:106,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:55:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:107,user:{id:2,type:"User"}, submitted_at:"2026-12-01T11:00:00Z", state:"APPROVED", commit_id:$sha}]' | jq -c "$filter"
            elif [[ ${OUT_OF_ORDER_APPROVAL:-0} == 1 ]]; then
                # The same unsorted history, but the approval is stale: it
                # predates the later change request. A guard that takes the
                # "last request" from a list position would see the earlier
                # request and accept this stale approval.
                jq -nc --arg sha "$sha" '[
                    {id:106,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:55:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:"cccccccccccccccccccccccccccccccccccccccc"},
                    {id:107,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:40:00Z", state:"APPROVED", commit_id:$sha}]' | jq -c "$filter"
            else
                # The default review history: an independent comment, an
                # independent change request, and a fresh independent approval
                # bound to the exact final head.
                jq -nc --arg sha "$sha" --arg approval_at "${READY_APPROVAL_AT:-2026-12-01T10:45:00Z}" '[
                    {id:101,user:{id:42,type:"User"}, submitted_at:"2026-12-01T10:01:00Z", state:"COMMENTED", commit_id:$sha},
                    {id:102,user:{id:1,type:"Bot"}, submitted_at:"2026-12-01T10:02:00Z", state:"COMMENTED", commit_id:$sha},
                    {id:103,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:15:00Z", state:"COMMENTED", body:"SYNTHETIC_CANARY", commit_id:$sha},
                    {id:104,user:{id:2,type:"User"}, submitted_at:"2026-12-01T10:20:00Z", state:"CHANGES_REQUESTED", commit_id:$sha},
                    {id:105,user:{id:2,type:"User"}, submitted_at:$approval_at, state:"APPROVED", commit_id:$sha}]' \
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
checked_in_roster=$script_dir/../../docs/engineering/dev-speed-pilot.json
window=(example/emo 2026-12-01T00:00:00Z 2026-12-02T00:00:00Z)

jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$checked_in_roster" >/dev/null

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fixture_roster=$tmp/roster.json
jq '.pilot.evaluation_status = "in_progress"
    | .enrolled = [{enrollment_order:1, number:91,
        enrolled_at:"2026-12-01T09:00:00Z", scope_class:"code"}]' \
    "$checked_in_roster" > "$fixture_roster"

report=$(jq -n '[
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
    | bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster")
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
    (.prs[0] | has("pilot") | not)
    and .pilot_roster.enrolled_count == 0 and .pilot_roster.still_open_enrolled_numbers == null
    and .summary.metrics.ready_to_merge_time_seconds.sample_size == 0
    and (.prs[0].metrics |
    .request_to_spec_seconds == null and .fix_latency_seconds == null and .blocked_time_seconds == null
    and .ready_to_merge_time_seconds == null and .merge_lead_time_seconds == 3600
    and .first_review_latency_seconds == 900)' >/dev/null
# With an enrolled roster but no ledger, enrollment still comes from the single
# source of truth and all unmeasured lifecycle endpoints remain absent.
"$collector" "${window[@]}" /dev/null "$fixture_roster" | jq -e '
    .prs[0].pilot == {enrollment_order:1, enrolled_at:"2026-12-01T09:00:00Z", scope_class:"code"}
    and .prs[0].metrics.ready_to_merge_time_seconds == null' >/dev/null
# A broader merged-PR search is filtered locally before per-PR collection; the
# fixture intentionally has no PR #92 endpoints, so this also proves scope.
BROADER_SEARCH=1 "$collector" "${window[@]}" /dev/null "$fixture_roster" | jq -e '
    .cohort.merged_pr_count == 1 and .prs[0].number == 91
    and .pilot_roster.enrolled_numbers == [91]' >/dev/null
# GitHub's merged-search upper bound is inclusive, while the documented cohort
# is [FROM, UNTIL). A PR merged exactly at UNTIL leaves the cohort instead of
# failing collection as a changed search result.
boundary_window=(example/emo 2026-12-01T09:00:00Z 2026-12-01T10:00:00Z)
if ! BOUNDARY_MERGED_AT=2026-12-01T10:00:00Z "$collector" "${boundary_window[@]}" /dev/null "$fixture_roster" | jq -e '
    .cohort.merged_pr_count == 0 and (.prs | length) == 0
    and .pilot_roster.enrolled_count == 1' >/dev/null; then
    printf 'Collector did not drop a PR merged exactly at the exclusive cohort end\n' >&2
    exit 1
fi
# A PR merged exactly at FROM is inside the cohort and is kept.
if ! BOUNDARY_MERGED_AT=2026-12-01T09:00:00Z "$collector" "${boundary_window[@]}" /dev/null "$fixture_roster" | jq -e '
    .cohort.merged_pr_count == 1 and .prs[0].number == 91' >/dev/null; then
    printf 'Collector dropped a PR merged exactly at the inclusive cohort start\n' >&2
    exit 1
fi
EMPTY_SEARCH=1 "$collector" example/emo 2026-11-01T00:00:00Z 2026-11-02T00:00:00Z \
    | jq -e '.cohort.merged_pr_count == 0 and .summary.throughput_merged_prs_per_utc_day == 0
        and .pilot_roster.enrolled_count == 0' >/dev/null
# A valid PR merged before the cohort start leaves the cohort.
if ! BOUNDARY_MERGED_AT=2026-12-01T08:00:00Z "$collector" "${boundary_window[@]}" /dev/null "$fixture_roster" | jq -e '
    .cohort.merged_pr_count == 0 and (.prs | length) == 0' >/dev/null; then
    printf 'Collector kept a valid PR merged before the inclusive cohort start\n' >&2
    exit 1
fi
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

# The returned PR is validated before the cohort decision. A result that
# answers a different PR number is changed evidence: it fails closed instead
# of quietly leaving the cohort and looking like a successful empty run.
expect_failure 'a merged-PR result that answers a different PR number' \
    env PR_NUMBER_OVERRIDE=999 INVALID_MERGED_AT=2026-12-02T00:00:00Z \
    "$collector" "${window[@]}" /dev/null "$fixture_roster"
# A returned timestamp that is not canonical UTC is malformed evidence: it
# fails closed instead of being excluded as if it were a boundary result.
expect_failure 'a merged-PR result with a non-canonical UTC timestamp' \
    env INVALID_MERGED_AT=invalid "$collector" "${window[@]}" /dev/null "$fixture_roster"

# Still-open enrolled PRs are listable directly and can be supplied as cutoff
# evidence without entering the merged cohort.
OPEN_ENROLLED=1 "$collector" --list-open-enrolled example/emo "$fixture_roster" \
    | jq -e '. == [91]' >/dev/null
"$collector" --list-open-enrolled example/emo "$fixture_roster" \
    | jq -e '. == []' >/dev/null
"$collector" --list-open-enrolled example/emo "$checked_in_roster" \
    | jq -e '. == []' >/dev/null
jq '.enrolled += [{enrollment_order:2, number:92,
    enrolled_at:"2026-12-01T09:01:00Z", scope_class:"docs"}]' \
    "$fixture_roster" > "$tmp/open-roster.json"
printf '%s\n' '[92]' > "$tmp/open.json"
"$collector" "${window[@]}" /dev/null "$tmp/open-roster.json" "$tmp/open.json" | jq -e '
    .cohort.merged_pr_count == 1 and .prs[0].number == 91
    and .pilot_roster.enrolled_numbers == [91,92]
    and .pilot_roster.still_open_enrolled_numbers == [92]' >/dev/null
printf '%s\n' '[92]' > "$tmp/open-outside.json"
expect_failure 'an open PR outside the enrollment roster' \
    "$collector" "${window[@]}" /dev/null "$fixture_roster" "$tmp/open-outside.json"
printf '%s\n' '[91,91]' > "$tmp/open-duplicate.json"
expect_failure 'duplicate open-PR evidence' \
    "$collector" "${window[@]}" /dev/null "$fixture_roster" "$tmp/open-duplicate.json"
printf '%s\n' '[91]' > "$tmp/open-merged.json"
expect_failure 'open-PR evidence that overlaps the merged cohort' \
    "$collector" "${window[@]}" /dev/null "$fixture_roster" "$tmp/open-merged.json"

event_json() {
    jq -nc --argjson event "$1" '[$event + {number:91}
        | . + {enrollment_order:(.enrollment_order // 1),
            enrolled_at:(.enrolled_at // "2026-12-01T09:00:00Z"),
            scope_class:(.scope_class // "code")}]'
}
expect_ledger_failure() {
    local label=$1 ledger=$2 roster_path=${3:-$fixture_roster} output
    if output=$(printf '%s\n' "$ledger" \
        | bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$roster_path" 2>/dev/null); then
        printf 'Collector accepted %s\n' "$label" >&2
        exit 1
    fi
    [[ -z $output ]]
}
expect_event_failure() {
    local label=$1 event=$2 output
    if output=$(event_json "$event" \
        | bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
        printf 'Collector accepted %s\n' "$label" >&2
        exit 1
    fi
    [[ -z $output ]]
}
expect_failure 'a failed metadata request' env FAIL_REVIEWS=1 "$collector" "${window[@]}"
expect_failure 'a missing review timestamp' env MISSING_REVIEW_TIMESTAMP=1 "$collector" "${window[@]}"
expect_failure 'a malformed review timestamp' env MALFORMED_REVIEW_TIMESTAMP=1 "$collector" "${window[@]}"
for malformed_author in \
    '{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED"}' \
    '{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":null}' \
    '{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":{}}' \
    '{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":{"id":null,"type":"User"}}' \
    '{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":{"id":"2","type":"User"}}' \
    '{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":{"id":2.5,"type":"User"}}' \
    '{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":{"id":2}}' \
    '{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":{"id":2,"type":null}}' \
    '{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":{"id":2,"type":""}}' \
    '{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":{"id":2,"type":"NotAType"}}'; do
    expect_failure 'malformed raw review author metadata' \
        env MALFORMED_REVIEW_AUTHOR="$malformed_author" "$collector" "${window[@]}"
done
# A raw review row without a stable GitHub review ID cannot be traced back to
# its source, so it fails closed instead of being dropped.
expect_failure 'a raw review row without a stable review ID' \
    env MALFORMED_REVIEW_AUTHOR='{"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":{"id":2,"type":"User"}}' \
    "$collector" "${window[@]}"
# A malformed independent change request after a recorded ready timestamp must
# fail closed, not disappear and leave the stale ready observation looking valid.
malformed_after_ready='{"id":104,"submitted_at":"2026-12-01T10:55:00Z","state":"CHANGES_REQUESTED","user":{"id":2}}'
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z","review_cycle_complete":true}' \
    | MALFORMED_REVIEW_AUTHOR="$malformed_after_ready" bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector ignored a malformed change request after ready\n' >&2
    exit 1
fi
[[ -z $output ]]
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
expect_event_failure 'overlapping blocked intervals' \
    '{"blocked":[{"start":"2026-12-01T10:00:00Z","end":"2026-12-01T10:30:00Z"},{"start":"2026-12-01T10:20:00Z","end":"2026-12-01T10:40:00Z"}]}'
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
# PR-scoped handoff/review/fix/ready evidence cannot predate PR creation, while
# dispatch and worker-start implementation evidence may remain pre-PR.
if output=$(event_json '{"first_handoff_at":"2026-12-01T09:00:00Z","review_started_at":"2026-12-01T09:05:00Z","reviewed_at":"2026-12-01T09:10:00Z","ready_to_merge_at":"2026-12-01T09:50:00Z","review_cycle_complete":true}' \
    | NO_CHANGE_REQUEST_REVIEWS=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted ready evidence before PR creation\n' >&2
    exit 1
fi
[[ -z $output ]]
expect_event_failure 'fix-request evidence before PR creation' \
    '{"first_handoff_at":"2026-12-01T10:00:00Z","fix_requested_at":"2026-12-01T09:59:00Z","fix_ready_at":"2026-12-01T10:40:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}'
expect_event_failure 'review evidence before PR creation' \
    '{"first_handoff_at":"2026-12-01T09:00:00Z","review_started_at":"2026-12-01T09:05:00Z","reviewed_at":"2026-12-01T09:10:00Z"}'
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:00:00Z","reviewed_at":"2026-12-01T10:00:00Z","ready_to_merge_at":"2026-12-01T10:30:00Z","review_cycle_complete":true}' \
    | NO_CHANGE_REQUEST_REVIEWS=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.ready_to_merge_time_seconds == 1800
        and .prs[0].metrics.rework == false' >/dev/null; then
    printf 'Collector rejected valid PR-scoped evidence at creation time\n' >&2
    exit 1
fi
# A GitHub change request after a ready timestamp invalidates that stale ready
# state when no verified fix handoff and later final ready timestamp exist.
expect_event_failure 'GitHub change request after stale ready timestamp' \
    '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","ready_to_merge_at":"2026-12-01T10:10:00Z"}'
# Authoritative review ordering applies to every review state, not only change
# requests. A later approval cannot leave an earlier ready observation valid.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","ready_to_merge_at":"2026-12-01T10:10:00Z","review_cycle_complete":true}' \
    | APPROVED_REVIEW_AT=2026-12-01T10:20:00Z bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted an approval after the final ready timestamp\n' >&2
    exit 1
fi
[[ -z $output ]]
# The boundary is inclusive: authoritative approval exactly at the final ready
# timestamp is ordered evidence and preserves the measured ready duration.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:20:00Z","ready_to_merge_at":"2026-12-01T10:20:00Z","review_cycle_complete":true}' \
    | APPROVED_REVIEW_AT=2026-12-01T10:20:00Z bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.ready_to_merge_time_seconds == 1200
        and .prs[0].metrics.rework == false' >/dev/null; then
    printf 'Collector rejected authoritative approval at the final ready timestamp\n' >&2
    exit 1
fi
# Readiness must account for the latest request, not only the first one used for
# fix latency; an earlier handoff cannot clear a later change request.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:40:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    | LATER_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted a ready timestamp predating the latest GitHub change request\n' >&2
    exit 1
fi
[[ -z $output ]]
# Multiple change requests keep first-fix latency independent of the latest
# request. The first candidate answers the first request; the later request is
# answered by its own later handoff, and readiness follows that handoff.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:55:00Z","ready_at":"2026-12-01T10:58:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | LATER_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.fix_latency_seconds == 600
        and .prs[0].metrics.ready_to_merge_time_seconds == 3600
        and .prs[0].pilot.subsequent_fix_handoffs
            == [{"requested_at":"2026-12-01T10:55:00Z","ready_at":"2026-12-01T10:58:00Z","review_id":106}]' >/dev/null; then
    printf 'Collector rejected a valid multi-request fix lifecycle\n' >&2
    exit 1
fi
# A later request without its own verified handoff cannot be cleared by the
# first candidate's handoff, so readiness stays invalid.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | LATER_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted a later change request without its own verified handoff\n' >&2
    exit 1
fi
[[ -z $output ]]
# A subsequent handoff that names no known change request is rejected.
expect_event_failure 'a subsequent handoff without change-request evidence' \
    '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:40:00Z","ready_at":"2026-12-01T10:45:00Z","review_id":999}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}'
# A handoff without the stable review ID of the request it answers cannot be
# matched to a request one by one, so it is rejected instead of guessed.
expect_event_failure 'a subsequent handoff without a stable review ID' \
    '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:55:00Z","ready_at":"2026-12-01T10:58:00Z"}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}'
# Two handoffs for the same request are not two rounds.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:55:00Z","ready_at":"2026-12-01T10:58:00Z","review_id":106},{"requested_at":"2026-12-01T10:55:00Z","ready_at":"2026-12-01T10:59:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | LATER_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted two handoffs for one change request\n' >&2
    exit 1
fi
[[ -z $output ]]
# Two handoffs for one change request are contradictory evidence on their own,
# so the one-to-one request/handoff matching holds even without a ready
# observation.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:20:00Z","ready_at":"2026-12-01T10:40:00Z","review_id":104}]}' \
    | LATER_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted two handoffs for one change request without a ready observation\n' >&2
    exit 1
fi
[[ -z $output ]]
# Two later requests that share an instant stay two distinct requests, and
# the request order between them is decided by their stable review IDs. The
# ledger hands them back in the opposite order. The handoff order must still
# follow the request order, so this is rejected: it is decided by the request
# order, not by the order the ledger happened to record.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:35:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:30:00Z","ready_at":"2026-12-01T10:40:00Z","review_id":108},{"requested_at":"2026-12-01T10:30:00Z","ready_at":"2026-12-01T10:45:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | SIMULTANEOUS_LATER_REQUESTS=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted handoffs that do not follow the change-request order\n' >&2
    exit 1
fi
[[ -z $output ]]
# The same two simultaneous later requests handed back in the request order
# are valid, and every request is still answered by exactly one handoff.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:35:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:30:00Z","ready_at":"2026-12-01T10:40:00Z","review_id":106},{"requested_at":"2026-12-01T10:30:00Z","ready_at":"2026-12-01T10:45:00Z","review_id":108}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | SIMULTANEOUS_LATER_REQUESTS=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.fix_latency_seconds == 900
        and .prs[0].metrics.ready_to_merge_time_seconds == 3600' >/dev/null; then
    printf 'Collector rejected simultaneous later requests handed back in request order\n' >&2
    exit 1
fi
# Two later requests whose stable review IDs run against their request times.
# The request order is decided by request time, so the correct handoff order
# is a DESCENDING review-ID list. The review ID is the handoff's identity, so
# the ledger check must not also require ascending IDs: rejecting this would
# reject a legitimate lifecycle.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:35:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:30:00Z","ready_at":"2026-12-01T10:40:00Z","review_id":108},{"requested_at":"2026-12-01T10:55:00Z","ready_at":"2026-12-01T10:58:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | REVIEW_ID_AGAINST_TIME=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.fix_latency_seconds == 900
        and .prs[0].metrics.ready_to_merge_time_seconds == 3600' >/dev/null; then
    printf 'Collector rejected a valid lifecycle whose review IDs run against the request times\n' >&2
    exit 1
fi
# The review history arrives in an order that is not its time order. The
# later change request is listed first. A guard that took the "last request"
# or the "first request" from a list position would pick the wrong one here.
# The stale approval predates the later request, so it must be rejected: the
# last request is the latest one by TIME, not the last one in the list.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:55:00Z","ready_at":"2026-12-01T10:58:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | OUT_OF_ORDER_APPROVAL=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted a stale approval from an unsorted review history\n' >&2
    exit 1
fi
[[ -z $output ]]
# The same unsorted history with a fresh approval is valid, and the fix
# latency still anchors to the EARLIEST request, not to the first one in the
# list. The first-review latency anchors to the earliest REVIEW the same way.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:55:00Z","ready_at":"2026-12-01T10:58:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | OUT_OF_ORDER_REVIEWS=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.first_review_latency_seconds == 1200
        and .prs[0].metrics.fix_latency_seconds == 600
        and .prs[0].metrics.ready_to_merge_time_seconds == 3600' >/dev/null; then
    printf 'Collector rejected a valid lifecycle from an unsorted review history\n' >&2
    exit 1
fi
# The same unsorted history with the local change-request timestamp present.
# The local timestamp identifies the FIRST request, which is the earliest one
# by time. In an unsorted history the first row is not the earliest request,
# so the agreement check must compare against the earliest request by time
# and not against the first row.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:55:00Z","ready_at":"2026-12-01T10:58:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | OUT_OF_ORDER_REVIEWS=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.fix_latency_seconds == 600
        and .prs[0].metrics.ready_to_merge_time_seconds == 3600' >/dev/null; then
    printf 'Collector rejected a local change request matching the earliest GitHub request\n' >&2
    exit 1
fi
# A change request that was never handed back cannot be covered by another
# request's handoff. Every known request must be answered by exactly one
# handoff, so the last-handoff boundary keeps implying that every request was
# answered. Three requests are recorded here and only two are handed back, so
# the gap is a genuinely unanswered request rather than a count mismatch.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:35:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:30:00Z","ready_at":"2026-12-01T10:40:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | UNANSWERED_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted a change request that was never handed back\n' >&2
    exit 1
fi
[[ -z $output ]]
# The same gap is rejected without a ready observation too: an incomplete
# handoff set is contradictory evidence about the fix lifecycle on its own.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:35:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:30:00Z","ready_at":"2026-12-01T10:40:00Z","review_id":106}]}' \
    | UNANSWERED_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted an unanswered change request without a ready observation\n' >&2
    exit 1
fi
[[ -z $output ]]
# A redundant handoff for one request is more handoffs than requests. It is
# unresolvable evidence about the fix lifecycle and is rejected instead of
# being accepted as a normal one-to-one match.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:20:00Z","ready_at":"2026-12-01T10:40:00Z","review_id":104}],"ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    | REDUNDANT_HANDOFF=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted more handoffs than change requests\n' >&2
    exit 1
fi
[[ -z $output ]]
# Two different change requests carrying the same stable review ID make the
# matching key ambiguous: one handoff could then stand in for both requests.
# The reviewer layer rejects the duplicate identity instead of resolving it.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:40:00Z","ready_at":"2026-12-01T10:42:00Z","review_id":104}],"ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    | DUPLICATE_REVIEW_ID=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted two change requests sharing one review ID\n' >&2
    exit 1
fi
[[ -z $output ]]
# The same duplicate identity on two ordinary reviews is rejected as well:
# uniqueness is a property of the whole review history, not only of the
# change requests.
expect_failure 'two reviews sharing one stable review ID' \
    env DUPLICATE_REVIEW_ID_COMMENTS=1 "$collector" "${window[@]}"
# The legitimate local-only change request carries no review ID at all: it is
# recorded as a request without a GitHub identity and is never matched to a
# handoff by one. That shape must survive, so the duplicate-identity rule
# cannot be a blanket "any repeated ID" check.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    | APPROVED_REVIEW_AT=2026-12-01T10:35:00Z bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.fix_latency_seconds == 600
        and .prs[0].metrics.ready_to_merge_time_seconds == 3000
        and .prs[0].metrics.rework == true' >/dev/null; then
    printf 'Collector rejected the legitimate local-only change request\n' >&2
    exit 1
fi
# Two independent change requests at the same instant stay two distinct
# requests. One handoff cannot answer both, so the single-handoff lifecycle is
# rejected instead of collapsing the pair into one request.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    | SIMULTANEOUS_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted one handoff for two simultaneous change requests\n' >&2
    exit 1
fi
[[ -z $output ]]
# Each of the two simultaneous requests has its own handoff, matched by stable
# review ID, and the lifecycle stays measurable.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:20:00Z","ready_at":"2026-12-01T10:40:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    | SIMULTANEOUS_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.fix_latency_seconds == 600
        and .prs[0].metrics.ready_to_merge_time_seconds == 3000
        and .prs[0].pilot.subsequent_fix_handoffs
            == [{"requested_at":"2026-12-01T10:20:00Z","ready_at":"2026-12-01T10:40:00Z","review_id":106}]' >/dev/null; then
    printf 'Collector rejected two simultaneous change requests with their own handoffs\n' >&2
    exit 1
fi
# A handoff that names a request but carries another timestamp for it is
# contradictory evidence and fails closed.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:25:00Z","ready_at":"2026-12-01T10:40:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    | SIMULTANEOUS_CHANGE_REQUEST=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted a handoff whose timestamp contradicts its request\n' >&2
    exit 1
fi
[[ -z $output ]]
# The first-round handoff takes part in the same ordering validation as the
# later ones. A later round handed back before the first round is rejected, and
# the first-round latency is not measured from an unordered lifecycle.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:59:00Z","subsequent_fix_handoffs":[{"requested_at":"2026-12-01T10:55:00Z","ready_at":"2026-12-01T10:58:00Z","review_id":106}],"ready_to_merge_at":"2026-12-01T11:00:00Z"}' \
    | LATER_CHANGE_REQUEST=1 LATER_CHANGE_REQUEST_APPROVAL_AT=2026-12-01T10:59:00Z bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted a later round handed back before the first round\n' >&2
    exit 1
fi
[[ -z $output ]]
# A ready duration requires a fresh independent review of the exact final head.
# Without any review evidence the ready observation is unproven.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z","review_cycle_complete":true}' \
    | NO_REVIEWS=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted a ready duration without any review evidence\n' >&2
    exit 1
fi
[[ -z $output ]]
# The ready observation still asserts the review contract when the duration is
# not measurable because first_handoff_at is unknown. Omitting that endpoint
# must never bypass the evidence requirement.
if output=$(event_json '{"ready_to_merge_at":"2026-12-01T10:50:00Z","review_cycle_complete":true}' \
    | NO_REVIEWS=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted an unmeasurable ready observation without review evidence\n' >&2
    exit 1
fi
[[ -z $output ]]
# With qualifying review evidence, the same missing endpoint stays null instead
# of becoming a measured zero-second baseline.
if ! event_json '{"ready_to_merge_at":"2026-12-01T10:50:00Z","review_cycle_complete":true}' \
    | APPROVED_REVIEW_AT=2026-12-01T10:35:00Z bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.ready_to_merge_time_seconds == null
        and .summary.metrics.ready_to_merge_time_seconds.sample_size == 0' >/dev/null; then
    printf 'Collector did not preserve a null ready duration with a missing endpoint\n' >&2
    exit 1
fi
# A review bound to an earlier commit than the final head is stale evidence and
# cannot qualify the final head.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z","review_cycle_complete":true}' \
    | STALE_HEAD_REVIEW_AT=2026-12-01T10:15:00Z bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted a review bound to a stale head\n' >&2
    exit 1
fi
[[ -z $output ]]
# An ordinary pending GitHub review carries no submitted timestamp. It must not
# make an otherwise valid cohort uncollectable, and it is not review evidence.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    | PENDING_REVIEW=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.cohort.merged_pr_count == 1
        and .prs[0].metrics.fix_latency_seconds == 600
        and .prs[0].metrics.ready_to_merge_time_seconds == 3000
        and .prs[0].metrics.rework == true' >/dev/null; then
    printf 'Collector rejected a cohort carrying an ordinary pending review\n' >&2
    exit 1
fi
# A pending review that carries a submitted timestamp contradicts the pending
# contract. It must fail the whole evidence instead of being excluded while
# the remaining rows still produce metrics.
expect_failure 'a pending review with a submitted timestamp' \
    env PENDING_REVIEW_TIMESTAMP=1 "$collector" "${window[@]}"
# A ready observation needs an approval that covers both the last change
# request and its fix handoff. Approval is inclusive: the same timestamp is
# ordered evidence, but an earlier approval is stale even on the final SHA.
for approval_at in 2026-12-01T10:10:00Z 2026-12-01T10:25:00Z; do
    if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
        | READY_APPROVAL_AT="$approval_at" bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
        printf 'Collector accepted approval %s before the final request or handoff\n' "$approval_at" >&2
        exit 1
    fi
    [[ -z $output ]]
done
for approval_at in 2026-12-01T10:30:00Z 2026-12-01T10:35:00Z; do
    if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
        | READY_APPROVAL_AT="$approval_at" bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
        | jq -e '.prs[0].metrics.fix_latency_seconds == 600
            and .prs[0].metrics.ready_to_merge_time_seconds == 3000' >/dev/null; then
        printf 'Collector rejected approval %s covering the final request and handoff\n' "$approval_at" >&2
        exit 1
    fi
done
# An approval with no commit binding cannot qualify as exact-head evidence even
# when the PR head itself is valid; null must never compare equal to a SHA.
if output=$(event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}' \
    | NULL_COMMIT_APPROVAL=1 bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" 2>/dev/null); then
    printf 'Collector accepted an approval with no commit binding\n' >&2
    exit 1
fi
[[ -z $output ]]
# A review that carries no stable ID has no identity: it can never be matched
# to the handoff that answers it, so it is rejected rather than kept as an
# unusable row.
expect_failure 'a review without a stable review ID' \
    env NULL_REVIEW_ID=1 "$collector" "${window[@]}"
# The standalone validator is an entry point of its own, so it verifies both
# sides of the head binding before comparing them. A null or malformed head SHA
# is rejected instead of matching another empty value.
standalone_review='{"at":"2026-12-01T10:45:00Z","state":"APPROVED","commit_id":null,"id":105}'
if printf '%s\n' '{"number":91,"created_at":"2026-12-01T10:00:00Z","merged_at":"2026-12-01T11:00:00Z","head_sha":null,"commits":["2026-12-01T09:45:00Z"],"reviews":[],"ci":[]}' \
    | jq -es --arg repository example/emo --arg head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
        --arg from 2026-12-01T00:00:00Z --arg until 2026-12-02T00:00:00Z \
        --slurpfile events /dev/null --argjson roster "$(jq -c . "$fixture_roster")" --argjson open_prs null \
        -f "$script_dir/dev-speed-metrics.jq" >/dev/null 2>&1; then
    printf 'The standalone validator accepted a null head SHA\n' >&2
    exit 1
fi
if printf '%s\n' "{\"number\":91,\"created_at\":\"2026-12-01T10:00:00Z\",\"merged_at\":\"2026-12-01T11:00:00Z\",\"head_sha\":null,\"commits\":[\"2026-12-01T09:45:00Z\"],\"reviews\":[$standalone_review],\"ci\":[]}" \
    | jq -es --arg repository example/emo --arg head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
        --arg from 2026-12-01T00:00:00Z --arg until 2026-12-02T00:00:00Z \
        --slurpfile events /dev/null --argjson roster "$(jq -c . "$fixture_roster")" --argjson open_prs null \
        -f "$script_dir/dev-speed-metrics.jq" >/dev/null 2>&1; then
    printf 'The standalone validator accepted a null head SHA\n' >&2
    exit 1
fi
jq -nc '[{number:91,enrollment_order:1,enrolled_at:"2026-12-01T09:00:00Z",scope_class:"code",
    first_handoff_at:"2026-12-01T10:00:00Z",review_started_at:"2026-12-01T10:05:00Z",
    reviewed_at:"2026-12-01T10:10:00Z",ready_to_merge_at:"2026-12-01T10:50:00Z"}]' \
    > "$tmp/standalone-ready-event.json"
if printf '%s\n' "{\"number\":91,\"created_at\":\"2026-12-01T10:00:00Z\",\"merged_at\":\"2026-12-01T11:00:00Z\",\"head_sha\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"commits\":[\"2026-12-01T09:45:00Z\"],\"reviews\":[$standalone_review],\"ci\":[]}" \
    | jq -es --arg repository example/emo --arg head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
        --arg from 2026-12-01T00:00:00Z --arg until 2026-12-02T00:00:00Z \
        --slurpfile events "$tmp/standalone-ready-event.json" \
        --argjson roster "$(jq -c . "$fixture_roster")" --argjson open_prs null \
        -f "$script_dir/dev-speed-metrics.jq" >/dev/null 2>&1; then
    printf 'The standalone validator accepted an approval with no commit binding\n' >&2
    exit 1
fi
# The same standalone input with a valid head binding is accepted and measures
# the ready duration, so the failures above are specific to the invalid SHA.
if ! printf '%s\n' '{"number":91,"created_at":"2026-12-01T10:00:00Z","merged_at":"2026-12-01T11:00:00Z","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","commits":["2026-12-01T09:45:00Z"],"reviews":[{"at":"2026-12-01T10:45:00Z","state":"APPROVED","commit_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","id":105}],"ci":[]}' \
    | jq -es --arg repository example/emo --arg head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
        --arg from 2026-12-01T00:00:00Z --arg until 2026-12-02T00:00:00Z \
        --slurpfile events "$tmp/standalone-ready-event.json" \
        --argjson roster "$(jq -c . "$fixture_roster")" --argjson open_prs null \
        -f "$script_dir/dev-speed-metrics.jq" \
    | jq -e '.prs[0].metrics.ready_to_merge_time_seconds == 3000' >/dev/null; then
    printf 'The standalone validator rejected a valid exact-head approval\n' >&2
    exit 1
fi
# The standalone validator is also an entry point of its own for the review
# identity rule: it is the layer that hands the review IDs to the handoff
# matching, so two reviews sharing one ID must fail there. The input has no
# change request, so only the identity rule can reject it.
if printf '%s\n' '{"number":91,"created_at":"2026-12-01T10:00:00Z","merged_at":"2026-12-01T11:00:00Z","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","commits":["2026-12-01T09:45:00Z"],"reviews":[{"at":"2026-12-01T10:45:00Z","state":"APPROVED","commit_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","id":105},{"at":"2026-12-01T10:46:00Z","state":"COMMENTED","commit_id":null,"id":105}],"ci":[]}' \
    | jq -es --arg repository example/emo --arg head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
        --arg from 2026-12-01T00:00:00Z --arg until 2026-12-02T00:00:00Z \
        --slurpfile events "$tmp/standalone-ready-event.json" \
        --argjson roster "$(jq -c . "$fixture_roster")" --argjson open_prs null \
        -f "$script_dir/dev-speed-metrics.jq" >/dev/null 2>&1; then
    printf 'The standalone validator accepted two reviews sharing one stable review ID\n' >&2
    exit 1
fi
# A review without a stable ID has no identity at all: it can never be matched
# to the handoff that answers it, so the standalone validator rejects it
# instead of keeping it as an unusable row.
if printf '%s\n' '{"number":91,"created_at":"2026-12-01T10:00:00Z","merged_at":"2026-12-01T11:00:00Z","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","commits":["2026-12-01T09:45:00Z"],"reviews":[{"at":"2026-12-01T10:45:00Z","state":"APPROVED","commit_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","id":null}],"ci":[]}' \
    | jq -es --arg repository example/emo --arg head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
        --arg from 2026-12-01T00:00:00Z --arg until 2026-12-02T00:00:00Z \
        --slurpfile events "$tmp/standalone-ready-event.json" \
        --argjson roster "$(jq -c . "$fixture_roster")" --argjson open_prs null \
        -f "$script_dir/dev-speed-metrics.jq" >/dev/null 2>&1; then
    printf 'The standalone validator accepted a review without a stable review ID\n' >&2
    exit 1
fi
# Local and authoritative GitHub change-request evidence must identify the same
# first request; neither source may be silently preferred.
expect_event_failure 'contradictory local and GitHub change-request evidence' \
    '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:25:00Z","fix_ready_at":"2026-12-01T10:40:00Z","ready_to_merge_at":"2026-12-01T10:50:00Z"}'
# A verified handoff followed by a later final ready timestamp is valid. The
# stored ready timestamp is the re-ready observation, never the stale 10:10 one.
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z","review_started_at":"2026-12-01T10:05:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_requested_at":"2026-12-01T10:20:00Z","fix_ready_at":"2026-12-01T10:30:00Z","ready_to_merge_at":"2026-12-01T10:40:00Z"}' \
    | READY_APPROVAL_AT=2026-12-01T10:35:00Z bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].metrics.fix_latency_seconds == 600
        and .prs[0].metrics.ready_to_merge_time_seconds == 2400' >/dev/null; then
    printf 'Collector rejected a verified fix handoff and later re-ready timestamp\n' >&2
    exit 1
fi
expect_event_failure 'lifecycle events after merge' \
    '{"worker_started_at":"2026-12-01T09:20:00Z","first_handoff_at":"2026-12-01T11:30:00Z"}'
expect_event_failure 'a fix handoff before the first change request' \
    '{"worker_started_at":"2026-12-01T09:20:00Z","first_handoff_at":"2026-12-01T10:00:00Z","reviewed_at":"2026-12-01T10:10:00Z","fix_ready_at":"2026-12-01T10:10:00Z"}'
for invalid in \
    '{"first_review_pass":"yes"}' \
    '{"rework_rounds":-1}' \
    '{"base_sync_count":1.5}' \
    '{"base_sync_equivalence":null}' \
    '{"enrollment_order":0}' \
    '{"scope_class":"other"}' \
    '{"dispatch_at":"not-a-date"}' \
    '{"defect_categories":["correctness","correctness"]}' \
    '{"defect_categories":["SYNTHETIC_CANARY"]}' \
    '{"ci_observations":[{"run_id":4,"job_id":1,"head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","conclusion":"SYNTHETIC_CANARY"}]}' \
    '{"ci_observations":[{"run_id":4,"job_id":1,"head_sha":"cccccccccccccccccccccccccccccccccccccccc","conclusion":"success"}]}' \
    '{"ci_observations":[{"run_id":4,"job_id":1,"head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","conclusion":"success"},{"run_id":4,"job_id":1,"head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","conclusion":"success"}]}' \
    '{"ci_flake_observations":[{"run_id":4,"job_id":1,"observed_at":"2026-12-01T10:20:00Z","category":"SYNTHETIC_CANARY"}]}' \
    '{"ci_flake_observations":[{"run_id":4,"job_id":1,"observed_at":"not-a-date","category":"retry"}]}' \
    '{"ci_flake_observations":[{"run_id":4,"job_id":1,"observed_at":"2026-12-01T10:20:00Z","category":"retry"},{"run_id":4,"job_id":1,"observed_at":"2026-12-01T10:21:00Z","category":"flaky_test"}]}' \
    '{"base_sync_count":1,"base_sync_equivalence":true,"base_sync_evidence":[]}' \
    '{"first_handoff_at":"2026-12-01T10:00:00Z","ready_to_merge_at":"2026-12-01T09:59:59Z"}' \
    '{"ready_to_merge_at":"2026-12-01T11:00:01Z"}' \
    '{"keep_revert_disposition":"unknown"}'; do
    expect_event_failure "invalid pilot metadata: $invalid" "$invalid"
done
if ! event_json '{"first_handoff_at":"2026-12-01T10:00:00Z"}' \
    | bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '(.prs[0].pilot | has("ready_to_merge_at") | not) and .prs[0].metrics.ready_to_merge_time_seconds == null' >/dev/null; then
    printf 'Collector did not preserve missing ready-to-merge evidence\n' >&2
    exit 1
fi
# Unknown base-sync history stays omitted; it must not become zero or false.
if ! event_json '{}' \
    | bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].pilot == {enrollment_order:1, enrolled_at:"2026-12-01T09:00:00Z", scope_class:"code"}' >/dev/null; then
    printf 'Collector did not preserve omitted base-sync history\n' >&2
    exit 1
fi
# Enrollment is all-or-nothing and must agree exactly with the roster.
expect_ledger_failure 'partial ledger enrollment' '[{"number":91,"enrollment_order":1}]'
expect_ledger_failure 'ledger enrollment with a contradictory order' \
    '[{"number":91,"enrollment_order":2,"enrolled_at":"2026-12-01T09:00:00Z","scope_class":"code"}]'
expect_ledger_failure 'ledger enrollment with a contradictory timestamp' \
    '[{"number":91,"enrollment_order":1,"enrolled_at":"2026-12-01T09:00:01Z","scope_class":"code"}]'
expect_ledger_failure 'ledger enrollment with a contradictory scope' \
    '[{"number":91,"enrollment_order":1,"enrolled_at":"2026-12-01T09:00:00Z","scope_class":"docs"}]'
expect_ledger_failure 'a ledger row outside the enrollment roster' \
    '[{"number":92,"enrollment_order":2,"enrolled_at":"2026-12-01T09:01:00Z","scope_class":"code"}]'
expect_ledger_failure 'duplicate ledger rows' \
    '[{"number":91,"enrollment_order":1,"enrolled_at":"2026-12-01T09:00:00Z","scope_class":"code"},{"number":91,"enrollment_order":1,"enrolled_at":"2026-12-01T09:00:00Z","scope_class":"code"}]'
# Two rows for one PR that disagree on any other metadata are still duplicates.
expect_ledger_failure 'duplicate ledger rows with different metadata' \
    '[{"number":91,"enrollment_order":1,"enrolled_at":"2026-12-01T09:00:00Z","scope_class":"code"},{"number":91,"enrollment_order":1,"enrolled_at":"2026-12-01T09:00:00Z","scope_class":"code","rework_rounds":2}]'
expect_ledger_failure 'a ledger row with the checked-in empty roster' \
    '[{"number":91,"enrollment_order":1,"enrolled_at":"2026-12-01T09:00:00Z","scope_class":"code"}]' "$checked_in_roster"

jq '.enrolled = [
    {enrollment_order:1, number:91, enrolled_at:"2026-12-01T09:00:00Z", scope_class:"code"},
    {enrollment_order:1, number:92, enrolled_at:"2026-12-01T09:01:00Z", scope_class:"docs"}]' \
    "$fixture_roster" > "$tmp/duplicate-order.json"
expect_failure 'duplicate roster enrollment_order' "$collector" "${window[@]}" /dev/null "$tmp/duplicate-order.json"
jq '.enrolled = [{enrollment_order:1, number:91, enrolled_at:"2026-12-01T09:00:00Z"}]' \
    "$fixture_roster" > "$tmp/partial-roster.json"
expect_failure 'partial roster enrollment' "$collector" "${window[@]}" /dev/null "$tmp/partial-roster.json"
jq '.enrolled = [
    {enrollment_order:1, number:91, enrolled_at:"2026-12-01T09:00:00Z", scope_class:"code"},
    {enrollment_order:2, number:91, enrolled_at:"2026-12-01T09:01:00Z", scope_class:"docs"}]' \
    "$fixture_roster" > "$tmp/duplicate-number.json"
expect_failure 'duplicate roster PR number' "$collector" "${window[@]}" /dev/null "$tmp/duplicate-number.json"
# Completion is not implied by five enrollments. The roster must declare one
# ordered disposition per enrolled PR, and the ledger must carry matching values.
jq '.pilot.evaluation_status = "complete"
    | .enrolled = [range(1;6) as $order
        | {enrollment_order:$order, number:(90+$order),
           enrolled_at:("2026-12-01T09:00:0\($order - 1)Z"), scope_class:"code"}]
    | .evaluation = {dispositions: [.enrolled[]
        | {number, keep_revert_disposition:"keep"}]}' \
    "$checked_in_roster" > "$tmp/complete-roster.json"
jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$tmp/complete-roster.json" >/dev/null
for disposition in keep revert inconclusive; do
    jq --arg disposition "$disposition" \
        '.evaluation.dispositions[0].keep_revert_disposition = $disposition' \
        "$tmp/complete-roster.json" \
        | jq -e -f "$script_dir/validate-dev-speed-roster.jq" >/dev/null
done
jq '.pilot.evaluation_status = "in_progress" | del(.evaluation)' \
    "$tmp/complete-roster.json" > "$tmp/in-progress-five.json"
jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$tmp/in-progress-five.json" >/dev/null
jq 'del(.evaluation)' "$tmp/complete-roster.json" > "$tmp/complete-no-evaluation.json"
expect_failure 'complete roster without evaluation dispositions' \
    jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$tmp/complete-no-evaluation.json"
jq '.evaluation.dispositions |= .[:4]' "$tmp/complete-roster.json" > "$tmp/complete-partial.json"
expect_failure 'complete roster with a missing disposition' \
    jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$tmp/complete-partial.json"
jq '.evaluation.dispositions[1].number = .evaluation.dispositions[0].number' \
    "$tmp/complete-roster.json" > "$tmp/complete-duplicate.json"
expect_failure 'complete roster with a duplicate disposition PR' \
    jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$tmp/complete-duplicate.json"
jq '.evaluation.dispositions[0].number = 999' "$tmp/complete-roster.json" > "$tmp/complete-wrong-pr.json"
expect_failure 'complete roster with a non-enrolled disposition PR' \
    jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$tmp/complete-wrong-pr.json"
jq '.evaluation.dispositions |= reverse' "$tmp/complete-roster.json" > "$tmp/complete-wrong-order.json"
expect_failure 'complete roster with dispositions out of enrollment order' \
    jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$tmp/complete-wrong-order.json"
jq '.evaluation.dispositions[0].keep_revert_disposition = "unknown"' \
    "$tmp/complete-roster.json" > "$tmp/complete-unknown-disposition.json"
expect_failure 'complete roster with an unknown disposition' \
    jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$tmp/complete-unknown-disposition.json"
jq '.evaluation.dispositions[0].unexpected = true' "$tmp/complete-roster.json" > "$tmp/complete-extra-field.json"
expect_failure 'complete roster with an extra disposition field' \
    jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$tmp/complete-extra-field.json"
jq '.pilot.evaluation_status = "in_progress"' "$tmp/complete-roster.json" > "$tmp/in-progress-with-evaluation.json"
expect_failure 'evaluation summary before completion' \
    jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$tmp/in-progress-with-evaluation.json"
expect_failure 'complete pilot evaluation without a disposition ledger' \
    "$collector" "${window[@]}" /dev/null "$tmp/complete-roster.json"
complete_events=$(jq -nc '[range(1;6) as $order
    | {number:(90+$order), enrollment_order:$order,
       enrolled_at:("2026-12-01T09:00:0\($order - 1)Z"), scope_class:"code",
       keep_revert_disposition:"keep"}]')
if ! printf '%s\n' "$complete_events" \
    | bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$tmp/complete-roster.json" \
    | jq -e '.pilot_roster.evaluation_status == "complete"
        and .pilot_roster.enrolled_count == 5 and .cohort.merged_pr_count == 1
        and .prs[0].pilot.keep_revert_disposition == "keep"' >/dev/null; then
    printf 'Collector rejected disposition-backed complete evaluation\n' >&2
    exit 1
fi
expect_ledger_failure 'complete evaluation missing an enrolled ledger row' \
    "$(printf '%s\n' "$complete_events" | jq -c '.[0:4]')" "$tmp/complete-roster.json"
expect_ledger_failure 'complete evaluation missing a ledger disposition' \
    "$(printf '%s\n' "$complete_events" | jq -c '.[0] |= del(.keep_revert_disposition)')" "$tmp/complete-roster.json"
expect_ledger_failure 'complete evaluation with a contradictory ledger disposition' \
    "$(printf '%s\n' "$complete_events" | jq -c '.[0].keep_revert_disposition = "revert"')" "$tmp/complete-roster.json"
# Two rows for one PR that disagree on the disposition are duplicates, and a
# contradictory duplicate disposition must never be silently ignored.
expect_ledger_failure 'duplicate ledger rows with contradictory dispositions' \
    '[{"number":91,"enrollment_order":1,"enrolled_at":"2026-12-01T09:00:00Z","scope_class":"code","keep_revert_disposition":"keep"},{"number":91,"enrollment_order":1,"enrolled_at":"2026-12-01T09:00:00Z","scope_class":"code","keep_revert_disposition":"revert"}]' \
    "$tmp/complete-roster.json"
# A disposition is an evaluation outcome. It is omitted until the roster
# evaluation is complete, so a row carrying one before evaluation is rejected.
expect_event_failure 'a disposition before the roster evaluation is complete' \
    '{"keep_revert_disposition":"keep"}'
expect_ledger_failure 'a ledger disposition before the roster evaluation is complete' \
    '[{"number":91,"enrollment_order":1,"enrolled_at":"2026-12-01T09:00:00Z","scope_class":"code","keep_revert_disposition":"keep"}]' \
    "$tmp/in-progress-five.json"
# Pilot evaluation is scoped to the roster even if a broader merged cohort is
# supplied to the metric layer.
printf '%s\n' \
    '{"number":91,"created_at":"2026-12-01T10:00:00Z","merged_at":"2026-12-01T11:00:00Z","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","commits":["2026-12-01T09:45:00Z"],"reviews":[],"ci":[]}' \
    '{"number":92,"created_at":"2026-12-01T10:00:00Z","merged_at":"2026-12-01T11:00:00Z","head_sha":"cccccccccccccccccccccccccccccccccccccccc","commits":["2026-12-01T09:45:00Z"],"reviews":[],"ci":[]}' \
    | jq -es --arg repository example/emo --arg head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
        --arg from 2026-12-01T00:00:00Z --arg until 2026-12-02T00:00:00Z \
        --slurpfile events /dev/null --argjson roster "$(jq -c . "$fixture_roster")" --argjson open_prs null \
        -f "$script_dir/dev-speed-metrics.jq" \
    | jq -e '.cohort.merged_pr_count == 1 and .prs[0].number == 91
        and .prs[0].pilot.enrollment_order == 1' >/dev/null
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
if ! event_json '{"base_sync_count":1,"base_sync_equivalence":false,"base_sync_evidence":[{"base_sha":"cccccccccccccccccccccccccccccccccccccccc","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","old_patch_id":"stable","new_patch_id":"stable","equivalent":true,"conflict":false}]}' \
    | bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
    | jq -e '.prs[0].pilot.base_sync_evidence[0] | (has("review_sha") | not) and .conflict == false' >/dev/null; then
    printf 'Collector did not preserve missing targeted-review evidence\n' >&2
    exit 1
fi
# Complete targeted-review evidence supports aggregate equivalence.
if ! event_json '{"base_sync_count":1,"base_sync_equivalence":true,"base_sync_evidence":[{"base_sha":"cccccccccccccccccccccccccccccccccccccccc","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","old_patch_id":"stable","new_patch_id":"stable","equivalent":true,"conflict":false,"review_sha":"dddddddddddddddddddddddddddddddddddddddd"}]}' \
    | bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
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
    | bash -c 'exec 3<&0; exec "$@"' bash "$collector" "${window[@]}" /dev/fd/3 "$fixture_roster" \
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
