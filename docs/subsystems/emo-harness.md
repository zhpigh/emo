# emo-harness

`emo-harness` describes the user-scope local stdio install contracts that `emo setup` can write. `emo harness list` lists their IDs; `emo harness show <id>` prints the official source, default location, adapter version, API/protocol compatibility, declared capabilities and verification label, or exits `unsupported`. Neither command inspects credentials, runs a Harness, or starts the daemon.

An adapter defines its identity, config path and override, detection evidence, server-entry format and item-88-aligned capability metadata. Adapter/plugin version `0.1.0`, API/protocol version `1`, inclusive core compatibility `0.1.0`, and the sole `harness.plan` capability are explicit registry fields. The renderer takes only the existing config, the absolute `emo-mcp` command and `EMO_HOME`. It does not write files, enumerate the environment, or enable remote transport. Setup owns the transaction.

JSON contracts support strict JSON only: malformed/JSONC files fail closed rather than stripping comments. A conflicting existing `emo` entry on a newly supported client must be reviewed manually, not overwritten. The pre-existing Claude/Codex entry replacement behavior is unchanged. Cursor, Junie CLI, Factory Droid, Devin Local, Roo Code, Pi and T3 Code use root `mcpServers`; Amp uses root `amp.mcpServers`; OpenCode uses `mcp.servers` with a command array and `environment` map; Zed uses root `context_servers`. Continue uses a root `mcpServers` YAML sequence and requires an existing `name`, `version` and `schema: v1`; its renderer preserves comments and rejects duplicate mapping keys before mutation. gptme uses comment-preserving `[[mcp.servers]]` TOML, adds missing MCP enablement, aborts on explicit disablement, and rejects sibling runtime/local overlays that could shadow the entry; setup rechecks those overlays under the lock before writes. Goose edits an existing shared YAML `extensions` mapping, preserves unrelated provider/model/permission settings, and rejects aliases, tags and merge keys before mutation. Its current etcetera 0.11 default is XDG on macOS and Linux, with an absolute `GOOSE_PATH_ROOT` selecting `<root>/config/config.yaml` instead.

For detected Pi, T3 Code and gptme installations, setup also performs a
read-only project-layer check during planning and repeats it under the setup
lock before writes. A known `emo` override that may override or disable the
user-scope server fails closed unless `--acknowledge-project-overrides` is
specified. Acknowledgment preserves project configuration and emits a warning;
it does not guarantee that the project will use the user-scope entry. Planning
captures the exact bytes of each supported layer, and apply aborts before any
write if those bytes changed. Thus a T3 Code `projectSettingsOverrides.emo` entry
that appears after an acknowledged plan cannot be deleted by stale pre-rendered
settings. The bounded scope is `<cwd>/.pi/mcp.json`, all
`projectSettingsOverrides[*]` entries in effective T3 settings (project IDs are
opaque), and gptme's `<cwd>/gptme.toml`, `<cwd>/gptme.local.toml`,
`<cwd>/.github/gptme.toml` and `<cwd>/.github/gptme.local.toml` for an `emo`
server, `[mcp] enabled = false`, or explicit `[mcp] auto_start = false`, including
equivalent inline TOML. An absent optional `auto_start` key is not an explicit
project override; gptme's documented constructor default is false, while emo's
user-scope renderer sets it to true. Pi/gptme ancestors and other inherited
layers are not inspected; this is not a comprehensive effective-configuration
resolver.

Workspace project-config inspection rejects symlinks at the file and at every
parent component below the canonical workspace root before reading contents.
Diagnostics never include file contents. T3 Code's effective settings file is
user-scope rather than workspace-scope, but a symlink at that final file still
fails closed because it is both project evidence and a planned write target.

Detection uses local metadata only. Amp requires an existing strict-JSON config. OpenCode default detection also requires an existing strict-JSON config, but an explicit `EMO_OPENCODE_CONFIG_DIR` is sufficient detection evidence and may create `opencode.json` in an empty override directory. Setup rejects an ambiguous sibling `.jsonc` file; directory or binary presence alone is not sufficient for default detection because both clients accept JSONC. Continue, Roo Code and Goose require an existing file even with an override: Continue needs user-owned metadata, Roo Code storage can be redirected by the editor, and Goose shares provider/model/permission policy in one YAML file. Goose binary presence alone is also insufficient. Zed, Pi and T3 Code use strict JSON, never JSONC. Detection never executes a discovered client. The batch-51/52/55 adapters receive no skill files and are not live-account verified. `EMO_CURSOR_MCP_PATH`, `EMO_CONTINUE_CONFIG_PATH`, `EMO_ZED_SETTINGS_PATH`, `EMO_DEVIN_MCP_PATH`, `EMO_ROO_MCP_SETTINGS_PATH`, `EMO_PI_MCP_PATH`, `EMO_T3_CODE_SETTINGS_PATH`, `EMO_GPTME_CONFIG_PATH` and `EMO_GOOSE_CONFIG_PATH` are exact config-file overrides; `EMO_OPENCODE_CONFIG_DIR` is a config-directory override. An absolute `XDG_CONFIG_HOME` is honored for gptme with installation evidence and for Goose through etcetera 0.11 on macOS and Linux; an absolute `GOOSE_PATH_ROOT` selects `<root>/config/config.yaml`. The corresponding `EMO_*` exact-file override takes precedence. gptme requires installation evidence at the redirected location or a `gptme` executable on `PATH`. These `EMO_*` names are emo-specific, not client settings.

Connector-style adapters are kept apart from the file-writing registry. `CONNECTOR_ADAPTERS` holds harnesses whose official installation surface is their own CLI instead of a user configuration file. The Orca entry registers the local `emo-mcp` executable with `orca bot tools add`, builds argument vectors without a shell, refuses a same-name tool instead of overwriting or removing it — an inherited name counts as taken too — keeps the browser sign-in `orca bot tools connect` a human step, and never reads or writes a Harness's internal state files. It is checked offline against the official `orca agent-context` schema snapshot and the official `orca bot tools --json` listing envelope; no live Orca installation was performed. The entry is library-level only: `emo setup` and `emo harness show` are not wired to the connector registry, so no command in the product can execute it yet. See [the Orca integration document](../orca-integration.md).

To add an adapter, verify the official location, stdio schema and approval settings; add the registry row, a fixture to `crates/emo-harness/tests/fixtures/install.json`, and a matching packaging descriptor under [`packaging/harness-adapters`](../../packaging/harness-adapters/README.md). Run `cargo test -p emo-harness --test install_contract`. A connector-style adapter instead gets an entry in `crates/emo-harness/src/registry_connector.rs`, fixtures under `crates/emo-harness/tests/fixtures/connectors/`, and is checked with `cargo test -p emo-harness --test connector_contract`. The fixtures check actual paths, merge semantics, exact entry keys, preservation of unrelated settings, and byte-idempotence. They do not certify a live Harness version. Packaging descriptors are planning artifacts until a plugin host and executable entrypoint exist; the default profile enables none.

See the [install guide](../install.md) for usage, and the [support matrix](../harness-matrix.md) for what remains unsupported.
