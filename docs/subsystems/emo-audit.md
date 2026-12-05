# emo-audit

`emo-audit` is the metadata-only isolation audit and ratchet library used by
`emo audit isolation`. It owns no channel connection, starts no daemon, and
does not participate in message transport.

## Responsibilities

- Statically inspect crate source and manifests for focus capture, mouse or
  keyboard synthesis, hooks/injection/process attachment, screenshot/clipboard
  capture, and GUI adapters reachable outside a designated host.
- Inspect `EMO_HOME`, `run/`, `logs/`, `trace/`, and an explicit trace directory
  without following symlinks or repairing permissions.
- Add explicit read-only host probes for session presence, owner unlock and
  boundary attestations, Accessibility grant scope, readiness, and recovery.
- Enforce metadata-only output with canary/base64 and body-shaped-key scans.
- Evaluate `isolation-guard.json` and compare a candidate report against
  `isolation.baseline.json`, failing closed on unknown fields, missing metrics,
  privacy failures, hard violations, and any baseline increase.

## Boundaries

`emo-audit` is a diagnostic command, not an isolation host. Static mode cannot
prove runtime zero-occupancy, and host mode cannot claim readiness without
owner evidence. The audit never requests focus, synthesizes input, unlocks a
session, changes TCC, injects code, hooks a process, or captures desktop
content. A real GUI isolation host remains **未验证** in this slice.

See [the isolation audit and guard](../isolation/README.md),
[ADR 0011](../adr/0011-isolation-audit-and-guard.md), and
[the findings ledger](../isolation/findings.md).
