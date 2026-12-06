use std::{collections::BTreeSet, fs, path::Path};

use emo_harness::{ADAPTERS, Format, InstallContext, McpServerSpec};
use serde_json::{Value, json};
use yaml_edit::{DocumentMergedExt, yaml_eq};

const CONTINUE_YAML_BEFORE: &str = r#"# keep this user comment
name: fixture-project
version: 1.0.0
schema: v1
mcpServers:
  - name: other
    command: other
"#;

const HERMES_YAML_BEFORE: &str = r#"# keep this user comment
model: fixture-model
mcp_servers:
  other:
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
        return if fixture["yaml_kind"] == "hermes" {
            HERMES_YAML_BEFORE.into()
        } else {
            CONTINUE_YAML_BEFORE.into()
        };
    }
    match fixture["container"].as_str() {
        Some("amp.mcpServers") => {
            r#"{"theme":"dark","amp.mcpServers":{"other":{"command":"other"}}}"#.into()
        }
        Some("mcp.servers") => {
            r#"{"theme":"dark","mcp":{"servers":{"other":{"command":"other"}}}}"#.into()
        }
        Some("mcp") => r#"{"theme":"dark","mcp":{"other":{"command":"other"}}}"#.into(),
        Some("context_servers") => {
            r#"{"theme":"dark","context_servers":{"other":{"command":"other"}}}"#.into()
        }
        _ => r#"{"theme":"dark","mcpServers":{"other":{"command":"other"}}}"#.into(),
    }
}

