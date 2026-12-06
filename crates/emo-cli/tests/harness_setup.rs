use std::{
    collections::BTreeMap,
    fs,
    os::unix::ffi::OsStrExt,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime},
};

use emo_cli::setup::{SetupOptions, SkippedHarnesses, apply, plan, plan_strict};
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
        project_root: None,
        acknowledge_project_overrides: false,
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

fn legacy_open_interpreter_is_not_reported_configured_or_modified() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let interpreter = bin.path().join("interpreter");
    fs::write(&interpreter, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&interpreter, fs::Permissions::from_mode(0o755)).unwrap();
    let config_dir = user.path().join(".openinterpreter");
    fs::create_dir_all(config_dir.join("profiles")).unwrap();
    let yaml = config_dir.join("config.yaml");
    let profile = config_dir.join("profiles/default.yaml");
    let stale_toml = config_dir.join("config.toml");
    fs::write(&yaml, b"model: legacy\n").unwrap();
    fs::write(&profile, b"model: legacy\n").unwrap();
    let stale = b"[mcp_servers.emo]\ncommand = 'stale'\n";
    fs::write(&stale_toml, stale).unwrap();
    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [].into(),
        emo_home: home.path().into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![bin.path().into()],
        project_root: None,
        acknowledge_project_overrides: false,
        dry_run: false,
    };
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let mut report = plan(&options).unwrap();
    let harness = report
        .harnesses
        .iter()
        .find(|harness| harness.harness.id == "open-interpreter")
        .unwrap();
    assert!(!harness.detected);
    assert!(!harness.configured);
    apply(&mut report).unwrap();
    assert!(
        !report
            .harnesses
            .iter()
            .find(|harness| harness.harness.id == "open-interpreter")
            .unwrap()
            .configured
    );
    assert_eq!(fs::read(&yaml).unwrap(), b"model: legacy\n");
    assert_eq!(fs::read(&profile).unwrap(), b"model: legacy\n");
    assert_eq!(fs::read(&stale_toml).unwrap(), stale);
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
    let error = plan_strict(&options).unwrap_err();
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

/// D2: an ambiguous client is isolated by default, its reason is reported, and
/// the healthy clients still run. The ambiguous and healthy files are compared
/// byte-for-byte around the whole plan/apply cycle.
#[test]
fn an_ambiguous_client_is_isolated_by_default_and_healthy_clients_still_run() {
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

    let mut report = plan(&options).unwrap();
    let amp_report = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "amp")
        .unwrap();
    assert!(
        amp_report.detected,
        "the ambiguous client is still detected"
    );
    let reason = amp_report.skipped_reason.as_deref().unwrap();
    assert!(reason.contains("ambiguous config"), "{reason}");
    assert!(reason.contains("settings.jsonc"), "{reason}");
    assert!(
        !reason.contains("amp.mcpServers"),
        "the isolation reason must not echo configuration contents: {reason}"
    );
    let qwen_report = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "qwen-code")
        .unwrap();
    assert!(qwen_report.detected);
    assert!(qwen_report.skipped_reason.is_none());

    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    apply(&mut report).unwrap();

    let qwen_after = fs::read_to_string(&qwen).unwrap();
    let parsed = emo_harness::parse_jsonc(&qwen_after).unwrap();
    assert_eq!(parsed["mcpServers"]["other"]["command"], "other");
    assert!(
        parsed["mcpServers"]["emo"]["command"].is_string(),
        "the healthy client must be written: {qwen_after}"
    );
    assert_eq!(fs::read(&amp).unwrap(), amp_before);
    assert_eq!(fs::read(&amp_jsonc).unwrap(), b"{}");
    assert!(
        !report
            .harnesses
            .iter()
            .find(|item| item.harness.id == "amp")
            .unwrap()
            .configured,
        "an isolated client must not be reported configured"
    );
    assert!(
        report
            .harnesses
            .iter()
            .find(|item| item.harness.id == "qwen-code")
            .unwrap()
            .configured,
        "a healthy client is written"
    );
}

#[test]

