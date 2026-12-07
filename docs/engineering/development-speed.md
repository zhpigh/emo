# Development speed (RSI)

Measure where work waits, then shorten those waits without trading away correctness,
privacy, review, or the required `just check` gate. These are retrospective team
measures, not individual performance scores. Use the
[worker spec and timing card](worker-spec-template.md) for every pilot PR.

## Metric contract

Use UTC wall-clock seconds. Historical evidence comes from GitHub or explicitly
linked operator timestamps, never inferred from task titles or message text. A
missing endpoint is `null`, not zero. Invalid lifecycle order, PR-scoped events
before creation, events after merge, or malformed metadata fail collection rather
than emitting impossible durations. Report `n`, median (mean of the middle two
for even `n`), and nearest-rank p90 for durations. Durations can overlap; do not
sum them into a lead time.

| Metric | Start → end and source |
| --- | --- |
| Request-to-spec | Coordinator records `requested_at` when the request is accepted into the work queue → `spec_ready_at` when the dispatchable spec is frozen; local timing card. |
| Worker queue wait | `queued_at` when spec and dependencies are ready and the worker enters the dispatch queue → `worker_started_at` when the assigned worker acknowledges starting; coordinator/worker receipts recorded on the card. Not the build-slot queue. |
| Implementation time | `worker_started_at` → `first_handoff_at` when the worker publishes the first reviewable head; worker records the handoff timestamp and SHA in the work record. This is elapsed time, not effort. |
| First-review latency | GitHub PR `created_at` → earliest formal, submitted, non-bot, non-author GitHub review `submitted_at` or independent decision recorded as `reviewed_at`/`fix_requested_at` on the card, within the PR's open-to-merge window. A comment or receipt alone is not a review. Pre-PR review can reduce wait, but is outside this measure. |
| Fix latency | First authoritative GitHub `CHANGES_REQUESTED` review, or independent `fix_requested_at` only when GitHub has no such evidence → `fix_ready_at` when a candidate addressing that first request is handed back for review, no later than merge. If both sources exist they must agree on the first request. Both endpoints must be known; no request is not a zero-second fix. Later change requests never move this measure. Every known change request keeps its stable GitHub review ID, and every handoff names the request it answers by that ID, so two requests that share an instant stay two distinct requests and one handoff never answers two requests. Review IDs are unique within one PR, so two change requests sharing one ID fail closed instead of letting one handoff stand in for both. |
| CI wait | For the earliest qualifying `ci.yml` Actions run (by `created_at`, then ID), `created_at` → `updated_at`, a completion-time proxy. Require `pull_request`, final PR head SHA, completed, attempt 1, association with this PR through the run's `pull_requests` list or the PR check rollup's Actions run links, and both endpoints in the open-to-merge window. Includes queue and run time; excludes reruns, push runs, stale heads, runs for another PR and checks finishing after merge. It does not prove a green gate. |
| Ready-to-merge time | The first reviewable `first_handoff_at` → final `ready_to_merge_at`, when all emo non-waivable project gates are green on the same final head/base cutoff, exact-head independent review is fresh, and unresolved review threads are zero. Recording a ready observation requires a submitted independent approval bound to the final head SHA; a review of any earlier commit is stale evidence and no review at all is no evidence. That approval must also cover the last change request and its fix handoff: its timestamp must be at or after both, so an approval that predates the final rework is stale evidence for this head even though it names the final SHA. Every known change request requires its own verified handoff at or after that request and at or before the final ready timestamp, so a request that was never handed back cannot be covered by another request's handoff; more handoffs than requests is equally unresolvable and fails closed. Any authoritative GitHub review after the ready timestamp, including a later approval or change request, invalidates that ready observation until a later final ready timestamp is recorded. The last request and the last handoff are decided by time value, never by list position, so the approval boundary holds however the evidence was assembled. Both endpoints are local metadata; this is not merge lead time. |
| Merge lead time | GitHub PR `created_at` → `merged_at`. This remains the baseline's lead-time measure and must not be relabeled ready-to-merge time. |
| Throughput | PRs with `merged_at` in `[from, until)` divided by the window length in 24-hour days, including quiet time. Count each PR once, regardless of base branch. |
| Rework rate | PRs with at least one recorded change request / PRs classifiable for the window. A change request is sufficient positive evidence. A PR is a known negative only if an independent review exists and the owner attests `review_cycle_complete`; silent or partial review history is unknown. Report coverage alongside the rate. |
| Blocked time | Sum disjoint `blocked` intervals from accepted request to merge for hard blockers (dependency, decision, or heavy slot) with no useful in-scope work remaining. Coordinator records the start when progress stops and the end when it can resume. Omit unless the ledger covers the full window; explicit `[]` means observed zero. Overlapping causes count once. |

