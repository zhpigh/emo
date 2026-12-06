//! The stdio server must never echo an inbound request line. A malformed
//! request can still contain a tool argument, and that argument can be a
//! message body or recipient. Diagnostics may name the error class, never the
//! content.

use std::io::Write;
use std::process::{Command, Stdio};

const CANARY: &str = "CANARY-mcp-stderr-9f3a-body";

#[test]
fn malformed_mcp_request_never_echoes_the_body_on_stderr() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("emo-home");

    let mut child = Command::new(env!("CARGO_BIN_EXE_emo-mcp"))
        .env("EMO_HOME", &home)
        // Make daemon auto-start fail fast so the request is handled purely by
        // the stdio parser. The malformed line never reaches a daemon anyway.
        .env("EMO_DAEMON_BIN", temp.path().join("absent-emo-daemon"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        // Deliberately truncated JSON that still carries a full message body.
        let malformed = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\
             \"params\":{{\"name\":\"send_message\",\
             \"arguments\":{{\"text\":\"{CANARY}\"}}}}\n"
        );
        stdin.write_all(malformed.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
    drop(child.stdin.take());

    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stdout.contains("-32700"),
        "expected a JSON-RPC parse error on stdout, got: {stdout}"
    );
    assert!(
        !stdout.contains(CANARY),
        "stdout leaked the request body: {stdout}"
    );
    assert!(
        !stderr.contains(CANARY),
        "stderr leaked the request body: {stderr}"
    );
    assert!(
        !stderr.contains("DEBUG parse error"),
        "stderr retained a raw-line diagnostic: {stderr}"
    );
}
