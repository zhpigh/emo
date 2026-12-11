#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const AI_PARITY_BODY_CANARY: &str = "AI_PARITY_ZERO_DISK_BODY_CANARY_774123";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct McpHarness {
    child: Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl McpHarness {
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
            child,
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
        let line = serde_json::to_string(&req).unwrap();
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
        let mut resp_line = String::new();
        self.stdout.read_line(&mut resp_line).unwrap();
        serde_json::from_str(&resp_line).expect("valid JSON-RPC response")
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> (bool, Value) {
        let resp = self.rpc(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let result = resp["result"].clone();
        let is_err = result["isError"].as_bool().unwrap_or(false);
        let structured = result["structuredContent"].clone();
        (is_err, structured)
    }
}

impl Drop for McpHarness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_or_build_loopback_plugin(emo_bin: &Path) -> PathBuf {
    let bin_dir = emo_bin.parent().expect("emo bin has parent dir");
    let candidate = bin_dir.join("emo-plugin-loopback");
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
    assert!(candidate.is_file());
    candidate
}

fn run_emo(emo_bin: &Path, emo_home: &Path, args: &[&str]) -> (bool, Value, Value) {
    let output = Command::new(emo_bin)
        .args(args)
        .env("EMO_HOME", emo_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run emo");
    let stdout_s = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr_s = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout_v = serde_json::from_str(&stdout_s).unwrap_or_else(|_| json!({ "raw": stdout_s }));
    let stderr_v = serde_json::from_str(&stderr_s).unwrap_or_else(|_| json!({ "raw": stderr_s }));
    (output.status.success(), stdout_v, stderr_v)
}

fn http_request(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect emo ui");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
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

fn scan_dir_for_canary(dir: &Path, canary: &str) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            scan_dir_for_canary(&path, canary);
        } else if meta.is_file() {
            let bytes = fs::read(&path).unwrap();
            assert!(
                !bytes.windows(canary.len()).any(|w| w == canary.as_bytes()),
                "FORBIDDEN CANARY FOUND ON DISK AT {}",
                path.display()
            );
        }
    }
}

#[test]
fn desktop_and_mobile_ui_ship_unified_rich_renderer_and_clean_goals_form() {
    let desktop_html = include_str!("../src/ui.html");
    let mobile_html = include_str!("../../../apps/emo-mobile/shared-ui/index.html");

    // 1. Goals form must hide raw developer fields behind Chinese collapsed disclosure.
    assert!(
        !desktop_html.contains("Plugin Extension Action"),
        "raw English `Plugin Extension Action` must not appear in Goals UI"
    );
    assert!(
        !desktop_html.contains("Action Params JSON"),
        "raw English `Action Params JSON` must not appear in Goals UI"
    );
    assert!(desktop_html.contains("高级编排选项（自定义步骤与动作）"));
    assert!(desktop_html.contains("data-goals-advanced-panel"));
    assert!(desktop_html.contains("data-goal-channel-select"));
    assert!(desktop_html.contains("data-goal-target-select"));
    assert!(desktop_html.contains("描述你想让 AI 完成的目标，emo 会自动拆解并派发执行"));

    // 2. Unified rich message renderer elements present in BOTH desktop and mobile UIs.
    for (name, html) in [("desktop", desktop_html), ("mobile", mobile_html)] {
        assert!(
            html.contains("msg-table-wrap"),
            "{name} UI must wrap Markdown tables in horizontally scrollable container"
        );
        assert!(
            html.contains("msg-h1") && html.contains("msg-h2") && html.contains("msg-h3"),
            "{name} UI must support crisp bubble headings"
        );
        assert!(
            html.contains("msg-list") && html.contains("msg-quote") && html.contains("msg-hr"),
            "{name} UI must support lists, blockquotes, and horizontal rules"
        );
        assert!(
            html.contains("msg-mention") && html.contains("msg-media-chip"),
            "{name} UI must support Slack mention pills and unified media/attachment chips"
        );
        assert!(
            html.contains("多媒体消息"),
            "{name} UI must have zero blank bubble fallback"
        );
        assert!(
            html.contains("overflow-wrap: anywhere"),
            "{name} UI must prevent long unbroken tokens from overflowing bubbles"
        );
    }
}

