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

Detection and writes are modeled on ego-lite's thin install:

- Claude Code: `~/.claude.json` gets `mcpServers.emo`; the skill is written to
  `~/.claude/skills/emo/SKILL.md`.
- Codex: `~/.codex/config.toml` gets `[mcp_servers.emo]`; the skill is written
  to `~/.codex/skills/emo/SKILL.md`.
- Every setup also writes `$EMO_HOME/GUIDE.md`.
- Unknown Harness: no guessed configuration; prints exact CLI fallback
  commands and leaves the shared guide.
- `--dry-run` reports what would be written without touching files.
- Existing JSON/TOML is parsed and preserved. Writes are atomic with mode
  `0600`; comments in Codex TOML survive through `toml_edit`.
- Configs contain the `emo-mcp` command and `EMO_HOME`, never app secrets.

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

Unit tests verify Claude and Codex config writes, comment preservation, absence
of secrets, dry-run behavior, and unknown-Harness fallback.
