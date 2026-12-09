# Isolation findings

This is the evidence ledger for the first isolation-audit slice. It follows the
report-v2 RSI shape: **experiment → observation → conclusion**, with an explicit
evidence grade and scope. It does not turn a source scan into a claim about a
real desktop.

## Evidence grades

| Grade | Meaning |
| --- | --- |
| `code` | Directly established by source or a code-level test |
| `config` | Established by a committed guard, manifest, or configuration |
| `filesystem` | Established by metadata/permission inspection |
| `observation` | Observed while running a read-only command or test in this environment |
| `owner-attestation` | Supplied by the owner; not independently platform-verified |
| `not-verified` | No sufficient evidence yet |
| `not-executed` | Probe or experiment was not run |

## Ledger

| Date | Experiment | Observation | Conclusion | Grade | Scope |
| --- | --- | --- | --- | --- | --- |
| 2026-12-05 | Run the static audit against the real workspace | Hard-zero source metrics are all 0; `privacy_scan_hits` and unsafe-directory metrics are 0; `shared_process_adapters` and `out_of_bound_session_paths` are each 1 | The static guard passes, but the shared-process/session debt is real and ratcheted | `code` + `config` | workspace source |
| 2026-12-05 | Add a fixture containing `SetForegroundWindow` / `CGEventPost` | Focus/input counts become 1, checks become `violation`, and the command exits nonzero | The gate catches a forbidden path instead of merely printing a warning | `code` | fixture source |
| 2026-12-05 | Put a private marker in an unknown guard field and a fixture path | Diagnostics contain only a fixed category and line/column; no marker, source path, API token, or raw input is echoed | Guard parsing does not reflect untrusted input | `observation` + `code` | CLI/guard diagnostics |
| 2026-12-05 | Inspect a `0755` home and an explicit `0755` trace directory | `unsafe_log_dirs` / `unsafe_trace_dirs` increase and the guard fails closed | Log/trace privacy is a hard gate, not advisory metadata | `filesystem` | audit process |
| 2026-12-05 | Inspect a private home with no default `trace/`, then pass an absent explicit `--trace-dir` | The absent default is `not_applicable`; the absent explicit trace directory is one violation | Required-path semantics are limited to paths the caller explicitly supplied | `filesystem` + `code` | permission checker |
| 2026-12-05 | Scan reports containing raw, padded-base64, and unpadded-base64 canaries | Every encoding is detected; findings contain only `canary-hit` | Canary coverage includes the encodings that could otherwise hide a copied body | `code` | privacy scanner |
| 2026-12-05 | Scan JSON containing `body`/`text`/`content`/`payload`-shaped keys | The scanner reports `body-shaped-key`; the report contains no such field | The artifact schema and scanner enforce metadata-only output | `code` | privacy scanner |
| 2026-12-05 | Compare a candidate with a higher isolation metric | The ratchet returns a metric-index regression with no tolerance | Every isolation metric is lower-is-better | `code` | baseline comparison |
| 2026-12-05 | Run `--mode host` after removing owner attestations | Session, unlock, AX scope, boundary, readiness, and recovery are `unverified`; the host guard exits nonzero | Missing evidence fails closed and is never presented as host readiness | `observation` | audit command only |
| 2026-12-05 | Attempt read-only TCC grant-count observation on this machine | The grant count was unavailable, so AX scope remained `unverified`; no client identity or database content was rendered | Host AX scope is **未验证** here; the static baseline does not claim otherwise | `observation` + `not-verified` | host TCC |
| 2026-12-05 | Consider real mouse/keyboard/focus/Space/popup occupancy during a WeChat action | No runtime occupancy probe was added or executed | Zero in static mode means “no forbidden code path found,” not “no desktop occupancy happened” | `not-executed` | real GUI host |
| 2026-12-06 | Add synthetic, metadata-only WeChat AX readiness fixtures, a fail-closed gate evaluator with blank-prefix rejection, and a bounded recovery tracker | Ready/blocked fixtures contain counts and lengths only; recovery retains one state and at most eight transitions, with terminal failure and no event history; hosted exact-head and current-base completion gates execute the fixture/regression tests successfully without a local heavy-validation slot | The emo-side structural/readiness contract is implemented and hosted-tested; WeChat 4.2.1 AX semantics, identity stability, isolation, occupancy, and recovery remain **未验证** | `code` + `observation` + `not-verified` | offline fixture/tracker and hosted CI |
| 2026-12-07 | Limit personal WeChat 4.2.1 to detection | Synthetic trees exercise missing, incomplete, and recognizable-but-paused cases; no live host was exercised in this change | Prior locked-session observations do not establish runtime AX readiness; production cannot list, read, receive, or send personal messages | `code` + `not-verified` | offline fixtures only |
| 2026-12-09 | Re-run the static audit against the real workspace and inspect the crate manifests | `emo-daemon`'s `[dependencies]` contains only `emo-channel-wechat-ilink` and no `emo-channel-wechat-desktop`; no `AXIsProcessTrusted`/`AXUIElement` token appears under `crates/emo-daemon/src/`; no workspace crate depends on `emo-channel-wechat-desktop` at runtime (only `emo-cli`, `emo-mcp`, and `emo-testkit` list it under `[dev-dependencies]`, which `runtime_depends_on_gui_adapter` does not read); `ax_api_linked_crates` stays 1 because only the adapter itself carries the AX tokens; `shared_process_adapters` and `out_of_bound_session_paths` are both 0 and `process_boundary` and `session_paths` are `pass` | The 2026-12-05 shared-process/session debt no longer exists at the daemon boundary, so the guard limits are tightened to 0 and the baseline regenerated to match. This is a source-level result only — a real GUI host's isolation remains **未验证** | `code` + `observation` | workspace source |
| 2026-12-09 | Regenerate `isolation.baseline.json` and compare the run with and without an explicit private home | With a `mktemp -d` home at mode 0700, `log_permissions` is `pass` (`permission-paths-private`); with no home directory present it is `not_applicable` (`permission-paths-absent`). `trace_permissions` is `not_applicable` in both cases. Every isolation **debt** metric is 0 in both runs; `ax_api_linked_crates` stays 1 in both runs and is tracked separately, because it records which crate carries the AX tokens rather than how much shared-process or session debt exists | `log_permissions` in the committed baseline is a snapshot of the environment that produced it, not a change in isolation state. When the home directory is absent, a regeneration differs in that one check status and every metric is unchanged. When the home exists but is not private, `unsafe_log_dirs` also becomes 1 as a metric, so that case differs in a metric as well as a check status. Do not read either difference as an isolation regression | `observation` + `filesystem` | audit process |

