#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use emo_store::FactStore;
use serde_json::{Value, json};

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

#[test]
fn e2e_per_channel_opt_in_contact_and_chat_scopes_dedup_and_drag_markup() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);

    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");
    let lb_sock = temp_root.path().join("lb-scope.sock");

    let pkg_dir = temp_root.path().join("pkg-scope");
    fs::create_dir_all(pkg_dir.join("bin")).unwrap();
    fs::copy(&plugin_bin, pkg_dir.join("bin/emo-plugin-scope-ch")).unwrap();
    let manifest = json!({
        "manifest_version": 1,
        "id": "scope-ch",
        "channel_id": "scope-ch",
        "display_name": "Scope Channel",
        "version": "0.3.1",
        "protocol_version": 1,
        "entrypoint": "bin/emo-plugin-scope-ch",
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

    let (ok, set_sec, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "connect",
            "scope-ch",
            "--set",
            &format!("EMO_LOOPBACK_CONTROL_SOCK={}", lb_sock.display()),
        ],
    );
    assert!(ok, "connect scope-ch failed: {set_sec}");

    let (ok, started, stderr) = run_emo(&emo_bin, &emo_home, &["daemon", "start"]);
    assert!(ok, "daemon start failed: {started} {stderr}");

    let deadline = Instant::now() + Duration::from_secs(5);
    while !lb_sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(lb_sock.exists(), "loopback control socket did not appear");

    const AVATAR_URI: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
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

    // Seed duplicated contacts & groups matching the real-world Feishu duplicate scenario!
    ctl_send(json!({
        "cmd": "seed_contact",
        "contact_id": "ou_chen_1",
        "display_name": "陈大我",
        "kind": "friend",
        "handle": "chen@corp.test",
        "avatar": AVATAR_URI
    }));
    ctl_send(json!({
        "cmd": "seed_contact",
        "contact_id": "ou_chen_2",
        "display_name": "陈大我",
        "kind": "friend"
    }));
    ctl_send(json!({
        "cmd": "seed_contact",
        "contact_id": "ou_gu_1",
        "display_name": "顾玮君",
        "kind": "friend"
    }));
    ctl_send(json!({
        "cmd": "seed_conversation",
        "conversation_id": "oc_dm_gu",
        "title": "顾玮君",
        "kind": "direct",
        "avatar": AVATAR_URI
    }));
    ctl_send(json!({
        "cmd": "seed_conversation",
        "conversation_id": "oc_grp_11_a",
        "title": "11",
        "kind": "group",
        "owner_name": "Frank"
    }));
    ctl_send(json!({
        "cmd": "seed_conversation",
        "conversation_id": "oc_grp_11_b",
        "title": "11",
        "kind": "group",
        "owner_name": "Frank",
        "avatar": AVATAR_URI
    }));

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

    // 1. Default opt-in scope MUST return 0 unscoped contacts AND 0 unscoped conversations!
    let (st_c0, c0_raw) = http_request(ui_addr, "GET", "/api/contacts", Some(ui_token), None);
    assert_eq!(st_c0, 200);
    let c0_json: Value = serde_json::from_str(&c0_raw).unwrap();
    assert_eq!(
        c0_json["contacts"].as_array().unwrap().len(),
        0,
        "default selected scope must not auto-dump contacts: {c0_json}"
    );

    let (st_v0, v0_raw) = http_request(ui_addr, "GET", "/api/conversations", Some(ui_token), None);
    assert_eq!(st_v0, 200);
    let v0_json: Value = serde_json::from_str(&v0_raw).unwrap();
    assert_eq!(
        v0_json["conversations"].as_array().unwrap().len(),
        0,
        "default selected scope must not auto-dump conversations: {v0_json}"
    );

    // /api/state MUST also start clean with 0 unscoped contacts/conversations + scope summaries.
    let (st_s0, s0_raw) = http_request(ui_addr, "GET", "/api/state", Some(ui_token), None);
    assert_eq!(st_s0, 200);
    let s0_json: Value = serde_json::from_str(&s0_raw).unwrap();
    assert!(s0_json["contacts"].as_array().unwrap().is_empty());
    assert!(s0_json["conversations"].as_array().unwrap().is_empty());
    assert!(
        s0_json["contact_scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["channel"] == "scope-ch" && s["mode"] == "selected")
    );
    assert!(
        s0_json["conversation_scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["channel"] == "scope-ch" && s["mode"] == "selected")
    );

    // 2. On-demand picker (`include_unscoped=1`) discovers live items strictly in RAM and deduplicates them!
    let (st_cu, cu_raw) = http_request(
        ui_addr,
        "GET",
        "/api/contacts?include_unscoped=1&channel=scope-ch",
        Some(ui_token),
        None,
    );
    assert_eq!(st_cu, 200);
    let cu_json: Value = serde_json::from_str(&cu_raw).unwrap();
    let live_contacts = cu_json["contacts"].as_array().unwrap();
    // 6 raw seeded entries (2x 陈大我, 2x 顾玮君, 2x 11) MUST collapse to exactly 3 deduplicated entries!
    assert_eq!(
        live_contacts.len(),
        3,
        "duplicates must be collapsed cleanly: {cu_json}"
    );
    let chen = live_contacts
        .iter()
        .find(|c| c["display_name"] == "陈大我")
        .expect("陈大我 missing");
    assert_eq!(chen["contact_id"], "ou_chen_1");
    assert_eq!(chen["avatar"], AVATAR_URI);
    assert_eq!(chen["selected"], json!(false));

    let grp11 = live_contacts
        .iter()
        .find(|c| c["display_name"] == "11")
        .expect("group 11 missing");
    assert_eq!(grp11["contact_id"], "oc_grp_11_b");
    assert_eq!(grp11["avatar"], AVATAR_URI);

    let (st_vu, vu_raw) = http_request(
        ui_addr,
        "GET",
        "/api/conversations?include_unscoped=1&channel=scope-ch",
        Some(ui_token),
        None,
    );
    assert_eq!(st_vu, 200);
    let vu_json: Value = serde_json::from_str(&vu_raw).unwrap();
    let live_convs = vu_json["conversations"].as_array().unwrap();
    assert_eq!(live_convs.len(), 3);
    assert_eq!(live_convs[0]["selected"], json!(false));

    // 3. PUT /api/contact-scope with mode="selected" + 1 ID returns ONLY that contact.
    let put_ct_sel = json!({
        "channel": "scope-ch",
        "mode": "selected",
        "selected_ids": ["ou_chen_1"]
    })
    .to_string();
    let (st_p1, p1_raw) = http_request(
        ui_addr,
        "PUT",
        "/api/contact-scope",
        Some(ui_token),
        Some(&put_ct_sel),
    );
    assert_eq!(st_p1, 200, "PUT /api/contact-scope failed: {p1_raw}");

    let (st_c1, c1_raw) = http_request(ui_addr, "GET", "/api/contacts", Some(ui_token), None);
    assert_eq!(st_c1, 200);
    let c1_json: Value = serde_json::from_str(&c1_raw).unwrap();
    let c1_arr = c1_json["contacts"].as_array().unwrap();
    assert_eq!(c1_arr.len(), 1);
    assert_eq!(c1_arr[0]["contact_id"], json!("ou_chen_1"));

    // 4. PUT /api/contact-scope with mode="all" returns all 3 deduplicated contacts/groups.
    let put_ct_all = json!({
        "channel": "scope-ch",
        "mode": "all"
    })
    .to_string();
    let (st_p2, _) = http_request(
        ui_addr,
        "PUT",
        "/api/contact-scope",
        Some(ui_token),
        Some(&put_ct_all),
    );
    assert_eq!(st_p2, 200);
    let (st_c2, c2_raw) = http_request(ui_addr, "GET", "/api/contacts", Some(ui_token), None);
    assert_eq!(st_c2, 200);
    let c2_json: Value = serde_json::from_str(&c2_raw).unwrap();
    assert_eq!(c2_json["contacts"].as_array().unwrap().len(), 3);

    // 5. PUT /api/conversation-scope with mode="selected" + 1 ID returns ONLY that chat; then mode="all" returns all 3.
    let put_cv_sel = json!({
        "channel": "scope-ch",
        "mode": "selected",
        "selected_ids": ["oc_grp_11_b"]
    })
    .to_string();
    let (st_pv1, pv1_raw) = http_request(
        ui_addr,
        "PUT",
        "/api/conversation-scope",
        Some(ui_token),
        Some(&put_cv_sel),
    );
    assert_eq!(st_pv1, 200, "PUT /api/conversation-scope failed: {pv1_raw}");
    let (st_v1, v1_raw) = http_request(ui_addr, "GET", "/api/conversations", Some(ui_token), None);
    assert_eq!(st_v1, 200);
    let v1_json: Value = serde_json::from_str(&v1_raw).unwrap();
    let v1_arr = v1_json["conversations"].as_array().unwrap();
    assert_eq!(v1_arr.len(), 1);
    assert_eq!(v1_arr[0]["conversation_id"], json!("oc_grp_11_b"));

    let put_cv_all = json!({
        "channel": "scope-ch",
        "mode": "all"
    })
    .to_string();
    let (st_pv2, _) = http_request(
        ui_addr,
        "PUT",
        "/api/conversation-scope",
        Some(ui_token),
        Some(&put_cv_all),
    );
    assert_eq!(st_pv2, 200);
    let (st_v2, v2_raw) = http_request(ui_addr, "GET", "/api/conversations", Some(ui_token), None);
    assert_eq!(st_v2, 200);
    let v2_json: Value = serde_json::from_str(&v2_raw).unwrap();
    assert_eq!(v2_json["conversations"].as_array().unwrap().len(), 3);

    // 5b. Incremental add_id / remove_id on /api/conversation-scope (Contacts -> 发消息 / 在 Chats 中显示 / 从 Chats 移出)
    let put_cv_empty = json!({
        "channel": "scope-ch",
        "mode": "selected",
        "selected_ids": []
    })
    .to_string();
    let (st_pe, _) = http_request(
        ui_addr,
        "PUT",
        "/api/conversation-scope",
        Some(ui_token),
        Some(&put_cv_empty),
    );
    assert_eq!(st_pe, 200);

    let add_one = json!({
        "channel": "scope-ch",
        "add_id": "oc_dm_gu"
    })
    .to_string();
    let (st_add, add_raw) = http_request(
        ui_addr,
        "PUT",
        "/api/conversation-scope",
        Some(ui_token),
        Some(&add_one),
    );
    assert_eq!(st_add, 200, "incremental add_id failed: {add_raw}");
    let (st_va, va_raw) = http_request(ui_addr, "GET", "/api/conversations", Some(ui_token), None);
    assert_eq!(st_va, 200);
    let va_json: Value = serde_json::from_str(&va_raw).unwrap();
    let va_arr = va_json["conversations"].as_array().unwrap();
    assert_eq!(va_arr.len(), 1);
    assert_eq!(va_arr[0]["conversation_id"], json!("oc_dm_gu"));

    let rem_one = json!({
        "channel": "scope-ch",
        "remove_id": "oc_dm_gu"
    })
    .to_string();
    let (st_rem, rem_raw) = http_request(
        ui_addr,
        "PUT",
        "/api/conversation-scope",
        Some(ui_token),
        Some(&rem_one),
    );
    assert_eq!(st_rem, 200, "incremental remove_id failed: {rem_raw}");
    let (st_vr, vr_raw) = http_request(ui_addr, "GET", "/api/conversations", Some(ui_token), None);
    assert_eq!(st_vr, 200);
    let vr_json: Value = serde_json::from_str(&vr_raw).unwrap();
    assert_eq!(vr_json["conversations"].as_array().unwrap().len(), 0);

    // Restore conversation scope so readiness reflects loaded chats.
    let (st_add2, _) = http_request(
        ui_addr,
        "PUT",
        "/api/conversation-scope",
        Some(ui_token),
        Some(&add_one),
    );
    assert_eq!(st_add2, 200);

    // 5c. Readiness API: before default AI is chosen, ai.configured is false; choosing a local Harness alone makes it true!
    let (st_r0, r0_raw) = http_request(ui_addr, "GET", "/api/readiness", Some(ui_token), None);
    assert_eq!(st_r0, 200, "GET /api/readiness failed: {r0_raw}");
    let r0: Value = serde_json::from_str(&r0_raw).unwrap();
    assert_eq!(r0["channels"]["ready"], json!(true));
    assert_eq!(r0["scope"]["ready"], json!(true));
    assert_eq!(r0["ai"]["configured"], json!(false));
    assert_eq!(r0["all_ready"], json!(false));

    let set_ai = json!({
        "harness": "claude-code",
        "model": "",
        "policy": "require_approval"
    })
    .to_string();
    let (st_ai, ai_raw) = http_request(
        ui_addr,
        "POST",
        "/api/responder/global",
        Some(ui_token),
        Some(&set_ai),
    );
    assert_eq!(st_ai, 200, "POST /api/responder/global failed: {ai_raw}");

    let (st_r1, r1_raw) = http_request(ui_addr, "GET", "/api/readiness", Some(ui_token), None);
    assert_eq!(st_r1, 200);
    let r1: Value = serde_json::from_str(&r1_raw).unwrap();
    assert_eq!(r1["ai"]["configured"], json!(true));
    assert_eq!(r1["all_ready"], json!(true));
    assert_eq!(r1["completed_steps"], json!(3));

    // 6. Verify HTML serves 3-region drag markup, scope sheet UI, safe Markdown link/bold, and sha256 sender hiding.
    let (st_html, html) = http_request(ui_addr, "GET", "/", Some(ui_token), None);
    assert_eq!(st_html, 200);
    assert!(html.contains(r#"<aside class="rail" data-drag-region="true""#));
    assert!(html.contains(r#"<div class="sb-head" data-drag-region="true">"#));
    assert!(html.contains(r#"hdr.setAttribute("data-drag-region", "true");"#));
    assert!(html.contains("openSyncScopeSheet"));
    assert!(html.contains("按需加载联系人与群组"));
    assert!(html.contains("按需加载会话"));
    assert!(html.contains("isOpaqueSenderHash"));
    assert!(html.contains("appendBoldAndLinks"));

    // 7. Verify facts.db strictly has 0 body columns, 0 avatar columns, and 0 avatar bytes on disk!
    let store = FactStore::open_read_only(emo_home.join("facts.db")).unwrap();
    for table in store.schema_tables().unwrap() {
        for (col, _) in &table.columns {
            let low = col.to_ascii_lowercase();
            assert!(
                !low.contains("avatar"),
                "avatar column leaked into facts.db: {}.{}",
                table.name,
                col
            );
            assert!(
                low == "body_sha256" || low == "body_bytes" || !low.contains("body"),
                "body column leaked into facts.db: {}.{}",
                table.name,
                col
            );
        }
    }
    let db_bytes = fs::read(emo_home.join("facts.db")).unwrap();
    assert!(
        !db_bytes
            .windows(AVATAR_URI.len())
            .any(|w| w == AVATAR_URI.as_bytes()),
        "avatar data URI must never be persisted to facts.db"
    );

    let _ = run_emo(&emo_bin, &emo_home, &["daemon", "stop"]);
}

fn css_block<'a>(html: &'a str, selector: &str) -> &'a str {
    let idx = html
        .find(selector)
        .unwrap_or_else(|| panic!("CSS selector `{selector}` missing"));
    let rest = &html[idx..];
    let open = rest.find('{').expect("opening brace");
    let close = rest[open..].find('}').expect("closing brace");
    &rest[open + 1..open + close]
}

#[test]
fn regression_scope_modal_compact_layout_and_toast_clear_of_send_button() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let desktop_html = fs::read_to_string(manifest_dir.join("src/ui.html")).unwrap();
    let mobile_html =
        fs::read_to_string(manifest_dir.join("../../apps/emo-mobile/shared-ui/index.html"))
            .unwrap();

    // 1. Scope modal width & compact segmented control (must NOT inherit width: 100% or oversized min-width).
    let scope_sheet = css_block(&desktop_html, ".modal-sheet.scope-sheet {");
    assert!(
        scope_sheet.contains("width: min(700px, 92vw);"),
        "scope-sheet must use min(700px, 92vw): {scope_sheet}"
    );

    let scope_seg = css_block(&desktop_html, ".scope-sheet .seg-ctrl {");
    assert!(
        scope_seg.contains("width: auto;") && scope_seg.contains("min-width: 0;"),
        "scope-sheet .seg-ctrl must override width: 100% with compact width: auto + min-width: 0: {scope_seg}"
    );
    assert!(
        !scope_seg.contains("width: 100%"),
        "scope-sheet .seg-ctrl must never stretch to 100%: {scope_seg}"
    );

    let scope_seg_btn = css_block(&desktop_html, ".scope-sheet .seg-btn {");
    assert!(
        scope_seg_btn.contains("padding: 4px 12px;") && scope_seg_btn.contains("flex: 0 0 auto;"),
        "scope-sheet .seg-btn must stay compact: {scope_seg_btn}"
    );

    // 2. Left channel info shrinks cleanly with ellipsis; right actions & pick button never shrink/clip.
    let scope_meta = css_block(&desktop_html, ".scope-channel-meta {");
    assert!(
        scope_meta.contains("flex: 1 1 0;")
            && scope_meta.contains("min-width: 0;")
            && scope_meta.contains("overflow: hidden;"),
        "scope-channel-meta must truncate cleanly: {scope_meta}"
    );

    let scope_actions = css_block(
        &desktop_html,
        ".scope-channel-controls,\n  .scope-channel-actions {",
    );
    assert!(
        scope_actions.contains("display: flex;")
            && scope_actions.contains("gap: 8px;")
            && scope_actions.contains("flex-shrink: 0;"),
        "scope-channel-actions must stay flex-shrink: 0: {scope_actions}"
    );

    let pick_btn = css_block(&desktop_html, ".scope-pick-btn {");
    assert!(
        pick_btn.contains("white-space: nowrap;")
            && pick_btn.contains("flex-shrink: 0;")
            && pick_btn.contains("padding: 5px 11px;")
            && pick_btn.contains("border-radius: 8px;"),
        "scope-pick-btn must stay crisp and unclipped: {pick_btn}"
    );

    // Clicking a channel row in selected mode toggles picker (excluding clicks inside .seg-ctrl).
    assert!(desktop_html.contains("scope-channel-row\" + (!isAll ? \" pickable\" : \"\")"));
    assert!(desktop_html.contains(r#"closest(".seg-ctrl, .scope-pick-btn")"#));

    // 3. Toast must never overlap the bottom-right green Send button.
    let toast_css = css_block(&desktop_html, "  .toast {");
    assert!(
        toast_css.contains("top: 64px;") && !toast_css.contains("bottom: 20px;"),
        "desktop .toast must not float at bottom: 20px over the Send button: {toast_css}"
    );
    assert!(
        !mobile_html.contains(".toast {\n      bottom: 20px;"),
        "mobile desktop-breakpoint .toast must not float at bottom: 20px over composer"
    );

    // 4. Filter bar segmented control must not stretch to 100% and clip sibling dropdown pill.
    let filter_seg = css_block(&desktop_html, ".filter-bar .seg-ctrl {");
    assert!(
        filter_seg.contains("width: auto;") && filter_seg.contains("min-width: 0;"),
        "filter-bar .seg-ctrl must keep width: auto + min-width: 0: {filter_seg}"
    );

    // 5. Product maturity & consumer simplicity invariants:
    // - Instant auto-save (NO clunky manual "保存默认配置" / "保存接管设置" / "保存覆盖" submit buttons!)
    assert!(!desktop_html.contains("\"保存默认配置\""));
    assert!(!desktop_html.contains("\"保存接管设置\""));
    assert!(!desktop_html.contains("\"保存覆盖\""));
    assert!(desktop_html.contains("data-autosave-key"));
    assert!(desktop_html.contains("已保存 ✓"));

    // - Optional model override tucked inside collapsed 高级选项; local Harness alone makes AI ready
    assert!(desktop_html.contains("跟随该 AI 当前默认模型（自动）"));
    assert!(desktop_html.contains("高级选项"));
    assert!(desktop_html.contains("data-model-presets"));

    // - Unified readiness & prerequisite guardrails across @AI, Contacts, Goals, and Approvals
    assert!(desktop_html.contains("function getReadiness("));
    assert!(desktop_html.contains("function requireAiConfigured("));
    assert!(desktop_html.contains("function navigateToSetting("));
    assert!(desktop_html.contains("data-readiness-card"));
    assert!(desktop_html.contains("data-ai-missing-guide"));
    assert!(desktop_html.contains("data-ai-guardrail"));
    assert!(desktop_html.contains("data-goals-prereq"));
    assert!(desktop_html.contains("data-approvals-guide"));
    assert!(desktop_html.contains("data-channel-offline-strip"));
    assert!(desktop_html.contains("data-goal-template"));

    // - Zero duplicate orange permission banner in Settings -> General; zero developer clutter in Channels
    assert!(!desktop_html.contains("data-permission-card"));
    assert!(!desktop_html.contains("配置凭据（只写）"));
    assert!(!desktop_html.contains("扩展动作 ("));
    assert!(desktop_html.contains("系统权限已全部就绪 ✓"));
    assert!(desktop_html.contains("\"需授权\""));

    // - Zero "+ 手动添加会话" in Contacts top-right header; zero raw internal IDs in Contact hero
    assert!(!desktop_html.contains("+ 手动添加会话"));
    assert!(desktop_html.contains("isOpaqueTechnicalId"));
    assert!(desktop_html.contains("在 Chats 中显示"));
}
