#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

const BODY_CANARY_MCP: &str = "ROSTER_E2E_CANARY_SECRET_BODY_MCP_112233";
const BODY_CANARY_UI: &str = "ROSTER_E2E_CANARY_SECRET_BODY_UI_445566";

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
        serde_json::from_str(&line).expect("valid JSON-RPC response")
    }

    fn call_tool(&mut self, name: &str, args: Value) -> (bool, Value) {
        let resp = self.rpc("tools/call", json!({ "name": name, "arguments": args }));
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
    static BUILT_BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT_BIN
        .get_or_init(|| {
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
        })
        .clone()
}

fn run_emo(
    emo_bin: &Path,
    emo_home: &Path,
    args: &[&str],
    stdin_data: Option<&str>,
) -> (bool, Value, String) {
    let mut cmd = Command::new(emo_bin);
    cmd.args(args)
        .env("EMO_HOME", emo_home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn emo");
    if let Some(input) = stdin_data {
        let mut s = child.stdin.take().unwrap();
        s.write_all(input.as_bytes()).unwrap();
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
                    "FORBIDDEN CANARY `{canary}` FOUND ON DISK AT {}",
                    path.display()
                );
            }
        }
    }
}

fn package_channel_with_dotted_actions(
    plugin_bin: &Path,
    dest_dir: &Path,
    id: &str,
    display_name: &str,
) {
    fs::create_dir_all(dest_dir.join("bin")).unwrap();
    let entry_rel = format!("bin/emo-plugin-{id}");
    fs::copy(plugin_bin, dest_dir.join(&entry_rel)).unwrap();
    let manifest = json!({
        "manifest_version": 1,
        "id": id,
        "channel_id": id,
        "display_name": display_name,
        "version": "0.2.0",
        "protocol_version": 1,
        "entrypoint": entry_rel,
        "capabilities": [
            "receive_text",
            "send_text",
            "list_conversations",
            "list_contacts",
            "fetch_messages"
        ],
        "actions": [
            {
                "name": "chat.mark_read",
                "description": "Mark a conversation read",
                "input_schema": { "type": "object" },
                "requires_approval": false
            },
            {
                "name": "moments.browse",
                "description": "Browse social feed",
                "input_schema": { "type": "object" },
                "requires_approval": false
            },
            {
                "name": "doc.read",
                "description": "Read a channel document",
                "input_schema": { "type": "object" },
                "requires_approval": false
            }
        ]
    });
    fs::write(
        dest_dir.join("plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

#[test]
fn e2e_dotted_actions_roster_curation_ai_auto_surface_and_telegram_ui() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);

    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");

    // 1. Install two plugins with distinct display names AND dotted extension action names.
    let pkg_alpha = temp_root.path().join("pkg-chan-a");
    let pkg_beta = temp_root.path().join("pkg-chan-b");
    package_channel_with_dotted_actions(&plugin_bin, &pkg_alpha, "chan-a", "微信");
    package_channel_with_dotted_actions(&plugin_bin, &pkg_beta, "chan-b", "Telegram");

    let (ok, inst_a, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "install", pkg_alpha.to_str().unwrap()],
        None,
    );
    assert!(
        ok,
        "plugin install with dotted actions must succeed: {inst_a}"
    );
    assert_eq!(inst_a["installed"]["actions"].as_array().unwrap().len(), 3);

    let (ok, inst_b, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "install", pkg_beta.to_str().unwrap()],
        None,
    );
    assert!(ok, "second plugin install failed: {inst_b}");

    // Start daemon cleanly.
    let (ok, started, stderr) = run_emo(&emo_bin, &emo_home, &["daemon", "start"], None);
    assert!(ok, "daemon start failed: {started} {stderr}");

    // Verify dotted extension actions are listed via CLI.
    let (ok, act_list, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["action", "list", "--channel", "chan-a"],
        None,
    );
    assert!(ok, "action list failed: {act_list}");
    let act_names: Vec<&str> = act_list["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert!(act_names.contains(&"chat.mark_read"));
    assert!(act_names.contains(&"moments.browse"));
    assert!(act_names.contains(&"doc.read"));

    // 2. Owner curates friends & groups with source-channel badges, group owner, and friend-group tags.
    let (ok, curated1, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "roster",
            "add",
            "--channel",
            "chan-a",
            "--conversation",
            "friend_alice",
            "--title",
            "Alice",
            "--kind",
            "direct",
            "--group-tag",
            "VIP",
        ],
        None,
    );
    assert!(ok, "roster add friend failed: {curated1}");
    assert_eq!(curated1["entry"]["channel_display_name"], json!("微信"));
    assert_eq!(curated1["entry"]["source"], json!("owner_curated"));
    assert_eq!(curated1["entry"]["group_tag"], json!("VIP"));
    assert_eq!(curated1["entry"]["pinned"], json!(true));

    let (ok, curated2, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "roster",
            "add",
            "--channel",
            "chan-b",
            "--conversation",
            "grp_core",
            "--title",
            "Core Team",
            "--kind",
            "group",
            "--owner-name",
            "Bob",
            "--group-tag",
            "Work",
        ],
        None,
    );
    assert!(ok, "roster add group failed: {curated2}");
    assert_eq!(curated2["entry"]["channel_display_name"], json!("Telegram"));
    assert_eq!(curated2["entry"]["owner_name"], json!("Bob"));

    // Filter curated roster by group_tag.
    let (ok, work_roster, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["roster", "list", "--group-tag", "Work"],
        None,
    );
    assert!(ok);
    assert_eq!(work_roster["roster"].as_array().unwrap().len(), 1);
    assert_eq!(
        work_roster["roster"][0]["conversation_id"],
        json!("grp_core")
    );

    // 3. HARD INVARIANT: AI taking over an UNCURATED conversation via MCP automatically surfaces it!
    let mut mcp = McpClient::spawn(&emo_bin, &emo_home, "ai-mcp-responder");
    let _init = mcp.rpc(
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1.0" } }),
    );
    let tools = mcp.rpc("tools/list", json!({}));
    let tool_names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"list_roster"));
    assert!(tool_names.contains(&"takeover_conversation"));

    let (is_err, tk_mcp) = mcp.call_tool(
        "takeover_conversation",
        json!({
            "channel": "chan-a",
            "conversation_id": "uncurated_friend_99",
            "title": "Uncurated Client",
            "kind": "direct"
        }),
    );
    assert!(!is_err, "MCP takeover_conversation failed: {tk_mcp}");
    assert_eq!(tk_mcp["auto_surfaced"], json!(true));
    assert_eq!(tk_mcp["roster_entry"]["source"], json!("ai_takeover"));
    assert_eq!(
        tk_mcp["roster_entry"]["active_actor_id"],
        json!("ai-mcp-responder")
    );
    assert_eq!(
        tk_mcp["roster_entry"]["channel_display_name"],
        json!("微信")
    );
    assert_eq!(tk_mcp["roster_entry"]["pinned"], json!(false));

    // AI can stage an outbound draft on the taken-over conversation (still requires human approval, body never hits disk!).
    let (is_err, prep_mcp) = mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "chan-a",
            "target": "uncurated_friend_99",
            "text": BODY_CANARY_MCP
        }),
    );
    assert!(!is_err, "MCP prepare_send failed: {prep_mcp}");
    assert_eq!(prep_mcp["status"], json!("pending_approval"));

    // Verify `list_roster` via MCP surfaces the uncurated takeover with source channel badge!
    let (is_err, mcp_roster) = mcp.call_tool("list_roster", json!({ "ai_only": true }));
    assert!(!is_err);
    let ai_items = mcp_roster["roster"].as_array().unwrap();
    assert_eq!(ai_items.len(), 1);
    assert_eq!(ai_items[0]["conversation_id"], json!("uncurated_friend_99"));
    assert_eq!(ai_items[0]["channel_display_name"], json!("微信"));
    assert_eq!(ai_items[0]["active_actor_id"], json!("ai-mcp-responder"));

    mcp.close();

    // 4. HARD INVARIANT: AI taking over an UNCURATED group via `emo batch --actor` auto-surfaces it too!
    let batch_script = json!([
        {
            "cmd": "takeover_conversation",
            "channel": "chan-b",
            "conversation_id": "uncurated_grp_batch",
            "title": "Batch Uncurated Group",
            "kind": "group",
            "owner_name": "Carol"
        },
        {
            "cmd": "list_roster",
            "channel": "chan-b",
            "ai_only": true
        }
    ])
    .to_string();
    let (ok, batch_out, batch_err) = run_emo(
        &emo_bin,
        &emo_home,
        &["batch", "--actor", "ai-batch-agent"],
        Some(&batch_script),
    );
    assert!(ok, "emo batch takeover failed: {batch_out} {batch_err}");
    assert_eq!(batch_out["ok"], json!(true));
    assert_eq!(batch_out["steps"][0]["data"]["auto_surfaced"], json!(true));
    let batch_roster = batch_out["steps"][1]["data"]["roster"].as_array().unwrap();
    assert_eq!(batch_roster.len(), 1);
    assert_eq!(
        batch_roster[0]["conversation_id"],
        json!("uncurated_grp_batch")
    );
    assert_eq!(batch_roster[0]["channel_display_name"], json!("Telegram"));
    assert_eq!(batch_roster[0]["active_actor_id"], json!("ai-batch-agent"));
    assert_eq!(batch_roster[0]["source"], json!("ai_takeover"));

    let batch_session_id = batch_out["steps"][0]["data"]["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 5. HARD INVARIANT #4: Unpinning an entry under active AI takeover keeps it surfaced until session resolves!
    let (ok, unpin_active, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "roster",
            "remove",
            "--channel",
            "chan-b",
            "--conversation",
            "uncurated_grp_batch",
        ],
        None,
    );
    assert!(ok);
    assert_eq!(unpin_active["removed"], json!(false));
    assert_eq!(unpin_active["still_surfaced"], json!(true));
    assert_eq!(unpin_active["reason"], json!("active_ai_takeover"));

    // 6. Verify `emo ui` endpoints: 401 without token, valid JSON/HTML with token, `/api/roster` surfaces AI takeovers!
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emo ui");
    let mut ui_out = BufReader::new(ui_child.stdout.take().unwrap());
    let mut url_line = String::new();
    ui_out.read_line(&mut url_line).unwrap();
    let _ui_guard = ChildGuard(ui_child);
    let (ui_addr, ui_token) = url_line
        .trim()
        .strip_prefix("http://")
        .unwrap()
        .split_once("/?token=")
        .unwrap();

    // Every endpoint MUST return 401 without token!
    for (method, path) in [
        ("GET", "/"),
        ("GET", "/api/state"),
        ("GET", "/api/roster"),
        ("POST", "/api/roster/pin"),
        ("POST", "/api/roster/unpin"),
        ("POST", "/api/roster/takeover"),
    ] {
        let (st, _) = http_request(ui_addr, method, path, None, None);
        assert_eq!(
            st, 401,
            "{method} {path} without token MUST return 401 Unauthorized"
        );
    }

    // HTML shell loads with token and contains Telegram/WhatsApp native UI elements.
    let (st_html, html) = http_request(ui_addr, "GET", "/", Some(ui_token), None);
    assert_eq!(st_html, 200);
    assert!(html.contains("backdrop-filter"));
    assert!(html.contains("AI 接管中"));
    assert!(html.contains("AI 自动纳入"));

    // GET /api/roster returns curated + auto-surfaced entries with source channel badges!
    let (st_r, roster_raw) = http_request(ui_addr, "GET", "/api/roster", Some(ui_token), None);
    assert_eq!(st_r, 200);
    let roster_json: Value = serde_json::from_str(&roster_raw).unwrap();
    let r_arr = roster_json["roster"].as_array().unwrap();
    assert_eq!(r_arr.len(), 4);

    let (st_ai, ai_raw) = http_request(
        ui_addr,
        "GET",
        "/api/roster?ai_only=true",
        Some(ui_token),
        None,
    );
    assert_eq!(st_ai, 200);
    let ai_json: Value = serde_json::from_str(&ai_raw).unwrap();
    assert_eq!(ai_json["roster"].as_array().unwrap().len(), 2);

    // GET /api/state includes roster array.
    let (st_state, state_raw) = http_request(ui_addr, "GET", "/api/state", Some(ui_token), None);
    assert_eq!(st_state, 200);
    let state_json: Value = serde_json::from_str(&state_raw).unwrap();
    assert_eq!(state_json["roster"].as_array().unwrap().len(), 4);

    // POST /api/roster/pin + /api/roster/takeover + /api/messages/prepare + /api/roster/unpin via UI API.
    let (st_pin, pin_raw) = http_request(
        ui_addr,
        "POST",
        "/api/roster/pin",
        Some(ui_token),
        Some(
            r#"{"channel":"chan-a","conversation_id":"ui_curated_1","title":"UI Friend","kind":"direct","group_tag":"Friends"}"#,
        ),
    );
    assert_eq!(st_pin, 200, "UI /api/roster/pin failed: {pin_raw}");
    let pin_json: Value = serde_json::from_str(&pin_raw).unwrap();
    assert_eq!(pin_json["entry"]["channel_display_name"], json!("微信"));

    let (st_tk, tk_raw) = http_request(
        ui_addr,
        "POST",
        "/api/roster/takeover",
        Some(ui_token),
        Some(
            r#"{"channel":"chan-b","conversation_id":"ui_uncurated_tk","title":"UI AI Chat","kind":"direct","actor_id":"ai-ui-helper"}"#,
        ),
    );
    assert_eq!(st_tk, 200, "UI /api/roster/takeover failed: {tk_raw}");
    let tk_json: Value = serde_json::from_str(&tk_raw).unwrap();
    assert_eq!(tk_json["auto_surfaced"], json!(true));
    assert_eq!(
        tk_json["roster_entry"]["active_actor_id"],
        json!("ai-ui-helper")
    );

    let (st_prep, prep_raw) = http_request(
        ui_addr,
        "POST",
        "/api/messages/prepare",
        Some(ui_token),
        Some(
            &json!({
                "channel": "chan-a",
                "target": "ui_curated_1",
                "text": BODY_CANARY_UI
            })
            .to_string(),
        ),
    );
    assert_eq!(st_prep, 200, "UI /api/messages/prepare failed: {prep_raw}");

    let (st_unpin, unpin_raw) = http_request(
        ui_addr,
        "POST",
        "/api/roster/unpin",
        Some(ui_token),
        Some(r#"{"channel":"chan-a","conversation_id":"ui_curated_1"}"#),
    );
    assert_eq!(st_unpin, 200, "UI /api/roster/unpin failed: {unpin_raw}");
    let unpin_json: Value = serde_json::from_str(&unpin_raw).unwrap();
    assert_eq!(unpin_json["removed"], json!(true));

    // Resolving the AI session on `uncurated_grp_batch` cleanly removes the unpinned auto-surfaced entry.
    let (st_res, res_raw) = http_request(
        ui_addr,
        "POST",
        &format!("/api/sessions/{batch_session_id}/resolve"),
        Some(ui_token),
        Some("{}"),
    );
    assert_eq!(st_res, 200, "session resolve failed: {res_raw}");
    let (st_r2, r2_raw) = http_request(
        ui_addr,
        "GET",
        "/api/roster?channel=chan-b",
        Some(ui_token),
        None,
    );
    assert_eq!(st_r2, 200);
    let r2_json: Value = serde_json::from_str(&r2_raw).unwrap();
    let r2_ids: Vec<&str> = r2_json["roster"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["conversation_id"].as_str().unwrap())
        .collect();
    assert!(
        !r2_ids.contains(&"uncurated_grp_batch"),
        "resolved unpinned auto-surfaced entry should be removed cleanly"
    );

    drop(_ui_guard);

    // Stop daemon cleanly.
    let (ok, stopped, _) = run_emo(&emo_bin, &emo_home, &["daemon", "stop"], None);
    assert!(ok, "daemon stop failed: {stopped}");

    // 7. ZERO message bodies anywhere in `$EMO_HOME` / `facts.db`!
    assert!(emo_home.join("facts.db").is_file());
    scan_dir_for_canaries(&emo_home, &[BODY_CANARY_MCP, BODY_CANARY_UI]);
}

