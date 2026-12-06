# ADR 0015: Plugins are independent executables

- Status: Accepted for the first vertical slice
- Date: 2026-12-06

## Context

The original daemon statically linked every channel adapter. That made channel
code part of `emo-daemon`, tied all channels to one Rust build and ABI, and
prevented independent distribution or removal. Harness setup had the same
coupling: Codex planning was compiled into `emo-cli`.

The first plugin slice must preserve the process model in
[ADR 0001](0001-process-model.md) and the no-message-storage promise in
[ADR 0002](0002-no-message-storage.md). One resident daemon still owns every
channel connection. MCP and CLI remain stateless local clients.

## Decision

Plugins are **independently built executables** launched by the daemon or CLI
over a versioned, newline-delimited JSON protocol on stdin/stdout. They are not
Rust `cdylib`s and do not share a Rust ABI with the host.

The boundaries are:

| Component | Responsibility | Must not do |
| --- | --- | --- |
| `emo-core` | Domain types, metadata-only envelopes, policy, redaction | Know channel or Harness implementations |
| `emo-plugin-host` | Manifest validation, integrity, local installation, lifecycle, bounded process protocol | Statically link channel or Harness adapters |
| Channel plugin | Own one adapter and translate its events/sends to the protocol | Open a second daemon, persist bodies, choose host policy |
| Harness plugin | Return declarative setup write plans | Treat plan data as host authorization or execute commands through the host |
| `emo-daemon` | Own channel plugin processes, memory ring, IPC, routing, send policy | Link plugin-backed channel crates or trust plugin self-authorization |
| `emo-cli` | Install/manage packages, authorize Harness plans, invoke transactional writes | Give a Harness plugin arbitrary filesystem access |

For plugin-backed channels, `emo-daemon` depends on `emo-core`,
`emo-plugin-host`, and daemon support crates, not on their `emo-channel-*`
crates. A channel plugin depends on one adapter plus the small protocol types
from `emo-plugin-host`.

Email is the explicit migration exception. Its host-native draft binding,
explicit per-send attachment approval, and dynamic
`EMO_EMAIL_ACCOUNT_<PREFIX>_*` credential resolution cannot be represented by
plugin contract v1 without weakening the unified-email security boundary. Email
therefore remains host-native until a future contract version can carry those
semantics equivalently; it is not a v1 channel plugin.

The first reference plugins are:

- `emo-plugin-feishu`: the existing official Feishu long-connection adapter;
- `emo-plugin-wecom`: the existing official WeCom Intelligent Bot adapter;
- `emo-plugin-codex`: the existing Codex setup planner, changed to return a
  declarative write plan.

Every other base adapter — DingTalk, Discord, Google Chat, LINE, Mastodon,
Matrix, Messenger, QQ, Slack, Microsoft Teams, Telegram, Viber, WeChat desktop,
WhatsApp Cloud, and X — remains host-native in this slice and keeps its
previous environment load path (`emo-daemon` constructs it from the daemon
environment before opening any connection). Only Feishu and WeCom are
plugin-backed. A channel id provided by both an enabled plugin and the
host-native loader aborts daemon startup instead of being loaded twice.
Packaging runtime wrappers for the remaining adapters is staged follow-up work:
each wrapper moves its adapter out of the host-native table and into the
plugin-backed set.

## Alternatives considered

The comparison below is qualitative. No benchmark numbers are claimed; the
reproducible measurement plan is in [plugin performance](../plugins/performance.md).

| Mechanism | Binary size | Cold start | Idle memory | Latency | Isolation / crash safety | Cross-platform | Rust ABI stability |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Static Rust adapters (previous design) | One large daemon; every adapter linked | Fast process start, all code resident | All adapter code and state in daemon RSS | Lowest call overhead | A panic or memory bug can stop every channel | Good within Rust targets | Tightly coupled to one build; not independently replaceable |
| In-process Rust `cdylib` / C ABI | Smaller daemon, separate plugin files | Dynamic load on first use | Shared address space; code pages may be shared | Low call overhead, but still in-process | Poor crash isolation; unsafe ABI mistakes can corrupt host | Platform-specific dynamic loading and symbol rules | Rust has no stable C ABI; every rebuild risks mismatch |
| Subprocess + stdio/local IPC (chosen) | Small host; each plugin carries its adapter | Process spawn on first request; measurable but bounded | Disabled plugins use none; enabled idle plugins have separate RSS | JSON and pipe add overhead; acceptable for channel I/O | Strong crash isolation; host can time out, terminate, and restart | stdin/stdout and environment are portable; Unix-socket daemon remains host-specific | Only versioned JSON contract; no shared Rust ABI |
| Subprocess + local socket | Similar to stdio | Additional socket setup | Similar to stdio | Similar, with socket framing | Strong crash isolation | More platform-specific addressing and lifecycle code | Same stable contract benefit |
| WASM / sandboxed runtime | Compact artifacts possible | Fast instantiation | Can be very low | Often good | Strong when sandbox is complete | Runtime and host API availability vary | Language-neutral, but adds a runtime and capability system |

The subprocess/stdio option is the least complex mechanism that provides
independent builds, removal, and crash isolation. A C ABI would add unsafe
cross-language surface without solving independent distribution. A local
socket would add framing and lifecycle code without a needed benefit for the
initial request/response protocol.

## Lifecycle and failure model

- Installation copies one local package directory, validates it, and leaves it
  disabled. No manifest field can name a shell command, URL, installer, or
  lifecycle script.
- The host verifies manifest/API/protocol versions, core compatibility, the
  executable SHA-256, a regular non-symlink entrypoint, and declared permissions
  before install and again before process spawn.
- Channel construction and `connect()` do not spawn a plugin. The first
  `next_event` or `send_text` request starts it. Disabled plugins have no child
  process and retain no significant runtime memory.
- Requests are serialized, bounded to 2 MiB, and timed out. A child crash is
  isolated and restarted only within a bounded budget. Host-side message-id
  deduplication survives child restarts and records ids only after daemon
  acceptance, leaving rejected deliveries retryable.
- Enable, disable, and remove require the daemon lock, proving the daemon is
  stopped and its plugin children have been joined. Start the daemon after
  enabling. This is deliberately restart-based rather than unsafe hot reload.
- Harness plugins run once per setup plan. The protocol does not intentionally
  grant host-mediated filesystem authority: the CLI authorizes exact output
  paths and performs locked, rollback-capable writes. The native child still
  inherits its OS user's permissions, so this slice does not establish an OS
  filesystem sandbox.

## Consequences

Positive:

- Channel and Harness implementations can be built, versioned, distributed,
  installed, and removed independently.
- A plugin crash does not corrupt the daemon or other plugin processes.
- The host can fail closed on incompatible or tampered packages.
- The wire contract is language-neutral and does not depend on Rust ABI
  stability.

Costs and limitations:

- Process startup, JSON serialization, and separate RSS have a measurable cost.
- The portable host does not yet provide OS network or filesystem confinement.
  The manifest and protocol intentionally grant no host-mediated network or
  filesystem capability, but native children inherit OS-user permissions.
  Declared network domains are review metadata, not an enforced firewall.
- Initial channel plugins support text only. Attachments fail closed. Email
  remains host-native until a future plugin contract preserves its draft,
  per-send attachment approval, and dynamic credential semantics.
- Restart-based enable/disable is simpler and safer than hot reload; hot reload
  is not part of this slice.
