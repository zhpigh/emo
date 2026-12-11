#![cfg(unix)]

//! Definitive Stage 2 Multi-Harness Acceptance E2E Test Suite.
//!
//! Spawns real processes against a fresh temporary `$EMO_HOME`:
//! - `emo daemon` supervising `emo-plugin-loopback`
//! - `emo ui --port 0` local HTTP control surface (token-gated, 127.0.0.1 only)
//! - Harness AI-1 (`claude-code`) via real `emo mcp --actor claude-code` stdio JSON-RPC
//! - Harness AI-2 (`codex`) via a real Python subprocess driving `emo rpc` and `emo batch`
//!
//! Proves end-to-end:
//! 1. Inbound message arrival on an uncurated conversation (`conv_stage2_group`).
//! 2. AI-1 (`claude-code`) reads/takes over the uncurated conversation -> auto-surfaced in
//!    the Managed Platform Roster (`/api/roster`, 401 without token) with `source == "ai_takeover"`,
//!    `active_actor_id == "claude-code"`, and source channel badge.
//! 3. Unauthorized AI-2 (`codex` via Python `emo rpc`) receives daemon-enforced body redaction
//!    (`text == None`) and cannot hijack or stage sends.
//! 4. AI-1 atomically hands off the session to AI-2 with a transient in-memory handoff note ->
//!    `/api/roster` updates `active_actor_id == "codex"` and AI-1 loses body visibility (`text == None`).
//! 5. AI-2 (`codex`) collapses 3 steps in ONE `emo batch` socket call: reads the message body,
//!    invokes plugin extension action `ping_ext`, and stages an outbound reply (`prepare_send`,
//!    pending human approval) while self-approval attempts fail closed.
//! 6. Human owner approves once via `emo ui` HTTP API -> plugin receives exact outbound text ->
//!    replay of the same approval fails closed with zero duplicate sends.
//! 7. Zero-Disk-Body Audit: byte-scans every file in `$EMO_HOME` (including `facts.db`, `-wal`,
//!    `-shm`) both live and after clean shutdown confirming zero occurrences of inbound body,
//!    handoff note, or outbound reply.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const CONVERSATION_ID: &str = "conv_stage2_group";
const AI1_ACTOR: &str = "claude-code";
const AI2_ACTOR: &str = "codex";

const INBOUND_BODY_CANARY: &str = "STAGE2_INBOUND_CANARY_ALPHA_918273";
const HANDOFF_NOTE_CANARY: &str = "STAGE2_HANDOFF_NOTE_CANARY_465738";
const OUTBOUND_REPLY_CANARY: &str = "STAGE2_OUTBOUND_REPLY_CANARY_552910";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct DaemonStopGuard {
    emo_bin: PathBuf,
    emo_home: PathBuf,
    stopped: bool,
}

impl DaemonStopGuard {
    fn new(emo_bin: PathBuf, emo_home: PathBuf) -> Self {
        Self {
            emo_bin,
            emo_home,
            stopped: false,
        }
    }

    fn stop_now(&mut self) -> (bool, Value, String) {
        self.stopped = true;
        run_emo(
            &self.emo_bin,
            &self.emo_home,
            &["daemon", "stop"],
            None,
            &[],
        )
    }
}

impl Drop for DaemonStopGuard {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = run_emo(
                &self.emo_bin,
                &self.emo_home,
                &["daemon", "stop"],
                None,
                &[],
            );
        }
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
        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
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
        let mut bytes = serde_json::to_vec(&req).expect("serialize MCP request");
        bytes.push(b'\n');
        self.stdin.write_all(&bytes).expect("write MCP request");
        self.stdin.flush().expect("flush MCP stdin");

        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read MCP response");
        assert!(n > 0, "unexpected EOF from emo mcp");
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
        .env("CARGO_BUILD_JOBS", "2")
        .status()
        .expect("build emo-plugin-loopback");
    assert!(status.success(), "building emo-plugin-loopback failed");
    assert!(candidate.is_file(), "emo-plugin-loopback binary not found");
    candidate
}

