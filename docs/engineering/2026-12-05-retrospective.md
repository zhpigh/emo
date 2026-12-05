# Round 1 retrospective: PR #4–#12

## Metadata

- Date: 2026-12-05
- Cohort: emo PR #4 through #12
- Scope: onboarding, WeChat desktop, WeCom, benchmark RSI, email, Discord,
  Telegram, Slack, and loopback webhook work
- Evidence: GitHub PR/review metadata, merged fix commits, local review
  artifacts, and the repository completion gate
- Reproducible cohort range: `424c36ddbb27e87633ee2c661f297595de227173` (PR #5
  merge, 2026-12-05 09:21:18 UTC) through
  `2eaa8ededefc84427a082b909880389ea76ddcef` (PR #9 merge, 2026-12-05
  12:25:59 UTC); PR #10 and #11 merge timestamps are included in the cycle-time
  sample, while #7–#9 and #12 were still open at the snapshot
- Snapshot provenance: the original exact `master` ref value and collection
  time were not retained. The range is bounded by the reflog entry updated at
  2026-12-05 12:08:04 UTC (`80cb1edf5017e165b8803229536a1a401c3461e4`, PR #11)
  and the next update at 12:26:26 UTC (`2eaa8ededefc84427a082b909880389ea76ddcef`,
  PR #9), rather than inferred from the PR timeline alone.

## Outcome

The cohort delivered broad channel and operator surface area quickly, but most
PRs needed a correctness or security hardening pass after initial review. The
recurring failures were boundary failures: fail-open defaults, acknowledging or
committing before enqueue, secret lifetime, mismatched client/daemon contracts,
untrusted MIME/identifier parsing, and incomplete guard/report validation.

The main process gap was that the local `just check` gate was the only reliable
completion signal. CI existed briefly during PR #4 and was then removed, so the
cohort has no consistent automated run history for flake or escape metrics.
This round makes the loop explicit and restores CI around the existing gate.

## Timeline and cycle time

Merged PR sample (creation to merge, UTC):

| PR | Created | Merged | Cycle time |
| --- | --- | --- | --- |
| #4 | 07:05:35 | 07:47:01 | 41m 26s |
| #5 | 07:12:58 | 09:21:18 | 2h 08m 20s |
| #6 | 07:18:17 | 08:42:23 | 1h 24m 06s |
| #10 | 11:21:01 | 11:53:27 | 32m 26s |
| #11 | 11:28:00 | 12:03:32 | 35m 32s |

For this five-PR sample, median cycle time is **41m 26s** and p90 is **2h 08m
20s**. PRs #7, #8, #9, and #12 were still open at the snapshot and are excluded
from cycle-time statistics.

## Metrics baseline

| Metric | Round 1 result | Evidence / limitation |
| --- | --- | --- |
| Cycle time p50 / p90 | 41m 26s / 2h 08m 20s | Five merged PRs; small sample |
| Rework rate | 8/9 PRs (88.9%) | #5–#12 each had a confirmed or independently identified hardening change; #4 did not |
| Review escape rate | Not measurable | No post-merge incident/defect baseline; review findings are not automatically escapes |
| Flaky rate | Not measurable | No retained CI run history for the cohort |
| Human approval dependency | 5/5 merges performed by `zhpigh` | Human merge dependency is clear; whether a separate approval was required is not captured |
| Guard coverage | Not yet numeric | Canary/no-persistence guards exist; benchmark guard is in open PR #7; no complete finding-class inventory existed |
| Worker interruption / hostFault count | 4 | Item 48 event `e444`: the Data-volume incident caused three worker `hostFault`s (PR #8, PR #9, and RSI) plus one onboarding worker failed start at `dispatch_input` |
| Automatic recovery success rate | Not yet measurable | Work continued after disk recovery, but there is not yet a completed eligible escalation-triggered attempt cohort with verified outcomes |
| Retry-chain breaker count | 0 observed for this event | No new Task/Run or breaker bypass was used |
| Disk-caused failure count | 4 | The same item 48 event `e444` cohort: three disk-caused worker host faults and one onboarding failed start |

These numbers are a baseline, not a performance claim. The first target is to
make the next cohort measurable with the same definitions.

## Confirmed findings and durable responses

| PR | Confirmed failure classes | Response and evidence |
| --- | --- | --- |
| #4 | No confirmed defect in the captured review. Setup was recognized for fail-closed config writes, non-creating store open, atomic Harness config updates, and reference-only credentials. | Keep these as checklist invariants; see [PR #4](https://github.com/zhpigh/emo/pull/4). |
| #5 | AX pointer lifetime, wrong-conversation send race, unknown lock state treated as unlocked, blocking AX work on runtime workers, duplicate delivery, unbounded dedupe state, and body-derived message IDs. | Fixed across `a7d5a50`, `b75f0fe`, `4a143c0`, and related commits; regression tests, privacy canaries, and docs now cover fail-closed lock state, bounded state, stable opaque IDs, and desktop IPC budgets. |
| #6 | `reply_to` could bypass the conversation allowlist; a non-char-boundary slice of an untrusted `req_id` could kill the gateway task. | Fixed in `3749b3b` and `58aa166`; reply targets are conversation-bound and frame identifiers are truncated safely. |
| #7 | Benchmark guard could pass with incomplete/malformed baseline or candidate metrics; canary coverage and timing path were incomplete. | Fixed in `f2edf41` and `e82774b`: strict metric validation, schema checks, expanded canary scans, and full-path MCP timing. |
| #8 | Forgeable external-send confirmation, reply redirection through `Message-ID`, header injection through `cc`/`bcc`, Bcc leakage, attachment bytes not bound to approval, unbounded inbound metadata, and request content persisted in SQLite. | Hardened in `6b6878d`; approval is daemon-controlled, recipients and headers are validated, MIME/wire parsing is bounded, and persistence/canary coverage was expanded. |
| #9 | Gateway sequence advanced before bounded enqueue, so a flooded queue could acknowledge and silently lose an event. | Fixed in `7f1e35d`; ACK/resume state now follows successful enqueue and recovery is covered by gateway tests. |
| #10 | Forum topic identity, anonymous senders, and malformed updates needed isolation and recovery fixes. A separate inbound-access concern remains: any Telegram user who finds the bot can message it. | Topic/anonymous/malformed-update fixes are in `3c20596`; inbound access policy remains an explicit backlog decision. |
| #11 | Slack review found ACK/enqueue ordering, unbounded ACK writes, reconnect backoff, app-DM reply identity, token validation, partial-environment credential zeroization, and mention parsing issues. | Fixed in `74f4a14`; queue, credential, and boundary regressions were added before merge. |
| #12 | A fixed loopback port allowed local port squatting and capture of webhook payloads. | Fixed in `2b3e80c`; the listener uses an ephemeral port published through a `0600` file in the `0700` run directory, with fail-closed gateway behavior and tests. |

## What worked

- Independent review repeatedly found high-value boundary defects before merge.
- Fixes generally added regression tests rather than only changing behavior.
- The no-message-persistence invariant and canary tests provided a strong
  shared guard across new channels.
- A single `just check` command gave authors and reviewers one local contract.

## Friction and failure modes

- Review findings clustered around the same eight classes; without a checklist,
  each PR rediscovered them independently.
- Several guards were too local: they tested a helper but not the full
  CLI/MCP/daemon/store path where leakage or miswiring occurred.
- Queue code often updated protocol state before confirming enqueue.
- Configuration and report parsing needed stricter “unknown means deny”
  behavior and clearer effective-decision output.
- Large channel PRs mixed implementation, transport, docs, and review fixes,
  increasing cycle time and review surface.

### Worker interruption: ENOSPC on 2026-12-05

- **Failure kind:** disk-caused worker interruptions (`ENOSPC` / no space left on
  device) across the Data-volume incident recorded in item 48 event `e444`.
- **Failure-state evidence:** event `e444` records three worker `hostFault`s
  (PR #8, PR #9, and RSI) and one onboarding worker failed start at
  `dispatch_input`; Data free space was approximately **2.5 GiB**.
- **Action:** with owner approval, cleaned only emo-generated idle Rust `target`
  directories and temporary review build caches whose ownership and idle state
  were confirmed. No source, credentials, chat records, active workspace, or
  non-emo data was deleted; work then continued from the verified state.
- **Post-cleanup evidence:** Data free space recovered to approximately
  **94 GiB**; this is a post-cleanup observation, not the failure-state reading.
- **Result:** the incident affected four Dispatches, not only the meta-RSI worker.
  The interruption exposed a missing process contract rather than a
  product-runtime defect.
- **Durable response:** [worker-recovery.md](worker-recovery.md), a read-only
  helper, and hermetic helper tests make triage evidence and breaker limits
  explicit without polling or a fictitious worker-failure webhook.

## Improvements installed by this PR

| Action | Verification |
| --- | --- |
| Define the goal-to-retrospective RSI loop and metric formulas | [development-rsi.md](development-rsi.md) |
| Add a PR template that requires evidence and review focus | [.github/pull_request_template.md](../../.github/pull_request_template.md) |
| Convert repeated findings into an independent review checklist | [review-checklist.md](review-checklist.md) |
| Add a reusable retrospective template | [retrospective-template.md](retrospective-template.md) |
| Restore CI around `just check` and `cargo build --workspace` | [.github/workflows/ci.yml](../../.github/workflows/ci.yml) |
| Index engineering process docs from the subsystem map | [docs index](../subsystems/README.md) |
| Codify read-only worker interruption triage, ENOSPC handling, and retry-chain limits | [worker-recovery.md](worker-recovery.md) |
| Provide read-only recovery evidence output with no mutating action path | `scripts/dev/worker-recovery.sh <dispatch-id>` and `scripts/dev/test-worker-recovery.sh` |

## Backlog

| Priority | Item | Success evidence |
| --- | --- | --- |
| P1 | Decide and implement Telegram inbound chat/sender policy, including deny-by-default behavior and docs. | Negative tests prove unapproved chats cannot enter the ring or create task facts. |
| P1 | Audit machine-readable config, guard, baseline, report, and IPC schemas for `deny_unknown_fields` or explicit versioning. | Unknown/missing/duplicate/wrong-type fields fail closed in boundary tests. |
| P1 | Add a candidate effective report with commit, schema, thresholds, exclusions, selected values, sample counts, and canary result. | A reviewer can reproduce the pass/fail decision from the report alone. |
| P2 | Build a finding-class-to-guard coverage inventory for the review checklist. | Every repeated class links to a test, CI check, ADR, or owned exception. |
| P2 | Revisit WeChat AX identity stability and last-millisecond wrong-conversation race. | Documented evidence or an enforced isolated-session guard closes the accepted risk. |
| P2 | Add CI flake ownership, quarantine expiry, and review-escape tracking. | Next retrospective reports both rates with run/PR evidence. |
| P2 | Require CI and independent review in branch protection. | A PR cannot merge with missing checks or unresolved confirmed P0/P1 findings. |
| P2 | Track disk-caused worker failures and review build-cache ownership. | Each ENOSPC has `df -h` evidence; any cleanup is owner-approved, emo-generated, and confirmed idle. |
| P2 | Turn repeated worker-recovery failures into a checklist or guard. | The next retrospective links each repeated failure class to its durable response. |

## Decisions

- Keep `just check` as the single completion gate; CI invokes it instead of
  duplicating a weaker command list.
- Keep RSI metadata-only and manual/CI-derived; do not add telemetry.
- Treat review escape rate and flaky rate as unknown until evidence exists,
  rather than reporting a misleading zero.
- Use native escalation as the worker-recovery hook. Orca has no worker-stopped
  event, so do not add polling automation or claim a worker-failure webhook.
- Never infer exit from silence or `unverifiable` liveness, and never bypass the
  three-failed-start retry-chain breaker with a new Task or Run.

## Next-round focus

1. Make every repeated review class map to an executable guard or an owned
   architecture/checklist decision.
2. Use CI history to establish flake and escape baselines, then reduce rework
   without lowering the independent-review bar.
