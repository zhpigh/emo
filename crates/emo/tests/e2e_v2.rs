#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const INBOUND_CANARY: &str = "INBOUND_CANARY_ALPHA_948271";
const OUTBOUND_CANARY: &str = "OUTBOUND_CANARY_OMEGA_637184";
const HANDOFF_CANARY: &str = "HANDOFF_CANARY_SECRET_551923";
const REJECTED_CANARY: &str = "REJECTED_CANARY_GAMMA_319402";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct McpClient {
    child: ChildGuard,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn spawn(emo_bin: &Path, emo_home: &Path, actor: &str) -> Self {
        let mut child = Command::new(emo_bin)
            .args(["mcp", "--actor", actor])
            .env("EMO_HOME", emo_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn emo mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child: ChildGuard(child),
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let mut bytes = serde_json::to_vec(&req).unwrap();
        bytes.push(b'\n');
        self.stdin.write_all(&bytes).unwrap();
        self.stdin.flush().unwrap();

        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(&line).expect("valid JSON-RPC response");
        assert_eq!(resp["id"], json!(id));
        resp
    }

    fn call_tool(&mut self, name: &str, args: Value) -> (bool, Value) {
        let resp = self.rpc(
            "tools/call",
            json!({
                "name": name,
                "arguments": args
            }),
        );
        let result = &resp["result"];
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool content text");
        let parsed: Value = serde_json::from_str(text).expect("tool JSON text");
        (is_error, parsed)
    }

    fn close(mut self) {
        drop(self.stdin);
        let _ = self.child.0.wait();
    }
}

fn find_or_build_loopback_plugin(emo_bin: &Path) -> PathBuf {
    let bin_dir = emo_bin.parent().expect("emo bin has parent dir");
    let candidate = bin_dir.join("emo-plugin-loopback");
    if candidate.is_file() {
        return candidate;
    }
    let status = Command::new("cargo")
        .args([
            "build",
            "-p",
            "emo-plugin-loopback",
            "--bin",
            "emo-plugin-loopback",
        ])
        .status()
        .expect("build emo-plugin-loopback");
    assert!(status.success(), "building emo-plugin-loopback failed");
    assert!(candidate.is_file(), "emo-plugin-loopback binary not found");
    candidate
}

fn control_call(sock: &Path, payload: Value) -> Value {
    let mut stream = UnixStream::connect(sock).expect("connect plugin control sock");
    let mut line = serde_json::to_vec(&payload).unwrap();
    line.push(b'\n');
    stream.write_all(&line).unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).unwrap();
    serde_json::from_str(&resp).expect("valid control JSON response")
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {}", path.display());
}

fn http_request(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect emo ui");
    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(tok) = token {
        req.push_str(&format!("X-Emo-Token: {tok}\r\n"));
    }
    if !body_bytes.is_empty() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body_bytes.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).unwrap();
    }
    stream.flush().unwrap();

    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("valid HTTP response");
    let status_line = head.lines().next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, resp_body.to_string())
}

fn run_emo_cli(emo_bin: &Path, emo_home: &Path, args: &[&str]) -> (bool, Value) {
    let output = Command::new(emo_bin)
        .args(args)
        .env("EMO_HOME", emo_home)
        .output()
        .expect("run emo cli");
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let val = if stdout.is_empty() {
        json!({ "stderr": stderr })
    } else {
        serde_json::from_str(&stdout).unwrap_or_else(|_| json!({ "raw": stdout, "stderr": stderr }))
    };
    (output.status.success(), val)
}

