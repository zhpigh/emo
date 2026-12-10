use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use emo_proto::{HostToPlugin, MAX_FRAME_BYTES, PROTOCOL_VERSION, PluginToHost};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, watch};

use crate::config::{WhatsAppConfig, parse_canonical_phone};
use crate::contacts::{ContactRegistry, ContactResolution, is_valid_opaque_contact_ref};
use crate::ingress::{now_unix_ms, start_loopback_ingress};
use crate::transport::HttpTransport;

pub const PLUGIN_ID: &str = "whatsapp";
pub const CHANNEL_ID: &str = "whatsapp";
pub const DISPLAY_NAME: &str = "WhatsApp";

struct SharedState {
    connected: AtomicBool,
    detail: Mutex<String>,
    config: Mutex<Option<WhatsAppConfig>>,
    transport: Mutex<Option<Arc<HttpTransport>>>,
    contacts: Arc<ContactRegistry>,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    ingress_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            connected: AtomicBool::new(false),
            detail: Mutex::new("disconnected".to_owned()),
            config: Mutex::new(None),
            transport: Mutex::new(None),
            contacts: Arc::new(ContactRegistry::new()),
            stop_tx: Mutex::new(None),
            ingress_task: Mutex::new(None),
        }
    }
}

async fn emit_frame(tx: &mpsc::Sender<PluginToHost>, frame: PluginToHost) {
    let _ = tx.send(frame).await;
}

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
                        capabilities: vec!["receive_text".to_owned(), "send_text".to_owned()],
                        actions: Vec::new(),
                    },
                )
                .await;
            }
            HostToPlugin::Connect { config, .. } => {
                stop_ingress(&state).await;

                match WhatsAppConfig::from_env_and_connect_config(&config).and_then(|cfg| {
                    let transport = HttpTransport::new(cfg.clone())?;
                    Ok((cfg, Arc::new(transport)))
                }) {
                    Ok((cfg, transport)) => {
                        let ingress_detail = if let Some(addr) = cfg.ingress_addr() {
                            let (stop_tx, stop_rx) = watch::channel(false);
                            let out_tx_cb = out_tx.clone();
                            let on_inbound = Arc::new(move |envelope, text| {
                                let _ =
                                    out_tx_cb.try_send(PluginToHost::Inbound { envelope, text });
                            });
                            match start_loopback_ingress(
                                addr,
                                cfg.clone(),
                                Arc::clone(&state.contacts),
                                on_inbound,
                                stop_rx,
                            )
                            .await
                            {
                                Ok((bound, handle)) => {
                                    *state.stop_tx.lock().await = Some(stop_tx);
                                    *state.ingress_task.lock().await = Some(handle);
                                    Ok(format!("connected (loopback ingress {bound})"))
                                }
                                Err(err) => Err(err),
                            }
                        } else {
                            Ok("connected (outbound Cloud API ready)".to_owned())
                        };

                        match ingress_detail {
                            Ok(detail) => {
                                *state.config.lock().await = Some(cfg);
                                *state.transport.lock().await = Some(transport);
                                state.connected.store(true, Ordering::SeqCst);
                                *state.detail.lock().await = detail.clone();
                                emit_frame(
                                    &out_tx,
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
                                    &out_tx,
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
                    Err(err) => {
                        state.connected.store(false, Ordering::SeqCst);
                        *state.detail.lock().await = err.clone();
                        emit_frame(
                            &out_tx,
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
            HostToPlugin::Send {
                request_id,
                conversation_id,
                text,
                reply_to,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let result =
                        handle_send(&state, &conversation_id, &text, reply_to.as_deref()).await;
                    let frame = match result {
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
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::Status { request_id } => {
                let connected = state.connected.load(Ordering::SeqCst);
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
            HostToPlugin::Shutdown { .. } => {
                stop_ingress(&state).await;
                emit_frame(&out_tx, PluginToHost::Shutdown { ok: true }).await;
                break;
            }
            HostToPlugin::AuthStart { request_id, .. }
            | HostToPlugin::AuthPoll { request_id, .. } => {
                emit_frame(
                    &out_tx,
                    PluginToHost::AuthError {
                        request_id,
                        error: "interactive auth not supported; configure required_env via secrets"
                            .into(),
                        retryable: false,
                    },
                )
                .await;
            }
            HostToPlugin::ListConversations { request_id, .. } => {
                emit_frame(
                    &out_tx,
                    PluginToHost::Conversations {
                        request_id,
                        conversations: Vec::new(),
                        error: Some("list_conversations not supported".into()),
                    },
                )
                .await;
            }
            HostToPlugin::ListContacts { request_id, .. } => {
                emit_frame(
                    &out_tx,
                    PluginToHost::Contacts {
                        request_id,
                        contacts: Vec::new(),
                        error: Some("list_contacts not supported".into()),
                    },
                )
                .await;
            }
            HostToPlugin::FetchMessages {
                request_id,
                conversation_id,
                ..
            } => {
                emit_frame(
                    &out_tx,
                    PluginToHost::Messages {
                        request_id,
                        conversation_id,
                        messages: Vec::new(),
                        error: Some("fetch_messages not supported".into()),
                    },
                )
                .await;
            }
            HostToPlugin::InvokeAction {
                request_id, action, ..
            } => {
                emit_frame(
                    &out_tx,
                    PluginToHost::ActionResult {
                        request_id,
                        ok: false,
                        data: None,
                        error: Some(format!("unknown action `{action}`")),
                    },
                )
                .await;
            }
        }
    }

    stop_ingress(&state).await;
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

async fn stop_ingress(state: &SharedState) {
    if let Some(stop_tx) = state.stop_tx.lock().await.take() {
        let _ = stop_tx.send(true);
    }
    if let Some(mut handle) = state.ingress_task.lock().await.take()
        && tokio::time::timeout(Duration::from_millis(400), &mut handle)
            .await
            .is_err()
    {
        handle.abort();
        let _ = handle.await;
    }
    state.connected.store(false, Ordering::SeqCst);
}

async fn handle_send(
    state: &SharedState,
    conversation_id: &str,
    text: &str,
    reply_to: Option<&str>,
) -> Result<(String, i64), String> {
    let config = state
        .config
        .lock()
        .await
        .clone()
        .ok_or_else(|| "WhatsApp plugin is not connected".to_owned())?;
    let transport = state
        .transport
        .lock()
        .await
        .clone()
        .ok_or_else(|| "WhatsApp plugin is not connected".to_owned())?;

    if !config.send_authorized() {
        return Err(
            "WhatsApp outbound sending is disabled by EMO_WHATSAPP_SEND_AUTHORIZED".to_owned(),
        );
    }

    let target_digits = if is_valid_opaque_contact_ref(conversation_id) {
        match state
            .contacts
            .resolve(config.phone_number_id(), conversation_id, now_unix_ms())
        {
            ContactResolution::Resolved(digits) => digits,
            ContactResolution::WindowClosed => {
                return Err(
                    "WhatsApp 24-hour customer-service window is closed for this contact"
                        .to_owned(),
                );
            }
            ContactResolution::Unknown => {
                return Err("unknown WhatsApp opaque contact reference".to_owned());
            }
        }
    } else if let Some(digits) = parse_canonical_phone(conversation_id) {
        if !config.allows_explicit_destination(conversation_id) {
            return Err("WhatsApp recipient is not in EMO_WHATSAPP_ALLOWED_RECIPIENTS".to_owned());
        }
        zeroize::Zeroizing::new(digits.to_owned())
    } else {
        return Err(
            "WhatsApp destination must be an opaque contact:<hex> ref or allowlisted phone:<digits>"
                .to_owned(),
        );
    };

    let wamid = transport
        .send_text_with_retry(target_digits.as_str(), text, reply_to)
        .await
        .map_err(|e| e.to_string())?;
    Ok((wamid, now_unix_ms()))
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
