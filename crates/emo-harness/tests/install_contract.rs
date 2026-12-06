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

const GOOSE_YAML_BEFORE: &str = r#"# keep this user comment
GOOSE_MODE: auto
extensions:
  other:
    name: other
    type: stdio
    cmd: other
    args: []
    enabled: true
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
        return if fixture["yaml_kind"] == "goose" {
            GOOSE_YAML_BEFORE.into()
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
        let project_root = root.path().join("workspace");
        let project_ctx = InstallContext {
            project_root: Some(project_root.clone()),
            ..ctx.clone()
        };
        match fixture["project_override"].as_str() {
            Some("<workspace>/.pi/mcp.json") => {
                assert_eq!(
                    adapter.project_override_path(&project_ctx),
                    Some(project_root.join(".pi/mcp.json"))
                );
            }
            Some("<workspace>/.agents/mcp_config.json") => {
                assert_eq!(
                    adapter.project_override_path(&project_ctx),
                    Some(project_root.join(".agents/mcp_config.json"))
                );
            }
            Some("effective-settings:projectSettingsOverrides[*].mcpServers.emo") => {
                assert_eq!(
                    adapter.project_override_path(&project_ctx),
                    Some(path.clone())
                );
            }
            Some("<workspace>/{gptme,gptme.local,.github/gptme,.github/gptme.local}.toml") => {
                assert_eq!(
                    adapter.project_override_paths(&project_ctx),
                    vec![
                        project_root.join("gptme.toml"),
                        project_root.join("gptme.local.toml"),
                        project_root.join(".github/gptme.toml"),
                        project_root.join(".github/gptme.local.toml"),
                    ]
                );
            }
            Some(other) => panic!("unexpected project override fixture for {id}: {other}"),
            None => assert!(
                adapter.project_override_paths(&project_ctx).is_empty(),
                "{id}"
            ),
        }
        assert!(adapter.detect(&ctx).is_empty());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let toml = fixture["toml"] == true;
        let yaml = fixture["yaml"] == true;
        let before = if toml {
            if fixture["toml_kind"] == "gptme" {
                "# keep\nmodel = 'other'\n[mcp]\nenabled = true\nauto_start = true\n[[mcp.servers]]\nname = 'other'\nenabled = true\ncommand = 'other'\nargs = []\n[mcp.servers.env]\nOTHER = 'preserved'\n".to_owned()
            } else {
                "# keep\n[mcp_servers.other]\ncommand = 'other'\n".to_owned()
            }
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
            if fixture["toml_kind"] == "gptme" {
                assert_eq!(doc["model"].as_str(), Some("other"));
                assert_eq!(doc["mcp"]["enabled"].as_bool(), Some(true));
                assert_eq!(doc["mcp"]["auto_start"].as_bool(), Some(true));
                let servers = doc["mcp"]["servers"].as_array_of_tables().unwrap();
                assert_eq!(servers.len(), 2);
                let other = servers
                    .iter()
                    .find(|server| server["name"].as_str() == Some("other"))
                    .unwrap();
                assert_eq!(other["command"].as_str(), Some("other"));
                assert_eq!(other["env"]["OTHER"].as_str(), Some("preserved"));
                let server = servers
                    .iter()
                    .find(|server| server["name"].as_str() == Some("emo"))
                    .unwrap();
                assert_eq!(server.len(), 5);
                assert_eq!(server["enabled"].as_bool(), Some(true));
                assert_eq!(server["command"].as_str(), Some("/fixture/bin/emo-mcp"));
                assert!(server["args"].as_array().unwrap().is_empty());
                assert_eq!(server["env"].as_table().unwrap().len(), 1);
                assert_eq!(
                    server["env"]["EMO_HOME"].as_str(),
                    Some("/fixture/data dir")
                );
            } else {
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
            }
        } else if yaml {
            assert!(rendered.contains("# keep this user comment"));
            let file = yaml_edit::YamlFile::parse(&rendered).to_result().unwrap();
            let root = file.document().unwrap().as_mapping().unwrap();
            if fixture["yaml_kind"] == "goose" {
                assert!(yaml_eq(&root.get("GOOSE_MODE").unwrap(), &"auto"));
                assert!(rendered.contains("name: other"));
                assert!(rendered.contains("cmd: other"));
                let extensions = root.get_mapping("extensions").unwrap();
                let other = extensions.get("other").unwrap();
                assert!(yaml_eq(
                    &other.as_mapping().unwrap().get("name").unwrap(),
                    &"other"
                ));
                let entry_node = extensions.get("emo").unwrap();
                let entry = entry_node.as_mapping().unwrap();
                assert!(yaml_eq(&entry.get("name").unwrap(), &"emo"));
                assert!(yaml_eq(&entry.get("type").unwrap(), &"stdio"));
                assert!(yaml_eq(&entry.get("cmd").unwrap(), &"/fixture/bin/emo-mcp"));
                assert!(entry.get_sequence("args").unwrap().is_empty());
                assert!(yaml_eq(&entry.get("enabled").unwrap(), &true));
                let envs = entry.get_mapping("envs").unwrap();
                assert!(yaml_eq(
                    &envs.get("EMO_HOME").unwrap(),
                    &"/fixture/data dir"
                ));
                let conflict =
                    "extensions:\n  emo:\n    name: emo\n    type: stdio\n    cmd: shadow\n";
                assert!(
                    adapter.render(Some(conflict), &fixture_spec()).is_err(),
                    "{id}"
                );
            } else {
                assert!(rendered.contains("name: other"));
                assert!(rendered.contains("command: other"));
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
        "goose",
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
fn project_layer_detection_is_bounded_and_content_redacted() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let pi = ADAPTERS.iter().find(|adapter| adapter.id == "pi").unwrap();
    let t3 = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "t3-code")
        .unwrap();
    let gptme = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "gptme")
        .unwrap();
    let mut ctx = InstallContext {
        user_home: root.path().join("home"),
        project_root: Some(project.clone()),
        ..Default::default()
    };
    let t3_path = t3.config_path(&ctx);
    fs::create_dir_all(t3_path.parent().unwrap()).unwrap();

    assert!(!pi.has_project_emo_override(&ctx).unwrap());
    fs::create_dir_all(project.join(".pi")).unwrap();
    let pi_project = project.join(".pi/mcp.json");
    fs::write(
        &pi_project,
        r#"{"mcpServers":{"other":{"command":"other"}}}"#,
    )
    .unwrap();
    assert!(!pi.has_project_emo_override(&ctx).unwrap());
    fs::write(&pi_project, r#"{"mcpServers":{"emo":{"enabled":false}}}"#).unwrap();
    assert!(pi.has_project_emo_override(&ctx).unwrap());

    fs::write(
        &t3_path,
        r#"{"projectSettingsOverrides":{"opaque-id":{"mcpServers":{"emo":{"command":"shadow"}}}}}"#,
    )
    .unwrap();
    assert!(t3.has_project_emo_override(&ctx).unwrap());
    fs::write(
        &t3_path,
        r#"{"projectSettingsOverrides":{"opaque-id":{"mcpServers":{"other":{"command":"other"}}}}}"#,
    )
    .unwrap();
    assert!(!t3.has_project_emo_override(&ctx).unwrap());

    let gptme_project = project.join("gptme.toml");
    fs::write(
        &gptme_project,
        "[[mcp.servers]]\nname = 'other'\ncommand = 'other'\n",
    )
    .unwrap();
    assert!(!gptme.has_project_emo_override(&ctx).unwrap());
    fs::write(
        &gptme_project,
        "[[mcp.servers]]\nname = 'emo'\nenabled = false\n",
    )
    .unwrap();
    assert!(gptme.has_project_emo_override(&ctx).unwrap());
    fs::write(&gptme_project, "[mcp]\nenabled = false\n").unwrap();
    assert!(gptme.has_project_emo_override(&ctx).unwrap());
    fs::write(&gptme_project, "mcp = { enabled = false }\n").unwrap();
    assert!(gptme.has_project_emo_override(&ctx).unwrap());
    fs::write(
        &gptme_project,
        "mcp = { servers = [{ name = 'emo', enabled = false }] }\n",
    )
    .unwrap();
    assert!(gptme.has_project_emo_override(&ctx).unwrap());

    // Each documented gptme project layer must independently fail closed.
    fs::remove_file(&gptme_project).unwrap();
    for (relative, contents) in [
        ("gptme.toml", "[[mcp.servers]]\nname = 'emo'\n"),
        ("gptme.local.toml", "[mcp]\nenabled = false\n"),
        (
            ".github/gptme.toml",
            "mcp = { servers = [{ name = 'emo', enabled = false }] }\n",
        ),
        (".github/gptme.local.toml", "[mcp]\nenabled = false\n"),
        ("gptme.toml", "[mcp]\nauto_start = false\n"),
        ("gptme.local.toml", "mcp = { auto_start = false }\n"),
        (".github/gptme.toml", "[mcp]\nauto_start = false\n"),
    ] {
        let path = project.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        assert!(gptme.has_project_emo_override(&ctx).unwrap(), "{relative}");
        fs::remove_file(path).unwrap();
    }
    // An absent optional auto_start key is not an explicit project override;
    // the user-scope renderer sets it to true and gptme's default is documented.
    fs::write(&gptme_project, "[mcp]\nenabled = true\n").unwrap();
    assert!(!gptme.has_project_emo_override(&ctx).unwrap());
    fs::remove_file(&gptme_project).unwrap();

    // Finding an override in one layer must not hide malformed later layers.
    let gptme_local = project.join("gptme.local.toml");
    fs::write(&gptme_project, "[[mcp.servers]]\nname = 'emo'\n").unwrap();
    fs::write(&gptme_local, "private_canary = !\n").unwrap();
    let error = format!("{:#}", gptme.has_project_emo_override(&ctx).unwrap_err());
    assert!(error.contains("invalid project TOML"), "{error}");
    assert!(!error.contains("private_canary"), "{error}");
    fs::remove_file(&gptme_project).unwrap();
    fs::remove_file(&gptme_local).unwrap();
    fs::write(&gptme_project, "model = 'other'\n").unwrap();

    // The supported scope is the supplied workspace only, not its parents.
    ctx.project_root = None;
    assert!(!pi.has_project_emo_override(&ctx).unwrap());
    assert!(!t3.has_project_emo_override(&ctx).unwrap());
    assert!(!gptme.has_project_emo_override(&ctx).unwrap());
    ctx.project_root = Some(project.clone());

    for (adapter, path, contents, expected) in [
        (
            pi,
            &pi_project,
            r#"{"mcpServers":{"emo":{},"emo":{}}}"#,
            "invalid project JSON",
        ),
        (
            t3,
            &t3_path,
            r#"{"projectSettingsOverrides":{"id":{"mcpServers":{"emo":{},"emo":{}}}}}"#,
            "invalid T3 Code settings JSON",
        ),
        (
            gptme,
            &gptme_project,
            "[mcp]\nenabled = false\nenabled = true\n",
            "invalid project TOML",
        ),
    ] {
        fs::write(path, contents).unwrap();
        let error = format!(
            "{:#}",
            adapter.has_project_emo_override_at(path).unwrap_err()
        );
        assert!(error.contains(expected), "{error}");
    }
    fs::write(&pi_project, "{\"private_canary\":").unwrap();
    let error = format!("{:#}", pi.has_project_emo_override(&ctx).unwrap_err());
    assert!(error.contains("invalid project JSON"), "{error}");
    assert!(!error.contains("private_canary"), "{error}");

    fs::remove_file(&pi_project).unwrap();
    fs::create_dir(&pi_project).unwrap();
    let error = format!("{:#}", pi.has_project_emo_override(&ctx).unwrap_err());
    assert!(error.contains("not a regular file"), "{error}");
}

#[test]
fn project_config_symlink_escapes_fail_closed_without_reading_contents() {
    let pi = ADAPTERS.iter().find(|adapter| adapter.id == "pi").unwrap();
    for parent_escape in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let outside = root.path().join("outside");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("mcp.json");
        fs::write(&outside_file, b"{\"private_canary\":").unwrap();
        let project_file = project.join(".pi/mcp.json");
        if parent_escape {
            fs::create_dir_all(project_file.parent().unwrap()).unwrap();
            fs::remove_dir(project_file.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside, project_file.parent().unwrap()).unwrap();
        } else {
            fs::create_dir_all(project_file.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside_file, &project_file).unwrap();
        }
        let ctx = InstallContext {
            project_root: Some(project),
            ..Default::default()
        };
        let error = format!("{:#}", pi.has_project_emo_override(&ctx).unwrap_err());
        assert!(error.contains("symlink"), "{parent_escape}: {error}");
        assert!(
            !error.contains("private_canary"),
            "{parent_escape}: {error}"
        );
        assert_eq!(fs::read(&outside_file).unwrap(), b"{\"private_canary\":");
    }
}

