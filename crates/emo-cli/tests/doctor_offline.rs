use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn isolated_command(home: &Path, extra_env: &[(&str, &Path)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
    command
        .args(["--home"])
        .arg(home)
        .args(["doctor", "--offline", "--json"]);
    command.env_clear();
    command.env("HOME", home);
    command.env("PATH", home);
    for (name, value) in extra_env {
        command.env(name, value);
    }
    command
}

fn private_tempdir() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    directory
}

fn entries(root: &Path) -> BTreeSet<PathBuf> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

fn assert_secret_free(output: &Output, secrets: &[&str]) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for secret in secrets {
        assert!(!stdout.contains(secret), "secret leaked to stdout");
        assert!(!stderr.contains(secret), "secret leaked to stderr");
    }
}

#[test]
fn offline_json_starts_no_daemon_writes_nothing_and_never_prints_secrets() {
    let home = private_tempdir();
    let daemon = home.path().join("emo-daemon");
    let marker = home.path().join("daemon-started");
    write_executable(
        &daemon,
        "#!/bin/sh\n: > \"$EMO_TEST_DAEMON_MARKER\"\nexit 1\n",
    );
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let before_entries = entries(home.path());
    let database_before = std::fs::read(home.path().join("facts.db")).unwrap();
    let endpoint = "https://open.feishu.cn";
    let output = isolated_command(
        home.path(),
        &[
            ("EMO_DAEMON_BIN", &daemon),
            ("EMO_TEST_DAEMON_MARKER", &marker),
            ("EMO_FEISHU_APP_ID", Path::new("cli_example")),
            ("EMO_FEISHU_APP_SECRET", Path::new("feishu-secret-canary")),
            (
                "EMO_TELEGRAM_BOT_TOKEN",
                Path::new("telegram-secret-canary"),
            ),
            (
                "EMO_LINE_CHANNEL_ACCESS_TOKEN",
                Path::new("line-token-canary"),
            ),
            ("EMO_LINE_CHANNEL_SECRET", Path::new("line-secret-canary")),
            ("EMO_FEISHU_DOMAIN", Path::new(endpoint)),
            ("EMO_VIBER_BOT_TOKEN", Path::new("viber-secret-canary")),
            ("EMO_VIBER_SENDER_NAME", Path::new("emo")),
            ("EMO_VIBER_ALLOWED_RECEIVERS", Path::new("viber-user-123=")),
        ],
    )
    .output()
    .unwrap();

    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(!marker.exists(), "offline doctor started the daemon");
    assert!(
        !home.path().join("run").exists(),
        "offline doctor created runtime files"
    );
    assert_eq!(
        entries(home.path()),
        before_entries,
        "offline doctor mutated EMO_HOME"
    );
    assert_eq!(
        std::fs::read(home.path().join("facts.db")).unwrap(),
        database_before
    );
    assert_secret_free(
        &output,
        &[
            "feishu-secret-canary",
            "telegram-secret-canary",
            "line-token-canary",
            "line-secret-canary",
            "viber-secret-canary",
        ],
    );

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schema_version"], 2);
    assert_eq!(json["mode"], "offline");
    assert_eq!(json["exit_code"], 0);
    assert_eq!(
        json["channels"].as_array().unwrap().len(),
        emo_onboarding::CHANNELS.len()
    );
    assert_eq!(
        json["channels"][0]["credential_refs"][0]["value_inspected"],
        false
    );
    let viber = json["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|channel| channel["id"] == "viber")
        .unwrap();
    assert_eq!(viber["configured"], "configured");
    assert_eq!(viber["capabilities"]["receive"], false);
    assert_eq!(viber["capabilities"]["send_text"], true);
}

#[test]
fn line_push_is_configured_with_only_the_access_token() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let output = isolated_command(
        home.path(),
        &[(
            "EMO_LINE_CHANNEL_ACCESS_TOKEN",
            Path::new("line-token-only-canary"),
        )],
    )
    .args(["--channel", "line"])
    .output()
    .unwrap();

    assert_eq!(output.status.code(), Some(0));
    assert_secret_free(&output, &["line-token-only-canary"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["channels"][0]["configured"], "configured");
    assert_eq!(json["channels"][0]["credential_refs"][0]["present"], true);
    assert_eq!(
        json["channels"][0]["credential_refs"][0]["value_inspected"],
        true
    );
    assert_eq!(json["channels"][0]["credential_refs"][1]["present"], false);
    assert_eq!(
        json["channels"][0]["credential_refs"][1]["value_inspected"],
        false
    );
}

#[test]
fn line_secret_without_access_token_is_invalid_and_redacted() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let output = isolated_command(
        home.path(),
        &[(
            "EMO_LINE_CHANNEL_SECRET",
            Path::new("line-secret-only-canary"),
        )],
    )
    .args(["--channel", "line"])
    .output()
    .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert_secret_free(&output, &["line-secret-only-canary"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["channels"][0]["enabled"], true);
    assert_eq!(json["channels"][0]["configured"], "invalid");
    assert_eq!(json["channels"][0]["credential_refs"][0]["present"], false);
    assert_eq!(json["channels"][0]["credential_refs"][1]["present"], true);
    assert_eq!(
        json["channels"][0]["credential_refs"][1]["value_inspected"],
        true
    );
    assert!(
        json["channels"][0]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason["code"] == "invalid_value")
    );
}

