# emo-harness

`emo-harness` describes the user-scope local stdio install contracts that `emo setup` can write. `emo harness list` lists their IDs; `emo harness show <id>` prints the official source, default location, adapter version, API/protocol compatibility, declared capabilities and verification label, or exits `unsupported`. Neither command inspects credentials, runs a Harness, or starts the daemon.

An adapter defines its identity, config path and override, detection evidence, server-entry format and item-88-aligned capability metadata. Adapter/plugin version `0.1.0`, API/protocol version `1`, inclusive core compatibility `0.1.0`, and the sole `harness.plan` capability are explicit registry fields. The renderer takes only the existing config, the absolute `emo-mcp` command and `EMO_HOME`. It does not write files, enumerate the environment, or enable remote transport. Setup owns the transaction.

JSON contracts support strict JSON, except CodeBuddy CLI, which accepts documented JSONC comments and trailing commas inside `.mcp.json` while preserving comments and unrelated bytes. Other malformed/JSONC files fail closed rather than stripping comments. A conflicting existing `emo` entry on a newly supported client must be reviewed manually, not overwritten. The pre-existing Claude/Codex entry replacement behavior is unchanged. Cursor, Junie CLI, Factory Droid, Devin Local, Roo Code, CodeBuddy CLI, Qoder, Warp Agent CLI, Pi and T3 Code use root `mcpServers`; Amp uses root `amp.mcpServers`; OpenCode uses `mcp.servers` with a command array and `environment` map; Zed uses root `context_servers`. Codex and Open Interpreter use root `[mcp_servers.emo]` TOML tables with `command`, `args` and `env`. Open Interpreter preserves comments and rejects a differing pre-existing `emo` table, including partial entries or extra approval fields. Continue uses a root `mcpServers` YAML sequence and requires an existing `name`, `version` and `schema: v1`; its renderer preserves comments and rejects duplicate mapping keys before mutation. gptme uses comment-preserving `[[mcp.servers]]` TOML, adds missing MCP enablement, aborts on explicit disablement, and rejects sibling runtime/local overlays that could shadow the entry; setup rechecks those overlays under the lock before writes. Goose edits an existing shared YAML `extensions` mapping, preserves unrelated provider/model/permission settings, and rejects aliases, tags and merge keys before mutation. Its current etcetera 0.11 default is XDG on macOS and Linux, with an absolute `GOOSE_PATH_ROOT` selecting `<root>/config/config.yaml` instead. TOML parse errors are content-free.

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

Detection uses local metadata only. Amp and OpenCode default detection require an
existing strict-JSON config, but an explicit `EMO_OPENCODE_CONFIG_DIR` is
sufficient detection evidence and may create `opencode.json` in an empty override
directory. Setup rejects an ambiguous sibling `.jsonc` file for those clients;
directory or binary presence alone is not sufficient for default detection.
CodeBuddy requires an existing `.mcp.json`, accepts JSONC inside it, and ignores
`.mcp.jsonc` and deprecated fallback files. Warp Agent CLI documents only a macOS
global path, so default detection requires an existing file and does not infer
support from a directory or binary. Continue, Roo Code, CodeBuddy and Goose
require an existing file even with an override: Continue needs user-owned
metadata, Roo Code storage can be redirected by the editor, CodeBuddy's
current/deprecated-file precedence is unsafe to guess, and Goose shares
provider/model/permission policy in one YAML file. Goose binary presence alone is
also insufficient. Zed, Qoder, Warp Agent CLI, Pi and T3 Code use strict JSON; Open
Interpreter uses TOML. The released Open Interpreter pip package uses legacy YAML
profiles, while the official TOML/MCP contract is current-mainline, so only an
exact `EMO_OPEN_INTERPRETER_CONFIG_PATH` override opts in and default binary,
directory or stale-TOML evidence fails closed. Detection never executes a
discovered client. The batch-51/52/54/55/56 adapters receive no skill files and are
not live-account verified.

`EMO_CURSOR_MCP_PATH`, `EMO_CONTINUE_CONFIG_PATH`, `EMO_ZED_SETTINGS_PATH`,
`EMO_DEVIN_MCP_PATH`, `EMO_ROO_MCP_SETTINGS_PATH`, `EMO_CODEBUDDY_MCP_PATH`,
`EMO_QODER_SETTINGS_PATH`, `EMO_WARP_CLI_MCP_PATH`,
`EMO_OPEN_INTERPRETER_CONFIG_PATH`, `EMO_PI_MCP_PATH`,
`EMO_T3_CODE_SETTINGS_PATH`, `EMO_GPTME_CONFIG_PATH` and `EMO_GOOSE_CONFIG_PATH`
are exact config-file overrides; `EMO_OPENCODE_CONFIG_DIR` is a config-directory
override. An absolute `CODEBUDDY_CONFIG_DIR` selects `<dir>/.mcp.json`, an
absolute `QODER_CONFIG_DIR` selects `<dir>/settings.json`, an absolute
`PI_CODING_AGENT_DIR` selects `<dir>/mcp.json`, and an absolute `T3CODE_HOME`
selects `<home>/userdata/settings.json`; each corresponding exact `EMO_*`
override takes precedence. An absolute `XDG_CONFIG_HOME` is honored
for gptme with installation evidence and for Goose through etcetera 0.11 on macOS
and Linux; an absolute `GOOSE_PATH_ROOT` selects `<root>/config/config.yaml`.
gptme requires installation evidence at the redirected location or a `gptme`
executable on `PATH`. These `EMO_*` names are emo-specific, not client settings.

To add an adapter, verify the official location, stdio schema and approval settings; add the registry row, a fixture to `crates/emo-harness/tests/fixtures/install.json`, and a matching packaging descriptor under [`packaging/harness-adapters`](../../packaging/harness-adapters/README.md). Run `cargo test -p emo-harness --test install_contract`. The fixtures check actual paths, merge semantics, exact entry keys, preservation of unrelated settings, and byte-idempotence. They do not certify a live Harness version. Packaging descriptors are planning artifacts until a plugin host and executable entrypoint exist; the default profile enables none.

See the [install guide](../install.md) for usage, and the [support matrix](../harness-matrix.md) for what remains unsupported.
