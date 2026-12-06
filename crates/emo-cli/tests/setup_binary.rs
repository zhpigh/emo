use std::path::{Path, PathBuf};
use std::process::Command;

use emo_cli::setup::{self, SetupOptions};

fn write_executable(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|directory| {
            let candidate = directory.join(name);
            candidate.is_file().then_some(candidate)
        })
    })
}

fn options(user_home: &Path, emo_home: &Path) -> SetupOptions {
    let executable = std::env::current_exe().unwrap();
    SetupOptions {
        user_home: user_home.to_path_buf(),
        config_overrides: Default::default(),
        emo_home: emo_home.to_path_buf(),
        mcp_command: executable.clone(),
        daemon_command: Some(executable),
        path_entries: Vec::new(),
        project_root: None,
        acknowledge_project_overrides: false,
        dry_run: false,
    }
}

fn initialize_store(emo_home: &Path) {
    emo_store::FactStore::open(emo_home.join("facts.db")).unwrap();
}

#[test]
fn daemon_failure_exits_nonzero_without_writing_harness_config() {
    let user = tempfile::tempdir().unwrap();
    let emo = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let mcp = bin.path().join("emo-mcp");
    let daemon = bin.path().join("emo-daemon");
    write_executable(&mcp, "#!/bin/sh\nexit 0\n");
    write_executable(&daemon, "#!/bin/sh\nexit 1\n");

    let claude_config = user.path().join(".claude.json");
    std::fs::write(&claude_config, b"{\"keep\":true}\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_emo"))
        .args(["--home"])
        .arg(emo.path())
        .arg("setup")
        .env("HOME", user.path())
        .env("PATH", bin.path())
        .env("EMO_MCP_BIN", &mcp)
        .env("EMO_DAEMON_BIN", &daemon)
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "setup must fail when the daemon cannot start"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("daemon startup failed"),
        "missing clear daemon diagnostic: {stderr}"
    );
    assert_eq!(
        std::fs::read(&claude_config).unwrap(),
        b"{\"keep\":true}\n",
        "failed setup must not write Harness config"
    );
    assert!(!emo.path().join("GUIDE.md").exists());
}

/// D4: a config-only install writes the Harness config and initializes the
/// task-fact store without ever starting the daemon, so no process is left
/// behind. The fake daemon records any spawn with a marker file. The test uses
/// only its own exclusive temporary home and never touches an existing process.
#[test]
fn config_only_setup_writes_configs_without_starting_the_daemon() {
    let user = tempfile::tempdir().unwrap();
    let emo = tempfile::tempdir().unwrap();
    let home = emo.path().join("fresh-home");
    let bin = tempfile::tempdir().unwrap();
    let marker = bin.path().join("daemon-was-spawned");
    let mcp = bin.path().join("emo-mcp");
    let daemon = bin.path().join("emo-daemon");
    write_executable(&mcp, "#!/bin/sh\nexit 0\n");
    write_executable(
        &daemon,
        &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
    );
    let claude_config = user.path().join(".claude.json");
    std::fs::write(&claude_config, b"{\"keep\":true}\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_emo"))
        .args(["--home"])
        .arg(&home)
        .arg("setup")
        .arg("--config-only")
        .env_clear()
        .env("HOME", user.path())
        .env("PATH", bin.path())
        .env("EMO_MCP_BIN", &mcp)
        .env("EMO_DAEMON_BIN", &daemon)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "config-only setup failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !marker.exists(),
        "config-only setup must never spawn the daemon"
    );
    let rendered = std::fs::read_to_string(&claude_config).unwrap();
    assert!(rendered.contains("\"keep\""), "{rendered}");
    assert!(rendered.contains("mcpServers"), "{rendered}");
    assert!(rendered.contains("\"emo\""), "{rendered}");
    assert!(
        home.join("facts.db").is_file(),
        "config-only setup must initialize the task-fact store, creating EMO_HOME"
    );
    assert!(
        !home.join("run").exists(),
        "config-only setup must not create a daemon runtime directory"
    );
}

#[test]
fn claude_mcp_get_sees_non_default_config_dir() {
    let Some(claude) = find_in_path("claude") else {
        eprintln!("skipping live Claude Code check: claude is not installed");
        return;
    };
    let user = tempfile::tempdir().unwrap();
    let emo = tempfile::tempdir().unwrap();
    let claude_config_dir = user.path().join("custom-claude");
    initialize_store(emo.path());

    let mut setup_options = options(user.path(), emo.path());
    setup_options
        .config_overrides
        .insert("CLAUDE_CONFIG_DIR", claude_config_dir.clone());
    let mut report = setup::plan(&setup_options).unwrap();
    setup::apply(&mut report).unwrap();

    let output = Command::new(claude)
        .args(["mcp", "get", "emo"])
        .env("HOME", user.path())
        .env("CLAUDE_CONFIG_DIR", &claude_config_dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "claude mcp get emo failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("emo"),
        "claude did not report the emo server: {stdout}"
    );
    assert!(
        !user.path().join(".claude.json").exists(),
        "setup must only write under CLAUDE_CONFIG_DIR"
    );
}

#[test]
fn codex_mcp_get_sees_a_created_missing_codex_home() {
    let Some(codex) = find_in_path("codex") else {
        eprintln!("skipping live Codex check: codex is not installed");
        return;
    };
    let user = tempfile::tempdir().unwrap();
    let emo = tempfile::tempdir().unwrap();
    let codex_home = user.path().join("codex-does-not-exist");
    assert!(!codex_home.exists());
    initialize_store(emo.path());

    let mut setup_options = options(user.path(), emo.path());
    setup_options
        .config_overrides
        .insert("CODEX_HOME", codex_home.clone());
    let mut report = setup::plan(&setup_options).unwrap();
    setup::apply(&mut report).unwrap();
    assert!(
        codex_home.is_dir(),
        "setup must create a missing CODEX_HOME"
    );

    let output = Command::new(codex)
        .args(["mcp", "get", "emo"])
        .env("HOME", user.path())
        .env("CODEX_HOME", &codex_home)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "codex mcp get emo failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("emo"),
        "codex did not report the emo server: {stdout}"
    );
    assert!(!user.path().join(".codex").exists());
}