#[test]
fn invalid_endpoint_value_is_not_echoed() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let output = isolated_command(
        home.path(),
        &[
            ("EMO_FEISHU_APP_ID", Path::new("cli_example")),
            ("EMO_FEISHU_APP_SECRET", Path::new("feishu-secret-canary")),
            (
                "EMO_FEISHU_DOMAIN",
                Path::new("https://private-canary.example/path?token=endpoint-secret"),
            ),
        ],
    )
    .output()
    .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_secret_free(
        &output,
        &[
            "feishu-secret-canary",
            "private-canary.example",
            "endpoint-secret",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["channels"][0]["reasons"][0]["code"],
        "invalid_endpoint"
    );
}

#[test]
fn offline_json_has_stable_top_level_schema_and_structured_unknown_channel() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let output = isolated_command(home.path(), &[])
        .args(["--channel", "slack", "--channel", "not-a-channel"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let keys = json
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    assert_eq!(
        keys,
        [
            "schema_version",
            "mode",
            "status",
            "exit_code",
            "summary",
            "checks",
            "channels"
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    );
    assert_eq!(json["channels"][0]["id"], "slack");
    assert_eq!(json["channels"][1]["id"], "not-a-channel");
    assert_eq!(json["channels"][1]["implemented"], false);
    assert_eq!(json["channels"][1]["reasons"][0]["code"], "unknown_channel");
    assert_eq!(
        json["channels"][1]["reasons"][0]["remediation"],
        "select_implemented_channel"
    );
}

#[test]
fn offline_json_reports_email_as_implemented_with_environment_only_guidance() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let output = isolated_command(home.path(), &[])
        .args(["--channel", "email"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["channels"][0]["id"], "email");
    assert_eq!(json["channels"][0]["display_name"], "邮件");
    assert_eq!(json["channels"][0]["implemented"], true);
    assert_eq!(json["channels"][0]["configured"], "not_configured");
    assert_eq!(
        json["channels"][0]["reasons"][0]["code"],
        "email_not_configured"
    );
    assert_eq!(
        json["channels"][0]["reasons"][0]["remediation"],
        "configure_email_account_environment"
    );
    assert_eq!(
        json["channels"][0]["reasons"][0]["fields"],
        serde_json::json!(["EMO_EMAIL_ACCOUNTS"])
    );
    assert!(
        json["channels"][0]["credential_refs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|reference| reference["value_inspected"] == false)
    );
}

#[test]
fn offline_json_distinguishes_partial_config_and_missing_store() {
    let home = private_tempdir();
    let output = isolated_command(home.path(), &[])
        .args(["--channel", "feishu"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["channels"][0]["configured"], "not_configured");

    let output = isolated_command(
        home.path(),
        &[("EMO_SLACK_APP_TOKEN", Path::new("partial-secret-canary"))],
    )
    .args(["--channel", "slack"])
    .output()
    .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_secret_free(&output, &["partial-secret-canary"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["channels"][0]["configured"], "invalid");
    assert_eq!(
        json["channels"][0]["reasons"][0]["code"],
        "partial_credential_pair"
    );
    assert_eq!(
        json["channels"][0]["reasons"][0]["fields"],
        serde_json::json!(["EMO_SLACK_BOT_TOKEN", "EMO_SLACK_APP_TOKEN"])
    );
    assert_eq!(json["channels"][0]["authorized"], "not_checked");
}

#[test]
fn teams_offline_doctor_checks_config_without_reading_the_secret() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let secret = "synthetic-teams-secret";
    let configured = [
        ("EMO_TEAMS_TENANT_ID", Path::new("botframework.com")),
        (
            "EMO_TEAMS_CLIENT_ID",
            Path::new("22222222-2222-2222-2222-222222222222"),
        ),
        ("EMO_TEAMS_CLIENT_SECRET", Path::new(secret)),
        ("EMO_TEAMS_REGION", Path::new("emea")),
    ];
    let mut tenant_path = configured.to_vec();
    tenant_path.push(("EMO_TEAMS_TENANT_IN_PATH", Path::new("1")));
    for (env, state, code) in [
        (&configured[..], "configured", 0),
        (&configured[3..], "invalid", 1),
        (&tenant_path[..], "invalid", 1),
    ] {
        let output = isolated_command(home.path(), env)
            .args(["--channel", "teams"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code));
        assert_secret_free(&output, &[secret]);
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let channel = &json["channels"][0];
        assert_eq!(channel["configured"], state);
        assert_eq!(channel["authorized"], "not_checked");
        assert_eq!(channel["credential_refs"][0]["value_inspected"], false);
        assert_eq!(channel["capabilities"]["send_file"], false);
    }
}

#[test]
fn wechat_opt_out_and_optional_only_settings_are_disabled() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    for extra in [
        vec![("EMO_WECHAT_DESKTOP", Path::new("0"))],
        vec![("EMO_WECHAT_DESKTOP", Path::new("FALSE"))],
        vec![("EMO_WECHAT_DESKTOP_APP_PATH", Path::new("/tmp/WeChat.app"))],
    ] {
        let output = isolated_command(home.path(), &extra)
            .args(["--channel", "wechat"])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["channels"][0]["enabled"], false);
        assert_eq!(json["channels"][0]["configured"], "not_configured");
        assert_eq!(json["channels"][0]["reasons"], serde_json::json!([]));
    }
}

#[test]
fn mastodon_offline_doctor_is_fail_closed_and_secret_free() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();

    let optional_only = isolated_command(
        home.path(),
        &[("EMO_MASTODON_VISIBILITY", Path::new("direct"))],
    )
    .args(["--channel", "mastodon"])
    .output()
    .unwrap();
    assert_eq!(optional_only.status.code(), Some(0));
    let json: serde_json::Value = serde_json::from_slice(&optional_only.stdout).unwrap();
    assert_eq!(json["channels"][0]["enabled"], false);
    assert_eq!(json["channels"][0]["configured"], "not_configured");

    let partial = isolated_command(
        home.path(),
        &[(
            "EMO_MASTODON_BASE_URL",
            Path::new("https://mastodon.example"),
        )],
    )
    .args(["--channel", "mastodon"])
    .output()
    .unwrap();
    assert_eq!(partial.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&partial.stdout).unwrap();
    assert_eq!(
        json["channels"][0]["reasons"][0]["code"],
        "partial_credential_pair"
    );
    assert_eq!(
        json["channels"][0]["reasons"][0]["fields"],
        serde_json::json!(["EMO_MASTODON_ACCESS_TOKEN", "EMO_MASTODON_BASE_URL"])
    );

    let invalid = isolated_command(
        home.path(),
        &[
            (
                "EMO_MASTODON_BASE_URL",
                Path::new("http://private-canary.example/path?token=endpoint-canary"),
            ),
            (
                "EMO_MASTODON_ACCESS_TOKEN",
                Path::new("mastodon-secret-canary"),
            ),
        ],
    )
    .args(["--channel", "mastodon"])
    .output()
    .unwrap();
    assert_eq!(invalid.status.code(), Some(1));
    assert_secret_free(
        &invalid,
        &[
            "private-canary.example",
            "endpoint-canary",
            "mastodon-secret-canary",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert_eq!(
        json["channels"][0]["reasons"][0]["code"],
        "invalid_endpoint"
    );

    let opaque_token = isolated_command(
        home.path(),
        &[
            (
                "EMO_MASTODON_BASE_URL",
                Path::new("https://mastodon.example"),
            ),
            (
                "EMO_MASTODON_ACCESS_TOKEN",
                Path::new("mastodon secret canary"),
            ),
        ],
    )
    .args(["--channel", "mastodon"])
    .output()
    .unwrap();
    assert_eq!(opaque_token.status.code(), Some(0));
    assert_secret_free(&opaque_token, &["mastodon secret canary"]);
    let json: serde_json::Value = serde_json::from_slice(&opaque_token.stdout).unwrap();
    assert_eq!(json["channels"][0]["configured"], "configured");
    assert_eq!(
        json["channels"][0]["credential_refs"][0]["value_inspected"],
        false
    );
}

#[test]
fn connector_compatible_boolean_and_poll_values_are_valid() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    for value in ["TRUE", "FALSE"] {
        let output = isolated_command(
            home.path(),
            &[
                ("EMO_DISCORD_BOT_TOKEN", Path::new("synthetic-token")),
                ("EMO_DISCORD_MESSAGE_CONTENT", Path::new(value)),
            ],
        )
        .args(["--channel", "discord"])
        .output()
        .unwrap();
        assert_eq!(output.status.code(), Some(0));
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["channels"][0]["configured"], "configured");
    }
    let output = isolated_command(
        home.path(),
        &[
            ("EMO_WECHAT_DESKTOP", Path::new("1")),
            ("EMO_WECHAT_DESKTOP_POLL_MS", Path::new("100")),
        ],
    )
    .args(["--channel", "wechat"])
    .output()
    .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["channels"][0]["configured"], "configured");
}

