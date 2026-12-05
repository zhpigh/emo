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
use serde::Deserialize;
use serde_json::value::RawValue;
use subtle::ConstantTimeEq;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use zeroize::{Zeroize, Zeroizing};

use crate::client::{IpcLineReader, encode_line};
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
    let token = generate_token();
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
        token,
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

fn generate_token() -> Zeroizing<String> {
    use rand::RngCore;
    let mut bytes = Zeroizing::new([0_u8; 32]);
    rand::rng().fill_bytes(&mut *bytes);
    Zeroizing::new(hex::encode(*bytes))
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

fn decode_request(line: &mut [u8]) -> Option<Request> {
    #[derive(Deserialize)]
    struct SensitiveFields<'a> {
        #[serde(borrow)]
        token: &'a RawValue,
        #[serde(borrow)]
        body_base64: Option<&'a RawValue>,
    }

    // Flattened/tagged Serde derives can buffer values before seeing the tag.
    // Locate these fields using borrowed raw JSON, then wipe the values before
    // handing the rest to Serde. This also keeps invalid value types out of its
    // type errors and escaped strings out of serde_json's ordinary scratch Vec.
    if line
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())?
        != b'{'
    {
        return None;
    }
    let fields: SensitiveFields<'_> = serde_json::from_slice(line).ok()?;
    let token = emo_core::decode_secret_json_string(fields.token.get())?;
    let body = fields
        .body_base64
        .and_then(|raw| emo_core::decode_secret_json_string(raw.get()));
    let line_start = line.as_ptr() as usize;
    let range = |raw: &RawValue| {
        let offset = raw.get().as_ptr() as usize - line_start;
        offset..offset + raw.get().len()
    };
    let token_range = range(fields.token);
    let body_range = fields.body_base64.map(range);
    for span in std::iter::once(token_range).chain(body_range) {
        let field = &mut line[span];
        // Wipe the original wire bytes before clearing them. Failed raw-string
        // decoding therefore cannot leave the duplicate allocation sensitive.
        field.zeroize();
        field.fill(b' ');
        if field.len() >= 2 {
            field[..2].copy_from_slice(b"\"\"");
        } else {
            // A single-byte raw value can only be a number, not a string.
            field[0] = b'0';
        }
    }

    let mut request: Request = serde_json::from_slice(line).ok()?;
    request.token = token;
    match &mut request.command {
        Command::PrepareEmail { body_base64, .. } | Command::SendMessage { body_base64, .. } => {
            *body_base64 = body?;
        }
        _ => {}
    }
    Some(request)
}

