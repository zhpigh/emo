use std::sync::Arc;
use std::time::Duration;

use emo_proto::{HostToPlugin, MAX_FRAME_BYTES, PROTOCOL_VERSION, PluginToHost};
use rand::RngCore;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::config::{
    CHANNEL_ID, DISPLAY_NAME, DesktopModeConfig, ENV_MODE, PLUGIN_ID, WeChatConfig,
    WeChatTransportConfig, load_desktop_config,
};
use crate::desktop::WeChatDesktopBackend;
use crate::desktop::mock::MockWeChatBackend;
use crate::desktop::service::{DesktopWeChatService, wechat_extension_actions};
use crate::login::WeChatQrSession;
use crate::reconnect::{ReconnectBudget, ReconnectPolicy};
use crate::transport_default::{DefaultWeChatTransport, TransportError};
use crate::transport_kf::KfWeChatTransport;

#[derive(Clone)]
pub struct FrameWriter {
    stdout: Arc<Mutex<tokio::io::Stdout>>,
}

impl FrameWriter {
    pub fn new() -> Self {
        Self {
            stdout: Arc::new(Mutex::new(tokio::io::stdout())),
        }
    }

    pub async fn emit(&self, frame: &PluginToHost) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(frame).map_err(std::io::Error::other)?;
        if line.len() + 1 > MAX_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "outbound frame exceeds MAX_FRAME_BYTES",
            ));
        }
        line.push(b'\n');
        let mut out = self.stdout.lock().await;
        out.write_all(&line).await?;
        out.flush().await
    }
}

impl Default for FrameWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Default, Clone)]
struct LiveStatus {
    connected: bool,
    detail: Option<String>,
}

enum ActiveTransport {
    Desktop(Arc<DesktopWeChatService>),
    Default(Arc<DefaultWeChatTransport>),
    Kf(Arc<KfWeChatTransport>),
}

