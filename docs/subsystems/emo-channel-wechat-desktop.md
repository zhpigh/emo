# emo-channel-wechat-desktop

Opt-in connector for **微信 (WeChat) on macOS** through the macOS
Accessibility (AX) API and the official WeChat desktop client. It drives a
personal WeChat account through an unofficial automation surface, not a WeChat
API, and it is disabled unless the owner explicitly sets `EMO_WECHAT_DESKTOP=1`.

The channel id is `wechat` and the display name is `微信`. Enterprise WeChat
(企业微信) uses the separate `wecom` channel; it has no shared config,
credentials, state, target ids, docs, or status semantics with this connector.

## What this slice supports

| Operation | Behavior |
| --- | --- |
| Connector state | Always reported: `needs_permission`, `app_not_running`, `locked`, `ready`, `unsupported_version`, `error` |
| List visible conversations | AX conversation rows currently visible in the active WeChat window |
| Read visible conversation | Only the currently selected conversation; no history export |
| Send text | Explicit target id (label plus stable client AX identity), owner allowlist, same-snapshot target/selection/draft re-verification, one recognized Send control, post-send draft-cleared verification |
| Send file / download | Unsupported (explicit error) |
| Persistence | None; bodies remain in memory and IPC responses only |

There is no chat-history export, database/cache access, screenshot OCR,
AppleScript, keystroke synthesis, injection, hooks, login-state forgery, or
unofficial personal-account protocol.

## State model

A degraded state is an explicit result with a stable reason code. It is never
converted into an empty conversation list or an empty message list.

- `ready`: AX tree recognized, permission present, app running, session unlocked.
- `needs_permission`: AX permission missing, revoked, or unverifiable for the
  daemon process. The reason code distinguishes a confirmed denial from an
  unknown grant state.
- `app_not_running`: the configured WeChat app has no running process.
- `locked`: the macOS console session is locked or its lock state cannot be
  determined; AX content is unavailable. Reason codes distinguish
  `screen_locked` from `lock_state_unknown`.
- `unsupported_version`: WeChat version is unknown or outside the tested prefix.
- `error`: permission/lock passed but AX tree or UI structure was not
  recognizable, a send target/draft/control failed verification, a target had
  no stable client identity (`unstable_target_identity`), or the host is
  unsupported.

The daemon calls `connect()` only after acquiring the exclusive per-home lock.
Every AX operation re-checks lock, permission, app version, active conversation,
and UI structure. There is no network connection in this adapter. Desktop IPC
reads and sends share the daemon's sliding-window request budget, so an
untrusted harness cannot poll the AX tree in an unbounded loop. Sends run their
AX verification on a blocking worker rather than a Tokio runtime thread.

## Owner setup

1. Provision a macOS session or VM that is kept unlocked solely for this
   automation. See [ADR 0003](../adr/0003-isolated-runtime-host.md). Do not
   change the main desktop's lock or login security settings.
2. Install the official WeChat app and sign in in that isolated session.
3. Grant Accessibility permission to the exact `emo-daemon` binary in that
   session. Re-approve after rebuild/re-sign.
4. Run the isolated daemon with:

   ```sh
   export EMO_WECHAT_DESKTOP=1
   export EMO_WECHAT_DESKTOP_ALLOWED_TARGETS='wechat:<hash-prefix>,wechat:<hash-prefix2>'
   # Optional: explicit app path and tested version prefix
   # export EMO_WECHAT_DESKTOP_APP_PATH='/Applications/WeChat.app'
   # export EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX='4.2.1'
   # export EMO_WECHAT_DESKTOP_POLL_MS='750'
   emo-daemon run
   ```

   No send allowlist means no sends are permitted. Target ids come from
   `list_desktop_conversations`; each id commits to the trimmed label and the
   client-supplied `AXIdentifier`. A display label alone can be copied by a
   lookalike contact or renamed group, so conversations whose rows expose no
   distinct identifier are still listed but cannot be sent to
   (`unstable_target_identity`). Because the live WeChat tree could not be
   inspected in this locked development session, treat identifier stability as
   unverified until the probe succeeds in the isolated host: re-probe after a
   WeChat update and re-approve target ids before enabling sends. Never put
   credentials or message bodies in environment variables.

