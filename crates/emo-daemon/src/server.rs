use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::{
    BudgetTracker, Channel, DesktopConnector, DesktopConversation, DesktopConversationView,
    DesktopFailure, DesktopStatus, EmoError, EmoResult, InboundAcceptance, InboundMessage,
    InboundOffer, MessageView, Policy, SecretBytes, SentRef, now_unix_ms,
};
use emo_store::{FactStore, TaskStatus};
use emo_webhook::{
    EventAcceptance, PendingWebhookEvent, WebhookConfig, WebhookRegistry, WebhookServer,
};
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
    store: Arc<tokio::sync::Mutex<FactStore>>,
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
        ring: Mutex::new(BoundedRing::new(ring)),
        subscribers: Mutex::new(Vec::new()),
        channels: RwLock::new(channel_map),
        webhooks: webhook_registry.clone(),
        webhook_listener_ready: AtomicBool::new(false),
        policy,
        budget: Mutex::new(BudgetTracker::default()),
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
        shutdown_inbound_pumps(webhook_pump.take(), &mut pump_join, channels).await;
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

/// Drain the daemon's inbound pumps during shutdown.
///
/// The channel pumps are joined first, so an acceptance a pump already
/// started resolves with the daemon's real retention result. The channels are
/// shut down next, which resolves every acceptance still queued inside them.
/// Only then is the webhook pump awaited: it observes the channel's real
/// outcome instead of a failure invented by the shutdown.
async fn shutdown_inbound_pumps(
    webhook_pump: Option<JoinHandle<()>>,
    pump_join: &mut JoinSet<()>,
    channels: Vec<Arc<dyn Channel>>,
) {
    while pump_join.join_next().await.is_some() {}
    for channel in channels {
        channel.shutdown().await;
    }
    if let Some(pump) = webhook_pump {
        let _ = pump.await;
    }
}

fn generate_token() -> io::Result<String> {
    use rand::RngCore;
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    Ok(hex::encode(bytes))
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
                let channel_id = message.envelope.source.clone();
                let size = message.envelope.size;
                let channel = shared.channels.read().unwrap().get(&channel_id).cloned();
                let outcome = match channel {
                    None => EventAcceptance::Failed,
                    Some(channel) => match channel.offer_inbound(message.clone()).await {
                        InboundOffer::Direct => {
                            match accept_inbound(&shared, &message).await {
                                Ok(()) => {
                                    channel.event_accepted(&message).await;
                                    publish_accepted(&shared, &message);
                                    EventAcceptance::Accepted
                                }
                                Err(error) => {
                                    match error {
                                        InboundAcceptError::Rejected => {
                                            channel.event_rejected(&message).await;
                                            EventAcceptance::Rejected
                                        }
                                        InboundAcceptError::Failed => {
                                            channel.event_failed(&message).await;
                                            EventAcceptance::Failed
                                        }
                                    }
                                }
                            }
                        }
                        InboundOffer::Queued(accepted) => {
                            webhook_acceptance(
                                await_inbound_acceptance(
                                    accepted,
                                    &mut shutdown,
                                    SHUTDOWN_ACCEPTANCE_GRACE,
                                )
                                .await,
                            )
                        }
                        InboundOffer::Rejected => EventAcceptance::Rejected,
                        InboundOffer::Unavailable => EventAcceptance::Failed,
                    },
                };
                if outcome != EventAcceptance::Accepted {
                    tracing::warn!(
                        connection_id = %connection_id,
                        event_id = %event_id,
                        size,
                        acceptance = ?outcome,
                        "webhook event was not accepted"
                    );
                }
                acceptance.finish(outcome);
            }
        }
    }
}

/// Bounded wait for a started acceptance to resolve once the daemon is
/// shutting down. The channel still decides the outcome; the bound only keeps
/// a misbehaving channel from hanging daemon shutdown forever.
const SHUTDOWN_ACCEPTANCE_GRACE: Duration = Duration::from_secs(2);

