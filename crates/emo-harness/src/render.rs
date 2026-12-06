use std::fmt;

use anyhow::{Result, anyhow, bail, ensure};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, json};
use toml_edit::{Array, DocumentMut, Item, Table, Value as TomlValue, value};
use yaml_edit::{Mapping, ScalarType, ScalarValue, Sequence, YamlFile, YamlNode, yaml_eq};

use crate::{Format, HarnessAdapter, McpServerSpec};

struct UniqueJsonValue(Value);

impl<'de> Deserialize<'de> for UniqueJsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct UniqueJsonVisitor;

        impl<'de> Visitor<'de> for UniqueJsonVisitor {
            type Value = UniqueJsonValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON without duplicate object keys")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(UniqueJsonValue(Value::Bool(value)))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(UniqueJsonValue(Value::Number(value.into())))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(UniqueJsonValue(Value::Number(value.into())))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                let number = serde_json::Number::from_f64(value)
                    .ok_or_else(|| E::custom("invalid JSON number"))?;
                Ok(UniqueJsonValue(Value::Number(number)))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(UniqueJsonValue(Value::String(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(UniqueJsonValue(Value::String(value)))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(UniqueJsonValue(Value::Null))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(UniqueJsonValue(Value::Null))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<UniqueJsonValue>()? {
                    values.push(value.0);
                }
                Ok(UniqueJsonValue(Value::Array(values)))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = serde_json::Map::new();
                while let Some((key, value)) = map.next_entry::<String, UniqueJsonValue>()? {
                    if values.contains_key(&key) {
                        return Err(de::Error::custom("duplicate JSON object key"));
                    }
                    values.insert(key, value.0);
                }
                Ok(UniqueJsonValue(Value::Object(values)))
            }
        }

        deserializer.deserialize_any(UniqueJsonVisitor)
    }
}

/// Parse strict JSON while rejecting duplicate object keys at every depth.
/// `serde_json::Value` alone keeps only the last duplicate, which could drop
/// security-relevant policy before setup decides what to preserve.
pub fn parse_strict_json(existing: &str) -> Result<Value> {
    let mut deserializer = serde_json::Deserializer::from_str(existing);
    let value = UniqueJsonValue::deserialize(&mut deserializer)
        .map_err(|_| anyhow!("invalid JSON"))?
        .0;
    deserializer.end().map_err(|_| anyhow!("invalid JSON"))?;
    Ok(value)
}

fn validate_yaml_mapping(mapping: &Mapping) -> Result<()> {
    let mut keys = Vec::new();
    for entry in mapping.entries() {
        let key = entry
            .key_node()
            .ok_or_else(|| anyhow!("invalid YAML: mapping key missing"))?;
        if keys.iter().any(|previous| key.yaml_eq(previous)) {
            bail!("invalid YAML: duplicate mapping key");
        }
        keys.push(key.clone());
        if let Some(value) = entry.value_node() {
            validate_yaml_node(&value)?;
        }
    }
    Ok(())
}

fn validate_goose_yaml_node(node: &YamlNode) -> Result<()> {
    match node {
        YamlNode::Mapping(mapping) => {
            let mut keys = Vec::new();
            for entry in mapping.entries() {
                let key = entry
                    .key_node()
                    .ok_or_else(|| anyhow!("invalid YAML: mapping key missing"))?;
                ensure!(
                    !key.as_scalar()
                        .is_some_and(|scalar| scalar.as_string() == "<<"),
                    "Goose YAML merge keys are unsupported"
                );
                validate_goose_yaml_node(&key)?;
                ensure!(
                    !keys.iter().any(|previous| key.yaml_eq(previous)),
                    "invalid YAML: duplicate mapping key"
                );
                keys.push(key.clone());
                if let Some(value) = entry.value_node() {
                    validate_goose_yaml_node(&value)?;
                }
            }
            Ok(())
        }
        YamlNode::Sequence(sequence) => {
            for value in sequence.values() {
                validate_goose_yaml_node(&value)?;
            }
            Ok(())
        }
        // The parser represents aliases attached to a tag as a TaggedNode,
        // without exposing the alias payload through this AST API. Reject tags
        // entirely rather than risk allowing an alias to alter effective config.
        YamlNode::TaggedNode(_) => bail!("Goose YAML tags are unsupported"),
        YamlNode::Alias(_) => bail!("Goose YAML aliases are unsupported"),
        YamlNode::Scalar(_) => Ok(()),
    }
}