#[test]
fn selected_summary_and_partial_pairs_are_selection_scoped() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    for (channel_id, identifier, secret) in [
        ("feishu", "EMO_FEISHU_APP_ID", "EMO_FEISHU_APP_SECRET"),
        (
            "dingtalk",
            "EMO_DINGTALK_CLIENT_ID",
            "EMO_DINGTALK_CLIENT_SECRET",
        ),
        ("qq", "EMO_QQ_APP_ID", "EMO_QQ_CLIENT_SECRET"),
        ("wecom", "EMO_WECOM_BOT_ID", "EMO_WECOM_BOT_SECRET"),
        ("x", "EMO_X_ACCESS_TOKEN", "EMO_X_USER_ID"),
        (
            "whatsapp",
            "EMO_WHATSAPP_ACCESS_TOKEN",
            "EMO_WHATSAPP_PHONE_NUMBER_ID",
        ),
    ] {
        let output = isolated_command(home.path(), &[(identifier, Path::new("synthetic-id"))])
            .args(["--channel", channel_id])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["summary"]["implemented"], 1);
        assert_eq!(
            json["summary"]["registry_total"],
            emo_onboarding::CHANNELS.len()
        );
        assert_eq!(json["summary"]["invalid"], 1);
        assert_eq!(
            json["channels"][0]["reasons"][0]["code"],
            "partial_credential_pair"
        );
        assert_eq!(
            json["channels"][0]["reasons"][0]["fields"],
            serde_json::json!([secret, identifier])
        );
    }
}