## Current conclusions

1. **Confirmed:** the static gate catches focus capture, input synthesis,
   hooks/injection, screenshot/clipboard capture, unsafe private paths,
   privacy-canary leakage, and baseline increases.
2. **Confirmed (measured 2026-12-09):** no GUI adapter is linked into the
   daemon. A fresh `cargo run -q -p emo-cli -- audit isolation --source-root .`
   reports `process_boundary` and `session_paths` as `pass` ("No GUI adapter is
   linked into the daemon" / "No GUI adapter is reachable from a non-host
   process"), with `shared_process_adapters` and `out_of_bound_session_paths`
   both at 0. The guard limits for both metrics are tightened from 1 to 0 in
   the static and host profiles, and `docs/isolation/isolation.baseline.json`
   is regenerated in the same commit so its metrics and check statuses match
   the measurement. The ratchet therefore no longer depends on the baseline
   being looser than the limit: re-introducing a runtime dependency on the GUI
   adapter fails the guard instead of slipping under a limit of 1. This is a
   static source result only and is not a claim of runtime process/session
   isolation.
3. **Not verified:** a real dedicated, unlocked GUI isolation host; its AX
   permission scope; user-control/handoff state; runtime zero-occupancy;
   resource cost; cold/hot readiness; recovery time; and false-positive rate.
4. **No security boundary was relaxed:** no lock/login bypass, injection,
   hook, cache extraction, screenshot/OCR fallback, focus grab, or
   message-body persistence was added. Tests use synthetic fixtures and no
   channel credentials or network access.

## Next evidence required

See [the backlog](isolation-backlog.md). In particular, runtime zero-occupancy
and dedicated-host readiness require an owner-provisioned GUI environment and
must remain `not-verified` until that evidence exists.