fn validate_yaml_sequence(sequence: &Sequence) -> Result<()> {
    for value in sequence.values() {
        validate_yaml_node(&value)?;
    }
    Ok(())
}

fn validate_yaml_node(node: &YamlNode) -> Result<()> {
    match node {
        YamlNode::Mapping(mapping) => validate_yaml_mapping(mapping),
        YamlNode::Sequence(sequence) => validate_yaml_sequence(sequence),
        YamlNode::TaggedNode(tagged) => {
            if let Some(mapping) = tagged.as_mapping() {
                validate_yaml_mapping(&mapping)?;
            }
            if let Some(sequence) = tagged.as_sequence() {
                validate_yaml_sequence(&sequence)?;
            }
            Ok(())
        }
        YamlNode::Scalar(_) | YamlNode::Alias(_) => Ok(()),
    }
}

fn continue_server_entry(command: &str, home: &str) -> Mapping {
    let env = Mapping::new();
    env.set("EMO_HOME", home);
    let entry = Mapping::new();
    entry.set("name", "emo");
    entry.set("command", command);
    entry.set("args", Sequence::new_flow());
    entry.set("env", env);
    entry
}

/// Continue requires user-owned metadata and accepts a YAML list of MCP
/// servers. Edit that list losslessly so unrelated comments and layout remain
/// intact, and reject duplicate mapping keys before making any mutation.
fn render_continue_yaml(existing: Option<&str>, command: &str, home: &str) -> Result<Vec<u8>> {
    let existing = existing.ok_or_else(|| {
        anyhow!("Continue YAML config must already exist with name, version and schema: v1")
    })?;
    let file = YamlFile::parse(existing)
        .to_result()
        .map_err(|_| anyhow!("invalid YAML"))?;
    if file.documents().count() != 1 {
        bail!("invalid YAML: exactly one document required");
    }
    let document = file
        .document()
        .ok_or_else(|| anyhow!("invalid YAML: exactly one document required"))?;
    let root = document
        .as_mapping()
        .ok_or_else(|| anyhow!("Continue YAML config must be a mapping"))?;
    validate_yaml_mapping(&root)?;
    for key in ["name", "version"] {
        let value = root
            .get(key)
            .ok_or_else(|| anyhow!("Continue YAML requires {key}"))?;
        ensure!(
            value.as_scalar().is_some_and(|scalar| {
                ScalarValue::from_scalar(scalar).scalar_type() == ScalarType::String
                    && !scalar.as_string().is_empty()
            }),
            "Continue YAML requires non-empty string {key}"
        );
    }
    let schema = root
        .get("schema")
        .ok_or_else(|| anyhow!("Continue YAML requires schema: v1"))?;
    ensure!(yaml_eq(&schema, &"v1"), "Continue YAML requires schema: v1");

    let servers = if root.contains_key("mcpServers") {
        root.get_sequence("mcpServers")
            .ok_or_else(|| anyhow!("mcpServers must be a sequence"))?
    } else {
        root.entry("mcpServers").or_insert_sequence()
    };
    let expected = continue_server_entry(command, home);
    let matches: Vec<YamlNode> = servers
        .values()
        .filter(|value| {
            value
                .as_mapping()
                .and_then(|mapping| mapping.get("name"))
                .is_some_and(|name| yaml_eq(&name, &"emo"))
        })
        .collect();
    match matches.as_slice() {
        [] => servers.push(expected),
        [previous] => ensure!(
            previous.yaml_eq(&expected),
            "existing emo entry differs; review it manually"
        ),
        _ => bail!("duplicate emo entries; review it manually"),
    }
    Ok(file.to_string().into_bytes())
}

fn open_interpreter_entry_matches(previous: &Item, command: &str, home: &str) -> bool {
    let Some(server) = previous.as_table_like() else {
        return false;
    };
    if server.len() != 3 {
        return false;
    }
    let command_matches = server
        .get("command")
        .and_then(Item::as_value)
        .and_then(TomlValue::as_str)
        == Some(command);
    let args_match = server
        .get("args")
        .and_then(Item::as_value)
        .and_then(TomlValue::as_array)
        .is_some_and(|args| args.is_empty());
    let env_matches = server
        .get("env")
        .and_then(Item::as_table_like)
        .is_some_and(|env| {
            env.len() == 1
                && env
                    .get("EMO_HOME")
                    .and_then(Item::as_value)
                    .and_then(TomlValue::as_str)
                    == Some(home)
        });
    command_matches && args_match && env_matches
}

