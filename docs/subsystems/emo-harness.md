# emo-harness

`emo-harness` describes the user-scope local stdio install contracts that `emo setup` can write. `emo harness list` lists their IDs; `emo harness show <id>` prints the official source, default location, adapter version, API/protocol compatibility, declared capabilities and verification label, or exits `unsupported`. Neither command inspects credentials, runs a Harness, or starts the daemon.

An adapter defines its identity, config path and override, detection evidence, server-entry format and item-88-aligned capability metadata. Adapter/plugin version `0.2.0`, API/protocol version `1`, inclusive core compatibility `0.1.0`–`0.2.0`, and the sole `harness.plan` capability are explicit registry fields. The renderer takes only the existing config, the absolute `emo-mcp` command and `EMO_HOME`. It does not write files, enumerate the environment, or enable remote transport. Setup owns the transaction.

JSON contracts support strict JSON only, except CodeBuddy CLI, which accepts
documented JSONC comments and trailing commas inside `.mcp.json` while
preserving comments and unrelated bytes. Other malformed, JSONC and JSON5 files
fail closed rather than stripping comments or trailing commas. A conflicting
existing `emo` entry must be reviewed manually, not overwritten. Other clients
fail the run on a conflict; Google Antigravity is skipped by default and fails
the run under `--strict` for a confirmed difference. A dry run without a known
absolute command validates the official file but cannot classify its entry. Claude Code and Codex return the original config
bytes for an identical entry; other renderers may still normalize formatting.
Antigravity edits only existing, valid, nonempty user configs; it never creates
one in place of the official UI. Its project `.agents/mcp_config.json` is
inspected for an `emo` entry but not written; project precedence is unverified.
Cursor, Junie CLI, Factory Droid, Devin Local, Roo Code, GitHub Copilot CLI,
Amazon Q Developer CLI, CodeBuddy CLI, Qoder, Warp Agent CLI, Pi and T3 Code use
root `mcpServers`; Amp uses root `amp.mcpServers`; OpenCode and OpenClaw use
`mcp.servers`; Kilo uses root `mcp`; Zed uses root `context_servers`. OpenCode
uses a command array and `environment` map. Kilo uses the local
command-array/`environment` shape, Copilot uses `type: local` with a command
string and a four-tool allowlist, and OpenClaw also fails closed when
`$include` appears on the document root, `mcp`, or `mcp.servers`: emo does not
read included files, so it cannot prove effective absence or equality of `emo`
without risking an inherited opt-out.

Codex and Open Interpreter use root `[mcp_servers.emo]` TOML tables with
`command`, `args` and `env`. Open Interpreter preserves comments and rejects a
differing pre-existing `emo` table, including partial entries or extra approval
fields. Codex preserves comments and applies the same rule: a differing
pre-existing `emo` table, including a partial entry, an extra approval field or
a non-empty `args` list, fails closed rather than being replaced, and an
equivalent table is left untouched.

Continue uses a root `mcpServers` YAML sequence and requires an existing `name`,
`version` and `schema: v1`; Hermes uses root `mcp_servers` YAML. Both preserve
comments and reject duplicate mapping keys before mutation. Hermes validates
mapping keys throughout the document with consumer-equivalent YAML 1.1
identities, so the complete boolean sets `y`/`Y`/`yes`/`Yes`/`YES`/`true`/
`True`/`TRUE`/`on`/`On`/`ON` and `n`/`N`/`no`/`No`/`NO`/`false`/`False`/
`FALSE`/`off`/`Off`/`OFF` collide; alias, tagged, complex, numeric, timestamp and
otherwise unsupported keys fail closed. Hermes preserves root merges whose
mapping or sequence-of-mappings sources, including nested merges, cannot
contribute `mcp_servers`, then updates the direct server mapping without changing
effective merged settings. It fails closed when a merge source can directly or
transitively introduce or shadow `mcp_servers`, when merge-source keys use
aliases or merge operands are invalid, and on aliases or merge keys in the direct
`mcp_servers` subtree or anchors on the document root or `mcp_servers` that
outbound aliases or merges could observe, so setup cannot drop an effective
server/conflict or propagate the insertion elsewhere. A document-root anchor is
rejected because setup inserts `mcp_servers`/`emo` into that mapping and an
outbound alias would otherwise observe the mutation. Hermes never sets
`lazy: true` without a prior live schema cache.

gptme uses comment-preserving `[[mcp.servers]]` TOML, adds missing MCP
enablement, aborts on explicit disablement, and rejects sibling runtime/local
overlays that could shadow the entry; setup rechecks those overlays under the
lock before writes. Goose edits an existing shared YAML `extensions` mapping,
preserves unrelated provider/model/permission settings, and rejects aliases, tags
and merge keys before mutation. Its current etcetera 0.11 default is XDG on macOS
and Linux, with an absolute `GOOSE_PATH_ROOT` selecting
`<root>/config/config.yaml` instead. TOML parse errors are content-free.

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