fn run_emo(
    emo_bin: &Path,
    emo_home: &Path,
    args: &[&str],
    stdin_data: Option<&str>,
    extra_env: &[(&str, &str)],
) -> (bool, Value, String) {
    let mut cmd = Command::new(emo_bin);
    cmd.args(args)
        .env("EMO_HOME", emo_home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn emo");
    if let Some(input) = stdin_data {
        let mut s = child.stdin.take().expect("emo stdin");
        s.write_all(input.as_bytes()).expect("write emo stdin");
        drop(s);
    }
    let output = child.wait_with_output().expect("wait emo");
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let val = if stdout.is_empty() {
        json!({ "stderr": stderr })
    } else {
        serde_json::from_str(&stdout).unwrap_or_else(|_| json!({ "raw": stdout, "stderr": stderr }))
    };
    (output.status.success(), val, stderr)
}

fn control_call(sock: &Path, payload: Value) -> Value {
    let mut stream = UnixStream::connect(sock).expect("connect plugin control sock");
    let mut line = serde_json::to_vec(&payload).expect("serialize control cmd");
    line.push(b'\n');
    stream.write_all(&line).expect("write control cmd");
    stream.flush().expect("flush control cmd");

    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).expect("read control response");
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
    stream.write_all(req.as_bytes()).expect("write HTTP head");
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).expect("write HTTP body");
    }
    stream.flush().expect("flush HTTP stream");

    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read HTTP response");
    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("valid HTTP response");
    let status: u16 = head
        .lines()
        .next()
        .expect("HTTP status line")
        .split_whitespace()
        .nth(1)
        .expect("HTTP status code")
        .parse()
        .expect("numeric HTTP status");
    (status, resp_body.to_string())
}

/// Recursively byte-scans every regular file under `dir` (including `facts.db`,
/// `facts.db-wal`, `facts.db-shm`, manifests, run files, and logs) for any
/// forbidden message-body or handoff-note canary. Returns the list of scanned
/// regular files so callers can assert the scan was non-vacuous.
fn scan_dir_for_canaries(dir: &Path, canaries: &[&str]) -> Vec<PathBuf> {
    let mut scanned = Vec::new();
    for entry in fs::read_dir(dir).expect("read_dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
        if meta.is_dir() {
            scanned.extend(scan_dir_for_canaries(&path, canaries));
        } else if meta.is_file() {
            let bytes = fs::read(&path).expect("read file for canary audit");
            for canary in canaries {
                assert!(
                    !bytes.windows(canary.len()).any(|w| w == canary.as_bytes()),
                    "FORBIDDEN BODY CANARY `{canary}` FOUND ON DISK AT {}",
                    path.display()
                );
            }
            scanned.push(path);
        }
    }
    scanned
}

