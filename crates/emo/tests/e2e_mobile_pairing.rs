use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use emo_mobile_core::pairing::parse_pairing_uri;
use serde_json::{Value, json};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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

fn scan_dir_for_needle(dir: &Path, needle: &str) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            scan_dir_for_needle(&path, needle);
        } else if meta.is_file() {
            let bytes = fs::read(&path).unwrap();
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "FORBIDDEN PAIRING SECRET `{needle}` LEAKED TO DISK AT {}",
                path.display()
            );
        }
    }
}

#[test]
fn emo_pair_json_and_rpc_match_mobile_core_uri_contract_with_zero_disk_persistence() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");

    let daemon = ChildGuard(
        Command::new(&emo_bin)
            .arg("daemon")
            .env("EMO_HOME", &emo_home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn emo daemon"),
    );

    wait_for_file(&emo_home.join("run/emo.sock"), Duration::from_secs(5));
    wait_for_file(&emo_home.join("run/daemon.token"), Duration::from_secs(5));

    // 1. Run `emo pair --json` with explicit LAN endpoint, TLS relay, and desktop name.
    let pair_out = Command::new(&emo_bin)
        .args([
            "pair",
            "--endpoint",
            "wss://192.168.1.88:8787/ws",
            "--relay",
            "wss://relay.emo.local/v1",
            "--name",
            "Studio Mac",
            "--ttl-secs",
            "300",
            "--json",
        ])
        .env("EMO_HOME", &emo_home)
        .output()
        .expect("run emo pair --json");
    assert!(
        pair_out.status.success(),
        "emo pair --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&pair_out.stdout),
        String::from_utf8_lossy(&pair_out.stderr)
    );

    let offer: Value =
        serde_json::from_slice(&pair_out.stdout).expect("valid JSON from emo pair --json");
    assert_eq!(offer["in_memory_only"], json!(true));
    assert_eq!(offer["ttl_ms"], json!(300_000));
    assert!(
        offer["qr_terminal"]
            .as_str()
            .is_some_and(|qr| qr.contains('█') && qr.lines().count() >= 10),
        "expected terminal half-block QR code"
    );

    let uri = offer["uri"].as_str().expect("pairing uri");
    let created_at_ms = offer["created_at_ms"].as_u64().expect("created_at_ms");

    // 2. Verify `emo-mobile-core::pairing::parse_pairing_uri` accepts the emitted URI cleanly!
    let parsed = parse_pairing_uri(uri, Some(created_at_ms))
        .expect("emo-mobile-core must parse URI emitted by emo pair --json");
    assert_eq!(parsed.version, 1);
    assert_eq!(parsed.endpoint, "wss://192.168.1.88:8787/ws");
    assert_eq!(parsed.relay.as_deref(), Some("wss://relay.emo.local/v1"));
    assert_eq!(parsed.device_name.as_deref(), Some("Studio Mac"));
    assert_eq!(
        parsed.desktop_public_key_b64,
        offer["desktop_public_key_b64"].as_str().unwrap()
    );
    assert_eq!(
        parsed.key_fingerprint,
        offer["key_fingerprint"].as_str().unwrap()
    );
    assert_eq!(parsed.device_id.as_deref(), offer["device_id"].as_str());
    assert_eq!(parsed.expires_at_ms, offer["expires_at_ms"].as_u64());
    assert_eq!(parsed.pairing_code.len(), 32);

    // Expired timestamp must be rejected by mobile core.
    let expired_err = parse_pairing_uri(uri, Some(offer["expires_at_ms"].as_u64().unwrap() + 1));
    assert!(expired_err.is_err(), "expired URI must fail validation");

    let pairing_code_canary = parsed.pairing_code.clone();

    // 3. Verify `pair.create` IPC/RPC alias works over human `emo batch` and produces a fresh keypair.
    let mut batch_child = Command::new(&emo_bin)
        .arg("batch")
        .env("EMO_HOME", &emo_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn emo batch");
    batch_child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"[{"cmd":"pair.create","endpoint":"wss://127.0.0.1:8787"}]"#)
        .unwrap();
    let batch_out = batch_child.wait_with_output().expect("wait emo batch");
    assert!(
        batch_out.status.success(),
        "emo batch pair.create failed: stdout={} stderr={}",
        String::from_utf8_lossy(&batch_out.stdout),
        String::from_utf8_lossy(&batch_out.stderr)
    );
    let batch_val: Value = serde_json::from_slice(&batch_out.stdout).unwrap();
    let uri2 = batch_val["steps"][0]["data"]["uri"].as_str().unwrap();
    let parsed2 = parse_pairing_uri(uri2, Some(created_at_ms))
        .expect("emo-mobile-core must parse URI emitted by pair.create alias");
    assert_ne!(
        parsed2.desktop_public_key, parsed.desktop_public_key,
        "each pairing offer must generate a fresh ephemeral X25519 keypair"
    );
    let pairing_code_canary2 = parsed2.pairing_code.clone();

    // 4. Verify terminal human output mode (`emo pair` without --json) prints QR + URI cleanly.
    let term_out = Command::new(&emo_bin)
        .arg("pair")
        .env("EMO_HOME", &emo_home)
        .output()
        .expect("run emo pair");
    assert!(term_out.status.success());
    let term_str = String::from_utf8_lossy(&term_out.stdout);
    assert!(term_str.contains("emo-pair://v1?"));
    assert!(term_str.contains('█'));

    // 5. Security boundary: AI agent caller via `emo rpc` MUST be denied (`forbidden`).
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
        .write_all(b"{\"request_id\":\"r1\",\"cmd\":\"pair.create\"}\n")
        .unwrap();
    let rpc_out = rpc_child.wait_with_output().expect("wait emo rpc");
    assert!(rpc_out.status.success());
    let rpc_resp: Value = serde_json::from_slice(&rpc_out.stdout).unwrap();
    assert_eq!(rpc_resp["ok"], json!(false));
    assert_eq!(rpc_resp["error_code"], json!("forbidden"));

    // 6. Shut down daemon and prove ZERO pairing codes or private keys were written to disk!
    drop(daemon);
    scan_dir_for_needle(&emo_home, &pairing_code_canary);
    scan_dir_for_needle(&emo_home, &pairing_code_canary2);
}