#[test]
fn e2e_ai_first_class_parity_cli_mcp_structured_errors_and_realtime_approval_sse() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let loopback_bin = find_or_build_loopback_plugin(&emo_bin);

    // Short temp dir for daemon Unix socket (macOS sun_path limit is 104 bytes).
    let daemon_scratch = tempfile::tempdir().unwrap();
    let emo_home = daemon_scratch.path().join("h");
    fs::create_dir_all(&emo_home).unwrap();

    // Non-/tmp scratch dir solely for `emo setup --dry-run --json` validation.
    let setup_scratch = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target")
        .join(format!("t-ai-{}", std::process::id()));
    let _ = fs::remove_dir_all(&setup_scratch);
    let setup_emo_home = setup_scratch.join("emo-home");
    let fake_user_home = setup_scratch.join("user-home");
    fs::create_dir_all(&setup_emo_home).unwrap();
    fs::create_dir_all(&fake_user_home).unwrap();

    // 1. Pre-daemon: `emo channels --json` fails cleanly with structured `error_code`, `reason`, `next_action`.
    let (ok_pre, _, err_pre) = run_emo(&emo_bin, &emo_home, &["channels", "--json"]);
    assert!(!ok_pre);
    assert_eq!(err_pre["error_code"], json!("not_running"));
    assert!(
        err_pre["reason"].as_str().is_some_and(|s| !s.is_empty()),
        "CLI error must include actionable reason: {err_pre}"
    );
    assert!(
        err_pre["next_action"]
            .as_str()
            .is_some_and(|s| s.contains("emo daemon")),
        "CLI error must include actionable next_action: {err_pre}"
    );

    // 2. `emo setup --dry-run --json` gives 1-step discovery summary without touching files.
    let (ok_setup, setup_out, setup_err) = run_emo(
        &emo_bin,
        &setup_emo_home,
        &[
            "setup",
            "--dry-run",
            "--json",
            "--home-dir",
            fake_user_home.to_str().unwrap(),
        ],
    );
    assert!(ok_setup, "emo setup --dry-run --json failed: {setup_err}");
    assert_eq!(setup_out["dry_run"], json!(true));
    assert!(
        setup_out["discovery"]["quick_commands"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v == "emo status --json")),
        "setup discovery must list quick_commands: {setup_out}"
    );

    // 3. Install loopback plugin & start real `emo daemon`.
    let plugin_pkg = daemon_scratch.path().join("pkg-loopback");
    fs::create_dir_all(plugin_pkg.join("bin")).unwrap();
    fs::copy(&loopback_bin, plugin_pkg.join("bin/emo-plugin-loopback")).unwrap();
    fs::write(
        plugin_pkg.join("plugin.json"),
        include_str!("../../../plugins/emo-plugin-loopback/plugin.json"),
    )
    .unwrap();
    let (ok_inst, _, err_inst) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "install", plugin_pkg.to_str().unwrap()],
    );
    assert!(ok_inst, "plugin install failed: {err_inst}");
    let (ok_en, _, err_en) = run_emo(&emo_bin, &emo_home, &["plugin", "enable", "loopback"]);
    assert!(ok_en, "plugin enable failed: {err_en}");

    let _daemon = ChildGuard(
        Command::new(&emo_bin)
            .arg("daemon")
            .env("EMO_HOME", &emo_home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn emo daemon"),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (ok, val, _) = run_emo(&emo_bin, &emo_home, &["status", "--json"]);
        if ok
            && val["daemon_running"] == json!(true)
            && val["connected_channels"].as_u64().unwrap_or(0) >= 1
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not become ready in time"
        );
        std::thread::sleep(Duration::from_millis(120));
    }

    // 4. Verify global `--json` CLI parity across core commands.
    for cmd in [
        vec!["status", "--json"],
        vec!["channels", "--json"],
        vec!["conversations", "--json"],
        vec!["contacts", "--json"],
        vec!["approvals", "--json"],
        vec!["scope", "get", "--json"],
    ] {
        let (ok, val, err) = run_emo(&emo_bin, &emo_home, &cmd);
        assert!(ok, "command {cmd:?} failed: {err}");
        assert!(val.is_object(), "command {cmd:?} must output JSON object");
    }

    // Update scope via CLI and verify both CLI `scope get` and MCP `get_sync_scope`.
    let (ok_sc, sc_set, err_sc) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "scope",
            "set",
            "--resource",
            "conversations",
            "--channel",
            "loopback",
            "--mode",
            "selected",
            "--id",
            "conv_ai_parity",
            "--json",
        ],
    );
    assert!(ok_sc, "scope set failed: {err_sc}");
    assert_eq!(sc_set["scope"]["mode"], json!("selected"));

    // 5. Start `emo ui` and connect an SSE listener to prove real-time `approvals_updated` on AI `prepare_send`.
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emo ui");
    let mut ui_stdout = BufReader::new(ui_child.stdout.take().unwrap());
    let mut ui_url_line = String::new();
    ui_stdout.read_line(&mut ui_url_line).unwrap();
    let _ui = ChildGuard(ui_child);
    let url = ui_url_line.trim();
    let (addr_part, token_part) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/?token=")
        .unwrap();
    let ui_addr = addr_part.to_string();
    let ui_token = token_part.to_string();

    // Open SSE stream before AI calls `prepare_send`.
    let mut sse_stream = TcpStream::connect(&ui_addr).expect("connect SSE");
    sse_stream
        .set_read_timeout(Some(Duration::from_secs(6)))
        .unwrap();
    write!(
        sse_stream,
        "GET /api/events?token={ui_token} HTTP/1.1\r\nHost: {ui_addr}\r\nAccept: text/event-stream\r\n\r\n"
    )
    .unwrap();
    sse_stream.flush().unwrap();
    let mut sse_reader = BufReader::new(sse_stream);
    // Read HTTP headers + initial `connected` event.
    loop {
        let mut line = String::new();
        sse_reader.read_line(&mut line).unwrap();
        if line.contains("event: connected") {
            break;
        }
    }

    // 6. Real MCP client checks tool parity, structured errors, `get_sync_scope`, `prepare_send`, and `list_approvals`.
    let mut mcp = McpHarness::spawn(&emo_bin, &emo_home, "ai-parity-agent");
    let init = mcp.rpc("initialize", json!({ "protocolVersion": "2025-06-18" }));
    assert_eq!(init["result"]["serverInfo"]["name"], json!("emo"));

    let tools_resp = mcp.rpc("tools/list", json!({}));
    let tool_names: Vec<String> = tools_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(tool_names.contains(&"list_approvals".to_string()));
    assert!(tool_names.contains(&"get_sync_scope".to_string()));
    assert!(tool_names.contains(&"prepare_send".to_string()));

    // Unknown tool returns structured `error_code`, `reason`, and `next_action`.
    let (is_err, err_obj) = mcp.call_tool("nonexistent_tool", json!({}));
    assert!(is_err);
    assert_eq!(err_obj["error_code"], json!("unknown_tool"));
    assert!(err_obj["reason"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(
        err_obj["next_action"]
            .as_str()
            .is_some_and(|s| s.contains("tools/list"))
    );

    // `get_sync_scope` reads the scope we wrote via CLI.
    let (scope_err, scope_data) =
        mcp.call_tool("get_sync_scope", json!({ "resource": "conversations" }));
    assert!(!scope_err);
    assert_eq!(scope_data["scopes"][0]["channel"], json!("loopback"));

    // Verify unauthorized `prepare_send` before takeover fails closed with self-healing `next_action`.
    let (unauth_err, unauth_data) = mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "loopback",
            "target": "conv_ai_parity",
            "text": "should-fail-before-takeover"
        }),
    );
    assert!(unauth_err);
    assert_eq!(unauth_data["error_code"], json!("forbidden"));
    assert!(
        unauth_data["next_action"]
            .as_str()
            .is_some_and(|s| s.contains("takeover_conversation")),
        "forbidden prepare_send must guide AI to takeover_conversation: {unauth_data}"
    );

    // Take over conversation (S108 auto-surfaces into roster) and stage outbound send via MCP `prepare_send`.
    let (tk_err, tk_data) = mcp.call_tool(
        "takeover_conversation",
        json!({
            "channel": "loopback",
            "conversation_id": "conv_ai_parity",
            "title": "AI Parity Thread"
        }),
    );
    assert!(!tk_err, "takeover_conversation failed: {tk_data}");
    let session_id = tk_data["session"]["session_id"]
        .as_str()
        .expect("session_id from takeover")
        .to_string();

    let (prep_err, prep_data) = mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "loopback",
            "target": "conv_ai_parity",
            "session_id": session_id,
            "text": AI_PARITY_BODY_CANARY
        }),
    );
    assert!(!prep_err, "prepare_send failed: {prep_data}");
    let approval_id = prep_data["approval"]["approval_id"]
        .as_str()
        .expect("approval_id present")
        .to_string();

    // Verify SSE emits `approvals_updated` in real time (zero message body in SSE!).
    let sse_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_approvals_sse = false;
    while Instant::now() < sse_deadline {
        let mut line = String::new();
        if sse_reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        assert!(
            !line.contains(AI_PARITY_BODY_CANARY),
            "SSE stream must NEVER leak message bodies"
        );
        if line.contains("event: approvals_updated") {
            saw_approvals_sse = true;
            break;
        }
    }
    assert!(
        saw_approvals_sse,
        "UI SSE stream must push `approvals_updated` when AI stages prepare_send"
    );

    // Verify the staged approval appears in UI `/api/approvals`.
    let (st_apr, apr_body) = http_request(&ui_addr, "GET", "/api/approvals", Some(&ui_token), None);
    assert_eq!(st_apr, 200);
    let apr_json: Value = serde_json::from_str(&apr_body).unwrap();
    assert!(
        apr_json["approvals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["meta"]["approval_id"] == json!(approval_id)),
        "pending AI approval must be visible in UI /api/approvals: {apr_json}"
    );

    // Human rejects via CLI `emo approve --reject`, and AI verifies final receipt via MCP `list_approvals`.
    let (ok_rej, _, err_rej) = run_emo(&emo_bin, &emo_home, &["approve", &approval_id, "--reject"]);
    assert!(ok_rej, "reject failed: {err_rej}");

    let (list_err, list_data) = mcp.call_tool("list_approvals", json!({ "pending_only": false }));
    assert!(!list_err);
    let matched = list_data["approvals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["meta"]["approval_id"] == json!(approval_id))
        .expect("approval receipt visible to AI");
    assert_eq!(matched["meta"]["state"], json!("rejected"));

    // Verify `emo fetch --channel loopback --conversation conv_ai_parity --json` alias works.
    let (ok_fetch, fetch_val, err_fetch) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "fetch",
            "--channel",
            "loopback",
            "--conversation",
            "conv_ai_parity",
            "--json",
        ],
    );
    assert!(ok_fetch, "emo fetch alias failed: {err_fetch}");
    assert!(fetch_val["messages"].is_array());

    // 7. Zero-disk-body proof across entire temp EMO_HOME!
    scan_dir_for_canary(&emo_home, AI_PARITY_BODY_CANARY);

    let _ = fs::remove_dir_all(&setup_scratch);
}
