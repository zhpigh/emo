# Harness installation matrix — local stdio contracts

Research snapshot: 2026-12-06. The original 2026-12-05 survey recorded 66 **candidate rows** (including duplicates across categories), 42 GitHub candidates, and 37 qualifying open-source projects above its star threshold. Those are discovery counts, **not supported-adapter counts**. `emo harness list` is the authoritative installable set. No unknown tool is probed with a hook, injected plugin, screen automation, scraper, private protocol or public relay.

| Installer status | Harness / official surface | What was verified |
|---|---|---|
| Existing | [Claude Code](https://code.claude.com/docs/en/mcp), [Codex](https://developers.openai.com/codex/mcp/) | User JSON / TOML and existing guide layout. The plugin tree contains review copies, not a second runtime. |
| Existing batch | [Gemini CLI](https://geminicli.com/docs/tools/mcp-server/), [Qwen Code](https://qwenlm.github.io/qwen-code-docs/en/users/features/mcp/) | User `settings.json`, `command`/`args`/`env`, `includeTools` and `trust: false`. Gemini CLI 0.46.0 `mcp add --scope user --transport stdio` confirmed the config path and schema in an isolated home. All new install contracts are also tested offline; no live account sessions were used. |
| Existing batch | [Kimi Code CLI](https://www.kimi.com/code/docs/en/kimi-code-cli/customization/mcp.html) | Current CLI JSON home and override, `enabledTools`. Archived Python Kimi CLI is **not** this contract. |
| Existing batch | [Cline CLI](https://github.com/cline/cline/blob/main/docs/mcp/mcp-overview.mdx) | CLI-specific settings path and override; `autoApprove: []`. No IDE profile discovery. |
| Existing batch | [OpenHands CLI](https://github.com/OpenHands/docs/blob/main/openhands/usage/cli/mcp-servers.mdx) | Documented 1.0+ JSON config only, requires an existing user `mcp.json`. Pre-1.0 TOML, SDK, Agent Canvas and cloud settings are separate. |
| New batch 51 | [Cursor](https://cursor.com/guides/coding-agent-mcp) | Official user `~/.cursor/mcp.json`, root `mcpServers`, `command`/`args`/`env`; explicit `EMO_CURSOR_MCP_PATH` file override. Strict-JSON offline fixtures only; no live Cursor session. |
| New batch 51 | [Junie CLI](https://junie.jetbrains.com/docs/junie-cli-mcp-configuration.html) | Official user `~/.junie/mcp/mcp.json`, root `mcpServers`, `command`/`args`/`env`. Strict-JSON offline fixtures only; no live Junie session. |
| New batch 51 | [Factory Droid](https://docs.factory.com/harness/mcp) | Official user `~/.factory/mcp.json`, root `mcpServers`, stdio `type`, `enabledTools`. Strict-JSON offline fixtures only; no live Droid session. |
| New batch 51 | [Amp](https://ampcode.com/docs/customize/mcp) | Official user `~/.config/amp/settings.json`, root `amp.mcpServers`, `command`/`args`/`env`. Only an existing strict-JSON settings file is detected; JSONC and live Amp are excluded. |
| New batch 51 | [OpenCode](https://opencode.ai/docs/mcp-servers/) | Official user `~/.config/opencode/opencode.json`, `mcp.servers`, local `command` array and `environment`. Docs and release v2.4.5 checked. Default detection requires an existing strict-JSON config; explicit `EMO_OPENCODE_CONFIG_DIR` may create `opencode.json` in an empty override directory. JSONC and live OpenCode are excluded. |
| New batch 52 | [Continue](https://docs.continue.dev/customize/deep-dives/configuration) | Official user `~/.continue/config.yaml`, required `name`, `version`, `schema: v1`, and root `mcpServers` sequence with `name`/`command`/optional `args`/`env`. An existing config is required; `EMO_CONTINUE_CONFIG_PATH` is an exact file override. Offline YAML fixtures preserve comments and reject duplicate keys; no live Continue session. |
| New batch 52 | [Zed](https://zed.dev/docs/assistant/model-context-protocol) | Official `context_servers` with `command`/`args`/`env`; macOS and normal Linux default to `~/.config/zed/settings.json`. `EMO_ZED_SETTINGS_PATH` is an exact file override and is required for nonstandard Linux `XDG_CONFIG_HOME` locations. Strict-JSON offline fixtures only; JSONC and live Zed are excluded. |
| New batch 52 | [Devin Local](https://docs.devin.ai/desktop/cascade/mcp) | Official user `~/.config/devin/mcp_config.json`, root `mcpServers`, `command`/`args`/`env`; current path documented for Local 3.6 / v3000.3. `EMO_DEVIN_MCP_PATH` is an exact file override. Strict-JSON offline fixtures only; no live Devin or legacy Windsurf session. |
| New batch 52 | [Roo Code](https://roocodeinc.github.io/Roo-Code/features/mcp/using-mcp-in-roo) | Official extension 3.53.0 global `mcp_settings.json`, root `mcpServers`. Default path follows VS Code globalStorage on macOS/Linux and can be redirected by the editor; an existing file is required and `EMO_ROO_MCP_SETTINGS_PATH` is an exact override. Strict-JSON offline fixtures only; no live Roo Code session. |
| New batch 55 | [Pi](https://docs.pi.dev/latest/mcp) | Official user `~/.pi/agent/mcp.json`, root `mcpServers`, stdio `command`/`args`/`env` and optional `type: stdio`. `EMO_PI_MCP_PATH` is an exact file override and wins; otherwise an absolute `PI_CODING_AGENT_DIR` selects `<dir>/mcp.json`. Invalid or empty native redirects fail closed without echoing their values. Setup checks only workspace-root `.pi/mcp.json` read-only; any same-name `mcpServers.emo` entry is conservatively treated as a possible replacement or disablement, including the official `enabled: false` setting, and fails closed unless explicitly acknowledged. Project config is never written. Workspace file/parent symlinks are rejected before reading. Strict-JSON offline fixtures only; no live Pi session. |
| New batch 55 | [T3 Code](https://t3.codes/docs/tools) | Official user `~/.t3/userdata/settings.json`, root `mcpServers`, flattened stdio `command`/`args`/`env`; current official source converts that snippet to T3's internal transport shape. `EMO_T3_CODE_SETTINGS_PATH` is an exact file override and wins; otherwise an absolute `T3CODE_HOME` selects `<home>/userdata/settings.json`. Invalid or empty native redirects fail closed without echoing their values. Because project IDs are opaque, setup conservatively checks every `projectSettingsOverrides[*].mcpServers.emo` entry in the effective settings file; known shadowing fails closed unless acknowledged and is never modified. Planning snapshots the effective settings bytes and apply aborts if they changed, so an override appearing after an acknowledged plan cannot be deleted by stale bytes. A symlink at that final effective-settings file fails closed. Strict-JSON offline fixtures only; no live T3 Code session. |
| New batch 55 | [gptme](https://gptme.org/docs/mcp.html) | Official user `$XDG_CONFIG_HOME/gptme/config.toml` or `~/.config/gptme/config.toml`, `[[mcp.servers]]` with `name`, `enabled`, `command`, `args` and `env`. Missing MCP enablement is added, explicit disablement aborts, and sibling `config.runtime.toml`/`config.local.toml` overlays abort planning and are rechecked before writes. Setup also checks workspace-root `gptme.toml`, `gptme.local.toml`, `.github/gptme.toml` and `.github/gptme.local.toml` read-only for an `emo` override, `[mcp] enabled = false`, or explicit `[mcp] auto_start = false`, including equivalent inline TOML; any match requires acknowledgment and is never modified. An absent optional `auto_start` is not an explicit project override: gptme's documented constructor default is false, while emo's generated user config sets it to true. Workspace file/parent symlinks are rejected before reading. An absolute `XDG_CONFIG_HOME` is honored only with config-file, parent-directory or `gptme`-on-`PATH` installation evidence. `EMO_GPTME_CONFIG_PATH` is an exact file override. Offline TOML fixtures only; no live gptme session. |
| New batch 55 | [Goose](https://goose-docs.ai/docs/getting-started/using-extensions/) | Official root `extensions` stdio entry with `name`, `type: stdio`, `cmd`, `args`, `envs` and `enabled`. An existing shared YAML file is required; comments and unrelated provider/model/permission settings are preserved, while aliases, tags and merge keys fail closed. Current source uses etcetera 0.11 `choose_app_strategy`, whose default is XDG on macOS and Linux: `$XDG_CONFIG_HOME/goose/config.yaml` or `~/.config/goose/config.yaml`; an absolute `GOOSE_PATH_ROOT` selects `$GOOSE_PATH_ROOT/config/config.yaml`, and `EMO_GOOSE_CONFIG_PATH` is an exact file override. Autonomy and permission policy are not changed. Offline YAML fixtures only; no live Goose session. |
| New connector batch | [Orca](orca-integration.md) | Connector-style adapter: Orca has no user-scope MCP configuration file, so the official surface is its own CLI registration, `orca bot tools add`. The adapter registers the local `emo-mcp` stdio server under the tool name `emo` (MCP protocol `2025-06-18`, server name `emo`). The **acceptance goal** is that an Orca agent can complete the three core operations that correspond to Orca's own Slack connector — list conversations, read messages, send messages; that goal has **not** been verified on a real machine, and Orca's own Slack surface is wider (edit, delete, react, pin, canvas/list, scheduled, search, thread reads and file download are all missing from emo's MCP surface — the per-capability difference table is in [the Orca integration document](orca-integration.md)). Preflight reads the official listing envelope `orca bot tools --bot <handle> --json` (`result.own` and `result.inherited`, shape checked on Orca 1.4.291 on 2026-12-06) and refuses a same-name tool, whether the bot owns it or inherits it, instead of overwriting it; removal is `orca bot tools rm emo --bot <handle>`. The browser sign-in `orca bot tools connect emo` stays a human step and is never planned. Verification = the official Orca CLI surface, the `orca agent-context` `schemaVersion` 1 snapshot (429 commands) and the official listing envelope, all captured 2026-12-06, plus offline fixtures; **a live `orca bot tools add`/`rm` installation was not performed in this batch**, and the adapter is **library-level only — `emo setup` / `emo harness show` are not wired to it, so no command in the product can run it yet**. The full bidirectional contract is in [the Orca integration document](orca-integration.md). |

## Connector-style adapters

Orca is not a configuration-file Harness, so it is not one of the twenty
file-writing registry entries above. It is registered separately, in
`CONNECTOR_ADAPTERS`, and it never edits a user file.

| Field | Orca |
|---|---|
| Adapter id / label | `orca` / Orca |
| Adapter version | `0.1.0` |
| API version / protocol version | `1` / `1` |
| Core compatibility | `0.1.0` inclusive |
| Capabilities | `harness.plan` only |
| Official surface | `orca bot tools add` / `orca bot tools rm` / `orca bot tools` |
| Verification | official Orca CLI surface, the `orca agent-context` `schemaVersion` 1 snapshot and the official `orca bot tools --json` listing envelope, all captured 2026-12-06, plus offline fixtures; a live `orca bot tools add`/`rm` installation was not performed in this batch |
| Notes | No new configuration format and no change to the file-writing adapters. **The adapter is library-level only: `emo setup` and `emo harness show` are not wired to the connector registry, so no command in the product can execute it yet, and the registry entry is inert.** The target is the absolute path of the local `emo-mcp` executable, resolved like the CLI resolves it: `EMO_MCP_BIN`, then a sibling of the running binary, then `PATH`; the adapter is stricter than the CLI, which accepts a relative `EMO_MCP_BIN` value, and only the resolver can build a target. Preflight rejects envelopes without boolean `ok: true`; add/remove templates must put `<NAME>` in the actual Orca name slot. A same-name tool is never overwritten and never removed first, and an inherited name counts as taken too. `orca bot tools connect` stays a human step. The emo-to-Orca direction (`orca bot chats`, `orca orchestration send`) is contract-only and belongs to stage 2/3. |

## Packaging and compatibility

All twenty registry entries declare adapter/plugin version `0.1.0`, API/protocol
version `1`, inclusive core compatibility `0.1.0`, and only the `harness.plan`
capability. The Orca connector entry declares the same versions and the same
single capability. [Independent packaging descriptors](../packaging/harness-adapters/README.md)
mirror the thirteen batch-51/52/55 adapters using the item-88 plugin-v1 manifest shape.
They are planning artifacts, not executable plugins; no default profile is
created or modified and they remain disabled. The current CLI registry remains
the only setup runtime; the host retains path/mode/symlink validation and
transactional writes.

`emo harness show <id>` prints each adapter's version, compatibility,
capabilities, official source and honest verification label. No live account or
client session was used for batch 51, 52 or 55. Amp and OpenCode default detection
deliberately require an existing strict-JSON config file and refuse a sibling
`.jsonc` file: directory/binary presence alone does not prove that a
strict-JSON writer can safely edit a JSONC-capable installation. OpenCode's
explicit `EMO_OPENCODE_CONFIG_DIR` override is sufficient detection evidence and
may create `opencode.json` in an empty override directory. Continue, Roo Code and
Goose require an existing config even when an exact-file override is set, because
Continue needs user-owned metadata, Roo Code storage can be redirected by the
editor, and Goose stores provider/model/permission policy in the same YAML file.
Zed, Pi and T3 Code are strict-JSON only and never edit JSONC. gptme aborts when
sibling runtime/local TOML layers could shadow the planned server, rechecks those
layers under the setup lock, and Goose rejects aliases, tags and merge keys
before mutation. Detected Pi, T3 Code and gptme installs also fail closed on known
project-layer `emo` shadowing unless `--acknowledge-project-overrides` is
supplied; the acknowledged warning states that user-scope installation does not
guarantee effective project behavior. Planning captures exact project-layer
bytes, and apply aborts before writing if any byte changed, even with
acknowledgment. The read-only scope is workspace-root `.pi/mcp.json`, all opaque
T3 `projectSettingsOverrides` IDs in the effective settings file, and gptme's
workspace `gptme.toml`/`gptme.local.toml` plus
`.github/gptme.toml`/`.github/gptme.local.toml`; it does not search ancestors.
Workspace file/parent symlinks are rejected before contents are read; T3's
final effective-settings symlink also fails closed because that file is both
project evidence and a write target. Pi's absolute `PI_CODING_AGENT_DIR` selects
`<dir>/mcp.json`, and T3 Code's absolute `T3CODE_HOME` selects
`<home>/userdata/settings.json`; the corresponding exact `EMO_*` file override
wins. Invalid native redirects produce content-free diagnostics.

## Remaining candidates (unsupported by this installer)

| Group | Candidates | Evidence needed before enabling writes |
|---|---|---|
| Covered by unmerged batches | Copilot CLI, Amazon Q Developer CLI, Kilo Code CLI, OpenClaw and Hermes Agent (PR #35); CodeBuddy CLI, Qoder, Warp Agent CLI and Open Interpreter (PR #36) | These candidates already have implementation branches and were deliberately excluded from batch 55 to avoid duplicate or dependent work. This branch is synchronized with remote master `5c862d0a6600ecccb9706e3cd647dcbc45b6ea04`. |
| IDE, CLI and desktop | JetBrains AI Assistant, CodeArts, Crush | Crush now prefers Bash-based `crushrc`; legacy `crush.json` is deprecated, and emo has no safe executable-Bash renderer. JetBrains AI Assistant and CodeArts still need a verified stable user-scope filesystem contract, release-specific path, permission defaults and fixtures. |
| Unverified, retired, or platform-dependent | Aider, Void, legacy Windsurf, DeepSeek Harness, Herdr, Replit Agent, 通义灵码, Trae, 百度 Comate, CodeGeeX | Aider official docs did not surface MCP support. Void is archived/deprecated, Herdr evidence was community MCP-server material rather than an official Harness-local config contract, and Replit Agent did not expose a verified local user-scope config contract. Current Windsurf MCP documentation redirects to Devin Local, which is supported above. TRAE verifies global/project MCP but OS paths and release pinning remain incomplete. Verify a maintained official entry point; do not substitute extension hooks, terminal steering or private APIs. |
| Runtime / SDK and orchestration | browser-use, Paperclip, AutoGPT, Deer-Flow, OpenAI Agents, Google ADK, smolagents, CLI-Anything, Qwen-Agent, UI-TARS, Trae Agent, ChatDev, AgentScope, MetaGPT, OpenManus, Alibaba Open Code Review, Spring AI Alibaba, AutoGen | SDK/tool integration is a separate contract, not a file to install into a CLI. |

No per-version compatibility promise beyond the named contracts. Setup does not change project-level overrides or enterprise policy. Host/user approval settings still apply: confirm the destination and content before sending; a local stdio configuration alone cannot enforce every client's global policy.
