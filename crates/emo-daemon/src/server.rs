use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::{
    BudgetTracker, Channel, DesktopConnector, DesktopConversation, DesktopConversationView,
    DesktopFailure, DesktopStatus, EmoError, EmoResult, InboundMessage, MessageView, Policy,
    SecretBytes, SentRef, now_unix_ms,
};
use emo_store::{FactStore, TaskStatus};
use fs2::FileExt;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use zeroize::Zeroizing;

use crate::ipc::{Command, Request, Response, ResponseBody};
use crate::paths::{EmoPaths, set_file_private_permissions};
use crate::ring::{BoundedRing, RingConfig, RingStats};

#[derive(Debug, Clone, Default)]
pub struct ServerConfig {
    pub ring: RingConfig,
    pub policy: Policy,
}

struct Subscriber {
    conversation_id: Option<String>,
    sender: mpsc::UnboundedSender<MessageView>,
}

struct Shared {
    token: Zeroizing<String>,
    ring: Mutex<BoundedRing>,
    subscribers: Mutex<Vec<Subscriber>>,
    channels: RwLock<HashMap<String, Arc<dyn Channel>>>,
    policy: Policy,
    budget: Mutex<BudgetTracker>,
    store: Mutex<FactStore>,
    started_unix_ms: i64,
    shutdown: Mutex<Option<watch::Sender<bool>>>,
}

impl Shared {
    fn authorize(&self, supplied: &str) -> bool {
        supplied.as_bytes().ct_eq(self.token.as_bytes()).into()
    }

    fn publish(&self, message: &InboundMessage) {
        let view = MessageView::from(message.clone());
        let mut subscribers = self.subscribers.lock().unwrap();
        subscribers.retain(|subscriber| {
            if subscriber
                .conversation_id
                .as_ref()
                .is_some_and(|id| id != &message.envelope.conversation_id)
            {
                return true;
            }
            subscriber.sender.send(view.clone()).is_ok()
        });
    }

    fn ring_stats(&self) -> RingStats {
        self.ring.lock().unwrap().stats()
    }

    fn task_fact_count(&self) -> usize {
        self.store.lock().unwrap().count().unwrap_or(0)
    }

    pub fn shutdown(&self) {
        if let Some(sender) = self.shutdown.lock().unwrap().as_ref() {
            let _ = sender.send(true);
        }
    }
}

struct RuntimeFiles {
    _lock: std::fs::File,
    paths: EmoPaths,
}

impl Drop for RuntimeFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.paths.socket());
        let _ = std::fs::remove_file(self.paths.token());
    }
}

pub struct DaemonHandle {
    pub socket_path: std::path::PathBuf,
    pub token_path: std::path::PathBuf,
    shutdown_tx: watch::Sender<bool>,
    join: Option<JoinHandle<io::Result<()>>>,
    files: Option<RuntimeFiles>,
}

impl DaemonHandle {
    pub async fn shutdown(mut self) -> io::Result<()> {
        let _ = self.shutdown_tx.send(true);
        let mut join = self.join.take().expect("daemon task is present");
        let result = tokio::time::timeout(Duration::from_secs(5), &mut join)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "daemon shutdown timed out"))?;
        self.files.take();
        result?
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(join) = self.join.take() {
            join.abort();
        }
        self.files.take();
    }
}

struct DispatchOutcome {
    response: Response,
    subscription: Option<(u64, Option<String>, mpsc::UnboundedReceiver<MessageView>)>,
}