fn codebuddy_jsonc_mcp_json_is_configured_and_mcp_jsonc_is_irrelevant() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let config = user.path().join(".codebuddy/.mcp.json");
    let sibling = config.with_extension("jsonc");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let before = "{\n  // preserve this user comment\n  \"mcpServers\": {\n    \"other\": {\"command\": \"other\"},\n  },\n}\n";
    fs::write(&config, before).unwrap();
    let sibling_before = br#"{"mcpServers":{"emo":{"command":"shadow"}}}"#;
    fs::write(&sibling, sibling_before).unwrap();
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
    let harness = report
        .harnesses
        .iter()
        .find(|harness| harness.harness.id == "codebuddy-cli")
        .unwrap();
    assert!(harness.detected);
    assert_eq!(harness.config_path, config);
    assert_eq!(harness.evidence, ["user config present"]);
    apply(&mut report).unwrap();
    let rendered = fs::read_to_string(&config).unwrap();
    assert!(rendered.contains("// preserve this user comment"));
    let parsed = emo_harness::parse_jsonc(&rendered).unwrap();
    assert_eq!(parsed["mcpServers"]["other"]["command"], "other");
    assert_eq!(parsed["mcpServers"]["emo"]["type"], "stdio");
    assert_eq!(fs::read(&sibling).unwrap(), sibling_before);
    assert!(
        report
            .harnesses
            .iter()
            .find(|harness| harness.harness.id == "codebuddy-cli")
            .unwrap()
            .configured
    );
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
        project_root: None,
        acknowledge_project_overrides: false,
        dry_run: false,
    };

    let error = plan_strict(&options).unwrap_err();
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
            project_root: None,
            acknowledge_project_overrides: false,
            dry_run: false,
        };

        let error = plan_strict(&options).unwrap_err();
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
        project_root: None,
        acknowledge_project_overrides: false,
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
        (
            "open-interpreter/config.toml",
            "model = \"first\"\nmodel = \"second\"\n",
            Some("EMO_OPEN_INTERPRETER_CONFIG_PATH"),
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
        if target_path
            .extension()
            .is_some_and(|extension| extension == "toml")
        {
            assert!(message.contains("invalid TOML"), "{message}");
        } else {
            assert!(message.contains("invalid JSON"), "{message}");
        }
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
            project_root: None,
            acknowledge_project_overrides: false,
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
            project_root: None,
            acknowledge_project_overrides: false,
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
            project_root: None,
            acknowledge_project_overrides: false,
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
            project_root: None,
            acknowledge_project_overrides: false,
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
        project_root: None,
        acknowledge_project_overrides: false,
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
        project_root: None,
        acknowledge_project_overrides: false,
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
    let error = format!("{:#}", plan_strict(&options).unwrap_err());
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

fn invalid_native_pi_and_t3_path_redirects_fail_without_echoing_values() {
    let root = tempfile::tempdir().unwrap();
    for (name, value) in [
        ("PI_CODING_AGENT_DIR", "relative/private-pi-value"),
        ("PI_CODING_AGENT_DIR", ""),
        ("T3CODE_HOME", "relative/private-t3-value"),
        ("T3CODE_HOME", ""),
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
    let overrides = root.path().join("override-base");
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
        (&["harness", "show", "pi"], true),
        (&["harness", "show", "t3-code"], true),
        (&["harness", "show", "gptme"], true),
        (&["harness", "show", "goose"], true),
        (&["harness", "show", "codebuddy-cli"], true),
        (&["harness", "show", "qoder"], true),
        (&["harness", "show", "warp-cli"], true),
        (&["harness", "show", "open-interpreter"], true),
        (&["harness", "show", "antigravity"], true),
        (&["harness", "show", "unknown-input-canary"], false),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_emo"))
            .env_clear()
            .env("HOME", root.path())
            .env("EMO_HOME", &private)
            .env("PATH", root.path())
            .env("CLINE_MCP_SETTINGS_PATH", overrides.join("cline.json"))
            .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
            .env("EMO_CODEBUDDY_MCP_PATH", overrides.join("codebuddy.json"))
            .env("EMO_QODER_SETTINGS_PATH", overrides.join("qoder.json"))
            .env("EMO_WARP_CLI_MCP_PATH", overrides.join("warp.json"))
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
        // A dry run now prints the detected client's target path, which lives
        // under the fake HOME. Allow only that HOME prefix for this command;
        // EMO_HOME, its private guide path, and credential values must still
        // never appear.
        if args != ["setup", "--dry-run"] {
            assert!(!text.contains(root.path().to_str().unwrap()));
        }
        for hidden in [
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
            (
                "codebuddy-cli",
                "JSONC comments and trailing commas are accepted inside .mcp.json",
            ),
            (
                "qoder",
                "absolute QODER_CONFIG_DIR selects <dir>/settings.json",
            ),
            (
                "warp-cli",
                "macOS ~/.warp_cli/.mcp.json global mcpServers stdio schema",
            ),
            (
                "open-interpreter",
                "released pip package uses legacy YAML profiles",
            ),
            ("goose", "aliases, tags and merge keys are rejected"),
            (
                "antigravity",
                "existing non-empty strict-JSON ~/.gemini/config/mcp_config.json required",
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

fn setup_options(user: &Path, home: &Path) -> SetupOptions {
    SetupOptions {
        user_home: user.into(),
        config_overrides: [].into(),
        emo_home: home.into(),
        mcp_command: std::env::current_exe().unwrap(),
        daemon_command: None,
        path_entries: vec![],
        project_root: None,
        acknowledge_project_overrides: false,
        dry_run: false,
    }
}

fn antigravity_options(user: &Path, home: &Path) -> SetupOptions {
    setup_options(user, home)
}

/// Capture every file, directory and symlink target under `root` so a failed
/// plan can be proven to have written nothing, rather than only returning an
/// error.
fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, directory: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(base).unwrap().to_path_buf();
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(
                    relative,
                    format!("symlink:{}", target.display()).into_bytes(),
                );
            } else if metadata.file_type().is_fifo() {
                // Reading a FIFO here would block; record its existence only.
                out.insert(relative, b"fifo".to_vec());
            } else if metadata.is_dir() {
                out.insert(relative, b"directory".to_vec());
                walk(base, &path, out);
            } else {
                out.insert(relative, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn antigravity_missing_config_is_skipped_without_blocking_other_clients() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    let config = user.join(".gemini/config/mcp_config.json");
    let claude = user.join(".claude.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&claude, b"{\"keep\":true}\n").unwrap();
    let options = antigravity_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();
    let before = snapshot_tree(&user);

    let mut report = plan(&options).unwrap();
    let skipped = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "antigravity")
        .unwrap();
    assert!(skipped.detected);
    assert!(!skipped.configured);
    let reason = skipped.skipped_reason.as_deref().unwrap();
    assert!(
        reason.contains("Antigravity MCP config is missing"),
        "{reason}"
    );
    assert!(reason.contains("official UI"), "{reason}");
    assert!(report.has_skipped_harnesses());
    assert!(!config.exists());

    apply(&mut report).unwrap();
    assert!(
        report
            .harnesses
            .iter()
            .find(|item| item.harness.id == "claude-code")
            .unwrap()
            .configured,
        "other clients must still be configured"
    );
    let value: Value = serde_json::from_slice(&fs::read(&claude).unwrap()).unwrap();
    assert_eq!(value["keep"], true);
    assert_eq!(
        value["mcpServers"]["emo"]["command"],
        std::env::current_exe().unwrap().to_str().unwrap()
    );
    let mut after = before;
    after.insert(PathBuf::from(".claude.json"), fs::read(&claude).unwrap());
    after.insert(PathBuf::from(".claude"), b"directory".to_vec());
    after.insert(PathBuf::from(".claude/skills"), b"directory".to_vec());
    after.insert(PathBuf::from(".claude/skills/emo"), b"directory".to_vec());
    after.insert(
        PathBuf::from(".claude/skills/emo/SKILL.md"),
        fs::read(user.join(".claude/skills/emo/SKILL.md")).unwrap(),
    );
    assert_eq!(
        snapshot_tree(&user),
        after,
        "only the healthy client changed"
    );
    assert!(!config.exists());
}

#[test]
fn antigravity_zero_byte_config_is_skipped_without_writing() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    let config = user.join(".gemini/config/mcp_config.json");
    let claude = user.join(".claude.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, b"").unwrap();
    fs::write(&claude, b"{\"keep\":true}\n").unwrap();
    let options = antigravity_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();

    let mut report = plan(&options).unwrap();
    let skipped = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "antigravity")
        .unwrap();
    let reason = skipped.skipped_reason.as_deref().unwrap();
    assert!(reason.contains("zero bytes"), "{reason}");
    assert!(
        reason.contains("initialize it in the Antigravity UI"),
        "{reason}"
    );
    assert_eq!(fs::read(&config).unwrap(), b"");
    apply(&mut report).unwrap();
    assert_eq!(fs::read(&config).unwrap(), b"");
    assert!(
        report
            .harnesses
            .iter()
            .find(|item| item.harness.id == "claude-code")
            .unwrap()
            .configured
    );
}

#[test]
fn antigravity_non_utf8_config_is_skipped_without_leaking_or_writing() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    let config = user.join(".gemini/config/mcp_config.json");
    let claude = user.join(".claude.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let bad = b"{\"token\":\"private-canary\"\xff".to_vec();
    fs::write(&config, &bad).unwrap();
    fs::write(&claude, b"{\"keep\":true}\n").unwrap();
    emo_store::FactStore::open(home.join("facts.db")).unwrap();

    // Dry run writes nothing, keeps the healthy client visible, and reports the
    // bad client as skipped without echoing its bytes.
    let mut dry_options = setup_options(&user, &home);
    dry_options.dry_run = true;
    let before = snapshot_tree(&user);
    let dry = plan(&dry_options).unwrap();
    assert_eq!(snapshot_tree(&user), before);
    let dry_antigravity = dry
        .harnesses
        .iter()
        .find(|item| item.harness.id == "antigravity")
        .unwrap();
    assert!(dry_antigravity.detected);
    assert!(!dry_antigravity.configured);
    let dry_reason = dry_antigravity.skipped_reason.as_deref().unwrap();
    assert!(dry_reason.contains("not valid UTF-8"), "{dry_reason}");
    assert!(!dry_reason.contains("private-canary"), "{dry_reason}");
    let dry_claude = dry
        .harnesses
        .iter()
        .find(|item| item.harness.id == "claude-code")
        .unwrap();
    assert!(dry_claude.detected);
    assert!(dry_claude.skipped_reason.is_none());
    assert!(dry.has_skipped_harnesses());
    let dry_summary = SkippedHarnesses::summarize(&dry).to_string();
    assert!(dry_summary.contains("exit status 1"), "{dry_summary}");
    assert!(!dry_summary.contains("private-canary"), "{dry_summary}");

    // Apply leaves the bad bytes untouched, configures the healthy client, and
    // reports the partial failure.
    let mut report = plan(&setup_options(&user, &home)).unwrap();
    apply(&mut report).unwrap();
    assert_eq!(fs::read(&config).unwrap(), bad);
    let antigravity = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "antigravity")
        .unwrap();
    assert!(!antigravity.configured);
    assert!(
        antigravity
            .skipped_reason
            .as_deref()
            .unwrap()
            .contains("not valid UTF-8")
    );
    let claude_report = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "claude-code")
        .unwrap();
    assert!(claude_report.configured);
    let value: Value = serde_json::from_slice(&fs::read(&claude).unwrap()).unwrap();
    assert_eq!(value["keep"], true);
    assert_eq!(
        value["mcpServers"]["emo"]["command"],
        std::env::current_exe().unwrap().to_str().unwrap()
    );
    let summary = SkippedHarnesses::summarize(&report).to_string();
    assert!(summary.contains("exit status 1"), "{summary}");
    assert!(!summary.contains("private-canary"), "{summary}");
}

#[test]
fn antigravity_symlinked_config_skips_only_that_client() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    let config = user.join(".gemini/config/mcp_config.json");
    let claude = user.join(".claude.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&claude, b"{\"keep\":true}\n").unwrap();
    let outside = root.path().join("outside.json");
    fs::write(&outside, b"{}").unwrap();
    std::os::unix::fs::symlink(&outside, &config).unwrap();
    let options = antigravity_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();

    let mut report = plan(&options).unwrap();
    let skipped = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "antigravity")
        .unwrap();
    assert!(
        skipped
            .skipped_reason
            .as_deref()
            .unwrap()
            .contains("symlink")
    );
    apply(&mut report).unwrap();
    assert_eq!(fs::read(&outside).unwrap(), b"{}");
    assert!(
        fs::symlink_metadata(&config)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&config).unwrap(), outside);
    assert!(
        report
            .harnesses
            .iter()
            .find(|item| item.harness.id == "claude-code")
            .unwrap()
            .configured
    );
}

#[test]
fn antigravity_merges_only_the_documented_stdio_entry_and_is_idempotent() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    let config = user.join(".gemini/config/mcp_config.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let before = r#"{"theme":"dark","mcpServers":{"other":{"command":"other"}}}"#;
    fs::write(&config, before).unwrap();
    let options = antigravity_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();

    let mut report = plan(&options).unwrap();
    apply(&mut report).unwrap();
    assert!(
        report
            .harnesses
            .iter()
            .find(|item| item.harness.id == "antigravity")
            .unwrap()
            .configured
    );

    let value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(value["theme"], "dark");
    assert_eq!(value["mcpServers"]["other"]["command"], "other");
    let entry = value["mcpServers"]["emo"].as_object().unwrap();
    assert_eq!(
        entry.keys().map(String::as_str).collect::<Vec<_>>(),
        ["args", "command", "env"]
    );
    assert_eq!(
        entry["env"]["EMO_HOME"],
        home.to_str().unwrap(),
        "EMO_HOME must point at the emo home"
    );
    assert!(!entry.contains_key("type"));
    assert!(!entry.contains_key("enabled"));
    assert_eq!(
        fs::metadata(&config).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let snapshot = fs::read(&config).unwrap();
    apply(&mut plan(&options).unwrap()).unwrap();
    assert_eq!(fs::read(&config).unwrap(), snapshot);
}

#[test]
fn antigravity_project_config_emo_entry_requires_acknowledgment() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let project = root.path().join("project");
    let home = root.path().join("emo-home");
    let config = user.join(".gemini/config/mcp_config.json");
    let before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, before).unwrap();
    fs::create_dir_all(project.join(".agents")).unwrap();
    let project_config = project.join(".agents/mcp_config.json");
    let project_before = r#"{"mcpServers":{"emo":{"command":"project-canary"}}}"#;
    fs::write(&project_config, project_before).unwrap();
    let snapshot = snapshot_tree(root.path());

    let mut options = antigravity_options(&user, &home);
    options.project_root = Some(project.clone());
    let error = format!("{:#}", plan(&options).unwrap_err());
    assert!(error.contains("Google Antigravity"), "{error}");
    assert!(error.contains("--acknowledge-project-overrides"), "{error}");
    assert!(error.contains("may override or disable"), "{error}");
    assert!(!error.contains("project-canary"), "{error}");
    assert_eq!(fs::read(&config).unwrap(), before.as_bytes());
    assert_eq!(
        fs::read(&project_config).unwrap(),
        project_before.as_bytes()
    );
    assert_eq!(
        snapshot_tree(root.path()),
        snapshot,
        "an unacknowledged project override must not write anything"
    );
    assert!(!home.exists());
}

