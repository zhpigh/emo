use std::path::Path;
use std::process::{Command, Output};

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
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

#[test]
fn whatsapp_file_send_fails_before_daemon_start_or_file_access() {
    let home = private_tempdir();
    let daemon = home.path().join("emo-daemon");
    let marker = home.path().join("daemon-started");
    let missing_file = home.path().join("missing.txt");
    write_executable(
        &daemon,
        "#!/bin/sh\n: > \"$EMO_TEST_DAEMON_MARKER\"\nexit 1\n",
    );

    let output: Output = Command::new(env!("CARGO_BIN_EXE_emo"))
        .args(["--home"])
        .arg(home.path())
        .args([
            "send",
            "--channel",
            "whatsapp",
            "--to",
            "phone:8613812345678",
            "--file",
        ])
        .arg(&missing_file)
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", home.path())
        .env("EMO_DAEMON_BIN", &daemon)
        .env("EMO_TEST_DAEMON_MARKER", &marker)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("WhatsApp Cloud supports text sends only; file_path is unsupported"),
        "{stderr}"
    );
    assert!(!marker.exists(), "unsupported file send started the daemon");
    assert!(!missing_file.exists());
}
