use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
}

enum SubscriberEvent {
    Message(MessageView),
}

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
    active: HashSet<String>,
}

struct WaiterGuard {
    id: String,
    waiters: Arc<Mutex<WaiterRegistry>>,
    cancelled: Arc<Mutex<HashSet<String>>>,
}

impl WaiterGuard {
    fn cancelled(&self) -> bool {
        self.cancelled.lock().unwrap().contains(&self.id)
    }

    fn finish(&mut self) {
        // Keep the active registry locked until its cancellation marker is
        // cleared. This makes completion and cancellation one ordered critical
        // section: an id cannot be reused while an old marker is still visible.
        let mut waiters = self.waiters.lock().unwrap();
        self.cancelled.lock().unwrap().remove(&self.id);
        waiters.active.remove(&self.id);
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
    cancelled_waits: Arc<Mutex<HashSet<String>>>,
    cancel_events: watch::Sender<u64>,
    message_events: watch::Sender<u64>,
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
        if waiters.active.len() >= MAX_WAITERS || !waiters.active.insert(wait_id.to_owned()) {
            return None;
        }
        drop(waiters);
        Some(WaiterGuard {
            id: wait_id.to_owned(),
            waiters: Arc::clone(&self.waiters),
            cancelled: Arc::clone(&self.cancelled_waits),
        })
    }

    fn cancel_waiter(&self, wait_id: &str) -> bool {
        let waiters = self.waiters.lock().unwrap();
        if !waiters.active.contains(wait_id) {
            return false;
        }
        // Keep the active registry locked until the cancellation marker is
        // recorded. Otherwise the waiter could finish between these steps and
        // leave an orphan marker in `cancelled_waits`.
        self.cancelled_waits
            .lock()
            .unwrap()
            .insert(wait_id.to_owned());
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
    response: Option<Response>,
    subscription: Option<(
        u64,
        u64,
        mpsc::Receiver<SubscriberEvent>,
        watch::Receiver<Option<OverflowState>>,
    )>,
    task: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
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
        next_subscriber_id: AtomicU64::new(1),
        waiters: Arc::new(Mutex::new(WaiterRegistry::default())),
        cancelled_waits: Arc::new(Mutex::new(HashSet::new())),
        cancel_events: watch::channel(0).0,
        message_events: watch::channel(0).0,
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
    let (out_tx, mut out_rx) = mpsc::channel(CONNECTION_QUEUE_CAPACITY);
    let mut writer_task = tokio::spawn(async move {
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
    let mut request_tasks = JoinSet::new();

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
                        let _ = out_tx.try_send(Response::error(0, "bad_request", "invalid IPC request"));
                        break;
                    }
                };
                if request.protocol != emo_core::PROTOCOL_VERSION || !shared.authorize(&request.token) {
                    let _ = out_tx.try_send(Response::error(request.id, "unauthorized", "invalid capability or protocol"));
                    break;
                }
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
                                // discard the pending out-of-band notification. The watch
                                // value persists until this loop observes it.
                                changed = overflow.changed() => {
                                    if changed.is_err() {
                                        break;
                                    }
                                    let Some(state) = overflow.borrow_and_update().clone() else {
                                        continue;
                                    };
                                    let cursor = state.cursor;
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
    }

    // Abort and join every in-flight request. Wait futures and subscription
    // guards live inside these tasks, so cancellation releases all registries.
    request_tasks.shutdown().await;
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(1), &mut writer_task).await;
    writer_task.abort();
    let _ = writer_task.await;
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
                task_facts: shared.task_fact_count(),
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
        } => match send_message(
            &shared,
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
                let (code, message) = match &error {
                    EmoError::InvalidInput(_) => (
                        "invalid_input".to_owned(),
                        "send arguments are invalid".to_owned(),
                    ),
                    EmoError::MessageTooLarge { .. } => (
                        "message_too_large".to_owned(),
                        "message exceeds policy limit".to_owned(),
                    ),
                    EmoError::NotPermitted => (
                        "policy_denied".to_owned(),
                        "send is not permitted by policy".to_owned(),
                    ),
                    EmoError::BudgetExceeded { .. } => (
                        "rate_limited".to_owned(),
                        "send rate budget exceeded".to_owned(),
                    ),
                    EmoError::NotFound => (
                        "not_found".to_owned(),
                        "channel is not configured".to_owned(),
                    ),
                    EmoError::Desktop { state, reason } => (
                        format!("desktop_{}_{}", state.code(), reason.code()),
                        format!("desktop connector {state:?}: {reason:?}"),
                    ),
                    EmoError::DesktopUnsupported => (
                        "desktop_unsupported".to_owned(),
                        "desktop send is unsupported".to_owned(),
                    ),
                    _ => ("send_failed".to_owned(), "channel send failed".to_owned()),
                };
                Response::error(request.id, &code, message)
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
    let response = loop {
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
    // Release the waiter slot before queueing the terminal response so a
    // slow reader cannot hold the bounded waiter registry hostage.
    guard.finish();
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