#[test]
fn packaging_descriptors_match_registry_metadata_and_closed_contract() {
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
            "pi",
            include_str!("../../../packaging/harness-adapters/pi/plugin.json.in"),
        ),
        (
            "t3-code",
            include_str!("../../../packaging/harness-adapters/t3-code/plugin.json.in"),
        ),
        (
            "gptme",
            include_str!("../../../packaging/harness-adapters/gptme/plugin.json.in"),
        ),
        (
            "goose",
            include_str!("../../../packaging/harness-adapters/goose/plugin.json.in"),
        ),
        (
            "antigravity",
            include_str!("../../../packaging/harness-adapters/antigravity/plugin.json.in"),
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
        "pi",
        "t3-code",
        "antigravity",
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
fn gptme_toml_is_strict_comment_preserving_and_fails_closed() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "gptme").unwrap();
    let output = adapter.render(None, &fixture_spec()).unwrap();
    let rendered = String::from_utf8(output.clone()).unwrap();
    let doc = rendered.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(doc["mcp"]["enabled"].as_bool(), Some(true));
    assert_eq!(doc["mcp"]["auto_start"].as_bool(), Some(true));
    assert_eq!(doc["mcp"]["servers"].as_array_of_tables().unwrap().len(), 1);
    assert_eq!(
        adapter.render(Some(&rendered), &fixture_spec()).unwrap(),
        output
    );

    for input in [
        "model = 'first'\nmodel = 'second'\n",
        "[mcp]\nenabled = true\nenabled = false\n",
        "[mcp]\nenabled = true\nother = { key = 'first', key = 'second' }\n",
        "[mcp]\nenabled = true\n[[mcp.servers]]\nname = 'emo'\ncommand = 'first'\ncommand = 'second'\n",
        "private_canary = !\n",
    ] {
        let error = adapter.render(Some(input), &fixture_spec()).unwrap_err();
        assert!(!format!("{error:#}").contains("private_canary"));
    }
    for input in [
        "[mcp]\nenabled = false\n",
        "[mcp]\nauto_start = false\n",
        "[mcp]\nenabled = 'yes'\n",
        "[mcp]\nauto_start = 'yes'\n",
        "mcp = { enabled = true }\n",
        "[[mcp.servers]]\nname = 'emo'\nenabled = false\ncommand = '/fixture/bin/emo-mcp'\nargs = []\n[mcp.servers.env]\nEMO_HOME = '/fixture/data dir'\n",
    ] {
        assert!(
            adapter.render(Some(input), &fixture_spec()).is_err(),
            "{input}"
        );
    }
    let duplicate_server = "[[mcp.servers]]\nname = 'emo'\n[[mcp.servers]]\nname = 'emo'\n";
    let error = adapter
        .render(Some(duplicate_server), &fixture_spec())
        .unwrap_err();
    assert!(format!("{error:#}").contains("duplicate emo servers"));
}

