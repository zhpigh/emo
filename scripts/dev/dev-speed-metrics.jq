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
def unique_ids:
    # One identity per record. A record ID is the key that binds a change
    # request to the handoff that answers it, so two records may not share one
    # ID: a repeated ID would make two change requests look like one, and a
    # single handoff would then look like it answered both.
    #
    # Null IDs carry no identity. They are excluded from the comparison so a
    # shape that carries more than one null-ID record is not mis-killed as a
    # conflict, and a null ID is never usable as a matching key. The local
    # change-request placeholder is exactly such a record, so the legitimate
    # local-only request shape must survive this rule.
    if type == "array" then
        ([.[] | .id | select(. != null)]) as $ids
        | ($ids | length) == ($ids | unique | length)
    else false end;
def unique_observation_ids:
    # One row per observed CI job. A CI observation is identified by its
    # (run_id, job_id) pair, so two rows naming the same job would be one
    # observation counted twice. The pair is the identity, so uniqueness is
    # checked on the pair rather than on either half alone: two jobs in the
    # same run are two observations, and one job observed twice is one.
    if type == "array" then
        ([.[] | [.run_id, .job_id]]) as $keys
        | ($keys | length) == ($keys | unique | length)
    else false end;
def valid_review:
    type == "object" and keys == ["at", "commit_id", "id", "state"]
    # The stable GitHub review ID keeps each review individually traceable.
    # Two change requests that share an instant stay two distinct requests.
    # A review must carry a positive integer ID: a null ID carries no
    # identity, so it could never be matched to the handoff that answers it
    # and is rejected instead of being kept as an unusable row.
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
    # Uniqueness is enforced here, in the reviewer layer, because this is the
    # layer that hands the review IDs to the handoff matching below. A
    # duplicate ID would let one handoff stand in for two change requests, so
    # an incomplete fix lifecycle could look complete.
    type == "array" and all(.[]; valid_review) and unique_ids;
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
        and (.head_sha | sha) and (.conclusion | valid_ci_conclusion))
    # The (run_id, job_id) pair is the identity of an observation, so it is
    # checked for uniqueness in the layer that defines the observation.
    and unique_observation_ids;
