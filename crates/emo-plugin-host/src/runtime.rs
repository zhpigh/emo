//! Versioned newline-delimited JSON plugin protocol and lazy channel runtime.
//!
//! Frames are bounded and diagnostics intentionally discard plugin-provided
//! text. Plaintext is serialized only to the explicitly trusted plugin process;
//! it is never emitted to logs or persisted by the host.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, Envelope,
    InboundMessage, MAX_IDENTIFIER_BYTES, MessageKind, SecretBytes, SentRef,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tracing::warn;
use zeroize::{Zeroize, Zeroizing};

use crate::{
    InstalledPlugin, PROTOCOL_VERSION_V1, PROTOCOL_VERSION_V2, PluginError, PluginManager,
    PluginType,
};

pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
const MAX_ATTEMPTS: usize = 3;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const RETRY_BASE: Duration = Duration::from_millis(100);
const RETRY_MAX: Duration = Duration::from_secs(1);
const DEDUPE_CAPACITY: usize = 2_048;
/// Fixed-size digest retained for one deduplicated message id.
///
/// The host stores digests instead of raw identifiers so the retained memory
/// of the deduplication structure is bounded by the entry count alone and
/// cannot be inflated by a hostile adapter that returns huge identifiers.
type DedupeKey = [u8; 32];
/// Upper bound on the retained deduplication key payload, in bytes.
///
/// The budget counts the stored key bytes only. Container and allocator
/// overhead is bounded separately by the fixed entry capacity, so the total
/// retained memory stays bounded even when a plugin chooses very long
/// identifiers.
pub const DEDUPE_BYTE_BUDGET: usize = DEDUPE_CAPACITY * 2 * std::mem::size_of::<DedupeKey>();
const BASE_ENVIRONMENT: [&str; 7] = [
    "PATH",
    "HOME",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolRequest {
    pub protocol_version: u32,
    pub request_id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolResponse {
    pub protocol_version: u32,
    pub request_id: u64,
    pub ok: bool,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub error_code: Option<String>,
}

#[derive(Clone, Copy)]
enum ApplicationError {
    InvalidCredentials,
    ConnectFailed,
    Other,
}

enum ResponseError {
    Application(ApplicationError),
    Protocol,
}

struct ChildIo {
    child: Arc<AsyncMutex<Child>>,
    stdin: ChildStdin,
    stdout: ChildStdout,
    next_id: u64,
}

struct RuntimeState {
    process: Option<ChildIo>,
    /// Every process-start attempt and bounded channel-operation failure is
    /// charged here before expensive validation or process creation.
    attempts: VecDeque<Instant>,
    terminal: bool,
}

fn prune_attempts(state: &mut RuntimeState) {
    let now = Instant::now();
    while state
        .attempts
        .front()
        .is_some_and(|attempt| now.duration_since(*attempt) >= ATTEMPT_WINDOW)
    {
        state.attempts.pop_front();
    }
}

/// Charge one bounded runtime failure. Returns true when the runtime must fail
/// closed instead of retrying again.
fn record_failure(state: &mut RuntimeState) -> bool {
    prune_attempts(state);
    state.attempts.push_back(Instant::now());
    if state.attempts.len() >= MAX_ATTEMPTS {
        state.terminal = true;
        true
    } else {
        false
    }
}

fn retry_delay(attempts: usize) -> Duration {
    let shift = attempts.saturating_sub(1).min(4);
    (RETRY_BASE * (1_u32 << shift)).min(RETRY_MAX)
}

struct ZeroizeOnDrop<'a> {
    value: &'a mut Value,
    armed: bool,
}

impl Drop for ZeroizeOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            zeroize_json_strings(self.value);
        }
    }
}

/// A channel backed by one independently built executable. Construction and
/// `connect` do not launch the child; the first receive/send request does.
pub struct PluginChannel {
    installed: InstalledPlugin,
    package_dir: PathBuf,
    manager: PluginManager,
    state: AsyncMutex<RuntimeState>,
    // Serializes the final stopped check, spawn, and child-handle publication.
    // Shutdown uses the same gate when the runtime lock does not drain, closing
    // the race where a child could be spawned after shutdown's fallback check.
    spawn_gate: AsyncMutex<()>,
    shutdown_notify: Notify,
    stopped: AtomicBool,
    /// Process existence is runtime state, not platform connectivity.
    running: AtomicBool,
    /// Confirmed platform connectivity, distinct from process existence.
    connected: AtomicBool,
    child_handle: Mutex<Option<Arc<AsyncMutex<Child>>>>,
    seen: Mutex<(HashSet<DedupeKey>, VecDeque<DedupeKey>)>,
    timeout: Duration,
}

impl PluginChannel {
    pub fn new(
        installed: InstalledPlugin,
        package_dir: PathBuf,
        manager: PluginManager,
    ) -> Result<Arc<Self>, PluginError> {
        if installed.manifest.plugin_type != PluginType::Channel {
            return Err(PluginError::InvalidPackage);
        }
        // `Command::current_dir` changes how relative executable paths resolve
        // on Unix. Keep the package path absolute before spawning a child.
        let package_dir = package_dir.canonicalize()?;
        Ok(Arc::new(Self {
            timeout: Duration::from_millis(installed.manifest.lifecycle.request_timeout_ms),
            installed,
            package_dir,
            manager,
            state: AsyncMutex::new(RuntimeState {
                process: None,
                attempts: VecDeque::new(),
                terminal: false,
            }),
            spawn_gate: AsyncMutex::new(()),
            shutdown_notify: Notify::new(),
            stopped: AtomicBool::new(false),
            running: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            child_handle: Mutex::new(None),
            seen: Mutex::new((HashSet::new(), VecDeque::new())),
        }))
    }

    fn channel_id(&self) -> &str {
        &self.installed.manifest.id
    }

    async fn backoff_delay(&self) -> Duration {
        let state = self.state.lock().await;
        retry_delay(state.attempts.len())
    }

    async fn is_terminal(&self) -> bool {
        self.state.lock().await.terminal
    }