fn server_entry<'a>(root: &'a Value, container: Option<&str>) -> &'a Value {
    match container {
        Some("amp.mcpServers") => &root["amp.mcpServers"]["emo"],
        Some("mcp.servers") => &root["mcp"]["servers"]["emo"],
        Some("mcp") => &root["mcp"]["emo"],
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
        "kilocode" => json!({
            "type": "local",
            "command": ["/fixture/bin/emo-mcp"],
            "environment": {"EMO_HOME": "/fixture/data dir"},
            "enabled": true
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
        } else if yaml {
            assert!(rendered.contains("# keep this user comment"));
            assert!(rendered.contains("command: other"));
            let file = yaml_edit::YamlFile::parse(&rendered).to_result().unwrap();
            let root = file.document().unwrap().as_mapping().unwrap();
            if fixture["yaml_kind"] == "hermes" {
                assert!(yaml_eq(&root.get("model").unwrap(), &"fixture-model"));
                let servers = root.get_mapping("mcp_servers").unwrap();
                assert!(yaml_eq(
                    &servers
                        .get("other")
                        .unwrap()
                        .as_mapping()
                        .unwrap()
                        .get("command")
                        .unwrap(),
                    &"other"
                ));
                let emo = servers.get("emo").unwrap();
                let entry = emo.as_mapping().unwrap();
                assert!(yaml_eq(
                    &entry.get("command").unwrap(),
                    &"/fixture/bin/emo-mcp"
                ));
                assert!(entry.get_sequence("args").unwrap().is_empty());
                let env = entry.get_mapping("env").unwrap();
                assert!(yaml_eq(&env.get("EMO_HOME").unwrap(), &"/fixture/data dir"));
                assert!(entry.get("lazy").is_none());
                let conflict = r#"model: fixture-model
mcp_servers:
  emo:
    command: shadow
"#;
                assert!(
                    adapter.render(Some(conflict), &fixture_spec()).is_err(),
                    "{id}"
                );
            } else {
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
            }
        } else {
            let mut expected: Value = serde_json::from_str(&before).unwrap();
            let container = fixture["container"].as_str();
            let entry = expected_entry(id, &fixture["extra"]);
            match container {
                Some("amp.mcpServers") => expected["amp.mcpServers"]["emo"] = entry,
                Some("mcp.servers") => expected["mcp"]["servers"]["emo"] = entry,
                Some("mcp") => expected["mcp"]["emo"] = entry,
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
                    Some("amp.mcpServers") => r#"{"amp.mcpServers":{"emo":{"disabled":true}}}"#,
                    Some("mcp.servers") => r#"{"mcp":{"servers":{"emo":{"disabled":true}}}}"#,
                    Some("mcp") => r#"{"mcp":{"emo":{"disabled":true}}}"#,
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
        "github-copilot-cli",
        "amazon-q-developer-cli",
        "kilocode",
        "openclaw",
        "hermes-agent",
    ] {
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let exe = bin.join(adapter.binary);
        use std::os::unix::fs::PermissionsExt;
        fs::write(&exe, b"").unwrap();
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(adapter.detect(&ctx).is_empty(), "{id}");
    }
    for id in [
        "github-copilot-cli",
        "amazon-q-developer-cli",
        "kilocode",
        "openclaw",
        "hermes-agent",
    ] {
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let default_path = adapter.config_path(&ctx);
        fs::create_dir_all(default_path.parent().unwrap()).unwrap();
        assert!(adapter.detect(&ctx).is_empty(), "{id} directory-only");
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
fn batch_53_exact_file_overrides_are_sufficient_detection_evidence() {
    for (id, var, filename) in [
        ("github-copilot-cli", "EMO_COPILOT_MCP_PATH", "copilot.json"),
        (
            "amazon-q-developer-cli",
            "EMO_AMAZON_Q_MCP_PATH",
            "amazon-q.json",
        ),
        ("kilocode", "EMO_KILO_CONFIG_PATH", "kilo.json"),
        ("openclaw", "EMO_OPENCLAW_CONFIG_PATH", "openclaw.json"),
        ("hermes-agent", "EMO_HERMES_CONFIG_PATH", "hermes.yaml"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("custom").join(filename);
        let ctx = InstallContext {
            user_home: root.path().join("default-home"),
            overrides: [(var, path.clone())].into(),
            ..Default::default()
        };
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        assert_eq!(adapter.config_path(&ctx), path, "{id}");
        assert_eq!(
            adapter.detect(&ctx),
            ["official location override set"],
            "{id}"
        );
        assert!(adapter.render(None, &fixture_spec()).is_ok(), "{id}");
        assert!(!path.exists(), "rendering must not write the override file");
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
    assert!(opencode.ambiguous_config_files(&ctx).is_empty());
    fs::create_dir_all(&custom).unwrap();
    assert!(
        opencode.ambiguous_config_files(&ctx).is_empty(),
        "an empty override directory must remain eligible for opencode.json"
    );
    let json = custom.join("opencode.json");
    let jsonc = custom.join("opencode.jsonc");
    fs::write(&jsonc, b"{}").unwrap();
    assert_eq!(
        opencode.ambiguous_config_files(&ctx),
        std::slice::from_ref(&jsonc),
        "an override must not create opencode.json beside an existing JSONC config"
    );
    assert_eq!(opencode.detect(&ctx), ["official location override set"]);
    assert!(!json.exists());
    fs::write(&json, b"{}").unwrap();
    assert_eq!(opencode.ambiguous_config_files(&ctx), [jsonc]);
    assert_eq!(opencode.detect(&ctx), ["official location override set"]);

    for id in ["amp", "opencode"] {
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let isolated = tempfile::tempdir().unwrap();
        let ctx = InstallContext {
            user_home: isolated.path().to_owned(),
            ..Default::default()
        };
        let path = adapter.config_path(&ctx);
        assert!(adapter.ambiguous_config_files(&ctx).is_empty());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path.with_extension("jsonc"), b"{}").unwrap();
        assert!(adapter.detect(&ctx).is_empty(), "{id}");
        assert!(adapter.ambiguous_config_files(&ctx).is_empty(), "{id}");
        fs::write(&path, b"{}").unwrap();
        assert_eq!(
            adapter.ambiguous_config_files(&ctx),
            [path.with_extension("jsonc")]
        );
    }
}

#[test]
fn kilo_rejects_every_coexisting_documented_global_filename() {
    let isolated = tempfile::tempdir().unwrap();
    let ctx = InstallContext {
        user_home: isolated.path().to_owned(),
        ..Default::default()
    };
    let kilo = ADAPTERS.iter().find(|a| a.id == "kilocode").unwrap();
    let target = kilo.config_path(&ctx);
    let directory = target.parent().unwrap().to_owned();
    fs::create_dir_all(&directory).unwrap();
    fs::write(&target, b"{}").unwrap();

    for alternate in [
        "kilo.jsonc",
        "config.json",
        "opencode.json",
        "opencode.jsonc",
    ] {
        let path = directory.join(alternate);
        fs::write(&path, b"{}").unwrap();
        assert_eq!(
            kilo.ambiguous_config_files(&ctx),
            std::slice::from_ref(&path),
            "{alternate}"
        );
        fs::remove_file(path).unwrap();
    }

    let config_json = directory.join("config.json");
    let jsonc = directory.join("kilo.jsonc");
    fs::write(&config_json, b"{}").unwrap();
    fs::write(&jsonc, b"{}").unwrap();
    assert_eq!(
        kilo.ambiguous_config_files(&ctx),
        [jsonc, config_json],
        "all coexisting alternates must be reported"
    );
}

#[test]
fn kilo_alternate_only_defaults_are_not_detected_or_ambiguous() {
    for alternate in [
        "kilo.jsonc",
        "config.json",
        "opencode.json",
        "opencode.jsonc",
    ] {
        let isolated = tempfile::tempdir().unwrap();
        let ctx = InstallContext {
            user_home: isolated.path().to_owned(),
            ..Default::default()
        };
        let kilo = ADAPTERS.iter().find(|a| a.id == "kilocode").unwrap();
        let target = kilo.config_path(&ctx);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target.parent().unwrap().join(alternate), b"{}").unwrap();
        assert!(kilo.detect(&ctx).is_empty(), "{alternate}");
        assert!(kilo.ambiguous_config_files(&ctx).is_empty(), "{alternate}");
    }
}

#[test]
fn kilo_exact_override_cannot_create_a_second_active_global_filename() {
    let isolated = tempfile::tempdir().unwrap();
    let directory = isolated.path().join("kilo");
    fs::create_dir_all(&directory).unwrap();
    let target = directory.join("kilo.json");
    let alternate = directory.join("config.json");
    fs::write(&alternate, b"{}").unwrap();
    let ctx = InstallContext {
        user_home: isolated.path().join("default-home"),
        overrides: [("EMO_KILO_CONFIG_PATH", target.clone())].into(),
        ..Default::default()
    };
    let kilo = ADAPTERS.iter().find(|a| a.id == "kilocode").unwrap();
    assert_eq!(kilo.detect(&ctx), ["official location override set"]);
    assert_eq!(kilo.ambiguous_config_files(&ctx), [alternate]);
    assert!(!target.exists());
}

#[test]
fn amazon_q_requires_an_existing_mcp_file_or_exact_override() {
    let isolated = tempfile::tempdir().unwrap();
    let bin = isolated.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let q = bin.join("q");
    fs::write(&q, b"").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&q, fs::Permissions::from_mode(0o700)).unwrap();
    let mut ctx = InstallContext {
        user_home: isolated.path().to_owned(),
        path_entries: vec![bin],
        ..Default::default()
    };
    let amazon_q = ADAPTERS
        .iter()
        .find(|a| a.id == "amazon-q-developer-cli")
        .unwrap();
    let target = amazon_q.config_path(&ctx);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    assert!(
        amazon_q.detect(&ctx).is_empty(),
        "directory and q binary are insufficient"
    );

    fs::write(&target, b"{}").unwrap();
    assert_eq!(amazon_q.detect(&ctx), ["user config present"]);
    fs::remove_file(&target).unwrap();

    let override_path = isolated.path().join("custom/amazon-q.json");
    ctx.overrides.insert("EMO_AMAZON_Q_MCP_PATH", override_path);
    assert_eq!(amazon_q.detect(&ctx), ["official location override set"]);
}

#[test]
fn batch_51_52_53_packaging_descriptors_match_registry_metadata_and_closed_contract() {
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
            "github-copilot-cli",
            include_str!("../../../packaging/harness-adapters/github-copilot-cli/plugin.json.in"),
        ),
        (
            "amazon-q-developer-cli",
            include_str!(
                "../../../packaging/harness-adapters/amazon-q-developer-cli/plugin.json.in"
            ),
        ),
        (
            "kilocode",
            include_str!("../../../packaging/harness-adapters/kilocode/plugin.json.in"),
        ),
        (
            "openclaw",
            include_str!("../../../packaging/harness-adapters/openclaw/plugin.json.in"),
        ),
        (
            "hermes-agent",
            include_str!("../../../packaging/harness-adapters/hermes-agent/plugin.json.in"),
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
        "github-copilot-cli",
        "amazon-q-developer-cli",
        "kilocode",
        "openclaw",
    ] {
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let container = if id == "zed" {
            "context_servers"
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
fn batch_53_nested_json_duplicate_keys_are_rejected() {
    for (id, input) in [
        (
            "kilocode",
            r#"{"mcp":{"other":{"command":"first"}},"mcp":{"emo":{"command":"second"}}}"#,
        ),
        (
            "openclaw",
            r#"{"mcp":{"servers":{"other":{"command":"first"}},"servers":{"emo":{"command":"second"}}}}"#,
        ),
    ] {
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let error = adapter.render(Some(input), &fixture_spec()).unwrap_err();
        assert_eq!(format!("{error:#}"), "invalid JSON", "{id}");
    }
}

#[test]
fn openclaw_json_include_ambiguity_fails_closed_and_no_include_updates_normally() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "openclaw").unwrap();
    for input in [
        r#"{"$include":"./root.json","mcp":{"servers":{"other":{"command":"other"}}}}"#,
        r#"{"mcp":{"$include":"./mcp.json","servers":{"other":{"command":"other"}}}}"#,
        r#"{"mcp":{"servers":{"$include":"./servers.json","other":{"command":"other"}}}}"#,
    ] {
        let error = adapter.render(Some(input), &fixture_spec()).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("$include"), "{message}");
        assert!(
            message.contains("effective server configuration"),
            "{message}"
        );
        assert!(!message.contains("root.json"), "{message}");
        assert!(!message.contains("mcp.json"), "{message}");
        assert!(!message.contains("servers.json"), "{message}");
        assert!(!message.contains("other"), "{message}");
    }

    let input = r#"{"theme":"dark","mcp":{"servers":{"other":{"command":"other"}}}}"#;
    let output = adapter.render(Some(input), &fixture_spec()).unwrap();
    let value: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["theme"], "dark");
    assert_eq!(value["mcp"]["servers"]["other"]["command"], "other");
    assert_eq!(
        value["mcp"]["servers"]["emo"]["command"],
        "/fixture/bin/emo-mcp"
    );
    assert_eq!(value["mcp"]["servers"]["emo"]["enabled"], true);
    assert!(value["mcp"]["servers"].get("$include").is_none());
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
fn hermes_yaml_rejects_duplicate_keys_and_never_guesses_lazy_mode() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "hermes-agent").unwrap();
    for input in [
        "model: first\nmodel: second\n",
        "model: first\n\"model\": second\n",
        "mcp_servers: {}\nmcp_servers: {}\n",
        "theme: {mode: dark, mode: light}\n",
        "mcp_servers:\n  other:\n    command: first\n    command: second\n",
        "defaults: &defaults\n  model: first\n  model: second\nmcp_servers: {}\n<<: *defaults\n",
        "first: &first\n  model: first\nsecond: &second\n  model: second\n<<: *first\n<<: *second\n",
    ] {
        let error = adapter.render(Some(input), &fixture_spec()).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("invalid YAML"), "{message}");
        assert!(!message.contains("first"));
        assert!(!message.contains("second"));
    }
    for input in [
        "mcp_servers: []\n",
        "mcp_servers:\n  emo:\n    command: shadow\n",
        "mcp_servers:\n  emo:\n    command: /fixture/bin/emo-mcp\n    args: []\n    env:\n      EMO_HOME: /fixture/data dir\n    lazy: true\n",
        "defaults: &defaults\n  model: fixture-model\nmcp_servers:\n  emo:\n    command: shadow\n<<: *defaults\n",
    ] {
        assert!(
            adapter.render(Some(input), &fixture_spec()).is_err(),
            "{input}"
        );
    }
    let output = adapter.render(None, &fixture_spec()).unwrap();
    let file = yaml_edit::YamlFile::parse(&String::from_utf8_lossy(&output))
        .to_result()
        .unwrap();
    let root = file.document().unwrap().as_mapping().unwrap();
    let servers = root.get_mapping("mcp_servers").unwrap();
    let emo = servers.get("emo").unwrap();
    let entry = emo.as_mapping().unwrap();
    assert!(entry.get("lazy").is_none());
}

