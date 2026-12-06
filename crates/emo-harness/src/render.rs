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

/// Parse the JSONC syntax documented by CodeBuddy while retaining the same
/// duplicate-key checks as strict JSON. Comments are replaced with whitespace,
/// not interpreted, so comment markers inside strings remain ordinary data.
pub fn parse_jsonc(existing: &str) -> Result<Value> {
    parse_strict_json(&sanitized_jsonc(existing)?)
}

/// Replace comments and trailing commas with whitespace while preserving byte
/// offsets, so a validated JSONC document can also be edited losslessly.
fn sanitized_jsonc(existing: &str) -> Result<String> {
    let bytes = existing.as_bytes();
    let mut output = bytes.to_vec();
    let mut index = 0;
    let mut in_string = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            index += 1;
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            output[index] = b' ';
            output[index + 1] = b' ';
            index += 2;
            while index < bytes.len() && bytes[index] != b'\n' {
                output[index] = b' ';
                index += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            output[index] = b' ';
            output[index + 1] = b' ';
            index += 2;
            let mut closed = false;
            while index < bytes.len() {
                if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    output[index] = b' ';
                    output[index + 1] = b' ';
                    index += 2;
                    closed = true;
                    break;
                }
                if bytes[index] != b'\n' && bytes[index] != b'\r' {
                    output[index] = b' ';
                }
                index += 1;
            }
            if !closed {
                return Err(anyhow!("invalid JSON"));
            }
            continue;
        }
        index += 1;
    }
    let text = String::from_utf8(output).map_err(|_| anyhow!("invalid JSON"))?;

    // Remove only trailing commas after an actual value. A comma immediately
    // after an opening delimiter or another comma is still invalid JSONC.
    let bytes = text.as_bytes();
    let mut output = bytes.to_vec();
    let mut in_string = false;
    let mut escaped = false;
    let mut previous_significant: Option<u8> = None;
    index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            previous_significant = Some(byte);
            index += 1;
            continue;
        }
        if byte == b',' {
            let next = bytes[index + 1..]
                .iter()
                .copied()
                .find(|candidate| !candidate.is_ascii_whitespace());
            if matches!(next, Some(b'}' | b']'))
                && !matches!(previous_significant, None | Some(b'{' | b'[' | b',' | b':'))
            {
                output[index] = b' ';
            } else {
                previous_significant = Some(byte);
            }
        } else if !byte.is_ascii_whitespace() {
            previous_significant = Some(byte);
        }
        index += 1;
    }
    String::from_utf8(output).map_err(|_| anyhow!("invalid JSON"))
}

fn skip_json_space(bytes: &[u8], mut index: usize) -> usize {
    while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
    }
    index
}

fn skip_json_string(bytes: &[u8], mut index: usize) -> Result<usize> {
    if bytes.get(index) != Some(&b'"') {
        return Err(anyhow!("invalid JSON"));
    }
    index += 1;
    let mut escaped = false;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => escaped = !escaped,
            b'"' if !escaped => return Ok(index + 1),
            _ => escaped = false,
        }
        index += 1;
    }
    Err(anyhow!("invalid JSON"))
}

fn skip_json_value(bytes: &[u8], index: usize) -> Result<usize> {
    let mut index = skip_json_space(bytes, index);
    match bytes.get(index) {
        Some(b'"') => skip_json_string(bytes, index),
        Some(b'{' | b'[') => {
            let object = bytes[index] == b'{';
            let close = if object { b'}' } else { b']' };
            index += 1;
            index = skip_json_space(bytes, index);
            if bytes.get(index) == Some(&close) {
                return Ok(index + 1);
            }
            loop {
                if object {
                    index = skip_json_string(bytes, skip_json_space(bytes, index))?;
                    index = skip_json_space(bytes, index);
                    if bytes.get(index) != Some(&b':') {
                        return Err(anyhow!("invalid JSON"));
                    }
                    index += 1;
                }
                index = skip_json_value(bytes, index)?;
                index = skip_json_space(bytes, index);
                if bytes.get(index) == Some(&close) {
                    return Ok(index + 1);
                }
                if bytes.get(index) != Some(&b',') {
                    return Err(anyhow!("invalid JSON"));
                }
                index = skip_json_space(bytes, index + 1);
                if bytes.get(index) == Some(&close) {
                    return Ok(index + 1);
                }
            }
        }
        Some(_) => {
            let start = index;
            while index < bytes.len()
                && !bytes[index].is_ascii_whitespace()
                && !matches!(bytes[index], b',' | b'}' | b']')
            {
                index += 1;
            }
            if index == start {
                return Err(anyhow!("invalid JSON"));
            }
            Ok(index)
        }
        None => Err(anyhow!("invalid JSON")),
    }
}