    async fn request(&self, method: &str, mut params: Value) -> EmoResult<Value> {
        if self.stopped.load(Ordering::SeqCst) {
            zeroize_json_strings(&mut params);
            return Err(EmoError::Unavailable);
        }
        // If this future is cancelled while waiting for the runtime lock, the
        // guard still clears plaintext-derived parameter strings.
        let mut zeroize_on_drop = ZeroizeOnDrop {
            value: &mut params,
            armed: true,
        };
        let mut state = self.state.lock().await;
        zeroize_on_drop.armed = false;
        drop(zeroize_on_drop);
        // Shutdown may have won the race while this request waited for the
        // runtime lock. Never start a child after shutdown has begun.
        if self.stopped.load(Ordering::SeqCst) || state.terminal {
            zeroize_json_strings(&mut params);
            return Err(EmoError::Unavailable);
        }
        let id = state.process.as_ref().map_or(1, |process| process.next_id);
        let mut request = ProtocolRequest {
            protocol_version: self.installed.manifest.protocol_version,
            request_id: id,
            method: method.to_owned(),
            params,
        };
        let encoded = match encode_request(&request) {
            Ok(encoded) => encoded,
            Err(error) => {
                zeroize_json_strings(&mut request.params);
                return Err(error);
            }
        };
        zeroize_json_strings(&mut request.params);
        self.ensure_process(&mut state).await?;
        let process = state.process.as_mut().ok_or(EmoError::Unavailable)?;
        debug_assert_eq!(process.next_id, id);
        process.next_id = process.next_id.wrapping_add(1).max(1);
        let exchange = async {
            process
                .stdin
                .write_all(&encoded)
                .await
                .map_err(|_| ResponseError::Protocol)?;
            process
                .stdin
                .flush()
                .await
                .map_err(|_| ResponseError::Protocol)?;
            read_response(&mut process.stdout, id, request.protocol_version).await
        };
        let shutdown = self.shutdown_notify.notified();
        tokio::pin!(shutdown);
        let result = tokio::select! {
            _ = &mut shutdown => None,
            result = tokio::time::timeout(self.timeout, exchange) => Some(result),
        };
        let Some(result) = result else {
            self.stop_process(&mut state).await;
            return Err(EmoError::Unavailable);
        };
        match result {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(ResponseError::Application(error))) => match error {
                ApplicationError::InvalidCredentials => {
                    state.terminal = true;
                    self.stop_process(&mut state).await;
                    Err(EmoError::Channel("plugin credentials were rejected".into()))
                }
                ApplicationError::ConnectFailed => {
                    self.connected.store(false, Ordering::SeqCst);
                    if record_failure(&mut state) {
                        self.stop_process(&mut state).await;
                        Err(EmoError::Unavailable)
                    } else {
                        Err(EmoError::Channel("plugin connection failed".into()))
                    }
                }
                ApplicationError::Other => {
                    self.connected.store(false, Ordering::SeqCst);
                    if method == "channel.next_event" && record_failure(&mut state) {
                        self.stop_process(&mut state).await;
                        Err(EmoError::Unavailable)
                    } else {
                        Err(EmoError::Channel("plugin request rejected".into()))
                    }
                }
            },
            Ok(Err(ResponseError::Protocol)) => {
                self.stop_process(&mut state).await;
                prune_attempts(&mut state);
                if state.attempts.len() >= MAX_ATTEMPTS {
                    state.terminal = true;
                }
                Err(EmoError::Channel(
                    "plugin process failed or returned an invalid frame".into(),
                ))
            }
            Err(_) => {
                self.stop_process(&mut state).await;
                prune_attempts(&mut state);
                if state.attempts.len() >= MAX_ATTEMPTS {
                    state.terminal = true;
                }
                Err(EmoError::Channel("plugin request timed out".into()))
            }
        }
    }

    async fn ensure_process(&self, state: &mut RuntimeState) -> EmoResult<()> {
        if state.process.is_some() {
            return Ok(());
        }
        if self.stopped.load(Ordering::SeqCst) || state.terminal {
            return Err(EmoError::Unavailable);
        }
        prune_attempts(state);
        if state.attempts.len() >= MAX_ATTEMPTS {
            state.terminal = true;
            return Err(EmoError::Unavailable);
        }
        // Charge before validation or spawn. Missing/tampered entrypoints and
        // spawn failures must not create an unaccounted retry loop.
        state.attempts.push_back(Instant::now());

        // Revalidate integrity and compatibility immediately before execution.
        // Package validation failures are terminal for this runtime because
        // retrying would repeatedly hash the same untrusted executable.
        let current = match self.manager.info(self.channel_id()) {
            Ok(current) => current,
            Err(_) => {
                state.terminal = true;
                return Err(EmoError::Channel("plugin package validation failed".into()));
            }
        };
        if !current.enabled
            || !current.core_compatible
            || current.manifest != self.installed.manifest
        {
            state.terminal = true;
            return Err(EmoError::NotPermitted);
        }
        if let Err(error) = validate_required_credentials(&current.manifest) {
            state.terminal = true;
            return Err(error);
        }
        let entrypoint = self.package_dir.join(&current.manifest.entrypoint);
        let mut command = Command::new(entrypoint);
        if let Err(error) = configure_command(&mut command, &self.package_dir, &current.manifest) {
            state.terminal = true;
            return Err(error);
        }

        // The final stopped check and handle publication are one critical
        // section with respect to shutdown's lock-timeout fallback.
        let spawn_guard = self.spawn_gate.lock().await;
        if self.stopped.load(Ordering::SeqCst) {
            return Err(EmoError::Unavailable);
        }
        let child = match command.spawn() {
            Ok(child) => child,
            Err(_) => {
                if state.attempts.len() >= MAX_ATTEMPTS {
                    state.terminal = true;
                }
                return Err(EmoError::Channel("plugin process could not start".into()));
            }
        };
        let child = Arc::new(AsyncMutex::new(child));
        *self
            .child_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(child.clone());
        drop(spawn_guard);

        if self.stopped.load(Ordering::SeqCst) {
            kill_and_reap(&child).await;
            self.clear_child_handle();
            return Err(EmoError::Unavailable);
        }
        let stdin = {
            let mut child = child.lock().await;
            child.stdin.take()
        };
        let Some(stdin) = stdin else {
            kill_and_reap(&child).await;
            self.clear_child_handle();
            if state.attempts.len() >= MAX_ATTEMPTS {
                state.terminal = true;
            }
            return Err(EmoError::Channel("plugin stdin unavailable".into()));
        };
        let stdout = {
            let mut child = child.lock().await;
            child.stdout.take()
        };
        let Some(stdout) = stdout else {
            drop(stdin);
            kill_and_reap(&child).await;
            self.clear_child_handle();
            if state.attempts.len() >= MAX_ATTEMPTS {
                state.terminal = true;
            }
            return Err(EmoError::Channel("plugin stdout unavailable".into()));
        };
        if self.stopped.load(Ordering::SeqCst) {
            drop(stdin);
            drop(stdout);
            kill_and_reap(&child).await;
            self.clear_child_handle();
            return Err(EmoError::Unavailable);
        }
        state.process = Some(ChildIo {
            child,
            stdin,
            stdout,
            next_id: 1,
        });
        self.running.store(true, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn stop_process(&self, state: &mut RuntimeState) {
        self.connected.store(false, Ordering::SeqCst);
        if let Some(process) = state.process.take() {
            self.running.store(false, Ordering::SeqCst);
            kill_and_reap(&process.child).await;
            // Keep the independent handle available until the child is reaped.
            // A concurrent shutdown that times out waiting for `state` can then
            // still enforce the no-orphan invariant.
            self.clear_child_handle();
        }
    }

    async fn graceful_stop_process(&self, state: &mut RuntimeState) {
        self.connected.store(false, Ordering::SeqCst);
        let Some(process) = state.process.take() else {
            self.running.store(false, Ordering::SeqCst);
            self.clear_child_handle();
            return;
        };
        self.running.store(false, Ordering::SeqCst);
        let ChildIo {
            child,
            mut stdin,
            stdout,
            next_id,
        } = process;
        let request = ProtocolRequest {
            protocol_version: self.installed.manifest.protocol_version,
            request_id: next_id,
            method: "shutdown".into(),
            params: Value::Null,
        };
        if let Ok(encoded) = encode_request(&request) {
            let _ = tokio::time::timeout(Duration::from_millis(250), async {
                stdin.write_all(&encoded).await?;
                stdin.flush().await
            })
            .await;
        }
        // Closing stdin tells a cooperative plugin that no further requests are
        // coming. The bounded wait below still protects the daemon deadline.
        drop(stdin);
        drop(stdout);
        let mut child = child.lock().await;
        if tokio::time::timeout(Duration::from_millis(500), child.wait())
            .await
            .is_err()
        {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
        }
        self.clear_child_handle();
    }

    fn clear_child_handle(&self) {
        *self
            .child_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    async fn stop_for_protocol_failure(&self) {
        let mut state = self.state.lock().await;
        self.stop_process(&mut state).await;
        prune_attempts(&mut state);
        if state.attempts.len() >= MAX_ATTEMPTS {
            state.terminal = true;
        }
    }

    fn is_seen(&self, id: &str) -> bool {
        self.seen.lock().unwrap().0.contains(&dedupe_key(id))
    }

    fn remember(&self, id: &str) {
        let key = dedupe_key(id);
        let mut seen = self.seen.lock().unwrap();
        if !seen.0.insert(key) {
            return;
        }
        seen.1.push_back(key);
        while seen.1.len() > DEDUPE_CAPACITY {
            if let Some(old) = seen.1.pop_front() {
                seen.0.remove(&old);
            }
        }
    }
}

#[async_trait]
impl emo_core::EventSource for PluginChannel {
    fn id(&self) -> &str {
        self.channel_id()
    }

    fn acknowledge(&self, message_id: &str) {
        self.remember(message_id);
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        while !self.stopped.load(Ordering::SeqCst) {
            let result = self
                .request("channel.next_event", json!({"wait_ms": 1000}))
                .await;
            match result {
                Ok(value) => {
                    let (poll_connected, event) = match self.installed.manifest.protocol_version {
                        PROTOCOL_VERSION_V2 => match decode_next_event_result(value) {
                            Ok(result) => result,
                            Err(()) => {
                                warn!(
                                    channel_id = self.channel_id(),
                                    "plugin returned an invalid next-event result; restarting child"
                                );
                                self.stop_for_protocol_failure().await;
                                tokio::time::sleep(self.backoff_delay().await).await;
                                continue;
                            }
                        },
                        PROTOCOL_VERSION_V1 if value.is_null() => (false, None),
                        PROTOCOL_VERSION_V1 => (false, Some(value)),
                        _ => unreachable!("validated plugin protocol version"),
                    };
                    self.connected.store(poll_connected, Ordering::SeqCst);
                    let Some(value) = event else {
                        // A v2 idle result carries explicit connectivity. Legacy
                        // v1 null polls remain ambiguous and therefore fail
                        // closed as non-connected. The delay prevents a
                        // hostile plugin from creating a tight local loop.
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    };
                    let Ok(message) = decode_inbound_message(value) else {
                        warn!(
                            channel_id = self.channel_id(),
                            "plugin returned an invalid inbound message; restarting child"
                        );
                        self.stop_for_protocol_failure().await;
                        tokio::time::sleep(self.backoff_delay().await).await;
                        continue;
                    };
                    if message.validate().is_err()
                        || message.envelope.kind != MessageKind::Text
                        || message.envelope.source != self.channel_id()
                    {
                        warn!(
                            channel_id = self.channel_id(),
                            "plugin returned an invalid inbound envelope; restarting child"
                        );
                        self.stop_for_protocol_failure().await;
                        tokio::time::sleep(self.backoff_delay().await).await;
                        continue;
                    }
                    self.connected.store(true, Ordering::SeqCst);
                    if self.is_seen(&message.envelope.message_id) {
                        // Only daemon-acknowledged ids are suppressed. An event
                        // whose acceptance failed remains retryable on platform
                        // redelivery.
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                    return Some(message);
                }
                Err(error) => {
                    if self.stopped.load(Ordering::SeqCst) {
                        return None;
                    }
                    if matches!(error, EmoError::Unavailable) {
                        return None;
                    }
                    warn!(channel_id = self.channel_id(), error = %error, "channel plugin operation failed");
                    if self.is_terminal().await {
                        return None;
                    }
                    tokio::time::sleep(self.backoff_delay().await).await;
                }
            }
        }
        None
    }

    async fn shutdown(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.shutdown_notify.notify_one();
        // An in-flight request observes the notification, stops its child, and
        // releases this lock. The fallback bounds shutdown even if that request
        // is itself stuck in local code.
        let Ok(mut state) = tokio::time::timeout(Duration::from_secs(1), self.state.lock()).await
        else {
            // The request lock can be held by local code outside the normal
            // interruptible I/O path. Wait for any in-progress spawn critical
            // section before inspecting the independently retained handle.
            let _spawn_guard = self.spawn_gate.lock().await;
            let child = self
                .child_handle
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(child) = child {
                kill_and_reap(&child).await;
            }
            self.running.store(false, Ordering::SeqCst);
            self.connected.store(false, Ordering::SeqCst);
            warn!(
                channel_id = self.channel_id(),
                "plugin runtime lock did not drain before shutdown"
            );
            return;
        };
        self.graceful_stop_process(&mut state).await;
    }
}

#[async_trait]
impl ChannelSender for PluginChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        if self.installed.manifest.permissions.send_scope.is_none() {
            return Err(EmoError::NotPermitted);
        }
        if conversation_id.is_empty() || text.is_empty() {
            return Err(EmoError::InvalidInput(
                "plugin send channel and body must not be empty".into(),
            ));
        }
        if conversation_id.len() > MAX_IDENTIFIER_BYTES
            || reply_to.is_some_and(|reply| reply.len() > MAX_IDENTIFIER_BYTES)
        {
            return Err(EmoError::InvalidInput(
                "plugin send reference exceeds the identifier limit".into(),
            ));
        }
        let mut encoded_text = Zeroizing::new(BASE64.encode(text.as_bytes()));
        let params = json!({
            "conversation_id": conversation_id,
            "text_base64": encoded_text.as_str(),
            "reply_to": reply_to,
        });
        encoded_text.zeroize();
        let value = self.request("channel.send_text", params).await?;
        let sent: SentRef = match serde_json::from_value(value) {
            Ok(sent) => sent,
            Err(_) => {
                self.connected.store(false, Ordering::SeqCst);
                return Err(EmoError::Channel(
                    "plugin returned an invalid send reference".into(),
                ));
            }
        };
        if sent.channel != self.channel_id()
            || sent.conversation_id != conversation_id
            || sent.message_id.is_empty()
            || sent.message_id.len() > MAX_IDENTIFIER_BYTES
            || sent.timestamp <= 0
            || sent.size != text.len()
        {
            self.connected.store(false, Ordering::SeqCst);
            return Err(EmoError::Channel(
                "plugin returned a send reference outside the authorized request".into(),
            ));
        }
        self.connected.store(true, Ordering::SeqCst);
        Ok(sent)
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
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::NotPermitted)
    }
}

