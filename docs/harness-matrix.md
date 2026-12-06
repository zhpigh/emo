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
| New batch 51 | [OpenCode](https://opencode.ai/docs/mcp-servers/) | Official user `~/.config/opencode/opencode.json`, `mcp.servers`, local `command` array and `environment`. Docs and release v2.4.5 checked. Default detection requires an existing strict-JSON config; explicit `EMO_OPENCODE_CONFIG_DIR` may create `opencode.json` in an empty override directory, but an existing `opencode.jsonc` fails closed before any write. JSONC and live OpenCode are excluded. |
| New batch 52 | [Continue](https://docs.continue.dev/customize/deep-dives/configuration) | Official user `~/.continue/config.yaml`, required `name`, `version`, `schema: v1`, and root `mcpServers` sequence with `name`/`command`/optional `args`/`env`. An existing config is required; `EMO_CONTINUE_CONFIG_PATH` is an exact file override. Offline YAML fixtures preserve comments and reject duplicate keys; no live Continue session. |
| New batch 52 | [Zed](https://zed.dev/docs/assistant/model-context-protocol) | Official `context_servers` with `command`/`args`/`env`; macOS and normal Linux default to `~/.config/zed/settings.json`. `EMO_ZED_SETTINGS_PATH` is an exact file override and is required for nonstandard Linux `XDG_CONFIG_HOME` locations. Strict-JSON offline fixtures only; JSONC and live Zed are excluded. |
| New batch 52 | [Devin Local](https://docs.devin.ai/desktop/cascade/mcp) | Official user `~/.config/devin/mcp_config.json`, root `mcpServers`, `command`/`args`/`env`; current path documented for Local 3.6 / v3000.3. `EMO_DEVIN_MCP_PATH` is an exact file override. Strict-JSON offline fixtures only; no live Devin or legacy Windsurf session. |
| New batch 52 | [Roo Code](https://roocodeinc.github.io/Roo-Code/features/mcp/using-mcp-in-roo) | Official extension 3.53.0 global `mcp_settings.json`, root `mcpServers`. Default path follows VS Code globalStorage on macOS/Linux and can be redirected by the editor; an existing file is required and `EMO_ROO_MCP_SETTINGS_PATH` is an exact override. Strict-JSON offline fixtures only; no live Roo Code session. |
| New batch 53 | [GitHub Copilot CLI](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-config-dir-reference) | Official user `~/.copilot/mcp-config.json`, root `mcpServers`, `type: local`, command string, `args`, `env`, and per-server `tools`. Default detection requires an existing strict-JSON file; `EMO_COPILOT_MCP_PATH` is an exact override. `COPILOT_HOME` replaces the whole config directory, and project `.mcp.json` / `.github/mcp.json` files are not written. Offline fixtures only; no live Copilot session. |
| New batch 53 | [Amazon Q Developer CLI](https://github.com/aws/amazon-q-developer-cli/blob/main/docs/agent-format.md), [default-agent behavior](https://github.com/aws/amazon-q-developer-cli/blob/main/docs/default-agent-behavior.md) | Official built-in default agent still reads legacy global `~/.aws/amazonq/mcp.json` through `useLegacyMcpJson: true`; root `mcpServers` uses `command`, optional `args` and `env`. Default detection requires that existing file or exact `EMO_AMAZON_Q_MCP_PATH`; a directory or unrelated `q` binary is insufficient. Custom/user-default agents must opt in explicitly, and workspace `.amazonq/mcp.json` is not written. Offline fixtures only; no live Amazon Q session. |
| New batch 53 | [Kilo Code CLI](https://kilo.ai/docs/automate/mcp/using-in-cli), [settings](https://kilo.ai/docs/getting-started/settings) | Official CLI MCP docs recommend `~/.config/kilo/kilo.json` and also accept `kilo.jsonc` and `config.json`; settings docs call `kilo.jsonc` standard and describe `kilo.json`, legacy `opencode.json`, `opencode.jsonc`, and `config.json`, without same-scope precedence. emo edits only strict-JSON `kilo.json` and never guesses the active filename: default detection requires existing `kilo.json`, alternate-only defaults are not detected, and any coexisting supported global filename aborts before a write. `EMO_KILO_CONFIG_PATH` selects an isolated exact file but cannot bypass the ambiguity check. Root `mcp`, local `type`, command array, `environment`, and `enabled` are verified. No live Kilo session. |
| New batch 53 | [OpenClaw](https://docs.openclaw.ai/tools/mcp) | Official `~/.openclaw/openclaw.json`, `mcp.servers`, stdio `command`/`args`/`env` and optional `enabled`. The normal format is JSON5, so emo only edits strict JSON and fails closed on comments/trailing commas. `$include` on the document root, `mcp`, or `mcp.servers` fails closed before planning because emo does not read included files and cannot prove effective absence or equality of `emo`. Default detection requires an existing file; `EMO_OPENCLAW_CONFIG_PATH` is an exact override. On-demand stdio startup is documented, not live-tested; no telemetry setting is added or enabled. |
| New batch 53 | [Hermes Agent](https://hermes-agent.nousresearch.com/docs/user-guide/features/mcp) | Official `~/.hermes/config.yaml`, root `mcp_servers`, stdio `command`/`args`/`env`. Default detection requires an existing YAML file; `EMO_HERMES_CONFIG_PATH` is an exact override. Comments and safe root merges unrelated to `mcp_servers` are preserved. Duplicate keys are rejected with the complete consumer-equivalent YAML 1.1 boolean identities `y`/`Y`/`yes`/`Yes`/`YES`/`true`/`True`/`TRUE`/`on`/`On`/`ON` and `n`/`N`/`no`/`No`/`NO`/`false`/`False`/`FALSE`/`off`/`Off`/`OFF`, and alias, tagged, complex, numeric, timestamp, or otherwise unsupported mapping keys fail closed. Aliases or merge keys that can introduce, shadow, conflict with, or propagate root `mcp_servers` fail closed before any write. Document-root anchors also fail closed because setup mutates the root mapping and outbound aliases could observe the inserted `mcp_servers`/`emo`. `lazy: true` requires a prior live schema cache, so it is never enabled from offline evidence. No live Hermes session. |
| Unsupported by setup | [Goose](https://goose-docs.ai/docs/getting-started/using-extensions/) | Official user-config or `goose configure` stdio extension (`cmd`, `args`, `envs`, `type: stdio`). Use the official interface manually; a safe, comment-preserving merge into shared YAML is not implemented. |

## Packaging and compatibility

All twenty-one registry entries declare adapter/plugin version `0.1.0`, API/protocol
version `1`, inclusive core compatibility `0.1.0`, and only the `harness.plan`
capability. [Independent packaging descriptors](../packaging/harness-adapters/README.md)
mirror the fourteen batch-51/52/53 adapters using the item-88 plugin-v1 manifest shape.
They are planning artifacts, not executable plugins; no default profile is
created or modified and they remain disabled. The current CLI registry remains
the only setup runtime; the host retains path/mode/symlink validation and
transactional writes.

`emo harness show <id>` prints each adapter's version, compatibility,
capabilities, official source and honest verification label. No live account or
client session was used for batch 51, 52 or 53. Amp, OpenCode, Copilot, Amazon Q,
Kilo, OpenClaw and Hermes default detection deliberately requires an existing
config file: directory/binary presence alone does not prove that emo has found
the active file when official environment variables, alternate filenames,
JSONC, JSON5, or a broader YAML config can redirect it. Amp and OpenCode refuse
a sibling `.jsonc` when the strict-JSON target is active; an OpenCode directory
override also refuses a JSONC-only config before creating `opencode.json`. Kilo
refuses every coexisting supported global filename
(`kilo.jsonc`, `config.json`, `opencode.json`, and `opencode.jsonc`) rather than
guessing which one wins. Amazon Q certification is limited to the built-in
default agent that opts into legacy MCP JSON. OpenCode's explicit
`EMO_OPENCODE_CONFIG_DIR` override and the batch-53 exact-file overrides are
sufficient detection evidence and may create a missing file, subject to the
ambiguity checks above. Continue and Roo Code require an existing config even
when an exact-file override is set, because Continue needs user-owned metadata
and Roo Code storage can be redirected by the editor. Zed is strict-JSON only;
OpenClaw JSON5 and `$include` on the document root, `mcp`, or `mcp.servers` fail
closed; Hermes preserves YAML comments and safe root merges unrelated to
`mcp_servers`, rejects duplicate keys with the complete consumer-equivalent YAML
1.1 boolean identities (including `y`/`Y` and `n`/`N`), fails closed on unsupported
mapping keys and aliases or merge keys that can affect or propagate root
`mcp_servers`, and omits unverified lazy mode.

## Remaining candidates (unsupported by this installer)

| Group | Candidates | Evidence needed before enabling writes |
|---|---|---|
| IDE, CLI and desktop | JetBrains AI Assistant, CodeBuddy, CodeArts, Qoder, gptme, Crush | Crush now prefers Bash-based `crushrc`; legacy `crush.json` is deprecated, and no safe comment-preserving renderer for executable Bash configuration exists. Remaining tools need an official local installation scope, release-specific path, permission defaults and fixtures. |
| Deferred for scope, contract verified | [Open Interpreter MCP](https://www.openinterpreter.com/docs/terminal/mcp), [configuration](https://www.openinterpreter.com/docs/terminal/config) | Current official docs verify user `~/.openinterpreter/config.toml`, trusted-project `.openinterpreter/config.toml`, `[mcp_servers.<name>]`, stdio `command`/`args`/`cwd`/`env`/`env_vars`, `interpreter mcp` management, approval modes, and enabled/disabled tool filters. Setup does not implement it in this batch. Remaining work is release pinning, hermetic fixtures, and a safe TOML merge/override design that preserves user policy; its local MCP path/schema is not unverified. |
| Deferred; current surface acknowledged | [Trae](https://docs.trae.ai/ide/add-mcp-servers), [Trae SOLO official-community paths](https://forum.trae.cn/t/topic/38208) | Current official docs verify global MCP management and project `.trae/mcp.json` with root `mcpServers` and stdio `command`/`args`/`env`. Official-community SOLO material reports Windows `AppData/Roaming/TRAE SOLO CN/User/mcp.json` and macOS `~/Library/Application Support/TRAE SOLO CN/User/mcp.json`, but not a complete pinned OS contract. The legacy-docs migration redirect is therefore not evidence that Trae has no current MCP configuration. Setup remains deferred pending release pinning, complete OS-path verification, and fixtures. |
| Unverified, retired, or platform-dependent | Aider, Void, legacy Windsurf, Warp, DeepSeek Harness, Pi, T3 Code, Herdr, Replit Agent, 通义灵码, 百度 Comate, CodeGeeX, Orca | Aider official docs did not surface a current MCP host/configuration bridge. Current Windsurf MCP documentation redirects to Devin Local, which is supported above; no current legacy Windsurf user path was verified. Verify a maintained official entry point; do not substitute extension hooks, terminal steering or private APIs. |
| Runtime / SDK and orchestration | browser-use, Paperclip, AutoGPT, Deer-Flow, OpenAI Agents, Google ADK, smolagents, CLI-Anything, Qwen-Agent, UI-TARS, Trae Agent, ChatDev, AgentScope, MetaGPT, OpenManus, Alibaba Open Code Review, Spring AI Alibaba, AutoGen | SDK/tool integration is a separate contract, not a file to install into a CLI. |

No per-version compatibility promise beyond the named contracts. Setup does not change project-level overrides or enterprise policy. Host/user approval settings still apply: confirm the destination and content before sending; a local stdio configuration alone cannot enforce every client's global policy.
