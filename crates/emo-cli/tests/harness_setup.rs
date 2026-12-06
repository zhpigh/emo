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
        project_root: None,
        acknowledge_project_overrides: false,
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
        project_root: None,
        acknowledge_project_overrides: false,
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
fn jcode_home_writes_canonical_servers_in_the_redirected_user_config() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let jcode_home = user.path().join("custom-jcode");
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [("JCODE_HOME", jcode_home.clone())].into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        project_root: None,
        acknowledge_project_overrides: false,
        dry_run: false,
    };
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let mut report = plan(&options).unwrap();
    assert_eq!(report.detected_count(), 1);
    let jcode = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "jcode")
        .unwrap();
    assert!(jcode.detected);
    assert_eq!(jcode.evidence, ["official location override set"]);
    assert_eq!(jcode.config_path, jcode_home.join("mcp.json"));
    assert!(!user.path().join(".jcode/mcp.json").exists());

    apply(&mut report).unwrap();
    let target = jcode_home.join("mcp.json");
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let snapshot = fs::read(&target).unwrap();
    let config: Value = serde_json::from_slice(&snapshot).unwrap();
    assert_eq!(
        config["servers"]["emo"]["command"],
        std::env::current_exe().unwrap().to_str().unwrap()
    );
    assert_eq!(
        config["servers"]["emo"]["env"]["EMO_HOME"],
        home.path().to_str().unwrap()
    );
    assert!(config.get("mcpServers").is_none());
    apply(&mut plan(&options).unwrap()).unwrap();
    assert_eq!(fs::read(target).unwrap(), snapshot);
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
            project_root: None,
            acknowledge_project_overrides: false,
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
            project_root: None,
            acknowledge_project_overrides: false,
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
            project_root: None,
            acknowledge_project_overrides: false,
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
        ("PI_CODING_AGENT_DIR", agent_marker.clone(), false),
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
fn oh_my_pi_relative_agent_selector_cannot_target_the_project() {
    for (profile, valid) in [(None, false), (Some("work"), true)] {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("user");
        let project = root.path().join("project");
        let private = root.path().join("private-home");
        fs::create_dir_all(&project).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
        command
            .current_dir(&project)
            .env_clear()
            .env("HOME", &user)
            .env("PATH", root.path())
            .env("EMO_HOME", &private)
            .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
            .env("PI_CONFIG_DIR", ".config/omp")
            .env("PI_CODING_AGENT_DIR", "relative-agent")
            .args(["setup", "--dry-run"]);
        if let Some(profile) = profile {
            command.env("OMP_PROFILE", profile);
        }
        let output = command.output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.success(), valid, "{text}");
        if valid {
            assert!(text.contains("detected oh-my-pi"), "{text}");
        } else {
            assert!(
                text.contains("project-layer writes are not supported"),
                "{text}"
            );
            assert!(!text.contains("relative-agent"), "{text}");
        }
        assert!(!text.contains("detected Pi"), "{text}");
        assert!(!project.join("relative-agent").exists());
        assert!(!private.exists());
    }
}

#[test]
fn pi_selector_ownership_appearing_after_planning_aborts_apply_before_writes() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    let shared_agent = root.path().join("shared-agent");
    let planned_pi = shared_agent.join("mcp.json");
    let default_pi = user.join(".pi/agent/mcp.json");
    fs::create_dir_all(default_pi.parent().unwrap()).unwrap();
    fs::create_dir_all(&shared_agent).unwrap();
    let before = br#"{"keep":true}"#;
    fs::write(&planned_pi, before).unwrap();
    emo_store::FactStore::open(home.join("facts.db")).unwrap();
    let options = SetupOptions {
        user_home: user.clone(),
        config_overrides: [("PI_CODING_AGENT_DIR", shared_agent)].into(),
        emo_home: home.clone(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        project_root: None,
        acknowledge_project_overrides: false,
        dry_run: false,
    };
    let mut report = plan(&options).unwrap();
    assert_eq!(report.detected_count(), 1, "{report:?}");
    let pi = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "pi")
        .unwrap();
    assert!(pi.detected);
    assert_eq!(pi.config_path, planned_pi);

    // oh-my-pi evidence appears after planning. A fresh plan would keep Pi at
    // its default path and assign the shared agent directory to oh-my-pi.
    fs::create_dir_all(user.join(".omp/agent")).unwrap();
    let error = format!("{:#}", apply(&mut report).unwrap_err());
    assert!(error.contains("changed after planning"), "{error}");
    assert!(error.contains("before any write"), "{error}");
    assert_eq!(fs::read(&planned_pi).unwrap(), before);
    assert!(!default_pi.exists());
    assert!(!home.join("GUIDE.md").exists());
    assert!(!report.harnesses.iter().any(|harness| harness.configured));
}