#[async_trait]
impl Channel for PluginChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.channel_id().to_owned(),
            display_name: self.installed.manifest.display_name.clone(),
            connected: self.running.load(Ordering::SeqCst) && self.connected.load(Ordering::SeqCst),
            degraded: false,
            can_send_text: self.installed.manifest.permissions.send_scope.is_some(),
            can_send_file: false,
            can_download: false,
            readiness: None,
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(EmoError::Unavailable);
        }
        let current = self
            .manager
            .info(self.channel_id())
            .map_err(|_| EmoError::Channel("plugin package validation failed".into()))?;
        if !current.enabled
            || !current.core_compatible
            || current.manifest != self.installed.manifest
        {
            return Err(EmoError::NotPermitted);
        }
        validate_required_credentials(&current.manifest)
    }
}

/// Derive the fixed-size deduplication key for one message id.
///
/// Only the digest is retained, so the host's deduplication memory is bounded
/// by the entry count instead of by the identifier length a plugin chooses.
fn dedupe_key(id: &str) -> DedupeKey {
    Sha256::digest(id.as_bytes()).into()
}

/// Decode the protocol-v2 polling result. `connected` is an explicit platform
/// signal for idle polls; an event is itself proof of connectivity and must be
/// accompanied by `connected: true`.
fn decode_next_event_result(mut value: Value) -> Result<(bool, Option<Value>), ()> {
    let Some(object) = value.as_object_mut() else {
        zeroize_json_strings(&mut value);
        return Err(());
    };
    if object.len() != 2
        || !object.contains_key("connected")
        || !object.contains_key("event")
        || object.get("connected").and_then(Value::as_bool).is_none()
    {
        zeroize_json_strings(&mut value);
        return Err(());
    }
    let connected = object
        .get("connected")
        .and_then(Value::as_bool)
        .expect("checked above");
    let event = object.remove("event").expect("event key checked above");
    zeroize_json_strings(&mut value);
    match event {
        Value::Null => Ok((connected, None)),
        event if connected => Ok((true, Some(event))),
        mut event => {
            zeroize_json_strings(&mut event);
            Err(())
        }
    }
}

fn decode_inbound_message(mut value: Value) -> Result<InboundMessage, ()> {
    // Remove the body before deserializing the envelope so every failure path
    // can explicitly clear it, including a missing or malformed envelope.
    let body_base64 = match value
        .as_object_mut()
        .and_then(|object| object.remove("body_base64"))
    {
        Some(Value::String(encoded)) => Zeroizing::new(encoded),
        _ => {
            zeroize_json_strings(&mut value);
            return Err(());
        }
    };
    let envelope = match value
        .get("envelope")
        .cloned()
        .ok_or(())
        .and_then(|envelope| serde_json::from_value::<Envelope>(envelope).map_err(|_| ()))
    {
        Ok(envelope) => envelope,
        Err(()) => {
            zeroize_json_strings(&mut value);
            return Err(());
        }
    };
    zeroize_json_strings(&mut value);
    let body = BASE64.decode(body_base64.as_bytes()).map_err(|_| ())?;
    Ok(InboundMessage::new(envelope, SecretBytes::new(body)))
}

