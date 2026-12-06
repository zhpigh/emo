use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::{
    BudgetTracker, Channel, DesktopConnector, DesktopConversation, DesktopConversationView,
    DesktopFailure, DesktopStatus, EmoError, EmoResult, InboundMessage, MessageView, Policy,
    SecretBytes, SentRef, now_unix_ms,
};
use emo_store::{FactStore, TaskStatus};
use emo_webhook::{
    EventAcceptance, PendingWebhookEvent, WebhookConfig, WebhookRegistry, WebhookServer,
};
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
    pub webhook: WebhookConfig,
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
    webhooks: WebhookRegistry,
    webhook_listener_ready: AtomicBool,
    policy: Policy,
    budget: Mutex<BudgetTracker>,
    // Serialize email preflight, budget reservation, and single-use delivery so
    // a denial cannot charge budget and concurrent calls cannot race one draft.
    email_send_lock: tokio::sync::Mutex<()>,
    store: Arc<tokio::sync::Mutex<FactStore>>,
    started_unix_ms: i64,
    shutdown: Mutex<Option<watch::Sender<bool>>>,
}

impl Shared {
    fn authorize(&self, supplied: &str) -> bool {
        supplied.as_bytes().ct_eq(self.token.as_bytes()).into()
    }

    fn publish(&self, message: &InboundMessage, email_metadata: Option<serde_json::Value>) {
        let mut view = MessageView::from(message.clone());
        view.email = email_metadata;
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

    async fn with_store<T, F>(&self, operation: F) -> EmoResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&FactStore) -> emo_store::StoreResult<T> + Send + 'static,
    {
        let store = Arc::clone(&self.store).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            operation(&store).map_err(|_| EmoError::Channel("task fact storage failed".into()))
        })
        .await
        .map_err(|_| EmoError::Channel("task fact storage task failed".into()))?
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
        let _ = std::fs::remove_file(self.paths.webhook_socket());
    }
}

pub struct DaemonHandle {
    pub socket_path: std::path::PathBuf,
    pub token_path: std::path::PathBuf,
    pub webhook_socket_path: std::path::PathBuf,
    pub webhook_socket: Option<std::path::PathBuf>,
    shutdown_tx: watch::Sender<bool>,
    join: Option<JoinHandle<io::Result<()>>>,
    files: Option<RuntimeFiles>,
}

impl DaemonHandle {
    pub async fn wait_closed(&mut self) -> io::Result<()> {
        let join = self.join.as_mut().expect("daemon task is present");
        let result = join
            .await
            .map_err(io::Error::other)
            .and_then(|result| result);
        self.join.take();
        self.files.take();
        result
    }

    pub async fn shutdown(mut self) -> io::Result<()> {
        let _ = self.shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(5), self.wait_closed())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "daemon shutdown timed out"))?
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
    start_with_accept_failure(paths, config, channels, false).await
}

