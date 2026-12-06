# Worker spec and timing card

Copy this before dispatch. Keep work notes in the authorized task system. Only
export the numeric PR ID, booleans, and UTC timestamps below; never export spec,
review, or message text, credentials, or private identifiers.

## Dispatch card

- **Outcome and acceptance evidence:** …
- **Acceptance-trap preflight (3 likely traps; if fewer, explain why):**
  1. Trigger: …; expected failure behavior: …; negative/boundary test: …; invariant: …; reviewer-first path: …
  2. Trigger: …; expected failure behavior: …; negative/boundary test: …; invariant: …; reviewer-first path: …
  3. Trigger: …; expected failure behavior: …; negative/boundary test: …; invariant: …; reviewer-first path: …
- **Base SHA / worktree / branch:** …
- **Allowed paths, shared-file owner, non-goals:** …
- **Independent research question / dependency gates / integration order:** …
- **Lightweight validation / heavy-slot owner and exact command:** …
- **First reviewer / PR watch owner / authorized merge owner:** …
- **First reviewable head and timestamp / current reviewed head:** …
- **base_sha / head_sha / cutoff SHA / head-change class / patch-id equivalence (if pure base sync):** …

A worker may start when the outcome, allowed paths, dependency gates and evidence
are clear. A heavy command may start only after the coordinator grants the single
slot. Before requesting merge, record the exact-head review and `just check`
evidence; repeat validation when the head changes.

## Five-PR pilot roster and record contract

The checked-in [roster](dev-speed-pilot.json) is the single source of truth for
enrollment order. At this head it contains zero enrolled PRs because the process
PR has not merged and the pilot has not started. After this PR merges, assign the
next five consecutive eligible independent, non-stacked PRs orders 1–5 at dispatch;
do not select by outcome or skip an enrolled PR that is slow, blocked, or reverted.
Each roster entry contains only `enrollment_order`, `number`, `enrolled_at`, and
`scope_class`; copy those enrollment fields into the local ledger below and keep
lifecycle evidence in the authorized task/PR record, not in a second numeric
ledger. The collector validates the roster before any GitHub collection: orders
must be unique and contiguous from 1, PR numbers must be unique, scope must be
allowed, and every row must contain all four fields. Every ledger row must repeat
those four values exactly; partial, duplicate, contradictory, or non-roster rows
fail collection. A missing ledger row contributes only the roster enrollment
fields and leaves lifecycle evidence unknown. A nonempty roster scopes pilot
evaluation to its PRs; an empty roster preserves the historical merged-PR baseline
but emits no per-PR `pilot` records and rejects any supplied ledger rows.
`evaluation_status` is `not_started`, `in_progress`, or `complete`.
`not_started` requires an empty roster; `in_progress` requires at least one entry
and may include all five while evaluation runs; `complete` requires exactly five
entries and a top-level `evaluation.dispositions` array with one
`keep_revert_disposition` for every enrolled PR, in enrollment order. The local
ledger must also contain a matching disposition for all five PRs; a complete
status without that disposition-backed evidence fails collection.

Use `scripts/dev/collect-dev-speed.sh --list-open-enrolled OWNER/REPO` to list
still-open enrolled PR numbers without collecting merged-cycle metrics. For a
normal report, optional `OPEN_JSON` is an array of unique enrolled PR numbers
still open at the cutoff. Evidence that also appears in the merged cohort is
contradictory and fails collection. The report preserves `null` when that
evidence was not supplied and `[]` when it was supplied and none remain open.

### Per-PR record fields

Every timestamp is UTC `YYYY-MM-DDTHH:MM:SSZ`. Omit a field when it is unknown;
never write a placeholder timestamp, `null`, or a guessed zero. Enrollment,
request/spec/queue, dispatch, and worker-start timestamps are pre-PR
implementation evidence and may precede PR creation. In contrast,
`first_handoff_at` and every review/fix/ready observation are PR-scoped: when
present they must be at or after GitHub `created_at` and no later than
`merged_at`. All other known lifecycle timestamps must also be no later than
merge. In particular:

- `number` identifies the PR. `enrollment_order` and `enrolled_at` are recorded
  when the PR enters the roster. `scope_class` is exactly `docs`, `code`, or
  `security_ci`, chosen from the accepted scope rather than the outcome.
- `dispatch_at` is when the coordinator dispatches the worker; `worker_started_at`
  is when that worker acknowledges starting. `first_handoff_at` is when the first
  reviewable head is published, and `review_started_at` is when the independent
  reviewer begins that exact-head review.
- `first_review_pass` is a boolean recorded only when the first independent review
  round has a definitive outcome: `true` means no changes were requested in that
  round; `false` means changes were requested. A missing field means unknown or
  not yet observed, not false.
- `rework_rounds` is the number of completed fix-and-re-review cycles after the
  first review round, not the number of commits or comments. `0` means the first
  and only review round required no changes; omit it until the review history
  needed to count cycles is complete.
- `base_sync_count` is the number of times the PR branch receives a base update
  after the first reviewable head. Reformatting or adding PR commits is not a
  base sync. Treat `base_sync_count`, `base_sync_equivalence`, and
  `base_sync_evidence` as one complete-history set: omit all three while the
  history is incomplete; when the count is known, include the evidence array and
  aggregate boolean, with exactly `base_sync_count` complete, distinct evidence
  entries. A sync's canonical identity is the tuple of `base_sha` and `head_sha`;
  patch IDs, conflict, and review fields describe that sync but cannot turn a
  repeated base/head pair into a distinct record.
  A known count of zero requires `base_sync_evidence: []` and
  `base_sync_equivalence: true`.
- `base_sync_equivalence` is `true` only when every recorded base sync has
  stable-patch-ID equivalence and a named targeted review of the base delta;
  `false` means at least one sync is non-equivalent or lacks that evidence. For
  a positive count, the evidence array preserves one metadata-only record per
  canonical sync identity; a missing `review_sha` means targeted review evidence
  is unavailable and therefore prevents aggregate equivalence.
- `reviewed_at` and `fix_requested_at` are the first formal review and first change
  request timestamps. Every raw GitHub review row must contain an object `user`,
  a positive integer `user.id`, a recognized GitHub `user.type` (`User`,
  `Bot`, `Organization`, or `EnterpriseUserAccount`), and a positive integer
  stable review `id`; missing, null, or malformed
  author metadata fails collection before any author/bot exclusion. Only valid
  non-author `User` rows reach metrics, while valid author
  and bot rows are excluded. Each review also keeps its `commit_id`, so a review
  can be bound to the exact head it inspected, and its stable `id`, so each
  change request stays individually traceable to the handoff that answers it.
  Review IDs are unique within one PR: the ID is the matching key between a
  change request and the handoff that answers it, so two reviews sharing one ID
  would make two change requests look like one and let a single handoff stand
  in for both. A repeated ID fails the whole evidence instead of being resolved
  by guessing. A pending GitHub review carries no
  submitted timestamp; it is excluded from submitted-review metrics instead of
  making the cohort uncollectable, and a pending row that does carry one
  contradicts that contract and fails the whole evidence instead of being
  dropped. Every other review state must carry a canonical UTC timestamp.
  Submitted independent GitHub `User` reviews are
  authoritative for review state and timing; missing or malformed review
  timestamps fail collection. When both `fix_requested_at` and GitHub
  `CHANGES_REQUESTED` evidence exist, they must identify the same first request
  or the record is rejected. Local evidence may fill a GitHub gap, but neither
  source silently overrides the other.
