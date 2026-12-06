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
        (
            "codebuddy-cli/.mcp.json",
            r#"{"mcpServers":{"other":{"disabled":true}},"mcpServers":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_CODEBUDDY_MCP_PATH"),
            true,
        ),
        (
            "qoder/settings.json",
            r#"{"mcpServers":{"other":{"disabled":true}},"mcpServers":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_QODER_SETTINGS_PATH"),
            true,
        ),
        (
            "warp-cli/.mcp.json",
            r#"{"mcpServers":{"other":{"disabled":true}},"mcpServers":{"emo":{"command":"shadow"}}}"#,
            Some("EMO_WARP_CLI_MCP_PATH"),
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
        (&["harness", "show", "codebuddy-cli"], true),
        (&["harness", "show", "qoder"], true),
        (&["harness", "show", "warp-cli"], true),
        (&["harness", "show", "open-interpreter"], true),
        (&["harness", "show", "unknown-input-canary"], false),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_emo"))
            .env_clear()
            .env("HOME", root.path())
            .env("EMO_HOME", &private)
            .env("PATH", root.path())
            .env("CLINE_MCP_SETTINGS_PATH", private.join("cline.json"))
            .env("EMO_MCP_BIN", std::env::current_exe().unwrap())
            .env("EMO_CODEBUDDY_MCP_PATH", private.join("codebuddy.json"))
            .env("EMO_QODER_SETTINGS_PATH", private.join("qoder.json"))
            .env("EMO_WARP_CLI_MCP_PATH", private.join("warp.json"))
            .env(
                "EMO_OPEN_INTERPRETER_CONFIG_PATH",
                private.join("interpreter.toml"),
            )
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
                "codebuddy-cli",
                "existing strict-JSON ~/.codebuddy/.mcp.json required",
            ),
            ("qoder", "user settings.json mcpServers stdio schema"),
            (
                "warp-cli",
                "macOS ~/.warp_cli/.mcp.json global mcpServers stdio schema",
            ),
            (
                "open-interpreter",
                "user ~/.openinterpreter/config.toml mcp_servers.emo stdio schema",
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