#[test]
fn shared_pi_agent_selector_without_ownership_evidence_fails_before_writes() {
    for relative in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("home");
        let private = root.path().join("emo-home");
        let value = if relative {
            PathBuf::from("relative/private-agent")
        } else {
            root.path().join("absolute/private-agent")
        };
        let output = Command::new(env!("CARGO_BIN_EXE_emo"))
            .current_dir(root.path())
            .env_clear()
            .env("HOME", &user)
            .env("PATH", root.path())
            .env("EMO_HOME", &private)
            .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
            .env("PI_CODING_AGENT_DIR", &value)
            .args(["setup", "--dry-run"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "relative={relative}");
        let message = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(message.contains("PI_CODING_AGENT_DIR"), "{message}");
        assert!(message.contains("ambiguous"), "{message}");
        assert!(message.contains("mcp.json"), "{message}");
        assert!(message.contains("absolute path"), "{message}");
        assert!(
            !message.contains(value.to_string_lossy().as_ref()),
            "{message}"
        );
        assert!(!user.exists());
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
        project_root: None,
        acknowledge_project_overrides: false,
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
        (
            "pi/mcp.json",
            r#"{"mcpServers":{"other":{"disabled":true}},"mcpServers":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_PI_MCP_PATH"),
            true,
        ),
        (
            "t3/settings.json",
            r#"{"mcpServers":{"other":{"disabled":true}},"mcpServers":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_T3_CODE_SETTINGS_PATH"),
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
            project_root: None,
            acknowledge_project_overrides: false,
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
            project_root: None,
            acknowledge_project_overrides: false,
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
fn batch_55_clients_share_the_transaction_without_skills_or_policy_resets() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let pi = user.path().join("pi/mcp.json");
    let t3 = user.path().join("t3/settings.json");
    let gptme = user.path().join("gptme/config.toml");
    let goose = user.path().join("goose/config.yaml");
    for (path, before) in [
        (&pi, r#"{"mcpServers":{"other":{"command":"other"}}}"#),
        (&t3, r#"{"mcpServers":{"other":{"command":"other"}}}"#),
        (&gptme, "# keep\nmodel = 'other'\n"),
        (&goose, "# keep\nGOOSE_MODE: auto\nextensions: {}\n"),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, before).unwrap();
    }
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [
            ("EMO_PI_MCP_PATH", pi.clone()),
            ("EMO_T3_CODE_SETTINGS_PATH", t3.clone()),
            ("EMO_GPTME_CONFIG_PATH", gptme.clone()),
            ("EMO_GOOSE_CONFIG_PATH", goose.clone()),
        ]
        .into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        project_root: None,
        acknowledge_project_overrides: false,
        dry_run: false,
    };
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let mut report = plan(&options).unwrap();
    assert_eq!(report.detected_count(), 4);
    assert_eq!(report.guide_paths, [home.path().join("GUIDE.md")]);
    apply(&mut report).unwrap();
    for path in [&pi, &t3, &gptme, &goose] {
        let bytes = fs::read(path).unwrap();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(String::from_utf8_lossy(&bytes).contains("EMO_HOME"));
    }
    assert!(fs::read_to_string(&gptme).unwrap().contains("# keep"));
    assert!(
        fs::read_to_string(&goose)
            .unwrap()
            .contains("GOOSE_MODE: auto")
    );
    let snapshots: Vec<_> = [&pi, &t3, &gptme, &goose]
        .into_iter()
        .map(|path| fs::read(path).unwrap())
        .collect();
    apply(&mut plan(&options).unwrap()).unwrap();
    for (path, snapshot) in [&pi, &t3, &gptme, &goose].into_iter().zip(snapshots) {
        assert_eq!(fs::read(path).unwrap(), snapshot);
    }
}

#[test]
fn gptme_and_goose_errors_abort_planning_before_any_write() {
    for (relative, before, override_name, message) in [
        (
            "gptme/config.toml",
            "[mcp]\nenabled = true\nenabled = false\n",
            "EMO_GPTME_CONFIG_PATH",
            "invalid TOML",
        ),
        (
            "gptme/config.toml",
            "[mcp]\nenabled = false\n",
            "EMO_GPTME_CONFIG_PATH",
            "disabled",
        ),
        (
            "goose/config.yaml",
            "defaults: &defaults\n  cmd: other\nextensions:\n  emo:\n    <<: *defaults\n",
            "EMO_GOOSE_CONFIG_PATH",
            "merge keys",
        ),
        (
            "goose/config.yaml",
            "extensions:\n  emo:\n    name: first\n    name: second\n",
            "EMO_GOOSE_CONFIG_PATH",
            "duplicate mapping key",
        ),
        (
            "goose/config.yaml",
            "extensions:\n  emo: [unterminated\n",
            "EMO_GOOSE_CONFIG_PATH",
            "invalid YAML",
        ),
    ] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let target = user.path().join(relative);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, before).unwrap();
        let qwen = user.path().join(".qwen/settings.json");
        fs::create_dir_all(qwen.parent().unwrap()).unwrap();
        let qwen_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        fs::write(&qwen, qwen_before).unwrap();
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides: [(override_name, target.clone())].into(),
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            project_root: None,
            acknowledge_project_overrides: false,
            dry_run: false,
        };
        let error = plan(&options).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains(message), "{error}");
        assert_eq!(fs::read(&target).unwrap(), before.as_bytes());
        assert_eq!(fs::read(&qwen).unwrap(), qwen_before.as_bytes());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

