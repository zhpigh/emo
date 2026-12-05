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
            ("EMO_FEISHU_DOMAIN", Path::new(endpoint)),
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
    assert_secret_free(&output, &["feishu-secret-canary", "telegram-secret-canary"]);

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["mode"], "offline");
    assert_eq!(json["exit_code"], 0);
    assert_eq!(json["channels"].as_array().unwrap().len(), 8);
    assert_eq!(
        json["channels"][0]["credential_refs"][0]["value_inspected"],
        false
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
        .args(["--channel", "slack", "--channel", "email"])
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
    assert_eq!(json["channels"][1]["id"], "email");
    assert_eq!(json["channels"][1]["implemented"], false);
    assert_eq!(json["channels"][1]["reasons"][0]["code"], "unknown_channel");
    assert_eq!(
        json["channels"][1]["reasons"][0]["remediation"],
        "select_implemented_channel"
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
        json["channels"][0]["reasons"][0]["fields"][0],
        "EMO_SLACK_BOT_TOKEN"
    );
    assert_eq!(json["channels"][0]["authorized"], "not_checked");
}
