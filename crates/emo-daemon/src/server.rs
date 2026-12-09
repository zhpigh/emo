use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_whatsapp::{ContactRegistry, ContactResolution};
use emo_core::{
    BudgetTracker, Channel, DesktopConnector, DesktopConversation, DesktopConversationView,
    DesktopFailure, DesktopReasonCode, DesktopStatus, EmoError, EmoResult, InboundMessage,
    MessageView, Policy, SecretBytes, SentRef, now_unix_ms,
};
use emo_store::{FactStore, TaskStatus};
use emo_webhook::{
    EventAcceptance, PendingWebhookEvent, WebhookConfig, WebhookRegistry, WebhookServer,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use subtle::ConstantTimeEq;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use zeroize::{Zeroize, Zeroizing};

use crate::client::{IpcLineReader, encode_line};
use crate::confirmation::{LineSendRegistry, now_unix_ms as confirmation_now_ms};
use crate::ipc::{
    CONNECTION_QUEUE_CAPACITY, Command, MAX_CONNECTION_REQUESTS, MAX_SUBSCRIBERS,
    MAX_WAIT_ID_BYTES, MAX_WAIT_TIMEOUT_MS, MAX_WAITERS, Request, Response, ResponseBody,
    SUBSCRIPTION_CAPACITY,
};
use crate::lock::{ExclusiveFileLock, LockError};
use crate::paths::{EmoPaths, set_file_private_permissions, set_private_dir_permissions};
use crate::ring::{BoundedRing, RingConfig, RingStats};

#[derive(Clone)]
pub struct ServerConfig {
    pub ring: RingConfig,
    pub policy: Policy,
    pub webhook: WebhookConfig,
    /// Separate owner-only key for approving exact LINE operations. Never
    /// persisted or exposed over the normal daemon IPC capability.
    pub line_send_confirmation_key: Option<SecretBytes>,
    /// Lifetime of a pending LINE send confirmation.
    pub line_send_confirmation_ttl_ms: i64,
    /// Memory-only registry of WhatsApp contacts learned from verified inbound
    /// messages.
    ///
    /// The webhook adapter writes into it and the send path reads from it, so
    /// the AI can address the person who actually wrote using the opaque
    /// contact reference it saw on the inbound envelope. It is never
    /// persisted, never serialized, and never logged.
    pub whatsapp_contacts: Arc<ContactRegistry>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            ring: RingConfig::default(),
            policy: Policy::default(),
            webhook: WebhookConfig::default(),
            line_send_confirmation_key: None,
            line_send_confirmation_ttl_ms: 5 * 60 * 1_000,
            whatsapp_contacts: Arc::new(ContactRegistry::new()),
        }
    }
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
    line_send_confirmation_key: Option<SecretBytes>,
    line_send_confirmation_ttl_ms: i64,
    line_sends: LineSendRegistry,
    budget: Mutex<BudgetTracker>,
    // Serialize email preflight, budget reservation, and single-use delivery so
    // a denial cannot charge budget and concurrent calls cannot race one draft.
    email_send_lock: tokio::sync::Mutex<()>,
    /// Memory-only WhatsApp contact registry shared with the webhook adapter.
    whatsapp_contacts: Arc<ContactRegistry>,
    store: Arc<tokio::sync::Mutex<FactStore>>,
    /// The resident session authority for the Stage 2 collaboration contract.
    ///
    /// Session state is memory only: it is never written to the store, and a
    /// daemon restart drops every transient payload and approval.
    collab: Mutex<crate::collab::SessionAuthority>,
    /// Where collaboration credentials are stored. The directory is private
    /// (`0700`) and every credential file is `0600`.
    collab_credentials: std::path::PathBuf,
    started_unix_ms: i64,
    shutdown: Mutex<Option<watch::Sender<bool>>>,
}

impl Shared {
    fn authorize(&self, supplied: &str) -> bool {
        supplied.as_bytes().ct_eq(self.token.as_bytes()).into()
    }

    /// The private file that holds one actor's collaboration credential.
    fn collab_credential_path(&self, actor: &emo_collab::ActorId) -> std::path::PathBuf {
        self.collab_credentials
            .join(format!("actor-{}", actor.as_str()))
    }

    /// The retained body of one inbound channel message.
    ///
    /// The body is already in the daemon's bounded memory ring. It is copied
    /// out for a collaboration source binding and is never written to disk.
    fn source_body(&self, source: &emo_collab::SourceRef) -> Option<emo_core::SecretBytes> {
        self.ring.lock().unwrap().body_for(source)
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
    lock: ExclusiveFileLock,
    paths: EmoPaths,
}

async fn shutdown_channels(channels: Vec<Arc<dyn Channel>>) {
    let mut shutdowns = JoinSet::new();
    for channel in channels {
        shutdowns.spawn(async move { channel.shutdown().await });
    }
    while shutdowns.join_next().await.is_some() {}
}

impl Drop for RuntimeFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.paths.socket());
        let _ = std::fs::remove_file(self.paths.token());
        let _ = std::fs::remove_file(self.paths.webhook_socket());
        // The collaboration credentials die with the daemon. A credential that
        // outlives its daemon would let a stale client present an identity
        // the runtime no longer holds.
        let _ = std::fs::remove_dir_all(self.paths.run_dir().join("collab"));
        // Release the home lock explicitly. The lock belongs to the open file
        // description, and a duplicate of that description may still be open
        // in a child process that is between `fork` and `exec`. Unlocking
        // clears it on the shared description, so the home is immediately
        // available to a replacement daemon. Closing the descriptor alone
        // would leave the home locked while such a duplicate survives.
        self.lock.release();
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

#[derive(Debug)]
enum ConfirmedSendOutcome {
    Recorded(SentRef),
    /// The channel accepted the send, but the metadata-only task fact could not
    /// be stored. Approval is already consumed, so reporting this as a failed
    /// send would invite a duplicate retry.
    SentButRecordingFailed(SentRef),
}

/// A factory that discovers the daemon's channels.
///
/// The factory runs while the daemon holds the exclusive home lock, so it must
/// not perform any other locking or long-lived work.
pub type ChannelFactory = Box<dyn FnOnce() -> EmoResult<Vec<Arc<dyn Channel>>> + Send>;

/// Source of the daemon's channel set.
///
/// The daemon resolves the source only after it owns the exclusive home lock.
/// Plugin discovery therefore cannot interleave with a concurrent
/// `emo plugin enable|disable|remove` mutation of the same home: the daemon
/// either observes the mutation or fails to start.
pub enum ChannelSource {
    /// Channels that were built before the lock was taken.
    Prebuilt(Vec<Arc<dyn Channel>>),
    /// A factory that discovers channels while the home lock is held.
    Factory(ChannelFactory),
}

impl ChannelSource {
    fn resolve(self) -> EmoResult<Vec<Arc<dyn Channel>>> {
        match self {
            ChannelSource::Prebuilt(channels) => Ok(channels),
            ChannelSource::Factory(factory) => factory(),
        }
    }
}

pub async fn start(
    paths: EmoPaths,
    config: ServerConfig,
    channels: Vec<Arc<dyn Channel>>,
) -> EmoResult<DaemonHandle> {
    start_with_accept_failure(paths, config, ChannelSource::Prebuilt(channels), false).await
}

/// Start the daemon with a channel source that is resolved under the exclusive
/// home lock. The daemon holds the lock from before discovery until the
/// channels are connected, so a concurrent CLI plugin mutation cannot produce
/// a half-applied plugin state.
pub async fn start_with_channels(
    paths: EmoPaths,
    config: ServerConfig,
    source: ChannelSource,
) -> EmoResult<DaemonHandle> {
    start_with_accept_failure(paths, config, source, false).await
}