pub async fn start(
    paths: EmoPaths,
    config: ServerConfig,
    channels: Vec<Arc<dyn Channel>>,
) -> EmoResult<DaemonHandle> {
    paths.prepare()?;
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.lock())?;
    lock_file
        .try_lock_exclusive()
        .map_err(|_| EmoError::Channel("emo-daemon is already running for this home".into()))?;
    set_file_private_permissions(&paths.lock())?;

    // Hold the lock through a guard so every later failure removes the socket
    // and capability token. It is also the proof that this process owns the
    // home before any channel opens an outbound connection.
    let files = RuntimeFiles {
        _lock: lock_file,
        paths: paths.clone(),
    };

    // The lock proves no other daemon owns this path, so an old socket is stale.
    if paths.socket().exists() {
        std::fs::remove_file(paths.socket())?;
    }
    if paths.token().exists() {
        std::fs::remove_file(paths.token())?;
    }

    let store = FactStore::open(paths.database())
        .map_err(|_| EmoError::Channel("could not open task-fact store".into()))?;
    let token = Zeroizing::new(generate_token()?);
    write_token(&paths.token(), &token)?;

    let listener = UnixListener::bind(paths.socket())?;
    set_file_private_permissions(&paths.socket())?;

    // The daemon owns the lock and its runtime files at this point. Only now
    // may a channel open its outbound connection; a losing second daemon has
    // already returned above without touching the platform.
    for channel in &channels {
        if let Err(error) = channel.connect().await {
            for channel in &channels {
                channel.shutdown().await;
            }
            return Err(error);
        }
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let started_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let channel_map = channels
        .into_iter()
        .map(|channel| (channel.id().to_owned(), channel))
        .collect();
    let shared = Arc::new(Shared {
        token: Zeroizing::clone(&token),
        ring: Mutex::new(BoundedRing::new(config.ring)),
        subscribers: Mutex::new(Vec::new()),
        channels: RwLock::new(channel_map),
        policy: config.policy,
        budget: Mutex::new(BudgetTracker::default()),
        store: Mutex::new(store),
        started_unix_ms,
        shutdown: Mutex::new(Some(shutdown_tx.clone())),
    });

    let mut pump_join = JoinSet::new();
    for (id, channel) in shared.channels.read().unwrap().iter() {
        pump_join.spawn(spawn_channel_pump(
            id.clone(),
            Arc::clone(channel),
            Arc::clone(&shared),
            shutdown_rx.clone(),
        ));
    }

    let accept_shared = Arc::clone(&shared);
    let mut accept_shutdown = shutdown_rx;
    let join = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        let mut pump_join = pump_join;
        loop {
            tokio::select! {
                changed = accept_shutdown.changed() => {
                    if changed.is_ok() && *accept_shutdown.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    let (stream, _) = accepted?;
                    let shared = Arc::clone(&accept_shared);
                    let shutdown = accept_shutdown.clone();
                    connections.spawn(async move {
                        serve_connection(stream, shared, shutdown).await;
                    });
                }
            }
        }
        let channels: Vec<_> = accept_shared
            .channels
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for channel in channels {
            channel.shutdown().await;
        }
        pump_join.shutdown().await;
        connections.shutdown().await;
        Ok(())
    });

    Ok(DaemonHandle {
        socket_path: paths.socket(),
        token_path: paths.token(),
        shutdown_tx,
        join: Some(join),
        files: Some(files),
    })
}

fn generate_token() -> io::Result<String> {
    use rand::RngCore;
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    Ok(hex::encode(bytes))
}

fn write_token(path: &std::path::Path, token: &str) -> io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    set_file_private_permissions(path)
}

async fn spawn_channel_pump(
    channel_id: String,
    channel: Arc<dyn Channel>,
    shared: Arc<Shared>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_ok() && *shutdown.borrow() {
                    break;
                }
            }
            event = channel.next_event() => {
                let Some(message) = event else { break };
                if let Err(error) = accept_inbound(&shared, &message).await {
                    tracing::warn!(
                        channel = %channel_id,
                        message_id = %message.envelope.message_id,
                        size = message.envelope.size,
                        error = %error,
                        "rejected inbound message"
                    );
                }
            }
        }
    }
}

async fn accept_inbound(shared: &Shared, message: &InboundMessage) -> EmoResult<()> {
    message.validate()?;
    shared.policy.check_size(message.envelope.size)?;
    let stored_id = {
        let store = shared.store.lock().unwrap();
        store
            .record_inbound(&message.envelope)
            .map_err(|_| EmoError::Channel("task fact storage failed".into()))?
    };
    let retained = shared.ring.lock().unwrap().push(message.clone());
    shared.publish(message);
    tracing::info!(
        message_id = %message.envelope.message_id,
        conversation_id = %message.envelope.conversation_id,
        channel = %message.envelope.source,
        size = message.envelope.size,
        retained,
        stored_id,
        "accepted inbound message"
    );
    Ok(())
}