#[test]
fn goose_yaml_rejects_aliases_merge_keys_and_requires_existing_shared_config() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "goose").unwrap();
    assert!(adapter.render(None, &fixture_spec()).is_err());
    let existing =
        "# keep policy\nGOOSE_MODE: auto\nprovider: other\nmodel: other\npermissions: {}\n";
    let output = adapter.render(Some(existing), &fixture_spec()).unwrap();
    let rendered = String::from_utf8(output.clone()).unwrap();
    let file = yaml_edit::YamlFile::parse(&rendered).to_result().unwrap();
    let root = file.document().unwrap().as_mapping().unwrap();
    assert!(yaml_eq(&root.get("GOOSE_MODE").unwrap(), &"auto"));
    assert!(yaml_eq(&root.get("provider").unwrap(), &"other"));
    assert!(yaml_eq(&root.get("model").unwrap(), &"other"));
    assert!(root.get_mapping("permissions").unwrap().is_empty());
    assert!(root.get_mapping("extensions").unwrap().contains_key("emo"));
    assert_eq!(
        adapter.render(Some(&rendered), &fixture_spec()).unwrap(),
        output
    );
    let tagged = adapter
        .render(Some("extensions: !custom {}\n"), &fixture_spec())
        .unwrap_err();
    assert!(format!("{tagged:#}").contains("tags are unsupported"));
    for input in [
        "defaults: &defaults\n  cmd: other\nextensions:\n  emo:\n    <<: *defaults\n",
        "defaults: &defaults\n  cmd: other\nextensions:\n  other: *defaults\n",
        "extensions:\n  emo:\n    name: first\n    name: second\n",
        "extensions:\n  emo:\n    type: stdio\n    cmd: other\n    envs: {KEY: first, KEY: second}\n",
        "extensions:\n  emo: [unterminated\n",
        "extensions: {}\n---\nextensions: {}\n",
    ] {
        assert!(
            adapter.render(Some(input), &fixture_spec()).is_err(),
            "{input}"
        );
    }
}