async fn start_with_accept_failure(
    paths: EmoPaths,
    config: ServerConfig,
    source: ChannelSource,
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
        line_send_confirmation_key,
        line_send_confirmation_ttl_ms,
        whatsapp_contacts,
    } = config;
    if let Some(key) = &line_send_confirmation_key {
        crate::confirmation::validate_confirmation_key(key.as_bytes())?;
    }
    paths.prepare()?;
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.lock())?;
    let lock = ExclusiveFileLock::try_lock_file(lock_file).map_err(|error| match error {
        // Only a contended lock means another daemon owns this home. A file
        // error is an I/O problem and must not be reported as contention.
        LockError::Io(error) => EmoError::Io(error),
        LockError::Contended => {
            EmoError::Channel("emo-daemon is already running for this home".into())
        }
    })?;
    set_file_private_permissions(&paths.lock())?;

    // Discovery runs only after this process owns the home. A concurrent CLI
    // plugin mutation either completes before the lock is taken, or fails
    // because the daemon already owns the home.
    let channels = source.resolve()?;

    // Hold the lock through a guard so every later failure removes the socket
    // and capability token. It is also the proof that this process owns the
    // home before any channel opens an outbound connection.
    let files = RuntimeFiles {
        lock,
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
            shutdown_channels(channels.clone()).await;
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
        line_send_confirmation_key,
        line_send_confirmation_ttl_ms,
        line_sends: LineSendRegistry::default(),
        budget: Mutex::new(BudgetTracker::default()),
        email_send_lock: tokio::sync::Mutex::new(()),
        whatsapp_contacts,
        store: Arc::new(tokio::sync::Mutex::new(store)),
        collab: Mutex::new(crate::collab::SessionAuthority::new()),
        collab_credentials: paths.run_dir().join("collab"),
        started_unix_ms,
        shutdown: Mutex::new(Some(shutdown_tx.clone())),
    });

    // Bootstrap the local owner and its collaboration credential. The
    // credential is written to a private file in the run directory and is
    // never logged, never sent over IPC, and never persisted outside the
    // `0700` run directory.
    {
        let owner = emo_collab::ActorId::new("actor-owner").map_err(|_| {
            EmoError::Channel("the collaboration owner identity could not be created".into())
        })?;
        let credential = generate_token();
        {
            let mut authority = shared.collab.lock().unwrap();
            authority.bind_owner(&owner).map_err(|_| {
                EmoError::Channel("the collaboration owner could not be bound".into())
            })?;
            authority.bind_credential(&owner, credential.as_str());
        }
        let directory = &shared.collab_credentials;
        // The lock proves this process owns the home, so any credential left
        // by a previous run is stale. Removing it keeps `create_new` below
        // from failing on a restart, and stops a dead daemon's credential
        // from ever being presented again.
        if directory.exists() {
            std::fs::remove_dir_all(directory)?;
        }
        std::fs::create_dir_all(directory)?;
        set_private_dir_permissions(directory)?;
        write_private_file(
            &directory.join(format!("actor-{}", owner.as_str())),
            credential.as_bytes(),
        )?;
    }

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
        shutdown_channels(channels).await;
        // Drop every remembered WhatsApp contact mapping. The registry is
        // memory-only, so this is the last chance to wipe the one value in
        // this slice that is not derivable from what the owner already has.
        shared.whatsapp_contacts.clear();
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
    // The WeChat Customer Service conversation id is the opaque per-person
    // ref. It is derived rather than raw, but it still identifies one person
    // within the deployment, so it is redacted alongside the other
    // per-person identifiers.
    if matches!(channel, "mastodon" | "messenger" | "whatsapp" | "wechat-kf") {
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
                match accept_inbound(&shared, &message).await {
                    Ok(()) => channel.acknowledge(&message.envelope.message_id),
                    Err(error) => {
                        channel.reject(&message.envelope.message_id);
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
    // Restore the wiped `body_base64` field for exactly the variants that carry
    // one. This match is intentionally exhaustive (no wildcard): adding a
    // command variant forces the author to place it here, so a body-carrying
    // variant cannot silently fall through and arrive with an empty body.
    match &mut request.command {
        Command::PrepareEmail { body_base64, .. }
        | Command::SendMessage { body_base64, .. }
        | Command::PrepareSend { body_base64, .. }
        | Command::SendMessageConfirmed { body_base64, .. }
        | Command::PrepareLineSend { body_base64, .. }
        | Command::CollabPutPayload { body_base64, .. } => {
            *body_base64 = body?;
        }
        Command::Ping
        | Command::Status
        | Command::Stop
        | Command::ListChannels
        | Command::ListConnections
        | Command::ConnectionStatus { .. }
        | Command::ListConversations
        | Command::ReadMessages { .. }
        | Command::ReviewEmail { .. }
        | Command::ApproveEmail { .. }
        | Command::WaitMessages { .. }
        | Command::CancelWait { .. }
        | Command::GetLineSendPending { .. }
        | Command::ConfirmLineSend { .. }
        | Command::Subscribe { .. }
        | Command::DesktopStatus { .. }
        | Command::ListDesktopConversations { .. }
        | Command::ReadDesktopConversation { .. }
        | Command::WechatLoginStart
        | Command::WechatLoginStatus { .. }
        | Command::WechatLogout
        | Command::Collab { .. }
        | Command::CollabSessions { .. }
        | Command::CollabEnroll { .. }
        | Command::CollabAttachSource { .. }
        | Command::CollabSend { .. } => {}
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
    let (out_tx, mut out_rx) = mpsc::channel::<Response>(CONNECTION_QUEUE_CAPACITY);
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
            line = reader.read_line(true), if !peer_half_closed => {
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
                desktop_contract: Some(crate::ipc::WECHAT_DETECTION_ONLY.into()),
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
        } => match prepare_email(&shared, &email, body_base64, file_name.as_deref()).await {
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
            desktop_target_label,
        } => match send_message(
            &shared,
            &channel,
            &conversation_id,
            body_base64,
            file_name.as_deref(),
            reply_to.as_deref(),
            email.as_ref(),
            desktop_target_label.as_deref(),
        )
        .await
        {
            Ok(sent) => Response::new(request.id, ResponseBody::Sent { sent }),
            Err(EmoError::SentButRecordingFailed { sent }) => {
                Response::new(request.id, ResponseBody::SentButRecordingFailed { sent })
            }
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
                    // A channel that requires an explicit human confirmation
                    // refuses a direct send. The caller must prepare the send
                    // and confirm it with the one-time code.
                    EmoError::SendConfirmationRequired => (
                        "send_confirmation_required".to_owned(),
                        "send requires an explicit confirmation".to_owned(),
                        None,
                    ),
                    // The LINE owner-confirmation path reports its own stable
                    // codes. These are part of the machine contract, so the
                    // generic send classes below must not swallow them.
                    EmoError::DeliveryOutcomeUnknown => (
                        "delivery_outcome_unknown".to_owned(),
                        "delivery outcome is unknown".to_owned(),
                        None,
                    ),
                    EmoError::ChannelAuthorizationRevoked => (
                        "channel_authorization_revoked".to_owned(),
                        "channel authorization was revoked".to_owned(),
                        None,
                    ),
                    EmoError::ChannelUnavailable => (
                        "channel_unavailable".to_owned(),
                        "channel is not configured".to_owned(),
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
        Command::PrepareSend {
            channel,
            conversation_id,
            body_base64,
        } => match prepare_send(&shared, &channel, &conversation_id, body_base64.as_str()).await {
            Ok(preview) => Response::new(request.id, ResponseBody::ApprovalPending { preview }),
            Err(error) => {
                let code = match &error {
                    EmoError::SendConfirmationRequired => "send_confirmation_required".to_owned(),
                    EmoError::InvalidInput(_) => "invalid_input".to_owned(),
                    EmoError::MessageTooLarge { .. } => "message_too_large".to_owned(),
                    EmoError::NotPermitted => "policy_denied".to_owned(),
                    EmoError::NotFound => "not_found".to_owned(),
                    _ => "prepare_send_failed".to_owned(),
                };
                Response::error(request.id, &code, error.to_string())
            }
        },
        Command::SendMessageConfirmed {
            channel,
            conversation_id,
            body_base64,
            approval_id,
            confirmation_code,
        } => match send_message_confirmed(
            &shared,
            &channel,
            &conversation_id,
            body_base64.as_str(),
            &approval_id,
            confirmation_code.as_str(),
        )
        .await
        {
            Ok(ConfirmedSendOutcome::Recorded(sent)) => {
                Response::new(request.id, ResponseBody::Sent { sent })
            }
            Ok(ConfirmedSendOutcome::SentButRecordingFailed(sent)) => {
                Response::new(request.id, ResponseBody::SentButRecordingFailed { sent })
            }
            Err(error) => {
                let code = match &error {
                    EmoError::InvalidSendConfirmation => "invalid_send_confirmation".to_owned(),
                    EmoError::SendConfirmationRequired => "send_confirmation_required".to_owned(),
                    _ => "send_failed".to_owned(),
                };
                Response::error(request.id, &code, error.to_string())
            }
        },
        Command::PrepareLineSend {
            conversation_id,
            body_base64,
        } => match prepare_line_send(&shared, conversation_id, &body_base64) {
            Ok(prepared) => Response::new(request.id, ResponseBody::LineSendPrepared { prepared }),
            Err(error) => Response::error(
                request.id,
                line_prepare_error_code(&error),
                error.to_string(),
            ),
        },
        Command::GetLineSendPending { operation_id } => {
            match shared.line_sends.get(&operation_id) {
                Ok(pending) => Response::new(request.id, ResponseBody::LineSendPending { pending }),
                Err(_) => Response::error(
                    request.id,
                    "line_confirmation_expired",
                    "pending LINE operation is unavailable",
                ),
            }
        }
        Command::ConfirmLineSend {
            operation_id,
            owner_confirmation,
        } => match confirm_line_send(&shared, &operation_id, &owner_confirmation).await {
            Ok(sent) => Response::new(request.id, ResponseBody::Sent { sent }),
            Err(EmoError::SentButRecordingFailed { sent }) => {
                Response::new(request.id, ResponseBody::SentButRecordingFailed { sent })
            }
            Err(error) => Response::error(
                request.id,
                line_confirm_error_code(&error),
                error.to_string(),
            ),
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
        Command::WechatLoginStart => {
            let channel = desktop_channel(&shared, crate::login::WECHAT_LOGIN_CHANNEL);
            let permitted = crate::login::permitted(channel.as_ref());
            crate::login::start(request.id, permitted, channel).await
        }
        Command::WechatLoginStatus {
            login_id,
            verify_code,
        } => {
            let channel = desktop_channel(&shared, crate::login::WECHAT_LOGIN_CHANNEL);
            let permitted = crate::login::permitted(channel.as_ref());
            // Every login status is one official long poll, so it consumes the
            // same sliding-window budget as the other blocking channel calls.
            let budget = &shared.budget;
            let rate = shared.policy.rate;
            crate::login::status(
                request.id,
                permitted,
                channel,
                &login_id,
                verify_code.as_ref().map(|code| code.as_str()),
                || {
                    budget
                        .lock()
                        .unwrap()
                        .check_and_record(rate, now_unix_ms())
                        .map_err(|error| error.to_string())
                },
            )
            .await
        }
        Command::WechatLogout => {
            crate::login::logout(
                request.id,
                desktop_channel(&shared, crate::login::WECHAT_LOGIN_CHANNEL),
            )
            .await
        }
        Command::Collab {
            credential,
            request: collab_request,
        } => {
            // The acting identity comes from the credential the client
            // presented on this connection, never from the `actor` field in
            // the request body. A request whose transport actor names a
            // different actor is refused rather than run as the bound one.
            let mut authority = shared.collab.lock().unwrap();
            match authority.actor_for_credential(credential.as_str()) {
                Some(actor) => {
                    let bound = bound_actor(&authority, &actor);
                    match authority.execute(&bound, &collab_request) {
                        Ok(result) => Response::new(request.id, ResponseBody::Collab { result }),
                        Err(error) => Response::error(
                            request.id,
                            collab_error_code(&error),
                            collab_error_message(&error),
                        ),
                    }
                }
                None => Response::error(
                    request.id,
                    "collab_unknown_actor",
                    "the presented collaboration credential identifies no actor",
                ),
            }
        }
        Command::CollabSessions { credential } => {
            collab_sessions_response(&shared, request.id, credential.as_str())
        }
        Command::CollabPutPayload {
            credential,
            payload_id,
            body_base64,
        } => collab_put_payload_response(
            &shared,
            request.id,
            credential.as_str(),
            &payload_id,
            &body_base64,
        ),
        Command::CollabAttachSource {
            credential,
            session_id,
            source,
        } => collab_attach_source_response(
            &shared,
            request.id,
            credential.as_str(),
            &session_id,
            &source,
        ),
        Command::CollabSend {
            credential,
            session_id,
            delivery_id,
        } => {
            collab_send_response(
                &shared,
                request.id,
                credential.as_str(),
                &session_id,
                &delivery_id,
            )
            .await
        }
        Command::CollabEnroll {
            credential,
            adapter_id,
            actor,
        } => collab_enroll_response(
            &shared,
            request.id,
            credential.as_str(),
            &adapter_id,
            &actor,
        ),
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

/// Answer a request for the collaboration sessions a credential may observe.
fn collab_sessions_response(shared: &Shared, id: u64, credential: &str) -> Response {
    let authority = shared.collab.lock().unwrap();
    let Some(actor) = authority.actor_for_credential(credential) else {
        return Response::error(
            id,
            "collab_unknown_actor",
            "the presented collaboration credential identifies no actor",
        );
    };
    let bound = bound_actor(&authority, &actor);
    match authority.sessions_for(&bound) {
        Ok(sessions) => Response::new(id, ResponseBody::CollabSessions { sessions }),
        Err(error) => Response::error(id, collab_error_code(&error), collab_error_message(&error)),
    }
}

/// Store one transient collaboration payload in daemon memory.
///
/// The body arrives base64-encoded, is decoded into a zeroizing buffer, and
/// is handed to the session authority. It is never written to the store,
/// never logged, and never returned in a response: the response carries the
/// payload id only.
fn collab_put_payload_response(
    shared: &Shared,
    id: u64,
    credential: &str,
    payload_id: &emo_collab::PayloadId,
    body_base64: &str,
) -> Response {
    let mut authority = shared.collab.lock().unwrap();
    let Some(actor) = authority.actor_for_credential(credential) else {
        return Response::error(
            id,
            "collab_unknown_actor",
            "the presented collaboration credential identifies no actor",
        );
    };
    // The policy's size bound applies to the collaboration body exactly as it
    // applies to an outbound message: an oversized body is refused before it
    // is decoded into memory.
    let bytes = match decode_outbound_body(body_base64) {
        Ok(bytes) if bytes.is_empty() => {
            return Response::error(id, "invalid_input", "the collaboration body is empty");
        }
        Ok(bytes) if bytes.len() > shared.policy.max_message_bytes => {
            return Response::error(
                id,
                "message_too_large",
                "the collaboration body exceeds the message size limit",
            );
        }
        Ok(bytes) => bytes,
        Err(error) => return Response::error(id, "invalid_input", error.to_string()),
    };
    let bound = bound_actor(&authority, &actor);
    match authority.put_payload(
        &bound,
        payload_id,
        emo_core::SecretBytes::from_zeroizing(bytes),
    ) {
        Ok(()) => Response::new(
            id,
            ResponseBody::CollabPayloadStored {
                payload_id: payload_id.clone(),
            },
        ),
        Err(error) => Response::error(id, collab_error_code(&error), collab_error_message(&error)),
    }
}

/// Bind one inbound channel message body to a session as its source body.
///
/// The daemon reads the body from its own inbound ring, where the message is
/// already retained in bounded memory. No content crosses the socket in
/// either direction: the request names the source by reference and the
/// response carries the session id only.
fn collab_attach_source_response(
    shared: &Shared,
    id: u64,
    credential: &str,
    session_id: &emo_collab::SessionId,
    source: &emo_collab::SourceRef,
) -> Response {
    let mut authority = shared.collab.lock().unwrap();
    let Some(actor) = authority.actor_for_credential(credential) else {
        return Response::error(
            id,
            "collab_unknown_actor",
            "the presented collaboration credential identifies no actor",
        );
    };
    // The session's own source must be the message the caller named. The
    // session was created over one inbound reference, so a caller cannot bind
    // a different message's body to it.
    let session = match authority.session(&bound_actor(&authority, &actor), session_id) {
        Ok(Some(session)) => session,
        Ok(None) => {
            return Response::error(
                id,
                "session_not_found",
                "the collaboration session is unknown",
            );
        }
        Err(error) => {
            return Response::error(id, collab_error_code(&error), collab_error_message(&error));
        }
    };
    if &session.source != source {
        return Response::error(
            id,
            "destination_mismatch",
            "the named source does not match the session source",
        );
    }
    // The ring holds the message body in bounded memory. It is copied into
    // the session's transient slot and never written anywhere.
    let Some(body) = shared.source_body(source) else {
        return Response::error(
            id,
            "input_unavailable",
            "the source message is no longer retained in memory",
        );
    };
    let bound = bound_actor(&authority, &actor);
    match authority.attach_source_body(&bound, session_id, body) {
        Ok(()) => Response::new(
            id,
            ResponseBody::CollabSourceAttached {
                session_id: session_id.clone(),
            },
        ),
        Err(error) => Response::error(id, collab_error_code(&error), collab_error_message(&error)),
    }
}

/// Send one approved collaboration delivery.
///
/// The delivery body never leaves the daemon: it is read from the session
/// authority's transient payload, sent, and dropped. The response carries the
/// delivery metadata, never the body.
///
/// The destination binding is the daemon's own. The delivery's conversation id
/// is an opaque reference for some channels, so it is resolved through
/// `resolve_destination` exactly as the ordinary send path does, and the
/// conversation allowlist is applied to the *resolved* target, not to the
/// opaque reference. A delivery whose approval was not already consumed is
/// refused here: approval and approval consumption are separate, explicit
/// operations that the owner performs before this one.
async fn collab_send_response(
    shared: &Shared,
    id: u64,
    credential: &str,
    session_id: &emo_collab::SessionId,
    delivery_id: &emo_collab::DeliveryId,
) -> Response {
    let (bound, channel_id, conversation_id, body) = {
        let mut authority = shared.collab.lock().unwrap();
        let Some(actor) = authority.actor_for_credential(credential) else {
            return Response::error(
                id,
                "collab_unknown_actor",
                "the presented collaboration credential identifies no actor",
            );
        };
        let bound = bound_actor(&authority, &actor);
        // The single gate in front of the send. The reference model decides,
        // and it decides on the *whole* authorization: the delivery is
        // approved, the owner consumed that approval, the approval is inside
        // its TTL, and the body still carries the digest the approval is
        // bound to.
        //
        // Checking only the delivery state here would be the bug this
        // replaces: "approved" is not "consumed", so an approval the owner
        // granted but never consumed would pass the gate and the message
        // would still go out.
        //
        // This phase reserves nothing, so a refusal further down — a
        // destination that is not allowlisted, a body that is too large —
        // does not burn the owner's one approval.
        let authorization = match authority.authorize_delivery_send(&bound, session_id, delivery_id)
        {
            Ok(authorization) => authorization,
            Err(error) => {
                return Response::error(
                    id,
                    collab_error_code(&error),
                    collab_error_message(&error),
                );
            }
        };
        let channel_id = authorization.channel.clone();
        let conversation_id = authorization.conversation_id.clone();
        let body = match authority.read_delivery_body(&bound, session_id, delivery_id) {
            Ok(body) => body,
            Err(error) => {
                return Response::error(
                    id,
                    collab_error_code(&error),
                    collab_error_message(&error),
                );
            }
        };
        // Bind the bytes that are about to be sent, not just the payload
        // slot's recorded digest. This is the last moment at which the body
        // can still be refused.
        if emo_core::hash_bytes(body.as_bytes()) != authorization.body_digest {
            return Response::error(
                id,
                "approval_binding_mismatch",
                "the owner approval does not bind this operation",
            );
        }
        (bound, channel_id, conversation_id, body)
    };

    // The channel check comes first, exactly as in `send_message`: a channel
    // the owner disabled is refused before anything is resolved, so a caller
    // cannot use the error to probe whether a contact reference is known.
    if !shared.policy.permits_channel(&channel_id) {
        return Response::error(id, "not_permitted", "the channel is not permitted to send");
    }
    // Resolve the opaque reference to its canonical target and apply the
    // conversation allowlist to that resolved target. This is the same order
    // `send_message` uses, and it is the same function.
    let destination = match resolve_destination(shared, &channel_id, &conversation_id) {
        Ok(destination) => destination,
        Err(error) => return Response::error(id, "not_permitted", error.to_string()),
    };
    if !shared.policy.permits_conversation(&destination) {
        return Response::error(
            id,
            "not_permitted",
            "the destination is not permitted to send",
        );
    }
    if let Err(error) = shared.policy.check_size(body.len()) {
        return Response::error(id, "message_too_large", error.to_string());
    }

    let channel = match shared.channels.read().unwrap().get(&channel_id).cloned() {
        Some(channel) => channel,
        None => {
            return Response::error(id, "channel_unavailable", "the channel is not available");
        }
    };
    // The channel's own approval requirement still applies. A collaboration
    // delivery is not a bypass of the per-send confirmation flow.
    if channel.send_approval().is_some() {
        return Response::error(
            id,
            "send_confirmation_required",
            "this channel requires an explicit per-send confirmation",
        );
    }
    let now = now_unix_ms();
    if let Err(error) = shared
        .budget
        .lock()
        .unwrap()
        .check_and_record(shared.policy.rate, now)
    {
        return Response::error(id, "budget_exceeded", error.to_string());
    }
    // Take the delivery's one authorized send. This is the last step before
    // the adapter is called, and it re-runs every authorization check: the
    // owner consumed the approval, the approval is inside its TTL, and the
    // body still matches the digest the owner approved.
    //
    // Taking the reservation here, rather than relying on the record path
    // after the send, is what makes an approval single-use at the point of
    // the side effect. Two callers that race here produce one delivered
    // message and one refusal.
    {
        let mut authority = shared.collab.lock().unwrap();
        if let Err(error) = authority.claim_delivery_send(&bound, session_id, delivery_id) {
            return Response::error(
                id,
                collab_error_code(&error),
                collab_error_message(&error),
            );
        }
    }
    let sent = match channel.send_text(&conversation_id, &body, None).await {
        Ok(sent) => sent,
        Err(error) => {
            // The delivery outcome is unknown or definitively failed. Record
            // the failure so the session does not stay approved forever, and
            // never retry automatically.
            let unknown = matches!(error, EmoError::DeliveryOutcomeUnknown);
            record_collab_delivery(
                shared,
                &bound,
                session_id,
                delivery_id,
                None,
                unknown,
                !unknown,
            );
            return Response::error(id, "collab_delivery_failed", error.to_string());
        }
    };
    let status = record_collab_delivery(
        shared,
        &bound,
        session_id,
        delivery_id,
        Some(sent),
        false,
        false,
    );
    match status {
        Some(status) => Response::new(id, ResponseBody::CollabDelivered { status }),
        None => Response::error(
            id,
            "collab_delivery_failed",
            "the collaboration delivery outcome could not be recorded",
        ),
    }
}

/// Record the outcome of one collaboration delivery in the session authority.
///
/// The record is what moves the delivery out of the approved state, so a
/// second send of the same delivery is refused by the state check rather
/// than by a separate guard.
fn record_collab_delivery(
    shared: &Shared,
    bound: &crate::collab::BoundActor,
    session_id: &emo_collab::SessionId,
    delivery_id: &emo_collab::DeliveryId,
    sent: Option<emo_core::SentRef>,
    unknown: bool,
    rejected: bool,
) -> Option<emo_collab::DeliveryStatus> {
    let actor = match bound {
        crate::collab::BoundActor::Owner(actor) | crate::collab::BoundActor::Harness(actor) => {
            actor.clone()
        }
    };
    let mut authority = shared.collab.lock().unwrap();
    let request = emo_collab::CollabRequest {
        contract: emo_collab::COLLAB_CONTRACT_VERSION,
        operation_id: emo_collab::OperationId::new(format!("record-{delivery_id}")).ok()?,
        actor,
        expected_revision: None,
        operation: emo_collab::CollabOperation::RecordDelivery {
            session_id: session_id.clone(),
            delivery_id: delivery_id.clone(),
            sent,
            unknown,
            rejected,
        },
    };
    match authority.execute(bound, &request) {
        Ok(emo_collab::CollabResult::Delivery { status }) => Some(status),
        _ => None,
    }
}

/// Enroll one local Harness actor and bind it a credential.
///
/// Enrollment is owner-only. The owner proves itself by presenting the owner
/// credential, which lives in a private file in the run directory that a
/// Harness process never reads. A Harness credential is written to its own
/// private file; it never crosses IPC and is never logged.
fn collab_enroll_response(
    shared: &Shared,
    id: u64,
    credential: &str,
    adapter_id: &str,
    actor: &emo_collab::ActorId,
) -> Response {
    let mut authority = shared.collab.lock().unwrap();
    let Some(owner) = authority.owner() else {
        return Response::error(
            id,
            "collab_not_owner",
            "no local owner is bound to this daemon",
        );
    };
    let Some(presented) = authority.actor_for_credential(credential) else {
        return Response::error(
            id,
            "collab_unknown_actor",
            "the presented collaboration credential identifies no actor",
        );
    };
    if presented != owner {
        return Response::error(
            id,
            "collab_not_owner",
            "enrolling a Harness actor requires the local owner",
        );
    }
    let harness_credential = generate_token();
    if let Err(error) = authority.enroll_harness(&owner, actor, adapter_id) {
        return Response::error(id, error.code(), "the Harness actor was not enrolled");
    }
    authority.bind_credential(actor, harness_credential.as_str());
    if let Err(_error) = write_private_file(
        &shared.collab_credential_path(actor),
        harness_credential.as_bytes(),
    ) {
        return Response::error(
            id,
            "collab_enroll_failed",
            "the Harness credential could not be stored",
        );
    }
    Response::new(
        id,
        ResponseBody::CollabEnrolled {
            actor: actor.clone(),
        },
    )
}

/// Resolve the acting identity for a credential-identified actor.
///
/// The owner is the actor the daemon bootstrapped. Every other enrolled actor
/// is a Harness.
fn bound_actor(
    authority: &crate::collab::SessionAuthority,
    actor: &emo_collab::ActorId,
) -> crate::collab::BoundActor {
    if authority.owner().as_ref() == Some(actor) {
        crate::collab::BoundActor::Owner(actor.clone())
    } else {
        crate::collab::BoundActor::Harness(actor.clone())
    }
}

/// The stable machine code for a collaboration failure.
fn collab_error_code(error: &emo_collab::CollabError) -> &'static str {
    error.code()
}

/// A fixed diagnostic for a collaboration failure.
///
/// The prose never echoes a body, a credential, or a path. It names the
/// failure class only, so the response cannot carry message content.
fn collab_error_message(error: &emo_collab::CollabError) -> &'static str {
    match error {
        emo_collab::CollabError::SessionNotFound => "the collaboration session is unknown",
        emo_collab::CollabError::ActorNotEnrolled => "the actor is not enrolled",
        emo_collab::CollabError::ActorRevoked => "the actor is revoked",
        emo_collab::CollabError::VisibilityDenied => "the actor may not observe this session",
        emo_collab::CollabError::InvalidTransition => "the operation is not valid in this state",
        emo_collab::CollabError::RevisionConflict => "the session revision does not match",
        emo_collab::CollabError::HandoffNotTarget => "the actor is not the handoff target",
        emo_collab::CollabError::HandoffExpired => "the handoff has expired",
        emo_collab::CollabError::HandoffNotFound => "the handoff is unknown",
        emo_collab::CollabError::InputUnavailable => "the transient input is no longer available",
        emo_collab::CollabError::ApprovalRequired => "an owner approval is required",
        emo_collab::CollabError::ApprovalReplayed => "the owner approval was already consumed",
        emo_collab::CollabError::ApprovalExpired => "the owner approval has expired",
        emo_collab::CollabError::ApprovalBindingMismatch => {
            "the owner approval does not bind this operation"
        }
        emo_collab::CollabError::SessionExpired => "the collaboration session has expired",
        emo_collab::CollabError::DeliveryOutcomeUnknown => "the delivery outcome is unknown",
        emo_collab::CollabError::DestinationMismatch => {
            "the delivery destination does not match the session source"
        }
        emo_collab::CollabError::OperationIdReused => "the operation id was already used",
        emo_collab::CollabError::UnsupportedContract => {
            "the collaboration contract version is unsupported"
        }
        emo_collab::CollabError::InvalidInput(_) => "the collaboration request is invalid",
        emo_collab::CollabError::Internal(_) => "the collaboration operation failed",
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
                    messages,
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

/// Decode an outbound body that is not bound to a prepared email draft.
fn decode_outbound_body(body_base64: &str) -> EmoResult<Zeroizing<Vec<u8>>> {
    BASE64
        .decode(body_base64)
        .map(Zeroizing::new)
        .map_err(|_| EmoError::InvalidInput("body_base64 is invalid".into()))
}

/// Prepare a send on a channel that requires explicit human confirmation.
/// No network request is made here.
async fn prepare_send(
    shared: &Shared,
    channel_id: &str,
    conversation_id: &str,
    body_base64: &str,
) -> EmoResult<emo_core::SendPreview> {
    let mut bytes = decode_outbound_body(body_base64)?;
    if bytes.is_empty() {
        return Err(EmoError::InvalidInput("outbound body is empty".into()));
    }
    shared.policy.check_size(bytes.len())?;
    if !shared.policy.permits_channel(channel_id) {
        return Err(EmoError::NotPermitted);
    }
    // A WhatsApp destination is an opaque contact reference. The daemon
    // resolves it to the canonical phone target at this moment and applies
    // the generic conversation policy to the resolved target, not to the
    // reference. The reference itself is not an allowlist entry.
    //
    // The channel receives the *reference*, not the resolved target: the
    // channel owns the registry, so it resolves the reference itself and
    // binds its approval to the canonical destination it resolved. Passing
    // the resolved target here would make the channel treat a phone number
    // as a reference and fail to resolve it.
    let destination = resolve_destination(shared, channel_id, conversation_id)?;
    if !shared.policy.permits_conversation(&destination) {
        return Err(EmoError::NotPermitted);
    }
    let channel = shared
        .channels
        .read()
        .unwrap()
        .get(channel_id)
        .cloned()
        .ok_or(EmoError::NotFound)?;
    let approval = channel
        .send_approval()
        .ok_or(EmoError::SendConfirmationRequired)?;
    approval
        .prepare_send(
            conversation_id,
            &SecretBytes::new(std::mem::take(&mut *bytes)),
        )
        .await
}

/// Resolve one outbound destination for a channel.
///
/// For WhatsApp this is an opaque contact reference learned from a verified
/// inbound message. It is resolved here, in daemon memory, to the canonical
/// `phone:<digits>` target so the adapter never has to reverse a reference it
/// cannot. Every other channel passes its destination through unchanged.
///
/// An unknown reference is never sendable. A reference whose customer-service
/// window has closed is also refused, because Meta requires an approved
/// message template outside that window and templates are not implemented.
fn resolve_destination(
    shared: &Shared,
    channel_id: &str,
    conversation_id: &str,
) -> EmoResult<String> {
    if channel_id != "whatsapp" {
        return Ok(conversation_id.to_owned());
    }
    // The registry is scoped by connection AND phone-number id. The daemon
    // resolves against the single connected WhatsApp profile, so a reference
    // learned on another account cannot resolve here.
    let Some(profile) = shared
        .webhooks
        .diagnostics()
        .into_iter()
        .find(|diagnostic| diagnostic.profile.channel == "whatsapp")
    else {
        return Err(EmoError::Channel(
            "WhatsApp inbound is not configured; a contact reference cannot be resolved".into(),
        ));
    };
    let Some(phone_number_id) = profile.profile.platform_identity.as_deref() else {
        return Err(EmoError::Channel(
            "WhatsApp connection has no bound phone-number id; a contact reference cannot be resolved"
                .into(),
        ));
    };
    match shared.whatsapp_contacts.resolve_for_send(
        &profile.profile.connection_id,
        phone_number_id,
        conversation_id,
    ) {
        ContactResolution::Resolved(destination) => Ok(destination),
        ContactResolution::WindowClosed => Err(EmoError::Channel(
            "WhatsApp free-form send is outside the 24-hour customer-service window; \
             Meta requires an approved message template, which this slice does not implement"
                .into(),
        )),
        ContactResolution::Unknown => Err(EmoError::Channel(
            "WhatsApp contact reference is unknown for this connection and phone number; \
             the contact must write before a reply can be addressed to them"
                .into(),
        )),
    }
}

/// Send a message only after a human copied the one-time confirmation from
/// the prepare response back to the CLI. The approval implementation checks
/// the target, body hash, code, and expiry before touching the network.
async fn send_message_confirmed(
    shared: &Shared,
    channel_id: &str,
    conversation_id: &str,
    body_base64: &str,
    approval_id: &str,
    confirmation_code: &str,
) -> EmoResult<ConfirmedSendOutcome> {
    let mut bytes = decode_outbound_body(body_base64)?;
    if bytes.is_empty() {
        return Err(EmoError::InvalidInput("outbound body is empty".into()));
    }
    shared.policy.check_size(bytes.len())?;
    if !shared.policy.permits_channel(channel_id) {
        return Err(EmoError::NotPermitted);
    }
    // The confirmed send resolves the same destination the preparation
    // resolved. The approval itself is bound to that canonical destination and
    // body hash, so a different contact cannot reuse it.
    //
    // As in `prepare_send`, the channel receives the *reference* and resolves
    // it against its own registry. The resolved target is used here only for
    // the generic conversation policy.
    let destination = resolve_destination(shared, channel_id, conversation_id)?;
    if !shared.policy.permits_conversation(&destination) {
        return Err(EmoError::NotPermitted);
    }
    let channel = shared
        .channels
        .read()
        .unwrap()
        .get(channel_id)
        .cloned()
        .ok_or(EmoError::NotFound)?;
    let approval = channel
        .send_approval()
        .ok_or(EmoError::SendConfirmationRequired)?;
    let body = SecretBytes::new(std::mem::take(&mut *bytes));
    // Invalid, expired, or already-used approvals must not consume the shared
    // budget. The channel atomically consumes the one-time approval and invokes
    // this callback before network I/O, so a losing concurrent replay cannot
    // charge the budget or send.
    approval
        .validate_send_confirmation(conversation_id, &body, approval_id, confirmation_code)
        .await?;
    let sent = approval
        .send_text_confirmed_with_admission(
            conversation_id,
            &body,
            approval_id,
            confirmation_code,
            Box::new(|| {
                let now = now_unix_ms();
                shared
                    .budget
                    .lock()
                    .unwrap()
                    .check_and_record(shared.policy.rate, now)
            }),
        )
        .await?;
    let fact = sent.clone();
    let recording = shared
        .with_store(move |store| store.record_outbound(&fact, TaskStatus::Sent))
        .await;
    match recording {
        Ok(_) => {
            tracing::info!(
                channel = %sent.channel,
                conversation_id = %log_conversation_id(
                    sent.channel.as_str(),
                    sent.conversation_id.as_str()
                ),
                message_id = %sent.message_id,
                size = sent.size,
                "sent outbound message after explicit confirmation"
            );
            Ok(ConfirmedSendOutcome::Recorded(sent))
        }
        Err(_) => {
            tracing::warn!(
                channel = %sent.channel,
                conversation_id = %log_conversation_id(
                    sent.channel.as_str(),
                    sent.conversation_id.as_str()
                ),
                message_id = %sent.message_id,
                size = sent.size,
                "message sent after explicit confirmation, but task fact recording failed; do not retry"
            );
            Ok(ConfirmedSendOutcome::SentButRecordingFailed(sent))
        }
    }
}

fn line_prepare_error_code(error: &EmoError) -> &'static str {
    match error {
        EmoError::NotPermitted => "not_permitted",
        EmoError::InvalidInput(_) => "invalid_input",
        EmoError::MessageTooLarge { .. } => "message_too_large",
        EmoError::Unavailable => "daemon_unavailable",
        _ => "line_prepare_failed",
    }
}

fn line_confirm_error_code(error: &EmoError) -> &'static str {
    match error {
        EmoError::DeliveryOutcomeUnknown => "delivery_outcome_unknown",
        EmoError::ChannelAuthorizationRevoked => "channel_authorization_revoked",
        EmoError::NotPermitted => "line_confirmation_rejected",
        EmoError::BudgetExceeded { .. } => "budget_exceeded",
        EmoError::ChannelUnavailable => "channel_unavailable",
        EmoError::InvalidInput(_) => "invalid_input",
        EmoError::MessageTooLarge { .. } => "message_too_large",
        EmoError::Unavailable => "daemon_unavailable",
        _ => "send_failed",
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

#[cfg(test)]
const MAX_DESKTOP_TARGET_LABEL_CHARS: usize = 256;
#[cfg(test)]
const MAX_DESKTOP_TARGET_LABEL_BYTES: usize = 1024;

/// Daemon-side validation point for the display label that a caller must
/// provide for explicit desktop sends. It trims surrounding whitespace only;
/// there is no case folding, Unicode width folding, prefix matching, or
/// substring matching. The value is never echoed in an error.
///
/// The forbidden-character check runs on the raw value before trimming, so an
/// invisible or bidirectional character at either boundary is rejected rather
/// than silently stripped. Only ordinary Unicode whitespace is trimmed.
#[cfg(test)]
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

#[cfg(test)]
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
    // buffer zeroizing on every policy return path. The bound is on the wire
    // length, which is an upper bound on the decoded length: it never rejects
    // a body whose decoded size is within the policy limit, so a body of
    // exactly the maximum size is still accepted.
    let max_wire_bytes = policy
        .max_message_bytes
        .div_ceil(3)
        .saturating_mul(4)
        .saturating_add(4);
    if encoded.len() > max_wire_bytes {
        encoded.zeroize();
        return Err(EmoError::MessageTooLarge {
            size: policy.max_message_bytes.saturating_add(1),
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
    // The exact decoded length is the authority, so the reported size is the
    // real body size rather than a rounded-up estimate.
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

// LINE preparation, confirmation, and validation helpers from PR #37. They
// are the fail-closed owner-confirmation path for the LINE channel and are
// independent of the email draft path above.
fn prepare_line_send(
    shared: &Shared,
    conversation_id: String,
    body_base64: &str,
) -> EmoResult<crate::confirmation::LineSendPrepared> {
    if !shared
        .policy
        .permits_explicit_grant("line", &conversation_id)
    {
        return Err(EmoError::NotPermitted);
    }
    emo_core::line::parse_target(&conversation_id)?;
    let bytes = BASE64
        .decode(body_base64)
        .map_err(|_| EmoError::InvalidInput("body_base64 is invalid".into()))?;
    if bytes.is_empty() {
        return Err(EmoError::InvalidInput("outbound body is empty".into()));
    }
    shared.policy.check_size(bytes.len())?;
    let body = SecretBytes::new(bytes);
    let text = std::str::from_utf8(body.as_bytes())
        .map_err(|_| EmoError::InvalidInput("text message is not UTF-8".into()))?;
    if text.is_empty() || text.encode_utf16().count() > 5_000 {
        return Err(EmoError::InvalidInput(
            "LINE text exceeds the supported limit".into(),
        ));
    }
    shared.line_sends.prepare(
        conversation_id,
        body,
        shared.line_send_confirmation_key.as_ref(),
        shared.line_send_confirmation_ttl_ms,
        confirmation_now_ms(),
    )
}

async fn confirm_line_send(
    shared: &Shared,
    operation_id: &str,
    owner_confirmation: &str,
) -> EmoResult<SentRef> {
    let pending = shared.line_sends.confirm(
        operation_id,
        owner_confirmation,
        shared.line_send_confirmation_key.as_ref(),
    )?;
    // Confirmation is consumed before every post-approval check. In particular,
    // a revoked grant or a channel removed after preparation can never leave a
    // reusable approval behind.
    if !shared
        .policy
        .permits_explicit_grant("line", &pending.view.conversation_id)
    {
        return Err(EmoError::ChannelAuthorizationRevoked);
    }
    execute_send(
        shared,
        &pending.view.channel,
        &pending.view.conversation_id,
        pending.body,
        None,
        None,
    )
    .await
}

fn validate_send_recipient(channel_id: &str, conversation_id: &str) -> EmoResult<()> {
    if conversation_id.is_empty() {
        return Err(EmoError::InvalidInput(
            "outbound conversation must not be empty".into(),
        ));
    }
    if channel_id == "line" {
        emo_core::line::parse_target(conversation_id)?;
    }
    Ok(())
}

fn validate_send_content(
    channel_id: &str,
    body: &SecretBytes,
    file_name: Option<&str>,
) -> EmoResult<()> {
    if body.is_empty() {
        return Err(EmoError::InvalidInput("outbound body is empty".into()));
    }
    if let Some(file_name) = file_name {
        if file_name.is_empty() {
            return Err(EmoError::InvalidInput(
                "outbound file name must not be empty".into(),
            ));
        }
        return Ok(());
    }
    let text = std::str::from_utf8(body.as_bytes())
        .map_err(|_| EmoError::InvalidInput("text message is not UTF-8".into()))?;
    if channel_id == "line" && text.encode_utf16().count() > 5_000 {
        return Err(EmoError::InvalidInput(
            "LINE text exceeds the supported limit".into(),
        ));
    }
    Ok(())
}

/// The shared, budgeted outbound path for every channel that does not need its
/// own preparation step.
async fn execute_send(
    shared: &Shared,
    channel_id: &str,
    conversation_id: &str,
    body: SecretBytes,
    file_name: Option<&str>,
    reply_to: Option<&str>,
) -> EmoResult<SentRef> {
    // Authorization and (for LINE) atomic confirmation/expiry happen before
    // this function. Keep all deterministic request checks ahead of budget so a
    // malformed or unavailable operation cannot consume another valid send's
    // slot or masquerade as an adapter failure.
    validate_send_recipient(channel_id, conversation_id)?;
    validate_send_content(channel_id, &body, file_name)?;
    shared.policy.check_size(body.len())?;

    let channel = shared
        .channels
        .read()
        .unwrap()
        .get(channel_id)
        .cloned()
        .ok_or(EmoError::ChannelUnavailable)?;
    let channel_for_info = Arc::clone(&channel);
    let info = tokio::task::spawn_blocking(move || channel_for_info.info())
        .await
        .map_err(|_| EmoError::Unavailable)?;
    let can_send = if file_name.is_some() {
        info.can_send_file
    } else {
        info.can_send_text
    };
    // Desktop text readiness is authoritative inside the adapter, which returns
    // detailed, content-free desktop failure codes. Do not replace those errors
    // with a generic preflight rejection; unsupported file sends still fail here.
    if !can_send && (file_name.is_some() || channel.desktop_connector().is_none()) {
        return Err(EmoError::ChannelUnavailable);
    }

    // Charge only after every preflight check and immediately before the one
    // adapter call. There is deliberately no retry path.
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
    match result {
        Ok(sent) => {
            let fact = sent.clone();
            if let Err(error) = shared
                .with_store(move |store| store.record_outbound(&fact, TaskStatus::Sent))
                .await
            {
                // The channel already accepted this operation. Never downgrade
                // that fact to a rejection or write a synthetic failed fact:
                // either could induce a duplicate manual send.
                tracing::warn!(
                    channel = %sent.channel,
                    conversation_id = %log_conversation_id(
                        sent.channel.as_str(),
                        sent.conversation_id.as_str()
                    ),
                    message_id = %log_message_id(
                        sent.channel.as_str(),
                        sent.message_id.as_str()
                    ),
                    size = sent.size,
                    error = %error,
                    "message sent but task fact recording failed"
                );
                return Err(EmoError::SentButRecordingFailed { sent });
            }
            tracing::info!(
                channel = %sent.channel,
                conversation_id = %log_conversation_id(
                    sent.channel.as_str(),
                    sent.conversation_id.as_str()
                ),
                message_id = %log_message_id(
                    sent.channel.as_str(),
                    sent.message_id.as_str()
                ),
                size = sent.size,
                "sent outbound message"
            );
            Ok(sent)
        }
        Err(error) => {
            if matches!(&error, EmoError::DeliveryOutcomeUnknown) {
                return Err(error);
            }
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

/// The single direct-send entry point.
///
/// The steps are deliberately ordered instead of fused: policy first, then the
/// channel-specific preparation rules, then the shared budgeted path. Each PR's
/// semantics is preserved unchanged.
///
/// 1. Global policy: the send switch, the channel allowlist, and the
///    destination allowlist.
/// 2. Channel-specific handling: the email draft binding (PR #8/#21) and the
///    LINE owner-confirmation guard (PR #37).
/// 3. The shared budgeted send path.
#[allow(clippy::too_many_arguments)]
async fn send_message(
    shared: &Shared,
    channel_id: &str,
    conversation_id: &str,
    body_base64: Zeroizing<String>,
    file_name: Option<&str>,
    reply_to: Option<&str>,
    email: Option<&serde_json::Value>,
    _desktop_target_label: Option<&str>,
) -> EmoResult<SentRef> {
    let body = decode_body(body_base64, &shared.policy)?;
    // Step 1: policy. The channel check comes first, exactly as in
    // `prepare_send` and `send_message_confirmed`: a channel the owner
    // disabled must be refused before anything is resolved, so a caller
    // cannot use the error to probe whether a contact reference is known.
    //
    // Email destinations are governed by the draft binding and the owner's
    // per-account recipient allowlist. A random draft handle cannot be
    // meaningfully pre-listed in EMO_ALLOWED_CONVERSATIONS.
    //
    // A WhatsApp destination is an opaque contact reference, not a canonical
    // target. The owner's allowlist names canonical targets, so the reference
    // is resolved first and the allowlist is applied to the resolved target —
    // the same order `prepare_send` and `send_message_confirmed` use. Without
    // this, configuring `EMO_ALLOWED_CONVERSATIONS` for any other channel
    // would silently refuse every WhatsApp send.
    if !shared.policy.permits_channel(channel_id) {
        return Err(EmoError::NotPermitted);
    }
    let policy_target = resolve_destination(shared, channel_id, conversation_id)?;
    if channel_id != "email" && !shared.policy.permits_conversation(&policy_target) {
        return Err(EmoError::NotPermitted);
    }
    // Step 2: channel-specific rules.
    if channel_id == "email" {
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
        let channel = shared
            .channels
            .read()
            .unwrap()
            .get(channel_id)
            .cloned()
            .ok_or(EmoError::NotFound)?;
        channel.authorize_email_send(conversation_id, &body, file_name)?;
        // Step 3: the shared budgeted path, but with the email adapter's own
        // single-use draft delivery instead of the generic text/file send.
        let now = now_unix_ms();
        shared
            .budget
            .lock()
            .unwrap()
            .check_and_record(shared.policy.rate, now)?;
        let result = channel
            .send_email_prepared(conversation_id, &body, file_name)
            .await;
        return record_outbound_result(
            shared,
            channel_id,
            conversation_id,
            body.len(),
            result,
            now,
        )
        .await;
    }
    if channel_id == "line" {
        // A LINE send is only ever authorized by an owner confirmation for one
        // exact prepared operation. A direct send fails closed.
        return Err(EmoError::InvalidInput(
            "LINE sends require prepare_line_send followed by confirm_line_send with owner confirmation"
                .into(),
        ));
    }
    // A channel that requires an explicit human confirmation refuses a
    // direct send. The caller must prepare the send first and confirm it
    // with the one-time code.
    let channel = shared
        .channels
        .read()
        .unwrap()
        .get(channel_id)
        .cloned()
        .ok_or(EmoError::NotFound)?;
    if channel.send_approval().is_some() {
        return Err(EmoError::SendConfirmationRequired);
    }
    execute_send(
        shared,
        channel_id,
        conversation_id,
        body,
        file_name,
        reply_to,
    )
    .await
}

/// A desktop press whose outgoing bubble was not confirmed is not a failed
/// send: the message may have been delivered. It must not become a Failed task
/// fact, because that invites a duplicate retry.
fn send_outcome_is_unconfirmed(error: &EmoError) -> bool {
    matches!(
        error,
        EmoError::Desktop {
            reason: DesktopReasonCode::SendConfirmationMissing,
            ..
        }
    )
}

/// Record the outcome of a completed send. A metadata-only recording failure
/// never downgrades an accepted send into a rejection and never writes a
/// synthetic failed fact: either could induce a duplicate manual send.
async fn record_outbound_result(
    shared: &Shared,
    channel_id: &str,
    conversation_id: &str,
    body_size: usize,
    result: EmoResult<SentRef>,
    now: i64,
) -> EmoResult<SentRef> {
    match result {
        Ok(sent) => {
            let fact = sent.clone();
            if let Err(error) = shared
                .with_store(move |store| store.record_outbound(&fact, TaskStatus::Sent))
                .await
            {
                tracing::warn!(
                    channel = %sent.channel,
                    conversation_id = %log_conversation_id(
                        sent.channel.as_str(),
                        sent.conversation_id.as_str()
                    ),
                    message_id = %log_message_id(
                        sent.channel.as_str(),
                        sent.message_id.as_str()
                    ),
                    size = sent.size,
                    error = %error,
                    "message sent but task fact recording failed"
                );
                return Err(EmoError::SentButRecordingFailed { sent });
            }
            tracing::info!(
                channel = %sent.channel,
                conversation_id = %log_conversation_id(
                    sent.channel.as_str(),
                    sent.conversation_id.as_str()
                ),
                message_id = %log_message_id(
                    sent.channel.as_str(),
                    sent.message_id.as_str()
                ),
                size = sent.size,
                "sent outbound message"
            );
            Ok(sent)
        }
        Err(error) => {
            if matches!(&error, EmoError::DeliveryOutcomeUnknown) {
                return Err(error);
            }
            // The press happened but the new bubble was not confirmed. This is
            // neither a confirmed send nor a pre-press failure; writing a
            // Failed fact would invite an automatic or manual duplicate send.
            // Keep the distinct reason code and record no task fact.
            if send_outcome_is_unconfirmed(&error) {
                return Err(error);
            }
            let failed = SentRef {
                channel: channel_id.into(),
                conversation_id: conversation_id.into(),
                message_id: format!("failed-{now}"),
                timestamp: now,
                size: body_size,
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
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering as AtomicOrdering;

    use async_trait::async_trait;
    use base64::engine::general_purpose::STANDARD;
    use emo_core::{
        AttachmentRef, ChannelInfo, ChannelSender, Envelope, EventSource, MessageKind, RateBudget,
    };
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    use tokio::sync::Notify;

    use super::*;
    use crate::client::MAX_IPC_LINE_BYTES;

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

    struct RecordingChannel {
        id: &'static str,
        sends: AtomicUsize,
        targets: Mutex<Vec<String>>,
        body_hashes: Mutex<Vec<String>>,
        sent_message_id: &'static str,
        unknown_outcome: bool,
        can_send_text: bool,
    }

    impl RecordingChannel {
        fn new(id: &'static str) -> Arc<Self> {
            Self::with_outcome(id, false)
        }

        fn with_unknown_outcome(id: &'static str) -> Arc<Self> {
            Self::with_outcome(id, true)
        }

        fn with_outcome(id: &'static str, unknown_outcome: bool) -> Arc<Self> {
            Arc::new(Self {
                id,
                sends: AtomicUsize::new(0),
                targets: Mutex::new(Vec::new()),
                body_hashes: Mutex::new(Vec::new()),
                sent_message_id: "synthetic-message",
                unknown_outcome,
                can_send_text: true,
            })
        }

        fn with_sent_message_id(id: &'static str, message_id: &'static str) -> Arc<Self> {
            Arc::new(Self {
                id,
                sends: AtomicUsize::new(0),
                targets: Mutex::new(Vec::new()),
                body_hashes: Mutex::new(Vec::new()),
                sent_message_id: message_id,
                unknown_outcome: false,
                can_send_text: true,
            })
        }

        fn without_text_capability(id: &'static str) -> Arc<Self> {
            let mut channel = Self::with_outcome(id, false);
            Arc::get_mut(&mut channel).unwrap().can_send_text = false;
            channel
        }

        fn recorded_targets(&self) -> Vec<String> {
            self.targets.lock().unwrap().clone()
        }

        fn recorded_body_hashes(&self) -> Vec<String> {
            self.body_hashes.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl EventSource for RecordingChannel {
        fn id(&self) -> &str {
            self.id
        }

        async fn next_event(&self) -> Option<InboundMessage> {
            None
        }
    }

    #[async_trait]
    impl ChannelSender for RecordingChannel {
        async fn send_text(
            &self,
            conversation_id: &str,
            text: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            self.sends.fetch_add(1, AtomicOrdering::SeqCst);
            self.targets.lock().unwrap().push(conversation_id.into());
            self.body_hashes
                .lock()
                .unwrap()
                .push(emo_core::hash_bytes(text.as_bytes()));
            if self.unknown_outcome {
                return Err(EmoError::DeliveryOutcomeUnknown);
            }
            Ok(SentRef {
                channel: self.id.into(),
                conversation_id: conversation_id.into(),
                message_id: self.sent_message_id.into(),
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
            Err(EmoError::Channel(
                "fixture file sends are unsupported".into(),
            ))
        }

        async fn download_file(
            &self,
            _attachment: &AttachmentRef,
            _destination: &std::path::Path,
        ) -> EmoResult<u64> {
            Err(EmoError::Channel(
                "fixture downloads are unsupported".into(),
            ))
        }
    }

    impl Channel for RecordingChannel {
        fn info(&self) -> ChannelInfo {
            ChannelInfo {
                id: self.id.into(),
                display_name: self.id.into(),
                connected: false,
                degraded: false,
                can_send_text: self.can_send_text,
                can_send_file: false,
                can_download: false,
                readiness: None,
            }
        }
    }

    fn send_fixture(channel: &str, conversation_id: &str) -> Command {
        Command::SendMessage {
            channel: channel.into(),
            conversation_id: conversation_id.into(),
            body_base64: Zeroizing::new(STANDARD.encode("fixture-body-canary")),
            file_name: None,
            reply_to: None,
            email: None,
            desktop_target_label: None,
        }
    }

    fn send_fixture_with_label(channel: &str, conversation_id: &str, label: &str) -> Command {
        Command::SendMessage {
            channel: channel.into(),
            conversation_id: conversation_id.into(),
            body_base64: Zeroizing::new(STANDARD.encode("fixture-body-canary")),
            file_name: None,
            reply_to: None,
            email: None,
            desktop_target_label: Some(label.into()),
        }
    }

    #[tokio::test]
    async fn non_wechat_send_ignores_the_desktop_target_label() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let channel = RecordingChannel::new("feishu");
        let daemon = start(
            paths.clone(),
            ServerConfig {
                policy: Policy {
                    allow_send: true,
                    allowed_channels: vec!["feishu".into()],
                    ..Policy::default()
                },
                ..ServerConfig::default()
            },
            vec![channel.clone() as Arc<dyn Channel>],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);

        let command = send_fixture_with_label("feishu", "oc_any", "must-be-ignored");
        let ResponseBody::Sent { sent } = client.request(command).await.unwrap() else {
            panic!("expected a sent response");
        };
        assert_eq!(sent.channel, "feishu");
        assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(channel.recorded_targets(), vec!["oc_any".to_owned()]);
        daemon.shutdown().await.unwrap();
    }

    fn prepare_line_fixture(conversation_id: &str, body: &str) -> Command {
        Command::PrepareLineSend {
            conversation_id: conversation_id.into(),
            body_base64: Zeroizing::new(STANDARD.encode(body)),
        }
    }

    async fn prepare_and_get_line_pending(
        client: &crate::IpcClient,
        conversation_id: &str,
        body: &str,
    ) -> crate::confirmation::LineSendPending {
        let prepared = client
            .request(prepare_line_fixture(conversation_id, body))
            .await
            .unwrap();
        let ResponseBody::LineSendPrepared { prepared } = prepared else {
            panic!("expected metadata-only LINE preparation");
        };
        let encoded = serde_json::to_string(&prepared).unwrap();
        assert!(!encoded.contains("body"));
        assert!(!encoded.contains(body));
        let ResponseBody::LineSendPending { pending } = client
            .request(Command::GetLineSendPending {
                operation_id: prepared.operation_id,
            })
            .await
            .unwrap()
        else {
            panic!("expected owner pending LINE operation");
        };
        pending
    }

    async fn raw_request(paths: &EmoPaths, command: Command) -> ResponseBody {
        let token = std::fs::read_to_string(paths.token()).unwrap();
        let mut stream = UnixStream::connect(paths.socket()).await.unwrap();
        let request = Request {
            protocol: emo_core::PROTOCOL_VERSION,
            token: Zeroizing::new(token.trim().to_owned()),
            id: 99,
            command,
        };
        let mut encoded = serde_json::to_vec(&request).unwrap();
        encoded.push(b'\n');
        stream.write_all(&encoded).await.unwrap();
        stream.flush().await.unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).await.unwrap();
        serde_json::from_str::<Response>(&line).unwrap().body
    }

    #[derive(Default)]
    struct LinePushMockCounts {
        accepted_connections: AtomicUsize,
        post_requests: AtomicUsize,
    }

    async fn line_push_mock() -> (String, Arc<LinePushMockCounts>, JoinHandle<()>) {
        line_push_mock_with_response("200 OK", r#"{"sentMessages":[{"id":"42"}]}"#).await
    }

    async fn line_push_mock_with_response(
        status: &'static str,
        response_body: &'static str,
    ) -> (String, Arc<LinePushMockCounts>, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let counts = Arc::new(LinePushMockCounts::default());
        let server_counts = Arc::clone(&counts);
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                server_counts
                    .accepted_connections
                    .fetch_add(1, AtomicOrdering::SeqCst);
                let mut request_line = String::new();
                let mut content_length = None;
                {
                    let mut reader = BufReader::new(&mut stream);
                    reader.read_line(&mut request_line).await.unwrap();
                    assert!(!request_line.is_empty());
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).await.unwrap();
                        assert!(
                            !header.is_empty(),
                            "mock request headers ended unexpectedly"
                        );
                        if header == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            content_length = Some(value.trim().parse::<usize>().unwrap());
                        }
                    }
                    let content_length = content_length.expect("LINE push supplies content-length");
                    assert!(content_length <= 64 * 1024);
                    let mut body = zeroize::Zeroizing::new(vec![0_u8; content_length]);
                    reader.read_exact(body.as_mut_slice()).await.unwrap();
                }
                if request_line.starts_with("POST ") {
                    server_counts
                        .post_requests
                        .fetch_add(1, AtomicOrdering::SeqCst);
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.flush().await.unwrap();
            }
        });
        (base_url, counts, server)
    }

    fn owner_key() -> SecretBytes {
        SecretBytes::from_text("0123456789abcdef0123456789abcdef")
    }

    fn granted_line_config() -> ServerConfig {
        ServerConfig {
            policy: Policy {
                // The owner granted this exact channel and conversation, so
                // sending is enabled for this fixture.
                allow_send: true,
                allowed_channels: vec!["line".into()],
                allowed_conversations: vec!["user:U123".into()],
                rate: RateBudget {
                    per_minute: 1,
                    per_hour: 1,
                },
                ..Policy::default()
            },
            line_send_confirmation_key: Some(owner_key()),
            ..ServerConfig::default()
        }
    }

    fn line_and_feishu_config() -> ServerConfig {
        ServerConfig {
            policy: Policy {
                // The owner granted these exact channels and conversations, so
                // sending is enabled for this fixture.
                allow_send: true,
                allowed_channels: vec!["line".into(), "feishu".into()],
                allowed_conversations: vec!["user:U123".into(), "oc_any".into()],
                rate: RateBudget {
                    per_minute: 1,
                    per_hour: 1,
                },
                ..Policy::default()
            },
            line_send_confirmation_key: Some(owner_key()),
            ..ServerConfig::default()
        }
    }

    fn shared_for_test(
        paths: &EmoPaths,
        config: ServerConfig,
        channels: Vec<Arc<dyn Channel>>,
    ) -> Shared {
        let ServerConfig {
            ring,
            policy,
            webhook: WebhookConfig { registry, .. },
            line_send_confirmation_key,
            line_send_confirmation_ttl_ms,
            whatsapp_contacts,
            ..
        } = config;
        paths.prepare().unwrap();
        let channel_map = channels
            .into_iter()
            .map(|channel| (channel.id().to_owned(), channel))
            .collect();
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        Shared {
            token: Zeroizing::new("fixture-capability".into()),
            ring: Mutex::new(BoundedRing::new(ring)),
            subscribers: Mutex::new(Vec::new()),
            next_subscriber_id: AtomicU64::new(1),
            waiters: Arc::new(Mutex::new(WaiterRegistry::default())),
            cancel_events: watch::channel(0).0,
            message_events: watch::channel(0).0,
            channels: RwLock::new(channel_map),
            webhooks: registry,
            webhook_listener_ready: AtomicBool::new(false),
            whatsapp_contacts,
            policy,
            line_send_confirmation_key,
            line_send_confirmation_ttl_ms,
            line_sends: LineSendRegistry::default(),
            budget: Mutex::new(BudgetTracker::default()),
            email_send_lock: tokio::sync::Mutex::new(()),
            store: Arc::new(tokio::sync::Mutex::new(
                FactStore::open(paths.database()).unwrap(),
            )),
            collab: Mutex::new(crate::collab::SessionAuthority::new()),
            collab_credentials: std::path::PathBuf::from("collab"),
            started_unix_ms: 1,
            shutdown: Mutex::new(Some(shutdown_tx)),
        }
    }

    async fn dispatch_fixture(shared: &Arc<Shared>, id: u64, command: Command) -> ResponseBody {
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (out_tx, _out_rx) = mpsc::channel::<Response>(1);
        let outcome = dispatch(
            Arc::clone(shared),
            Request {
                protocol: emo_core::PROTOCOL_VERSION,
                token: Zeroizing::new(shared.token.to_string()),
                id,
                command,
            },
            shutdown_rx,
            out_tx,
        )
        .await;
        outcome
            .response
            .expect("the fixture dispatch must produce a response")
            .body
    }

    fn assert_policy_denial_is_redacted(error: EmoError) {
        let message = error.to_string();
        assert!(message.contains("not permitted"), "{message}");
        assert!(!message.contains("fixture-body-canary"), "{message}");
    }

    #[test]
    fn line_error_codes_distinguish_prepare_and_confirm_failures() {
        assert_eq!(
            line_prepare_error_code(&EmoError::NotPermitted),
            "not_permitted"
        );
        assert_eq!(
            line_prepare_error_code(&EmoError::InvalidInput("fixture".into())),
            "invalid_input"
        );
        assert_eq!(
            line_prepare_error_code(&EmoError::Unavailable),
            "daemon_unavailable"
        );
        assert_eq!(
            line_confirm_error_code(&EmoError::NotPermitted),
            "line_confirmation_rejected"
        );
        assert_eq!(
            line_confirm_error_code(&EmoError::ChannelAuthorizationRevoked),
            "channel_authorization_revoked"
        );
        assert_eq!(
            line_confirm_error_code(&EmoError::BudgetExceeded { scope: "minute" }),
            "budget_exceeded"
        );
        assert_eq!(
            line_confirm_error_code(&EmoError::ChannelUnavailable),
            "channel_unavailable"
        );
        assert_eq!(
            line_confirm_error_code(&EmoError::InvalidInput("fixture".into())),
            "invalid_input"
        );
        assert_eq!(
            line_confirm_error_code(&EmoError::DeliveryOutcomeUnknown),
            "delivery_outcome_unknown"
        );
    }

    #[tokio::test]
    async fn line_post_approval_grant_revocation_is_distinct_single_use_and_does_not_consume_budget()
     {
        for revoked_grant in ["channel", "destination"] {
            let temp = tempfile::tempdir().unwrap();
            let paths = EmoPaths::from_home(temp.path().join("emo"));
            let line = RecordingChannel::new("line");
            let feishu = RecordingChannel::new("feishu");
            let mut shared = Arc::new(shared_for_test(
                &paths,
                line_and_feishu_config(),
                vec![
                    line.clone() as Arc<dyn Channel>,
                    feishu.clone() as Arc<dyn Channel>,
                ],
            ));
            let body = "revoked-grant-body-canary";
            let prepared =
                prepare_line_send(&shared, "user:U123".into(), &STANDARD.encode(body)).unwrap();
            assert!(shared.policy.permits_explicit_grant("line", "user:U123"));
            let pending = shared.line_sends.get(&prepared.operation_id).unwrap();
            let proof = crate::confirmation::line_send_confirmation_proof(
                owner_key().as_bytes(),
                &pending.operation_id,
                &pending.operation_digest,
            )
            .unwrap();

            match revoked_grant {
                "channel" => Arc::get_mut(&mut shared)
                    .expect("the fixture shared state is uniquely owned")
                    .policy
                    .allowed_channels
                    .retain(|candidate| candidate != "line"),
                "destination" => Arc::get_mut(&mut shared)
                    .expect("the fixture shared state is uniquely owned")
                    .policy
                    .allowed_conversations
                    .retain(|candidate| candidate != "user:U123"),
                other => panic!("unexpected revoked grant: {other}"),
            }

            let ResponseBody::Error { code, message, .. } = dispatch_fixture(
                &shared,
                1,
                Command::ConfirmLineSend {
                    operation_id: pending.operation_id.clone(),
                    owner_confirmation: proof.clone(),
                },
            )
            .await
            else {
                panic!("expected post-approval authorization revocation");
            };
            assert_eq!(code, "channel_authorization_revoked");
            assert!(!message.contains(body));
            assert!(!message.contains(&pending.operation_id));
            assert!(!message.contains(&proof));
            assert_eq!(line.sends.load(AtomicOrdering::SeqCst), 0);

            let ResponseBody::Status { task_facts, .. } =
                dispatch_fixture(&shared, 2, Command::Status).await
            else {
                panic!("expected daemon status after authorization revocation");
            };
            assert_eq!(task_facts, 0);

            let ResponseBody::Error { code, .. } = dispatch_fixture(
                &shared,
                3,
                Command::ConfirmLineSend {
                    operation_id: pending.operation_id.clone(),
                    owner_confirmation: proof,
                },
            )
            .await
            else {
                panic!("expected the revoked approval to remain single-use");
            };
            assert_eq!(code, "line_confirmation_rejected");

            let ResponseBody::Error { code, .. } =
                dispatch_fixture(&shared, 4, prepare_line_fixture("user:U123", body)).await
            else {
                panic!("expected fresh preparation to observe the revoked grant");
            };
            assert_eq!(code, "not_permitted");
            assert_eq!(line.sends.load(AtomicOrdering::SeqCst), 0);

            // The authorization failure must leave the only budget slot
            // available for an unrelated, still-authorized send.
            let response = dispatch_fixture(&shared, 5, send_fixture("feishu", "oc_any")).await;
            assert!(matches!(response, ResponseBody::Sent { .. }));
            assert_eq!(feishu.sends.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(line.sends.load(AtomicOrdering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn line_requires_exact_grants_before_channel_execution() {
        // Every variant enables sending so the assertion isolates the
        // missing-grant rule instead of the global kill switch. The first
        // entry keeps the default, which denies outright.
        let policies = [
            Policy::default(),
            Policy {
                allow_send: true,
                allowed_channels: vec!["line".into()],
                ..Policy::default()
            },
            Policy {
                allow_send: true,
                allowed_conversations: vec!["user:U123".into()],
                ..Policy::default()
            },
            Policy {
                allow_send: true,
                allowed_channels: vec!["line".into()],
                allowed_conversations: vec!["user:U456".into()],
                ..Policy::default()
            },
            Policy {
                allow_send: true,
                allowed_channels: vec!["*".into()],
                allowed_conversations: vec!["*".into()],
                ..Policy::default()
            },
        ];

        for policy in policies {
            let temp = tempfile::tempdir().unwrap();
            let paths = EmoPaths::from_home(temp.path().join("emo"));
            let channel = RecordingChannel::new("line");
            let config = ServerConfig {
                policy,
                line_send_confirmation_key: Some(owner_key()),
                ..ServerConfig::default()
            };
            let daemon = start(
                paths.clone(),
                config,
                vec![channel.clone() as Arc<dyn Channel>],
            )
            .await
            .unwrap();
            let client = crate::IpcClient::new(&paths);
            let error = client
                .request(prepare_line_fixture("user:U123", "fixture-body-canary"))
                .await
                .unwrap_err();
            assert_policy_denial_is_redacted(error);
            assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 0);
            assert!(channel.targets.lock().unwrap().is_empty());
            daemon.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn unconfirmed_line_send_does_not_consume_budget_or_reach_adapter() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let line = RecordingChannel::new("line");
        let feishu = RecordingChannel::new("feishu");
        let config = ServerConfig {
            policy: Policy {
                // The owner granted these exact channels and conversations, so
                // sending is enabled for this fixture.
                allow_send: true,
                allowed_channels: vec!["line".into(), "feishu".into()],
                allowed_conversations: vec!["user:U123".into(), "oc_any".into()],
                rate: RateBudget {
                    per_minute: 1,
                    per_hour: 1,
                },
                ..Policy::default()
            },
            line_send_confirmation_key: Some(owner_key()),
            ..ServerConfig::default()
        };
        let daemon = start(
            paths.clone(),
            config,
            vec![
                line.clone() as Arc<dyn Channel>,
                feishu.clone() as Arc<dyn Channel>,
            ],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);

        let pending =
            prepare_and_get_line_pending(&client, "user:U123", "fixture-body-canary").await;
        assert_eq!(line.sends.load(AtomicOrdering::SeqCst), 0);

        let direct_error = client
            .request(send_fixture("line", "user:U123"))
            .await
            .unwrap_err();
        // The stable error code is the contract; the diagnostic prose is not.
        // A direct LINE send is refused as an invalid request: the daemon
        // only accepts an owner-confirmed preparation.
        assert!(matches!(direct_error, EmoError::InvalidInput(_)));
        let invalid_confirmation = client
            .request(Command::ConfirmLineSend {
                operation_id: pending.operation_id,
                owner_confirmation: "invalid-proof".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(invalid_confirmation, EmoError::Ipc(_)));
        assert_eq!(line.sends.load(AtomicOrdering::SeqCst), 0);

        // Preparation, direct-send rejection, and invalid confirmation must not
        // consume the only budget slot. A successful non-LINE send proves it.
        let response = client
            .request(send_fixture("feishu", "oc_any"))
            .await
            .unwrap();
        assert!(matches!(response, ResponseBody::Sent { .. }));
        assert_eq!(feishu.sends.load(AtomicOrdering::SeqCst), 1);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn line_post_approval_missing_channel_is_single_use_and_does_not_consume_budget() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let feishu = RecordingChannel::new("feishu");
        let daemon = start(
            paths.clone(),
            line_and_feishu_config(),
            vec![feishu.clone() as Arc<dyn Channel>],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);

        let pending =
            prepare_and_get_line_pending(&client, "user:U123", "missing-channel-body-canary").await;
        let proof = crate::confirmation::line_send_confirmation_proof(
            owner_key().as_bytes(),
            &pending.operation_id,
            &pending.operation_digest,
        )
        .unwrap();
        let error = client
            .request(Command::ConfirmLineSend {
                operation_id: pending.operation_id.clone(),
                owner_confirmation: proof.clone(),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::ChannelUnavailable));
        let ResponseBody::Error { code, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: pending.operation_id,
                owner_confirmation: proof,
            },
        )
        .await
        else {
            panic!("expected post-approval failure to consume the confirmation");
        };
        assert_eq!(code, "line_confirmation_rejected");

        // A fresh operation proves the raw IPC code is truthful as well.
        let pending =
            prepare_and_get_line_pending(&client, "user:U123", "missing-channel-body-canary").await;
        let proof = crate::confirmation::line_send_confirmation_proof(
            owner_key().as_bytes(),
            &pending.operation_id,
            &pending.operation_digest,
        )
        .unwrap();
        let ResponseBody::Error { code, message, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: pending.operation_id.clone(),
                owner_confirmation: proof.clone(),
            },
        )
        .await
        else {
            panic!("expected a truthful missing-channel failure");
        };
        assert_eq!(code, "channel_unavailable");
        assert!(!message.contains("missing-channel-body-canary"));
        let ResponseBody::Error { code, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: pending.operation_id,
                owner_confirmation: proof,
            },
        )
        .await
        else {
            panic!("expected post-approval failure to consume the confirmation");
        };
        assert_eq!(code, "line_confirmation_rejected");
        assert_eq!(feishu.sends.load(AtomicOrdering::SeqCst), 0);

        // The preflight failures must leave the only budget slot available.
        let response = client
            .request(send_fixture("feishu", "oc_any"))
            .await
            .unwrap();
        assert!(matches!(response, ResponseBody::Sent { .. }));
        assert_eq!(feishu.sends.load(AtomicOrdering::SeqCst), 1);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn line_post_approval_incapable_channel_is_single_use_and_does_not_consume_budget() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let line = RecordingChannel::without_text_capability("line");
        let feishu = RecordingChannel::new("feishu");
        let daemon = start(
            paths.clone(),
            line_and_feishu_config(),
            vec![
                line.clone() as Arc<dyn Channel>,
                feishu.clone() as Arc<dyn Channel>,
            ],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);

        let pending =
            prepare_and_get_line_pending(&client, "user:U123", "incapable-channel-body-canary")
                .await;
        let proof = crate::confirmation::line_send_confirmation_proof(
            owner_key().as_bytes(),
            &pending.operation_id.clone(),
            &pending.operation_digest,
        )
        .unwrap();
        let error = client
            .request(Command::ConfirmLineSend {
                operation_id: pending.operation_id.clone(),
                owner_confirmation: proof.clone(),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::ChannelUnavailable));
        assert_eq!(line.sends.load(AtomicOrdering::SeqCst), 0);

        let ResponseBody::Error { code, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: pending.operation_id,
                owner_confirmation: proof,
            },
        )
        .await
        else {
            panic!("expected incapable-channel failure to consume the confirmation");
        };
        assert_eq!(code, "line_confirmation_rejected");

        let response = client
            .request(send_fixture("feishu", "oc_any"))
            .await
            .unwrap();
        assert!(matches!(response, ResponseBody::Sent { .. }));
        assert_eq!(feishu.sends.load(AtomicOrdering::SeqCst), 1);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn invalid_text_content_does_not_consume_budget_or_reach_adapter() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let feishu = RecordingChannel::new("feishu");
        let config = ServerConfig {
            policy: Policy {
                // The owner granted this exact channel and conversation, so
                // sending is enabled for this fixture.
                allow_send: true,
                allowed_channels: vec!["feishu".into()],
                allowed_conversations: vec!["oc_any".into()],
                rate: RateBudget {
                    per_minute: 1,
                    per_hour: 1,
                },
                ..Policy::default()
            },
            ..ServerConfig::default()
        };
        let daemon = start(
            paths.clone(),
            config,
            vec![feishu.clone() as Arc<dyn Channel>],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);

        let error = client
            .request(Command::SendMessage {
                channel: "feishu".into(),
                conversation_id: "oc_any".into(),
                body_base64: Zeroizing::new(STANDARD.encode([0xff_u8])),
                file_name: None,
                reply_to: None,
                email: None,

                desktop_target_label: None,
            })
            .await
            .unwrap_err();
        // The stable error code is the contract; the diagnostic prose is not.
        // The daemon rejects the malformed body before the adapter runs, so
        // the rejection is an invalid input rather than a channel failure.
        assert!(matches!(error, EmoError::InvalidInput(_)));
        assert_eq!(feishu.sends.load(AtomicOrdering::SeqCst), 0);
        let ResponseBody::Status { task_facts, .. } =
            client.request(Command::Status).await.unwrap()
        else {
            panic!("expected daemon status");
        };
        assert_eq!(task_facts, 0);

        let response = client
            .request(send_fixture("feishu", "oc_any"))
            .await
            .unwrap();
        assert!(matches!(response, ResponseBody::Sent { .. }));
        assert_eq!(feishu.sends.load(AtomicOrdering::SeqCst), 1);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn confirmed_line_send_executes_exact_content_once_and_rejects_replay() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let channel = RecordingChannel::new("line");
        let daemon = start(
            paths.clone(),
            granted_line_config(),
            vec![channel.clone() as Arc<dyn Channel>],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);

        let pending =
            prepare_and_get_line_pending(&client, "user:U123", "fixture-body-canary").await;
        let key = owner_key();
        let proof = crate::confirmation::line_send_confirmation_proof(
            key.as_bytes(),
            &pending.operation_id,
            &pending.operation_digest,
        )
        .unwrap();
        let response = client
            .request(Command::ConfirmLineSend {
                operation_id: pending.operation_id.clone(),
                owner_confirmation: proof.clone(),
            })
            .await
            .unwrap();
        let ResponseBody::Sent { sent } = response else {
            panic!("confirmed LINE send did not execute");
        };
        assert_eq!(sent.channel, "line");
        assert_eq!(sent.conversation_id, "user:U123");
        assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(channel.recorded_targets(), vec!["user:U123".to_owned()]);
        assert_eq!(
            channel.recorded_body_hashes(),
            vec![emo_core::hash_bytes(b"fixture-body-canary")]
        );

        let replay = client
            .request(Command::ConfirmLineSend {
                operation_id: pending.operation_id,
                owner_confirmation: proof,
            })
            .await
            .unwrap_err();
        assert!(matches!(replay, EmoError::Ipc(_)));
        assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 1);

        let wrong_destination = client
            .request(prepare_line_fixture("user:U456", "fixture-body-canary"))
            .await
            .unwrap_err();
        assert_policy_denial_is_redacted(wrong_destination);
        assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 1);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn line_unknown_outcome_is_single_use_and_does_not_write_a_failed_fact() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let channel = RecordingChannel::with_unknown_outcome("line");
        let daemon = start(
            paths.clone(),
            granted_line_config(),
            vec![channel.clone() as Arc<dyn Channel>],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);

        let pending =
            prepare_and_get_line_pending(&client, "user:U123", "fixture-body-canary").await;
        let proof = crate::confirmation::line_send_confirmation_proof(
            owner_key().as_bytes(),
            &pending.operation_id,
            &pending.operation_digest,
        )
        .unwrap();
        let ResponseBody::Error { code, message, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: pending.operation_id.clone(),
                owner_confirmation: proof.clone(),
            },
        )
        .await
        else {
            panic!("expected an unknown LINE delivery outcome");
        };
        assert_eq!(code, "delivery_outcome_unknown");
        assert!(!message.contains("fixture-body-canary"));
        assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 1);

        let ResponseBody::Status { task_facts, .. } =
            client.request(Command::Status).await.unwrap()
        else {
            panic!("expected daemon status");
        };
        assert_eq!(task_facts, 0);

        let ResponseBody::Error { code, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: pending.operation_id,
                owner_confirmation: proof,
            },
        )
        .await
        else {
            panic!("expected replay rejection");
        };
        assert_eq!(code, "line_confirmation_rejected");
        assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 1);

        let second = prepare_and_get_line_pending(&client, "user:U123", "second-body-canary").await;
        let second_proof = crate::confirmation::line_send_confirmation_proof(
            owner_key().as_bytes(),
            &second.operation_id,
            &second.operation_digest,
        )
        .unwrap();
        let ResponseBody::Error { code, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: second.operation_id,
                owner_confirmation: second_proof,
            },
        )
        .await
        else {
            panic!("expected the consumed budget to reject a fresh confirmation");
        };
        assert_eq!(code, "budget_exceeded");
        assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 1);

        let ResponseBody::Status { task_facts, .. } =
            client.request(Command::Status).await.unwrap()
        else {
            panic!("expected daemon status");
        };
        assert_eq!(task_facts, 0);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn line_post_success_recording_failure_is_structured_and_never_resends() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let (base_url, counts, mock) = line_push_mock().await;
        let line_config =
            emo_channel_line::LineConfig::for_test("fixture-line-token", None).unwrap();
        let transport = Arc::new(emo_channel_line::HttpTransport::for_test(&base_url).unwrap());
        let channel =
            emo_channel_line::LineChannel::with_transport(line_config, transport).unwrap();
        let daemon = start(
            paths.clone(),
            granted_line_config(),
            vec![channel as Arc<dyn Channel>],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);

        let trigger = rusqlite::Connection::open(paths.database()).unwrap();
        trigger
            .execute_batch(
                "CREATE TRIGGER fail_outbound_sent
                 BEFORE INSERT ON task_facts
                 WHEN NEW.direction = 'outbound' AND NEW.status = 'sent'
                 BEGIN
                     SELECT RAISE(ABORT, 'fixture fact-store failure');
                 END;",
            )
            .unwrap();
        drop(trigger);

        let pending =
            prepare_and_get_line_pending(&client, "user:U123", "fixture-body-canary").await;
        let proof = crate::confirmation::line_send_confirmation_proof(
            owner_key().as_bytes(),
            &pending.operation_id,
            &pending.operation_digest,
        )
        .unwrap();
        let outcome = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: pending.operation_id.clone(),
                owner_confirmation: proof.clone(),
            },
        )
        .await;
        let wire = serde_json::to_value(&outcome).unwrap();
        assert_eq!(wire["kind"], "sent_but_recording_failed");
        assert!(!wire.to_string().contains("fixture-body-canary"));
        let ResponseBody::SentButRecordingFailed { sent } = outcome else {
            panic!("expected an explicit post-success recording failure");
        };
        assert_eq!(sent.channel, "line");
        assert_eq!(sent.conversation_id, "user:U123");
        assert_eq!(sent.message_id, "42");
        assert_eq!(sent.size, b"fixture-body-canary".len());
        assert!(sent.timestamp > 0);
        assert_eq!(counts.accepted_connections.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(counts.post_requests.load(AtomicOrdering::SeqCst), 1);

        let ResponseBody::Status { task_facts, .. } =
            client.request(Command::Status).await.unwrap()
        else {
            panic!("expected daemon status");
        };
        assert_eq!(task_facts, 0);

        let ResponseBody::Error { code, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: pending.operation_id,
                owner_confirmation: proof,
            },
        )
        .await
        else {
            panic!("expected consumed-confirmation replay rejection");
        };
        assert_eq!(code, "line_confirmation_rejected");

        let second = prepare_and_get_line_pending(&client, "user:U123", "second-body-canary").await;
        let second_proof = crate::confirmation::line_send_confirmation_proof(
            owner_key().as_bytes(),
            &second.operation_id,
            &second.operation_digest,
        )
        .unwrap();
        let ResponseBody::Error { code, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: second.operation_id,
                owner_confirmation: second_proof,
            },
        )
        .await
        else {
            panic!("expected the consumed budget to reject fresh reapproval");
        };
        assert_eq!(code, "budget_exceeded");
        assert_eq!(counts.accepted_connections.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(counts.post_requests.load(AtomicOrdering::SeqCst), 1);

        let ResponseBody::Status { task_facts, .. } =
            client.request(Command::Status).await.unwrap()
        else {
            panic!("expected daemon status");
        };
        assert_eq!(task_facts, 0);
        daemon.shutdown().await.unwrap();
        mock.abort();
    }

    /// The captured daemon log lines.
    ///
    /// The daemon's log capture is a **process-wide** global subscriber, so
    /// only one test may install it. Every test that asserts on a log line
    /// shares this one capture and clears it before its own run.
    static LOG_CAPTURE: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    #[derive(Clone, Copy)]
    struct CaptureWriter;

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            LOG_CAPTURE.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct CaptureMakeWriter;

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureMakeWriter {
        type Writer = CaptureWriter;

        fn make_writer(&'a self) -> Self::Writer {
            CaptureWriter
        }
    }

    /// The lock that serialises the tests that share the log capture.
    ///
    /// The capture is one process-wide buffer, so two tests that clear and
    /// read it must not overlap. It is an **async** mutex because the tests
    /// that hold it await inside the test body.
    static LOG_CAPTURE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Install the process-wide log capture, once.
    ///
    /// The level is always `INFO`, so both the `info!` and the `warn!` log
    /// sites are captured whichever test installs first.
    fn install_log_capture() {
        static INSTALL_CAPTURE: std::sync::Once = std::sync::Once::new();
        INSTALL_CAPTURE.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .without_time()
                .with_ansi(false)
                .with_writer(CaptureMakeWriter)
                .finish();
            tracing::subscriber::set_global_default(subscriber)
                .expect("install the daemon log capture subscriber");
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn post_success_recording_failure_redacts_mastodon_message_id() {
        let _capture_guard = LOG_CAPTURE_LOCK.lock().await;
        install_log_capture();
        LOG_CAPTURE.lock().unwrap().clear();

        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let channel = RecordingChannel::with_sent_message_id("mastodon", "mention:7:99");
        let daemon = start(
            paths.clone(),
            ServerConfig {
                // The owner enabled sending for this fixture; the assertion
                // below exercises the post-success recording failure, not the
                // send policy.
                policy: Policy {
                    allow_send: true,
                    ..Policy::default()
                },
                ..ServerConfig::default()
            },
            vec![channel.clone() as Arc<dyn Channel>],
        )
        .await
        .unwrap();
        let trigger = rusqlite::Connection::open(paths.database()).unwrap();
        trigger
            .execute_batch(
                "CREATE TRIGGER fail_outbound_sent
                 BEFORE INSERT ON task_facts
                 WHEN NEW.direction = 'outbound' AND NEW.status = 'sent'
                 BEGIN
                     SELECT RAISE(ABORT, 'fixture fact-store failure');
                 END;",
            )
            .unwrap();
        drop(trigger);

        let outcome = raw_request(&paths, send_fixture("mastodon", "mention:7")).await;
        let ResponseBody::SentButRecordingFailed { sent } = outcome else {
            panic!("expected an explicit post-success recording failure");
        };
        assert_eq!(sent.message_id, "mention:7:99");
        assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 1);
        daemon.shutdown().await.unwrap();

        let captured = String::from_utf8(LOG_CAPTURE.lock().unwrap().clone()).unwrap();
        let rendered = captured
            .lines()
            .filter(|line| {
                line.contains("channel=mastodon")
                    && line.contains("message sent but task fact recording failed")
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("message sent but task fact recording failed"));
        assert!(rendered.contains("message_id=<redacted>"));
        assert!(rendered.contains("conversation_id=<redacted>"));
        assert!(!rendered.contains("mention:7:99"));
        assert!(!rendered.contains("mention:7"));
        assert!(!rendered.contains("fixture-body-canary"));
    }

    /// The WeChat Customer Service outbound log must redact the per-person
    /// ref, exactly like the inbound log does.
    ///
    /// The ref is derived rather than raw, but it still identifies one person
    /// within the deployment. Both outbound log sites are covered: the `info!`
    /// line of a recorded send, and the `warn!` line of a send whose task fact
    /// could not be recorded. They are separate sites with separate
    /// `conversation_id` fields, so each needs its own assertion.
    #[tokio::test(flavor = "current_thread")]
    async fn the_outbound_log_redacts_the_wechat_kf_per_person_ref() {
        let _capture_guard = LOG_CAPTURE_LOCK.lock().await;
        install_log_capture();
        LOG_CAPTURE.lock().unwrap().clear();

        let per_person_ref =
            "opaque_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let channel = FakeApprovalChannel::with_channel("wechat-kf");

        // Case one: the send is recorded, so the `info!` line runs.
        {
            let shared =
                shared_for_store_and_channel(FactStore::open_in_memory().unwrap(), channel.clone());
            let request = Request {
                protocol: emo_core::PROTOCOL_VERSION,
                token: Zeroizing::new("synthetic-token".to_owned()),
                id: 11,
                command: Command::SendMessageConfirmed {
                    channel: "wechat-kf".into(),
                    conversation_id: per_person_ref.into(),
                    body_base64: Zeroizing::new(BASE64.encode(b"synthetic body")),
                    approval_id: "synthetic-approval".into(),
                    confirmation_code: "synthetic-code".into(),
                },
            };

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            drop(shutdown_tx);
            let (out_tx, _out_rx) = mpsc::channel(1);
            let outcome = dispatch(Arc::clone(&shared), request, shutdown_rx, out_tx).await;
            assert!(matches!(
                outcome.response.as_ref().map(|response| &response.body),
                Some(ResponseBody::Sent { .. })
            ));
            assert_eq!(channel.send_calls.load(AtomicOrdering::SeqCst), 1);
        }

        let captured = String::from_utf8(LOG_CAPTURE.lock().unwrap().clone()).unwrap();
        let rendered = captured
            .lines()
            .filter(|line| line.contains("channel=wechat-kf"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("sent outbound message after explicit confirmation"),
            "the outbound log line must be captured; captured {captured}"
        );
        assert!(
            rendered.contains("conversation_id=<redacted>"),
            "the outbound log must redact the per-person ref; captured {rendered}"
        );
        assert!(
            !rendered.contains(per_person_ref),
            "the outbound log must not carry the per-person ref; captured {rendered}"
        );

        // Case two: the recording fails, so the `warn!` line runs. It is a
        // second, separate log site with its own `conversation_id` field, so
        // it needs its own assertion.
        LOG_CAPTURE.lock().unwrap().clear();
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("facts.sqlite3");
        FactStore::open(&database).unwrap();
        let store = FactStore::open_read_only(&database).unwrap();
        let failing_channel = FakeApprovalChannel::with_channel("wechat-kf");
        let shared = shared_for_store_and_channel(store, failing_channel.clone());
        let trigger = rusqlite::Connection::open(&database).unwrap();
        trigger
            .execute_batch(
                "CREATE TRIGGER fail_outbound_sent
                 BEFORE INSERT ON task_facts
                 WHEN NEW.direction = 'outbound' AND NEW.status = 'sent'
                 BEGIN
                     SELECT RAISE(ABORT, 'fixture fact-store failure');
                 END;",
            )
            .unwrap();
        drop(trigger);

        let request = Request {
            protocol: emo_core::PROTOCOL_VERSION,
            token: Zeroizing::new("synthetic-token".to_owned()),
            id: 12,
            command: Command::SendMessageConfirmed {
                channel: "wechat-kf".into(),
                conversation_id: per_person_ref.into(),
                body_base64: Zeroizing::new(BASE64.encode(b"synthetic body")),
                approval_id: "synthetic-approval".into(),
                confirmation_code: "synthetic-code".into(),
            },
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        drop(shutdown_tx);
        let (out_tx, _out_rx) = mpsc::channel(1);
        let outcome = dispatch(Arc::clone(&shared), request, shutdown_rx, out_tx).await;
        assert!(matches!(
            outcome.response.as_ref().map(|response| &response.body),
            Some(ResponseBody::SentButRecordingFailed { .. })
        ));

        let captured = String::from_utf8(LOG_CAPTURE.lock().unwrap().clone()).unwrap();
        let rendered = captured
            .lines()
            .filter(|line| line.contains("channel=wechat-kf"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("task fact recording failed"),
            "the recording-failure log line must be captured; captured {captured}"
        );
        assert!(
            rendered.contains("conversation_id=<redacted>"),
            "the recording-failure log must redact the per-person ref; captured {rendered}"
        );
        assert!(
            !rendered.contains(per_person_ref),
            "the recording-failure log must not carry the per-person ref; captured {rendered}"
        );
    }

    #[tokio::test]
    async fn line_server_error_is_unknown_and_never_resends_or_writes_a_failed_fact() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let (base_url, counts, mock) =
            line_push_mock_with_response("500 Internal Server Error", "response-canary").await;
        let line_config =
            emo_channel_line::LineConfig::for_test("fixture-line-token", None).unwrap();
        let transport = Arc::new(emo_channel_line::HttpTransport::for_test(&base_url).unwrap());
        let channel =
            emo_channel_line::LineChannel::with_transport(line_config, transport).unwrap();
        let daemon = start(
            paths.clone(),
            granted_line_config(),
            vec![channel as Arc<dyn Channel>],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);

        let pending =
            prepare_and_get_line_pending(&client, "user:U123", "fixture-body-canary").await;
        let proof = crate::confirmation::line_send_confirmation_proof(
            owner_key().as_bytes(),
            &pending.operation_id,
            &pending.operation_digest,
        )
        .unwrap();
        let ResponseBody::Error { code, message, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: pending.operation_id.clone(),
                owner_confirmation: proof.clone(),
            },
        )
        .await
        else {
            panic!("expected an unknown LINE delivery outcome after HTTP 500");
        };
        assert_eq!(code, "delivery_outcome_unknown");
        assert!(!message.contains("fixture-body-canary"));
        assert!(!message.contains("response-canary"));
        assert_eq!(counts.accepted_connections.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(counts.post_requests.load(AtomicOrdering::SeqCst), 1);

        let ResponseBody::Status { task_facts, .. } =
            client.request(Command::Status).await.unwrap()
        else {
            panic!("expected daemon status");
        };
        assert_eq!(task_facts, 0);

        let ResponseBody::Error { code, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: pending.operation_id,
                owner_confirmation: proof,
            },
        )
        .await
        else {
            panic!("expected consumed-confirmation replay rejection");
        };
        assert_eq!(code, "line_confirmation_rejected");

        let second = prepare_and_get_line_pending(&client, "user:U123", "second-body-canary").await;
        let second_proof = crate::confirmation::line_send_confirmation_proof(
            owner_key().as_bytes(),
            &second.operation_id,
            &second.operation_digest,
        )
        .unwrap();
        let ResponseBody::Error { code, .. } = raw_request(
            &paths,
            Command::ConfirmLineSend {
                operation_id: second.operation_id,
                owner_confirmation: second_proof,
            },
        )
        .await
        else {
            panic!("expected the consumed budget to reject fresh reapproval");
        };
        assert_eq!(code, "budget_exceeded");
        assert_eq!(counts.accepted_connections.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(counts.post_requests.load(AtomicOrdering::SeqCst), 1);

        let ResponseBody::Status { task_facts, .. } =
            client.request(Command::Status).await.unwrap()
        else {
            panic!("expected daemon status");
        };
        assert_eq!(task_facts, 0);
        daemon.shutdown().await.unwrap();
        mock.abort();
    }

    #[tokio::test]
    async fn line_confirmation_cannot_authorize_another_operation_or_content() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let channel = RecordingChannel::new("line");
        let config = ServerConfig {
            policy: Policy {
                // The owner granted these exact channels and conversations, so
                // sending is enabled for this fixture.
                allow_send: true,
                allowed_channels: vec!["line".into()],
                allowed_conversations: vec!["user:U123".into(), "user:U456".into()],
                ..Policy::default()
            },
            line_send_confirmation_key: Some(owner_key()),
            ..ServerConfig::default()
        };
        let daemon = start(
            paths.clone(),
            config,
            vec![channel.clone() as Arc<dyn Channel>],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);
        let first = prepare_and_get_line_pending(&client, "user:U123", "first-body-canary").await;
        let second = prepare_and_get_line_pending(&client, "user:U456", "second-body-canary").await;
        let key = owner_key();
        let first_proof = crate::confirmation::line_send_confirmation_proof(
            key.as_bytes(),
            &first.operation_id,
            &first.operation_digest,
        )
        .unwrap();
        assert!(
            client
                .request(Command::ConfirmLineSend {
                    operation_id: second.operation_id.clone(),
                    owner_confirmation: first_proof.clone(),
                })
                .await
                .is_err()
        );
        let wrong_content_proof = crate::confirmation::line_send_confirmation_proof(
            key.as_bytes(),
            &first.operation_id,
            &second.operation_digest,
        )
        .unwrap();
        assert!(
            client
                .request(Command::ConfirmLineSend {
                    operation_id: first.operation_id.clone(),
                    owner_confirmation: wrong_content_proof,
                })
                .await
                .is_err()
        );
        assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 0);

        assert!(
            client
                .request(Command::ConfirmLineSend {
                    operation_id: first.operation_id,
                    owner_confirmation: first_proof,
                })
                .await
                .is_ok()
        );
        assert_eq!(channel.sends.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(channel.recorded_targets(), vec!["user:U123".to_owned()]);
        assert_eq!(
            channel.recorded_body_hashes(),
            vec![emo_core::hash_bytes(b"first-body-canary")]
        );
        daemon.shutdown().await.unwrap();
    }

    #[test]
    fn platform_identifiers_are_redacted_in_daemon_logs() {
        assert_eq!(log_message_id("mastodon", "mention:7:99"), "<redacted>");
        assert_eq!(log_conversation_id("mastodon", "mention:7"), "<redacted>");
        assert_eq!(log_conversation_id("messenger", "psid:7"), "<redacted>");
        assert_eq!(
            log_conversation_id("whatsapp", "phone:8613812345678"),
            "<redacted>"
        );
        assert_eq!(log_message_id("feishu", "om_7"), "om_7");
        assert_eq!(log_conversation_id("feishu", "oc_7"), "oc_7");
    }

    #[tokio::test]
    async fn rejected_inbound_delivery_is_acknowledged_only_after_redelivery_is_accepted() {
        struct ProbeChannel {
            events: Mutex<VecDeque<InboundMessage>>,
            polls: AtomicUsize,
            redelivery_waiting: Notify,
            release_redelivery: Notify,
            acknowledged: Mutex<Vec<String>>,
            acknowledgement_ready: Notify,
        }

        #[async_trait::async_trait]
        impl EventSource for ProbeChannel {
            fn id(&self) -> &str {
                "acceptance-probe"
            }

            async fn next_event(&self) -> Option<InboundMessage> {
                match self.polls.fetch_add(1, Ordering::SeqCst) {
                    0 => self.events.lock().unwrap().pop_front(),
                    1 => {
                        self.redelivery_waiting.notify_one();
                        self.release_redelivery.notified().await;
                        self.events.lock().unwrap().pop_front()
                    }
                    _ => None,
                }
            }

            fn acknowledge(&self, message_id: &str) {
                self.acknowledged
                    .lock()
                    .unwrap()
                    .push(message_id.to_owned());
                self.acknowledgement_ready.notify_one();
            }
        }

        #[async_trait::async_trait]
        impl ChannelSender for ProbeChannel {
            async fn send_text(
                &self,
                _conversation_id: &str,
                _text: &SecretBytes,
                _reply_to: Option<&str>,
            ) -> EmoResult<SentRef> {
                Err(EmoError::NotPermitted)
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

        #[async_trait::async_trait]
        impl Channel for ProbeChannel {
            fn info(&self) -> ChannelInfo {
                ChannelInfo {
                    id: self.id().into(),
                    display_name: "Acceptance probe".into(),
                    connected: true,
                    degraded: false,
                    can_send_text: false,
                    can_send_file: false,
                    can_download: false,
                    readiness: None,
                }
            }

            async fn connect(&self) -> EmoResult<()> {
                Ok(())
            }
        }

        let message = InboundMessage::new(
            Envelope::new(
                "acceptance-probe",
                "synthetic-conversation",
                "synthetic-message",
                "synthetic-sender",
                MessageKind::Text,
                2,
                None,
                Vec::new(),
            ),
            SecretBytes::from_text("xx"),
        );
        let channel = Arc::new(ProbeChannel {
            events: Mutex::new(VecDeque::from([message.clone(), message])),
            polls: AtomicUsize::new(0),
            redelivery_waiting: Notify::new(),
            release_redelivery: Notify::new(),
            acknowledged: Mutex::new(Vec::new()),
            acknowledgement_ready: Notify::new(),
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let shared = Arc::new(Shared {
            token: Zeroizing::new("synthetic-token".into()),
            ring: Mutex::new(BoundedRing::new(RingConfig {
                max_bytes: 1,
                ..ServerConfig::default().ring
            })),
            subscribers: Mutex::new(Vec::new()),
            next_subscriber_id: AtomicU64::new(1),
            waiters: Arc::new(Mutex::new(WaiterRegistry::default())),
            cancel_events: watch::channel(0).0,
            message_events: watch::channel(0).0,
            channels: RwLock::new(HashMap::new()),
            webhooks: WebhookRegistry::default(),
            webhook_listener_ready: AtomicBool::new(false),
            whatsapp_contacts: Arc::new(emo_channel_whatsapp::ContactRegistry::new()),
            policy: Policy::default(),
            line_send_confirmation_key: None,
            line_send_confirmation_ttl_ms: 0,
            line_sends: LineSendRegistry::default(),
            budget: Mutex::new(BudgetTracker::default()),
            email_send_lock: tokio::sync::Mutex::new(()),
            store: Arc::new(tokio::sync::Mutex::new(
                FactStore::open_in_memory().unwrap(),
            )),
            collab: Mutex::new(crate::collab::SessionAuthority::new()),
            collab_credentials: std::path::PathBuf::from("collab"),
            started_unix_ms: 0,
            shutdown: Mutex::new(Some(shutdown_tx.clone())),
        });
        let pump = tokio::spawn(spawn_channel_pump(
            channel.id().into(),
            channel.clone(),
            Arc::clone(&shared),
            shutdown_rx,
        ));

        // The first delivery is rejected by the ring's byte budget. The pump
        // asks for the next event only after that rejection has completed.
        tokio::time::timeout(
            Duration::from_secs(2),
            channel.redelivery_waiting.notified(),
        )
        .await
        .expect("the rejected event must be polled again");
        assert!(channel.acknowledged.lock().unwrap().is_empty());
        *shared.ring.lock().unwrap() = BoundedRing::new(ServerConfig::default().ring);
        channel.release_redelivery.notify_one();

        tokio::time::timeout(
            Duration::from_secs(2),
            channel.acknowledgement_ready.notified(),
        )
        .await
        .expect("accepted redelivery must be acknowledged");
        assert_eq!(
            channel.acknowledged.lock().unwrap().as_slice(),
            &["synthetic-message".to_owned()]
        );
        assert_eq!(shared.ring_stats().messages, 1);

        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), pump)
            .await
            .expect("channel pump must stop")
            .unwrap();
    }

    #[tokio::test]
    async fn ipc_accept_failure_closes_daemon_and_releases_home_lock() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let mut handle = start_with_accept_failure(
            paths.clone(),
            ServerConfig::default(),
            ChannelSource::Prebuilt(Vec::new()),
            true,
        )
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

    struct FakeApprovalChannel {
        channel: String,
        consumed: AtomicBool,
        send_calls: std::sync::atomic::AtomicUsize,
        validation_barrier: Arc<tokio::sync::Barrier>,
    }

    impl FakeApprovalChannel {
        fn new() -> Arc<Self> {
            Self::with_validation_barrier(1)
        }

        fn with_validation_barrier(parties: usize) -> Arc<Self> {
            Self::with_channel_and_validation_barrier("x", parties)
        }

        fn with_channel(channel: &str) -> Arc<Self> {
            Self::with_channel_and_validation_barrier(channel, 1)
        }

        fn with_channel_and_validation_barrier(channel: &str, parties: usize) -> Arc<Self> {
            Arc::new(Self {
                channel: channel.into(),
                consumed: AtomicBool::new(false),
                send_calls: std::sync::atomic::AtomicUsize::new(0),
                validation_barrier: Arc::new(tokio::sync::Barrier::new(parties)),
            })
        }

        fn validate_known_confirmation(
            &self,
            approval_id: &str,
            confirmation_code: &str,
        ) -> EmoResult<()> {
            if approval_id != "synthetic-approval"
                || confirmation_code != "synthetic-code"
                || self.consumed.load(Ordering::SeqCst)
            {
                return Err(EmoError::InvalidSendConfirmation);
            }
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl emo_core::EventSource for FakeApprovalChannel {
        fn id(&self) -> &str {
            &self.channel
        }

        async fn next_event(&self) -> Option<InboundMessage> {
            None
        }
    }

    #[async_trait::async_trait]
    impl emo_core::ChannelSender for FakeApprovalChannel {
        async fn send_text(
            &self,
            _conversation_id: &str,
            _text: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            Err(EmoError::SendConfirmationRequired)
        }

        async fn send_file(
            &self,
            _conversation_id: &str,
            _file_name: &str,
            _bytes: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            Err(EmoError::InvalidInput("files are unsupported".into()))
        }

        async fn download_file(
            &self,
            _attachment: &emo_core::AttachmentRef,
            _destination: &std::path::Path,
        ) -> EmoResult<u64> {
            Err(EmoError::InvalidInput("downloads are unsupported".into()))
        }
    }

    /// A channel that exposes the official WeChat iLink login surface, like
    /// the real adapter. It never reaches the network and never returns a
    /// credential.
    struct FakeLoginChannel {
        channel: String,
        login_starts: std::sync::atomic::AtomicUsize,
        login_statuses: std::sync::atomic::AtomicUsize,
    }

    impl FakeLoginChannel {
        fn new(channel: &str) -> Arc<Self> {
            Arc::new(Self {
                channel: channel.into(),
                login_starts: std::sync::atomic::AtomicUsize::new(0),
                login_statuses: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    #[async_trait::async_trait]
    impl emo_core::EventSource for FakeLoginChannel {
        fn id(&self) -> &str {
            &self.channel
        }

        async fn next_event(&self) -> Option<InboundMessage> {
            None
        }
    }

    #[async_trait::async_trait]
    impl emo_core::ChannelSender for FakeLoginChannel {
        async fn send_text(
            &self,
            _conversation_id: &str,
            _text: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            Err(EmoError::NotPermitted)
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
            _attachment: &emo_core::AttachmentRef,
            _destination: &std::path::Path,
        ) -> EmoResult<u64> {
            Err(EmoError::NotPermitted)
        }
    }

    #[async_trait::async_trait]
    impl emo_core::Channel for FakeLoginChannel {
        fn info(&self) -> emo_core::ChannelInfo {
            emo_core::ChannelInfo {
                id: self.channel.clone(),
                display_name: self.channel.clone(),
                connected: false,
                degraded: false,
                can_send_text: false,
                can_send_file: false,
                can_download: false,
                readiness: Some(emo_core::ChannelReadiness::MissingCredentials),
            }
        }

        fn login(&self) -> Option<&dyn emo_core::LoginChannel> {
            Some(self)
        }
    }

    #[async_trait::async_trait]
    impl emo_core::LoginChannel for FakeLoginChannel {
        async fn login_start(&self) -> EmoResult<emo_core::LoginStart> {
            self.login_starts.fetch_add(1, Ordering::SeqCst);
            Ok(emo_core::LoginStart {
                channel: self.channel.clone(),
                login_id: "synthetic-login".into(),
                qr_url: "https://fixture.invalid/qr".into(),
                expires_in_ms: Some(60_000),
            })
        }

        async fn login_status(
            &self,
            _login_id: &str,
            _verify_code: Option<&str>,
        ) -> EmoResult<emo_core::LoginStatusView> {
            self.login_statuses.fetch_add(1, Ordering::SeqCst);
            Ok(emo_core::LoginStatusView {
                channel: self.channel.clone(),
                login_id: "synthetic-login".into(),
                state: emo_core::LoginState::Waiting,
                needs_verify_code: false,
                message: "waiting for the owner to scan".into(),
            })
        }

        async fn logout(&self) -> EmoResult<()> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl emo_core::Channel for FakeApprovalChannel {
        fn info(&self) -> emo_core::ChannelInfo {
            emo_core::ChannelInfo {
                id: self.channel.clone(),
                display_name: self.channel.clone(),
                connected: true,
                degraded: false,
                can_send_text: true,
                can_send_file: false,
                can_download: false,
                readiness: Some(emo_core::ChannelReadiness::ImplementedButUnverified),
            }
        }

        fn send_approval(&self) -> Option<&dyn emo_core::SendApprovalChannel> {
            Some(self)
        }
    }

    #[async_trait::async_trait]
    impl emo_core::SendApprovalChannel for FakeApprovalChannel {
        async fn prepare_send(
            &self,
            conversation_id: &str,
            text: &SecretBytes,
        ) -> EmoResult<emo_core::SendPreview> {
            Ok(emo_core::SendPreview {
                channel: self.channel.clone(),
                conversation_id: conversation_id.into(),
                target_display: conversation_id.into(),
                body_size: text.len(),
                body_hash: text.hash(),
                approval_id: "synthetic-approval".into(),
                confirmation_code: "synthetic-code".into(),
                expires_unix_ms: now_unix_ms() + 120_000,
            })
        }

        async fn validate_send_confirmation(
            &self,
            _conversation_id: &str,
            _text: &SecretBytes,
            approval_id: &str,
            confirmation_code: &str,
        ) -> EmoResult<()> {
            self.validate_known_confirmation(approval_id, confirmation_code)?;
            self.validation_barrier.wait().await;
            Ok(())
        }

        async fn send_text_confirmed_with_admission<'a>(
            &self,
            conversation_id: &str,
            text: &SecretBytes,
            approval_id: &str,
            confirmation_code: &str,
            admit: Box<dyn FnOnce() -> EmoResult<()> + Send + 'a>,
        ) -> EmoResult<SentRef> {
            self.validate_known_confirmation(approval_id, confirmation_code)?;
            self.consumed
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .map_err(|_| EmoError::InvalidSendConfirmation)?;
            admit()?;
            self.send_calls.fetch_add(1, Ordering::SeqCst);
            Ok(SentRef {
                channel: self.channel.clone(),
                conversation_id: conversation_id.into(),
                message_id: "synthetic-send".into(),
                timestamp: now_unix_ms(),
                size: text.len(),
            })
        }

        async fn send_text_confirmed(
            &self,
            conversation_id: &str,
            text: &SecretBytes,
            approval_id: &str,
            confirmation_code: &str,
        ) -> EmoResult<SentRef> {
            self.send_text_confirmed_with_admission(
                conversation_id,
                text,
                approval_id,
                confirmation_code,
                Box::new(|| Ok(())),
            )
            .await
        }
    }

    fn shared_for_test_with_policy(
        store: FactStore,
        channel: Arc<dyn Channel>,
        policy: Policy,
    ) -> Arc<Shared> {
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let channel_id = channel.id().to_owned();
        Arc::new(Shared {
            token: Zeroizing::new("synthetic-token".into()),
            ring: Mutex::new(BoundedRing::new(RingConfig::default())),
            subscribers: Mutex::new(Vec::new()),
            next_subscriber_id: AtomicU64::new(1),
            waiters: Arc::new(Mutex::new(WaiterRegistry::default())),
            cancel_events: watch::channel(0).0,
            message_events: watch::channel(0).0,
            channels: RwLock::new(HashMap::from([(channel_id, channel)])),
            webhooks: WebhookRegistry::default(),
            webhook_listener_ready: AtomicBool::new(false),
            whatsapp_contacts: Arc::new(emo_channel_whatsapp::ContactRegistry::new()),
            policy,
            // No owner confirmation key: this fixture exercises the shared
            // approval path, never the LINE owner-confirmation path.
            line_send_confirmation_key: None,
            line_send_confirmation_ttl_ms: 5 * 60 * 1_000,
            line_sends: LineSendRegistry::default(),
            budget: Mutex::new(BudgetTracker::default()),
            email_send_lock: tokio::sync::Mutex::new(()),
            store: Arc::new(tokio::sync::Mutex::new(store)),
            collab: Mutex::new(crate::collab::SessionAuthority::new()),
            collab_credentials: std::path::PathBuf::from("collab"),
            started_unix_ms: 0,
            shutdown: Mutex::new(Some(shutdown_tx)),
        })
    }

    fn shared_for_store_and_channel(store: FactStore, channel: Arc<dyn Channel>) -> Arc<Shared> {
        // These fixtures exercise the confirmation and recording paths, not the
        // send policy. Sending is enabled explicitly so the assertions below
        // isolate the path under test instead of the global kill switch.
        shared_for_test_with_policy(
            store,
            channel,
            Policy {
                allow_send: true,
                ..Policy::default()
            },
        )
    }

    /// A shared fixture whose WhatsApp channel, webhook profile, and
    /// contact registry are wired together the way the production daemon
    /// wires them: one memory-only registry, one connection id, one
    /// phone-number id.
    fn shared_for_whatsapp(
        contacts: Arc<emo_channel_whatsapp::ContactRegistry>,
        transport: Arc<dyn emo_channel_whatsapp::WhatsAppTransport>,
    ) -> Arc<Shared> {
        shared_for_whatsapp_with_policy(contacts, transport, Policy::default())
    }

    /// The same fixture with an explicit policy, so a test can configure the
    /// owner's conversation allowlist.
    fn shared_for_whatsapp_with_policy(
        contacts: Arc<emo_channel_whatsapp::ContactRegistry>,
        transport: Arc<dyn emo_channel_whatsapp::WhatsAppTransport>,
        policy: Policy,
    ) -> Arc<Shared> {
        const CONNECTION: &str = "wa-main";
        const NUMBER_ID: &str = "106540352242922";
        let channel = emo_channel_whatsapp::WhatsAppChannel::with_contacts(
            emo_channel_whatsapp::WhatsAppConfig::new(
                "synthetic-token-canary",
                NUMBER_ID,
                emo_channel_whatsapp::DEFAULT_GRAPH_VERSION,
                vec!["phone:8613812345678".to_owned()],
                true,
            ),
            transport,
            Arc::clone(&contacts),
            CONNECTION.to_owned(),
        )
        .unwrap();
        let mut profile = emo_webhook::ConnectionProfile::new(
            CONNECTION,
            "whatsapp",
            "business_account",
            "cloud_api",
        );
        profile.enabled = true;
        profile.ingress.configured = true;
        profile.capabilities.verified = true;
        profile.capabilities.challenge = true;
        profile.capabilities.inbound_event = true;
        profile.platform_identity = Some(NUMBER_ID.to_owned());
        let webhooks = WebhookRegistry::from_profiles(vec![profile]).unwrap();

        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        Arc::new(Shared {
            token: Zeroizing::new("synthetic-token".into()),
            ring: Mutex::new(BoundedRing::new(RingConfig::default())),
            subscribers: Mutex::new(Vec::new()),
            next_subscriber_id: AtomicU64::new(1),
            waiters: Arc::new(Mutex::new(WaiterRegistry::default())),
            cancel_events: watch::channel(0).0,
            message_events: watch::channel(0).0,
            channels: RwLock::new(HashMap::from([(
                "whatsapp".to_owned(),
                channel as Arc<dyn Channel>,
            )])),
            webhooks: webhooks.clone(),
            webhook_listener_ready: AtomicBool::new(false),
            whatsapp_contacts: contacts,
            policy: Policy {
                allow_send: true,
                ..policy
            },
            line_send_confirmation_key: None,
            line_send_confirmation_ttl_ms: 5 * 60 * 1_000,
            line_sends: LineSendRegistry::default(),
            budget: Mutex::new(BudgetTracker::default()),
            email_send_lock: tokio::sync::Mutex::new(()),
            store: Arc::new(tokio::sync::Mutex::new(
                FactStore::open_in_memory().unwrap(),
            )),
            collab: Mutex::new(crate::collab::SessionAuthority::new()),
            collab_credentials: std::path::PathBuf::from("collab"),
            started_unix_ms: 0,
            shutdown: Mutex::new(Some(shutdown_tx)),
        })
    }

    /// A transport stand-in that records the destination the adapter actually
    /// sent to, without any network I/O.
    #[derive(Default)]
    struct RecordingWhatsAppTransport {
        sends: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl emo_channel_whatsapp::WhatsAppTransport for RecordingWhatsAppTransport {
        async fn send_text(
            &self,
            _phone_number_id: &str,
            _graph_version: &str,
            to: &str,
            _text: &str,
        ) -> Result<String, emo_channel_whatsapp::TransportError> {
            self.sends.lock().unwrap().push(to.to_owned());
            Ok("wamid.SYNTHETIC_CHANNEL_ID".to_owned())
        }
    }

    #[tokio::test]
    async fn a_whatsapp_contact_is_addressed_by_reference_and_reaches_the_canonical_number() {
        const CONTACT_REF: &str = "opaque_contact_canary";
        let contacts = Arc::new(emo_channel_whatsapp::ContactRegistry::new());
        let transport = Arc::new(RecordingWhatsAppTransport::default());
        let shared = shared_for_whatsapp(Arc::clone(&contacts), transport.clone());
        // The contact learned to write. The registry is memory-only, so this
        // is exactly what the daemon holds.
        contacts
            .remember(
                "wa-main",
                "106540352242922",
                CONTACT_REF,
                "phone:8613812345678",
                now_unix_ms(),
            )
            .unwrap();

        let body = BASE64.encode(b"synthetic fixture body");
        // The AI addresses the person by the opaque reference it saw on the
        // inbound envelope. It never handles a phone number.
        let preview = prepare_send(&shared, "whatsapp", CONTACT_REF, &body)
            .await
            .unwrap();
        assert_eq!(preview.channel, "whatsapp");
        assert_eq!(preview.conversation_id, CONTACT_REF);
        assert_eq!(preview.target_display, CONTACT_REF);
        assert!(!preview.target_display.contains("8613812345678"));
        assert_eq!(preview.body_size, b"synthetic fixture body".len());
        let approval_id = preview.approval_id.clone();
        let confirmation_code = preview.confirmation_code.as_str().to_owned();

        // The confirmed send reaches the canonical phone number that the
        // reference resolved to, and the transport saw the real destination.
        let outcome = send_message_confirmed(
            &shared,
            "whatsapp",
            CONTACT_REF,
            &body,
            &approval_id,
            &confirmation_code,
        )
        .await
        .unwrap();
        let ConfirmedSendOutcome::Recorded(sent) = outcome else {
            panic!("the confirmed send must be recorded");
        };
        assert_eq!(sent.channel, "whatsapp");
        // The sent reference names the contact by reference, so the phone
        // number never reaches the task fact or the outbound log.
        assert_eq!(sent.conversation_id, CONTACT_REF);
        assert!(!sent.conversation_id.contains("8613812345678"));
        assert_eq!(
            transport.sends.lock().unwrap().as_slice(),
            ["8613812345678".to_owned()]
        );
    }

    /// Regression: the three WhatsApp send legs must judge the owner's
    /// conversation allowlist the same way.
    ///
    /// A WhatsApp destination is an opaque contact reference, but the owner's
    /// allowlist names canonical targets. If one leg judged the raw reference
    /// and another judged the resolved target, configuring
    /// `EMO_ALLOWED_CONVERSATIONS` for any other channel would silently
    /// refuse every WhatsApp send on that leg only.
    #[tokio::test]
    async fn every_whatsapp_send_leg_judges_the_resolved_target() {
        const CONTACT_REF: &str = "opaque_contact_canary";
        let contacts = Arc::new(emo_channel_whatsapp::ContactRegistry::new());
        let transport = Arc::new(RecordingWhatsAppTransport::default());
        // The owner allowlists the canonical target, exactly as the
        // WhatsApp adapter's own recipient allowlist does.
        let shared = shared_for_whatsapp_with_policy(
            Arc::clone(&contacts),
            transport.clone(),
            Policy {
                allow_send: true,
                allowed_conversations: vec!["phone:8613812345678".to_owned()],
                ..Policy::default()
            },
        );
        contacts
            .remember(
                "wa-main",
                "106540352242922",
                CONTACT_REF,
                "phone:8613812345678",
                now_unix_ms(),
            )
            .unwrap();
        let body = BASE64.encode(b"synthetic fixture body");

        // Leg 1: prepare.
        let preview = prepare_send(&shared, "whatsapp", CONTACT_REF, &body)
            .await
            .expect("an allowlisted resolved target must be preparable");
        // Leg 2: the confirmed send.
        let outcome = send_message_confirmed(
            &shared,
            "whatsapp",
            CONTACT_REF,
            &body,
            &preview.approval_id,
            preview.confirmation_code.as_str(),
        )
        .await;
        assert!(
            matches!(outcome, Ok(ConfirmedSendOutcome::Recorded(_))),
            "the confirmed send must agree with the preparation"
        );
        // Leg 3: the direct send. It refuses at the adapter, because every
        // WhatsApp send needs an approval — but it must NOT refuse with
        // `NotPermitted`, which is what a mismatched allowlist judgement
        // would produce.
        let direct = send_message(
            &shared,
            "whatsapp",
            CONTACT_REF,
            Zeroizing::new(body.clone()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            !matches!(direct, EmoError::NotPermitted),
            "the direct leg judged the raw reference, not the resolved target: {direct:?}"
        );
        assert!(matches!(direct, EmoError::SendConfirmationRequired));
    }

    /// Regression: a WhatsApp send to a target the owner did not allowlist is
    /// refused on every leg.
    #[tokio::test]
    async fn every_whatsapp_send_leg_refuses_an_unlisted_target() {
        const CONTACT_REF: &str = "opaque_contact_other";
        let contacts = Arc::new(emo_channel_whatsapp::ContactRegistry::new());
        let transport = Arc::new(RecordingWhatsAppTransport::default());
        let shared = shared_for_whatsapp_with_policy(
            Arc::clone(&contacts),
            transport.clone(),
            Policy {
                allow_send: true,
                allowed_conversations: vec!["phone:8613800000000".to_owned()],
                ..Policy::default()
            },
        );
        contacts
            .remember(
                "wa-main",
                "106540352242922",
                CONTACT_REF,
                "phone:8613812345679",
                now_unix_ms(),
            )
            .unwrap();
        let body = BASE64.encode(b"synthetic fixture body");

        let error = prepare_send(&shared, "whatsapp", CONTACT_REF, &body)
            .await
            .unwrap_err();
        assert!(
            matches!(error, EmoError::NotPermitted),
            "an unlisted target must be refused: {error:?}"
        );
        let direct = send_message(
            &shared,
            "whatsapp",
            CONTACT_REF,
            Zeroizing::new(body.clone()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(direct, EmoError::NotPermitted),
            "every leg must refuse an unlisted target: {direct:?}"
        );
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_whatsapp_send_without_a_learned_contact_fails_closed() {
        const CONTACT_REF: &str = "opaque_contact_unknown";
        let contacts = Arc::new(emo_channel_whatsapp::ContactRegistry::new());
        let transport = Arc::new(RecordingWhatsAppTransport::default());
        let shared = shared_for_whatsapp(Arc::clone(&contacts), transport.clone());
        let body = BASE64.encode(b"synthetic fixture body");

        // An unknown reference is never sendable: it must not even reach the
        // preparation step.
        let error = prepare_send(&shared, "whatsapp", CONTACT_REF, &body)
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::Channel(_)));
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_whatsapp_send_outside_the_customer_service_window_fails_closed() {
        const CONTACT_REF: &str = "opaque_contact_stale";
        let contacts = Arc::new(emo_channel_whatsapp::ContactRegistry::new());
        let transport = Arc::new(RecordingWhatsAppTransport::default());
        let shared = shared_for_whatsapp(Arc::clone(&contacts), transport.clone());
        // The inbound happened longer ago than Meta's 24-hour window.
        contacts
            .remember(
                "wa-main",
                "106540352242922",
                CONTACT_REF,
                "phone:8613812345678",
                now_unix_ms() - emo_channel_whatsapp::CUSTOMER_SERVICE_WINDOW_MS - 1_000,
            )
            .unwrap();
        let body = BASE64.encode(b"synthetic fixture body");

        let error = prepare_send(&shared, "whatsapp", CONTACT_REF, &body)
            .await
            .unwrap_err();
        let EmoError::Channel(message) = error else {
            panic!("a closed window must fail closed with a channel error");
        };
        assert!(message.contains("customer-service window"), "{message}");
        assert!(message.contains("template"), "{message}");
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_whatsapp_approval_is_single_use_and_bound_to_its_body_hash() {
        const CONTACT_REF: &str = "opaque_contact_canary";
        let contacts = Arc::new(emo_channel_whatsapp::ContactRegistry::new());
        let transport = Arc::new(RecordingWhatsAppTransport::default());
        let shared = shared_for_whatsapp(Arc::clone(&contacts), transport.clone());
        contacts
            .remember(
                "wa-main",
                "106540352242922",
                CONTACT_REF,
                "phone:8613812345678",
                now_unix_ms(),
            )
            .unwrap();
        let body = BASE64.encode(b"synthetic fixture body");
        let preview = prepare_send(&shared, "whatsapp", CONTACT_REF, &body)
            .await
            .unwrap();
        let approval_id = preview.approval_id.clone();
        let confirmation_code = preview.confirmation_code.as_str().to_owned();

        // A different body under the same approval is refused.
        let other_body = BASE64.encode(b"a different synthetic body");
        let error = send_message_confirmed(
            &shared,
            "whatsapp",
            CONTACT_REF,
            &other_body,
            &approval_id,
            &confirmation_code,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, EmoError::InvalidSendConfirmation));
        assert!(transport.sends.lock().unwrap().is_empty());

        // The approved body sends once.
        send_message_confirmed(
            &shared,
            "whatsapp",
            CONTACT_REF,
            &body,
            &approval_id,
            &confirmation_code,
        )
        .await
        .unwrap();
        assert_eq!(transport.sends.lock().unwrap().len(), 1);

        // A replay of the same approval cannot send again.
        let replay = send_message_confirmed(
            &shared,
            "whatsapp",
            CONTACT_REF,
            &body,
            &approval_id,
            &confirmation_code,
        )
        .await
        .unwrap_err();
        assert!(matches!(replay, EmoError::InvalidSendConfirmation));
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn direct_send_to_a_confirmation_channel_fails_closed_without_sending() {
        let channel = FakeApprovalChannel::new();
        let shared =
            shared_for_store_and_channel(FactStore::open_in_memory().unwrap(), channel.clone());
        let body = BASE64.encode(b"synthetic body");

        let error = send_message(
            &shared,
            "x",
            "user:42",
            Zeroizing::new(body.clone()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, EmoError::SendConfirmationRequired));
        assert_eq!(channel.send_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn wechat_login_dispatch_works_without_send_permission() {
        // The documented setup is `EMO_WECHAT_ILINK=1` only. The default
        // policy denies sending, and a login is not a send, so the login must
        // still be reachable.
        let channel = FakeLoginChannel::new("wechat");
        let shared = shared_for_test_with_policy(
            FactStore::open_in_memory().unwrap(),
            channel.clone(),
            Policy {
                // A tight window makes the budget charge observable.
                rate: emo_core::RateBudget {
                    per_minute: 1,
                    per_hour: 1,
                },
                ..Policy::default()
            },
        );
        assert!(!shared.policy.permits_channel("wechat"));

        let request = Request {
            protocol: emo_core::PROTOCOL_VERSION,
            token: Zeroizing::new("synthetic-token".to_owned()),
            id: 21,
            command: Command::WechatLoginStart,
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        drop(shutdown_tx);
        let (out_tx, _out_rx) = mpsc::channel(1);
        let outcome = dispatch(Arc::clone(&shared), request, shutdown_rx, out_tx).await;
        match outcome.response.as_ref().map(|response| &response.body) {
            Some(ResponseBody::LoginStarted { start }) => {
                assert_eq!(start.channel, "wechat");
                assert_eq!(start.login_id, "synthetic-login");
            }
            other => panic!("expected a login start response, got {other:?}"),
        }
        assert_eq!(channel.login_starts.load(Ordering::SeqCst), 1);

        // A status poll is reachable too, and it is charged to the budget.
        let request = Request {
            protocol: emo_core::PROTOCOL_VERSION,
            token: Zeroizing::new("synthetic-token".to_owned()),
            id: 22,
            command: Command::WechatLoginStatus {
                login_id: "synthetic-login".into(),
                verify_code: None,
            },
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        drop(shutdown_tx);
        let (out_tx, _out_rx) = mpsc::channel(1);
        let outcome = dispatch(Arc::clone(&shared), request, shutdown_rx, out_tx).await;
        assert!(matches!(
            outcome.response.as_ref().map(|response| &response.body),
            Some(ResponseBody::LoginStatus { .. })
        ));
        assert_eq!(channel.login_statuses.load(Ordering::SeqCst), 1);
        // The budget tracker recorded exactly one login poll, so a second
        // charge inside the same window is refused.
        let exhausted = shared
            .budget
            .lock()
            .unwrap()
            .check_and_record(shared.policy.rate, now_unix_ms());
        assert!(
            matches!(exhausted, Err(EmoError::BudgetExceeded { .. })),
            "the login poll must have been charged to the budget"
        );

        // A second status poll inside the same window is refused before it
        // reaches the channel.
        let request = Request {
            protocol: emo_core::PROTOCOL_VERSION,
            token: Zeroizing::new("synthetic-token".to_owned()),
            id: 24,
            command: Command::WechatLoginStatus {
                login_id: "synthetic-login".into(),
                verify_code: None,
            },
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        drop(shutdown_tx);
        let (out_tx, _out_rx) = mpsc::channel(1);
        let outcome = dispatch(Arc::clone(&shared), request, shutdown_rx, out_tx).await;
        match outcome.response.as_ref().map(|response| &response.body) {
            Some(ResponseBody::Error { code, .. }) => assert_eq!(code, "budget_exceeded"),
            other => panic!("expected a budget error, got {other:?}"),
        }
        assert_eq!(channel.login_statuses.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn wechat_login_dispatch_is_denied_without_the_channel() {
        // No WeChat channel is loaded: the login surface must not exist.
        let channel = FakeLoginChannel::new("x");
        let shared = shared_for_test_with_policy(
            FactStore::open_in_memory().unwrap(),
            channel.clone(),
            Policy::default(),
        );
        let request = Request {
            protocol: emo_core::PROTOCOL_VERSION,
            token: Zeroizing::new("synthetic-token".to_owned()),
            id: 23,
            command: Command::WechatLoginStart,
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        drop(shutdown_tx);
        let (out_tx, _out_rx) = mpsc::channel(1);
        let outcome = dispatch(Arc::clone(&shared), request, shutdown_rx, out_tx).await;
        match outcome.response.as_ref().map(|response| &response.body) {
            Some(ResponseBody::Error { code, .. }) => assert_eq!(code, "login_unavailable"),
            other => panic!("expected a login unavailable response, got {other:?}"),
        }
        assert_eq!(channel.login_starts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn prepare_send_dispatch_returns_typed_pending_without_sending() {
        let channel = FakeApprovalChannel::new();
        let shared =
            shared_for_store_and_channel(FactStore::open_in_memory().unwrap(), channel.clone());
        let request = Request {
            protocol: emo_core::PROTOCOL_VERSION,
            token: Zeroizing::new("synthetic-token".to_owned()),
            id: 7,
            command: Command::PrepareSend {
                channel: "x".into(),
                conversation_id: "user:42".into(),
                body_base64: Zeroizing::new(BASE64.encode(b"synthetic body")),
            },
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        drop(shutdown_tx);
        let (out_tx, _out_rx) = mpsc::channel(1);
        let outcome = dispatch(Arc::clone(&shared), request, shutdown_rx, out_tx).await;
        assert!(matches!(
            outcome.response.as_ref().map(|response| &response.body),
            Some(ResponseBody::ApprovalPending { .. })
        ));
        let encoded = serde_json::to_value(outcome.response).unwrap();
        assert_eq!(encoded["kind"], "approval_pending");
        assert_eq!(channel.send_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn confirmed_send_dispatch_returns_sent_after_adapter_success() {
        let channel = FakeApprovalChannel::new();
        let shared =
            shared_for_store_and_channel(FactStore::open_in_memory().unwrap(), channel.clone());
        let request = Request {
            protocol: emo_core::PROTOCOL_VERSION,
            token: Zeroizing::new("synthetic-token".to_owned()),
            id: 8,
            command: Command::SendMessageConfirmed {
                channel: "x".into(),
                conversation_id: "user:42".into(),
                body_base64: Zeroizing::new(BASE64.encode(b"synthetic body")),
                approval_id: "synthetic-approval".into(),
                confirmation_code: "synthetic-code".into(),
            },
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        drop(shutdown_tx);
        let (out_tx, _out_rx) = mpsc::channel(1);
        let outcome = dispatch(Arc::clone(&shared), request, shutdown_rx, out_tx).await;
        assert!(matches!(
            outcome.response.as_ref().map(|response| &response.body),
            Some(ResponseBody::Sent { .. })
        ));
        let encoded = serde_json::to_value(outcome.response).unwrap();
        assert_eq!(encoded["kind"], "sent");
        assert_eq!(channel.send_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn confirmed_wechat_send_dispatch_returns_sent_after_adapter_success() {
        let channel = FakeApprovalChannel::with_channel("wechat");
        let shared =
            shared_for_store_and_channel(FactStore::open_in_memory().unwrap(), channel.clone());
        let request = Request {
            protocol: emo_core::PROTOCOL_VERSION,
            token: Zeroizing::new("synthetic-token".to_owned()),
            id: 9,
            command: Command::SendMessageConfirmed {
                channel: "wechat".into(),
                conversation_id: "wechat:user".into(),
                body_base64: Zeroizing::new(BASE64.encode(b"synthetic body")),
                approval_id: "synthetic-approval".into(),
                confirmation_code: "synthetic-code".into(),
            },
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        drop(shutdown_tx);
        let (out_tx, _out_rx) = mpsc::channel(1);
        let outcome = dispatch(Arc::clone(&shared), request, shutdown_rx, out_tx).await;
        let ResponseBody::Sent { sent } = outcome.response.unwrap().body else {
            panic!("expected a sent WeChat response");
        };
        assert_eq!(sent.channel, "wechat");
        assert_eq!(sent.conversation_id, "wechat:user");
        assert_eq!(channel.send_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn confirmed_send_reports_recording_failure_without_claiming_send_failed() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("facts.sqlite3");
        FactStore::open(&database).unwrap();
        let store = FactStore::open_read_only(&database).unwrap();
        let shared = shared_for_store_and_channel(store, FakeApprovalChannel::new());
        let body = BASE64.encode(b"synthetic body");

        let outcome = send_message_confirmed(
            &shared,
            "x",
            "user:42",
            &body,
            "synthetic-approval",
            "synthetic-code",
        )
        .await
        .expect("a completed send must not become a send failure when recording fails");

        match outcome {
            ConfirmedSendOutcome::SentButRecordingFailed(sent) => {
                assert_eq!(sent.channel, "x");
                assert_eq!(sent.conversation_id, "user:42");
                assert_eq!(sent.message_id, "synthetic-send");
            }
            other => panic!("unexpected confirmed send outcome: {other:?}"),
        }
    }

    #[tokio::test]
    async fn confirmed_send_records_metadata_when_the_store_is_writable() {
        let shared = shared_for_store_and_channel(
            FactStore::open_in_memory().unwrap(),
            FakeApprovalChannel::new(),
        );
        let body = BASE64.encode(b"synthetic body");

        let outcome = send_message_confirmed(
            &shared,
            "x",
            "user:42",
            &body,
            "synthetic-approval",
            "synthetic-code",
        )
        .await
        .unwrap();

        assert!(matches!(outcome, ConfirmedSendOutcome::Recorded(_)));
    }

    #[tokio::test]
    async fn invalid_confirmation_does_not_consume_budget_but_valid_sends_are_limited() {
        let policy = Policy {
            // The owner enabled sending for this fixture; the assertions below
            // exercise the confirmation and budget rules, not the kill switch.
            allow_send: true,
            rate: emo_core::RateBudget {
                per_minute: 1,
                per_hour: 10,
            },
            ..Policy::default()
        };
        let shared = shared_for_test_with_policy(
            FactStore::open_in_memory().unwrap(),
            FakeApprovalChannel::new(),
            policy,
        );
        let body = BASE64.encode(b"synthetic body");

        let error = send_message_confirmed(
            &shared,
            "x",
            "user:42",
            &body,
            "synthetic-approval",
            "wrong-code",
        )
        .await
        .unwrap_err();
        assert!(matches!(error, EmoError::InvalidSendConfirmation));

        let outcome = send_message_confirmed(
            &shared,
            "x",
            "user:42",
            &body,
            "synthetic-approval",
            "synthetic-code",
        )
        .await
        .unwrap();
        assert!(matches!(outcome, ConfirmedSendOutcome::Recorded(_)));

        let error = send_message_confirmed(
            &shared,
            "x",
            "user:42",
            &body,
            "synthetic-approval",
            "synthetic-code",
        )
        .await
        .unwrap_err();
        assert!(matches!(error, EmoError::InvalidSendConfirmation));
    }

    #[tokio::test]
    async fn concurrent_confirmed_replay_charges_budget_and_sends_once() {
        let channel = FakeApprovalChannel::with_validation_barrier(2);
        let policy = Policy {
            // The owner enabled sending for this fixture; the assertions below
            // exercise the confirmation and budget rules, not the kill switch.
            allow_send: true,
            rate: emo_core::RateBudget {
                per_minute: 1,
                per_hour: 10,
            },
            ..Policy::default()
        };
        let shared = shared_for_test_with_policy(
            FactStore::open_in_memory().unwrap(),
            channel.clone(),
            policy,
        );
        let body = BASE64.encode(b"synthetic body");

        let (first, second) = tokio::join!(
            send_message_confirmed(
                &shared,
                "x",
                "user:42",
                &body,
                "synthetic-approval",
                "synthetic-code",
            ),
            send_message_confirmed(
                &shared,
                "x",
                "user:42",
                &body,
                "synthetic-approval",
                "synthetic-code",
            ),
        );
        let results = [first, second];
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Ok(ConfirmedSendOutcome::Recorded(_))))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| { matches!(result, Err(EmoError::InvalidSendConfirmation)) })
                .count(),
            1
        );
        assert_eq!(channel.send_calls.load(Ordering::SeqCst), 1);

        // The winning admission charged the shared budget exactly once.
        let budget_error = shared
            .budget
            .lock()
            .unwrap()
            .check_and_record(shared.policy.rate, now_unix_ms())
            .unwrap_err();
        assert!(matches!(
            budget_error,
            EmoError::BudgetExceeded { scope: "send" }
        ));
    }

    #[tokio::test]
    async fn failed_budget_admission_consumes_approval_without_sending() {
        let channel = FakeApprovalChannel::new();
        let policy = Policy {
            // The owner enabled sending for this fixture; the assertion below
            // exercises the budget rule, not the kill switch.
            allow_send: true,
            rate: emo_core::RateBudget {
                per_minute: 0,
                per_hour: 10,
            },
            ..Policy::default()
        };
        let shared = shared_for_test_with_policy(
            FactStore::open_in_memory().unwrap(),
            channel.clone(),
            policy,
        );
        let body = BASE64.encode(b"synthetic body");

        let error = send_message_confirmed(
            &shared,
            "x",
            "user:42",
            &body,
            "synthetic-approval",
            "synthetic-code",
        )
        .await
        .unwrap_err();
        assert!(matches!(error, EmoError::BudgetExceeded { scope: "send" }));
        assert!(channel.consumed.load(Ordering::SeqCst));
        assert_eq!(channel.send_calls.load(Ordering::SeqCst), 0);

        let replay = send_message_confirmed(
            &shared,
            "x",
            "user:42",
            &body,
            "synthetic-approval",
            "synthetic-code",
        )
        .await
        .unwrap_err();
        assert!(matches!(replay, EmoError::InvalidSendConfirmation));

        // The denied admission did not record a send against the shared budget.
        shared
            .budget
            .lock()
            .unwrap()
            .check_and_record(
                emo_core::RateBudget {
                    per_minute: 1,
                    per_hour: 10,
                },
                now_unix_ms(),
            )
            .unwrap();
    }

    // --- WhatsApp Cloud unconfirmed-send fixture (PR #38) ---
    //
    // The channel id is deliberately neutral. The fixture exercises how the
    // daemon classifies an unknown delivery outcome, which is a generic
    // property of every channel. Claiming the real `whatsapp` id would put
    // the fixture on the WhatsApp contact-reference path, where a destination
    // is an opaque reference that must be resolved before it can be judged —
    // a resolution this fixture does not set up, so the send would be refused
    // before it ever reached the outcome it is meant to test.
    struct UnconfirmedChannel;

    #[async_trait]
    impl EventSource for UnconfirmedChannel {
        fn id(&self) -> &str {
            "unconfirmed-fixture"
        }

        async fn next_event(&self) -> Option<InboundMessage> {
            std::future::pending().await
        }
    }

    #[async_trait]
    impl ChannelSender for UnconfirmedChannel {
        async fn send_text(
            &self,
            _conversation_id: &str,
            _text: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            Err(EmoError::DeliveryOutcomeUnknown)
        }

        async fn send_file(
            &self,
            _conversation_id: &str,
            _file_name: &str,
            _bytes: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            Err(EmoError::DeliveryOutcomeUnknown)
        }

        async fn download_file(
            &self,
            _attachment: &emo_core::AttachmentRef,
            _destination: &std::path::Path,
        ) -> EmoResult<u64> {
            Err(EmoError::Channel("unsupported fixture download".into()))
        }
    }

    #[async_trait]
    impl Channel for UnconfirmedChannel {
        fn info(&self) -> emo_core::ChannelInfo {
            emo_core::ChannelInfo {
                id: self.id().into(),
                display_name: "Synthetic unconfirmed channel".into(),
                connected: true,
                degraded: false,
                can_send_text: true,
                can_send_file: false,
                can_download: false,
                readiness: None,
            }
        }
    }

    #[tokio::test]
    async fn unknown_send_outcome_is_not_recorded_as_failed_or_sent() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let daemon = start(
            paths.clone(),
            ServerConfig {
                // The owner enabled sending for this fixture; the assertion
                // below exercises the recorded failure, not the send policy.
                policy: Policy {
                    allow_send: true,
                    ..Policy::default()
                },
                ..ServerConfig::default()
            },
            vec![Arc::new(UnconfirmedChannel)],
        )
        .await
        .unwrap();
        let client = crate::IpcClient::new(&paths);
        let error = client
            .request(crate::Command::SendMessage {
                channel: "unconfirmed-fixture".into(),
                conversation_id: "synthetic-conversation".into(),
                body_base64: Zeroizing::new(BASE64.encode(b"synthetic fixture body")),
                file_name: None,
                reply_to: None,
                email: None,

                desktop_target_label: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::DeliveryOutcomeUnknown));
        daemon.shutdown().await.unwrap();

        let store = FactStore::open_existing(paths.database()).unwrap();
        let facts = store.list(10).unwrap();
        assert!(facts.is_empty());
    }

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

    /// A child that is between `fork` and `exec` holds a duplicate of every
    /// descriptor its parent had open, including the home lock's open file
    /// description. The helper below keeps such a child parked in that window
    /// until the caller releases it.
    ///
    /// `Command::spawn` only returns once the child has exec'd, and the child
    /// parks before `exec`. The child is therefore spawned on its own thread
    /// and announces itself with a handshake byte written from `pre_exec`,
    /// which runs after `fork` and before `exec`. Seeing that byte proves the
    /// child holds the inherited duplicate right now. The caller must release
    /// the child before waiting for the spawn thread, otherwise the spawn
    /// thread stays blocked in `spawn` for as long as the child is parked.
    #[cfg(unix)]
    struct ForkWindowChild {
        spawner: std::thread::JoinHandle<std::process::Child>,
        release: std::os::unix::net::UnixStream,
    }

    #[cfg(unix)]
    impl ForkWindowChild {
        /// Spawn a child that parks between `fork` and `exec`.
        fn spawn() -> Self {
            use std::io::{Read, Write};
            use std::os::unix::process::CommandExt;

            let (mut ready_reader, ready_writer) = std::os::unix::net::UnixStream::pair().unwrap();
            let (release_reader, release_writer) = std::os::unix::net::UnixStream::pair().unwrap();
            let spawner = std::thread::spawn(move || {
                let mut ready_writer = ready_writer;
                let mut release_reader = release_reader;
                let mut command = std::process::Command::new("/bin/sh");
                command.arg("-c").arg("exit 0");
                // SAFETY: the closure runs in the forked child before `exec`.
                // It only writes one byte to a socket and blocks reading from
                // another socket, so it neither allocates nor touches the
                // daemon state.
                unsafe {
                    command.pre_exec(move || {
                        let _ = ready_writer.write_all(&[1_u8]);
                        let mut byte = [0_u8; 1];
                        let _ = release_reader.read(&mut byte);
                        Ok(())
                    });
                }
                command.spawn().expect("the forked child must start")
            });

            // The handshake proves the child reached `pre_exec`, so it holds
            // the inherited descriptors right now. The spawn thread is left
            // running: it cannot return until the child execs.
            let mut ready = [0_u8; 1];
            ready_reader
                .read_exact(&mut ready)
                .expect("the child must announce the fork window");
            Self {
                spawner,
                release: release_writer,
            }
        }

        /// Let the child exec and exit, then reap it.
        fn finish(self) {
            use std::io::Write;
            let mut release = self.release;
            let _ = release.write_all(&[1_u8]);
            let mut child = self.spawner.join().expect("the spawner thread must finish");
            let _ = child.wait();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_releases_the_home_lock_while_a_forked_child_holds_a_duplicate() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        let handle = start(paths.clone(), ServerConfig::default(), Vec::new())
            .await
            .unwrap();

        // The child parks between `fork` and `exec`, holding a duplicate of
        // the lock's open file description for the whole test.
        let child = ForkWindowChild::spawn();

        // The daemon releases the home while that duplicate is still open.
        handle.shutdown().await.unwrap();

        // The replacement must acquire the home immediately. Before the fix
        // this failed with "emo-daemon is already running for this home",
        // because closing the descriptor left the shared open file
        // description locked by the child's duplicate.
        let replacement = start(paths.clone(), ServerConfig::default(), Vec::new())
            .await
            .expect(
                "the home must be free after shutdown, even while a forked child holds a duplicate",
            );
        replacement.shutdown().await.unwrap();

        child.finish();
    }

    #[tokio::test]
    async fn a_repeated_start_stop_cycle_on_one_home_never_residues() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path().join("emo"));
        for cycle in 0..3 {
            let handle = start(paths.clone(), ServerConfig::default(), Vec::new())
                .await
                .unwrap_or_else(|error| panic!("cycle {cycle} must acquire the home: {error}"));
            handle.shutdown().await.unwrap();
            // The home must be free again immediately after shutdown, with no
            // waiting and no retry.
            let replacement = start(paths.clone(), ServerConfig::default(), Vec::new())
                .await
                .unwrap_or_else(|error| {
                    panic!("cycle {cycle} must reacquire the home after shutdown: {error}")
                });
            replacement.shutdown().await.unwrap();
        }
    }
}