#[test]
fn e2e_stage2_multi_harness_acceptance() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);

    let temp_root = tempfile::tempdir().expect("tempdir");
    let emo_home = temp_root.path().join("emo-home");
    let plugin_pkg = temp_root.path().join("pkg-loopback");
    let control_dir = temp_root.path().join("ctrl");
    fs::create_dir_all(plugin_pkg.join("bin")).expect("mkdir plugin pkg");
    fs::create_dir_all(&control_dir).expect("mkdir control dir");

    // Package the real `emo-plugin-loopback` binary with its official manifest.
    fs::copy(&plugin_bin, plugin_pkg.join("bin/emo-plugin-loopback")).expect("copy loopback bin");
    fs::write(
        plugin_pkg.join("plugin.json"),
        include_str!("../../../plugins/emo-plugin-loopback/plugin.json"),
    )
    .expect("write plugin.json");

    let (ok, inst_out, inst_err) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "install", plugin_pkg.to_str().unwrap()],
        None,
        &[],
    );
    assert!(ok, "plugin install failed: {inst_out} {inst_err}");

    let (ok, en_out, en_err) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "enable", "loopback"],
        None,
        &[],
    );
    assert!(ok, "plugin enable failed: {en_out} {en_err}");

    // Spawn real `emo daemon` supervising `emo-plugin-loopback`.
    let control_sock = control_dir.join("loopback.sock");
    let (ok, start_out, start_err) = run_emo(
        &emo_bin,
        &emo_home,
        &["daemon", "start"],
        None,
        &[("EMO_LOOPBACK_CONTROL_SOCK", control_sock.to_str().unwrap())],
    );
    assert!(ok, "daemon start failed: {start_out} {start_err}");
    assert_eq!(start_out["running"], json!(true));
    let mut daemon_guard = DaemonStopGuard::new(emo_bin.clone(), emo_home.clone());

    let sock_path = emo_home.join("run/emo.sock");
    let token_path = emo_home.join("run/daemon.token");
    wait_for_file(&sock_path, Duration::from_secs(5));
    wait_for_file(&token_path, Duration::from_secs(5));
    wait_for_file(&control_sock, Duration::from_secs(5));

    // Verify private permissions on run directory, socket, and daemon capability token.
    assert_eq!(
        fs::metadata(emo_home.join("run"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700,
        "run dir must be 0700"
    );
    assert_eq!(
        fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777,
        0o600,
        "emo.sock must be 0600"
    );
    assert_eq!(
        fs::metadata(&token_path).unwrap().permissions().mode() & 0o777,
        0o600,
        "daemon.token must be 0600"
    );

    // Wait until loopback channel reports connected via `emo doctor`.
    let connect_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (ok, doc, _) = run_emo(&emo_bin, &emo_home, &["doctor"], None, &[]);
        if ok
            && doc["daemon"]["channels"]
                .as_array()
                .is_some_and(|chs| chs.iter().any(|c| c["connected"] == json!(true)))
        {
            break;
        }
        assert!(
            Instant::now() < connect_deadline,
            "loopback plugin did not connect in time"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Spawn real `emo ui --port 0` HTTP server bound strictly to 127.0.0.1.
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emo ui");
    let mut ui_stdout = BufReader::new(ui_child.stdout.take().expect("ui stdout"));
    let mut url_line = String::new();
    ui_stdout.read_line(&mut url_line).expect("read emo ui URL");
    let ui_guard = ChildGuard(ui_child);
    let url = url_line.trim();
    assert!(
        url.starts_with("http://127.0.0.1:"),
        "emo ui must bind strictly to 127.0.0.1, got: {url}"
    );
    let (ui_addr, ui_token) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/?token=")
        .expect("ui URL contains token");
    let ui_addr = ui_addr.to_string();
    let ui_token = ui_token.to_string();

    // Unauthenticated UI endpoints MUST fail closed with 401.
    for (method, path) in [
        ("GET", "/api/roster"),
        ("GET", "/api/state"),
        ("POST", "/api/approvals/nonexistent/approve"),
    ] {
        let (status, _) = http_request(&ui_addr, method, path, None, None);
        assert_eq!(
            status, 401,
            "{method} {path} without token must return 401 Unauthorized"
        );
    }

    // Confirm roster starts empty so `conv_stage2_group` is genuinely UNCURATED.
    let (st_init_roster, init_roster_raw) =
        http_request(&ui_addr, "GET", "/api/roster", Some(&ui_token), None);
    assert_eq!(st_init_roster, 200);
    let init_roster: Value = serde_json::from_str(&init_roster_raw).unwrap();
    assert!(
        init_roster["roster"].as_array().unwrap().is_empty(),
        "roster must start empty before AI takeover"
    );

    // =========================================================================
    // Step 1: Inbound message arrives from plugin on uncurated `conv_stage2_group`.
    // =========================================================================
    let emit_res = control_call(
        &control_sock,
        json!({
            "cmd": "emit_inbound",
            "conversation_id": CONVERSATION_ID,
            "sender_hash": "sha256:stage2-customer",
            "text": INBOUND_BODY_CANARY
        }),
    );
    assert_eq!(emit_res["ok"], json!(true));

    // =========================================================================
    // Step 2: Harness AI-1 (`claude-code` via real `emo mcp`) reads message &
    // takes over `conv_stage2_group` -> auto-surfaced in Managed Platform Roster.
    // =========================================================================
    let mut ai1_mcp = McpClient::spawn(&emo_bin, &emo_home, AI1_ACTOR);
    let init_resp = ai1_mcp.rpc(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": AI1_ACTOR, "version": "1.0" }
        }),
    );
    assert_eq!(init_resp["result"]["serverInfo"]["name"], json!("emo"));

    let tools_resp = ai1_mcp.rpc("tools/list", json!({}));
    let tool_names: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected in [
        "read_messages",
        "wait_messages",
        "takeover_conversation",
        "handoff_session",
        "list_roster",
        "prepare_send",
        "invoke_plugin_action",
    ] {
        assert!(
            tool_names.contains(&expected),
            "MCP server missing expected tool `{expected}`"
        );
    }

    // AI-1 receives the inbound event via server-side `wait_messages`:
    // before takeover, body is redacted (`text == null`) by daemon policy!
    let (err_wait, wait_out) = ai1_mcp.call_tool(
        "wait_messages",
        json!({
            "channel": "loopback",
            "conversation_id": CONVERSATION_ID,
            "since_seq": 0,
            "timeout_ms": 5000
        }),
    );
    assert!(!err_wait, "AI-1 wait_messages failed: {wait_out}");
    assert_eq!(wait_out["timed_out"], json!(false));
    assert_eq!(wait_out["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        wait_out["messages"][0]["envelope"]["conversation_id"],
        json!(CONVERSATION_ID)
    );
    assert!(
        wait_out["messages"][0]["text"].is_null(),
        "AI-1 must receive metadata-only envelope (text: null) prior to takeover: {wait_out}"
    );

    // Inbound traffic alone must NOT have curated `conv_stage2_group`.
    let (st_pre_tk, pre_tk_raw) =
        http_request(&ui_addr, "GET", "/api/roster", Some(&ui_token), None);
    assert_eq!(st_pre_tk, 200);
    let pre_tk_roster: Value = serde_json::from_str(&pre_tk_raw).unwrap();
    assert!(
        pre_tk_roster["roster"].as_array().unwrap().is_empty(),
        "uncurated conversation must not appear in roster before AI takeover"
    );

    // AI-1 takes over the uncurated conversation via MCP `takeover_conversation`.
    let (err_tk, tk_out) = ai1_mcp.call_tool(
        "takeover_conversation",
        json!({
            "channel": "loopback",
            "conversation_id": CONVERSATION_ID,
            "title": "Stage 2 Group",
            "kind": "group"
        }),
    );
    assert!(!err_tk, "AI-1 takeover_conversation failed: {tk_out}");
    assert_eq!(tk_out["auto_surfaced"], json!(true));
    assert_eq!(tk_out["session"]["assigned_actor_id"], json!(AI1_ACTOR));
    assert_eq!(tk_out["session"]["revision"], json!(1));
    assert_eq!(tk_out["roster_entry"]["source"], json!("ai_takeover"));
    assert_eq!(tk_out["roster_entry"]["active_actor_id"], json!(AI1_ACTOR));
    assert_eq!(
        tk_out["roster_entry"]["channel_display_name"],
        json!("Loopback")
    );
    let session_id = tk_out["session"]["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    // Now that AI-1 owns the session, AI-1 reads the exact inbound message body!
    let (err_read1, read1_out) = ai1_mcp.call_tool(
        "read_messages",
        json!({
            "channel": "loopback",
            "conversation_id": CONVERSATION_ID
        }),
    );
    assert!(
        !err_read1,
        "AI-1 read_messages after takeover failed: {read1_out}"
    );
    assert_eq!(read1_out["messages"][0]["text"], json!(INBOUND_BODY_CANARY));

    // Verify via `emo ui` `/api/roster`: 401 without token, auto-surfaced entry with token!
    let (st_unauth_roster, _) = http_request(&ui_addr, "GET", "/api/roster", None, None);
    assert_eq!(st_unauth_roster, 401, "/api/roster without token must 401");

    let (st_roster1, roster1_raw) =
        http_request(&ui_addr, "GET", "/api/roster", Some(&ui_token), None);
    assert_eq!(st_roster1, 200);
    let roster1: Value = serde_json::from_str(&roster1_raw).unwrap();
    let entries1 = roster1["roster"].as_array().unwrap();
    assert_eq!(entries1.len(), 1);
    assert_eq!(entries1[0]["channel_id"], json!("loopback"));
    assert_eq!(entries1[0]["channel_display_name"], json!("Loopback"));
    assert_eq!(entries1[0]["conversation_id"], json!(CONVERSATION_ID));
    assert_eq!(entries1[0]["source"], json!("ai_takeover"));
    assert_eq!(entries1[0]["active_actor_id"], json!(AI1_ACTOR));
    assert_eq!(entries1[0]["pinned"], json!(false));

    // =========================================================================
    // Step 3: Unauthorized AI-2 (`codex` via real Python subprocess driving
    // `emo rpc`) attempts to read messages -> daemon enforces `text == None`!
    // =========================================================================
    let py_unauth_script = r#"
import json, subprocess, sys

emo_bin, actor, conv_id, session_id = sys.argv[1:5]

proc = subprocess.Popen(
    [emo_bin, "rpc", "--actor", actor],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
    bufsize=1,
)

def rpc(payload):
    proc.stdin.write(json.dumps(payload) + "\n")
    proc.stdin.flush()
    line = proc.stdout.readline()
    assert line, "unexpected EOF from emo rpc"
    return json.loads(line)

# 1. Unauthorized read_messages MUST redact text to None (metadata envelope only).
r_read = rpc({
    "request_id": "codex_unauth_read",
    "cmd": "read_messages",
    "channel": "loopback",
    "conversation_id": conv_id,
})
assert r_read["ok"], f"read_messages failed unexpectedly: {r_read}"
msgs = r_read["data"]["messages"]
assert len(msgs) == 1, f"expected 1 message, got {msgs}"
assert msgs[0]["envelope"]["conversation_id"] == conv_id
assert msgs[0]["text"] is None, f"unauthorized codex leaked message body: {msgs[0]}"

# 2. Unauthorized AI-2 cannot hijack AI-1's active session via takeover_conversation.
r_hijack = rpc({
    "request_id": "codex_unauth_takeover",
    "cmd": "takeover_conversation",
    "channel": "loopback",
    "conversation_id": conv_id,
})
assert (not r_hijack["ok"]) and r_hijack["error_code"] == "forbidden", (
    f"unauthorized takeover should fail closed: {r_hijack}"
)

# 3. Unauthorized AI-2 cannot stage outbound sends or handoff someone else's session.
r_prep = rpc({
    "request_id": "codex_unauth_prep",
    "cmd": "prepare_send",
    "channel": "loopback",
    "target": conv_id,
    "text": "unauthorized draft",
})
assert (not r_prep["ok"]) and r_prep["error_code"] == "forbidden", (
    f"unauthorized prepare_send should fail closed: {r_prep}"
)

r_hof = rpc({
    "request_id": "codex_unauth_handoff",
    "cmd": "handoff_session",
    "session_id": session_id,
    "to_actor": actor,
})
assert (not r_hof["ok"]) and r_hof["error_code"] == "forbidden", (
    f"unauthorized handoff_session should fail closed: {r_hof}"
)

proc.stdin.close()
assert proc.wait() == 0
print(json.dumps({"ok": True, "redacted": True}))
"#;

    let py_unauth = Command::new("python3")
        .args([
            "-c",
            py_unauth_script,
            emo_bin.to_str().unwrap(),
            AI2_ACTOR,
            CONVERSATION_ID,
            &session_id,
        ])
        .env("EMO_HOME", &emo_home)
        .output()
        .expect("run python3 unauthorized emo rpc check");
    assert!(
        py_unauth.status.success(),
        "python3 unauthorized codex check failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&py_unauth.stdout),
        String::from_utf8_lossy(&py_unauth.stderr)
    );
    let py_unauth_json: Value = serde_json::from_slice(&py_unauth.stdout).unwrap();
    assert_eq!(py_unauth_json["ok"], json!(true));
    assert_eq!(py_unauth_json["redacted"], json!(true));

    // =========================================================================
    // Step 4: AI-1 atomically hands off session to AI-2 (`codex`) with an
    // in-memory handoff note -> `/api/roster` reflects `active_actor_id == "codex"`,
    // and AI-1 loses body visibility (`text == None`).
    // =========================================================================
    let (err_hof, hof_out) = ai1_mcp.call_tool(
        "handoff_session",
        json!({
            "session_id": session_id,
            "to_actor": AI2_ACTOR,
            "target_visibility": "source_body",
            "expected_revision": 1,
            "note": HANDOFF_NOTE_CANARY
        }),
    );
    assert!(!err_hof, "AI-1 handoff_session failed: {hof_out}");
    assert_eq!(hof_out["session"]["revision"], json!(2));
    assert_eq!(hof_out["session"]["assigned_actor_id"], json!(AI2_ACTOR));
    assert_eq!(hof_out["handoff"]["from_actor"], json!(AI1_ACTOR));
    assert_eq!(hof_out["handoff"]["to_actor"], json!(AI2_ACTOR));
    assert_eq!(hof_out["handoff"]["from_revision"], json!(1));
    let handoff_id = hof_out["handoff"]["handoff_id"]
        .as_str()
        .expect("handoff_id")
        .to_string();

    // Verify `/api/roster` now reflects `active_actor_id == "codex"` with channel badge intact.
    let (st_roster2, roster2_raw) =
        http_request(&ui_addr, "GET", "/api/roster", Some(&ui_token), None);
    assert_eq!(st_roster2, 200);
    let roster2: Value = serde_json::from_str(&roster2_raw).unwrap();
    let entries2 = roster2["roster"].as_array().unwrap();
    assert_eq!(entries2.len(), 1);
    assert_eq!(entries2[0]["conversation_id"], json!(CONVERSATION_ID));
    assert_eq!(entries2[0]["source"], json!("ai_takeover"));
    assert_eq!(entries2[0]["active_actor_id"], json!(AI2_ACTOR));
    assert_eq!(entries2[0]["channel_display_name"], json!("Loopback"));

    // Verify AI-1 immediately lost body visibility (`text == None`) and send authority.
    let (err_read1_after, read1_after) = ai1_mcp.call_tool(
        "read_messages",
        json!({
            "channel": "loopback",
            "conversation_id": CONVERSATION_ID
        }),
    );
    assert!(!err_read1_after);
    assert_eq!(read1_after["messages"].as_array().unwrap().len(), 1);
    assert!(
        read1_after["messages"][0]["text"].is_null(),
        "AI-1 must lose body visibility after handing off to AI-2: {read1_after}"
    );

    let (err_prep1_after, prep1_after) = ai1_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "loopback",
            "target": CONVERSATION_ID,
            "session_id": session_id,
            "text": "stale ai1 draft"
        }),
    );
    assert!(
        err_prep1_after,
        "AI-1 prepare_send after handoff must fail closed"
    );
    assert_eq!(prep1_after["error_code"], json!("forbidden"));

    // =========================================================================
    // Step 5: AI-2 (`codex` via Python subprocess) inspects handoff metadata via
    // `emo rpc`, collapses 3 steps in ONE `emo batch` socket call (read messages,
    // invoke `ping_ext`, stage `prepare_send`), and proves self-approval fails closed!
    // =========================================================================
    let py_authorized_script = r#"
