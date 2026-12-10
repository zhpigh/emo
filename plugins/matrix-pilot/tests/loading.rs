use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emo_core::{EmoError, SecretBytes};
use emo_plugin_host::{PluginError, PluginManager, ProtocolResponse, read_protocol_frame};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

mod support;

use support::{BINARY, PILOT_MANIFEST, core_version};

const ID: &str = "matrix-pilot";

struct TraceWriter(Arc<Mutex<Vec<u8>>>);

impl Write for TraceWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn package(root: &Path) -> PathBuf {
    let source = root.join("package");
    std::fs::create_dir_all(source.join("bin")).unwrap();
    let entrypoint = source.join("bin/emo-plugin-matrix-pilot");
    std::fs::copy(BINARY, &entrypoint).unwrap();
    let digest = Sha256::digest(std::fs::read(&entrypoint).unwrap());
    std::fs::write(
        source.join("plugin.json"),
        PILOT_MANIFEST.replace("@SHA256@", &format!("{digest:x}")),
    )
    .unwrap();
    source
}

#[tokio::test]
async fn host_discovers_and_polls_installed_binary_without_a_registration() {
    let temp = tempfile::tempdir().unwrap();
    // The host gates the install on the running core version, so the test
    // uses the core the workspace actually ships with. A hardcoded literal
    // here would hide a manifest whose range excludes the real core.
    let host = PluginManager::new(temp.path().join("plugins"), core_version());
    assert!(host.enabled_channels().unwrap().is_empty());
    assert!(!host.install(&package(temp.path())).unwrap().enabled);
    assert!(host.enabled_channels().unwrap().is_empty());
    host.enable(ID).unwrap();

    let channels = host.enabled_channels().unwrap();
    assert_eq!(channels.len(), 1);
    let channel = &channels[0];
    channel.connect().await.unwrap();
    let info = channel.info();
    assert_eq!(info.id, ID);
    assert_eq!(info.display_name, "Matrix (plugin pilot)");
    assert!(!info.connected);
    assert!(!info.can_send_text);
    assert!(!info.can_send_file);
    assert!(!info.can_download);
    assert!(matches!(
        channel
            .send_text("!room:example.invalid", &SecretBytes::new(Vec::new()), None)
            .await,
        Err(EmoError::NotPermitted)
    ));

    // A child application error proves the host decoded a correlated v1
    // response, not merely that it registered metadata or tried to spawn.
    // Keep diagnostics in memory; no trace or protocol frames go to disk.
    let trace = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer({
            let trace = trace.clone();
            move || TraceWriter(trace.clone())
        })
        .finish();
    let dispatch = tracing::Dispatch::new(subscriber);
    let _guard = tracing::dispatcher::set_default(&dispatch);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), channel.next_event())
            .await
            .unwrap()
            .is_none()
    );
    {
        let trace = trace.lock().unwrap();
        let diagnostics = std::str::from_utf8(&trace).unwrap();
        assert!(
            diagnostics.contains("plugin credentials were rejected")
                || diagnostics.contains("plugin connection failed")
        );
    }
    assert!(!channel.info().connected);
    channel.shutdown().await;
}

#[test]
fn host_rejects_manifest_that_does_not_match_entrypoint_hash() {
    let temp = tempfile::tempdir().unwrap();
    let source = package(temp.path());
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(source.join("bin/emo-plugin-matrix-pilot"))
        .unwrap();
    std::io::Write::write_all(&mut file, b"x").unwrap();
    let host = PluginManager::new(temp.path().join("plugins"), core_version());
    assert!(matches!(
        host.install(&source),
        Err(PluginError::InvalidPackage)
    ));
}