async fn serve_connection(
    stream: UnixStream,
    shared: Arc<Shared>,
    mut shutdown: watch::Receiver<bool>,
) {
    let (reader, writer) = stream.into_split();
    let mut reader = IpcLineReader::new(reader);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let writer_task = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(response) = out_rx.recv().await {
            let Ok(encoded) = encode_line(&response) else {
                continue;
            };
            drop(response);
            if writer.write_all(&encoded).await.is_err() {
                break;
            }
            drop(encoded);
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
            line = reader.read_line(true) => {
                let mut line = match line {
                    Ok(Some(line)) if !line.iter().all(u8::is_ascii_whitespace) => line,
                    Ok(Some(_)) => continue,
                    Ok(None) | Err(_) => break,
                };
                let request = decode_request(&mut line);
                drop(line);
                let mut request = match request {
                    Some(request) => request,
                    None => {
                        let _ = out_tx.send(Response::error(0, "bad_request", "invalid IPC request"));
                        break;
                    }
                };
                if request.protocol != emo_core::PROTOCOL_VERSION || !shared.authorize(&request.token) {
                    let _ = out_tx.send(Response::error(request.id, "unauthorized", "invalid capability or protocol"));
                    break;
                }
                request.token.zeroize();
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
            let channels = shared.channels.read().unwrap();
            let views: Vec<MessageView> = messages
                .into_iter()
                .map(|mut view| {
                    if let Some(channel) = channels.get(&view.envelope.source) {
                        view.email = channel.email_metadata(&view.envelope.message_id);
                    }
                    view
                })
                .collect();
            Response::new(request.id, ResponseBody::Messages { messages: views })
        }
        Command::PrepareEmail {
            email,
            body_base64,
            file_name,
        } => match prepare_email(shared, &email, body_base64, file_name.as_deref()).await {
            Ok(prepared) => Response::new(request.id, ResponseBody::EmailPrepared { prepared }),
            Err(error) => Response::error(request.id, "prepare_failed", error.to_string()),
        },
        Command::SendMessage {
            channel,
            conversation_id,
            body_base64,
            file_name,
            reply_to,
            email,
        } => match send_message(
            shared,
            &channel,
            &conversation_id,
            body_base64,
            file_name.as_deref(),
            reply_to.as_deref(),
            email.as_ref(),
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

async fn prepare_email(
    shared: &Shared,
    request: &serde_json::Value,
    body_base64: Zeroizing<String>,
    file_name: Option<&str>,
) -> EmoResult<emo_core::EmailPreparation> {
    let channel_id = "email";
    if !shared.policy.permits_channel(channel_id) {
        return Err(EmoError::NotPermitted);
    }
    let body = decode_body(body_base64, &shared.policy)?;
    let channel = shared
        .channels
        .read()
        .unwrap()
        .get(channel_id)
        .cloned()
        .ok_or(EmoError::NotFound)?;
    channel.prepare_email(request, &body, file_name).await
}

fn decode_body(mut encoded: Zeroizing<String>, policy: &Policy) -> EmoResult<SecretBytes> {
    // Reject obviously oversized input before decoding while keeping the encoded
    // buffer zeroizing on every policy return path.
    let estimated_size = base64::decoded_len_estimate(encoded.len());
    if estimated_size > policy.max_message_bytes {
        encoded.zeroize();
        return Err(EmoError::MessageTooLarge {
            size: estimated_size,
            limit: policy.max_message_bytes,
        });
    }
    // Even a failed decode may already have written a plaintext prefix.
    let mut bytes = Zeroizing::new(vec![0; base64::decoded_len_estimate(encoded.len())]);
    let written = BASE64.decode_slice(encoded.as_bytes(), &mut bytes);
    encoded.zeroize();
    let written = written.map_err(|_| EmoError::InvalidInput("body_base64 is invalid".into()))?;
    if written == 0 {
        return Err(EmoError::InvalidInput("outbound body is empty".into()));
    }
    policy.check_size(written)?;
    bytes.truncate(written);
    Ok(SecretBytes::from_zeroizing(bytes))
}

fn is_email_draft_handle(value: &str) -> bool {
    let Some(handle) = value.strip_prefix("email:draft:") else {
        return false;
    };
    handle.len() == 64 && handle.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[allow(clippy::too_many_arguments)]
async fn send_message(
    shared: &Shared,
    channel_id: &str,
    conversation_id: &str,
    body_base64: Zeroizing<String>,
    file_name: Option<&str>,
    reply_to: Option<&str>,
    email: Option<&serde_json::Value>,
) -> EmoResult<SentRef> {
    let body = decode_body(body_base64, &shared.policy)?;
    if !shared.policy.permits_channel(channel_id)
        // Email destinations are governed by the draft binding and the owner's
        // per-account recipient allowlist. A random draft handle cannot be meaningfully
        // pre-listed in EMO_ALLOWED_CONVERSATIONS.
        || (channel_id != "email" && !shared.policy.permits_conversation(conversation_id))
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
    let result = if channel_id == "email" {
        let request = email.ok_or(EmoError::InvalidInput(
            "email send requires a prepared request".into(),
        ))?;
        let draft = request
            .get("draft")
            .and_then(serde_json::Value::as_str)
            .ok_or(EmoError::InvalidInput(
                "email send requires a draft handle".into(),
            ))?;
        if draft != conversation_id {
            return Err(EmoError::NotPermitted);
        }
        // Only a daemon-shaped opaque handle may become task-fact data. Reject
        // caller-selected strings before recording failures or sending them to SQLite.
        if !is_email_draft_handle(conversation_id) {
            return Err(EmoError::NotPermitted);
        }
        channel
            .send_email_prepared(conversation_id, &body, file_name)
            .await
    } else if let Some(file_name) = file_name {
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