#[cfg(unix)]
fn package_mock_locate_plugin(dest_dir: &Path, id: &str, display_name: &str) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(dest_dir.join("bin")).unwrap();
    let entry_rel = format!("bin/emo-plugin-{id}");
    let script_path = dest_dir.join(&entry_rel);
    let script = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"hello"'*)
      printf '%s\n' '{{"type":"hello","protocol_version":1,"plugin_id":"{id}","channel_id":"{id}","display_name":"{display_name}","capabilities":["receive_text","send_text"],"actions":[{{"name":"locate_target","description":"Locate target row","input_schema":{{"type":"object"}},"requires_approval":false}}]}}'
      ;;
    *'"type":"connect"'*)
      printf '%s\n' '{{"type":"status","connected":true,"detail":"connected"}}'
      ;;
    *'"type":"invoke_action"'*)
      req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
      printf '{{"type":"action_result","request_id":"%s","ok":true,"data":{{"located":true,"precision":"row","app":"MockDesktop","rect":{{"x":140.0,"y":220.0,"width":280.0,"height":64.0}},"detail":"matched row in MockDesktop"}}}}\n' "$req_id"
      ;;
    *'"type":"shutdown"'*)
      printf '%s\n' '{{"type":"shutdown","ok":true}}'
      exit 0
      ;;
  esac
