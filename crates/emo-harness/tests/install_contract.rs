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
        return match fixture["yaml_kind"].as_str() {
            Some("hermes") => HERMES_YAML_BEFORE.into(),
            Some("goose") => GOOSE_YAML_BEFORE.into(),
            _ => CONTINUE_YAML_BEFORE.into(),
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
    let mut ctx = InstallContext {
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
        if id == "open-interpreter" {
            assert!(adapter.detect(&ctx).is_empty());
            ctx.overrides
                .insert("EMO_OPEN_INTERPRETER_CONFIG_PATH", path.clone());
            assert_eq!(adapter.detect(&ctx), ["official location override set"]);
        } else if id == "warp-cli" && !cfg!(target_os = "macos") {
            assert!(adapter.detect(&ctx).is_empty());
        } else {
            assert!(!adapter.detect(&ctx).is_empty());
        }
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
            match fixture["yaml_kind"].as_str() {
                Some("hermes") => {
                    assert!(rendered.contains("command: other"));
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
                }
                Some("goose") => {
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
                }
                _ => {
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
            // Every JSON client, Claude Code included, must refuse a
            // conflicting same-name `emo` entry instead of replacing it.
            if id != "open-interpreter" {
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

/// Claude Code and Codex must never overwrite a same-named `emo` entry that
/// differs from the one emo would write, and must leave an identical entry
/// byte-for-byte alone so a rerun does not rewrite the user's file.
#[test]
fn claude_and_codex_never_overwrite_a_differing_emo_entry() {
    let claude = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "claude-code")
        .unwrap();
    let codex = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "codex")
        .unwrap();

    // A differing same-name entry must fail closed, not be replaced.
    for conflict in [
        r#"{"mcpServers":{"emo":{"command":"/other/emo-mcp","args":[],"env":{"EMO_HOME":"/other"}}}}"#,
        r#"{"mcpServers":{"emo":{"command":"/fixture/bin/emo-mcp","args":[],"env":{"EMO_HOME":"/other"}}}}"#,
        r#"{"mcpServers":{"emo":{"command":"/fixture/bin/emo-mcp","args":[],"env":{"EMO_HOME":"/fixture/data dir"},"disabled":true}}}"#,
        r#"{"mcpServers":{"emo":{"type":"http","command":"/fixture/bin/emo-mcp","args":[],"env":{"EMO_HOME":"/fixture/data dir"}}}}"#,
        r#"{"mcpServers":{"emo":{"type":"stdio","command":"/fixture/bin/emo-mcp","args":["--flag"],"env":{"EMO_HOME":"/fixture/data dir"}}}}"#,
    ] {
        let error = claude.render(Some(conflict), &fixture_spec()).unwrap_err();
        assert!(
            format!("{error:#}").contains("existing emo entry differs"),
            "{error:#}"
        );
    }
    for conflict in [
        "[mcp_servers.emo]\ncommand = \"shadow\"\nargs = []\nenv = { EMO_HOME = \"/fixture/data dir\" }\n",
        "[mcp_servers.emo]\ncommand = \"/fixture/bin/emo-mcp\"\nargs = []\nenv = { EMO_HOME = \"/other\" }\n",
        "[mcp_servers.emo]\ncommand = \"/fixture/bin/emo-mcp\"\nargs = [\"--flag\"]\nenv = { EMO_HOME = \"/fixture/data dir\" }\n",
        "[mcp_servers.emo]\ncommand = \"/fixture/bin/emo-mcp\"\nargs = []\nenv = { EMO_HOME = \"/fixture/data dir\" }\ndefault_tools_approval_mode = \"prompt\"\n",
        "[mcp_servers.emo]\ncommand = \"shadow\"\n",
    ] {
        let error = codex.render(Some(conflict), &fixture_spec()).unwrap_err();
        assert!(
            format!("{error:#}").contains("existing emo entry differs"),
            "{error:#}"
        );
        assert!(!format!("{error:#}").contains("shadow"));
    }
}

/// An identical `emo` entry must survive a rerun unchanged, byte-for-byte,
/// including the user's own comments and layout.
#[test]
fn claude_and_codex_leave_an_identical_emo_entry_untouched() {
    let claude = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "claude-code")
        .unwrap();
    let codex = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "codex")
        .unwrap();

    let claude_before = r#"{
  "theme": "dark",
  "mcpServers": {
    "other": {"command": "other"},
    "emo": {
      "type": "stdio",
      "command": "/fixture/bin/emo-mcp",
      "args": [],
      "env": {"EMO_HOME": "/fixture/data dir"}
    }
  }
}
"#;
    let rendered = claude.render(Some(claude_before), &fixture_spec()).unwrap();
    assert_eq!(
        String::from_utf8(rendered).unwrap(),
        claude_before,
        "an identical Claude entry must not be rewritten or reformatted"
    );

    let codex_before = "# keep this user comment\nmodel = \"fixture-model\"\n\n[mcp_servers.emo]\ncommand = \"/fixture/bin/emo-mcp\"\nargs = []\n\n[mcp_servers.emo.env]\nEMO_HOME = \"/fixture/data dir\"\n";
    let rendered = codex.render(Some(codex_before), &fixture_spec()).unwrap();
    assert_eq!(
        String::from_utf8(rendered).unwrap(),
        codex_before,
        "an identical Codex entry must not be rewritten or reformatted"
    );

    // The equivalent inline form is accepted and still left untouched.
    let codex_inline = "mcp_servers.emo = { command = \"/fixture/bin/emo-mcp\", args = [], env = { EMO_HOME = \"/fixture/data dir\" } }\n";
    let rendered = codex.render(Some(codex_inline), &fixture_spec()).unwrap();
    assert_eq!(String::from_utf8(rendered).unwrap(), codex_inline);
}

