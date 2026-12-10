use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_proto::{
    Envelope, HostToPlugin, MAX_FRAME_BYTES, MessageKind, PROTOCOL_VERSION, PluginToHost,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, watch};
use zeroize::Zeroizing;

use crate::config::{EmailConfig, ReconnectBudgetConfig};
use crate::discovery::is_valid_email_address;
use crate::imap::poll_mailbox;
use crate::mime::{ParsedEmail, format_rfc5322_message, generate_message_id, parse_raw_email};
use crate::smtp::send_message;

pub const PLUGIN_ID: &str = "email";
pub const CHANNEL_ID: &str = "email";
pub const DISPLAY_NAME: &str = "邮件";
const MAX_THREADS: usize = 2_048;
const SEEN_CAPACITY: usize = 4_096;

pub fn hash_value(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn hash_sender(address: &str) -> String {
    format!("sha256:{}", hash_value(&address.to_ascii_lowercase()))
}

pub fn derive_thread_id(parsed: &ParsedEmail) -> String {
    let root = parsed
        .references
        .first()
        .or(parsed.in_reply_to.as_ref())
        .map(String::as_str)
        .unwrap_or(&parsed.message_id);
    format!("thread:{}", &hash_value(root)[..24])
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
struct ThreadContext {
    reply_address: Zeroizing<String>,
    subject: Zeroizing<String>,
    last_message_id: String,
    references: Vec<String>,
}

/// Memory-only bounded thread index (zero disk persistence).
struct ThreadIndex {
    entries: HashMap<String, ThreadContext>,
    order: VecDeque<String>,
}

impl ThreadIndex {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn record(&mut self, thread_id: &str, parsed: &ParsedEmail) {
        let mut refs = parsed.references.clone();
        if let Some(in_reply) = &parsed.in_reply_to
            && !refs.iter().any(|r| r == in_reply)
        {
            refs.push(in_reply.clone());
        }
        if !refs.iter().any(|r| r == &parsed.message_id) {
            refs.push(parsed.message_id.clone());
        }
        let ctx = ThreadContext {
            reply_address: parsed.from.clone(),
            subject: parsed.subject.clone(),
            last_message_id: parsed.message_id.clone(),
            references: refs,
        };
        if self.entries.insert(thread_id.to_owned(), ctx).is_none() {
            self.order.push_back(thread_id.to_owned());
        }
        if self.order.len() > MAX_THREADS
            && let Some(old) = self.order.pop_front()
        {
            self.entries.remove(&old);
        }
    }

    fn get(&self, thread_id: &str) -> Option<ThreadContext> {
        self.entries.get(thread_id).cloned()
    }
}

struct SeenKeys {
    keys: HashSet<(Option<u32>, u32)>,
    order: VecDeque<(Option<u32>, u32)>,
}

impl SeenKeys {
    fn new() -> Self {
        Self {
            keys: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, key: (Option<u32>, u32)) -> bool {
        if !self.keys.insert(key) {
            return true;
        }
        self.order.push_back(key);
        if self.order.len() > SEEN_CAPACITY
            && let Some(old) = self.order.pop_front()
        {
            self.keys.remove(&old);
        }
        false
    }
}

/// Bounded reconnect budget with exponential backoff.
#[derive(Debug, Clone)]
pub struct ReconnectBudget {
    config: ReconnectBudgetConfig,
    consecutive_failures: u32,
}

impl ReconnectBudget {
    pub fn new(config: ReconnectBudgetConfig) -> Self {
        Self {
            config,
            consecutive_failures: 0,
        }
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    pub fn record_failure(&mut self) -> Option<Duration> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.config.max_attempts {
            return None;
        }
        let exp = 1u32
            .checked_shl(self.consecutive_failures.saturating_sub(1).min(16))
            .unwrap_or(u32::MAX);
        Some(
            self.config
                .initial_backoff
                .saturating_mul(exp)
                .min(self.config.max_backoff),
        )
    }
}

struct SharedState {
    connected: AtomicBool,
    detail: Mutex<String>,
    config: Mutex<Option<EmailConfig>>,
    threads: Mutex<ThreadIndex>,
    out_seq: AtomicU64,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    poll_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            connected: AtomicBool::new(false),
            detail: Mutex::new("disconnected".to_owned()),
            config: Mutex::new(None),
            threads: Mutex::new(ThreadIndex::new()),
            out_seq: AtomicU64::new(0),
            stop_tx: Mutex::new(None),
            poll_task: Mutex::new(None),
        }
    }
}

async fn emit_frame(tx: &mpsc::Sender<PluginToHost>, frame: PluginToHost) {
    let _ = tx.send(frame).await;
}

async fn run_poll_loop(
    config: EmailConfig,
    out_tx: mpsc::Sender<PluginToHost>,
    state: Arc<SharedState>,
    mut stop: watch::Receiver<bool>,
) {
    let mut last_seen_uid: Option<u32> = None;
    let mut seen = SeenKeys::new();
    let mut budget = ReconnectBudget::new(config.reconnect());
    let mut was_connected = false;

    loop {
        if *stop.borrow() {
            break;
        }

        let poll_res = {
            let fut = poll_mailbox(&config, last_seen_uid);
            tokio::pin!(fut);
            tokio::select! {
                _ = stop.changed() => None,
                res = &mut fut => Some(res),
            }
        };
        let Some(poll_res) = poll_res else {
            break;
        };

        match poll_res {
            Ok(outcome) => {
                budget.record_success();
                if !was_connected {
                    was_connected = true;
                    state.connected.store(true, Ordering::SeqCst);
                    let detail = format!("connected ({})", config.provider());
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

                for fetched in outcome.messages {
                    if seen.insert((outcome.uidvalidity, fetched.uid)) {
                        continue;
                    }
                    let fallback_id = format!("imap-uid-{}", fetched.uid);
                    if let Some(parsed) = parse_raw_email(&fetched.raw_rfc5322, &fallback_id) {
                        let thread_id = derive_thread_id(&parsed);
                        state.threads.lock().await.record(&thread_id, &parsed);
                        let envelope = Envelope {
                            source: CHANNEL_ID.to_owned(),
                            conversation_id: thread_id,
                            message_id: parsed.message_id.clone(),
                            timestamp_ms: now_unix_ms(),
                            sender_hash: hash_sender(parsed.from.as_str()),
                            kind: MessageKind::Text,
                            size: parsed.text.len(),
                            reply_to: parsed.in_reply_to.clone(),
                            mentions: Vec::new(),
                        };
                        if envelope.validate().is_ok() {
                            let text = parsed.text.as_str().to_owned();
                            let sent = tokio::select! {
                                _ = stop.changed() => {
                                    state.connected.store(false, Ordering::SeqCst);
                                    return;
                                }
                                res = out_tx.send(PluginToHost::Inbound { envelope, text }) => res,
                            };
                            if sent.is_err() {
                                state.connected.store(false, Ordering::SeqCst);
                                return;
                            }
                        }
                    }
                }
                if outcome.highest_uid > 0 {
                    last_seen_uid = Some(outcome.highest_uid);
                }

                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(config.poll_interval()) => {}
                }
            }
            Err(err) => {
                was_connected = false;
                state.connected.store(false, Ordering::SeqCst);
                match budget.record_failure() {
                    Some(delay) => {
                        let detail = format!("reconnecting: {err}");
                        *state.detail.lock().await = detail.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(detail),
                            },
                        )
                        .await;
                        tokio::select! {
                            _ = stop.changed() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    None => {
                        let detail = "reconnect_budget_exhausted".to_owned();
                        *state.detail.lock().await = detail.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(detail),
                            },
                        )
                        .await;
                        break;
                    }
                }
            }
        }
    }

    state.connected.store(false, Ordering::SeqCst);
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
                    },
                )
                .await;
            }
            HostToPlugin::Connect { config, .. } => {
                stop_poll_task(&state).await;

                match EmailConfig::from_env_and_connect_config(&config) {
                    Ok(cfg) => {
                        *state.config.lock().await = Some(cfg.clone());
                        let (stop_tx, stop_rx) = watch::channel(false);
                        *state.stop_tx.lock().await = Some(stop_tx);
                        let task = tokio::spawn(run_poll_loop(
                            cfg,
                            out_tx.clone(),
                            Arc::clone(&state),
                            stop_rx,
                        ));
                        *state.poll_task.lock().await = Some(task);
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
                stop_poll_task(&state).await;
                emit_frame(&out_tx, PluginToHost::Shutdown { ok: true }).await;
                break;
            }
        }
    }

    stop_poll_task(&state).await;
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

