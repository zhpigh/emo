use std::{collections::BTreeSet, fs, path::Path};

use emo_harness::{ADAPTERS, Format, InstallContext, McpServerSpec};
use serde_json::{Value, json};
use yaml_edit::yaml_eq;

const CONTINUE_YAML_BEFORE: &str = r#"# keep this user comment
name: fixture-project
version: 1.0.0
schema: v1
mcpServers:
  - name: other
    command: other
"#;

fn fixture_spec() -> McpServerSpec<'static> {
    McpServerSpec {
        command: Path::new("/fixture/bin/emo-mcp"),
        emo_home: Path::new("/fixture/data dir"),
    }
}

fn fixture_file(fixture: &Value) -> &str {
    if cfg!(target_os = "linux") {
        fixture["file_linux"]
            .as_str()
            .unwrap_or_else(|| fixture["file"].as_str().unwrap())
    } else {
        fixture["file"].as_str().unwrap()
    }
}

fn fixture_before(fixture: &Value) -> String {
    if fixture["yaml"] == true {
        return CONTINUE_YAML_BEFORE.into();
    }
    match fixture["container"].as_str() {
        Some("servers") => r#"{"theme":"dark","servers":{"other":{"command":"other"}}}"#.into(),
        Some("amp.mcpServers") => {
            r#"{"theme":"dark","amp.mcpServers":{"other":{"command":"other"}}}"#.into()
        }
        Some("mcp.servers") => {
            r#"{"theme":"dark","mcp":{"servers":{"other":{"command":"other"}}}}"#.into()
        }
        Some("context_servers") => {
            r#"{"theme":"dark","context_servers":{"other":{"command":"other"}}}"#.into()
        }
        _ => r#"{"theme":"dark","mcpServers":{"other":{"command":"other"}}}"#.into(),
    }
}

fn server_entry<'a>(root: &'a Value, container: Option<&str>) -> &'a Value {
    match container {
        Some("servers") => &root["servers"]["emo"],
        Some("amp.mcpServers") => &root["amp.mcpServers"]["emo"],
        Some("mcp.servers") => &root["mcp"]["servers"]["emo"],
        Some("context_servers") => &root["context_servers"]["emo"],
        _ => &root["mcpServers"]["emo"],
    }
}

fn expected_entry(id: &str, extra: &Value) -> Value {
    match id {
        "opencode" => json!({
            "type": "local",
            "command": ["/fixture/bin/emo-mcp"],
            "environment": {"EMO_HOME": "/fixture/data dir"}
        }),
        _ => {
            let mut entry = json!({
                "command": "/fixture/bin/emo-mcp",
                "args": [],
                "env": {"EMO_HOME": "/fixture/data dir"}
            });
            entry
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            entry
        }
    }
}

