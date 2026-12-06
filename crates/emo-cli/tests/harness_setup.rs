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
            ("pi", "project .pi/mcp.json is not written"),
            ("t3-code", "flattened command/args/env entry"),
            ("gptme", "sibling runtime/local overlays abort"),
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
