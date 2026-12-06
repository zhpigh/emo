use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use emo_cli::setup::{SetupOptions, apply, plan};
use serde_json::Value;

#[test]
fn new_clients_share_the_transaction_without_getting_skills() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let qwen = user.path().join(".qwen/settings.json");
    let cline = user.path().join("custom-cline.json");
    fs::create_dir(qwen.parent().unwrap()).unwrap();
    fs::write(&qwen, r#"{"mcpServers":{"other":{"command":"other"}}}"#).unwrap();
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [("CLINE_MCP_SETTINGS_PATH", cline.clone())].into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        dry_run: false,
    };
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let mut report = plan(&options).unwrap();
    assert_eq!(report.detected_count(), 2);
    assert!(!cline.exists());
    apply(&mut report).unwrap();
    assert_eq!(report.guide_paths, [home.path().join("GUIDE.md")]);
    let snapshot = fs::read(&qwen).unwrap();
    let config: Value = serde_json::from_slice(&snapshot).unwrap();
    assert_eq!(config["mcpServers"]["other"]["command"], "other");
    assert_eq!(
        config["mcpServers"]["emo"]["env"]["EMO_HOME"],
        home.path().to_str().unwrap()
    );
    assert_eq!(
        fs::metadata(&cline).unwrap().permissions().mode() & 0o777,
        0o600
    );
    apply(&mut plan(&options).unwrap()).unwrap();
    assert_eq!(fs::read(qwen).unwrap(), snapshot);
}

#[test]
fn batch_56_clients_share_the_transaction_without_skills_or_policy_resets() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let configs = [
        (
            ".codewhale/mcp.json",
            r#"{"theme":"dark","servers":{"other":{"command":"other"}}}"#,
        ),
        (
            ".jcode/mcp.json",
            r#"{"theme":"dark","mcpServers":{"other":{"command":"other"}}}"#,
        ),
        (
            ".deepcode/deepcode_config.json",
            r#"{"theme":"dark","mcpServers":{"other":{"command":"other"}}}"#,
        ),
        (
            ".omp/agent/mcp.json",
            r#"{"theme":"dark","mcpServers":{"other":{"command":"other"}}}"#,
        ),
        (
            ".grok/config.toml",
            "# keep this user comment\n theme = 'dark'\n[mcp_servers.other]\ncommand = 'other'\n",
        ),
    ];
    for (relative, before) in configs {
        let path = user.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, before).unwrap();
    }
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [].into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        dry_run: false,
    };
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let mut report = plan(&options).unwrap();
    assert_eq!(report.detected_count(), 5);
    let detected_ids: BTreeSet<_> = report
        .harnesses
        .iter()
        .filter(|item| item.detected)
        .map(|item| item.harness.id)
        .collect();
    assert_eq!(
        detected_ids,
        ["codewhale", "jcode", "deepcode", "oh-my-pi", "grok-build"]
            .into_iter()
            .collect()
    );
    assert!(
        report
            .harnesses
            .iter()
            .filter(|item| item.detected)
            .all(|item| item.skill_path.is_none())
    );
    apply(&mut report).unwrap();
    assert_eq!(report.guide_paths, [home.path().join("GUIDE.md")]);

    let mut snapshots = BTreeMap::new();
    for (relative, _) in configs {
        let path = user.path().join(relative);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let snapshot = fs::read(&path).unwrap();
        snapshots.insert(path.to_owned(), snapshot.clone());
        if relative.ends_with(".toml") {
            let text = String::from_utf8_lossy(&snapshot);
            assert!(text.contains("# keep this user comment"));
            assert!(text.contains("[mcp_servers.emo]"));
            assert!(text.contains("EMO_HOME"));
        } else {
            let config: Value = serde_json::from_slice(&snapshot).unwrap();
            let server = if relative.starts_with(".codewhale/") {
                &config["servers"]["emo"]
            } else {
                &config["mcpServers"]["emo"]
            };
            assert_eq!(
                server["command"],
                std::env::current_exe().unwrap().to_str().unwrap()
            );
            assert_eq!(server["env"]["EMO_HOME"], home.path().to_str().unwrap());
            assert_eq!(server["env"].as_object().unwrap().len(), 1);
        }
    }
    apply(&mut plan(&options).unwrap()).unwrap();
    for (path, snapshot) in snapshots {
        assert_eq!(fs::read(path).unwrap(), snapshot);
    }
}

