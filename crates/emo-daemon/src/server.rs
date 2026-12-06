use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
use crate::ipc::{
    CONNECTION_QUEUE_CAPACITY, Command, MAX_CONNECTION_REQUESTS, MAX_SUBSCRIBERS,
    MAX_WAIT_ID_BYTES, MAX_WAIT_TIMEOUT_MS, MAX_WAITERS, Request, Response, ResponseBody,
    SUBSCRIPTION_CAPACITY,
};
use crate::paths::{EmoPaths, set_file_private_permissions};
use crate::ring::{BoundedRing, RingConfig, RingStats};

#[derive(Debug, Clone, Default)]
pub struct ServerConfig {
    pub ring: RingConfig,
    pub policy: Policy,
    pub webhook: WebhookConfig,
}

enum SubscriberEvent {
    Message(MessageView),
}

type Subscription = (
    u64,
    u64,
    mpsc::Receiver<SubscriberEvent>,
    watch::Receiver<Option<OverflowState>>,
);

#[derive(Clone)]
struct OverflowState {
    cursor: Option<String>,
}

/// Out-of-band overflow state. It cannot be dropped by the full event queue,
/// and watch retains the latest cursor until the subscriber observes it.
struct OverflowSignal {
    sender: watch::Sender<Option<OverflowState>>,
}

impl OverflowSignal {
    fn channel() -> (Self, watch::Receiver<Option<OverflowState>>) {
        let (sender, receiver) = watch::channel(None);
        (Self { sender }, receiver)
    }

    fn signal(&self, cursor: Option<String>) {
        self.sender.send_replace(Some(OverflowState { cursor }));
    }
}

struct Subscriber {
    id: u64,
    conversation_id: Option<String>,
    last_cursor: Option<String>,
    sender: mpsc::Sender<SubscriberEvent>,
    overflow: OverflowSignal,
}

struct SubscriptionGuard {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        self.shared
            .subscribers
            .lock()
            .unwrap()
            .retain(|subscriber| subscriber.id != self.id);
    }
}

#[derive(Debug, Default)]
struct WaiterRegistry {
    active: HashMap<String, u64>,
    cancelled: HashSet<(String, u64)>,
    next_generation: u64,
}

struct WaiterGuard {
    id: String,
    generation: u64,
    waiters: Arc<Mutex<WaiterRegistry>>,
    finished: bool,
}

impl WaiterGuard {
    fn cancelled(&self) -> bool {
        self.waiters
            .lock()
            .unwrap()
            .cancelled
            .contains(&(self.id.clone(), self.generation))
    }

    /// Atomically choose completion versus cancellation and release this exact
    /// registration. `true` means cancellation won before terminal completion.
    fn finish(&mut self) -> bool {
        if self.finished {
            return false;
        }
        let mut waiters = self.waiters.lock().unwrap();
        let key = (self.id.clone(), self.generation);
        let cancelled = waiters.cancelled.remove(&key);
        if waiters.active.get(&self.id) == Some(&self.generation) {
            waiters.active.remove(&self.id);
        }
        self.finished = true;
        cancelled
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

struct Shared {
    token: Zeroizing<String>,
    ring: Mutex<BoundedRing>,
    subscribers: Mutex<Vec<Subscriber>>,
    next_subscriber_id: AtomicU64,
    waiters: Arc<Mutex<WaiterRegistry>>,
    cancel_events: watch::Sender<u64>,
    message_events: watch::Sender<u64>,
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
        subscribers.retain_mut(|subscriber| {
            if subscriber
                .conversation_id
                .as_ref()
                .is_some_and(|id| id != &message.envelope.conversation_id)
            {
                return true;
            }
            match subscriber
                .sender
                .try_send(SubscriberEvent::Message(view.clone()))
            {
                Ok(()) => {
                    subscriber.last_cursor = Some(message.envelope.message_id.clone());
                    true
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // The bounded queue is full. Signal overflow out of band so
                    // the notification cannot itself be dropped by the full
                    // queue, then remove this subscriber until it resyncs.
                    subscriber.overflow.signal(subscriber.last_cursor.clone());
                    false
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }
        });
        self.message_events.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
        });
    }