#[test]
fn every_registered_adapter_has_a_local_install_contract() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/install.json")).unwrap();
    let root = tempfile::tempdir().unwrap();
    let ctx = InstallContext {
        user_home: root.path().to_owned(),
        ..InstallContext::default()
    };
    let mut ids = BTreeSet::new();
    for fixture in &fixtures {
        let id = fixture["id"].as_str().unwrap();
        assert!(ids.insert(id));
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let path = root.path().join(fixture_file(fixture));
        assert_eq!(adapter.config_path(&ctx), path);
        assert!(adapter.detect(&ctx).is_empty());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let toml = fixture["toml"] == true;
        let yaml = fixture["yaml"] == true;
        let before = if toml {
            "# keep\n[mcp_servers.other]\ncommand = 'other'\n".to_owned()
        } else {
            fixture_before(fixture)
        };
        fs::write(&path, &before).unwrap();
        assert!(!adapter.detect(&ctx).is_empty());
        let rendered =
            String::from_utf8(adapter.render(Some(&before), &fixture_spec()).unwrap()).unwrap();
        assert_eq!(
            adapter.render(Some(&rendered), &fixture_spec()).unwrap(),
            rendered.as_bytes()
        );
        if toml {
            let doc = rendered.parse::<toml_edit::DocumentMut>().unwrap();
            assert!(rendered.contains("# keep"));
            assert_eq!(
                doc["mcp_servers"]["other"]["command"].as_str(),
                Some("other")
            );
            let server = doc["mcp_servers"]["emo"].as_table().unwrap();
            assert_eq!(server.len(), 3);
            assert_eq!(server["command"].as_str(), Some("/fixture/bin/emo-mcp"));
            assert!(server["args"].as_array().unwrap().is_empty());
            assert_eq!(server["env"].as_table().unwrap().len(), 1);
            assert_eq!(
                server["env"]["EMO_HOME"].as_str(),
                Some("/fixture/data dir")
            );
            if id == "grok-build" {
                for conflict in [
                    "[mcp_servers.emo]\ncommand = 'shadow'\n",
                    "[mcp_servers.emo]\ncommand = '/fixture/bin/emo-mcp'\nargs = []\nenabled = false\n[mcp_servers.emo.env]\nEMO_HOME = '/fixture/data dir'\n",
                ] {
                    assert!(adapter.render(Some(conflict), &fixture_spec()).is_err());
                }
            }
        } else if yaml {
            assert!(rendered.contains("# keep this user comment"));
            assert!(rendered.contains("name: other"));
            assert!(rendered.contains("command: other"));
            let file = yaml_edit::YamlFile::parse(&rendered).to_result().unwrap();
            let root = file.document().unwrap().as_mapping().unwrap();
            assert!(yaml_eq(&root.get("name").unwrap(), &"fixture-project"));
            assert!(yaml_eq(&root.get("version").unwrap(), &"1.0.0"));
            assert!(yaml_eq(&root.get("schema").unwrap(), &"v1"));
            let servers = root.get_sequence("mcpServers").unwrap();
            let emo = servers
                .values()
                .find(|value| {
                    value
                        .as_mapping()
                        .and_then(|mapping| mapping.get("name"))
                        .is_some_and(|name| yaml_eq(&name, &"emo"))
                })
                .unwrap();
            let entry = emo.as_mapping().unwrap();
            assert!(yaml_eq(
                &entry.get("command").unwrap(),
                &"/fixture/bin/emo-mcp"
            ));
            assert!(entry.get_sequence("args").unwrap().is_empty());
            let env = entry.get_mapping("env").unwrap();
            assert!(yaml_eq(&env.get("EMO_HOME").unwrap(), &"/fixture/data dir"));
            let conflict = r#"name: fixture-project
version: 1.0.0
schema: v1
mcpServers:
  - name: emo
    command: shadow
"#;
            assert!(
                adapter.render(Some(conflict), &fixture_spec()).is_err(),
                "{id}"
            );
        } else {
            let mut expected: Value = serde_json::from_str(&before).unwrap();
            let container = fixture["container"].as_str();
            let entry = expected_entry(id, &fixture["extra"]);
            match container {
                Some("servers") => expected["servers"]["emo"] = entry,
                Some("amp.mcpServers") => expected["amp.mcpServers"]["emo"] = entry,
                Some("mcp.servers") => expected["mcp"]["servers"]["emo"] = entry,
                Some("context_servers") => expected["context_servers"]["emo"] = entry,
                _ => expected["mcpServers"]["emo"] = entry,
            }
            let actual: Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(actual, expected, "{id}");
            assert_eq!(
                server_entry(&actual, container),
                &expected_entry(id, &fixture["extra"])
            );
            if id != "claude-code" {
                let conflict = match container {
                    Some("servers") => r#"{"servers":{"emo":{"disabled":true}}}"#,
                    Some("amp.mcpServers") => r#"{"amp.mcpServers":{"emo":{"disabled":true}}}"#,
                    Some("mcp.servers") => r#"{"mcp":{"servers":{"emo":{"disabled":true}}}}"#,
                    Some("context_servers") => r#"{"context_servers":{"emo":{"disabled":true}}}"#,
                    _ => r#"{"mcpServers":{"emo":{"disabled":true}}}"#,
                };
                assert!(
                    adapter.render(Some(conflict), &fixture_spec()).is_err(),
                    "{id}"
                );
            }
        }
        let error = adapter
            .render(Some("invalid_config_canary = !"), &fixture_spec())
            .unwrap_err();
        assert!(!format!("{error:#}").contains("invalid_config_canary"));
    }
    assert_eq!(ids, ADAPTERS.iter().map(|a| a.id).collect());
}

#[test]
fn zed_defaults_to_the_official_user_settings_path_on_macos_and_linux() {
    let adapter = ADAPTERS.iter().find(|adapter| adapter.id == "zed").unwrap();
    let expected = ".config/zed/settings.json";
    assert_eq!(adapter.file, expected);
    assert_eq!(adapter.default_file(), expected);

    let root = tempfile::tempdir().unwrap();
    let ctx = InstallContext {
        user_home: root.path().to_owned(),
        ..InstallContext::default()
    };
    assert_eq!(adapter.config_path(&ctx), root.path().join(expected));
}

