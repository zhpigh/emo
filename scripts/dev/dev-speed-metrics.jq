# Metadata-only development-speed metrics. Input: one projected PR per line.
# Output: emo.dev-speed-baseline/v1 JSON. No bodies, titles, or secrets are read.

def valid_number: type == "number" and . > 0 and floor == .;
def seconds: if . == null then null else fromdateiso8601 end;
def elapsed($start; $end):
    ($start | seconds) as $a | ($end | seconds) as $b
    | if $a == null or $b == null or $b < $a then null else $b - $a end;
def ordered($start; $end):
    if $start == null or $end == null then true else $start <= $end end;
def median:
    sort | if length == 0 then null elif length % 2 == 1 then .[length / 2 | floor]
           else (.[length / 2 - 1] + .[length / 2]) / 2 end;
def p90:
    sort | if length == 0 then null else .[((length * 0.9) | ceil) - 1] end;
def duration_summary:
    map(select(. != null)) | {sample_size: length, p50_seconds: median, p90_seconds: p90};
def utc: type == "string" and test("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$")
    and (. as $s | try ((fromdateiso8601 | todateiso8601) == $s) catch false);
def valid_events:
    type == "array" and all(.[];
        type == "object" and (.number | valid_number)
        and all(keys[]; IN("number", "requested_at", "spec_ready_at", "queued_at", "worker_started_at",
            "first_handoff_at", "review_started_at", "first_review_pass", "rework_rounds", "base_sync_count",
            "base_sync_equivalence", "reviewed_at", "fix_requested_at", "fix_ready_at", "review_cycle_complete", "blocked"))
        and all(to_entries[] | select(.key | IN("requested_at", "spec_ready_at", "queued_at", "worker_started_at",
            "first_handoff_at", "review_started_at", "reviewed_at", "fix_requested_at", "fix_ready_at")); .value | utc)
        and (if has("first_review_pass") then .first_review_pass | type == "boolean" else true end)
        and (if has("rework_rounds") then .rework_rounds | type == "number" and . >= 0 and floor == . else true end)
        and (if has("base_sync_count") then .base_sync_count | type == "number" and . >= 0 and floor == . else true end)
        and (if has("base_sync_equivalence") then .base_sync_equivalence | type == "boolean" else true end)
        and (if has("review_cycle_complete") then .review_cycle_complete | type == "boolean" else true end)
        and (if has("blocked") then .blocked | type == "array" and all(.[];
            type == "object" and keys == ["end", "start"] and (.start | utc) and (.end | utc)
            and .start <= .end) and (. == sort_by(.start))
            and (. as $spans | all(range(1; length); $spans[. - 1].end <= $spans[.].start))
            else true end)
        and ordered(.requested_at; .spec_ready_at)
        and ordered(.spec_ready_at; .queued_at)
        and ordered(.queued_at; .worker_started_at)
        and ordered(.worker_started_at; .first_handoff_at)
        and ordered(.first_handoff_at; .review_started_at)
        and ordered(.review_started_at; .reviewed_at)
        and ordered(.first_handoff_at; .reviewed_at)
        and ordered(.reviewed_at; .fix_requested_at)
        and ordered(.fix_requested_at; .fix_ready_at))
    and (map(.number) | length == (unique | length));
def valid_event_for_pr($pr):
    . as $event
    | ordered($event.requested_at; $event.spec_ready_at)
      and ordered($event.spec_ready_at; $event.queued_at)
      and ordered($event.queued_at; $event.worker_started_at)
      and ordered($event.worker_started_at; $event.first_handoff_at)
      and ordered($event.first_handoff_at; $event.review_started_at)
      and ordered($event.review_started_at; $event.reviewed_at)
      and ordered($event.first_handoff_at; $event.reviewed_at)
      and ordered($event.reviewed_at; $event.fix_requested_at)
      and ordered($event.fix_requested_at; $event.fix_ready_at)
      and all([$event.requested_at, $event.spec_ready_at, $event.queued_at, $event.worker_started_at,
          $event.first_handoff_at, $event.reviewed_at, $event.fix_requested_at, $event.fix_ready_at][];
          if . == null then true else . <= $pr.merged_at end)
      and (if ($event | has("blocked")) then
          $event.requested_at != null
          and all($event.blocked[]; .start >= $event.requested_at and .end <= $pr.merged_at)
          else true end);
def valid_pr:
    (.number | valid_number) and (.created_at | utc) and (.merged_at | utc) and .created_at <= .merged_at;

