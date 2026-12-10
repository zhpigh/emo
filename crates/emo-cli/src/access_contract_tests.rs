//! Offline contract regression tests. The actual clap parser and MCP schema
//! declarations are the oracle, not a union of scraped source-code names.
use super::*;
use serde_json::{Value, json};

// The release schema intentionally has ONE draft-07 assertion: JSON equality
// to its const. It validates the unexpanded template, never native config.
fn schema_accepts(value: &Value, schema: &Value) -> bool {
    schema["$schema"] == "http://json-schema.org/draft-07/schema#"
        && schema.get("const") == Some(value)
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
        || capabilities["personal_wechat"]["opt_in_detection_only"] != false
        || capabilities["personal_wechat"]["paused_operations"]
            != json!(["list", "read", "group", "media"])
        || capabilities["wecom_is_separate"] != true
    {
        return Err("wechat iLink policy");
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
        let configured_home = manifest["mcp_server"]["env"]["EMO_HOME"]
            .as_str()
            .ok_or("MCP home")?;
        if argv.get(1..3) != Some(["--home", configured_home].as_slice()) {
            return Err("CLI home binding");
        }
        argv[2] = "/fixture/configured-home";
        if entry["id"] == "send" {
            if argv.get(5) != Some(&"<feishu|dingtalk|qq|wecom>") {
                return Err("portable send channels");
            }
            argv[5] = "wecom";
        }
        let cli = Cli::try_parse_from(argv).map_err(|_| "CLI parser")?;
        if cli.home.as_deref() != Some(std::path::Path::new("/fixture/configured-home")) {
            return Err("parsed CLI home");
        }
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
fn exported_schema_validates_only_the_unexpanded_release_template() {
    let template: Value = serde_json::from_str(setup::ACCESS_MANIFEST).unwrap();
    let schema: Value = serde_json::from_str(setup::ACCESS_SCHEMA).unwrap();
    assert!(schema_accepts(&template, &schema));
    for (pointer, replacement) in [
        ("/mcp_server/command", json!("/fixture/bin/emo-mcp")),
        ("/mcp_server/env/EMO_HOME", json!("/fixture/home")),
        ("/capabilities/mcp_tools/send_message", json!({})),
        ("/commands/2/argv/1", json!("--unused")),
    ] {
        let mut adapted = template.clone();
        *adapted.pointer_mut(pointer).unwrap() = replacement;
        assert!(!schema_accepts(&adapted, &schema), "accepted {pointer}");
    }
}

#[test]
fn reviewer_negative_controls_are_rejected() {
    let source: Value = serde_json::from_str(setup::ACCESS_MANIFEST).unwrap();
    let mut changed = source.clone();
    changed["commands"][2]["argv"][8] = json!("--unknown-flag");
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
    assert!(check_manifest(&changed).is_err());
    let mut changed = source.clone();
    changed["capabilities"]["personal_wechat"]["paused_operations"] = json!([]);
    assert!(check_manifest(&changed).is_err());
    let mut changed = source.clone();
    changed["capabilities"]["personal_wechat"]["opt_in_detection_only"] = json!(true);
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