#[test]
fn batch_56_overrides_respect_the_official_config_scopes() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user");
    let mut ctx = InstallContext {
        user_home: user.clone(),
        ..InstallContext::default()
    };
    for (id, relative) in [
        ("codewhale", ".codewhale/mcp.json"),
        ("jcode", ".jcode/mcp.json"),
        ("deepcode", ".deepcode/deepcode_config.json"),
        ("oh-my-pi", ".omp/agent/mcp.json"),
        ("grok-build", ".grok/config.toml"),
    ] {
        let adapter = ADAPTERS.iter().find(|adapter| adapter.id == id).unwrap();
        assert_eq!(adapter.config_path(&ctx), user.join(relative), "{id}");
    }

    let codewhale_file = root.path().join("custom/codewhale.json");
    let deepcode_home = root.path().join("custom/deepcode");
    let pi_config = root.path().join("custom/pi-config");
    let grok_home = root.path().join("custom/grok");
    ctx.overrides = [
        ("CODEWHALE_MCP_CONFIG", codewhale_file.clone()),
        ("DEEPCODE_HOME", deepcode_home.clone()),
        ("PI_CONFIG_DIR", pi_config.clone()),
        ("GROK_HOME", grok_home.clone()),
    ]
    .into();
    for (id, expected) in [
        ("codewhale", codewhale_file),
        ("deepcode", deepcode_home.join("deepcode_config.json")),
        ("oh-my-pi", pi_config.join("agent/mcp.json")),
        ("grok-build", grok_home.join("config.toml")),
    ] {
        let adapter = ADAPTERS.iter().find(|adapter| adapter.id == id).unwrap();
        assert_eq!(adapter.config_path(&ctx), expected, "{id}");
        assert_eq!(
            adapter.detect(&ctx),
            ["official location override set"],
            "{id}"
        );
    }
}

#[test]
fn adapters_expose_plugin_v1_metadata_without_granting_extra_capabilities() {
    for adapter in ADAPTERS {
        assert_eq!(adapter.adapter_version, "0.1.0", "{}", adapter.id);
        assert_eq!(adapter.api_version, 1, "{}", adapter.id);
        assert_eq!(adapter.protocol_version, 1, "{}", adapter.id);
        assert_eq!(adapter.core_min_version, "0.1.0", "{}", adapter.id);
        assert_eq!(adapter.core_max_version, "0.1.0", "{}", adapter.id);
        assert_eq!(adapter.capabilities, ["harness.plan"], "{}", adapter.id);
        assert!(!adapter.verification.is_empty(), "{}", adapter.id);
    }
}

#[test]
fn ambiguous_or_jsonc_only_installation_evidence_is_not_detected() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let mut ctx = InstallContext {
        user_home: root.path().to_owned(),
        path_entries: vec![bin.clone()],
        ..Default::default()
    };
    for id in [
        "kimi-code-cli",
        "openhands-cli",
        "amp",
        "opencode",
        "continue",
        "roo-code",
    ] {
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let exe = bin.join(adapter.binary);
        use std::os::unix::fs::PermissionsExt;
        fs::write(&exe, b"").unwrap();
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(adapter.detect(&ctx).is_empty(), "{id}");
    }
    for (id, var, expected) in [
        ("gemini-cli", "GEMINI_CLI_HOME", ".gemini/settings.json"),
        ("cline", "CLINE_MCP_SETTINGS_PATH", "custom-cline.json"),
        ("kimi-code-cli", "KIMI_CODE_HOME", "mcp.json"),
        ("cursor", "EMO_CURSOR_MCP_PATH", "custom/mcp.json"),
        ("opencode", "EMO_OPENCODE_CONFIG_DIR", "opencode.json"),
    ] {
        let custom = root.path().join("custom").join(id);
        let override_value = if id == "cline" {
            custom.join("custom-cline.json")
        } else if id == "cursor" {
            custom.join("custom/mcp.json")
        } else {
            custom.clone()
        };
        ctx.overrides.insert(var, override_value);
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        assert_eq!(adapter.config_path(&ctx), custom.join(expected));
        assert_eq!(adapter.detect(&ctx), ["official location override set"]);
    }
    for (id, var, relative, before) in [
        (
            "continue",
            "EMO_CONTINUE_CONFIG_PATH",
            "continue/config.yaml",
            CONTINUE_YAML_BEFORE,
        ),
        ("zed", "EMO_ZED_SETTINGS_PATH", "zed/settings.json", "{}"),
        (
            "devin-local",
            "EMO_DEVIN_MCP_PATH",
            "devin-local/mcp_config.json",
            "{}",
        ),
        (
            "roo-code",
            "EMO_ROO_MCP_SETTINGS_PATH",
            "roo-code/mcp_settings.json",
            "{}",
        ),
    ] {
        let path = root.path().join("custom").join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, before).unwrap();
        ctx.overrides.insert(var, path.clone());
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        assert_eq!(adapter.config_path(&ctx), path);
        assert_eq!(adapter.detect(&ctx), ["official location override set"]);
    }
}

