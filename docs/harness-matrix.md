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
| Unsupported by setup | [Goose](https://goose-docs.ai/docs/getting-started/using-extensions/) | Official user-config or `goose configure` stdio extension (`cmd`, `args`, `envs`, `type: stdio`). Use the official interface manually; a safe, comment-preserving merge into shared YAML is not implemented. |

## Packaging and compatibility

All twelve registry entries declare adapter/plugin version `0.1.0`, API/protocol version
`1`, inclusive core compatibility `0.1.0`, and only the `harness.plan`
capability. [Independent packaging descriptors](../packaging/harness-adapters/README.md)
mirror the five batch-51 adapters using the item-88 plugin-v1 manifest shape. They
are planning artifacts, not executable plugins; no default profile is created
or modified and they remain disabled. The current CLI registry remains the only
setup runtime; the host retains
path/mode/symlink validation and transactional writes.

The item-88 plugin-v1 shape is not an email integration contract. Its closed
empty configuration schema, static empty credential/environment lists,
`harness.plan`-only capability, and disabled attachments cannot represent
email's dynamic `EMO_EMAIL_ACCOUNT_<PREFIX>_*` credential names, two-step pending
drafts, attachment bytes, or daemon-owned single-use owner approval. Email
remains on the native channel/MCP/CLI/local IPC path described in
[ADR 0004](adr/0004-unified-email-channel.md); extending plugin-v1 for email must
preserve those host behaviors rather than narrowing email to fit the descriptor.
ADR 0004 is reserved for email and the performance ADR sequence starts at 0005,
so plugin-v1 work must link to it and take the next free ADR number.

`emo harness show <id>` prints each adapter's version, compatibility,
capabilities, official source and honest verification label. No live account or
client session was used for batch 51. Amp and OpenCode default detection
deliberately require an existing strict-JSON config file and refuse a sibling
`.jsonc` file: directory/binary presence alone does not prove that a
strict-JSON writer can safely edit a JSONC-capable installation. OpenCode's
explicit `EMO_OPENCODE_CONFIG_DIR` override is sufficient detection evidence and
may create `opencode.json` in an empty override directory.

## Remaining candidates (unsupported by this installer)

| Group | Candidates | Evidence needed before enabling writes |
|---|---|---|
| IDE, CLI and desktop | OpenClaw, Continue, Kilo, Zed, Copilot, Amazon Q Developer, JetBrains AI Assistant, Devin, CodeBuddy, CodeArts, Qoder, gptme, Open Interpreter, Crush | Zed has official settings evidence but is deferred from this five-adapter batch and uses JSONC. Continue documents workspace `.continue/mcpServers/`, not a user-home path. Crush now prefers Bash-based `crushrc`; legacy `crush.json` is deprecated. Remaining tools need an official local installation scope, release-specific path, permission defaults and fixtures. |
| Unverified, retired, or platform-dependent | Aider, Void, Roo Code, Windsurf, Warp, DeepSeek Harness, Hermes Agent, Pi, T3 Code, Herdr, Replit Agent, 通义灵码, Trae, 百度 Comate, CodeGeeX, Orca | Aider official docs did not surface MCP support. Roo Code docs did not establish a global filesystem path. Windsurf MCP docs redirected without a verified persistent user path. TRAE global MCP config is UI-managed without a documented global file. Verify a maintained official entry point; do not substitute extension hooks, terminal steering or private APIs. |
| Runtime / SDK and orchestration | browser-use, Paperclip, AutoGPT, Deer-Flow, OpenAI Agents, Google ADK, smolagents, CLI-Anything, Qwen-Agent, UI-TARS, Trae Agent, ChatDev, AgentScope, MetaGPT, OpenManus, Alibaba Open Code Review, Spring AI Alibaba, AutoGen | SDK/tool integration is a separate contract, not a file to install into a CLI. |

No per-version compatibility promise beyond the named contracts. Setup does not change project-level overrides or enterprise policy. Host/user approval settings still apply: confirm the destination and content before sending; a local stdio configuration alone cannot enforce every client's global policy.
