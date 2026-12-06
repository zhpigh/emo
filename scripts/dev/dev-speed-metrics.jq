# Metadata-only development-speed metrics. Input: one projected PR per line.
# Output: emo.dev-speed-baseline/v1 JSON. No bodies, titles, or secrets are read.

def valid_number: type == "number" and . > 0 and floor == .;
def valid_nonnegative_integer: type == "number" and . >= 0 and floor == .;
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
def sha: type == "string" and test("^[a-f0-9]{40}$");
def nonempty_string: type == "string" and length > 0;
def valid_review_state:
    IN("APPROVED", "CHANGES_REQUESTED", "COMMENTED", "DISMISSED", "PENDING");
def valid_ci_conclusion:
    IN("success", "failure", "neutral", "cancelled", "skipped", "timed_out", "action_required", "stale");
def submitted_reviews:
    # A PENDING review has no submitted timestamp and is not review evidence.
    # It is excluded from submitted-review metrics so an ordinary pending
    # GitHub review cannot make an otherwise valid cohort uncollectable.
    [.[] | select(.state != "PENDING")];
def valid_review:
    type == "object" and keys == ["at", "commit_id", "id", "state"]
    # The stable GitHub review ID keeps each review individually traceable.
    # Two change requests that share an instant stay two distinct requests.
    and (.id | valid_number)
    and (.state | valid_review_state)
    # The commit binding is optional only when GitHub reports none; a review
    # that cannot be bound to a commit can never qualify as an exact-head
    # review.
    and ((.commit_id == null) or (.commit_id | sha))
    # A pending review is explicitly modelled: it carries no submitted
    # timestamp at all. Every other review state must carry one. A pending
    # row that carries a timestamp contradicts the pending contract, so the
    # whole evidence fails instead of the row being quietly excluded.
    and (if .state == "PENDING"
         then .at == null
         else (.at | utc) end);
def valid_reviews:
    type == "array" and all(.[]; valid_review);
def valid_timestamp_keys:
    ["enrolled_at", "requested_at", "spec_ready_at", "queued_at", "dispatch_at", "worker_started_at",
     "first_handoff_at", "review_started_at", "reviewed_at", "fix_requested_at",
     "fix_ready_at", "ready_to_merge_at"];
def valid_ready_to_merge_order:
    ordered(.first_handoff_at; .ready_to_merge_at)
    and ordered(.review_started_at; .ready_to_merge_at)
    and ordered(.reviewed_at; .ready_to_merge_at)
    and ordered(.fix_requested_at; .ready_to_merge_at)
    and ordered(.fix_ready_at; .ready_to_merge_at);
def valid_lifecycle_order:
    ordered(.enrolled_at; .dispatch_at)
    and ordered(.requested_at; .spec_ready_at)
    and ordered(.spec_ready_at; .queued_at)
    and ordered(.queued_at; .dispatch_at)
    and ordered(.dispatch_at; .worker_started_at)
    and ordered(.worker_started_at; .first_handoff_at)
    and ordered(.first_handoff_at; .review_started_at)
    and ordered(.review_started_at; .reviewed_at)
    and ordered(.first_handoff_at; .reviewed_at)
    and ordered(.reviewed_at; .fix_requested_at)
    and ordered(.fix_requested_at; .fix_ready_at)
    and valid_ready_to_merge_order;
def valid_scope_class:
    . == "docs" or . == "code" or . == "security_ci";
def valid_ci_observations:
    type == "array" and all(.[];
        type == "object" and keys == ["conclusion", "head_sha", "job_id", "run_id"]
        and (.run_id | valid_number) and (.job_id | valid_number)
        and (.head_sha | sha) and (.conclusion | valid_ci_conclusion));
def valid_flake_observations:
    type == "array" and all(.[];
        type == "object" and keys == ["category", "job_id", "observed_at", "run_id"]
        and (.run_id | valid_number) and (.job_id | valid_number)
        and (.observed_at | utc) and (.category | IN("retry", "infrastructure", "flaky_test")));
def base_sync_identity:
    [.base_sha, .head_sha];
