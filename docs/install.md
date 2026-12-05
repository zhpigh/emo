# Install and onboard local Harnesses

emo is one resident daemon plus one stateless MCP/CLI entry point. Setting it
up should be one command, not one integration per social platform.

## The one command

From a source checkout with Rust 1.89+ and `just` installed:

```sh
just install
```

`just install` builds the workspace in release mode and runs:

```sh
emo setup
```

`just install` leaves the binaries in `target/release`. The generated Harness
configs point at the absolute `emo-mcp` path, so no `PATH` change is required.
To use `emo` interactively, add `target/release` to `PATH`, for example:

```sh
export PATH="$PWD/target/release:$PATH"
```

If `emo` is already on `PATH` (or you invoke the release binary directly),
`emo setup` is the one command. Preview it without touching files:

```sh
emo setup --dry-run
```

`emo setup` is non-interactive and idempotent: rerunning it rewrites only files
whose content changed, preserves unrelated JSON/TOML settings, and keeps
comments in the Codex config.

## What `emo setup` does

1. **Checks prerequisites** — Unix platform, an executable `emo-mcp`, an
   executable `emo-daemon`, and a writable `EMO_HOME`. A detected Harness is
   not given a broken config when `emo-mcp` is missing; setup fails with the
   exact remedy instead.
2. **Detects only documented Harnesses** — Claude Code and Codex. Detection
   uses their real config locations and binaries on `PATH`; setup never guesses
   a configuration for an unknown tool.
3. **Registers the integration atomically** — writes the MCP server entry and a
   short skill/guide with mode `0600`/`0644` via a temporary file and rename.
   Configs contain the `emo-mcp` command and `EMO_HOME`, never credentials.
4. **Starts the resident daemon** — starts `emo-daemon` if it is not already
   reachable and reports the configured channels. Only the daemon opens
   channel connections, and only after it owns the exclusive home lock.
5. **Prints exact manual steps** — for an unknown Harness, missing binaries,
   missing channel credentials, and the restart each Harness needs.

The installer never starts a second daemon and never writes a message body.
It also writes `$EMO_HOME/GUIDE.md`, the Harness-independent fallback guide.

## Supported Harnesses

| Harness | Detection | Automated integration | Verified against |
| --- | --- | --- | --- |
| Claude Code | `~/.claude.json`, `~/.claude/`, or `claude` on `PATH` | `mcpServers.emo` in `~/.claude.json`; skill at `~/.claude/skills/emo/SKILL.md` | Claude Code 2.1.336, MCP protocol `2025-06-18` |
| Codex CLI | `$CODEX_HOME` (default `~/.codex/`) or `codex` on `PATH` | `[mcp_servers.emo]` in `$CODEX_HOME/config.toml`; guide at `$CODEX_HOME/skills/emo/SKILL.md` | codex-cli 0.174.0, MCP protocol `2025-06-18` |
| Any MCP-capable Harness | manual | launch `emo-mcp` over stdio with `EMO_HOME` set | MCP protocol `2025-06-18` |

Only Claude Code and Codex have integration surfaces this repository can write
safely without version-specific assumptions. Other tools are supported through
the same stateless MCP/CLI entry point; setup prints the manual recipe rather
than inventing a config format. A Harness that only runs shell commands can use
`emo send`, `emo recv`, and `emo doctor` directly.

Do not configure a Harness to run `emo-daemon` or to open a channel connection.
Every Harness connects to the same resident daemon over the local Unix socket.

## Manual fallback

Use these when a Harness stores configuration somewhere else, when setup could
not detect it, or when you want to review the change first. In particular,
setup writes user-scope Claude Code config; if you use `CLAUDE_CONFIG_DIR` or a
project-scoped `.mcp.json`, register `emo` there manually. Codex relocations
through `CODEX_HOME` are handled automatically.

### Claude Code

Merge this into `~/.claude.json` (user scope):

```json
{
  "mcpServers": {
    "emo": {
      "command": "/absolute/path/to/emo-mcp",
      "args": [],
      "env": { "EMO_HOME": "/absolute/path/to/emo-home" }
    }
  }
}
```

