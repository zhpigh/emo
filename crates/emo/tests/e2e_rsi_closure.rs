#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const GOAL_DESC_CANARY: &str = "RSI_CLOSURE_GOAL1_DESC_CANARY_104928";
const STEP1_INPUT_CANARY: &str = "RSI_CLOSURE_STEP1_IN_CANARY_205839";
const STEP1_OUTPUT_CANARY: &str = "RSI_CLOSURE_STEP1_OUT_CANARY_306741";
const STEP2_INPUT_CANARY: &str = "RSI_CLOSURE_STEP2_IN_CANARY_407652";
const ACTION_PARAM_CANARY: &str = "RSI_CLOSURE_PING_EXT_PARAM_CANARY_508563";
const OUTBOUND_SEND_CANARY: &str = "RSI_CLOSURE_OUTBOUND_SEND_CANARY_609474";
const PRIV_GOAL_DESC_CANARY: &str = "RSI_CLOSURE_PRIV_GOAL_DESC_CANARY_710385";
const PRIV_ACTION_CANARY: &str = "RSI_CLOSURE_PUBLISH_EXT_TITLE_CANARY_821296";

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
                    "FORBIDDEN BODY CANARY `{canary}` LEAKED TO DISK AT {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn stage3_full_closure_auto_surface_plugin_action_approval_ui_and_zero_disk_body() {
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

    wait_for_file(&emo_home.join("run/emo.sock"), Duration::from_secs(5));
    wait_for_file(&emo_home.join("run/daemon.token"), Duration::from_secs(5));
    wait_for_file(&control_sock, Duration::from_secs(5));

    let start = Instant::now();
    loop {
        let (ok, doc) = run_emo_cli(&emo_bin, &emo_home, &["doctor"]);
        if ok
            && doc["daemon"]["channels"]
                .as_array()
                .is_some_and(|chs| chs.iter().any(|c| c["connected"] == json!(true)))
        {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "loopback plugin did not connect in time: {doc}"
        );
        std::thread::sleep(Duration::from_millis(30));
    }

    // 2. Spawn real `emo ui --port 0` and verify clean light-native aesthetic + RSI health + plugin action goal controls.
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
    let (addr_part, query_part) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/?token=")
        .unwrap();
    let ui_addr = addr_part.to_string();
    let ui_token = query_part.to_string();

    let (st_html, html) = http_request(&ui_addr, "GET", &format!("/?token={ui_token}"), None, None);
    assert_eq!(st_html, 200);
    assert!(
        html.contains(r#"data-theme="light""#),
        "emo ui must preserve WhatsApp macOS light-native default theme"
    );
    assert!(
        html.contains("RSI Runtime Health"),
        "emo ui must render live RSI Runtime Health panel"
    );
    assert!(
        html.contains("插件扩展动作")
            && html.contains("高级编排选项（自定义步骤与动作）")
            && !html.contains("Plugin Extension Action")
            && !html.contains("Action Params JSON"),
        "emo ui Goals panel must collapse advanced plugin extension action & JSON options under Chinese disclosure"
    );

    // 3. Spawn TWO real `emo mcp` AI actors: AI-A (`analyze`) and AI-B (`deliver`, `publish`).
    let mut ai_a = McpClient::spawn(&emo_bin, &emo_home, "ai-a");
    let mut ai_b = McpClient::spawn(&emo_bin, &emo_home, "ai-b");
    assert_eq!(
        ai_a.rpc("initialize", json!({"protocolVersion": "2025-06-18"}))["result"]["serverInfo"]["name"],
        json!("emo")
    );
    assert_eq!(
        ai_b.rpc("initialize", json!({"protocolVersion": "2025-06-18"}))["result"]["serverInfo"]["name"],
        json!("emo")
    );

    let (err_a, _) = ai_a.call_tool(
        "register_actor",
        json!({
            "display_name": "Analyst AI-A",
            "capabilities": ["analyze"],
            "channels": ["loopback"],
            "latency_ms": 10,
            "max_concurrency": 2
        }),
    );
    assert!(!err_a);

    let (err_b, _) = ai_b.call_tool(
        "register_actor",
        json!({
            "display_name": "Action & Delivery AI-B",
            "capabilities": ["deliver", "publish"],
            "channels": ["loopback"],
            "latency_ms": 15,
            "max_concurrency": 2
        }),
    );
    assert!(!err_b);

    // Verify the uncurated conversation is NOT in the Stage 2 roster before Goal dispatch.
    let (ok, roster_before) = run_emo_cli(&emo_bin, &emo_home, &["roster", "list"]);
    assert!(ok);
    assert!(
        roster_before["roster"].as_array().unwrap().is_empty(),
        "uncurated conversation must not be in roster prior to Stage 3 dispatch"
    );

    // =========================================================================
    // (a) Stage 3 Goal with 2 steps on an UNCURATED conversation:
    //     - Step 1: AI-A claims + auto-surfaces uncurated conversation in Stage 2 roster
    //     - Step 2: AI-B invokes plugin extension action via `emo-plugin-loopback`
    //               + stages outbound send -> human approves -> delivered & zeroized
    // =========================================================================
    let goal1_body = json!({
        "description": GOAL_DESC_CANARY,
        "channel": "loopback",
        "target": "conv_rsi_uncurated_1",
        "steps": [
            {
                "step_id": "step-analyze",
                "depends_on": [],
                "required_capabilities": ["analyze"],
                "outbound_delivery": false,
                "input": STEP1_INPUT_CANARY
            },
            {
                "step_id": "step-ext-and-send",
                "depends_on": ["step-analyze"],
                "required_capabilities": ["deliver"],
                "plugin_action": "ping_ext",
                "action_params": { "message": ACTION_PARAM_CANARY },
                "outbound_delivery": true,
                "input": STEP2_INPUT_CANARY
            }
        ],
        "auto_dispatch": true
    })
    .to_string();

    let (st_g1, g1_raw) = http_request(
        &ui_addr,
        "POST",
        "/api/goals",
        Some(&ui_token),
        Some(&goal1_body),
    );
    assert_eq!(st_g1, 200, "UI POST /api/goals failed: {g1_raw}");
    let g1_val: Value = serde_json::from_str(&g1_raw).unwrap();
    let goal1_id = g1_val["goal"]["goal_id"].as_str().unwrap().to_string();
    assert_eq!(g1_val["goal"]["state"], json!("running"));
    assert_eq!(
        g1_val["dispatched_steps"][0]["assigned_actor_id"],
        json!("ai-a")
    );

    // HARD INVARIANT: Stage 3 dispatch onto `(loopback, conv_rsi_uncurated_1)` IMMEDIATELY
    // auto-surfaced the uncurated conversation in Stage 2 roster & `emo ui` `/api/state`!
    let (st_state, state_raw) = http_request(&ui_addr, "GET", "/api/state", Some(&ui_token), None);
    assert_eq!(st_state, 200);
    let ui_state: Value = serde_json::from_str(&state_raw).unwrap();

    // Check live RSI metrics exposed by `emo ui` /api/state
    assert!(ui_state["rsi"]["binary_bytes"].as_u64().unwrap_or(0) > 0);
    assert!(ui_state["rsi"]["daemon_rss_kib"].as_u64().unwrap_or(0) > 0);
    assert_eq!(ui_state["rsi"]["zero_disk_body_ok"], json!(true));
    assert_eq!(ui_state["rsi"]["disk_body_columns"], json!(0));

    let surfaced_entry = ui_state["roster"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["channel_id"] == json!("loopback")
                && r["conversation_id"] == json!("conv_rsi_uncurated_1")
        })
        .expect("Stage 3 goal dispatch MUST auto-surface uncurated conversation in emo ui roster");
    assert_eq!(surfaced_entry["source"], json!("ai_takeover"));
    assert_eq!(surfaced_entry["channel_display_name"], json!("Loopback"));
    assert_eq!(surfaced_entry["active_actor_id"], json!("ai-a"));
    assert_eq!(surfaced_entry["pinned"], json!(false));

    // AI-A claims step 1 and reports completion -> automatic handoff to AI-B + roster actor update!
    let (err_c1, claim1) = ai_a.call_tool("claim_goal_step", json!({ "goal_id": goal1_id }));
    assert!(!err_c1, "AI-A claim failed: {claim1}");
    assert_eq!(claim1["claimed"], json!(true));
    assert_eq!(claim1["step"]["input"], json!(STEP1_INPUT_CANARY));

    let (err_r1, rec1) = ai_a.call_tool(
        "report_step_receipt",
        json!({
            "goal_id": goal1_id,
            "step_id": "step-analyze",
            "status": "completed",
            "output": STEP1_OUTPUT_CANARY
        }),
    );
    assert!(!err_r1, "AI-A report_step_receipt failed: {rec1}");
    assert_eq!(
        rec1["dispatched_steps"][0]["step_id"],
        json!("step-ext-and-send")
    );
    assert_eq!(
        rec1["dispatched_steps"][0]["assigned_actor_id"],
        json!("ai-b")
    );
    assert_eq!(
        rec1["dispatched_steps"][0]["plugin_action"],
        json!("ping_ext")
    );

    // Confirm Stage 2 roster updated active AI actor to `ai-b` automatically on handoff!
    let (ok, roster_after_hof) = run_emo_cli(&emo_bin, &emo_home, &["roster", "list"]);
    assert!(ok);
    let r_entry = roster_after_hof["roster"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["conversation_id"] == json!("conv_rsi_uncurated_1"))
        .unwrap();
    assert_eq!(r_entry["active_actor_id"], json!("ai-b"));

    // Step 2: AI-B claims step-ext-and-send, sees plugin_action + ephemeral action_params + upstream output!
    let (err_c2, claim2) = ai_b.call_tool("claim_goal_step", json!({ "goal_id": goal1_id }));
    assert!(!err_c2, "AI-B claim failed: {claim2}");
    assert_eq!(claim2["claimed"], json!(true));
    assert_eq!(claim2["step"]["step"]["plugin_action"], json!("ping_ext"));
    assert_eq!(
        claim2["step"]["action_params"]["message"],
        json!(ACTION_PARAM_CANARY)
    );
    assert_eq!(
        claim2["step"]["upstream_outputs"]["step-analyze"],
        json!(STEP1_OUTPUT_CANARY)
    );

    // AI-B invokes plugin extension action `ping_ext` via `emo-plugin-loopback`!
    let (err_act, act_res) = ai_b.call_tool(
        "invoke_plugin_action",
        json!({
            "channel": "loopback",
            "action": claim2["step"]["step"]["plugin_action"],
            "params": claim2["step"]["action_params"]
        }),
    );
    assert!(
        !err_act,
        "AI-B invoke_plugin_action ping_ext failed: {act_res}"
    );
    assert_eq!(act_res["data"]["pong"], json!(true));
    assert_eq!(act_res["data"]["echo"], json!(ACTION_PARAM_CANARY));

    // AI-B reports receipt with outbound_text -> stages pending approval, NEVER auto-sends!
    let (err_r2, rec2) = ai_b.call_tool(
        "report_step_receipt",
        json!({
            "goal_id": goal1_id,
            "step_id": "step-ext-and-send",
            "status": "completed",
            "outbound_text": OUTBOUND_SEND_CANARY
        }),
    );
    assert!(!err_r2, "AI-B report_step_receipt failed: {rec2}");
    assert_eq!(rec2["goal"]["state"], json!("awaiting_approval"));
    let apr1_id = rec2["approval"]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();

    let sent_before = control_call(&control_sock, json!({ "cmd": "list_sent" }));
    assert_eq!(sent_before["sent"].as_array().unwrap().len(), 0);

    // Human approves outbound send once -> delivered via loopback -> goal completes & zeroizes!
    let (ok, apr1_out) = run_emo_cli(&emo_bin, &emo_home, &["approve", &apr1_id]);
    assert!(ok, "human approve failed: {apr1_out}");
    assert_eq!(apr1_out["sent"], json!(true));
    assert_eq!(apr1_out["goal_updated"]["state"], json!("completed"));

    let sent_after = control_call(&control_sock, json!({ "cmd": "list_sent" }));
    let sent_list = sent_after["sent"].as_array().unwrap();
    assert_eq!(sent_list.len(), 1);
    assert_eq!(
        sent_list[0]["conversation_id"],
        json!("conv_rsi_uncurated_1")
    );
    assert_eq!(sent_list[0]["text"], json!(OUTBOUND_SEND_CANARY));

    // =========================================================================
    // Privileged plugin extension action (`publish_ext`, `requires_approval == true`)
    // routed through the unified ApprovalEngine inside a Stage 3 Goal!
    // =========================================================================
    let goal2_steps = json!([
        {
            "step_id": "step-publish",
            "depends_on": [],
            "required_capabilities": ["publish"],
            "plugin_action": "publish_ext",
            "action_params": { "title": PRIV_ACTION_CANARY },
            "outbound_delivery": false,
            "input": ""
        }
    ])
    .to_string();

    let (ok, g2_created) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "goal",
            "create",
            "--description",
            PRIV_GOAL_DESC_CANARY,
            "--channel",
            "loopback",
            "--target",
            "conv_rsi_priv_action",
            "--steps-json",
            &goal2_steps,
            "--dispatch",
        ],
    );
    assert!(
        ok,
        "create & dispatch privileged action goal failed: {g2_created}"
    );
    let goal2_id = g2_created["goal"]["goal_id"].as_str().unwrap().to_string();

    // Auto-surfaced in Stage 2 roster immediately!
    let (ok, roster2) = run_emo_cli(&emo_bin, &emo_home, &["roster", "list"]);
    assert!(ok);
    assert!(
        roster2["roster"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["conversation_id"] == json!("conv_rsi_priv_action")
                && r["active_actor_id"] == json!("ai-b")
                && r["source"] == json!("ai_takeover"))
    );

    let (err_cp, claim_p) = ai_b.call_tool("claim_goal_step", json!({ "goal_id": goal2_id }));
    assert!(!err_cp);
    assert_eq!(claim_p["claimed"], json!(true));
    assert_eq!(
        claim_p["step"]["step"]["plugin_action"],
        json!("publish_ext")
    );
    assert_eq!(
        claim_p["step"]["action_params"]["title"],
        json!(PRIV_ACTION_CANARY)
    );

    // Direct invocation by agent fails closed (`forbidden`)!
    let (err_direct, direct_res) = ai_b.call_tool(
        "invoke_plugin_action",
        json!({
            "channel": "loopback",
            "action": "publish_ext",
            "params": { "title": PRIV_ACTION_CANARY }
        }),
    );
    assert!(
        err_direct,
        "agent direct publish_ext must fail closed: {direct_res}"
    );
    assert_eq!(direct_res["error_code"], json!("forbidden"));

    // Reporting completion routes privileged action through the unified ApprovalEngine!
    let (err_rp, rec_p) = ai_b.call_tool(
        "report_step_receipt",
        json!({
            "goal_id": goal2_id,
            "step_id": "step-publish",
            "status": "completed"
        }),
    );
    assert!(!err_rp, "privileged action receipt staging failed: {rec_p}");
    assert_eq!(rec_p["goal"]["state"], json!("awaiting_approval"));
    assert_eq!(rec_p["approval"]["plugin_action"], json!("publish_ext"));
    assert_eq!(rec_p["approval"]["state"], json!("pending"));
    let apr2_id = rec_p["approval"]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Human approves once -> executes `publish_ext` on loopback plugin -> completes & zeroizes goal!
    let (ok, apr2_out) = run_emo_cli(&emo_bin, &emo_home, &["approve", &apr2_id]);
    assert!(ok, "approving privileged plugin action failed: {apr2_out}");
    assert_eq!(apr2_out["action_executed"], json!(true));
    assert_eq!(apr2_out["plugin_action"], json!("publish_ext"));
    assert_eq!(apr2_out["action_data"]["published"], json!(true));
    assert_eq!(apr2_out["action_data"]["title"], json!(PRIV_ACTION_CANARY));
    assert_eq!(apr2_out["goal_updated"]["state"], json!("completed"));

    // Confirm both completed goals zeroized in-memory descriptions.
    for gid in [&goal1_id, &goal2_id] {
        let (ok, show) = run_emo_cli(&emo_bin, &emo_home, &["goal", "show", gid]);
        assert!(ok);
        assert!(show["description"].is_null());
    }

    // Shutdown cleanly before byte-scanning $EMO_HOME / facts.db.
    ai_a.close();
    ai_b.close();
    drop(_ui_guard);
    drop(daemon);

    // =========================================================================
    // (c) Zero message/goal/action-param bodies on disk across $EMO_HOME & facts.db!
    // =========================================================================
    let db_path = emo_home.join("facts.db");
    assert!(db_path.is_file(), "facts.db must exist");
    let store = emo_store::FactStore::open_read_only(&db_path).unwrap();
    assert_eq!(store.count_goal_facts().unwrap(), 2);
    assert_eq!(store.count_roster_facts().unwrap(), 2);
    drop(store);

    scan_dir_for_canaries(
        &emo_home,
        &[
            GOAL_DESC_CANARY,
            STEP1_INPUT_CANARY,
            STEP1_OUTPUT_CANARY,
            STEP2_INPUT_CANARY,
            ACTION_PARAM_CANARY,
            OUTBOUND_SEND_CANARY,
            PRIV_GOAL_DESC_CANARY,
            PRIV_ACTION_CANARY,
        ],
    );
}