async fn start_with_accept_failure(
    paths: EmoPaths,
    config: ServerConfig,
    channels: Vec<Arc<dyn Channel>>,
    inject_accept_failure: bool,
) -> EmoResult<DaemonHandle> {
    let ServerConfig {
        ring,
        policy,
        webhook:
            WebhookConfig {
                registry: webhook_registry,
                listener: webhook_listener,
            },
    } = config;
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
    if paths.webhook_socket().exists() {
        std::fs::remove_file(paths.webhook_socket())?;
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
        token: Zeroizing::clone(&token),
        ring: Mutex::new(BoundedRing::new(ring)),
        subscribers: Mutex::new(Vec::new()),
        channels: RwLock::new(channel_map),
        webhooks: webhook_registry.clone(),
        webhook_listener_ready: AtomicBool::new(false),
        policy,
        budget: Mutex::new(BudgetTracker::default()),
        email_send_lock: tokio::sync::Mutex::new(()),
        store: Arc::new(tokio::sync::Mutex::new(store)),
        started_unix_ms,
        shutdown: Mutex::new(Some(shutdown_tx.clone())),
    });

    // Webhook ingress is deliberately started only after the exclusive home
    // lock is held and all channel connectors have connected successfully. A
    // private Unix socket prevents a recycled TCP port from receiving gateway
    // credentials or message bodies after a crash.
    let mut webhook = match webhook_listener {
        Some(listener) => {
            match WebhookServer::start(listener, webhook_registry, paths.webhook_socket()).await {
                Ok(server) => {
                    shared.webhook_listener_ready.store(true, Ordering::Release);
                    tracing::info!(path = %server.local_path().display(), "local webhook ingress ready");
                    Some(server)
                }
                Err(error) => {
                    let channels: Vec<_> =
                        shared.channels.read().unwrap().values().cloned().collect();
                    for channel in channels {
                        channel.shutdown().await;
                    }
                    return Err(EmoError::Channel(format!(
                        "could not start local webhook ingress: {error}"
                    )));
                }
            }
        }
        None => None,
    };
    let webhook_socket = webhook
        .as_ref()
        .map(|server| server.local_path().to_path_buf());
    let mut webhook_pump = webhook.as_mut().map(|server| {
        let inbound = server.take_inbound();
        tokio::spawn(spawn_webhook_pump(
            inbound,
            Arc::clone(&shared),
            shutdown_rx.clone(),
        ))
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
        let mut accept_failure = None;
        loop {
            tokio::select! {
                changed = accept_shutdown.changed() => {
                    if changed.is_ok() && *accept_shutdown.borrow() {
                        break;
                    }
                }
                accepted = async {
                    if inject_accept_failure {
                        Err(io::Error::other("injected IPC accept failure"))
                    } else {
                        listener.accept().await
                    }
                } => {
                    match accepted {
                        Ok((stream, _)) => {
                            let shared = Arc::clone(&accept_shared);
                            let shutdown = accept_shutdown.clone();
                            connections.spawn(async move {
                                serve_connection(stream, shared, shutdown).await;
                            });
                        }
                        Err(error) => {
                            accept_failure = Some(error);
                            break;
                        }
                    }
                }
                _ = async {
                    match webhook.as_mut() {
                        Some(server) => server.wait_closed().await,
                        None => std::future::pending::<()>().await,
                    }
                }, if webhook.is_some() => {
                    accept_shared.webhook_listener_ready.store(false, Ordering::Release);
                    tracing::error!("webhook listener closed; stopping daemon");
                    break;
                }
            }
        }
        // Stop taking new events on every exit path, including listener errors.
        // Do not abort pumps: a started SQLite write runs to completion even if
        // its async waiter is aborted, and can otherwise outlive shutdown.
        accept_shared.shutdown();
        let channels: Vec<_> = accept_shared
            .channels
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();
        accept_shared
            .webhook_listener_ready
            .store(false, Ordering::Release);
        if let Some(server) = webhook.take() {
            let _ = server.shutdown().await;
        }
        if let Some(pump) = webhook_pump.take() {
            let _ = pump.await;
        }
        while pump_join.join_next().await.is_some() {}
        for channel in channels {
            channel.shutdown().await;
        }
        connections.shutdown().await;
        // An aborted IPC task may already have handed its guard to a blocking
        // store operation. Wait for that operation before releasing the home.
        drop(accept_shared.store.lock().await);
        if let Some(error) = accept_failure {
            return Err(error);
        }
        Ok(())
    });

    Ok(DaemonHandle {
        socket_path: paths.socket(),
        token_path: paths.token(),
        webhook_socket_path: paths.webhook_socket(),
        webhook_socket,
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
    write_private_file(path, token.as_bytes())
}

fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    set_file_private_permissions(path)
}

async fn spawn_webhook_pump(
    mut inbound: mpsc::Receiver<PendingWebhookEvent>,
    shared: Arc<Shared>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_ok() && *shutdown.borrow() {
                    break;
                }
            }
            pending = inbound.recv() => {
                let Some(pending) = pending else { break };
                let (event, acceptance) = pending.into_parts();
                if !acceptance.try_start() {
                    acceptance.finish(EventAcceptance::Failed);
                    continue;
                }
                let connection_id = event.envelope.connection_id.clone();
                let event_id = event.envelope.event_id.clone();
                let message = event.into_inbound();
                let result = accept_inbound(&shared, &message).await;
                let outcome = match result {
                    Ok(()) => EventAcceptance::Accepted,
                    Err(InboundAcceptError::Rejected) => EventAcceptance::Rejected,
                    Err(InboundAcceptError::Failed) => EventAcceptance::Failed,
                };
                if outcome != EventAcceptance::Accepted {
                    tracing::warn!(
                        connection_id = %connection_id,
                        event_id = %event_id,
                        size = message.envelope.size,
                        acceptance = ?outcome,
                        "rejected webhook event"
                    );
                }
                acceptance.finish(outcome);
            }
        }
    }
}

