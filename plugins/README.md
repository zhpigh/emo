# Harness install artifacts and runtime plugin profile

This directory contains two different kinds of reviewable inputs:

- `claude-code/`, `codex/`, and `generic/` are thin Harness instruction
  artifacts installed by `emo setup --dry-run` / `emo setup`. Setup detects
  actual Claude Code and Codex installations and writes equivalent files under
  the user's home. It does not read these artifacts at runtime. Unknown
  Harnesses receive the generic recipe printed by setup rather than a guessed
  config.
- `default-profile.json` recommends the first runtime plugin profile. Runtime
  packages are built from `packaging/plugins/` by `just plugin-packages` and
  installed explicitly with `emo plugin install`. They are independent
  executables, not files in this directory.

The plugin manifest and protocol intentionally grant no host-mediated filesystem
or network capability. Plugins are native subprocesses, however, and inherit
their OS user's permissions; this slice does not establish an OS sandbox.

Only Claude Code and Codex receive equivalent guides under the user's home.
Additional verified adapters receive only an official MCP server entry. Setup
does not read this directory at runtime. Unknown Harnesses receive the generic
recipe printed by setup rather than a guessed config.

Channel credentials remain environment variables and are never copied into a
package, plugin, or Harness artifact. Runtime package layout, permissions, and
lifecycle are documented in [`docs/plugins/contract.md`](../docs/plugins/contract.md)
and [`docs/plugins/lifecycle.md`](../docs/plugins/lifecycle.md).

Batch-51/52/53/54/55/56 Harness planning descriptors live under
[`packaging/harness-adapters`](../packaging/harness-adapters/README.md). They
mirror the twenty-two newer registry contracts using plugin-v1 metadata and remain
disabled/not executable; they do not add a second setup runtime.

Supported Harness surfaces and manual fallback steps are documented in
[`docs/install.md`](../docs/install.md).
