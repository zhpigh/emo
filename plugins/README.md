# Install artifacts

These are reviewable copies of the thin instructions installed by
`emo setup --dry-run` / `emo setup`.

- `claude-code/`: Claude Code plugin manifest and emo skill.
- `codex/`: Codex skill/guide layout.
- `generic/`: Harness-independent MCP stdio and CLI fallback guide.

Only Claude Code and Codex receive equivalent guides under the user's home. Additional verified adapters receive only an official MCP server entry. It does not read this directory at
runtime. Unknown Harnesses receive the generic recipe printed by setup rather
than a guessed config. Channel credentials remain environment variables and are
never copied into a plugin.

Supported surfaces and manual fallback steps are documented in
[`docs/install.md`](../docs/install.md).