#[test]
fn antigravity_gemini_detection_is_isolated() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    let config = user.join(".gemini/config/mcp_config.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, r#"{"mcpServers":{}}"#).unwrap();
    let options = antigravity_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();

    let mut report = plan(&options).unwrap();
    let detected: Vec<&str> = report
        .harnesses
        .iter()
        .filter(|item| item.detected)
        .map(|item| item.harness.id)
        .collect();
    assert_eq!(
        detected,
        ["antigravity"],
        "the shared .gemini directory must not imply Gemini CLI"
    );

    apply(&mut report).unwrap();
    assert!(
        !user.join(".gemini/settings.json").exists(),
        "setup must not write a Gemini settings file"
    );
}

#[test]
fn antigravity_dangling_parent_symlink_skips_only_that_client() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    fs::create_dir_all(&user).unwrap();
    let claude = user.join(".claude.json");
    fs::write(&claude, b"{\"keep\":true}\n").unwrap();
    let missing = root.path().join("does-not-exist");
    std::os::unix::fs::symlink(&missing, user.join(".gemini")).unwrap();

    // Binary evidence keeps the adapter detectable despite the dangling dir.
    let bin = root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let binary = bin.join("antigravity");
    fs::write(&binary, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();

    let mut options = antigravity_options(&user, &home);
    options.path_entries = vec![bin];
    emo_store::FactStore::open(home.join("facts.db")).unwrap();
    let before = snapshot_tree(root.path());

    let mut report = plan(&options).unwrap();
    let skipped = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "antigravity")
        .unwrap();
    assert!(
        skipped
            .skipped_reason
            .as_deref()
            .unwrap()
            .contains("symlink")
    );
    apply(&mut report).unwrap();
    assert_eq!(
        snapshot_tree(root.path()).get(&PathBuf::from("home/.gemini")),
        before.get(&PathBuf::from("home/.gemini"))
    );
    assert!(
        report
            .harnesses
            .iter()
            .find(|item| item.harness.id == "claude-code")
            .unwrap()
            .configured
    );
}

