use crate::{Format, HarnessAdapter};

/// Official user-scope stdio configuration contracts checked on 2026-12-05.
/// No match means unsupported by setup; never guess a path from a tool id.
pub const ADAPTERS: &[HarnessAdapter] = &[
    HarnessAdapter {
        id: "claude-code",
        label: "Claude Code",
        binary: "claude",
        file: ".claude.json",
        format: Format::ClaudeJson,
        location_override: Some("CLAUDE_CONFIG_DIR"),
        docs_url: "https://code.claude.com/docs/en/mcp",
    },
    HarnessAdapter {
        id: "codex",
        label: "Codex",
        binary: "codex",
        file: ".codex/config.toml",
        format: Format::CodexToml,
        location_override: Some("CODEX_HOME"),
        docs_url: "https://developers.openai.com/codex/mcp/",
    },
    HarnessAdapter {
        id: "gemini-cli",
        label: "Gemini CLI",
        binary: "gemini",
        file: ".gemini/settings.json",
        format: Format::IncludeToolsJson,
        location_override: Some("GEMINI_CLI_HOME"),
        docs_url: "https://geminicli.com/docs/tools/mcp-server/",
    },
    HarnessAdapter {
        id: "qwen-code",
        label: "Qwen Code",
        binary: "qwen",
        file: ".qwen/settings.json",
        format: Format::IncludeToolsJson,
        location_override: None,
        docs_url: "https://qwenlm.github.io/qwen-code-docs/en/users/features/mcp/",
    },
    HarnessAdapter {
        id: "kimi-code-cli",
        label: "Kimi Code CLI",
        binary: "kimi",
        file: ".kimi-code/mcp.json",
        format: Format::KimiJson,
        location_override: Some("KIMI_CODE_HOME"),
        docs_url: "https://www.kimi.com/code/docs/en/kimi-code-cli/customization/mcp.html",
    },
    HarnessAdapter {
        id: "cline",
        label: "Cline CLI",
        binary: "cline",
        file: ".cline/data/settings/cline_mcp_settings.json",
        format: Format::ClineJson,
        location_override: Some("CLINE_MCP_SETTINGS_PATH"),
        docs_url: "https://github.com/cline/cline/blob/main/docs/mcp/mcp-overview.mdx",
    },
    HarnessAdapter {
        id: "openhands-cli",
        label: "OpenHands CLI (JSON)",
        binary: "openhands",
        file: ".openhands/mcp.json",
        format: Format::OpenHandsJson,
        location_override: None,
        docs_url: "https://github.com/OpenHands/docs/blob/main/openhands/usage/cli/mcp-servers.mdx",
    },
];
