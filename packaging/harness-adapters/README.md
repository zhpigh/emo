# Harness adapter artifacts

This directory contains packaging planning metadata for the official user-scope
stdio contracts implemented by `emo-harness`, plus the connector-style Orca
entry. The Orca descriptor is connector-style: its future artifact would register
the local `emo-mcp` executable through Orca's own official CLI instead of editing
a configuration file. It is not a second registry and it does not contain
executable plugins. The Rust registry remains authoritative for `emo setup`; the
current CLI writes plans through its host-owned transactional setup path.

Each descriptor follows the item-88 plugin-v1 manifest shape, including its
exact field allowlist. Every descriptor uses only `harness.plan`, has an empty
closed configuration schema, and remains disabled/not installed until a plugin
host and executable entrypoint exist. The `entrypoint` value is a package-relative
path to an artifact that must be built and integrity-checked before any future
installation; a missing artifact is not silently treated as runnable.
No default profile is created or modified; these adapters remain disabled and
outside the current runtime. Verification labels live in the registry, this
README and the matrix rather than unknown manifest fields.

The descriptors intentionally grant no host-mediated filesystem or network
capability. A future host must still validate authorized paths, modes and
symlinks, then perform transactional writes. This is not an OS sandbox claim:
a native plugin child would inherit its OS user's permissions. Current
project-config inspection rejects workspace file/parent symlinks before reading,
and apply revalidates exact planned project bytes before
any write. Current adapters never run a discovered client, bypass approval
settings, intercept prompts, execute hooks, or persist credentials or message
content.

## Email is not a plugin-v1 descriptor

The item-88 plugin-v1 manifest cannot faithfully represent email. Its closed
empty configuration schema, static empty credential/environment lists,
`harness.plan`-only capability, and disabled attachments cannot express dynamic
`EMO_EMAIL_ACCOUNT_<PREFIX>_*` credential names selected by the daemon, two-step
pending drafts, attachment bytes, or daemon-owned single-use owner approval.
Email remains on the native channel, MCP/CLI, and local IPC approval path in
[ADR 0004](../../docs/adr/0004-unified-email-channel.md). A future plugin host
must extend the contract before integrating email and must not remove attachment
sends, weaken dynamic account credentials, or make Harness confirmation a
substitute for daemon approval. ADR 0004 is reserved for email (performance
ADRs start at 0005); plugin-v1 work must link to it and take the next free ADR
number rather than reuse or renumber it.

## Descriptors