/// A config without any `emo` entry still gets one, and unrelated content is
/// preserved for both clients.
#[test]
fn claude_and_codex_still_add_the_missing_emo_entry() {
    let claude = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "claude-code")
        .unwrap();
    let codex = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "codex")
        .unwrap();

    let claude_before = r#"{"theme":"dark","mcpServers":{"other":{"command":"other"}}}"#;
    let rendered = claude.render(Some(claude_before), &fixture_spec()).unwrap();
    let parsed: Value = serde_json::from_slice(&rendered).unwrap();
    assert_eq!(parsed["theme"], "dark");
    assert_eq!(parsed["mcpServers"]["other"]["command"], "other");
    assert_eq!(
        parsed["mcpServers"]["emo"]["command"],
        "/fixture/bin/emo-mcp"
    );
    assert_eq!(parsed["mcpServers"]["emo"]["type"], "stdio");
    assert_eq!(
        parsed["mcpServers"]["emo"]["env"]["EMO_HOME"],
        "/fixture/data dir"
    );

    let codex_before =
        "# keep\nmodel = \"fixture-model\"\n\n[mcp_servers.other]\ncommand = \"other\"\n";
    let rendered = codex.render(Some(codex_before), &fixture_spec()).unwrap();
    let text = String::from_utf8(rendered).unwrap();
    assert!(text.contains("# keep"));
    let document = text.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(document["model"].as_str(), Some("fixture-model"));
    assert_eq!(
        document["mcp_servers"]["other"]["command"].as_str(),
        Some("other")
    );
    let server = document["mcp_servers"]["emo"].as_table().unwrap();
    assert_eq!(server["command"].as_str(), Some("/fixture/bin/emo-mcp"));
    assert!(server["args"].as_array().unwrap().is_empty());
    assert_eq!(
        server["env"]["EMO_HOME"].as_str(),
        Some("/fixture/data dir")
    );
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
        assert_eq!(adapter.adapter_version, "0.2.0", "{}", adapter.id);
        assert_eq!(adapter.api_version, 1, "{}", adapter.id);
        assert_eq!(adapter.protocol_version, 1, "{}", adapter.id);
        assert_eq!(adapter.core_min_version, "0.1.0", "{}", adapter.id);
        assert_eq!(adapter.core_max_version, "0.2.0", "{}", adapter.id);
        assert_eq!(adapter.capabilities, ["harness.plan"], "{}", adapter.id);
        assert!(!adapter.verification.is_empty(), "{}", adapter.id);
    }
}