#[test]
fn hermes_yaml_duplicate_detection_uses_yaml_11_key_identities() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "hermes-agent").unwrap();
    for input in [
        "settings: {y: first, yes: second}\n",
        "settings: {Y: first, YES: second}\n",
        "settings: {n: first, no: second}\n",
        "settings: {N: first, NO: second}\n",
        "settings: {yes: first, true: second}\n",
        "settings: {on: first, true: second}\n",
        "settings: {no: first, false: second}\n",
        "settings: {off: first, false: second}\n",
        "settings:\n  &label theme: first\n  *label : second\n",
        "settings:\n  !!str yes: first\n  yes: second\n",
        "settings: {[theme]: first}\n",
        "settings: {2001-12-15: first}\n",
    ] {
        let error = adapter.render(Some(input), &fixture_spec()).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("invalid YAML"), "{message}");
        assert!(!message.contains("first"), "{message}");
        assert!(!message.contains("second"), "{message}");
        assert!(!message.contains("label"), "{message}");
    }

    for input in [
        "settings: {\"yes\": first, yes: second}\n",
        "settings: {\"y\": first, \"yes\": second}\n",
    ] {
        let output = adapter.render(Some(input), &fixture_spec()).unwrap();
        let rendered = String::from_utf8_lossy(&output);
        assert!(rendered.contains("first"), "{rendered}");
        assert!(rendered.contains("second"), "{rendered}");
    }
}

