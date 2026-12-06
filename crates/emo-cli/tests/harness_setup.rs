use std::{fs, os::unix::fs::PermissionsExt, process::Command};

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
fn batch_53_clients_share_the_transaction_without_getting_skills() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let copilot = user.path().join("batch53/copilot/mcp-config.json");
    let amazon_q = user.path().join("batch53/amazon-q/mcp.json");
    let kilo = user.path().join("batch53/kilo/kilo.json");
    let openclaw = user.path().join("batch53/openclaw/openclaw.json");
    let hermes = user.path().join("batch53/hermes/config.yaml");
    for (path, before) in [
        (
            &copilot,
            r#"{"theme":"dark","mcpServers":{"other":{"command":"other"}}}"#,
        ),
        (
            &amazon_q,
            r#"{"theme":"dark","mcpServers":{"other":{"command":"other"}}}"#,
        ),
        (
            &kilo,
            r#"{"theme":"dark","mcp":{"other":{"command":"other"}}}"#,
        ),
        (
            &openclaw,
            r#"{"theme":"dark","mcp":{"servers":{"other":{"command":"other"}}}}"#,
        ),
        (
            &hermes,
            "# keep this user comment\ndefaults: &defaults\n  model: fixture-model\nmcp_servers:\n  other:\n    command: other\n<<: *defaults\n",
        ),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, before).unwrap();
    }
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [
            ("EMO_COPILOT_MCP_PATH", copilot.clone()),
            ("EMO_AMAZON_Q_MCP_PATH", amazon_q.clone()),
            ("EMO_KILO_CONFIG_PATH", kilo.clone()),
            ("EMO_OPENCLAW_CONFIG_PATH", openclaw.clone()),
            ("EMO_HERMES_CONFIG_PATH", hermes.clone()),
        ]
        .into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        dry_run: false,
    };
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let mut report = plan(&options).unwrap();
    assert_eq!(report.detected_count(), 5);
    apply(&mut report).unwrap();
    assert_eq!(report.guide_paths, [home.path().join("GUIDE.md")]);
    assert!(
        report
            .harnesses
            .iter()
            .all(|item| !item.detected || item.configured)
    );

    let copilot_json: Value = serde_json::from_slice(&fs::read(&copilot).unwrap()).unwrap();
    assert_eq!(copilot_json["theme"], "dark");
    assert_eq!(copilot_json["mcpServers"]["other"]["command"], "other");
    assert_eq!(copilot_json["mcpServers"]["emo"]["type"], "local");
    assert_eq!(
        copilot_json["mcpServers"]["emo"]["tools"],
        serde_json::json!([
            "list_channels",
            "list_conversations",
            "read_messages",
            "send_message"
        ])
    );
    let amazon_json: Value = serde_json::from_slice(&fs::read(&amazon_q).unwrap()).unwrap();
    assert_eq!(amazon_json["mcpServers"]["other"]["command"], "other");
    assert_eq!(
        amazon_json["mcpServers"]["emo"]["env"]["EMO_HOME"],
        home.path().to_str().unwrap()
    );
    let kilo_json: Value = serde_json::from_slice(&fs::read(&kilo).unwrap()).unwrap();
    assert_eq!(kilo_json["mcp"]["other"]["command"], "other");
    assert_eq!(kilo_json["mcp"]["emo"]["type"], "local");
    assert_eq!(kilo_json["mcp"]["emo"]["enabled"], true);
    assert_eq!(
        kilo_json["mcp"]["emo"]["command"],
        serde_json::json!([std::env::current_exe().unwrap().to_str().unwrap()])
    );
    let openclaw_json: Value = serde_json::from_slice(&fs::read(&openclaw).unwrap()).unwrap();
    assert_eq!(openclaw_json["mcp"]["servers"]["other"]["command"], "other");
    assert_eq!(openclaw_json["mcp"]["servers"]["emo"]["enabled"], true);
    let hermes_yaml = fs::read_to_string(&hermes).unwrap();
    assert!(hermes_yaml.contains("# keep this user comment"));
    assert!(hermes_yaml.contains("model: fixture-model"));
    assert!(hermes_yaml.contains("<<: *defaults"));
    assert!(hermes_yaml.contains("other:"));
    assert!(hermes_yaml.contains("emo:"));
    assert!(!hermes_yaml.contains("lazy:"));

    let paths = [&copilot, &amazon_q, &kilo, &openclaw, &hermes];
    for path in paths {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let first: Vec<Vec<u8>> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
    apply(&mut plan(&options).unwrap()).unwrap();
    let second: Vec<Vec<u8>> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
    assert_eq!(first, second, "batch-53 configs must be byte-idempotent");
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
    assert!(
        message.contains("multiple supported config files"),
        "{message}"
    );
    assert!(message.contains("settings.jsonc"), "{message}");
    assert!(
        !message.contains(user.path().to_str().unwrap()),
        "{message}"
    );
    assert!(
        !message.contains(amp.parent().unwrap().to_str().unwrap()),
        "{message}"
    );
    assert_eq!(fs::read(&qwen).unwrap(), qwen_before.as_bytes());
    assert_eq!(fs::read(&amp).unwrap(), amp_before);
    assert_eq!(fs::read(&amp_jsonc).unwrap(), b"{}");
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn opencode_jsonc_only_override_aborts_planning_before_any_write() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let config_dir = user.path().join("custom-opencode");
    fs::create_dir_all(&config_dir).unwrap();
    let json = config_dir.join("opencode.json");
    let jsonc = config_dir.join("opencode.jsonc");
    let jsonc_before = b"{\n  // intentional-jsonc-canary\n}\n";
    fs::write(&jsonc, jsonc_before).unwrap();
    let claude = user.path().join(".claude.json");
    let claude_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
    fs::write(&claude, claude_before).unwrap();
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [("EMO_OPENCODE_CONFIG_DIR", config_dir.clone())].into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        dry_run: false,
    };

    let error = plan(&options).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("OpenCode config is ambiguous"),
        "{message}"
    );
    assert!(
        message.contains("multiple supported config files"),
        "{message}"
    );
    assert!(message.contains("opencode.jsonc"), "{message}");
    assert!(
        !message.contains(user.path().to_str().unwrap()),
        "{message}"
    );
    assert!(!message.contains(config_dir.to_str().unwrap()), "{message}");
    assert!(
        !message.contains(home.path().to_str().unwrap()),
        "{message}"
    );
    assert!(
        !json.exists(),
        "setup must not create a second active filename"
    );
    assert_eq!(fs::read(&jsonc).unwrap(), jsonc_before);
    assert_eq!(fs::read(&claude).unwrap(), claude_before.as_bytes());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn kilo_alternate_config_ambiguity_aborts_planning_before_any_write() {
    for alternate in ["kilo.jsonc", "config.json"] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let kilo = user.path().join("kilo/kilo.json");
        let alternate_path = kilo.parent().unwrap().join(alternate);
        fs::create_dir_all(kilo.parent().unwrap()).unwrap();
        let kilo_before = r#"{"mcp":{"other":{"command":"other"}}}"#;
        fs::write(&kilo, kilo_before).unwrap();
        fs::write(&alternate_path, b"{}").unwrap();
        let claude = user.path().join(".claude.json");
        let claude_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        fs::write(&claude, claude_before).unwrap();
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides: [("EMO_KILO_CONFIG_PATH", kilo.clone())].into(),
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            dry_run: false,
        };

        let error = plan(&options).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("Kilo Code CLI config is ambiguous"),
            "{message}"
        );
        assert!(
            message.contains("multiple supported config files"),
            "{message}"
        );
        assert!(message.contains(alternate), "{message}");
        assert!(
            !message.contains(user.path().to_str().unwrap()),
            "{message}"
        );
        assert!(
            !message.contains(kilo.parent().unwrap().to_str().unwrap()),
            "{message}"
        );
        assert_eq!(fs::read(&kilo).unwrap(), kilo_before.as_bytes());
        assert_eq!(fs::read(&alternate_path).unwrap(), b"{}");
        assert_eq!(fs::read(&claude).unwrap(), claude_before.as_bytes());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

