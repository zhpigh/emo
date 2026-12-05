use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use toml_edit::{Array, DocumentMut, Item, Table, value};

use crate::{Format, HarnessAdapter, McpServerSpec};

impl HarnessAdapter {
    /// Merge a single local server into strict JSON or Codex TOML. Parsing
    /// errors are content-free (TOML diagnostics can quote the input line).
    pub fn render(&self, existing: Option<&str>, spec: &McpServerSpec<'_>) -> Result<Vec<u8>> {
        ensure!(
            spec.command.is_absolute() && spec.emo_home.is_absolute(),
            "absolute command and EMO_HOME paths required"
        );
        let command = spec
            .command
            .to_str()
            .ok_or_else(|| anyhow!("command must be UTF-8"))?;
        let home = spec
            .emo_home
            .to_str()
            .ok_or_else(|| anyhow!("EMO_HOME must be UTF-8"))?;
        if self.format == Format::CodexToml {
            let mut doc = existing
                .unwrap_or("")
                .parse::<DocumentMut>()
                .map_err(|_| anyhow!("invalid TOML"))?;
            if !doc.contains_key("mcp_servers") {
                doc["mcp_servers"] = Item::Table(Table::new());
            }
            let servers = doc["mcp_servers"]
                .as_table_mut()
                .ok_or_else(|| anyhow!("mcp_servers must be a table"))?;
            let mut emo = Table::new();
            emo["command"] = value(command);
            emo["args"] = value(Array::new());
            let mut env = Table::new();
            env["EMO_HOME"] = value(home);
            emo["env"] = Item::Table(env);
            servers["emo"] = Item::Table(emo);
            return Ok(doc.to_string().into_bytes());
        }
        let mut root: Value =
            serde_json::from_str(existing.unwrap_or("{}")).map_err(|_| anyhow!("invalid JSON"))?;
        let servers = root
            .as_object_mut()
            .ok_or_else(|| anyhow!("config must be an object"))?
            .entry("mcpServers")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| anyhow!("mcpServers must be an object"))?;
        let mut entry = json!({"command": command, "args": [], "env": {"EMO_HOME": home}});
        // Only expose the standard channel tools where the client supports a
        // per-server allowlist. Never auto-approve tool calls.
        let tools = json!([
            "list_channels",
            "list_conversations",
            "read_messages",
            "send_message"
        ]);
        match self.format {
            Format::ClaudeJson => entry["type"] = json!("stdio"),
            Format::IncludeToolsJson => {
                entry["includeTools"] = tools;
                entry["trust"] = json!(false);
            }
            Format::KimiJson => entry["enabledTools"] = tools,
            Format::ClineJson => entry["autoApprove"] = json!([]),
            Format::OpenHandsJson => (),
            Format::CodexToml => unreachable!(),
        }
        // Existing third-party policy (including disabled servers, tool
        // filters and approvals) must not silently be reset by a rerun.
        if self.format != Format::ClaudeJson
            && let Some(previous) = servers.get("emo")
        {
            ensure!(
                *previous == entry,
                "existing emo entry differs; review it manually"
            );
        }
        servers.insert("emo".into(), entry);
        let mut bytes = serde_json::to_vec_pretty(&root)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}