/// Invoke an enabled Harness plugin's declarative planner. The host remains
/// responsible for authorizing and applying returned writes; plugin output is
/// data, never a command or shell fragment.
pub async fn invoke_harness_plugin(
    manager: &PluginManager,
    id: &str,
    mut params: Value,
) -> EmoResult<Value> {
    let installed = match manager.info(id) {
        Ok(installed) => installed,
        Err(_) => {
            zeroize_json_strings(&mut params);
            return Err(EmoError::NotFound);
        }
    };
    if !installed.enabled
        || !installed.core_compatible
        || installed.manifest.plugin_type != PluginType::Harness
        || !installed
            .manifest
            .permissions
            .capabilities
            .iter()
            .any(|value| value == "harness.plan")
    {
        zeroize_json_strings(&mut params);
        return Err(EmoError::NotPermitted);
    }
    let directory = match manager.root().join(id).canonicalize() {
        Ok(directory) => directory,
        Err(_) => {
            zeroize_json_strings(&mut params);
            return Err(EmoError::Channel(
                "harness plugin package is unavailable".into(),
            ));
        }
    };
    let mut request = ProtocolRequest {
        protocol_version: installed.manifest.protocol_version,
        request_id: 1,
        method: "harness.plan".into(),
        params,
    };
    let encoded = match encode_request(&request) {
        Ok(encoded) => encoded,
        Err(error) => {
            zeroize_json_strings(&mut request.params);
            return Err(error);
        }
    };
    zeroize_json_strings(&mut request.params);
    let mut command = Command::new(directory.join(&installed.manifest.entrypoint));
    configure_command(&mut command, &directory, &installed.manifest)?;
    let mut child = command
        .spawn()
        .map_err(|_| EmoError::Channel("harness plugin could not start".into()))?;
    let mut stdin = match child.stdin.take() {
        Some(stdin) => stdin,
        None => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            return Err(EmoError::Channel("harness plugin stdin unavailable".into()));
        }
    };
    let mut stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            drop(stdin);
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            return Err(EmoError::Channel(
                "harness plugin stdout unavailable".into(),
            ));
        }
    };
    let timeout = Duration::from_millis(installed.manifest.lifecycle.request_timeout_ms);
    let exchange = async {
        stdin
            .write_all(&encoded)
            .await
            .map_err(|_| ResponseError::Protocol)?;
        stdin.flush().await.map_err(|_| ResponseError::Protocol)?;
        drop(stdin);
        read_response(&mut stdout, 1, installed.manifest.protocol_version).await
    };
    let result = tokio::time::timeout(timeout, exchange).await;
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(ResponseError::Application(_))) => {
            Err(EmoError::Channel("harness plugin rejected request".into()))
        }
        Ok(Err(ResponseError::Protocol)) => {
            Err(EmoError::Channel("harness plugin protocol failed".into()))
        }
        Err(_) => Err(EmoError::Channel("harness plugin timed out".into())),
    }
}

async fn kill_and_reap(child: &AsyncMutex<Child>) {
    let mut child = child.lock().await;
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
}

/// Best-effort zeroization of string leaves in a JSON value. Protocol object
/// keys are fixed metadata and are not sensitive; values may carry base64
/// plaintext and should be cleared once their serialized frame exists.
pub fn zeroize_json_strings(value: &mut Value) {
    match value {
        Value::String(text) => text.zeroize(),
        Value::Array(values) => {
            for value in values {
                zeroize_json_strings(value);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                zeroize_json_strings(value);
            }
        }
        _ => {}
    }
}

fn encode_request(request: &ProtocolRequest) -> EmoResult<Zeroizing<Vec<u8>>> {
    let mut encoded = Zeroizing::new(
        serde_json::to_vec(request)
            .map_err(|_| EmoError::Channel("plugin request serialization failed".into()))?,
    );
    if encoded.len() >= MAX_FRAME_BYTES {
        return Err(EmoError::MessageTooLarge {
            size: encoded.len().saturating_add(1),
            limit: MAX_FRAME_BYTES,
        });
    }
    encoded.push(b'\n');
    Ok(encoded)
}

/// Read one newline-delimited protocol frame without buffering read-ahead in a
/// `BufReader`. The returned bytes exclude the newline and are zeroized on drop.
/// Unsolicited bytes after a newline fail closed rather than being retained for
/// a later request.
pub async fn read_protocol_frame<R>(reader: &mut R) -> std::io::Result<Option<Zeroizing<Vec<u8>>>>
where
    R: AsyncRead + Unpin,
{
    let mut frame = Zeroizing::new(Vec::new());
    let mut chunk = Zeroizing::new(vec![0_u8; 8 * 1024]);
    loop {
        let count = reader
            .read(&mut chunk)
            .await
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        if count == 0 {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unterminated plugin protocol frame",
                ))
            };
        }
        let newline = chunk[..count].iter().position(|byte| *byte == b'\n');
        let content_len = newline.unwrap_or(count);
        if frame
            .len()
            .saturating_add(content_len)
            .saturating_add(usize::from(newline.is_some()))
            > MAX_FRAME_BYTES
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "plugin protocol frame too large",
            ));
        }
        frame.extend_from_slice(&chunk[..content_len]);
        if newline.is_some() {
            if newline != Some(count - 1) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "plugin protocol frame has trailing data",
                ));
            }
            return Ok(Some(frame));
        }
    }
}

async fn read_response<R>(
    reader: &mut R,
    expected_id: u64,
    expected_protocol_version: u32,
) -> std::result::Result<Value, ResponseError>
where
    R: AsyncRead + Unpin,
{
    let Some(line) = read_protocol_frame(reader)
        .await
        .map_err(|_| ResponseError::Protocol)?
    else {
        return Err(ResponseError::Protocol);
    };
    let mut response: ProtocolResponse =
        serde_json::from_slice(&line).map_err(|_| ResponseError::Protocol)?;
    if response.protocol_version != expected_protocol_version || response.request_id != expected_id
    {
        zeroize_json_strings(&mut response.result);
        if let Some(error_code) = &mut response.error_code {
            error_code.zeroize();
        }
        return Err(ResponseError::Protocol);
    }
    // A non-null `error_code` is authoritative regardless of `ok`: the plugin
    // reported a failure, so the error code's lifecycle semantics apply. The
    // mapping is resolved before the code is zeroized.
    if !response.ok || response.error_code.is_some() {
        let error = match response.error_code.as_deref() {
            Some("invalid_credential" | "invalid_config" | "missing_config") => {
                ApplicationError::InvalidCredentials
            }
            Some("connect_failed") => ApplicationError::ConnectFailed,
            _ => ApplicationError::Other,
        };
        zeroize_json_strings(&mut response.result);
        if let Some(error_code) = &mut response.error_code {
            error_code.zeroize();
        }
        return Err(ResponseError::Application(error));
    }
    if let Some(error_code) = &mut response.error_code {
        error_code.zeroize();
    }
    Ok(response.result)
}