def valid_base_sync_evidence:
    type == "array" and all(.[];
        . as $sync | type == "object"
        and all($sync | keys[]; IN("base_sha", "conflict", "equivalent", "head_sha", "new_patch_id", "old_patch_id", "review_sha"))
        and all(["base_sha", "equivalent", "head_sha", "new_patch_id", "old_patch_id"][]; . as $key | $sync | has($key))
        and ($sync.base_sha | sha) and ($sync.head_sha | sha)
        and (if has("review_sha") then .review_sha | sha else true end)
        and (if has("conflict") then .conflict | type == "boolean" else true end)
        and (.old_patch_id | nonempty_string) and (.new_patch_id | nonempty_string)
        and (.equivalent | type == "boolean")
        and (.equivalent == (.old_patch_id == .new_patch_id)));
def valid_base_sync_history:
    . as $event
    | if ($event | has("base_sync_count")) or ($event | has("base_sync_evidence"))
        or ($event | has("base_sync_equivalence")) then
        ($event | has("base_sync_count"))
        and ($event | has("base_sync_evidence"))
        and ($event | has("base_sync_equivalence"))
        and ($event.base_sync_count | valid_nonnegative_integer)
        and ($event.base_sync_equivalence | type == "boolean")
        and ($event.base_sync_evidence | valid_base_sync_evidence)
        and (($event.base_sync_evidence | length) == $event.base_sync_count)
        # A sync is identified by the observed base/head pair. Patch IDs,
        # conflict, and review fields describe that sync; they cannot turn a
        # repeated base/head pair into another sync.
        and (($event.base_sync_evidence | map(base_sync_identity) | unique | length)
            == $event.base_sync_count)
        and (if $event.base_sync_count == 0 then
            $event.base_sync_equivalence == true
        else
            $event.base_sync_equivalence == all($event.base_sync_evidence[];
                . as $sync | $sync.equivalent and ($sync | has("review_sha")))
        end)
      else true end;
def valid_subsequent_fix_handoffs:
    # Later change requests are handed back separately from the first fix, so
    # first-fix latency stays independent of the latest request. One handoff
    # per later request, in request order. Every handoff names the change
    # request it answers by its stable GitHub review ID, so two requests that
    # share an instant remain two distinct handoffs instead of collapsing
    # into one timestamped record.
    type == "array"
    and all(.[];
        type == "object" and keys == ["ready_at", "requested_at", "review_id"]
        and (.requested_at | utc) and (.ready_at | utc)
        and (.review_id | valid_number)
        and .requested_at <= .ready_at)
    and ((map(.review_id)) == (map(.review_id) | unique))
    and ((map(.requested_at)) == (map(.requested_at) | sort))
    and ((map(.ready_at)) == (map(.ready_at) | sort));
def valid_fix_handoff_rounds:
    # A later round needs the first-round handoff, so the first round takes
    # part in the same ordering validation as the later ones. The ordering
    # itself is checked where the rounds are matched to their requests.
    . as $event
    | (if ($event | has("subsequent_fix_handoffs"))
         and (($event.subsequent_fix_handoffs | length) > 0)
       then ($event | has("fix_ready_at")) and ($event.fix_ready_at | utc)
       else true end);