async fn await_inbound_acceptance(
    mut accepted: futures_channel::oneshot::Receiver<InboundAcceptance>,
    shutdown: &mut watch::Receiver<bool>,
    grace: Duration,
) -> InboundAcceptance {
    if *shutdown.borrow() {
        return await_acceptance_with_grace(&mut accepted, grace).await;
    }
    loop {
        tokio::select! {
            biased;
            result = &mut accepted => {
                return result.unwrap_or(InboundAcceptance::Failed);
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    // A shutdown does not decide the outcome of a started
                    // acceptance. Rolling back dedupe for an event the daemon
                    // already retained would let a retry be accepted twice.
                    return await_acceptance_with_grace(&mut accepted, grace).await;
                }
            }
        }
    }
}

/// Wait for the channel's real acceptance result during shutdown.
///
/// The bound only keeps a misbehaving channel from hanging daemon shutdown
/// forever. It never decides the outcome: an expired wait means the outcome is
/// unknown, and the event may already be retained. The caller therefore keeps
/// the webhook dedupe reservation instead of rolling it back, so a gateway
/// retry of the same event cannot be accepted a second time.
async fn await_acceptance_with_grace(
    accepted: &mut futures_channel::oneshot::Receiver<InboundAcceptance>,
    grace: Duration,
) -> InboundAcceptance {
    match tokio::time::timeout(grace, accepted).await {
        Ok(result) => result.unwrap_or(InboundAcceptance::Failed),
        Err(_) => {
            tracing::warn!("inbound acceptance did not resolve during shutdown");
            InboundAcceptance::Unknown
        }
    }
}

fn webhook_acceptance(outcome: InboundAcceptance) -> EventAcceptance {
    match outcome {
        InboundAcceptance::Accepted => EventAcceptance::Accepted,
        InboundAcceptance::Rejected => EventAcceptance::Rejected,
        InboundAcceptance::Failed => EventAcceptance::Failed,
        // The outcome is unknown: the dedupe reservation is retained so the
        // event is not accepted twice.
        InboundAcceptance::Unknown => EventAcceptance::Unknown,
    }
}

fn log_message_id<'a>(channel: &str, message_id: &'a str) -> &'a str {
    if matches!(channel, "mastodon" | "instagram") {
        "<redacted>"
    } else {
        message_id
    }
}

fn log_conversation_id<'a>(channel: &str, conversation_id: &'a str) -> &'a str {
    if matches!(channel, "mastodon" | "messenger" | "instagram") {
        "<redacted>"
    } else {
        conversation_id
    }
}

/// Instagram IGSIDs and provider message ids are not task-fact metadata. Keep
/// only a channel-scoped synthetic reference in the local audit store.
fn stored_sent_ref(sent: &SentRef) -> SentRef {
    if sent.channel == "instagram" {
        SentRef {
            channel: sent.channel.clone(),
            conversation_id: "instagram".into(),
            message_id: synthetic_instagram_message_id(),
            timestamp: sent.timestamp,
            size: sent.size,
        }
    } else {
        sent.clone()
    }
}