The report also gives a **commit-span proxy**: earliest to latest GitHub PR
non-merge commit author date. One commit gives a span of zero. It is not
implementation time; backdating, rebases and later fixes can distort it.

Whenever both timestamps are present, the collector requires these lifecycle
orderings: `enrolled_at ≤ dispatch_at`; `requested_at ≤ spec_ready_at`;
`spec_ready_at ≤ queued_at`; `queued_at ≤ dispatch_at`;
`dispatch_at ≤ worker_started_at`; `worker_started_at ≤ first_handoff_at`;
`first_handoff_at ≤ review_started_at`; `review_started_at ≤ reviewed_at`;
`first_handoff_at ≤ reviewed_at`; `reviewed_at ≤ fix_requested_at`;
`fix_requested_at ≤ fix_ready_at`; and `first_handoff_at`, `review_started_at`,
`reviewed_at`, `fix_requested_at`, and any `fix_ready_at` must each be at or
before the final `ready_to_merge_at`. GitHub review timestamps are validated
before use; a missing or malformed timestamp fails collection rather than
removing the review from history. GitHub `CHANGES_REQUESTED` evidence is
authoritative when present, and contradictory local `fix_requested_at` evidence
is rejected. No authoritative GitHub review may postdate the final
`ready_to_merge_at`; later review evidence means the recorded ready observation
was not final. If any known change request exists, ready evidence also requires a
verified handoff at or after the latest request and at or before the final ready
timestamp. A PR with several change requests records the first candidate in
`fix_ready_at` and every later request's handoff in `subsequent_fix_handoffs`;
first-fix latency therefore stays independent of the latest request. Handoffs are
matched to requests one by one through the stable GitHub review ID: a handoff
without that ID, one naming an unknown request, one whose timestamp contradicts
the request it names, and two handoffs for one request are each rejected instead
of being guessed. The stable review ID is the handoff's identity, and identity
is checked separately from order: two handoffs may not name the same request,
but the order the ledger lists them in never decides which request a later
handoff answers. The request order is decided by request time, with the stable
review ID breaking ties between requests that share an instant, so a ledger
listing two simultaneous later requests in the opposite order is rejected.
Review IDs are unique within one PR, so two change requests
sharing one ID fail closed at the reviewer layer rather than being resolved by
guessing. Every known change request must be answered by exactly one handoff: a
request that was never handed back cannot be covered by another request's
handoff, and more handoffs than requests is equally unresolvable, so both fail
closed instead of letting an incomplete fix lifecycle look complete. A PR that
records no handoff evidence at all is not contradictory: its fix lifecycle is
simply unknown, and the missing endpoints stay absent rather than becoming a
measured zero. All handoffs, the first round included, take part in one
ordering: every handoff is at or after its own request, a later handoff answers
a later request, and no later round is handed back before the round before it.
First-fix latency is measured only while that ordering holds. A ready
observation also requires an independent approval of the final head whose
timestamp is at or after the last change request and at or after the last fix
handoff, so an approval from before the final rework is stale evidence for this
head. Both boundaries are decided by time value and never by list position: the
last request is the latest request by time and the last handoff is the latest
handoff by time, so the boundary holds however the evidence was assembled.
Those two boundaries are inclusive, matching the ordering above. In
particular, a GitHub review or change request after an earlier ready
observation invalidates that observation until the timestamp is replaced by a
later verified re-ready; a stale timestamp never produces a duration. Every
known lifecycle timestamp must be no later than `merged_at`. Enrollment,
request/spec/queue, dispatch, and worker-start timestamps are pre-PR
implementation evidence and may precede creation. `first_handoff_at` and all
review/fix/ready observations are PR-scoped and must be at or after `created_at`;
GitHub review timestamps have the same creation-to-merge bounds. A pending GitHub
review carries no submitted timestamp; it is excluded from submitted-review
metrics instead of making the cohort uncollectable, and a pending row that does
carry one contradicts that contract and fails the whole evidence rather than
being dropped. Every other review state must carry a canonical UTC timestamp.
The PR head SHA must be a valid 40-hex value before it is compared with any
review binding, on the collector path and on the standalone validator entry, so
an empty SHA never matches another empty value. Missing
endpoints do not assert an ordering. If either ready-metric endpoint is missing,
`ready_to_merge_time_seconds` is `null` and contributes no sample to the summary.
The pilot report must show ready-to-merge coverage next to p50/p90 and must not
substitute merge lead time when that coverage is incomplete.