/// The registry's declared core compatibility must cover the core it ships
/// with.
///
/// The registry reports the range `emo harness show` prints. If the core is
/// bumped and the registry keeps the old upper bound, the shipped packages
/// declare a range that excludes the running core. Deriving the bound from the
/// running core version turns that into a failing test instead of a silent
/// regression.
#[test]
fn the_adapter_registry_accepts_the_core_it_ships_with() {
    let current_core = env!("CARGO_PKG_VERSION");
    for adapter in ADAPTERS {
        let minimum = parse_semver(adapter.core_min_version).expect("min must be semantic");
        let maximum = parse_semver(adapter.core_max_version).expect("max must be semantic");
        let current = parse_semver(current_core).expect("the core version must be semantic");
        assert!(
            minimum <= current && current <= maximum,
            "{} declares core compatibility {}..={}, which excludes the core it ships \
             with ({current_core})",
            adapter.id,
            adapter.core_min_version,
            adapter.core_max_version,
        );
    }
}

fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.').map(str::parse::<u64>);
    let parsed = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    if parts.next().is_some() {
        None
    } else {
        Some(parsed)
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
        "goose",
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
        ("qoder", "EMO_QODER_SETTINGS_PATH", "custom/settings.json"),
        ("warp-cli", "EMO_WARP_CLI_MCP_PATH", "custom/mcp.json"),
        (
            "open-interpreter",
            "EMO_OPEN_INTERPRETER_CONFIG_PATH",
            "custom/config.toml",
        ),
    ] {
        let custom = root.path().join("custom").join(id);
        let override_value = match id {
            "cline" => custom.join("custom-cline.json"),
            "cursor" => custom.join("custom/mcp.json"),
            "qoder" => custom.join("custom/settings.json"),
            "warp-cli" => custom.join("custom/mcp.json"),
            "open-interpreter" => custom.join("custom/config.toml"),
            _ => custom.clone(),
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
        (
            "codebuddy-cli",
            "EMO_CODEBUDDY_MCP_PATH",
            "codebuddy-cli/.mcp.json",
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
fn warp_default_detection_is_macos_only_but_override_is_portable() {
    let root = tempfile::tempdir().unwrap();
    let default_path = root.path().join(".warp_cli/.mcp.json");
    fs::create_dir_all(default_path.parent().unwrap()).unwrap();
    fs::write(&default_path, b"{}").unwrap();
    let mut ctx = InstallContext {
        user_home: root.path().to_owned(),
        ..InstallContext::default()
    };
    let adapter = ADAPTERS.iter().find(|a| a.id == "warp-cli").unwrap();
    if cfg!(target_os = "macos") {
        assert_eq!(adapter.detect(&ctx), ["user config present"]);
    } else {
        assert!(adapter.detect(&ctx).is_empty());
    }

    let custom_path = root.path().join("custom/mcp.json");
    ctx.overrides.insert("EMO_WARP_CLI_MCP_PATH", custom_path);
    assert_eq!(adapter.detect(&ctx), ["official location override set"]);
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

    for id in ["amp", "opencode", "codebuddy-cli"] {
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
        if id == "codebuddy-cli" {
            // Deprecated fallbacks are not evidence for the CodeBuddy writer.
            fs::write(path.with_file_name("mcp.json"), b"{}").unwrap();
            fs::write(
                path.parent().unwrap().with_file_name(".codebuddy.json"),
                b"{}",
            )
            .unwrap();
            fs::write(path.with_file_name(".mcp.jsonc"), b"{}").unwrap();
            assert!(adapter.detect(&ctx).is_empty(), "{id}");
        }
        assert!(!adapter.has_ambiguous_jsonc(&ctx), "{id}");
        fs::write(&path, b"{}").unwrap();
        assert_eq!(
            adapter.has_ambiguous_jsonc(&ctx),
            id != "codebuddy-cli",
            "{id}"
        );
    }
}

#[test]
fn codebuddy_accepts_jsonc_only_in_mcp_json_and_ignores_mcp_jsonc() {
    let adapter = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "codebuddy-cli")
        .unwrap();
    let before = r#"{
  // keep this comment and the comma-bearing URL
  "theme": "https://example.invalid/*not a comment*/",
  "mcpServers": {
    "other": {"command": "other"},
  },
}
"#;
    let rendered =
        String::from_utf8(adapter.render(Some(before), &fixture_spec()).unwrap()).unwrap();
    assert!(rendered.contains("// keep this comment"));
    assert!(rendered.contains("https://example.invalid/*not a comment*/"));
    let value = emo_harness::parse_jsonc(&rendered).unwrap();
    assert_eq!(value["theme"], "https://example.invalid/*not a comment*/");
    assert_eq!(value["mcpServers"]["other"]["command"], "other");
    assert_eq!(
        value["mcpServers"]["emo"],
        expected_entry("codebuddy-cli", &json!({"type": "stdio"}))
    );
    assert_eq!(
        adapter.render(Some(&rendered), &fixture_spec()).unwrap(),
        rendered.as_bytes()
    );
    for before in [
        "{// empty root with a line comment\n}",
        "{ /* root comment */ \"theme\": \"dark\", }",
        "{ \"theme\": \"dark\", /* trailing root comment */ }",
        "{\"mcpServers\": {/* empty container */},}",
        "{\"mcpServers\": {\"other\": {\"command\":\"other\"}, /* trailing server comment */ },}",
    ] {
        let rendered =
            String::from_utf8(adapter.render(Some(before), &fixture_spec()).unwrap()).unwrap();
        let value = emo_harness::parse_jsonc(&rendered).unwrap();
        assert_eq!(
            value["mcpServers"]["emo"],
            expected_entry("codebuddy-cli", &json!({"type": "stdio"}))
        );
        assert_eq!(
            adapter.render(Some(&rendered), &fixture_spec()).unwrap(),
            rendered.as_bytes()
        );
    }

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(".mcp.json");
    let sibling = root.path().join(".mcp.jsonc");
    fs::write(&sibling, br#"{"mcpServers":{"emo":{"command":"shadow"}}}"#).unwrap();
    let ctx = InstallContext {
        user_home: root.path().to_owned(),
        overrides: [("EMO_CODEBUDDY_MCP_PATH", path.clone())].into(),
        ..Default::default()
    };
    assert!(!adapter.has_ambiguous_jsonc(&ctx));
    assert_eq!(adapter.config_path(&ctx), path);
    assert!(adapter.detect(&ctx).is_empty());
    fs::write(&path, b"{}").unwrap();
    assert_eq!(adapter.detect(&ctx), ["official location override set"]);
    assert!(adapter.render(None, &fixture_spec()).is_ok());
    assert_eq!(
        fs::read(&sibling).unwrap(),
        br#"{"mcpServers":{"emo":{"command":"shadow"}}}"#
    );

    for invalid in [
        "{/* unterminated",
        r#"{"mcpServers":{,}}"#,
        r#"{"mcpServers":{"other":{"command":"first","command":"second"}}}"#,
        r#"{"theme":"first","theme":"second"}"#,
    ] {
        let error = adapter.render(Some(invalid), &fixture_spec()).unwrap_err();
        assert_eq!(format!("{error:#}"), "invalid JSON", "{invalid}");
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
fn open_interpreter_legacy_yaml_and_stale_toml_are_not_detected() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let executable = bin.join("interpreter");
    fs::write(&executable, b"#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config_dir = root.path().join(".openinterpreter");
    fs::create_dir_all(config_dir.join("profiles")).unwrap();
    fs::write(config_dir.join("config.yaml"), "model: legacy\n").unwrap();
    fs::write(config_dir.join("profiles/default.yaml"), "model: legacy\n").unwrap();
    fs::write(
        config_dir.join("config.toml"),
        "[mcp_servers.emo]\ncommand = 'stale'\n",
    )
    .unwrap();
    let ctx = InstallContext {
        user_home: root.path().to_owned(),
        path_entries: vec![bin],
        ..Default::default()
    };
    let adapter = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "open-interpreter")
        .unwrap();
    assert!(adapter.detect(&ctx).is_empty());
    assert!(adapter.config_path(&ctx).is_file());

    let explicit = root.path().join("explicit/config.toml");
    let mut explicit_ctx = ctx.clone();
    explicit_ctx
        .overrides
        .insert("EMO_OPEN_INTERPRETER_CONFIG_PATH", explicit.clone());
    assert_eq!(adapter.config_path(&explicit_ctx), explicit);
    assert_eq!(
        adapter.detect(&explicit_ctx),
        ["official location override set"]
    );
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
        (
            "antigravity",
            include_str!("../../../packaging/harness-adapters/antigravity/plugin.json.in"),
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
fn batch_51_52_54_55_56_packaging_descriptors_match_registry_metadata_and_closed_contract() {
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
            "codebuddy-cli",
            include_str!("../../../packaging/harness-adapters/codebuddy-cli/plugin.json.in"),
        ),
        (
            "qoder",
            include_str!("../../../packaging/harness-adapters/qoder/plugin.json.in"),
        ),
        (
            "warp-cli",
            include_str!("../../../packaging/harness-adapters/warp-cli/plugin.json.in"),
        ),
        (
            "open-interpreter",
            include_str!("../../../packaging/harness-adapters/open-interpreter/plugin.json.in"),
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
        let environment_variables: &[&str] = match id {
            "codebuddy-cli" => &["CODEBUDDY_CONFIG_DIR"],
            "qoder" => &["QODER_CONFIG_DIR"],
            _ => &[],
        };
        assert_eq!(
            descriptor["permissions"],
            json!({
                "network_domains": [],
                "credential_variables": [],
                "environment_variables": environment_variables,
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
        "pi",
        "t3-code",
        "codebuddy-cli",
        "qoder",
        "warp-cli",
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
        "pi",
        "t3-code",
        "codebuddy-cli",
        "qoder",
        "warp-cli",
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

#[test]
fn open_interpreter_preserves_toml_and_rejects_existing_entry_conflicts() {
    let adapter = ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "open-interpreter")
        .unwrap();
    let before = "# keep this user comment\nmodel = \"fixture-model\"\n\n[mcp_servers.other]\ncommand = \"other\"\n";
    let rendered =
        String::from_utf8(adapter.render(Some(before), &fixture_spec()).unwrap()).unwrap();
    assert!(rendered.contains("# keep this user comment"));
    let document = rendered.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(document["model"].as_str(), Some("fixture-model"));
    assert_eq!(
        document["mcp_servers"]["other"]["command"].as_str(),
        Some("other")
    );
    let server = document["mcp_servers"]["emo"].as_table().unwrap();
    assert_eq!(server.len(), 3);
    assert_eq!(server["command"].as_str(), Some("/fixture/bin/emo-mcp"));
    assert!(server["args"].as_array().unwrap().is_empty());
    assert_eq!(
        server["env"]["EMO_HOME"].as_str(),
        Some("/fixture/data dir")
    );
    assert_eq!(
        adapter.render(Some(&rendered), &fixture_spec()).unwrap(),
        rendered.as_bytes()
    );

    let equivalent = "# equivalent user formatting\n[mcp_servers.emo]\nargs = []\ncommand = '/fixture/bin/emo-mcp'\n\n[mcp_servers.emo.env]\nEMO_HOME = '/fixture/data dir'\n";
    let equivalent_rendered =
        String::from_utf8(adapter.render(Some(equivalent), &fixture_spec()).unwrap()).unwrap();
    assert!(equivalent_rendered.contains("# equivalent user formatting"));
    assert_eq!(
        adapter
            .render(Some(&equivalent_rendered), &fixture_spec())
            .unwrap(),
        equivalent_rendered.as_bytes()
    );

    for equivalent in [
        "[mcp_servers.emo]\ncommand = \"/fixture/bin/emo-mcp\"\nargs = []\nenv = { EMO_HOME = \"/fixture/data dir\" }\n",
        "mcp_servers.emo = { command = \"/fixture/bin/emo-mcp\", args = [], env = { EMO_HOME = \"/fixture/data dir\" } }\n",
    ] {
        assert_eq!(
            adapter.render(Some(equivalent), &fixture_spec()).unwrap(),
            equivalent.as_bytes()
        );
    }

    let inline_servers = "mcp_servers = { other = { command = \"other\" }, emo = { command = \"/fixture/bin/emo-mcp\", args = [], env = { EMO_HOME = \"/fixture/data dir\" } } }\n";
    let inline_servers_rendered = String::from_utf8(
        adapter
            .render(Some(inline_servers), &fixture_spec())
            .unwrap(),
    )
    .unwrap();
    let inline_document = inline_servers_rendered
        .parse::<toml_edit::DocumentMut>()
        .unwrap();
    assert_eq!(
        inline_document["mcp_servers"]["other"]["command"].as_str(),
        Some("other")
    );
    assert_eq!(
        inline_document["mcp_servers"]["emo"]["command"].as_str(),
        Some("/fixture/bin/emo-mcp")
    );
    assert_eq!(
        adapter
            .render(Some(&inline_servers_rendered), &fixture_spec())
            .unwrap(),
        inline_servers_rendered.as_bytes()
    );

    for conflict in [
        "[mcp_servers.emo]\ncommand = \"shadow\"\nargs = []\nenv = { EMO_HOME = \"/fixture/data dir\" }\n",
        "[mcp_servers.emo]\ncommand = \"/fixture/bin/emo-mcp\"\nargs = []\nenv = { EMO_HOME = \"/fixture/data dir\" }\ndefault_tools_approval_mode = \"prompt\"\n",
        "[mcp_servers.emo]\ncommand = \"shadow\"\n",
    ] {
        let error = adapter.render(Some(conflict), &fixture_spec()).unwrap_err();
        assert!(
            format!("{error:#}").contains("existing emo entry differs"),
            "{error:#}"
        );
    }
    for duplicate in [
        "model = \"first\"\nmodel = \"second\"\n",
        "[mcp_servers]\n[mcp_servers]\n",
        "[mcp_servers.emo]\ncommand = \"first\"\ncommand = \"second\"\n",
        "[mcp_servers.emo.env]\nEMO_HOME = \"first\"\nEMO_HOME = \"second\"\n",
    ] {
        let error = adapter
            .render(Some(duplicate), &fixture_spec())
            .unwrap_err();
        assert_eq!(format!("{error:#}"), "invalid TOML");
        assert!(!format!("{error:#}").contains("first"));
        assert!(!format!("{error:#}").contains("second"));
    }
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
fn antigravity_config_path_uses_the_documented_location() {
    let adapter = ADAPTERS.iter().find(|a| a.id == "antigravity").unwrap();
    let root = tempfile::tempdir().unwrap();
    let ctx = InstallContext {
        user_home: root.path().join("home"),
        ..InstallContext::default()
    };
    let config = adapter.config_path(&ctx);
    assert_eq!(config, ctx.user_home.join(".gemini/config/mcp_config.json"));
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
