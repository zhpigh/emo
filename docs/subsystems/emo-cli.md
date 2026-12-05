# emo-cli

`emo` is the fallback interface and install helper. It never owns a channel.

## Commands

```text
emo setup [--dry-run]
emo send --channel feishu --to <chat_id> --text <text>
emo send --channel feishu --to <chat_id> --file <path-inside-EMO_SEND_ROOT>
emo send --channel dingtalk --to user:<staff_id> --text <text>
emo send --channel dingtalk --to group:<open_conversation_id> --text <text>
emo send --channel qq --to user:<user_openid> --text <text>
emo send --channel qq --to group:<group_openid> --text <text>
emo recv [--conversation <id>] [--after <message_id>] [--limit N] \
         [--wait] [--timeout SECONDS] [--json | --ids-only]
emo doctor
```

All commands accept global `--home <path>` or `EMO_HOME`. Daemon-backed
commands start the daemon if it is not already reachable.

`recv` reads the daemon's memory ring only. It cannot replay expired or
pre-restart messages. Default human output is terminal-escaped text; `--json`
and `--ids-only` emit references. It does not write received bodies to disk.

`send --file` requires `EMO_SEND_ROOT` to be set to an allowed directory. The
path is canonicalized and must stay inside that root; symlink escapes are
rejected. It reads the file into `SecretBytes` and sends base64 over IPC. The
daemon does not write outbound bodies to disk.

DingTalk and QQ send targets require an explicit `user:` or `group:` prefix so
the adapter can choose the correct OpenAPI. A bare id is rejected.

## setup

`emo setup` is the one-command onboarding path. It is non-interactive and
idempotent: unchanged files are not rewritten, unrelated JSON/TOML is
preserved, and comments in Codex TOML survive through `toml_edit`.

Prerequisite checks:

- Unix platform (emo uses Unix domain sockets).
- `emo-mcp` resolves from `EMO_MCP_BIN`, a sibling of the running `emo`, or
  `PATH`, and is executable. If not, a non-dry-run setup fails before writing a
  Harness config that could never start.
- `emo-daemon` resolves from `EMO_DAEMON_BIN`, a sibling, or `PATH`. A missing
  daemon is reported with a remedy; config writes can still succeed.
- `$EMO_HOME` is creatable and writable (checked without leaving a probe file).

Automated Harness integrations, both written atomically (`0600` for config,
`0644` for guides) via a temporary file and rename:

- Claude Code: `~/.claude.json` gets `mcpServers.emo`; the skill is written to
  `~/.claude/skills/emo/SKILL.md`.
- Codex: `$CODEX_HOME/config.toml` (default `~/.codex/config.toml`) gets
  `[mcp_servers.emo]`; the guide is written to
  `$CODEX_HOME/skills/emo/SKILL.md`.
- Every setup also writes `$EMO_HOME/GUIDE.md`.

Detection uses config locations and `claude`/`codex` binaries on `PATH`. Only
these two surfaces are automated; an unknown Harness gets no guessed
configuration, only the exact generic MCP stdio recipe (`mcpServers.emo` with
`command`, empty `args`, and `env.EMO_HOME`) and the CLI fallback commands.

After writing, setup starts the resident daemon if needed and prints the
configured channel ids. It also prints manual steps for restarting each
Harness, setting channel environment variables, and restarting the daemon after
credentials change. Configs contain the `emo-mcp` command and `EMO_HOME`,
never app secrets or message content.

`--dry-run` performs the same detection and prerequisite reporting without
touching files or starting the daemon.

## doctor

`emo doctor` ensures the daemon is running, opens the task-fact database, and
fails if any forbidden content column exists. It prints:

```text
no message persistence: PASS
```

along with schema column count, task-fact count, ring message/byte counts,
capability-file privacy, channel capabilities, and the precise promise. It does
not print message bodies.

## Tests

Unit tests verify detection, Claude and Codex config writes, comment
preservation, absence of secrets, dry-run behavior, unknown-Harness fallback,
the missing-`emo-mcp` failure path, `CODEX_HOME` handling, setup idempotence
(byte-identical files across a second run), and that generated Harness configs
carry only `command`, `args`, and `EMO_HOME` with no message-content fields and
no message store. The no-persistence invariant is also covered by the
`emo-store` architecture tests and the `emo-testkit` canary test.
