//! Tiny standalone Channel Plugin Protocol v1 binary for E2E & conformance tests.
//! Speaks pure NDJSON over stdio. Never writes message bodies to disk.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use emo_proto::{
    AuthChallengeKind, AuthFieldSpec, Envelope, HostToPlugin, MessageKind, MessageView,
    PROTOCOL_VERSION, PluginActionSpec, PluginContact, PluginConversation, PluginToHost,
};
#[cfg(unix)]
use emo_proto::{PluginContactKind, PluginConversationKind};
#[cfg(unix)]
use serde::Deserialize;
#[cfg(unix)]
use serde::Serialize;
use serde_json::{Value, json};

#[cfg(unix)]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecordedSend {
    request_id: String,
    conversation_id: String,
    text: String,
    reply_to: Option<String>,
    message_id: String,
    timestamp_ms: i64,
}

#[cfg(unix)]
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
    CheckEnv {
        keys: Vec<String>,
    },
    SeedConversation {
        conversation_id: String,
        title: String,
        #[serde(default = "default_conv_kind")]
        kind: PluginConversationKind,
        #[serde(default)]
        unread_count: u32,
        #[serde(default)]
        last_activity_ms: Option<i64>,
        #[serde(default)]
        avatar: Option<String>,
        #[serde(default)]
        owner_name: Option<String>,
        #[serde(default)]
        owner_avatar: Option<String>,
    },
    SeedContact {
        contact_id: String,
        display_name: String,
        #[serde(default = "default_contact_kind")]
        kind: PluginContactKind,
        #[serde(default)]
        handle: Option<String>,
        #[serde(default)]
        avatar: Option<String>,
    },
    SeedHistory {
        conversation_id: String,
        #[serde(default = "default_sender")]
        sender_hash: String,
        text: String,
        #[serde(default)]
        message_id: Option<String>,
        #[serde(default)]
        timestamp_ms: Option<i64>,
    },
}

#[cfg(unix)]
fn default_conv_kind() -> PluginConversationKind {
    PluginConversationKind::Direct
}

#[cfg(unix)]
fn default_contact_kind() -> PluginContactKind {
    PluginContactKind::Friend
}

#[derive(Default)]
struct InMemoryDirectory {
    conversations: Vec<PluginConversation>,
    contacts: Vec<PluginContact>,
    history: BTreeMap<String, Vec<MessageView>>,
}