import json, subprocess, sys

emo_bin, actor, conv_id, session_id, handoff_id, expected_inbound, outbound_reply = sys.argv[1:8]

# Part A: Inspect handoff metadata over `emo rpc --actor codex`.
rpc_proc = subprocess.Popen(
    [emo_bin, "rpc", "--actor", actor],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
    bufsize=1,
)

def rpc(payload):
    rpc_proc.stdin.write(json.dumps(payload) + "\n")
    rpc_proc.stdin.flush()
    line = rpc_proc.stdout.readline()
    assert line, "unexpected EOF from emo rpc"
    return json.loads(line)

sess_resp = rpc({"request_id": "codex_sessions", "cmd": "list_sessions"})
assert sess_resp["ok"], f"list_sessions failed: {sess_resp}"
matching = [s for s in sess_resp["data"]["sessions"] if s["session_id"] == session_id]
assert len(matching) == 1, f"expected handed-off session {session_id}, got {sess_resp}"
sess = matching[0]
assert sess["assigned_actor_id"] == actor
assert sess["revision"] == 2
assert sess["last_handoff"]["handoff_id"] == handoff_id
assert sess["last_handoff"]["from_actor"] == "claude-code"
assert sess["last_handoff"]["to_actor"] == actor

# Part B: Collapse 3 steps into ONE persistent socket call via `emo batch --actor codex`.
batch_steps = [
    {
        "cmd": "read_messages",
        "channel": "loopback",
        "conversation_id": conv_id,
    },
    {
        "cmd": "invoke_plugin_action",
        "channel": "loopback",
        "action": "ping_ext",
        "params": {"message": "codex-stage2-ext"},
    },
    {
        "cmd": "prepare_send",
        "channel": "loopback",
        "target": "$steps.0.messages.0.envelope.conversation_id",
        "session_id": session_id,
        "text": outbound_reply,
    },
]