#[test]
fn hermes_yaml_preserves_safe_root_merges_while_updating_direct_servers() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "hermes-agent").unwrap();
    let input = r#"defaults: &defaults
  model: fixture-model
mcp_servers:
  other:
    command: other
<<: *defaults
"#;
    let output = adapter.render(Some(input), &fixture_spec()).unwrap();
    let rendered = String::from_utf8_lossy(&output);
    assert!(rendered.contains("<<: *defaults"));

    let file = yaml_edit::YamlFile::parse(&rendered).to_result().unwrap();
    let document = file.document().unwrap();
    let root = document.as_mapping().unwrap();
    let defaults = root.get_mapping("defaults").unwrap();
    assert!(yaml_eq(&defaults.get("model").unwrap(), &"fixture-model"));
    let servers = root.get_mapping("mcp_servers").unwrap();
    assert!(yaml_eq(
        &servers
            .get("other")
            .unwrap()
            .as_mapping()
            .unwrap()
            .get("command")
            .unwrap(),
        &"other"
    ));
    let emo_node = servers.get("emo").unwrap();
    let emo = emo_node.as_mapping().unwrap();
    assert!(yaml_eq(
        &emo.get("command").unwrap(),
        &"/fixture/bin/emo-mcp"
    ));
    assert!(emo.get("lazy").is_none());

    let merged = document.merged().unwrap().unwrap();
    assert!(yaml_eq(&merged.get("model").unwrap(), &"fixture-model"));
    assert!(merged.get("mcp_servers").unwrap().get("emo").is_some());
    assert_eq!(
        adapter.render(Some(&rendered), &fixture_spec()).unwrap(),
        output
    );
}