#[test]
fn jsonc_ambiguity_is_checked_against_the_effective_config_path() {
    let isolated = tempfile::tempdir().unwrap();
    let custom = isolated.path().join("custom");
    let ctx = InstallContext {
        user_home: isolated.path().join("default-home"),
        overrides: [("EMO_OPENCODE_CONFIG_DIR", custom.clone())].into(),
        ..Default::default()
    };
    let opencode = ADAPTERS.iter().find(|a| a.id == "opencode").unwrap();
    assert!(!opencode.has_ambiguous_jsonc(&ctx));
    fs::create_dir_all(&custom).unwrap();
    let json = custom.join("opencode.json");
    let jsonc = custom.join("opencode.jsonc");
    fs::write(&json, b"{}").unwrap();
    fs::write(&jsonc, b"{}").unwrap();
    assert!(opencode.has_ambiguous_jsonc(&ctx));
    assert_eq!(opencode.detect(&ctx), ["official location override set"]);

    for id in ["amp", "opencode"] {
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let isolated = tempfile::tempdir().unwrap();
        let ctx = InstallContext {
            user_home: isolated.path().to_owned(),
            ..Default::default()
        };
        let path = adapter.config_path(&ctx);
        assert!(!adapter.has_ambiguous_jsonc(&ctx));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path.with_extension("jsonc"), b"{}").unwrap();
        assert!(adapter.detect(&ctx).is_empty(), "{id}");
        assert!(!adapter.has_ambiguous_jsonc(&ctx), "{id}");
        fs::write(&path, b"{}").unwrap();
        assert!(adapter.has_ambiguous_jsonc(&ctx), "{id}");
    }
}