fn log_message_id<'a>(channel: &str, message_id: &'a str) -> &'a str {
    if channel == "mastodon" {
        "<redacted>"
    } else {
        message_id
    }
}

fn log_conversation_id<'a>(channel: &str, conversation_id: &'a str) -> &'a str {
    if matches!(channel, "mastodon" | "messenger") {
        "<redacted>"
    } else {
        conversation_id
    }
}

async fn spawn_channel_pump(
    channel_id: String,
    channel: Arc<dyn Channel>,
    shared: Arc<Shared>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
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
                        message_id = %log_message_id(
                            channel_id.as_str(),
                            message.envelope.message_id.as_str()
                        ),
                        size = message.envelope.size,
                        error = %error,
                        "rejected inbound message"
                    );
                }
            }
        }
    }
}

enum InboundAcceptError {
    Rejected,
    Failed,
}

impl From<EmoError> for InboundAcceptError {
    fn from(error: EmoError) -> Self {
        match error {
            EmoError::InvalidInput(_)
            | EmoError::MessageTooLarge { .. }
            | EmoError::NotPermitted
            | EmoError::BudgetExceeded { .. } => Self::Rejected,
            _ => Self::Failed,
        }
    }
}

impl std::fmt::Display for InboundAcceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Rejected => "inbound message rejected",
            Self::Failed => "inbound message acceptance failed",
        })
    }
}

