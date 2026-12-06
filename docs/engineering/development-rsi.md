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
workspace all-features tests, store/Webhook/Xiaohongshu architecture tests,
docs index/link tests, development-speed collector tests, the static isolation
`audit-guard`, and worker-recovery helper tests. CI must run this gate rather
than maintaining a weaker duplicate.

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
| Human approval dependency | Required manual approvals or manual gate-copying steps per PR. | Branch protection, PR timeline, retrospective | 100% of GitHub-required checks pass; one independent exact-head review under emo policy; zero avoidable manual gate copying |
| Guard coverage | Repeated finding classes with an automated guard ÷ repeated finding classes in the inventory. | Review checklist, tests, CI, ADR links | 100%; non-automatable classes need an ADR/checklist owner |
| Worker interruption / hostFault count | Dispatches with a confirmed unexpected stop, lost assignment, host fault, or start failure in the cohort; count each Dispatch once and classify the cause. | Native escalation, Orca dispatch metadata, retrospective | Establish a baseline; every event has triage evidence and an owner |
| Automatic recovery success rate | Eligible escalation-triggered recovery attempts that resume or retry the same Task with verified progress ÷ all eligible escalation-triggered recovery attempts in the same cohort. Coordinator- or owner-triggered attempts are excluded. “Automatic” means no new owner prompt after the native escalation; it does not mean polling. | Recovery action/result records and subsequent `worker-show` / `worker-read` evidence | ≥ 90%; unknown outcomes are failures, not successes |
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
- **Before ready-to-merge:** merge current `master` through the single-cutoff
  process, rerun `just check` and `cargo build --workspace`, and confirm CI on the
  exact head and current-base-plus-head candidates.

## Ready-to-merge contract

A PR is ready only when all of the following are true:

1. GitHub-enforced required checks are green on the current head. The live
   2026-12-06 branch-protection snapshot requires only `Greptile Security` (app ID
   `867647`); that snapshot is not a promise about future settings.
2. Emo non-waivable project gates are green: exact-head hosted CI,
   current-base-plus-head hosted CI, `just check`, and
   `cargo build --workspace` on the final candidate.
3. The PR template and review checklist are complete; N/A entries explain why.
4. A fresh independent exact-head review has no unresolved confirmed P0/P1
   finding, and unresolved review-thread checks are clear.
5. Repeated findings have a guard, ADR, baseline, or owned checklist item.
6. Docs/index/operator contracts match the implementation.
7. No message content, credential, or telemetry was introduced.

The live snapshot has `enforce_admins=false` and no required pull-request
reviews, so GitHub does not enforce items 2–4 for every PR. They remain emo
policy and must not be described as GitHub-required checks. Draft status and a
neutral Greptile result are separate blockers. Record `ready_to_merge_at` only
when the emo project contract above is satisfied on one final head/base cutoff;
do not substitute the PR merge timestamp or merge lead time. The collector
enforces item 4 mechanically: recording a ready observation requires a submitted
independent approval bound to the final head SHA, so a review of an earlier
commit is stale evidence and no review at all is no evidence. That approval must
also cover the last change request and its fix handoff, so an approval from
before the final rework is stale evidence for this head even when it names the
final SHA. The coverage is enforced, not assumed: every known change request
must be answered by exactly one handoff, so a request that was never handed
back cannot be covered by another request's handoff, and the last-request and
last-handoff boundaries are decided by time value rather than by list position.
A handoff's identity and its order are separate properties: the stable review
ID says which request a handoff answers, and the request order is decided by
request time, so a ledger that lists two simultaneous later requests in the
opposite order is rejected instead of redefining the request order.

RSI improves the process by making this contract executable and by measuring
where it still fails.
