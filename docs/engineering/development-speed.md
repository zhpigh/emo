# Development speed (RSI)

Measure where work waits, then shorten those waits without trading away correctness,
privacy, review, or the required `just check` gate. These are retrospective team
measures, not individual performance scores. Use the
[worker spec and timing card](worker-spec-template.md) for every pilot PR.

## Metric contract

Use UTC wall-clock seconds. Historical evidence comes from GitHub or explicitly
linked operator timestamps, never inferred from task titles or message text. A
missing endpoint is `null`, not zero. Invalid lifecycle order, events after merge,
or malformed rows for a cohort PR fail collection rather than emitting impossible
durations. Report `n`, median (mean of the middle two for even `n`), and
nearest-rank p90 for durations. Durations can overlap; do not sum them into a lead
time.

| Metric | Start → end and source |
| --- | --- |
| Request-to-spec | Coordinator records `requested_at` when the request is accepted into the work queue → `spec_ready_at` when the dispatchable spec is frozen; local timing card. |
| Worker queue wait | `queued_at` when spec and dependencies are ready and the worker enters the dispatch queue → `worker_started_at` when the assigned worker acknowledges starting; coordinator/worker receipts recorded on the card. Not the build-slot queue. |
| Implementation time | `worker_started_at` → `first_handoff_at` when the worker publishes the first reviewable head; worker records the handoff timestamp and SHA in the work record. This is elapsed time, not effort. |
| First-review latency | GitHub PR `created_at` → earliest formal, submitted, non-bot, non-author GitHub review `submitted_at` or independent decision recorded as `reviewed_at`/`fix_requested_at` on the card, within the PR's open-to-merge window. A comment or receipt alone is not a review. Pre-PR review can reduce wait, but is outside this measure. |
| Fix latency | First `CHANGES_REQUESTED` review or independent `fix_requested_at` → `fix_ready_at` when a candidate addressing that first request is handed back for review, no later than merge. Both endpoints must be known; no request is not a zero-second fix. |
| CI wait | For the earliest qualifying `ci.yml` Actions run (by `created_at`, then ID), `created_at` → `updated_at`, a completion-time proxy. Require `pull_request`, final PR head SHA, completed, attempt 1, association with this PR through the run's `pull_requests` list or the PR check rollup's Actions run links, and both endpoints in the open-to-merge window. Includes queue and run time; excludes reruns, push runs, stale heads, runs for another PR and checks finishing after merge. It does not prove a green gate. |
| Merge lead time | GitHub PR `created_at` → `merged_at`. |
| Throughput | PRs with `merged_at` in `[from, until)` divided by the window length in 24-hour days, including quiet time. Count each PR once, regardless of base branch. |
| Rework rate | PRs with at least one recorded change request / PRs classifiable for the window. A change request is sufficient positive evidence. A PR is a known negative only if an independent review exists and the owner attests `review_cycle_complete`; silent or partial review history is unknown. Report coverage alongside the rate. |
| Blocked time | Sum disjoint `blocked` intervals from accepted request to merge for hard blockers (dependency, decision, or heavy slot) with no useful in-scope work remaining. Coordinator records the start when progress stops and the end when it can resume. Omit unless the ledger covers the full window; explicit `[]` means observed zero. Overlapping causes count once. |

The report also gives a **commit-span proxy**: earliest to latest GitHub PR
non-merge commit author date. One commit gives a span of zero. It is not
implementation time; backdating, rebases and later fixes can distort it.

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
a stable but incomplete view. A PR at GitHub's 250-commit pagination cap fails
closed because truncation cannot be distinguished from a complete 250-commit PR.
CI runs must link to the intended PR through Actions metadata or the PR check
rollup, and event ledgers are matched to cohort PR numbers before validation so
malformed unrelated rows do not block a window.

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
| Throughput | 14 merges / 19h | **17.68 PRs per 24h** at this window's pace; not a sustained rate |
| CI wait (completion proxy) | 4/14 | p50 **2m 24.5s**; p90 **3m 03s** |
| Commit span (not implementation time) | 14/14 | p50 42m 45.5s; p90 2h 43m 20s |
| Request-to-spec, worker queue, implementation, first review, fix, blocked time | 0/14 each | Unmeasured; no qualifying evidence |
| Rework rate | 0/14 | Unmeasured; no classifiable review cycles |

Only four PRs have qualifying CI evidence, so the CI duration cannot explain
lead time for the whole cohort. The biggest measurement gap is off-GitHub
handoff/review timing. This is not evidence that those stages took zero time.

## Default workflow

1. **Spec and split.** Copy the timing card; define allowed files, non-goals,
   evidence and dependency gates once. Run research alongside implementation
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
   review and both CI gates again. For a claimed pure base sync, compute stable
   patch IDs for `git diff --binary <old-base> <old-head>` and
   `git diff --binary <new-base> <new-head>`; only equal IDs support equivalence.
   Otherwise classify as substantive. Even when equivalent, a named independent
   reviewer must inspect the base delta, overlapping files, and conflict
   resolution. Exact-head CI, integration CI, `just check`, unresolved-thread
   checks, and named independent review for high-risk work are never waived.
5. **Watch, don't serially poll.** Assign the PR owner to an existing CI/review
   notification route or a bounded `gh pr checks <number> --watch` process while
   useful work continues. On wake, re-read the current head with
   `gh pr view <number> --json headRefOid,reviewDecision,mergeStateStatus` and
   confirm the required checks belong to it. A check watcher is not a review
   watcher; use review-request notifications for those. The owner handles fixes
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

**Next experiment — five-PR pilot:** Enroll the next five consecutive eligible
PRs at dispatch, without outcome-based selection. Eligible means an independent,
non-stacked slice whose scope is classifiable as docs, code, or security/CI; list
still-open enrolled PRs at the cutoff. Reuse this worker timing card, PR template,
and collector; do not create a second ledger. Record `review_started_at`,
`first_review_pass`, `rework_rounds`, `base_sync_count`, and
`base_sync_equivalence` only when observed; unknown values remain missing, never
zero or inferred. Keep acceptance-trap prose in task/PR records, not the exported
numeric ledger. Report ready-to-merge p50/p90, first-review coverage, rework,
overlapping waits as a union, and base-sync evidence. Hard gates are exact-head
CI, integration CI, `just check`, and targeted review for equivalent pure base
syncs, all 5/5; high-risk work retains a named independent reviewer.

**Keep/revert:** Keep the pilot only if all five hard gates hold, there are no
P0/P1 escapes or privacy/invariant regressions, first-review coverage is at
least 4/5, rework does not worsen, ready-to-merge p50 is at most 3,087.6 seconds
(20% below the report's descriptive 3,859.5-second ten-PR baseline), and p90 is
no worse than 10,314 seconds. Revert only the added process steps if p50 exceeds
3,859.5 seconds, a hard gate is bypassed, or a review/security/privacy escape
occurs. Treat the result as inconclusive if coverage is below 4/5, PRs remain
unmerged, or scope mix is materially incomparable; missing data is not zero.
The ten-PR experiment remains the longer-term criterion.
