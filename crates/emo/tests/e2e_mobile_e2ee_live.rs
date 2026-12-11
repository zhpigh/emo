#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use emo_mobile_core::pairing::{encode_key_b64, parse_pairing_uri};
use emo_mobile_core::{MobileEngine, MobileTransportClient, TransportError};
use serde_json::{Value, json};

const INBOUND_BODY_CANARY: &str = "MOBILE_E2EE_INBOUND_CANARY_982371";
const OUTBOUND_BODY_CANARY: &str = "MOBILE_E2EE_OUTBOUND_CANARY_641905";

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
                    "FORBIDDEN CANARY `{canary}` LEAKED TO DISK AT {}",
                    path.display()
                );
            }
        }
    }
}

fn flip_first_base64url_char(s: &str) -> String {
    let mut bytes = s.as_bytes().to_vec();
    bytes[0] = if bytes[0] == b'A' { b'B' } else { b'A' };
    String::from_utf8(bytes).unwrap()
}

#[test]
fn live_opt_in_mobile_e2ee_transport_full_handshake_rpc_security_and_zero_disk_body() {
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

    // 1. Spawn real `emo daemon` and prove ZERO network ports are open by default.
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

    // Wait for loopback plugin to connect.
    let start = Instant::now();
    loop {
        let (ok, status) = run_emo_cli(&emo_bin, &emo_home, &["daemon", "status"]);
        if ok
            && status["channels"]
                .as_array()
                .is_some_and(|chs| chs.iter().any(|c| c["connected"] == json!(true)))
        {
            // Security invariant: mobile TCP listener MUST be OFF by default.
            assert_eq!(status["mobile_listener"]["listening"], json!(false));
            assert!(status["mobile_listener"]["bound_addr"].is_null());
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "loopback plugin did not connect in time: {status}"
        );
        std::thread::sleep(Duration::from_millis(30));
    }

    // Security invariant: AI agent cannot start or stop the opt-in mobile listener.
    let mut rpc_child = Command::new(&emo_bin)
        .args(["rpc", "--actor", "ai-untrusted"])
        .env("EMO_HOME", &emo_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn emo rpc");
    rpc_child
        .stdin
        .take()
        .unwrap()
        .write_all(
            b"{\"request_id\":\"r1\",\"cmd\":\"pair_start_listener\",\"bind\":\"127.0.0.1:0\"}\n",
        )
        .unwrap();
    let rpc_out = rpc_child.wait_with_output().expect("wait emo rpc");
    assert!(rpc_out.status.success());
    let rpc_resp: Value = serde_json::from_slice(&rpc_out.stdout).unwrap();
    assert_eq!(rpc_resp["ok"], json!(false));
    assert_eq!(rpc_resp["error_code"], json!("forbidden"));

    // 2. Seed live conversation + inbound message + plugin history + managed roster entry.
    let inj = control_call(
        &control_sock,
        json!({
            "cmd": "emit_inbound",
            "conversation_id": "conv_mobile_1",
            "sender_hash": "sha256:alice",
            "text": INBOUND_BODY_CANARY
        }),
    );
    assert_eq!(inj["ok"], json!(true), "emit_inbound failed: {inj}");

    let hist = control_call(
        &control_sock,
        json!({
            "cmd": "seed_history",
            "conversation_id": "conv_mobile_1",
            "sender_hash": "sha256:alice",
            "text": INBOUND_BODY_CANARY
        }),
    );
    assert_eq!(hist["ok"], json!(true), "seed_history failed: {hist}");

    let (ok, pin_out) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "roster",
            "add",
            "--channel",
            "loopback",
            "--conversation",
            "conv_mobile_1",
            "--title",
            "Mobile E2EE Test Chat",
            "--kind",
            "direct",
            "--group-tag",
            "vip",
        ],
    );
    assert!(ok, "roster add failed: {pin_out}");

    // 3. Opt-in: start live E2EE mobile listener and generate pairing URI (`emo pair --listen`).
    let (ok, offer1) = run_emo_cli(
        &emo_bin,
        &emo_home,
        &[
            "pair",
            "--listen",
            "--bind",
            "127.0.0.1:0",
            "--name",
            "Dev Mac",
            "--json",
        ],
    );
    assert!(ok, "emo pair --listen --json failed: {offer1}");
    assert_eq!(offer1["listening"], json!(true));
    assert_eq!(offer1["in_memory_only"], json!(true));
    let bound_addr = offer1["bound_addr"]
        .as_str()
        .expect("bound_addr present")
        .to_string();
    assert!(bound_addr.starts_with("127.0.0.1:"));
    assert_eq!(offer1["endpoint"], json!(format!("tcp://{bound_addr}")));

    let uri1 = offer1["uri"].as_str().expect("pairing uri").to_string();
    let parsed1 = parse_pairing_uri(&uri1, Some(offer1["created_at_ms"].as_u64().unwrap()))
        .expect("emo-mobile-core parses live URI");
    assert_eq!(parsed1.endpoint, format!("tcp://{bound_addr}"));
    let pairing_code_canary1 = parsed1.pairing_code.clone();

    // 4a. Negative security check: wrong pairing code MUST be rejected fail-closed
    //     and MUST NOT consume the valid pairing offer.
    let wrong_err = MobileTransportClient::connect_raw(
        &parsed1.endpoint,
        parsed1.desktop_public_key,
        "WRONG_PAIRING_CODE_0000000000000",
        Some("ios-attacker"),
    )
    .unwrap_err();
    assert!(
        matches!(
            wrong_err,
            TransportError::HandshakeRejected { ref code, .. } if code == "invalid_pairing_code"
        ),
        "wrong pairing code must fail closed: {wrong_err:?}"
    );

    // 4b. Real E2EE handshake over TCP via `emo-mobile-core` client!
    let mut client =
        MobileTransportClient::connect_uri(&uri1).expect("live X25519+HKDF+ChaCha20 handshake");
    assert_eq!(
        client.desktop_key_fingerprint(),
        offer1["key_fingerprint"].as_str().unwrap()
    );
    assert_eq!(client.session_id().len(), 32);

    // 4c. Single-use pairing code: reconnecting with the SAME URI MUST fail closed!
    let replay_err = MobileTransportClient::connect_uri(&uri1).unwrap_err();
    assert!(
        matches!(
            replay_err,
            TransportError::HandshakeRejected { ref code, .. } if code == "invalid_pairing_code"
        ),
        "single-use pairing code must be rejected on reuse: {replay_err:?}"
    );

    // 5. Exercise ALL 9 proxied core mobile operations over the live E2EE TCP session!
    // 5.1 status
    let st = client.status().expect("mobile status");
    assert_eq!(st["running"], json!(true));
    assert_eq!(st["mobile_listener"]["listening"], json!(true));
    assert_eq!(st["mobile_listener"]["bound_addr"], json!(bound_addr));

    // 5.2 roster_list
    let roster = client
        .roster_list(Some("loopback"), None, false)
        .expect("mobile roster_list");
    let roster_arr = roster["roster"].as_array().expect("roster array");
    assert_eq!(roster_arr.len(), 1);
    assert_eq!(roster_arr[0]["conversation_id"], json!("conv_mobile_1"));
    assert_eq!(roster_arr[0]["title"], json!("Mobile E2EE Test Chat"));

    // 5.3 conversations_list
    let convs = client
        .conversations_list(Some("loopback"))
        .expect("mobile conversations_list");
    let conv_arr = convs["conversations"]
        .as_array()
        .expect("conversations array");
    assert!(
        conv_arr
            .iter()
            .any(|c| c["conversation_id"] == json!("conv_mobile_1")),
        "expected conv_mobile_1 in conversations_list: {convs}"
    );

    // 5.4 messages_fetch (live in-memory inbound message body over E2EE!)
    let msgs = client
        .messages_fetch("loopback", "conv_mobile_1", Some(10))
        .expect("mobile messages_fetch");
    let msg_arr = msgs["messages"].as_array().expect("messages array");
    assert!(
        msg_arr
            .iter()
            .any(|m| m["text"] == json!(INBOUND_BODY_CANARY)),
        "expected inbound canary in messages_fetch: {msgs}"
    );

    // 5.5 responder_set + responder_get
    let set_global = client
        .responder_set(json!({
            "scope": "global",
            "harness": "claude-code",
            "model": "claude-sonnet-4-6",
            "policy": "require_approval",
            "max_auto_turns_per_min": 5
        }))
        .expect("mobile responder_set global");
    assert_eq!(set_global["rule"]["harness"], json!("claude-code"));

    let set_conv = client
        .responder_set(json!({
            "scope": "conversation",
            "channel": "loopback",
            "target_id": "conv_mobile_1",
            "harness": "codex",
            "model": "gpt-5.3-codex",
            "policy": "auto_reply",
            "max_auto_turns_per_min": 4
        }))
        .expect("mobile responder_set conversation");
    assert_eq!(set_conv["rule"]["harness"], json!("codex"));
    assert_eq!(set_conv["rule"]["policy"], json!("auto_reply"));

    let eff = client
        .responder_get(Some("loopback"), Some("conv_mobile_1"), None, None)
        .expect("mobile responder_get");
    assert_eq!(eff["effective"]["harness"], json!("codex"));
    assert_eq!(eff["effective"]["model"], json!("gpt-5.3-codex"));
    assert_eq!(eff["effective"]["policy"], json!("auto_reply"));
    assert_eq!(eff["global_rule"]["harness"], json!("claude-code"));

    // 5.6 send_stage -> pending_list -> approval_decide (approve with SHA-256 binding!)
    let staged = client
        .send_stage("loopback", "conv_mobile_1", OUTBOUND_BODY_CANARY)
        .expect("mobile send_stage");
    assert_eq!(staged["status"], json!("pending_approval"));
    let approval_id = staged["approval"]["approval_id"]
        .as_str()
        .expect("approval_id")
        .to_string();
    let body_sha256 = staged["approval"]["body_sha256"]
        .as_str()
        .expect("body_sha256")
        .to_string();

    let pending = client.pending_list(true).expect("mobile pending_list");
    let pending_arr = pending["approvals"].as_array().expect("approvals array");
    assert!(
        pending_arr
            .iter()
            .any(|a| a["meta"]["approval_id"] == json!(approval_id)
                && a["preview"] == json!(OUTBOUND_BODY_CANARY)),
        "expected staged approval in pending_list: {pending}"
    );

    let approved = client
        .approval_decide(&approval_id, "approve", Some(&body_sha256))
        .expect("mobile approval_decide");
    assert_eq!(approved["sent"], json!(true));
    assert_eq!(approved["approval"]["state"], json!("approved"));

    // Verify loopback plugin actually delivered the exact outbound message body.
    let sent_list = control_call(&control_sock, json!({ "cmd": "list_sent" }));
    let sent_arr = sent_list["sent"].as_array().unwrap();
    assert_eq!(sent_arr.len(), 1);
    assert_eq!(sent_arr[0]["conversation_id"], json!("conv_mobile_1"));
    assert_eq!(sent_arr[0]["text"], json!(OUTBOUND_BODY_CANARY));

    // 6. Tampered ciphertext MUST be rejected fail-closed and disconnect the session!
    let mut tampered = client
        .encrypt_rpc_frame("status", json!({}))
        .expect("encrypt frame");
    tampered.ciphertext_b64 = flip_first_base64url_char(&tampered.ciphertext_b64);
    let tamper_err = client.send_encrypted_frame_raw(&tampered).unwrap_err();
    assert!(
        matches!(
            tamper_err,
            TransportError::RemoteRejected { ref code, .. } if code == "crypto_auth_failed"
        ),
        "tampered ciphertext must fail closed with crypto_auth_failed: {tamper_err:?}"
    );
    // Subsequent RPC on the terminated connection must fail.
    assert!(
        client.status().is_err(),
        "daemon must disconnect session after AEAD tamper failure"
    );
    client.disconnect();

    // 7. Also prove `MobileEngine` JSON-RPC bridge (`transport_connect`/`transport_call`/`transport_disconnect`)
    //    works end-to-end against a second fresh offer on the same live listener.
    let (ok, offer2) = run_emo_cli(&emo_bin, &emo_home, &["pair", "--json"]);
    assert!(ok, "second emo pair --json failed: {offer2}");
    assert_eq!(offer2["listening"], json!(true));
    assert_eq!(offer2["bound_addr"], json!(bound_addr));
    let uri2 = offer2["uri"].as_str().unwrap().to_string();
    let parsed2 = parse_pairing_uri(&uri2, None).unwrap();
    let pairing_code_canary2 = parsed2.pairing_code.clone();
    assert_ne!(
        encode_key_b64(&parsed1.desktop_public_key),
        encode_key_b64(&parsed2.desktop_public_key)
    );

    let mut engine = MobileEngine::default();
    let conn_resp: Value = serde_json::from_str(
        &engine.handle_bridge_request(
            &json!({
                "id": 1,
                "method": "transport_connect",
                "params": { "uri": uri2, "device_key_id": "ios-bridge-test" }
            })
            .to_string(),
        ),
    )
    .unwrap();
    assert_eq!(conn_resp["ok"], json!(true), "bridge connect: {conn_resp}");
    assert_eq!(conn_resp["result"]["connected"], json!(true));

    let call_resp: Value = serde_json::from_str(
        &engine.handle_bridge_request(
            &json!({
                "id": 2,
                "method": "transport_call",
                "params": { "method": "roster_list", "params": {} }
            })
            .to_string(),
        ),
    )
    .unwrap();
    assert_eq!(call_resp["ok"], json!(true), "bridge call: {call_resp}");
    assert_eq!(
        call_resp["result"]["roster"][0]["conversation_id"],
        json!("conv_mobile_1")
    );

    let disc_resp: Value = serde_json::from_str(&engine.handle_bridge_request(
        &json!({ "id": 3, "method": "transport_disconnect", "params": {} }).to_string(),
    ))
    .unwrap();
    assert_eq!(disc_resp["ok"], json!(true));
    assert_eq!(disc_resp["result"]["disconnected"], json!(true));

    // 8. Opt-out: `emo pair --stop --json` closes the TCP port cleanly!
    let (ok, stop_out) = run_emo_cli(&emo_bin, &emo_home, &["pair", "--stop", "--json"]);
    assert!(ok, "emo pair --stop failed: {stop_out}");
    assert_eq!(stop_out["listening"], json!(false));
    assert_eq!(stop_out["stopped"], json!(true));

    // Confirm TCP port is genuinely closed.
    assert!(
        TcpStream::connect(&bound_addr).is_err(),
        "TCP listener port {bound_addr} must be closed after `emo pair --stop`"
    );

    // 9. Shut down daemon and prove ZERO message bodies or pairing codes leaked to disk!
    drop(daemon);
    let db_path = emo_home.join("facts.db");
    assert!(db_path.is_file(), "facts.db must exist");
    let store = emo_store::FactStore::open_read_only(&db_path).unwrap();
    assert!(store.count_roster_facts().unwrap() >= 1);
    drop(store);

    scan_dir_for_canaries(
        &emo_home,
        &[
            INBOUND_BODY_CANARY,
            OUTBOUND_BODY_CANARY,
            &pairing_code_canary1,
            &pairing_code_canary2,
        ],
    );
}
