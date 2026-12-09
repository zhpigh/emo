use std::path::{Path, PathBuf};
use std::process::Command;

use emo_cli::setup::{self, SetupOptions};
use serde_json::Value;

/// Write `body` to `path` and make it executable, so a test can execute it.
///
/// The bytes are published by a child process that is reaped before this
/// function returns. That ordering is what makes the result safe to execute:
/// the child's write descriptor is closed and the kernel has run the child's
/// deferred `__fput` by the time `wait` reports the exit, so the inode this
/// publishes carries no outstanding writer.
///
/// Writing the file in-process is not enough. `std::fs::write` opens the
/// destination `O_WRONLY`, and the kernel keeps the destination inode's
/// per-inode write count above zero until the write descriptor is released.
/// Linux refuses to `exec` an inode whose write count is still above zero
/// (`ETXTBSY`), and `close()` does not release the count synchronously: it
/// goes through `fput()`, which defers `__fput()` -- the function that calls
/// `put_write_access()` -- to task work that is not ordered against the
/// following spawn. So a file written in-process can be exec'd while its own
/// writer is still counted, and the exec fails with "Text file busy".
fn write_executable(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    publish_file(path, body.as_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Publish `bytes` at `path` from a child process, and wait for that child.
///
/// The child writes the bytes and exits; the parent only returns once `wait`
/// has reaped it. The child's write descriptor is closed while it exits, and
/// the kernel runs the child's deferred `__fput` before the child becomes a
/// zombie, so by the time `wait` returns the published inode has no
/// outstanding writer. Unlike a retry or a sleep, this is an ordering
/// guarantee rather than a probability.
///
/// The bytes travel over the child's stdin, so arbitrary content -- including
/// content with newlines and quotes -- is copied verbatim rather than being
/// spliced into a shell script.
///
/// The callers are two kinds. Most of them publish the shell fixtures, which
/// do have a `#!/bin/sh` shebang and are spawned by the CLI; the rest publish
/// the `emo` binary itself, which has no shebang but still needs `/bin/sh`
/// here purely as a tool that writes the bytes out verbatim. `/bin/sh` is
/// used either way, and the test already requires a POSIX shell.
fn publish_file(path: &Path, bytes: &[u8]) {
    let staging = staging_path(path);
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg("cat > \"$1\"")
        .arg("sh")
        .arg(&staging)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(bytes).unwrap();
    }
    let status = child.wait().unwrap();
    assert!(status.success(), "writing {} failed", staging.display());
    std::fs::rename(&staging, path).unwrap();
}

/// A sibling path to publish through, so the rename stays inside one
/// directory and one filesystem.
fn staging_path(path: &Path) -> PathBuf {
    let mut staging = path.as_os_str().to_owned();
    staging.push(".staged");
    PathBuf::from(staging)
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

/// Put the built `emo` binary at `target` so a test can execute it.
///
/// The binary has to live at its own path, not be executed from the build
/// directory: the second test resolves `emo-mcp` as a sibling of the running
/// binary (`setup::resolve_command` prefers `EMO_MCP_BIN`, then a sibling of
/// `current_exe()`, then `PATH`), so the test only means something if the
/// binary really runs from the install directory.
///
/// A hard link is preferred because it publishes the built binary without
/// writing anything: the link shares the source inode, so there is no writer
/// on it at all and `exec` cannot fail with `ETXTBSY`. It also keeps
/// `current_exe()` equal to the path that was executed, which a symlink would
/// not: on Linux `current_exe()` resolves a symlink to its target, which would
/// move the sibling lookup to the build directory and silently change what the
/// second test verifies.
///
/// A hard link needs both paths on one filesystem. When they are not -- the
/// usual reason being `EXDEV` -- the fallback copies the bytes in a child
/// process and waits for it, so the published inode has no outstanding writer
/// either. Any other link failure falls back the same way rather than
/// aborting the test: the fallback is race-free too, so there is nothing to
/// gain by failing here. The reason for the failure is not distinguished
/// (`link()` also reports `EEXIST` when the target already exists, and fails
/// on a read-only filesystem or without permission); today every `target`
/// here is freshly created, so those cases are not expected to be hit.
/// Copying in-process instead would leave the destination inode's write
/// count above zero until the kernel's deferred `__fput` runs, and the
/// following `exec` can lose that race with `ETXTBSY`.
///
/// On the hard-link path `target` and `CARGO_BIN_EXE_emo` are the *same
/// inode*. That is why the link needs no `chmod`: cargo already produced the
/// artifact executable. It also means a caller must only ever read `target`
/// -- writing to it would write into cargo's build output. The fallback path
/// publishes a separate inode and has no such constraint.
fn install_executable(source: &Path, target: &Path) {
    if std::fs::hard_link(source, target).is_ok() {
        return;
    }
    // Cross-device, or the link was refused: publish the bytes through a
    // child process and wait for it.
    let bytes = std::fs::read(source).unwrap();
    publish_file(target, &bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn binary_only_access_guide_and_printed_fallback_match_release_assets() {
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("emo");
    let home = root.path().join("home");
    let user = root.path().join("user");
    std::fs::create_dir(&user).unwrap();
    install_executable(Path::new(env!("CARGO_BIN_EXE_emo")), &cli);
    let mcp = root.path().join("emo-mcp");
    let daemon = root.path().join("emo-daemon");
    write_executable(&mcp, "#!/bin/sh\nexit 1\n");
    write_executable(&daemon, "#!/bin/sh\nexit 1\n");
    let run = |args: &[&str]| {
        let result = Command::new(&cli)
            .arg("--home")
            .arg(&home)
            .args(args)
            .env_clear()
            .env("HOME", &user)
            .env("EMO_HOME", &home)
            .env("PATH", root.path())
            .env("EMO_MCP_BIN", &mcp)
            .env("EMO_DAEMON_BIN", &daemon)
            .current_dir(&user)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    for (format, expected) in [
        ("guide", setup::access_authority()),
        ("manifest", setup::ACCESS_MANIFEST.to_owned()),
        ("schema", setup::ACCESS_SCHEMA.to_owned()),
    ] {
        assert_eq!(run(&["access-guide", "--format", format]), expected);
    }
    assert!(!home.exists());
    let preview = run(&["setup", "--dry-run"]);
    for line in setup::PORTABLE_QUICKSTART
        .lines()
        .filter(|line| !line.is_empty())
    {
        assert!(preview.contains(line));
    }
    assert!(preview.contains("/absolute/path/to/emo-mcp"));
    assert!(preview.contains("top-level mcpServers key is only an example"));
    let json_start = preview.find("{\n    \"mcpServers\"").unwrap();
    let json_end = preview[json_start..].find("\n  }").unwrap() + json_start + 4;
    let recipe: Value = serde_json::from_str(&preview[json_start..json_end]).unwrap();
    assert_eq!(
        recipe["mcpServers"]["emo"],
        serde_json::json!({
            "type": "stdio", "command": "/absolute/path/to/emo-mcp", "args": [],
            "env": {"EMO_HOME": "/absolute/path/to/emo-home"}
        })
    );
    assert!(!preview.contains("--text <"));
    assert!(!home.exists());
    let output = run(&["setup", "--config-only"]);
    assert!(output.contains("UNVERIFIED"));
    let guide = std::fs::read_to_string(home.join("GUIDE.md")).unwrap();
    assert!(guide.contains(setup::PORTABLE_QUICKSTART.trim_end()));
    assert_eq!(guide, setup::guide_text());
    assert!(guide.contains("emo --home <home> access-guide --format manifest"));
    assert!(guide.contains("emo --home <home> access-guide --format schema"));
    assert!(!root.path().join("ambient-unused").exists());
}

#[test]
fn cli_rejects_relative_empty_and_ambiguous_home_values_before_setup() {
    let user = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let mcp = bin.path().join("emo-mcp");
    let daemon = bin.path().join("emo-daemon");
    write_executable(&mcp, "#!/bin/sh\nexit 0\n");
    write_executable(&daemon, "#!/bin/sh\nexit 0\n");

    let run = |home: Option<&str>, env_home: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
        command
            .args(["setup", "--dry-run"])
            .env_clear()
            .env("HOME", user.path())
            .env("PATH", bin.path())
            .env("EMO_MCP_BIN", &mcp)
            .env("EMO_DAEMON_BIN", &daemon)
            .current_dir(root.path());
        if let Some(home) = home {
            command.args(["--home", home]);
        }
        if let Some(env_home) = env_home {
            command.env("EMO_HOME", env_home);
        }
        command.output().unwrap()
    };

    for (home, env_home) in [
        (Some("relative-home"), None),
        (None, Some("relative-home")),
        (None, Some("")),
        (Some("/fixture/absolute-home"), Some("relative-home")),
    ] {
        let output = run(home, env_home);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "emo: invalid_input: invalid input: --home and EMO_HOME must be non-empty absolute paths\n"
        );
    }
    let output = run(Some("/fixture/absolute-home"), Some("/fixture/other-home"));
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "emo: invalid_input: invalid input: --home and EMO_HOME must refer to the same absolute path when both are set\n"
    );
    assert!(!root.path().join("relative-home").exists());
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

#[tokio::test]
async fn ordinary_setup_rejects_legacy_unknown_and_relative_mcp_before_writes() {
    use emo_daemon::{EmoPaths, ServerConfig, start};
    use std::time::Duration;

    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user");
    let paths = EmoPaths::from_home(root.path().join("emo"));
    let install = root.path().join("install");
    let path_bin = root.path().join("path-bin");
    let cli = install.join("emo");
    let sibling = install.join("emo-mcp");
    let path_candidate = path_bin.join("emo-mcp");
    let explicit = root.path().join("explicit-mcp");
    let launched = user.join("mcp-launched");
    let config = user.join(".claude.json");
    let skill = user.join(".claude/skills/emo/SKILL.md");
    let guide = paths.root.join("GUIDE.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&paths.root).unwrap();
    std::fs::create_dir_all(&install).unwrap();
    install_executable(Path::new(env!("CARGO_BIN_EXE_emo")), &cli);
    let originals: [(&Path, &[u8]); 3] = [
        (&config, b"{\"keep\":true}\n"),
        (&skill, b"existing skill\n"),
        (&guide, b"existing guide\n"),
    ];
    for (path, bytes) in originals {
        std::fs::write(path, bytes).unwrap();
    }
    let daemon = start(paths.clone(), ServerConfig::default(), vec![])
        .await
        .unwrap();

    let legacy = include_str!("fixtures/mcp-catalog.sh");
    let unknown = legacy.replace(
        r#""serverInfo":{"name":"emo"}"#,
        r#""serverInfo":{"name":"emo"},"capabilities":{"experimental":{"emo.desktopContract":{"contract":"fixture_unknown_v999"}}}"#,
    );
    assert_ne!(legacy, unknown);
    for (file, label, script) in [
        (&explicit, "override", legacy),
        (&sibling, "sibling", legacy),
        (&path_candidate, "PATH", unknown.as_str()),
    ] {
        let script = script.replacen(
            "#!/bin/sh\n",
            &format!("#!/bin/sh\nprintf '%s' '{label}' > \"$HOME/mcp-launched\"\n"),
            1,
        );
        write_executable(file, &script);
    }
    // All absolute sources must be probed, not just an explicit override. With
    // all three installed, an explicit override wins, then the sibling, then PATH.
    for (source, override_command, diagnostic, expected_launch) in [
        (
            "override",
            Some(explicit.as_path()),
            "missing the required desktop contract",
            Some("override"),
        ),
        (
            "sibling",
            None,
            "missing the required desktop contract",
            Some("sibling"),
        ),
        ("PATH", None, "declares an unknown one", Some("PATH")),
        (
            "relative",
            Some(Path::new("./explicit-mcp")),
            "must be an executable at an absolute path",
            None,
        ),
    ] {
        if source == "PATH" {
            std::fs::remove_file(&sibling).unwrap();
        }
        let mut command = tokio::process::Command::new(&cli);
        command
            .env_clear()
            .env("HOME", &user)
            .env("PATH", &path_bin)
            .current_dir(root.path())
            .arg("--home")
            .arg(&paths.root)
            .arg("setup")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        if let Some(value) = override_command {
            command.env("EMO_MCP_BIN", value);
        }
        let output = tokio::time::timeout(Duration::from_secs(15), command.output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success(), "{source} setup must fail");
        assert!(output.stdout.is_empty(), "{source} emitted a setup report");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(diagnostic), "{source}: {stderr}");
        assert!(!stderr.contains("fixture_unknown_v999"));
        if let Some(expected) = expected_launch {
            assert_eq!(std::fs::read_to_string(&launched).unwrap(), expected);
            std::fs::remove_file(&launched).unwrap();
        } else {
            assert!(!launched.exists());
        }
        for (path, bytes) in originals {
            assert_eq!(std::fs::read(path).unwrap(), bytes, "{source}: {path:?}");
        }
    }
    daemon.shutdown().await.unwrap();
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
    let mcp_marker = user.path().join("mcp-was-spawned");
    let daemon_marker = user.path().join("daemon-was-spawned");
    let mcp = bin.path().join("emo-mcp");
    let daemon = bin.path().join("emo-daemon");
    write_executable(&mcp, "#!/bin/sh\n: > \"$HOME/mcp-was-spawned\"\nexit 1\n");
    write_executable(
        &daemon,
        "#!/bin/sh\n: > \"$HOME/daemon-was-spawned\"\nexit 1\n",
    );
    let claude_config = user.path().join(".claude.json");
    std::fs::write(&claude_config, b"{\"keep\":true}\n").unwrap();

    let run = |mode| {
        Command::new(env!("CARGO_BIN_EXE_emo"))
            .arg("--home")
            .arg(&home)
            .args(["setup", mode])
            .env_clear()
            .env("HOME", user.path())
            .env("PATH", bin.path())
            .env("EMO_MCP_BIN", &mcp)
            .env("EMO_DAEMON_BIN", &daemon)
            .current_dir(user.path())
            .output()
            .unwrap()
    };
    let dry_run = run("--dry-run");
    assert!(dry_run.status.success());
    assert_eq!(std::fs::read(&claude_config).unwrap(), b"{\"keep\":true}\n");
    assert!(!home.exists());
    assert!(!mcp_marker.exists());
    assert!(!daemon_marker.exists());

    let output = run("--config-only");

    assert!(
        output.status.success(),
        "config-only setup failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let native = std::fs::read_to_string(user.path().join(".claude/skills/emo/SKILL.md")).unwrap();
    let (header, skill) = native
        .strip_prefix("---\n")
        .unwrap()
        .split_once("\n---\n")
        .unwrap();
    let document = yaml_edit::YamlFile::parse(header).to_result().unwrap();
    let fields = document.document().unwrap().as_mapping().unwrap();
    assert!(yaml_edit::yaml_eq(&fields.get("name").unwrap(), &"emo"));
    let description = fields
        .get("description")
        .unwrap()
        .as_scalar()
        .unwrap()
        .as_string();
    assert!(description.contains("Implemented channels:"));
    assert!(skill.contains(setup::PORTABLE_QUICKSTART.trim_end()));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("UNVERIFIED"));
    assert!(!stdout.contains("daemon ready"));
    assert!(!mcp_marker.exists(), "config-only must not probe MCP");
    assert!(
        !daemon_marker.exists(),
        "config-only must not spawn the daemon"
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

/// D2 at the CLI layer: an ambiguous OpenCode, Kilo or gptme config is
/// isolated by default. The run exits successfully, prints a readable reason
/// that names only files, leaves the ambiguous files byte-for-byte unchanged,
/// and still installs the healthy client next to it. `--config-only` keeps the
/// daemon out of the picture; a fake daemon records any spawn.
#[test]
fn ambiguous_clients_are_isolated_by_default_and_the_cli_succeeds() {
    for (case, label) in [
        ("opencode", "OpenCode"),
        ("kilocode", "Kilo Code CLI"),
        ("gptme", "gptme"),
    ] {
        let user = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let home = root.path().join("emo-home");
        let marker = bin.path().join("daemon-was-spawned");
        let mcp = bin.path().join("emo-mcp");
        let daemon = bin.path().join("emo-daemon");
        write_executable(&mcp, "#!/bin/sh\nexit 0\n");
        write_executable(
            &daemon,
            &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
        );

        let qwen = user.path().join(".qwen/settings.json");
        std::fs::create_dir_all(qwen.parent().unwrap()).unwrap();
        let qwen_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
        std::fs::write(&qwen, qwen_before).unwrap();

        let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
        command
            .current_dir(project.path())
            .args(["--home"])
            .arg(&home)
            .args(["setup", "--config-only"])
            .env_clear()
            .env("HOME", user.path())
            .env("PATH", bin.path())
            .env("EMO_MCP_BIN", &mcp)
            .env("EMO_DAEMON_BIN", &daemon);

        let (ambiguous_files, reason): (Vec<(PathBuf, Vec<u8>)>, &str) = match case {
            "opencode" => {
                let directory = root.path().join("opencode-config");
                std::fs::create_dir_all(&directory).unwrap();
                let json = directory.join("opencode.json");
                let jsonc = directory.join("opencode.jsonc");
                let json_before = br#"{"mcp":{"other":{"command":"other"}}}"#;
                let jsonc_before = br#"{"private_canary":true}"#;
                std::fs::write(&json, json_before).unwrap();
                std::fs::write(&jsonc, jsonc_before).unwrap();
                command.env("EMO_OPENCODE_CONFIG_DIR", &directory);
                (
                    vec![(json, json_before.to_vec()), (jsonc, jsonc_before.to_vec())],
                    "multiple supported config files",
                )
            }
            "kilocode" => {
                let directory = root.path().join("kilo-config");
                std::fs::create_dir_all(&directory).unwrap();
                let kilo = directory.join("kilo.json");
                let alternate = directory.join("kilo.jsonc");
                let kilo_before = br#"{"mcp":{"other":{"command":"other"}}}"#;
                let alternate_before = br#"{"private_canary":true}"#;
                std::fs::write(&kilo, kilo_before).unwrap();
                std::fs::write(&alternate, alternate_before).unwrap();
                command.env("EMO_KILO_CONFIG_PATH", &kilo);
                (
                    vec![
                        (kilo, kilo_before.to_vec()),
                        (alternate, alternate_before.to_vec()),
                    ],
                    "multiple supported config files",
                )
            }
            _ => {
                let directory = root.path().join("gptme-config");
                std::fs::create_dir_all(&directory).unwrap();
                let config = directory.join("config.toml");
                let layer = directory.join("config.local.toml");
                let config_before = b"# keep\n[mcp]\nenabled = true\n";
                let layer_before = b"# private_canary\n[mcp]\nenabled = false\n";
                std::fs::write(&config, config_before).unwrap();
                std::fs::write(&layer, layer_before).unwrap();
                command.env("EMO_GPTME_CONFIG_PATH", &config);
                (
                    vec![
                        (config, config_before.to_vec()),
                        (layer, layer_before.to_vec()),
                    ],
                    "sibling runtime/local config layers",
                )
            }
        };

        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{case}: default isolation must not fail the run: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let text = format!("{stdout}{stderr}");
        assert!(
            text.contains(&format!("skipped {label}: ambiguous config")),
            "{case}: the isolated client and its reason must be reported: {text}"
        );
        assert!(text.contains(reason), "{case}: {text}");
        assert!(
            text.contains("configured Qwen Code"),
            "{case}: the healthy client must still be installed: {text}"
        );
        assert!(
            !text.contains("private_canary"),
            "{case}: the output must not echo configuration contents: {text}"
        );
        for (path, before) in &ambiguous_files {
            assert_eq!(
                &std::fs::read(path).unwrap(),
                before,
                "{case}: an isolated client's files must stay byte-for-byte unchanged: {}",
                path.display()
            );
        }
        assert_ne!(
            std::fs::read(&qwen).unwrap(),
            qwen_before.as_bytes(),
            "{case}: the healthy client config was not written"
        );
        let qwen_after: Value = serde_json::from_slice(&std::fs::read(&qwen).unwrap()).unwrap();
        assert_eq!(
            qwen_after["mcpServers"]["emo"]["command"],
            mcp.to_str().unwrap(),
            "{case}: the healthy client must point at emo-mcp: {qwen_after}"
        );
        assert_eq!(
            qwen_after["mcpServers"]["emo"]["env"]["EMO_HOME"],
            home.to_str().unwrap(),
            "{case}: the healthy client must point at EMO_HOME: {qwen_after}"
        );
        assert!(
            !marker.exists(),
            "{case}: a config-only run must not spawn the daemon"
        );
        assert!(
            home.join("facts.db").is_file(),
            "{case}: config-only setup initializes the store"
        );
    }
}

/// Compare an initialized config, a typed conflict, and missing official
/// initialization with the same otherwise-working CLI invocation.
#[test]
fn antigravity_strict_conflict_is_read_only_but_default_isolates_it() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user");
    let project = root.path().join("project");
    let mcp = root.path().join("bin/emo-mcp");
    let daemon = root.path().join("bin/emo-daemon");
    let config = user.join(".gemini/config/mcp_config.json");
    let qwen = user.join(".qwen/settings.json");
    let marker = root.path().join("spawned");
    let fixture = "#!/bin/sh\n: > \"$EMO_TEST_SPAWN_MARKER\"\nexit 1\n";
    for binary in [&mcp, &daemon] {
        write_executable(binary, fixture);
    }
    for dir in [
        project.as_path(),
        config.parent().unwrap(),
        qwen.parent().unwrap(),
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let qwen_before = br#"{"mcpServers":{"other":{"command":"qwen-other"}}}"#;
    let conflict = br#"{"mcpServers":{"emo":{"command":"private-config-canary"}}}"#;
    std::fs::write(&qwen, qwen_before).unwrap();
    std::fs::write(&config, conflict).unwrap();
    let home = root.path().join("emo-home");
    let run = |flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_emo"))
            .current_dir(&project)
            .args(["--home"])
            .arg(&home)
            .arg("setup")
            .args(flags)
            .env_clear()
            .env("HOME", &user)
            .env("PATH", mcp.parent().unwrap())
            .env("EMO_MCP_BIN", &mcp)
            .env("EMO_DAEMON_BIN", &daemon)
            .env("EMO_TEST_SPAWN_MARKER", &marker)
            .output()
            .unwrap()
    };
    for flags in [
        &["--strict", "--config-only"][..],
        &["--strict", "--dry-run"],
        &["--strict"],
    ] {
        let output = run(flags);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{flags:?}: {stderr}");
        assert!(stderr.contains("Google Antigravity"), "{stderr}");
        assert!(stderr.contains("existing emo entry differs"), "{stderr}");
        assert!(!stderr.contains("private-config-canary"), "{stderr}");
        assert_eq!(std::fs::read(&config).unwrap(), conflict);
        assert_eq!(std::fs::read(&qwen).unwrap(), qwen_before);
        assert!(!home.exists(), "must not write a lock, guide or facts.db");
        assert!(!marker.exists(), "must not spawn either binary");
    }

    let output = run(&["--config-only"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("skipped Google Antigravity: existing emo entry differs"));
    assert!(stdout.contains("configured Qwen Code"));
    assert!(!stdout.contains("private-config-canary"));
    assert_eq!(std::fs::read(&config).unwrap(), conflict);
    assert_ne!(std::fs::read(&qwen).unwrap(), qwen_before);

    std::fs::write(&config, br#"{"mcpServers":{"other":{"command":"other"}}}"#).unwrap();
    for _ in 0..2 {
        let output = run(&["--strict", "--config-only"]);
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("configured Google Antigravity"));
        let rendered: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(rendered["mcpServers"]["other"]["command"], "other");
        assert_eq!(
            rendered["mcpServers"]["emo"],
            serde_json::json!({"command": mcp, "args": [], "env": {"EMO_HOME": home}})
        );
    }

    std::fs::remove_file(&config).unwrap();
    let output = run(&["--strict", "--config-only"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Antigravity MCP config is missing"));
    assert!(
        !config.exists(),
        "setup must never create the official config"
    );
    assert!(!marker.exists());
}

#[test]
fn antigravity_dry_run_compares_only_a_known_absolute_candidate() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user");
    let home = root.path().join("home");
    let config = user.join(".gemini/config/mcp_config.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let candidate = root.path().join("missing/emo-mcp");
    let run = |command: &Path, dry: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_emo"));
        cmd.current_dir(root.path())
            .arg("--home")
            .arg(&home)
            .args(["setup", "--strict"])
            .env_clear()
            .env("HOME", &user)
            .env("EMO_MCP_BIN", command)
            .env("PATH", root.path());
        if dry {
            cmd.arg("--dry-run");
        } else {
            cmd.arg("--config-only");
        }
        cmd.output().unwrap()
    };
    for (stored, command, success, diagnostic) in [
        (
            candidate.as_path(),
            candidate.as_path(),
            true,
            "detected Google Antigravity",
        ),
        (
            Path::new("/different"),
            candidate.as_path(),
            false,
            "existing emo entry differs",
        ),
        (
            candidate.as_path(),
            Path::new("unresolved"),
            true,
            "UNVERIFIED: no known absolute",
        ),
        (
            Path::new("/absolute/path/to/emo-mcp"),
            Path::new("unresolved"),
            true,
            "UNVERIFIED: no known absolute",
        ),
    ] {
        let bytes=serde_json::to_vec(&serde_json::json!({"mcpServers":{"emo":{"command":stored,"args":[],"env":{"EMO_HOME":home}}}})).unwrap();
        std::fs::write(&config, &bytes).unwrap();
        let result = run(command, true);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(result.status.success(), success, "{text}");
        assert!(text.contains(diagnostic), "{text}");
        if success {
            assert!(!text.contains("existing emo entry differs"));
        }
        assert_eq!(std::fs::read(&config).unwrap(), bytes);
        assert!(!home.exists());
    }
    let bytes = std::fs::read(&config).unwrap();
    let apply = run(&candidate, false);
    assert!(!apply.status.success());
    assert!(
        String::from_utf8_lossy(&apply.stderr)
            .contains("must be an executable at an absolute path")
    );
    assert_eq!(std::fs::read(&config).unwrap(), bytes);
    std::fs::remove_file(&config).unwrap();
    let missing = run(Path::new("unresolved"), true);
    assert!(missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stdout).contains("Antigravity MCP config is missing"));
    assert!(!config.exists());
    assert!(!home.exists());
}

#[cfg(unix)]
#[test]
fn newly_created_lock_is_reusable_under_owner_mask_and_existing_lock_never_widens() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user");
    let home = root.path().join("home");
    std::fs::create_dir(&user).unwrap();
    std::fs::create_dir(&home).unwrap();
    let mcp = root.path().join("bin/emo-mcp");
    write_executable(&mcp, "#!/bin/sh\nexit 1\n");
    // Initialize unrelated state normally, then exercise fresh setup.lock alone.
    let run = |mask: &str| {
        Command::new("/bin/sh")
            .current_dir(root.path())
            .args(["-c", "umask \"$1\"; shift; exec \"$@\"", "setup-test", mask])
            .arg(env!("CARGO_BIN_EXE_emo"))
            .arg("--home")
            .arg(&home)
            .args(["setup", "--config-only"])
            .env_clear()
            .env("HOME", &user)
            .env("PATH", root.path())
            .env("EMO_MCP_BIN", &mcp)
            .output()
            .unwrap()
    };
    let lock = home.join("setup.lock");
    assert!(run("077").status.success());
    std::fs::remove_file(&lock).unwrap();
    for mask in ["0777", "022"] {
        let result = run(mask);
        assert!(result.status.success(), "{result:?}");
        assert_eq!(std::fs::metadata(&lock).unwrap().mode() & 0o7777, 0o600);
    }
    let inode = std::fs::metadata(&lock).unwrap().ino();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert!(run("022").status.success());
    assert_eq!(std::fs::metadata(&lock).unwrap().mode() & 0o7777, 0o600);
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o400)).unwrap();
    let _ = run("022");
    // Without write access a normal user fails closed; a privileged process can
    // take the lock. Neither case may grant write access or replace the inode.
    let meta = std::fs::metadata(lock).unwrap();
    assert_eq!((meta.mode() & 0o7777, meta.ino()), (0o400, inode));
}

/// In a real multi-file transaction the Claude skill precedes the failing
/// Codex skill. Only the child has umask 0444; its new guides end up 0200.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn setup_undoes_write_only_skill_and_installs_without_listing_parent() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    assert!(
        !rustix::process::geteuid().is_root(),
        "run permission controls unprivileged"
    );
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user");
    let home = root.path().join("home");
    std::fs::create_dir(&user).unwrap();
    std::fs::create_dir(&home).unwrap();
    let mcp = root.path().join("bin/emo-mcp");
    write_executable(&mcp, "#!/bin/sh\nexit 1\n");
    let run = |mask: &str| {
        Command::new("/bin/sh")
            .current_dir(root.path())
            .args(["-c", "umask \"$1\"; shift; exec \"$@\"", "setup-test", mask])
            .arg(env!("CARGO_BIN_EXE_emo"))
            .arg("--home")
            .arg(&home)
            .args(["setup", "--config-only"])
            .env_clear()
            .env("HOME", &user)
            .env("PATH", root.path())
            .env("EMO_MCP_BIN", &mcp)
            .output()
            .unwrap()
    };
    assert!(run("077").status.success()); // Initialize store independently.
    let config = user.join(".claude.json");
    std::fs::write(&config, b"{}").unwrap();
    let parent = user.join(".claude/skills/emo");
    let skill = parent.join("SKILL.md");
    let blocked = user.join(".codex/skills/emo");
    for path in [&parent, &blocked] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500)).unwrap();
    let failed = run("0444");
    let error = String::from_utf8_lossy(&failed.stderr);
    assert!(
        !failed.status.success() && error.contains("all completed writes were rolled back"),
        "{error}"
    );
    assert!(!skill.exists() && !user.join(".codex/config.toml").exists());
    assert_eq!(std::fs::read(&config).unwrap(), b"{}");
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o300)).unwrap();
    let ok = run("0444");
    let dir_mode = std::fs::metadata(&parent).unwrap().mode() & 0o7777;
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(ok.status.success(), "{ok:?}");
    assert_eq!(
        (dir_mode, std::fs::metadata(&skill).unwrap().mode() & 0o7777),
        (0o300, 0o200)
    );
    assert!(std::fs::File::open(&skill).is_err());
}