fn render_goose_yaml(existing: Option<&str>, command: &str, home: &str) -> Result<Vec<u8>> {
    let existing = existing.ok_or_else(|| anyhow!("Goose shared config must already exist"))?;
    let file = YamlFile::parse(existing)
        .to_result()
        .map_err(|_| anyhow!("invalid YAML"))?;
    if file.documents().count() != 1 {
        bail!("invalid YAML: exactly one document required");
    }
    let root = file
        .document()
        .and_then(|document| document.as_mapping())
        .ok_or_else(|| anyhow!("Goose YAML config must be a mapping"))?;
    validate_goose_yaml_node(&YamlNode::Mapping(root.clone()))?;
    let extensions = if root.contains_key("extensions") {
        root.get_mapping("extensions")
            .ok_or_else(|| anyhow!("extensions must be a mapping"))?
    } else {
        root.entry("extensions").or_insert_mapping()
    };
    let envs = Mapping::new();
    envs.set("EMO_HOME", home);
    let entry = Mapping::new();
    entry.set("name", "emo");
    entry.set("type", "stdio");
    entry.set("cmd", command);
    entry.set("args", Sequence::new_flow());
    entry.set("envs", envs);
    entry.set("enabled", true);
    match extensions.get("emo") {
        None => extensions.set("emo", entry),
        Some(previous) => ensure!(
            previous.yaml_eq(&entry),
            "existing emo entry differs; review it manually"
        ),
    }
    Ok(file.to_string().into_bytes())
}

fn gptme_entry_matches(table: &Table, command: &str, home: &str) -> bool {
    if table.len() != 5
        || table.get("name").and_then(Item::as_str) != Some("emo")
        || table.get("enabled").and_then(Item::as_bool) != Some(true)
        || table.get("command").and_then(Item::as_str) != Some(command)
    {
        return false;
    }
    let Some(args) = table.get("args").and_then(Item::as_array) else {
        return false;
    };
    let Some(env) = table.get("env").and_then(Item::as_table) else {
        return false;
    };
    args.is_empty() && env.len() == 1 && env.get("EMO_HOME").and_then(Item::as_str) == Some(home)
}