- `fix_ready_at` is the first candidate handed back for review after the known
  change request. `subsequent_fix_handoffs` records the later change requests and
  the candidate handed back for each of them, so first-fix latency stays
  independent of the latest request; it is a list of
  `{"requested_at", "ready_at", "review_id"}` records, one per later request.
  `review_id` is the stable GitHub review ID of the change request the handoff
  answers, so handoffs are matched to requests one by one and two requests that
  share an instant stay two distinct requests. A handoff without that ID, one
  naming an unknown request, one whose `requested_at` contradicts the request it
  names, and two handoffs for one request are each rejected instead of being
  guessed. The `review_id` is the handoff's identity, and identity is checked
  separately from order: two handoffs may not name the same request, but the
  order in which the ledger lists them does not decide which request a later
  handoff answers. The request order is decided by request time, with the
  stable review ID breaking ties between requests that share an instant, so a
  ledger that lists two simultaneous later requests in the opposite order is
  rejected rather than accepted as the request order.
  Every known change request must be answered by exactly one handoff:
  a request that was never handed back cannot be covered by another request's
  handoff, and more handoffs than requests is equally unresolvable, so both fail
  closed instead of letting an incomplete fix lifecycle look complete. A PR that
  records no handoff evidence at all is not contradictory — its fix lifecycle is
  simply unknown, and the missing endpoints stay absent rather than becoming a
  measured zero. All handoffs, the first round included, are ordered: every handoff is
  at or after its own request, a later handoff answers a later request, and no
  later round is handed back before the round before it.
  `ready_to_merge_at` is the final ready observation, recorded
  only when all emo non-waivable project gates have passed on one final head and
  base cutoff, the head has a fresh independent review, and there are no
  unresolved review threads. Recording the ready observation requires a submitted
  independent approval bound to the final head SHA; a review of an earlier commit
  is stale evidence, and no review is no evidence. That approval must also cover
  the last change request and its fix handoff: its timestamp must be at or after
  both, so an approval from before the final rework is stale evidence for this
  head even when it names the final SHA. Both boundaries are decided by time
  value, never by list position: the last request is the latest request by time
  and the last handoff is the latest handoff by time, so the boundary holds
  however the evidence was assembled. The PR head SHA must be a valid 40-hex
  value before it is compared with a review binding, so an empty SHA never
  matches another empty value. No authoritative GitHub review
  may postdate the final ready timestamp. If a review or change request invalidates an earlier
  ready observation, record the later verified handoff when required and replace
  the stale timestamp with the final re-ready timestamp; the latest known request
  without that handoff and re-ready evidence is invalid. GitHub-enforced checks and draft/Greptile
  blockers are recorded separately. `merged_at` is supplied by GitHub.
- `ci_flake_observations` is an array of metadata-only objects with `run_id`,
  `job_id`, `observed_at`, and `category`; use only observed nondeterministic or
  retry-related behavior. `category` is exactly `retry`, `infrastructure`, or
  `flaky_test`. Omit the field when no flake review has been performed, and use
  `[]` only for a completed review that observed none.
- `defect_categories` is the deduplicated, sorted array of category names actually
  found by review. Allowed values are `correctness`, `performance`, `security`,
  `privacy`, `documentation`, `process`, and `other`. `ci_observations` is an
  array of metadata-only objects with `run_id`, `job_id`, `head_sha`, and
  `conclusion`, never logs or message text. `conclusion` is exactly `success`,
  `failure`, `neutral`, `cancelled`, `skipped`, `timed_out`, `action_required`,
  or `stale`; every observation's `head_sha` must equal the PR's final
  `head_sha`, or the row is rejected. The `(run_id`, `job_id)` pair identifies
  one observed job, so that pair must be unique within the array: two rows
  naming the same job are one observation counted twice and are rejected.
  Two different jobs of the same run are two observations and stay valid.