#[test]
fn batch_51_52_56_packaging_descriptors_match_registry_metadata_and_closed_contract() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/install.json")).unwrap();
    let fields: BTreeSet<&str> = [
        "manifest_version",
        "id",
        "display_name",
        "version",
        "plugin_type",
        "api_version",
        "protocol_version",
        "core_compatibility",
        "entrypoint",
        "integrity",
        "permissions",
        "config_schema",
        "lifecycle",
    ]
    .into_iter()
    .collect();
    for (id, descriptor_json) in [
        (
            "cursor",
            include_str!("../../../packaging/harness-adapters/cursor/plugin.json.in"),
        ),
        (
            "junie-cli",
            include_str!("../../../packaging/harness-adapters/junie-cli/plugin.json.in"),
        ),
        (
            "factory-droid",
            include_str!("../../../packaging/harness-adapters/factory-droid/plugin.json.in"),
        ),
        (
            "amp",
            include_str!("../../../packaging/harness-adapters/amp/plugin.json.in"),
        ),
        (
            "opencode",
            include_str!("../../../packaging/harness-adapters/opencode/plugin.json.in"),
        ),
        (
            "continue",
            include_str!("../../../packaging/harness-adapters/continue/plugin.json.in"),
        ),
        (
            "zed",
            include_str!("../../../packaging/harness-adapters/zed/plugin.json.in"),
        ),
        (
            "devin-local",
            include_str!("../../../packaging/harness-adapters/devin-local/plugin.json.in"),
        ),
        (
            "roo-code",
            include_str!("../../../packaging/harness-adapters/roo-code/plugin.json.in"),
        ),
        (
            "codewhale",
            include_str!("../../../packaging/harness-adapters/codewhale/plugin.json.in"),
        ),
        (
            "jcode",
            include_str!("../../../packaging/harness-adapters/jcode/plugin.json.in"),
        ),
        (
            "deepcode",
            include_str!("../../../packaging/harness-adapters/deepcode/plugin.json.in"),
        ),
        (
            "oh-my-pi",
            include_str!("../../../packaging/harness-adapters/oh-my-pi/plugin.json.in"),
        ),
        (
            "grok-build",
            include_str!("../../../packaging/harness-adapters/grok-build/plugin.json.in"),
        ),
    ] {
        let descriptor: Value = serde_json::from_str(descriptor_json).unwrap();
        let object = descriptor.as_object().unwrap();
        assert_eq!(
            object.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            fields,
            "{id}"
        );
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        assert_eq!(descriptor["manifest_version"], 1, "{id}");
        assert_eq!(descriptor["id"], id, "{id}");
        assert_eq!(descriptor["display_name"], adapter.label, "{id}");
        assert_eq!(descriptor["version"], adapter.adapter_version, "{id}");
        assert_eq!(descriptor["plugin_type"], "harness", "{id}");
        assert_eq!(descriptor["api_version"], adapter.api_version, "{id}");
        assert_eq!(
            descriptor["protocol_version"], adapter.protocol_version,
            "{id}"
        );
        assert_eq!(
            descriptor["core_compatibility"],
            json!({
                "min_core_version": adapter.core_min_version,
                "max_core_version": adapter.core_max_version
            }),
            "{id}"
        );
        assert_eq!(
            descriptor["entrypoint"],
            format!("bin/emo-plugin-{id}"),
            "{id}"
        );
        assert_eq!(descriptor["integrity"]["sha256"], "@SHA256@", "{id}");
        assert_eq!(
            descriptor["permissions"],
            json!({
                "network_domains": [],
                "credential_variables": [],
                "environment_variables": [],
                "capabilities": ["harness.plan"],
                "attachments": false
            }),
            "{id}"
        );
        assert_eq!(
            descriptor["config_schema"],
            json!({"type": "object", "additionalProperties": false, "properties": {}}),
            "{id}"
        );
        assert_eq!(
            descriptor["lifecycle"],
            json!({
                "startup": "on_demand",
                "shutdown": "graceful_then_terminate",
                "request_timeout_ms": 5000,
                "max_in_flight": 1,
                "crash_policy": "bounded_restart"
            }),
            "{id}"
        );
        assert_eq!(fixtures.iter().filter(|f| f["id"] == id).count(), 1, "{id}");
    }
}

#[test]
fn duplicate_json_keys_are_rejected_at_every_depth() {
    for id in [
        "cursor",
        "zed",
        "devin-local",
        "roo-code",
        "codewhale",
        "jcode",
        "deepcode",
        "oh-my-pi",
    ] {
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let container = if id == "zed" {
            "context_servers"
        } else if id == "codewhale" {
            "servers"
        } else {
            "mcpServers"
        };
        for template in [
            r#"{"CONTAINER":{"other":{"command":"first"}},"CONTAINER":{"emo":{"command":"second"}}}"#,
            r#"{"CONTAINER":{"other":{"command":"first","command":"second"}}}"#,
            r#"{"CONTAINER":{"other":[{"command":"first","command":"second"}]}}"#,
            r#"{"theme":{"mode":"dark","mode":"light"},"CONTAINER":{}}"#,
            r#"{"theme":"dark","theme":"light"}"#,
        ] {
            let input = template.replace("CONTAINER", container);
            let error = adapter.render(Some(&input), &fixture_spec()).unwrap_err();
            let message = format!("{error:#}");
            assert_eq!(message, "invalid JSON", "{id}");
            assert!(!message.contains("first"));
            assert!(!message.contains("second"));
        }
    }
}