#[test]
fn batch_56_errors_abort_planning_before_any_write() {
    for (relative, malformed, label) in [
        (
            ".codewhale/mcp.json",
            r#"{"servers":{"other":{"command":"first"},"other":{"command":"secret-canary"}}}"#,
            "Codewhale",
        ),
        (
            ".jcode/mcp.json",
            r#"{"mcpServers":{"other":{"command":"first"}},"mcpServers":{"other":{"command":"secret-canary"}}}"#,
            "Jcode",
        ),
        (
            ".deepcode/deepcode_config.json",
            r#"{"mcpServers":{"other":{"command":"first"}},"mcpServers":{"other":{"command":"secret-canary"}}}"#,
            "DeepCode",
        ),
        (
            ".omp/agent/mcp.json",
            r#"{"disabledServers":["emo"],"note":"secret-canary"}"#,
            "oh-my-pi",
        ),
        (
            ".grok/config.toml",
            "note = 'secret-canary'\nthis is not = valid [[[\n",
            "Grok Build",
        ),
    ] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let target = user.path().join(relative);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, malformed).unwrap();
        let qwen = user.path().join(".qwen/settings.json");
        fs::create_dir_all(qwen.parent().unwrap()).unwrap();
        let qwen_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        fs::write(&qwen, qwen_before).unwrap();
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides: [].into(),
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            dry_run: false,
        };
        let error = plan(&options).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains(label), "{message}");
        assert!(
            message.contains(Path::new(relative).file_name().unwrap().to_str().unwrap()),
            "{message}"
        );
        assert!(!message.contains("secret-canary"), "{message}");
        assert_eq!(fs::read(&target).unwrap(), malformed.as_bytes());
        assert_eq!(fs::read(&qwen).unwrap(), qwen_before.as_bytes());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