- `base_sync_evidence` is an array with `base_sha`, `head_sha`, `old_patch_id`,
  `new_patch_id`, `equivalent`, and `conflict` for each sync, plus `review_sha`
  only when targeted review evidence exists. `conflict` is `true` when the base
  update required conflict resolution and `false` only when the sync was observed
  to be conflict-free; omit it when the conflict outcome is unknown. A missing
  `review_sha` means targeted review evidence is unavailable
  and makes `base_sync_equivalence` false, not unknown when the sync history itself
  is complete. These metadata preserve conflict and review evidence without storing
  diffs or review text.
- `keep_revert_disposition` is omitted until evaluation, and a ledger row that
  carries one before the roster evaluation is complete is rejected. It is then
  one of
  `keep`, `revert`, or `inconclusive`; it is a process decision, not a PR merge
  state. For a complete pilot, every ledger disposition must match the roster's
  `evaluation.dispositions` summary.

## Optional local timing ledger

Export one JSON array keyed by PR number. The example illustrates the field
shapes; omit unknown fields rather than writing placeholder dates, `null` or zero. Record
fresh UTC timestamps at the event (`date -u +%Y-%m-%dT%H:%M:%SZ` when recording
manually). Verify event attribution and SHA in the task record before export.

```json
[
  {
    "number": 91,
    "enrollment_order": 1,
    "enrolled_at": "2026-12-01T09:25:00Z",
    "scope_class": "code",
    "dispatch_at": "2026-12-01T09:50:00Z",
    "requested_at": "2026-12-01T09:30:00Z",
    "spec_ready_at": "2026-12-01T09:35:00Z",
    "queued_at": "2026-12-01T09:40:00Z",
    "worker_started_at": "2026-12-01T09:45:00Z",
    "first_handoff_at": "2026-12-01T10:00:00Z",
    "review_started_at": "2026-12-01T10:05:00Z",
    "first_review_pass": false,
    "rework_rounds": 1,
    "base_sync_count": 1,
    "base_sync_equivalence": false,
    "base_sync_evidence": [{"base_sha": "dddddddddddddddddddddddddddddddddddddddd", "head_sha": "cccccccccccccccccccccccccccccccccccccccc", "old_patch_id": "old-stable-patch-id", "new_patch_id": "old-stable-patch-id", "equivalent": true, "conflict": true}],
    "reviewed_at": "2026-12-01T10:10:00Z",
    "fix_requested_at": "2026-12-01T10:20:00Z",
    "fix_ready_at": "2026-12-01T10:37:00Z",
    "subsequent_fix_handoffs": [{"requested_at": "2026-12-01T10:42:00Z", "ready_at": "2026-12-01T10:46:00Z", "review_id": 106}],
    "ready_to_merge_at": "2026-12-01T10:50:00Z",
    "defect_categories": ["correctness"],
    "ci_observations": [{"run_id": 7, "job_id": 8, "head_sha": "cccccccccccccccccccccccccccccccccccccccc", "conclusion": "success"}],
    "ci_flake_observations": [],
    "review_cycle_complete": true,
    "blocked": [{"start": "2026-12-01T10:22:00Z", "end": "2026-12-01T10:30:00Z"}]
  }
]
```

Use `review_cycle_complete: true` only if the owner can account for change
requests from all review channels through merge. Supply `blocked` only if the
full request-to-merge window was tracked, including `requested_at`. Sort spans
by start and merge overlaps; `[]` denotes a fully observed PR with no blocked
interval.

Pass the local ledger as the fourth argument to the collector documented in
[Development speed](development-speed.md). The report emits derived metrics and
the metadata-only pilot record, not free-form task or review text. Every ledger
row must belong to the roster and repeat its enrollment fields exactly; unmatched,
partial, duplicate, or contradictory rows fail collection. Exactly one row is
allowed per enrolled PR: a second row for the same PR fails even when its other
metadata differs, so a contradictory duplicate disposition is never discarded
silently. Rows must follow
lifecycle order, keep PR-scoped observations within the PR's creation-to-merge
window, and keep all other known lifecycle timestamps no later than merge.
Invalid metadata fails collection rather than producing a duration.