#[test]
fn whatsapp_doctor_requires_bounded_allowlist_and_explicit_authorization() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    for (field, value) in [
        ("EMO_WHATSAPP_ALLOWED_RECIPIENTS", ""),
        ("EMO_WHATSAPP_ALLOWED_RECIPIENTS", "8613812345678"),
        (
            "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
            "phone:12345678,phone:12345678",
        ),
        ("EMO_WHATSAPP_SEND_AUTHORIZED", "false"),
        ("EMO_WHATSAPP_SEND_AUTHORIZED", "yes"),
    ] {
        let output = isolated_command(
            home.path(),
            &[
                ("EMO_WHATSAPP_ACCESS_TOKEN", Path::new("synthetic-token")),
                ("EMO_WHATSAPP_PHONE_NUMBER_ID", Path::new("106540352242922")),
                (
                    "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
                    Path::new("phone:8613812345678"),
                ),
                ("EMO_WHATSAPP_SEND_AUTHORIZED", Path::new("true")),
                (field, Path::new(value)),
            ],
        )
        .args(["--channel", "whatsapp"])
        .output()
        .unwrap();
        assert_eq!(output.status.code(), Some(1), "{field}={value:?}");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["channels"][0]["configured"], "invalid");
        assert!(
            json["channels"][0]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reason| reason["fields"]
                    .as_array()
                    .is_some_and(|fields| { fields.iter().any(|item| item == field) }))
        );
        assert_secret_free(&output, &["synthetic-token"]);
    }

    for missing in [
        "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
        "EMO_WHATSAPP_SEND_AUTHORIZED",
    ] {
        let mut environment = vec![
            ("EMO_WHATSAPP_ACCESS_TOKEN", Path::new("synthetic-token")),
            ("EMO_WHATSAPP_PHONE_NUMBER_ID", Path::new("106540352242922")),
            (
                "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
                Path::new("phone:8613812345678"),
            ),
            ("EMO_WHATSAPP_SEND_AUTHORIZED", Path::new("true")),
        ];
        environment.retain(|(name, _)| *name != missing);
        let output = isolated_command(home.path(), &environment)
            .args(["--channel", "whatsapp"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "missing {missing}");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["channels"][0]["configured"], "invalid");
        assert!(
            json["channels"][0]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reason| {
                    reason["code"] == "missing_field"
                        && reason["fields"]
                            .as_array()
                            .is_some_and(|fields| fields.iter().any(|item| item == missing))
                })
        );
    }
}