fn render_gptme_toml(existing: Option<&str>, command: &str, home: &str) -> Result<Vec<u8>> {
    let mut doc = existing
        .unwrap_or("")
        .parse::<DocumentMut>()
        .map_err(|_| anyhow!("invalid TOML"))?;
    if !doc.contains_key("mcp") {
        doc["mcp"] = Item::Table(Table::new());
    }
    let mcp = doc["mcp"]
        .as_table_mut()
        .ok_or_else(|| anyhow!("mcp must be a table"))?;
    for key in ["enabled", "auto_start"] {
        match mcp.get(key).and_then(Item::as_bool) {
            Some(false) => bail!("gptme mcp.{key} is disabled; review it manually"),
            Some(true) => (),
            None if mcp.contains_key(key) => bail!("gptme mcp.{key} must be a boolean"),
            None => mcp[key] = value(true),
        }
    }
    if !mcp.contains_key("servers") {
        mcp["servers"] = Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    let servers = mcp["servers"]
        .as_array_of_tables_mut()
        .ok_or_else(|| anyhow!("mcp.servers must be an array of tables"))?;
    let matching_count = servers
        .iter()
        .filter(|server| server.get("name").and_then(Item::as_str) == Some("emo"))
        .count();
    match matching_count {
        0 => {
            let mut server = Table::new();
            server["name"] = value("emo");
            server["enabled"] = value(true);
            server["command"] = value(command);
            server["args"] = value(Array::new());
            let mut env = Table::new();
            env["EMO_HOME"] = value(home);
            server["env"] = Item::Table(env);
            servers.push(server);
        }
        1 => {
            let previous = servers
                .iter()
                .find(|server| server.get("name").and_then(Item::as_str) == Some("emo"))
                .expect("one matching server counted above");
            ensure!(
                gptme_entry_matches(previous, command, home),
                "existing emo entry differs; review it manually"
            );
        }
        _ => bail!("duplicate emo servers; review it manually"),
    }
    Ok(doc.to_string().into_bytes())
}

impl HarnessAdapter {
    /// Merge a single local server into strict JSON, lossless YAML or TOML.
    /// Parsing errors are content-free (TOML diagnostics can quote the input line).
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
        if self.format == Format::ContinueYaml {
            return render_continue_yaml(existing, command, home);
        }
        if self.format == Format::GooseYaml {
            return render_goose_yaml(existing, command, home);
        }
        if self.format == Format::GptmeToml {
            return render_gptme_toml(existing, command, home);
        }
        if matches!(self.format, Format::CodexToml | Format::OpenInterpreterToml) {
            let mut doc = existing
                .unwrap_or("")
                .parse::<DocumentMut>()
                .map_err(|_| anyhow!("invalid TOML"))?;
            if !doc.contains_key("mcp_servers") {
                doc["mcp_servers"] = Item::Table(Table::new());
            }
            if self.format == Format::OpenInterpreterToml
                && let Some(servers) = doc.get_mut("mcp_servers")
                && servers.is_inline_table()
            {
                let table = match std::mem::take(servers).into_table() {
                    Ok(table) => table,
                    Err(_) => bail!("mcp_servers must be a table"),
                };
                *servers = Item::Table(table);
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
            match self.format {
                Format::CodexToml => {
                    // Keep the pre-existing Codex replacement behavior.
                    servers["emo"] = Item::Table(emo);
                }
                Format::OpenInterpreterToml => {
                    if let Some(previous) = servers.get("emo") {
                        ensure!(
                            open_interpreter_entry_matches(previous, command, home),
                            "existing emo entry differs; review it manually"
                        );
                    } else {
                        servers["emo"] = Item::Table(emo);
                    }
                }
                _ => unreachable!("TOML format checked above"),
            }
            return Ok(doc.to_string().into_bytes());
        }
        let mut root = parse_strict_json(existing.unwrap_or("{}"))?;
        let root_object = root
            .as_object_mut()
            .ok_or_else(|| anyhow!("config must be an object"))?;
        let servers = if self.format == Format::AmpJson {
            root_object
                .entry("amp.mcpServers")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| anyhow!("amp.mcpServers must be an object"))?
        } else if self.format == Format::OpenCodeJson {
            let mcp = root_object
                .entry("mcp")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| anyhow!("mcp must be an object"))?;
            mcp.entry("servers")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| anyhow!("mcp.servers must be an object"))?
        } else if self.format == Format::ZedJson {
            root_object
                .entry("context_servers")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| anyhow!("context_servers must be an object"))?
        } else {
            root_object
                .entry("mcpServers")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| anyhow!("mcpServers must be an object"))?
        };
        // Only expose the standard channel tools where the client supports a
        // per-server allowlist. Never auto-approve tool calls.
        let tools = json!([
            "list_channels",
            "list_conversations",
            "read_messages",
            "send_message"
        ]);
        let mut entry = match self.format {
            Format::OpenCodeJson => json!({
                "type": "local",
                "command": [command],
                "environment": {"EMO_HOME": home}
            }),
            _ => json!({"command": command, "args": [], "env": {"EMO_HOME": home}}),
        };
        match self.format {
            Format::ClaudeJson | Format::CodeBuddyJson => entry["type"] = json!("stdio"),
            Format::IncludeToolsJson => {
                entry["includeTools"] = tools;
                entry["trust"] = json!(false);
            }
            Format::KimiJson => entry["enabledTools"] = tools,
            Format::ClineJson => entry["autoApprove"] = json!([]),
            Format::OpenHandsJson => (),
            Format::CursorJson | Format::JunieJson | Format::T3CodeJson => (),
            Format::PiJson => entry["type"] = json!("stdio"),
            Format::FactoryDroidJson => {
                entry["type"] = json!("stdio");
                entry["enabledTools"] = tools;
            }
            Format::AmpJson => (),
            Format::OpenCodeJson
            | Format::CodexToml
            | Format::OpenInterpreterToml
            | Format::GptmeToml => (),
            Format::ContinueYaml
            | Format::GooseYaml
            | Format::ZedJson
            | Format::DevinJson
            | Format::RooJson
            | Format::QoderJson
            | Format::WarpCliJson => (),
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