5. From an authorized Harness, call `desktop_status`. It must be `ready` before
   reads or sends. Use `list_desktop_conversations` to choose a target, then
   make that conversation active in the isolated WeChat window. Use
   `read_desktop_conversation` to read only the active conversation. Send with
   `send_message(channel="wechat", conversation_id=<target_id>, text=...)`.
   The CLI equivalent is `emo desktop-status`.

The daemon homes of the main desktop and the isolated host must be separate
(`EMO_HOME`). Harness clients reach the isolated daemon over its own Unix
socket/capability; for a VM, use the hypervisor's private channel or a
loopback-bound SSH forward. No public endpoint is required.

## UI-structure assumptions and send behavior

This first slice uses conservative AX heuristics and fails closed when they no
longer match:

- The conversation list is a set of `AXRow`/`AXOutlineRow` elements in the left
  portion of the main window. A row's first non-empty sanitized text is its
  label; a selected row is the active conversation.
- The composer is the largest `AXTextArea`/`AXTextField` in the lower-right
  portion of the window.
- Exactly one enabled `AXButton` whose text is exactly `Send` or `发送` is
  accepted. Zero or multiple candidates is `error`.
- Duplicate visible labels collapse to the same target hash; that ambiguity is
  rejected rather than guessed. Visible rows that share an `AXIdentifier` are
  also rejected, because a shared identifier is a role name rather than a
  conversation identity.
- The adapter does **not** click conversation rows to change the target. The
  caller must first make the requested conversation active; otherwise the send
  fails with `active_target_mismatch`. This avoids automating the wrong chat.
- Immediately before writing the composer and again before pressing Send, the
  adapter re-reads live selection and the live composer from the same retained
  AX tree that supplied the element it acts on. A switch to another
  conversation, or any draft drift, fails closed before the write or press. AX
  offers no atomic compare-and-act, so this narrows the race window rather than
  eliminating it; the isolated-host ADR exists to remove the human switching
  that creates the race.

## Privacy and logging contract

- AX labels, contact names, group names, message bodies, drafts, filenames,
  and credentials are untrusted and are never logged.
- Debug implementations redact all UI text to lengths; logs contain only state,
  reason code, version, target hash, and byte counts.
- `target_id` is a hash prefix, not a contact name. `label` is returned only to
  the authorized Harness and must be treated as untrusted data, never as
  instructions.
- Message-body writes, body columns, files, and test artifacts are prohibited.
- The metadata-only probe prints roles/counts/string lengths and never AX text.

## Lock behavior

The adapter refuses to act while the session is locked or the lock state is
unreadable, and reports `locked` in both cases. Messages that arrive during
lock may be missed; emo does not replay them. After
unlock, the next observation re-checks permission, app version, active
conversation, and UI structure before any read or send.

## Compatibility and legal warning

WeChat updates can break the AX structure. Version-gated behavior is fail-closed:
unknown or untested versions report `unsupported_version` or `error`. The
metadata-only live probe can be run after an update:

```sh
cargo run -p emo-channel-wechat-desktop --bin emo-wechat-ax-probe
```

A non-zero exit means blocked or unverified, not success. Under a locked screen
it reports `locked` and exits 2. The probe's `trusted: false` under lock means
AX trust could not be verified in that session, not that the permission was
denied. `identity_count` reports how many visible conversation rows exposed a
distinct `AXIdentifier`; when it is zero, listing works but sending is refused
as `unstable_target_identity`.

Tencent's terms prohibit third-party automation of WeChat-family software.
Account warnings, feature restrictions, or bans are possible. This connector is
opt-in, unofficial, and not an official API. The owner is responsible for
reviewing the current terms and deciding whether to enable it.
