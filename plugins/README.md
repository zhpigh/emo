# Install artifacts

These are reviewable copies of the thin instructions installed by
`emo setup --dry-run` / `emo setup`.

- `claude-code/`: Claude Code plugin manifest and emo skill.
- `codex/`: Codex skill/guide layout.
- `generic/`: Harness-independent fallback guide.

The setup command detects actual installations and writes equivalent files
under the user's home. It does not read this directory at runtime. Channel
credentials remain environment variables and are never copied into a plugin.