#[test]
fn gptme_sibling_layers_abort_planning_before_any_write() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let target = user.path().join("gptme/config.toml");
    let local = user.path().join("gptme/config.local.toml");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, "[mcp]\nenabled = true\n").unwrap();
    fs::write(&local, "[mcp]\nenabled = false\n").unwrap();
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [("EMO_GPTME_CONFIG_PATH", target.clone())].into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        project_root: None,
        acknowledge_project_overrides: false,
        dry_run: false,
    };
    let error = format!("{:#}", plan(&options).unwrap_err());
    assert!(
        error.contains("sibling runtime/local config layers"),
        "{error}"
    );
    assert_eq!(fs::read(target).unwrap(), b"[mcp]\nenabled = true\n");
    assert_eq!(fs::read(local).unwrap(), b"[mcp]\nenabled = false\n");
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn gptme_sibling_layers_appearing_after_planning_abort_apply_before_writes() {
    for layer in ["config.runtime.toml", "config.local.toml"] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let target = user.path().join("gptme/config.toml");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let before = "# keep user config\nmodel = 'other'\n";
        fs::write(&target, before).unwrap();
        emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides: [("EMO_GPTME_CONFIG_PATH", target.clone())].into(),
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            // Sibling-layer validation must not depend on project-root scope.
            project_root: None,
            acknowledge_project_overrides: false,
            dry_run: false,
        };
        let mut report = plan(&options).unwrap();
        let sibling = target.with_file_name(layer);
        fs::write(&sibling, "[mcp]\nenabled = false\n").unwrap();

        let error = format!("{:#}", apply(&mut report).unwrap_err());
        assert!(
            error.contains("sibling runtime/local config layers"),
            "{layer}: {error}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), before);
        assert_eq!(
            fs::read_to_string(&sibling).unwrap(),
            "[mcp]\nenabled = false\n"
        );
        assert!(!home.path().join("GUIDE.md").exists());
        assert!(!report.harnesses.iter().any(|harness| harness.configured));
    }
}