#[test]
fn rsi_bench_command_measures_all_five_dimensions_and_enforces_budgets() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));

    // (b) `emo rsi bench` executes cleanly and passes budget assertions!
    let mut args = vec![
        "rsi",
        "bench",
        "--budget-startup-ms",
        "50.0",
        "--budget-rss-mib",
        "32.0",
        "--budget-batch-ms",
        "50.0",
    ];
    if !cfg!(debug_assertions) {
        args.extend(["--budget-binary-mib", "6.0"]);
    }

    let output = Command::new(&emo_bin)
        .args(&args)
        .output()
        .expect("run emo rsi bench");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "emo rsi bench failed (status {}): stdout={stdout} stderr={stderr}",
        output.status
    );

    let report: Value = serde_json::from_str(&stdout).expect("valid JSON from emo rsi bench");
    assert_eq!(report["ok"], json!(true));
    assert!(report["binary_bytes"].as_u64().unwrap() > 0);
    assert_eq!(report["cold_start_runs"], json!(15));
    let p50 = report["cold_start_p50_ms"].as_f64().unwrap();
    let p95 = report["cold_start_p95_ms"].as_f64().unwrap();
    assert!(
        p50 > 0.0 && p95 >= p50 && p95 < 50.0,
        "unexpected cold start: p50={p50} p95={p95}"
    );
    let rss_kib = report["idle_daemon_rss_kib"].as_u64().unwrap();
    assert!(
        rss_kib > 0 && rss_kib < 32 * 1024,
        "unexpected idle RSS: {rss_kib} KiB"
    );
    let batch_ms = report["batch_5step_ms"].as_f64().unwrap();
    assert!(
        batch_ms > 0.0 && batch_ms < 50.0,
        "unexpected batch_5step_ms: {batch_ms}"
    );
    assert_eq!(report["zero_disk_body_ok"], json!(true));
    assert!(report["violations"].as_array().unwrap().is_empty());

    // Fail-closed budget gate verification: an impossible binary budget MUST exit non-zero.
    let fail_out = Command::new(&emo_bin)
        .args(["rsi", "bench", "--budget-binary-mib", "0.001"])
        .output()
        .expect("run emo rsi bench fail-closed check");
    assert!(
        !fail_out.status.success(),
        "rsi bench must fail closed when binary_mib exceeds budget"
    );
    let fail_report: Value =
        serde_json::from_slice(&fail_out.stdout).expect("valid JSON on budget failure");
    assert_eq!(fail_report["ok"], json!(false));
    assert!(
        fail_report["violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap_or("").contains("binary_mib"))
    );

    // If a release binary is built next to target/debug, also verify strict < 6 MiB budget on release binary.
    if let Some(target_dir) = emo_bin.parent().and_then(Path::parent) {
        let release_bin = target_dir.join("release").join("emo");
        if release_bin.is_file() {
            let rel_out = Command::new(&release_bin)
                .args([
                    "rsi",
                    "bench",
                    "--budget-binary-mib",
                    "6.0",
                    "--budget-startup-ms",
                    "50.0",
                    "--budget-rss-mib",
                    "32.0",
                    "--budget-batch-ms",
                    "50.0",
                ])
                .output()
                .expect("run release emo rsi bench");
            assert!(
                rel_out.status.success(),
                "release emo rsi bench failed: {}",
                String::from_utf8_lossy(&rel_out.stdout)
            );
            let rel_report: Value = serde_json::from_slice(&rel_out.stdout).unwrap();
            assert_eq!(rel_report["ok"], json!(true));
            assert_eq!(rel_report["zero_disk_body_ok"], json!(true));
            assert!(rel_report["binary_mib"].as_f64().unwrap() < 6.0);
        }
    }
}
