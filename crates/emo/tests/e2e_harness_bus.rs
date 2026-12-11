#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use emo_store::FactStore;
use serde_json::{Value, json};

const CANARY_HUMAN_IN: &str = "HARNESS_INBOUND_HUMAN_CANARY_101";
const CANARY_HUMAN_REPLY: &str = "HARNESS_HUMAN_REPLY_CANARY_202";
const CANARY_CODEX_TO_GEMINI: &str = "CODEX_TO_GEMINI_CANARY_303";
const CANARY_GEMINI_AUTO_1: &str = "GEMINI_AUTOREPLY_CANARY_404";
const CANARY_GEMINI_AUTO_2: &str = "GEMINI_TURN2_CANARY_505";
const CANARY_GEMINI_AUTO_3: &str = "GEMINI_TURN3_CANARY_606";
const CANARY_GEMINI_BLOCKED: &str = "GEMINI_TURN4_BLOCKED_707";
const CANARY_CLAUDE_STAGED: &str = "CLAUDE_STAGED_APPROVAL_CANARY_808";
const CANARY_MANUAL_BLOCKED: &str = "MANUAL_ONLY_BLOCKED_CANARY_909";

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

fn find_or_build_harness_plugin() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("repo root");
    let plugin_dir = repo_root.join("plugins/emo-plugin-harness");
    let debug_bin = plugin_dir.join("target/debug/emo-plugin-harness");
    if debug_bin.is_file() {
        return debug_bin;
    }
    let release_bin = plugin_dir.join("target/release/emo-plugin-harness");
    if release_bin.is_file() {
        return release_bin;
    }
    let status = Command::new("cargo")
        .args([
            "build",
            "--manifest-path",
            plugin_dir.join("Cargo.toml").to_str().unwrap(),
            "--bin",
            "emo-plugin-harness",
        ])
        .env("CARGO_BUILD_JOBS", "2")
        .status()
        .expect("build emo-plugin-harness");
    assert!(status.success(), "building emo-plugin-harness failed");
    assert!(
        debug_bin.is_file(),
        "emo-plugin-harness binary not found at {}",
        debug_bin.display()
    );
    debug_bin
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

