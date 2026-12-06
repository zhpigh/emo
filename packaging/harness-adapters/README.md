# Harness adapter artifacts

This directory contains packaging planning metadata for the official user-scope
stdio contracts implemented by `emo-harness`. It is not a second registry and it
does not contain executable plugins. The Rust registry remains authoritative for
`emo setup`; the current CLI writes plans through its host-owned transactional
setup path.

Each descriptor follows the item-88 plugin-v1 manifest shape, including its
exact field allowlist. Every descriptor uses only `harness.plan`, has an empty
closed configuration schema, and remains disabled/not installed until a plugin
host and executable entrypoint exist. The `entrypoint` value is a package-relative
path to an artifact that must be built and integrity-checked before any future
installation; a missing artifact is not silently treated as runnable.
No default profile is created or modified; these adapters remain disabled and
outside the current runtime. Verification labels live in the registry, this
README and the matrix rather than unknown manifest fields.

The descriptors do not grant filesystem or network authority. A future host must
still validate authorized paths, modes and symlinks, then perform transactional
writes. Current project-config inspection rejects workspace file/parent
symlinks before reading, and apply revalidates exact planned project bytes before
any write. Current adapters never run a discovered client, bypass approval
settings, intercept prompts, execute hooks, or persist credentials or message
content.

## Descriptors

| id | official config | limitation |
| --- | --- | --- |
| `cursor` | `~/.cursor/mcp.json` | strict JSON; no live session |
| `junie-cli` | `~/.junie/mcp/mcp.json` | strict JSON; no live session |
| `factory-droid` | `~/.factory/mcp.json` | strict JSON; no live session |
| `amp` | `~/.config/amp/settings.json` | existing strict JSON only; JSONC and live session excluded |
| `opencode` | `~/.config/opencode/opencode.json` | default detection requires existing strict JSON; `EMO_OPENCODE_CONFIG_DIR` may create `opencode.json` in an empty override directory; JSONC and live session excluded |
| `continue` | `~/.continue/config.yaml` | existing `name`/`version`/`schema: v1` YAML required; comments preserved; duplicate keys and live session excluded |
| `zed` | `~/.config/zed/settings.json` (macOS and normal Linux) | nonstandard Linux `XDG_CONFIG_HOME` requires `EMO_ZED_SETTINGS_PATH`; strict JSON only; JSONC and live session excluded |
| `devin-local` | `~/.config/devin/mcp_config.json` | current Local 3.6 / v3000.3 path; strict JSON and no live Devin or legacy Windsurf session |
| `roo-code` | VS Code globalStorage `settings/mcp_settings.json` | existing editor-specific file required; custom storage uses `EMO_ROO_MCP_SETTINGS_PATH`; strict JSON and no live session |
| `pi` | `~/.pi/agent/mcp.json` | exact `EMO_PI_MCP_PATH` override wins; absolute `PI_CODING_AGENT_DIR` selects `<dir>/mcp.json` only with independent Pi evidence, and the shared variable alone is ambiguous; checks only workspace-root `.pi/mcp.json`; any same-name project entry, including `enabled: false`, requires acknowledgment because it may override or disable the user-scope server; project config is never written; workspace symlinks and changed project bytes fail closed; strict JSON and no live session |
| `t3-code` | `~/.t3/userdata/settings.json` | exact `EMO_T3_CODE_SETTINGS_PATH` override wins; absolute `T3CODE_HOME` selects `<home>/userdata/settings.json`; flattened stdio schema; any opaque `projectSettingsOverrides[*].mcpServers.emo` entry requires acknowledgment; changed effective-settings bytes and a final-file symlink fail closed before writes; strict JSON and no live session |
| `gptme` | `$XDG_CONFIG_HOME/gptme/config.toml` or `~/.config/gptme/config.toml` | exact `EMO_GPTME_CONFIG_PATH` override; XDG redirect requires installation evidence; comment-preserving TOML; explicit `enabled = false` or `auto_start = false` and sibling runtime/local overlays abort; workspace `gptme.toml`/`gptme.local.toml` and `.github/gptme.toml`/`.github/gptme.local.toml` are checked read-only for project override/disablement; absent optional `auto_start` is not classified as an explicit project override; workspace symlinks and changed project bytes fail closed; no live session |
| `goose` | `$XDG_CONFIG_HOME/goose/config.yaml`, `~/.config/goose/config.yaml`, or `$GOOSE_PATH_ROOT/config/config.yaml` | etcetera 0.11 XDG default on macOS and Linux; exact `EMO_GOOSE_CONFIG_PATH` override; aliases, tags and merge keys rejected; provider/model/permission policy preserved; no live session |
| `codewhale` | `~/.codewhale/mcp.json` | canonical `servers` strict JSON; `CODEWHALE_MCP_CONFIG` exact-file override; compatibility `mcpServers`, project trust/digest approval and live session excluded |
| `jcode` | `~/.jcode/mcp.json` or `$JCODE_HOME/mcp.json` | strict JSON canonical `servers`; sole compatibility `mcpServers` preserved, duplicate containers rejected; project `.jcode/mcp.json` and live session excluded |
| `deepcode` | `~/.deepcode/deepcode_config.json` | strict JSON; `DEEPCODE_HOME` directory override; project config and live session excluded |
| `oh-my-pi` | `~/.omp/agent/mcp.json` | strict JSON; home-joined `PI_CONFIG_DIR`, default-agent and named-profile selectors; shared `PI_CODING_AGENT_DIR` without independent ownership evidence is ambiguous; `disabledServers` naming `emo`, invalid selectors, project config and live session excluded |
| `grok-build` | `~/.grok/config.toml` | comment-preserving TOML; `GROK_HOME` directory override; valid enabled/unsigned-timeout policy including `tool_timeouts`, official stdio options, and additional string environment entries preserved; malformed policy, conflicting entries, project config and live session excluded |

Official sources and verification labels are recorded in the Rust registry and
[the Harness matrix](../../docs/harness-matrix.md). Descriptor values are mirrored
by the offline fixture contract in `emo-harness`; updating one requires updating
the other and its offline tests.
