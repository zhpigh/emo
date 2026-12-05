# emo-cli

`emo` is the fallback interface and install helper. It never owns a channel.

## Commands

```text
emo setup [--dry-run]
emo plugin list
emo plugin info <id>
emo plugin install <local-package-directory>
emo plugin enable <id>
emo plugin disable <id>
emo plugin remove <id>
emo send --channel feishu --to <chat_id> --text <text>
emo send --channel feishu --to <chat_id> --file <path-inside-EMO_SEND_ROOT>
emo send --channel wecom --to user:<userid> --text <text>
emo send --channel wecom --to group:<chatid> --text <text>
emo recv [--conversation <id>] [--after <message_id>] [--limit N] \
         [--wait] [--timeout SECONDS] [--json | --ids-only]
emo doctor
```

All commands accept global `--home <path>` or `EMO_HOME`. Daemon-backed
commands start the daemon if it is not already reachable. The first runtime
channel packages are `feishu` and `wecom`; DingTalk, QQ, and WeChat remain staged
adapters and are not loaded until runtime wrappers are added.

Sending is denied by default. Set `EMO_ALLOW_SEND=1` in the daemon environment
and configure explicit channel/conversation allowlists before using `send`.
Installing or enabling a channel plugin does not authorize sending.

`recv` reads the daemon's memory ring only. It cannot replay expired or
pre-restart messages. Default human output is terminal-escaped text; `--json`
and `--ids-only` emit references. It does not write received bodies to disk.

`send --file` requires `EMO_SEND_ROOT` to be set to an allowed directory. The
path is canonicalized and must stay inside that root; symlink escapes are
rejected. It reads the file into `SecretBytes` and sends base64 over IPC. The
daemon does not write outbound bodies to disk.

WeCom send targets require an explicit `user:` or `group:` prefix so the
adapter can choose the correct API. A bare id is rejected. WeCom is the
`wecom` / 企业微信 channel; WeChat (`wechat` / `微信`) is a separate opt-in
desktop channel provided by `emo-channel-wechat-desktop`. DingTalk and QQ use
the same target prefixes in their staged adapters.

## setup

`emo setup` is the one-command onboarding path. It is non-interactive and
idempotent: unchanged files are not rewritten, unrelated JSON/TOML is
preserved, and comments in Codex TOML survive through `toml_edit`.

Setup is split into a read-only planning phase and a transactional apply phase:

1. `plan` validates absolute `CLAUDE_CONFIG_DIR`/`CODEX_HOME` values, checks
   prerequisites, detects Harnesses, and pre-parses every existing config into
   the exact bytes to write. Malformed JSON/TOML fails here, before any file is
   touched.
2. `apply` proves `$EMO_HOME/facts.db` exists, is nonzero, and has the
   `task_facts` schema, takes an exclusive cross-process `$EMO_HOME/setup.lock`,
   verifies the schema again under the lock, then writes. On any failure,
   completed writes are rolled back; a distinct message is printed if rollback
   itself fails.

Prerequisite checks:

- Unix platform (emo uses Unix domain sockets).
- `emo-mcp` resolves from `EMO_MCP_BIN`, a sibling of the running `emo`, or
  `PATH`, and is executable. If not, a non-dry-run setup fails before writing a
  Harness config that could never start.
- `emo-daemon` resolves from `EMO_DAEMON_BIN`, a sibling, or `PATH`.
- `$EMO_HOME` is reported `UNVERIFIED` during planning and becomes `ok` only
  after the daemon has initialized the task-fact store.

The binary also starts the resident daemon, waits for the store, and requires
that `emo-mcp` answers an MCP `initialize` request before applying config. A
daemon or MCP failure exits nonzero and writes no Harness config.

Automated Harness integrations, all written atomically (`0600` for config,
`0644` for guides) via a temporary file and rename. Symlinked config files are
canonicalized so the real target is updated and the link survives:

- Claude Code: the user config gets `mcpServers.emo`. With
  `CLAUDE_CONFIG_DIR` set, the config is
  `$CLAUDE_CONFIG_DIR/.claude.json` and the skill is
  `$CLAUDE_CONFIG_DIR/skills/emo/SKILL.md`; otherwise they are
  `~/.claude.json` and `~/.claude/skills/emo/SKILL.md`.
- Codex: `$CODEX_HOME/config.toml` (default `~/.codex/config.toml`) gets
  `[mcp_servers.emo]`; the guide is written to
  `$CODEX_HOME/skills/emo/SKILL.md`. A missing `CODEX_HOME` is created by the
  atomic write path. When the `codex` Harness plugin is installed and enabled,
  its declarative plan replaces the built-in planner; the CLI still authorizes
  only these two exact paths and performs the same transactional writes.
- Every setup also writes `$EMO_HOME/GUIDE.md`.

Detection uses config locations (including explicit `CLAUDE_CONFIG_DIR` and
`CODEX_HOME`) and `claude`/`codex` binaries on `PATH`. Only these two surfaces
are automated; an unknown Harness gets no guessed configuration, only a
manual, Harness-specific generic MCP stdio recipe (`mcpServers.emo` with
`command`, empty `args`, and `env.EMO_HOME`) and the CLI fallback commands.

After writing, setup prints the configured channel ids. It also prints manual
steps for restarting each Harness, setting channel environment variables, and
restarting the daemon after credentials change. Configs contain the `emo-mcp`
command and `EMO_HOME`, never app secrets or message content.

`--dry-run` performs built-in detection and prerequisite reporting without
touching files, starting the daemon, validating a Harness plugin package, or
executing a Harness plugin. It marks `EMO_HOME` `UNVERIFIED` and labels a
generic recipe as a candidate rather than a usable recipe.

## plugin

`emo plugin` manages explicit local packages only. Installation is disabled by
default. Enable, disable, and remove acquire the daemon's exclusive lock and
therefore require the daemon to be stopped; start it again after enabling.
There is no registry, downloader, installer hook, or manifest-driven shell
execution. See [plugin lifecycle](../plugins/lifecycle.md).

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
the missing-`emo-mcp` failure path, `CLAUDE_CONFIG_DIR` config/skill paths,
creation of a missing `CODEX_HOME`, symlink preservation, rollback after a
later write fails, refusal to write before the store schema exists (including a
zero-byte race), concurrent setup serialization, and that generated Harness
configs carry only `command`, `args`, and `EMO_HOME` with no message-content
fields and no message store. Binary-level tests prove a daemon-start failure
exits nonzero and leaves Harness config untouched. When the real `claude` or
`codex` CLI is installed, live checks prove `claude mcp get emo` reads a
non-default `CLAUDE_CONFIG_DIR` and `codex mcp get emo` reads a created missing
`CODEX_HOME`; otherwise those checks skip. The no-persistence invariant is also
covered by the `emo-store` architecture tests and the `emo-testkit` canary test.
