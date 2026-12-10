use std::sync::Arc;
use std::time::Duration;

use emo_proto::{HostToPlugin, MAX_FRAME_BYTES, PROTOCOL_VERSION, PluginToHost};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::config::{CHANNEL_ID, DISPLAY_NAME, PLUGIN_ID, WeChatConfig, WeChatTransportConfig};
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
    Default(Arc<DefaultWeChatTransport>),
    Kf(Arc<KfWeChatTransport>),
}

impl ActiveTransport {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &str,
    ) -> Result<(String, i64), TransportError> {
        match self {
            Self::Default(t) => t.send_text(conversation_id, text).await,
            Self::Kf(t) => t.send_text(conversation_id, text).await,
        }
    }

    fn clear_secrets(&self) {
        match self {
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
        let _ = tokio::time::timeout(Duration::from_millis(250), self.task).await;
        self.transport.clear_secrets();
    }
}

pub async fn run_stdio() {
    let writer = FrameWriter::new();
    let status = Arc::new(Mutex::new(LiveStatus {
        connected: false,
        detail: Some("initialized".into()),
    }));
    let mut session: Option<RunningSession> = None;
    let mut qr_session: Option<WeChatQrSession> = None;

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
                            "auth_qr".into(),
                        ],
                        actions: Vec::new(),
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
                    Ok(cfg) => match start_session(cfg, writer.clone(), Arc::clone(&status)) {
                        Ok(running) => {
                            session = Some(running);
                            set_status(&status, &writer, false, Some("connecting".into())).await;
                        }
                        Err(err) => {
                            set_status(&status, &writer, false, Some(format!("init_error: {err}")))
                                .await;
                        }
                    },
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
                                    error: Some(err.to_string()),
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
                drop(qr_session.take());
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
                qr_session = None;
                match WeChatQrSession::start(&params).await {
                    Ok((new_qr, mut challenge)) => {
                        if let PluginToHost::AuthChallenge {
                            request_id: ref mut rid,
                            ..
                        } = challenge
                        {
                            *rid = request_id;
                        }
                        qr_session = Some(new_qr);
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
            }
            HostToPlugin::AuthPoll {
                request_id,
                session_id: _,
                params,
            } => {
                let Some(active) = qr_session.as_mut() else {
                    let _ = writer
                        .emit(&PluginToHost::AuthError {
                            request_id,
                            error: "no active WeChat QR login session".into(),
                            retryable: false,
                        })
                        .await;
                    continue;
                };
                match active.poll(request_id.clone(), &params).await {
                    Ok((frame, done)) => {
                        if done {
                            qr_session = None;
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
            HostToPlugin::ListConversations { request_id, .. } => {
                let _ = writer
                    .emit(&PluginToHost::Conversations {
                        request_id,
                        conversations: Vec::new(),
                        error: Some("list_conversations not supported".into()),
                    })
                    .await;
            }
            HostToPlugin::ListContacts { request_id, .. } => {
                let _ = writer
                    .emit(&PluginToHost::Contacts {
                        request_id,
                        contacts: Vec::new(),
                        error: Some("list_contacts not supported".into()),
                    })
                    .await;
            }
            HostToPlugin::FetchMessages {
                request_id,
                conversation_id,
                ..
            } => {
                let _ = writer
                    .emit(&PluginToHost::Messages {
                        request_id,
                        conversation_id,
                        messages: Vec::new(),
                        error: Some("fetch_messages not supported".into()),
                    })
                    .await;
            }
            HostToPlugin::InvokeAction {
                request_id, action, ..
            } => {
                let _ = writer
                    .emit(&PluginToHost::ActionResult {
                        request_id,
                        ok: false,
                        data: None,
                        error: Some(format!("unknown action `{action}`")),
                    })
                    .await;
            }
        }
    }

    if let Some(running) = session.take() {
        running.stop().await;
    }
}

fn start_session(
    cfg: WeChatConfig,
    writer: FrameWriter,
    status: Arc<Mutex<LiveStatus>>,
) -> Result<RunningSession, TransportError> {
    let (stop_tx, stop_rx) = watch::channel(false);
    let reconnect = cfg.reconnect;

    match cfg.transport {
        WeChatTransportConfig::Default(default_cfg) => {
            let transport = Arc::new(DefaultWeChatTransport::new(default_cfg)?);
            let active = Arc::new(ActiveTransport::Default(Arc::clone(&transport)));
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
                // Normal long-poll idle timeout: channel remains healthy.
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
