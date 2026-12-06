# Orca integration — the official connector contract

Status: stage 1 of the Harness adaptation. Direction A (Orca agent → emo
channels) is implemented as a **connector-style adapter**: Orca has no
hand-written MCP configuration file, so the official installation surface is
Orca's own CLI registration, `orca bot tools add`. Direction B (emo → Orca
agent) is written down as a contract only and is implemented in stage 2/3.

Nothing in this document was produced by a live Orca session. The command
shapes come from Orca's official machine-readable command schema, and the
honest limits are listed in
[Contract evidence and what was not verified](#contract-evidence-and-what-was-not-verified).

## Why Orca is a connector and not a configuration file

Every other Harness in the registry writes a user-scope configuration file
that the Harness itself reads. Orca does not expose that seam: a bot gets its
own tools through `orca bot tools add <url|command>`, and it keeps every tool
from the user's own setup as well. So the Orca adapter registers emo's local
MCP server the way Orca documents it, and nothing else. There is no second
registry entry in the file-writing table, no new configuration format, and no
change to the existing adapters.

## Direction A — Orca agent → emo channels (implemented)

### What the Orca agent gets

The registered tool is the local `emo-mcp` stdio MCP server, registered under
the name `emo`. Its tool surface is:

| Tool | Purpose |
|---|---|
| `list_channels` | list the connected channel adapters and their capabilities |
| `list_connections` | webhook connection diagnostics |
| `connection_status` | readiness of one connection |
| `list_conversations` | conversations held in the daemon's bounded in-memory ring |
| `read_messages` | read recent messages from that ring |
| `desktop_status` | state of an opt-in desktop connector |
| `list_desktop_conversations` | conversations visible to a desktop connector |
| `read_desktop_conversation` | the currently visible conversation only |
| `send_message` | send a text message through a connected channel |

That is the same depth as Orca's own Slack connector: the agent lists
conversations, reads messages and sends messages. The MCP protocol version is
`2025-06-18` and the server name is `emo`.

### Install

```text
orca bot tools add "<absolute path of emo-mcp>" --name emo --bot <handle>
```

The adapter builds the argument vector directly, without a shell:

```text
["orca", "bot", "tools", "add", "<absolute path>", "--name", "emo", "--bot", "<handle>"]
```

The target is the absolute path of the local `emo-mcp` executable. It is
resolved with the same order the CLI already uses: `EMO_MCP_BIN`, then a
sibling of the running binary, then `PATH`. A candidate that is not an
absolute path to an executable file is refused instead of guessed.

Before anything is added, the adapter reads the bot's own tool list with the
official listing command:

```text
orca bot tools --bot <handle> --json
```

If a tool named `emo` is already registered, the install is refused. The
existing tool is never overwritten, never removed first, and never replaced.
Ownership is not guessed from the listed source: a same-name tool from another
source is refused as well.

### Remove

```text
orca bot tools rm emo --bot <handle>
```

The argument vector is
`["orca", "bot", "tools", "rm", "emo", "--bot", "<handle>"]`. When the tool is
not registered, the removal reports that nothing is registered and stays
idempotent instead of failing hard.

### Authorization

`orca bot tools connect <name>` opens a browser and signs a tool in. That is
a human step, and it stays one: the adapter records the command as
documentation, never plans it, and never tries to finish a sign-in on the
user's behalf. The local stdio `emo-mcp` server needs no sign-in at all, so
this adapter's installation is fully automatic once the target path resolves.

### Boundaries

* Message bodies stay in memory inside the emo client. No body, filename,
  attachment key or mention is written to disk, to logs or to test
  artifacts; envelopes and logs carry references and metadata only.
* Only official interfaces are used: Orca's own CLI and emo's own MCP server.
  No private protocol, no hook, no injection, no scraping, no desktop
  automation, no screen or keyboard takeover.
* Channel traffic is outbound only. There is no webhook mode and no public
  relay in this adapter.
* Sends stay an explicit act. The Orca agent is the caller, the destination
  and the content are confirmed by the user, and attachments stay off.
* Credentials are environment variables only, and diagnostics are
  content-free.

## Direction B — emo → Orca agent (contract only, stage 2/3)

This direction is written down so that stage 2 and stage 3 do not invent a
private protocol. It is **not implemented in this batch**: no emo code calls
`orca orchestration send` yet.

Discovery uses Orca's own chat listing:

```text
orca bot chats [--bot <name>] [--all] [--json]
```

Delivery uses Orca's own inter-agent mail:

```text
orca orchestration send --to bot:<handle> --chat <id|new> --type question|handoff \
  --subject <text> --body-file <path>
```

`--chat <id>` targets a chat found by `orca bot chats`, and `--chat new`
starts a new one. The relationship to stage 3 is deliberate: target-driven
automatic dispatch reuses exactly this discovery-then-delivery pair, and adds
no new Orca surface. The same boundaries apply in that direction: official
interfaces only, no message body on disk, no cloud relay, and an explicit
authorization before anything is delivered.

## Contract evidence and what was not verified

The command shapes come from Orca's official machine-readable command schema,
`orca agent-context --json`, whose output declares `schemaVersion` 1 and 429
commands. The subset this adapter uses is pinned as an offline fixture in
[`crates/emo-harness/tests/fixtures/connectors/orca-agent-context-commands.json`](../crates/emo-harness/tests/fixtures/connectors/orca-agent-context-commands.json),
together with the expected argument vectors in
[`orca.json`](../crates/emo-harness/tests/fixtures/connectors/orca.json).

**Not verified on a real machine in this batch:**

* `orca bot tools add` was not executed, so this document does not claim a
  successful live installation.
* `orca bot tools rm` was not executed.
* `orca bot tools connect` was not executed; the browser sign-in was never
  started or finished.
* `orca bot chats` and `orca orchestration send` were not executed; direction
  B is a contract only.
* No Orca internal state file was read or written. Everything goes through
  Orca's own CLI.
* The real shape of `orca bot tools --json` output was not observed, so the
  listing parser is deliberately tolerant and fails closed on an unreadable
  listing.

## Where the code lives

* [`crates/emo-harness/src/connector.rs`](../crates/emo-harness/src/connector.rs) —
  the connector model, the argument-vector construction and the fail-closed
  rules.
* [`crates/emo-harness/src/registry_connector.rs`](../crates/emo-harness/src/registry_connector.rs) —
  the Orca entry.
* [`crates/emo-harness/tests/connector_contract.rs`](../crates/emo-harness/tests/connector_contract.rs) —
  the offline contract tests.
* [`packaging/harness-adapters/orca/plugin.json.in`](../packaging/harness-adapters/orca/plugin.json.in) —
  the plugin-v1 descriptor, `harness.plan` only, with an empty closed
  configuration schema.

See also the [Harness matrix](harness-matrix.md) for the adapter's version,
capability and verification label.
