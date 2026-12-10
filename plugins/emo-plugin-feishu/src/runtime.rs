use std::sync::Arc;
use std::time::Duration;

use emo_proto::{HostToPlugin, MAX_FRAME_BYTES, PROTOCOL_VERSION, PluginToHost};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;

use crate::config::{CHANNEL_ID, DISPLAY_NAME, FeishuConfig, PLUGIN_ID};
use crate::transport::FeishuRestClient;
use crate::ws::{InboundItem, WsStatusEvent, run_long_connection};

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

struct RunningSession {
    rest: Arc<FeishuRestClient>,
    stop_tx: watch::Sender<bool>,
    ws_task: JoinHandle<()>,
    pump_task: JoinHandle<()>,
}

impl RunningSession {
    async fn stop(self) {
        let _ = self.stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_millis(250), self.ws_task).await;
        self.pump_task.abort();
        self.rest.clear_secrets().await;
    }
}

pub async fn run_stdio() {
    let writer = FrameWriter::new();
    let status = Arc::new(Mutex::new(LiveStatus {
        connected: false,
        detail: Some("initialized".into()),
    }));
    let mut session: Option<RunningSession> = None;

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
                        capabilities: vec!["receive_text".into(), "send_text".into()],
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
                match FeishuConfig::from_env_and_json(&config) {
                    Ok(cfg) => match FeishuRestClient::new(cfg.clone()) {
                        Ok(rest) => {
                            let rest = Arc::new(rest);
                            let (stop_tx, stop_rx) = watch::channel(false);
                            let (inbound_tx, mut inbound_rx) = mpsc::channel::<InboundItem>(128);
                            let (status_tx, mut status_rx) = mpsc::channel::<WsStatusEvent>(32);

                            let ws_task = tokio::spawn(run_long_connection(
                                cfg,
                                Arc::clone(&rest),
                                inbound_tx,
                                status_tx,
                                stop_rx,
                            ));

                            let pump_writer = writer.clone();
                            let pump_status = Arc::clone(&status);
                            let pump_task = tokio::spawn(async move {
                                loop {
                                    tokio::select! {
                                        Some(item) = inbound_rx.recv() => {
                                            let _ = pump_writer
                                                .emit(&PluginToHost::Inbound {
                                                    envelope: item.envelope,
                                                    text: item.text,
                                                })
                                                .await;
                                        }
                                        Some(ev) = status_rx.recv() => {
                                            match ev {
                                                WsStatusEvent::Connected => {
                                                    set_status(&pump_status, &pump_writer, true, Some("connected".into())).await;
                                                }
                                                WsStatusEvent::Disconnected { detail } => {
                                                    set_status(&pump_status, &pump_writer, false, Some(detail)).await;
                                                }
                                            }
                                        }
                                        else => break,
                                    }
                                }
                            });

                            session = Some(RunningSession {
                                rest,
                                stop_tx,
                                ws_task,
                                pump_task,
                            });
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
                reply_to,
            } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::SendResult {
                            request_id,
                            ok: false,
                            message_id: None,
                            timestamp_ms: None,
                            error: Some("feishu channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let rest = Arc::clone(&running.rest);
                let writer = writer.clone();
                tokio::spawn(async move {
                    match rest
                        .send_text(&conversation_id, &text, reply_to.as_deref())
                        .await
                    {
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
                            tracing::warn!(error = %err, "feishu outbound send failed");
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
            HostToPlugin::AuthStart { request_id, .. }
            | HostToPlugin::AuthPoll { request_id, .. } => {
                let _ = writer
                    .emit(&PluginToHost::AuthError {
                        request_id,
                        error: "interactive auth not supported; configure required_env via secrets"
                            .into(),
                        retryable: false,
                    })
                    .await;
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