batch_proc = subprocess.run(
    [emo_bin, "batch", "--actor", actor],
    input=json.dumps(batch_steps),
    capture_output=True,
    text=True,
)
assert batch_proc.returncode == 0, (
    f"3-step emo batch failed (rc={batch_proc.returncode}): "
    f"stdout={batch_proc.stdout} stderr={batch_proc.stderr}"
)
report = json.loads(batch_proc.stdout)
assert report["ok"] is True
assert report["actor"] == actor
assert report["actor_kind"] == "agent"
assert report["connection_reused"] is True
assert report["total_steps"] == 3
assert report["executed_steps"] == 3
assert report["succeeded_steps"] == 3
assert report["failed_steps"] == 0

# Step 0: authorized AI-2 reads exact inbound body after handoff.
assert report["steps"][0]["data"]["messages"][0]["text"] == expected_inbound

# Step 1: plugin extension action `ping_ext` succeeded.
assert report["steps"][1]["data"]["action"] == "ping_ext"
assert report["steps"][1]["data"]["data"]["pong"] is True
assert report["steps"][1]["data"]["data"]["echo"] == "codex-stage2-ext"

# Step 2: outbound reply is staged as `pending_approval` (not transmitted).
prep_data = report["steps"][2]["data"]
assert prep_data["status"] == "pending_approval"
approval_id = prep_data["approval"]["approval_id"]
body_sha256 = prep_data["approval"]["body_sha256"]
assert prep_data["approval"]["requested_by"] == actor
assert prep_data["approval"]["target"] == conv_id

