//! Tiny standalone Channel Plugin Protocol v1 binary for E2E & conformance tests.
//! Speaks pure NDJSON over stdio. Never writes message bodies to disk.

use std::io::{self, BufRead, BufReader, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use emo_proto::{Envelope, HostToPlugin, MessageKind, PROTOCOL_VERSION, PluginToHost};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecordedSend {
    request_id: String,
    conversation_id: String,
    text: String,
    reply_to: Option<String>,
    message_id: String,
    timestamp_ms: i64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum ControlCmd {
    Ping,
    EmitInbound {
        conversation_id: String,
        #[serde(default = "default_sender")]
        sender_hash: String,
        text: String,
        #[serde(default)]
        message_id: Option<String>,
    },
    ListSent,
}

fn default_sender() -> String {
    "sha256:loopback-user".to_string()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn emit_frame(stdout: &Arc<Mutex<io::Stdout>>, frame: &PluginToHost) -> io::Result<()> {
    let mut line = serde_json::to_vec(frame).map_err(io::Error::other)?;
    line.push(b'\n');
    let mut out = stdout.lock().expect("stdout lock poisoned");
    out.write_all(&line)?;
    out.flush()
}

#[cfg(unix)]
fn start_control_socket(
    sock_path: String,
    stdout: Arc<Mutex<io::Stdout>>,
    sent: Arc<Mutex<Vec<RecordedSend>>>,
    seq: Arc<AtomicU64>,
) {
    use std::os::unix::net::UnixListener;

    let _ = std::fs::remove_file(&sock_path);
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(_) => return,
    };

    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let stdout = Arc::clone(&stdout);
            let sent = Arc::clone(&sent);
            let seq = Arc::clone(&seq);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(match stream.try_clone() {
                    Ok(s) => s,
                    Err(_) => return,
                });
                let mut writer = stream;
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    let reply = match serde_json::from_str::<ControlCmd>(line.trim()) {
                        Ok(ControlCmd::Ping) => json!({ "ok": true }),
                        Ok(ControlCmd::EmitInbound {
                            conversation_id,
                            sender_hash,
                            text,
                            message_id,
                        }) => {
                            let id = message_id.unwrap_or_else(|| {
                                let n = seq.fetch_add(1, Ordering::Relaxed) + 1;
                                format!("lb_in_{n}")
                            });
                            let envelope = Envelope {
                                source: "loopback".into(),
                                conversation_id,
                                message_id: id.clone(),
                                timestamp_ms: now_ms(),
                                sender_hash,
                                kind: MessageKind::Text,
                                size: text.len(),
                                reply_to: None,
                                mentions: vec![],
                            };
                            let frame = PluginToHost::Inbound { envelope, text };
                            match emit_frame(&stdout, &frame) {
                                Ok(()) => json!({ "ok": true, "message_id": id }),
                                Err(err) => json!({ "ok": false, "error": err.to_string() }),
                            }
                        }
                        Ok(ControlCmd::ListSent) => {
                            let items = sent.lock().expect("sent lock poisoned").clone();
                            json!({ "ok": true, "sent": items })
                        }
                        Err(err) => json!({ "ok": false, "error": err.to_string() }),
                    };
                    let mut bytes = serde_json::to_vec(&reply).unwrap_or_default();
                    bytes.push(b'\n');
                    if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                        break;
                    }
                    line.clear();
                }
            });
        }
    });
}

fn main() {
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let sent: Arc<Mutex<Vec<RecordedSend>>> = Arc::new(Mutex::new(Vec::new()));
    let seq = Arc::new(AtomicU64::new(0));
    let mut connected = false;
    let mut control_started = false;
    let echo_mode = matches!(
        std::env::var("EMO_LOOPBACK_ECHO").as_deref(),
        Ok("1" | "true")
    );

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();

    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if n == 0 || line.trim().is_empty() {
            continue;
        }
        let frame: HostToPlugin = match serde_json::from_str(line.trim()) {
            Ok(f) => f,
            Err(_) => continue,
        };

        match frame {
            HostToPlugin::Hello { .. } => {
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        plugin_id: "loopback".into(),
                        channel_id: "loopback".into(),
                        display_name: "Loopback".into(),
                        capabilities: vec!["receive_text".into(), "send_text".into()],
                    },
                );
            }
            HostToPlugin::Connect { .. } => {
                connected = true;
                #[cfg(unix)]
                if !control_started
                    && let Ok(sock_path) = std::env::var("EMO_LOOPBACK_CONTROL_SOCK")
                    && !sock_path.is_empty()
                {
                    start_control_socket(
                        sock_path,
                        Arc::clone(&stdout),
                        Arc::clone(&sent),
                        Arc::clone(&seq),
                    );
                    control_started = true;
                }
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Status {
                        request_id: None,
                        connected: true,
                        detail: Some("connected".into()),
                    },
                );
            }
            HostToPlugin::Send {
                request_id,
                conversation_id,
                text,
                reply_to,
            } => {
                let ts = now_ms();
                let n = seq.fetch_add(1, Ordering::Relaxed) + 1;
                let msg_id = format!("lb_out_{n}");
                sent.lock().expect("sent lock poisoned").push(RecordedSend {
                    request_id: request_id.clone(),
                    conversation_id: conversation_id.clone(),
                    text: text.clone(),
                    reply_to: reply_to.clone(),
                    message_id: msg_id.clone(),
                    timestamp_ms: ts,
                });
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::SendResult {
                        request_id,
                        ok: true,
                        message_id: Some(msg_id),
                        timestamp_ms: Some(ts),
                        error: None,
                    },
                );
                if echo_mode {
                    let echo_id = format!("lb_echo_{}", seq.fetch_add(1, Ordering::Relaxed) + 1);
                    let env = Envelope {
                        source: "loopback".into(),
                        conversation_id,
                        message_id: echo_id,
                        timestamp_ms: now_ms(),
                        sender_hash: "sha256:loopback-echo".into(),
                        kind: MessageKind::Text,
                        size: text.len(),
                        reply_to,
                        mentions: vec![],
                    };
                    let _ = emit_frame(
                        &stdout,
                        &PluginToHost::Inbound {
                            envelope: env,
                            text,
                        },
                    );
                }
            }
            HostToPlugin::Status { request_id } => {
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Status {
                        request_id: Some(request_id),
                        connected,
                        detail: Some(if connected { "ok" } else { "disconnected" }.into()),
                    },
                );
            }
            HostToPlugin::Shutdown { .. } => {
                let _ = emit_frame(&stdout, &PluginToHost::Shutdown { ok: true });
                break;
            }
        }
    }
}