#[test]
fn hermes_yaml_rejects_document_root_anchor_aliases_before_mutation() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "hermes-agent").unwrap();
    for input in [
        "&root\nmodel: fixture-model\nbackup: *root\n",
        "&root\nmcp_servers:\n  other:\n    command: other\nbackup: *root\n",
        "!!map &root\nmcp_servers: {}\nbackup: *root\n",
    ] {
        let error = adapter.render(Some(input), &fixture_spec()).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("document root"), "{message}");
        assert!(!message.contains("fixture-model"), "{message}");
        assert!(!message.contains("other"), "{message}");
    }
}

#[test]
fn hermes_yaml_rejects_merge_and_alias_ambiguity_without_echoing_contents() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "hermes-agent").unwrap();
    for input in [
        r#"defaults: &defaults
  mcp_servers:
    emo:
      command: shadow-secret-canary
other_setting: preserve
<<: *defaults
"#,
        r#"defaults: &defaults
  mcp_servers:
    other:
      command: keep-secret-canary
<<: *defaults
"#,
        r#"<<:
  mcp_servers:
    other:
      command: keep-secret-canary
"#,
        r#"first: &first
  mcp_servers:
    emo:
      command: shadow-secret-canary
second: &second
  mcp_servers:
    other:
      command: keep-secret-canary
<<: [*first, *second]
"#,
        r#"defaults: &defaults
  mcp_servers:
    other:
      command: keep-secret-canary
!!merge <<: *defaults
"#,
        r#"defaults: &defaults
  mcp_servers:
    other:
      command: keep-secret-canary
!!merge '<<': *defaults
"#,
        r#"key: &key mcp_servers
*key:
  other:
    command: keep-secret-canary
"#,
        r#"defaults: &defaults
  other:
    command: keep-secret-canary
mcp_servers: *defaults
"#,
        r#"defaults: &defaults
  emo:
    command: shadow-secret-canary
  other:
    command: keep-secret-canary
mcp_servers:
  <<: *defaults
"#,
        r#"mcp_servers:
  other:
    <<: &defaults
      command: keep-secret-canary
"#,
        r#"command: &command keep-secret-canary
mcp_servers:
  other:
    command: *command
"#,
        r#"mcp_servers: &shared
  other:
    command: keep-secret-canary
backup: *shared
"#,
        r#"mcp_servers: &shared
  other:
    command: keep-secret-canary
backup:
  <<: *shared
"#,
        r#"mcp_servers: &shared !!map
  other:
    command: keep-secret-canary
backup: *shared
"#,
        r#"defaults: &defaults
  model: fixture-model
  mcp_servers:
    other:
      command: keep-secret-canary
mcp_servers:
  direct:
    command: direct-secret-canary
<<: *defaults
"#,
        r#"base: &base
  mcp_servers:
    other:
      command: keep-secret-canary
defaults: &defaults
  model: fixture-model
  <<: *base
mcp_servers:
  direct:
    command: direct-secret-canary
<<: *defaults
"#,
        r#"first: &first
  mcp_servers:
    emo:
      command: shadow-secret-canary
second: &second
  mcp_servers:
    other:
      command: keep-secret-canary
mcp_servers:
  direct:
    command: direct-secret-canary
<<: [*first, *second]
"#,
        "<<: keep-secret-canary\n",
        r#"key: &key mcp_servers
defaults: &defaults
  *key:
    other:
      command: keep-secret-canary
<<: *defaults
"#,
        r#"defaults: &defaults
  model: fixture-model
mcp_servers: &shared
  other:
    command: keep-secret-canary
backup: *shared
<<: *defaults
"#,
    ] {
        let error = adapter.render(Some(input), &fixture_spec()).unwrap_err();
        let message = format!("{error:#}");
        // Some alias/merge forms are rejected by yaml-edit's parser before the
        // Hermes-specific guard runs. Both diagnostics are intentionally
        // content-free and fail closed before any write.
        assert!(
            message.contains("aliases or merge keys") || message.contains("invalid YAML"),
            "{message}"
        );
        assert!(!message.contains("shadow-secret-canary"), "{message}");
        assert!(!message.contains("keep-secret-canary"), "{message}");
        assert!(!message.contains("direct-secret-canary"), "{message}");
        assert!(!message.contains("defaults"), "{message}");
        assert!(!message.contains("shared"), "{message}");
    }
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
        "github-copilot-cli",
        "amazon-q-developer-cli",
        "kilocode",
        "openclaw",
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
        ("github-copilot-cli", Format::CopilotJson),
        ("amazon-q-developer-cli", Format::AmazonQJson),
        ("kilocode", Format::KiloJson),
        ("openclaw", Format::OpenClawJson),
        ("hermes-agent", Format::HermesYaml),
    ] {
        assert_eq!(ADAPTERS.iter().find(|a| a.id == id).unwrap().format, format);
    }
    assert_eq!(
        ADAPTERS.iter().find(|a| a.id == "opencode").unwrap().format,
        Format::OpenCodeJson
    );
}