async fn stop_poll_task(state: &SharedState) {
    if let Some(stop_tx) = state.stop_tx.lock().await.take() {
        let _ = stop_tx.send(true);
    }
    if let Some(mut handle) = state.poll_task.lock().await.take()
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
        .ok_or_else(|| "email plugin is not connected".to_owned())?;

    let (recipient, subject, in_reply_to, references) = if conversation_id.starts_with("thread:") {
        let ctx = state
            .threads
            .lock()
            .await
            .get(conversation_id)
            .ok_or_else(|| "unknown email thread conversation_id".to_owned())?;
        let subj = if ctx.subject.is_empty() {
            "Re: (no subject)".to_owned()
        } else if ctx.subject.to_ascii_lowercase().starts_with("re:") {
            ctx.subject.as_str().to_owned()
        } else {
            format!("Re: {}", ctx.subject.as_str())
        };
        let reply_id = reply_to
            .map(str::to_owned)
            .unwrap_or(ctx.last_message_id.clone());
        (
            ctx.reply_address,
            Zeroizing::new(subj),
            Some(reply_id),
            ctx.references,
        )
    } else {
        let raw_addr = conversation_id
            .strip_prefix("mailto:")
            .unwrap_or(conversation_id)
            .trim();
        if !is_valid_email_address(raw_addr) {
            return Err(
                "email destination must be a known thread:<id> or valid mailto:<address>"
                    .to_owned(),
            );
        }
        (
            Zeroizing::new(raw_addr.to_ascii_lowercase()),
            Zeroizing::new("Message from emo".to_owned()),
            reply_to.map(str::to_owned),
            Vec::new(),
        )
    };

    let seq = state.out_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let msg_id = generate_message_id(config.address(), seq);
    let rfc5322 = format_rfc5322_message(
        config.address(),
        recipient.as_str(),
        subject.as_str(),
        &msg_id,
        in_reply_to.as_deref(),
        &references,
        text,
    )?;

    send_message(&config, recipient.as_str(), &rfc5322).await?;
    Ok((msg_id, now_unix_ms()))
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
