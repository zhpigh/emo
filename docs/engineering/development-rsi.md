# Development RSI: executable self-improvement loop

## Purpose

Development RSI (recursive self-improvement) turns each delivery into evidence for
the next one. The unit of improvement is not “more automation” by itself: it is a
repeatable loop that makes failures less likely, makes remaining risk visible,
and leaves a guard, decision record, or baseline behind.

This process is deliberately metadata-only. It does not add telemetry, does not
collect message content, and does not create a new side channel for PR or CI
data. Metrics come from GitHub metadata, CI results, benchmark artifacts, and
short human-written retrospectives.

## Non-goals

- RSI does not authorize autonomous merging or weakening a required check.
- RSI does not replace security review, architecture review, or owner decisions.
- RSI does not persist message bodies, filenames, attachment bytes, credentials,
  or full platform events in metrics or review artifacts.
- RSI does not optimize a single number at the expense of the invariants in
  [AGENTS.md](../../AGENTS.md).

## The loop

```text
Goal → Plan → Implement → Verify → Independent review → Fix
  ↑                                                  ↓
  └──────── Retrospective ← Guard / ADR / baseline ←┘
```

### 1. Goal

Write a falsifiable goal before implementation:

- user or operator problem;
- measurable outcome and baseline;
- explicit non-goals;
- affected invariants and trust boundaries;
- acceptance evidence and rollback condition.

A goal is ready when a reviewer can tell what changed, why it matters, and what
would prove it failed.

### 2. Plan

Create the smallest coherent PR plan:

- scope and file/crate boundaries;
- risk list, including untrusted input and credential paths;
- test strategy, including negative and boundary cases;
- independent reviewer and review focus;
- docs/ADR/baseline updates;
- rollout and rollback notes.

Planning must name the evidence expected at verification time. “Tests pass” is
not a plan unless the relevant failure modes are listed.

### 3. Implement

Implement behind the existing process model:

- one resident `emo-daemon` owns channel connections;
- CLI and MCP remain stateless Unix-socket clients;
- channel traffic remains outbound-only;
- no message body or credential reaches the store, logs, or test artifacts;
- unknown or malformed security-relevant input fails closed.

Prefer a guard-producing change over a fix that exists only in review comments.

### 4. Verify

Run the same gate locally and in CI:

```sh
just check
cargo build --workspace
```

`just check` is the completion gate: formatting, clippy with `-D warnings`,
workspace all-features tests, store architecture tests, and docs index/link
tests. CI must run this gate rather than maintaining a weaker duplicate.

Verification evidence in the PR must include the exact command, result, and any
intentional limitation. Tests must remain hermetic and must not require real
channel credentials or network access.

### 5. Independent review

Review is a separate evidence-producing step, not a self-check by the author.
The reviewer reads the diff, linked requirements, and prior failure classes with
fresh context.

Use [the review checklist](review-checklist.md) and classify each finding:

- **confirmed**: reproduced or directly demonstrated from the code path;
- **plausible**: credible but missing one piece of evidence;
- **rejected**: demonstrably false or outside the change, with a reason.

A confirmed P0/P1 finding blocks merge. A plausible finding needs an explicit
owner decision and follow-up, not a silent dismissal.

### 6. Fix

A fix must include:

- the smallest correct change;
- a regression test or executable guard for the failure mode;
- updated errors/status semantics if behavior changed;
- updated docs when an operator-visible contract changed;
- a short review response pointing to the new evidence.

Re-run independent review after substantive fixes. Do not treat an author reply
as reviewer confirmation.

### 7. Solidify: guard, ADR, or baseline

Every repeated or high-cost finding should leave at least one durable artifact:

- **guard**: a unit, integration, architecture, canary, or CI check that fails
  when the defect returns;
- **ADR**: a decision record when the fix encodes a lasting boundary or rejects
  an alternative;
- **baseline**: a benchmark or expected result when the risk is performance or
  resource regression;
- **checklist item**: a focused review prompt when the risk is not yet safely
  automatable.

The artifact must name the failure class it covers. A green but irrelevant test
is not coverage.

### 8. Retrospective

After each meaningful PR or at least weekly, complete a short
[retrospective](retrospective-template.md):

- record the metrics below with their evidence source;
- separate confirmed findings from accepted risk and unresolved questions;
- identify the process change, not only the code change;
- assign each improvement an owner, due point, and verification method;
- carry unfinished work into an explicit backlog.