async fn serve_connection(
    stream: UnixStream,
    shared: Arc<Shared>,
    mut shutdown: watch::Receiver<bool>,
) {
    let (reader, writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let writer_task = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(response) = out_rx.recv().await {
            let Ok(mut encoded) = serde_json::to_vec(&response) else {
                continue;
            };
            encoded.push(b'\n');
            if writer.write_all(&encoded).await.is_err() {
                break;
            }
            let _ = writer.flush().await;
        }
    });
    let mut subscription_tasks = Vec::new();

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_ok() && *shutdown.borrow() {
                    break;
                }
            }
            line = lines.next_line() => {
                let line = match line {
                    Ok(Some(line)) if !line.trim().is_empty() => line,
                    Ok(Some(_)) => continue,
                    Ok(None) | Err(_) => break,
                };
                let request: Request = match serde_json::from_str(&line) {
                    Ok(request) => request,
                    Err(_) => {
                        let _ = out_tx.send(Response::error(0, "bad_request", "invalid IPC request"));
                        break;
                    }
                };
                if request.protocol != emo_core::PROTOCOL_VERSION || !shared.authorize(&request.token) {
                    let _ = out_tx.send(Response::error(request.id, "unauthorized", "invalid capability or protocol"));
                    break;
                }
                let is_stop = matches!(&request.command, Command::Stop);
                let outcome = dispatch(&shared, request).await;
                let _ = out_tx.send(outcome.response);
                if let Some((id, _conversation_id, mut receiver)) = outcome.subscription {
                    let tx = out_tx.clone();
                    let task = tokio::spawn(async move {
                        while let Some(message) = receiver.recv().await {
                            let response = Response::new(id, ResponseBody::Event { message });
                            if tx.send(response).is_err() {
                                break;
                            }
                        }
                    });
                    subscription_tasks.push(task);
                }
                if is_stop {
                    // The response writer drains before shutdown. Give it a brief turn.
                    tokio::task::yield_now().await;
                    break;
                }
            }
        }
    }

    for task in subscription_tasks {
        task.abort();
    }
    drop(out_tx);
    let _ = writer_task.await;
}

async fn dispatch(shared: &Shared, request: Request) -> DispatchOutcome {
    let response = match request.command {
        Command::Ping => Response::new(
            request.id,
            ResponseBody::Pong {
                version: env!("CARGO_PKG_VERSION").into(),
            },
        ),
        Command::Status => Response::new(
            request.id,
            ResponseBody::Status {
                started_unix_ms: shared.started_unix_ms,
                ring: shared.ring_stats(),
                task_facts: shared.task_fact_count(),
            },
        ),
        Command::Stop => {
            shared.shutdown();
            Response::new(request.id, ResponseBody::Stopping)
        }
        Command::ListChannels => {
            // `info()` may walk an accessibility tree (wechat), so keep it off
            // the runtime worker. Status/list is not an outbound send and must
            // not consume the send budget.
            let channels = shared
                .channels
                .read()
                .unwrap()
                .values()
                .cloned()
                .collect::<Vec<_>>();
            match tokio::task::spawn_blocking(move || {
                let mut infos: Vec<_> = channels.iter().map(|channel| channel.info()).collect();
                infos.sort_by(|a, b| a.id.cmp(&b.id));
                infos
            })
            .await
            {
                Ok(infos) => Response::new(request.id, ResponseBody::Channels { channels: infos }),
                Err(_) => Response::error(request.id, "desktop_internal", "info task failed"),
            }
        }
        Command::ListConversations => Response::new(
            request.id,
            ResponseBody::Conversations {
                conversations: shared.ring.lock().unwrap().conversations(),
            },
        ),
        Command::ReadMessages {
            conversation_id,
            after,
            limit,
        } => {
            let messages = shared.ring.lock().unwrap().read(
                conversation_id.as_deref(),
                after.as_deref(),
                limit.unwrap_or(50),
            );
            Response::new(
                request.id,
                ResponseBody::Messages {
                    messages: messages.into_iter().map(MessageView::from).collect(),
                },
            )
        }
        Command::SendMessage {
            channel,
            conversation_id,
            body_base64,
            file_name,
            reply_to,
        } => match send_message(
            shared,
            &channel,
            &conversation_id,
            &body_base64,
            file_name.as_deref(),
            reply_to.as_deref(),
        )
        .await
        {
            Ok(sent) => Response::new(request.id, ResponseBody::Sent { sent }),
            Err(error) => {
                let code = match &error {
                    EmoError::Desktop { state, reason } => {
                        format!("desktop_{}_{}", state.code(), reason.code())
                    }
                    EmoError::DesktopUnsupported => "desktop_unsupported".to_owned(),
                    _ => "send_failed".to_owned(),
                };
                Response::error(request.id, &code, error.to_string())
            }
        },
        Command::DesktopStatus { connector } => match desktop_status(shared, &connector).await {
            Ok(status) => Response::new(request.id, ResponseBody::DesktopStatus { status }),
            Err(error) => Response::error(request.id, error.code, &error.message),
        },
        Command::ListDesktopConversations { connector } => {
            match desktop_conversations(shared, &connector).await {
                Ok((status, conversations, error)) => Response::new(
                    request.id,
                    ResponseBody::DesktopConversations {
                        status,
                        conversations,
                        error,
                    },
                ),
                Err(error) => Response::error(request.id, error.code, &error.message),
            }
        }
        Command::ReadDesktopConversation {
            connector,
            target_id,
        } => match desktop_conversation(shared, &connector, &target_id).await {
            Ok((status, conversation, error)) => Response::new(
                request.id,
                ResponseBody::DesktopConversation {
                    status,
                    conversation,
                    error,
                },
            ),
            Err(error) => Response::error(request.id, error.code, &error.message),
        },
        Command::Subscribe { conversation_id } => {
            let (sender, receiver) = mpsc::unbounded_channel();
            shared.subscribers.lock().unwrap().push(Subscriber {
                conversation_id: conversation_id.clone(),
                sender,
            });
            return DispatchOutcome {
                response: Response::new(request.id, ResponseBody::Subscribed),
                subscription: Some((request.id, conversation_id, receiver)),
            };
        }
    };
    DispatchOutcome {
        response,
        subscription: None,
    }
}