fn run_emo_cli_stdin(
    emo_bin: &Path,
    emo_home: &Path,
    args: &[&str],
    stdin_body: &str,
) -> (bool, Value) {
    let mut child = Command::new(emo_bin)
        .args(args)
        .env("EMO_HOME", emo_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn emo cli");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_body.as_bytes()).unwrap();
    }
    let output = child.wait_with_output().expect("wait emo cli");
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let val = if stdout.is_empty() {
        serde_json::from_str(&stderr).unwrap_or_else(|_| json!({ "stderr": stderr }))
    } else {
        serde_json::from_str(&stdout).unwrap_or_else(|_| json!({ "raw": stdout, "stderr": stderr }))
    };
    (output.status.success(), val)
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

fn wait_until<F: FnMut() -> bool>(timeout: Duration, desc: &str, mut pred: F) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {desc}");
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

fn scan_dir_for_canaries(dir: &Path, canaries: &[&str]) -> usize {
    let mut files = 0usize;
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            files += scan_dir_for_canaries(&path, canaries);
        } else if meta.is_file() {
            files += 1;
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
    files
}

/// Real local Unix-socket NDJSON bridge simulating a live Codex session host.
struct MockCodexBridge {
    push_tx: mpsc::Sender<Value>,
    received: Arc<Mutex<Vec<Value>>>,
    connected: Arc<std::sync::atomic::AtomicBool>,
}

impl MockCodexBridge {
    fn start(sock_path: &Path) -> Self {
        let listener = UnixListener::bind(sock_path).expect("bind mock codex bridge sock");
        let (push_tx, push_rx) = mpsc::channel::<Value>();
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let received_bg = Arc::clone(&received);
        let connected_bg = Arc::clone(&connected);

        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);

            // Read plugin hello frame.
            let mut hello_line = String::new();
            if reader.read_line(&mut hello_line).unwrap_or(0) == 0 {
                return;
            }
            connected_bg.store(true, std::sync::atomic::Ordering::SeqCst);

            // Send initial bridge hello with Codex sessions.
            let init = json!({
                "type": "hello",
                "harness": "codex",
                "model": "gpt-5.3-codex",
                "sessions": [
                    {
                        "session_id": "sess_codex_1",
                        "title": "Codex · coral",
                        "harness": "codex",
                        "model": "gpt-5.3-codex",
                        "kind": "direct"
                    },
                    {
                        "session_id": "sess_codex_global",
                        "title": "Codex · Global Policy Chat",
                        "harness": "codex",
                        "model": "gpt-5.3-codex",
                        "kind": "direct"
                    }
                ]
            });
            let _ = writeln!(writer, "{init}");
            let _ = writer.flush();

            // Shared writer handle for push thread + ack replies.
            let writer = Arc::new(Mutex::new(writer));
            let writer_push = Arc::clone(&writer);
            std::thread::spawn(move || {
                while let Ok(frame) = push_rx.recv() {
                    let mut w = writer_push.lock().unwrap();
                    if writeln!(w, "{frame}").is_err() || w.flush().is_err() {
                        break;
                    }
                }
            });

            let mut out_seq = 0u64;
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).unwrap_or(0);
                if n == 0 {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(frame) = serde_json::from_str::<Value>(trimmed) {
                    received_bg.lock().unwrap().push(frame.clone());
                    match frame["type"].as_str() {
                        Some("send") => {
                            out_seq += 1;
                            let ack = json!({
                                "type": "send_ack",
                                "request_id": frame["request_id"],
                                "ok": true,
                                "message_id": format!("codex_rx_{out_seq}"),
                                "timestamp_ms": 1_700_000_000_000i64 + out_seq as i64 * 1000
                            });
                            let mut w = writer.lock().unwrap();
                            let _ = writeln!(w, "{ack}");
                            let _ = w.flush();
                        }
                        Some("action") => {
                            let res = json!({
                                "type": "action_result",
                                "request_id": frame["request_id"],
                                "ok": true,
                                "data": {
                                    "bridge": "codex",
                                    "action": frame["action"],
                                    "params": frame["params"]
                                }
                            });
                            let mut w = writer.lock().unwrap();
                            let _ = writeln!(w, "{res}");
                            let _ = w.flush();
                        }
                        _ => {}
                    }
                }
            }
        });

        Self {
            push_tx,
            received,
            connected,
        }
    }

    fn emit_inbound(&self, conversation_id: &str, sender: &str, text: &str, message_id: &str) {
        self.push_tx
            .send(json!({
                "type": "inbound",
                "conversation_id": conversation_id,
                "sender": sender,
                "text": text,
                "message_id": message_id
            }))
            .expect("push inbound to mock codex bridge");
    }

    fn received_sends(&self) -> Vec<Value> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f["type"] == json!("send"))
            .cloned()
            .collect()
    }
}