def pr_metrics($event):
    . as $pr
    | if ($event | valid_event_for_pr($pr)) then . else error("Invalid lifecycle events for PR \($pr.number)") end
    | ($pr.reviews | map(select(.at >= $pr.created_at and .at <= $pr.merged_at)) | sort_by(.at)) as $reviews
    | ([($reviews[0].at // empty), ($event.reviewed_at // empty), ($event.fix_requested_at // empty)]
        | map(select(. >= $pr.created_at and . <= $pr.merged_at)) | min) as $review
    | ([($reviews[] | select(.state == "CHANGES_REQUESTED") | .at), ($event.fix_requested_at // empty)]
        | map(select(. >= $pr.created_at and . <= $pr.merged_at)) | min) as $fix
    | (if $fix != null and $event.fix_ready_at != null and $event.fix_ready_at < $fix
       then error("Fix handoff precedes first change request for PR \($pr.number)")
       else elapsed($fix; $event.fix_ready_at) end) as $fix_latency
    # The collector has already associated each run with this PR; repeat the
    # head and lifecycle bounds here so the metric layer stays fail-closed.
    | ($pr.ci | map(select(.sha == $pr.head_sha
        and .created_at >= $pr.created_at and .updated_at <= $pr.merged_at))
        | sort_by(.created_at, .id) | .[0]) as $ci
    | ($pr.commits | sort) as $commits
    | {
        number, head_sha, created_at, merged_at,
        first_commit_at: $commits[0], last_commit_at: $commits[-1], non_merge_commit_count: ($commits | length),
        first_review_at: $review, ci_run_id: $ci.id,
        pilot: (reduce ["review_started_at", "first_review_pass", "rework_rounds", "base_sync_count",
                "base_sync_equivalence"][] as $field ({};
                if $event | has($field) then . + {($field): $event[$field]} else . end)),
        metrics: {
            request_to_spec_seconds: elapsed($event.requested_at; $event.spec_ready_at),
            worker_queue_wait_seconds: elapsed($event.queued_at; $event.worker_started_at),
            implementation_time_seconds: elapsed($event.worker_started_at; $event.first_handoff_at),
            first_review_latency_seconds: elapsed($pr.created_at; $review),
            fix_latency_seconds: $fix_latency,
            ci_wait_seconds: elapsed($ci.created_at; $ci.updated_at),
            merge_lead_time_seconds: elapsed($pr.created_at; $pr.merged_at),
            rework: (if $fix != null then true
                     elif $review != null and $event.review_cycle_complete == true then false
                     else null end),
            blocked_time_seconds: (if ($event | has("blocked")) and $event.requested_at != null
                and $event.requested_at <= $pr.merged_at
                and all($event.blocked[]; .start >= $event.requested_at and .end <= $pr.merged_at)
                then $event.blocked | map(elapsed(.start; .end)) | add // 0 else null end),
            commit_span_proxy_seconds: elapsed($commits[0]; $commits[-1])
        }
    };

(if ($events | length) == 0 then []
 elif ($events | length) == 1 and ($events[0] | type) == "array" then $events[0]
 else error("Expected one metadata events array") end) as $ledger
| (map(.number)) as $cohort_numbers
| [$ledger[] | select(type == "object")
    | select(.number as $number | $cohort_numbers | index($number) != null)] as $matched_events
| (if ($matched_events | valid_events) then $matched_events
   else error("Invalid matched metadata events") end) as $event_rows
| (map(. as $pr |
    (if valid_pr then . else error("Invalid PR lifecycle for PR \(.number)") end) as $checked_pr
    | $checked_pr | pr_metrics(([$event_rows[] | select(.number == $checked_pr.number)][0] // {})))) as $prs
| ($prs | map(.metrics)) as $metrics
| ($metrics | map(.rework | select(. != null))) as $rework
| (elapsed($from; $until) / 86400) as $days
| {
    schema: "emo.dev-speed-baseline/v1",
    repository: $repository,
    local_git_head: $head,
    cohort: {from_utc: $from, until_utc_exclusive: $until, utc_days: $days, merged_pr_count: ($prs | length)},
    sources: {github: "PRs, non-merge PR commits, formal independent reviews, and ci.yml Actions runs",
              operator_events: (if ($events | length) == 0 then "not supplied" else "local timestamp ledger" end)},
    summary: {
        metrics: (reduce ["request_to_spec_seconds", "worker_queue_wait_seconds", "implementation_time_seconds",
            "first_review_latency_seconds", "fix_latency_seconds", "ci_wait_seconds", "merge_lead_time_seconds",
            "blocked_time_seconds", "commit_span_proxy_seconds"][] as $metric
            ({}; .[$metric] = ($metrics | map(.[$metric]) | duration_summary))),
        throughput_merged_prs_per_utc_day: (($prs | length) / $days),
        rework: {classified: ($rework | length), requested_changes: ($rework | map(select(.)) | length),
                 rate: (if $rework | length == 0 then null else ($rework | map(select(.)) | length) / ($rework | length) end)}
    },
    prs: $prs
}