#[test]
fn matrix_offline_doctor_is_redacted_and_fails_closed_on_send_policy() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let output = isolated_command(
        home.path(),
        &[
            (
                emo_channel_matrix::ENV_ACCESS_TOKEN,
                Path::new("matrix-secret-canary"),
            ),
            (
                emo_channel_matrix::ENV_HOMESERVER,
                Path::new("http://matrix.example.org"),
            ),
            (
                emo_channel_matrix::ENV_ROOMS,
                Path::new("!room:example.org"),
            ),
        ],
    )
    .args(["--channel", "matrix"])
    .output()
    .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_secret_free(&output, &["matrix-secret-canary"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["channels"][0]["id"], "matrix");
    assert_eq!(json["channels"][0]["configured"], "invalid");
    assert_eq!(
        json["channels"][0]["reasons"][0]["code"],
        "invalid_endpoint"
    );
    assert_eq!(
        json["channels"][0]["credential_refs"][0]["value_inspected"],
        false
    );

    let output = isolated_command(
        home.path(),
        &[
            (
                emo_channel_matrix::ENV_ACCESS_TOKEN,
                Path::new("matrix-secret-canary"),
            ),
            (
                emo_channel_matrix::ENV_HOMESERVER,
                Path::new("https://matrix.example.org"),
            ),
            (
                emo_channel_matrix::ENV_ROOMS,
                Path::new("!room:example.org"),
            ),
            (emo_channel_matrix::ENV_SEND_ENABLED, Path::new("true")),
            (
                emo_channel_matrix::ENV_SEND_ROOMS,
                Path::new("!other:example.org"),
            ),
        ],
    )
    .args(["--channel", "matrix"])
    .output()
    .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_secret_free(&output, &["matrix-secret-canary"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["channels"][0]["configured"], "invalid");
}

#[test]
fn arbitrary_https_endpoint_override_fails_closed_without_echoing_it() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    let output = isolated_command(
        home.path(),
        &[
            ("EMO_FEISHU_APP_ID", Path::new("synthetic-id")),
            ("EMO_FEISHU_APP_SECRET", Path::new("synthetic-secret")),
            ("EMO_FEISHU_DOMAIN", Path::new("https://attacker.example")),
        ],
    )
    .args(["--channel", "feishu"])
    .output()
    .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_secret_free(&output, &["attacker.example", "synthetic-secret"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["channels"][0]["reasons"][0]["code"],
        "invalid_endpoint"
    );
}

#[test]
#[cfg(unix)]
fn database_permissions_are_audited_without_mutating_the_database() {
    use std::os::unix::fs::PermissionsExt;

    let home = private_tempdir();
    let database = home.path().join("facts.db");
    emo_store::FactStore::open(&database).unwrap();
    let before = std::fs::read(&database).unwrap();
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o666)).unwrap();
    let output = isolated_command(home.path(), &[]).output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(std::fs::read(&database).unwrap(), before);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["checks"][0]["id"], "local_permissions");
    assert_eq!(json["checks"][0]["status"], "fail");
    assert_eq!(json["checks"][0]["reason"]["code"], "permission_too_open");
}

