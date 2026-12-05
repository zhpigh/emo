use std::{collections::BTreeSet, fs, path::Path};

use emo_harness::{ADAPTERS, InstallContext, McpServerSpec};
use serde_json::{Value, json};

fn fixture_spec() -> McpServerSpec<'static> {
    McpServerSpec {
        command: Path::new("/fixture/bin/emo-mcp"),
        emo_home: Path::new("/fixture/data dir"),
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
        let path = root.path().join(fixture["file"].as_str().unwrap());
        assert_eq!(adapter.config_path(&ctx), path);
        assert!(adapter.detect(&ctx).is_empty());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let toml = fixture["toml"] == true;
        let before = if toml {
            "# keep\n[mcp_servers.other]\ncommand = 'other'\n"
        } else {
            r#"{"theme":"dark","mcpServers":{"other":{"command":"other"}}}"#
        };
        fs::write(&path, before).unwrap();
        assert!(!adapter.detect(&ctx).is_empty());
        let rendered =
            String::from_utf8(adapter.render(Some(before), &fixture_spec()).unwrap()).unwrap();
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
        } else {
            let mut expected: Value = serde_json::from_str(before).unwrap();
            let mut entry = json!({"command":"/fixture/bin/emo-mcp","env":{"EMO_HOME":"/fixture/data dir"},"args":[]});
            entry
                .as_object_mut()
                .unwrap()
                .extend(fixture["extra"].as_object().unwrap().clone());
            expected["mcpServers"]["emo"] = entry;
            assert_eq!(
                serde_json::from_str::<Value>(&rendered).unwrap(),
                expected,
                "{id}"
            );
            if id != "claude-code" {
                assert!(
                    adapter
                        .render(
                            Some(r#"{"mcpServers":{"emo":{"disabled":true}}}"#),
                            &fixture_spec()
                        )
                        .is_err()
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
fn ambiguous_legacy_binaries_are_not_evidence_for_current_kimi_or_openhands() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let mut ctx = InstallContext {
        user_home: root.path().to_owned(),
        path_entries: vec![bin.clone()],
        ..Default::default()
    };
    for id in ["kimi-code-cli", "openhands-cli"] {
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        let exe = bin.join(adapter.binary);
        use std::os::unix::fs::PermissionsExt;
        fs::write(&exe, b"").unwrap();
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(adapter.detect(&ctx).is_empty());
    }
    for (id, var, expected) in [
        (
            "gemini-cli",
            "GEMINI_CLI_HOME",
            "custom/.gemini/settings.json",
        ),
        ("cline", "CLINE_MCP_SETTINGS_PATH", "custom"),
        ("kimi-code-cli", "KIMI_CODE_HOME", "custom/mcp.json"),
    ] {
        ctx.overrides.insert(var, root.path().join("custom"));
        let adapter = ADAPTERS.iter().find(|a| a.id == id).unwrap();
        assert_eq!(adapter.config_path(&ctx), root.path().join(expected));
        assert_eq!(adapter.detect(&ctx), ["official location override set"]);
    }
}