fn desktop_channel(shared: &Shared, connector: &str) -> Option<Arc<dyn Channel>> {
    shared.channels.read().unwrap().get(connector).cloned()
}

struct DesktopCommandError {
    code: &'static str,
    message: String,
}

impl DesktopCommandError {
    fn not_found(message: impl Into<String>) -> Self {
        Self {
            code: "desktop_not_found",
            message: message.into(),
        }
    }

    fn budget(message: impl Into<String>) -> Self {
        Self {
            code: "budget_exceeded",
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: "desktop_internal",
            message: message.into(),
        }
    }
}

/// Desktop commands walk the whole WeChat accessibility tree on a blocking
/// thread, so they consume the same sliding-window budget as sends. Without
/// this an authorized client (including an agent acting on injected text)
/// could poll them in a tight loop and starve every other IPC client.
fn charge_desktop_budget(shared: &Shared) -> Result<(), DesktopCommandError> {
    shared
        .budget
        .lock()
        .unwrap()
        .check_and_record(shared.policy.rate, now_unix_ms())
        .map_err(|error| DesktopCommandError::budget(error.to_string()))
}

async fn desktop_status(
    shared: &Shared,
    connector: &str,
) -> Result<DesktopStatus, DesktopCommandError> {
    charge_desktop_budget(shared)?;
    let channel = desktop_channel(shared, connector).ok_or_else(|| {
        DesktopCommandError::not_found(format!("desktop connector {connector} is not configured"))
    })?;
    tokio::task::spawn_blocking(move || {
        let desktop = channel.desktop_connector().ok_or_else(|| {
            DesktopCommandError::not_found(format!(
                "channel {} is not a desktop connector",
                channel.id()
            ))
        })?;
        Ok::<_, DesktopCommandError>(desktop.status())
    })
    .await
    .map_err(|_| DesktopCommandError::internal("desktop status task failed"))?
}

async fn desktop_conversations(
    shared: &Shared,
    connector: &str,
) -> Result<
    (
        DesktopStatus,
        Vec<DesktopConversation>,
        Option<DesktopFailure>,
    ),
    DesktopCommandError,
> {
    charge_desktop_budget(shared)?;
    let channel = desktop_channel(shared, connector).ok_or_else(|| {
        DesktopCommandError::not_found(format!("desktop connector {connector} is not configured"))
    })?;
    tokio::task::spawn_blocking(move || {
        let desktop = channel.desktop_connector().ok_or_else(|| {
            DesktopCommandError::not_found(format!(
                "channel {} is not a desktop connector",
                channel.id()
            ))
        })?;
        let status = desktop.status();
        match desktop.list_visible_conversations() {
            Ok(conversations) => Ok((status, conversations, None)),
            Err(error) => Ok((status, Vec::new(), Some(error))),
        }
    })
    .await
    .map_err(|_| DesktopCommandError::internal("desktop conversation task failed"))?
}

async fn desktop_conversation(
    shared: &Shared,
    connector: &str,
    target_id: &str,
) -> Result<
    (
        DesktopStatus,
        Option<DesktopConversationView>,
        Option<DesktopFailure>,
    ),
    DesktopCommandError,