done
"#
    );
    fs::write(&script_path, script).unwrap();
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();

    let manifest = json!({
        "manifest_version": 1,
        "id": id,
        "channel_id": id,
        "display_name": display_name,
        "version": "0.2.0",
        "protocol_version": 1,
        "entrypoint": entry_rel,
        "capabilities": ["receive_text", "send_text"],
        "actions": [
            {
                "name": "locate_target",
                "description": "Locate target row in source desktop app",
                "input_schema": { "type": "object" },
                "requires_approval": false
            }
        ]
    });
    fs::write(
        dest_dir.join("plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn e2e_ui_locate_api_is_channel_agnostic_and_graceful() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);

    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");

    // 1. Install one plugin that supports `locate_target` and one that does NOT.
    let pkg_loc = temp_root.path().join("pkg-loc-app");
    let pkg_noloc = temp_root.path().join("pkg-no-loc");
    package_mock_locate_plugin(&pkg_loc, "mock-loc", "MockDesktop");
    package_channel_with_dotted_actions(&plugin_bin, &pkg_noloc, "no-loc", "PlainChan");

    let (ok, r1, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "install", pkg_loc.to_str().unwrap()],
        None,
    );
    assert!(ok, "install locate plugin failed: {r1}");
    let (ok, r2, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "install", pkg_noloc.to_str().unwrap()],
        None,
    );
    assert!(ok, "install plain plugin failed: {r2}");

    let (ok, started, stderr) = run_emo(&emo_bin, &emo_home, &["daemon", "start"], None);
    assert!(ok, "daemon start failed: {started} {stderr}");

    let (ok, en1, _) = run_emo(&emo_bin, &emo_home, &["plugin", "enable", "mock-loc"], None);
    assert!(ok, "enable mock-loc failed: {en1}");
    let (ok, en2, _) = run_emo(&emo_bin, &emo_home, &["plugin", "enable", "no-loc"], None);
    assert!(ok, "enable no-loc failed: {en2}");

    // Launch `emo ui --port 0` and read the token-gated URL.
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emo ui");
    let mut ui_out = BufReader::new(ui_child.stdout.take().unwrap());
    let mut url_line = String::new();
    ui_out.read_line(&mut url_line).unwrap();
    let _ui_guard = ChildGuard(ui_child);
    let url = url_line.trim();
    let (base, token_part) = url.split_once("?token=").expect("ui url has token");
    let ui_addr = base.strip_prefix("http://").unwrap().trim_end_matches('/');
    let ui_token = token_part.trim();

    // 2. Verify embedded HTML wires `/api/locate`, `locateInSourceApp`, `flashRect`, and explicit locate button ONLY (never avatar clicks).
    let (st_html, html_body) =
        http_request(ui_addr, "GET", &format!("/?token={ui_token}"), None, None);
    assert_eq!(st_html, 200);
    assert!(html_body.contains("/api/locate"));
    assert!(html_body.contains("locateInSourceApp"));
    assert!(html_body.contains("window.__EMO_DESKTOP__"));
    assert!(html_body.contains("flashRect"));
    assert!(
        !html_body.contains("data-locate-avatar"),
        "clicking avatars must never trigger locate"
    );
    assert!(html_body.contains("data-locate-btn"));

    // 3. Reject unauthorized or malformed requests fail-closed.
    let (st_unauth, _) = http_request(
        ui_addr,
        "POST",
        "/api/locate",
        None,
        Some(r#"{"channel":"mock-loc","target_id":"alice"}"#),
    );
    assert_eq!(st_unauth, 401);

    let (st_bad_ch, _) = http_request(
        ui_addr,
        "POST",
        "/api/locate",
        Some(ui_token),
        Some(r#"{"target_id":"alice"}"#),
    );
    assert_eq!(st_bad_ch, 400);

    let (st_bad_tgt, _) = http_request(
        ui_addr,
        "POST",
        "/api/locate",
        Some(ui_token),
        Some(r#"{"channel":"mock-loc"}"#),
    );
    assert_eq!(st_bad_tgt, 400);

    // 4. Channel plugin supporting `locate_target` returns coordinates cleanly.
    let (st_ok, loc_raw) = http_request(
        ui_addr,
        "POST",
        "/api/locate",
        Some(ui_token),
        Some(
            r#"{"channel":"mock-loc","target_kind":"conversation","target_id":"conv_alice","display_name":"Alice"}"#,
        ),
    );
    assert_eq!(st_ok, 200, "POST /api/locate failed: {loc_raw}");
    let loc_json: Value = serde_json::from_str(&loc_raw).unwrap();
    assert_eq!(loc_json["ok"], json!(true));
    assert_eq!(loc_json["located"], json!(true));
    assert_eq!(loc_json["precision"], json!("row"));
    assert_eq!(loc_json["app"], json!("MockDesktop"));
    assert_eq!(loc_json["rect"]["x"], json!(140.0));
    assert_eq!(loc_json["rect"]["y"], json!(220.0));
    assert_eq!(loc_json["rect"]["width"], json!(280.0));
    assert_eq!(loc_json["rect"]["height"], json!(64.0));
    assert_eq!(loc_json["message"], json!("matched row in MockDesktop"));

    // 5. Channel plugin NOT declaring `locate_target` returns graceful 200 `{ ok: true, located: false, message }`.
    let (st_graceful, grace_raw) = http_request(
        ui_addr,
        "POST",
        "/api/locate",
        Some(ui_token),
        Some(
            r#"{"channel":"no-loc","target_kind":"contact","target_id":"bob","display_name":"Bob"}"#,
        ),
    );
    assert_eq!(st_graceful, 200, "graceful /api/locate failed: {grace_raw}");
    let grace_json: Value = serde_json::from_str(&grace_raw).unwrap();
    assert_eq!(grace_json["ok"], json!(true));
    assert_eq!(grace_json["located"], json!(false));
    assert!(grace_json["rect"].is_null());
    assert!(
        !grace_json["message"].as_str().unwrap_or("").is_empty(),
        "graceful message should be non-empty: {grace_json}"
    );

    drop(_ui_guard);
    let (ok, stopped, _) = run_emo(&emo_bin, &emo_home, &["daemon", "stop"], None);
    assert!(ok, "daemon stop failed: {stopped}");
}

#[test]
fn settings_mobile_e2ee_qr_pairing_start_stop_and_zero_disk_persistence() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");

    let (ok, started, stderr) = run_emo(&emo_bin, &emo_home, &["daemon", "start"], None);
    assert!(ok, "daemon start failed: {started} {stderr}");

    // Launch `emo ui --port 0` and read the token-gated URL.
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emo ui");
    let mut ui_out = BufReader::new(ui_child.stdout.take().unwrap());
    let mut url_line = String::new();
    ui_out.read_line(&mut url_line).unwrap();
    let _ui_guard = ChildGuard(ui_child);
    let url = url_line.trim();
    let (base, token_part) = url.split_once("?token=").expect("ui url has token");
    let ui_addr = base.strip_prefix("http://").unwrap().trim_end_matches('/');
    let ui_token = token_part.trim();

    // 1. Verify embedded HTML wires the Settings E2EE pairing card & endpoints.
    let (st_html, html_body) =
        http_request(ui_addr, "GET", &format!("/?token={ui_token}"), None, None);
    assert_eq!(st_html, 200);
    assert!(html_body.contains("手机与鸿蒙跨端配对（E2EE）"));
    assert!(html_body.contains("默认零监听 · 仅按需开启"));
    assert!(html_body.contains("监听中 · X25519 + ChaCha20"));
    assert!(html_body.contains("允许局域网扫码（0.0.0.0）"));
    assert!(html_body.contains("开启扫码配对"));
    assert!(html_body.contains("停止监听"));
    assert!(html_body.contains("/api/pair/start"));
    assert!(html_body.contains("/api/pair/stop"));

    // 2. Unauthorized & invalid requests fail closed.
    let (st_unauth_start, _) = http_request(ui_addr, "POST", "/api/pair/start", None, Some("{}"));
    assert_eq!(st_unauth_start, 401);
    let (st_unauth_stop, _) = http_request(ui_addr, "POST", "/api/pair/stop", None, Some("{}"));
    assert_eq!(st_unauth_stop, 401);
    let (st_bad_json, _) = http_request(
        ui_addr,
        "POST",
        "/api/pair/start",
        Some(ui_token),
        Some("{not-json"),
    );
    assert_eq!(st_bad_json, 400);
    let (st_bad_bind, _) = http_request(
        ui_addr,
        "POST",
        "/api/pair/start",
        Some(ui_token),
        Some(r#"{"bind":"not-an-addr"}"#),
    );
    assert_eq!(st_bad_bind, 400);

    // 3. Default state: zero mobile listening ports before opt-in.
    let (st_state0, state0_raw) = http_request(ui_addr, "GET", "/api/state", Some(ui_token), None);
    assert_eq!(st_state0, 200);
    let state0: Value = serde_json::from_str(&state0_raw).unwrap();
    assert_eq!(
        state0["daemon"]["mobile_listener"]["listening"],
        json!(false)
    );

    // 4. Start pairing with default body -> safe 127.0.0.1 ephemeral bind + valid SVG QR + URI.
    let (st_start, start_raw) = http_request(
        ui_addr,
        "POST",
        "/api/pair/start",
        Some(ui_token),
        Some("{}"),
    );
    assert_eq!(st_start, 200, "POST /api/pair/start failed: {start_raw}");
    let start_json: Value = serde_json::from_str(&start_raw).unwrap();
    assert_eq!(start_json["ok"], json!(true));
    assert_eq!(start_json["active"], json!(true));

    let uri = start_json["uri"].as_str().expect("uri string");
    let code = start_json["code"].as_str().expect("code string");
    let bind_addr = start_json["bind_addr"].as_str().expect("bind_addr string");
    let expires_at_ms = start_json["expires_at_ms"].as_u64().expect("expires_at_ms");
    let qr_svg = start_json["qr_svg"].as_str().expect("qr_svg string");

    assert!(uri.starts_with("emo-pair://v1?"), "unexpected uri: {uri}");
    assert!(uri.contains(&format!("&code={code}")), "uri missing code");
    assert_eq!(code.len(), 32, "expected 128-bit hex pairing code");
    assert!(
        bind_addr.starts_with("127.0.0.1:"),
        "default bind must be loopback 127.0.0.1:*, got {bind_addr}"
    );
    assert!(expires_at_ms > 0);
    assert!(
        qr_svg.starts_with("<svg ") && qr_svg.ends_with("</svg>") && qr_svg.contains("<path d=\""),
        "invalid SVG QR payload: {qr_svg}"
    );

    // Confirm listener is live via `/api/state` and real TCP connect.
    let (st_state1, state1_raw) = http_request(ui_addr, "GET", "/api/state", Some(ui_token), None);
    assert_eq!(st_state1, 200);
    let state1: Value = serde_json::from_str(&state1_raw).unwrap();
    assert_eq!(
        state1["daemon"]["mobile_listener"]["listening"],
        json!(true)
    );
    assert_eq!(
        state1["daemon"]["mobile_listener"]["bound_addr"],
        json!(bind_addr)
    );
    assert!(
        TcpStream::connect(bind_addr).is_ok(),
        "ephemeral E2EE listener should accept connections at {bind_addr}"
    );

    // 5. Stop pairing -> tears down listener cleanly.
    let (st_stop, stop_raw) = http_request(
        ui_addr,
        "POST",
        "/api/pair/stop",
        Some(ui_token),
        Some("{}"),
    );
    assert_eq!(st_stop, 200, "POST /api/pair/stop failed: {stop_raw}");
    let stop_json: Value = serde_json::from_str(&stop_raw).unwrap();
    assert_eq!(stop_json["ok"], json!(true));
    assert_eq!(stop_json["active"], json!(false));
    assert_eq!(stop_json["stopped"], json!(true));

    let (st_state2, state2_raw) = http_request(ui_addr, "GET", "/api/state", Some(ui_token), None);
    assert_eq!(st_state2, 200);
    let state2: Value = serde_json::from_str(&state2_raw).unwrap();
    assert_eq!(
        state2["daemon"]["mobile_listener"]["listening"],
        json!(false)
    );
    assert!(
        TcpStream::connect(bind_addr).is_err(),
        "stopped listener must no longer accept connections at {bind_addr}"
    );

    drop(_ui_guard);
    let (ok, stopped, _) = run_emo(&emo_bin, &emo_home, &["daemon", "stop"], None);
    assert!(ok, "daemon stop failed: {stopped}");

    // 6. Zero disk persistence of pairing code, URI, or ephemeral secrets anywhere in EMO_HOME.
    scan_dir_for_canaries(&emo_home, &[code, uri, "emo-pair://v1?"]);
}

#[test]
fn settings_plugins_disabled_by_default_one_click_toggle_and_enable_all() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);
    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");

    // 1. Install two plugins WITHOUT enabling them (disabled-by-default out-of-the-box state).
    let pkg_one = temp_root.path().join("pkg-alpha");
    let pkg_two = temp_root.path().join("pkg-beta");
    package_channel_with_dotted_actions(&plugin_bin, &pkg_one, "alpha-ch", "Alpha 渠道");
    package_channel_with_dotted_actions(&plugin_bin, &pkg_two, "beta-ch", "Beta 渠道");

    // Add `auth_qr` capability to alpha-ch manifest so we also verify auth metadata propagation.
    let alpha_manifest_path = pkg_one.join("plugin.json");
    let mut alpha_manifest: Value =
        serde_json::from_slice(&fs::read(&alpha_manifest_path).unwrap()).unwrap();
    alpha_manifest["capabilities"]
        .as_array_mut()
        .unwrap()
        .push(json!("auth_qr"));
    fs::write(
        &alpha_manifest_path,
        serde_json::to_vec_pretty(&alpha_manifest).unwrap(),
    )
    .unwrap();

    let (ok, inst1, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "install", pkg_one.to_str().unwrap()],
        None,
    );
    assert!(ok, "install alpha-ch failed: {inst1}");
    let (ok, inst2, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "install", pkg_two.to_str().unwrap()],
        None,
    );
    assert!(ok, "install beta-ch failed: {inst2}");

    let (ok, started, stderr) = run_emo(&emo_bin, &emo_home, &["daemon", "start"], None);
    assert!(ok, "daemon start failed: {started} {stderr}");

    // Launch `emo ui --port 0` and read the token-gated URL.
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emo ui");
    let mut ui_out = BufReader::new(ui_child.stdout.take().unwrap());
    let mut url_line = String::new();
    ui_out.read_line(&mut url_line).unwrap();
    let _ui_guard = ChildGuard(ui_child);
    let url = url_line.trim();
    let (base, token_part) = url.split_once("?token=").expect("ui url has token");
    let ui_addr = base.strip_prefix("http://").unwrap().trim_end_matches('/');
    let ui_token = token_part.trim();

    // 2. Unauthorized plugin endpoints must fail closed with 401.
    for (method, path) in [
        ("GET", "/api/plugins"),
        ("GET", "/api/status"),
        ("POST", "/api/plugins/enable-all"),
        ("POST", "/api/plugins/enable"),
        ("POST", "/api/plugins/disable"),
        ("POST", "/api/plugins/alpha-ch/enable"),
        ("POST", "/api/plugins/alpha-ch/disable"),
    ] {
        let (st, _) = http_request(ui_addr, method, path, None, Some("{}"));
        assert_eq!(st, 401, "{method} {path} without token must return 401");
    }

    // 3. Embedded HTML wires out-of-the-box toggle UX cleanly & channel-agnostically.
    let (st_html, html_body) =
        http_request(ui_addr, "GET", &format!("/?token={ui_token}"), None, None);
    assert_eq!(st_html, 200);
    assert!(html_body.contains("一键启用全部已装渠道"));
    assert!(html_body.contains("连接 / 配对"));
    assert!(html_body.contains("已连接"));
    assert!(html_body.contains("连接中"));
    assert!(html_body.contains("未启用"));
    assert!(html_body.contains("/api/plugins/enable-all"));
    assert!(html_body.contains("data-plugin-switch"));
    assert!(html_body.contains("data-plugin-toggle"));
    assert!(html_body.contains("data-plugin-auth"));

    // 4. GET /api/status succeeds and GET /api/plugins lists BOTH disabled-by-default plugins!
    let (st_status, status_raw) = http_request(ui_addr, "GET", "/api/status", Some(ui_token), None);
    assert_eq!(st_status, 200, "GET /api/status failed: {status_raw}");
    let status_json: Value = serde_json::from_str(&status_raw).unwrap();
    assert_eq!(status_json["running"], json!(true));

    let (st_p0, p0_raw) = http_request(ui_addr, "GET", "/api/plugins", Some(ui_token), None);
    assert_eq!(st_p0, 200, "GET /api/plugins failed: {p0_raw}");
    let p0_json: Value = serde_json::from_str(&p0_raw).unwrap();
    let p0_list = p0_json["plugins"].as_array().unwrap();
    assert_eq!(p0_list.len(), 2, "both installed plugins must be listed");
    for p in p0_list {
        assert_eq!(
            p["enabled"],
            json!(false),
            "freshly installed plugin must start disabled-by-default: {p}"
        );
        assert_eq!(p["connected"], json!(false));
    }

    // 5. Toggle alpha-ch ON via POST /api/plugins/alpha-ch/enable -> verify enabled & connected.
    let (st_en, en_raw) = http_request(
        ui_addr,
        "POST",
        "/api/plugins/alpha-ch/enable",
        Some(ui_token),
        Some("{}"),
    );
    assert_eq!(st_en, 200, "enable alpha-ch failed: {en_raw}");

    let (st_p1, p1_raw) = http_request(ui_addr, "GET", "/api/plugins", Some(ui_token), None);
    assert_eq!(st_p1, 200);
    let p1_json: Value = serde_json::from_str(&p1_raw).unwrap();
    let p1_list = p1_json["plugins"].as_array().unwrap();
    let alpha1 = p1_list.iter().find(|p| p["id"] == "alpha-ch").unwrap();
    let beta1 = p1_list.iter().find(|p| p["id"] == "beta-ch").unwrap();
    assert_eq!(alpha1["enabled"], json!(true));
    assert_eq!(alpha1["connected"], json!(true));
    assert!(
        alpha1["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "auth_qr")
    );
    assert_eq!(beta1["enabled"], json!(false));

    // Stage an in-memory outbound message on enabled alpha-ch to verify zero disk body persistence.
    const TOGGLE_BODY_CANARY: &str = "SPRINT4_PLUGIN_TOGGLE_CANARY_998877";
    let (st_prep, prep_raw) = http_request(
        ui_addr,
        "POST",
        "/api/messages/prepare",
        Some(ui_token),
        Some(
            &json!({
                "channel": "alpha-ch",
                "target": "demo_peer",
                "text": TOGGLE_BODY_CANARY
            })
            .to_string(),
        ),
    );
    assert_eq!(
        st_prep, 200,
        "prepare_send on enabled plugin failed: {prep_raw}"
    );

    // 6. Toggle alpha-ch back OFF via POST /api/plugins/alpha-ch/disable -> verify disabled.
    let (st_dis, dis_raw) = http_request(
        ui_addr,
        "POST",
        "/api/plugins/alpha-ch/disable",
        Some(ui_token),
        Some("{}"),
    );
    assert_eq!(st_dis, 200, "disable alpha-ch failed: {dis_raw}");

    let (st_p2, p2_raw) = http_request(ui_addr, "GET", "/api/plugins", Some(ui_token), None);
    assert_eq!(st_p2, 200);
    let p2_json: Value = serde_json::from_str(&p2_raw).unwrap();
    let alpha2 = p2_json["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "alpha-ch")
        .unwrap();
    assert_eq!(alpha2["enabled"], json!(false));
    assert_eq!(alpha2["connected"], json!(false));

    // 7. One-click enable ALL via POST /api/plugins/enable-all -> enables both alpha-ch and beta-ch cleanly!
    let (st_all, all_raw) = http_request(
        ui_addr,
        "POST",
        "/api/plugins/enable-all",
        Some(ui_token),
        Some("{}"),
    );
    assert_eq!(
        st_all, 200,
        "POST /api/plugins/enable-all failed: {all_raw}"
    );
    let all_json: Value = serde_json::from_str(&all_raw).unwrap();
    assert_eq!(all_json["ok"], json!(true));
    assert_eq!(all_json["errors"].as_array().unwrap().len(), 0);
    assert_eq!(all_json["enabled"].as_array().unwrap().len(), 2);
    for p in all_json["plugins"].as_array().unwrap() {
        assert_eq!(
            p["enabled"],
            json!(true),
            "all plugins must be enabled: {p}"
        );
        assert_eq!(
            p["connected"],
            json!(true),
            "loopback plugins must connect: {p}"
        );
    }

    // 8. Also verify JSON-body POST /api/plugins/disable & POST /api/plugins/enable forms.
    let (st_bdis, bdis_raw) = http_request(
        ui_addr,
        "POST",
        "/api/plugins/disable",
        Some(ui_token),
        Some(r#"{"plugin_id":"beta-ch"}"#),
    );
    assert_eq!(st_bdis, 200, "POST /api/plugins/disable failed: {bdis_raw}");
    let (st_ben, ben_raw) = http_request(
        ui_addr,
        "POST",
        "/api/plugins/enable",
        Some(ui_token),
        Some(r#"{"plugin_id":"beta-ch"}"#),
    );
    assert_eq!(st_ben, 200, "POST /api/plugins/enable failed: {ben_raw}");

    let (st_p3, p3_raw) = http_request(ui_addr, "GET", "/api/plugins", Some(ui_token), None);
    assert_eq!(st_p3, 200);
    let p3_json: Value = serde_json::from_str(&p3_raw).unwrap();
    let beta3 = p3_json["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "beta-ch")
        .unwrap();
    assert_eq!(beta3["enabled"], json!(true));
    assert_eq!(beta3["connected"], json!(true));

    drop(_ui_guard);
    let (ok, stopped, _) = run_emo(&emo_bin, &emo_home, &["daemon", "stop"], None);
    assert!(ok, "daemon stop failed: {stopped}");

    // 9. ZERO message bodies anywhere in EMO_HOME!
    assert!(emo_home.join("facts.db").is_file());
    scan_dir_for_canaries(&emo_home, &[TOGGLE_BODY_CANARY]);
}

#[test]
fn e2e_live_conversations_messages_exe_sha256_and_permissions_api() {
    const LIVE_CANARY: &str = "LIVE_UNCURATED_MSG_CANARY_98765";

    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);

    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");

    let pkg_dir = temp_root.path().join("pkg-live");
    package_channel_with_dotted_actions(&plugin_bin, &pkg_dir, "live-ch", "实时渠道");
    let (ok, inst, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "install", pkg_dir.to_str().unwrap()],
        None,
    );
    assert!(ok, "plugin install failed: {inst}");

    let lb_sock = temp_root.path().join("live-ch.ctl.sock");
    let (ok, set_sec, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "connect",
            "live-ch",
            "--set",
            &format!("EMO_LOOPBACK_CONTROL_SOCK={}", lb_sock.display()),
        ],
        None,
    );
    assert!(ok, "connect live-ch failed: {set_sec}");

    // Start daemon cleanly and verify exe_sha256 + daemon.meta exist.
    let (ok, started, stderr) = run_emo(&emo_bin, &emo_home, &["daemon", "start"], None);
    assert!(ok, "daemon start failed: {started} {stderr}");
    let exe_sha = started["exe_sha256"]
        .as_str()
        .expect("daemon start must report exe_sha256");
    assert_eq!(exe_sha.len(), 64, "exe_sha256 must be 64 hex chars");
    let meta_path = emo_home.join("run").join("daemon.meta");
    assert!(meta_path.is_file(), "daemon.meta must be written on start");
    let meta_json: Value = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(meta_json["exe_sha256"].as_str(), Some(exe_sha));

    // Re-running daemon start with matching binary is idempotent (upgraded == false).
    let (ok, second, _) = run_emo(&emo_bin, &emo_home, &["daemon", "start"], None);
    assert!(ok);
    assert_eq!(second["already_running"], json!(true));
    assert_eq!(second["upgraded"], json!(false));

    // Wait for loopback control socket and seed an UNCURATED live conversation + history (roster stays EMPTY!).
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !lb_sock.exists() && std::time::Instant::now() < wait_deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(lb_sock.exists(), "loopback control socket did not appear");

    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        let ctl_send = |cmd: Value| {
            let mut s = UnixStream::connect(&lb_sock).expect("connect loopback ctl");
            let mut bytes = serde_json::to_vec(&cmd).unwrap();
            bytes.push(b'\n');
            s.write_all(&bytes).unwrap();
            s.flush().unwrap();
            let mut line = String::new();
            BufReader::new(s).read_line(&mut line).unwrap();
            let resp: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(resp["ok"], json!(true), "ctl failed: {resp}");
        };
        ctl_send(json!({
            "cmd": "seed_conversation",
            "conversation_id": "room_live_1",
            "title": "Live Product Room",
            "kind": "group",
            "unread_count": 2
        }));
        ctl_send(json!({
            "cmd": "seed_history",
            "conversation_id": "room_live_1",
            "text": LIVE_CANARY
        }));
    }

    // Spawn emo ui.
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emo ui");
    let mut ui_out = BufReader::new(ui_child.stdout.take().unwrap());
    let mut url_line = String::new();
    ui_out.read_line(&mut url_line).unwrap();
    let _ui_guard = ChildGuard(ui_child);
    let trimmed = url_line.trim();
    let (base, query) = trimmed.split_once("?token=").unwrap();
    let ui_addr = base.trim_start_matches("http://").trim_end_matches('/');
    let ui_token = query.trim();

    // 1. GET /api/status includes exe_sha256 (and macos_permissions on macOS).
    let (st, status_raw) = http_request(ui_addr, "GET", "/api/status", Some(ui_token), None);
    assert_eq!(st, 200, "GET /api/status failed: {status_raw}");
    let status_json: Value = serde_json::from_str(&status_raw).unwrap();
    assert_eq!(status_json["exe_sha256"].as_str(), Some(exe_sha));
    #[cfg(target_os = "macos")]
    {
        assert!(status_json["macos_permissions"]["screen_recording"].is_boolean());
        assert!(status_json["macos_permissions"]["accessibility"].is_boolean());
    }

    // 2. GET /api/roster is EMPTY; default opt-in scope returns 0 unscoped conversations until opted in.
    let (st_r, roster_raw) = http_request(ui_addr, "GET", "/api/roster", Some(ui_token), None);
    assert_eq!(st_r, 200);
    let roster_json: Value = serde_json::from_str(&roster_raw).unwrap();
    assert_eq!(roster_json["roster"].as_array().unwrap().len(), 0);

    let (st_c0, conv0_raw) =
        http_request(ui_addr, "GET", "/api/conversations", Some(ui_token), None);
    assert_eq!(st_c0, 200, "GET /api/conversations failed: {conv0_raw}");
    let conv0_json: Value = serde_json::from_str(&conv0_raw).unwrap();
    assert_eq!(
        conv0_json["conversations"].as_array().unwrap().len(),
        0,
        "default opt-in scope must not auto-dump unscoped conversations: {conv0_raw}"
    );

    let (st_sc, sc_raw) = http_request(
        ui_addr,
        "PUT",
        "/api/conversation-scope",
        Some(ui_token),
        Some(r#"{"channel":"live-ch","mode":"all"}"#),
    );
    assert_eq!(st_sc, 200, "PUT /api/conversation-scope failed: {sc_raw}");

    let (st_c, conv_raw) = http_request(ui_addr, "GET", "/api/conversations", Some(ui_token), None);
    assert_eq!(st_c, 200, "GET /api/conversations failed: {conv_raw}");
    let conv_json: Value = serde_json::from_str(&conv_raw).unwrap();
    let convs = conv_json["conversations"].as_array().unwrap();
    assert!(
        !convs.is_empty(),
        "GET /api/conversations must surface live conversations when channel opted into all even with empty roster: {conv_raw}"
    );
    let first_conv_id = convs[0]["conversation_id"].as_str().unwrap();

    // 3. GET /api/messages fetches live messages cleanly.
    let (st_m, msg_raw) = http_request(
        ui_addr,
        "GET",
        &format!("/api/messages?channel=live-ch&conversation_id={first_conv_id}&limit=20"),
        Some(ui_token),
        None,
    );
    assert_eq!(st_m, 200, "GET /api/messages failed: {msg_raw}");
    let msg_json: Value = serde_json::from_str(&msg_raw).unwrap();
    let msgs = msg_json["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1, "expected seeded live message: {msg_raw}");
    assert_eq!(msgs[0]["text"].as_str(), Some(LIVE_CANARY));

    // 4. POST /api/permissions/open rejects invalid kind with 400.
    let (st_bad_perm, _) = http_request(
        ui_addr,
        "POST",
        "/api/permissions/open",
        Some(ui_token),
        Some(r#"{"kind":"invalid_kind"}"#),
    );
    assert_eq!(st_bad_perm, 400);

    // 5. Verify embedded UI HTML wires /api/conversations, /api/messages, 已纳入, permission notice,
    //    5-category macOS System Settings IA, native TCC bridge, locate precision, & classifyPluginDetail.
    let (st_html, html_body) = http_request(ui_addr, "GET", "/", Some(ui_token), None);
    assert_eq!(st_html, 200);
    assert!(html_body.contains("/api/conversations"));
    assert!(html_body.contains("/api/messages"));
    assert!(html_body.contains("已纳入"));
    assert!(html_body.contains("授予屏幕录制权限以读取微信 / 钉钉 / Slack 桌面会话"));
    assert!(html_body.contains("/api/permissions/open"));
    assert!(html_body.contains("classifyPluginDetail"));
    assert!(html_body.contains("data-settings-nav"));
    assert!(html_body.contains("data-settings-section"));
    assert!(html_body.contains("通用与权限"));
    assert!(html_body.contains("渠道连接"));
    assert!(html_body.contains("默认 AI 接管"));
    assert!(html_body.contains("跨端配对"));
    assert!(html_body.contains("系统与隐私"));
    assert!(html_body.contains("requestScreenRecording"));
    assert!(html_body.contains("requestAccessibility"));
    assert!(html_body.contains("checkPermissions"));
    assert!(html_body.contains("relaunchApp"));
    assert!(html_body.contains("重启 emo 生效"));
    assert!(html_body.contains("window_fallback"));
    assert!(html_body.contains("已精准定位并高亮"));
    assert!(html_body.contains("--list-pane-width: 312px;"));
    assert!(html_body.contains("--list-pane-width: 252px;"));
    assert!(
        html_body
            .contains("grid-template-columns: 68px var(--eff-list-pane-width) minmax(0, 1fr);")
    );
    assert!(html_body.contains("id=\"paneResizer\""));
    assert!(html_body.contains("initPaneResizer"));

    drop(_ui_guard);
    let (ok, stopped, _) = run_emo(&emo_bin, &emo_home, &["daemon", "stop"], None);
    assert!(ok, "daemon stop failed: {stopped}");
    assert!(
        !meta_path.exists(),
        "daemon.meta must be removed on clean stop"
    );

    // ZERO message bodies anywhere on disk!
    scan_dir_for_canaries(&emo_home, &[LIVE_CANARY]);
}

#[test]
fn e2e_avatars_and_group_owner_plumbing_is_strictly_in_memory() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);

    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");
    let lb_sock = temp_root.path().join("avatar-ctl.sock");

    let pkg_dir = temp_root.path().join("pkg-av");
    fs::create_dir_all(pkg_dir.join("bin")).unwrap();
    fs::copy(&plugin_bin, pkg_dir.join("bin/emo-plugin-av-ch")).unwrap();
    let manifest = json!({
        "manifest_version": 1,
        "id": "av-ch",
        "channel_id": "av-ch",
        "display_name": "飞书",
        "version": "0.2.0",
        "protocol_version": 1,
        "entrypoint": "bin/emo-plugin-av-ch",
        "capabilities": [
            "receive_text",
            "send_text",
            "list_conversations",
            "list_contacts",
            "fetch_messages"
        ],
        "optional_env": ["EMO_LOOPBACK_CONTROL_SOCK"]
    });
    fs::write(
        pkg_dir.join("plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let (ok, inst, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["plugin", "install", pkg_dir.to_str().unwrap()],
        None,
    );
    assert!(ok, "plugin install failed: {inst}");
    let (ok, set_sec, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "connect",
            "av-ch",
            "--set",
            &format!("EMO_LOOPBACK_CONTROL_SOCK={}", lb_sock.display()),
        ],
        None,
    );
    assert!(ok, "connect av-ch failed: {set_sec}");

    let (ok, started, stderr) = run_emo(&emo_bin, &emo_home, &["daemon", "start"], None);
    assert!(ok, "daemon start failed: {started} {stderr}");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !lb_sock.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(lb_sock.exists(), "loopback control socket did not appear");

    // 1x1 PNG + safe SVG data URIs with recognizable base64 substrings to verify zero-disk persistence
    const GROUP_AVATAR: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    const OWNER_AVATAR: &str = "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCA2NCA2NCI+PGNpcmNsZSBjeD0iMzIiIGN5PSIzMiIgcj0iMzAiIGZpbGw9IiMzMzcwZmYiLz48L3N2Zz4=";
    const CONTACT_AVATAR: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    const BAD_EXTERNAL_URL: &str = "https://evil.example.test/tracker.png";

    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        let ctl_send = |cmd: Value| {
            let mut s = UnixStream::connect(&lb_sock).expect("connect loopback ctl");
            let mut bytes = serde_json::to_vec(&cmd).unwrap();
            bytes.push(b'\n');
            s.write_all(&bytes).unwrap();
            s.flush().unwrap();
            let mut line = String::new();
            BufReader::new(s).read_line(&mut line).unwrap();
            let resp: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(resp["ok"], json!(true), "ctl failed: {resp}");
        };
        ctl_send(json!({
            "cmd": "seed_conversation",
            "conversation_id": "oc_grp_av_1",
            "title": "Design Guild",
            "kind": "group",
            "unread_count": 3,
            "avatar": GROUP_AVATAR,
            "owner_name": "Grace",
            "owner_avatar": OWNER_AVATAR
        }));
        ctl_send(json!({
            "cmd": "seed_conversation",
            "conversation_id": "oc_bad_url",
            "title": "Untrusted Avatar Chat",
            "kind": "direct",
            "avatar": BAD_EXTERNAL_URL
        }));
        ctl_send(json!({
            "cmd": "seed_contact",
            "contact_id": "ou_alice",
            "display_name": "Alice Chen",
            "kind": "friend",
            "handle": "alice@example.com",
            "avatar": CONTACT_AVATAR
        }));
    }

    // Pin the group in SQLite roster_facts (without avatar columns!)
    let (ok, pinned, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "roster",
            "add",
            "--channel",
            "av-ch",
            "--conversation",
            "oc_grp_av_1",
            "--title",
            "Design Guild",
            "--kind",
            "group",
        ],
        None,
    );
    assert!(ok, "roster add failed: {pinned}");

    // Spawn emo ui and verify /api/conversations, /api/contacts, /api/roster, and /api/state.
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emo ui");
    let mut ui_out = BufReader::new(ui_child.stdout.take().unwrap());
    let mut url_line = String::new();
    ui_out.read_line(&mut url_line).unwrap();
    let _ui_guard = ChildGuard(ui_child);
    let trimmed = url_line.trim();
    let (base, query) = trimmed.split_once("?token=").unwrap();
    let ui_addr = base.trim_start_matches("http://").trim_end_matches('/');
    let ui_token = query.trim();

    let (st, conv_raw) = http_request(
        ui_addr,
        "GET",
        "/api/conversations?include_unscoped=1",
        Some(ui_token),
        None,
    );
    assert_eq!(st, 200);
    let conv_json: Value = serde_json::from_str(&conv_raw).unwrap();
    let convs = conv_json["conversations"].as_array().unwrap();
    let grp = convs
        .iter()
        .find(|c| c["conversation_id"] == "oc_grp_av_1")
        .expect("seeded group conversation missing");
    assert_eq!(grp["avatar"].as_str(), Some(GROUP_AVATAR));
    assert_eq!(grp["owner_name"].as_str(), Some("Grace"));
    assert_eq!(grp["owner_avatar"].as_str(), Some(OWNER_AVATAR));

    // External URL MUST be stripped fail-closed!
    let bad = convs
        .iter()
        .find(|c| c["conversation_id"] == "oc_bad_url")
        .expect("seeded untrusted chat missing");
    assert!(
        bad.get("avatar").is_none() || bad["avatar"].is_null(),
        "external HTTP avatar URL must be rejected: {bad}"
    );

    let (st_ct, ct_raw) = http_request(
        ui_addr,
        "GET",
        "/api/contacts?include_unscoped=1",
        Some(ui_token),
        None,
    );
    assert_eq!(st_ct, 200);
    let ct_json: Value = serde_json::from_str(&ct_raw).unwrap();
    let alice = ct_json["contacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["contact_id"] == "ou_alice")
        .expect("seeded contact missing");
    assert_eq!(alice["avatar"].as_str(), Some(CONTACT_AVATAR));

    // Pinned roster entry MUST be enriched in RAM with avatar, owner_name, and owner_avatar!
    let (st_r, roster_raw) = http_request(ui_addr, "GET", "/api/roster", Some(ui_token), None);
    assert_eq!(st_r, 200);
    let roster_json: Value = serde_json::from_str(&roster_raw).unwrap();
    let r_grp = roster_json["roster"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["conversation_id"] == "oc_grp_av_1")
        .expect("pinned group missing in /api/roster");
    assert_eq!(r_grp["avatar"].as_str(), Some(GROUP_AVATAR));
    assert_eq!(r_grp["owner_name"].as_str(), Some("Grace"));
    assert_eq!(r_grp["owner_avatar"].as_str(), Some(OWNER_AVATAR));

    // /api/state MUST carry all three enriched arrays cleanly.
    let (st_s, state_raw) = http_request(ui_addr, "GET", "/api/state", Some(ui_token), None);
    assert_eq!(st_s, 200);
    let state_json: Value = serde_json::from_str(&state_raw).unwrap();
    let s_roster = state_json["roster"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["conversation_id"] == "oc_grp_av_1")
        .unwrap();
    assert_eq!(s_roster["avatar"].as_str(), Some(GROUP_AVATAR));
    assert_eq!(s_roster["owner_avatar"].as_str(), Some(OWNER_AVATAR));

    // UI HTML carries safe avatar & group owner rendering hooks.
    let (st_html, html_body) = http_request(ui_addr, "GET", "/", Some(ui_token), None);
    assert_eq!(st_html, 200);
    assert!(html_body.contains("isSafeAvatarDataUri"));
    assert!(html_body.contains("avatar-img"));
    assert!(html_body.contains("makeOwnerInline"));
    assert!(html_body.contains("owner-av"));

    drop(_ui_guard);
    let (ok, stopped, _) = run_emo(&emo_bin, &emo_home, &["daemon", "stop"], None);
    assert!(ok, "daemon stop failed: {stopped}");

    // HARD INVARIANT: ZERO avatar data URI bytes persisted anywhere under $EMO_HOME!
    scan_dir_for_canaries(
        &emo_home,
        &[
            GROUP_AVATAR,
            OWNER_AVATAR,
            CONTACT_AVATAR,
            "iVBORw0KGgo",
            "PHN2ZyB4bWxucz",
        ],
    );
}
