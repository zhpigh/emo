use std::path::Path;
use std::process::Command;

fn cli(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_emo"))
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .expect("run emo CLI")
}

#[test]
fn email_discover_is_offline_and_masks_the_address() {
    let home = tempfile::tempdir().unwrap();
    let address = "alice+secret@gmail.com";

    let json = cli(home.path(), &["email", "discover", address, "--json"]);
    assert!(
        json.status.success(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let stdout = String::from_utf8(json.stdout).unwrap();
    assert!(!stdout.contains(address));
    assert!(stdout.contains("a***@gmail.com"));
    assert!(stdout.contains("imap.gmail.com"));
    assert!(stdout.contains("\"enabled\": false"));
    assert!(!stdout.contains("\"password\""));
    assert!(!stdout.contains("\"token\""));

    // No daemon was started and nothing was persisted under EMO_HOME.
    assert!(!home.path().join("daemon.sock").exists());
    assert_eq!(
        std::fs::read_dir(home.path())
            .unwrap()
            .filter_map(Result::ok)
            .count(),
        0
    );
}

#[test]
fn email_discover_fails_closed_for_unknown_domains() {
    let home = tempfile::tempdir().unwrap();
    let output = cli(
        home.path(),
        &["email", "discover", "user@corp.example", "--json"],
    );
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("generic-imap-smtp"));
    assert!(stdout.contains("\"source\": \"generic_fallback\""));
}

#[test]
fn email_discover_rejects_injected_addresses() {
    let home = tempfile::tempdir().unwrap();
    let output = cli(
        home.path(),
        &["email", "discover", "alice@example.com\r\nX-Header: secret"],
    );
    assert!(!output.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!combined.contains("X-Header: secret"));
}
