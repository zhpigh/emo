use std::process::Stdio;
use std::time::Duration;

use emo_daemon::{EmoPaths, ExclusiveFileLock};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

#[tokio::test]
async fn new_cli_and_ordinary_setup_reject_legacy_daemon_without_starting_or_writing() {
    let user = tempfile::tempdir().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path());
    paths.prepare().unwrap();
    let _lock = ExclusiveFileLock::try_acquire(&paths.lock()).unwrap();
    std::fs::write(paths.token(), "synthetic-token").unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    let config = user.path().join(".claude.json");
    std::fs::write(&config, b"{\"keep\":true}\n").unwrap();

    // Mark any attempt to run the daemon or verify the MCP binary. A legacy
    // peer must be refused before either one or any setup write is attempted.
    let unexpected = user.path().join("unexpected-executable");
    std::fs::write(&unexpected, "#!/bin/sh\n: > \"$HOME/unexpected-launch\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&unexpected, std::fs::Permissions::from_mode(0o700)).unwrap();

    for args in [
        &["desktop-status"][..],
        &["desktop-conversations"][..],
        &["desktop-conversation", "--target", "fixture-private-target"][..],
        &["--json", "recv"][..],
        &["setup"][..],
    ] {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_emo"));
        command
            .env_clear()
            .env("HOME", user.path())
            .env("EMO_MCP_BIN", &unexpected)
            .env("EMO_DAEMON_BIN", &unexpected)
            .current_dir(user.path())
            .arg("--home")
            .arg(&paths.root)
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let legacy = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut peer = BufReader::new(stream).lines();
            let request: Value =
                serde_json::from_str(&peer.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["command"], "ping");
            let response = json!({
                "id": request["id"], "protocol": 1, "kind": "pong", "version": env!("CARGO_PKG_VERSION"),
            });
            peer.get_mut()
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
            assert!(peer.next_line().await.unwrap().is_none());
        };
        let (output, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(command.output(), legacy)
        })
        .await
        .unwrap();
        let output = output.unwrap();
        assert_eq!(
            output.status.code(),
            Some(i32::from(emo_api::exit::UNAVAILABLE))
        );
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("daemon_incompatible"));
    }
    assert!(!user.path().join("unexpected-launch").exists());
    assert!(!paths.root.join("GUIDE.md").exists());
    assert!(!paths.database().exists());
    assert_eq!(std::fs::read(config).unwrap(), b"{\"keep\":true}\n");
}