Detection uses local metadata only. Amp, OpenCode, Copilot, Amazon Q, Kilo,
OpenClaw, Hermes, CodeBuddy and Warp require an existing config for default
detection. Amazon Q
is certified only for the built-in default agent's legacy global MCP file;
custom/user-default agents must opt in with `useLegacyMcpJson: true`, and
workspace `.amazonq/mcp.json` is not written. OpenCode's explicit
`EMO_OPENCODE_CONFIG_DIR` is sufficient detection evidence and may create
`opencode.json` in an empty override directory, but an existing `opencode.jsonc`
makes the override ambiguous and aborts before any write; the batch-53
exact-file overrides may likewise create a missing file, subject to ambiguity
checks. Setup rejects an ambiguous Amp/OpenCode sibling `.jsonc` when the
strict-JSON target is active, an OpenCode directory override containing
`opencode.jsonc`, and every coexisting supported Kilo global filename
(`kilo.jsonc`, `config.json`, `opencode.json`, `opencode.jsonc`). Kilo's docs
conflict on `kilo.json` versus standard `kilo.jsonc` and document no same-scope
precedence; alternate-only defaults are not detected. Directory or binary
presence alone is not sufficient for these default detections because an
official environment variable, alternate filename, JSONC, JSON5, agent policy or
broader config format can redirect the active file. Continue, Roo Code, CodeBuddy
and Goose
require an existing file even with an override: Continue needs user-owned
metadata, Roo Code storage can be redirected by the editor, CodeBuddy's
current/deprecated-file precedence is unsafe to guess, and Goose shares
provider/model/permission policy in one YAML file. Goose binary presence alone is
also insufficient. CodeBuddy requires an existing `.mcp.json`, accepts JSONC
inside it, and ignores `.mcp.jsonc` and deprecated fallback files. Warp Agent
CLI documents only a macOS
global path, so default detection requires an existing file and does not infer
support from a directory or binary. Zed, Qoder, Warp Agent CLI, Pi and T3 Code use
strict JSON; Open
Interpreter uses TOML. The released Open Interpreter pip package uses legacy YAML
profiles, while the official TOML/MCP contract is current-mainline, so only an
exact `EMO_OPEN_INTERPRETER_CONFIG_PATH` override opts in and default binary,
directory or stale-TOML evidence fails closed. Detection never executes a
discovered client. The batch-51/52/53/54/55/56 adapters receive no skill files and
are not live-account verified.

`EMO_CURSOR_MCP_PATH`, `EMO_CONTINUE_CONFIG_PATH`, `EMO_ZED_SETTINGS_PATH`,
`EMO_DEVIN_MCP_PATH`, `EMO_ROO_MCP_SETTINGS_PATH`, `EMO_COPILOT_MCP_PATH`,
`EMO_AMAZON_Q_MCP_PATH`, `EMO_KILO_CONFIG_PATH`, `EMO_OPENCLAW_CONFIG_PATH`,
`EMO_HERMES_CONFIG_PATH`, `EMO_CODEBUDDY_MCP_PATH`, `EMO_QODER_SETTINGS_PATH`,
`EMO_WARP_CLI_MCP_PATH`, `EMO_OPEN_INTERPRETER_CONFIG_PATH`, `EMO_PI_MCP_PATH`,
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
executable on `PATH`. These `EMO_*` names are emo-specific, not client
settings.

Connector-style adapters are kept apart from the file-writing registry. `CONNECTOR_ADAPTERS` holds harnesses whose official installation surface is their own CLI instead of a user configuration file. The Orca entry registers the local `emo-mcp` executable with `orca bot tools add`, builds argument vectors without a shell, refuses a same-name tool instead of overwriting or removing it — an inherited name counts as taken too — keeps the browser sign-in `orca bot tools connect` a human step, and never reads or writes a Harness's internal state files. It is checked offline against the official `orca agent-context` schema snapshot and the official `orca bot tools --json` listing envelope; no live Orca installation was performed. The entry is library-level only: `emo setup` and `emo harness show` are not wired to the connector registry, so no command in the product can execute it yet. See [the Orca integration document](../orca-integration.md).

To add an adapter, verify the official location, stdio schema and approval settings; add the registry row, a fixture to `crates/emo-harness/tests/fixtures/install.json`, and a matching packaging descriptor under [`packaging/harness-adapters`](../../packaging/harness-adapters/README.md). Run `cargo test -p emo-harness --test install_contract`. A connector-style adapter instead gets an entry in `crates/emo-harness/src/registry_connector.rs`, fixtures under `crates/emo-harness/tests/fixtures/connectors/`, and is checked with `cargo test -p emo-harness --test connector_contract`. The fixtures check actual paths, merge semantics, exact entry keys, preservation of unrelated settings, and byte-idempotence. They do not certify a live Harness version. Packaging descriptors are planning artifacts until a plugin host and executable entrypoint exist; the default profile enables none.

See the [install guide](../install.md) for usage, and the [support matrix](../harness-matrix.md) for what remains unsupported.