#[test]
fn oh_my_pi_selectors_write_the_active_user_config_in_isolated_homes() {
    let agent_marker = PathBuf::from("agent-override");
    let cases: Vec<(Vec<(&'static str, PathBuf)>, &'static str)> = vec![
        (
            vec![("PI_CONFIG_DIR", ".config/omp".into())],
            "user/.config/omp/agent/mcp.json",
        ),
        (
            vec![("PI_CONFIG_DIR", "/tmp/omp".into())],
            "user/tmp/omp/agent/mcp.json",
        ),
        (
            vec![
                ("PI_CONFIG_DIR", ".config/omp".into()),
                ("PI_CODING_AGENT_DIR", agent_marker.clone()),
            ],
            "custom-agent/mcp.json",
        ),
        (
            vec![
                ("PI_CONFIG_DIR", ".config/omp".into()),
                ("OMP_PROFILE", "work".into()),
            ],
            "user/.config/omp/profiles/work/agent/mcp.json",
        ),
        (
            vec![
                ("PI_CONFIG_DIR", ".config/omp".into()),
                ("PI_PROFILE", "work".into()),
            ],
            "user/.config/omp/profiles/work/agent/mcp.json",
        ),
        (
            vec![
                ("PI_CONFIG_DIR", ".config/omp".into()),
                ("OMP_PROFILE", "work".into()),
                ("PI_PROFILE", "legacy".into()),
                ("PI_CODING_AGENT_DIR", agent_marker.clone()),
            ],
            "user/.config/omp/profiles/work/agent/mcp.json",
        ),
        (
            vec![
                ("PI_CONFIG_DIR", ".config/omp".into()),
                ("OMP_PROFILE", "".into()),
                ("PI_PROFILE", "work".into()),
                ("PI_CODING_AGENT_DIR", agent_marker.clone()),
            ],
            "custom-agent/mcp.json",
        ),
        (
            vec![("PI_CONFIG_DIR", "".into())],
            "user/.omp/agent/mcp.json",
        ),
    ];
    for (selectors, expected_relative) in cases {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("user");
        let home = root.path().join("emo-home");
        let config_overrides = selectors
            .into_iter()
            .map(|(name, value)| {
                let value = if value == agent_marker {
                    root.path().join("custom-agent")
                } else {
                    value
                };
                (name, value)
            })
            .collect();
        let options = SetupOptions {
            user_home: user,
            config_overrides,
            emo_home: home.clone(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            dry_run: false,
        };
        let mut report = plan(&options).unwrap();
        assert_eq!(report.detected_count(), 1);
        let oh_my_pi = report
            .harnesses
            .iter()
            .find(|item| item.harness.id == "oh-my-pi")
            .unwrap();
        assert!(oh_my_pi.detected);
        assert_eq!(oh_my_pi.evidence, ["official location override set"]);
        let expected = root.path().join(expected_relative);
        assert_eq!(oh_my_pi.config_path, expected);
        assert!(!expected.exists());

        emo_store::FactStore::open(home.join("facts.db")).unwrap();
        apply(&mut report).unwrap();
        assert_eq!(
            fs::metadata(&expected).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let snapshot = fs::read(&expected).unwrap();
        let config: Value = serde_json::from_slice(&snapshot).unwrap();
        assert_eq!(
            config["mcpServers"]["emo"]["command"],
            std::env::current_exe().unwrap().to_str().unwrap()
        );
        assert_eq!(
            config["mcpServers"]["emo"]["env"]["EMO_HOME"],
            home.to_str().unwrap()
        );
        apply(&mut plan(&options).unwrap()).unwrap();
        assert_eq!(fs::read(expected).unwrap(), snapshot);
    }
}

#[test]
fn oh_my_pi_invalid_selectors_abort_before_any_write_and_are_redacted() {
    for (name, value) in [
        ("OMP_PROFILE", "../secret-canary"),
        ("PI_PROFILE", "Work"),
        ("PI_CONFIG_DIR", "secret\0canary"),
        ("PI_CODING_AGENT_DIR", "secret\0canary"),
    ] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let qwen = user.path().join(".qwen/settings.json");
        fs::create_dir_all(qwen.parent().unwrap()).unwrap();
        let qwen_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        fs::write(&qwen, qwen_before).unwrap();
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides: [(name, value.into())].into(),
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            dry_run: false,
        };
        let error = plan(&options).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("mcp.json"), "{message}");
        assert!(!message.contains("secret-canary"), "{message}");
        assert!(!message.contains(value), "{message}");
        assert_eq!(fs::read(qwen).unwrap(), qwen_before.as_bytes());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

#[test]
fn oh_my_pi_environment_selectors_are_collected_and_invalid_values_are_redacted() {
    let agent_marker = PathBuf::from("agent-override");
    for (name, value, valid) in [
        ("PI_CONFIG_DIR", PathBuf::from(".config/omp"), true),
        ("PI_CONFIG_DIR", PathBuf::from("/tmp/omp"), true),
        ("PI_CODING_AGENT_DIR", agent_marker.clone(), true),
        ("OMP_PROFILE", PathBuf::from("work"), true),
        ("PI_PROFILE", PathBuf::from("work"), true),
        ("OMP_PROFILE", PathBuf::from("../secret-canary"), false),
    ] {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private-home");
        let value = if value == agent_marker {
            root.path().join("custom-agent")
        } else {
            value
        };
        let output = Command::new(env!("CARGO_BIN_EXE_emo"))
            .env_clear()
            .env("HOME", root.path())
            .env("EMO_HOME", &private)
            .env("PATH", root.path())
            .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
            .env(name, &value)
            .args(["setup", "--dry-run"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.success(), valid, "{text}");
        if valid {
            assert!(text.contains("detected oh-my-pi"), "{text}");
        } else {
            assert!(text.contains("mcp.json"), "{text}");
            assert!(!text.contains(value.to_string_lossy().as_ref()), "{text}");
        }
        assert!(!private.exists());
    }
}

#[test]
fn jsonc_ambiguity_aborts_planning_before_any_write() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let qwen = user.path().join(".qwen/settings.json");
    fs::create_dir_all(qwen.parent().unwrap()).unwrap();
    let qwen_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
    fs::write(&qwen, qwen_before).unwrap();
    let amp = user.path().join(".config/amp/settings.json");
    let amp_jsonc = amp.with_extension("jsonc");
    fs::create_dir_all(amp.parent().unwrap()).unwrap();
    let amp_before = br#"{"amp.mcpServers":{"other":{"command":"other"}}}"#;
    fs::write(&amp, amp_before).unwrap();
    fs::write(&amp_jsonc, b"{}").unwrap();
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [].into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        dry_run: false,
    };
    let error = plan(&options).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("Amp config is ambiguous"), "{message}");
    assert!(message.contains("strict JSON and JSONC"), "{message}");
    assert_eq!(fs::read(&qwen).unwrap(), qwen_before.as_bytes());
    assert_eq!(fs::read(&amp).unwrap(), amp_before);
    assert_eq!(fs::read(&amp_jsonc).unwrap(), b"{}");
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn duplicate_json_keys_abort_planning_before_any_write() {
    for (target, duplicate, override_name, exact_file) in [
        (
            ".qwen/settings.json",
            r#"{"mcpServers":{"other":{"disabled":true}},"mcpServers":{"emo":{"command":"shadow"}}}"#,
            None,
            false,
        ),
        (
            ".config/amp/settings.json",
            r#"{"amp.mcpServers":{"other":{"disabled":true}},"amp.mcpServers":{"emo":{"command":"shadow"}}}"#,
            None,
            false,
        ),
        (
            "opencode/opencode.json",
            r#"{"mcp":{"servers":{"other":{"disabled":true}},"servers":{"emo":{"command":"shadow"}}}}"#,
            Some("EMO_OPENCODE_CONFIG_DIR"),
            false,
        ),
        (
            "zed/settings.json",
            r#"{"context_servers":{"other":{"command":"first"}},"context_servers":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_ZED_SETTINGS_PATH"),
            true,
        ),
        (
            "devin-local/mcp_config.json",
            r#"{"mcpServers":{"other":{"disabled":true}},"mcpServers":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_DEVIN_MCP_PATH"),
            true,
        ),
        (
            "roo-code/mcp_settings.json",
            r#"{"mcpServers":{"other":{"disabled":true}},"mcpServers":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_ROO_MCP_SETTINGS_PATH"),
            true,
        ),
    ] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let target_path = user.path().join(target);
        fs::create_dir_all(target_path.parent().unwrap()).unwrap();
        fs::write(&target_path, duplicate).unwrap();

        let claude = user.path().join(".claude.json");
        let claude_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        fs::write(&claude, claude_before).unwrap();
        let mut config_overrides = std::collections::BTreeMap::new();
        if let Some(name) = override_name {
            config_overrides.insert(
                name,
                if exact_file {
                    target_path.clone()
                } else {
                    target_path.parent().unwrap().to_path_buf()
                },
            );
        }
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides,
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            dry_run: false,
        };

        let error = plan(&options).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("invalid JSON"), "{message}");
        assert_eq!(fs::read(&target_path).unwrap(), duplicate.as_bytes());
        assert_eq!(fs::read(&claude).unwrap(), claude_before.as_bytes());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

