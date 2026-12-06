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
| New batch 54 | [CodeBuddy CLI](https://www.codebuddy.ai/docs/cli/mcp) | Current official user `~/.codebuddy/.mcp.json`, root `mcpServers`, stdio `type`/`command`/`args`/`env`. The current file is JSONC-capable and precedes deprecated fallbacks; this adapter writes strict JSON only, requires the current file to exist, rejects an ambiguous sibling `.jsonc`, and supports exact-file `EMO_CODEBUDDY_MCP_PATH`. Offline fixtures only; no live CodeBuddy session. |
| New batch 54 | [Qoder](https://docs.qoder.com/cli/mcp-reference), [connectors](https://docs.qoder.com/qoder/connectors) | Official user `~/.qoder/settings.json`, root `mcpServers`, stdio `command`/`args`/`env`; project and local scopes are not written. `EMO_QODER_SETTINGS_PATH` is an exact-file override. Strict-JSON offline fixtures only; no live Qoder session. |
| New batch 54 | [Warp Agent CLI](https://docs.warp.dev/agents/cli/configuration/), [MCP format](https://docs.warp.dev/agents/capabilities/mcp/) | Official macOS global `~/.warp_cli/.mcp.json`, root `mcpServers`, local stdio `command`/`args`/`env`; the CLI does not read project-scoped MCP files. Default detection requires an existing config and `EMO_WARP_CLI_MCP_PATH` is an exact-file override. Strict-JSON offline fixtures only; no live Warp session. |
| New batch 54 | [Open Interpreter](https://www.openinterpreter.com/docs/terminal/mcp), [config](https://github.com/openinterpreter/openinterpreter/blob/main/docs/config.md) | Official user `~/.openinterpreter/config.toml`, `[mcp_servers.emo]` with `command`/`args`/`env`; trusted project `.openinterpreter/config.toml` is not written. `EMO_OPEN_INTERPRETER_CONFIG_PATH` is an exact-file override. Offline TOML fixtures preserve comments and reject conflicting entries; no live Open Interpreter session. |
| Unsupported by setup | [Goose](https://goose-docs.ai/docs/getting-started/using-extensions/) | Official user-config or `goose configure` stdio extension (`cmd`, `args`, `envs`, `type: stdio`). Use the official interface manually; a safe, comment-preserving merge into shared YAML is not implemented. |

## Packaging and compatibility

All twenty registry entries declare adapter/plugin version `0.1.0`, API/protocol
version `1`, inclusive core compatibility `0.1.0`, and only the `harness.plan`
capability. [Independent packaging descriptors](../packaging/harness-adapters/README.md)
mirror the thirteen batch-51/52/54 adapters using the item-88 plugin-v1 manifest shape.
They are planning artifacts, not executable plugins; no default profile is
created or modified and they remain disabled. The current CLI registry remains
the only setup runtime; the host retains path/mode/symlink validation and
transactional writes.

`emo harness show <id>` prints each adapter's version, compatibility,
capabilities, official source and honest verification label. No live account or
client session was used for batch 51, 52 or 54. Amp, OpenCode and CodeBuddy
default detection deliberately require an existing strict-JSON config file and
refuse a sibling `.jsonc` file: directory/binary presence alone does not prove
that a strict-JSON writer can safely edit a JSONC-capable installation. OpenCode's
explicit `EMO_OPENCODE_CONFIG_DIR` override is sufficient detection evidence and
may create `opencode.json` in an empty override directory. CodeBuddy also excludes
its deprecated fallback files. Continue and Roo Code require an existing config
even when an exact-file override is set, because Continue needs user-owned
metadata and Roo Code storage can be redirected by the editor. Zed, Qoder and Warp
Agent CLI are strict-JSON only and never edit JSONC. Warp's default detection is
macOS-only and requires an existing global config. Open Interpreter writes only
the user-scope TOML config and preserves comments; project-scoped TOML and
implicit approval behavior are not touched.

## Remaining candidates (unsupported by this installer)

| Group | Candidates | Evidence needed before enabling writes |
|---|---|---|
| IDE, CLI and desktop | OpenClaw, Kilo, Copilot, Amazon Q Developer, JetBrains AI Assistant, CodeArts, gptme, Crush | Crush now prefers Bash-based `crushrc`; legacy `crush.json` is deprecated. Remaining tools need an official local installation scope, release-specific path, permission defaults and fixtures. |
| Unverified, retired, or platform-dependent | Aider, Void, legacy Windsurf, DeepSeek Harness, Hermes Agent, Pi, T3 Code, Herdr, Replit Agent, 通义灵码, Trae, 百度 Comate, CodeGeeX, Orca | Aider official docs did not surface MCP support. Current Windsurf MCP documentation redirects to Devin Local, which is supported above; no current legacy Windsurf user path was verified. TRAE global MCP config is UI-managed without a documented global file. Verify a maintained official entry point; do not substitute extension hooks, terminal steering or private APIs. |
| Runtime / SDK and orchestration | browser-use, Paperclip, AutoGPT, Deer-Flow, OpenAI Agents, Google ADK, smolagents, CLI-Anything, Qwen-Agent, UI-TARS, Trae Agent, ChatDev, AgentScope, MetaGPT, OpenManus, Alibaba Open Code Review, Spring AI Alibaba, AutoGen | SDK/tool integration is a separate contract, not a file to install into a CLI. |

No per-version compatibility promise beyond the named contracts. Setup does not change project-level overrides or enterprise policy. Host/user approval settings still apply: confirm the destination and content before sending; a local stdio configuration alone cannot enforce every client's global policy.