The first sample is [the PR #4–#12 retrospective](2026-12-05-retrospective.md).
Worker interruptions follow the separate
[read-only recovery contract](worker-recovery.md); they are process evidence,
not a new runtime event stream.

## Metrics

Metrics are rolling and reported with their sample size. Do not compare numbers
without the same definition and cohort.

| Metric | Definition | Source | Initial target |
| --- | --- | --- | --- |
| Cycle time | PR creation timestamp to merge timestamp; report median and p90 for merged PRs. | GitHub PR metadata | p50 ≤ 1 business day; p90 ≤ 3 business days for normal changes |
| Rework rate | PRs requiring a post-review correctness or security fix ÷ PRs in the cohort. Count each PR once. | Review findings plus fix commits | ≤ 25% after three rounds |
| Review escape rate | Confirmed defects found after merge ÷ merged PRs in the cohort. | Post-merge issues, incidents, review corrections | ≤ 5% over a rolling 10-PR cohort |
| Flaky rate | CI runs with a non-deterministic failure ÷ completed CI runs. | GitHub Actions run history | ≤ 1%; every quarantine has an owner and expiry |
| Human approval dependency | Required manual approvals or manual gate-copying steps per PR. | Branch protection, PR timeline, retrospective | 100% required checks plus one independent review; zero avoidable manual gate copying |
| Guard coverage | Repeated finding classes with an automated guard ÷ repeated finding classes in the inventory. | Review checklist, tests, CI, ADR links | 100%; non-automatable classes need an ADR/checklist owner |
| Worker interruption / hostFault count | Dispatches with a confirmed unexpected stop, lost assignment, host fault, or start failure in the cohort; count each Dispatch once and classify the cause. | Native escalation, Orca dispatch metadata, retrospective | Establish a baseline; every event has triage evidence and an owner |
| Automatic recovery success rate | Escalation-triggered recoveries that resume or retry the same Task with verified progress ÷ recovery attempts. “Automatic” means no new owner prompt after the native escalation; it does not mean polling. | Recovery action/result records and subsequent `worker-show` / `worker-read` evidence | ≥ 90%; unknown outcomes are failures, not successes |
| Retry-chain breaker count | `--retry-of` chains that open the three-failed-start breaker in the cohort. | Orca dispatch failure history | 0 bypasses; every opening stops automatic retries and is reported |
| Disk-caused failure count | Worker interruptions or failed starts whose evidence identifies a full filesystem, ENOSPC, or disk-caused host fault. | Error metadata, `df -h` evidence, retrospective | 0; any occurrence gets a disk-capacity backlog item |

Additional diagnostic metrics may be added when they change a decision. Keep
raw data bounded and metadata-only; never add per-user or per-message tracking.

## Cadence and ownership

- **Per PR:** author owns goal, plan, verification, and review responses.
- **Per PR:** independent reviewer owns finding classification and the final
  review verdict.
- **Weekly:** coordinator reviews metrics, flaky tests, escaped defects, and
  overdue backlog items.
- **Before ready-to-merge:** merge current `master`, rerun `just check` and
  `cargo build --workspace`, and confirm CI on the exact head commit. Record the
  head SHA and the named independent reviewer in the PR.

## Current-HEAD merge gate (hard invariant)

The merge unit is the **current PR head SHA**, not "a green run somewhere in the
PR". The following rules are non-negotiable and are repeated in the
[review checklist](review-checklist.md):

1. **Current HEAD only.** Required checks must be green on the exact SHA being
   merged. A result from an earlier commit does not count. After any push, the
   prior verification and review evidence is invalid: rerun `just check`,
   `cargo build --workspace`, and CI on the new head, and obtain a fresh review.
2. **Never merge behind or conflicting.** If the branch is behind `master` or
   GitHub reports `CONFLICTING`, `BEHIND`, or `DIRTY`, stop: merge/rebase the
   current base, resolve conflicts, and rerun the full gate. A strict
   up-to-date policy must be configured in GitHub, not inferred from a local
   merge.
3. **Pinned required context.** The `pull_request` job name
   `Completion gate and workspace build` in
   [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) is a status-check
   context, not a display label. Do not rename or split it without a
   coordinated owner update to branch protection/rulesets. CI locally asserts
   the exact name through `scripts/dev/test-merge-readiness.sh` inside
   `just check`.
4. **No unresolved review work.** Unresolved review threads block merge. An
   approval attached to an older commit is stale and requires re-review after
   the new head is pushed. A confirming review must follow substantive fixes;
   an author reply is not reviewer confirmation.
5. **Named reviewer for high-risk work.** Security boundaries, credentials,
   channel transports, store schema, and CI/gate changes require an explicitly
   named independent reviewer in the PR's "Independent review focus" section.
   Self-review does not satisfy this rule.

Use the read-only inspector before claiming readiness:

```sh
scripts/dev/check-merge-readiness.sh <pr-number>
```

Run it from the base repository with authenticated `gh`; no PR checkout is
needed. It reports the remote head/base SHAs, behind count, mergeability,
aggregate required checks, unresolved threads, and approval freshness. Compare
the reported head to your local verification and review evidence yourself.
Exit `0` means the observed gates pass, `1` means blocked, and `2` means usage
error or unverifiable evidence (including a moving head/base or an incomplete
100-item page). It uses only `gh` read queries, never merges or writes. A
snapshot cannot authorize a merge or identify the designated risk reviewer;
verify that reviewer and recheck the head immediately before merge.

GitHub-side enforcement (required checks, strictness, stale-approval dismissal,
conversation resolution, administrator coverage) is **owner action**, not a
file change. The exact steps and the current measured gap are in
[branch protection settings](branch-protection.md). Do not write "protected" or
"enforced" in a PR until that verification has been performed.

## Ready-to-merge contract

A PR is ready only when all of the following are true:

1. Required CI is green on the exact current head SHA, and the branch is not
   behind or conflicting.
2. `just check` and `cargo build --workspace` pass after merging current
   `master`.
3. The PR template and review checklist are complete; N/A entries explain why.
4. Independent review has no unresolved confirmed P0/P1 finding, no unresolved
   review thread, and any approval is fresh for the current head.
5. A named independent reviewer is recorded for high-risk changes.
6. Repeated findings have a guard, ADR, baseline, or owned checklist item.
7. Docs/index/operator contracts match the implementation.
8. No message content, credential, or telemetry was introduced.
9. GitHub branch protection/ruleset owner actions are verified rather than
   assumed; see [branch protection settings](branch-protection.md).

RSI improves the process by making this contract executable and by measuring
where it still fails.
