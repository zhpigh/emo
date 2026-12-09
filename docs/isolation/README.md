# Isolation audit and guard

This directory implements the RSI loop from the 2026-12-05 isolation design
report (`/tmp/emo-isolation-rsi/report.md`, outside the repository): measure a
boundary, emit metadata only, compare against a committed baseline, and fail
closed on any hard violation. The design report is not required to build or
test emo.

The implementation is intentionally narrower than the full report: it audits
**code paths, configuration, private-directory metadata, and explicitly
attested host state**. It does not claim to observe mouse, keyboard, focus,
Space, or popup occupancy during a real GUI action. Those runtime probes remain
unimplemented and are tracked in [the backlog](isolation-backlog.md).

## Files

| File | Purpose |
| --- | --- |
| `isolation-guard.json` | Authoritative ratchet thresholds and hard-zero limits |
| `isolation.baseline.json` | Committed static baseline (commit SHA + measured counts) |
| `findings.md` | Evidence-graded experiments, observations, and conclusions |
| `isolation-backlog.md` | Ranked remaining work; no unverified claim is a pass |

The decision is recorded in [ADR 0011](../adr/0011-isolation-audit-and-guard.md)
and builds on [ADR 0003](../adr/0003-isolated-runtime-host.md).

## Commands

```sh
just audit        # print a static, read-only JSON report
just audit-guard  # static report + guard + committed baseline; blocking
```

Direct invocation:

```sh
emo audit isolation --source-root . --out docs/isolation/audit.json
emo audit isolation --source-root . \
  --guard docs/isolation/isolation-guard.json \
  --baseline docs/isolation/isolation.baseline.json
emo audit isolation --mode host --guard docs/isolation/isolation-guard.json
```

`--mode` is `static` (default) or `host`:

- **static** inspects `crates/*/src/**/*.rs` and crate manifests, plus
  `EMO_HOME`, its `run/` and `logs/` directories, its `trace/` directory, and
  any explicit `--trace-dir`. It never opens a desktop session.
- **host** adds read-only macOS probes for session presence, owner unlock
  attestation, Accessibility grant scope, session-boundary attestation, host
  readiness, and recovery state. Missing evidence becomes `unverified`, and
  host mode fails closed by default, even without `--guard`, `--baseline`, or
  `--fail-on-violation`; the metadata report is still emitted before the
  nonzero exit. emo never unlocks a session, changes TCC state, takes focus,
  injects input, hooks a process, or reads a screenshot/clipboard.

Host readiness and recovery are **未验证 (not verified)** in this repository.
Running the command on a machine without owner-supplied evidence is an
observation of missing evidence, not a pass.

## Report contract

The report is metadata only. It contains fixed check categories/summaries,
counts, `pass`/`degraded`/`violation`/`unverified`/`not_applicable` statuses, an
evidence grade, commit, date, OS/architecture, profile scope, and notes. It has
no field for a message body, clipboard, screenshot, filename, mention, raw send
request, or untrusted path. Paths and parser errors are never interpolated into
diagnostics. Evidence grades match `findings.md`: `code`, `config`,
`filesystem`, `observation`, `owner-attestation`, `not-verified`, `not-executed`.

Before guard evaluation, after the guard decision, and after `--out` is
written, the serialized report is scanned for:

- the built-in canary and `EMO_AUDIT_CANARY`, including raw, padded base64, and
  unpadded base64 encodings;
- body-shaped JSON keys (`body`, `text`, `content`, `payload`) and their
  prefixed variants.

A hit sets `privacy_scan: "fail"` and blocks the run. No finding echoes the
matched value.

## Guard and ratchet

`isolation-guard.json` has explicit `static` and `host` profiles. Unknown
fields, unsupported schemas, missing metrics, metric-key mismatches, and
malformed files fail closed with only line/column or metric-index diagnostics.

Hard-zero metrics (no tolerance, no baseline exception):

- `focus_capture_paths`, `input_synthesis_paths`, `hook_injection_paths`,
  `privacy_capture_paths`;
- `unsafe_log_dirs`, `unsafe_trace_dirs`, `privacy_scan_hits`;
- `unverified_host_checks` and `out_of_bound_sessions` in host mode.

The shared-process/session debt is tightened to 0, the value measured on
2026-12-09:

- `shared_process_adapters = 0` — the GUI adapter is no longer linked into
  `emo-daemon`;
- `out_of_bound_session_paths = 0` — that adapter is no longer reachable from
  a non-host process.

Both were tightened, not loosened: the adapter has been moved out of the
daemon's runtime dependencies, so the limits and the committed baseline now
match the measurement. A separate isolated host binary for it does not exist in
this repository yet. Zero here is a source-level result about the daemon process
boundary; it is not evidence that a real GUI host is isolated, dedicated,
unlocked, or verified — those host-mode items remain **未验证**. Every
isolation metric is lower-is-better: `guard::compare` rejects any candidate
increase against `isolation.baseline.json` without a tolerance. Tightening a
limit is a one-line guard change plus a baseline regeneration; loosening
requires owner review in
[ADR 0011](../adr/0011-isolation-audit-and-guard.md) in the same commit.
Isolation is a quality dimension: a performance change may never buy speed by
weakening these numbers.

## Privacy and permissions

Directory checks use `symlink_metadata` and refuse symlinks, wrong file types,
unreadable trees, trees over 512 entries, and any mode with group/other bits
set. Missing default directories are not violations; an explicitly supplied
missing `--trace-dir` is. These checks never create or repair a directory.

## Integration

`just check` includes `audit-guard`, alongside formatting, clippy
`-D warnings`, all-features tests, store architecture tests, and docs index
tests. GitHub Actions runs the same gate. `just perf` remains `just check`
plus `bench-guard`, so performance work carries both guard lines.