#[test]
fn kilo_jsonc_only_default_is_not_detected_or_written() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let kilo_jsonc = user.path().join(".config/kilo/kilo.jsonc");
    fs::create_dir_all(kilo_jsonc.parent().unwrap()).unwrap();
    fs::write(&kilo_jsonc, b"{}").unwrap();
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [].into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        dry_run: false,
    };

    let report = plan(&options).unwrap();
    assert_eq!(report.detected_count(), 0);
    assert_eq!(fs::read(&kilo_jsonc).unwrap(), b"{}");
    assert!(!kilo_jsonc.with_extension("json").exists());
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
            "copilot/mcp-config.json",
            r#"{"mcpServers":{"other":{"disabled":true}},"mcpServers":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_COPILOT_MCP_PATH"),
            true,
        ),
        (
            "amazon-q/mcp.json",
            r#"{"mcpServers":{"other":{"disabled":true}},"mcpServers":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_AMAZON_Q_MCP_PATH"),
            true,
        ),
        (
            "kilo/kilo.json",
            r#"{"mcp":{"other":{"disabled":true}},"mcp":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_KILO_CONFIG_PATH"),
            true,
        ),
        (
            "openclaw/openclaw.json",
            r#"{"mcp":{"servers":{"other":{"disabled":true}},"servers":{"emo":{"command":"shadow"}}}}"#,
            Some("EMO_OPENCLAW_CONFIG_PATH"),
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
fn openclaw_include_ambiguity_aborts_planning_before_any_write() {
    for (target_json, included_name, included_json) in [
        (
            r#"{"$include":"./root.json","mcp":{"servers":{"other":{"command":"other"}}}}"#,
            "root.json",
            r#"{"mcp":{"servers":{"emo":{"enabled":false,"command":"/managed/bin/emo-mcp"}}}}"#,
        ),
        (
            r#"{"mcp":{"$include":"./mcp.json","servers":{"other":{"command":"other"}}}}"#,
            "mcp.json",
            r#"{"servers":{"emo":{"enabled":false,"command":"/managed/bin/emo-mcp"}}}"#,
        ),
        (
            r#"{"mcp":{"servers":{"$include":"./servers.json","other":{"command":"other"}}}}"#,
            "servers.json",
            r#"{"emo":{"enabled":false,"command":"/managed/bin/emo-mcp"}}"#,
        ),
    ] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let target = user.path().join("openclaw/openclaw.json");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, target_json).unwrap();
        let included = target.parent().unwrap().join(included_name);
        fs::write(&included, included_json).unwrap();

        let claude = user.path().join(".claude.json");
        let claude_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        fs::write(&claude, claude_before).unwrap();
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides: [("EMO_OPENCLAW_CONFIG_PATH", target.clone())].into(),
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            dry_run: false,
        };

        let error = plan(&options).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("$include"), "{message}");
        assert!(
            message.contains("effective server configuration"),
            "{message}"
        );
        assert!(!message.contains(included_name), "{message}");
        assert!(!message.contains("/managed/bin/emo-mcp"), "{message}");
        assert!(
            !message.contains(user.path().to_str().unwrap()),
            "{message}"
        );
        assert_eq!(fs::read(&target).unwrap(), target_json.as_bytes());
        assert_eq!(fs::read(&included).unwrap(), included_json.as_bytes());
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
fn hermes_yaml_errors_abort_planning_before_any_write() {
    for invalid in [
        "model: first\nmodel: second\n",
        "model: [unterminated\n",
        "mcp_servers: []\n",
        "defaults: &defaults\n  model: first\n  model: second\nmcp_servers: {}\n<<: *defaults\n",
        "first: &first\n  model: first\nsecond: &second\n  model: second\n<<: *first\n<<: *second\n",
    ] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let target = user.path().join("hermes/config.yaml");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, invalid).unwrap();
        let claude = user.path().join(".claude.json");
        let claude_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        fs::write(&claude, claude_before).unwrap();
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides: [("EMO_HERMES_CONFIG_PATH", target.clone())].into(),
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            dry_run: false,
        };

        let error = plan(&options).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("YAML") || message.contains("mcp_servers"),
            "{message}"
        );
        assert_eq!(fs::read(&target).unwrap(), invalid.as_bytes());
        assert_eq!(fs::read(&claude).unwrap(), claude_before.as_bytes());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