fn configure_command(
    command: &mut Command,
    directory: &Path,
    manifest: &crate::PluginManifest,
) -> EmoResult<()> {
    validate_required_credentials(manifest)?;
    command
        .current_dir(directory)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for name in BASE_ENVIRONMENT {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for name in &manifest.permissions.environment_variables {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for credential in &manifest.permissions.credential_variables {
        if let Some(value) = std::env::var_os(&credential.name) {
            command.env(&credential.name, value);
        }
    }
    Ok(())
}

fn validate_required_credentials(manifest: &crate::PluginManifest) -> EmoResult<()> {
    for credential in &manifest.permissions.credential_variables {
        if !credential.required {
            continue;
        }
        match std::env::var_os(&credential.name) {
            Some(value) if !value.is_empty() => {}
            _ => {
                return Err(EmoError::Channel(format!(
                    "required plugin credential {} is missing",
                    credential.name
                )));
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        Compatibility, CredentialVariable, HOST_API_VERSION, MANIFEST_FILE, PluginIntegrity,
        PluginLifecycle, PluginManifest, PluginPermissions,
    };
    use emo_core::EventSource;
    use sha2::{Digest, Sha256};
    use std::fs;

    struct ScriptInstallOptions<'a> {
        timeout_ms: u64,
        send: bool,
        credentials: &'a [&'a str],
        environment: &'a [&'a str],
        protocol_version: u32,
    }

    fn install_script(
        root: &Path,
        id: &str,
        script: &str,
        timeout_ms: u64,
        send: bool,
        credentials: &[&str],
        environment: &[&str],
    ) -> (PluginManager, InstalledPlugin, PathBuf) {
        install_script_with_protocol(
            root,
            id,
            script,
            ScriptInstallOptions {
                timeout_ms,
                send,
                credentials,
                environment,
                protocol_version: PROTOCOL_VERSION_V1,
            },
        )
    }

    fn install_script_with_protocol(
        root: &Path,
        id: &str,
        script: &str,
        options: ScriptInstallOptions<'_>,
    ) -> (PluginManager, InstalledPlugin, PathBuf) {
        let ScriptInstallOptions {
            timeout_ms,
            send,
            credentials,
            environment,
            protocol_version,
        } = options;
        let source = root.join(format!("source-{id}"));
        let executable = source.join("bin/plugin");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, script).unwrap();
        let manifest = PluginManifest {
            manifest_version: 1,
            id: id.into(),
            display_name: "Test Channel".into(),
            version: "1.0.0".into(),
            plugin_type: PluginType::Channel,
            api_version: HOST_API_VERSION,
            protocol_version,
            core_compatibility: Compatibility {
                min_core_version: "0.1.0".into(),
                max_core_version: "0.9.0".into(),
            },
            entrypoint: "bin/plugin".into(),
            integrity: PluginIntegrity {
                sha256: hex::encode(Sha256::digest(script.as_bytes())),
            },
            permissions: PluginPermissions {
                credential_variables: credentials
                    .iter()
                    .map(|name| CredentialVariable {
                        name: (*name).into(),
                        required: true,
                    })
                    .collect(),
                environment_variables: environment.iter().map(|name| (*name).into()).collect(),
                capabilities: if send {
                    vec!["channel.receive_text".into(), "channel.send_text".into()]
                } else {
                    vec!["channel.receive_text".into()]
                },
                send_scope: send.then(|| "conversation".into()),
                ..PluginPermissions::default()
            },
            config_schema: json!({"type":"object","additionalProperties":false}),
            lifecycle: PluginLifecycle {
                startup: "on_demand".into(),
                shutdown: "graceful_then_terminate".into(),
                request_timeout_ms: timeout_ms,
                max_in_flight: 1,
                crash_policy: "bounded_restart".into(),
            },
        };
        fs::write(
            source.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let manager = PluginManager::new(root.join("plugins"), "0.1.0");
        let installed = manager.install(&source).unwrap();
        manager.enable(id).unwrap();
        let directory = manager.root().join(id);
        (manager, installed, directory)
    }

    fn response_script(response: &str) -> String {
        format!("#!/bin/sh\nwhile IFS= read -r line; do\n  printf '%s\\n' '{response}'\ndone\n")
    }

    fn correlated_response_script(result: &str) -> String {
        correlated_response_script_with_protocol(PROTOCOL_VERSION_V1, result)
    }

    fn correlated_response_script_with_protocol(protocol_version: u32, result: &str) -> String {
        format!(
            "#!/bin/sh\nprintf 'x\\n' >> starts\nresult='{result}'\n\
             while IFS= read -r line; do\n\
               id=${{line#*\\\"request_id\\\":}}\n\
               id=${{id%%,*}}\n\
               printf '%s\\n' \"{{\\\"protocol_version\\\":{protocol_version},\\\"request_id\\\":$id,\\\"ok\\\":true,\\\"result\\\":$result,\\\"error_code\\\":null}}\"\n\
             done\n"
        )
    }

    fn correlated_error_script(error_code: &str) -> String {
        correlated_error_script_with_protocol(PROTOCOL_VERSION_V1, error_code)
    }

    fn correlated_error_script_with_protocol(protocol_version: u32, error_code: &str) -> String {
        format!(
            "#!/bin/sh\nprintf 'x\\n' >> starts\nwhile IFS= read -r line; do\n\
               printf 'x\\n' >> requests\n\
               id=${{line#*\\\"request_id\\\":}}\n\
               id=${{id%%,*}}\n\
               printf '%s\\n' \"{{\\\"protocol_version\\\":{protocol_version},\\\"request_id\\\":$id,\\\"ok\\\":false,\\\"result\\\":null,\\\"error_code\\\":\\\"{error_code}\\\"}}\"\n\
             done\n"
        )
    }

    fn correlated_error_ok_script(error_code: &str) -> String {
        format!(
            "#!/bin/sh\nprintf 'x\\n' >> starts\nwhile IFS= read -r line; do\n\
               printf 'x\\n' >> requests\n\
               id=${{line#*\\\"request_id\\\":}}\n\
               id=${{id%%,*}}\n\
               printf '%s\\n' \"{{\\\"protocol_version\\\":{PROTOCOL_VERSION_V1},\\\"request_id\\\":$id,\\\"ok\\\":true,\\\"result\\\":null,\\\"error_code\\\":\\\"{error_code}\\\"}}\"\n\
             done\n"
        )
    }

    fn null_response() -> String {
        serde_json::to_string(&ProtocolResponse {
            protocol_version: 1,
            request_id: 1,
            ok: true,
            result: Value::Null,
            error_code: None,
        })
        .unwrap()
    }

    fn inbound_result(id: &str, body_base64: &str) -> Value {
        json!({
            "envelope": {
                "source": id,
                "conversation_id": "conversation",
                "message_id": "message-1",
                "timestamp": 1,
                "sender_hash": "sender-hash",
                "kind": "text",
                "size": 1,
                "reply_to": null,
                "mentions": []
            },
            "body_base64": body_base64
        })
    }

    fn inbound_response(id: &str, body_base64: &str) -> String {
        serde_json::to_string(&ProtocolResponse {
            protocol_version: 1,
            request_id: 1,
            ok: true,
            result: inbound_result(id, body_base64),
            error_code: None,
        })
        .unwrap()
    }

    /// Wait until `path` holds at least one complete line.
    ///
    /// A fixture script opens its output redirection before it writes any
    /// bytes, so the file appears a moment before its content lands. Waiting
    /// for mere existence can therefore observe a freshly created, still
    /// empty file and read it as zero lines, or as an empty pid. Waiting for
    /// a complete line closes that window without trading it for a
    /// fixed-delay race.
    async fn wait_for_file_content(path: &Path) {
        let mut observed = "the file never appeared";
        let ready = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match fs::read_to_string(path) {
                    Ok(text) => {
                        if text.contains('\n') {
                            return;
                        }
                        observed = "the file exists but holds no complete line yet";
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        observed = "the file never appeared";
                    }
                    Err(_) => observed = "the file could not be read",
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            ready.is_ok(),
            "timed out waiting for {} to hold a complete line: {observed}",
            path.display()
        );
    }

    #[tokio::test]
    async fn channel_startup_is_lazy_and_disabled_packages_never_spawn() {
        let temp = tempfile::tempdir().unwrap();
        let script = format!(
            "#!/bin/sh\nprintf 'x\\n' >> starts\n{}",
            response_script(&null_response()).trim_start_matches("#!/bin/sh\n")
        );
        let (manager, installed, directory) = install_script(
            temp.path(),
            "test-channel",
            &script,
            10_000,
            false,
            &[],
            &[],
        );
        let channel =
            PluginChannel::new(installed.clone(), directory.clone(), manager.clone()).unwrap();

        channel.connect().await.unwrap();
        assert!(!directory.join("starts").exists());
        assert!(!channel.info().connected);
        channel.request("noop", json!({})).await.unwrap();
        assert_eq!(fs::read_to_string(directory.join("starts")).unwrap(), "x\n");
        assert!(channel.running.load(Ordering::SeqCst));
        assert!(
            !channel.info().connected,
            "process existence alone must not report platform connectivity"
        );
        channel.shutdown().await;

        let disabled = PluginChannel::new(installed, directory.clone(), manager.clone()).unwrap();
        manager.disable("test-channel").unwrap();
        assert!(disabled.request("noop", json!({})).await.is_err());
        assert_eq!(fs::read_to_string(directory.join("starts")).unwrap(), "x\n");
    }

    #[tokio::test]
    async fn legacy_idle_null_polls_fail_closed_without_restarting_the_child() {
        let temp = tempfile::tempdir().unwrap();
        let script = correlated_response_script("null");
        let (manager, installed, directory) =
            install_script(temp.path(), "idle", &script, 10_000, false, &[], &[]);
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();
        let pump_channel = channel.clone();
        let pump = tokio::spawn(async move { pump_channel.next_event().await });
        // The child spawns lazily on the first poll. Wait for the marker to
        // hold a complete line rather than racing a fixed delay on a loaded
        // machine, and rather than reading a file the shell has created but
        // not written into yet.
        wait_for_file_content(&directory.join("starts")).await;
        assert_eq!(
            fs::read_to_string(directory.join("starts"))
                .unwrap()
                .lines()
                .count(),
            1,
            "normal empty polls must not exhaust the restart budget"
        );
        assert!(
            !channel.info().connected,
            "legacy null polls cannot prove platform connectivity"
        );
        channel.shutdown().await;
        assert!(!channel.info().connected);
        assert!(pump.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn protocol_v2_idle_poll_reports_explicit_connected_state() {
        let temp = tempfile::tempdir().unwrap();
        let result = json!({"connected": true, "event": null}).to_string();
        let script = correlated_response_script_with_protocol(PROTOCOL_VERSION_V2, &result);
        let (manager, installed, directory) = install_script_with_protocol(
            temp.path(),
            "idle-connected",
            &script,
            ScriptInstallOptions {
                timeout_ms: 10_000,
                send: false,
                credentials: &[],
                environment: &[],
                protocol_version: PROTOCOL_VERSION_V2,
            },
        );
        let channel = PluginChannel::new(installed, directory, manager).unwrap();

        let pump_channel = channel.clone();
        let pump = tokio::spawn(async move { pump_channel.next_event().await });
        // The first poll spawns the child and returns the explicit v2 state.
        // Wait for that state instead of racing a fixed delay.
        let connected = tokio::time::timeout(Duration::from_secs(10), async {
            while !channel.info().connected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            connected.is_ok(),
            "an explicit v2 connected idle result must report connectivity"
        );
        channel.shutdown().await;
        assert!(!channel.info().connected);
        assert!(pump.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn protocol_v2_disconnected_or_closed_idle_stays_non_connected() {
        let temp = tempfile::tempdir().unwrap();
        let result = json!({"connected": false, "event": null}).to_string();
        let script = correlated_response_script_with_protocol(PROTOCOL_VERSION_V2, &result);
        let (manager, installed, directory) = install_script_with_protocol(
            temp.path(),
            "idle-disconnected",
            &script,
            ScriptInstallOptions {
                timeout_ms: 10_000,
                send: false,
                credentials: &[],
                environment: &[],
                protocol_version: PROTOCOL_VERSION_V2,
            },
        );
        let channel = PluginChannel::new(installed, directory, manager).unwrap();
        let pump_channel = channel.clone();
        let pump = tokio::spawn(async move { pump_channel.next_event().await });
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!channel.info().connected);
        assert!(
            !pump.is_finished(),
            "a disconnected or closed idle poll remains bounded instead of ending the pump"
        );
        channel.shutdown().await;
        assert!(pump.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn process_exit_after_confirmed_connectivity_clears_state() {
        let temp = tempfile::tempdir().unwrap();
        let event = inbound_result("exit-connected", "eA==").to_string();
        let connected = json!({"connected": true, "event": null}).to_string();
        let result = format!("{{\"connected\":true,\"event\":{event}}}");
        let script = format!(
            "#!/bin/sh\nprintf 'x\\n' >> starts\n\
             while IFS= read -r line; do\n\
               count=0\n\
               if [ -f polls ]; then read count < polls; fi\n\
               count=$((count + 1))\n\
               printf '%s\\n' \"$count\" > polls\n\
               id=${{line#*\\\"request_id\\\":}}\n\
               id=${{id%%,*}}\n\
               if [ \"$count\" -eq 1 ]; then result='{result}'; else result='{connected}'; fi\n\
               printf '%s\\n' \"{{\\\"protocol_version\\\":2,\\\"request_id\\\":$id,\\\"ok\\\":true,\\\"result\\\":$result,\\\"error_code\\\":null}}\"\n\
               if [ \"$count\" -ge 2 ]; then exit 0; fi\n\
             done\n"
        );
        let (manager, installed, directory) = install_script_with_protocol(
            temp.path(),
            "exit-connected",
            &script,
            ScriptInstallOptions {
                timeout_ms: 10_000,
                send: false,
                credentials: &[],
                environment: &[],
                protocol_version: PROTOCOL_VERSION_V2,
            },
        );
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();
        let message = channel.next_event().await.unwrap();
        assert!(channel.info().connected);
        channel.acknowledge(&message.envelope.message_id);

        let pump_channel = channel.clone();
        let pump = tokio::spawn(async move { pump_channel.next_event().await });
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if !channel.info().connected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child exit must clear confirmed connectivity");
        channel.shutdown().await;
        assert!(pump.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn connect_failed_stays_non_connected_and_retries_with_a_bounded_budget() {
        let temp = tempfile::tempdir().unwrap();
        let script = correlated_error_script("connect_failed");
        let (manager, installed, directory) = install_script(
            temp.path(),
            "connect-failed",
            &script,
            10_000,
            false,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();

        let started = Instant::now();
        let message = tokio::time::timeout(Duration::from_secs(10), channel.next_event())
            .await
            .unwrap();
        assert!(message.is_none());
        assert!(started.elapsed() >= RETRY_BASE);
        assert!(!channel.info().connected);
        assert_eq!(
            fs::read_to_string(directory.join("starts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(
            fs::read_to_string(directory.join("requests"))
                .unwrap()
                .lines()
                .count(),
            MAX_ATTEMPTS - 1
        );
        {
            let state = channel.state.lock().await;
            assert_eq!(state.attempts.len(), MAX_ATTEMPTS);
            assert!(state.terminal);
        }

        assert!(channel.next_event().await.is_none());
        assert_eq!(
            fs::read_to_string(directory.join("requests"))
                .unwrap()
                .lines()
                .count(),
            MAX_ATTEMPTS - 1
        );
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn invalid_credentials_are_terminal_and_never_report_connected() {
        let temp = tempfile::tempdir().unwrap();
        let script = correlated_error_script("invalid_credential");
        let (manager, installed, directory) = install_script(
            temp.path(),
            "invalid-credential",
            &script,
            10_000,
            false,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();

        assert!(
            tokio::time::timeout(Duration::from_secs(10), channel.next_event())
                .await
                .unwrap()
                .is_none()
        );
        assert!(!channel.info().connected);
        assert_eq!(
            fs::read_to_string(directory.join("starts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(
            fs::read_to_string(directory.join("requests"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        {
            let state = channel.state.lock().await;
            assert_eq!(state.attempts.len(), 1);
            assert!(state.terminal);
        }

        assert!(matches!(
            channel
                .request("channel.next_event", json!({"wait_ms": 1_000}))
                .await,
            Err(EmoError::Unavailable)
        ));
        assert_eq!(
            fs::read_to_string(directory.join("requests"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn ok_true_with_an_error_code_is_terminal_and_stops_the_child() {
        let temp = tempfile::tempdir().unwrap();
        let script = correlated_error_ok_script("invalid_credential");
        let (manager, installed, directory) = install_script(
            temp.path(),
            "conflicting-ok-error-code",
            &script,
            10_000,
            false,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();

        assert!(
            tokio::time::timeout(Duration::from_secs(10), channel.next_event())
                .await
                .unwrap()
                .is_none(),
            "a non-null error code must not be treated as an idle success"
        );
        assert!(!channel.info().connected);
        assert_eq!(
            fs::read_to_string(directory.join("starts"))
                .unwrap()
                .lines()
                .count(),
            1,
            "the child must be stopped instead of respawned"
        );
        assert_eq!(
            fs::read_to_string(directory.join("requests"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        {
            let state = channel.state.lock().await;
            assert_eq!(state.attempts.len(), 1);
            assert!(state.terminal);
        }

        assert!(matches!(
            channel
                .request("channel.next_event", json!({"wait_ms": 1_000}))
                .await,
            Err(EmoError::Unavailable)
        ));
        assert_eq!(
            fs::read_to_string(directory.join("requests"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn oversized_inbound_identifiers_are_rejected_and_never_retained() {
        let temp = tempfile::tempdir().unwrap();
        let mut result = inbound_result("oversized", "eA==");
        result["envelope"]["message_id"] = json!("m".repeat(1024 * 1024));
        let result = result.to_string();
        let (manager, installed, directory) = install_script(
            temp.path(),
            "oversized",
            &correlated_response_script(&result),
            10_000,
            false,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();

        assert!(
            tokio::time::timeout(Duration::from_secs(10), channel.next_event())
                .await
                .unwrap()
                .is_none(),
            "an oversized identifier must not be delivered as an event"
        );
        assert!(
            channel.seen.lock().unwrap().0.is_empty(),
            "an oversized identifier must never be retained"
        );
        assert!(!channel.info().connected);
        assert_eq!(
            fs::read_to_string(directory.join("starts"))
                .unwrap()
                .lines()
                .count(),
            MAX_ATTEMPTS
        );
        channel.shutdown().await;
    }

    /// Read the dedupe table's retained key counts under the synchronous lock.
    ///
    /// Keeping the guard inside a synchronous helper ensures that no
    /// `std::sync::MutexGuard` is ever live across an await point in the caller.
    fn dedupe_stats(channel: &PluginChannel) -> (usize, usize) {
        let seen = channel.seen.lock().unwrap();
        (seen.0.len(), seen.1.len())
    }

    #[tokio::test]
    async fn dedupe_retains_bounded_bytes_for_oversized_identifiers() {
        let temp = tempfile::tempdir().unwrap();
        let (manager, installed, directory) = install_script(
            temp.path(),
            "dedupe-budget",
            &correlated_response_script("null"),
            10_000,
            false,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();

        // Simulate a hostile adapter delivering identifiers far larger than
        // the envelope limit. Each id is dropped after hashing; only the
        // fixed-size digest may survive in the dedupe structure.
        for index in 0..DEDUPE_CAPACITY {
            let oversized = format!("{index}-{}", "m".repeat(64 * 1024));
            channel.remember(&oversized);
        }

        let (entries, order) = dedupe_stats(&channel);
        assert_eq!(entries, DEDUPE_CAPACITY);
        assert_eq!(order, DEDUPE_CAPACITY);
        let retained =
            entries * std::mem::size_of::<DedupeKey>() + order * std::mem::size_of::<DedupeKey>();
        assert!(
            retained <= DEDUPE_BYTE_BUDGET,
            "dedupe retained {retained} bytes, budget is {DEDUPE_BYTE_BUDGET}"
        );
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn repeated_spawn_failures_are_charged_and_backed_off() {
        let temp = tempfile::tempdir().unwrap();
        let script = "#!/definitely/missing/emo-plugin-interpreter\n";
        let (manager, installed, directory) = install_script(
            temp.path(),
            "spawn-failure",
            script,
            10_000,
            false,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();

        let started = Instant::now();
        let message = tokio::time::timeout(Duration::from_secs(10), channel.next_event())
            .await
            .unwrap();
        assert!(message.is_none());
        assert!(started.elapsed() >= RETRY_BASE + (RETRY_BASE * 2));
        assert!(!channel.info().connected);
        {
            let state = channel.state.lock().await;
            assert_eq!(state.attempts.len(), MAX_ATTEMPTS);
            assert!(state.terminal);
        }
        assert!(matches!(
            channel.request("noop", json!({})).await,
            Err(EmoError::Unavailable)
        ));
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn package_validation_failures_are_terminal_without_repeated_hashing() {
        for remove_entrypoint in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let id = if remove_entrypoint {
                "missing-entrypoint"
            } else {
                "tampered-entrypoint"
            };
            let (manager, installed, directory) = install_script(
                temp.path(),
                id,
                "#!/bin/sh\nexit 0\n",
                10_000,
                false,
                &[],
                &[],
            );
            let entrypoint = directory.join(&installed.manifest.entrypoint);
            if remove_entrypoint {
                fs::remove_file(&entrypoint).unwrap();
            } else {
                fs::write(&entrypoint, b"tampered executable").unwrap();
            }
            let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();

            assert!(
                tokio::time::timeout(Duration::from_secs(10), channel.next_event())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(!channel.info().connected);
            {
                let state = channel.state.lock().await;
                assert_eq!(state.attempts.len(), 1);
                assert!(state.terminal);
            }
            assert!(matches!(
                channel.request("noop", json!({})).await,
                Err(EmoError::Unavailable)
            ));
            {
                let state = channel.state.lock().await;
                assert_eq!(state.attempts.len(), 1);
            }
            channel.shutdown().await;
        }
    }

    #[tokio::test]
    async fn request_timeout_is_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let script = "#!/bin/sh\nwhile IFS= read -r line; do :; done\n";
        let (manager, installed, directory) =
            install_script(temp.path(), "timeout", script, 50, false, &[], &[]);
        let channel = PluginChannel::new(installed, directory, manager).unwrap();
        let started = Instant::now();
        let error = channel.request("noop", json!({})).await.unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn crashes_are_isolated_and_restart_budget_is_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let script = "#!/bin/sh\nprintf 'x\\n' >> starts\nexit 0\n";
        let (manager, installed, directory) =
            install_script(temp.path(), "crash", script, 10_000, false, &[], &[]);
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();
        for _ in 0..MAX_ATTEMPTS {
            assert!(channel.request("noop", json!({})).await.is_err());
        }
        assert!(matches!(
            channel.request("noop", json!({})).await,
            Err(EmoError::Unavailable)
        ));
        assert_eq!(
            fs::read_to_string(directory.join("starts"))
                .unwrap()
                .lines()
                .count(),
            MAX_ATTEMPTS
        );
        channel.shutdown().await;
    }

    #[test]
    fn json_string_zeroization_clears_nested_sensitive_values() {
        let mut value = json!({
            "text_base64": "c2VjcmV0",
            "nested": ["another-secret", {"message": "third-secret"}],
            "metadata": 7
        });
        zeroize_json_strings(&mut value);
        assert_eq!(value["text_base64"], "");
        assert_eq!(value["nested"][0], "");
        assert_eq!(value["nested"][1]["message"], "");
        assert_eq!(value["metadata"], 7);
    }

    #[test]
    fn frame_limit_includes_the_newline() {
        let mut request = ProtocolRequest {
            protocol_version: 1,
            request_id: 1,
            method: "noop".into(),
            params: json!({"padding": ""}),
        };
        let base = serde_json::to_vec(&request).unwrap().len();
        request.params = json!({"padding": "x".repeat(MAX_FRAME_BYTES - 1 - base)});
        assert_eq!(
            serde_json::to_vec(&request).unwrap().len(),
            MAX_FRAME_BYTES - 1
        );
        assert!(encode_request(&request).is_ok());
        request.params = json!({"padding": "x".repeat(MAX_FRAME_BYTES - base)});
        assert!(matches!(
            encode_request(&request),
            Err(EmoError::MessageTooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn send_reference_must_match_the_authorized_request() {
        let temp = tempfile::tempdir().unwrap();
        let response = serde_json::to_string(&ProtocolResponse {
            protocol_version: 1,
            request_id: 1,
            ok: true,
            result: json!({
                "channel": "send-check",
                "conversation_id": "wrong",
                "message_id": "message-1",
                "timestamp": 1,
                "size": 1
            }),
            error_code: None,
        })
        .unwrap();
        let (manager, installed, directory) = install_script(
            temp.path(),
            "send-check",
            &response_script(&response),
            10_000,
            true,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory, manager).unwrap();
        let error = channel
            .send_text("right", &SecretBytes::from_text("x"), None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("outside the authorized request"));
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn successful_send_confirms_platform_connectivity() {
        let temp = tempfile::tempdir().unwrap();
        let result = json!({
            "channel": "send-connected",
            "conversation_id": "conversation",
            "message_id": "message-1",
            "timestamp": 1,
            "size": 1
        })
        .to_string();
        let (manager, installed, directory) = install_script(
            temp.path(),
            "send-connected",
            &correlated_response_script(&result),
            10_000,
            true,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory, manager).unwrap();
        assert!(!channel.info().connected);
        channel
            .send_text("conversation", &SecretBytes::from_text("x"), None)
            .await
            .unwrap();
        assert!(channel.info().connected);
        channel.shutdown().await;
        assert!(!channel.info().connected);
    }

    #[tokio::test]
    async fn child_environment_contains_only_base_and_declared_variables() {
        const CREDENTIAL: &str = "EMO_PLUGIN_HOST_TEST_CREDENTIAL";
        const CONFIG: &str = "EMO_PLUGIN_HOST_TEST_CONFIG";
        const UNDECLARED: &str = "EMO_PLUGIN_HOST_TEST_UNDECLARED";
        unsafe {
            std::env::set_var(CREDENTIAL, "credential-fixture");
            std::env::set_var(CONFIG, "config-fixture");
            std::env::set_var(UNDECLARED, "must-not-leak");
        }
        let temp = tempfile::tempdir().unwrap();
        let script = format!(
            "#!/bin/sh\n[ \"${CREDENTIAL}\" = credential-fixture ] || exit 1\n\
             [ \"${CONFIG}\" = config-fixture ] || exit 1\n\
             [ -z \"${{{UNDECLARED}+x}}\" ] || exit 1\n{}",
            response_script(&null_response()).trim_start_matches("#!/bin/sh\n")
        );
        let result = async {
            let (manager, installed, directory) = install_script(
                temp.path(),
                "environment",
                &script,
                10_000,
                false,
                &[CREDENTIAL],
                &[CONFIG],
            );
            let channel = PluginChannel::new(installed, directory, manager).unwrap();
            let result = channel.request("noop", json!({})).await;
            channel.shutdown().await;
            result
        }
        .await;
        unsafe {
            std::env::remove_var(CREDENTIAL);
            std::env::remove_var(CONFIG);
            std::env::remove_var(UNDECLARED);
        }
        result.unwrap();
    }

    #[tokio::test]
    async fn application_rejections_are_redacted_without_restarting_the_child() {
        let temp = tempfile::tempdir().unwrap();
        let response = serde_json::to_string(&ProtocolResponse {
            protocol_version: 1,
            request_id: 1,
            ok: false,
            result: Value::Null,
            error_code: Some("sensitive-fixture".into()),
        })
        .unwrap();
        let script = format!(
            "#!/bin/sh\nprintf 'x\\n' >> starts\n{}",
            response_script(&response).trim_start_matches("#!/bin/sh\n")
        );
        let (manager, installed, directory) =
            install_script(temp.path(), "redacted", &script, 10_000, true, &[], &[]);
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();
        let error = channel
            .send_text("conversation", &SecretBytes::from_text("x"), None)
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("sensitive-fixture"));
        assert!(!channel.info().connected);
        assert_eq!(
            fs::read_to_string(directory.join("starts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        channel.shutdown().await;
    }

    async fn assert_invalid_inbound_restarts(
        id: &str,
        invalid_body: &str,
        valid_envelope: bool,
        kind: &str,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let envelope = if valid_envelope {
            json!({
                "source": id,
                "conversation_id": "conversation",
                "message_id": "message-1",
                "timestamp": 1,
                "sender_hash": "sender-hash",
                "kind": kind,
                "size": 1,
                "reply_to": null,
                "mentions": []
            })
        } else {
            json!({})
        };
        let invalid = serde_json::to_string(&ProtocolResponse {
            protocol_version: 1,
            request_id: 1,
            ok: true,
            result: json!({"envelope": envelope, "body_base64": invalid_body}),
            error_code: None,
        })
        .unwrap();
        let valid = inbound_response(id, "eA==");
        let script = format!(
            "#!/bin/sh\ncount=0\nif [ -f starts ]; then read count < starts; fi\n\
             count=$((count + 1))\nprintf '%s\\n' \"$count\" > starts\n\
             while IFS= read -r line; do\n\
               if [ \"$count\" -eq 1 ]; then printf '%s\\n' '{invalid}'; \
               else printf '%s\\n' '{valid}'; fi\n\
             done\n"
        );
        let (manager, installed, directory) =
            install_script(temp.path(), id, &script, 10_000, false, &[], &[]);
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();
        let message = tokio::time::timeout(Duration::from_secs(10), channel.next_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message.body.as_bytes(), b"x");
        assert!(channel.info().connected);
        assert_eq!(
            fs::read_to_string(directory.join("starts")).unwrap().trim(),
            "2"
        );
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn malformed_inbound_response_restarts_without_ending_the_pump() {
        assert_invalid_inbound_restarts("malformed", "eA==", false, "text").await;
    }

    #[tokio::test]
    async fn invalid_inbound_base64_restarts_without_ending_the_pump() {
        assert_invalid_inbound_restarts("base64", "%%%", true, "text").await;
    }

    #[tokio::test]
    async fn non_text_inbound_response_restarts_without_ending_the_pump() {
        assert_invalid_inbound_restarts("non-text", "eA==", true, "file").await;
    }

    #[tokio::test]
    async fn duplicate_message_ids_are_suppressed_without_restarting() {
        let temp = tempfile::tempdir().unwrap();
        let result = inbound_result("dedupe", "eA==").to_string();
        let (manager, installed, directory) = install_script(
            temp.path(),
            "dedupe",
            &correlated_response_script(&result),
            10_000,
            false,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();
        let message = channel.next_event().await.unwrap();
        channel.acknowledge(&message.envelope.message_id);
        channel.stop_for_protocol_failure().await;

        let pump_channel = channel.clone();
        let pump = tokio::spawn(async move { pump_channel.next_event().await });
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let starts = fs::read_to_string(directory.join("starts"))
                    .unwrap()
                    .lines()
                    .count();
                if starts == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            !pump.is_finished(),
            "duplicate events must keep polling instead of ending the pump"
        );
        channel.shutdown().await;
        assert!(pump.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn unacknowledged_event_is_redelivered_before_accepted_duplicates_are_suppressed() {
        let temp = tempfile::tempdir().unwrap();
        let result = inbound_result("redelivery", "eA==").to_string();
        let (manager, installed, directory) = install_script(
            temp.path(),
            "redelivery",
            &correlated_response_script(&result),
            10_000,
            false,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();

        // Simulate transient daemon rejection: receiving the event does not
        // acknowledge it, so the next platform redelivery remains retryable.
        let first = channel.next_event().await.unwrap();
        let second = channel.next_event().await.unwrap();
        assert_eq!(first.envelope.message_id, second.envelope.message_id);

        // Once the daemon accepts the event, later duplicates are suppressed.
        channel.acknowledge(&first.envelope.message_id);
        let pump_channel = channel.clone();
        let pump = tokio::spawn(async move { pump_channel.next_event().await });
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !pump.is_finished(),
            "an accepted duplicate must keep polling instead of ending the pump"
        );
        channel.shutdown().await;
        assert!(pump.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn shutdown_interrupts_in_flight_io_and_reaps_the_child() {
        let temp = tempfile::tempdir().unwrap();
        let script =
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > pid\nwhile IFS= read -r line; do :; done\n";
        let (manager, installed, directory) =
            install_script(temp.path(), "shutdown", script, 5_000, false, &[], &[]);
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();
        let request_channel = channel.clone();
        let request = tokio::spawn(async move { request_channel.request("noop", json!({})).await });
        // The fixture writes its pid with a `>` redirection, so the file appears
        // before the pid lands. Waiting for a complete line keeps the reaping
        // assertion from passing vacuously against an empty pid.
        wait_for_file_content(&directory.join("pid")).await;
        let started = Instant::now();
        channel.shutdown().await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(request.await.unwrap().is_err());
        let pid = fs::read_to_string(directory.join("pid")).unwrap();
        let alive = std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.trim())
            .status()
            .unwrap()
            .success();
        assert!(
            !alive,
            "plugin child must be reaped before shutdown returns"
        );
    }

    #[tokio::test]
    async fn shutdown_reaps_the_child_even_when_the_runtime_lock_is_stuck() {
        let temp = tempfile::tempdir().unwrap();
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > pid\n{}",
            response_script(&null_response()).trim_start_matches("#!/bin/sh\n")
        );
        let (manager, installed, directory) = install_script(
            temp.path(),
            "stuck-shutdown",
            &script,
            10_000,
            false,
            &[],
            &[],
        );
        let channel = PluginChannel::new(installed, directory.clone(), manager).unwrap();
        channel.request("noop", json!({})).await.unwrap();
        channel.connected.store(true, Ordering::SeqCst);
        let pid = fs::read_to_string(directory.join("pid")).unwrap();
        let state = channel.state.lock().await;
        channel.shutdown().await;
        drop(state);
        let alive = std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.trim())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "shutdown fallback must not orphan a plugin child");
        assert!(!channel.info().connected);
        channel.stop_for_protocol_failure().await;
    }
}