#[test]
fn batch_55_exact_overrides_and_gptme_layers_are_checked() {
    let root = tempfile::tempdir().unwrap();
    let mut ctx = InstallContext {
        user_home: root.path().into(),
        ..Default::default()
    };
    for (id, name, relative, before) in [
        ("pi", "EMO_PI_MCP_PATH", "pi/mcp.json", "{}"),
        (
            "t3-code",
            "EMO_T3_CODE_SETTINGS_PATH",
            "t3/settings.json",
            "{}",
        ),
        ("gptme", "EMO_GPTME_CONFIG_PATH", "gptme/config.toml", ""),
        (
            "goose",
            "EMO_GOOSE_CONFIG_PATH",
            "goose/config.yaml",
            GOOSE_YAML_BEFORE,
        ),
    ] {
        let path = root.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, before).unwrap();
        ctx.overrides.insert(name, path.clone());
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        assert_eq!(adapter.config_path(&ctx), path, "{id}");
        assert_eq!(
            adapter.detect(&ctx),
            ["official location override set"],
            "{id}"
        );
    }
    let gptme = ADAPTERS.iter().find(|a| a.id == "gptme").unwrap();
    assert!(!gptme.has_unsafe_config_layers(&ctx));
    let runtime = root.path().join("gptme/config.runtime.toml");
    fs::write(&runtime, "[mcp]\nenabled = true\n").unwrap();
    assert!(gptme.has_unsafe_config_layers(&ctx));
    fs::remove_file(&runtime).unwrap();
    assert!(!gptme.has_unsafe_config_layers(&ctx));
    let local = root.path().join("gptme/config.local.toml");
    fs::write(&local, "[mcp]\nenabled = false\n").unwrap();
    assert!(gptme.has_unsafe_config_layers(&ctx));

    let goose = ADAPTERS.iter().find(|a| a.id == "goose").unwrap();
    assert_eq!(goose.default_file(), ".config/goose/config.yaml");
    let default_ctx = InstallContext {
        user_home: root.path().join("goose-home"),
        ..Default::default()
    };
    assert_eq!(
        goose.config_path(&default_ctx),
        root.path().join("goose-home/.config/goose/config.yaml")
    );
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
fn antigravity_requires_an_existing_initialized_config_and_writes_only_documented_keys() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "antigravity").unwrap();

    let missing = format!("{:#}", adapter.render(None, &fixture_spec()).unwrap_err());
    assert!(missing.contains("missing"), "{missing}");
    assert!(missing.contains("official UI"), "{missing}");

    let zero = format!(
        "{:#}",
        adapter.render(Some(""), &fixture_spec()).unwrap_err()
    );
    assert!(zero.contains("zero bytes"), "{zero}");
    assert!(
        zero.contains("initialize it in the Antigravity UI"),
        "{zero}"
    );

    let invalid = format!(
        "{:#}",
        adapter
            .render(Some(r#"{"mcpServers":{"private_canary":"#), &fixture_spec())
            .unwrap_err()
    );
    assert_eq!(invalid, "invalid JSON");
    assert!(!invalid.contains("private_canary"), "{invalid}");

    let before = r#"{"theme":"dark","mcpServers":{"other":{"command":"other","args":["x"]}}}"#;
    let rendered =
        String::from_utf8(adapter.render(Some(before), &fixture_spec()).unwrap()).unwrap();
    let value: Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(value["theme"], "dark");
    assert_eq!(value["mcpServers"]["other"]["command"], "other");
    let entry = value["mcpServers"]["emo"].as_object().unwrap();
    assert_eq!(
        entry.keys().map(String::as_str).collect::<Vec<_>>(),
        ["args", "command", "env"]
    );
    assert_eq!(entry["command"], "/fixture/bin/emo-mcp");
    assert_eq!(entry["args"], json!([]));
    assert_eq!(entry["env"], json!({"EMO_HOME": "/fixture/data dir"}));
    assert!(!entry.contains_key("type"));
    assert!(!entry.contains_key("enabled"));
    assert_eq!(
        adapter.render(Some(&rendered), &fixture_spec()).unwrap(),
        rendered.as_bytes()
    );

    for conflict in [
        r#"{"mcpServers":{"emo":{"command":"shadow"}}}"#,
        r#"{"mcpServers":{"emo":{"command":"/fixture/bin/emo-mcp","args":[],"env":{"EMO_HOME":"/fixture/data dir"},"type":"stdio"}}}"#,
        r#"{"mcpServers":{"emo":{"disabled":true}}}"#,
    ] {
        let error = format!(
            "{:#}",
            adapter.render(Some(conflict), &fixture_spec()).unwrap_err()
        );
        assert!(
            error.contains("existing emo entry differs"),
            "{conflict}: {error}"
        );
    }

    let not_object = format!(
        "{:#}",
        adapter.render(Some("[]"), &fixture_spec()).unwrap_err()
    );
    assert!(not_object.contains("JSON object"), "{not_object}");
    let servers_not_object = format!(
        "{:#}",
        adapter
            .render(Some(r#"{"mcpServers":[]}"#), &fixture_spec())
            .unwrap_err()
    );
    assert!(
        servers_not_object.contains("mcpServers must be an object"),
        "{servers_not_object}"
    );
}

#[test]
fn antigravity_rejects_symlinked_config_target_and_parent_directories() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "antigravity").unwrap();
    let root = tempfile::tempdir().unwrap();
    let user_home = root.path().join("home");
    let outside = root.path().join("outside");
    fs::create_dir_all(&user_home).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let ctx = InstallContext {
        user_home: user_home.clone(),
        ..InstallContext::default()
    };
    let config = adapter.config_path(&ctx);
    assert_eq!(config, user_home.join(".gemini/config/mcp_config.json"));
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, b"{}").unwrap();
    assert!(!adapter.has_unsafe_config_target(&ctx));

    let outside_file = outside.join("mcp_config.json");
    fs::write(&outside_file, b"{}").unwrap();
    fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink(&outside_file, &config).unwrap();
    assert!(adapter.has_unsafe_config_target(&ctx));

    fs::remove_file(&config).unwrap();
    let config_dir = config.parent().unwrap();
    fs::remove_dir(config_dir).unwrap();
    std::os::unix::fs::symlink(&outside, config_dir).unwrap();
    assert!(adapter.has_unsafe_config_target(&ctx));

    fs::remove_file(config_dir).unwrap();
    let gemini = config_dir.parent().unwrap();
    fs::remove_dir(gemini).unwrap();
    std::os::unix::fs::symlink(&outside, gemini).unwrap();
    assert!(adapter.has_unsafe_config_target(&ctx));
}

