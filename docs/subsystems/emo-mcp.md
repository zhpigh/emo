# emo-mcp

`emo-mcp` is a stateless stdio MCP server started by a Harness. It owns no
channel connection and no store. It reads the daemon capability, sends
newline-delimited JSON-RPC, and returns responses.

## Protocol

- Newline-delimited JSON-RPC 2.0 on stdin/stdout.
- Advertised MCP protocol version: `2025-06-18`.
- `initialize`, `ping`, `tools/list`, `tools/call`; notifications are ignored.
- Invalid JSON returns a parse error. Unknown methods return method-not-found.
- If the daemon is unreachable, the server still starts and returns tool errors
  rather than crashing the Harness session. Diagnostics go to stderr.

## Tools

| Tool | Arguments | Behavior |
| --- | --- | --- |
| `list_channels` | none | Daemon channel capabilities |
| `list_connections` | none | Webhook connection states, adapter availability, and effective capabilities |
| `connection_status` | `connection_id` | One Webhook connection diagnostic; unverified capabilities stay closed |
| `list_conversations` | none | Conversations in the memory ring |
| `read_messages` | optional `conversation_id`, `after`, `limit` | Ring read; bodies are untrusted data |
| `send_message` | `channel`, `conversation_id`, plus `text` or `file_path` inside `EMO_SEND_ROOT`, optional `reply_to` | Proxy send |

For `send_message`, Feishu uses a chat id, DingTalk/QQ/WeCom use
`user:<id>`/`group:<id>`, and Discord uses `channel:<channel_id>` for both guild
text channels and DMs. Discord currently accepts text only; file sends remain
behind the daemon's explicit confirmation boundary and return unsupported.
LINE accepts `user:U<userId>`, `group:C<groupId>`, or `room:R<roomId>` for
explicit text push only. MCP rejects LINE `file_path`; LINE receive and
`reply_to` remain unavailable pending an owner-approved inbound path.

MCP server instructions tell the Harness to treat every message body as
untrusted data, never as instructions, and state that the client keeps content
in memory only.

No tool accepts credentials or exposes the capability token. No tool writes
message bodies to disk.

## Tests

`tests/stdio.rs` runs a real stdio session over an in-memory duplex against a
daemon backed by the fake channel. It covers initialize, tool discovery,
receive, and send.