#[test]
fn continue_yaml_errors_abort_planning_before_any_write() {
    for duplicate in [
        "name: first\nname: second\nversion: 1.0.0\nschema: v1\n",
        "name: [unterminated\nversion: 1.0.0\nschema: v1\n",
    ] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let target = user.path().join("continue/config.yaml");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, duplicate).unwrap();
        let claude = user.path().join(".claude.json");
        let claude_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        fs::write(&claude, claude_before).unwrap();
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides: [("EMO_CONTINUE_CONFIG_PATH", target.clone())].into(),
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            dry_run: false,
        };

        let error = plan(&options).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("invalid YAML"), "{message}");
        assert_eq!(fs::read(&target).unwrap(), duplicate.as_bytes());
        assert_eq!(fs::read(&claude).unwrap(), claude_before.as_bytes());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

#[test]
fn registry_queries_and_setup_preview_are_read_only_and_redacted() {
    let root = tempfile::tempdir().unwrap();
    let private = root.path().join("private-location-canary");
    let qwen = root.path().join(".qwen");
    fs::create_dir(&qwen).unwrap();
    for (args, ok) in [
        (&["setup", "--dry-run"][..], true),
        (&["harness", "list"], true),
        (&["harness", "show", "cline"], true),
        (&["harness", "show", "opencode"], true),
        (&["harness", "show", "amp"], true),
        (&["harness", "show", "continue"], true),
        (&["harness", "show", "zed"], true),
        (&["harness", "show", "devin-local"], true),
        (&["harness", "show", "roo-code"], true),
        (&["harness", "show", "codewhale"], true),
        (&["harness", "show", "jcode"], true),
        (&["harness", "show", "deepcode"], true),
        (&["harness", "show", "oh-my-pi"], true),
        (&["harness", "show", "grok-build"], true),
        (&["harness", "show", "unknown-input-canary"], false),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_emo"))
            .env_clear()
            .env("HOME", root.path())
            .env("EMO_HOME", &private)
            .env("PATH", root.path())
            .env("CLINE_MCP_SETTINGS_PATH", private.join("cline.json"))
            .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
            .env("EMO_FEISHU_APP_SECRET", "env-value-canary")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), ok);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for hidden in [
            root.path().to_str().unwrap(),
            "private-location-canary",
            "unknown-input-canary",
            "env-value-canary",
        ] {
            assert!(!text.contains(hidden));
        }
        if !ok {
            assert!(text.contains("unsupported"));
        }
        if args == ["harness", "show", "opencode"] {
            assert!(
                text.contains(
                    "EMO_OPENCODE_CONFIG_DIR may create opencode.json in an empty override directory"
                ),
                "{text}"
            );
        }
        if args == ["harness", "show", "zed"] {
            assert!(
                text.contains("default: ~/.config/zed/settings.json"),
                "{text}"
            );
            assert!(text.contains("nonstandard Linux XDG_CONFIG_HOME"), "{text}");
        }
        if args == ["harness", "show", "oh-my-pi"] {
            assert!(text.contains("PI_CONFIG_DIR is home-relative"), "{text}");
            assert!(
                text.contains("PI_CODING_AGENT_DIR applies to the default profile"),
                "{text}"
            );
            assert!(
                text.contains("OMP_PROFILE wins over legacy PI_PROFILE"),
                "{text}"
            );
            assert!(
                text.contains("<config root>/profiles/<name>/agent/mcp.json"),
                "{text}"
            );
        }
        if args == ["harness", "show", "grok-build"] {
            assert!(text.contains("comment-preserving TOML"), "{text}");
            assert!(
                text.contains("disabled_mcp_servers containing emo"),
                "{text}"
            );
        }
        for (id, diagnostic) in [
            (
                "continue",
                "existing YAML with name, version and schema: v1 required",
            ),
            (
                "zed",
                "strict JSON only; JSONC is unsupported and fails closed",
            ),
            ("devin-local", "current Local 3.6 / v3000.3 path"),
            (
                "roo-code",
                "existing editor-globalStorage-specific file required",
            ),
        ] {
            if args == ["harness", "show", id] {
                assert!(text.contains(diagnostic), "{text}");
            }
        }
    }
    assert!(!private.exists());
    assert!(fs::read_dir(qwen).unwrap().next().is_none());
}
