use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn cli(home: &Path, args: &[&str]) -> std::process::Output {
    cli_with_stdin(home, args, None)
}

fn cli_with_stdin(home: &Path, args: &[&str], input: Option<&str>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
    command.arg("--home").arg(home).args(args);
    if let Some(input) = input {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("run emo CLI");
        child
            .stdin
            .take()
            .expect("stdin pipe")
            .write_all(input.as_bytes())
            .expect("write address to stdin");
        child.wait_with_output().expect("collect emo CLI output")
    } else {
        command.output().expect("run emo CLI")
    }
}

#[test]
fn email_discover_is_offline_and_masks_the_address() {
    let home = tempfile::tempdir().unwrap();
    let address = "alice+secret@gmail.com";

    let json = cli_with_stdin(
        home.path(),
        &["email", "discover", "-", "--json"],
        Some(&format!("{address}\n")),
    );
    assert!(
        json.status.success(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let stdout = String::from_utf8(json.stdout).unwrap();
    assert!(!stdout.contains(address));
    assert!(stdout.contains("a***@gmail.com"));
    assert!(stdout.contains("imap.gmail.com"));
    assert!(stdout.contains("\"potential_read_imap\": true"));
    assert!(stdout.contains("\"transport_implemented\": false"));
    assert!(stdout.contains("\"read_only_probe_implemented\": false"));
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
fn email_discover_human_output_requires_confirmation() {
    let home = tempfile::tempdir().unwrap();
    let address = "alice+secret@gmail.com";
    let output = cli(home.path(), &["email", "discover", address]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("static registry only"));
    assert!(stdout.contains("not live verified"));
    assert!(stdout.contains("requires user confirmation"));
    assert!(stdout.contains("no mapping is implemented"));
    assert!(!stdout.contains(address));
}

#[test]
fn email_discover_reads_stdin_when_positional_is_omitted() {
    let home = tempfile::tempdir().unwrap();
    let output = cli_with_stdin(
        home.path(),
        &["email", "discover", "--json"],
        Some("user@corp.example\n"),
    );
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("generic-imap-smtp"));
    assert!(stdout.contains("\"source\": \"generic_fallback\""));
    assert!(stdout.contains("\"potential_read_imap\": false"));
    assert!(stdout.contains("\"potential_send_smtp\": false"));
    assert!(stdout.contains("\"supported\": false"));
}

#[test]
fn email_discover_rejects_injected_addresses() {
    let home = tempfile::tempdir().unwrap();
    let output = cli_with_stdin(
        home.path(),
        &["email", "discover", "-"],
        Some("alice@example.com\r\nX-Header: secret\n"),
    );
    assert!(!output.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!combined.contains("X-Header: secret"));
}