#[test]
fn antigravity_fifo_config_skips_only_that_client() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    let config = user.join(".gemini/config/mcp_config.json");
    let claude = user.join(".claude.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&claude, b"{\"keep\":true}\n").unwrap();
    let path = std::ffi::CString::new(config.as_os_str().as_bytes()).unwrap();
    let result = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
    assert_eq!(
        result,
        0,
        "mkfifo failed: {}",
        std::io::Error::last_os_error()
    );

    let options = antigravity_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();
    let before = snapshot_tree(root.path());

    let mut report = plan(&options).unwrap();
    let skipped = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "antigravity")
        .unwrap();
    assert!(
        skipped
            .skipped_reason
            .as_deref()
            .unwrap()
            .contains("not a regular file")
    );
    apply(&mut report).unwrap();
    assert_eq!(
        snapshot_tree(root.path()).get(&PathBuf::from("home/.gemini/config/mcp_config.json")),
        before.get(&PathBuf::from("home/.gemini/config/mcp_config.json"))
    );
    assert!(
        report
            .harnesses
            .iter()
            .find(|item| item.harness.id == "claude-code")
            .unwrap()
            .configured
    );
}

fn assert_apply_rejects_changed_config(
    label: &str,
    mutate: impl FnOnce(&Path, &Path),
    expected: &str,
) {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    let config = user.join(".gemini/config/mcp_config.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, r#"{"mcpServers":{}}"#).unwrap();
    let options = antigravity_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();

    let mut report = plan(&options).unwrap();
    mutate(&config, root.path());
    let before = snapshot_tree(&user);

    let error = format!("{:#}", apply(&mut report).unwrap_err());
    assert!(error.contains(expected), "{label}: {error}");
    assert_eq!(
        snapshot_tree(&user),
        before,
        "{label}: apply must not write after the config changed"
    );
    assert!(
        !home.join("GUIDE.md").exists(),
        "{label}: apply must not write the guide after the config changed"
    );
}

#[test]
fn apply_rejects_config_changed_after_planning() {
    assert_apply_rejects_changed_config(
        "deleted",
        |config, _| fs::remove_file(config).unwrap(),
        "changed after planning",
    );
    assert_apply_rejects_changed_config(
        "emptied",
        |config, _| fs::write(config, b"").unwrap(),
        "changed after planning",
    );
    assert_apply_rejects_changed_config(
        "replaced",
        |config, _| {
            fs::write(config, r#"{"mcpServers":{"other":{"command":"x"}}}"#).unwrap();
        },
        "changed after planning",
    );
    assert_apply_rejects_changed_config(
        "replaced with symlink",
        |config, root| {
            let outside = root.join("outside.json");
            fs::write(&outside, b"{}").unwrap();
            fs::remove_file(config).unwrap();
            std::os::unix::fs::symlink(&outside, config).unwrap();
        },
        "symlink",
    );
    assert_apply_rejects_changed_config(
        "replaced with directory",
        |config, _| {
            fs::remove_file(config).unwrap();
            fs::create_dir(config).unwrap();
        },
        "not a regular file",
    );
    assert_apply_rejects_changed_config(
        "replaced with FIFO",
        |config, _| {
            fs::remove_file(config).unwrap();
            let path = std::ffi::CString::new(config.as_os_str().as_bytes()).unwrap();
            assert_eq!(
                unsafe { libc::mkfifo(path.as_ptr(), 0o600) },
                0,
                "mkfifo failed: {}",
                std::io::Error::last_os_error()
            );
        },
        "not a regular file",
    );
}

/// A non-Antigravity target that did not exist at plan time must not be
/// overwritten when another process creates it before apply.
#[test]
fn apply_rejects_non_antigravity_config_created_after_planning() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    fs::create_dir_all(user.join(".claude")).unwrap();
    let config = user.join(".claude.json");
    let options = setup_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();

    let mut report = plan(&options).unwrap();
    assert!(!config.exists());
    fs::write(&config, b"{\"keep\":true}\n").unwrap();
    let before = snapshot_tree(&user);

    let error = format!("{:#}", apply(&mut report).unwrap_err());
    assert!(error.contains("changed after planning"), "{error}");
    assert_eq!(snapshot_tree(&user), before);
    assert!(!home.join("GUIDE.md").exists());
}

/// A FIFO created at the target between plan and apply must not be opened for
/// a blocking read or written through.
#[test]
fn apply_rejects_non_antigravity_fifo_created_after_planning() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    fs::create_dir_all(user.join(".claude")).unwrap();
    let config = user.join(".claude.json");
    let options = setup_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();

    let mut report = plan(&options).unwrap();
    let path = std::ffi::CString::new(config.as_os_str().as_bytes()).unwrap();
    assert_eq!(
        unsafe { libc::mkfifo(path.as_ptr(), 0o600) },
        0,
        "mkfifo failed: {}",
        std::io::Error::last_os_error()
    );
    let before = snapshot_tree(&user);

    let error = format!("{:#}", apply(&mut report).unwrap_err());
    assert!(error.contains("not a regular file"), "{error}");
    assert_eq!(snapshot_tree(&user), before);
    assert!(!home.join("GUIDE.md").exists());
}