#[cfg(unix)]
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
    channel_id: String,
    stdout: Arc<Mutex<io::Stdout>>,
    sent: Arc<Mutex<Vec<RecordedSend>>>,
    directory: Arc<Mutex<InMemoryDirectory>>,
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
            let directory = Arc::clone(&directory);
            let seq = Arc::clone(&seq);
            let channel_id = channel_id.clone();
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
                                source: channel_id.clone(),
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
                        Ok(ControlCmd::CheckEnv { keys }) => {
                            let mut env_map = BTreeMap::new();
                            for k in keys {
                                env_map.insert(k.clone(), std::env::var(&k).ok());
                            }
                            json!({ "ok": true, "env": env_map })
                        }
                        Ok(ControlCmd::SeedConversation {
                            conversation_id,
                            title,
                            kind,
                            unread_count,
                            last_activity_ms,
                            avatar,
                            owner_name,
                            owner_avatar,
                        }) => {
                            let mut dir = directory.lock().expect("dir lock poisoned");
                            dir.conversations
                                .retain(|c| c.conversation_id != conversation_id);
                            dir.conversations.push(PluginConversation {
                                conversation_id,
                                title,
                                kind,
                                unread_count,
                                last_activity_ms: last_activity_ms.or_else(|| Some(now_ms())),
                                avatar,
                                owner_name,
                                owner_avatar,
                            });
                            json!({ "ok": true })
                        }
                        Ok(ControlCmd::SeedContact {
                            contact_id,
                            display_name,
                            kind,
                            handle,
                            avatar,
                        }) => {
                            let mut dir = directory.lock().expect("dir lock poisoned");
                            dir.contacts.retain(|c| c.contact_id != contact_id);
                            dir.contacts.push(PluginContact {
                                contact_id,
                                display_name,
                                kind,
                                handle,
                                avatar,
                            });
                            json!({ "ok": true })
                        }
                        Ok(ControlCmd::SeedHistory {
                            conversation_id,
                            sender_hash,
                            text,
                            message_id,
                            timestamp_ms,
                        }) => {
                            let n = seq.fetch_add(1, Ordering::Relaxed) + 1;
                            let msg_id = message_id.unwrap_or_else(|| format!("lb_hist_{n}"));
                            let ts = timestamp_ms.unwrap_or_else(now_ms);
                            let view = MessageView {
                                seq: n,
                                envelope: Envelope {
                                    source: channel_id.clone(),
                                    conversation_id: conversation_id.clone(),
                                    message_id: msg_id.clone(),
                                    timestamp_ms: ts,
                                    sender_hash,
                                    kind: MessageKind::Text,
                                    size: text.len(),
                                    reply_to: None,
                                    mentions: Vec::new(),
                                },
                                text: Some(text),
                            };
                            let mut dir = directory.lock().expect("dir lock poisoned");
                            dir.history.entry(conversation_id).or_default().push(view);
                            json!({ "ok": true, "message_id": msg_id })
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

fn infer_plugin_id() -> String {
    std::env::args()
        .next()
        .and_then(|arg| {
            std::path::Path::new(&arg)
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("emo-plugin-"))
                .map(|s| s.to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "loopback".to_string())
}

struct LoopbackAuthState {
    mode: String,
    polls: u32,
    account: Option<String>,
}

fn main() {
    let plugin_id = infer_plugin_id();
    let stdout = Arc::new(Mutex::new(io::stdout()));
    #[cfg(unix)]
    let sent: Arc<Mutex<Vec<RecordedSend>>> = Arc::new(Mutex::new(Vec::new()));
    let directory: Arc<Mutex<InMemoryDirectory>> =
        Arc::new(Mutex::new(InMemoryDirectory::default()));
    let seq = Arc::new(AtomicU64::new(0));
    let mut connected = false;
    #[cfg(unix)]
    let mut control_started = false;
    let mut auth_state: Option<LoopbackAuthState> = None;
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
                        plugin_id: plugin_id.clone(),
                        channel_id: plugin_id.clone(),
                        display_name: "Loopback".into(),
                        capabilities: vec![
                            "receive_text".into(),
                            "send_text".into(),
                            "auth_qr".into(),
                            "auth_discover".into(),
                            "list_conversations".into(),
                            "list_contacts".into(),
                            "fetch_messages".into(),
                        ],
                        actions: vec![
                            PluginActionSpec {
                                name: "ping_ext".into(),
                                description: "Sample non-privileged loopback extension action"
                                    .into(),
                                input_schema: json!({
                                    "type": "object",
                                    "properties": { "message": { "type": "string" } }
                                }),
                                requires_approval: false,
                            },
                            PluginActionSpec {
                                name: "publish_ext".into(),
                                description: "Sample privileged loopback extension action requiring explicit human approval"
                                    .into(),
                                input_schema: json!({
                                    "type": "object",
                                    "properties": { "title": { "type": "string" } }
                                }),
                                requires_approval: true,
                            },
                        ],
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
                        plugin_id.clone(),
                        Arc::clone(&stdout),
                        Arc::clone(&sent),
                        Arc::clone(&directory),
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
                #[cfg(unix)]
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
                        source: plugin_id.clone(),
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
            HostToPlugin::AuthStart { request_id, params } => {
                let mode = params
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("qr")
                    .to_string();
                if mode == "fields" {
                    let account = params
                        .get("account")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let secret = params
                        .get("secret")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    if let (Some(acc), Some(sec)) = (account.clone(), secret) {
                        let mut secrets = BTreeMap::new();
                        secrets.insert("EMO_LOOPBACK_ACCOUNT".into(), acc);
                        secrets.insert("EMO_LOOPBACK_SECRET".into(), sec);
                        let _ = emit_frame(
                            &stdout,
                            &PluginToHost::AuthComplete {
                                request_id,
                                secrets,
                                detail: Some("Loopback fields configured".into()),
                            },
                        );
                    } else {
                        auth_state = Some(LoopbackAuthState {
                            mode,
                            polls: 0,
                            account: account.clone(),
                        });
                        let mut fields = Vec::new();
                        if account.is_none() {
                            fields.push(AuthFieldSpec {
                                key: "account".into(),
                                label: "Loopback Account".into(),
                                secret: false,
                                required: true,
                                default_value: None,
                                placeholder: Some("demo@example.invalid".into()),
                            });
                        }
                        fields.push(AuthFieldSpec {
                            key: "secret".into(),
                            label: "Loopback Secret".into(),
                            secret: true,
                            required: true,
                            default_value: None,
                            placeholder: None,
                        });
                        let _ = emit_frame(
                            &stdout,
                            &PluginToHost::AuthChallenge {
                                request_id,
                                session_id: "lb_fields_1".into(),
                                kind: AuthChallengeKind::Fields,
                                status: Some("needs_input".into()),
                                qr_url: None,
                                oauth_url: None,
                                fields,
                                detail: Some("Enter loopback account credentials".into()),
                            },
                        );
                    }
                } else {
                    auth_state = Some(LoopbackAuthState {
                        mode: "qr".into(),
                        polls: 0,
                        account: None,
                    });
                    let qr_url = params
                        .get("qr_url")
                        .and_then(Value::as_str)
                        .unwrap_or("https://loopback.invalid/auth/qr/session-1")
                        .to_string();
                    let _ = emit_frame(
                        &stdout,
                        &PluginToHost::AuthChallenge {
                            request_id,
                            session_id: "lb_qr_1".into(),
                            kind: AuthChallengeKind::Qr,
                            status: Some("wait".into()),
                            qr_url: Some(qr_url),
                            oauth_url: None,
                            fields: Vec::new(),
                            detail: Some("Scan test QR code to authenticate".into()),
                        },
                    );
                }
            }
            HostToPlugin::AuthPoll {
                request_id,
                session_id,
                params,
            } => {
                let Some(state) = auth_state.as_mut() else {
                    let _ = emit_frame(
                        &stdout,
                        &PluginToHost::AuthError {
                            request_id,
                            error: "no active auth session".into(),
                            retryable: false,
                        },
                    );
                    continue;
                };
                if state.mode == "fields" {
                    let account = params
                        .get("account")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .or_else(|| state.account.clone());
                    let secret = params
                        .get("secret")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    if let (Some(acc), Some(sec)) = (account, secret) {
                        let mut secrets = BTreeMap::new();
                        secrets.insert("EMO_LOOPBACK_ACCOUNT".into(), acc);
                        secrets.insert("EMO_LOOPBACK_SECRET".into(), sec);
                        auth_state = None;
                        let _ = emit_frame(
                            &stdout,
                            &PluginToHost::AuthComplete {
                                request_id,
                                secrets,
                                detail: Some("Loopback fields configured".into()),
                            },
                        );
                    } else {
                        let _ = emit_frame(
                            &stdout,
                            &PluginToHost::AuthError {
                                request_id,
                                error: "account and secret are required".into(),
                                retryable: true,
                            },
                        );
                    }
                } else {
                    state.polls += 1;
                    let force_confirm = params
                        .get("confirm")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if state.polls == 1 && !force_confirm {
                        let _ = emit_frame(
                            &stdout,
                            &PluginToHost::AuthChallenge {
                                request_id,
                                session_id,
                                kind: AuthChallengeKind::Qr,
                                status: Some("scanned".into()),
                                qr_url: None,
                                oauth_url: None,
                                fields: Vec::new(),
                                detail: Some("QR scanned; awaiting confirmation".into()),
                            },
                        );
                    } else {
                        let mut secrets = BTreeMap::new();
                        secrets.insert(
                            "EMO_LOOPBACK_TOKEN".into(),
                            "LOOPBACK_QR_SECRET_TOKEN_987654".into(),
                        );
                        secrets.insert("EMO_LOOPBACK_USER".into(), "loopback_owner_1".into());
                        auth_state = None;
                        let _ = emit_frame(
                            &stdout,
                            &PluginToHost::AuthComplete {
                                request_id,
                                secrets,
                                detail: Some("QR login confirmed".into()),
                            },
                        );
                    }
                }
            }
            HostToPlugin::ListConversations { request_id, limit } => {
                let mut convs = directory
                    .lock()
                    .expect("dir lock poisoned")
                    .conversations
                    .clone();
                if let Some(lim) = limit {
                    convs.truncate(lim);
                }
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Conversations {
                        request_id,
                        conversations: convs,
                        error: None,
                    },
                );
            }
            HostToPlugin::ListContacts {
                request_id,
                query,
                limit,
            } => {
                let q_lower = query.as_deref().map(str::to_ascii_lowercase);
                let mut contacts: Vec<PluginContact> = directory
                    .lock()
                    .expect("dir lock poisoned")
                    .contacts
                    .iter()
                    .filter(|c| {
                        let Some(ref q) = q_lower else {
                            return true;
                        };
                        c.display_name.to_ascii_lowercase().contains(q)
                            || c.contact_id.to_ascii_lowercase().contains(q)
                            || c.handle
                                .as_deref()
                                .is_some_and(|h| h.to_ascii_lowercase().contains(q))
                    })
                    .cloned()
                    .collect();
                if let Some(lim) = limit {
                    contacts.truncate(lim);
                }
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Contacts {
                        request_id,
                        contacts,
                        error: None,
                    },
                );
            }
            HostToPlugin::FetchMessages {
                request_id,
                conversation_id,
                limit,
            } => {
                let mut msgs = directory
                    .lock()
                    .expect("dir lock poisoned")
                    .history
                    .get(&conversation_id)
                    .cloned()
                    .unwrap_or_default();
                if let Some(lim) = limit
                    && msgs.len() > lim
                {
                    let start = msgs.len() - lim;
                    msgs = msgs.split_off(start);
                }
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Messages {
                        request_id,
                        conversation_id,
                        messages: msgs,
                        error: None,
                    },
                );
            }
            HostToPlugin::InvokeAction {
                request_id,
                action,
                params,
            } => match action.as_str() {
                "ping_ext" => {
                    let echo = params
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("pong");
                    let _ = emit_frame(
                        &stdout,
                        &PluginToHost::ActionResult {
                            request_id,
                            ok: true,
                            data: Some(json!({ "pong": true, "echo": echo })),
                            error: None,
                        },
                    );
                }
                "publish_ext" => {
                    let title = params
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("untitled");
                    let _ = emit_frame(
                        &stdout,
                        &PluginToHost::ActionResult {
                            request_id,
                            ok: true,
                            data: Some(json!({ "published": true, "title": title })),
                            error: None,
                        },
                    );
                }
                other => {
                    let _ = emit_frame(
                        &stdout,
                        &PluginToHost::ActionResult {
                            request_id,
                            ok: false,
                            data: None,
                            error: Some(format!("unknown action `{other}`")),
                        },
                    );
                }
            },
        }
    }
}
