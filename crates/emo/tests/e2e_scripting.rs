#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const INBOUND_CANARY: &str = "SCRIPTING_INBOUND_CANARY_812734";
const BATCH_HANDOFF_NOTE_CANARY: &str = "SCRIPTING_BATCH_NOTE_CANARY_559102";
const BATCH_SEND_CANARY: &str = "SCRIPTING_BATCH_SEND_CANARY_443821";
const PY_RPC_SEND_CANARY: &str = "SCRIPTING_PY_RPC_SEND_CANARY_908123";
const STDIN_SEND_CANARY: &str = "SCRIPTING_STDIN_SEND_CANARY_671234";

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

fn run_emo_cli_with_stdin(
    emo_bin: &Path,
    emo_home: &Path,
    args: &[&str],
    stdin_data: Option<&str>,
) -> (Option<i32>, String, String) {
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
    let mut child = cmd.spawn().expect("spawn emo cli");
    if let Some(input) = stdin_data {
        let mut stdin = child.stdin.take().expect("child stdin");
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
    }
    let output = child.wait_with_output().expect("wait emo cli");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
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
fn e2e_batch_python_rpc_send_stdin_and_zero_disk_body() {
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

    let (code, _, stderr) = run_emo_cli_with_stdin(
        &emo_bin,
        &emo_home,
        &["plugin", "install", plugin_pkg.to_str().unwrap()],
        None,
    );
    assert_eq!(code, Some(0), "plugin install failed: {stderr}");

    let (code, _, stderr) =
        run_emo_cli_with_stdin(&emo_bin, &emo_home, &["plugin", "enable", "loopback"], None);
    assert_eq!(code, Some(0), "plugin enable failed: {stderr}");

    let control_sock = control_dir.join("loopback.sock");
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

    // Wait until loopback plugin reports connected.
    let wait_start = Instant::now();
    loop {
        let (code, stdout, _) = run_emo_cli_with_stdin(&emo_bin, &emo_home, &["doctor"], None);
        if code == Some(0) {
            let doc: Value = serde_json::from_str(&stdout).unwrap();
            if doc["daemon"]["channels"]
                .as_array()
                .is_some_and(|chs| chs.iter().any(|c| c["connected"] == json!(true)))
            {
                break;
            }
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(5),
            "loopback plugin did not connect in time"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Emit one real inbound message into the daemon's in-memory ring buffer.
    let emit_res = control_call(
        &control_sock,
        json!({
            "cmd": "emit_inbound",
            "conversation_id": "conv_script_1",
            "sender_hash": "sha256:bob",
            "text": INBOUND_CANARY
        }),
    );
    assert_eq!(emit_res["ok"], json!(true));

    // =========================================================================
    // Requirement 1: `emo send --text-stdin` + consistent JSON errors & exit codes.
    // =========================================================================
    let (code_missing, stdout_missing, stderr_missing) = run_emo_cli_with_stdin(
        &emo_bin,
        &emo_home,
        &["send", "--channel", "loopback", "--to", "conv_script_1"],
        None,
    );
    assert_eq!(
        code_missing,
        Some(2),
        "missing --text/--text-stdin must exit 2"
    );
    assert!(stdout_missing.trim().is_empty());
    let err_json: Value = serde_json::from_str(stderr_missing.trim()).expect("JSON error stderr");
    assert_eq!(err_json["ok"], json!(false));
    assert_eq!(err_json["error_code"], json!("invalid_input"));

    let (code_stdin, stdout_stdin, stderr_stdin) = run_emo_cli_with_stdin(
        &emo_bin,
        &emo_home,
        &[
            "send",
            "--channel",
            "loopback",
            "--to",
            "conv_script_1",
            "--text-stdin",
        ],
        Some(&format!("{STDIN_SEND_CANARY}\n")),
    );
    assert_eq!(
        code_stdin,
        Some(0),
        "emo send --text-stdin failed: {stderr_stdin}"
    );
    let stdin_send_resp: Value = serde_json::from_str(&stdout_stdin).unwrap();
    assert_eq!(stdin_send_resp["status"], json!("pending_approval"));
    assert_eq!(
        stdin_send_resp["approval"]["body_bytes"],
        json!(STDIN_SEND_CANARY.len())
    );

    // =========================================================================
    // Requirement 4(a): Single `emo batch` call collapses 5 steps over ONE
    // persistent Unix socket with `$steps.*` and `$prev.*` interpolation in ms.
    // =========================================================================
    let batch_payload = json!([
        { "cmd": "list_channels" },
        {
            "cmd": "read_messages",
            "channel": "$steps.0.channels.0.channel_id",
            "limit": 10
        },
        {
            "cmd": "create_session",
            "channel": "$steps.0.channels.0.channel_id",
            "conversation_id": "$steps.1.messages.0.envelope.conversation_id",
            "assigned_actor": "ai-triage",
            "assigned_visibility": "source_body"
        },
        {
            "cmd": "handoff_session",
            "session_id": "$prev.session.session_id",
            "to_actor": "py-worker",
            "target_visibility": "source_body",
            "expected_revision": "$prev.session.revision",
            "note": BATCH_HANDOFF_NOTE_CANARY
        },
        {
            "cmd": "prepare_send",
            "channel": "$steps.0.channels.0.channel_id",
            "target": "$steps.1.messages.0.envelope.conversation_id",
            "session_id": "$steps.2.session.session_id",
            "text": format!("{BATCH_SEND_CANARY} for $steps.1.messages.0.envelope.conversation_id")
        }
    ])
    .to_string();

    let batch_wall_start = Instant::now();
    let (batch_code, batch_stdout, batch_stderr) =
        run_emo_cli_with_stdin(&emo_bin, &emo_home, &["batch"], Some(&batch_payload));
    let batch_wall_ms = batch_wall_start.elapsed().as_millis();
    assert_eq!(
        batch_code,
        Some(0),
        "5-step emo batch failed: stdout={batch_stdout} stderr={batch_stderr}"
    );
    let batch_report: Value = serde_json::from_str(&batch_stdout).expect("valid batch JSON");
    assert_eq!(batch_report["ok"], json!(true));
    assert_eq!(batch_report["connection_reused"], json!(true));
    assert_eq!(batch_report["total_steps"], json!(5));
    assert_eq!(batch_report["executed_steps"], json!(5));
    assert_eq!(batch_report["succeeded_steps"], json!(5));
    assert_eq!(batch_report["failed_steps"], json!(0));
    assert!(
        batch_report["elapsed_ms"].as_f64().unwrap() < 1000.0,
        "5-step batch over single socket should finish in milliseconds, got {}ms (wall {}ms)",
        batch_report["elapsed_ms"],
        batch_wall_ms
    );

    // Verify interpolated values propagated across all 5 steps.
    assert_eq!(
        batch_report["steps"][0]["data"]["channels"][0]["channel_id"],
        json!("loopback")
    );
    assert_eq!(
        batch_report["steps"][1]["data"]["messages"][0]["text"],
        json!(INBOUND_CANARY)
    );
    let session_id = batch_report["steps"][2]["data"]["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        batch_report["steps"][3]["data"]["session"]["assigned_actor_id"],
        json!("py-worker")
    );
    assert_eq!(
        batch_report["steps"][3]["data"]["session"]["revision"],
        json!(2)
    );
    assert_eq!(
        batch_report["steps"][4]["data"]["status"],
        json!("pending_approval")
    );
    let batch_approval_id = batch_report["steps"][4]["data"]["approval"]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Verify NDJSON batch with `--file`, `--actor`, and `--continue-on-error`,
    // AND prove `emo batch` refuses `approve_send` and enforces agent visibility!
    let ndjson_file = temp_root.path().join("rogue.ndjson");
    fs::write(
        &ndjson_file,
        format!(
            "{}\n{}\n{}\n",
            json!({"cmd": "read_messages", "channel": "loopback"}),
            json!({"cmd": "approve_send", "approval_id": batch_approval_id}),
            json!({"cmd": "ping"})
        ),
    )
    .unwrap();
    let (rogue_batch_code, rogue_batch_out, _) = run_emo_cli_with_stdin(
        &emo_bin,
        &emo_home,
        &[
            "batch",
            "--file",
            ndjson_file.to_str().unwrap(),
            "--actor",
            "rogue-batch-ai",
            "--continue-on-error",
        ],
        None,
    );
    assert_eq!(
        rogue_batch_code,
        Some(3),
        "batch with forbidden approve_send must exit 3"
    );
    let rogue_report: Value = serde_json::from_str(&rogue_batch_out).unwrap();
    assert_eq!(rogue_report["ok"], json!(false));
    assert_eq!(rogue_report["actor"], json!("rogue-batch-ai"));
    assert_eq!(rogue_report["actor_kind"], json!("agent"));
    assert_eq!(rogue_report["executed_steps"], json!(3));
    assert_eq!(rogue_report["succeeded_steps"], json!(2));
    assert_eq!(rogue_report["failed_steps"], json!(1));
    // Step 0: unauthorized agent MUST get `text: null`!
    assert!(
        rogue_report["steps"][0]["data"]["messages"][0]["text"].is_null(),
        "rogue batch agent must not see inbound body"
    );
    // Step 1: approve_send MUST fail closed with forbidden!
    assert_eq!(rogue_report["steps"][1]["ok"], json!(false));
    assert_eq!(rogue_report["steps"][1]["error_code"], json!("forbidden"));
    // Step 2: `--continue-on-error` still executed `ping`.
    assert_eq!(rogue_report["steps"][2]["ok"], json!(true));
    assert_eq!(rogue_report["steps"][2]["data"]["pong"], json!(true));

    // Verify reserved `--actor human` is rejected on both `emo batch` and `emo rpc`.
    let (human_spoof_batch, _, _) = run_emo_cli_with_stdin(
        &emo_bin,
        &emo_home,
        &["batch", "--actor", "human"],
        Some(r#"[{"cmd":"ping"}]"#),
    );
    assert_eq!(human_spoof_batch, Some(3));
    let (human_spoof_rpc, _, _) =
        run_emo_cli_with_stdin(&emo_bin, &emo_home, &["rpc", "--actor", "human"], Some(""));
    assert_eq!(human_spoof_rpc, Some(3));

    // =========================================================================
    // Requirement 4(b): Real Python subprocess custom script driving `emo rpc`
    // performs multi-step control AND is blocked from unauthorized body reads
    // and self-approving sends.
    // =========================================================================
    let py_script = r#"
import json, os, subprocess, sys

emo_bin = sys.argv[1]
session_id = sys.argv[2]
expected_inbound = sys.argv[3]
outbound_canary = sys.argv[4]

def start_rpc(actor):
    return subprocess.Popen(
        [emo_bin, "rpc", "--actor", actor],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )

def call(proc, payload):
    proc.stdin.write(json.dumps(payload) + "\n")
    proc.stdin.flush()
    line = proc.stdout.readline()
    assert line, "unexpected EOF from emo rpc"
    return json.loads(line)

# 1. Unauthorized AI script (`py-rogue`) cannot read body, prepare_send, or approve_send.
rogue = start_rpc("py-rogue")
r_ch = call(rogue, {"request_id": "r1", "cmd": "list_channels"})
assert r_ch["ok"] and r_ch["request_id"] == "r1"

r_read = call(rogue, {"request_id": "r2", "cmd": "read_messages", "channel": "loopback"})
assert r_read["ok"]
assert len(r_read["data"]["messages"]) == 1
assert r_read["data"]["messages"][0]["text"] is None, f"rogue read leaked body: {r_read}"

r_prep = call(rogue, {
    "request_id": "r3",
    "cmd": "prepare_send",
    "channel": "loopback",
    "target": "conv_script_1",
    "text": "unauthorized attempt",
})
assert (not r_prep["ok"]) and r_prep["error_code"] == "forbidden", f"rogue prepare_send should fail: {r_prep}"

r_create = call(rogue, {
    "request_id": "r4",
    "cmd": "create_session",
    "channel": "loopback",
    "conversation_id": "conv_script_1",
})
assert (not r_create["ok"]) and r_create["error_code"] == "forbidden"
rogue.stdin.close()
assert rogue.wait() == 0

# 2. Authorized AI script (`py-worker`, assigned via batch handoff above) performs
#    multi-step control over ONE persistent `emo rpc` bridge, then attempts self-approval
#    and actor spoofing -> MUST fail closed with `forbidden`!
worker = start_rpc("py-worker")
w_ping = call(worker, {"request_id": "w1", "cmd": "ping"})
assert w_ping["ok"] and w_ping["data"]["pong"] is True

w_msgs = call(worker, {"request_id": "w2", "cmd": "read_messages", "channel": "loopback", "conversation_id": "conv_script_1"})
assert w_msgs["ok"]
assert w_msgs["data"]["messages"][0]["text"] == expected_inbound

w_prep = call(worker, {
    "request_id": "w3",
    "cmd": "prepare_send",
    "channel": "loopback",
    "target": "conv_script_1",
    "session_id": session_id,
    "text": outbound_canary,
})
assert w_prep["ok"], f"authorized prepare_send failed: {w_prep}"
approval_id = w_prep["data"]["approval"]["approval_id"]

# Self-approve attempt (even trying to inject actor=human in payload) MUST be rejected!
w_self_approve = call(worker, {
    "request_id": "w4",
    "cmd": "approve_send",
    "approval_id": approval_id,
    "actor": {"id": "human", "kind": "human"},
})
assert (not w_self_approve["ok"]) and w_self_approve["error_code"] == "forbidden", f"self-approve was not blocked: {w_self_approve}"

# Reject attempt by agent MUST also be rejected!
w_reject = call(worker, {
    "request_id": "w5",
    "cmd": "reject_send",
    "approval_id": approval_id,
})
assert (not w_reject["ok"]) and w_reject["error_code"] == "forbidden"

worker.stdin.close()
assert worker.wait() == 0
print(json.dumps({"ok": True, "approval_id": approval_id}))
"#;

    let py_out = Command::new("python3")
        .args([
            "-c",
            py_script,
            emo_bin.to_str().unwrap(),
            &session_id,
            INBOUND_CANARY,
            PY_RPC_SEND_CANARY,
        ])
        .env("EMO_HOME", &emo_home)
        .output()
        .expect("run python3 subprocess driving emo rpc");
    assert!(
        py_out.status.success(),
        "python3 emo rpc script failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&py_out.stdout),
        String::from_utf8_lossy(&py_out.stderr)
    );
    let py_result: Value = serde_json::from_slice(&py_out.stdout).expect("python JSON output");
    assert_eq!(py_result["ok"], json!(true));
    let py_approval_id = py_result["approval_id"].as_str().unwrap().to_string();

    // Confirm ZERO outbound messages were actually sent by the plugin before explicit human approval!
    let sent_before = control_call(&control_sock, json!({"cmd": "list_sent"}));
    assert_eq!(
        sent_before["sent"].as_array().unwrap().len(),
        0,
        "plugin must not transmit any outbound message before explicit human approval"
    );

    // Explicit human approval transmits the Python-staged message once.
    let (approve_code, approve_stdout, approve_stderr) =
        run_emo_cli_with_stdin(&emo_bin, &emo_home, &["approve", &py_approval_id], None);
    assert_eq!(
        approve_code,
        Some(0),
        "human approve failed: {approve_stderr}"
    );
    let approve_json: Value = serde_json::from_str(&approve_stdout).unwrap();
    assert_eq!(approve_json["sent"], json!(true));

    let sent_after = control_call(&control_sock, json!({"cmd": "list_sent"}));
    let sent_list = sent_after["sent"].as_array().unwrap();
    assert_eq!(sent_list.len(), 1);
    assert_eq!(sent_list[0]["text"], json!(PY_RPC_SEND_CANARY));

    // Stop daemon cleanly before byte-scanning $EMO_HOME.
    drop(daemon);

    // =========================================================================
    // Requirement 4(d): Byte-scan ENTIRE $EMO_HOME confirming ZERO bodies on disk.
    // =========================================================================
    assert!(emo_home.join("facts.db").is_file(), "facts.db must exist");
    scan_dir_for_canaries(
        &emo_home,
        &[
            INBOUND_CANARY,
            BATCH_HANDOFF_NOTE_CANARY,
            BATCH_SEND_CANARY,
            PY_RPC_SEND_CANARY,
            STDIN_SEND_CANARY,
        ],
    );
}

#[test]
fn e2e_skill_schema_and_setup_install_in_isolated_dirs() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));

    // Use a non-/tmp scratch dir because `emo setup` intentionally refuses ephemeral /tmp paths.
    let workspace_target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target")
        .join("test-e2e-scripting");
    fs::create_dir_all(&workspace_target).unwrap();
    let scratch = tempfile::tempdir_in(&workspace_target).unwrap();
    let emo_home = scratch.path().join("emo-home");
    let fake_user_home = scratch.path().join("user-home");
    fs::create_dir_all(&fake_user_home).unwrap();

    // 1. `emo skill` prints embedded SKILL.md to stdout.
    let (skill_code, skill_stdout, skill_stderr) =
        run_emo_cli_with_stdin(&emo_bin, &emo_home, &["skill"], None);
    assert_eq!(skill_code, Some(0), "emo skill failed: {skill_stderr}");
    assert!(skill_stdout.contains("name: emo"));
    assert!(skill_stdout.contains("emo batch"));
    assert!(skill_stdout.contains("emo rpc"));
    assert!(skill_stdout.contains("emo schema"));
    assert!(skill_stdout.contains("--text-stdin"));
    assert!(skill_stdout.contains("human approval"));

    // 2. `emo schema` prints complete machine-readable JSON contract.
    let (schema_code, schema_stdout, schema_stderr) =
        run_emo_cli_with_stdin(&emo_bin, &emo_home, &["schema"], None);
    assert_eq!(schema_code, Some(0), "emo schema failed: {schema_stderr}");
    let schema: Value = serde_json::from_str(&schema_stdout).expect("valid schema JSON");
    assert_eq!(schema["protocol_version"], json!(1));
    assert!(schema["ipc_commands"].as_array().unwrap().len() >= 26);
    assert!(
        schema["batch"]["interpolation"]["syntax"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("$steps."))
    );
    assert_eq!(schema["rpc"]["persistent_connection"], json!(true));
    assert!(
        schema["examples"]["python_rpc"]
            .as_str()
            .unwrap()
            .contains("emo")
    );
    assert!(
        schema["examples"]["shell_batch"]
            .as_str()
            .unwrap()
            .contains("emo batch")
    );

    // 3. `emo setup --dry-run` reports MCP + SKILL.md targets without modifying files.
    let (dry_code, dry_stdout, dry_stderr) = run_emo_cli_with_stdin(
        &emo_bin,
        &emo_home,
        &[
            "setup",
            "--dry-run",
            "--home-dir",
            fake_user_home.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(
        dry_code,
        Some(0),
        "emo setup --dry-run failed: {dry_stderr}"
    );
    let dry_report: Value = serde_json::from_str(&dry_stdout).unwrap();
    assert_eq!(dry_report["dry_run"], json!(true));
    assert_eq!(dry_report["actions"].as_array().unwrap().len(), 3);
    assert_eq!(dry_report["skills"].as_array().unwrap().len(), 3);
    for sk in dry_report["skills"].as_array().unwrap() {
        assert_eq!(sk["status"], json!("would_write"));
    }
    assert!(!fake_user_home.join(".claude/skills/emo/SKILL.md").exists());
    assert!(!fake_user_home.join(".codex/skills/emo/SKILL.md").exists());
    assert!(
        !fake_user_home
            .join(".gemini/config/skills/emo/SKILL.md")
            .exists()
    );

    // 4. `emo setup` atomically installs binary, MCP configs, and SKILL.md for all 3 Harnesses.
    let (apply_code, apply_stdout, apply_stderr) = run_emo_cli_with_stdin(
        &emo_bin,
        &emo_home,
        &["setup", "--home-dir", fake_user_home.to_str().unwrap()],
        None,
    );
    assert_eq!(apply_code, Some(0), "emo setup failed: {apply_stderr}");
    let apply_report: Value = serde_json::from_str(&apply_stdout).unwrap();
    assert_eq!(apply_report["dry_run"], json!(false));
    assert!(emo_home.join("bin/emo").is_file());
    for sk in apply_report["skills"].as_array().unwrap() {
        assert_eq!(sk["status"], json!("written"));
    }

    for rel in [
        ".claude/skills/emo/SKILL.md",
        ".codex/skills/emo/SKILL.md",
        ".gemini/config/skills/emo/SKILL.md",
    ] {
        let installed = fs::read_to_string(fake_user_home.join(rel))
            .unwrap_or_else(|e| panic!("missing installed skill {rel}: {e}"));
        assert_eq!(
            installed, skill_stdout,
            "installed {rel} must match `emo skill` output byte-for-byte"
        );
    }
}
