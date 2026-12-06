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
| New batch 55 | [Pi](https://docs.pi.dev/latest/mcp) | Official user `~/.pi/agent/mcp.json`, root `mcpServers`, stdio `command`/`args`/`env` and optional `type: stdio`. `EMO_PI_MCP_PATH` is an exact file override and wins; otherwise an absolute `PI_CODING_AGENT_DIR` selects `<dir>/mcp.json` when independent Pi evidence establishes ownership. The shared variable alone is ambiguous and fails closed without echoing its value; use `EMO_PI_MCP_PATH` to select Pi explicitly. Invalid or empty native redirects fail closed without echoing their values. Setup checks only workspace-root `.pi/mcp.json` read-only; any same-name `mcpServers.emo` entry is conservatively treated as a possible replacement or disablement, including the official `enabled: false` setting, and fails closed unless explicitly acknowledged. Project config is never written. Workspace file/parent symlinks are rejected before reading. Strict-JSON offline fixtures only; no live Pi session. |
| New batch 55 | [T3 Code](https://t3.codes/docs/tools) | Official user `~/.t3/userdata/settings.json`, root `mcpServers`, flattened stdio `command`/`args`/`env`; current official source converts that snippet to T3's internal transport shape. `EMO_T3_CODE_SETTINGS_PATH` is an exact file override and wins; otherwise an absolute `T3CODE_HOME` selects `<home>/userdata/settings.json`. Invalid or empty native redirects fail closed without echoing their values. Because project IDs are opaque, setup conservatively checks every `projectSettingsOverrides[*].mcpServers.emo` entry in the effective settings file; known shadowing fails closed unless acknowledged and is never modified. Planning snapshots the effective settings bytes and apply aborts if they changed, so an override appearing after an acknowledged plan cannot be deleted by stale bytes. A symlink at that final effective-settings file fails closed. Strict-JSON offline fixtures only; no live T3 Code session. |
| New batch 55 | [gptme](https://gptme.org/docs/mcp.html) | Official user `$XDG_CONFIG_HOME/gptme/config.toml` or `~/.config/gptme/config.toml`, `[[mcp.servers]]` with `name`, `enabled`, `command`, `args` and `env`. Missing MCP enablement is added, explicit disablement aborts, and sibling `config.runtime.toml`/`config.local.toml` overlays abort planning and are rechecked before writes. Setup also checks workspace-root `gptme.toml`, `gptme.local.toml`, `.github/gptme.toml` and `.github/gptme.local.toml` read-only for an `emo` override, `[mcp] enabled = false`, or explicit `[mcp] auto_start = false`, including equivalent inline TOML; any match requires acknowledgment and is never modified. An absent optional `auto_start` is not an explicit project override: gptme's documented constructor default is false, while emo's generated user config sets it to true. Workspace file/parent symlinks are rejected before reading. An absolute `XDG_CONFIG_HOME` is honored only with config-file, parent-directory or `gptme`-on-`PATH` installation evidence. `EMO_GPTME_CONFIG_PATH` is an exact file override. Offline TOML fixtures only; no live gptme session. |
| New batch 55 | [Goose](https://goose-docs.ai/docs/getting-started/using-extensions/) | Official root `extensions` stdio entry with `name`, `type: stdio`, `cmd`, `args`, `envs` and `enabled`. An existing shared YAML file is required; comments and unrelated provider/model/permission settings are preserved, while aliases, tags and merge keys fail closed. Current source uses etcetera 0.11 `choose_app_strategy`, whose default is XDG on macOS and Linux: `$XDG_CONFIG_HOME/goose/config.yaml` or `~/.config/goose/config.yaml`; an absolute `GOOSE_PATH_ROOT` selects `$GOOSE_PATH_ROOT/config/config.yaml`, and `EMO_GOOSE_CONFIG_PATH` is an exact file override. Autonomy and permission policy are not changed. Offline YAML fixtures only; no live Goose session. |
| New batch 56 | [Codewhale](https://github.com/codewhale-hq/Codewhale/blob/main/docs/MCP.md) | Official user `~/.codewhale/mcp.json`, canonical `servers` map and stdio `command`/`args`/`env`. `CODEWHALE_MCP_CONFIG` is an exact absolute-file override. The compatibility `mcpServers` container is rejected for manual review rather than creating two containers; workspace MCP requires separate trust and digest approval. Strict-JSON offline fixtures only; no live Codewhale session. |
| New batch 56 | [Jcode](https://learnjcode.org/how-to-use-jcode/) | Official user `~/.jcode/mcp.json`, or `$JCODE_HOME/mcp.json` for an absolute `JCODE_HOME`, with stdio `command`/`args`/`env`. New configs use canonical root `servers`; a sole existing compatibility `mcpServers` container is preserved, while both containers or a malformed selected container fail closed. Project `.jcode/mcp.json` is not written. Strict-JSON offline fixtures only; no live Jcode session. |
| New batch 56 | [DeepCode](https://github.com/HKUDS/DeepCode/blob/main/docs/integrations/MCP.md) | Official user `~/.deepcode/deepcode_config.json`, root `mcpServers`, with the required stdio discriminator `type: "stdio"` plus `command`/`args`/`env`; `DEEPCODE_HOME` relocates the user config directory. Project `deepcode_config.json` is not written. Strict-JSON offline fixtures only; no live DeepCode session. |
| New batch 56 | [oh-my-pi](https://github.com/can1357/oh-my-pi/blob/main/docs/mcp-config.md) | Official user `~/.omp/agent/mcp.json`, root `mcpServers`. `PI_CONFIG_DIR` is home-joined exactly as OMP resolves it; default-profile `PI_CODING_AGENT_DIR` uses path-resolution semantics when another oh-my-pi selector or installation evidence establishes ownership, while `OMP_PROFILE` (then legacy `PI_PROFILE`) selects `$config_root/profiles/<name>/agent/mcp.json` and ignores the agent override. The shared agent variable alone is ambiguous and fails closed during planning. Invalid selectors fail closed without echoing values. `disabledServers` containing `emo` fails closed; both policy arrays require unique non-empty strings, and `enabledServers` only force-enables entries and need not contain `emo`. A per-server `enabled` boolean is preserved, with `false` accepted only when `enabledServers` contains `emo`. The official optional `type: "stdio"` is accepted and preserved, while other type values fail closed. Project `.omp/mcp.json` and compatibility imports are not written, and a detected oh-my-pi user destination is checked for project-boundary symlink escapes. Strict-JSON offline fixtures only; no live OMP session. |
| New batch 56 | [Grok Build](https://github.com/xai-org/grok-build/blob/main/crates/codegen/xai-grok-pager/docs/user-guide/07-mcp-servers.md) | Official user `~/.grok/config.toml`, `[mcp_servers.emo]` with `command`/`args`/`env`; `GROK_HOME` relocates the personal config directory. Comment-preserving TOML fixtures accept inline or expanded table containers, reject conflicting entries and preserve valid `enabled`, `startup_timeout_sec`, `tool_timeout_sec`, string-to-unsigned-integer `tool_timeouts`, official stdio options (`cwd`, `oauth`, `setup`, `expose_image_base64`), and additional string environment entries; `oauth` and `setup` are validated against Grok's typed schemas, including camelCase OAuth fields, `u16` callback ports, select-field setup tables, default-empty setup `fields`/`variables`, and string-to-string variable maps. Malformed or out-of-range timeout values fail closed, and remote-transport fields remain manual-review conflicts. A top-level `disabled_mcp_servers` denylist containing `emo`, or a malformed denylist, also fails closed. Project `.grok/config.toml` is not written. No live Grok Build session. |

## Packaging and compatibility

All twenty-five registry entries declare adapter/plugin version `0.1.0`, API/protocol
version `1`, inclusive core compatibility `0.1.0`, and only the `harness.plan`
capability. [Independent packaging descriptors](../packaging/harness-adapters/README.md)
mirror the eighteen batch-51/52/55/56 adapters using the item-88 plugin-v1 manifest shape.
They are planning artifacts, not executable plugins; no default profile is
created or modified and they remain disabled. The current CLI registry remains
the only setup runtime; the host retains path/mode/symlink validation and
transactional writes.

`emo harness show <id>` prints each adapter's version, compatibility,
capabilities, official source and honest verification label. No live account or
client session was used for batch 51, 52, 55 or 56. Batch-55/56 JSON adapters are
strict JSON; gptme and Grok Build are comment-preserving TOML, and Continue and
Goose are comment-preserving YAML. Their project layers are never written and can
override user scope, so review project policy separately. Amp and OpenCode default detection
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
`<dir>/mcp.json` only with independent Pi evidence, and T3 Code's absolute
`T3CODE_HOME` selects `<home>/userdata/settings.json`; the corresponding exact
`EMO_*` file override wins. A shared `PI_CODING_AGENT_DIR` without independent
Pi or oh-my-pi evidence is ambiguous and aborts during planning. Invalid native
redirects produce content-free diagnostics.

## Remaining candidates (unsupported by this installer)

| Group | Candidates | Evidence needed before enabling writes |
|---|---|---|
| Covered by unmerged batches | Copilot CLI, Amazon Q Developer CLI, Kilo Code CLI, OpenClaw and Hermes Agent (PR #35); CodeBuddy CLI, Qoder, Warp Agent CLI and Open Interpreter (PR #36) | These candidates already have implementation branches and were deliberately excluded from batch 55 to avoid duplicate or dependent work. This branch is synchronized with remote master `340ea10693163a6fbcde23fc9c8141fd5aed4236`. |
| IDE, CLI and desktop | JetBrains AI Assistant, CodeArts, Crush | Crush now prefers Bash-based `crushrc`; legacy `crush.json` is deprecated, and emo has no safe executable-Bash renderer. JetBrains AI Assistant and CodeArts still need a verified stable user-scope filesystem contract, release-specific path, permission defaults and fixtures. |
| Unverified, retired, or platform-dependent | Aider, Void, legacy Windsurf, DeepSeek Harness, Herdr, Replit Agent, 通义灵码, Trae, 百度 Comate, CodeGeeX, Orca | Aider official docs did not surface MCP support. Void is archived/deprecated, Herdr evidence was community MCP-server material rather than an official Harness-local config contract, and Replit Agent did not expose a verified local user-scope config contract. Current Windsurf MCP documentation redirects to Devin Local, which is supported above. TRAE verifies global/project MCP but OS paths and release pinning remain incomplete. Verify a maintained official entry point; do not substitute extension hooks, terminal steering or private APIs. |
| Runtime / SDK and orchestration | browser-use, Paperclip, AutoGPT, Deer-Flow, OpenAI Agents, Google ADK, smolagents, CLI-Anything, Qwen-Agent, UI-TARS, Trae Agent, ChatDev, AgentScope, MetaGPT, OpenManus, Alibaba Open Code Review, Spring AI Alibaba, AutoGen | SDK/tool integration is a separate contract, not a file to install into a CLI. |

## Batch-56 research deferrals

| Candidate | Official evidence found | Why setup support was deferred |
|---|---|---|
| Freebuff | Official loader and docs use project `.agents/mcp.json` with `mcpServers`. | No stable user-scope path was verified; this adapter lane writes user configs only. |
| Plandex | Official CLI reference exposes MCP management commands. | No official user-editable config-file path/schema was verified. |
| Herdr | Official integration installer writes agent-specific client configs. | That is an integration bridge into other clients, not Herdr's own user MCP config contract. |
| LibreChat / Jan | Official docs verify MCP JSON containers. | A stable user-scope filesystem path was not established. |
| Agent Zero / JetBrains AI Assistant / CodeArts | Official docs describe MCP settings. | Configuration is UI-managed or the user-scope path was not verified. |
| iFlow CLI | Official `~/.iflow/settings.json` and project `.iflow/settings.json` contracts are documented. | Repository star count was below the requested greater-than-10K threshold. |

No per-version compatibility promise beyond the named contracts. Setup does not change project-level overrides or enterprise policy. Host/user approval settings still apply: confirm the destination and content before sending; a local stdio configuration alone cannot enforce every client's global policy.