#[test]
fn hermes_yaml_11_key_errors_abort_planning_before_any_write() {
    for invalid in [
        "settings: {y: first, yes: second}\n",
        "settings: {Y: first, YES: second}\n",
        "settings: {n: first, no: second}\n",
        "settings: {N: first, NO: second}\n",
        "settings: {yes: first, true: second}\n",
        "settings:\n  &label theme: first\n  *label : second\n",
    ] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let target = user.path().join("hermes/config.yaml");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, invalid).unwrap();
        let claude = user.path().join(".claude.json");
        let claude_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        fs::write(&claude, claude_before).unwrap();
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides: [("EMO_HERMES_CONFIG_PATH", target.clone())].into(),
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            dry_run: false,
        };

        let error = plan(&options).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("invalid YAML"), "{message}");
        assert!(!message.contains("first"), "{message}");
        assert!(!message.contains("second"), "{message}");
        assert!(!message.contains("label"), "{message}");
        assert_eq!(fs::read(&target).unwrap(), invalid.as_bytes());
        assert_eq!(fs::read(&claude).unwrap(), claude_before.as_bytes());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

#[test]
fn hermes_merge_errors_abort_planning_before_any_write() {
    for ambiguous in [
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
        r#"defaults: &defaults
  emo:
    command: shadow-secret-canary
  other:
    command: keep-secret-canary
mcp_servers:
  <<: *defaults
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
        r#"defaults: &defaults
  model: fixture-model
mcp_servers: &shared
  other:
    command: keep-secret-canary
backup: *shared
<<: *defaults
"#,
        r#"defaults: &defaults
  model: fixture-model
mcp_servers:
  emo:
    command: shadow-secret-canary
<<: *defaults
"#,
    ] {
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let target = user.path().join("hermes/config.yaml");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, ambiguous).unwrap();
        let claude = user.path().join(".claude.json");
        let claude_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        fs::write(&claude, claude_before).unwrap();
        let options = SetupOptions {
            user_home: user.path().into(),
            config_overrides: [("EMO_HERMES_CONFIG_PATH", target.clone())].into(),
            emo_home: home.path().into(),
            mcp_command: std::env::current_exe().unwrap(),
            daemon_command: None,
            path_entries: vec![],
            dry_run: false,
        };

        let error = plan(&options).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("aliases or merge keys")
                || message.contains("existing emo entry differs"),
            "{message}"
        );
        assert!(!message.contains("shadow-secret-canary"), "{message}");
        assert!(!message.contains("keep-secret-canary"), "{message}");
        assert!(!message.contains("direct-secret-canary"), "{message}");
        assert!(!message.contains("defaults"), "{message}");
        assert!(!message.contains("shared"), "{message}");
        assert_eq!(fs::read(&target).unwrap(), ambiguous.as_bytes());
        assert_eq!(fs::read(&claude).unwrap(), claude_before.as_bytes());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