/// Run umask only in the test child, not the Rust test process. The first
/// replay exercises identical content, the next atomically replaces content.
#[cfg(unix)]
#[test]
fn setup_replays_never_widen_existing_guide_or_config_modes() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user");
    let home = root.path().join("emo-home");
    let mcp = root.path().join("bin/emo-mcp");
    let config = user.join(".claude.json");
    let skill = user.join(".claude/skills/emo/SKILL.md");
    let guide = home.join("GUIDE.md");
    std::fs::create_dir(&user).unwrap();
    std::fs::write(&config, b"{}\n").unwrap();
    write_executable(&mcp, "#!/bin/sh\nexit 1\n");

    let run = |mask: &str| {
        let output = Command::new("/bin/sh")
            .current_dir(root.path())
            .args(["-c", "umask \"$1\"; shift; exec \"$@\"", "setup-test", mask])
            .arg(env!("CARGO_BIN_EXE_emo"))
            .args(["--home"])
            .arg(&home)
            .args(["setup", "--config-only"])
            .env_clear()
            .env("HOME", &user)
            .env("PATH", mcp.parent().unwrap())
            .env("EMO_MCP_BIN", &mcp)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    run("077");
    let snapshot = |path: &Path| {
        let meta = std::fs::metadata(path).unwrap();
        (
            meta.mode() & 0o7777,
            meta.uid(),
            meta.gid(),
            meta.ino(),
            meta.modified().unwrap(),
        )
    };
    let paths = [&guide, &skill, &config];
    let private = std::fs::read(&config).unwrap();
    let expected_guide = std::fs::read(&guide).unwrap();
    for path in paths {
        assert_eq!(snapshot(path).0, 0o600);
    }
    let before = paths.map(|path| snapshot(path));
    run("022");
    assert_eq!(paths.map(|path| snapshot(path)), before);

    for path in [&guide, &skill] {
        std::fs::write(path, b"synthetic previous version\n").unwrap();
    }
    std::fs::write(&config, b"{}\n").unwrap();
    run("022");
    for (path, metadata) in paths.into_iter().zip(before) {
        let (mode, uid, gid, _, _) = snapshot(path);
        assert_eq!((mode, uid, gid), (metadata.0, metadata.1, metadata.2));
    }
    assert_eq!(std::fs::read(&guide).unwrap(), expected_guide);
    assert_eq!(std::fs::read(&skill).unwrap(), expected_guide);
    assert_eq!(std::fs::read(&config).unwrap(), private);

    // Unlike a numeric comparison, taking the bitwise intersection removes
    // group access and the sticky bit without adding owner-write permission.
    for path in [&guide, &config] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o1440)).unwrap();
    }
    run("022");
    assert_eq!(snapshot(&guide).0, 0o440);
    assert_eq!(snapshot(&config).0, 0o400);
}