#[test]
fn e2e_harness_as_channel_and_two_level_cascading_responder() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let harness_bin = find_or_build_harness_plugin();

    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");
    let bridge_sock = temp_root.path().join("codex.bridge.sock");

    // Start mock Codex NDJSON bridge BEFORE starting daemon so plugin connects immediately.
    let codex_bridge = MockCodexBridge::start(&bridge_sock);

    // Package emo-plugin-harness as first-class channel `codex`.
    let plugin_pkg = temp_root.path().join("pkg-codex");
    fs::create_dir_all(plugin_pkg.join("bin")).unwrap();
    fs::copy(&harness_bin, plugin_pkg.join("bin/emo-plugin-harness")).unwrap();
    let codex_manifest = json!({
        "manifest_version": 1,
        "id": "codex",
        "channel_id": "codex",
        "display_name": "Codex",
        "version": "0.2.0",
        "protocol_version": 1,
        "entrypoint": "bin/emo-plugin-harness",
        "capabilities": [
            "receive_text",
            "send_text",
            "list_conversations",
            "list_contacts",
            "fetch_messages"
        ],
        "required_env": [],
        "optional_env": [
            "EMO_HARNESS_MODE",
            "EMO_HARNESS_CHANNEL",
            "EMO_HARNESS_PLUGIN_ID",
            "EMO_HARNESS_DISPLAY_NAME",
            "EMO_HARNESS_BRIDGE_SOCK",
            "EMO_HARNESS_BRIDGE_ADDR"
        ],
        "actions": [
            {
                "name": "session.spawn",
                "description": "Spawn or attach a Codex session",
                "input_schema": { "type": "object" },
                "requires_approval": false
            },
            {
                "name": "session.interrupt",
                "description": "Interrupt a Codex session",
                "input_schema": { "type": "object" },
                "requires_approval": false
            },
            {
                "name": "session.switch_model",
                "description": "Switch model on a Codex session",
                "input_schema": { "type": "object" },
                "requires_approval": false
            }
        ]
    });
    fs::write(
        plugin_pkg.join("plugin.json"),
        serde_json::to_string_pretty(&codex_manifest).unwrap(),
    )
    .unwrap();

    let (ok, _) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &["plugin", "install", plugin_pkg.to_str().unwrap()],
    );
    assert!(ok, "install codex harness plugin");
    let (ok, _) = run_emo_cli(&emo_bin, &emo_home, &["plugin", "enable", "codex"]);
    assert!(ok, "enable codex harness plugin");

    // Spawn real `emo daemon` supervising `emo-plugin-harness` as channel `codex`.
    let mut daemon = ChildGuard(
        Command::new(&emo_bin)
            .arg("daemon")
            .env("EMO_HOME", &emo_home)
            .env("EMO_HARNESS_MODE", "bridge")
            .env("EMO_HARNESS_CHANNEL", "codex")
            .env("EMO_HARNESS_BRIDGE_SOCK", &bridge_sock)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn emo daemon"),
    );

    wait_for_file(&emo_home.join("run/emo.sock"), Duration::from_secs(5));
    wait_for_file(&emo_home.join("run/daemon.token"), Duration::from_secs(5));
    wait_until(Duration::from_secs(5), "codex bridge connection", || {
        codex_bridge
            .connected
            .load(std::sync::atomic::Ordering::SeqCst)
    });

    // Verify plugin conversations & contacts surfaced on the Universal Conversation Bus.
    wait_until(Duration::from_secs(5), "codex session listed", || {
        let (ok, val) = run_emo_cli(
            &emo_bin,
            &emo_home,
            &["conversations", "--channel", "codex"],
        );
        ok && val["conversations"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|c| c["conversation_id"] == json!("sess_codex_1"))
        })
    });
    let (ok, contacts) = run_emo_cli(&emo_bin, &emo_home, &["contacts", "--channel", "codex"]);
    assert!(ok);
    assert!(
        contacts["contacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["contact_id"] == json!("sess_codex_1"))
    );

    // =========================================================================
    // SCENARIO A: Human <-> Codex session via emo
    // =========================================================================
    codex_bridge.emit_inbound("sess_codex_1", "codex", CANARY_HUMAN_IN, "cx_in_human_1");

    wait_until(Duration::from_secs(5), "human sees codex inbound", || {
        let (ok, val) = run_emo_cli(
            &emo_bin,
            &emo_home,
            &[
                "recv",
                "--channel",
                "codex",
                "--conversation",
                "sess_codex_1",
            ],
        );
        ok && val["messages"]
            .as_array()
            .is_some_and(|m| m.iter().any(|x| x["text"] == json!(CANARY_HUMAN_IN)))
    });

    // On-demand FetchMessages also returns the inbound message strictly from plugin RAM.
    let (ok, hist) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "history",
            "--channel",
            "codex",
            "--conversation",
            "sess_codex_1",
        ],
    );
    assert!(ok);
    assert_eq!(hist["source"], json!("plugin"));
    assert!(
        hist["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["text"] == json!(CANARY_HUMAN_IN))
    );

    // Human replies via emo (stage + explicit human approve) -> Codex bridge receives exact reply.
    let (ok, staged) = run_emo_cli_stdin(
        &emo_bin,
        &emo_home,
        &[
            "send",
            "--channel",
            "codex",
            "--to",
            "sess_codex_1",
            "--text-stdin",
        ],
        CANARY_HUMAN_REPLY,
    );
    assert!(ok, "human stage send failed: {staged}");
    assert_eq!(staged["status"], json!("pending_approval"));
    let approval_id = staged["approval"]["approval_id"].as_str().unwrap();

    let (ok, approved) = run_emo_cli(&emo_bin, &emo_home, &["approve", approval_id]);
    assert!(ok, "human approve failed: {approved}");
    assert_eq!(approved["sent"], json!(true));

    wait_until(
        Duration::from_secs(5),
        "codex bridge receives human reply",
        || {
            codex_bridge.received_sends().iter().any(|s| {
                s["conversation_id"] == json!("sess_codex_1")
                    && s["text"] == json!(CANARY_HUMAN_REPLY)
            })
        },
    );

    // Verify extension action `session.switch_model` forwards cleanly through the bus.
    let (ok, act_res) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "action",
            "invoke",
            "--channel",
            "codex",
            "--action",
            "session.switch_model",
            "--params-json",
            r#"{"conversation_id":"sess_codex_1","model":"gpt-5.4"}"#,
        ],
    );
    assert!(ok, "session.switch_model failed: {act_res}");
    assert_eq!(act_res["data"]["bridge"], json!("codex"));
    assert_eq!(act_res["data"]["action"], json!("session.switch_model"));

    // =========================================================================
    // SCENARIO B: Codex <-> Gemini Auto-Reply with Two-Level Cascading Config
    // =========================================================================

    // 1. Set Global = claude-code / claude-sonnet-4-6 / require_approval via CLI.
    let (ok, g_set) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "responder",
            "set-global",
            "--harness",
            "claude-code",
            "--model",
            "claude-sonnet-4-6",
            "--policy",
            "require-approval",
            "--max-turns",
            "6",
        ],
    );
    assert!(ok, "set-global failed: {g_set}");
    assert_eq!(g_set["rule"]["scope"], json!("global"));
    assert_eq!(g_set["rule"]["harness"], json!("claude-code"));

    // 2. Set Contact override on `contact_vip` = manual_only via CLI.
    let (ok, c_set) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "responder",
            "set-target",
            "--scope",
            "contact",
            "--channel",
            "codex",
            "--target",
            "contact_vip",
            "--harness",
            "codex",
            "--model",
            "gpt-5.3-codex",
            "--policy",
            "manual-only",
        ],
    );
    assert!(ok, "set-target contact failed: {c_set}");

    // 3. Set Per-Conversation override on `sess_codex_1` = gemini / gemini-2.5-pro / auto_reply (max 3 turns/min) via MCP.
    let mut gemini_mcp = McpClient::spawn(&emo_bin, &emo_home, "gemini");
    let _ = gemini_mcp.rpc("initialize", json!({ "protocolVersion": "2025-06-18" }));
    let tools_resp = gemini_mcp.rpc("tools/list", json!({}));
    let tool_names: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"get_responder_config"));
    assert!(tool_names.contains(&"set_responder_config"));
    assert!(tool_names.contains(&"list_responder_rules"));

    let (is_err, set_conv) = gemini_mcp.call_tool(
        "set_responder_config",
        json!({
            "scope": "conversation",
            "channel": "codex",
            "target_id": "sess_codex_1",
            "harness": "gemini",
            "model": "gemini-2.5-pro",
            "policy": "auto_reply",
            "max_auto_turns_per_min": 3
        }),
    );
    assert!(!is_err, "MCP set_responder_config failed: {set_conv}");
    assert_eq!(set_conv["rule"]["scope"], json!("conversation"));
    assert_eq!(set_conv["rule"]["policy"], json!("auto_reply"));

    // 4. Verify strict cascading precedence: Conversation > Contact/Group > Global.
    let (is_err, eff_conv) = gemini_mcp.call_tool(
        "get_responder_config",
        json!({
            "channel": "codex",
            "conversation_id": "sess_codex_1",
            "contact_id": "contact_vip"
        }),
    );
    assert!(!is_err);
    assert_eq!(
        eff_conv["effective"]["matched_scope"],
        json!("conversation")
    );
    assert_eq!(eff_conv["effective"]["harness"], json!("gemini"));
    assert_eq!(eff_conv["effective"]["model"], json!("gemini-2.5-pro"));
    assert_eq!(eff_conv["effective"]["policy"], json!("auto_reply"));

    let (ok, eff_contact) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "responder",
            "get",
            "--channel",
            "codex",
            "--conversation",
            "sess_unconfigured",
            "--contact",
            "contact_vip",
        ],
    );
    assert!(ok);
    assert_eq!(eff_contact["effective"]["matched_scope"], json!("contact"));
    assert_eq!(eff_contact["effective"]["policy"], json!("manual_only"));

    let (ok, eff_global) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "responder",
            "get",
            "--channel",
            "codex",
            "--conversation",
            "sess_codex_global",
        ],
    );
    assert!(ok);
    assert_eq!(eff_global["effective"]["matched_scope"], json!("global"));
    assert_eq!(eff_global["effective"]["harness"], json!("claude-code"));
    assert_eq!(eff_global["effective"]["policy"], json!("require_approval"));

    let (is_err, all_rules) = gemini_mcp.call_tool("list_responder_rules", json!({}));
    assert!(!is_err);
    assert_eq!(all_rules["rules"].as_array().unwrap().len(), 3);

    // 5. Codex inbound arrives -> Gemini reads it & sends Auto-Reply via MCP without manual approval!
    codex_bridge.emit_inbound(
        "sess_codex_1",
        "codex",
        CANARY_CODEX_TO_GEMINI,
        "cx_in_gemini_1",
    );
    wait_until(Duration::from_secs(5), "gemini reads codex inbound", || {
        let (is_err, msgs) = gemini_mcp.call_tool(
            "read_messages",
            json!({ "channel": "codex", "conversation_id": "sess_codex_1" }),
        );
        !is_err
            && msgs["messages"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|m| m["text"] == json!(CANARY_CODEX_TO_GEMINI))
            })
    });

    let (is_err, auto1) = gemini_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "codex",
            "target": "sess_codex_1",
            "text": CANARY_GEMINI_AUTO_1
        }),
    );
    assert!(!is_err, "Gemini auto-reply #1 failed: {auto1}");
    assert_eq!(auto1["status"], json!("auto_sent"));
    assert_eq!(auto1["sent"], json!(true));
    assert_eq!(auto1["auto_replied"], json!(true));
    assert_eq!(auto1["takeover_identity"], json!("gemini/gemini-2.5-pro"));
    assert_eq!(auto1["turns_in_window"], json!(1));

    // Verify Codex bridge received exact auto-reply without human approval!
    wait_until(
        Duration::from_secs(5),
        "codex receives gemini auto-reply",
        || {
            codex_bridge.received_sends().iter().any(|s| {
                s["conversation_id"] == json!("sess_codex_1")
                    && s["text"] == json!(CANARY_GEMINI_AUTO_1)
            })
        },
    );

    // Verify Stage 2 Auto-Surface on Managed Platform Roster with `gemini/gemini-2.5-pro` badge!
    let (ok, roster) = run_emo_cli(&emo_bin, &emo_home, &["roster", "list"]);
    assert!(ok);
    let entry = roster["roster"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["channel_id"] == json!("codex") && r["conversation_id"] == json!("sess_codex_1")
        })
        .expect("sess_codex_1 must be auto-surfaced in Platform Roster");
    assert_eq!(entry["source"], json!("ai_takeover"));
    assert_eq!(entry["active_actor_id"], json!("gemini/gemini-2.5-pro"));
    assert_eq!(entry["channel_display_name"], json!("Codex"));

    // 6. Verify Global `require_approval` still requires human confirmation for `claude-code`.
    let mut claude_mcp = McpClient::spawn(&emo_bin, &emo_home, "claude-code");
    let _ = claude_mcp.rpc("initialize", json!({ "protocolVersion": "2025-06-18" }));
    let (is_err, claude_staged) = claude_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "codex",
            "target": "sess_codex_global",
            "text": CANARY_CLAUDE_STAGED
        }),
    );
    assert!(!is_err, "claude-code stage send failed: {claude_staged}");
    assert_eq!(claude_staged["status"], json!("pending_approval"));
    assert!(
        !codex_bridge
            .received_sends()
            .iter()
            .any(|s| s["text"] == json!(CANARY_CLAUDE_STAGED)),
        "RequireApproval message must NOT be dispatched before human approval"
    );

    // 7. Verify Anti-Loop Circuit Breaker stops runaway turns at `max_auto_turns_per_min = 3`.
    // Turn 2 via CLI `--actor gemini`:
    let (ok, auto2) = run_emo_cli_stdin(
        &emo_bin,
        &emo_home,
        &[
            "send",
            "--actor",
            "gemini",
            "--channel",
            "codex",
            "--to",
            "sess_codex_1",
            "--text-stdin",
        ],
        CANARY_GEMINI_AUTO_2,
    );
    assert!(ok, "Gemini CLI auto-reply #2 failed: {auto2}");
    assert_eq!(auto2["status"], json!("auto_sent"));
    assert_eq!(auto2["turns_in_window"], json!(2));

    // Turn 3 via MCP:
    let (is_err, auto3) = gemini_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "codex",
            "target": "sess_codex_1",
            "text": CANARY_GEMINI_AUTO_3
        }),
    );
    assert!(!is_err, "Gemini auto-reply #3 failed: {auto3}");
    assert_eq!(auto3["turns_in_window"], json!(3));

    // Turn 4 MUST trip the circuit breaker!
    let (is_err, blocked4) = gemini_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "codex",
            "target": "sess_codex_1",
            "text": CANARY_GEMINI_BLOCKED
        }),
    );
    assert!(is_err, "4th auto-reply must trip anti-loop circuit breaker");
    assert_eq!(blocked4["error_code"], json!("circuit_broken"));
    assert!(
        !codex_bridge
            .received_sends()
            .iter()
            .any(|s| s["text"] == json!(CANARY_GEMINI_BLOCKED)),
        "circuit-broken turn must never reach the bridge"
    );

    // 8. Verify `ManualOnly` blocks AI replies fail-closed.
    let (is_err, manual_err) = gemini_mcp.call_tool(
        "prepare_send",
        json!({
            "channel": "codex",
            "target": "sess_unconfigured",
            "contact_id": "contact_vip",
            "text": CANARY_MANUAL_BLOCKED
        }),
    );
    assert!(is_err, "ManualOnly target must block AI replies");
    assert_eq!(manual_err["error_code"], json!("manual_only"));
    assert!(
        manual_err["error"]
            .as_str()
            .unwrap_or("")
            .contains("manual_only: AI replies disabled for this target")
    );

    // 9. Verify `emo ui` API endpoints & clean UI HTML responder controls.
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
    let _ui_guard = ChildGuard(ui_child);

    let url = ui_url_line.trim();
    let (addr_part, tok_part) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/?token=")
        .unwrap();

    let (status, html) = http_request(addr_part, "GET", "/", Some(tok_part), None);
    assert_eq!(status, 200);
    assert!(html.contains("默认 AI 接管配置"));
    assert!(html.contains("此会话 / 联系人 AI 接管覆盖"));

    let (status, state_raw) = http_request(addr_part, "GET", "/api/state", Some(tok_part), None);
    assert_eq!(status, 200);
    let state_json: Value = serde_json::from_str(&state_raw).unwrap();
    assert_eq!(state_json["responder_rules"].as_array().unwrap().len(), 3);
    assert_eq!(
        state_json["responder_global"]["harness"],
        json!("claude-code")
    );

    let (status, resp_get_raw) = http_request(
        addr_part,
        "GET",
        "/api/responder?channel=codex&conversation_id=sess_codex_1",
        Some(tok_part),
        None,
    );
    assert_eq!(status, 200);
    let resp_get: Value = serde_json::from_str(&resp_get_raw).unwrap();
    assert_eq!(resp_get["effective"]["harness"], json!("gemini"));
    assert_eq!(resp_get["effective"]["policy"], json!("auto_reply"));

    // Clear per-conversation override via UI endpoint -> falls back to Global.
    let (status, clear_raw) = http_request(
        addr_part,
        "POST",
        "/api/responder/clear",
        Some(tok_part),
        Some(r#"{"scope":"conversation","channel":"codex","target_id":"sess_codex_1"}"#),
    );
    assert_eq!(status, 200);
    let clear_json: Value = serde_json::from_str(&clear_raw).unwrap();
    assert_eq!(clear_json["cleared"], json!(true));

    let (ok, after_clear) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "responder",
            "get",
            "--channel",
            "codex",
            "--conversation",
            "sess_codex_1",
        ],
    );
    assert!(ok);
    assert_eq!(after_clear["effective"]["matched_scope"], json!("global"));
    assert_eq!(after_clear["effective"]["harness"], json!("claude-code"));

    // Cleanly close MCP clients & daemon before on-disk zero-body canary scan.
    gemini_mcp.close();
    claude_mcp.close();
    let _ = run_emo_cli(&emo_bin, &emo_home, &["daemon", "stop"]);
    let _ = daemon.0.wait();

    // =========================================================================
    // ZERO DISK MESSAGE BODY INVARIANT VERIFICATION
    // =========================================================================
    let db_path = emo_home.join("facts.db");
    assert!(db_path.is_file(), "facts.db should exist");
    {
        let store = FactStore::open(&db_path).unwrap();
        store.checkpoint_truncate().unwrap();
        assert!(store.count_responder_rules().unwrap() >= 2);
        assert!(store.count_roster_facts().unwrap() >= 1);
    }

    let canaries = [
        CANARY_HUMAN_IN,
        CANARY_HUMAN_REPLY,
        CANARY_CODEX_TO_GEMINI,
        CANARY_GEMINI_AUTO_1,
        CANARY_GEMINI_AUTO_2,
        CANARY_GEMINI_AUTO_3,
        CANARY_GEMINI_BLOCKED,
        CANARY_CLAUDE_STAGED,
        CANARY_MANUAL_BLOCKED,
    ];
    let scanned = scan_dir_for_canaries(&emo_home, &canaries);
    assert!(scanned > 0, "must scan files under EMO_HOME");
}