## Baseline: 2026-12-05 00:00–19:00 UTC

The [JSON snapshot](dev-speed-baseline.json) covers 14 merged PRs (#4–#7, #9–#12,
#14–#18, #22); open and unmerged PRs are out of cohort. Reproduce from repo root:

```sh
scripts/dev/collect-dev-speed.sh zhpigh/emo 2026-12-05T00:00:00Z 2026-12-05T19:00:00Z
scripts/dev/test-dev-speed.sh
```

The first command performs read-only GitHub API/GraphQL queries and local
`git rev-parse HEAD`.
It verifies that HEAD resolves in the requested repository before recording
provenance. The merged cohort comes from GitHub's eventually consistent
server-side merged-PR search. Each pass checks page counts, `incomplete_results`,
uniqueness and completeness. The collector compares complete sorted PR-number
arrays from up to three passes and requires two consecutive passes to match;
otherwise it fails without a report. This is a bounded best-effort stability
check, not a snapshot-consistency guarantee: concurrent changes can still produce
a stable but incomplete view. GitHub's `merged:` search upper bound is inclusive
while the documented cohort is half-open `[from, until)`, so cohort membership is
decided from each PR's authoritative `merged_at`: a PR merged exactly at `until`
leaves the cohort instead of failing collection as a changed search result. Each
returned PR record is validated before that cohort decision: the returned number
must equal the queried number and both timestamps must be canonical UTC. A
record that answers a different PR or carries a malformed timestamp is changed
or malformed evidence and fails closed instead of quietly leaving the cohort and
looking like a successful but empty collection; only a valid record outside the
half-open window is excluded. A PR
at GitHub's 250-commit pagination cap fails
closed because truncation cannot be distinguished from a complete 250-commit PR.
CI runs must link to the intended PR through Actions metadata or the PR check
rollup. Raw review rows are validated before author/bot exclusion: every row must
have an object `user`, a positive integer `user.id`, a recognized GitHub
`user.type` (`User`, `Bot`, `Organization`, or `EnterpriseUserAccount`), and a
positive integer stable review `id`. Only
valid non-author `User` rows reach metrics; a malformed row fails collection
instead of disappearing. Each review keeps its `commit_id` so a review can be
bound to the exact PR head it inspected, and its stable `id` so each change
request stays individually traceable to the handoff that answers it; a pending
review carries no submitted timestamp and is excluded from submitted-review
metrics rather than making the
cohort uncollectable. Event ledgers are validated in full
against the enrollment roster, so malformed, partial, duplicate, contradictory,
or non-roster rows fail collection rather than being silently ignored. One ledger
row is allowed per enrolled PR: a second row for the same PR fails even when its
other metadata differs, so a contradictory duplicate disposition can never be
discarded silently.

It uses existing `gh` access; it does not log in, write files, or access channel credentials.
GitHub REST returns full objects to `gh` in memory; field projection happens
before shell processing. No titles, text, author identities, or credentials are
emitted in the report; it does not fetch issue comments or logs. Run on demand,
not as telemetry. GitHub can change its historical records; the recorded head
identifies the local checkout, not the remote API snapshot. A later checkout may
report a different `local_git_head`; compare the cohort and metric fields when
reproducing. The second command uses an offline fixture, not GitHub.

| Metric | Coverage | Baseline |
| --- | ---: | --- |
| Merge lead time | 14/14 | p50 **1h 18m 02.5s**; p90 **2h 51m 54s** |
| Ready-to-merge time | 0/14 | Unmeasured; no historical handoff/ready endpoints |
| Throughput | 14 merges / 19h | **17.68 PRs per 24h** at this window's pace; not a sustained rate |
| CI wait (completion proxy) | 4/14 | p50 **2m 24.5s**; p90 **3m 03s** |
| Commit span (not implementation time) | 14/14 | p50 42m 45.5s; p90 2h 43m 20s |
| Request-to-spec, worker queue, implementation, first review, fix, blocked time | 0/14 each | Unmeasured; no qualifying evidence |
| Rework rate | 0/14 | Unmeasured; no classifiable review cycles |

Only four PRs have qualifying CI evidence, so the CI duration cannot explain
lead time for the whole cohort. The biggest measurement gap is off-GitHub
handoff/review timing. This is not evidence that those stages took zero time.
The checked-in cohort has no ready-to-merge timestamps, so that metric is
unmeasured rather than zero.

## Pilot roster and metadata validation

The checked-in [five-PR roster](dev-speed-pilot.json) is the only enrollment
source. The collector validates it before collection: each entry must contain
exactly `enrollment_order`, `number`, `enrolled_at`, and `scope_class`; orders
are unique and contiguous from 1; PR numbers are unique; and scope is `docs`,
`code`, or `security_ci`. Every supplied ledger row must match exactly one roster
entry and repeat all four enrollment values. Partial, duplicate, contradictory,
and non-roster rows are rejected. A nonempty roster scopes the report and summary
to enrolled PRs. The empty checked-in roster preserves the historical all-merged
baseline, emits no per-PR `pilot` records, and rejects any supplied ledger rows;
it does not claim that the pilot started or completed. `evaluation_status` is
`not_started`, `in_progress`, or `complete`; `complete` additionally requires a
top-level `evaluation.dispositions` array covering all five enrolled PRs in
enrollment order and matching `keep_revert_disposition` values in the local
ledger. A ledger disposition is an evaluation outcome, so it is rejected before
the roster evaluation is complete. Five enrollments alone never constitute a
completed keep/revert evaluation.

To list enrolled PRs that remain open at a cutoff, run:

```sh
scripts/dev/collect-dev-speed.sh --list-open-enrolled zhpigh/emo
```

The normal collector accepts optional `EVENTS.json`, `ROSTER.json`, and
`OPEN_JSON` arguments after the time window. `OPEN_JSON` is an array of unique
enrolled PR numbers still open at the cutoff. Evidence that overlaps the merged
cohort is contradictory and fails collection. The report stores `null` when this
evidence is omitted and `[]` when it was supplied and no enrolled PR remains
open; neither value is inferred from merged-cycle data.

Metadata vocabularies are closed. Defect categories are `correctness`,
`performance`, `security`, `privacy`, `documentation`, `process`, and `other`;
CI conclusions are `success`, `failure`, `neutral`, `cancelled`, `skipped`,
`timed_out`, `action_required`, and `stale`; flake categories are `retry`,
`infrastructure`, and `flaky_test`. Every `ci_observations[].head_sha` must equal
the PR's final `head_sha`. The `(run_id`, `job_id)` pair identifies one observed
job, so that pair must be unique within `ci_observations` and within
`ci_flake_observations`; two rows naming the same job are one observation
counted twice and fail collection. Unknown values are omitted rather than
replaced with a synthetic category, and malformed metadata fails collection.

## Gate enforcement: live GitHub versus emo policy

Live branch-protection snapshot, captured 2026-12-06 UTC from
`GET /repos/zhpigh/emo/branches/master/protection`:

- GitHub-enforced required status check: **`Greptile Security`**, app ID `867647`.
- `enforce_admins` is `false`.
- `required_pull_request_reviews` is absent; GitHub does not currently require a
  pull-request review.

The following are **emo non-waivable project policy**, not currently
GitHub-required checks: exact-head hosted CI, current-base-plus-head hosted CI,
`just check`, unresolved-thread checks, and a fresh independent exact-head review.
They remain mandatory for emo work even though branch protection does not enforce
them. Draft status and a neutral Greptile result are separate blockers; neither
is evidence that an emo project gate passed. This document does not change branch
protection or authorize bypassing any gate.

## Default workflow

1. **Spec and split.** Copy the timing card and complete its acceptance-trap
   preflight; define allowed files, non-goals, evidence and dependency gates once.
   Run research alongside implementation
   when it can answer an independent question; don't parallelize an unresolved
   interface decision. Give each lane its own worktree and branch at a recorded
   base SHA. Reserve shared files (schema, lockfile, CI, indexes) for one owner;
   agree merge order up front. Don't build on pending PRs unless explicitly stacked.
2. **Review before the heavy slot.** Publish the first reviewable SHA, assign an
   independent reviewer, and keep reading, formatting or fixing in parallel with
   CI where possible. Record findings and the SHA inspected; changes invalidate
   the old exact-head sign-off. Recheck base drift and overlapping files before
   final validation; refresh evidence if the head changes.
3. **One heavy slot.** The coordinator alone grants one machine-wide slot for
   heavy build/test commands. Queue a named owner, SHA and exact command; while
   waiting do lightweight checks or review. Run `just check` for the final
   candidate and report its actual result; release the slot on completion or
   yield. Never make a second heavy job the fallback.
4. **One base cutoff; classify re-review.** In the PR Verification section,
   record `base_sha` and `head_sha` for the first reviewable head, then record one
   final base cutoff SHA before final validation. Sync at most once to that cutoff;
   if the base advances afterward, assess once rather than chasing it indefinitely.
   Classify each new head as `substantive`, `pure base sync`, or `unclassified`.
   Substantive PR changes or changed risk boundaries require a full independent
   review and both emo CI gates again. For a claimed pure base sync, compute
   stable patch IDs for `git diff --binary <old-base> <old-head>` and
   `git diff --binary <new-base> <new-head>`; only equal IDs support equivalence.
   Otherwise classify as substantive. Even when equivalent, a named independent
   reviewer must inspect the base delta, overlapping files, and conflict
   resolution. Exact-head CI, integration CI, `just check`, unresolved-thread
   checks, and fresh independent review are emo non-waivable policy gates; they
   are not all currently required by GitHub branch protection.
5. **Watch, don't serially poll.** Assign the PR owner to an existing CI/review
   notification route or a bounded `gh pr checks <number> --watch` process while
   useful work continues. On wake, re-read the current head with
   `gh pr view <number> --json headRefOid,reviewDecision,mergeStateStatus` and
   confirm the GitHub-required check and emo CI evidence belong to it. A check
   watcher is not a review watcher; use review-request notifications for those. The owner handles fixes
   and re-review; leave merge to its authorized owner.

## Review and retrospective

- **Review:** Is the review on the current SHA? Are base, owned files and any
  integration conflicts recorded? Does the final head have the required gate
  and evidence, with no skipped privacy/isolation checks? If changes are
  required, log the first request and fix handoff, then re-review the new head.
- **Retro:** Record cohort window, opened/still-open work excluded from the
  merged cohort, coverage, p50/p90 and rework numerator/denominator. Name the
  largest confirmed avoidable wait, cause, owner and experiment. Check that any
  improvement didn't come from scope shifting, weaker review, or skipped gates.

**Next experiment — five-PR pilot:** The pilot starts only after this process PR
merges. Enroll the next five consecutive eligible independent, non-stacked PRs at
dispatch, without outcome-based selection. Eligible means the scope is classifiable
as docs, code, or security/CI; list still-open enrolled PRs at the cutoff. The
checked-in [roster](dev-speed-pilot.json) is the single source of truth for
enrollment order and currently contains zero enrolled PRs. Add each enrolled PR's
record to the worker timing ledger and collector input; do not create a second
ledger. The full per-PR contract, including missing-versus-zero rules, is in the
[worker spec and timing card](worker-spec-template.md#five-pr-pilot-roster-and-record-contract).
Report ready-to-merge p50/p90 with coverage, first-review coverage, rework,
overlapping waits as a union, CI/flake observations, and base-sync evidence. Emo's
non-waivable hard gates are exact-head CI, current-base-plus-head CI, `just check`,
unresolved-thread checks, and fresh independent exact-head review; equivalent pure
base syncs also require targeted independent review of the base delta.

**Keep/revert:** The pilot is not complete at this head, and no keep/revert result
is claimed. Evaluate it only after all five enrolled PRs have reached a
disposition. Keep only if all five emo hard gates hold, there are no P0/P1 escapes
or privacy/invariant regressions, first-review coverage is at least 4/5, and
ready-to-merge p50 is at or below **3,746.0 seconds**. That provisional target is
calculated as `4,682.5 × 0.80` from the checked-in 14-PR merge-lead p50; the p90
reference is **10,314 seconds**. These are process thresholds, not a claim that
merge lead time and ready-to-merge time are the same metric. The 14-PR rework
baseline has 0/14 classifiable observations and is unmeasured, not a measured
zero rework rate. Report pilot rework with its own coverage, but do not call
positive pilot rework worse against this baseline or use rework as a keep/revert
gate until comparable baseline evidence is actually classifiable. If a decision
depends on that comparison, mark it inconclusive pending such evidence. Revert
only the added process steps if ready-to-merge p50 exceeds 4,682.5 seconds, an emo
hard gate is bypassed, or a review/security/privacy escape occurs. Treat the
result as inconclusive if ready-to-merge coverage is below 4/5, PRs remain
unmerged, or scope mix is materially incomparable; missing data is not zero.