def valid_flake_observations:
    type == "array" and all(.[];
        type == "object" and keys == ["category", "job_id", "observed_at", "run_id"]
        and (.run_id | valid_number) and (.job_id | valid_number)
        and (.observed_at | utc) and (.category | IN("retry", "infrastructure", "flaky_test")))
    # A flake observation identifies one job of one run, so the same identity
    # rule applies here.
    and unique_observation_ids;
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
    # The stable review ID is the identity of the request a handoff answers,
    # so two handoffs may not name the same request.
    #
    # The uniqueness check compares LENGTHS rather than the arrays themselves.
    # `unique` sorts its input, so comparing the two arrays would silently
    # require the IDs to be listed in ascending order as well. Identity and
    # order are different properties: identity says a request is named once,
    # order says which request a later handoff answers. Folding the order into
    # the identity check would mask the request-order check in the metric
    # layer, where the order is actually decided. The order of the handoffs is
    # therefore decided by the request order there, by request time.
    and ((map(.review_id) | length) == (map(.review_id) | unique | length))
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
        | map(select(.at >= $pr.created_at and .at <= $pr.merged_at))) as $reviews
    # The latest and the earliest review are decided by time value, never by
    # list position. GitHub's review list order is not a contract, so the
    # order the reviews arrive in must never decide which review is the
    # first one.
    | ([$reviews[].at] | max) as $latest_review
    | ([$reviews[].at] | min) as $first_review_at
    | ([($first_review_at // empty), ($event.reviewed_at // empty), ($event.fix_requested_at // empty)]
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
        and $event.fix_requested_at != ([$github_requests[].at] | min)
       then error("Conflicting change-request evidence for PR \($pr.number)")
       else true end) as $fix_evidence_consistent
    | (if ($event | has("fix_requested_at"))
            and $event.fix_requested_at >= $pr.created_at and $event.fix_requested_at <= $pr.merged_at
       then {id: null, at: $event.fix_requested_at} else null end) as $local_fix_request
    # The known change requests. GitHub evidence is authoritative; a local
    # request that agrees with the first GitHub request describes that same
    # request instead of adding a second one.
    # The list is NOT sorted here: sorting it would make the last element and
    # the latest request the same thing, which would let a position silently
    # stand in for a time. Every "first request" and "last request" below is
    # therefore selected by time value, so the order the evidence was
    # assembled in cannot decide a boundary.
    | (if ($github_requests | length) > 0 then $github_requests
       elif $local_fix_request != null then [$local_fix_request]
       else [] end) as $requests
    # The request identities are unique by construction: every request is
    # either a GitHub change request, whose stable review ID is already unique
    # because `valid_reviews` rejects a repeated review ID, or the single
    # local placeholder, which carries no review ID at all. So a null ID is
    # never a matching key, and no request can share an identity with another.
    # The first known request anchors first-fix latency, and the last known
    # request bounds the ready evidence. Both times are taken as the minimum
    # and the maximum over ALL known requests, never from a list position:
    # the request list is built from two sources with different shapes (GitHub
    # rows carrying a stable review ID, and a local placeholder without one),
    # so a position must never decide a time boundary.
    # The local placeholder carries a null review ID. It is only used when
    # GitHub reported no change request, so it never mixes with the GitHub
    # rows, and the minimum and the maximum stay correct either way. A null
    # ID is never usable as a matching key, so the placeholder can never be
    # matched to a handoff by identity.
    | ([$requests[].at] | min) as $fix
    # The request order used to number the rounds is the time order, decided
    # by value. The numbering exists only to compare rounds with each other,
    # so it is derived from the time ordering rather than from the order the
    # evidence arrived in.
    | ($requests | sort_by([.at, .id])) as $ordered_requests
    | ($requests | min_by([.at, .id])) as $first_request
    # The LAST request is the latest one by time, taken as the maximum over
    # all known requests. It is deliberately not the last element of the
    # request list: the list is assembled from two sources with different
    # shapes and arrives in whatever order the evidence was collected, so a
    # position must never decide a time boundary.
    | ($requests | max_by([.at, .id])) as $last_request
    | ($last_request.at // null) as $last_request_at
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
    # instead of being matched to a request by timestamp alone. The requests
    # are matched in time order, so a round's number means "the Nth request
    # by time" and the round ordering below compares rounds the same way.
    | ([$subsequent_handoffs[] as $handoff
        | ($ordered_requests | map(.id == $handoff.review_id) | index(true)) as $index
        | if $index == null then
            error("Subsequent fix handoff lacks change-request evidence for PR \($pr.number)")
          else
            {index: $index, id: $ordered_requests[$index].id,
             at: $ordered_requests[$index].at,
             requested_at: $handoff.requested_at, ready_at: $handoff.ready_at}
          end]) as $resolved_handoffs
    | (if any($resolved_handoffs[]; .requested_at != .at)
       then error("Fix handoff names a change request with another timestamp for PR \($pr.number)")
       else true end) as $handoff_request_times
    # The first candidate answers the first request. It is evidence only when
    # that request exists. The request is taken by its time rather than by its
    # position in the list, so the identity and the time always agree.
    | (if $fix == null or $event.fix_ready_at == null then []
       else [{index: 0, id: $first_request.id, at: $fix,
              requested_at: $fix, ready_at: $event.fix_ready_at}]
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
    # Every known request must be answered by exactly one handoff. This is
    # enforced here, on the complete request/handoff set, rather than assumed:
    # without it a request that was never handed back could be covered by a
    # later request's handoff, and the last-handoff boundary would then no
    # longer imply that every request was answered.
    #
    # The check is an exact set equality: the handoff request indices must be
    # exactly the request indices, each once. A missing handoff leaves an
    # index uncovered, and a redundant handoff repeats or adds one, so both
    # directions fail here.
    #
    # A handoff set that is present but incomplete is contradictory evidence
    # about the fix lifecycle, so it fails closed. A PR that supplies no
    # handoff evidence at all is not contradictory: the fix lifecycle is
    # simply unknown, and the missing endpoints stay null instead of becoming
    # a measured zero. The ready branch below requires the same coverage,
    # because a ready observation claims the whole fix lifecycle was answered.
    | (([$handoffs[].index] | sort) == [range(0; ($requests | length))]) as $handoff_coverage
    | (if (($handoffs | length) > 0) and ($handoff_coverage | not)
       then error("Incomplete fix handoff evidence for PR \($pr.number)")
       else true end) as $handoff_coverage_checked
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
            and $handoff_coverage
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
    # after that request (enforced above), so covering the last handoff also
    # covers the last request; the request boundary is still stated
    # explicitly.
    | ([$reviews[] | select(.state == "APPROVED"
        and (.commit_id | sha) and .commit_id == $pr.head_sha)]) as $exact_head_approvals
    # The last handoff is the LATEST handoff by time, taken as the maximum
    # over all handoffs for the same reason the last request is a maximum.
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
    # The qualifying run is the earliest one by (created_at, ID). The list is
    # sorted by that same key immediately before the position is taken, so the
    # position is derived from the value rather than assuming an order.
    | ($pr.ci | map(select(.sha == $pr.head_sha
        and .created_at >= $pr.created_at and .updated_at <= $pr.merged_at))
        | sort_by(.created_at, .id) | .[0]) as $ci
    | ($pr.commits | sort) as $commits
    # The commit span endpoints are the earliest and the latest commit time.
    # The list is sorted immediately before, so the positions are derived from
    # the values.
    | {
        number, head_sha, created_at, merged_at,
        first_commit_at: $commits[0], last_commit_at: $commits[-1],
        non_merge_commit_count: ($commits | length),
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
