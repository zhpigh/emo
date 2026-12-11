#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const GOAL_DESC_CANARY: &str = "STAGE3_GOAL_DESC_CANARY_481920";
const STEP1_INPUT_CANARY: &str = "STAGE3_STEP1_INPUT_CANARY_772310";
const STEP1_OUTPUT_CANARY: &str = "STAGE3_STEP1_OUTPUT_CANARY_991845";
const STEP2_INPUT_CANARY: &str = "STAGE3_STEP2_INPUT_CANARY_338172";
const OUTBOUND_GOAL_CANARY: &str = "STAGE3_OUTBOUND_DELIVERY_CANARY_615094";
const FLAKY_GOAL_CANARY: &str = "STAGE3_FLAKY_GOAL_CANARY_204918";
const CANCELED_GOAL_CANARY: &str = "STAGE3_CANCELED_GOAL_CANARY_882013";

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
                    "FORBIDDEN GOAL/MESSAGE BODY CANARY `{canary}` FOUND ON DISK AT {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn stage3_autonomous_dispatch_handoff_approval_circuit_breaker_and_zero_disk_body() {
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

    // Wait briefly until the loopback plugin reports connected in `emo doctor`.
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

    // 2. Spawn real `emo ui --port 0` and verify Goals & Dispatch panel is present.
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
        html.contains("Goals &amp; Dispatch"),
        "embedded emo ui must include Goals & Dispatch panel"
    );

    // 3. Spawn TWO real `emo mcp` AI actors with distinct capabilities.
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

    // Verify all Stage 3 MCP tools are advertised.
    let tools_list = ai_a.rpc("tools/list", json!({}));
    let tool_names: Vec<&str> = tools_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected in [
        "register_actor",
        "claim_goal_step",
        "report_step_receipt",
        "list_goals",
    ] {
        assert!(
            tool_names.contains(&expected),
            "missing Stage 3 MCP tool `{expected}`"
        );
    }

    // AI-A registers with `analyze` capability; AI-B registers with `deliver` capability.
    let (err_reg_a, reg_a) = ai_a.call_tool(
        "register_actor",
        json!({
            "display_name": "Analyst AI",
            "capabilities": ["research", "analyze"],
            "channels": ["loopback"],
            "latency_ms": 15,
            "max_concurrency": 2
        }),
    );
    assert!(!err_reg_a, "AI-A register_actor failed: {reg_a}");
    assert_eq!(reg_a["actor"]["actor_id"], json!("ai-a"));

    let (err_reg_b, reg_b) = ai_b.call_tool(
        "register_actor",
        json!({
            "display_name": "Delivery AI",
            "capabilities": ["draft", "deliver"],
            "channels": ["loopback"],
            "latency_ms": 20,
            "max_concurrency": 2
        }),
    );
    assert!(!err_reg_b, "AI-B register_actor failed: {reg_b}");
    assert_eq!(reg_b["actor"]["actor_id"], json!("ai-b"));

    // Verify CLI `emo actor list` shows both healthy actors.
    let (ok, actors_cli) = run_emo_cli(&emo_bin, &emo_home, &["actor", "list"]);
    assert!(ok, "emo actor list failed: {actors_cli}");
    assert_eq!(actors_cli["actors"].as_array().unwrap().len(), 2);

    // =========================================================================
    // (a) Goal decomposed into 2 dependent steps -> router picks AI-A for step 1,
    //     on receipt automatically dispatches step 2 to AI-B via Stage 2 handoff.
    // =========================================================================
    let goal1_steps = json!([
        {
            "step_id": "step-analyze",
            "depends_on": [],
            "required_capabilities": ["analyze"],
            "outbound_delivery": false,
            "input": STEP1_INPUT_CANARY
        },
        {
            "step_id": "step-deliver",
            "depends_on": ["step-analyze"],
            "required_capabilities": ["deliver"],
            "outbound_delivery": true,
            "input": STEP2_INPUT_CANARY
        }
    ])
    .to_string();

    let (ok, g1_created) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "goal",
            "create",
            "--description",
            GOAL_DESC_CANARY,
            "--channel",
            "loopback",
            "--target",
            "conv_stage3_1",
            "--steps-json",
            &goal1_steps,
            "--max-steps",
            "10",
            "--max-retries",
            "2",
            "--timeout-ms",
            "60000",
        ],
    );
    assert!(ok, "emo goal create failed: {g1_created}");
    let goal1_id = g1_created["goal"]["goal_id"].as_str().unwrap().to_string();
    assert_eq!(g1_created["goal"]["state"], json!("pending"));

    // Dispatch Goal 1 -> autonomous router selects AI-A + loopback + conv_stage3_1.
    let (ok, g1_disp) = run_emo_cli(&emo_bin, &emo_home, &["goal", "dispatch", &goal1_id]);
    assert!(ok, "emo goal dispatch failed: {g1_disp}");
    assert_eq!(g1_disp["goal"]["state"], json!("running"));
    assert_eq!(g1_disp["dispatched_steps"].as_array().unwrap().len(), 1);
    assert_eq!(
        g1_disp["dispatched_steps"][0]["step_id"],
        json!("step-analyze")
    );
    assert_eq!(
        g1_disp["dispatched_steps"][0]["assigned_actor_id"],
        json!("ai-a")
    );
    assert_eq!(
        g1_disp["dispatched_steps"][0]["selected_channel"],
        json!("loopback")
    );
    let linked_session_id = g1_disp["goal"]["session_id"]
        .as_str()
        .expect("linked Stage 2 session created")
        .to_string();

    // AI-B cannot claim AI-A's step.
    let (err_claim_b0, claim_b0) = ai_b.call_tool("claim_goal_step", json!({}));
    assert!(!err_claim_b0);
    assert_eq!(claim_b0["claimed"], json!(false));

    // AI-A claims step-analyze and receives ephemeral in-memory input.
    let (err_claim_a, claim_a) = ai_a.call_tool("claim_goal_step", json!({ "goal_id": goal1_id }));
    assert!(!err_claim_a, "AI-A claim_goal_step failed: {claim_a}");
    assert_eq!(claim_a["claimed"], json!(true));
    assert_eq!(claim_a["step"]["step"]["step_id"], json!("step-analyze"));
    assert_eq!(claim_a["step"]["input"], json!(STEP1_INPUT_CANARY));

    // AI-A reports completion receipt -> daemon AUTOMATICALLY dispatches step-deliver to AI-B
    // via an atomic Stage 2 handoff!
    let (err_rec_a, rec_a) = ai_a.call_tool(
        "report_step_receipt",
        json!({
            "goal_id": goal1_id,
            "step_id": "step-analyze",
            "status": "completed",
            "output": STEP1_OUTPUT_CANARY
        }),
    );
    assert!(!err_rec_a, "AI-A report_step_receipt failed: {rec_a}");
    assert_eq!(rec_a["dispatched_steps"].as_array().unwrap().len(), 1);
    assert_eq!(
        rec_a["dispatched_steps"][0]["step_id"],
        json!("step-deliver")
    );
    assert_eq!(
        rec_a["dispatched_steps"][0]["assigned_actor_id"],
        json!("ai-b")
    );
    assert_eq!(rec_a["handoffs"].as_array().unwrap().len(), 1);
    assert_eq!(rec_a["handoffs"][0]["session_id"], json!(linked_session_id));
    assert_eq!(rec_a["handoffs"][0]["from_actor"], json!("ai-a"));
    assert_eq!(rec_a["handoffs"][0]["to_actor"], json!("ai-b"));
    assert!(
        rec_a["dispatched_steps"][0]["handoff_id"]
            .as_str()
            .is_some()
    );

    // Confirm Stage 2 session ownership transferred to AI-B (revision 2).
    let (ok, sessions_cli) = run_emo_cli(&emo_bin, &emo_home, &["session", "list"]);
    assert!(ok);
    let sess = sessions_cli["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session_id"] == json!(linked_session_id))
        .expect("linked session exists");
    assert_eq!(sess["assigned_actor_id"], json!("ai-b"));
    assert_eq!(sess["revision"], json!(2));

    // =========================================================================
    // (b) Outbound delivery step creates pending approval -> human approves -> plugin sends.
    // =========================================================================
    let (err_claim_b, claim_b) = ai_b.call_tool("claim_goal_step", json!({ "goal_id": goal1_id }));
    assert!(!err_claim_b, "AI-B claim_goal_step failed: {claim_b}");
    assert_eq!(claim_b["claimed"], json!(true));
    assert_eq!(claim_b["step"]["step"]["step_id"], json!("step-deliver"));
    assert_eq!(claim_b["step"]["input"], json!(STEP2_INPUT_CANARY));
    assert_eq!(
        claim_b["step"]["upstream_outputs"]["step-analyze"],
        json!(STEP1_OUTPUT_CANARY)
    );

    // AI-B reports completion of outbound delivery step -> stages pending approval, NEVER auto-sends!
    let (err_rec_b, rec_b) = ai_b.call_tool(
        "report_step_receipt",
        json!({
            "goal_id": goal1_id,
            "step_id": "step-deliver",
            "status": "completed",
            "outbound_text": OUTBOUND_GOAL_CANARY
        }),
    );
    assert!(!err_rec_b, "AI-B report_step_receipt failed: {rec_b}");
    assert_eq!(rec_b["goal"]["state"], json!("awaiting_approval"));
    let approval_id = rec_b["approval"]["approval_id"]
        .as_str()
        .expect("pending approval created")
        .to_string();
    assert_eq!(rec_b["approval"]["state"], json!("pending"));

    // Confirm plugin has NOT sent anything before human approval!
    let sent_before = control_call(&control_sock, json!({"cmd": "list_sent"}));
    assert_eq!(
        sent_before["sent"].as_array().unwrap().len(),
        0,
        "goal outbound step must NEVER auto-send before human approval"
    );

    // Check `emo ui` /api/state exposes active goal, actors, routing, receipt, and approval.
    let (st_ui, ui_state_raw) = http_request(&ui_addr, "GET", "/api/state", Some(&ui_token), None);
    assert_eq!(st_ui, 200);
    let ui_state: Value = serde_json::from_str(&ui_state_raw).unwrap();
    assert_eq!(ui_state["actors"].as_array().unwrap().len(), 2);
    assert_eq!(ui_state["goals"][0]["goal_id"], json!(goal1_id));
    assert_eq!(ui_state["goals"][0]["state"], json!("awaiting_approval"));

    // Human approves once -> plugin sends exact outbound body -> goal completes & zeroizes!
    let (ok, approve_res) = run_emo_cli(&emo_bin, &emo_home, &["approve", &approval_id]);
    assert!(ok, "human approve failed: {approve_res}");
    assert_eq!(approve_res["sent"], json!(true));
    assert_eq!(approve_res["goal_updated"]["state"], json!("completed"));

    let sent_after = control_call(&control_sock, json!({"cmd": "list_sent"}));
    let sent_list = sent_after["sent"].as_array().unwrap();
    assert_eq!(sent_list.len(), 1);
    assert_eq!(sent_list[0]["conversation_id"], json!("conv_stage3_1"));
    assert_eq!(sent_list[0]["text"], json!(OUTBOUND_GOAL_CANARY));

    // Completed goal's in-memory description has been zeroized (returns null).
    let (ok, g1_show) = run_emo_cli(&emo_bin, &emo_home, &["goal", "show", &goal1_id]);
    assert!(ok);
    assert_eq!(g1_show["goal"]["state"], json!("completed"));
    assert!(
        g1_show["description"].is_null(),
        "completed goal description must be zeroized from memory"
    );

    // =========================================================================
    // (c) Repeated failure trips circuit breaker deterministically (`circuit_broken`,
    //     zero runaway retries).
    // =========================================================================
    let flaky_steps = json!([
        {
            "step_id": "step-flaky",
            "depends_on": [],
            "required_capabilities": ["analyze"],
            "outbound_delivery": false,
            "input": FLAKY_GOAL_CANARY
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
            FLAKY_GOAL_CANARY,
            "--steps-json",
            &flaky_steps,
            "--max-steps",
            "10",
            "--max-retries",
            "2",
            "--timeout-ms",
            "60000",
            "--dispatch",
        ],
    );
    assert!(ok, "create & dispatch flaky goal failed: {g2_created}");
    let goal2_id = g2_created["goal"]["goal_id"].as_str().unwrap().to_string();

    // Attempts 1 and 2 fail -> auto-retried; Attempt 3 fails -> trips circuit breaker!
    for attempt in 1..=3 {
        let (err_c, claimed) = ai_a.call_tool("claim_goal_step", json!({ "goal_id": goal2_id }));
        assert!(!err_c);
        assert_eq!(claimed["claimed"], json!(true));
        assert_eq!(claimed["step"]["step"]["attempts"], json!(attempt));

        let (err_r, rec) = ai_a.call_tool(
            "report_step_receipt",
            json!({
                "goal_id": goal2_id,
                "step_id": "step-flaky",
                "status": "failed",
                "error_code": format!("transient_err_{attempt}")
            }),
        );
        assert!(!err_r, "report failed receipt attempt {attempt}: {rec}");
        if attempt < 3 {
            assert_eq!(rec["retried"], json!(true));
            assert_eq!(rec["circuit_broken"], json!(false));
            assert_eq!(rec["goal"]["state"], json!("running"));
        } else {
            assert_eq!(rec["retried"], json!(false));
            assert_eq!(rec["circuit_broken"], json!(true));
            assert_eq!(rec["goal"]["state"], json!("circuit_broken"));
            assert_eq!(
                rec["goal"]["circuit_breaker_reason"],
                json!("max_retries_exceeded")
            );
            assert_eq!(rec["goal"]["total_dispatches"], json!(3));
            assert_eq!(rec["goal"]["total_failures"], json!(3));
        }
    }

    // Zero runaway retries: AI-A has nothing left to claim, and re-dispatch fails closed.
    let (_, claim_after_cb) = ai_a.call_tool("claim_goal_step", json!({ "goal_id": goal2_id }));
    assert_eq!(claim_after_cb["claimed"], json!(false));

    let (ok_redisp, redisp_val) =
        run_emo_cli(&emo_bin, &emo_home, &["goal", "dispatch", &goal2_id]);
    assert!(
        !ok_redisp,
        "dispatching circuit_broken goal must fail closed: {redisp_val}"
    );
    assert!(
        redisp_val.to_string().contains("circuit_broken"),
        "expected circuit_broken error, got: {redisp_val}"
    );

    // Verify MCP `list_goals` sees both completed and circuit_broken goals.
    let (err_lg, lg_res) = ai_a.call_tool("list_goals", json!({}));
    assert!(!err_lg);
    assert_eq!(lg_res["goals"].as_array().unwrap().len(), 2);

    // Verify fail-closed routing when no actor matches + `emo goal cancel`.
    let unmatched_steps = json!([
        {
            "step_id": "step-unmatched",
            "depends_on": [],
            "required_capabilities": ["quantum_teleport"],
            "input": CANCELED_GOAL_CANARY
        }
    ])
    .to_string();
    let (ok, g3_created) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "goal",
            "create",
            "--description",
            CANCELED_GOAL_CANARY,
            "--steps-json",
            &unmatched_steps,
        ],
    );
    assert!(ok);
    let goal3_id = g3_created["goal"]["goal_id"].as_str().unwrap().to_string();

    let (ok_unmatched, unmatched_err) =
        run_emo_cli(&emo_bin, &emo_home, &["goal", "dispatch", &goal3_id]);
    assert!(
        !ok_unmatched,
        "routing with no eligible actor must fail closed"
    );
    assert!(unmatched_err.to_string().contains("no_eligible_actor"));

    let (ok_cancel, cancel_res) = run_emo_cli(&emo_bin, &emo_home, &["goal", "cancel", &goal3_id]);
    assert!(ok_cancel);
    assert_eq!(cancel_res["goal"]["state"], json!("canceled"));

    // Cleanly stop MCP clients, UI, and daemon before byte-scanning $EMO_HOME.
    ai_a.close();
    ai_b.close();
    drop(_ui_guard);
    drop(daemon);

    // =========================================================================
    // (d) Byte-scan ENTIRE $EMO_HOME / facts.db confirming ZERO goal/message bodies on disk!
    // =========================================================================
    let db_path = emo_home.join("facts.db");
    assert!(db_path.is_file(), "facts.db must exist");
    let store = emo_store::FactStore::open_read_only(&db_path).unwrap();
    assert_eq!(
        store.count_goal_facts().unwrap(),
        3,
        "all 3 goals metadata rows persisted in facts.db"
    );
    drop(store);

    scan_dir_for_canaries(
        &emo_home,
        &[
            GOAL_DESC_CANARY,
            STEP1_INPUT_CANARY,
            STEP1_OUTPUT_CANARY,
            STEP2_INPUT_CANARY,
            OUTBOUND_GOAL_CANARY,
            FLAKY_GOAL_CANARY,
            CANCELED_GOAL_CANARY,
        ],
    );
}