/// The pinned parent handle must be compared with the current path so a
/// deleted or replaced parent directory aborts before any write.
#[test]
fn apply_rejects_config_parent_replaced_after_planning() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    let config = user.join(".gemini/config/mcp_config.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, r#"{"mcpServers":{}}"#).unwrap();
    let options = setup_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();

    let mut report = plan(&options).unwrap();
    let parent = config.parent().unwrap();
    fs::rename(parent, user.join(".gemini/config-old")).unwrap();
    fs::create_dir(parent).unwrap();
    let before = snapshot_tree(&user);

    let error = format!("{:#}", apply(&mut report).unwrap_err());
    assert!(error.contains("changed after planning"), "{error}");
    assert_eq!(snapshot_tree(&user), before);
    assert!(!home.join("GUIDE.md").exists());
}

/// A dangling final symlink cannot be resolved to a real target, so setup must
/// fail closed instead of replacing the link or creating its destination.
#[test]
fn dangling_config_symlink_fails_closed_before_any_write() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    fs::create_dir_all(user.join(".claude")).unwrap();
    let missing = root.path().join("missing.json");
    std::os::unix::fs::symlink(&missing, user.join(".claude.json")).unwrap();
    let options = setup_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();
    let before = snapshot_tree(&user);

    let error = format!("{:#}", plan(&options).unwrap_err());
    assert!(error.contains("symlink"), "{error}");
    assert_eq!(snapshot_tree(&user), before);
    assert!(!missing.exists());
}