/// Locate the root object's closing brace and a top-level property's value in
/// already-sanitized JSONC. The returned offsets index the original bytes too,
/// because comment removal preserves byte length.
fn root_json_property_range(
    existing: &str,
    property: &str,
) -> Result<(usize, Option<(usize, usize)>)> {
    let bytes = existing.as_bytes();
    let mut index = skip_json_space(bytes, 0);
    if bytes.get(index) != Some(&b'{') {
        return Err(anyhow!("config must be an object"));
    }
    index = skip_json_space(bytes, index + 1);
    let mut found = None;
    if bytes.get(index) == Some(&b'}') {
        return Ok((index, found));
    }
    loop {
        let key_start = skip_json_space(bytes, index);
        let key_end = skip_json_string(bytes, key_start)?;
        let key: String = serde_json::from_slice(&bytes[key_start..key_end])
            .map_err(|_| anyhow!("invalid JSON"))?;
        index = skip_json_space(bytes, key_end);
        if bytes.get(index) != Some(&b':') {
            return Err(anyhow!("invalid JSON"));
        }
        let value_start = skip_json_space(bytes, index + 1);
        let value_end = skip_json_value(bytes, value_start)?;
        if key == property {
            // Strict JSON duplicate checking reports this before editing. Keep
            // this guard so this helper is also safe if reused independently.
            if found.is_some() {
                return Err(anyhow!("invalid JSON"));
            }
            found = Some((value_start, value_end));
        }
        index = skip_json_space(bytes, value_end);
        if bytes.get(index) == Some(&b'}') {
            return Ok((index, found));
        }
        if bytes.get(index) != Some(&b',') {
            return Err(anyhow!("invalid JSON"));
        }
        index = skip_json_space(bytes, index + 1);
        if bytes.get(index) == Some(&b'}') {
            return Ok((index, found));
        }
    }
}

fn previous_jsonc_significant(existing: &str, close: usize) -> Option<u8> {
    let bytes = existing.as_bytes();
    let mut index = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut previous = None;
    while index < close {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            previous = Some(byte);
            index += 1;
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            index += 2;
            while index < close && !matches!(bytes[index], b'\n' | b'\r') {
                index += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index += 2;
            while index < close && !(bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/')) {
                index += 1;
            }
            index = (index + 2).min(close);
            continue;
        }
        if !byte.is_ascii_whitespace() {
            previous = Some(byte);
        }
        index += 1;
    }
    previous
}

fn object_insertion(existing: &str, close: usize, property: &str, value: &str) -> String {
    let line_start = existing[..close].rfind('\n').map_or(0, |index| index + 1);
    let indent = existing[line_start..close]
        .bytes()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count();
    let previous = previous_jsonc_significant(existing, close);
    let comma = if matches!(previous, Some(b',' | b'{')) {
        ""
    } else {
        ","
    };
    let mut output = String::with_capacity(existing.len() + property.len() + value.len() + 32);
    output.push_str(&existing[..close]);
    output.push_str(comma);
    output.push('\n');
    output.push_str(&" ".repeat(indent + 2));
    output.push_str(&serde_json::to_string(property).expect("static JSON key"));
    output.push_str(": ");
    output.push_str(value);
    output.push('\n');
    output.push_str(&" ".repeat(indent));
    output.push_str(&existing[close..]);
    output
}

/// CodeBuddy documents JSONC only inside `.mcp.json`; `.mcp.jsonc` is not an
/// alternate config target. Edit only the former and retain all of its bytes,
/// including comments and unrelated layout.
fn render_codebuddy_jsonc(existing: &str, command: &str, home: &str) -> Result<Vec<u8>> {
    let sanitized = sanitized_jsonc(existing)?;
    let root = parse_strict_json(&sanitized).map_err(|_| anyhow!("invalid JSON"))?;
    let root_object = root
        .as_object()
        .ok_or_else(|| anyhow!("config must be an object"))?;
    let entry = json!({
        "type": "stdio",
        "command": command,
        "args": [],
        "env": {"EMO_HOME": home}
    });
    let servers = match root_object.get("mcpServers") {
        None => {
            let (close, _) = root_json_property_range(&sanitized, "mcpServers")?;
            let value = json!({"mcpServers": {"emo": entry}})
                .get("mcpServers")
                .expect("constructed MCP container")
                .to_string();
            return Ok(object_insertion(existing, close, "mcpServers", &value).into_bytes());
        }
        Some(servers) => servers
            .as_object()
            .ok_or_else(|| anyhow!("mcpServers must be an object"))?,
    };
    if let Some(previous) = servers.get("emo") {
        ensure!(
            *previous == entry,
            "existing emo entry differs; review it manually"
        );
        return Ok(existing.as_bytes().to_vec());
    }
    let (_, Some((_, value_end))) = root_json_property_range(&sanitized, "mcpServers")? else {
        return Err(anyhow!("invalid JSON"));
    };
    let close = value_end
        .checked_sub(1)
        .ok_or_else(|| anyhow!("invalid JSON"))?;
    Ok(object_insertion(existing, close, "emo", &entry.to_string()).into_bytes())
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
    /// Merge a single local server into JSON/JSONC, lossless YAML or TOML.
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
        if self.format == Format::CodeBuddyJson {
            return render_codebuddy_jsonc(existing.unwrap_or("{}"), command, home);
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