#[test]
fn hermes_document_root_anchor_aborts_planning_before_any_write() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let target = user.path().join("hermes/config.yaml");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    let original = "&root\nmodel: fixture-model\nbackup: *root\n";
    fs::write(&target, original).unwrap();

    let claude = user.path().join(".claude.json");
    let claude_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
    fs::write(&claude, claude_before).unwrap();
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [("EMO_HERMES_CONFIG_PATH", target.clone())].into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        dry_run: false,
    };

    let error = plan(&options).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("document root"), "{message}");
    assert!(!message.contains("fixture-model"), "{message}");
    assert!(
        !message.contains(user.path().to_str().unwrap()),
        "{message}"
    );
    assert_eq!(fs::read(&target).unwrap(), original.as_bytes());
    assert_eq!(fs::read(&claude).unwrap(), claude_before.as_bytes());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn hermes_tagged_document_root_anchor_aborts_planning_before_any_write() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let target = user.path().join("hermes/config.yaml");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    let original = "!!map &root\nmcp_servers: {}\nbackup: *root\n";
    fs::write(&target, original).unwrap();

    let claude = user.path().join(".claude.json");
    let claude_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
    fs::write(&claude, claude_before).unwrap();
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [("EMO_HERMES_CONFIG_PATH", target.clone())].into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        dry_run: false,
    };

    let error = plan(&options).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("document root"), "{message}");
    assert!(!message.contains(original), "{message}");
    assert_eq!(fs::read(&target).unwrap(), original.as_bytes());
    assert_eq!(fs::read(&claude).unwrap(), claude_before.as_bytes());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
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
        (&["harness", "show", "github-copilot-cli"], true),
        (&["harness", "show", "amazon-q-developer-cli"], true),
        (&["harness", "show", "kilocode"], true),
        (&["harness", "show", "openclaw"], true),
        (&["harness", "show", "hermes-agent"], true),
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
            assert!(
                text.contains("an existing opencode.jsonc fails closed"),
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
                "github-copilot-cli",
                "default detection requires an existing user config",
            ),
            (
                "amazon-q-developer-cli",
                "certified only for the built-in default agent's legacy global mcp.json",
            ),
            (
                "kilocode",
                "default detection requires an existing kilo.json",
            ),
            ("openclaw", "normal JSON5 fails closed"),
            (
                "hermes-agent",
                "lazy mode is omitted without a prior live schema cache",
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