#[tokio::test]
async fn entrypoint_accepts_only_v1_and_refuses_all_platform_io() {
    let mut command = Command::new(BINARY);
    command.env_clear();
    // An explicit runtime opt-in must not activate a default build.
    #[cfg(not(feature = "synthetic-fixture"))]
    command.env("EMO_MATRIX_PILOT_SYNTHETIC_FIXTURE", "1");
    #[cfg(not(feature = "sync-fixture"))]
    command.env("EMO_MATRIX_PILOT_SYNC_FIXTURE", "1");
    let mut child = command
        .env("EMO_MATRIX_PILOT_HOMESERVER", "https://example.invalid")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        for (version, id, method, params, code) in [
            (1, 41, "channel.next_event", json!({"wait_ms": 1000}), Some("connect_failed")),
            (1, 42, "channel.send_text", json!({"conversation_id": "!room:example.invalid", "text_base64": "", "reply_to": null}), Some("not_permitted")),
            (2, 43, "shutdown", Value::Null, Some("unsupported_protocol")),
            (1, 44, "channel.send_file", Value::Null, Some("unsupported_method")),
            (1, 45, "channel.next_event", Value::Null, Some("bad_params")),
            (1, 46, "shutdown", Value::Null, None),
        ] {
            let request = json!({"protocol_version": version, "request_id": id, "method": method, "params": params});
            let mut encoded = serde_json::to_vec(&request).unwrap();
            encoded.push(b'\n');
            input.write_all(&encoded).await.unwrap();
            let frame = read_protocol_frame(&mut output).await.unwrap().unwrap();
            let response: ProtocolResponse = serde_json::from_slice(&frame).unwrap();
            assert_eq!(response.protocol_version, 1);
            assert_eq!(response.request_id, id);
            assert_eq!(response.ok, code.is_none());
            assert!(response.result.is_null());
            assert_eq!(response.error_code.as_deref(), code);
        }
        // Keep stdin open: exit must be due to `shutdown`, not an EOF.
        assert!(child.wait().await.unwrap().success());
        assert!(read_protocol_frame(&mut output).await.unwrap().is_none());
        assert!(child.wait_with_output().await.unwrap().stderr.is_empty());
    })
    .await
    .unwrap();
}

#[cfg(feature = "synthetic-fixture")]
#[tokio::test]
async fn enabled_fixture_emits_one_event_only_after_a_valid_poll() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use emo_core::{Envelope, MessageKind};
    use zeroize::{Zeroize, Zeroizing};

    let mut child = Command::new(BINARY)
        .env_clear()
        .env("EMO_MATRIX_PILOT_SYNTHETIC_FIXTURE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        for (id, method, params, expected_error) in [
            (1, "channel.next_event", Value::Null, Some("bad_params")),
            (2, "channel.send_text", Value::Null, Some("not_permitted")),
            (3, "channel.next_event", json!({"wait_ms": 1}), None),
            (4, "channel.next_event", json!({"wait_ms": 1}), None),
            (5, "shutdown", Value::Null, None),
        ] {
            let mut encoded = serde_json::to_vec(&json!({
                "protocol_version": 1, "request_id": id, "method": method, "params": params,
            }))
            .unwrap();
            encoded.push(b'\n');
            input.write_all(&encoded).await.unwrap();
            let frame = read_protocol_frame(&mut output).await.unwrap().unwrap();
            let mut response: ProtocolResponse = serde_json::from_slice(&frame).unwrap();
            assert_eq!(response.protocol_version, 1);
            assert_eq!(response.request_id, id);
            assert_eq!(response.ok, expected_error.is_none());
            assert_eq!(response.error_code.as_deref(), expected_error);
            if id != 3 {
                assert!(response.result.is_null(), "unexpected fixture event");
                continue;
            }
            let envelope: Envelope =
                serde_json::from_value(response.result["envelope"].take()).unwrap();
            assert!(envelope.validate().is_ok());
            assert_eq!(envelope.source, ID);
            assert_eq!(envelope.kind, MessageKind::Text);
            assert_eq!(envelope.conversation_id, "!synthetic:example.invalid");
            let Value::String(encoded_body) = response.result["body_base64"].take() else {
                panic!("missing fixture body");
            };
            let mut encoded_body = Zeroizing::new(encoded_body);
            let body = Zeroizing::new(STANDARD.decode(encoded_body.as_bytes()).unwrap());
            encoded_body.zeroize();
            assert_eq!(body.len(), 64);
            assert_eq!(body.len(), envelope.size);
            assert!(body.iter().all(u8::is_ascii_hexdigit));
        }
        assert!(child.wait().await.unwrap().success());
    })
    .await
    .unwrap();
}
