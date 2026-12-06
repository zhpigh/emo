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
| New batch 56 | [Codewhale](https://github.com/codewhale-hq/Codewhale/blob/main/docs/MCP.md) | Official user `~/.codewhale/mcp.json`, canonical `servers` map and stdio `command`/`args`/`env`. `CODEWHALE_MCP_CONFIG` is an exact absolute-file override. The compatibility `mcpServers` container is rejected for manual review rather than creating two containers; workspace MCP requires separate trust and digest approval. Strict-JSON offline fixtures only; no live Codewhale session. |
| New batch 56 | [Jcode](https://learnjcode.org/how-to-use-jcode/) | Official user `~/.jcode/mcp.json`, root `mcpServers`, stdio `command`/`args`/`env`. Project `.jcode/mcp.json` is not written. Strict-JSON offline fixtures only; no live Jcode session. |
| New batch 56 | [DeepCode](https://github.com/HKUDS/DeepCode/blob/main/docs/integrations/MCP.md) | Official user `~/.deepcode/deepcode_config.json`, root `mcpServers`; `DEEPCODE_HOME` relocates the user config directory. Project `deepcode_config.json` is not written. Strict-JSON offline fixtures only; no live DeepCode session. |
| New batch 56 | [oh-my-pi](https://github.com/can1357/oh-my-pi/blob/main/docs/mcp-config.md) | Official user `~/.omp/agent/mcp.json`, root `mcpServers`. `PI_CONFIG_DIR` is home-joined exactly as OMP resolves it; default-profile `PI_CODING_AGENT_DIR` uses path-resolution semantics, while `OMP_PROFILE` (then legacy `PI_PROFILE`) selects `$config_root/profiles/<name>/agent/mcp.json` and ignores the agent override. Invalid selectors fail closed without echoing values. `disabledServers` containing `emo` fails closed; `enabledServers` is validated as a string array but only force-enables entries and need not contain `emo`. A per-server `enabled` boolean is preserved, with `false` accepted only when `enabledServers` contains `emo`. Project `.omp/mcp.json` and compatibility imports are not written. Strict-JSON offline fixtures only; no live OMP session. |
| New batch 56 | [Grok Build](https://github.com/xai-org/grok-build/blob/main/crates/codegen/xai-grok-pager/docs/user-guide/07-mcp-servers.md) | Official user `~/.grok/config.toml`, `[mcp_servers.emo]` with `command`/`args`/`env`; `GROK_HOME` relocates the personal config directory. Comment-preserving TOML fixtures accept inline or expanded table containers, reject conflicting entries and preserve valid `enabled`, `startup_timeout_sec`, `tool_timeout_sec` and string-to-unsigned-integer `tool_timeouts` policy; malformed or out-of-range timeout values fail closed. A top-level `disabled_mcp_servers` denylist containing `emo`, or a malformed denylist, also fails closed. Project `.grok/config.toml` is not written. No live Grok Build session. |
| Unsupported by setup | [Goose](https://goose-docs.ai/docs/getting-started/using-extensions/) | Official user-config or `goose configure` stdio extension (`cmd`, `args`, `envs`, `type: stdio`). Use the official interface manually; a safe, comment-preserving merge into shared YAML is not implemented. |

## Packaging and compatibility

All twenty-one registry entries declare adapter/plugin version `0.1.0`, API/protocol
version `1`, inclusive core compatibility `0.1.0`, and only the `harness.plan`
capability. [Independent packaging descriptors](../packaging/harness-adapters/README.md)
mirror the fourteen batch-51/52/56 adapters using the item-88 plugin-v1 manifest shape.
They are planning artifacts, not executable plugins; no default profile is
created or modified and they remain disabled. The current CLI registry remains
the only setup runtime; the host retains path/mode/symlink validation and
transactional writes.

`emo harness show <id>` prints each adapter's version, compatibility,
capabilities, official source and honest verification label. No live account or
client session was used for batch 51, 52 or 56. Batch-56 JSON adapters are
strict JSON; Grok Build is comment-preserving TOML. Their project layers are
never written and can override user scope, so review project policy separately.
Amp and OpenCode default detection
deliberately require an existing strict-JSON config file and refuse a sibling
`.jsonc` file: directory/binary presence alone does not prove that a
strict-JSON writer can safely edit a JSONC-capable installation. OpenCode's
explicit `EMO_OPENCODE_CONFIG_DIR` override is sufficient detection evidence and
may create `opencode.json` in an empty override directory. Continue and Roo Code
require an existing config even when an exact-file override is set, because
Continue needs user-owned metadata and Roo Code storage can be redirected by the
editor. Zed is strict-JSON only and never edits JSONC.

## Remaining candidates (unsupported by this installer)

| Group | Candidates | Evidence needed before enabling writes |
|---|---|---|
| IDE, CLI and desktop | OpenClaw, Kilo, Copilot, Amazon Q Developer, JetBrains AI Assistant, CodeBuddy, CodeArts, Qoder, gptme, Open Interpreter, Crush | Crush now prefers Bash-based `crushrc`; legacy `crush.json` is deprecated. Remaining tools need an official local installation scope, release-specific path, permission defaults and fixtures. |
| Unverified, retired, or platform-dependent | Aider, Void, legacy Windsurf, Warp, DeepSeek Harness, Hermes Agent, Pi, T3 Code, Herdr, Replit Agent, 通义灵码, Trae, 百度 Comate, CodeGeeX, Orca | Aider official docs did not surface MCP support. Current Windsurf MCP documentation redirects to Devin Local, which is supported above; no current legacy Windsurf user path was verified. TRAE global MCP config is UI-managed without a documented global file. Verify a maintained official entry point; do not substitute extension hooks, terminal steering or private APIs. |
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
