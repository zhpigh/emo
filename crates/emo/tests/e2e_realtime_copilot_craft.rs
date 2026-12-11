#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const AI_DRAFT_CANARY_CTX: &str = "AI_COPILOT_ZERO_DISK_CANARY_CONTEXT_987654";
const AI_DRAFT_CANARY_INST: &str = "AI_COPILOT_ZERO_DISK_CANARY_INSTRUCTION_456789";
const SSE_BODY_CANARY: &str = "SSE_NO_BODY_LEAK_CANARY_TEXT_321654";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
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

fn run_emo(emo_bin: &Path, emo_home: &Path, args: &[&str]) -> (bool, Value, String) {
    let output = Command::new(emo_bin)
        .args(args)
        .env("EMO_HOME", emo_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run emo");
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
) -> (u16, String, String) {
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
    (status, head.to_string(), resp_body.to_string())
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

#[test]
fn e2e_sse_events_ai_draft_zero_disk_and_ui_craft_invariants() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);

    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");

    // Install a loopback channel plugin cleanly.
    let pkg_dir = temp_root.path().join("pkg-craft");
    fs::create_dir_all(pkg_dir.join("bin")).unwrap();
    fs::copy(&plugin_bin, pkg_dir.join("bin/emo-plugin-craft-ch")).unwrap();
    let manifest = json!({
        "manifest_version": 1,
        "id": "craft-ch",
        "channel_id": "craft-ch",
        "display_name": "Craft Channel",
        "version": "0.3.0",
        "protocol_version": 1,
        "entrypoint": "bin/emo-plugin-craft-ch",
        "capabilities": [
            "receive_text",
            "send_text",
            "list_conversations",
            "list_contacts",
            "fetch_messages"
        ]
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
    );
    assert!(ok, "plugin install failed: {inst}");

    let (ok, started, stderr) = run_emo(&emo_bin, &emo_home, &["daemon", "start"]);
    assert!(ok, "daemon start failed: {started} {stderr}");

    // Spawn emo ui on ephemeral loopback port.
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

    // 1. GET /api/events requires valid per-start token (fail closed with 401).
    let (st_unauth, _, _) = http_request(ui_addr, "GET", "/api/events", None, None);
    assert_eq!(st_unauth, 401, "SSE must require token authentication");

    // 2. GET /api/events streams text/event-stream headers, initial `connected` frame,
    //    and live push events when state mutates — WITHOUT leaking message body text!
    let mut sse_stream = TcpStream::connect(ui_addr).expect("connect SSE");
    sse_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set SSE timeout");
    let sse_req = format!(
        "GET /api/events?token={ui_token} HTTP/1.1\r\nHost: {ui_addr}\r\nAccept: text/event-stream\r\n\r\n"
    );
    sse_stream.write_all(sse_req.as_bytes()).unwrap();
    sse_stream.flush().unwrap();

    let mut sse_reader = BufReader::new(sse_stream);
    let mut header_lines = String::new();
    loop {
        let mut line = String::new();
        let n = sse_reader.read_line(&mut line).expect("read SSE header");
        assert!(n > 0, "unexpected EOF reading SSE headers");
        header_lines.push_str(&line);
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    assert!(
        header_lines.contains("200 OK"),
        "expected 200 OK SSE header: {header_lines}"
    );
    assert!(
        header_lines
            .to_ascii_lowercase()
            .contains("content-type: text/event-stream"),
        "expected text/event-stream content type: {header_lines}"
    );

    // Read initial `event: connected` frame.
    let mut initial_frame = String::new();
    for _ in 0..4 {
        let mut line = String::new();
        sse_reader.read_line(&mut line).expect("read connected SSE");
        initial_frame.push_str(&line);
        if line == "\n" || line == "\r\n" {
            break;
        }
    }
    assert!(
        initial_frame.contains("event: connected"),
        "expected initial connected frame, got: {initial_frame}"
    );

    // Trigger a live mutation on a concurrent HTTP connection (proving SSE never blocks /api/*!).
    let prep_body = json!({
        "channel": "craft-ch",
        "target": "conv_sse_1",
        "text": SSE_BODY_CANARY
    })
    .to_string();
    let (st_prep, _, prep_raw) = http_request(
        ui_addr,
        "POST",
        "/api/messages/prepare",
        Some(ui_token),
        Some(&prep_body),
    );
    assert_eq!(st_prep, 200, "prepare send failed: {prep_raw}");

    // Verify SSE receives `approvals_updated` or `messages_updated` promptly and contains ZERO body text.
    let mut pushed = String::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let mut line = String::new();
        match sse_reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                pushed.push_str(&line);
                if (pushed.contains("event: approvals_updated")
                    || pushed.contains("event: messages_updated"))
                    && pushed.ends_with("\n\n")
                {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    assert!(
        pushed.contains("event: approvals_updated") || pushed.contains("event: messages_updated"),
        "expected live SSE push frame after mutation, got: {pushed}"
    );
    assert!(
        !pushed.contains(SSE_BODY_CANARY),
        "SSE stream must NEVER emit message body text: {pushed}"
    );
    // Cleanly drop SSE client connection.
    drop(sse_reader);

    // 3. POST /api/ai/draft validates inputs and returns structured draft / summary / handoff
    //    strictly in RAM without writing context or draft text to disk.
    let (st_bad, _, _) = http_request(
        ui_addr,
        "POST",
        "/api/ai/draft",
        Some(ui_token),
        Some(r#"{"channel":""}"#),
    );
    assert_eq!(st_bad, 400);

    let draft_req = json!({
        "channel": "craft-ch",
        "conversation_id": "conv_sse_1",
        "harness_id": "emo/char · Antigravity",
        "instruction": AI_DRAFT_CANARY_INST,
        "mode": "draft",
        "context_messages": [
            { "sender": "Alice", "text": AI_DRAFT_CANARY_CTX, "timestamp_ms": 1730000000000_u64 }
        ]
    })
    .to_string();
    let (st_draft, _, draft_raw) = http_request(
        ui_addr,
        "POST",
        "/api/ai/draft",
        Some(ui_token),
        Some(&draft_req),
    );
    assert_eq!(st_draft, 200, "POST /api/ai/draft failed: {draft_raw}");
    let draft_json: Value = serde_json::from_str(&draft_raw).unwrap();
    assert_eq!(draft_json["ok"], json!(true));
    assert_eq!(
        draft_json["harness_name"].as_str(),
        Some("emo/char · Antigravity")
    );
    assert!(
        !draft_json["draft"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .is_empty(),
        "expected non-empty draft: {draft_raw}"
    );
    assert!(draft_json["status"].is_string());
    assert!(draft_json["note"].is_string());

    let sum_req = json!({
        "channel": "craft-ch",
        "conversation_id": "conv_sse_1",
        "harness_id": "emo/char · Antigravity",
        "instruction": "总结会话",
        "mode": "summarize",
        "context_messages": [
            { "sender": "Alice", "text": "明天 10 点评审", "timestamp_ms": 1730000000000_u64 },
            { "sender": "Bob", "text": "收到，我带性能报告", "timestamp_ms": 1730000060000_u64 }
        ]
    })
    .to_string();
    let (st_sum, _, sum_raw) = http_request(
        ui_addr,
        "POST",
        "/api/ai/draft",
        Some(ui_token),
        Some(&sum_req),
    );
    assert_eq!(st_sum, 200, "summarize failed: {sum_raw}");
    let sum_json: Value = serde_json::from_str(&sum_raw).unwrap();
    assert_eq!(sum_json["ok"], json!(true));
    assert!(
        sum_json["draft"]
            .as_str()
            .unwrap_or_default()
            .contains("最近 2 条内存消息")
    );

    let handoff_req = json!({
        "channel": "craft-ch",
        "conversation_id": "conv_sse_1",
        "harness_id": "ai-reviewer",
        "instruction": "移交此 AI 接管",
        "mode": "handoff"
    })
    .to_string();
    let (st_ho, _, ho_raw) = http_request(
        ui_addr,
        "POST",
        "/api/ai/draft",
        Some(ui_token),
        Some(&handoff_req),
    );
    assert_eq!(st_ho, 200, "handoff failed: {ho_raw}");
    let ho_json: Value = serde_json::from_str(&ho_raw).unwrap();
    assert_eq!(ho_json["status"], json!("handed_off"));

    // 4. Verify UI HTML structural & security regressions:
    //    - 68px rail + full-height hairline invariant preserved
    //    - SSE client, live unread rail badge, optimistic send & floating "新消息 ↓" pill
    //    - @AI popover, inline AI draft card, header takeover pill
    //    - ⌘K Command Palette modal & fuzzy search
    //    - XSS-safe rich text renderer (DOM-only textContent/createTextNode, zero innerHTML)
    let (st_html, _, html) = http_request(ui_addr, "GET", "/", Some(ui_token), None);
    assert_eq!(st_html, 200);

    // 68px rail invariant
    assert!(
        html.contains("grid-template-columns: 68px var(--eff-list-pane-width) minmax(0, 1fr);")
    );
    assert!(html.contains("width: 68px;"));
    assert!(html.contains("top: 0;"));

    // Row hover actions must stay flat & transparent (zero dark gradient/box-shadow smudge)
    let row_acts_start = html
        .find(".row-hover-acts {")
        .expect("row-hover-acts CSS present");
    let row_acts_end = html[row_acts_start..]
        .find(".chat-body {")
        .expect("end of row-hover-acts CSS");
    let row_acts_css = &html[row_acts_start..row_acts_start + row_acts_end];
    assert!(
        !row_acts_css.contains("linear-gradient"),
        "row-hover-acts must never paint a mismatched gradient backdrop"
    );
    assert!(
        row_acts_css.contains("background: transparent;"),
        "row-hover-acts and row-ghost-btn must blend transparently into selected/hover rows"
    );
    // Locate must ONLY fire from explicit locate buttons, NEVER avatar clicks
    assert!(!html.contains("data-locate-avatar"));
    assert!(!html.contains("attachLocateToAvatar"));
    assert!(html.contains("data-locate-btn"));

    // ZERO native <select> popups or browser alert/confirm/prompt dialogs anywhere in UI
    assert!(
        !html.contains("el(\"select\"")
            && !html.contains("createElement(\"select\"")
            && !html.contains("<select"),
        "all dropdowns must use the custom Apple frosted popover dropdown (zero native <select>)"
    );
    assert!(html.contains("id=\"appleMenuPortal\""));
    assert!(html.contains("function buildAppleDropdown("));
    assert!(
        !html.contains("window.alert(")
            && !html.contains("window.confirm(")
            && !html.contains("window.prompt(")
    );

    // SSE & live unread & optimistic send
    assert!(html.contains("new EventSource(\"/api/events?token=\""));
    assert!(html.contains("id=\"badgeChatsUnread\""));
    assert!(html.contains("id=\"newMsgPill\"") || html.contains("newMsgPill.id = \"newMsgPill\""));
    assert!(html.contains("新消息 ↓"));
    assert!(html.contains("sendOptimisticMessage"));
    assert!(html.contains("发送中…"));
    assert!(html.contains("重试"));

    // @AI Copilot & header takeover pill
    assert!(html.contains("atAiPop.id = \"atAiPopover\""));
    assert!(html.contains("composerAtAiBtn"));
    assert!(html.contains("data-ai-draft-card"));
    assert!(html.contains("data-takeover-pill"));
    assert!(html.contains("/api/ai/draft"));
    assert!(html.contains("起草回复"));
    assert!(html.contains("总结会话"));
    assert!(html.contains("移交此 AI 接管"));
    assert!(html.contains("填入输入框编辑"));
    assert!(html.contains("审批并发送"));

    // ⌘K Command Palette
    assert!(html.contains("id=\"cmdkBackdrop\""));
    assert!(html.contains("function openCommandPalette("));
    assert!(html.contains("function fuzzyScore("));

    // Quote bar, hover toolbar & XSS-safe rich text
    assert!(html.contains("data-quote-bar"));
    assert!(html.contains("data-bubble-toolbar"));
    assert!(html.contains("function renderRichMessageText("));
    assert!(html.contains("msg-code-block"));
    assert!(html.contains("msg-inline-code"));
    assert!(html.contains("rel = \"noopener noreferrer\""));

    // Ensure rich text functions NEVER use innerHTML on untrusted message bodies.
    let rich_start = html
        .find("function appendInlineRichNodes(")
        .expect("appendInlineRichNodes present");
    let rich_end = html[rich_start..]
        .find("// ---- Real-Time Server-Sent Events")
        .expect("end of rich text section");
    let rich_section = &html[rich_start..rich_start + rich_end];
    assert!(
        !rich_section.contains("innerHTML"),
        "rich message formatter must NEVER use innerHTML"
    );
    assert!(
        rich_section.contains("document.createTextNode"),
        "rich message formatter must escape plain text via createTextNode"
    );

    drop(_ui_guard);
    let (ok, stopped, _) = run_emo(&emo_bin, &emo_home, &["daemon", "stop"]);
    assert!(ok, "daemon stop failed: {stopped}");

    // 5. HARD ZERO-DISK INVARIANT: neither AI draft context/instruction nor SSE message body
    //    may exist anywhere inside emo_home (including facts.db and logs!).
    scan_dir_for_canaries(
        &emo_home,
        &[AI_DRAFT_CANARY_CTX, AI_DRAFT_CANARY_INST, SSE_BODY_CANARY],
    );
}
