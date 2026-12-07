//! Offline contract regression tests. The actual clap parser and MCP schema
//! declarations are the oracle, not a union of scraped source-code names.
use super::*;
use serde_json::{Value, json};

fn schema_accepts(value: &Value, schema: &Value) -> bool {
    // Only the small set of draft-07 keywords used by the bundled schema.
    if let Some(expected) = schema.get("const") {
        return value == expected;
    }
    match schema["type"].as_str() {
        Some("object") => {
            let Some(object) = value.as_object() else {
                return false;
            };
            let properties = schema["properties"].as_object();
            let required = schema["required"].as_array();
            required.is_none_or(|keys| {
                keys.iter()
                    .all(|key| object.contains_key(key.as_str().unwrap()))
            }) && object
                .iter()
                .all(|(key, value)| match properties.and_then(|p| p.get(key)) {
                    Some(child) => schema_accepts(value, child),
                    None => schema["additionalProperties"] != false,
                })
        }
        Some("array") => {
            let Some(items) = value.as_array() else {
                return false;
            };
            items.len() >= schema["minItems"].as_u64().unwrap_or(0) as usize
                && (schema["uniqueItems"] != true
                    || items
                        .iter()
                        .enumerate()
                        .all(|(i, item)| !items[..i].contains(item)))
                && items
                    .iter()
                    .all(|item| schema_accepts(item, &schema["items"]))
        }
        Some("string") => value.as_str().is_some_and(|s| {
            s.len() >= schema["minLength"].as_u64().unwrap_or(0) as usize
                && (schema.get("pattern").is_none()
                    || (schema["pattern"] == "^EMO_[A-Z0-9_]+$"
                        && s.strip_prefix("EMO_").is_some_and(|name| {
                            !name.is_empty()
                                && name.bytes().all(|b| {
                                    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'
                                })
                        })))
        }),
        _ => false,
    }
}

fn strip_descriptions(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.remove("description");
            for child in fields.values_mut() {
                strip_descriptions(child);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(strip_descriptions),
        _ => {}
    }
}