# Part C: Self-approval attempts by AI-2 MUST fail closed on BOTH `emo rpc` AND `emo batch`!
self_approve_rpc = rpc({
    "request_id": "codex_self_approve_rpc",
    "cmd": "approve_send",
    "approval_id": approval_id,
    "actor": {"id": "human", "kind": "human"},
})
assert (not self_approve_rpc["ok"]) and self_approve_rpc["error_code"] == "forbidden", (
    f"codex self-approve over rpc MUST fail closed: {self_approve_rpc}"
)

self_reject_rpc = rpc({
    "request_id": "codex_self_reject_rpc",
    "cmd": "reject_send",
    "approval_id": approval_id,
})
assert (not self_reject_rpc["ok"]) and self_reject_rpc["error_code"] == "forbidden", (
    f"codex reject_send over rpc MUST fail closed: {self_reject_rpc}"
)

priv_ext_rpc = rpc({
    "request_id": "codex_priv_ext",
    "cmd": "invoke_plugin_action",
    "channel": "loopback",
    "action": "publish_ext",
    "params": {"title": "unauthorized"},
    "approved": True,
})
assert (not priv_ext_rpc["ok"]) and priv_ext_rpc["error_code"] == "forbidden", (
    f"codex privileged extension action MUST fail closed: {priv_ext_rpc}"
)