    fn register_waiter(&self, wait_id: &str) -> Option<WaiterGuard> {
        let mut waiters = self.waiters.lock().unwrap();
        if waiters.active.len() >= MAX_WAITERS || waiters.active.contains_key(wait_id) {
            return None;
        }
        waiters.next_generation = waiters.next_generation.wrapping_add(1);
        let generation = waiters.next_generation;
        waiters.active.insert(wait_id.to_owned(), generation);
        Some(WaiterGuard {
            id: wait_id.to_owned(),
            generation,
            waiters: Arc::clone(&self.waiters),
            finished: false,
        })
    }

    fn cancel_waiter(&self, wait_id: &str) -> bool {
        let mut waiters = self.waiters.lock().unwrap();
        let Some(generation) = waiters.active.get(wait_id).copied() else {
            return false;
        };
        waiters.cancelled.insert((wait_id.to_owned(), generation));
        drop(waiters);
        self.cancel_events
            .send_modify(|version| *version = version.wrapping_add(1));
        true
    }

    fn register_subscriber(&self, mut subscriber: Subscriber) -> Option<u64> {
        let mut subscribers = self.subscribers.lock().unwrap();
        if subscribers.len() >= MAX_SUBSCRIBERS {
            return None;
        }
        subscriber.id = self.next_subscriber_id.fetch_add(1, Ordering::Relaxed);
        let id = subscriber.id;
        subscribers.push(subscriber);
        Some(id)
    }