> {
    charge_desktop_budget(shared)?;
    let channel = desktop_channel(shared, connector).ok_or_else(|| {
        DesktopCommandError::not_found(format!("desktop connector {connector} is not configured"))
    })?;
    let target_id = target_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let desktop: &dyn DesktopConnector = channel.desktop_connector().ok_or_else(|| {
            DesktopCommandError::not_found(format!(
                "channel {} is not a desktop connector",
                channel.id()
            ))
        })?;
        let status = desktop.status();
        match desktop.read_visible_conversation() {
            Ok(conversation) => {
                if conversation.target_id != target_id {
                    return Ok((
                        status,
                        None,
                        Some(DesktopFailure::new(
                            emo_core::DesktopConnectorState::Error,
                            emo_core::DesktopReasonCode::ActiveTargetMismatch,
                        )),
                    ));
                }
                Ok((status, Some(conversation), None))
            }
            Err(error) => Ok((status, None, Some(error))),
        }
    })
    .await
    .map_err(|_| DesktopCommandError::internal("desktop conversation task failed"))?
}

const MAX_DESKTOP_TARGET_LABEL_CHARS: usize = 256;
const MAX_DESKTOP_TARGET_LABEL_BYTES: usize = 1024;

/// Daemon-side validation point for the display label that a caller must
/// provide for explicit desktop sends. It trims surrounding whitespace only;
/// there is no case folding, Unicode width folding, prefix matching, or
/// substring matching. The value is never echoed in an error.
///
/// The forbidden-character check runs on the raw value before trimming, so an
/// invisible or bidirectional character at either boundary is rejected rather
/// than silently stripped. Only ordinary Unicode whitespace is trimmed.
///
/// Pending integration: call this from `send_message` after the IPC
/// `SendMessage` command carries `desktop_target_label`. It is implemented and
/// tested here so the batch that adds the IPC field only adds the call.
#[allow(dead_code)]
fn normalize_desktop_target_label(raw: &str) -> EmoResult<&str> {
    if raw.chars().any(is_forbidden_desktop_label_char) {
        return Err(EmoError::InvalidInput(
            "desktop_target_label must not contain control, invisible, bidi formatting, or line/paragraph separator characters"
                .into(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(EmoError::InvalidInput(
            "desktop_target_label must not be empty".into(),
        ));
    }
    if trimmed.chars().count() > MAX_DESKTOP_TARGET_LABEL_CHARS
        || trimmed.len() > MAX_DESKTOP_TARGET_LABEL_BYTES
    {
        return Err(EmoError::InvalidInput(format!(
            "desktop_target_label must be at most {MAX_DESKTOP_TARGET_LABEL_CHARS} characters"
        )));
    }
    Ok(trimmed)
}

fn is_forbidden_desktop_label_char(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{00AD}'                  // soft hyphen
                | '\u{061C}'            // Arabic letter mark
                | '\u{180E}'            // Mongolian vowel separator
                | '\u{200B}'..='\u{200F}' // zero-width and bidi marks
                | '\u{2028}' | '\u{2029}' // line and paragraph separators
                | '\u{202A}'..='\u{202E}' // bidi embedding/override
                | '\u{2060}'..='\u{2064}' // word joiner and invisible operators
                | '\u{2066}'..='\u{206F}' // bidi isolates and deprecated controls
                | '\u{FEFF}'             // zero-width no-break space / BOM
                | '\u{FFF9}'..='\u{FFFB}' // interlinear annotation
        )
}

#[allow(clippy::too_many_arguments)]
async fn send_message(
    shared: &Shared,
    channel_id: &str,
    conversation_id: &str,
    body_base64: &str,
    file_name: Option<&str>,
    reply_to: Option<&str>,
) -> EmoResult<SentRef> {
    let bytes = BASE64
        .decode(body_base64)
        .map_err(|_| EmoError::InvalidInput("body_base64 is invalid".into()))?;
    if bytes.is_empty() {
        return Err(EmoError::InvalidInput("outbound body is empty".into()));
    }
    shared.policy.check_size(bytes.len())?;
    if !shared.policy.permits_channel(channel_id)
        || !shared.policy.permits_conversation(conversation_id)
    {
        return Err(EmoError::NotPermitted);
    }
    let now = now_unix_ms();
    shared
        .budget
        .lock()
        .unwrap()
        .check_and_record(shared.policy.rate, now)?;

    let channel = shared
        .channels
        .read()
        .unwrap()
        .get(channel_id)
        .cloned()
        .ok_or(EmoError::NotFound)?;
    let body = SecretBytes::new(bytes);
    let result = if let Some(file_name) = file_name {
        channel
            .send_file(conversation_id, file_name, &body, reply_to)
            .await
    } else {
        std::str::from_utf8(body.as_bytes())
            .map_err(|_| EmoError::InvalidInput("text message is not UTF-8".into()))?;
        channel.send_text(conversation_id, &body, reply_to).await
    };
    match result {
        Ok(sent) => {
            shared
                .store
                .lock()
                .unwrap()
                .record_outbound(&sent, TaskStatus::Sent)
                .map_err(|_| EmoError::Channel("task fact storage failed".into()))?;
            tracing::info!(
                channel = %sent.channel,
                conversation_id = %sent.conversation_id,
                message_id = %sent.message_id,
                size = sent.size,
                "sent outbound message"
            );
            Ok(sent)
        }
        Err(error) => {
            let failed = SentRef {
                channel: channel_id.into(),
                conversation_id: conversation_id.into(),
                message_id: format!("failed-{now}"),
                timestamp: now,
                size: body.len(),
            };
            let _ = shared
                .store
                .lock()
                .unwrap()
                .record_outbound(&failed, TaskStatus::Failed);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_target_label_trims_and_bounds_but_does_not_fold() {
        assert_eq!(
            normalize_desktop_target_label("  Alice  ").unwrap(),
            "Alice"
        );
        assert_eq!(
            normalize_desktop_target_label("Alice Bob").unwrap(),
            "Alice Bob"
        );
        assert_eq!(normalize_desktop_target_label("  张伟  ").unwrap(), "张伟");
        assert_eq!(
            normalize_desktop_target_label("\u{3000}张伟\u{3000}").unwrap(),
            "张伟"
        );
        assert_eq!(
            normalize_desktop_target_label("产品讨论群").unwrap(),
            "产品讨论群"
        );
        assert_eq!(
            normalize_desktop_target_label("Alice & Bob").unwrap(),
            "Alice & Bob"
        );
        let max = "a".repeat(MAX_DESKTOP_TARGET_LABEL_CHARS);
        assert_eq!(normalize_desktop_target_label(&max).unwrap(), max.as_str());
        let too_long = "a".repeat(MAX_DESKTOP_TARGET_LABEL_CHARS + 1);
        assert!(normalize_desktop_target_label(&too_long).is_err());
    }

    #[test]
    fn desktop_target_label_rejects_empty_and_invisible_characters() {
        for raw in [
            "",
            "   ",
            "\n",
            "A\nB",
            "A\tB",
            "A\u{200B}B",
            "A\u{202E}B",
            "A\u{2066}B",
            "\0",
        ] {
            assert!(
                normalize_desktop_target_label(raw).is_err(),
                "must reject {raw:?}"
            );
        }
    }

    #[test]
    fn desktop_target_label_rejects_invisible_bidi_and_separator_characters() {
        let forbidden: &[char] = &[
            '\u{00AD}', '\u{061C}', '\u{180E}', '\u{200B}', '\u{200C}', '\u{200D}', '\u{200E}',
            '\u{200F}', '\u{2028}', '\u{2029}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2060}', '\u{2061}', '\u{2062}', '\u{2063}', '\u{2064}', '\u{2066}',
            '\u{2067}', '\u{2068}', '\u{2069}', '\u{206A}', '\u{206B}', '\u{206C}', '\u{206D}',
            '\u{206E}', '\u{206F}', '\u{FEFF}', '\u{FFF9}', '\u{FFFA}', '\u{FFFB}',
        ];
        for &character in forbidden {
            for raw in [
                format!("A{character}B"),
                format!("{character}Alice"),
                format!("Alice{character}"),
            ] {
                assert!(
                    normalize_desktop_target_label(&raw).is_err(),
                    "must reject U+{:04X} in {raw:?}",
                    character as u32
                );
            }
        }
    }

    #[test]
    fn desktop_target_label_errors_do_not_echo_the_value() {
        let error = normalize_desktop_target_label("秘密联系人\u{061C}")
            .unwrap_err()
            .to_string();
        assert!(!error.contains("秘密联系人"));
        assert!(error.contains("desktop_target_label"));
    }
}
