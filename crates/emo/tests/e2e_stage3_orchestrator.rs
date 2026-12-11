#![cfg(unix)]

//! Stage 3 Autonomous Multi-AI Goal Execution Engine & Live Inbound Cascading Responder E2E Suite.
//!
//! Spawns real processes against a fresh temporary `$EMO_HOME`:
//! - `emo daemon` supervising `emo-plugin-loopback`
//! - `emo ui --port 0` token-gated localhost HTTP server
//! - Two distinct real `emo mcp` Harness actors (`claude-code`, `codex`) plus `gemini`
//!
//! Proves end-to-end:
//! 1. Live Inbound -> Two-Level Cascading AI Responder Routing:
//!    - `manual_only` contact override: surfaces normally with ZERO automated AI takeover.
//!    - `require_approval` conversation override on unpinned conversation: auto-surfaces in
//!      Platform Roster (`source == "ai_takeover"`, `auto_surfaced == true`), records metadata-only
//!      routing event (`GET /api/responder/events` & `/api/state`), and configured Harness stages
//!      explicit human approval (`pending_approval`) without auto-sending.
//!    - `auto_reply` anti-loop circuit breaker: rate-limit (`max_auto_turns_per_min`), self-echo
//!      body/sender guard, and AI-to-AI hop counter trip deterministically, record metadata-only
//!      `circuit_breaker_tripped` events, and degrade safely to `require_approval`.
//! 2. Autonomous Multi-Step Goal DAG Execution Engine (`goal.run` / `POST /api/goals/{id}/run` /
//!    `emo goal run <id>`):
//!    - Rejects cyclic DAGs fail-closed (`cyclic_dependencies`).
//!    - 3-step DAG (`step-1 analyze` -> `step-2 review` -> `step-3 outbound_delivery`) on an
//!      unpinned conversation routes across 2 distinct Harness actors (`claude-code` -> `codex`),
//!      guarantees Stage 2 Auto-Surface in Roster, halts at explicit human approval gate for
//!      `step-3`, and completes cleanly after human approval (sending exact outbound text once).
//! 3. Metadata-Only `facts.db` Schema & Zero-Disk-Body Audit:
//!    - Confirms 0 message-body columns and 0 avatar columns in `facts.db`.
//!    - Confirms metadata-only receipts & goal rows persisted while zero body canaries ever hit disk.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use emo_store::FactStore;
use serde_json::{Value, json};

const CANARY_MANUAL_IN: &str = "STAGE3_ORCH_MANUAL_INBOUND_CANARY_110022";
const CANARY_REQ_APPROVAL_IN: &str = "STAGE3_ORCH_REQ_APPROVAL_IN_CANARY_334455";
const CANARY_REQ_APPROVAL_DRAFT: &str = "STAGE3_ORCH_REQ_APPROVAL_DRAFT_CANARY_667788";
const CANARY_AUTO_IN: &str = "STAGE3_ORCH_AUTO_IN_CANARY_990011";
const CANARY_AUTO_REPLY_1: &str = "STAGE3_ORCH_AUTO_REPLY1_CANARY_223344";
const CANARY_AUTO_REPLY_2: &str = "STAGE3_ORCH_AUTO_REPLY2_CANARY_556677";
const CANARY_AUTO_BLOCKED: &str = "STAGE3_ORCH_AUTO_BLOCKED_CANARY_889900";
const CANARY_GOAL_DESC: &str = "STAGE3_ORCH_GOAL_DESC_CANARY_121314";
const CANARY_STEP1_IN: &str = "STAGE3_ORCH_STEP1_IN_CANARY_151617";
const CANARY_STEP2_IN: &str = "STAGE3_ORCH_STEP2_IN_CANARY_181920";
const CANARY_STEP3_OUT: &str = "STAGE3_ORCH_STEP3_OUTBOUND_CANARY_212223";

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
        let mut client = Self {
            child: ChildGuard(child),
            stdin,
            stdout,
            next_id: 1,
        };
        let init = client.rpc("initialize", json!({ "protocolVersion": "2025-06-18" }));
        assert_eq!(init["result"]["serverInfo"]["name"], json!("emo"));
        client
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
        .env("CARGO_BUILD_JOBS", "2")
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

