# ADR 0003: Isolated runtime host for the WeChat desktop connector

- Status: proposed (architecture design; no VM provisioning in this slice)
- Date: 2026-12-05

## Context

emo's product goal is to let every local Harness read and send social messages
through one interface. WeChat (`wechat` / `微信`) and Enterprise
WeChat (`wecom` / `企业微信`) are independent channels with separate config,
credentials, state, target semantics, and docs; this ADR covers only the
WeChat desktop connector. A personal WeChat account has no official messaging
API. The only local path that does not use a private protocol, hooking, injected
code, forged login state, or encrypted-cache extraction is macOS Accessibility
(AX) driving the official desktop client.

AX is session-bound. When the display is locked, macOS collapses the AX tree for
every app, including native AppKit controls. A daemon that runs in the main
user's locked session therefore cannot honestly report "no messages": it must
report `locked` or another degraded state. A resident daemon that continuously
polls a user's interactive WeChat session would also compete with that user for
focus and the composer.

Owner requirement: the WeChat desktop connector stays in the product goal, but
no security setting may be weakened and no unofficial protocol may be introduced.
Ordinary personal WeChat has no verifiable official inbound interface, and this
repository has no real authorized-host evidence that AX polling is a reliable
inbound stream. The connector therefore never lists conversations, reads,
receives, or sends, and the daemon does not load it: the daemon's `wechat`
provider is the official Tencent iLink/ClawBot channel, so the daemon exposes no
runtime AX detection state and `emo desktop-status --connector wechat` reports
the connector as not configured. Where a standalone probe does observe the AX
tree, it reports `error` with `desktop_operations_paused` rather than any
message operation.

## Decision

1. **Dedicated runtime identity.** Run the resident `emo-daemon`, WeChat, and an
   isolated AX host in a *separate macOS user session* (or a separate macOS VM)
   whose console is kept unlocked for an explicitly authorized automation
   purpose. This is a deliberate owner-managed environment, not a bypass of the
   main desktop lock. The main user's session remains independently locked and
   usable.
2. **One owner per runtime.** The isolated host has its own `EMO_HOME`, its own
   per-home lock, and its own AX permission grant for the daemon process. AX
   permission is granted by the owner in System Settings; emo never grants or
   modifies TCC state. Rebuilds/re-signs require the owner to re-approve the
   daemon.
3. **Outbound-only reachability.** Harness clients on the main desktop reach the
   isolated daemon through the same local Unix socket plus per-start capability
   token. For a VM, this is exposed by the hypervisor's private guest/host
   channel or an SSH-forwarded Unix socket bound to loopback. No public IP,
   relay, webhook, or inbound channel traffic is introduced.
4. **Explicit degraded states.** The unified Harness API returns
   `needs_permission`, `app_not_running`, `locked`, `ready`,
   `unsupported_version`, or `error`, with a stable reason code. A locked,
   unpermissioned, unversioned, or structurally unrecognized UI never produces
   an empty success. A native tree that passes the bounded structural detector
   currently carries `error` with `desktop_operations_paused` and exposes no
   message operation. Messages that arrive during lock are not replayed by emo.
5. **Deferred target and draft verification.** The target, draft, and send-control
   checks remain in fake-UI negative-control tests. Production operation access
   is paused before any message body, target, draft, or send control is read.
   A future enablement requires an explicit target id derived from both the
   visible label and client-supplied AX identity, a local allowlist, exact draft
   matching, one recognized Send control, post-send draft clearing, and renewed
   host evidence.
6. **No message persistence on either side of the boundary.** Detection metadata
   contains no message bodies. If operation access is ever approved, message
   bodies may live only in the isolated daemon's bounded in-memory ring and the
   authorized IPC response. Task facts contain references only. AX text, labels,
   drafts, and bodies are never logged or written to files.
7. **Focus isolation.** The isolated session exists solely for WeChat; it is not
   the owner's interactive desktop. The connector only reads the currently
   visible conversation and does not export history, so there is no background
   scraping of unrelated chats.

## Why not a service that unlocks the main session?

Unlocking a screen, injecting events into a locked loginwindow session, or
attaching to the WeChat process would bypass the operating system's security
boundary. That is outside the product's allowed behavior. emo detects and
reports lock; it never tries to defeat it.

## Failure modes

These are the states the connector's own detection path reports. The daemon
does not register this connector, so a daemon-hosted request resolves the
connector as not configured instead of returning any of these states.

| Condition | Reported state | Harness-visible behavior |
| --- | --- | --- |
| AX permission absent/revoked | `needs_permission` | No conversation reads, no sends |
| WeChat not running in the isolated session | `app_not_running` | No conversation reads, no sends |
| Isolated console locked or its lock state unreadable | `locked` | Operations blocked; possible missed messages |
| UI is detectable but no reliable official inbound path or authorized-host evidence exists | `error` + `desktop_operations_paused` | Detection metadata only; list/read/receive/send operations return the pause reason |
| Client AX identifier reused, absent, or unverified on the real WeChat 4.2.x tree | `error` (`unstable_target_identity` / `ui_structure_unrecognized`) | A future send enablement would require a new probe and target approval |
| OS or WeChat update breaks AX | `unsupported_version` / `error` (`ui_structure_unrecognized`) | Fail closed until probe and allowlist are rechecked |
| Send button/draft ambiguous | `error` (`send_control_unavailable` / `draft_mismatch`) | No send or unverified send reported |

## Consequences

- The isolated host is part of the deployment contract, not a hidden
  implementation detail. The owner must provision and maintain it.
- An unlocked session has its own physical/logical security exposure; the owner
  accepts that trade-off explicitly and limits the session to this automation.
- WeChat updates can break the adapter without warning. The metadata-only AX
  probe prints roles, counts, and string lengths, never content.
- Tencent's terms prohibit third-party automation of WeChat-family clients.
  Account warnings, restrictions, or bans are possible. This connector is
  opt-in, unofficial, and not an official API.

## Scope of this slice

Implemented: capability model, macOS AX detector, degraded-state reporting,
paused-operation reason code, privacy/negative-control tests, docs, and the
metadata-only probe. The existing verified-send protocol remains test-only
coverage.

Not implemented: production message reads, inbound event streaming, sends, VM
provisioning, hypervisor integration, GUI setup, Windows UI Automation, and
history export. Those require separate design, real authorized-host evidence,
and owner approval.

The daemon does not register this connector. Its `wechat` provider is the
official Tencent iLink/ClawBot channel, so a daemon-hosted request resolves
the desktop connector as not configured rather than returning a detection
state; observing AX structure requires the standalone probe, which is built
from source and is not part of the release package. This ADR therefore records
the governance boundary for a future re-enablement, not a shipped runtime
detection surface.