#[test]
fn continue_yaml_rejects_duplicate_keys_and_requires_its_metadata() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "continue").unwrap();
    for input in [
        "name: first\nname: second\nversion: 1.0.0\nschema: v1\n",
        "name: first\n\"name\": second\nversion: 1.0.0\nschema: v1\n",
        "name: fixture\nversion: 1.0.0\nschema: v1\nmcpServers: []\nmcpServers: []\n",
        "name: fixture\nversion: 1.0.0\nschema: v1\ntheme: {mode: dark, mode: light}\n",
        "name: fixture\nversion: 1.0.0\nschema: v1\nmcpServers:\n  - name: other\n    command: first\n    command: second\n",
    ] {
        let error = adapter.render(Some(input), &fixture_spec()).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("invalid YAML"), "{message}");
        assert!(!message.contains("first"));
        assert!(!message.contains("second"));
    }
    for input in [
        "version: 1.0.0\nschema: v1\n",
        "name: fixture\nschema: v1\n",
        "name: fixture\nversion: 1.0.0\nschema: v2\n",
        "name: fixture\nversion: 1.0.0\nschema: v1\n---\nname: second\n",
        "name: 123\nversion: 1.0.0\nschema: v1\n",
        "name: fixture\nversion: 1.0\nschema: v1\n",
        "name: \"\"\nversion: 1.0.0\nschema: v1\n",
        "name: fixture\nversion: ''\nschema: v1\n",
    ] {
        assert!(
            adapter.render(Some(input), &fixture_spec()).is_err(),
            "{input}"
        );
    }
    let error = adapter.render(None, &fixture_spec()).unwrap_err();
    assert!(format!("{error:#}").contains("must already exist"));
}

#[test]
fn batch_56_renderers_fail_closed_on_policy_conflicts() {
    let codewhale = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "codewhale")
        .unwrap();
    for input in [
        r#"{"mcpServers":{"other":{"command":"secret-canary"}}}"#,
        r#"{"servers":[]}"#,
    ] {
        let error = codewhale.render(Some(input), &fixture_spec()).unwrap_err();
        let message = format!("{error:#}");
        assert!(!message.contains("secret-canary"), "{message}");
    }

    let oh_my_pi = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "oh-my-pi")
        .unwrap();
    for input in [
        r#"{"disabledServers":["emo"]}"#,
        r#"{"enabledServers":["other"]}"#,
        r#"{"disabledServers":"emo"}"#,
        r#"{"enabledServers":[1]}"#,
    ] {
        assert!(
            oh_my_pi.render(Some(input), &fixture_spec()).is_err(),
            "{input}"
        );
    }

    let grok = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "grok-build")
        .unwrap();
    let policy = r#"# keep policy comment
[mcp_servers.emo]
command = '/fixture/bin/emo-mcp'
args = []
enabled = true
startup_timeout_sec = 45
[mcp_servers.emo.env]
EMO_HOME = '/fixture/data dir'
"#;
    let rendered = String::from_utf8(grok.render(Some(policy), &fixture_spec()).unwrap()).unwrap();
    assert!(rendered.contains("# keep policy comment"));
    assert!(rendered.contains("startup_timeout_sec = 45"));
    let conflict = policy.replace("startup_timeout_sec = 45", "unknown_policy = true");
    assert!(grok.render(Some(&conflict), &fixture_spec()).is_err());
}

#[test]
fn new_adapter_renderers_use_the_official_server_containers_and_shapes() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!("fixtures/install.json")).unwrap();
    for id in [
        "cursor",
        "junie-cli",
        "factory-droid",
        "amp",
        "opencode",
        "zed",
        "devin-local",
        "roo-code",
        "codewhale",
        "jcode",
        "deepcode",
        "oh-my-pi",
    ] {
        let fixture = fixtures.iter().find(|f| f["id"] == id).unwrap();
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let output = adapter.render(None, &fixture_spec()).unwrap();
        let value: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            server_entry(&value, fixture["container"].as_str()),
            &expected_entry(id, &fixture["extra"]),
            "{id}"
        );
    }
    let continue_adapter = ADAPTERS.iter().find(|a| a.id == "continue").unwrap();
    let output = continue_adapter
        .render(Some(CONTINUE_YAML_BEFORE), &fixture_spec())
        .unwrap();
    assert!(String::from_utf8_lossy(&output).contains("name: emo"));
    for (id, format) in [
        ("continue", Format::ContinueYaml),
        ("zed", Format::ZedJson),
        ("devin-local", Format::DevinJson),
        ("roo-code", Format::RooJson),
        ("codewhale", Format::CodewhaleJson),
        ("jcode", Format::JcodeJson),
        ("deepcode", Format::DeepCodeJson),
        ("oh-my-pi", Format::OhMyPiJson),
        ("grok-build", Format::GrokToml),
    ] {
        assert_eq!(ADAPTERS.iter().find(|a| a.id == id).unwrap().format, format);
    }
    assert_eq!(
        ADAPTERS.iter().find(|a| a.id == "opencode").unwrap().format,
        Format::OpenCodeJson
    );
}
