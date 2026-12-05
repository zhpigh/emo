# Isolation backlog

Ranked by risk × frequency. An item is “done” only with evidence in
[findings.md](findings.md) and the corresponding guard change; design intent or
a static pass never closes a host/runtime item.

| Rank | Item | Why it matters | Guard effect | Status |
| --- | --- | --- | --- | --- |
| 1 | Move the WeChat GUI adapter out of `emo-daemon` into the dedicated, unlocked isolation host | The daemon currently carries the AX surface; one AX fault can affect every channel, and the grant scope is too broad | `shared_process_adapters` and `out_of_bound_session_paths` must tighten from 1 to 0 | Open; measured debt |
| 2 | Add a user/agent ownership state machine with explicit handoff/takeover and a queryable status | Without it, an audit cannot distinguish agent action from the owner using WeChat | New `user_control_violations = 0` hard metric | Not implemented |
| 3 | Add read-only runtime probes for mouse, keyboard, focus, Space, and popup occupancy inside an agent action window | The report v2 zero-occupancy line cannot be proven by source scanning | New hard-zero metrics; bounded, in-memory, no screenshot/hook/injection | Not executed; unverified |
| 4 | Add cold/hot readiness, CPU/RSS/GPU/network/energy, and recovery-time sampling | Needed to compare host options and detect resource regressions | New lower-is-better limits in a separate resources profile, never a reason to relax identity/privacy gates | Not implemented |
| 5 | Add false-positive accounting with an explicit owner exclusion window | Runtime probes must not blame the owner's own input on the agent | Tracked separately from violations; never hidden by tightening an exclusion window | Not implemented |
| 6 | Extend canary scanning to the isolation host's disk and trace directory | A future adapter could copy a body into a host-side file despite the daemon invariant | Existing `privacy_scan_hits = 0` plus host-scope artifact paths | Not implemented |
| 7 | Verify AX semantics for the current WeChat desktop client and refuse screenshot/coordinate fallback | An AX-tree break can silently degrade to focus/click automation | Any fallback path increments `privacy_capture_paths` / `input_synthesis_paths` and blocks | Not verified |
| 8 | Evaluate a Windows UIAutomation host only when a real scenario exists | The report v2 recommends it after macOS validation; it must not share config with WeChat/WeCom | Separate profile and separate evidence ledger | Not started |

## Ratchet rules

- Hard-zero metrics have no exception and are not subject to tolerance.
- Every other isolation metric is lower-is-better; any increase against
  `isolation.baseline.json` fails.
- Loosening a threshold requires owner review recorded in
  [ADR 0011](../adr/0011-isolation-audit-and-guard.md) and a baseline
  regeneration in the same commit.
- Resource work may not trade away privacy, headless policy, host boundary, or
  zero-occupancy guarantees. Isolation is a quality dimension.
