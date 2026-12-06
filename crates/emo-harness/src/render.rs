use std::{collections::BTreeSet, fmt};

use anyhow::{Result, anyhow, bail, ensure};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, json};
use toml_edit::{Array, DocumentMut, Item, Table, TableLike, value};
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

fn is_unsigned_toml_integer(item: &Item) -> bool {
    item.as_value()
        .and_then(toml_edit::Value::as_integer)
        .is_some_and(|value| value >= 0)
}

/// Grok Build deserializes both inline and expanded TOML tables into the same
/// map types. Validate the logical map, not its surface syntax.
fn is_string_to_unsigned_integer_map(item: &Item) -> bool {
    item.as_table_like().is_some_and(|table| {
        table
            .iter()
            .all(|(_, value)| is_unsigned_toml_integer(value))
    })
}

fn is_nonempty_unique_string_array(values: &[Value]) -> bool {
    let mut seen = BTreeSet::new();
    values.iter().all(|value| {
        value
            .as_str()
            .is_some_and(|name| !name.is_empty() && seen.insert(name))
    })
}

fn is_string_array(item: &Item) -> bool {
    item.as_array()
        .is_some_and(|array| array.iter().all(|value| value.as_str().is_some()))
}

fn is_string_to_string_map(item: &Item) -> bool {
    item.as_table_like()
        .is_some_and(|table| table.iter().all(|(_, value)| value.as_str().is_some()))
}

fn is_u16_toml_integer(item: &Item) -> bool {
    item.as_value()
        .and_then(toml_edit::Value::as_integer)
        .is_some_and(|value| (0..=i64::from(u16::MAX)).contains(&value))
}

fn table_array_items(item: &Item) -> Option<Vec<&dyn TableLike>> {
    if let Some(array) = item.as_array() {
        array
            .iter()
            .map(|value| value.as_inline_table().map(|table| table as &dyn TableLike))
            .collect()
    } else {
        item.as_array_of_tables()
            .map(|tables| tables.iter().map(|table| table as &dyn TableLike).collect())
    }
}

fn is_valid_grok_oauth(item: &Item) -> bool {
    let Some(table) = item.as_table_like() else {
        return false;
    };
    table
        .get("clientId")
        .is_none_or(|value| value.as_str().is_some())
        && table
            .get("clientSecretEnvVar")
            .is_none_or(|value| value.as_str().is_some())
        && table.get("scopes").is_none_or(is_string_array)
        && table.get("callbackPort").is_none_or(is_u16_toml_integer)
}

fn is_valid_grok_setup_field(field: &dyn TableLike) -> bool {
    field.get("id").and_then(|value| value.as_str()).is_some()
        && field
            .get("label")
            .and_then(|value| value.as_str())
            .is_some()
        && field.get("type").and_then(|value| value.as_str()) == Some("select")
        && field
            .get("required")
            .is_none_or(|value| value.as_bool().is_some())
        && field
            .get("default")
            .is_none_or(|value| value.as_str().is_some())
        && field.get("options").is_none_or(is_valid_grok_setup_options)
}

fn is_valid_grok_setup_options(item: &Item) -> bool {
    table_array_items(item).is_some_and(|options| {
        options.into_iter().all(|option| {
            option
                .get("label")
                .and_then(|value| value.as_str())
                .is_some()
                && option
                    .get("value")
                    .and_then(|value| value.as_str())
                    .is_some()
        })
    })
}

fn is_valid_grok_setup_fields(item: &Item) -> bool {
    table_array_items(item).is_some_and(|fields| fields.into_iter().all(is_valid_grok_setup_field))
}

fn is_valid_grok_setup_variables(item: &Item) -> bool {
    item.as_table_like().is_some_and(|variables| {
        variables.iter().all(|(_, derived)| {
            derived.as_table_like().is_some_and(|derived| {
                derived
                    .get("from")
                    .and_then(|value| value.as_str())
                    .is_some()
                    && derived.get("map").is_some_and(is_string_to_string_map)
            })
        })
    })
}

fn is_valid_grok_setup(item: &Item) -> bool {
    // Official McpSetupConfig defaults both fields and variables to empty.
    let Some(table) = item.as_table_like() else {
        return false;
    };
    let variables = table.get("variables");
    let values = table.get("values");
    table.get("fields").is_none_or(is_valid_grok_setup_fields)
        && !(variables.is_some() && values.is_some())
        && variables
            .or(values)
            .is_none_or(is_valid_grok_setup_variables)
}