#[test]
fn project_layer_emo_overrides_fail_closed_before_any_write() {
    for (
        case,
        user_relative,
        user_before,
        project_relative,
        project_before,
        override_name,
        label,
    ) in [
        (
            "pi",
            "pi/mcp.json",
            r#"{"mcpServers":{"other":{"command":"other"}}}"#,
            ".pi/mcp.json",
            r#"{"mcpServers":{"emo":{"enabled":false,"note":"project-canary"}}}"#,
            Some("EMO_PI_MCP_PATH"),
            "Pi",
        ),
        (
            "t3",
            "t3/settings.json",
            r#"{"mcpServers":{"other":{"command":"other"}},"projectSettingsOverrides":{"opaque-project-id":{"mcpServers":{"emo":{"command":"project-canary"}}}}}"#,
            "unused",
            "",
            Some("EMO_T3_CODE_SETTINGS_PATH"),
            "T3 Code",
        ),
        (
            "gptme",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            "gptme.toml",
            "# keep project config\n[[mcp.servers]]\nname = 'emo'\nenabled = false\nargs = ['project-canary']\n",
            Some("EMO_GPTME_CONFIG_PATH"),
            "gptme",
        ),
        (
            "gptme-local",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            "gptme.local.toml",
            "[mcp]\nenabled = false\n",
            Some("EMO_GPTME_CONFIG_PATH"),
            "gptme",
        ),
        (
            "gptme-auto-start",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            "gptme.toml",
            "[mcp]\nauto_start = false\n",
            Some("EMO_GPTME_CONFIG_PATH"),
            "gptme",
        ),
        (
            "gptme-local-auto-start",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            "gptme.local.toml",
            "mcp = { auto_start = false }\n",
            Some("EMO_GPTME_CONFIG_PATH"),
            "gptme",
        ),
        (
            "gptme-github-auto-start",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            ".github/gptme.toml",
            "[mcp]\nauto_start = false\n",
            Some("EMO_GPTME_CONFIG_PATH"),
            "gptme",
        ),
        (
            "gptme-github",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            ".github/gptme.toml",
            "mcp = { servers = [{ name = 'emo', enabled = false }] }\n",
            Some("EMO_GPTME_CONFIG_PATH"),
            "gptme",
        ),
        (
            "gptme-github-local",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            ".github/gptme.local.toml",
            "[mcp]\nenabled = false\n",
            Some("EMO_GPTME_CONFIG_PATH"),
            "gptme",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("home");
        let project = root.path().join("project");
        let home = root.path().join("emo-home");
        let user_config = user.join(user_relative);
        fs::create_dir_all(user_config.parent().unwrap()).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(&user_config, user_before).unwrap();
        let project_config = project.join(project_relative);
        if !project_config.ends_with("unused") {
            fs::create_dir_all(project_config.parent().unwrap()).unwrap();
            fs::write(&project_config, project_before).unwrap();
        }
        let claude = user.join(".claude.json");
        fs::write(&claude, b"{\"keep\":true}\n").unwrap();
        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert(override_name.unwrap(), user_config.clone());
        let options = SetupOptions {
            user_home: user,
            config_overrides: overrides,
            emo_home: home.clone(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            project_root: Some(project.clone()),
            acknowledge_project_overrides: false,
            dry_run: false,
        };

        let error = format!("{:#}", plan(&options).unwrap_err());
        assert!(error.contains(label), "{case}: {error}");
        assert!(
            error.contains("--acknowledge-project-overrides"),
            "{case}: {error}"
        );
        assert!(error.contains("may override or disable"), "{case}: {error}");
        assert!(
            !error.contains("project-canary"),
            "{case}: project contents leaked: {error}"
        );
        assert_eq!(fs::read(&user_config).unwrap(), user_before.as_bytes());
        assert_eq!(fs::read(&claude).unwrap(), b"{\"keep\":true}\n");
        if !project_config.ends_with("unused") {
            assert_eq!(
                fs::read(&project_config).unwrap(),
                project_before.as_bytes()
            );
        }
        assert!(!home.exists(), "{case}: failure must not create EMO_HOME");
    }
}

#[test]
fn acknowledged_project_layer_emo_overrides_warn_without_rewriting_them() {
    for (case, user_relative, user_before, project_relative, project_before, override_name) in [
        (
            "pi",
            "pi/mcp.json",
            r#"{"mcpServers":{"other":{"command":"other"}}}"#,
            ".pi/mcp.json",
            r#"{"mcpServers":{"emo":{"enabled":false}}}"#,
            "EMO_PI_MCP_PATH",
        ),
        (
            "t3",
            "t3/settings.json",
            r#"{"mcpServers":{"other":{"command":"other"}},"projectSettingsOverrides":{"opaque-project-id":{"mcpServers":{"emo":{"enabled":false}}}}}"#,
            "unused",
            "",
            "EMO_T3_CODE_SETTINGS_PATH",
        ),
        (
            "gptme",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            "gptme.toml",
            "[mcp]\nenabled = false\n",
            "EMO_GPTME_CONFIG_PATH",
        ),
        (
            "gptme-local",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            "gptme.local.toml",
            "[[mcp.servers]]\nname = 'emo'\nenabled = false\n",
            "EMO_GPTME_CONFIG_PATH",
        ),
        (
            "gptme-auto-start",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            "gptme.toml",
            "[mcp]\nauto_start = false\n",
            "EMO_GPTME_CONFIG_PATH",
        ),
        (
            "gptme-github",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            ".github/gptme.toml",
            "[mcp]\nenabled = false\n",
            "EMO_GPTME_CONFIG_PATH",
        ),
        (
            "gptme-github-local",
            "gptme/config.toml",
            "# keep user config\nmodel = 'other'\n",
            ".github/gptme.local.toml",
            "[[mcp.servers]]\nname = 'emo'\n",
            "EMO_GPTME_CONFIG_PATH",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("home");
        let project = root.path().join("project");
        let home = root.path().join("emo-home");
        let user_config = user.join(user_relative);
        fs::create_dir_all(user_config.parent().unwrap()).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(&user_config, user_before).unwrap();
        let project_config = project.join(project_relative);
        if !project_config.ends_with("unused") {
            fs::create_dir_all(project_config.parent().unwrap()).unwrap();
            fs::write(&project_config, project_before).unwrap();
        }
        emo_store::FactStore::open(home.join("facts.db")).unwrap();
        let options = SetupOptions {
            user_home: user,
            config_overrides: [(override_name, user_config.clone())].into(),
            emo_home: home,
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            project_root: Some(project.clone()),
            acknowledge_project_overrides: true,
            dry_run: false,
        };
        let mut report = plan(&options).unwrap();
        let steps = report.manual_steps.join("\n");
        assert!(steps.contains("WARNING:"), "{case}: {steps}");
        assert!(steps.contains("does not guarantee"), "{case}: {steps}");
        apply(&mut report).unwrap();
        if !project_config.ends_with("unused") {
            assert_eq!(
                fs::read(&project_config).unwrap(),
                project_before.as_bytes()
            );
        }
        let rendered = fs::read_to_string(&user_config).unwrap();
        assert!(rendered.contains("EMO_HOME"), "{case}: {rendered}");
        if case == "t3" {
            let value: Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(
                value["projectSettingsOverrides"],
                serde_json::from_str::<Value>(user_before).unwrap()["projectSettingsOverrides"]
            );
        }
    }
}

#[test]
fn setup_cli_requires_explicit_project_override_acknowledgment() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let project = root.path().join("project");
    let pi = user.join("pi/mcp.json");
    fs::create_dir_all(pi.parent().unwrap()).unwrap();
    fs::create_dir_all(project.join(".pi")).unwrap();
    fs::write(&pi, b"{}").unwrap();
    let project_before = br#"{"mcpServers":{"emo":{"enabled":false}}}"#;
    fs::write(project.join(".pi/mcp.json"), project_before).unwrap();
    let run = |acknowledge: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
        command
            .current_dir(&project)
            .env_clear()
            .env("HOME", &user)
            .env("PATH", root.path())
            .env("EMO_HOME", root.path().join("emo-home"))
            .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
            .env("EMO_PI_MCP_PATH", &pi)
            .args(["setup", "--dry-run"]);
        if acknowledge {
            command.arg("--acknowledge-project-overrides");
        }
        command.output().unwrap()
    };
    let denied = run(false);
    assert!(!denied.status.success());
    let denied = format!(
        "{}{}",
        String::from_utf8_lossy(&denied.stdout),
        String::from_utf8_lossy(&denied.stderr)
    );
    assert!(
        denied.contains("--acknowledge-project-overrides"),
        "{denied}"
    );
    assert_eq!(fs::read(&pi).unwrap(), b"{}");
    assert_eq!(
        fs::read(project.join(".pi/mcp.json")).unwrap(),
        project_before
    );

    let accepted = run(true);
    assert!(
        accepted.status.success(),
        "{}{}",
        String::from_utf8_lossy(&accepted.stdout),
        String::from_utf8_lossy(&accepted.stderr)
    );
    let accepted = String::from_utf8(accepted.stdout).unwrap();
    assert!(accepted.contains("WARNING:"), "{accepted}");
    assert!(accepted.contains("does not guarantee"), "{accepted}");
    assert_eq!(fs::read(&pi).unwrap(), b"{}", "dry run must not write");
    assert_eq!(
        fs::read(project.join(".pi/mcp.json")).unwrap(),
        project_before
    );
}

#[test]
fn malformed_project_layer_config_aborts_without_leaking_contents() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let project = root.path().join("project");
    let home = root.path().join("emo-home");
    let pi = user.join("pi/mcp.json");
    fs::create_dir_all(pi.parent().unwrap()).unwrap();
    fs::create_dir_all(project.join(".pi")).unwrap();
    fs::write(&pi, b"{}").unwrap();
    let canary = "private_project_canary";
    fs::write(project.join(".pi/mcp.json"), format!("{{\"{canary}\":")).unwrap();
    let options = SetupOptions {
        user_home: user,
        config_overrides: [("EMO_PI_MCP_PATH", pi.clone())].into(),
        emo_home: home.clone(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        project_root: Some(project),
        acknowledge_project_overrides: true,
        dry_run: false,
    };
    let error = format!("{:#}", plan(&options).unwrap_err());
    assert!(
        error.contains("project-layer config cannot be validated"),
        "{error}"
    );
    assert!(!error.contains(canary), "{error}");
    assert_eq!(fs::read(pi).unwrap(), b"{}");
    assert!(!home.exists());
}

#[test]
fn project_config_symlink_escapes_abort_planning_without_leaking_or_writing() {
    for parent_escape in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("home");
        let project = root.path().join("project");
        let outside = root.path().join("outside");
        let home = root.path().join("emo-home");
        let pi = user.join("pi/mcp.json");
        fs::create_dir_all(pi.parent().unwrap()).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(&pi, b"{}").unwrap();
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
        let options = SetupOptions {
            user_home: user,
            config_overrides: [("EMO_PI_MCP_PATH", pi.clone())].into(),
            emo_home: home.clone(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            project_root: Some(project),
            acknowledge_project_overrides: true,
            dry_run: false,
        };

        let error = format!("{:#}", plan(&options).unwrap_err());
        assert!(error.contains("symlink"), "{parent_escape}: {error}");
        assert!(
            !error.contains("private_canary"),
            "{parent_escape}: {error}"
        );
        assert_eq!(fs::read(&pi).unwrap(), b"{}");
        assert_eq!(fs::read(&outside_file).unwrap(), b"{\"private_canary\":");
        assert!(
            !home.exists(),
            "{parent_escape}: planning must not create EMO_HOME"
        );
    }
}

#[test]
fn project_override_appearing_after_planning_aborts_before_harness_writes() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let project = root.path().join("project");
    let home = root.path().join("emo-home");
    let pi = user.join("pi/mcp.json");
    fs::create_dir_all(pi.parent().unwrap()).unwrap();
    fs::create_dir_all(project.join(".pi")).unwrap();
    fs::write(&pi, b"{}").unwrap();
    emo_store::FactStore::open(home.join("facts.db")).unwrap();
    let options = SetupOptions {
        user_home: user,
        config_overrides: [("EMO_PI_MCP_PATH", pi.clone())].into(),
        emo_home: home.clone(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        project_root: Some(project.clone()),
        acknowledge_project_overrides: false,
        dry_run: false,
    };
    let mut report = plan(&options).unwrap();
    fs::write(
        project.join(".pi/mcp.json"),
        br#"{"mcpServers":{"emo":{"enabled":false}}}"#,
    )
    .unwrap();

    let error = format!("{:#}", apply(&mut report).unwrap_err());
    assert!(error.contains("changed after planning"), "{error}");
    assert!(error.contains("before any write"), "{error}");
    assert_eq!(fs::read(&pi).unwrap(), b"{}");
    assert!(!home.join("GUIDE.md").exists());
    assert!(!report.harnesses.iter().any(|harness| harness.configured));
}

#[test]
fn t3_project_override_appearing_after_acknowledged_plan_aborts_before_overwrite() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let project = root.path().join("project");
    let home = root.path().join("emo-home");
    let t3 = user.join("t3/settings.json");
    fs::create_dir_all(t3.parent().unwrap()).unwrap();
    fs::create_dir_all(&project).unwrap();
    fs::write(&t3, br#"{"keep":true}"#).unwrap();
    emo_store::FactStore::open(home.join("facts.db")).unwrap();
    let options = SetupOptions {
        user_home: user,
        config_overrides: [("EMO_T3_CODE_SETTINGS_PATH", t3.clone())].into(),
        emo_home: home.clone(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        project_root: Some(project),
        acknowledge_project_overrides: true,
        dry_run: false,
    };
    let mut report = plan(&options).unwrap();
    let appeared = br#"{"keep":true,"projectSettingsOverrides":{"opaque-project-id":{"mcpServers":{"emo":{"command":"private_project_canary"}}}}}"#;
    fs::write(&t3, appeared).unwrap();

    let error = format!("{:#}", apply(&mut report).unwrap_err());
    assert!(error.contains("changed after planning"), "{error}");
    assert!(error.contains("before any write"), "{error}");
    assert!(!error.contains("private_project_canary"), "{error}");
    assert_eq!(fs::read(&t3).unwrap(), appeared);
    assert!(!home.join("GUIDE.md").exists());
    assert!(!report.harnesses.iter().any(|harness| harness.configured));
}

#[test]
fn undetected_harness_project_config_does_not_block_detected_setup() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let project = root.path().join("project");
    let claude = user.join(".claude.json");
    fs::create_dir_all(&user).unwrap();
    fs::create_dir_all(project.join(".pi")).unwrap();
    fs::write(&claude, b"{\"keep\":true}\n").unwrap();
    fs::write(project.join(".pi/mcp.json"), b"{\"private_canary\":").unwrap();
    let options = SetupOptions {
        user_home: user,
        config_overrides: Default::default(),
        emo_home: root.path().join("emo-home"),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        project_root: Some(project),
        acknowledge_project_overrides: false,
        dry_run: true,
    };

    let report = plan(&options).unwrap();
    assert_eq!(report.detected_count(), 1, "{report:?}");
    assert_eq!(fs::read(claude).unwrap(), b"{\"keep\":true}\n");
}

#[test]
fn native_gptme_and_goose_path_redirects_are_honored_with_emo_overrides_winning() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let xdg = root.path().join("xdg");
    let goose_root = root.path().join("goose-root");
    let gptme = xdg.join("gptme/config.toml");
    let goose = goose_root.join("config/config.yaml");
    fs::create_dir_all(gptme.parent().unwrap()).unwrap();
    fs::create_dir_all(goose.parent().unwrap()).unwrap();
    fs::write(&gptme, "[mcp]\nenabled = true\n").unwrap();
    fs::write(&goose, "GOOSE_MODE: auto\nextensions: {}\n").unwrap();

    let run = |extra: &[(&str, &std::ffi::OsStr)]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
        command
            .env_clear()
            .env("HOME", &user)
            .env("PATH", root.path())
            .env("EMO_HOME", root.path().join("emo-home"))
            .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
            .env("XDG_CONFIG_HOME", &xdg)
            .env("GOOSE_PATH_ROOT", &goose_root)
            .args(["setup", "--dry-run"]);
        for (name, value) in extra {
            command.env(name, value);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let output = run(&[]);
    assert!(output.contains("harnesses detected: 2"), "{output}");
    assert!(output.contains("detected gptme"), "{output}");
    assert!(output.contains("detected Goose"), "{output}");
    assert!(!root.path().join("emo-home").exists());

    // An unrelated absolute XDG directory is not gptme installation evidence.
    fs::remove_dir_all(gptme.parent().unwrap()).unwrap();
    let output = run(&[]);
    assert!(output.contains("harnesses detected: 1"), "{output}");
    assert!(!output.contains("detected gptme"), "{output}");
    assert!(output.contains("detected Goose"), "{output}");

    // Malformed native-path files prove explicit emo overrides take precedence.
    fs::create_dir_all(gptme.parent().unwrap()).unwrap();
    fs::write(&gptme, "private_canary = !\n").unwrap();
    fs::write(&goose, "extensions: [unterminated\n").unwrap();
    let gptme_override = root.path().join("explicit-gptme.toml");
    let goose_override = root.path().join("explicit-goose.yaml");
    fs::write(&gptme_override, "[mcp]\nenabled = true\n").unwrap();
    fs::write(&goose_override, "GOOSE_MODE: auto\nextensions: {}\n").unwrap();
    let output = run(&[
        ("EMO_GPTME_CONFIG_PATH", gptme_override.as_os_str()),
        ("EMO_GOOSE_CONFIG_PATH", goose_override.as_os_str()),
    ]);
    assert!(output.contains("harnesses detected: 2"), "{output}");
    assert!(!output.contains("private_canary"));
    assert!(!root.path().join("emo-home").exists());
}

#[test]
fn native_pi_and_t3_path_redirects_are_honored_with_emo_overrides_winning() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let project = root.path().join("project");
    let pi_dir = root.path().join("pi-agent");
    let t3_home = root.path().join("t3-home");
    let pi = pi_dir.join("mcp.json");
    let t3 = t3_home.join("userdata/settings.json");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(pi.parent().unwrap()).unwrap();
    fs::create_dir_all(t3.parent().unwrap()).unwrap();
    fs::write(&pi, b"{}").unwrap();
    fs::write(&t3, b"{}").unwrap();
    let default_pi = user.join(".pi/agent/mcp.json");
    let default_t3 = user.join(".t3/userdata/settings.json");
    fs::create_dir_all(default_pi.parent().unwrap()).unwrap();
    fs::create_dir_all(default_t3.parent().unwrap()).unwrap();
    fs::write(&default_pi, b"{\"default_pi_canary\":").unwrap();
    fs::write(&default_t3, b"{\"default_t3_canary\":").unwrap();

    let run = |extra: &[(&str, &std::ffi::OsStr)]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
        command
            .current_dir(&project)
            .env_clear()
            .env("HOME", &user)
            .env("PATH", root.path())
            .env("EMO_HOME", root.path().join("emo-home"))
            .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
            .env("PI_CODING_AGENT_DIR", &pi_dir)
            .env("T3CODE_HOME", &t3_home)
            .args(["setup", "--dry-run"]);
        for (name, value) in extra {
            command.env(name, value);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let output = run(&[]);
    assert!(output.contains("detected Pi"), "{output}");
    assert!(output.contains("detected T3 Code"), "{output}");
    assert!(!output.contains("detected oh-my-pi"), "{output}");
    assert!(!output.contains("default_pi_canary"), "{output}");
    assert!(!output.contains("default_t3_canary"), "{output}");
    assert!(!root.path().join("emo-home").exists());

    // Explicit emo exact-file overrides take precedence over malformed native
    // redirect targets, just as they do for the other native path variables.
    fs::write(&pi, b"{\"native_pi_canary\":").unwrap();
    fs::write(&t3, b"{\"native_t3_canary\":").unwrap();
    let explicit_pi = root.path().join("explicit-pi.json");
    let explicit_t3 = root.path().join("explicit-t3.json");
    fs::write(&explicit_pi, b"{}").unwrap();
    fs::write(&explicit_t3, b"{}").unwrap();
    let output = run(&[
        (
            "PI_CODING_AGENT_DIR",
            std::ffi::OsStr::new("relative/native-pi"),
        ),
        ("T3CODE_HOME", std::ffi::OsStr::new("relative/native-t3")),
        ("EMO_PI_MCP_PATH", explicit_pi.as_os_str()),
        ("EMO_T3_CODE_SETTINGS_PATH", explicit_t3.as_os_str()),
    ]);
    assert!(output.contains("detected Pi"), "{output}");
    assert!(output.contains("detected T3 Code"), "{output}");
    assert!(!output.contains("detected oh-my-pi"), "{output}");
    assert!(!output.contains("native_pi_canary"), "{output}");
    assert!(!output.contains("native_t3_canary"), "{output}");
}

#[test]
fn native_pi_and_t3_redirected_writes_leave_default_paths_untouched() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let project = root.path().join("project");
    let home = root.path().join("emo-home");
    let pi = root.path().join("pi-agent/mcp.json");
    let t3 = root.path().join("t3-home/userdata/settings.json");
    let default_pi = user.join(".pi/agent/mcp.json");
    let default_t3 = user.join(".t3/userdata/settings.json");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(default_pi.parent().unwrap()).unwrap();
    fs::create_dir_all(default_t3.parent().unwrap()).unwrap();
    fs::write(&default_pi, b"{\"default_pi_canary\":").unwrap();
    fs::write(&default_t3, b"{\"default_t3_canary\":").unwrap();
    emo_store::FactStore::open(home.join("facts.db")).unwrap();
    let options = SetupOptions {
        user_home: user,
        config_overrides: [
            ("EMO_PI_MCP_PATH", pi.clone()),
            ("EMO_T3_CODE_SETTINGS_PATH", t3.clone()),
        ]
        .into(),
        emo_home: home,
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        project_root: Some(project),
        acknowledge_project_overrides: false,
        dry_run: false,
    };

    let mut report = plan(&options).unwrap();
    assert_eq!(report.detected_count(), 2, "{report:?}");
    apply(&mut report).unwrap();
    let pi_value: Value = serde_json::from_slice(&fs::read(&pi).unwrap()).unwrap();
    let t3_value: Value = serde_json::from_slice(&fs::read(&t3).unwrap()).unwrap();
    let expected_command = std::env::current_exe().unwrap();
    assert_eq!(
        pi_value["mcpServers"]["emo"]["command"],
        expected_command.to_str().unwrap()
    );
    assert_eq!(
        t3_value["mcpServers"]["emo"]["command"],
        expected_command.to_str().unwrap()
    );
    assert_eq!(fs::read(&default_pi).unwrap(), b"{\"default_pi_canary\":");
    assert_eq!(fs::read(&default_t3).unwrap(), b"{\"default_t3_canary\":");
}

