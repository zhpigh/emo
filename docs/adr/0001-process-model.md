# ADR 0001: One resident daemon, stateless clients

- Status: accepted
- Date: 2026-12-04

## Context

Every Harness (Claude Code, Codex, a terminal, or a future integration) needs
access to the same channel connections. If each Harness opened its own Feishu,
DingTalk, QQ, or WeCom WebSocket, the platform would see duplicate consumers, retries
would be uncoordinated, and message bodies would be copied into every client
process.
The product promise also says the emo client does not persist message content,
so the number and lifetime of copies matter.

Channels must connect outbound only. The design cannot depend on a public IP,
domain, TLS certificate, or relay.

## Decision

1. Exactly one resident `emo-daemon` per `EMO_HOME` owns all channel
   connections and the bounded in-memory event ring.
2. The daemon listens on a Unix domain socket inside its private run directory.
3. Each Harness starts a stateless stdio MCP server, `emo-mcp`. It owns no
   channel and no message store; every tool is a request to the daemon.
4. The `emo` CLI is the fallback for Harnesses without MCP support and uses the
   same IPC.
5. The daemon writes a random 256-bit capability token on every start, readable
   only by the user (`0600`). Every IPC request must present it in constant
   time comparison. Restarting rotates the token.
6. An exclusive lock file makes a second daemon for the same home fail instead
   of competing for the socket.
7. Feishu uses the official long-connection WebSocket protocol, DingTalk uses
   Stream mode with a single-use gateway ticket, QQ uses the official Bot
   WebSocket gateway discovered from its OpenAPI, and WeCom uses the official
   Intelligent Bot long connection. All keep channel traffic outbound, so no
   callback server is needed. DingTalk re-registers before every reconnect
   because its ticket cannot be reused; QQ resumes with its session id and
   sequence when the platform allows it; WeCom re-subscribes after every
   reconnect because the long connection has no resume primitive.

## Consequences

- The daemon is the only process that should import a channel adapter.
- Message content crosses the Unix socket to an authorized Harness. The socket
  and token are the local trust boundary; another process running as the same
  user is inside that boundary.
- A daemon crash loses the in-memory ring. That is intentional: task facts
  survive in `emo-store`, message bodies do not.
- A Harness crash does not disturb channel connections.
- `emo doctor` can inspect one authoritative ring and one authoritative
  task-fact store.
- Platforms may still retain messages on their side. This architecture limits
  emo's persistence; it does not change platform behavior.

## Rejected alternatives

- **Channel connection per Harness:** duplicate connections, duplicated
  plaintext, and inconsistent delivery.
- **Webhook callback server:** requires a reachable public endpoint and
  certificate management, contrary to the outbound-only constraint.
- **A local TCP port:** broader exposure than a user-private Unix socket.
- **Persistent daemon queue:** would recreate message-body persistence under a
  different name.