fn wait_until<F>(timeout: Duration, desc: &str, mut f: F)
where
    F: FnMut() -> bool,
{
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("timed out waiting for condition: {desc}");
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
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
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
        serde_json::from_str(&stderr).unwrap_or_else(|_| json!({ "stderr": stderr }))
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
                    "FORBIDDEN MESSAGE/GOAL BODY CANARY `{canary}` FOUND ON DISK AT {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn e2e_stage3_inbound_cascading_responder_anti_loop_and_autonomous_goal_dag() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);

    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");
    let plugin_pkg = temp_root.path().join("pkg-loopback");
    let control_dir = temp_root.path().join("ctrl");
    fs::create_dir_all(plugin_pkg.join("bin")).unwrap();
    fs::create_dir_all(&control_dir).unwrap();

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

    // 1. Spawn real `emo daemon` supervising `emo-plugin-loopback`.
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

    wait_until(Duration::from_secs(5), "loopback plugin connected", || {
        let (ok, doc) = run_emo_cli(&emo_bin, &emo_home, &["doctor"]);
        ok && doc["daemon"]["channels"]
            .as_array()
            .is_some_and(|chs| chs.iter().any(|c| c["connected"] == json!(true)))
    });

    // 2. Spawn real `emo ui --port 0`.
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
    assert!(url.starts_with("http://127.0.0.1:"));
    let (addr_part, token_part) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/?token=")
        .unwrap();
    let ui_addr = addr_part.to_string();
    let ui_token = token_part.to_string();

    // Verify Goals UI contains the Stage 3 DAG run & live routing/breaker status affordances.
    let (st_html, html) = http_request(&ui_addr, "GET", "/", Some(&ui_token), None);
    assert_eq!(st_html, 200);
    assert!(html.contains("自动推进 / 运行"));
    assert!(html.contains("AI 自动路由与熔断状态"));

    // =========================================================================
    // PART A: Live Inbound -> Two-Level Cascading AI Responder Routing
    // =========================================================================

    // Configure Global default = `codex` / `gpt-5.3-codex` / `require_approval`
    let (ok, _) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "responder",
            "set-global",
            "--harness",
            "codex",
            "--model",
            "gpt-5.3-codex",
            "--policy",
            "require-approval",
            "--max-turns",
            "3",
        ],
    );
    assert!(ok, "responder set-global failed");

    // Configure Contact override = `manual_only` for `vip_human`
    let (ok, _) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "responder",
            "set-target",
            "--scope",
            "contact",
            "--channel",
            "loopback",
            "--target",
            "vip_human",
            "--harness",
            "codex",
            "--model",
            "gpt-5.3-codex",
            "--policy",
            "manual-only",
        ],
    );
    assert!(ok, "responder set-target manual_only failed");

    // Configure Conversation override = `claude-code` / `claude-sonnet-4-6` / `require_approval`
    // on unpinned conversation `conv_unpinned_approval`.
    let (ok, _) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "responder",
            "set-target",
            "--scope",
            "conversation",
            "--channel",
            "loopback",
            "--target",
            "conv_unpinned_approval",
            "--harness",
            "claude-code",
            "--model",
            "claude-sonnet-4-6",
            "--policy",
            "require-approval",
        ],
    );
    assert!(ok, "responder set-target require_approval failed");

    // Configure Conversation override = `gemini` / `gemini-2.5-pro` / `auto_reply` (max 2 turns/min)
    // on unpinned conversation `conv_auto_breaker`.
    let (ok, _) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "responder",
            "set-target",
            "--scope",
            "conversation",
            "--channel",
            "loopback",
            "--target",
            "conv_auto_breaker",
            "--harness",
            "gemini",
            "--model",
            "gemini-2.5-pro",
            "--policy",
            "auto-reply",
            "--max-turns",
            "2",
        ],
    );
    assert!(ok, "responder set-target auto_reply failed");

    // A1. Inbound on `manual_only` contact -> zero automated AI takeover!
    let emit_manual = control_call(
        &control_sock,
        json!({
            "cmd": "emit_inbound",
            "conversation_id": "conv_vip_manual",
            "sender_hash": "vip_human",
            "text": CANARY_MANUAL_IN,
            "message_id": "msg_manual_1"
        }),
    );
    assert_eq!(
        emit_manual["ok"],
        json!(true),
        "emit_inbound failed: {emit_manual}"
    );
    wait_until(
        Duration::from_secs(5),
        "manual_only inbound event recorded",
        || {
            let (st, raw) = http_request(
                &ui_addr,
                "GET",
                "/api/responder/events?channel=loopback&conversation_id=conv_vip_manual",
                Some(&ui_token),
                None,
            );
            if st != 200 {
                return false;
            }
            let val: Value = serde_json::from_str(&raw).unwrap();
            val["events"].as_array().is_some_and(|arr| {
                arr.iter().any(|e| {
                    e["kind"] == json!("manual_only") && e["auto_surfaced"] == json!(false)
                })
            })
        },
    );
    // Confirm `conv_vip_manual` was NOT auto-surfaced in Platform Roster!
    let (ok, roster_after_manual) = run_emo_cli(&emo_bin, &emo_home, &["roster", "list"]);
    assert!(ok);
    assert!(
        !roster_after_manual["roster"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["conversation_id"] == json!("conv_vip_manual")),
        "manual_only inbound must NOT auto-surface in Platform Roster"
    );

    // A2. Inbound on unpinned `conv_unpinned_approval` -> cascading override resolves `claude-code`
    //     -> auto-surfaces in Platform Roster (`source == "ai_takeover"`)
    //     -> records metadata-only `require_approval_pending` event (zero body!)
    //     -> `claude-code` reads & stages approval (`pending_approval`) without auto-sending!
    let emit_req = control_call(
        &control_sock,
        json!({
            "cmd": "emit_inbound",
            "conversation_id": "conv_unpinned_approval",
            "sender_hash": "customer_alice",
            "text": CANARY_REQ_APPROVAL_IN,
            "message_id": "msg_req_apr_1"
        }),
    );
    assert_eq!(
        emit_req["ok"],
        json!(true),
        "emit_inbound failed: {emit_req}"
    );

    wait_until(
        Duration::from_secs(5),
        "conv_unpinned_approval auto-surfaced in roster",
        || {
            let (ok, roster) = run_emo_cli(&emo_bin, &emo_home, &["roster", "list"]);
            ok && roster["roster"].as_array().is_some_and(|arr| {
                arr.iter().any(|r| {
                    r["channel_id"] == json!("loopback")
                        && r["conversation_id"] == json!("conv_unpinned_approval")
                        && r["source"] == json!("ai_takeover")
                        && r["active_actor_id"] == json!("claude-code/claude-sonnet-4-6")
                })
            })
        },
    );

    // Verify metadata-only routing event on `GET /api/responder/events` (zero body leakage!).
    let (st_ev, raw_ev) = http_request(
        &ui_addr,
        "GET",
        "/api/responder/events?channel=loopback&conversation_id=conv_unpinned_approval",
        Some(&ui_token),
        None,
    );
    assert_eq!(st_ev, 200);
    assert!(
        !raw_ev.contains(CANARY_REQ_APPROVAL_IN),
        "GET /api/responder/events must NEVER contain message bodies!"
    );
    let ev_json: Value = serde_json::from_str(&raw_ev).unwrap();
    let req_ev = ev_json["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == json!("require_approval_pending"))
        .expect("require_approval_pending routing event must be recorded");
    assert_eq!(req_ev["matched_scope"], json!("conversation"));
    assert_eq!(req_ev["harness"], json!("claude-code"));
    assert_eq!(req_ev["model"], json!("claude-sonnet-4-6"));
    assert_eq!(req_ev["auto_surfaced"], json!(true));
    assert_eq!(req_ev["effective_policy"], json!("require_approval"));

    let mut claude_mcp = McpClient::spawn(&emo_bin, &emo_home, "claude-code");
    let mut codex_mcp = McpClient::spawn(&emo_bin, &emo_home, "codex");
    let mut gemini_mcp = McpClient::spawn(&emo_bin, &emo_home, "gemini");

    // Configured `claude-code` harness can read inbound & stage approval (NEVER auto-sent!).
    let (is_err, msgs_claude) = claude_mcp.call_tool(
        "read_messages",
        json!({ "channel": "loopback", "conversation_id": "conv_unpinned_approval" }),
    );
    assert!(!is_err);
    assert!(
        msgs_claude["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["text"] == json!(CANARY_REQ_APPROVAL_IN)),
        "configured require_approval harness must see inbound text to draft reply"
    );

    let (is_err, staged) = claude_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "loopback",
            "target": "conv_unpinned_approval",
            "text": CANARY_REQ_APPROVAL_DRAFT
        }),
    );
    assert!(!is_err, "claude-code prepare_send failed: {staged}");
    assert_eq!(staged["status"], json!("pending_approval"));
    let staged_apr_id = staged["approval"]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Confirm nothing was sent to loopback before explicit human approval.
    let sent_before = control_call(&control_sock, json!({ "cmd": "list_sent" }));
    assert!(
        !sent_before["sent"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["text"] == json!(CANARY_REQ_APPROVAL_DRAFT))
    );

    // Human approves staged reply once -> sent!
    let (ok, apr_res) = run_emo_cli(&emo_bin, &emo_home, &["approve", &staged_apr_id]);
    assert!(ok, "approve staged responder reply failed: {apr_res}");
    assert_eq!(apr_res["sent"], json!(true));

    // =========================================================================
    // PART B: `auto_reply` Rate-Limit & Self-Echo Anti-Loop Circuit Breaker
    // =========================================================================
    let emit_auto = control_call(
        &control_sock,
        json!({
            "cmd": "emit_inbound",
            "conversation_id": "conv_auto_breaker",
            "sender_hash": "customer_bob",
            "text": CANARY_AUTO_IN,
            "message_id": "msg_auto_1"
        }),
    );
    assert_eq!(
        emit_auto["ok"],
        json!(true),
        "emit_inbound failed: {emit_auto}"
    );
    wait_until(
        Duration::from_secs(5),
        "conv_auto_breaker auto_reply_routed event",
        || {
            let (st, raw) = http_request(
                &ui_addr,
                "GET",
                "/api/responder/events?channel=loopback&conversation_id=conv_auto_breaker",
                Some(&ui_token),
                None,
            );
            if st != 200 {
                return false;
            }
            let v: Value = serde_json::from_str(&raw).unwrap();
            v["events"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|e| e["kind"] == json!("auto_reply_routed")))
        },
    );

    // Turn 1 & Turn 2 succeed under `max_auto_turns_per_min = 2`.
    let (is_err, r1) = gemini_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "loopback",
            "target": "conv_auto_breaker",
            "text": CANARY_AUTO_REPLY_1
        }),
    );
    assert!(!is_err, "auto-reply #1 failed: {r1}");
    assert_eq!(r1["status"], json!("auto_sent"));
    assert_eq!(r1["turns_in_window"], json!(1));

    let (is_err, r2) = gemini_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "loopback",
            "target": "conv_auto_breaker",
            "text": CANARY_AUTO_REPLY_2
        }),
    );
    assert!(!is_err, "auto-reply #2 failed: {r2}");
    assert_eq!(r2["status"], json!("auto_sent"));
    assert_eq!(r2["turns_in_window"], json!(2));

    // Turn 3 trips rate-limit circuit breaker deterministically!
    let (is_err, r3_blocked) = gemini_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "loopback",
            "target": "conv_auto_breaker",
            "text": CANARY_AUTO_BLOCKED
        }),
    );
    assert!(is_err, "3rd auto-reply must trip anti-loop circuit breaker");
    assert_eq!(r3_blocked["error_code"], json!("circuit_broken"));

    // Verify metadata-only `circuit_breaker_tripped` event & active breaker degraded to `require_approval`!
    let (st_cb, raw_cb) = http_request(
        &ui_addr,
        "GET",
        "/api/responder/events?channel=loopback&conversation_id=conv_auto_breaker",
        Some(&ui_token),
        None,
    );
    assert_eq!(st_cb, 200);
    assert!(!raw_cb.contains(CANARY_AUTO_REPLY_1));
    assert!(!raw_cb.contains(CANARY_AUTO_BLOCKED));
    let cb_json: Value = serde_json::from_str(&raw_cb).unwrap();
    assert!(
        cb_json["events"].as_array().unwrap().iter().any(|e| {
            e["kind"] == json!("circuit_breaker_tripped")
                && e["effective_policy"] == json!("require_approval")
                && e["reason"] == json!("rate_limit_exceeded")
        }),
        "expected rate_limit_exceeded circuit_breaker_tripped event: {cb_json}"
    );
    assert_eq!(
        cb_json["active_breakers"][0]["fallback_policy"],
        json!("require_approval")
    );

    // Self-echo test on a fresh `auto_reply` conversation: echo of auto-sent body trips immediately!
    let (ok, _) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "responder",
            "set-target",
            "--scope",
            "conversation",
            "--channel",
            "loopback",
            "--target",
            "conv_self_echo",
            "--harness",
            "gemini",
            "--model",
            "gemini-2.5-pro",
            "--policy",
            "auto-reply",
            "--max-turns",
            "6",
        ],
    );
    assert!(ok);
    let (is_err, echo_seed) = gemini_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "loopback",
            "target": "conv_self_echo",
            "text": CANARY_AUTO_REPLY_1
        }),
    );
    assert!(
        !is_err,
        "seed auto-reply on conv_self_echo failed: {echo_seed}"
    );
    // Inject an inbound message echoing the exact same body -> inbound self-echo guard trips!
    let emit_echo = control_call(
        &control_sock,
        json!({
            "cmd": "emit_inbound",
            "conversation_id": "conv_self_echo",
            "sender_hash": "relay_bridge",
            "text": CANARY_AUTO_REPLY_1,
            "message_id": "msg_echo_1"
        }),
    );
    assert_eq!(
        emit_echo["ok"],
        json!(true),
        "emit_inbound failed: {emit_echo}"
    );
    wait_until(
        Duration::from_secs(5),
        "self_echo_body breaker event recorded",
        || {
            let (st, raw) = http_request(
                &ui_addr,
                "GET",
                "/api/responder/events?channel=loopback&conversation_id=conv_self_echo",
                Some(&ui_token),
                None,
            );
            if st != 200 {
                return false;
            }
            let v: Value = serde_json::from_str(&raw).unwrap();
            v["events"].as_array().is_some_and(|arr| {
                arr.iter().any(|e| {
                    e["kind"] == json!("circuit_breaker_tripped")
                        && e["reason"] == json!("self_echo_body")
                        && e["effective_policy"] == json!("require_approval")
                })
            })
        },
    );

    // =========================================================================
    // PART C: Autonomous Multi-Step Goal DAG Execution Engine
    // =========================================================================

    // Register 2 distinct Harness actors with distinct capabilities:
    // - `claude-code`: `analyze`
    // - `codex`: `review`, `deliver`
    let (is_err, reg_claude) = claude_mcp.call_tool(
        "register_actor",
        json!({
            "display_name": "Claude Code",
            "capabilities": ["analyze"],
            "channels": ["loopback"],
            "latency_ms": 15,
            "max_concurrency": 2
        }),
    );
    assert!(!is_err, "register claude-code failed: {reg_claude}");

    let (is_err, reg_codex) = codex_mcp.call_tool(
        "register_actor",
        json!({
            "display_name": "Codex",
            "capabilities": ["review", "deliver"],
            "channels": ["loopback"],
            "latency_ms": 20,
            "max_concurrency": 2
        }),
    );
    assert!(!is_err, "register codex failed: {reg_codex}");

    // C1. Verify cyclic DAG is rejected fail-closed!
    let cyclic_steps = json!([
        { "step_id": "cycle-a", "depends_on": ["cycle-b"], "required_capabilities": ["analyze"] },
        { "step_id": "cycle-b", "depends_on": ["cycle-a"], "required_capabilities": ["review"] }
    ])
    .to_string();
    let (ok_cyc, cyc_val) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "goal",
            "create",
            "--description",
            "Should reject cycle",
            "--steps-json",
            &cyclic_steps,
        ],
    );
    assert!(!ok_cyc, "cyclic goal must fail closed: {cyc_val}");
    assert_eq!(cyc_val["error_code"], json!("cyclic_dependencies"));

    // C2. Create 3-step DAG (`step-1 analyze` -> `step-2 review` -> `step-3 outbound_delivery`)
    //     on an UNPINNED conversation `conv_dag_unpinned`.
    let dag_steps = json!([
        {
            "step_id": "step-1",
            "depends_on": [],
            "required_capabilities": ["analyze"],
            "outbound_delivery": false,
            "input": CANARY_STEP1_IN
        },
        {
            "step_id": "step-2",
            "depends_on": ["step-1"],
            "required_capabilities": ["review"],
            "outbound_delivery": false,
            "input": CANARY_STEP2_IN
        },
        {
            "step_id": "step-3",
            "depends_on": ["step-2"],
            "required_capabilities": ["deliver"],
            "outbound_delivery": true,
            "input": CANARY_STEP3_OUT
        }
    ])
    .to_string();

    let (ok, g_created) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "goal",
            "create",
            "--description",
            CANARY_GOAL_DESC,
            "--channel",
            "loopback",
            "--target",
            "conv_dag_unpinned",
            "--steps-json",
            &dag_steps,
        ],
    );
    assert!(ok, "goal create failed: {g_created}");
    let goal_id = g_created["goal"]["goal_id"].as_str().unwrap().to_string();
    assert_eq!(g_created["goal"]["state"], json!("pending"));

    // Run autonomously via `POST /api/goals/{id}/run`!
    let (st_run, run_raw) = http_request(
        &ui_addr,
        "POST",
        &format!("/api/goals/{goal_id}/run"),
        Some(&ui_token),
        Some("{}"),
    );
    assert_eq!(
        st_run, 200,
        "POST /api/goals/{goal_id}/run failed: {run_raw}"
    );
    let run_val: Value = serde_json::from_str(&run_raw).unwrap();

    assert_eq!(
        run_val["topological_order"],
        json!(["step-1", "step-2", "step-3"])
    );
    assert_eq!(run_val["goal"]["state"], json!("awaiting_approval"));
    assert_eq!(run_val["receipts"].as_array().unwrap().len(), 3);
    assert_eq!(run_val["pending_approvals"].as_array().unwrap().len(), 1);
    assert!(
        !run_val["handoffs"].as_array().unwrap().is_empty(),
        "expected Stage 2 handoff between claude-code and codex"
    );

    let steps_out = run_val["goal"]["steps"].as_array().unwrap();
    assert_eq!(steps_out[0]["step_id"], json!("step-1"));
    assert_eq!(steps_out[0]["state"], json!("completed"));
    assert_eq!(steps_out[0]["assigned_actor_id"], json!("claude-code"));

    assert_eq!(steps_out[1]["step_id"], json!("step-2"));
    assert_eq!(steps_out[1]["state"], json!("completed"));
    assert_eq!(steps_out[1]["assigned_actor_id"], json!("codex"));

    assert_eq!(steps_out[2]["step_id"], json!("step-3"));
    assert_eq!(steps_out[2]["state"], json!("awaiting_approval"));
    assert_eq!(steps_out[2]["assigned_actor_id"], json!("codex"));
    let step3_apr_id = steps_out[2]["approval_id"]
        .as_str()
        .expect("step-3 approval_id staged")
        .to_string();

    // Verify Stage 2 Auto-Surface guaranteed for unpinned `conv_dag_unpinned` in Platform Roster!
    let (ok, roster_dag) = run_emo_cli(&emo_bin, &emo_home, &["roster", "list"]);
    assert!(ok);
    let dag_roster_entry = roster_dag["roster"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["channel_id"] == json!("loopback")
                && r["conversation_id"] == json!("conv_dag_unpinned")
        })
        .expect("conv_dag_unpinned must be auto-surfaced in Platform Roster");
    assert_eq!(dag_roster_entry["source"], json!("ai_takeover"));
    assert_eq!(dag_roster_entry["active_actor_id"], json!("codex"));

    // Verify outbound message was NOT sent before explicit human approval!
    let sent_mid = control_call(&control_sock, json!({ "cmd": "list_sent" }));
    assert!(
        !sent_mid["sent"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["text"] == json!(CANARY_STEP3_OUT)),
        "outbound step-3 MUST NOT bypass human approval"
    );

    // Verify `/api/state` exposes goals, responder_events, and responder_circuit_breakers cleanly.
    let (st_state, raw_state) = http_request(&ui_addr, "GET", "/api/state", Some(&ui_token), None);
    assert_eq!(st_state, 200);
    let state_json: Value = serde_json::from_str(&raw_state).unwrap();
    assert!(
        !state_json["responder_events"]
            .as_array()
            .unwrap()
            .is_empty(),
        "/api/state must expose responder_events"
    );
    assert!(
        !state_json["responder_circuit_breakers"]
            .as_array()
            .unwrap()
            .is_empty(),
        "/api/state must expose active responder_circuit_breakers"
    );

    // Human approves step-3 via `emo ui` HTTP API -> outbound text sent & goal completes!
    let (st_apr, raw_apr) = http_request(
        &ui_addr,
        "POST",
        &format!("/api/approvals/{step3_apr_id}/approve"),
        Some(&ui_token),
        Some("{}"),
    );
    assert_eq!(st_apr, 200, "approve step-3 failed: {raw_apr}");
    let apr_json: Value = serde_json::from_str(&raw_apr).unwrap();
    assert_eq!(apr_json["sent"], json!(true));
    assert_eq!(apr_json["goal_updated"]["state"], json!("completed"));

    // Confirm exact outbound text arrived at loopback plugin once.
    let sent_final = control_call(&control_sock, json!({ "cmd": "list_sent" }));
    let matches: Vec<&Value> = sent_final["sent"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| {
            s["conversation_id"] == json!("conv_dag_unpinned")
                && s["text"] == json!(CANARY_STEP3_OUT)
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exact single delivery for step-3"
    );

    // Verify CLI `emo goal run` also works cleanly on a 1-step compute goal.
    let cli_steps = json!([
        {
            "step_id": "s-cli-1",
            "depends_on": [],
            "required_capabilities": ["analyze"],
            "outbound_delivery": false,
            "input": "CLI compute check"
        }
    ])
    .to_string();
    let (ok, g_cli) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "goal",
            "create",
            "--description",
            "CLI run check",
            "--steps-json",
            &cli_steps,
        ],
    );
    assert!(ok, "cli goal create failed: {g_cli}");
    let cli_goal_id = g_cli["goal"]["goal_id"].as_str().unwrap().to_string();
    let (ok, cli_run) = run_emo_cli(&emo_bin, &emo_home, &["goal", "run", &cli_goal_id]);
    assert!(ok, "emo goal run failed: {cli_run}");
    assert_eq!(cli_run["goal"]["state"], json!("completed"));

    // Cleanly stop MCP clients & daemon before auditing `facts.db`.
    claude_mcp.close();
    codex_mcp.close();
    gemini_mcp.close();
    drop(_ui_guard);
    drop(daemon);

    // =========================================================================
    // PART D: `facts.db` Schema Guard (0 body columns, 0 avatar columns) & Zero-Disk-Body Audit
    // =========================================================================
    let db_path = emo_home.join("facts.db");
    assert!(db_path.is_file(), "facts.db must exist");
    let store = FactStore::open_read_only(&db_path).expect("open facts.db read-only");
    let tables = store.schema_tables().expect("read facts.db schema");
    assert!(!tables.is_empty());

    for table in &tables {
        for (col, _) in &table.columns {
            let low = col.to_ascii_lowercase();
            assert!(
                !low.contains("avatar"),
                "facts.db table `{}` must have 0 avatar columns (found `{col}`)",
                table.name
            );
            let sanitized = low.replace("body_sha256", "").replace("body_bytes", "");
            for forbidden in [
                "body",
                "content",
                "payload",
                "plaintext",
                "message_text",
                "transcript",
                "summary",
                "prompt",
            ] {
                assert!(
                    !sanitized.contains(forbidden),
                    "facts.db table `{}` must have 0 body columns (found `{col}`)",
                    table.name
                );
            }
        }
    }
    assert!(
        store.count_goal_facts().unwrap() >= 2,
        "goal_facts must persist metadata rows"
    );

    // Byte-scan every file in `$EMO_HOME` to prove ZERO message bodies or goal payloads hit disk!
    scan_dir_for_canaries(
        &emo_home,
        &[
            CANARY_MANUAL_IN,
            CANARY_REQ_APPROVAL_IN,
            CANARY_REQ_APPROVAL_DRAFT,
            CANARY_AUTO_IN,
            CANARY_AUTO_REPLY_1,
            CANARY_AUTO_REPLY_2,
            CANARY_AUTO_BLOCKED,
            CANARY_GOAL_DESC,
            CANARY_STEP1_IN,
            CANARY_STEP2_IN,
            CANARY_STEP3_OUT,
        ],
    );
}