| id | official config | limitation |
| --- | --- | --- |
| `cursor` | `~/.cursor/mcp.json` | strict JSON; no live session |
| `junie-cli` | `~/.junie/mcp/mcp.json` | strict JSON; no live session |
| `factory-droid` | `~/.factory/mcp.json` | strict JSON; no live session |
| `amp` | `~/.config/amp/settings.json` | existing strict JSON only; JSONC and live session excluded |
| `opencode` | `~/.config/opencode/opencode.json` | default detection requires existing strict JSON; `EMO_OPENCODE_CONFIG_DIR` may create `opencode.json` in an empty override directory, but an existing `opencode.jsonc` fails closed before any write; JSONC and live session excluded |
| `continue` | `~/.continue/config.yaml` | existing `name`/`version`/`schema: v1` YAML required; comments preserved; duplicate keys and live session excluded |
| `zed` | `~/.config/zed/settings.json` (macOS and normal Linux) | nonstandard Linux `XDG_CONFIG_HOME` requires `EMO_ZED_SETTINGS_PATH`; strict JSON only; JSONC and live session excluded |
| `devin-local` | `~/.config/devin/mcp_config.json` | current Local 3.6 / v3000.3 path; strict JSON and no live Devin or legacy Windsurf session |
| `roo-code` | VS Code globalStorage `settings/mcp_settings.json` | existing editor-specific file required; custom storage uses `EMO_ROO_MCP_SETTINGS_PATH`; strict JSON and no live session |
| `github-copilot-cli` | `~/.copilot/mcp-config.json` | existing strict JSON by default; `COPILOT_HOME` users set `EMO_COPILOT_MCP_PATH`; project MCP files and live sessions excluded |
| `amazon-q-developer-cli` | `~/.aws/amazonq/mcp.json` | certified only for the built-in default agent's legacy global config; default detection requires an existing file or `EMO_AMAZON_Q_MCP_PATH`; custom/user-default agents need `useLegacyMcpJson: true`; workspace MCP files are not written; strict JSON and no live session |
| `kilocode` | `~/.config/kilo/kilo.json` | CLI docs recommend `kilo.json` while settings docs call `kilo.jsonc` standard, with no same-scope precedence; alternate-only defaults are not detected, coexisting supported global filenames fail closed, and `EMO_KILO_CONFIG_PATH` may create only an isolated exact file; JSONC and live sessions excluded |
| `openclaw` | `~/.openclaw/openclaw.json` | existing strict JSON by default; `OPENCLAW_CONFIG_PATH` users set `EMO_OPENCLAW_CONFIG_PATH`; normal JSON5 and `$include` on the document root, `mcp`, or `mcp.servers` fail closed because included files are not read; no telemetry setting is changed |
| `hermes-agent` | `~/.hermes/config.yaml` | existing YAML by default; `EMO_HERMES_CONFIG_PATH` may create an exact file; comments preserved; duplicate keys use the complete consumer-equivalent YAML 1.1 boolean identities `y`/`Y`/`yes`/`true`/`on` and `n`/`N`/`no`/`false`/`off` (including all documented case variants), and unsupported mapping keys fail closed; aliases or merge keys affecting `mcp_servers` and document-root anchors fail closed because outbound aliases could observe setup mutations; `lazy` omitted without a prior live schema cache |
| `codebuddy-cli` | `~/.codebuddy/.mcp.json` or `$CODEBUDDY_CONFIG_DIR/.mcp.json` | existing `.mcp.json` required; JSONC comments/trailing commas accepted inside it with unrelated bytes preserved; `.mcp.jsonc` and deprecated fallbacks ignored; exact `EMO_CODEBUDDY_MCP_PATH` wins; no live session |
| `qoder` | `~/.qoder/settings.json` or `$QODER_CONFIG_DIR/settings.json` | user scope only; strict JSON; exact `EMO_QODER_SETTINGS_PATH` wins; no live session |
| `warp-cli` | `~/.warp_cli/.mcp.json` (macOS) | existing global config required; strict JSON; `EMO_WARP_CLI_MCP_PATH` is an exact file override; no live session |
| `open-interpreter` | explicitly selected `EMO_OPEN_INTERPRETER_CONFIG_PATH` | current-mainline TOML only; released pip YAML profiles and default binary/directory/stale-TOML evidence fail closed; comments preserved and conflicts rejected; no live or released TOML-package verification |
| `pi` | `~/.pi/agent/mcp.json` | exact `EMO_PI_MCP_PATH` override wins; absolute `PI_CODING_AGENT_DIR` selects `<dir>/mcp.json`; checks only workspace-root `.pi/mcp.json`; any same-name project entry, including `enabled: false`, requires acknowledgment because it may override or disable the user-scope server; project config is never written; workspace symlinks and changed project bytes fail closed; strict JSON and no live session |
| `t3-code` | `~/.t3/userdata/settings.json` | exact `EMO_T3_CODE_SETTINGS_PATH` override wins; absolute `T3CODE_HOME` selects `<home>/userdata/settings.json`; flattened stdio schema; any opaque `projectSettingsOverrides[*].mcpServers.emo` entry requires acknowledgment; changed effective-settings bytes and a final-file symlink fail closed before writes; strict JSON and no live session |
| `gptme` | `$XDG_CONFIG_HOME/gptme/config.toml` or `~/.config/gptme/config.toml` | exact `EMO_GPTME_CONFIG_PATH` override; XDG redirect requires installation evidence; comment-preserving TOML; explicit `enabled = false` or `auto_start = false` and sibling runtime/local overlays abort; workspace `gptme.toml`/`gptme.local.toml` and `.github/gptme.toml`/`.github/gptme.local.toml` are checked read-only for project override/disablement; absent optional `auto_start` is not classified as an explicit project override; workspace symlinks and changed project bytes fail closed; no live session |
| `goose` | `$XDG_CONFIG_HOME/goose/config.yaml`, `~/.config/goose/config.yaml`, or `$GOOSE_PATH_ROOT/config/config.yaml` | etcetera 0.11 XDG default on macOS and Linux; exact `EMO_GOOSE_CONFIG_PATH` override; aliases, tags and merge keys rejected; provider/model/permission policy preserved; no live session |
| `orca` | none: a connector-style registration with `orca bot tools add` | registers the local `emo-mcp` executable as the Orca bot tool `emo`; a same-name tool is never overwritten and never removed first, and an inherited name counts as taken too; `orca bot tools connect` stays a human step; the `orca agent-context` schema snapshot and the official `orca bot tools --json` listing envelope are the contract evidence, and no live `orca bot tools add`/`rm` was executed; the adapter is library-level only and is not wired into `emo setup` or `emo harness show` |

Official sources and verification labels are recorded in the Rust registry and
[the Harness matrix](../../docs/harness-matrix.md). Descriptor values are mirrored
by the offline fixture contract in `emo-harness`; updating one requires updating
the other and its offline tests.