/// Without binary evidence, a dangling `~/.gemini` symlink is not detection
/// evidence for Antigravity, so setup must not claim or touch that client.
#[test]
fn antigravity_dangling_gemini_without_binary_is_not_detected() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home");
    let home = root.path().join("emo-home");
    fs::create_dir_all(&user).unwrap();
    let missing = root.path().join("missing-gemini");
    std::os::unix::fs::symlink(&missing, user.join(".gemini")).unwrap();
    let options = setup_options(&user, &home);
    emo_store::FactStore::open(home.join("facts.db")).unwrap();
    let before = snapshot_tree(&user);

    let mut report = plan(&options).unwrap();
    let antigravity = report
        .harnesses
        .iter()
        .find(|item| item.harness.id == "antigravity")
        .unwrap();
    assert!(!antigravity.detected);
    assert!(antigravity.skipped_reason.is_none());
    assert!(!report.has_skipped_harnesses());

    apply(&mut report).unwrap();
    assert_eq!(snapshot_tree(&user), before);
    assert!(!missing.exists());
}

/// D3: a dry run names every destination and the entry fields it would set,
/// but never field values, EMO_HOME, or a credential, and it writes nothing.
#[test]
fn dry_run_shows_target_paths_and_fields_without_values_or_writes() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(user.path().join(".qwen")).unwrap();
    let mcp = std::env::current_exe().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_emo"))
        .env_clear()
        .env("HOME", user.path())
        .env("EMO_HOME", home.path())
        .env("PATH", user.path())
        .env("EMO_MCP_BIN", &mcp)
        .env("EMO_FEISHU_APP_SECRET", "credential-canary")
        .args(["setup", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let target = user.path().join(".qwen/settings.json");
    assert!(
        text.contains("planned writes (dry run; no files written):"),
        "{text}"
    );
    assert!(
        text.contains(&target.display().to_string()),
        "the dry run must name the target path: {text}"
    );
    assert!(text.contains("fields:"), "{text}");
    assert!(text.contains("env.EMO_HOME"), "{text}");
    assert!(
        !text.contains(mcp.to_str().unwrap()),
        "the dry run must not echo the command value: {text}"
    );
    assert!(
        !text.contains(home.path().to_str().unwrap()),
        "the dry run must not echo the EMO_HOME value: {text}"
    );
    assert!(!text.contains("credential-canary"), "{text}");

    // Zero writes: no client config, no guide, and an empty EMO_HOME.
    assert!(
        !target.exists(),
        "a dry run must not create the client config"
    );
    assert_eq!(
        fs::read_dir(user.path().join(".qwen")).unwrap().count(),
        0,
        "a dry run must not write inside the client directory"
    );
    assert_eq!(
        fs::read_dir(home.path()).unwrap().count(),
        0,
        "a dry run must not create GUIDE.md or facts.db in EMO_HOME"
    );
}

/// D1: Claude Code and Codex must not overwrite a same-named `emo` entry that
/// differs from the one emo would write, and must leave an identical entry
/// byte-for-byte alone. Both properties are checked offline against synthetic
/// configs: content, unrelated settings and the file mtime.
#[test]
fn claude_and_codex_same_name_entries_are_never_overwritten() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let claude = user.path().join(".claude.json");
    let codex = user.path().join(".codex/config.toml");
    fs::create_dir_all(codex.parent().unwrap()).unwrap();

    // Claude Code: a differing same-name entry must fail closed.
    let claude_conflict = r#"{"theme":"dark","mcpServers":{"emo":{"type":"stdio","command":"/other/emo-mcp","args":[],"env":{"EMO_HOME":"/other"}}}}"#;
    fs::write(&claude, claude_conflict).unwrap();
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
    assert!(message.contains("existing emo entry differs"), "{message}");
    assert!(!message.contains("/other/emo-mcp"), "{message}");
    assert_eq!(fs::read(&claude).unwrap(), claude_conflict.as_bytes());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);

    // Codex: a differing same-name entry must fail closed too.
    let codex_conflict = "# keep\n[mcp_servers.emo]\ncommand = \"/other/emo-mcp\"\nargs = []\n\n[mcp_servers.emo.env]\nEMO_HOME = \"/other\"\n";
    fs::write(&claude, b"{}").unwrap();
    fs::write(&codex, codex_conflict).unwrap();
    let error = plan(&options).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("existing emo entry differs"), "{message}");
    assert!(!message.contains("/other/emo-mcp"), "{message}");
    assert_eq!(fs::read(&codex).unwrap(), codex_conflict.as_bytes());
    assert_eq!(fs::read(&claude).unwrap(), b"{}");
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