#[test]
fn antigravity_project_config_is_read_only_and_fails_closed_on_an_emo_entry() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "antigravity").unwrap();
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let outside = root.path().join("outside");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let ctx = InstallContext {
        user_home: root.path().join("home"),
        project_root: Some(project.clone()),
        ..InstallContext::default()
    };
    let project_config = project.join(".agents/mcp_config.json");
    fs::create_dir_all(project_config.parent().unwrap()).unwrap();

    assert!(!adapter.has_project_emo_override(&ctx).unwrap());
    fs::write(
        &project_config,
        r#"{"mcpServers":{"other":{"command":"other"}}}"#,
    )
    .unwrap();
    assert!(!adapter.has_project_emo_override(&ctx).unwrap());
    fs::write(
        &project_config,
        r#"{"mcpServers":{"emo":{"command":"project-canary"}}}"#,
    )
    .unwrap();
    assert!(adapter.has_project_emo_override(&ctx).unwrap());
    // A same-name entry that disables the server still cannot be resolved.
    fs::write(
        &project_config,
        r#"{"mcpServers":{"emo":{"enabled":false}}}"#,
    )
    .unwrap();
    assert!(adapter.has_project_emo_override(&ctx).unwrap());

    fs::write(&project_config, r#"{"private_canary":"#).unwrap();
    let error = format!("{:#}", adapter.has_project_emo_override(&ctx).unwrap_err());
    assert!(error.contains("invalid project JSON"), "{error}");
    assert!(!error.contains("private_canary"), "{error}");

    fs::remove_file(&project_config).unwrap();
    let outside_file = outside.join("mcp_config.json");
    fs::write(&outside_file, b"{\"private_canary\":").unwrap();
    std::os::unix::fs::symlink(&outside_file, &project_config).unwrap();
    let error = format!("{:#}", adapter.has_project_emo_override(&ctx).unwrap_err());
    assert!(error.contains("symlink"), "{error}");
    assert!(!error.contains("private_canary"), "{error}");
    assert_eq!(fs::read(&outside_file).unwrap(), b"{\"private_canary\":");
}