async fn accept_inbound(
    shared: &Shared,
    message: &InboundMessage,
) -> Result<(), InboundAcceptError> {
    message.validate()?;
    shared.policy.check_size(message.envelope.size)?;
    let email_metadata = {
        let channels = shared.channels.read().unwrap();
        channels
            .get(&message.envelope.source)
            .and_then(|channel| channel.email_metadata(&message.envelope.message_id))
    };
    if !shared
        .ring
        .lock()
        .unwrap()
        .can_retain(message.body.len(), email_metadata.as_ref())
    {
        return Err(InboundAcceptError::Rejected);
    }
    // SQLite contention must not stall the Tokio worker or make the HTTP
    // acceptance deadline cooperative rather than a hard boundary.
    let envelope = message.envelope.clone();
    let stored_id = shared
        .with_store(move |store| store.record_inbound(&envelope))
        .await?;
    let retained = shared
        .ring
        .lock()
        .unwrap()
        .push_with_email_metadata(message.clone(), email_metadata.clone());
    if !retained {
        return Err(InboundAcceptError::Rejected);
    }
    shared.publish(message, email_metadata);
    tracing::info!(
        message_id = %log_message_id(
            message.envelope.source.as_str(),
            message.envelope.message_id.as_str()
        ),
        conversation_id = %log_conversation_id(
            message.envelope.source.as_str(),
            message.envelope.conversation_id.as_str()
        ),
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
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Response>();
    let writer_task = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(response) = out_rx.recv().await {
            let Ok(encoded) = encode_line(&response) else {
                // Never silently skip a response or event: that would make an
                // omitted message look like an empty poll to an authorized
                // caller. Replace it with an explicit metadata-only error.
                let fallback = Response::error(
                    response.id,
                    "response_too_large",
                    "IPC response exceeds the line limit",
                );
                let Ok(encoded) = encode_line(&fallback) else {
                    continue;
                };
                drop(response);
                if writer.write_all(&encoded).await.is_err() {
                    break;
                }
                drop(encoded);
                let _ = writer.flush().await;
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

fn messages_response(
    id: u64,
    messages: Vec<MessageView>,
    next_cursor: Option<String>,
    overflow: bool,
) -> Response {
    Response::new(
        id,
        ResponseBody::Messages {
            messages,
            next_cursor,
            overflow,
        },
    )
}

/// Build a page that always fits the newline-delimited IPC limit. Oversized
/// individual messages are omitted rather than truncated; the returned cursor
/// lets an authorized caller continue after them without an ambiguous partial
/// JSON response.
fn bounded_messages_response(
    id: u64,
    ring: &mut BoundedRing,
    conversation_id: Option<&str>,
    after: Option<&str>,
    limit: usize,
) -> Response {
    let page = ring.read_page(conversation_id, after, limit);
    let next_cursor = if page.overflow {
        page.messages
            .last()
            .map(|message| message.envelope.message_id.clone())
    } else {
        None
    };
    let response = messages_response(id, page.messages, next_cursor, page.overflow);
    if encode_line(&response).is_ok() {
        return response;
    }

    let messages = match response.body {
        ResponseBody::Messages { messages, .. } => messages,
        _ => unreachable!("message response body was just constructed"),
    };
    let mut low = 0;
    let mut high = messages.len();
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        let next_cursor = if middle == 0 {
            messages
                .first()
                .map(|message| message.envelope.message_id.clone())
        } else {
            Some(messages[middle - 1].envelope.message_id.clone())
        };
        let candidate = messages_response(id, messages[..middle].to_vec(), next_cursor, true);
        if encode_line(&candidate).is_ok() {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    let next_cursor = if low == 0 {
        messages
            .first()
            .map(|message| message.envelope.message_id.clone())
    } else {
        Some(messages[low - 1].envelope.message_id.clone())
    };
    let mut messages = messages;
    messages.truncate(low);
    messages_response(id, messages, next_cursor, true)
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
                task_facts: shared.with_store(FactStore::count).await.unwrap_or(0),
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
        Command::ListConnections => Response::new(
            request.id,
            ResponseBody::Connections {
                connections: shared.webhooks.diagnostics_with_runtime(
                    shared.webhook_listener_ready.load(Ordering::Acquire),
                ),
            },
        ),
        Command::ConnectionStatus { connection_id } => {
            match shared.webhooks.diagnostic_with_runtime(
                &connection_id,
                shared.webhook_listener_ready.load(Ordering::Acquire),
            ) {
                Some(connection) => {
                    Response::new(request.id, ResponseBody::Connection { connection })
                }
                None => Response::error(
                    request.id,
                    "connection_not_found",
                    "webhook connection is not configured",
                ),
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
        } => bounded_messages_response(
            request.id,
            &mut shared.ring.lock().unwrap(),
            conversation_id.as_deref(),
            after.as_deref(),
            limit.unwrap_or(50),
        ),
        Command::PrepareEmail {
            email,
            body_base64,
            file_name,
        } => match prepare_email(shared, &email, body_base64, file_name.as_deref()).await {
            Ok(prepared) => Response::new(request.id, ResponseBody::EmailPrepared { prepared }),
            Err(error) => Response::error(request.id, "prepare_failed", error.to_string()),
        },
        Command::ReviewEmail { draft } => {
            if !shared.policy.permits_channel("email") || !is_email_draft_handle(&draft) {
                Response::error(request.id, "review_failed", "email review is not permitted")
            } else {
                let review = shared
                    .channels
                    .read()
                    .unwrap()
                    .get("email")
                    .and_then(|channel| channel.email_approval_review(&draft));
                match review {
                    Some(review) => Response::new(request.id, ResponseBody::EmailReview { review }),
                    None => Response::error(
                        request.id,
                        "review_failed",
                        "email draft is unknown, expired, or already consumed",
                    ),
                }
            }
        }
        Command::ApproveEmail { draft } => {
            if !shared.policy.permits_channel("email") || !is_email_draft_handle(&draft) {
                Response::error(
                    request.id,
                    "approve_failed",
                    "email approval is not permitted",
                )
            } else {
                // A raw IPC caller, TTY, or Harness-supplied string cannot prove
                // human provenance. Approval must arrive through a future
                // owner-only broker outside this Harness-facing command.
                Response::error(
                    request.id,
                    "human_approval_unavailable",
                    EmoError::HumanApprovalUnavailable.to_string(),
                )
            }
        }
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
                    EmoError::HumanApprovalUnavailable => "human_approval_unavailable".to_owned(),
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
    let channel = shared
        .channels
        .read()
        .unwrap()
        .get(channel_id)
        .cloned()
        .ok_or(EmoError::NotFound)?;
    let (result, now) = if channel_id == "email" {
        let request = email.ok_or(EmoError::InvalidInput(
            "email send requires a prepared request".into(),
        ))?;
        let draft = request
            .get("draft")
            .and_then(serde_json::Value::as_str)
            .ok_or(EmoError::InvalidInput(
                "email send requires a draft handle".into(),
            ))?;
        if draft != conversation_id || !is_email_draft_handle(conversation_id) {
            return Err(EmoError::NotPermitted);
        }
        // Only a daemon-shaped opaque handle may become task-fact data. Reject
        // caller-selected strings before budget reservation or delivery.
        let _delivery_guard = shared.email_send_lock.lock().await;
        // Approval and exact-content checks happen before budget reservation.
        // Delivery repeats them while consuming the single-use draft.
        channel.authorize_email_send(conversation_id, &body, file_name)?;
        let now = now_unix_ms();
        shared
            .budget
            .lock()
            .unwrap()
            .check_and_record(shared.policy.rate, now)?;
        let result = channel
            .send_email_prepared(conversation_id, &body, file_name)
            .await;
        (result, now)
    } else {
        let now = now_unix_ms();
        shared
            .budget
            .lock()
            .unwrap()
            .check_and_record(shared.policy.rate, now)?;
        let result = if let Some(file_name) = file_name {
            channel
                .send_file(conversation_id, file_name, &body, reply_to)
                .await
        } else {
            std::str::from_utf8(body.as_bytes())
                .map_err(|_| EmoError::InvalidInput("text message is not UTF-8".into()))?;
            channel.send_text(conversation_id, &body, reply_to).await
        };
        (result, now)
    };
    match result {
        Ok(sent) => {
            let fact = sent.clone();
            shared
                .with_store(move |store| store.record_outbound(&fact, TaskStatus::Sent))
                .await?;
            tracing::info!(
                channel = %sent.channel,
                conversation_id = %log_conversation_id(
                    sent.channel.as_str(),
                    sent.conversation_id.as_str()
                ),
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
                .with_store(move |store| store.record_outbound(&failed, TaskStatus::Failed))
                .await;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::MAX_IPC_LINE_BYTES;
    use emo_core::{Envelope, MessageKind};

    fn ring_message(id: &str, body_len: usize) -> InboundMessage {
        let envelope = Envelope::new(
            "fake",
            "conv-1",
            id,
            "sender",
            MessageKind::Text,
            body_len,
            None,
            Vec::new(),
        );
        InboundMessage::new(envelope, SecretBytes::from_text("x".repeat(body_len)))
    }

    #[test]
    fn message_pages_are_byte_bounded_without_truncating_bodies() {
        let mut ring = BoundedRing::new(RingConfig::default());
        let body_len = 4 * 1024 * 1024;
        assert!(ring.push(ring_message("1", body_len)));
        assert!(ring.push(ring_message("2", body_len)));

        let first = bounded_messages_response(7, &mut ring, None, None, 100);
        assert!(encode_line(&first).is_ok());
        let ResponseBody::Messages {
            messages,
            next_cursor,
            overflow,
        } = first.body
        else {
            panic!("expected message page");
        };
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].envelope.message_id, "1");
        assert_eq!(messages[0].text.as_deref().unwrap().len(), body_len);
        assert_eq!(next_cursor.as_deref(), Some("1"));
        assert!(overflow);

        let second = bounded_messages_response(8, &mut ring, None, Some("1"), 100);
        assert!(encode_line(&second).is_ok());
        let ResponseBody::Messages {
            messages,
            next_cursor,
            overflow,
        } = second.body
        else {
            panic!("expected message page");
        };
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].envelope.message_id, "2");
        assert_eq!(messages[0].text.as_deref().unwrap().len(), body_len);
        assert_eq!(next_cursor, None);
        assert!(!overflow);
    }

    #[test]
    fn oversized_response_fallback_is_explicit_bounded_and_sanitized() {
        let mut oversized = Vec::new();
        oversized.push(b'"');
        oversized.extend(std::iter::repeat_n(b'x', MAX_IPC_LINE_BYTES));
        oversized.push(b'"');
        oversized.push(b'\n');
        assert!(encode_line(&oversized).is_err());

        let fallback = Response::error(
            42,
            "response_too_large",
            "IPC response exceeds the line limit",
        );
        let encoded = encode_line(&fallback).unwrap();
        assert!(encoded.len() <= MAX_IPC_LINE_BYTES);
        let decoded: Response = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.id, 42);
        assert!(matches!(
            decoded.body,
            ResponseBody::Error { code, .. } if code == "response_too_large"
        ));
    }

    #[test]
    fn individual_message_above_ipc_limit_is_omitted_without_partial_json() {
        let mut ring = BoundedRing::new(RingConfig {
            max_bytes: 10 * 1024 * 1024,
            ..RingConfig::default()
        });
        assert!(ring.push(ring_message("too-large", 9 * 1024 * 1024)));
        assert!(ring.push(ring_message("small", 16)));

        let first = bounded_messages_response(9, &mut ring, None, None, 100);
        assert!(encode_line(&first).is_ok());
        let ResponseBody::Messages {
            messages,
            next_cursor,
            overflow,
        } = first.body
        else {
            panic!("expected message page");
        };
        assert!(messages.is_empty());
        assert_eq!(next_cursor.as_deref(), Some("too-large"));
        assert!(overflow);

        let second = bounded_messages_response(10, &mut ring, None, Some("too-large"), 100);
        assert!(encode_line(&second).is_ok());
        let ResponseBody::Messages {
            messages,
            next_cursor,
            overflow,
        } = second.body
        else {
            panic!("expected message page");
        };
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].envelope.message_id, "small");
        assert_eq!(next_cursor, None);
        assert!(!overflow);
    }

    #[test]
    fn platform_identifiers_are_redacted_in_daemon_logs() {
        assert_eq!(log_message_id("mastodon", "mention:7:99"), "<redacted>");
        assert_eq!(log_conversation_id("mastodon", "mention:7"), "<redacted>");
        assert_eq!(log_conversation_id("messenger", "psid:7"), "<redacted>");
        assert_eq!(log_message_id("feishu", "om_7"), "om_7");
        assert_eq!(log_conversation_id("feishu", "oc_7"), "oc_7");
    }

    #[tokio::test]
    async fn ipc_accept_failure_closes_daemon_and_releases_home_lock() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let mut handle =
            start_with_accept_failure(paths.clone(), ServerConfig::default(), Vec::new(), true)
                .await
                .unwrap();
        let error = tokio::time::timeout(Duration::from_secs(2), handle.wait_closed())
            .await
            .expect("daemon must notice the accept failure promptly")
            .expect_err("accept failure must be returned");
        assert_eq!(error.to_string(), "injected IPC accept failure");
        assert!(!paths.socket().exists());
        assert!(!paths.webhook_socket().exists());

        // The lock must be released when the failed daemon handle is consumed.
        let replacement = start(paths.clone(), ServerConfig::default(), Vec::new())
            .await
            .expect("a replacement daemon can acquire the home");
        replacement.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dropping_daemon_then_starting_replacement_preserves_new_webhook_socket() {
        fn config() -> ServerConfig {
            ServerConfig {
                webhook: WebhookConfig {
                    registry: WebhookRegistry::default(),
                    listener: Some(emo_webhook::WebhookListenerConfig {
                        gateway_token: SecretBytes::from_text("synthetic-gateway-token"),
                        ..Default::default()
                    }),
                },
                ..ServerConfig::default()
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let first = start(paths.clone(), config(), Vec::new()).await.unwrap();
        let old_webhook_path = first.webhook_socket.as_ref().unwrap().clone();
        drop(first);

        let replacement = start(paths.clone(), config(), Vec::new())
            .await
            .expect("replacement must acquire the home immediately after drop");
        let new_webhook_path = replacement.webhook_socket.as_ref().unwrap();
        assert_eq!(old_webhook_path, *new_webhook_path);
        assert!(new_webhook_path.exists());
        let _stream = UnixStream::connect(new_webhook_path)
            .await
            .expect("replacement webhook socket must remain usable");

        let client = crate::IpcClient::new(&paths);
        let response = client.request(crate::Command::Status).await;
        assert!(response.is_ok(), "replacement must still serve IPC");
        replacement.shutdown().await.unwrap();
        assert!(!paths.socket().exists());
        assert!(!paths.webhook_socket().exists());
    }
}