/// D1: an already-matching entry in the user's own layout must be left
/// byte-for-byte alone: apply must not rewrite or reformat the file and must
/// not change its mtime. The configs are deliberately formatted differently
/// from what emo emits, so a renderer that re-serialized a matching entry
/// would change these bytes and `write_atomic` would then replace the file.
/// Removing the identical-entry handling makes both the byte and the mtime
/// assertions fail; the earlier rerun form could not, because `write_atomic`
/// skips a byte-identical write even when the renderer reformatted the file.
#[test]
fn claude_and_codex_leave_a_user_formatted_matching_entry_untouched() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let claude = user.path().join(".claude.json");
    let codex = user.path().join(".codex/config.toml");
    fs::create_dir_all(codex.parent().unwrap()).unwrap();

    let mcp = std::env::current_exe().unwrap();
    let mcp_text = mcp.to_str().unwrap();
    let emo_home_text = home.path().to_str().unwrap();

    // Same value as emo would write, in a compact key order and spacing that
    // the renderer never produces itself.
    let claude_user = format!(
        r#"{{"theme":"dark","mcpServers":{{"other":{{"command":"other"}},"emo":{{"env":{{"EMO_HOME":"{emo_home_text}"}},"args":[],"type":"stdio","command":"{mcp_text}"}}}}}}"#
    );
    // Same Codex entry by value, written as an inline env table with spaced
    // empty args and a user comment: a replace-and-reserialize path loses this.
    let codex_user = format!(
        "# keep this user comment\nmodel = \"fixture-model\"\n\n[mcp_servers.emo]\nargs = [ ]\nenv = {{ EMO_HOME = \"{emo_home_text}\" }}\ncommand = \"{mcp_text}\"\n"
    );
    fs::write(&claude, &claude_user).unwrap();
    fs::write(&codex, &codex_user).unwrap();

    // Pin an unmistakable older mtime. A no-op apply keeps it; any rewrite
    // moves it to now, a day away.
    let pinned = SystemTime::now() - Duration::from_secs(86_400);
    for path in [&claude, &codex] {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(pinned))
            .unwrap();
    }
    let claude_mtime = fs::metadata(&claude).unwrap().modified().unwrap();
    let codex_mtime = fs::metadata(&codex).unwrap().modified().unwrap();

    let options = SetupOptions {
        user_home: user.path().into(),
        config_overrides: [].into(),
        emo_home: home.path().into(),
        mcp_command: mcp.clone(),
        daemon_command: None,
        path_entries: vec![],
        project_root: None,
        acknowledge_project_overrides: false,
        dry_run: false,
    };
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let mut report = plan(&options).unwrap();
    apply(&mut report).unwrap();

    assert_eq!(
        fs::read(&claude).unwrap(),
        claude_user.as_bytes(),
        "a matching Claude entry in the user's layout must not be reformatted"
    );
    assert_eq!(
        fs::read(&codex).unwrap(),
        codex_user.as_bytes(),
        "a matching Codex entry in the user's layout must not be reformatted"
    );
    assert_eq!(
        fs::metadata(&claude).unwrap().modified().unwrap(),
        claude_mtime,
        "a matching Claude entry must not be rewritten"
    );
    assert_eq!(
        fs::metadata(&codex).unwrap().modified().unwrap(),
        codex_mtime,
        "a matching Codex entry must not be rewritten"
    );
}
