# Orca integration — the official connector contract

Status: stage 1 of the Harness adaptation. Direction A (Orca agent → emo
channels) is **library-level implemented, not yet wired into the CLI**: the
connector model, the argument vectors and the fail-closed rules exist as a
library plus offline fixtures, but `emo setup` and `emo harness show` do not
reference the connector registry yet, so **no command in the product can run
this adapter today**. Orca has no hand-written MCP configuration file, so the
official installation surface is Orca's own CLI registration, `orca bot tools
add`. Direction B (emo → Orca agent) is written down as a contract only and is
implemented in stage 2/3.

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

## Direction A — Orca agent → emo channels (library-level, not yet in the CLI)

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
| `desktop_status` | whether a desktop connector is configured; the personal WeChat 4.2.1 AX connector is not loaded by the daemon |
| `list_desktop_conversations` | compatibility tool; native personal WeChat listing is paused |
| `read_desktop_conversation` | compatibility tool; native personal WeChat reading is paused |
| `send_message` | send a text message through a connected channel |

Personal WeChat does not list, read, receive, or send in this release, and the
daemon does not load the AX desktop connector, so `desktop_status` reports it as
not configured. WeCom
(`wecom`) remains an independent official send/receive channel.

The MCP protocol version is `2025-06-18` and the server name is `emo`.

### Acceptance goal, and the gap that is still open

The goal for direction A is that an Orca agent can complete the three core
operations that correspond to Orca's own Slack connector: **list
conversations, read messages, send messages**. That is a product goal, not a
verified conclusion. It has not been verified on a real machine, because no
live `orca bot tools add` has been run and nothing in the product can run the
adapter yet.

Orca's own Slack command surface is wider than that. The official
`orca slack *` commands were read from `orca agent-context --json` on
2026-12-06, and the difference against emo's MCP surface is:

| Capability | Orca's own Slack connector | emo over MCP to an Orca agent | Difference |
|---|---|---|---|
| List conversations | `slack find` (channels, people, full-text `--search`), `slack list` (task lists) | `list_channels`, `list_conversations` (bounded in-memory ring only) | **Missing:** cross-conversation search |
| Read messages | `slack read` (channel or thread, `--limit`, `--before`, `--download`) | `read_messages` (`after`/`limit`, bounded ring) | **Missing:** thread reads, file download, history paging |
| Send messages | `slack post` (channel/thread/DM, `--at` for scheduled) | `send_message` (text, optional `file_path`, `reply_to`) | **Missing:** scheduled sends |
| Attachments | `slack attach --file` | `send_message.file_path`, only inside `EMO_SEND_ROOT` | Different shape, off by default |
| Edit a message | `slack edit` | none | **Missing** |
| Delete a message | `slack delete` | none | **Missing** |
| React with an emoji | `slack react` | none | **Missing** |
| Pin a message | `slack pin` | none | **Missing** |
| Canvas / task list | `slack canvas`, `slack list` | none | **Missing** |
| Scheduled messages | `slack scheduled` | none | **Missing** |
| Membership diagnostics | `slack check` | `list_connections`, `connection_status` (webhook connections only) | Different semantics |
| Connector account state | `bot connectors --offer slack\|linear\|github\|google\|webhook` | `list_channels`, `connection_status` | Different semantics: emo covers more channels, but not per-service account state |

The three core operations are the acceptance target. Everything marked
**Missing** above is a known gap, not a claim.

### Install

```text
orca bot tools add "<absolute path of emo-mcp>" --name emo --bot <handle>
```

The adapter builds the argument vector directly, without a shell:

```text
["orca", "bot", "tools", "add", "<absolute path>", "--name", "emo", "--bot", "<handle>"]
```

The planner checks the add and remove templates against the supported Orca
command shapes. `<NAME>` must occupy the value after `--name` for add, or the
positional name for remove. The planner substitutes the same `tool_name` it
checks for conflicts or ownership, and refuses hardcoded or misplaced names
before returning any argv.

The target is the absolute path of the local `emo-mcp` executable. It is
resolved with the same order the CLI already uses: `EMO_MCP_BIN`, then a
sibling of the running binary, then `PATH`. A candidate that is not an
absolute path to an executable file is refused instead of guessed. This is
stricter than the CLI, which accepts the `EMO_MCP_BIN` value as given: the
adapter refuses a relative path, and only `resolve_install_target` can build
a target, so a relative path cannot reach a planned command.

Before anything is added, the adapter reads the bot's own tool list with the
official listing command:

```text
orca bot tools --bot <handle> --json
```

Orca's listing is an envelope, not a bare list. The shape was checked against
Orca 1.4.291 on 2026-12-06:

```text
{"id":<request id>,"ok":true,
 "result":{"agent":<str>,"own":[…],"inherited":[{"name":<str>}],
           "hostMcpServers":<bool>,"problems":{}},
 "_meta":{"runtimeId":<str>}}
```

If a tool named `emo` is already registered, the install is refused. The
existing tool is never overwritten, never removed first, and never replaced.
Ownership is not guessed from the listed source: a same-name tool from another
source is refused as well.

A name the bot **inherits** counts as taken as well, and this is a deliberate
conservative choice: an inherited tool occupies the name in the bot's own tool
namespace, so registering the same name again would collide with it. A name
the bot only inherits is therefore refused for an install and is also not
removable through `orca bot tools rm`, because it belongs to the owner's
setup rather than to the bot.

The envelope is accepted only when `ok` is the boolean `true`. Any other
value or a missing `ok`, any `error` field, duplicate JSON keys, and any listed
entry without a readable name are rejected rather than treated as an empty
listing. On the machine where the shape was checked, every bot's `own` list
was empty, so the exact field set of an `own` entry is still unobserved; the
parser requires a non-empty `name` string.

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
* Approval of a send is the host client's business. emo's own `send_message`
  tool has no second confirmation step of its own; whether a send is allowed
  is decided by the host client's approval policy, and a local stdio
  configuration alone cannot enforce every client's global policy.
* Attachments are off by default. `send_message`'s `file_path` is available
  only when the operator has set `EMO_SEND_ROOT` to an allowed directory;
  without it, a file send is refused.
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
together with the expected argument vectors and the official listing envelope
in [`orca.json`](../crates/emo-harness/tests/fixtures/connectors/orca.json).

The listing envelope shape was checked against Orca 1.4.291 on 2026-12-06 by
running the read-only listing command `orca bot tools --bot <handle> --json`.
No installation command was run to produce it.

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
* The exact field set of an `own` entry is still unobserved: every bot on the
  machine where the shape was checked had an empty `own` list. The parser
  reads only a non-empty `name` string and fails closed on every other shape.
* The three core operations in the acceptance goal above have not been
  exercised by a real Orca agent.
* Nothing in the product runs this adapter: `emo setup` and `emo harness show`
  do not reference the connector registry, so the connector registry is
  additive and inert until that wiring lands.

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
