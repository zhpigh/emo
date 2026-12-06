# emo-plugin-codex

`crates/emo-plugin-codex` is the reference Harness plugin. The independent
`emo-plugin-codex` executable accepts one `harness.plan` request and returns a
declarative setup plan. The reference implementation does not write files or
execute commands, and the protocol intentionally grants no host-mediated
filesystem or network capability. The native process still inherits its OS
user's permissions; this slice does not establish an OS sandbox.

The plan preserves the existing Codex behavior:

- `[mcp_servers.emo]` in `$CODEX_HOME/config.toml`;
- `$CODEX_HOME/skills/emo/SKILL.md`;
- existing TOML content and comments preserved;
- the precise no-message-persistence promise in the guide.

`emo-cli` authorizes only those exact two paths, validates base64 content and
modes, and applies the plan through the normal locked rollback-capable setup
writer. An absent Codex installation produces no writes. When no enabled Codex
plugin is installed, the legacy built-in planner remains as a compatibility
fallback.

See [plugin contract](../plugins/contract.md) and
[emo-cli setup](emo-cli.md#setup).