fn scan_dir_for_canaries(dir: &Path, canaries: &[&str]) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            scan_dir_for_canaries(&path, canaries);
        } else if meta.is_file() {
            let bytes = fs::read(&path).unwrap();
            for canary in canaries {
                assert!(
                    !bytes.windows(canary.len()).any(|w| w == canary.as_bytes()),
                    "FORBIDDEN MESSAGE BODY CANARY `{canary}` FOUND ON DISK AT {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn full_process_level_e2e_visibility_handoff_approval_and_zero_disk_body() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);

    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");
    let plugin_pkg = temp_root.path().join("pkg-loopback");
    let control_dir = temp_root.path().join("ctrl");
    fs::create_dir_all(plugin_pkg.join("bin")).unwrap();
    fs::create_dir_all(&control_dir).unwrap();

    // Package the loopback plugin locally and install + enable via CLI.
    fs::copy(&plugin_bin, plugin_pkg.join("bin/emo-plugin-loopback")).unwrap();
    fs::write(
        plugin_pkg.join("plugin.json"),
        include_str!("../../../plugins/emo-plugin-loopback/plugin.json"),
    )
    .unwrap();

    let (ok, _) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &["plugin", "install", plugin_pkg.to_str().unwrap()],
    );
    assert!(ok, "plugin install should succeed");

    let (ok, _) = run_emo_cli(&emo_bin, &emo_home, &["plugin", "enable", "loopback"]);
    assert!(ok, "plugin enable should succeed");

    let control_sock = control_dir.join("loopback.sock");

    // 1. Spawn real `emo daemon` process supervising `emo-plugin-loopback`.
    let daemon = ChildGuard(
        Command::new(&emo_bin)
            .arg("daemon")
            .env("EMO_HOME", &emo_home)
            .env("EMO_LOOPBACK_CONTROL_SOCK", &control_sock)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn emo daemon"),
    );

    let sock_path = emo_home.join("run/emo.sock");
    let token_path = emo_home.join("run/daemon.token");
    wait_for_file(&sock_path, Duration::from_secs(5));
    wait_for_file(&token_path, Duration::from_secs(5));
    wait_for_file(&control_sock, Duration::from_secs(5));

    // Verify private permissions: run dir 0700, emo.sock 0600, daemon.token 0600.
    let run_mode = fs::metadata(emo_home.join("run"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let sock_mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    let token_mode = fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(run_mode, 0o700, "run dir must be 0700");
    assert_eq!(sock_mode, 0o600, "emo.sock must be 0600");
    assert_eq!(token_mode, 0o600, "daemon.token must be 0600");

    // Verify exclusive home lock blocks a second daemon instance.
    let dup = Command::new(&emo_bin)
        .arg("daemon")
        .env("EMO_HOME", &emo_home)
        .output()
        .unwrap();
    assert!(
        !dup.status.success(),
        "second daemon on same EMO_HOME must fail exclusive lock"
    );

    // Verify doctor reports running daemon & connected loopback channel.
    let (ok, doctor) = run_emo_cli(&emo_bin, &emo_home, &["doctor"]);
    assert!(ok);
    assert_eq!(doctor["daemon_running"], json!(true));
    assert_eq!(doctor["facts_db_schema_ok"], json!(true));

    // 2. Spawn real `emo ui --port 0` and verify strict 127.0.0.1 + token gate.
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emo ui");
    let mut ui_stdout = BufReader::new(ui_child.stdout.take().unwrap());
    let mut url_line = String::new();
    ui_stdout.read_line(&mut url_line).unwrap();
    let _ui_guard = ChildGuard(ui_child);
    let url = url_line.trim();
    assert!(
        url.starts_with("http://127.0.0.1:"),
        "emo ui must bind strictly to 127.0.0.1, got: {url}"
    );
    let (addr_part, query_part) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/?token=")
        .unwrap();
    let ui_addr = addr_part.to_string();
    let ui_token = query_part.to_string();

    // Unauthenticated request fails closed with 401.
    let (status_unauth, _) = http_request(&ui_addr, "GET", "/api/state", None, None);
    assert_eq!(status_unauth, 401);
    let (status_html, html_body) =
        http_request(&ui_addr, "GET", &format!("/?token={ui_token}"), None, None);
    assert_eq!(status_html, 200);
    assert!(html_body.contains("Pending Send Approvals"));

    // 3. Spawn TWO independent `emo mcp` stdio processes: AI-A and AI-B.
    let mut ai_a = McpClient::spawn(&emo_bin, &emo_home, "ai-a");
    let mut ai_b = McpClient::spawn(&emo_bin, &emo_home, "ai-b");

    let init_a = ai_a.rpc("initialize", json!({"protocolVersion": "2025-06-18"}));
    assert_eq!(init_a["result"]["serverInfo"]["name"], json!("emo"));
    let init_b = ai_b.rpc("initialize", json!({"protocolVersion": "2025-06-18"}));
    assert_eq!(init_b["result"]["serverInfo"]["name"], json!("emo"));

    let tools_list = ai_a.rpc("tools/list", json!({}));
    let tool_names: Vec<&str> = tools_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected in [
        "list_channels",
        "list_conversations",
        "read_messages",
        "wait_messages",
        "prepare_send",
        "list_sessions",
        "handoff_session",
    ] {
        assert!(
            tool_names.contains(&expected),
            "missing MCP tool {expected}"
        );
    }

    // Human creates Stage 2 session assigning AI-A with SourceBody visibility.
    let (ok, sess_resp) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "session",
            "create",
            "--channel",
            "loopback",
            "--conversation",
            "conv_e2e_1",
            "--assign",
            "ai-a",
            "--visibility",
            "source-body",
        ],
    );
    assert!(ok, "session create failed: {sess_resp}");
    let session_id = sess_resp["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // (a) Emit real inbound message from `emo-plugin-loopback` while AI-A waits server-side.
    let control_sock_bg = control_sock.clone();
    let emitter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        let emit_res = control_call(
            &control_sock_bg,
            json!({
                "cmd": "emit_inbound",
                "conversation_id": "conv_e2e_1",
                "sender_hash": "sha256:alice",
                "text": INBOUND_CANARY
            }),
        );
        assert_eq!(emit_res["ok"], json!(true));
    });

    // Authorized AI-A receives the inbound body immediately via server-side wait_messages!
    let (err_a, wait_a) = ai_a.call_tool(
        "wait_messages",
        json!({
            "channel": "loopback",
            "conversation_id": "conv_e2e_1",
            "since_seq": 0,
            "timeout_ms": 5000
        }),
    );
    emitter.join().unwrap();
    assert!(!err_a, "AI-A wait_messages failed: {wait_a}");
    assert_eq!(wait_a["timed_out"], json!(false));
    assert_eq!(wait_a["messages"][0]["text"], json!(INBOUND_CANARY));

    // Human reads exact inbound body via CLI `emo recv` AND via UI `/api/state`.
    let (ok, human_recv) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "recv",
            "--channel",
            "loopback",
            "--conversation",
            "conv_e2e_1",
        ],
    );
    assert!(ok);
    assert_eq!(human_recv["messages"][0]["text"], json!(INBOUND_CANARY));

    let (st, ui_state_raw) = http_request(&ui_addr, "GET", "/api/state", Some(&ui_token), None);
    assert_eq!(st, 200);
    let ui_state: Value = serde_json::from_str(&ui_state_raw).unwrap();
    assert_eq!(ui_state["messages"][0]["text"], json!(INBOUND_CANARY));

    // Unauthorized AI-B reads message -> gets metadata envelope with `text: None` (JSON null)!
    let (err_b, read_b) = ai_b.call_tool(
        "read_messages",
        json!({
            "channel": "loopback",
            "conversation_id": "conv_e2e_1"
        }),
    );
    assert!(!err_b);
    assert_eq!(
        read_b["messages"][0]["envelope"]["conversation_id"],
        json!("conv_e2e_1")
    );
    assert!(
        read_b["messages"][0]["text"].is_null(),
        "unauthorized AI-B MUST get text: None, got: {}",
        read_b["messages"][0]
    );

    // Unauthorized AI-B cannot prepare_send before handoff.
    let (err_b_send, send_b_denied) = ai_b.call_tool(
        "prepare_send",
        json!({
            "channel": "loopback",
            "target": "conv_e2e_1",
            "text": "should be denied"
        }),
    );
    assert!(err_b_send, "AI-B prepare_send before handoff must fail");
    assert_eq!(send_b_denied["error_code"], json!("forbidden"));

    // (b) AI-A atomically hands off session to AI-B (with transient in-memory handoff note).
    let (err_hof, hof_res) = ai_a.call_tool(
        "handoff_session",
        json!({
            "session_id": session_id,
            "to_actor": "ai-b",
            "target_visibility": "source_body",
            "expected_revision": 1,
            "note": HANDOFF_CANARY
        }),
    );
    assert!(!err_hof, "AI-A handoff_session failed: {hof_res}");
    assert_eq!(hof_res["session"]["revision"], json!(2));
    assert_eq!(hof_res["session"]["assigned_actor_id"], json!("ai-b"));

    // After handoff: AI-B can read body; AI-A is demoted to text: None.
    let (_, read_b_after) = ai_b.call_tool(
        "read_messages",
        json!({"channel": "loopback", "conversation_id": "conv_e2e_1"}),
    );
    assert_eq!(read_b_after["messages"][0]["text"], json!(INBOUND_CANARY));

    let (_, read_a_after) = ai_a.call_tool(
        "read_messages",
        json!({"channel": "loopback", "conversation_id": "conv_e2e_1"}),
    );
    assert!(
        read_a_after["messages"][0]["text"].is_null(),
        "AI-A must be demoted after handing off to AI-B"
    );

    // AI-B prepares outbound send -> blocked pending explicit single-use human approval.
    let (err_prep, prep_res) = ai_b.call_tool(
        "prepare_send",
        json!({
            "channel": "loopback",
            "target": "conv_e2e_1",
            "text": OUTBOUND_CANARY,
            "session_id": session_id
        }),
    );
    assert!(!err_prep, "AI-B prepare_send failed: {prep_res}");
    assert_eq!(prep_res["status"], json!("pending_approval"));
    let approval_id = prep_res["approval"]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Confirm plugin has NOT received any outbound message before human approval!
    let sent_before = control_call(&control_sock, json!({"cmd": "list_sent"}));
    assert_eq!(sent_before["sent"].as_array().unwrap().len(), 0);

    // (c) Human approves ONCE via UI 1-click approval API -> plugin receives exact outbound message.
    let (approve_status, approve_body) = http_request(
        &ui_addr,
        "POST",
        &format!("/api/approvals/{approval_id}/approve"),
        Some(&ui_token),
        Some("{}"),
    );
    assert_eq!(approve_status, 200, "UI approve failed: {approve_body}");
    let approve_json: Value = serde_json::from_str(&approve_body).unwrap();
    assert_eq!(approve_json["sent"], json!(true));

    let sent_after = control_call(&control_sock, json!({"cmd": "list_sent"}));
    let sent_list = sent_after["sent"].as_array().unwrap();
    assert_eq!(sent_list.len(), 1);
    assert_eq!(sent_list[0]["conversation_id"], json!("conv_e2e_1"));
    assert_eq!(sent_list[0]["text"], json!(OUTBOUND_CANARY));

    // Replay of approval MUST fail closed (both via CLI and via UI API)!
    let (replay_cli_ok, replay_cli_val) =
        run_emo_cli(&emo_bin, &emo_home, &["approve", &approval_id]);
    assert!(!replay_cli_ok, "CLI approval replay must fail closed");
    assert!(
        replay_cli_val.to_string().contains("approval_replayed")
            || replay_cli_val.to_string().contains("already consumed"),
        "unexpected replay error: {replay_cli_val}"
    );

    let (replay_ui_status, replay_ui_body) = http_request(
        &ui_addr,
        "POST",
        &format!("/api/approvals/{approval_id}/approve"),
        Some(&ui_token),
        Some("{}"),
    );
    assert_eq!(replay_ui_status, 409);
    assert!(replay_ui_body.contains("approval_replayed"));

    // Plugin still received exactly 1 outbound send (zero duplicates).
    let sent_final = control_call(&control_sock, json!({"cmd": "list_sent"}));
    assert_eq!(sent_final["sent"].as_array().unwrap().len(), 1);

    // Also verify Human CLI `emo send` + `emo approve --reject` fails closed cleanly.
    let (ok, prep2) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "send",
            "--channel",
            "loopback",
            "--to",
            "conv_e2e_1",
            "--text",
            REJECTED_CANARY,
        ],
    );
    assert!(ok);
    let rej_id = prep2["approval"]["approval_id"].as_str().unwrap();
    let (ok, rej_res) = run_emo_cli(&emo_bin, &emo_home, &["approve", "--reject", rej_id]);
    assert!(ok);
    assert_eq!(rej_res["approval"]["state"], json!("rejected"));
    let (ok_after_rej, _) = run_emo_cli(&emo_bin, &emo_home, &["approve", rej_id]);
    assert!(!ok_after_rej, "approving rejected send must fail closed");

    // Cleanly close MCP clients, UI, and daemon before byte-scanning $EMO_HOME.
    ai_a.close();
    ai_b.close();
    drop(_ui_guard);
    drop(daemon);

    // (d) Byte-scan ENTIRE $EMO_HOME (including facts.db) for ZERO occurrences of any message body!
    assert!(emo_home.join("facts.db").is_file(), "facts.db must exist");
    scan_dir_for_canaries(
        &emo_home,
        &[
            INBOUND_CANARY,
            OUTBOUND_CANARY,
            HANDOFF_CANARY,
            REJECTED_CANARY,
        ],
    );
}