/// Provider ids and recipients are not task-fact metadata. A random local id
/// avoids both raw-id retention and collisions for sends in the same millisecond.
fn synthetic_instagram_message_id() -> String {
    let nonce: [u8; 16] = rand::random();
    format!("instagram-outbound-{}", hex::encode(nonce))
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
                    match error {
                        InboundAcceptError::Rejected => channel.event_rejected(&message).await,
                        InboundAcceptError::Failed => channel.event_failed(&message).await,
                    }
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
                } else {
                    // The channel commits its own acceptance state (for
                    // example a reply mapping) before the message becomes
                    // visible to subscribers, so an immediate reply cannot
                    // race ahead of the mapping it references.
                    channel.event_accepted(&message).await;
                    publish_accepted(&shared, &message);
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
    if !shared.ring.lock().unwrap().can_retain(message.body.len()) {
        return Err(InboundAcceptError::Rejected);
    }
    // SQLite contention must not stall the Tokio worker or make the HTTP
    // acceptance deadline cooperative rather than a hard boundary.
    let envelope = message.envelope.clone();
    let stored_id = shared
        .with_store(move |store| store.record_inbound(&envelope))
        .await?;
    let retained = shared.ring.lock().unwrap().push(message.clone());
    if !retained {
        return Err(InboundAcceptError::Rejected);
    }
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

/// Make a retained message visible to subscribers.
///
/// Publication runs after the channel's own acceptance callback so a client
/// that reacts to the published message can always reference state the
/// channel committed for it.
fn publish_accepted(shared: &Shared, message: &InboundMessage) {
    shared.publish(message);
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
            let fact = stored_sent_ref(&sent);
            shared
                .with_store(move |store| store.record_outbound(&fact, TaskStatus::Sent))
                .await?;
            tracing::info!(
                channel = %sent.channel,
                conversation_id = %log_conversation_id(
                    sent.channel.as_str(),
                    sent.conversation_id.as_str()
                ),
                message_id = %log_message_id(sent.channel.as_str(), sent.message_id.as_str()),
                size = sent.size,
                "sent outbound message"
            );
            Ok(sent)
        }
        Err(error) => {
            let failed = stored_sent_ref(&SentRef {
                channel: channel_id.into(),
                conversation_id: conversation_id.into(),
                message_id: format!("failed-{now}"),
                timestamp: now,
                size: body.len(),
            });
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

    use std::collections::HashSet;

    use async_trait::async_trait;
    use emo_core::{AttachmentRef, ChannelInfo, ChannelSender, EventSource};
    use tokio::sync::oneshot;

    /// A channel that only accepts a reply to a message whose own acceptance
    /// callback already committed it, mirroring a channel that resolves a
    /// reply mapping on acceptance.
    struct ReplyGatedChannel {
        inbound: tokio::sync::Mutex<mpsc::UnboundedReceiver<InboundMessage>>,
        committed: Mutex<HashSet<String>>,
        order: Arc<Mutex<Vec<&'static str>>>,
        resolve: Mutex<Option<oneshot::Sender<()>>>,
    }

    impl ReplyGatedChannel {
        fn new(
            order: Arc<Mutex<Vec<&'static str>>>,
        ) -> (Arc<Self>, mpsc::UnboundedSender<InboundMessage>) {
            let (sender, receiver) = mpsc::unbounded_channel();
            (
                Arc::new(Self {
                    inbound: tokio::sync::Mutex::new(receiver),
                    committed: Mutex::new(HashSet::new()),
                    order,
                    resolve: Mutex::new(None),
                }),
                sender,
            )
        }
    }

    #[async_trait]
    impl EventSource for ReplyGatedChannel {
        fn id(&self) -> &str {
            "reply-gated"
        }

        async fn next_event(&self) -> Option<InboundMessage> {
            self.inbound.lock().await.recv().await
        }

        async fn event_accepted(&self, message: &InboundMessage) {
            // The commit is deliberately slower than the publication would be,
            // so a client that reacts to the published message would race the
            // commit unless publication waits for it.
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.committed
                .lock()
                .unwrap()
                .insert(message.envelope.message_id.clone());
        }

        async fn shutdown(&self) {
            self.order.lock().unwrap().push("channel_shutdown");
            if let Some(resolve) = self.resolve.lock().unwrap().take() {
                let _ = resolve.send(());
            }
        }
    }

    #[async_trait]
    impl ChannelSender for ReplyGatedChannel {
        async fn send_text(
            &self,
            conversation_id: &str,
            text: &SecretBytes,
            reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            if let Some(reply_to) = reply_to {
                let committed = self.committed.lock().unwrap();
                if !committed.contains(reply_to) {
                    return Err(EmoError::NotPermitted);
                }
            }
            Ok(SentRef {
                channel: "reply-gated".into(),
                conversation_id: conversation_id.into(),
                message_id: "reply-gated-sent".into(),
                timestamp: now_unix_ms(),
                size: text.len(),
            })
        }

        async fn send_file(
            &self,
            _conversation_id: &str,
            _file_name: &str,
            _bytes: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            Err(EmoError::NotPermitted)
        }

        async fn download_file(
            &self,
            _attachment: &AttachmentRef,
            _destination: &std::path::Path,
        ) -> EmoResult<u64> {
            Err(EmoError::NotPermitted)
        }
    }

    impl Channel for ReplyGatedChannel {
        fn info(&self) -> ChannelInfo {
            ChannelInfo {
                id: "reply-gated".into(),
                display_name: "Reply gated".into(),
                connected: true,
                can_send_text: true,
                can_send_file: false,
                can_download: false,
            }
        }
    }

    fn inbound_message(conversation_id: &str, message_id: &str) -> InboundMessage {
        let envelope = emo_core::Envelope::new(
            "reply-gated",
            conversation_id,
            message_id,
            "sender-1",
            emo_core::MessageKind::Text,
            4,
            None,
            Vec::new(),
        );
        InboundMessage::new(envelope, SecretBytes::from_text("body"))
    }

    #[tokio::test]
    async fn publication_waits_for_the_channel_acceptance_commit() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let (channel, sender) = ReplyGatedChannel::new(Arc::clone(&order));
        let handle = start(
            paths.clone(),
            ServerConfig::default(),
            vec![channel.clone() as Arc<dyn Channel>],
        )
        .await
        .unwrap();

        let token = tokio::fs::read_to_string(&paths.token()).await.unwrap();
        let mut stream = UnixStream::connect(&paths.socket()).await.unwrap();
        let mut encoded = serde_json::to_vec(&Request {
            protocol: emo_core::PROTOCOL_VERSION,
            token: token.trim().to_owned(),
            id: 1,
            command: Command::Subscribe {
                conversation_id: None,
            },
        })
        .unwrap();
        encoded.push(b'\n');
        stream.write_all(&encoded).await.unwrap();
        stream.flush().await.unwrap();

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let response: Response = serde_json::from_str(&line).unwrap();
        assert!(matches!(response.body, ResponseBody::Subscribed));

        sender
            .send(inbound_message("conv-1", "msg-reply-1"))
            .unwrap();

        let mut event_line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut event_line))
            .await
            .expect("the subscribed client must receive the published message")
            .unwrap();
        let event: Response = serde_json::from_str(&event_line).unwrap();
        let ResponseBody::Event { message } = event.body else {
            panic!("expected a published event");
        };
        assert_eq!(message.envelope.message_id, "msg-reply-1");

        // An immediate reply to the published message must find the channel's
        // committed reply mapping.
        let client = crate::IpcClient::new(&paths);
        let reply = client
            .request(Command::SendMessage {
                channel: "reply-gated".into(),
                conversation_id: "conv-1".into(),
                body_base64: "cmVwbHk=".into(),
                file_name: None,
                reply_to: Some("msg-reply-1".into()),
            })
            .await;
        assert!(
            reply.is_ok(),
            "an immediate reply to a published message must be accepted: {reply:?}"
        );
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_resolves_outstanding_acceptances_before_awaiting_the_webhook_pump() {
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let (channel, _sender) = ReplyGatedChannel::new(Arc::clone(&order));
        let (resolve_tx, resolve_rx) = oneshot::channel::<()>();
        *channel.resolve.lock().unwrap() = Some(resolve_tx);

        let pump_order = Arc::clone(&order);
        let pump = tokio::spawn(async move {
            let _ = resolve_rx.await;
            pump_order.lock().unwrap().push("webhook_pump_finished");
        });
        let pump_order = Arc::clone(&order);
        let mut pump_join = JoinSet::new();
        pump_join.spawn(async move {
            pump_order.lock().unwrap().push("channel_pump_finished");
        });

        shutdown_inbound_pumps(Some(pump), &mut pump_join, vec![channel]).await;

        let recorded = order.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                "channel_pump_finished",
                "channel_shutdown",
                "webhook_pump_finished"
            ],
            "the channel must be shut down before the webhook pump is awaited"
        );
    }

    #[test]
    fn platform_identifiers_are_redacted_in_daemon_logs() {
        assert_eq!(log_message_id("mastodon", "mention:7:99"), "<redacted>");
        assert_eq!(
            log_message_id("instagram", "synthetic-provider-mid"),
            "<redacted>"
        );
        assert_eq!(log_conversation_id("mastodon", "mention:7"), "<redacted>");
        for channel_id in ["messenger", "instagram"] {
            assert_eq!(
                log_conversation_id(channel_id, "synthetic-user-scoped-id"),
                "<redacted>"
            );
        }
        assert_eq!(log_message_id("feishu", "om_7"), "om_7");
        assert_eq!(log_conversation_id("feishu", "oc_7"), "oc_7");
        assert_eq!(
            log_conversation_id("slack", "synthetic-channel-id"),
            "synthetic-channel-id"
        );
    }

    #[test]
    fn instagram_task_facts_keep_only_synthetic_references() {
        let sent = SentRef {
            channel: "instagram".into(),
            conversation_id: "igsid:synthetic-recipient".into(),
            message_id: "synthetic-provider-mid".into(),
            timestamp: 123,
            size: 9,
        };
        let stored = stored_sent_ref(&sent);
        let another = stored_sent_ref(&sent);
        assert_eq!(stored.conversation_id, "instagram");
        assert!(stored.message_id.starts_with("instagram-outbound-"));
        assert_eq!(stored.message_id.len(), "instagram-outbound-".len() + 32);
        assert!(!stored.message_id.contains("synthetic-provider-mid"));
        assert!(!stored.message_id.contains("synthetic-recipient"));
        assert_ne!(stored.message_id, another.message_id);
        assert_eq!(stored.timestamp, 123);
        assert_eq!(stored.size, 9);
    }

    #[test]
    fn queued_acceptance_preserves_retryable_failure_classification() {
        assert_eq!(
            webhook_acceptance(InboundAcceptance::Accepted),
            EventAcceptance::Accepted
        );
        assert_eq!(
            webhook_acceptance(InboundAcceptance::Rejected),
            EventAcceptance::Rejected
        );
        assert_eq!(
            webhook_acceptance(InboundAcceptance::Failed),
            EventAcceptance::Failed
        );
        assert_eq!(
            webhook_acceptance(InboundAcceptance::Unknown),
            EventAcceptance::Unknown
        );
    }

    #[tokio::test]
    async fn queued_acceptance_wait_is_not_decided_by_shutdown() {
        let (sender, accepted) = futures_channel::oneshot::channel();
        let (shutdown_tx, mut shutdown) = watch::channel(false);
        let wait = await_inbound_acceptance(accepted, &mut shutdown, Duration::from_secs(1));
        tokio::pin!(wait);
        assert!(futures_util::poll!(wait.as_mut()).is_pending());
        shutdown_tx.send(true).unwrap();
        // The channel's real result wins over shutdown. A retained event must
        // not be rolled back merely because the daemon is stopping.
        sender.send(InboundAcceptance::Accepted).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), wait)
                .await
                .unwrap(),
            InboundAcceptance::Accepted
        );
    }

    #[tokio::test]
    async fn completed_queued_acceptance_wins_over_simultaneous_shutdown() {
        let (sender, accepted) = futures_channel::oneshot::channel();
        sender.send(InboundAcceptance::Accepted).unwrap();
        let (_shutdown_tx, mut shutdown) = watch::channel(true);
        assert_eq!(
            await_inbound_acceptance(accepted, &mut shutdown, Duration::from_secs(1)).await,
            InboundAcceptance::Accepted
        );
    }

    #[tokio::test]
    async fn queued_acceptance_times_out_only_when_channel_never_resolves() {
        let (_sender, accepted) = futures_channel::oneshot::channel();
        let (_shutdown_tx, mut shutdown) = watch::channel(true);
        assert_eq!(
            await_inbound_acceptance(accepted, &mut shutdown, Duration::from_millis(20)).await,
            InboundAcceptance::Unknown
        );
    }

    #[tokio::test]
    async fn shutdown_grace_expiry_keeps_the_dedupe_reservation() {
        use emo_webhook::queue::{
            BoundedDedup, DedupConfig, DedupReservation, EventAcceptanceHandle,
        };

        let dedup = Arc::new(BoundedDedup::new(
            DedupConfig {
                capacity: 2,
                ttl: Duration::from_secs(60),
            },
            b"daemon-grace-test",
        ));
        let DedupReservation::Reserved(token) = dedup.reserve("instagram", "event-1") else {
            panic!("first delivery must reserve");
        };
        let (acceptance, _result) = EventAcceptanceHandle::new(Arc::clone(&dedup), token);
        assert!(acceptance.try_start());

        // Slow channel acceptance does not resolve before the shutdown grace
        // period expires. The daemon stops waiting, but the event may already be
        // retained, so the webhook reservation must survive the timeout.
        let (_sender, accepted) = futures_channel::oneshot::channel();
        let (_shutdown_tx, mut shutdown) = watch::channel(true);
        let outcome =
            await_inbound_acceptance(accepted, &mut shutdown, Duration::from_millis(20)).await;
        assert_eq!(outcome, InboundAcceptance::Unknown);
        acceptance.finish(webhook_acceptance(outcome));

        // A gateway retry of the same event must not be accepted a second time.
        assert!(matches!(
            dedup.reserve("instagram", "event-1"),
            DedupReservation::Duplicate
        ));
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