impl ActiveTransport {
    async fn send_text(&self, conversation_id: &str, text: &str) -> Result<(String, i64), String> {
        match self {
            Self::Desktop(svc) => {
                let svc = Arc::clone(svc);
                let conv = conversation_id.to_string();
                let body = text.to_string();
                tokio::task::spawn_blocking(move || svc.send_text(&conv, &body))
                    .await
                    .map_err(|e| format!("desktop send task join error: {e}"))?
                    .map_err(|e| e.to_string())
            }
            Self::Default(t) => t
                .send_text(conversation_id, text)
                .await
                .map_err(|e| e.to_string()),
            Self::Kf(t) => t
                .send_text(conversation_id, text)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    fn clear_ephemeral(&self) {
        match self {
            Self::Desktop(svc) => svc.clear_memory(),
            Self::Default(t) => t.clear_secrets(),
            Self::Kf(t) => t.clear_secrets(),
        }
    }
}

struct RunningSession {
    transport: Arc<ActiveTransport>,
    stop_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl RunningSession {
    async fn stop(self) {
        let _ = self.stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_millis(400), self.task).await;
        self.transport.clear_ephemeral();
    }
}

enum ActiveAuthSession {
    Desktop {
        session_id: String,
        service: Arc<DesktopWeChatService>,
        mock_backend: Option<Arc<MockWeChatBackend>>,
        mode_name: String,
    },
    LegacyQr(WeChatQrSession),
}

pub async fn run_stdio() {
    let writer = FrameWriter::new();
    let status = Arc::new(Mutex::new(LiveStatus {
        connected: false,
        detail: Some("initialized".into()),
    }));
    let mut session: Option<RunningSession> = None;
    let mut auth_session: Option<ActiveAuthSession> = None;

    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut buf = Vec::new();

    loop {
        buf.clear();
        let n = match read_bounded_line(&mut reader, &mut buf, MAX_FRAME_BYTES).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if n == 0 || buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let frame: HostToPlugin = match serde_json::from_slice(&buf) {
            Ok(f) => f,
            Err(_) => {
                tracing::warn!("ignored malformed host frame");
                continue;
            }
        };

        match frame {
            HostToPlugin::Hello {
                protocol_version, ..
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    tracing::warn!(
                        expected = PROTOCOL_VERSION,
                        got = protocol_version,
                        "unsupported host protocol version"
                    );
                }
                let _ = writer
                    .emit(&PluginToHost::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        plugin_id: PLUGIN_ID.into(),
                        channel_id: CHANNEL_ID.into(),
                        display_name: DISPLAY_NAME.into(),
                        capabilities: vec![
                            "receive_text".into(),
                            "send_text".into(),
                            "list_conversations".into(),
                            "list_contacts".into(),
                            "fetch_messages".into(),
                            "auth_qr".into(),
                        ],
                        actions: wechat_extension_actions(),
                    })
                    .await;
            }
            HostToPlugin::Connect { channel_id, config } => {
                if let Some(prev) = session.take() {
                    prev.stop().await;
                }
                if channel_id != CHANNEL_ID {
                    set_status(
                        &status,
                        &writer,
                        false,
                        Some(format!("channel_id mismatch: expected {CHANNEL_ID}")),
                    )
                    .await;
                    continue;
                }
                match WeChatConfig::from_env_and_json(&config) {
                    Ok(cfg) => {
                        match start_session(cfg, writer.clone(), Arc::clone(&status)).await {
                            Ok(running) => {
                                session = Some(running);
                            }
                            Err(err) => {
                                set_status(
                                    &status,
                                    &writer,
                                    false,
                                    Some(format!("init_error: {err}")),
                                )
                                .await;
                            }
                        }
                    }
                    Err(err) => {
                        set_status(
                            &status,
                            &writer,
                            false,
                            Some(format!("config_error: {err}")),
                        )
                        .await;
                    }
                }
            }
            HostToPlugin::Send {
                request_id,
                conversation_id,
                text,
                reply_to: _,
            } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::SendResult {
                            request_id,
                            ok: false,
                            message_id: None,
                            timestamp_ms: None,
                            error: Some("wechat channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let transport = Arc::clone(&running.transport);
                let writer = writer.clone();
                tokio::spawn(async move {
                    let result = transport.send_text(&conversation_id, &text).await;
                    match result {
                        Ok((message_id, timestamp_ms)) => {
                            let _ = writer
                                .emit(&PluginToHost::SendResult {
                                    request_id,
                                    ok: true,
                                    message_id: Some(message_id),
                                    timestamp_ms: Some(timestamp_ms),
                                    error: None,
                                })
                                .await;
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "wechat outbound send failed");
                            let _ = writer
                                .emit(&PluginToHost::SendResult {
                                    request_id,
                                    ok: false,
                                    message_id: None,
                                    timestamp_ms: None,
                                    error: Some(err),
                                })
                                .await;
                        }
                    }
                });
            }
            HostToPlugin::ListConversations { request_id, limit } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::Conversations {
                            request_id,
                            conversations: Vec::new(),
                            error: Some("wechat channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let transport = Arc::clone(&running.transport);
                let writer = writer.clone();
                tokio::spawn(async move {
                    match transport.as_ref() {
                        ActiveTransport::Desktop(svc) => {
                            let svc = Arc::clone(svc);
                            let res =
                                tokio::task::spawn_blocking(move || svc.list_conversations(limit))
                                    .await;
                            match res {
                                Ok(Ok(conversations)) => {
                                    let _ = writer
                                        .emit(&PluginToHost::Conversations {
                                            request_id,
                                            conversations,
                                            error: None,
                                        })
                                        .await;
                                }
                                Ok(Err(err)) => {
                                    let _ = writer
                                        .emit(&PluginToHost::Conversations {
                                            request_id,
                                            conversations: Vec::new(),
                                            error: Some(err.to_string()),
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = writer
                                        .emit(&PluginToHost::Conversations {
                                            request_id,
                                            conversations: Vec::new(),
                                            error: Some(format!("task failed: {err}")),
                                        })
                                        .await;
                                }
                            }
                        }
                        _ => {
                            let _ = writer
                                .emit(&PluginToHost::Conversations {
                                    request_id,
                                    conversations: Vec::new(),
                                    error: Some(
                                        "list_conversations requires EMO_WECHAT_MODE=desktop or mock"
                                            .into(),
                                    ),
                                })
                                .await;
                        }
                    }
                });
            }
            HostToPlugin::ListContacts {
                request_id,
                query,
                limit,
            } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::Contacts {
                            request_id,
                            contacts: Vec::new(),
                            error: Some("wechat channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let transport = Arc::clone(&running.transport);
                let writer = writer.clone();
                tokio::spawn(async move {
                    match transport.as_ref() {
                        ActiveTransport::Desktop(svc) => {
                            let svc = Arc::clone(svc);
                            let res = tokio::task::spawn_blocking(move || {
                                svc.list_contacts(query.as_deref(), limit)
                            })
                            .await;
                            match res {
                                Ok(Ok(contacts)) => {
                                    let _ = writer
                                        .emit(&PluginToHost::Contacts {
                                            request_id,
                                            contacts,
                                            error: None,
                                        })
                                        .await;
                                }
                                Ok(Err(err)) => {
                                    let _ = writer
                                        .emit(&PluginToHost::Contacts {
                                            request_id,
                                            contacts: Vec::new(),
                                            error: Some(err.to_string()),
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = writer
                                        .emit(&PluginToHost::Contacts {
                                            request_id,
                                            contacts: Vec::new(),
                                            error: Some(format!("task failed: {err}")),
                                        })
                                        .await;
                                }
                            }
                        }
                        _ => {
                            let _ = writer
                                .emit(&PluginToHost::Contacts {
                                    request_id,
                                    contacts: Vec::new(),
                                    error: Some(
                                        "list_contacts requires EMO_WECHAT_MODE=desktop or mock"
                                            .into(),
                                    ),
                                })
                                .await;
                        }
                    }
                });
            }
            HostToPlugin::FetchMessages {
                request_id,
                conversation_id,
                limit,
            } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::Messages {
                            request_id,
                            conversation_id,
                            messages: Vec::new(),
                            error: Some("wechat channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let transport = Arc::clone(&running.transport);
                let writer = writer.clone();
                tokio::spawn(async move {
                    match transport.as_ref() {
                        ActiveTransport::Desktop(svc) => {
                            let svc = Arc::clone(svc);
                            let conv = conversation_id.clone();
                            let res = tokio::task::spawn_blocking(move || {
                                svc.fetch_messages(&conv, limit)
                            })
                            .await;
                            match res {
                                Ok(Ok(messages)) => {
                                    let _ = writer
                                        .emit(&PluginToHost::Messages {
                                            request_id,
                                            conversation_id,
                                            messages,
                                            error: None,
                                        })
                                        .await;
                                }
                                Ok(Err(err)) => {
                                    let _ = writer
                                        .emit(&PluginToHost::Messages {
                                            request_id,
                                            conversation_id,
                                            messages: Vec::new(),
                                            error: Some(err.to_string()),
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = writer
                                        .emit(&PluginToHost::Messages {
                                            request_id,
                                            conversation_id,
                                            messages: Vec::new(),
                                            error: Some(format!("task failed: {err}")),
                                        })
                                        .await;
                                }
                            }
                        }
                        _ => {
                            let _ = writer
                                .emit(&PluginToHost::Messages {
                                    request_id,
                                    conversation_id,
                                    messages: Vec::new(),
                                    error: Some(
                                        "fetch_messages requires EMO_WECHAT_MODE=desktop or mock"
                                            .into(),
                                    ),
                                })
                                .await;
                        }
                    }
                });
            }
            HostToPlugin::InvokeAction {
                request_id,
                action,
                params,
            } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::ActionResult {
                            request_id,
                            ok: false,
                            data: None,
                            error: Some("wechat channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let transport = Arc::clone(&running.transport);
                let writer = writer.clone();
                tokio::spawn(async move {
                    match transport.as_ref() {
                        ActiveTransport::Desktop(svc) => {
                            let svc = Arc::clone(svc);
                            let res = tokio::task::spawn_blocking(move || {
                                svc.invoke_action(&action, &params)
                            })
                            .await;
                            match res {
                                Ok(Ok(data)) => {
                                    let _ = writer
                                        .emit(&PluginToHost::ActionResult {
                                            request_id,
                                            ok: true,
                                            data: Some(data),
                                            error: None,
                                        })
                                        .await;
                                }
                                Ok(Err(err)) => {
                                    let _ = writer
                                        .emit(&PluginToHost::ActionResult {
                                            request_id,
                                            ok: false,
                                            data: None,
                                            error: Some(err.to_string()),
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = writer
                                        .emit(&PluginToHost::ActionResult {
                                            request_id,
                                            ok: false,
                                            data: None,
                                            error: Some(format!("task failed: {err}")),
                                        })
                                        .await;
                                }
                            }
                        }
                        _ => {
                            let _ = writer
                                .emit(&PluginToHost::ActionResult {
                                    request_id,
                                    ok: false,
                                    data: None,
                                    error: Some(format!(
                                        "action `{action}` requires EMO_WECHAT_MODE=desktop or mock"
                                    )),
                                })
                                .await;
                        }
                    }
                });
            }
            HostToPlugin::Status { request_id } => {
                let st = status.lock().await.clone();
                let _ = writer
                    .emit(&PluginToHost::Status {
                        request_id: Some(request_id),
                        connected: st.connected,
                        detail: st.detail,
                    })
                    .await;
            }
            HostToPlugin::Shutdown { .. } => {
                drop(auth_session.take());
                if let Some(running) = session.take() {
                    running.stop().await;
                }
                {
                    let mut st = status.lock().await;
                    st.connected = false;
                    st.detail = Some("shutdown".into());
                }
                let _ = writer.emit(&PluginToHost::Shutdown { ok: true }).await;
                break;
            }
            HostToPlugin::AuthStart { request_id, params } => {
                auth_session = None;
                if should_use_legacy_qr_auth(&params) {
                    match WeChatQrSession::start(&params).await {
                        Ok((new_qr, mut challenge)) => {
                            if let PluginToHost::AuthChallenge {
                                request_id: ref mut rid,
                                ..
                            } = challenge
                            {
                                *rid = request_id;
                            }
                            auth_session = Some(ActiveAuthSession::LegacyQr(new_qr));
                            let _ = writer.emit(&challenge).await;
                        }
                        Err(err) => {
                            let _ = writer
                                .emit(&PluginToHost::AuthError {
                                    request_id,
                                    error: err,
                                    retryable: false,
                                })
                                .await;
                        }
                    }
                } else {
                    let (svc, mock_backend, mode_name) = build_auth_desktop_service(&params);
                    let session_id = new_auth_session_id();
                    let svc_eval = Arc::clone(&svc);
                    let sid_eval = session_id.clone();
                    let mode_eval = mode_name.clone();
                    let eval = tokio::task::spawn_blocking(move || {
                        svc_eval.evaluate_desktop_auth(request_id, sid_eval, &mode_eval)
                    })
                    .await;
                    match eval {
                        Ok((frame, done)) => {
                            if !done {
                                auth_session = Some(ActiveAuthSession::Desktop {
                                    session_id,
                                    service: svc,
                                    mock_backend,
                                    mode_name,
                                });
                            }
                            let _ = writer.emit(&frame).await;
                        }
                        Err(err) => {
                            let _ = writer
                                .emit(&PluginToHost::AuthError {
                                    request_id: String::new(),
                                    error: format!("desktop auth task failed: {err}"),
                                    retryable: true,
                                })
                                .await;
                        }
                    }
                }
            }
            HostToPlugin::AuthPoll {
                request_id,
                session_id: _,
                params,
            } => match auth_session.as_mut() {
                None => {
                    let _ = writer
                        .emit(&PluginToHost::AuthError {
                            request_id,
                            error: "no active WeChat auth session".into(),
                            retryable: false,
                        })
                        .await;
                }
                Some(ActiveAuthSession::LegacyQr(active)) => {
                    match active.poll(request_id.clone(), &params).await {
                        Ok((frame, done)) => {
                            if done {
                                auth_session = None;
                            }
                            let _ = writer.emit(&frame).await;
                        }
                        Err(err) => {
                            let _ = writer
                                .emit(&PluginToHost::AuthError {
                                    request_id,
                                    error: err,
                                    retryable: true,
                                })
                                .await;
                        }
                    }
                }
                Some(ActiveAuthSession::Desktop {
                    session_id,
                    service,
                    mock_backend,
                    mode_name,
                }) => {
                    // Allow deterministic mock test transitions via AuthPoll params.
                    if let Some(mock) = mock_backend
                        && let Some(login_req) =
                            params.get("mock_login_required").and_then(Value::as_bool)
                    {
                        mock.set_login_required(login_req);
                    }
                    let svc_eval = Arc::clone(service);
                    let sid_eval = session_id.clone();
                    let mode_eval = mode_name.clone();
                    match tokio::task::spawn_blocking(move || {
                        svc_eval.evaluate_desktop_auth(request_id, sid_eval, &mode_eval)
                    })
                    .await
                    {
                        Ok((frame, done)) => {
                            if done {
                                auth_session = None;
                            }
                            let _ = writer.emit(&frame).await;
                        }
                        Err(err) => {
                            let _ = writer
                                .emit(&PluginToHost::AuthError {
                                    request_id: String::new(),
                                    error: format!("desktop auth poll failed: {err}"),
                                    retryable: true,
                                })
                                .await;
                        }
                    }
                }
            },
        }
    }

    if let Some(running) = session.take() {
        running.stop().await;
    }
}

fn should_use_legacy_qr_auth(params: &Value) -> bool {
    if params
        .get("base_url")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    if let Some(m) = params.get("mode").and_then(Value::as_str) {
        return matches!(m.to_ascii_lowercase().as_str(), "legacy" | "ilink" | "bot");
    }
    if let Ok(env_m) = std::env::var(ENV_MODE) {
        return matches!(
            env_m.trim().to_ascii_lowercase().as_str(),
            "legacy" | "ilink" | "bot"
        );
    }
    false
}

fn build_auth_desktop_service(
    params: &Value,
) -> (
    Arc<DesktopWeChatService>,
    Option<Arc<MockWeChatBackend>>,
    String,
) {
    let cfg = load_desktop_config(params).unwrap_or_default();
    let mode_str = params
        .get("mode")
        .and_then(Value::as_str)
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| {
            std::env::var(ENV_MODE)
                .ok()
                .map(|s| s.trim().to_ascii_lowercase())
        })
        .unwrap_or_else(|| "desktop".into());

    if mode_str == "mock" {
        let mock = Arc::new(MockWeChatBackend::from_config_json(params));
        let svc = Arc::new(DesktopWeChatService::new(
            Arc::clone(&mock) as Arc<dyn WeChatDesktopBackend>,
            cfg,
        ));
        return (svc, Some(mock), "mock".into());
    }

    let backend = create_native_desktop_backend(&cfg);
    (
        Arc::new(DesktopWeChatService::new(backend, cfg)),
        None,
        "desktop".into(),
    )
}

fn create_native_desktop_backend(cfg: &DesktopModeConfig) -> Arc<dyn WeChatDesktopBackend> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(crate::desktop::macos::MacOsWeChatBackend::new(
            cfg.notifications_enabled,
        ))
    }
    #[cfg(target_os = "windows")]
    {
        let _ = cfg;
        Arc::new(crate::desktop::windows::WindowsWeChatBackend::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = cfg;
        Arc::new(UnsupportedDesktopBackend)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
struct UnsupportedDesktopBackend;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl WeChatDesktopBackend for UnsupportedDesktopBackend {
    fn inspect_readiness(&self) -> crate::desktop::DesktopReadiness {
        crate::desktop::DesktopReadiness {
            platform: std::env::consts::OS,
            ..Default::default()
        }
    }

    fn capture_snapshot(
        &self,
        _opts: crate::desktop::CaptureOptions,
    ) -> Result<crate::desktop::DesktopSnapshot, crate::desktop::DesktopError> {
        Err(crate::desktop::DesktopError::UnsupportedPlatform(
            "personal WeChat desktop backend requires macOS (or Windows UIA / EMO_WECHAT_MODE=mock)"
                .into(),
        ))
    }

    fn capture_frame_fingerprint(
        &self,
    ) -> Result<crate::desktop::FrameFingerprint, crate::desktop::DesktopError> {
        Err(crate::desktop::DesktopError::UnsupportedPlatform(
            "unsupported platform".into(),
        ))
    }

    fn poll_notifications(&self) -> Vec<crate::desktop::DesktopNotification> {
        Vec::new()
    }

    fn read_active_chat_header(&self) -> Result<Option<String>, crate::desktop::DesktopError> {
        Err(crate::desktop::DesktopError::UnsupportedPlatform(
            "unsupported platform".into(),
        ))
    }

    fn select_conversation(
        &self,
        _target_title: &str,
    ) -> Result<Option<String>, crate::desktop::DesktopError> {
        Err(crate::desktop::DesktopError::UnsupportedPlatform(
            "unsupported platform".into(),
        ))
    }

    fn deliver_text_to_active_chat(&self, _text: &str) -> Result<(), crate::desktop::DesktopError> {
        Err(crate::desktop::DesktopError::UnsupportedPlatform(
            "unsupported platform".into(),
        ))
    }

    fn browse_moments(
        &self,
        _limit: usize,
    ) -> Result<crate::desktop::MomentsBrowseResult, crate::desktop::DesktopError> {
        Err(crate::desktop::DesktopError::UnsupportedPlatform(
            "unsupported platform".into(),
        ))
    }

    fn like_moments_post(
        &self,
        _post_id: &str,
        _author: Option<&str>,
    ) -> Result<crate::desktop::MomentsActionOutcome, crate::desktop::DesktopError> {
        Err(crate::desktop::DesktopError::UnsupportedPlatform(
            "unsupported platform".into(),
        ))
    }

    fn open_miniprogram(
        &self,
        _name: &str,
        _app_id: Option<&str>,
    ) -> Result<crate::desktop::MiniProgramOutcome, crate::desktop::DesktopError> {
        Err(crate::desktop::DesktopError::UnsupportedPlatform(
            "unsupported platform".into(),
        ))
    }
}

fn new_auth_session_id() -> String {
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    format!("wx_auth_{}", hex::encode(bytes))
}

async fn start_session(
    cfg: WeChatConfig,
    writer: FrameWriter,
    status: Arc<Mutex<LiveStatus>>,
) -> Result<RunningSession, TransportError> {
    let (stop_tx, stop_rx) = watch::channel(false);
    let reconnect = cfg.reconnect;

    match cfg.transport {
        WeChatTransportConfig::Desktop(desktop_cfg) => {
            let backend = create_native_desktop_backend(&desktop_cfg);
            let service = Arc::new(DesktopWeChatService::new(backend, desktop_cfg));
            let active = Arc::new(ActiveTransport::Desktop(Arc::clone(&service)));
            // Commit "connecting" BEFORE spawning the poll loop so a fast initial poll
            // can never have its `connected: true` status clobbered back to `false`.
            set_status(&status, &writer, false, Some("connecting".into())).await;
            let task = tokio::spawn(run_desktop_poll_loop(service, writer, status, stop_rx));
            Ok(RunningSession {
                transport: active,
                stop_tx,
                task,
            })
        }
        WeChatTransportConfig::Mock(desktop_cfg, mock_json) => {
            let backend: Arc<dyn WeChatDesktopBackend> =
                Arc::new(MockWeChatBackend::from_config_json(&mock_json));
            let service = Arc::new(DesktopWeChatService::new(backend, desktop_cfg));
            let active = Arc::new(ActiveTransport::Desktop(Arc::clone(&service)));
            set_status(&status, &writer, false, Some("connecting".into())).await;
            let task = tokio::spawn(run_desktop_poll_loop(service, writer, status, stop_rx));
            Ok(RunningSession {
                transport: active,
                stop_tx,
                task,
            })
        }
        WeChatTransportConfig::Default(default_cfg) => {
            let transport = Arc::new(DefaultWeChatTransport::new(default_cfg)?);
            let active = Arc::new(ActiveTransport::Default(Arc::clone(&transport)));
            set_status(&status, &writer, false, Some("connecting".into())).await;
            let task = tokio::spawn(run_default_poll_loop(
                transport, reconnect, writer, status, stop_rx,
            ));
            Ok(RunningSession {
                transport: active,
                stop_tx,
                task,
            })
        }
        WeChatTransportConfig::Kf(kf_cfg) => {
            let transport = Arc::new(KfWeChatTransport::new(kf_cfg)?);
            let active = Arc::new(ActiveTransport::Kf(Arc::clone(&transport)));
            set_status(&status, &writer, false, Some("connecting".into())).await;
            let task = tokio::spawn(run_kf_poll_loop(
                transport, reconnect, writer, status, stop_rx,
            ));
            Ok(RunningSession {
                transport: active,
                stop_tx,
                task,
            })
        }
    }
}

async fn run_desktop_poll_loop(
    service: Arc<DesktopWeChatService>,
    writer: FrameWriter,
    status: Arc<Mutex<LiveStatus>>,
    mut stop: watch::Receiver<bool>,
) {
    let poll_interval = service.poll_interval();
    let mut last_connected: Option<bool> = None;
    let mut last_detail: Option<String> = None;

    loop {
        if *stop.borrow() {
            break;
        }
        let svc_tick = Arc::clone(&service);
        let tick = tokio::select! {
            changed = stop.changed() => {
                if changed.is_ok() && *stop.borrow() {
                    break;
                }
                continue;
            }
            res = tokio::task::spawn_blocking(move || svc_tick.poll_inbound_tick()) => res,
        };

        match tick {
            Ok(Ok((readiness, items))) => {
                let detail = readiness.status_detail();
                if last_connected != Some(true) || last_detail.as_deref() != Some(detail.as_str()) {
                    last_connected = Some(true);
                    last_detail = Some(detail.clone());
                    set_status(&status, &writer, true, Some(detail)).await;
                }
                for item in items {
                    let _ = writer
                        .emit(&PluginToHost::Inbound {
                            envelope: item.envelope,
                            text: item.text,
                        })
                        .await;
                }
            }
            Ok(Err(err)) => {
                let detail = err.to_string();
                if last_connected != Some(false) || last_detail.as_deref() != Some(detail.as_str())
                {
                    last_connected = Some(false);
                    last_detail = Some(detail.clone());
                    set_status(&status, &writer, false, Some(detail)).await;
                }
            }
            Err(join_err) => {
                let detail = format!("desktop monitor task error: {join_err}");
                last_connected = Some(false);
                last_detail = Some(detail.clone());
                set_status(&status, &writer, false, Some(detail)).await;
            }
        }

        if wait_or_stop(&mut stop, poll_interval).await {
            break;
        }
    }
}

async fn run_default_poll_loop(
    transport: Arc<DefaultWeChatTransport>,
    reconnect_policy: ReconnectPolicy,
    writer: FrameWriter,
    status: Arc<Mutex<LiveStatus>>,
    mut stop: watch::Receiver<bool>,
) {
    let mut budget = ReconnectBudget::new(reconnect_policy);
    let mut cursor = String::new();
    let mut poll_timeout = Some(transport.poll_timeout());
    let mut is_connected = false;

    loop {
        if *stop.borrow() {
            break;
        }
        let outcome = tokio::select! {
            changed = stop.changed() => {
                if changed.is_ok() && *stop.borrow() {
                    break;
                }
                continue;
            }
            res = transport.poll_once(&mut cursor, poll_timeout) => res,
        };

        match outcome {
            Ok((items, next_timeout)) => {
                if let Some(t) = next_timeout {
                    poll_timeout = Some(t);
                }
                budget.reset();
                if !is_connected {
                    is_connected = true;
                    set_status(&status, &writer, true, Some("connected".into())).await;
                }
                for item in items {
                    let _ = writer
                        .emit(&PluginToHost::Inbound {
                            envelope: item.envelope,
                            text: item.text,
                        })
                        .await;
                }
            }
            Err(TransportError::Timeout) => {
                budget.reset();
                if !is_connected {
                    is_connected = true;
                    set_status(&status, &writer, true, Some("connected".into())).await;
                }
            }
            Err(err) if err.is_permanent_auth() => {
                tracing::warn!(error = %err, "wechat authorization revoked; stopping poll loop");
                set_status(
                    &status,
                    &writer,
                    false,
                    Some(format!("authorization_revoked: {err}")),
                )
                .await;
                break;
            }
            Err(err) => {
                is_connected = false;
                tracing::warn!(error = %err, "wechat poll failed");
                let Some(delay) = budget.next_delay() else {
                    set_status(
                        &status,
                        &writer,
                        false,
                        Some(format!(
                            "reconnect_budget_exhausted after {} attempts: {err}",
                            budget.max_attempts()
                        )),
                    )
                    .await;
                    break;
                };
                set_status(
                    &status,
                    &writer,
                    false,
                    Some(format!(
                        "reconnecting (attempt {}/{}): {err}",
                        budget.attempts(),
                        budget.max_attempts()
                    )),
                )
                .await;
                if wait_or_stop(&mut stop, delay).await {
                    break;
                }
            }
        }
    }
}

async fn run_kf_poll_loop(
    transport: Arc<KfWeChatTransport>,
    reconnect_policy: ReconnectPolicy,
    writer: FrameWriter,
    status: Arc<Mutex<LiveStatus>>,
    mut stop: watch::Receiver<bool>,
) {
    let mut budget = ReconnectBudget::new(reconnect_policy);
    let mut cursor: Option<String> = None;
    let mut is_connected = false;

    loop {
        if *stop.borrow() {
            break;
        }
        let outcome = tokio::select! {
            changed = stop.changed() => {
                if changed.is_ok() && *stop.borrow() {
                    break;
                }
                continue;
            }
            res = transport.sync_once(&mut cursor) => res,
        };

        match outcome {
            Ok((items, has_more)) => {
                budget.reset();
                if !is_connected {
                    is_connected = true;
                    set_status(&status, &writer, true, Some("connected".into())).await;
                }
                for item in items {
                    let _ = writer
                        .emit(&PluginToHost::Inbound {
                            envelope: item.envelope,
                            text: item.text,
                        })
                        .await;
                }
                if !has_more && wait_or_stop(&mut stop, transport.poll_interval()).await {
                    break;
                }
            }
            Err(err) if err.is_permanent_auth() => {
                tracing::warn!(error = %err, "wechat kf authorization rejected; stopping");
                set_status(
                    &status,
                    &writer,
                    false,
                    Some(format!("authorization_revoked: {err}")),
                )
                .await;
                break;
            }
            Err(err) => {
                is_connected = false;
                tracing::warn!(error = %err, "wechat kf sync failed");
                let Some(delay) = budget.next_delay() else {
                    set_status(
                        &status,
                        &writer,
                        false,
                        Some(format!(
                            "reconnect_budget_exhausted after {} attempts: {err}",
                            budget.max_attempts()
                        )),
                    )
                    .await;
                    break;
                };
                set_status(
                    &status,
                    &writer,
                    false,
                    Some(format!(
                        "reconnecting (attempt {}/{}): {err}",
                        budget.attempts(),
                        budget.max_attempts()
                    )),
                )
                .await;
                if wait_or_stop(&mut stop, delay).await {
                    break;
                }
            }
        }
    }
}

async fn set_status(
    status: &Arc<Mutex<LiveStatus>>,
    writer: &FrameWriter,
    connected: bool,
    detail: Option<String>,
) {
    {
        let mut st = status.lock().await;
        st.connected = connected;
        st.detail = detail.clone();
    }
    let _ = writer
        .emit(&PluginToHost::Status {
            request_id: None,
            connected,
            detail,
        })
        .await;
}

async fn wait_or_stop(stop: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    tokio::select! {
        changed = stop.changed() => changed.is_ok() && *stop.borrow(),
        () = tokio::time::sleep(delay) => false,
    }
}

async fn read_bounded_line<R: AsyncRead + Unpin>(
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