/// Grok Build keeps personal disable state in this top-level user-config
/// denylist. Setup must not claim an `emo` server is configured while that
/// policy still prevents Grok from starting it.
fn validate_grok_disabled_servers(doc: &DocumentMut) -> Result<()> {
    if let Some(policy) = doc.get("disabled_mcp_servers") {
        let policy = policy.as_array().ok_or_else(|| {
            anyhow!(
                "existing Grok Build disabled_mcp_servers policy is invalid; review it manually"
            )
        })?;
        ensure!(
            policy.iter().all(|value| value.as_str().is_some()),
            "existing Grok Build disabled_mcp_servers policy is invalid; review it manually"
        );
        ensure!(
            !policy.iter().any(|value| value.as_str() == Some("emo")),
            "existing Grok Build disabled_mcp_servers policy disables emo; review it manually"
        );
    }
    Ok(())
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
        if matches!(self.format, Format::CodexToml | Format::GrokToml) {
            let mut doc = existing
                .unwrap_or("")
                .parse::<DocumentMut>()
                .map_err(|_| anyhow!("invalid TOML"))?;
            if self.format == Format::GrokToml {
                validate_grok_disabled_servers(&doc)?;
            }
            if !doc.contains_key("mcp_servers") {
                doc["mcp_servers"] = Item::Table(Table::new());
            }
            let servers = doc["mcp_servers"]
                .as_table_like_mut()
                .ok_or_else(|| anyhow!("mcp_servers must be a table"))?;
            if self.format == Format::GrokToml
                && let Some(previous) = servers.get("emo")
            {
                let previous = previous
                    .as_table_like()
                    .ok_or_else(|| anyhow!("mcp_servers.emo must be a table"))?;
                let command_matches =
                    previous.get("command").and_then(|item| item.as_str()) == Some(command);
                let args_empty = previous
                    .get("args")
                    .is_none_or(|item| item.as_array().is_some_and(|args| args.is_empty()));
                let env_matches = previous.get("env").is_some_and(|env| {
                    env.as_table_like().is_some_and(|env| {
                        env.get("EMO_HOME").and_then(|item| item.as_str()) == Some(home)
                            && env.iter().all(|(_, value)| value.as_str().is_some())
                    })
                });
                // Official Grok Build stdio fields. Remote-transport fields
                // remain manual-review conflicts for this local-only adapter.
                let allowed_keys = [
                    "command",
                    "args",
                    "env",
                    "cwd",
                    "enabled",
                    "oauth",
                    "setup",
                    "startup_timeout_sec",
                    "tool_timeout_sec",
                    "tool_timeouts",
                    "expose_image_base64",
                ];
                let only_known_keys = previous.iter().all(|(key, _)| allowed_keys.contains(&key));
                let enabled_matches = previous
                    .get("enabled")
                    .is_none_or(|item| item.as_bool() == Some(true));
                let optional_fields_valid = previous
                    .get("cwd")
                    .is_none_or(|item| item.as_str().is_some())
                    && previous
                        .get("expose_image_base64")
                        .is_none_or(|item| item.as_bool().is_some())
                    && previous.get("oauth").is_none_or(is_valid_grok_oauth)
                    && previous.get("setup").is_none_or(is_valid_grok_setup);
                let timeout_values_valid = ["startup_timeout_sec", "tool_timeout_sec"]
                    .into_iter()
                    .all(|key| previous.get(key).is_none_or(is_unsigned_toml_integer))
                    && previous
                        .get("tool_timeouts")
                        .is_none_or(is_string_to_unsigned_integer_map);
                ensure!(
                    timeout_values_valid,
                    "existing Grok Build emo timeout policy is invalid; review it manually"
                );
                ensure!(
                    command_matches
                        && args_empty
                        && env_matches
                        && only_known_keys
                        && enabled_matches
                        && optional_fields_valid,
                    "existing emo entry differs; review it manually"
                );
            }
            let mut emo = Table::new();
            emo["command"] = value(command);
            emo["args"] = value(Array::new());
            let mut env = Table::new();
            env["EMO_HOME"] = value(home);
            emo["env"] = Item::Table(env);
            if self.format == Format::CodexToml || servers.get("emo").is_none() {
                servers.insert("emo", Item::Table(emo));
            }
            return Ok(doc.to_string().into_bytes());
        }
        let mut root = parse_strict_json(existing.unwrap_or("{}"))?;
        let root_object = root
            .as_object_mut()
            .ok_or_else(|| anyhow!("config must be an object"))?;
        let mut oh_my_pi_force_enabled = false;
        if self.format == Format::OhMyPiJson {
            for key in ["disabledServers", "enabledServers"] {
                if let Some(policy) = root_object.get(key) {
                    let policy = policy
                        .as_array()
                        .ok_or_else(|| anyhow!("oh-my-pi server policy must be an array"))?;
                    ensure!(
                        is_nonempty_unique_string_array(policy),
                        "oh-my-pi server policy must contain unique non-empty strings"
                    );
                    if key == "disabledServers" {
                        ensure!(
                            !policy.iter().any(|name| name.as_str() == Some("emo")),
                            "existing oh-my-pi disabledServers policy disables emo; review it manually"
                        );
                    } else {
                        oh_my_pi_force_enabled =
                            policy.iter().any(|name| name.as_str() == Some("emo"));
                    }
                }
            }
        }
        let servers = if self.format == Format::CodewhaleJson {
            ensure!(
                !root_object.contains_key("mcpServers"),
                "Codewhale compatibility mcpServers config requires manual review"
            );
            root_object
                .entry("servers")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| anyhow!("servers must be an object"))?
        } else if self.format == Format::AmpJson {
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
        } else if self.format == Format::JcodeJson {
            let has_servers = root_object.contains_key("servers");
            let has_compat_servers = root_object.contains_key("mcpServers");
            ensure!(
                !(has_servers && has_compat_servers),
                "Jcode config has duplicate servers and mcpServers containers; review it manually"
            );
            // Jcode serializes the canonical `servers` field, while accepting
            // `mcpServers` as a compatibility alias. Preserve a sole existing
            // alias so reruns do not rewrite unrelated user layout.
            let container = if has_compat_servers {
                "mcpServers"
            } else {
                "servers"
            };
            root_object
                .entry(container)
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| anyhow!("Jcode {container} must be an object"))?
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
            Format::ClaudeJson => entry["type"] = json!("stdio"),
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
            Format::OpenCodeJson | Format::CodexToml | Format::GrokToml | Format::GptmeToml => (),
            Format::ContinueYaml
            | Format::GooseYaml
            | Format::ZedJson
            | Format::DevinJson
            | Format::RooJson
            | Format::CodewhaleJson
            | Format::JcodeJson
            | Format::OhMyPiJson => (),
            Format::DeepCodeJson => entry["type"] = json!("stdio"),
        }
        // Existing third-party policy (including disabled servers, tool
        // filters and approvals) must not silently be reset by a rerun.
        if self.format == Format::ClaudeJson || !servers.contains_key("emo") {
            servers.insert("emo".into(), entry);
        } else if let Some(previous) = servers.get("emo") {
            if self.format == Format::OhMyPiJson {
                let mut expected = entry;
                // OMP accepts an optional explicit stdio discriminator. Keep
                // accepting the minimal generated form, but also preserve a
                // valid existing `type: "stdio"` on reruns.
                if previous.get("type").and_then(Value::as_str) == Some("stdio") {
                    expected["type"] = json!("stdio");
                }
                if let Some(enabled) = previous.get("enabled") {
                    let enabled = enabled.as_bool().ok_or_else(|| {
                        anyhow!(
                            "existing oh-my-pi emo enabled policy is invalid; review it manually"
                        )
                    })?;
                    ensure!(
                        enabled || oh_my_pi_force_enabled,
                        "existing oh-my-pi emo entry is disabled; review it manually"
                    );
                    expected["enabled"] = json!(enabled);
                }
                ensure!(
                    *previous == expected,
                    "existing emo entry differs; review it manually"
                );
            } else {
                ensure!(
                    *previous == entry,
                    "existing emo entry differs; review it manually"
                );
            }
        }
        let mut bytes = serde_json::to_vec_pretty(&root)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}