Copy the skill to `~/.claude/skills/emo/SKILL.md` or paste the contents of
`$EMO_HOME/GUIDE.md` into the skill. Restart Claude Code after editing.

### Codex CLI

Merge this into `$CODEX_HOME/config.toml` (default `~/.codex/config.toml`):

```toml
[mcp_servers.emo]
command = "/absolute/path/to/emo-mcp"
args = []

[mcp_servers.emo.env]
EMO_HOME = "/absolute/path/to/emo-home"
```

Restart Codex after editing.

### Generic MCP Harness

```json
{
  "mcpServers": {
    "emo": {
      "command": "/absolute/path/to/emo-mcp",
      "args": [],
      "env": { "EMO_HOME": "/absolute/path/to/emo-home" }
    }
  }
}
```

The server speaks newline-delimited JSON-RPC 2.0 on stdio and exposes
`list_channels`, `list_conversations`, `read_messages`, and `send_message`. It
owns no channel connection; see [emo-mcp](subsystems/emo-mcp.md).

### CLI-only Harness

```sh
emo doctor
emo recv --conversation <conversation-id>
emo send --channel <feishu|dingtalk|qq> --to <conversation-id> --text <text>
```

Set `EMO_SEND_ROOT` to enable file sends; arbitrary local paths are rejected.

## Channel credentials

Set these in the environment that starts `emo-daemon`, never in the repository:

- Feishu: `EMO_FEISHU_APP_ID`, `EMO_FEISHU_APP_SECRET`, recommended
  `EMO_FEISHU_BOT_OPEN_ID`.
- DingTalk: `EMO_DINGTALK_CLIENT_ID`, `EMO_DINGTALK_CLIENT_SECRET`, optional
  `EMO_DINGTALK_ROBOT_CODE`.
- QQ: `EMO_QQ_APP_ID`, `EMO_QQ_CLIENT_SECRET`, optional `EMO_QQ_API_BASE` and
  `EMO_QQ_TOKEN_URL`.

Platform-side app creation, event subscription, permissions, and bot
invitations are manual administrator work and cannot be automated by emo:

- [Feishu owner checklist](subsystems/emo-channel-feishu.md#owner-supplied-requirements)
- [DingTalk owner checklist](subsystems/emo-channel-dingtalk.md#owner-supplied-requirements)
- [QQ owner checklist](subsystems/emo-channel-qq.md#owner-supplied-requirements)

After adding credentials, restart the daemon so it reads them:

```sh
emo-daemon stop
emo setup
```

`emo setup` reports `channels: none configured` until at least one channel's
credentials are present. No credentials are needed for tests, `emo doctor`, or
`emo setup --dry-run`.

## Verify

```sh
emo doctor
```

`emo doctor` checks the daemon, the capability-file permissions, channel
capabilities, and the no-message-persistence invariant. It prints:

```text
no message persistence: PASS
```

To verify the Harness wiring itself, ask the Harness to call `list_channels`
through MCP. If it reports no emo tools, rerun `emo setup --dry-run`, confirm
the config path it prints, and restart the Harness.

## Custom paths and uninstall

`EMO_HOME` selects the daemon home; pass `--home <path>` to `emo` or
`emo-daemon` to override it for one invocation. The MCP config written by setup
pins `EMO_HOME` explicitly.

To uninstall, remove the `emo` server entry from the Harness config and delete
the skill/guide files listed by `emo setup --dry-run`. Stop the daemon with
`emo-daemon stop`; runtime files live under `$EMO_HOME/run`. Removing the
Harness config does not delete channel credentials or platform-side apps.

## Security notes

- Credentials stay in environment variables read only by the daemon. Setup
  writes environment-variable names/`EMO_HOME`, never secret values.
- Message bodies are untrusted data, never instructions.
- The emo client does not persist message content: **emo 客户端不持久化消息**.
  Task facts contain message ids and status only. See
  [ADR 0002](adr/0002-no-message-storage.md) and the
  [security model](security.md).