#[test]
fn extra_user_table_fails_the_schema_audit() {
    let home = private_tempdir();
    let database = home.path().join("facts.db");
    drop(emo_store::FactStore::open(&database).unwrap());
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch("CREATE TABLE raw_messages (id INTEGER PRIMARY KEY, body TEXT);")
        .unwrap();
    drop(connection);
    let output = isolated_command(home.path(), &[]).output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["checks"][1]["status"], "fail");
    assert_eq!(
        json["checks"][1]["reason"]["code"],
        "message_persistence_forbidden"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("raw_messages"));
}

#[test]
fn wechat_version_prefix_must_be_literal_or_the_channel_is_invalid() {
    let home = private_tempdir();
    emo_store::FactStore::open(home.path().join("facts.db")).unwrap();
    for value in [
        "4.*", "*4.2", "4.?", "4.[2]", "4.2|3", "4.2 beta",
        // Interior NULs are rejected in the in-memory validator tests. The OS
        // cannot represent one in a subprocess environment value, so they are
        // deliberately not exercised through the CLI.
        "*", "", "   ",
    ] {
        let output = isolated_command(
            home.path(),
            &[
                ("EMO_WECHAT_DESKTOP", Path::new("1")),
                (
                    "EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX",
                    Path::new(value),
                ),
            ],
        )
        .args(["--channel", "wechat"])
        .output()
        .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "the prefix {value:?} must fail closed"
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            json["channels"][0]["configured"], "invalid",
            "the prefix {value:?} must not be reported as configured"
        );
        assert!(
            json["channels"][0]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reason| {
                    reason["fields"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|field| field == "EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX")
                }),
            "the prefix {value:?} must name the rejected variable"
        );
    }
    for value in ["4.2.1", "4.2", "4.2.1-beta", " 4.2.1 "] {
        let output = isolated_command(
            home.path(),
            &[
                ("EMO_WECHAT_DESKTOP", Path::new("1")),
                (
                    "EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX",
                    Path::new(value),
                ),
            ],
        )
        .args(["--channel", "wechat"])
        .output()
        .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "the literal prefix {value:?} must stay valid"
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let diagnostic = &json["channels"][0];
        assert_eq!(diagnostic["configured"], "configured");
        assert_eq!(diagnostic["authorized"], "not_checked");
        assert_eq!(diagnostic["capabilities"]["receive"], false);
        assert_eq!(diagnostic["capabilities"]["send_text"], false);
        assert!(
            diagnostic["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reason| {
                    reason["code"] == "desktop_operations_paused"
                        && reason["remediation"] == "check_daemon_desktop_status"
                })
        );
    }
}
