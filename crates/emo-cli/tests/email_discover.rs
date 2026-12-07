use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn cli(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
    command.arg("--home").arg(home).args(args);
    command
}

fn cli_with_open_stdin(home: &Path, args: &[&str], input: &str) -> std::process::Output {
    let deadline = Instant::now() + Duration::from_secs(7);
    let mut child = cli(home, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run emo CLI");
    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin
        .write_all(input.as_bytes())
        .expect("write address to stdin");
    let output = wait_with_open_stdin(&mut child, deadline);
    drop(stdin);
    output
}

fn wait_with_open_stdin(
    child: &mut std::process::Child,
    deadline: Instant,
) -> std::process::Output {
    while child.try_wait().expect("check emo CLI status").is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().expect("reap emo CLI after timeout");
            panic!("emo CLI did not exit before the test deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    use std::io::Read;
    child
        .stdout
        .take()
        .expect("stdout pipe")
        .read_to_end(&mut stdout)
        .expect("collect emo CLI stdout");
    child
        .stderr
        .take()
        .expect("stderr pipe")
        .read_to_end(&mut stderr)
        .expect("collect emo CLI stderr");
    std::process::Output {
        status: child.wait().expect("reap emo CLI"),
        stdout,
        stderr,
    }
}

#[test]
fn email_discover_is_offline_and_masks_the_address() {
    let home = tempfile::tempdir().unwrap();
    let address = "alice+secret@gmail.com";

    let json = cli_with_open_stdin(
        home.path(),
        &["email", "discover", "-", "--json"],
        &format!("{address}\n"),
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
    let output = cli(home.path(), &["email", "discover", address])
        .output()
        .expect("run emo CLI");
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
    let output = cli_with_open_stdin(
        home.path(),
        &["email", "discover", "--json"],
        "user@corp.example\r\n",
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
fn email_discover_accepts_unterminated_stdin_at_eof() {
    let home = tempfile::tempdir().unwrap();
    let mut child = cli(home.path(), &["email", "discover", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run emo CLI");
    {
        let mut stdin = child.stdin.take().expect("stdin pipe");
        stdin
            .write_all(b"user@corp.example")
            .expect("write unterminated address to stdin");
    }

    let output = child.wait_with_output().expect("collect emo CLI output");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("generic-imap-smtp"));
    assert!(stdout.contains("\"source\": \"generic_fallback\""));
    assert!(!stdout.contains("user@corp.example"));
}

#[test]
fn email_discover_times_out_on_open_stdin_without_a_complete_line() {
    for input in ["", "alice@example.com"] {
        let home = tempfile::tempdir().unwrap();
        let deadline = Instant::now() + Duration::from_secs(7);
        let mut child = cli(home.path(), &["email", "discover", "-", "--json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run emo CLI");
        let mut stdin = child.stdin.take().expect("stdin pipe");

        // Include startup and the write attempt in the deadline. Keep the writer
        // open without sending LF so the CLI must fail on its read timeout.
        if !input.is_empty() {
            stdin
                .write_all(input.as_bytes())
                .expect("write incomplete address to stdin");
        }
        let output = wait_with_open_stdin(&mut child, deadline);
        drop(stdin);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("timed out waiting for one email address line"));
        assert!(!stderr.contains("alice@example.com"));
        assert!(!stderr.contains("secret"));
    }
}

fn stdin_address_at_byte_limit() -> String {
    // Non-ASCII local part counts as bytes, not characters.
    let address = format!("{}ab@example.com", "é".repeat(120));
    assert_eq!(address.len(), 254);
    address
}

#[test]
fn email_discover_rejects_injected_addresses() {
    let home = tempfile::tempdir().unwrap();
    for input in [
        "alice@example.com\r\nX-Header: secret\n".to_owned(),
        "alice@example.com\rX-Header: secret\n".to_owned(),
        // The CRLF ends at the buffer boundary; the trailing bytes remain queued.
        format!("{}\r\nX-Header: secret\n", stdin_address_at_byte_limit()),
    ] {
        let output = cli_with_open_stdin(home.path(), &["email", "discover", "-"], &input);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("invalid email address"));
        assert!(!stderr.contains("alice@example.com"));
        assert!(!stderr.contains("X-Header: secret"));
    }
}

#[test]
fn email_discover_enforces_the_stdin_address_byte_limit() {
    let home = tempfile::tempdir().unwrap();
    let args = ["email", "discover", "-", "--json"];
    let address = stdin_address_at_byte_limit();
    let output = cli_with_open_stdin(home.path(), &args, &format!("{address}\r\n"));
    assert!(output.status.success());

    // Both exceed the byte limit even though no newline or EOF has arrived.
    for oversized in [format!("{address}x"), format!("{address}secret")] {
        let output = cli_with_open_stdin(home.path(), &args, &oversized);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("stdin limit of 254 bytes"));
        assert!(!stderr.contains(&address));
        assert!(!stderr.contains("secret"));
    }
}
