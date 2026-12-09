# ADR 0011: Isolation audit and guard

- Status: accepted
- Date: 2026-12-05

## Context

The 2026-12-05 isolation RSI design report defines a closed loop: audit →
regression or violation → hypothesis → controlled experiment → keep only
provable improvements → tighten or hold the guard → find the next weak point.
The performance line already has `emo-bench`, `perf-guard.json`, a committed
baseline, and a blocking CI gate. Isolation had no equivalent, and the known
WeChat GUI adapter debt was only described in prose.

The report also requires that audit probes remain read-only, in-memory, and
budgeted; that zero-occupancy be a hard gate; and that unavailable real-host
evidence be called **未验证** rather than a pass.

## Decision

1. **`emo audit isolation` is a read-only command family.** It never changes
   TCC state, unlocks a session, takes focus, synthesizes input, hooks a
   process, reads a screenshot/clipboard, or writes message content. It has two
   explicit profiles:
   - `static` (default) inspects repository source paths, crate manifests, and
     private-directory metadata. It is the CI profile.
   - `host` adds read-only macOS session, owner-attestation, AX-grant-scope,
     boundary, readiness, and recovery probes. Missing or unavailable evidence
     is `unverified` and fails the host guard closed.
2. **The report is metadata only.** Its fields are fixed statuses, evidence
   grades, counts, commit/date, OS/architecture, and profile scope. It has no
   body, clipboard, screenshot, filename, mention, raw send request, or
   untrusted-path field. Diagnostics carry only fixed categories, line/column,
   or metric indexes.
3. **`docs/isolation/isolation-guard.json` is authoritative.** It uses
   `deny_unknown_fields`, explicit static/host profiles, and the same fail-closed
   parsing contract as `perf-guard.json`. Hard-zero metrics include focus
   capture, input synthesis, hooks/injection, privacy capture, unsafe log/trace
   directories, privacy hits, unverified host checks, and out-of-bound sessions
   in host mode. `isolation.baseline.json` is the committed static baseline.
4. **All isolation metrics are lower-is-better.** `guard::compare` rejects any
   candidate increase with no tolerance. Limits may tighten or hold; loosening
   requires owner review in this ADR's revision log and a baseline regeneration
   in the same commit. Isolation is a quality dimension: performance work may
   not weaken it.
5. **The shared-process/session debt is gone; the host is still unverified.**
   As of 2026-12-05, `shared_process_adapters = 1` and
   `out_of_bound_session_paths = 1` because `emo-daemon` still linked
   `emo-channel-wechat-desktop`, and both were ratcheted at their measured
   values. As of 2026-12-09 the daemon no longer links that adapter: the
   adapter is not a runtime dependency of any non-host crate, `AXIsProcessTrusted`
   and `AXUIElement` appear nowhere under `crates/emo-daemon/src/`, and both
   metrics now measure 0, so `process_boundary` and `session_paths` report
   `pass` and the guard is tightened to 0 in both profiles with the baseline
   regenerated in the same commit. This is a source-level result about the
   daemon process boundary only. It is **not** a claim of process or session
   isolation for a real GUI host: a dedicated, unlocked isolation host, its AX
   permission scope, user-control state, runtime zero-occupancy, readiness, and
   recovery all remain **未验证**.
6. **Evidence is graded.** `code`, `config`, `filesystem`, `observation`,
   `owner-attestation`, `not-verified`, and `not-executed` are shared by the
   report and `docs/isolation/findings.md`. A static pass never becomes an
   observation of a real desktop, and an owner attestation is never presented
   as platform verification.
7. **CI runs the static gate.** `just check` includes `audit-guard`, alongside
   formatting, clippy `-D warnings`, all-features tests, store architecture
   tests, and docs index/link tests. `just perf` remains `just check` plus
   `bench-guard`.

## Scope of this slice

Implemented: static source/manifest checks, private-path permission checks,
canary and body-shaped-key scanning, explicit host probes with fail-closed
evidence, guard/baseline comparison, CLI integration, documentation, and CI.

Not implemented and explicitly **未验证**: real GUI host readiness and
recovery, runtime mouse/keyboard/focus/Space/popup occupancy, user-control
state, resource sampling, host-disk canary coverage, VM provisioning, and
Windows UIAutomation. These are tracked in
[the isolation backlog](../isolation/isolation-backlog.md).

## Security invariants

No lock/login bypass, injection, hook, cache extraction, screenshot/OCR
fallback, focus grab, telemetry, or message-body persistence was introduced.
Message bodies remain in memory only. The WeChat connector remains opt-in and
subject to Tencent's terms and possible account-ban risk; WeCom remains a
separate official channel. No real channel credentials or network access are
needed by the audit tests.

## Consequences

- A forbidden behavior path or a private-directory permission error now blocks
  CI and PR merges.
- The shared-process adapter is no longer reachable from a non-host process, so
  the ratchet is tightened to 0 for both debt metrics. Re-introducing a runtime
  dependency on the GUI adapter now fails the gate.
- Owner-supplied evidence is needed before host mode can report readiness; the
  default repository gate cannot honestly claim a verified GUI host.

## Revision log

- 2026-12-05: initial guard values and static baseline; all hard-zero metrics
  measured at 0, known shared-process debt held at 1. No threshold loosened.
- 2026-12-09: tightened `shared_process_adapters` and
  `out_of_bound_session_paths` from 1 to 0 in the static and host profiles
  after measuring both at 0, and regenerated `isolation.baseline.json` in the
  same commit. The daemon no longer links the GUI adapter, so the debt this
  ADR recorded on 2026-12-05 no longer exists at the daemon boundary. This is
  a tightening, so it does not require owner review; no threshold was
  loosened. A dedicated, unlocked GUI host remains **未验证**, so the tighter
  limits must not be read as host isolation evidence.