#[test]
fn project_json_root_and_container_shape_fail_closed() {
    // Both Pi and Antigravity document an object root with an object
    // `mcpServers` container. Any other shape is not understood, so it must
    // fail closed rather than silently report "no emo entry".
    for (id, relative) in [
        ("pi", ".pi/mcp.json"),
        ("antigravity", ".agents/mcp_config.json"),
    ] {
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let ctx = InstallContext {
            user_home: root.path().join("home"),
            project_root: Some(project.clone()),
            ..InstallContext::default()
        };
        let path = project.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        for shape in [
            r#"[]"#,
            r#""text""#,
            r#"42"#,
            r#"null"#,
            r#"{"mcpServers":"x"}"#,
            r#"{"mcpServers":[]}"#,
            r#"{"mcpServers":null}"#,
            r#"{"mcpServers":42}"#,
        ] {
            fs::write(&path, shape).unwrap();
            let error = format!("{:#}", adapter.has_project_emo_override(&ctx).unwrap_err());
            assert!(
                error.contains("invalid project JSON"),
                "{id} {shape}: {error}"
            );
            assert!(!error.contains("mcpServers"), "{id} {shape}: {error}");
        }

        fs::write(&path, r#"{"mcpServers":{"other":{"command":"other"}}}"#).unwrap();
        assert!(!adapter.has_project_emo_override(&ctx).unwrap(), "{id}");
        fs::write(&path, r#"{"mcpServers":{"emo":{"command":"emo"}}}"#).unwrap();
        assert!(adapter.has_project_emo_override(&ctx).unwrap(), "{id}");
    }
}

#[test]
fn gemini_cli_is_not_detected_from_the_antigravity_directory() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    // Antigravity creates `~/.gemini/config`; that alone must not imply the
    // separate Gemini CLI adapter is installed.
    fs::create_dir_all(home.join(".gemini/config")).unwrap();
    let ctx = InstallContext {
        user_home: home.clone(),
        ..InstallContext::default()
    };
    let gemini = ADAPTERS.iter().find(|a| a.id == "gemini-cli").unwrap();
    assert!(gemini.detect(&ctx).is_empty());

    fs::write(home.join(".gemini/settings.json"), b"{}").unwrap();
    assert!(!gemini.detect(&ctx).is_empty());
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
        "pi",
        "t3-code",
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
        ("pi", Format::PiJson),
        ("t3-code", Format::T3CodeJson),
        ("gptme", Format::GptmeToml),
        ("goose", Format::GooseYaml),
    ] {
        assert_eq!(ADAPTERS.iter().find(|a| a.id == id).unwrap().format, format);
    }
    assert_eq!(
        ADAPTERS.iter().find(|a| a.id == "opencode").unwrap().format,
        Format::OpenCodeJson
    );
}