rpc_proc.stdin.close()
assert rpc_proc.wait() == 0

self_approve_batch = subprocess.run(
    [emo_bin, "batch", "--actor", actor],
    input=json.dumps([{"cmd": "approve_send", "approval_id": approval_id}]),
    capture_output=True,
    text=True,
)
assert self_approve_batch.returncode == 3, (
    f"codex self-approve via emo batch must exit 3, got {self_approve_batch.returncode}"
)
sab_report = json.loads(self_approve_batch.stdout)
assert sab_report["ok"] is False
assert sab_report["steps"][0]["error_code"] == "forbidden"

print(json.dumps({
    "ok": True,
    "approval_id": approval_id,
    "body_sha256": body_sha256,
    "batch_elapsed_ms": report["elapsed_ms"],
}))
"#;

    let py_auth = Command::new("python3")
        .args([
            "-c",
            py_authorized_script,
            emo_bin.to_str().unwrap(),
            AI2_ACTOR,
            CONVERSATION_ID,
            &session_id,
            &handoff_id,
            INBOUND_BODY_CANARY,
            OUTBOUND_REPLY_CANARY,
        ])
        .env("EMO_HOME", &emo_home)
        .output()
        .expect("run python3 authorized codex batch + rpc");
    assert!(
        py_auth.status.success(),
        "python3 authorized codex script failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&py_auth.stdout),
        String::from_utf8_lossy(&py_auth.stderr)
    );
    let py_auth_json: Value = serde_json::from_slice(&py_auth.stdout).unwrap();
    assert_eq!(py_auth_json["ok"], json!(true));
    let approval_id = py_auth_json["approval_id"]
        .as_str()
        .expect("approval_id")
        .to_string();
    let body_sha256 = py_auth_json["body_sha256"]
        .as_str()
        .expect("body_sha256")
        .to_string();

    // Confirm ZERO outbound messages were transmitted before explicit human approval!
    let sent_before = control_call(&control_sock, json!({ "cmd": "list_sent" }));
    assert_eq!(
        sent_before["sent"].as_array().unwrap().len(),
        0,
        "plugin must not transmit any outbound message prior to explicit human approval"
    );

    // =========================================================================
    // Step 6: Human owner approves staged send ONCE via `emo ui` HTTP API ->
    // plugin receives exact outbound message -> replay fails closed!
    // =========================================================================
    // Verify approval shows up in `/api/state` as pending.
    let (st_state, state_raw) = http_request(&ui_addr, "GET", "/api/state", Some(&ui_token), None);
    assert_eq!(st_state, 200);
    let state_json: Value = serde_json::from_str(&state_raw).unwrap();
    assert!(
        state_json["approvals"].as_array().unwrap().iter().any(|a| {
            a["meta"]["approval_id"] == json!(approval_id)
                && a["meta"]["state"] == json!("pending")
                && a["meta"]["requested_by"] == json!(AI2_ACTOR)
        }),
        "pending approval from codex must appear in /api/state"
    );

    // Unauthenticated approval attempt MUST return 401.
    let (st_unauth_apr, _) = http_request(
        &ui_addr,
        "POST",
        &format!("/api/approvals/{approval_id}/approve"),
        None,
        Some("{}"),
    );
    assert_eq!(st_unauth_apr, 401);

    // Mismatched `expected_body_sha256` fails closed without transmitting or consuming.
    let (st_bad_sha, bad_sha_body) = http_request(
        &ui_addr,
        "POST",
        &format!("/api/approvals/{approval_id}/approve"),
        Some(&ui_token),
        Some(
            r#"{"expected_body_sha256":"0000000000000000000000000000000000000000000000000000000000000000"}"#,
        ),
    );
    assert_eq!(
        st_bad_sha, 409,
        "wrong SHA-256 must fail with 409: {bad_sha_body}"
    );
    assert!(bad_sha_body.contains("approval_binding_mismatch"));
    assert_eq!(
        control_call(&control_sock, json!({ "cmd": "list_sent" }))["sent"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Human approves ONCE with exact body SHA-256 binding via `emo ui` HTTP API.
    let (st_approve, approve_body) = http_request(
        &ui_addr,
        "POST",
        &format!("/api/approvals/{approval_id}/approve"),
        Some(&ui_token),
        Some(&json!({ "expected_body_sha256": body_sha256 }).to_string()),
    );
    assert_eq!(st_approve, 200, "UI human approval failed: {approve_body}");
    let approve_json: Value = serde_json::from_str(&approve_body).unwrap();
    assert_eq!(approve_json["sent"], json!(true));
    assert_eq!(approve_json["approval"]["state"], json!("approved"));
    assert_eq!(approve_json["approval"]["decided_by"], json!("human"));

    // Verify plugin received the EXACT outbound message once.
    let sent_after = control_call(&control_sock, json!({ "cmd": "list_sent" }));
    let sent_list = sent_after["sent"].as_array().unwrap();
    assert_eq!(sent_list.len(), 1);
    assert_eq!(sent_list[0]["conversation_id"], json!(CONVERSATION_ID));
    assert_eq!(sent_list[0]["text"], json!(OUTBOUND_REPLY_CANARY));

    // Replay of the same approval via `emo ui` MUST fail closed (409 approval_replayed).
    let (st_replay_ui, replay_ui_body) = http_request(
        &ui_addr,
        "POST",
        &format!("/api/approvals/{approval_id}/approve"),
        Some(&ui_token),
        Some("{}"),
    );
    assert_eq!(
        st_replay_ui, 409,
        "UI approval replay must return 409: {replay_ui_body}"
    );
    assert!(
        replay_ui_body.contains("approval_replayed"),
        "expected approval_replayed in replay response: {replay_ui_body}"
    );

    // Replay via CLI `emo approve` MUST also fail closed.
    let (replay_cli_ok, replay_cli_val, replay_cli_err) =
        run_emo(&emo_bin, &emo_home, &["approve", &approval_id], None, &[]);
    assert!(
        !replay_cli_ok,
        "CLI approval replay must fail closed: {replay_cli_val} {replay_cli_err}"
    );
    assert!(
        replay_cli_val.to_string().contains("approval_replayed")
            || replay_cli_err.contains("approval_replayed"),
        "expected approval_replayed from CLI replay: {replay_cli_val} {replay_cli_err}"
    );

    // Plugin still received exactly ONE outbound message (zero duplicates).
    let sent_final = control_call(&control_sock, json!({ "cmd": "list_sent" }));
    assert_eq!(sent_final["sent"].as_array().unwrap().len(), 1);

    // =========================================================================
    // Step 7: Zero-Disk-Body Audit — byte-scan EVERY file in `$EMO_HOME`
    // (including `facts.db`, `-wal`, `-shm`) BOTH while daemon is live AND
    // after clean daemon shutdown!
    // =========================================================================
    ai1_mcp.close();
    drop(ui_guard);

    let canaries = [
        INBOUND_BODY_CANARY,
        HANDOFF_NOTE_CANARY,
        OUTBOUND_REPLY_CANARY,
    ];

    // Pass 1 (Live daemon — catches active SQLite WAL/SHM files before checkpoint).
    assert!(
        emo_home.join("facts.db").is_file(),
        "facts.db must exist before shutdown"
    );
    let live_scanned = scan_dir_for_canaries(&emo_home, &canaries);
    assert!(
        live_scanned.iter().any(|p| p.ends_with("facts.db")),
        "live zero-disk-body audit must scan facts.db"
    );

    // Cleanly stop daemon so SQLite checkpoints WAL into `facts.db`.
    let (stopped_ok, stopped_val, stopped_err) = daemon_guard.stop_now();
    assert!(
        stopped_ok,
        "daemon stop failed: {stopped_val} {stopped_err}"
    );
    assert_eq!(stopped_val["stopped"], json!(true));

    // Pass 2 (Post-shutdown — catches checkpointed `facts.db` and every remaining file).
    let post_scanned = scan_dir_for_canaries(&emo_home, &canaries);
    assert!(
        post_scanned.iter().any(|p| p.ends_with("facts.db")),
        "post-shutdown zero-disk-body audit must scan facts.db"
    );
}