#[test]
fn invalid_native_path_redirects_fail_without_echoing_values() {
    let root = tempfile::tempdir().unwrap();
    for (name, value) in [
        ("PI_CODING_AGENT_DIR", "relative/private-pi-value"),
        ("PI_CODING_AGENT_DIR", ""),
        ("T3CODE_HOME", "relative/private-t3-value"),
        ("T3CODE_HOME", ""),
        ("JCODE_HOME", "relative/private-jcode-value"),
        ("JCODE_HOME", ""),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_emo"))
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path().join("home"))
            .env("PATH", root.path())
            .env("EMO_HOME", root.path().join("emo-home"))
            .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
            .env(name, value)
            .args(["setup", "--dry-run"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{name}");
        let message = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(message.contains(name), "{message}");
        assert!(message.contains("absolute path"), "{message}");
        if name == "PI_CODING_AGENT_DIR" {
            assert!(message.contains("ambiguous"), "{message}");
        }
        if !value.is_empty() {
            assert!(!message.contains(value), "{message}");
        }
        assert!(!root.path().join("emo-home").exists());
    }
}

#[test]
fn goose_xdg_config_home_redirect_uses_the_etcetera_default() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let xdg = root.path().join("xdg");
    let goose = xdg.join("goose/config.yaml");
    fs::create_dir_all(goose.parent().unwrap()).unwrap();
    fs::write(&goose, "GOOSE_MODE: auto\nextensions: {}\n").unwrap();
    // The former native macOS spelling must not be selected or parsed.
    let legacy = user.join("Library/Application Support/Block/goose/config.yaml");
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    fs::write(&legacy, "extensions: [unterminated\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_emo"))
        .current_dir(root.path())
        .env_clear()
        .env("HOME", &user)
        .env("PATH", root.path())
        .env("EMO_HOME", root.path().join("emo-home"))
        .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["setup", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let output = String::from_utf8(output.stdout).unwrap();
    assert!(output.contains("detected Goose"), "{output}");
    assert!(!root.path().join("emo-home").exists());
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
        (&["harness", "show", "pi"], true),
        (&["harness", "show", "t3-code"], true),
        (&["harness", "show", "gptme"], true),
        (&["harness", "show", "goose"], true),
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
            (
                "pi",
                "any project .pi/mcp.json mcpServers.emo entry at the current workspace root, including enabled=false, may override or disable the user-scope server",
            ),
            (
                "t3-code",
                "projectSettingsOverrides emo entry in the effective settings file",
            ),
            (
                "gptme",
                "workspace/.github gptme.toml and sibling gptme.local.toml emo overrides or MCP disablement",
            ),
            ("goose", "aliases, tags and merge keys are rejected"),
        ] {
            if args == ["harness", "show", id] {
                assert!(text.contains(diagnostic), "{text}");
            }
        }
    }
    assert!(!private.exists());
    assert!(fs::read_dir(qwen).unwrap().next().is_none());
}