fn check_manifest(manifest: &Value) -> Result<(), &'static str> {
    let schema: Value = serde_json::from_str(setup::ACCESS_SCHEMA).unwrap();
    if !schema_accepts(manifest, &schema) {
        return Err("manifest schema");
    }
    let capabilities = &manifest["capabilities"];
    let names = [
        "list_channels",
        "list_conversations",
        "read_messages",
        "send_message",
        "desktop_status",
    ];
    let mut expected = serde_json::Map::new();
    for tool in emo_mcp::tool_definitions() {
        let name = tool["name"].as_str().unwrap();
        if names.contains(&name) {
            let mut input = tool["inputSchema"].clone();
            strip_descriptions(&mut input);
            if expected.insert(name.to_owned(), input).is_some() {
                return Err("duplicate MCP tool");
            }
        }
    }
    if expected.len() != names.len() || capabilities["mcp_tools"] != Value::Object(expected) {
        return Err("MCP schemas");
    }
    if capabilities["catalog"] != "portable-v1-subset"
        || capabilities["personal_wechat"]["opt_in_detection_only"] != true
        || capabilities["personal_wechat"]["paused_operations"]
            != json!(["list", "read", "receive", "send"])
        || capabilities["wecom_is_separate"] != true
    {
        return Err("desktop policy");
    }
    let commands = manifest["commands"].as_array().ok_or("commands")?;
    let ids = ["setup", "doctor", "send", "recv", "desktop-status"];
    if !commands.iter().map(|c| c["id"].as_str()).eq(ids.map(Some))
        || capabilities["cli_commands"] != json!(ids)
    {
        return Err("CLI ids");
    }
    for entry in commands {
        let mut argv: Vec<&str> = entry["argv"]
            .as_array()
            .ok_or("argv")?
            .iter()
            .map(|arg| arg.as_str().ok_or("argv type"))
            .collect::<Result<_, _>>()?;
        if argv.first() != Some(&"<absolute path to emo>") {
            return Err("executable path");
        }
        if entry["id"] == "send" {
            if argv.get(3) != Some(&"<feishu|dingtalk|qq|wecom>") {
                return Err("portable send channels");
            }
            argv[3] = "wecom";
        }
        let cli = Cli::try_parse_from(argv).map_err(|_| "CLI parser")?;
        let authorized = entry["requires_explicit_authorization"] == true;
        let stdin = entry["stdin"].as_str();
        let valid = match (entry["id"].as_str(), cli.command) {
            (
                Some("setup"),
                Command::Setup {
                    dry_run: true,
                    config_only: false,
                    ..
                },
            ) => !authorized && stdin == Some("none"),
            (Some("doctor"), Command::Doctor { offline: true, .. }) => {
                !authorized && stdin == Some("none")
            }
            (Some("recv"), Command::Recv(args)) => {
                !authorized
                    && stdin == Some("none")
                    && cli.json
                    && args.ids_only
                    && args.conversation.is_some()
            }
            (Some("send"), Command::Send(args)) => {
                authorized
                    && stdin == Some("approved_utf8_text")
                    && args.text_stdin
                    && args.text.is_none()
                    && args.file.is_none()
                    && args.channel == "wecom"
                    && args.conversation_id.as_deref() == Some("<destination>")
            }
            (Some("desktop-status"), Command::DesktopStatus { connector }) => {
                !authorized && stdin == Some("none") && connector == "wechat"
            }
            _ => false,
        };
        if !valid {
            return Err("CLI semantics");
        }
    }
    let claims = manifest["invariants"].as_array().ok_or("invariants")?;
    if !claims.iter().any(|c| c.as_str().is_some_and(|s| s.contains("explicit user approval of the exact channel, destination, and text or intended file"))) { return Err("send approval"); }
    Ok(())
}

#[test]
fn portable_manifest_matches_parser_and_mcp_schemas() {
    let manifest: Value = serde_json::from_str(setup::ACCESS_MANIFEST).unwrap();
    assert_eq!(check_manifest(&manifest), Ok(()));
}

#[test]
fn reviewer_negative_controls_are_rejected() {
    let source: Value = serde_json::from_str(setup::ACCESS_MANIFEST).unwrap();
    let mut changed = source.clone();
    changed["commands"][2]["argv"][6] = json!("--unknown-flag");
    assert!(check_manifest(&changed).is_err());
    let mut changed = source.clone();
    changed["commands"][2]["requires_explicit_authorization"] = json!(false);
    assert!(check_manifest(&changed).is_err());
    let mut changed = source.clone();
    changed["capabilities"]["mcp_tools"] = json!(["doctor", "list_channels", "list_channels"]);
    assert!(check_manifest(&changed).is_err());
    let mut changed = source.clone();
    changed["capabilities"]["mcp_tools"]["read_messages"]["properties"]["limit"]["type"] =
        json!("string");
    assert_eq!(check_manifest(&changed), Err("MCP schemas"));
    let mut changed = source.clone();
    changed["capabilities"]["personal_wechat"]["paused_operations"] = json!([]);
    assert!(check_manifest(&changed).is_err());
    let mut changed = source.clone();
    changed["capabilities"]["personal_wechat"]["opt_in_detection_only"] = json!(false);
    assert!(check_manifest(&changed).is_err());
    let mut changed = source.clone();
    changed["invariants"][5] = json!("Personal WeChat opt-in enables read and send.");
    assert!(check_manifest(&changed).is_err());
    let mut changed = source.clone();
    changed["authority"] = json!("docs/missing.md");
    assert!(check_manifest(&changed).is_err());
    let mut changed = source;
    changed.as_object_mut().unwrap().remove("commands");
    assert!(check_manifest(&changed).is_err());
}