def roster_disposition($roster; $number):
    [($roster.evaluation.dispositions // [])[] | select(.number == $number)
        | .keep_revert_disposition] | .[0] // null;
def valid_events($roster):
    . as $ledger
    | ($roster.enrolled // []) as $roster_rows
    | if type != "array" then false
      else
        all(.[];
            . as $event
            | ($roster_rows | map(select(.number == $event.number))) as $matches
            | type == "object" and ($event.number | valid_number)
            and all(keys[]; IN("number", "enrollment_order", "enrolled_at", "scope_class", "requested_at",
                "spec_ready_at", "queued_at", "dispatch_at", "worker_started_at", "first_handoff_at",
                "review_started_at", "first_review_pass", "rework_rounds", "base_sync_count",
                "base_sync_equivalence", "base_sync_evidence", "reviewed_at", "fix_requested_at",
                "fix_ready_at", "subsequent_fix_handoffs", "ready_to_merge_at", "defect_categories",
                "ci_observations", "ci_flake_observations", "keep_revert_disposition", "review_cycle_complete", "blocked"))
            and (($matches | length) == 1)
            and has("enrollment_order") and has("enrolled_at") and has("scope_class")
            and ($event.enrollment_order == $matches[0].enrollment_order)
            and ($event.enrolled_at == $matches[0].enrolled_at)
            and ($event.scope_class == $matches[0].scope_class)
            and all(to_entries[] | select(.key as $key | valid_timestamp_keys | index($key) != null); .value | utc)
            and (if has("enrollment_order") then .enrollment_order | valid_number else true end)
            and (if has("scope_class") then .scope_class | valid_scope_class else true end)
            and (if has("first_review_pass") then .first_review_pass | type == "boolean" else true end)
            and valid_base_sync_history
            and (if has("rework_rounds") then .rework_rounds | valid_nonnegative_integer else true end)
            and (if has("defect_categories") then
                .defect_categories | type == "array"
                and all(.[]; IN("correctness", "performance", "security", "privacy", "documentation", "process", "other"))
                and (. == (. | unique)) and (. == (. | sort))
                else true end)
            and (if has("ci_observations") then .ci_observations | valid_ci_observations else true end)
            and (if has("ci_flake_observations") then .ci_flake_observations | valid_flake_observations else true end)
            and (if has("keep_revert_disposition") then
                # A disposition is an evaluation outcome. It exists only once the
                # roster evaluation is complete, and it must match the roster.
                ($roster.pilot.evaluation_status == "complete")
                and ($roster | has("evaluation"))
                and (.keep_revert_disposition | IN("keep", "revert", "inconclusive"))
                and (roster_disposition($roster; $event.number) == .keep_revert_disposition)
                else true end)
            and (if has("subsequent_fix_handoffs") then
                (.subsequent_fix_handoffs | valid_subsequent_fix_handoffs)
                and valid_fix_handoff_rounds
                else true end)
            and (if has("review_cycle_complete") then .review_cycle_complete | type == "boolean" else true end)
            and (if has("blocked") then .blocked | type == "array" and all(.[];
                type == "object" and keys == ["end", "start"] and (.start | utc) and (.end | utc)
                and .start <= .end) and (. == sort_by(.start))
                and (. as $spans | all(range(1; length); $spans[. - 1].end <= $spans[.].start))
                else true end)
            and valid_lifecycle_order)
        # One ledger row per PR. The count of rows is compared with the count of
        # unique PR numbers, so a second row for the same PR fails closed even
        # when its other metadata differs.
        and ((map(.number) | length) == (map(.number) | unique | length))
      end;
def valid_complete_evaluation($roster):
    . as $events
    | if $roster.pilot.evaluation_status != "complete" then
          ($roster | has("evaluation") | not)
      else
          ($roster.evaluation.dispositions // []) as $declared
          | ($declared | map({key: (.number | tostring), value: .keep_revert_disposition})
              | from_entries) as $dispositions
          | (($declared | map(.number)) == ($roster.enrolled | map(.number)))
            and all($roster.enrolled[];
                . as $enrolled
                | any($events[];
                    .number == $enrolled.number
                    and has("keep_revert_disposition")
                    and .keep_revert_disposition == $dispositions[($enrolled.number | tostring)]))
      end;
def valid_event_for_pr($pr):
    . as $event
    | valid_lifecycle_order
      # Enrollment, request/spec/queue, dispatch, and worker start may precede PR
      # creation. They remain separate pre-PR implementation evidence, but no
      # known lifecycle timestamp may be after merge.
      and all([$event.enrolled_at, $event.requested_at, $event.spec_ready_at,
          $event.queued_at, $event.dispatch_at, $event.worker_started_at,
          $event.first_handoff_at, $event.review_started_at, $event.reviewed_at,
          $event.fix_requested_at, $event.fix_ready_at, $event.ready_to_merge_at][];
          if . == null then true else . <= $pr.merged_at end)
      # Handoff and all review/fix/ready observations are PR-scoped and therefore
      # cannot predate creation. Missing endpoints remain unknown, never zero.
      and all([$event.first_handoff_at, $event.review_started_at, $event.reviewed_at,
          $event.fix_requested_at, $event.fix_ready_at, $event.ready_to_merge_at][];
          if . == null then true
          else . >= $pr.created_at and . <= $pr.merged_at end)
      and (if ($event | has("subsequent_fix_handoffs")) then
          all($event.subsequent_fix_handoffs[];
              .requested_at >= $pr.created_at and .requested_at <= $pr.merged_at
              and .ready_at >= $pr.created_at and .ready_at <= $pr.merged_at)
          else true end)
      and (if ($event | has("blocked")) then
          $event.requested_at != null
          and all($event.blocked[]; .start >= $event.requested_at and .end <= $pr.merged_at)
          else true end)
      and (if ($event | has("ci_observations")) then
          all($event.ci_observations[]; .head_sha == $pr.head_sha)
          else true end)
      and (if ($event | has("ci_flake_observations")) then
          all($event.ci_flake_observations[]; .observed_at >= $pr.created_at and .observed_at <= $pr.merged_at)
          else true end);
def valid_pr:
    . as $pr
    | (.number | valid_number) and (.created_at | utc) and (.merged_at | utc) and .created_at <= .merged_at
      # The head SHA must be a valid 40-hex value before it can be compared
      # with any review binding. An empty or malformed head never matches.
      and (.head_sha | sha)
      and (.reviews | valid_reviews)
      and all(.reviews | submitted_reviews[];
          .at >= $pr.created_at and .at <= $pr.merged_at);

def pilot_record($event):
    reduce ["enrollment_order", "enrolled_at", "scope_class", "dispatch_at", "worker_started_at",
        "first_handoff_at", "review_started_at", "first_review_pass", "rework_rounds",
        "base_sync_count", "base_sync_equivalence", "base_sync_evidence", "reviewed_at",
        "fix_requested_at", "fix_ready_at", "subsequent_fix_handoffs", "ready_to_merge_at",
        "defect_categories", "ci_observations", "ci_flake_observations",
        "keep_revert_disposition"][] as $field ({};
        if $event | has($field) then . + {($field): $event[$field]} else . end);

def pr_metrics($event):
    . as $pr
    | if ($event | valid_event_for_pr($pr)) then . else error("Invalid lifecycle events for PR \($pr.number)") end
    | ($pr.reviews | submitted_reviews
        | map(select(.at >= $pr.created_at and .at <= $pr.merged_at))
        | sort_by([.at, .id])) as $reviews
    | ([$reviews[].at] | max) as $latest_review
    | ([($reviews[0].at // empty), ($event.reviewed_at // empty), ($event.fix_requested_at // empty)]
        | map(select(. >= $pr.created_at and . <= $pr.merged_at)) | min) as $review
    # Submitted independent GitHub reviews are authoritative for change-request
    # timing. Local evidence may fill a GitHub gap, but contradictory sources
    # fail closed instead of letting either source make the metric pass.
    # Every GitHub change request keeps its stable review ID, so two requests
    # that share an instant stay two distinct requests instead of collapsing
    # into a single timestamped one.
    | [$reviews[] | select(.state == "CHANGES_REQUESTED") | {id, at}] as $github_requests
    | (if ($event | has("fix_requested_at")) and ($github_requests | length) > 0
        and $event.fix_requested_at >= $pr.created_at and $event.fix_requested_at <= $pr.merged_at
        and $event.fix_requested_at != $github_requests[0].at
       then error("Conflicting change-request evidence for PR \($pr.number)")
       else true end) as $fix_evidence_consistent
    | (if ($event | has("fix_requested_at"))
            and $event.fix_requested_at >= $pr.created_at and $event.fix_requested_at <= $pr.merged_at
       then {id: null, at: $event.fix_requested_at} else null end) as $local_fix_request
    # The known change requests, in request order. GitHub evidence is
    # authoritative; a local request that agrees with the first GitHub request
    # describes that same request instead of adding a second one.
    | (if ($github_requests | length) > 0 then $github_requests
       elif $local_fix_request != null then [$local_fix_request]
       else [] end) as $requests
    | ($requests[0].at // null) as $fix
    | (if ($event | has("subsequent_fix_handoffs")) then $event.subsequent_fix_handoffs
       else [] end) as $subsequent_handoffs
    | (if ($event | has("fix_ready_at")) and $fix == null
       then error("Fix handoff lacks change-request evidence for PR \($pr.number)")
       else true end) as $fix_handoff_supported
    | (if $fix == null and ($subsequent_handoffs | length) > 0
       then error("Fix handoff lacks change-request evidence for PR \($pr.number)")
       else true end) as $subsequent_requires_change_request
    # Every later handoff names the change request it answers by its stable
    # GitHub review ID. A handoff that names no known request fails closed
    # instead of being matched to a request by timestamp alone.
    | ([$subsequent_handoffs[] as $handoff
        | ($requests | map(.id == $handoff.review_id) | index(true)) as $index
        | if $index == null then
            error("Subsequent fix handoff lacks change-request evidence for PR \($pr.number)")
          else
            {index: $index, id: $requests[$index].id, at: $requests[$index].at,
             requested_at: $handoff.requested_at, ready_at: $handoff.ready_at}
          end]) as $resolved_handoffs
    | (if any($resolved_handoffs[]; .requested_at != .at)
       then error("Fix handoff names a change request with another timestamp for PR \($pr.number)")
       else true end) as $handoff_request_times
    # The first candidate answers the first request. It is evidence only when
    # that request exists.
    | (if $fix == null or $event.fix_ready_at == null then []
       else [{index: 0, id: $requests[0].id, at: $fix, requested_at: $fix,
              ready_at: $event.fix_ready_at}]
       end) as $first_handoffs
    | ($first_handoffs + $resolved_handoffs) as $handoffs
    # Handoffs follow the request order: no handoff is handed back before its
    # own request, every later handoff answers a later request, and no later
    # round is handed back before the round before it.
    | (if any($handoffs[]; .ready_at < .at)
       then error("Fix handoff precedes its change request for PR \($pr.number)")
       else true end) as $handoff_request_order
    | (if any(range(1; ($handoffs | length)); $handoffs[.].index <= $handoffs[. - 1].index)
       then error("Fix handoffs do not follow the change-request order for PR \($pr.number)")
       else true end) as $handoff_request_sequence
    | (if any(range(1; ($handoffs | length)); $handoffs[.].ready_at < $handoffs[. - 1].ready_at)
       then error("Fix handoff precedes the previous round for PR \($pr.number)")
       else true end) as $handoff_round_order
    # First-fix latency measures the candidate handed back for the first known
    # request, and only while the handoff ordering above holds. Later requests
    # never move it.
    | (if $fix != null and ($first_handoffs | length) > 0
       then elapsed($fix; $first_handoffs[0].ready_at) else null end) as $fix_latency
    # ready_to_merge_at is the final ready observation, not a stale earlier
    # observation. No authoritative GitHub review may postdate it, every known
    # change request needs exactly one verified handoff at or before it, and a
    # fresh independent exact-head review must approve the final head.
    | (if $event.ready_to_merge_at != null
       then ($latest_review == null or $latest_review <= $event.ready_to_merge_at)
            and (([$handoffs[].index] | sort) == [range(0; ($requests | length))])
            and (all($handoffs[]; .ready_at <= $event.ready_to_merge_at))
       else true end) as $ready_state_valid
    | (if $ready_state_valid then true
       else error("Stale or unverified ready-to-merge evidence for PR \($pr.number)")
       end) as $ready_evidence_checked
    # A qualifying review is a submitted independent approval bound to the
    # exact final head. Both sides of that binding must be valid 40-hex
    # values before they are compared, so an empty or malformed SHA never
    # matches another empty value. A review of any earlier commit is stale
    # evidence, and a PR with no qualifying review has no proven fresh
    # exact-head review. Recording a ready observation asserts the emo
    # contract, so it always requires this evidence, independently of whether
    # the duration itself is measurable. The approval must also cover the last
    # change request and its fix handoff: an approval that predates the final
    # rework is not evidence for this head. Both boundaries are inclusive, so
    # an approval at the same instant as the request or the handoff is ordered
    # evidence. Every known request is answered by exactly one handoff at or
    # after that request, so covering the last handoff also covers the last
    # request; the request boundary is still stated explicitly.
    | ([$reviews[] | select(.state == "APPROVED"
        and (.commit_id | sha) and .commit_id == $pr.head_sha)]) as $exact_head_approvals
    | ($requests[-1].at // null) as $last_request_at
    | ([$handoffs[].ready_at] | max) as $last_handoff_at
    | (if $event.ready_to_merge_at != null
       then any($exact_head_approvals[];
           .at <= $event.ready_to_merge_at
           and ($last_request_at == null or .at >= $last_request_at)
           and ($last_handoff_at == null or .at >= $last_handoff_at))
       else true end) as $ready_review_qualified
    | (if $ready_review_qualified then true
       else error("Ready-to-merge lacks a fresh independent exact-head review for PR \($pr.number)")
       end) as $ready_review_checked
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
        metrics: {
            request_to_spec_seconds: elapsed($event.requested_at; $event.spec_ready_at),
            worker_queue_wait_seconds: elapsed($event.queued_at; $event.worker_started_at),
            implementation_time_seconds: elapsed($event.worker_started_at; $event.first_handoff_at),
            first_review_latency_seconds: elapsed($pr.created_at; $review),
            fix_latency_seconds: $fix_latency,
            ci_wait_seconds: elapsed($ci.created_at; $ci.updated_at),
            ready_to_merge_time_seconds: elapsed($event.first_handoff_at; $event.ready_to_merge_at),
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
    }
    | if ($event | has("enrollment_order")) then . + {pilot: pilot_record($event)} else . end;

(if ($events | length) == 0 then []
 elif ($events | length) == 1 and ($events[0] | type) == "array" then $events[0]
 else error("Expected one metadata events array") end) as $ledger
| ($roster.enrolled // []) as $roster_rows
| (if ($roster_rows | length) == 0 and ($ledger | length) > 0
   then error("Metadata events supplied with an empty enrollment roster")
   else true end) as $empty_roster_checked
| (if ($ledger | valid_events($roster)) then $ledger
   else error("Invalid metadata events") end) as $event_rows
| (if ($event_rows | valid_complete_evaluation($roster)) then true
   else error("Complete pilot evaluation lacks matching keep/revert dispositions") end) as $complete_evaluation_checked
# An empty roster preserves the historical all-merged baseline and emits no
# per-PR pilot records. A nonempty roster scopes this report to enrolled PRs.
| (if ($roster_rows | length) == 0 then .
   else map(. as $pr | select(any($roster_rows[]; .number == $pr.number)))
   end) as $scoped_prs
# Still-open cutoff evidence and the merged cohort are mutually exclusive for the
# same PR. Reject contradictory input rather than reporting both states.
| (if $open_prs == null then true
   elif any($scoped_prs[]; .number as $number | ($open_prs | index($number)) != null)
   then error("Open enrolled-PR evidence overlaps the merged cohort")
   else true end) as $open_cohort_checked
| ($scoped_prs | map(. as $pr |
    (if valid_pr then . else error("Invalid PR lifecycle for PR \(.number)") end) as $checked_pr
    | ([$event_rows[] | select(.number == $checked_pr.number)]) as $matching_rows
    # One ledger row per PR: a second row is never ignored silently.
    | (if ($matching_rows | length) > 1
       then error("Duplicate lifecycle rows for PR \($checked_pr.number)")
       else true end) as $unique_event_row
    | ($matching_rows[0]
       // ([$roster_rows[] | select(.number == $checked_pr.number)][0] // {})) as $event
    | $checked_pr | pr_metrics($event))) as $prs
| ($prs | map(.metrics)) as $metrics
| ($metrics | map(.rework | select(. != null))) as $rework
| (elapsed($from; $until) / 86400) as $days
| {
    schema: "emo.dev-speed-baseline/v1",
    repository: $repository,
    local_git_head: $head,
    cohort: {from_utc: $from, until_utc_exclusive: $until, utc_days: $days, merged_pr_count: ($prs | length)},
    pilot_roster: {
        schema: $roster.schema,
        evaluation_status: $roster.pilot.evaluation_status,
        target_size: $roster.pilot.target_size,
        enrolled_count: ($roster_rows | length),
        enrolled_numbers: ($roster_rows | map(.number)),
        still_open_enrolled_numbers: (if $open_prs == null then null else $open_prs | sort end)
    },
    sources: {github: "PRs, non-merge PR commits, formal independent reviews, and ci.yml Actions runs",
              operator_events: (if ($events | length) == 0 then "not supplied" else "local timestamp ledger" end)},
    summary: {
        metrics: (reduce ["request_to_spec_seconds", "worker_queue_wait_seconds", "implementation_time_seconds",
            "first_review_latency_seconds", "fix_latency_seconds", "ci_wait_seconds",
            "ready_to_merge_time_seconds", "merge_lead_time_seconds",
            "blocked_time_seconds", "commit_span_proxy_seconds"][] as $metric
            ({}; .[$metric] = ($metrics | map(.[$metric]) | duration_summary))),
        throughput_merged_prs_per_utc_day: (($prs | length) / $days),
        rework: {classified: ($rework | length), requested_changes: ($rework | map(select(.)) | length),
                 rate: (if $rework | length == 0 then null else ($rework | map(select(.)) | length) / ($rework | length) end)}
    },
    prs: $prs
}