/// D2 at the CLI layer: `--strict` must fail the whole run before any client
/// config is written when one client is ambiguous, and the error must name
/// that client. Compared byte-for-byte, the ambiguous files and the healthy
/// client's file are unchanged and EMO_HOME is never created.
#[test]
fn strict_setup_fails_before_writing_any_config_when_a_client_is_ambiguous() {
    let user = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let home = root.path().join("emo-home");
    let marker = bin.path().join("daemon-was-spawned");
    let mcp = bin.path().join("emo-mcp");
    let daemon = bin.path().join("emo-daemon");
    write_executable(&mcp, "#!/bin/sh\nexit 0\n");
    write_executable(
        &daemon,
        &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
    );

    let directory = root.path().join("opencode-config");
    std::fs::create_dir_all(&directory).unwrap();
    let json = directory.join("opencode.json");
    let jsonc = directory.join("opencode.jsonc");
    let json_before = br#"{"mcp":{"other":{"command":"other"}}}"#;
    let jsonc_before = br#"{"private_canary":true}"#;
    std::fs::write(&json, json_before).unwrap();
    std::fs::write(&jsonc, jsonc_before).unwrap();

    let qwen = user.path().join(".qwen/settings.json");
    std::fs::create_dir_all(qwen.parent().unwrap()).unwrap();
    let qwen_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
    std::fs::write(&qwen, qwen_before).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_emo"))
        .current_dir(project.path())
        .args(["--home"])
        .arg(&home)
        .args(["setup", "--strict", "--config-only"])
        .env_clear()
        .env("HOME", user.path())
        .env("PATH", bin.path())
        .env("EMO_MCP_BIN", &mcp)
        .env("EMO_DAEMON_BIN", &daemon)
        .env("EMO_OPENCODE_CONFIG_DIR", &directory)
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "--strict must fail when a client config is ambiguous"
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains("OpenCode"),
        "the error must name the client: {text}"
    );
    assert!(text.contains("config is ambiguous"), "{text}");
    assert!(text.contains("opencode.jsonc"), "{text}");
    assert!(
        !text.contains("private_canary"),
        "the error must not echo configuration contents: {text}"
    );
    assert_eq!(std::fs::read(&json).unwrap(), json_before);
    assert_eq!(std::fs::read(&jsonc).unwrap(), jsonc_before);
    assert_eq!(
        std::fs::read(&qwen).unwrap(),
        qwen_before.as_bytes(),
        "a strict failure must not write the healthy client either"
    );
    assert!(!home.exists(), "a strict failure must not create EMO_HOME");
    assert!(
        !marker.exists(),
        "a strict failure must not start the daemon"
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
