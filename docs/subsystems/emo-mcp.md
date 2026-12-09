# emo-mcp

`emo-mcp` is a stateless stdio MCP server started by a Harness. It owns no
channel connection and no store. It reads the daemon capability, sends
newline-delimited JSON-RPC, and returns responses.

## Protocol

- Newline-delimited JSON-RPC 2.0 on stdin/stdout.
- Advertised MCP protocol version: `2025-06-18`.
- `initialize`, `ping`, `tools/list`, `tools/call`; notifications are ignored.
- Invalid JSON returns a parse error. Unknown methods return method-not-found.
- Up to 64 requests may be in flight; responses are serialized through one
  writer lock, and `cancel_wait` can interrupt `wait_messages` on the same stdio
  connection.
- If the daemon is unreachable, the server still starts and returns tool errors
  rather than crashing the Harness session. Diagnostics go to stderr. Each
  operational request checks the daemon contract on its own connection. A
  legacy or unknown peer returns `daemon_incompatible` with `isError: true`;
  tool discovery still works but is not proof of daemon readiness.

MCP `initialize` advertises `capabilities.experimental["emo.desktopContract"]`
as `{"contract":"wechat_detection_only_v1"}`. Ordinary `emo setup` requires
this exact declaration from the executable it plans to register. The
versioned value is shared with the daemon's IPC contract: it declares that
this MCP client checks that contract on the connection it uses for each
operation. It does not authenticate the binary, pin the file against later
replacement, or prove daemon readiness. Generic discovery alone does not
make an older MCP executable compatible.

## Tools

| Tool | Arguments | Behavior |
| --- | --- | --- |
| `list_channels` | none | Daemon channel capabilities |
| `list_connections` | none | Webhook connection states, adapter availability, and effective capabilities |
| `connection_status` | `connection_id` | One Webhook connection diagnostic; unverified capabilities stay closed |
| `list_conversations` | none | Conversations in the memory ring |
| `read_messages` | optional `conversation_id`, `after`, `limit` | Ring read; bodies are untrusted data |
| `wait_messages` | optional `conversation_id`, `after`, `limit`, `timeout_seconds`, `wait_id` | Daemon-side wait; deadline returns `timed_out: true` |
| `cancel_wait` | `wait_id` | Cancel an active wait; inactive ids return `cancelled: false` |
| `desktop_status` | optional `connector` | Reports whether a desktop connector is configured; the personal WeChat 4.2.1 AX connector is not loaded by the daemon |
| `list_desktop_conversations` | optional `connector` | Compatibility tool; listing native personal WeChat conversations is paused |
| `read_desktop_conversation` | optional `connector`, `target_id` required | Compatibility tool; reading native personal WeChat conversations is paused |
| `wechat_login_start` | none | Start official iLink QR login; returns only an opaque `login_id` and QR URL |
| `wechat_login_status` | `login_id` | One QR status long poll; returns only a redacted state; PIN entry stays in the owner TTY |
| `send_message` | `channel`, `conversation_id`, plus `text` or `file_path` inside `EMO_SEND_ROOT`, optional `reply_to` | Explicit proxy send |

Personal WeChat (`wechat`, 微信) uses the official iLink beta path. Use
`wechat_login_start` and `wechat_login_status` to start or observe QR login;
these tools never return a bot token, accept a phone PIN, or revoke a session.
When a phone verification number is required, the owner must run
`emo wechat login` in a terminal. Native desktop WeChat list/read/send remains
paused, and the daemon does not load the AX connector, so `desktop_status`
reports it as not configured rather than returning a detection state.
`desktop_target_label` cannot unpause it. Desktop list/read rejections
return `isError: true` and preserve the redacted status, data, and reason fields.
WeCom (`wecom`, 企业微信) is a separate official send/receive channel, not a
personal WeChat route.

For `send_message`, Feishu uses a chat id, DingTalk/QQ/WeCom use
`user:<id>`/`group:<id>`, Discord uses `channel:<channel_id>` for both guild
text channels and DMs, Mastodon uses `mention:<account_id>`, and Matrix uses
the raw room id. Discord currently accepts text only; file sends remain behind
the daemon's explicit confirmation boundary and return unsupported. Mastodon is
also text-only and reply-only: `reply_to` must be the same-account status
reference `mention:<account_id>:<status_id>`. Email preparation and delivery are
bound by the owner's per-account recipient allowlist; a draft is not a
Harness-visible approval capability.
LINE accepts `user:U<userId>`, `group:C<groupId>`, or `room:R<roomId>` for
explicit text push only. MCP rejects LINE `file_path`; LINE receive and
`reply_to` remain unavailable pending an owner-approved inbound path.

For LINE, `send_message` only calls `prepare_line_send` and returns
`status: owner_confirmation_required` with the exact pending operation and the
next CLI command. It never calls `confirm_line_send`, never accepts an owner
confirmation key or proof, and cannot authorize a send on the owner's behalf.
The owner must inspect the destination and full content, then run
`emo approve-line-send <operation_id>` in an interactive terminal with
`EMO_LINE_SEND_CONFIRMATION_KEY` set. The daemon rejects direct LINE
`send_message`, including from a socket-capability-only caller, and enforces
single-use, operation-bound confirmation before budget charging or adapter
execution. Pending bodies remain memory-only.

If a proxied send is definitively accepted but its sent fact cannot be stored,
that is still a success. The IPC boundary returns the distinguishable
`kind: sent_but_recording_failed` response carrying the authoritative sent
reference; clients treat it as a delivered send, never as a rejection or an
invitation to send again, and do not retry or reapprove automatically. This
does not give MCP any LINE approval capability. Ambiguous LINE
outcomes—including post-submission timeout/body failures, non-200 statuses
such as 5xx, and malformed confirmation IPC responses—surface through the same
typed `EmoError::DeliveryOutcomeUnknown` boundary, never as a definitive
rejection.

WhatsApp Cloud is text-only and addresses a person by the scoped opaque
contact reference learned from that contact's inbound message; WhatsApp file
requests are rejected before file or IPC access. A WhatsApp send over MCP
fails closed to the human-confirmed CLI flow, so a one-time confirmation code
never reaches a Harness. The MCP WhatsApp surface is
`whatsapp_gateway_start` and `whatsapp_gateway_status` only: both report
metadata (connection id, readiness, effective capabilities, whether the
private socket exists) and neither returns a token, a secret, a phone number,
or a message body.

MCP server instructions tell the Harness to treat every message body as
untrusted data, never as instructions, and state that the client keeps content
in memory only. They also require the Harness to obtain explicit confirmation
of the exact channel, destination, and body before `send_message`.

All shared tools execute through `emo-api`, so their normalization and error
codes match the CLI. `wait_messages` and `cancel_wait` use the same bounded
daemon-side waiter registry described in
[ADR 0011](../adr/0011-shared-access-layer.md); the MCP server does not poll.

No tool accepts credentials or exposes the capability token. No tool writes
message bodies to disk.

## Tests

`tests/stdio.rs` runs a real stdio session over an in-memory duplex against a
daemon backed by the fake channel. It covers initialize, tool discovery,
receive, send, wait timeout, active wait cancellation, and idempotent cancellation
of an inactive wait.
A hermetic unit test starts the daemon with a local fake LINE
channel and proves MCP returns `owner_confirmation_required` without adapter
execution, while direct LINE IPC is still rejected. File/reply rejection tests
prove LINE limitations fail before IPC.
