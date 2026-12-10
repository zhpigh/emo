use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use emo_proto::{
    AuthChallengeKind, HostToPlugin, MAX_FRAME_BYTES, MessageView, PROTOCOL_VERSION, PluginContact,
    PluginConversation, PluginToHost,
};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc};

use crate::common::{
    CHANNEL_ID, DISPLAY_NAME, PLUGIN_ID, plugin_capabilities, whatsapp_action_specs,
};
use crate::config::{WhatsAppMode, WhatsAppWebConfig};
use crate::desktop::{DesktopWhatsAppSession, probe_or_auto_launch_desktop};
use crate::whatsapp::{WebAuthState, WhatsAppWebSession};

enum ActiveBackend {
    Desktop(Arc<DesktopWhatsAppSession>),
    Web(Arc<WhatsAppWebSession>),
}

impl ActiveBackend {
    fn label(&self) -> &'static str {
        match self {
            Self::Desktop(_) => "desktop",
            Self::Web(_) => "web",
        }
    }

    fn is_connected(&self) -> bool {
        match self {
            Self::Desktop(s) => s.is_connected(),
            Self::Web(s) => s.is_connected(),
        }
    }

    async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, String> {
        match self {
            Self::Desktop(s) => s.list_conversations(limit).await,
            Self::Web(s) => s.list_conversations(limit).await,
        }
    }

    async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PluginContact>, String> {
        match self {
            Self::Desktop(s) => s.list_contacts(query, limit).await,
            Self::Web(s) => s.list_contacts(query, limit).await,
        }
    }

    async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageView>, String> {
        match self {
            Self::Desktop(s) => s.fetch_messages(conversation_id, limit).await,
            Self::Web(s) => s.fetch_messages(conversation_id, limit).await,
        }
    }

    async fn send(
        &self,
        conversation_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(String, i64), String> {
        match self {
            Self::Desktop(s) => s.send(conversation_id, text, reply_to).await,
            Self::Web(s) => s.send(conversation_id, text, reply_to).await,
        }
    }

    async fn mark_read(&self, conversation_id: &str) -> Result<Value, String> {
        match self {
            Self::Desktop(s) => s.mark_read(conversation_id).await,
            Self::Web(s) => s.mark_read(conversation_id).await,
        }
    }

    async fn react_message(
        &self,
        conversation_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<Value, String> {
        match self {
            Self::Desktop(s) => s.react_message(conversation_id, message_id, emoji).await,
            Self::Web(s) => s.react_message(conversation_id, message_id, emoji).await,
        }
    }

    async fn list_statuses(&self, limit: Option<usize>) -> Result<Value, String> {
        match self {
            Self::Desktop(s) => s.list_statuses(limit).await,
            Self::Web(s) => s.list_statuses(limit).await,
        }
    }

    async fn shutdown(&self) {
        match self {
            Self::Desktop(s) => s.shutdown().await,
            Self::Web(s) => s.shutdown().await,
        }
    }
}

struct ActiveAuth {
    session_id: String,
    session: WhatsAppWebSession,
}

struct SharedState {
    connected: AtomicBool,
    detail: Mutex<String>,
    backend: Mutex<Option<Arc<ActiveBackend>>>,
    auth: Mutex<Option<ActiveAuth>>,
    auth_seq: AtomicU64,
}

impl SharedState {
    fn new() -> Self {
        Self {
            connected: AtomicBool::new(false),
            detail: Mutex::new("disconnected".to_owned()),
            backend: Mutex::new(None),
            auth: Mutex::new(None),
            auth_seq: AtomicU64::new(1),
        }
    }
}

async fn emit_frame(tx: &mpsc::Sender<PluginToHost>, frame: PluginToHost) {
    let _ = tx.send(frame).await;
}

/// Runs the Channel Plugin Protocol v1 NDJSON stdio loop for personal WhatsApp.
/// Zero message bodies are ever persisted to disk or written to logs.
pub async fn run_protocol<R, W>(reader: R, mut writer: W) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::channel::<PluginToHost>(256);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            let Ok(mut line) = serde_json::to_vec(&frame) else {
                continue;
            };
            if line.len() + 1 > MAX_FRAME_BYTES {
                continue;
            }
            line.push(b'\n');
            if writer.write_all(&line).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });

    let state = Arc::new(SharedState::new());
    let mut lines = BufReader::new(reader);
    let mut buf = Vec::new();

    loop {
        buf.clear();
        let n = match read_bounded_line(&mut lines, &mut buf, MAX_FRAME_BYTES).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if n == 0 || buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let frame: HostToPlugin = match serde_json::from_slice(&buf) {
            Ok(f) => f,
            Err(_) => continue,
        };

        match frame {
            HostToPlugin::Hello {
                protocol_version, ..
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    emit_frame(&out_tx, PluginToHost::Shutdown { ok: false }).await;
                    break;
                }
                emit_frame(
                    &out_tx,
                    PluginToHost::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        plugin_id: PLUGIN_ID.to_owned(),
                        channel_id: CHANNEL_ID.to_owned(),
                        display_name: DISPLAY_NAME.to_owned(),
                        capabilities: plugin_capabilities(),
                        actions: whatsapp_action_specs(),
                    },
                )
                .await;
            }
            HostToPlugin::AuthStart { request_id, params } => {
                handle_auth_start(&state, &out_tx, request_id, &params).await;
            }
            HostToPlugin::AuthPoll {
                request_id,
                session_id,
                ..
            } => {
                handle_auth_poll(&state, &out_tx, request_id, &session_id).await;
            }
            HostToPlugin::Connect { config, .. } => {
                handle_connect(&state, &out_tx, &config).await;
            }
            HostToPlugin::Status { request_id } => {
                let backend = state.backend.lock().await.clone();
                let connected = match backend {
                    Some(ref b) => {
                        let alive = b.is_connected();
                        state.connected.store(alive, Ordering::SeqCst);
                        alive
                    }
                    None => false,
                };
                let detail = state.detail.lock().await.clone();
                emit_frame(
                    &out_tx,
                    PluginToHost::Status {
                        request_id: Some(request_id),
                        connected,
                        detail: Some(detail),
                    },
                )
                .await;
            }
            HostToPlugin::ListConversations { request_id, limit } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let backend = state.backend.lock().await.clone();
                    let frame = match backend {
                        Some(b) => match b.list_conversations(limit).await {
                            Ok(conversations) => PluginToHost::Conversations {
                                request_id,
                                conversations,
                                error: None,
                            },
                            Err(err) => PluginToHost::Conversations {
                                request_id,
                                conversations: Vec::new(),
                                error: Some(err),
                            },
                        },
                        None => PluginToHost::Conversations {
                            request_id,
                            conversations: Vec::new(),
                            error: Some("WhatsApp plugin is not connected".into()),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::ListContacts {
                request_id,
                query,
                limit,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let backend = state.backend.lock().await.clone();
                    let frame = match backend {
                        Some(b) => match b.list_contacts(query.as_deref(), limit).await {
                            Ok(contacts) => PluginToHost::Contacts {
                                request_id,
                                contacts,
                                error: None,
                            },
                            Err(err) => PluginToHost::Contacts {
                                request_id,
                                contacts: Vec::new(),
                                error: Some(err),
                            },
                        },
                        None => PluginToHost::Contacts {
                            request_id,
                            contacts: Vec::new(),
                            error: Some("WhatsApp plugin is not connected".into()),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::FetchMessages {
                request_id,
                conversation_id,
                limit,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let backend = state.backend.lock().await.clone();
                    let frame = match backend {
                        Some(b) => match b.fetch_messages(&conversation_id, limit).await {
                            Ok(messages) => PluginToHost::Messages {
                                request_id,
                                conversation_id,
                                messages,
                                error: None,
                            },
                            Err(err) => PluginToHost::Messages {
                                request_id,
                                conversation_id,
                                messages: Vec::new(),
                                error: Some(err),
                            },
                        },
                        None => PluginToHost::Messages {
                            request_id,
                            conversation_id,
                            messages: Vec::new(),
                            error: Some("WhatsApp plugin is not connected".into()),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::Send {
                request_id,
                conversation_id,
                text,
                reply_to,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let backend = state.backend.lock().await.clone();
                    let frame = match backend {
                        Some(b) => match b.send(&conversation_id, &text, reply_to.as_deref()).await
                        {
                            Ok((msg_id, ts)) => PluginToHost::SendResult {
                                request_id,
                                ok: true,
                                message_id: Some(msg_id),
                                timestamp_ms: Some(ts),
                                error: None,
                            },
                            Err(err) => PluginToHost::SendResult {
                                request_id,
                                ok: false,
                                message_id: None,
                                timestamp_ms: None,
                                error: Some(err),
                            },
                        },
                        None => PluginToHost::SendResult {
                            request_id,
                            ok: false,
                            message_id: None,
                            timestamp_ms: None,
                            error: Some("WhatsApp plugin is not connected".into()),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::InvokeAction {
                request_id,
                action,
                params,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let frame = handle_invoke_action(&state, request_id, &action, &params).await;
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::Shutdown { .. } => {
                shutdown_all(&state).await;
                emit_frame(&out_tx, PluginToHost::Shutdown { ok: true }).await;
                break;
            }
        }
    }

    shutdown_all(&state).await;
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

async fn handle_auth_start(
    state: &Arc<SharedState>,
    out_tx: &mpsc::Sender<PluginToHost>,
    request_id: String,
    params: &Value,
) {
    close_active_auth(state).await;

    let cfg = match WhatsAppWebConfig::from_env_and_params(params) {
        Ok(c) => c,
        Err(err) => {
            emit_frame(
                out_tx,
                PluginToHost::AuthError {
                    request_id,
                    error: err,
                    retryable: false,
                },
            )
            .await;
            return;
        }
    };

    // Zero-relogin Priority 1: if local WhatsApp.app is already running (or auto-launched
    // silently in the background when installed) and logged in, complete auth immediately
    // without QR scan!
    if matches!(cfg.mode, WhatsAppMode::Auto | WhatsAppMode::Desktop) {
        let probe = probe_or_auto_launch_desktop(cfg.auto_launch, cfg.auto_launch_wait).await;
        if probe.logged_in {
            let mut secrets = BTreeMap::new();
            secrets.insert("EMO_WHATSAPP_AUTH_SOURCE".into(), "desktop_local".into());
            emit_frame(
                out_tx,
                PluginToHost::AuthComplete {
                    request_id,
                    secrets,
                    detail: Some(
                        "Authenticated via already-logged-in local WhatsApp.app (zero re-login)"
                            .into(),
                    ),
                },
            )
            .await;
            return;
        }
        if cfg.mode == WhatsAppMode::Desktop {
            emit_frame(
                out_tx,
                PluginToHost::AuthError {
                    request_id,
                    error: format!(
                        "EMO_WHATSAPP_MODE=desktop requires local logged-in WhatsApp.app ({})",
                        probe.detail
                    ),
                    retryable: true,
                },
            )
            .await;
            return;
        }
    }

    // Priority 2: isolated headless CDP WhatsApp Web Multi-Device QR auth.
    let session = match WhatsAppWebSession::launch_for_auth(&cfg).await {
        Ok(s) => s,
        Err(err) => {
            emit_frame(
                out_tx,
                PluginToHost::AuthError {
                    request_id,
                    error: err,
                    retryable: false,
                },
            )
            .await;
            return;
        }
    };

    let initial_wait = cfg.startup_timeout.min(Duration::from_secs(12));
    match session.wait_initial_auth_state(initial_wait).await {
        Ok(WebAuthState::Authenticated) => {
            session.shutdown().await;
            let mut secrets = BTreeMap::new();
            secrets.insert("EMO_WHATSAPP_AUTH_SOURCE".into(), "web_profile".into());
            emit_frame(
                out_tx,
                PluginToHost::AuthComplete {
                    request_id,
                    secrets,
                    detail: Some(
                        "WhatsApp Web session already authenticated in isolated profile".into(),
                    ),
                },
            )
            .await;
        }
        Ok(WebAuthState::QrReady(qr_data)) => {
            let sid = format!("wa_auth_{}", state.auth_seq.fetch_add(1, Ordering::Relaxed));
            *state.auth.lock().await = Some(ActiveAuth {
                session_id: sid.clone(),
                session,
            });
            emit_frame(
                out_tx,
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: sid,
                    kind: AuthChallengeKind::Qr,
                    status: Some("waiting_scan".into()),
                    qr_url: Some(qr_data),
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some(
                        "Scan this QR code in WhatsApp -> Linked Devices -> Link a Device".into(),
                    ),
                },
            )
            .await;
        }
        Ok(WebAuthState::Syncing) => {
            let sid = format!("wa_auth_{}", state.auth_seq.fetch_add(1, Ordering::Relaxed));
            *state.auth.lock().await = Some(ActiveAuth {
                session_id: sid.clone(),
                session,
            });
            emit_frame(
                out_tx,
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: sid,
                    kind: AuthChallengeKind::Qr,
                    status: Some("syncing".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some("WhatsApp Web is syncing your chats...".into()),
                },
            )
            .await;
        }
        Ok(WebAuthState::QrExpired | WebAuthState::Loading) => {
            let sid = format!("wa_auth_{}", state.auth_seq.fetch_add(1, Ordering::Relaxed));
            *state.auth.lock().await = Some(ActiveAuth {
                session_id: sid.clone(),
                session,
            });
            emit_frame(
                out_tx,
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: sid,
                    kind: AuthChallengeKind::Qr,
                    status: Some("loading".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some("Waiting for WhatsApp Web QR code...".into()),
                },
            )
            .await;
        }
        Err(err) => {
            session.shutdown().await;
            emit_frame(
                out_tx,
                PluginToHost::AuthError {
                    request_id,
                    error: err,
                    retryable: false,
                },
            )
            .await;
        }
    }
}

async fn handle_auth_poll(
    state: &Arc<SharedState>,
    out_tx: &mpsc::Sender<PluginToHost>,
    request_id: String,
    session_id: &str,
) {
    let mut auth_guard = state.auth.lock().await;
    let Some(active) = auth_guard.as_ref() else {
        emit_frame(
            out_tx,
            PluginToHost::AuthError {
                request_id,
                error: "no active WhatsApp auth session".into(),
                retryable: false,
            },
        )
        .await;
        return;
    };
    if active.session_id != session_id {
        emit_frame(
            out_tx,
            PluginToHost::AuthError {
                request_id,
                error: "auth session_id mismatch".into(),
                retryable: false,
            },
        )
        .await;
        return;
    }

    match active.session.detect_auth_state().await {
        Ok(WebAuthState::Authenticated) => {
            if let Some(done) = auth_guard.take() {
                done.session.shutdown().await;
            }
            drop(auth_guard);
            let mut secrets = BTreeMap::new();
            secrets.insert("EMO_WHATSAPP_AUTH_SOURCE".into(), "web_profile".into());
            emit_frame(
                out_tx,
                PluginToHost::AuthComplete {
                    request_id,
                    secrets,
                    detail: Some("WhatsApp Web Multi-Device session linked and synced".into()),
                },
            )
            .await;
        }
        Ok(WebAuthState::QrReady(qr_data)) => {
            let sid = active.session_id.clone();
            drop(auth_guard);
            emit_frame(
                out_tx,
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: sid,
                    kind: AuthChallengeKind::Qr,
                    status: Some("waiting_scan".into()),
                    qr_url: Some(qr_data),
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some(
                        "Scan this QR code in WhatsApp -> Linked Devices -> Link a Device".into(),
                    ),
                },
            )
            .await;
        }
        Ok(WebAuthState::QrExpired) => {
            let _ = active.session.click_qr_refresh().await;
            let sid = active.session_id.clone();
            drop(auth_guard);
            emit_frame(
                out_tx,
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: sid,
                    kind: AuthChallengeKind::Qr,
                    status: Some("refreshing".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some("QR code expired; refreshing automatically...".into()),
                },
            )
            .await;
        }
        Ok(WebAuthState::Syncing) => {
            let sid = active.session_id.clone();
            drop(auth_guard);
            emit_frame(
                out_tx,
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: sid,
                    kind: AuthChallengeKind::Qr,
                    status: Some("syncing".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some("QR scanned; syncing WhatsApp Web chats...".into()),
                },
            )
            .await;
        }
        Ok(WebAuthState::Loading) => {
            let sid = active.session_id.clone();
            drop(auth_guard);
            emit_frame(
                out_tx,
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: sid,
                    kind: AuthChallengeKind::Qr,
                    status: Some("loading".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some("Waiting for WhatsApp Web...".into()),
                },
            )
            .await;
        }
        Err(err) => {
            if let Some(dead) = auth_guard.take() {
                dead.session.shutdown().await;
            }
            drop(auth_guard);
            emit_frame(
                out_tx,
                PluginToHost::AuthError {
                    request_id,
                    error: err,
                    retryable: false,
                },
            )
            .await;
        }
    }
}

async fn handle_connect(
    state: &Arc<SharedState>,
    out_tx: &mpsc::Sender<PluginToHost>,
    config_val: &Value,
) {
    shutdown_backend(state).await;

    let cfg = match WhatsAppWebConfig::from_env_and_params(config_val) {
        Ok(c) => c,
        Err(err) => {
            state.connected.store(false, Ordering::SeqCst);
            *state.detail.lock().await = err.clone();
            emit_frame(
                out_tx,
                PluginToHost::Status {
                    request_id: None,
                    connected: false,
                    detail: Some(err),
                },
            )
            .await;
            return;
        }
    };

    // Priority 1: auto-use already-logged-in local macOS WhatsApp.app (zero re-login!),
    // silently background-launching it if installed and EMO_WHATSAPP_AUTO_LAUNCH=true.
    if matches!(cfg.mode, WhatsAppMode::Auto | WhatsAppMode::Desktop) {
        match DesktopWhatsAppSession::connect(out_tx.clone(), cfg.auto_launch, cfg.auto_launch_wait)
            .await
        {
            Ok(desk) => {
                let backend = Arc::new(ActiveBackend::Desktop(desk));
                let detail = format!(
                    "connected (backend={}, zero-relogin local WhatsApp.app)",
                    backend.label()
                );
                *state.backend.lock().await = Some(backend);
                state.connected.store(true, Ordering::SeqCst);
                *state.detail.lock().await = detail.clone();
                emit_frame(
                    out_tx,
                    PluginToHost::Status {
                        request_id: None,
                        connected: true,
                        detail: Some(detail),
                    },
                )
                .await;
                return;
            }
            Err(err) if cfg.mode == WhatsAppMode::Desktop => {
                state.connected.store(false, Ordering::SeqCst);
                *state.detail.lock().await = err.clone();
                emit_frame(
                    out_tx,
                    PluginToHost::Status {
                        request_id: None,
                        connected: false,
                        detail: Some(err),
                    },
                )
                .await;
                return;
            }
            Err(_) => {
                // Auto mode seamlessly falls through to Priority 2 isolated WhatsApp Web!
            }
        }
    }

    // Priority 2: isolated headless CDP WhatsApp Web engine.
    match WhatsAppWebSession::connect(&cfg, out_tx.clone()).await {
        Ok(web) => {
            let backend = Arc::new(ActiveBackend::Web(web));
            let detail = format!(
                "connected (backend={}, isolated headless WhatsApp Web CDP)",
                backend.label()
            );
            *state.backend.lock().await = Some(backend);
            state.connected.store(true, Ordering::SeqCst);
            *state.detail.lock().await = detail.clone();
            emit_frame(
                out_tx,
                PluginToHost::Status {
                    request_id: None,
                    connected: true,
                    detail: Some(detail),
                },
            )
            .await;
        }
        Err(err) => {
            state.connected.store(false, Ordering::SeqCst);
            *state.detail.lock().await = err.clone();
            emit_frame(
                out_tx,
                PluginToHost::Status {
                    request_id: None,
                    connected: false,
                    detail: Some(err),
                },
            )
            .await;
        }
    }
}

async fn handle_invoke_action(
    state: &Arc<SharedState>,
    request_id: String,
    action: &str,
    params: &Value,
) -> PluginToHost {
    let backend = state.backend.lock().await.clone();
    let Some(backend) = backend else {
        return PluginToHost::ActionResult {
            request_id,
            ok: false,
            data: None,
            error: Some("WhatsApp plugin is not connected".into()),
        };
    };

    let res = match action {
        "chat.mark_read" => {
            let conv_id = params
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match conv_id {
                Some(id) => backend.mark_read(id).await,
                None => Err("chat.mark_read requires `conversation_id`".into()),
            }
        }
        "message.react" => {
            let conv_id = params
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let msg_id = params
                .get("message_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let emoji = params
                .get("emoji")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match (conv_id, msg_id, emoji) {
                (Some(c), Some(m), Some(e)) => backend.react_message(c, m, e).await,
                _ => Err(
                    "message.react requires `conversation_id`, `message_id`, and `emoji`".into(),
                ),
            }
        }
        "status.list" => {
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(1, 100));
            backend.list_statuses(limit).await
        }
        _ => Err(format!("unknown WhatsApp extension action `{action}`")),
    };

    match res {
        Ok(data) => PluginToHost::ActionResult {
            request_id,
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(err) => PluginToHost::ActionResult {
            request_id,
            ok: false,
            data: None,
            error: Some(err),
        },
    }
}

async fn close_active_auth(state: &SharedState) {
    if let Some(active) = state.auth.lock().await.take() {
        active.session.shutdown().await;
    }
}

async fn shutdown_backend(state: &SharedState) {
    if let Some(backend) = state.backend.lock().await.take() {
        backend.shutdown().await;
    }
    state.connected.store(false, Ordering::SeqCst);
}

async fn shutdown_all(state: &SharedState) {
    close_active_auth(state).await;
    shutdown_backend(state).await;
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "NDJSON frame exceeds 2 MiB limit",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            total += take;
            return Ok(total);
        }
        let len = available.len();
        if total + len > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "NDJSON frame exceeds 2 MiB limit",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emo_proto::PluginManifest;

    #[test]
    fn manifest_json_validates_against_emo_proto() {
        let raw = include_str!("../plugin.json");
        let manifest: PluginManifest = serde_json::from_str(raw).unwrap();
        manifest.validate().unwrap();
        assert_eq!(manifest.id, PLUGIN_ID);
        assert_eq!(manifest.channel_id, CHANNEL_ID);
        assert!(manifest.required_env.is_empty());
        assert!(
            manifest
                .optional_env
                .iter()
                .any(|e| e == "EMO_WHATSAPP_AUTO_LAUNCH")
        );
        for cap in plugin_capabilities() {
            assert!(manifest.capabilities.contains(&cap));
        }
    }

    #[test]
    fn extension_actions_declare_exact_approval_policies() {
        let specs = whatsapp_action_specs();
        assert_eq!(specs.len(), 3);
        let mark = specs.iter().find(|a| a.name == "chat.mark_read").unwrap();
        assert!(!mark.requires_approval);
        let react = specs.iter().find(|a| a.name == "message.react").unwrap();
        assert!(react.requires_approval);
        let status = specs.iter().find(|a| a.name == "status.list").unwrap();
        assert!(!status.requires_approval);
    }

    #[tokio::test]
    async fn hello_handshake_advertises_capabilities_and_actions() {
        let input = format!(
            "{}\n{}\n",
            serde_json::to_string(&HostToPlugin::Hello {
                protocol_version: PROTOCOL_VERSION,
                host_version: "0.2.0".into(),
            })
            .unwrap(),
            serde_json::to_string(&HostToPlugin::Shutdown { reason: None }).unwrap(),
        );
        let (client_read, server_write) = tokio::io::duplex(8192);
        run_protocol(std::io::Cursor::new(input.into_bytes()), server_write)
            .await
            .unwrap();
        let mut out = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut tokio::io::BufReader::new(client_read), &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        let frames: Vec<PluginToHost> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(frames.len(), 2);
        match &frames[0] {
            PluginToHost::Hello {
                plugin_id,
                channel_id,
                capabilities,
                actions,
                ..
            } => {
                assert_eq!(plugin_id, "whatsapp");
                assert_eq!(channel_id, "whatsapp");
                assert!(capabilities.contains(&"auth_qr".to_owned()));
                assert!(capabilities.contains(&"list_contacts".to_owned()));
                assert!(capabilities.contains(&"list_conversations".to_owned()));
                assert!(capabilities.contains(&"fetch_messages".to_owned()));
                assert_eq!(actions.len(), 3);
            }
            other => panic!("expected Hello, got {other:?}"),
        }
        assert!(matches!(frames[1], PluginToHost::Shutdown { ok: true }));
    }

    #[test]
    fn mode_parser_handles_auto_desktop_web() {
        assert_eq!(WhatsAppMode::parse("").unwrap(), WhatsAppMode::Auto);
        assert_eq!(WhatsAppMode::parse("auto").unwrap(), WhatsAppMode::Auto);
        assert_eq!(
            WhatsAppMode::parse("desktop").unwrap(),
            WhatsAppMode::Desktop
        );
        assert_eq!(WhatsAppMode::parse("web").unwrap(), WhatsAppMode::Web);
        assert!(WhatsAppMode::parse("cloud_api").is_err());
    }
}
