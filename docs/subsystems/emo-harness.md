# emo-harness

`emo-harness` describes the user-scope local stdio install contracts that `emo setup` can write. `emo harness list` lists their IDs; `emo harness show <id>` prints the official source, default location, adapter version, API/protocol compatibility, declared capabilities and verification label, or exits `unsupported`. Neither command inspects credentials, runs a Harness, or starts the daemon.

An adapter defines its identity, config path and override, detection evidence, server-entry format and item-88-aligned capability metadata. Adapter/plugin version `0.1.0`, API/protocol version `1`, inclusive core compatibility `0.1.0`, and the sole `harness.plan` capability are explicit registry fields. The renderer takes only the existing config, the absolute `emo-mcp` command and `EMO_HOME`. It does not write files, enumerate the environment, or enable remote transport. Setup owns the transaction.

JSON contracts support strict JSON only: malformed/JSONC files fail closed rather than stripping comments. A conflicting existing `emo` entry on a newly supported client must be reviewed manually, not overwritten. The pre-existing Claude/Codex entry replacement behavior is unchanged. Cursor, Junie CLI, Factory Droid, Devin Local, Roo Code, Pi and T3 Code use root `mcpServers`; Amp uses root `amp.mcpServers`; OpenCode uses `mcp.servers` with a command array and `environment` map; Zed uses root `context_servers`. Continue uses a root `mcpServers` YAML sequence and requires an existing `name`, `version` and `schema: v1`; its renderer preserves comments and rejects duplicate mapping keys before mutation. gptme uses comment-preserving `[[mcp.servers]]` TOML, adds missing MCP enablement, aborts on explicit disablement, and rejects sibling runtime/local overlays that could shadow the entry. Goose edits an existing shared YAML `extensions` mapping, preserves unrelated provider/model/permission settings, and rejects aliases, tags and merge keys before mutation.

For detected Pi, T3 Code and gptme installations, setup also performs a
read-only project-layer check during planning and repeats it under the setup
lock before writes. A known `emo` override that may disable or shadow the
user-scope server fails closed unless `--acknowledge-project-overrides` is
specified. Acknowledgment preserves project configuration and emits a warning;
it does not guarantee that the project will use the user-scope entry. The
bounded scope is `<cwd>/.pi/mcp.json`, all `projectSettingsOverrides[*]` entries
in effective T3 settings (project IDs are opaque), and `<cwd>/gptme.toml` for an
`emo` server or `[mcp] enabled = false`, including equivalent inline TOML.
Pi/gptme ancestors and gptme's
`.github/gptme.toml` / `gptme.local.toml` layers are not inspected; this is not
a comprehensive effective-configuration resolver.

Detection uses local metadata only. Amp requires an existing strict-JSON config. OpenCode default detection also requires an existing strict-JSON config, but an explicit `EMO_OPENCODE_CONFIG_DIR` is sufficient detection evidence and may create `opencode.json` in an empty override directory. Setup rejects an ambiguous sibling `.jsonc` file; directory or binary presence alone is not sufficient for default detection because both clients accept JSONC. Continue, Roo Code and Goose require an existing file even with an override: Continue needs user-owned metadata, Roo Code storage can be redirected by the editor, and Goose shares provider/model/permission policy in one YAML file. Goose binary presence alone is also insufficient. Zed, Pi and T3 Code use strict JSON, never JSONC. Detection never executes a discovered client. The batch-51/52/55 adapters receive no skill files and are not live-account verified. `EMO_CURSOR_MCP_PATH`, `EMO_CONTINUE_CONFIG_PATH`, `EMO_ZED_SETTINGS_PATH`, `EMO_DEVIN_MCP_PATH`, `EMO_ROO_MCP_SETTINGS_PATH`, `EMO_PI_MCP_PATH`, `EMO_T3_CODE_SETTINGS_PATH`, `EMO_GPTME_CONFIG_PATH` and `EMO_GOOSE_CONFIG_PATH` are exact config-file overrides; `EMO_OPENCODE_CONFIG_DIR` is a config-directory override. Absolute native `XDG_CONFIG_HOME` and `GOOSE_PATH_ROOT` redirects are honored for gptme and Goose unless the corresponding emo override is set; gptme requires installation evidence at the redirected location or a `gptme` executable on `PATH`. These `EMO_*` names are emo-specific, not client settings.

To add an adapter, verify the official location, stdio schema and approval settings; add the registry row, a fixture to `crates/emo-harness/tests/fixtures/install.json`, and a matching packaging descriptor under [`packaging/harness-adapters`](../../packaging/harness-adapters/README.md). Run `cargo test -p emo-harness --test install_contract`. The fixtures check actual paths, merge semantics, exact entry keys, preservation of unrelated settings, and byte-idempotence. They do not certify a live Harness version. Packaging descriptors are planning artifacts until a plugin host and executable entrypoint exist; the default profile enables none.

See the [install guide](../install.md) for usage, and the [support matrix](../harness-matrix.md) for what remains unsupported.