    fn waiter_count(&self) -> usize {
        self.waiters.lock().unwrap().active.len()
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
    response: Option<Response>,
    subscription: Option<Subscription>,
    task: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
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
        next_subscriber_id: AtomicU64::new(1),
        waiters: Arc::new(Mutex::new(WaiterRegistry::default())),
        cancel_events: watch::channel(0).0,
        message_events: watch::channel(0).0,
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
        // Let connection tasks observe shutdown and abort their own request,
        // subscription, and writer tasks. Abort only the slow clients that do
        // not finish within the bounded grace period.
        if tokio::time::timeout(Duration::from_secs(2), async {
            while connections.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            connections.shutdown().await;
        }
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
    let (out_tx, mut out_rx) = mpsc::channel(CONNECTION_QUEUE_CAPACITY);
    let mut writer_task = tokio::spawn(async move {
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
    let mut request_tasks = JoinSet::new();
    let mut peer_half_closed = false;
    let mut drain_deadline = None;

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_ok() && *shutdown.borrow() {
                    break;
                }
            }
            result = request_tasks.join_next(), if !request_tasks.is_empty() && peer_half_closed => {
                let _ = result;
            }
            _ = async {
                if let Some(deadline) = drain_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if peer_half_closed && !request_tasks.is_empty() => {
                break;
            }
            line = reader.read_line(true) => {
                let mut line = match line {
                    Ok(Some(line)) if !line.iter().all(u8::is_ascii_whitespace) => line,
                    Ok(Some(_)) => continue,
                    Ok(None) => {
                        peer_half_closed = true;
                        drain_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                        if request_tasks.is_empty() {
                            break;
                        }
                        continue;
                    }
                    Err(_) => break,
                };
                let request = decode_request(&mut line);
                drop(line);
                let mut request = match request {
                    Some(request) => request,
                    None => {
                        let _ = out_tx.try_send(Response::error(0, "bad_request", "invalid IPC request"));
                        break;
                    }
                };
                if request.protocol != emo_core::PROTOCOL_VERSION || !shared.authorize(&request.token) {
                    let _ = out_tx.try_send(Response::error(request.id, "unauthorized", "invalid capability or protocol"));
                    break;
                }
                request.token.zeroize();
                if matches!(&request.command, Command::Stop) {
                    let outcome = dispatch(
                        Arc::clone(&shared),
                        request,
                        shutdown.clone(),
                        out_tx.clone(),
                    )
                    .await;
                    if let Some(response) = outcome.response {
                        let _ = out_tx.send(response).await;
                    }
                    break;
                }

                // Reap completed request tasks so a persistent client cannot
                // accumulate one join handle per sequential request.
                while let Some(result) = request_tasks.try_join_next() {
                    let _ = result;
                }
                if request_tasks.len() >= MAX_CONNECTION_REQUESTS {
                    let _ = out_tx.try_send(Response::error(
                        request.id,
                        "connection_request_limit",
                        "too many concurrent requests on one connection",
                    ));
                    break;
                }
                let request_shared = Arc::clone(&shared);
                let request_shutdown = shutdown.clone();
                let request_out = out_tx.clone();
                request_tasks.spawn(async move {
                    let outcome = dispatch(
                        request_shared.clone(),
                        request,
                        request_shutdown,
                        request_out.clone(),
                    )
                    .await;
                    let subscription = outcome.subscription;
                    // Install cleanup before the acknowledgement await. If the
                    // request task is cancelled while that send is backpressured,
                    // the subscriber is still removed.
                    let _subscription = subscription.as_ref().map(|(_, id, _, _)| SubscriptionGuard {
                        shared: Arc::clone(&request_shared),
                        id: *id,
                    });
                    if let Some(response) = outcome.response
                        && request_out.send(response).await.is_err()
                    {
                        return;
                    }
                    if let Some((id, _subscription_id, mut receiver, mut overflow)) = subscription {
                        let tx = request_out.clone();
                        loop {
                            tokio::select! {
                                biased;
                                // Overflow closes the subscription queue. Poll it first so
                                // a ready recv() returning None cannot win the select and
                                // discard the pending out-of-band notification. `wait_for`
                                // observes the persistent state and marks it seen atomically.
                                overflow_cursor = async {
                                    overflow
                                        .wait_for(|state| state.is_some())
                                        .await
                                        .ok()
                                        .and_then(|state| {
                                            (*state).as_ref().map(|state| state.cursor.clone())
                                        })
                                } => {
                                    let Some(cursor) = overflow_cursor else { break };
                                    // Drain every event that was successfully enqueued before
                                    // overflow. The advertised cursor must not skip events the
                                    // client has not yet received.
                                    // The subscriber was removed when overflow
                                    // was signalled, so its queue is closed and
                                    // recv() drains the already-enqueued events
                                    // without waiting for new publishes.
                                    while let Ok(event) = receiver.try_recv() {
                                        let body = match event {
                                            SubscriberEvent::Message(message) => ResponseBody::Event { message },
                                        };
                                        if tx.send(Response::new(id, body)).await.is_err() {
                                            break;
                                        }
                                    }
                                    let _ = tx.send(Response::new(
                                        id,
                                        ResponseBody::SubscriptionOverflow { cursor },
                                    )).await;
                                    break;
                                }
                                event = receiver.recv() => {
                                    let Some(event) = event else { break };
                                    let body = match event {
                                        SubscriberEvent::Message(message) => ResponseBody::Event { message },
                                    };
                                    if tx.send(Response::new(id, body)).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if let Some(task) = outcome.task {
                        task.await;
                    }
                });
            }
        }
        if peer_half_closed && request_tasks.is_empty() {
            break;
        }
    }

    // On EOF, accepted finite requests were drained (up to one second); on
    // shutdown or drain timeout, cancellation releases wait/subscription slots.
    request_tasks.shutdown().await;
    drop(out_tx);
    if tokio::time::timeout(Duration::from_secs(1), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
        let _ = writer_task.await;
    }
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

async fn dispatch(
    shared: Arc<Shared>,
    request: Request,
    shutdown: watch::Receiver<bool>,
    out_tx: mpsc::Sender<Response>,
) -> DispatchOutcome {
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
                waiters: shared.waiter_count(),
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
        Command::WaitMessages {
            wait_id,
            conversation_id,
            after,
            limit,
            timeout_ms,
        } => {
            if wait_id.is_empty() || wait_id.len() > MAX_WAIT_ID_BYTES {
                return DispatchOutcome {
                    response: Some(Response::error(
                        request.id,
                        "invalid_input",
                        "wait_id is outside the supported range",
                    )),
                    subscription: None,
                    task: None,
                };
            }
            if timeout_ms == 0 || timeout_ms > MAX_WAIT_TIMEOUT_MS {
                return DispatchOutcome {
                    response: Some(Response::error(
                        request.id,
                        "invalid_input",
                        "timeout_ms is outside the supported range",
                    )),
                    subscription: None,
                    task: None,
                };
            }
            match shared.register_waiter(&wait_id) {
                Some(guard) => {
                    let task = spawn_wait(
                        Arc::clone(&shared),
                        guard,
                        request.id,
                        conversation_id,
                        after,
                        limit.unwrap_or(50),
                        Duration::from_millis(timeout_ms),
                        shutdown,
                        out_tx,
                    );
                    return DispatchOutcome {
                        response: None,
                        subscription: None,
                        task: Some(Box::pin(task)),
                    };
                }
                None => {
                    return DispatchOutcome {
                        response: Some(Response::error(
                            request.id,
                            "waiter_limit",
                            "daemon waiter limit reached",
                        )),
                        subscription: None,
                        task: None,
                    };
                }
            }
        }
        Command::CancelWait { wait_id } => {
            let cancelled = valid_wait_id(&wait_id) && shared.cancel_waiter(&wait_id);
            Response::new(
                request.id,
                ResponseBody::WaitCancelled { wait_id, cancelled },
            )
        }
        Command::SendMessage {
            channel,
            conversation_id,
            body_base64,
            file_name,
            reply_to,
            email,
        } => match send_message(
            &shared,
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
                let (code, message, size_limit) = match &error {
                    EmoError::InvalidInput(_) => (
                        "invalid_input".to_owned(),
                        "send arguments are invalid".to_owned(),
                        None,
                    ),
                    EmoError::MessageTooLarge { size, limit } => (
                        "message_too_large".to_owned(),
                        "message exceeds policy limit".to_owned(),
                        Some((*size, *limit)),
                    ),
                    EmoError::NotPermitted => (
                        "policy_denied".to_owned(),
                        "send is not permitted by policy".to_owned(),
                        None,
                    ),
                    EmoError::BudgetExceeded { .. } => (
                        "rate_limited".to_owned(),
                        "send rate budget exceeded".to_owned(),
                        None,
                    ),
                    EmoError::NotFound => (
                        "not_found".to_owned(),
                        "channel is not configured".to_owned(),
                        None,
                    ),
                    EmoError::Desktop { state, reason } => (
                        format!("desktop_{}_{}", state.code(), reason.code()),
                        format!("desktop connector {state:?}: {reason:?}"),
                        None,
                    ),
                    EmoError::DesktopUnsupported => (
                        "desktop_unsupported".to_owned(),
                        "desktop send is unsupported".to_owned(),
                        None,
                    ),
                    // The email channel fails closed when no owner-provenance
                    // broker can approve a send. The message is a fixed class
                    // string and never carries body or recipient data.
                    EmoError::HumanApprovalUnavailable => (
                        "human_approval_unavailable".to_owned(),
                        "human approval is unavailable for this operation".to_owned(),
                        None,
                    ),
                    _ => (
                        "send_failed".to_owned(),
                        "channel send failed".to_owned(),
                        None,
                    ),
                };
                let mut response = Response::error(request.id, &code, message);
                if let ResponseBody::Error { size, limit, .. } = &mut response.body
                    && let Some((actual_size, actual_limit)) = size_limit
                {
                    *size = Some(actual_size);
                    *limit = Some(actual_limit);
                }
                response
            }
        },
        Command::DesktopStatus { connector } => match desktop_status(&shared, &connector).await {
            Ok(status) => Response::new(request.id, ResponseBody::DesktopStatus { status }),
            Err(error) => Response::error(request.id, error.code, &error.message),
        },
        Command::ListDesktopConversations { connector } => {
            match desktop_conversations(&shared, &connector).await {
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
        } => match desktop_conversation(&shared, &connector, &target_id).await {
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
        Command::Subscribe {
            conversation_id,
            after,
        } => {
            let (sender, receiver) = mpsc::channel(SUBSCRIPTION_CAPACITY);
            let (overflow, overflow_receiver) = OverflowSignal::channel();
            let Some(subscription_id) = shared.register_subscriber(Subscriber {
                id: 0,
                conversation_id,
                last_cursor: after,
                sender,
                overflow,
            }) else {
                return DispatchOutcome {
                    response: Some(Response::error(
                        request.id,
                        "subscription_limit",
                        "daemon subscription limit reached",
                    )),
                    subscription: None,
                    task: None,
                };
            };
            return DispatchOutcome {
                response: Some(Response::new(request.id, ResponseBody::Subscribed)),
                subscription: Some((request.id, subscription_id, receiver, overflow_receiver)),
                task: None,
            };
        }
    };
    DispatchOutcome {
        response: Some(response),
        subscription: None,
        task: None,
    }
}

fn valid_wait_id(wait_id: &str) -> bool {
    !wait_id.is_empty() && wait_id.len() <= MAX_WAIT_ID_BYTES
}

#[allow(clippy::too_many_arguments)]
async fn spawn_wait(
    shared: Arc<Shared>,
    mut guard: WaiterGuard,
    request_id: u64,
    conversation_id: Option<String>,
    after: Option<String>,
    limit: usize,
    timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
    out_tx: mpsc::Sender<Response>,
) {
    let deadline = Instant::now() + timeout;
    let mut events = shared.message_events.subscribe();
    // Subscribe before the first cancellation check so a cancel that lands
    // between the check and the select cannot be missed.
    let mut cancels = shared.cancel_events.subscribe();
    let mut response = loop {
        if guard.cancelled() {
            break Response::error(request_id, "cancelled", "wait request was cancelled");
        }
        let messages =
            shared
                .ring
                .lock()
                .unwrap()
                .read(conversation_id.as_deref(), after.as_deref(), limit);
        if !messages.is_empty() {
            break Response::new(
                request_id,
                ResponseBody::WaitResult {
                    messages: messages.into_iter().map(MessageView::from).collect(),
                    timed_out: false,
                },
            );
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break Response::new(
                request_id,
                ResponseBody::WaitResult {
                    messages: Vec::new(),
                    timed_out: true,
                },
            );
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break Response::error(
                        request_id,
                        "daemon_stopping",
                        "daemon is stopping",
                    );
                }
            }
            changed = events.changed() => {
                if changed.is_err() {
                    break Response::error(
                        request_id,
                        "daemon_stopping",
                        "daemon is stopping",
                    );
                }
            }
            _ = tokio::time::sleep(remaining) => {}
            _ = cancels.changed() => {}
            _ = out_tx.closed() => return,
        }
    };
    // Completion, cancellation, and timeout share this terminal decision.
    // If cancellation acquired the registry first, it wins even when another
    // wakeup (message/deadline/shutdown) completed the select simultaneously.
    if guard.finish() {
        response = Response::error(request_id, "cancelled", "wait request was cancelled");
    }
    // Release the bounded waiter slot before a potentially backpressured write.
    let _ = out_tx.send(response).await;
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
        let file_send = file_name.is_some();
        let capabilities = channel.info();
        let desktop_connector = channel.desktop_connector().is_some();
        // Desktop text capability is target- and readiness-dependent. Its
        // fail-closed send path owns that decision and returns a structured
        // `EmoError::Desktop`; rejecting it as generic invalid input here would
        // hide the actionable reason. Unsupported file sends and generic channel
        // capability mismatches are still rejected before the shared budget.
        if (file_send && !capabilities.can_send_file)
            || (!file_send && !capabilities.can_send_text && !desktop_connector)
        {
            return Err(EmoError::InvalidInput(
                "channel capability does not support this send kind".into(),
            ));
        }
        if !file_send {
            std::str::from_utf8(body.as_bytes())
                .map_err(|_| EmoError::InvalidInput("text message is not UTF-8".into()))?;
        }
        // Charge only after every local validation and capability rejection. An
        // unsupported file send must not consume the shared outbound send budget.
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
    fn stale_waiter_guard_cannot_remove_or_cancel_reused_id() {
        let waiters = Arc::new(Mutex::new(WaiterRegistry::default()));
        waiters.lock().unwrap().active.insert("same-id".into(), 2);
        waiters
            .lock()
            .unwrap()
            .cancelled
            .insert(("same-id".into(), 2));
        let mut stale = WaiterGuard {
            id: "same-id".into(),
            generation: 1,
            waiters: Arc::clone(&waiters),
            finished: false,
        };

        assert!(!stale.finish());
        let registry = waiters.lock().unwrap();
        assert_eq!(registry.active.get("same-id"), Some(&2));
        assert!(registry.cancelled.contains(&("same-id".into(), 2)));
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
