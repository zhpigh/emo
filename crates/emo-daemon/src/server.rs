use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use emo_core::{
    ApprovalEngine, CollabEngine, DispatchEngine, DispatchOutcome, ResponderEngine, RingBuffer,
    RosterEngine, RosterSyncOutcome, UnpinOutcome, canonical_target, constant_time_eq,
    generate_hex_token, now_unix_ms,
};
use emo_proto::{
    Actor, ActorKind, ChannelStatus, DeliveryStatus, IpcCommand, IpcRequest, IpcResponse,
    MAX_FRAME_BYTES, MessageView, PROTOCOL_VERSION, ResponderPolicy, ResponderScope, RosterSource,
    SessionState, sanitize_avatar_data_uri,
};
use emo_store::FactStore;
use fs2::FileExt;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(windows)]
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::Notify;
use zeroize::Zeroizing;

use crate::mobile_transport::MobileListenerManager;
use crate::pairing::{ConsumedPairingSession, PairingManager};
use crate::paths::{DaemonMeta, current_exe_sha256, write_private_file_atomic};
use crate::plugin_host::{PluginHost, read_bounded_line};
use crate::plugin_mgmt::{disable_plugin, enable_plugin};
use crate::secrets::{clear_plugin_secrets, set_plugin_secrets};
use crate::{DaemonError, EmoHome};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub home: EmoHome,
}

const MAX_LIVE_VISUAL_CACHE: usize = 512;

/// Strictly in-memory visual metadata cache (avatars + group owner info).
/// NEVER persisted to SQLite or disk.
#[derive(Debug, Clone, Default)]
struct LiveVisualMeta {
    avatar: Option<String>,
    owner_name: Option<String>,
    owner_avatar: Option<String>,
}

#[derive(Default)]
struct LiveVisualCache {
    entries: HashMap<(String, String), LiveVisualMeta>,
    order: VecDeque<(String, String)>,
}

impl LiveVisualCache {
    fn upsert(
        &mut self,
        channel: &str,
        id: &str,
        avatar: Option<&str>,
        owner_name: Option<&str>,
        owner_avatar: Option<&str>,
    ) {
        let clean_avatar = avatar.and_then(sanitize_avatar_data_uri);
        let clean_owner_avatar = owner_avatar.and_then(sanitize_avatar_data_uri);
        let clean_owner_name = owner_name
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .map(str::to_owned);
        if clean_avatar.is_none() && clean_owner_name.is_none() && clean_owner_avatar.is_none() {
            return;
        }
        let key = (channel.to_owned(), id.to_owned());
        let is_new = !self.entries.contains_key(&key);
        let slot = self.entries.entry(key.clone()).or_default();
        if let Some(av) = clean_avatar {
            slot.avatar = Some(av);
        }
        if let Some(on) = clean_owner_name {
            slot.owner_name = Some(on);
        }
        if let Some(oa) = clean_owner_avatar {
            slot.owner_avatar = Some(oa);
        }
        if is_new {
            self.order.push_back(key);
            while self.order.len() > MAX_LIVE_VISUAL_CACHE {
                if let Some(old) = self.order.pop_front() {
                    self.entries.remove(&old);
                }
            }
        }
    }

    fn get(&self, channel: &str, id: &str) -> Option<&LiveVisualMeta> {
        self.entries.get(&(channel.to_owned(), id.to_owned()))
    }

    fn has_channel(&self, channel: &str) -> bool {
        self.entries.keys().any(|(ch, _)| ch == channel)
    }
}

struct CoreState {
    ring: RingBuffer,
    approvals: ApprovalEngine,
    collab: CollabEngine,
    roster: RosterEngine,
    responder: ResponderEngine,
    dispatch: DispatchEngine,
    pairing: PairingManager,
    live_visuals: LiveVisualCache,
    store: FactStore,
}

impl CoreState {
    /// Projects a ring message for `actor`, granting `SourceBody` when either:
    /// 1. Stage 2 `CollabEngine` grants `SourceBody`, OR
    /// 2. The owner explicitly configured an `AutoReply` or `RequireApproval` responder rule
    ///    whose `harness` matches `actor.id` for `(channel, conversation_id)` and no other AI
    ///    holds an active session on that conversation.
    fn project_ring_message(&self, actor: &Actor, entry: &emo_core::RingEntry) -> MessageView {
        let mut view = self.collab.project_message(actor, entry);
        if view.text.is_none()
            && self.responder_grants_visibility(
                actor,
                &entry.envelope.source,
                &entry.envelope.conversation_id,
                Some(&entry.envelope.sender_hash),
            )
        {
            view.text = Some(entry.text.to_string());
        }
        view
    }

    fn project_fetched_message(&self, actor: &Actor, view: MessageView) -> MessageView {
        let orig_text = view.text.clone();
        let mut projected = self.collab.project_message_view(actor, view);
        if projected.text.is_none()
            && self.responder_grants_visibility(
                actor,
                &projected.envelope.source,
                &projected.envelope.conversation_id,
                Some(&projected.envelope.sender_hash),
            )
        {
            projected.text = orig_text;
        }
        projected
    }

    fn responder_grants_visibility(
        &self,
        actor: &Actor,
        channel: &str,
        conversation_id: &str,
        contact_id: Option<&str>,
    ) -> bool {
        if actor.kind != ActorKind::Agent {
            return false;
        }
        if self
            .collab
            .active_ai_actor_for(channel, conversation_id)
            .is_some_and(|assigned| assigned != actor.id)
        {
            return false;
        }
        let eff = self
            .responder
            .resolve(Some(channel), Some(conversation_id), contact_id, None);
        eff.policy != ResponderPolicy::ManualOnly
            && ResponderEngine::actor_matches_harness(&actor.id, &eff.harness)
    }
}

fn persist_dispatch_outcome(
    store: &FactStore,
    roster: &mut RosterEngine,
    channels: &[ChannelStatus],
    outcome: &DispatchOutcome,
    now_ms: i64,
) {
    if let Err(err) = store.upsert_goal(&outcome.goal) {
        tracing::warn!(error = %err, "failed to persist goal metadata");
    }
    for receipt in &outcome.receipts {
        if let Err(err) = store.record_step_receipt(receipt) {
            tracing::warn!(error = %err, "failed to persist step receipt metadata");
        }
    }
    if let Some(ref receipt) = outcome.receipt
        && !outcome
            .receipts
            .iter()
            .any(|r| r.receipt_id == receipt.receipt_id)
        && let Err(err) = store.record_step_receipt(receipt)
    {
        tracing::warn!(error = %err, "failed to persist step receipt metadata");
    }
    for approval in &outcome.pending_approvals {
        if let Err(err) = store.upsert_approval(approval) {
            tracing::warn!(error = %err, "failed to persist goal approval metadata");
        }
    }
    if let Some(ref approval) = outcome.pending_approval
        && !outcome
            .pending_approvals
            .iter()
            .any(|a| a.approval_id == approval.approval_id)
        && let Err(err) = store.upsert_approval(approval)
    {
        tracing::warn!(error = %err, "failed to persist goal approval metadata");
    }
    for session in &outcome.created_or_updated_sessions {
        let _ = store.upsert_session(session);
        // HARD INVARIANT: any Stage 3 dispatch assigning an AI actor to a conversation
        // MUST auto-surface that conversation in the managed roster with its channel badge.
        if session.state != SessionState::Resolved
            && let Some(ref actor_id) = session.assigned_actor_id
            && !actor_id.eq_ignore_ascii_case("human")
        {
            let display_name = channels
                .iter()
                .find(|c| c.channel_id == session.channel)
                .map(|c| c.display_name.as_str())
                .unwrap_or(&session.channel);
            if let Ok(entry) = roster.surface_ai_takeover(
                &session.channel,
                display_name,
                &session.conversation_id,
                None,
                None,
                None,
                actor_id,
                now_ms,
            ) {
                let _ = store.upsert_roster_entry(&entry);
            }
        }
    }
    for step in &outcome.dispatched_steps {
        // HARD INVARIANT: every Stage 3 step dispatched onto a `(channel, conversation_id)`
        // MUST immediately surface in the Stage 2 managed roster with its source channel badge
        // and active AI actor — even when reusing an existing session or retrying.
        if let (Some(ch), Some(tgt), Some(actor_id)) = (
            step.selected_channel.as_deref(),
            step.selected_target.as_deref(),
            step.assigned_actor_id.as_deref(),
        ) && !actor_id.eq_ignore_ascii_case("human")
        {
            let display_name = channels
                .iter()
                .find(|c| c.channel_id == ch)
                .map(|c| c.display_name.as_str())
                .unwrap_or(ch);
            if let Ok(entry) = roster.surface_ai_takeover(
                ch,
                display_name,
                tgt,
                None,
                None,
                None,
                actor_id,
                now_ms,
            ) {
                let _ = store.upsert_roster_entry(&entry);
            }
        }
    }
    for handoff in &outcome.recorded_handoffs {
        let _ = store.record_handoff(handoff);
    }
}

pub(crate) struct DaemonRuntime {
    home: EmoHome,
    token: Zeroizing<String>,
    exe_sha256: Option<String>,
    started_at_ms: i64,
    started_instant: tokio::time::Instant,
    core: Arc<StdMutex<CoreState>>,
    plugins: Arc<PluginHost>,
    mobile_listener: MobileListenerManager,
    inbound_notify: Arc<Notify>,
    shutdown_notify: Arc<Notify>,
}

impl DaemonRuntime {
    pub(crate) fn consume_pairing_code(
        &self,
        provided_code: &str,
        now_ms: u64,
    ) -> Option<ConsumedPairingSession> {
        let mut guard = self.core.lock().expect("core lock poisoned");
        guard.pairing.consume_by_code(provided_code, now_ms)
    }
}

/// Build a deduplicated `PATH` ensuring standard macOS/Unix user and Homebrew
/// binary directories (`/opt/homebrew/bin`, `/usr/local/bin`, `$HOME/.local/bin`,
/// `$HOME/.emo/bin`) are present alongside existing `PATH` entries.
///
/// When `emo-daemon` is started by a Finder-launched `emo.app`, the inherited
/// `PATH` is minimal (`/usr/bin:/bin:/usr/sbin:/sbin`), which omits Homebrew
/// tools such as `/opt/homebrew/bin/lark-cli`.
pub fn augmented_path() -> OsString {
    let existing = std::env::var_os("PATH");
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    augmented_path_from(existing.as_deref(), home.as_deref())
}

pub fn augmented_path_from(existing_path: Option<&OsStr>, home_dir: Option<&Path>) -> OsString {
    #[cfg(unix)]
    {
        use std::collections::HashSet;

        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut push_unique = |dir: PathBuf| {
            if !dir.as_os_str().is_empty() && seen.insert(dir.clone()) {
                dirs.push(dir);
            }
        };

        let mut had_existing = false;
        if let Some(raw) = existing_path {
            for dir in std::env::split_paths(raw) {
                if !dir.as_os_str().is_empty() {
                    had_existing = true;
                    push_unique(dir);
                }
            }
        }

        push_unique(PathBuf::from("/opt/homebrew/bin"));
        push_unique(PathBuf::from("/usr/local/bin"));
        if let Some(home) = home_dir {
            push_unique(home.join(".local").join("bin"));
            push_unique(home.join(".emo").join("bin"));
        }
        if !had_existing {
            for sys_dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
                push_unique(PathBuf::from(sys_dir));
            }
        }

        std::env::join_paths(dirs).unwrap_or_else(|_| existing_path.unwrap_or_default().to_owned())
    }
    #[cfg(not(unix))]
    {
        let _ = home_dir;
        existing_path.unwrap_or_default().to_owned()
    }
}

/// Reads resident set size (RSS) in KiB for `pid` without `unsafe` code.
pub fn read_process_rss_kb(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) {
            for line in status.lines() {
                if let Some(kb) = line
                    .strip_prefix("VmRSS:")
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|s| s.parse().ok())
                {
                    return Some(kb);
                }
            }
        }
    }
    #[cfg(unix)]
    {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            return text.trim().parse::<u64>().ok();
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
    None
}

pub fn current_process_rss_kb() -> Option<u64> {
    read_process_rss_kb(std::process::id())
}

pub async fn run_daemon(config: DaemonConfig) -> Result<(), DaemonError> {
    config.home.ensure_private_dirs()?;

    // Acquire exclusive lock for this EMO_HOME before touching socket or token.
    let lock_file = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(config.home.lock_path())?;
    lock_file
        .try_lock_exclusive()
        .map_err(|_| DaemonError::AlreadyRunning)?;

    let store = FactStore::open(config.home.facts_db_path())?;

    // Rotated per-start 256-bit capability token stored in 0600 file.
    let token = Zeroizing::new(generate_hex_token(32));
    write_private_file_atomic(&config.home.token_path(), token.as_bytes())?;

    // Write daemon PID file and startup metadata (0600) inside $EMO_HOME/run/.
    let started_at_ms = now_unix_ms();
    let exe_sha256 = current_exe_sha256();
    let pid_text = format!("{}\n", std::process::id());
    write_private_file_atomic(&config.home.pid_path(), pid_text.as_bytes())?;
    let meta = DaemonMeta {
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        exe_sha256: exe_sha256.clone(),
        started_at_ms,
    };
    if let Ok(meta_bytes) = serde_json::to_vec(&meta) {
        let _ = write_private_file_atomic(&config.home.meta_path(), &meta_bytes);
    }

    // Clean any stale socket marker only after acquiring exclusive home lock.
    let sock_path = config.home.socket_path();
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    #[cfg(unix)]
    let listener = {
        use std::os::unix::fs::PermissionsExt;
        let l = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
        l
    };
    #[cfg(windows)]
    let (pipe_name, mut pipe_server) = {
        let name = config.home.windows_pipe_name();
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)?;
        write_private_file_atomic(&sock_path, name.as_bytes())?;
        (name, server)
    };

    let mut roster = RosterEngine::new();
    match store.load_roster_entries() {
        Ok(entries) => roster.load(entries),
        Err(err) => tracing::warn!(error = %err, "failed to load persisted roster_facts"),
    }

    let mut responder = ResponderEngine::new();
    match store.load_responder_rules() {
        Ok(rules) => responder.load(rules),
        Err(err) => tracing::warn!(error = %err, "failed to load persisted responder_rules"),
    }

    let core = Arc::new(StdMutex::new(CoreState {
        ring: RingBuffer::default(),
        approvals: ApprovalEngine::new(),
        collab: CollabEngine::new(),
        roster,
        responder,
        dispatch: DispatchEngine::new(),
        pairing: PairingManager::new(&config.home.root().display().to_string()),
        live_visuals: LiveVisualCache::default(),
        store,
    }));
    let inbound_notify = Arc::new(Notify::new());

    let core_for_cb = Arc::clone(&core);
    let notify_for_cb = Arc::clone(&inbound_notify);
    let inbound_cb = Arc::new(
        move |envelope: emo_proto::Envelope, text: String, channel_display_name: String| {
            let mut guard = core_for_cb.lock().expect("core lock poisoned");
            let fp_ts = if envelope.timestamp_ms > 0 {
                envelope.timestamp_ms
            } else {
                now_unix_ms()
            };
            let known_ai_actors: Vec<String> = guard
                .dispatch
                .list_actors(fp_ts)
                .into_iter()
                .map(|a| a.actor_id)
                .collect();
            let routing = guard.responder.evaluate_inbound(
                &envelope.source,
                &envelope.conversation_id,
                &envelope.message_id,
                &envelope.sender_hash,
                &text,
                &known_ai_actors,
                fp_ts,
            );
            // HARD INVARIANT: Stage 2 Auto-Surface whenever cascading AI responder activates
            // (`require_approval`, `auto_reply`, or `circuit_breaker_tripped`).
            if routing.should_auto_surface
                && let Some(ref identity) = routing.takeover_identity
                && let Ok(entry) = guard.roster.surface_ai_takeover(
                    &envelope.source,
                    &channel_display_name,
                    &envelope.conversation_id,
                    None,
                    None,
                    None,
                    identity,
                    fp_ts,
                )
                && let Err(err) = guard.store.upsert_roster_entry(&entry)
            {
                tracing::warn!(
                    error = %err,
                    "failed to persist auto-surfaced inbound responder roster entry"
                );
            }
            if let Some(seq) = guard.ring.push(envelope.clone(), text) {
                if let Err(err) = guard.store.record_inbound(&envelope) {
                    tracing::warn!(error = %err, "failed to record inbound task_fact");
                }
                tracing::debug!(
                    seq = seq,
                    channel = %envelope.source,
                    conversation = %envelope.conversation_id,
                    message_id = %envelope.message_id,
                    size = envelope.size,
                    responder_policy = routing.effective_policy.as_str(),
                    auto_surfaced = routing.should_auto_surface,
                    circuit_breaker_tripped = routing.circuit_breaker_tripped,
                    "ingested inbound message metadata"
                );
                notify_for_cb.notify_waiters();
            }
        },
    );

    let plugins = Arc::new(PluginHost::new(config.home.clone(), inbound_cb));
    plugins.reload().await?;

    let shutdown_notify = Arc::new(Notify::new());
    let runtime = Arc::new(DaemonRuntime {
        home: config.home.clone(),
        token,
        exe_sha256,
        started_at_ms,
        started_instant: tokio::time::Instant::now(),
        core,
        plugins,
        mobile_listener: MobileListenerManager::new(),
        inbound_notify,
        shutdown_notify: Arc::clone(&shutdown_notify),
    });

    tracing::info!(
        socket = %sock_path.display(),
        pid = std::process::id(),
        "emo-daemon listening on private Unix socket"
    );

    let shutdown_signal = async {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
                _ = shutdown_notify.notified() => {}
            }
        }
        #[cfg(not(unix))]
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = shutdown_notify.notified() => {}
            }
        }
    };

    tokio::pin!(shutdown_signal);

    #[cfg(unix)]
    loop {
        tokio::select! {
            _ = &mut shutdown_signal => {
                tracing::info!("emo-daemon shutting down");
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let rt = Arc::clone(&runtime);
                        tokio::spawn(async move {
                            if let Err(err) = handle_connection(stream, rt).await {
                                tracing::debug!(error = %err, "IPC connection closed with error");
                            }
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "IPC accept error");
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    loop {
        tokio::select! {
            _ = &mut shutdown_signal => {
                tracing::info!("emo-daemon shutting down");
                break;
            }
            accepted = pipe_server.connect() => {
                match accepted {
                    Ok(()) => {
                        let connected = pipe_server;
                        match ServerOptions::new()
                            .reject_remote_clients(true)
                            .create(&pipe_name)
                        {
                            Ok(next) => pipe_server = next,
                            Err(err) => {
                                tracing::warn!(error = %err, "failed to create next Windows named pipe instance");
                                break;
                            }
                        }
                        let rt = Arc::clone(&runtime);
                        tokio::spawn(async move {
                            if let Err(err) = handle_connection(connected, rt).await {
                                tracing::debug!(error = %err, "IPC connection closed with error");
                            }
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "IPC accept error");
                    }
                }
            }
        }
    }

    runtime.mobile_listener.stop().await;
    runtime.plugins.shutdown_all().await;
    let _ = fs::remove_file(runtime.home.socket_path());
    let _ = fs::remove_file(runtime.home.token_path());
    let _ = fs::remove_file(runtime.home.pid_path());
    let _ = fs::remove_file(runtime.home.meta_path());
    drop(lock_file);
    Ok(())
}

async fn handle_connection<S>(stream: S, runtime: Arc<DaemonRuntime>) -> Result<(), DaemonError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();

    loop {
        line.clear();
        let n = read_bounded_line(&mut reader, &mut line, MAX_FRAME_BYTES).await?;
        if n == 0 {
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let response = match serde_json::from_slice::<IpcRequest>(&line) {
            Ok(req) => dispatch_request(req, &runtime).await,
            Err(_) => {
                // Never echo malformed line (may carry message body or token).
                IpcResponse::err("unknown", "invalid_request", "malformed IPC request JSON")
            }
        };
        let mut out = serde_json::to_vec(&response)?;
        out.push(b'\n');
        writer.write_all(&out).await?;
        writer.flush().await?;
    }
    Ok(())
}

async fn dispatch_request(req: IpcRequest, rt: &Arc<DaemonRuntime>) -> IpcResponse {
    let req_id = req.request_id.clone();
    if req.protocol_version != PROTOCOL_VERSION {
        return IpcResponse::err(
            req_id,
            "unsupported_protocol_version",
            format!("expected protocol v{PROTOCOL_VERSION}"),
        );
    }
    if !constant_time_eq(&req.token, &rt.token) {
        return IpcResponse::err(req_id, "unauthorized", "invalid daemon capability token");
    }
    if req.actor.kind == ActorKind::Agent
        && (req.actor.id.trim().is_empty() || req.actor.id.trim().eq_ignore_ascii_case("human"))
    {
        return IpcResponse::err(
            req_id,
            "forbidden",
            "agent actor must have a non-empty id and cannot impersonate reserved `human` identity",
        );
    }

    // Opt-in mobile TCP listener lifecycle is strictly local Unix-socket IPC only (human owner).
    match req.command {
        IpcCommand::PairStartListener { bind } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may start the opt-in mobile E2EE listener",
                );
            }
            match rt
                .mobile_listener
                .start(bind.as_deref(), Arc::clone(rt))
                .await
            {
                Ok(status) => IpcResponse::ok(
                    req_id,
                    serde_json::to_value(status).unwrap_or_else(|_| json!({})),
                ),
                Err(DaemonError::InvalidInput(msg)) => {
                    IpcResponse::err(req_id, "invalid_input", msg)
                }
                Err(err) => IpcResponse::err(req_id, "io_error", err.to_string()),
            }
        }
        IpcCommand::PairStopListener => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may stop the opt-in mobile E2EE listener",
                );
            }
            let stopped = rt.mobile_listener.stop().await;
            IpcResponse::ok(
                req_id,
                json!({
                    "listening": false,
                    "stopped": stopped,
                }),
            )
        }
        other => dispatch_authenticated_command(req_id, req.actor, other, rt).await,
    }
}

pub(crate) async fn dispatch_authenticated_command(
    req_id: String,
    actor: Actor,
    command: IpcCommand,
    rt: &Arc<DaemonRuntime>,
) -> IpcResponse {
    struct AuthenticatedReq {
        actor: Actor,
    }
    let req = AuthenticatedReq { actor };

    match command {
        IpcCommand::Ping => IpcResponse::ok(
            req_id,
            json!({
                "pong": true,
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
            }),
        ),
        IpcCommand::DaemonStatus => {
            let channels = rt.plugins.list_channels().await.unwrap_or_default();
            let connected_channels = channels.iter().filter(|c| c.connected).count();
            let uptime_ms = rt.started_instant.elapsed().as_millis() as u64;
            let rss_kb = current_process_rss_kb().unwrap_or(0);
            let mobile_listener = rt.mobile_listener.status().await;
            IpcResponse::ok(
                req_id,
                json!({
                    "running": true,
                    "version": env!("CARGO_PKG_VERSION"),
                    "exe_sha256": rt.exe_sha256,
                    "pid": std::process::id(),
                    "home": rt.home.root().display().to_string(),
                    "started_at_ms": rt.started_at_ms,
                    "uptime_ms": uptime_ms,
                    "rss_kb": rss_kb,
                    "rss_bytes": rss_kb.saturating_mul(1024),
                    "connected_channels": connected_channels,
                    "channels": channels,
                    "mobile_listener": mobile_listener,
                }),
            )
        }
        IpcCommand::Shutdown => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may shut down emo-daemon",
                );
            }
            let notify = Arc::clone(&rt.shutdown_notify);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(15)).await;
                notify.notify_one();
            });
            IpcResponse::ok(
                req_id,
                json!({
                    "shutting_down": true,
                    "pid": std::process::id(),
                }),
            )
        }
        IpcCommand::PairStartListener { .. } | IpcCommand::PairStopListener => IpcResponse::err(
            req_id,
            "forbidden",
            "mobile listener lifecycle commands are restricted to local Unix-socket IPC",
        ),
        IpcCommand::PairCreate {
            endpoint,
            relay,
            device_name,
            ttl_ms,
        } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may generate a mobile pairing code",
                );
            }
            let listener_status = rt.mobile_listener.status().await;
            let effective_endpoint = endpoint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| listener_status.endpoint.clone());
            let now_ms = now_unix_ms().max(0) as u64;
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.pairing.create_offer(
                effective_endpoint.as_deref(),
                relay.as_deref(),
                device_name.as_deref(),
                ttl_ms,
                now_ms,
            ) {
                Ok(mut offer) => {
                    offer.listening = listener_status.listening;
                    offer.bound_addr = listener_status.bound_addr;
                    tracing::info!(
                        pairing_id = %offer.pairing_id,
                        key_fingerprint = %offer.key_fingerprint,
                        expires_at_ms = offer.expires_at_ms,
                        listening = offer.listening,
                        "created ephemeral in-memory mobile E2EE pairing offer"
                    );
                    IpcResponse::ok(
                        req_id,
                        serde_json::to_value(offer).unwrap_or_else(|_| json!({})),
                    )
                }
                Err(DaemonError::InvalidInput(msg)) => {
                    IpcResponse::err(req_id, "invalid_input", msg)
                }
                Err(err) => IpcResponse::err(req_id, "internal_error", err.to_string()),
            }
        }
        IpcCommand::Doctor => {
            let channels = rt.plugins.list_channels().await.unwrap_or_default();
            let now_ms = now_unix_ms();
            let (
                ring_len,
                latest_seq,
                facts_count,
                goal_facts_count,
                roster_facts_count,
                actor_count,
            ) = {
                let guard = rt.core.lock().expect("core lock poisoned");
                (
                    guard.ring.len(),
                    guard.ring.latest_seq(),
                    guard.store.count_task_facts().unwrap_or(0),
                    guard.store.count_goal_facts().unwrap_or(0),
                    guard.store.count_roster_facts().unwrap_or(0),
                    guard.dispatch.list_actors(now_ms).len(),
                )
            };
            IpcResponse::ok(
                req_id,
                json!({
                    "ok": true,
                    "version": env!("CARGO_PKG_VERSION"),
                    "pid": std::process::id(),
                    "home": rt.home.root().display().to_string(),
                    "in_memory_messages": ring_len,
                    "latest_seq": latest_seq,
                    "persisted_fact_rows": facts_count,
                    "persisted_goal_rows": goal_facts_count,
                    "persisted_roster_rows": roster_facts_count,
                    "registered_actors": actor_count,
                    "channels": channels,
                }),
            )
        }
        IpcCommand::ListChannels => match rt.plugins.list_channels().await {
            Ok(channels) => IpcResponse::ok(req_id, json!({ "channels": channels })),
            Err(err) => IpcResponse::err(req_id, "internal_error", err.to_string()),
        },
        IpcCommand::ListConversations { channel } => {
            let plugin_convs = rt
                .plugins
                .list_plugin_conversations(channel.as_deref(), None)
                .await
                .unwrap_or_default();
            let ring_convs = {
                let mut guard = rt.core.lock().expect("core lock poisoned");
                for (ch, pc) in &plugin_convs {
                    guard.live_visuals.upsert(
                        ch,
                        &pc.conversation_id,
                        pc.avatar.as_deref(),
                        pc.owner_name.as_deref(),
                        pc.owner_avatar.as_deref(),
                    );
                }
                guard.ring.conversations(channel.as_deref())
            };

            // Merge live plugin conversations with in-memory ring summaries (metadata only, zero disk persistence).
            let mut merged: std::collections::BTreeMap<(String, String), serde_json::Value> =
                std::collections::BTreeMap::new();
            for c in ring_convs {
                let key = (c.channel.clone(), c.conversation_id.clone());
                merged.insert(key, json!(c));
            }
            for (ch, pc) in plugin_convs {
                let key = (ch.clone(), pc.conversation_id.clone());
                if let Some(existing) = merged.get_mut(&key) {
                    if let Some(obj) = existing.as_object_mut() {
                        obj.insert("title".into(), json!(pc.title));
                        obj.insert("kind".into(), json!(pc.kind));
                        obj.insert("unread_count".into(), json!(pc.unread_count));
                        if let Some(ts) = pc.last_activity_ms {
                            let cur_ts = obj
                                .get("last_timestamp_ms")
                                .and_then(serde_json::Value::as_i64)
                                .unwrap_or(0);
                            if ts > cur_ts {
                                obj.insert("last_timestamp_ms".into(), json!(ts));
                            }
                        }
                        if let Some(av) = pc.avatar.as_deref().and_then(sanitize_avatar_data_uri) {
                            obj.insert("avatar".into(), json!(av));
                        }
                        if let Some(ref on) = pc.owner_name {
                            obj.insert("owner_name".into(), json!(on));
                        }
                        if let Some(oa) = pc
                            .owner_avatar
                            .as_deref()
                            .and_then(sanitize_avatar_data_uri)
                        {
                            obj.insert("owner_avatar".into(), json!(oa));
                        }
                    }
                } else {
                    let mut obj = serde_json::Map::new();
                    obj.insert("channel".into(), json!(ch));
                    obj.insert("conversation_id".into(), json!(pc.conversation_id));
                    obj.insert("title".into(), json!(pc.title));
                    obj.insert("kind".into(), json!(pc.kind));
                    obj.insert("unread_count".into(), json!(pc.unread_count));
                    obj.insert("last_message_id".into(), json!(""));
                    obj.insert(
                        "last_timestamp_ms".into(),
                        json!(pc.last_activity_ms.unwrap_or(0)),
                    );
                    obj.insert("last_seq".into(), json!(0));
                    obj.insert("message_count".into(), json!(0));
                    if let Some(av) = pc.avatar.as_deref().and_then(sanitize_avatar_data_uri) {
                        obj.insert("avatar".into(), json!(av));
                    }
                    if let Some(ref on) = pc.owner_name {
                        obj.insert("owner_name".into(), json!(on));
                    }
                    if let Some(oa) = pc
                        .owner_avatar
                        .as_deref()
                        .and_then(sanitize_avatar_data_uri)
                    {
                        obj.insert("owner_avatar".into(), json!(oa));
                    }
                    merged.insert(key, serde_json::Value::Object(obj));
                }
            }
            // Enrich any ring-only or partial conversations purely in memory from live visual cache.
            {
                let guard = rt.core.lock().expect("core lock poisoned");
                for ((ch, cid), val) in &mut merged {
                    if let Some(meta) = guard.live_visuals.get(ch, cid)
                        && let Some(obj) = val.as_object_mut()
                    {
                        if !obj.contains_key("avatar")
                            && let Some(ref av) = meta.avatar
                        {
                            obj.insert("avatar".into(), json!(av));
                        }
                        if !obj.contains_key("owner_name")
                            && let Some(ref on) = meta.owner_name
                        {
                            obj.insert("owner_name".into(), json!(on));
                        }
                        if !obj.contains_key("owner_avatar")
                            && let Some(ref oa) = meta.owner_avatar
                        {
                            obj.insert("owner_avatar".into(), json!(oa));
                        }
                    }
                }
            }
            let mut conversations: Vec<serde_json::Value> = merged.into_values().collect();
            conversations.sort_by(|a, b| {
                let ta = a["last_timestamp_ms"].as_i64().unwrap_or(0);
                let tb = b["last_timestamp_ms"].as_i64().unwrap_or(0);
                tb.cmp(&ta)
            });
            IpcResponse::ok(req_id, json!({ "conversations": conversations }))
        }
        IpcCommand::ListPluginConversations { channel, limit } => {
            match rt
                .plugins
                .list_plugin_conversations(channel.as_deref(), limit)
                .await
            {
                Ok(items) => {
                    {
                        let mut guard = rt.core.lock().expect("core lock poisoned");
                        for (ch, c) in &items {
                            guard.live_visuals.upsert(
                                ch,
                                &c.conversation_id,
                                c.avatar.as_deref(),
                                c.owner_name.as_deref(),
                                c.owner_avatar.as_deref(),
                            );
                        }
                    }
                    let conversations: Vec<_> = items
                        .into_iter()
                        .map(|(ch, c)| {
                            let mut obj = serde_json::Map::new();
                            obj.insert("channel".into(), json!(ch));
                            obj.insert("conversation_id".into(), json!(c.conversation_id));
                            obj.insert("title".into(), json!(c.title));
                            obj.insert("kind".into(), json!(c.kind));
                            obj.insert("unread_count".into(), json!(c.unread_count));
                            obj.insert("last_activity_ms".into(), json!(c.last_activity_ms));
                            if let Some(av) = c.avatar.as_deref().and_then(sanitize_avatar_data_uri)
                            {
                                obj.insert("avatar".into(), json!(av));
                            }
                            if let Some(ref on) = c.owner_name {
                                obj.insert("owner_name".into(), json!(on));
                            }
                            if let Some(oa) =
                                c.owner_avatar.as_deref().and_then(sanitize_avatar_data_uri)
                            {
                                obj.insert("owner_avatar".into(), json!(oa));
                            }
                            serde_json::Value::Object(obj)
                        })
                        .collect();
                    IpcResponse::ok(req_id, json!({ "conversations": conversations }))
                }
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::ListContacts {
            channel,
            query,
            limit,
        } => {
            match rt
                .plugins
                .list_contacts(channel.as_deref(), query.as_deref(), limit)
                .await
            {
                Ok(items) => {
                    {
                        let mut guard = rt.core.lock().expect("core lock poisoned");
                        for (ch, c) in &items {
                            guard.live_visuals.upsert(
                                ch,
                                &c.contact_id,
                                c.avatar.as_deref(),
                                None,
                                None,
                            );
                        }
                    }
                    let contacts: Vec<_> = items
                        .into_iter()
                        .map(|(ch, c)| {
                            let mut obj = serde_json::Map::new();
                            obj.insert("channel".into(), json!(ch));
                            obj.insert("contact_id".into(), json!(c.contact_id));
                            obj.insert("display_name".into(), json!(c.display_name));
                            obj.insert("kind".into(), json!(c.kind));
                            obj.insert("handle".into(), json!(c.handle));
                            if let Some(av) = c.avatar.as_deref().and_then(sanitize_avatar_data_uri)
                            {
                                obj.insert("avatar".into(), json!(av));
                            }
                            serde_json::Value::Object(obj)
                        })
                        .collect();
                    IpcResponse::ok(req_id, json!({ "contacts": contacts }))
                }
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::FetchMessages {
            channel,
            conversation_id,
            limit,
        } => {
            let fetched = match rt
                .plugins
                .fetch_messages(&channel, &conversation_id, limit)
                .await
            {
                Ok(opt) => opt,
                Err(err) => return IpcResponse::err(req_id, "plugin_error", err.to_string()),
            };
            let guard = rt.core.lock().expect("core lock poisoned");
            let (source, messages) = match fetched {
                Some(raw_msgs) => {
                    // Enforce Stage 2 daemon-side actor visibility on every fetched message.
                    // Never write fetched messages to facts.db or disk.
                    let projected: Vec<_> = raw_msgs
                        .into_iter()
                        .map(|m| guard.project_fetched_message(&req.actor, m))
                        .collect();
                    ("plugin", projected)
                }
                None => {
                    // Fallback to in-memory ring buffer when plugin does not declare `fetch_messages`.
                    let entries =
                        guard
                            .ring
                            .read(Some(&channel), Some(&conversation_id), None, limit);
                    let projected: Vec<_> = entries
                        .into_iter()
                        .map(|e| guard.project_ring_message(&req.actor, e))
                        .collect();
                    ("ring_fallback", projected)
                }
            };
            IpcResponse::ok(
                req_id,
                json!({
                    "channel": channel,
                    "conversation_id": conversation_id,
                    "source": source,
                    "messages": messages,
                }),
            )
        }
        IpcCommand::ReadMessages {
            channel,
            conversation_id,
            since_seq,
            limit,
        } => {
            let guard = rt.core.lock().expect("core lock poisoned");
            let entries = guard.ring.read(
                channel.as_deref(),
                conversation_id.as_deref(),
                since_seq,
                limit,
            );
            let messages: Vec<_> = entries
                .into_iter()
                .map(|e| guard.project_ring_message(&req.actor, e))
                .collect();
            let latest_seq = guard.ring.latest_seq();
            IpcResponse::ok(
                req_id,
                json!({ "messages": messages, "latest_seq": latest_seq }),
            )
        }
        IpcCommand::WaitMessages {
            channel,
            conversation_id,
            since_seq,
            timeout_ms,
            limit,
        } => {
            let timeout = Duration::from_millis(timeout_ms.clamp(1, 60_000));
            let deadline = tokio::time::Instant::now() + timeout;

            loop {
                // Register notification BEFORE checking the ring buffer to eliminate lost wakeups.
                let notified = rt.inbound_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                {
                    let guard = rt.core.lock().expect("core lock poisoned");
                    let entries = guard.ring.read(
                        channel.as_deref(),
                        conversation_id.as_deref(),
                        Some(since_seq),
                        limit,
                    );
                    if !entries.is_empty() {
                        let messages: Vec<_> = entries
                            .into_iter()
                            .map(|e| guard.project_ring_message(&req.actor, e))
                            .collect();
                        let latest_seq = guard.ring.latest_seq();
                        return IpcResponse::ok(
                            req_id,
                            json!({
                                "messages": messages,
                                "latest_seq": latest_seq,
                                "timed_out": false
                            }),
                        );
                    }
                }

                let now = tokio::time::Instant::now();
                if now >= deadline {
                    let latest_seq = rt
                        .core
                        .lock()
                        .expect("core lock poisoned")
                        .ring
                        .latest_seq();
                    return IpcResponse::ok(
                        req_id,
                        json!({
                            "messages": [],
                            "latest_seq": latest_seq,
                            "timed_out": true
                        }),
                    );
                }

                if tokio::time::timeout_at(deadline, notified).await.is_err() {
                    let latest_seq = rt
                        .core
                        .lock()
                        .expect("core lock poisoned")
                        .ring
                        .latest_seq();
                    return IpcResponse::ok(
                        req_id,
                        json!({
                            "messages": [],
                            "latest_seq": latest_seq,
                            "timed_out": true
                        }),
                    );
                }
            }
        }
        IpcCommand::PrepareSend {
            channel,
            target,
            text,
            reply_to,
            session_id,
            ttl_ms,
            contact_id,
            group_id,
        } => {
            let now_ms = now_unix_ms();

            // Check two-level cascading AI responder policy & anti-loop circuit breaker for AI actors.
            let auto_reply_plan = if req.actor.kind == ActorKind::Agent {
                let mut guard = rt.core.lock().expect("core lock poisoned");
                let effective = guard.responder.resolve(
                    Some(&channel),
                    Some(&target),
                    contact_id.as_deref(),
                    group_id.as_deref(),
                );
                if effective.policy == ResponderPolicy::ManualOnly {
                    return IpcResponse::err(
                        req_id,
                        "manual_only",
                        "manual_only: AI replies disabled for this target",
                    );
                }

                let collab_auth = guard.collab.authorize_prepare_send(
                    &req.actor,
                    &channel,
                    &target,
                    session_id.as_deref(),
                );
                let matches_harness =
                    ResponderEngine::actor_matches_harness(&req.actor.id, &effective.harness);
                let assigned_other = guard
                    .collab
                    .active_ai_actor_for(&channel, &target)
                    .is_some_and(|assigned| assigned != req.actor.id);

                if effective.policy == ResponderPolicy::AutoReply
                    && !assigned_other
                    && (matches_harness || (collab_auth.is_ok() && effective.harness.is_empty()))
                {
                    let canon_ch = match canonical_target(&channel) {
                        Ok(v) => v,
                        Err(err) => return IpcResponse::err(req_id, err.code(), err.to_string()),
                    };
                    let canon_target = match canonical_target(&target) {
                        Ok(v) => v,
                        Err(err) => return IpcResponse::err(req_id, err.code(), err.to_string()),
                    };
                    if text.is_empty() {
                        return IpcResponse::err(
                            req_id,
                            "invalid_input",
                            "outbound text must not be empty",
                        );
                    }
                    let turns_in_window = match guard.responder.check_and_record_auto_reply(
                        &canon_ch,
                        &canon_target,
                        &req.actor.id,
                        &effective.harness,
                        &effective.model,
                        &text,
                        effective.max_auto_turns_per_min,
                        now_ms,
                    ) {
                        Ok(turns) => turns,
                        Err(err) => return IpcResponse::err(req_id, err.code(), err.to_string()),
                    };
                    Some((canon_ch, canon_target, effective, turns_in_window))
                } else {
                    if let Err(err) = collab_auth
                        && !(matches_harness && !assigned_other)
                    {
                        return IpcResponse::err(req_id, err.code(), err.to_string());
                    }
                    None
                }
            } else {
                None
            };

            if let Some((canon_ch, canon_target, effective, turns_in_window)) = auto_reply_plan {
                let body_bytes = text.len();
                match rt
                    .plugins
                    .send_text(&canon_ch, &canon_target, text, reply_to)
                    .await
                {
                    Ok(sent) => {
                        let display_name = rt.plugins.resolve_channel_display_name(&canon_ch).await;
                        let takeover_identity = ResponderEngine::takeover_identity(
                            &effective.harness,
                            &effective.model,
                            &req.actor.id,
                        );
                        let mut guard = rt.core.lock().expect("core lock poisoned");
                        let _ = guard.store.record_outbound(
                            &sent.message_id,
                            &canon_ch,
                            &canon_target,
                            &takeover_identity,
                            DeliveryStatus::Sent,
                            body_bytes,
                            sent.timestamp_ms,
                        );
                        // HARD INVARIANT: Stage 2 Auto-Surface on Managed Platform Roster
                        // recording channel, conversation, and active `harness/model` takeover identity.
                        let roster_entry = match guard.roster.surface_ai_takeover(
                            &canon_ch,
                            &display_name,
                            &canon_target,
                            None,
                            None,
                            None,
                            &takeover_identity,
                            sent.timestamp_ms,
                        ) {
                            Ok(entry) => {
                                if let Err(err) = guard.store.upsert_roster_entry(&entry) {
                                    tracing::warn!(
                                        error = %err,
                                        "failed to persist auto-surfaced auto-reply roster entry"
                                    );
                                }
                                Some(entry)
                            }
                            Err(_) => None,
                        };
                        return IpcResponse::ok(
                            req_id,
                            json!({
                                "status": "auto_sent",
                                "sent": true,
                                "auto_replied": true,
                                "message_id": sent.message_id,
                                "timestamp_ms": sent.timestamp_ms,
                                "turns_in_window": turns_in_window,
                                "responder": effective,
                                "takeover_identity": takeover_identity,
                                "roster_entry": roster_entry,
                            }),
                        );
                    }
                    Err(err) => {
                        let guard = rt.core.lock().expect("core lock poisoned");
                        let _ = guard.store.record_outbound(
                            &format!("failed_auto_{}", generate_hex_token(6)),
                            &canon_ch,
                            &canon_target,
                            &req.actor.id,
                            DeliveryStatus::Failed,
                            body_bytes,
                            now_unix_ms(),
                        );
                        return IpcResponse::err(req_id, "send_failed", err.to_string());
                    }
                }
            }

            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.approvals.prepare(
                &channel,
                &target,
                text,
                reply_to,
                session_id,
                &req.actor.id,
                ttl_ms,
                now_ms,
            ) {
                Ok(meta) => {
                    if let Err(err) = guard.store.upsert_approval(&meta) {
                        tracing::warn!(error = %err, "failed to persist approval metadata");
                    }
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "status": "pending_approval",
                            "approval": meta
                        }),
                    )
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ListApprovals { pending_only } => {
            let is_human = req.actor.kind == ActorKind::Human;
            let mut guard = rt.core.lock().expect("core lock poisoned");
            let approvals = guard.approvals.list(pending_only, is_human, now_unix_ms());
            IpcResponse::ok(req_id, json!({ "approvals": approvals }))
        }
        IpcCommand::ApproveSend {
            approval_id,
            expected_body_sha256,
        } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may approve outbound sends",
                );
            }
            let consumed = {
                let mut guard = rt.core.lock().expect("core lock poisoned");
                match guard.approvals.consume_for_send(
                    &approval_id,
                    &req.actor.id,
                    expected_body_sha256.as_deref(),
                    now_unix_ms(),
                ) {
                    Ok(c) => {
                        let _ = guard.store.upsert_approval(&c.meta);
                        c
                    }
                    Err(err) => return IpcResponse::err(req_id, err.code(), err.to_string()),
                }
            };

            if let Some(action_name) = consumed.meta.plugin_action.clone() {
                let params: serde_json::Value =
                    serde_json::from_str(&consumed.body).unwrap_or_else(|_| json!({}));
                match rt
                    .plugins
                    .invoke_plugin_action(&consumed.meta.channel, &action_name, params, true, true)
                    .await
                {
                    Ok(action_data) => {
                        let channels = rt.plugins.list_channels().await.unwrap_or_default();
                        let now_ms = now_unix_ms();
                        let action_ref = format!("act_{}", generate_hex_token(8));
                        let mut guard = rt.core.lock().expect("core lock poisoned");
                        let updated_meta = guard
                            .approvals
                            .record_sent_ref(&approval_id, action_ref.clone())
                            .unwrap_or(consumed.meta);
                        let _ = guard.store.upsert_approval(&updated_meta);
                        let goal_closure = {
                            let CoreState {
                                dispatch, collab, ..
                            } = &mut *guard;
                            dispatch.on_approval_resolved(
                                &approval_id,
                                true,
                                &channels,
                                collab,
                                now_ms,
                            )
                        };
                        if let Some(ref outcome) = goal_closure {
                            let CoreState { store, roster, .. } = &mut *guard;
                            persist_dispatch_outcome(store, roster, &channels, outcome, now_ms);
                        }
                        return IpcResponse::ok(
                            req_id,
                            json!({
                                "sent": false,
                                "action_executed": true,
                                "plugin_action": action_name,
                                "action_ref": action_ref,
                                "action_data": action_data,
                                "timestamp_ms": now_ms,
                                "approval": updated_meta,
                                "goal_updated": goal_closure.map(|o| o.goal)
                            }),
                        );
                    }
                    Err(err) => {
                        return IpcResponse::err(req_id, "action_failed", err.to_string());
                    }
                }
            }

            let send_res = rt
                .plugins
                .send_text(
                    &consumed.meta.channel,
                    &consumed.meta.target,
                    consumed.body.to_string(),
                    consumed.meta.reply_to.clone(),
                )
                .await;

            match send_res {
                Ok(sent) => {
                    let channels = rt.plugins.list_channels().await.unwrap_or_default();
                    let mut guard = rt.core.lock().expect("core lock poisoned");
                    let updated_meta = guard
                        .approvals
                        .record_sent_ref(&approval_id, sent.message_id.clone())
                        .unwrap_or(consumed.meta);
                    let _ = guard.store.upsert_approval(&updated_meta);
                    let _ = guard.store.record_outbound(
                        &sent.message_id,
                        &updated_meta.channel,
                        &updated_meta.target,
                        &req.actor.id,
                        DeliveryStatus::Sent,
                        updated_meta.body_bytes,
                        sent.timestamp_ms,
                    );
                    // Explicit human approval/send resets any active AI anti-loop circuit breaker
                    // on this conversation.
                    guard
                        .responder
                        .clear_circuit_breaker(&updated_meta.channel, &updated_meta.target);
                    let goal_closure = {
                        let CoreState {
                            dispatch, collab, ..
                        } = &mut *guard;
                        dispatch.on_approval_resolved(
                            &approval_id,
                            true,
                            &channels,
                            collab,
                            sent.timestamp_ms,
                        )
                    };
                    if let Some(ref outcome) = goal_closure {
                        let CoreState { store, roster, .. } = &mut *guard;
                        persist_dispatch_outcome(
                            store,
                            roster,
                            &channels,
                            outcome,
                            sent.timestamp_ms,
                        );
                    }
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "sent": true,
                            "message_id": sent.message_id,
                            "timestamp_ms": sent.timestamp_ms,
                            "approval": updated_meta,
                            "goal_updated": goal_closure.map(|o| o.goal)
                        }),
                    )
                }
                Err(err) => {
                    let guard = rt.core.lock().expect("core lock poisoned");
                    let _ = guard.store.record_outbound(
                        &format!("failed_{approval_id}"),
                        &consumed.meta.channel,
                        &consumed.meta.target,
                        &req.actor.id,
                        DeliveryStatus::Failed,
                        consumed.meta.body_bytes,
                        now_unix_ms(),
                    );
                    IpcResponse::err(req_id, "send_failed", err.to_string())
                }
            }
        }
        IpcCommand::RejectSend { approval_id } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may reject outbound sends",
                );
            }
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.approvals.reject(&approval_id, &req.actor.id, now_ms) {
                Ok(meta) => {
                    let _ = guard.store.upsert_approval(&meta);
                    let goal_closure = {
                        let CoreState {
                            dispatch, collab, ..
                        } = &mut *guard;
                        dispatch.on_approval_resolved(&approval_id, false, &[], collab, now_ms)
                    };
                    if let Some(ref outcome) = goal_closure {
                        let CoreState { store, roster, .. } = &mut *guard;
                        persist_dispatch_outcome(store, roster, &[], outcome, now_ms);
                    }
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "approval": meta,
                            "goal_updated": goal_closure.map(|o| o.goal)
                        }),
                    )
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::CreateSession {
            channel,
            conversation_id,
            assigned_actor,
            assigned_visibility,
        } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may create collaboration sessions",
                );
            }
            let display_name = rt.plugins.resolve_channel_display_name(&channel).await;
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.collab.create_session(
                &req.actor,
                &channel,
                &conversation_id,
                assigned_actor,
                assigned_visibility,
                now_ms,
            ) {
                Ok(session) => {
                    let _ = guard.store.upsert_session(&session);
                    if let Some(ref actor_id) = session.assigned_actor_id
                        && !actor_id.eq_ignore_ascii_case("human")
                        && let Ok(entry) = guard.roster.surface_ai_takeover(
                            &session.channel,
                            &display_name,
                            &session.conversation_id,
                            None,
                            None,
                            None,
                            actor_id,
                            now_ms,
                        )
                    {
                        let _ = guard.store.upsert_roster_entry(&entry);
                    }
                    IpcResponse::ok(req_id, json!({ "session": session }))
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ListSessions => {
            let guard = rt.core.lock().expect("core lock poisoned");
            let sessions = guard.collab.list_sessions(&req.actor);
            IpcResponse::ok(req_id, json!({ "sessions": sessions }))
        }
        IpcCommand::AssignSession {
            session_id,
            actor_id,
            visibility,
        } => {
            let now_ms = now_unix_ms();
            let result = {
                let mut guard = rt.core.lock().expect("core lock poisoned");
                match guard.collab.assign_session(
                    &req.actor,
                    &session_id,
                    &actor_id,
                    visibility,
                    now_ms,
                ) {
                    Ok(session) => {
                        let _ = guard.store.upsert_session(&session);
                        Ok(session)
                    }
                    Err(err) => Err(err),
                }
            };
            match result {
                Ok(session) => {
                    if let Some(ref assigned) = session.assigned_actor_id
                        && !assigned.eq_ignore_ascii_case("human")
                    {
                        let display_name = rt
                            .plugins
                            .resolve_channel_display_name(&session.channel)
                            .await;
                        let mut guard = rt.core.lock().expect("core lock poisoned");
                        if let Ok(entry) = guard.roster.surface_ai_takeover(
                            &session.channel,
                            &display_name,
                            &session.conversation_id,
                            None,
                            None,
                            None,
                            assigned,
                            now_ms,
                        ) {
                            let _ = guard.store.upsert_roster_entry(&entry);
                        }
                    }
                    IpcResponse::ok(req_id, json!({ "session": session }))
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::HandoffSession {
            session_id,
            to_actor,
            target_visibility,
            expected_revision,
            note,
        } => {
            let now_ms = now_unix_ms();
            let result = {
                let mut guard = rt.core.lock().expect("core lock poisoned");
                match guard.collab.handoff_session(
                    &req.actor,
                    &session_id,
                    &to_actor,
                    target_visibility,
                    expected_revision,
                    note,
                    now_ms,
                ) {
                    Ok((session, handoff)) => {
                        let _ = guard.store.upsert_session(&session);
                        let _ = guard.store.record_handoff(&handoff);
                        Ok((session, handoff))
                    }
                    Err(err) => Err(err),
                }
            };
            match result {
                Ok((session, handoff)) => {
                    if let Some(ref assigned) = session.assigned_actor_id
                        && !assigned.eq_ignore_ascii_case("human")
                    {
                        let display_name = rt
                            .plugins
                            .resolve_channel_display_name(&session.channel)
                            .await;
                        let mut guard = rt.core.lock().expect("core lock poisoned");
                        if let Ok(entry) = guard.roster.surface_ai_takeover(
                            &session.channel,
                            &display_name,
                            &session.conversation_id,
                            None,
                            None,
                            None,
                            assigned,
                            now_ms,
                        ) {
                            let _ = guard.store.upsert_roster_entry(&entry);
                        }
                    }
                    IpcResponse::ok(req_id, json!({ "session": session, "handoff": handoff }))
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ResolveSession { session_id } => {
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard
                .collab
                .resolve_session(&req.actor, &session_id, now_ms)
            {
                Ok(session) => {
                    let _ = guard.store.upsert_session(&session);
                    let remaining_actor = guard
                        .collab
                        .active_ai_actor_for(&session.channel, &session.conversation_id);
                    if let Some(sync_res) = guard.roster.sync_active_actor(
                        &session.channel,
                        &session.conversation_id,
                        remaining_actor,
                        now_ms,
                    ) {
                        match sync_res {
                            RosterSyncOutcome::Updated(entry) => {
                                let _ = guard.store.upsert_roster_entry(&entry);
                            }
                            RosterSyncOutcome::Removed => {
                                let _ = guard.store.delete_roster_entry(
                                    &session.channel,
                                    &session.conversation_id,
                                );
                            }
                        }
                    }
                    IpcResponse::ok(req_id, json!({ "session": session }))
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ListRoster {
            channel,
            group_tag,
            ai_only,
        } => {
            let channels = rt.plugins.list_channels().await.unwrap_or_default();
            let (mut entries, cold_channels) = {
                let guard = rt.core.lock().expect("core lock poisoned");
                let list = guard
                    .roster
                    .list(channel.as_deref(), group_tag.as_deref(), ai_only);
                let cold: HashSet<String> = list
                    .iter()
                    .map(|e| e.channel_id.clone())
                    .filter(|ch| !guard.live_visuals.has_channel(ch))
                    .collect();
                (list, cold)
            };
            // Warm in-memory visual cache for any channel present in the roster (strictly RAM-only).
            for ch in cold_channels {
                if let Ok(convs) = rt.plugins.list_plugin_conversations(Some(&ch), None).await {
                    let mut guard = rt.core.lock().expect("core lock poisoned");
                    for (cid_ch, pc) in &convs {
                        guard.live_visuals.upsert(
                            cid_ch,
                            &pc.conversation_id,
                            pc.avatar.as_deref(),
                            pc.owner_name.as_deref(),
                            pc.owner_avatar.as_deref(),
                        );
                    }
                }
                if let Ok(contacts) = rt.plugins.list_contacts(Some(&ch), None, Some(100)).await {
                    let mut guard = rt.core.lock().expect("core lock poisoned");
                    for (cid_ch, ct) in &contacts {
                        guard.live_visuals.upsert(
                            cid_ch,
                            &ct.contact_id,
                            ct.avatar.as_deref(),
                            None,
                            None,
                        );
                    }
                }
            }
            // Keep channel display names fresh and enrich avatar/owner metadata purely in RAM.
            {
                let guard = rt.core.lock().expect("core lock poisoned");
                for entry in &mut entries {
                    if let Some(ch) = channels.iter().find(|c| c.channel_id == entry.channel_id) {
                        entry.channel_display_name = ch.display_name.clone();
                    }
                    if let Some(meta) = guard
                        .live_visuals
                        .get(&entry.channel_id, &entry.conversation_id)
                    {
                        if entry.avatar.is_none() {
                            entry.avatar = meta.avatar.clone();
                        }
                        if entry.owner_avatar.is_none() {
                            entry.owner_avatar = meta.owner_avatar.clone();
                        }
                        if entry.owner_name.is_none() {
                            entry.owner_name = meta.owner_name.clone();
                        }
                    }
                }
            }
            IpcResponse::ok(req_id, json!({ "roster": entries }))
        }
        IpcCommand::PinRosterEntry {
            channel,
            conversation_id,
            title,
            kind,
            owner_name,
            group_tag,
        } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may curate/pin roster entries",
                );
            }
            let display_name = rt.plugins.resolve_channel_display_name(&channel).await;
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.roster.pin_entry(
                &channel,
                &display_name,
                &conversation_id,
                title,
                kind,
                owner_name,
                group_tag,
                now_ms,
            ) {
                Ok(mut entry) => {
                    if let Err(err) = guard.store.upsert_roster_entry(&entry) {
                        tracing::warn!(error = %err, "failed to persist roster entry");
                    }
                    // Enrich returned response purely in RAM (never persisted to SQLite).
                    if let Some(meta) = guard
                        .live_visuals
                        .get(&entry.channel_id, &entry.conversation_id)
                    {
                        entry.avatar = meta.avatar.clone();
                        entry.owner_avatar = meta.owner_avatar.clone();
                        if entry.owner_name.is_none() {
                            entry.owner_name = meta.owner_name.clone();
                        }
                    }
                    IpcResponse::ok(req_id, json!({ "entry": entry }))
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::UnpinRosterEntry {
            channel,
            conversation_id,
        } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may unpin roster entries",
                );
            }
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.roster.unpin_entry(&channel, &conversation_id, now_ms) {
                Ok(UnpinOutcome::Removed) => {
                    let _ = guard.store.delete_roster_entry(&channel, &conversation_id);
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "removed": true,
                            "still_surfaced": false,
                            "channel": channel,
                            "conversation_id": conversation_id,
                        }),
                    )
                }
                Ok(UnpinOutcome::NotFound) => IpcResponse::ok(
                    req_id,
                    json!({
                        "removed": false,
                        "still_surfaced": false,
                        "channel": channel,
                        "conversation_id": conversation_id,
                    }),
                ),
                Ok(UnpinOutcome::KeptForActiveAi(entry)) => {
                    let _ = guard.store.upsert_roster_entry(&entry);
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "removed": false,
                            "still_surfaced": true,
                            "reason": "active_ai_takeover",
                            "entry": entry,
                        }),
                    )
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::TakeoverConversation {
            channel,
            conversation_id,
            title,
            kind,
            owner_name,
            actor_id,
            visibility,
        } => {
            let display_name = rt.plugins.resolve_channel_display_name(&channel).await;
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            let session_res = guard.collab.takeover_conversation(
                &req.actor,
                &channel,
                &conversation_id,
                actor_id,
                visibility,
                now_ms,
            );
            match session_res {
                Ok((session, active_actor)) => {
                    let _ = guard.store.upsert_session(&session);
                    match guard.roster.surface_ai_takeover(
                        &session.channel,
                        &display_name,
                        &session.conversation_id,
                        title,
                        kind,
                        owner_name,
                        &active_actor,
                        now_ms,
                    ) {
                        Ok(entry) => {
                            if let Err(err) = guard.store.upsert_roster_entry(&entry) {
                                tracing::warn!(error = %err, "failed to persist auto-surfaced roster entry");
                            }
                            let auto_surfaced = entry.source == RosterSource::AiTakeover;
                            IpcResponse::ok(
                                req_id,
                                json!({
                                    "session": session,
                                    "roster_entry": entry,
                                    "auto_surfaced": auto_surfaced,
                                }),
                            )
                        }
                        Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
                    }
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ListPlugins => match rt.plugins.list_plugins().await {
            Ok(plugins) => IpcResponse::ok(req_id, json!({ "plugins": plugins })),
            Err(err) => IpcResponse::err(req_id, "internal_error", err.to_string()),
        },
        IpcCommand::ReloadPlugins => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may reload plugins",
                );
            }
            match rt.plugins.reload().await {
                Ok(()) => IpcResponse::ok(req_id, json!({ "reloaded": true })),
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::EnablePlugin { plugin_id } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may enable plugins",
                );
            }
            match enable_plugin(&rt.home, &plugin_id) {
                Ok(info) => {
                    let reload_res = rt.plugins.reload_plugin(&plugin_id).await;
                    let (reloaded, reload_error) = match reload_res {
                        Ok(started) => (started, None),
                        Err(e) => (false, Some(e.to_string())),
                    };
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "plugin": info,
                            "reloaded": reloaded,
                            "reload_error": reload_error,
                        }),
                    )
                }
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::DisablePlugin { plugin_id } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may disable plugins",
                );
            }
            match disable_plugin(&rt.home, &plugin_id) {
                Ok(info) => {
                    let _ = rt.plugins.reload_plugin(&plugin_id).await;
                    IpcResponse::ok(req_id, json!({ "plugin": info, "reloaded": true }))
                }
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::SetPluginSecrets {
            plugin_id,
            secrets,
            merge,
            enable,
        } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may configure plugin secrets",
                );
            }
            match set_plugin_secrets(&rt.home, &plugin_id, secrets, merge) {
                Ok(status) => {
                    let mut enabled = rt
                        .home
                        .plugins_dir()
                        .join(&plugin_id)
                        .join("enabled")
                        .exists();
                    if enable && enable_plugin(&rt.home, &plugin_id).is_ok() {
                        enabled = true;
                    }
                    let (reloaded, reload_error) = if enabled {
                        match rt.plugins.reload_plugin(&plugin_id).await {
                            Ok(started) => (started, None),
                            Err(e) => (false, Some(e.to_string())),
                        }
                    } else {
                        (false, None)
                    };
                    // Write-only: NEVER return secret values, only configured key names.
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "plugin_id": status.plugin_id,
                            "configured": status.configured,
                            "configured_keys": status.configured_keys,
                            "enabled": enabled,
                            "reloaded": reloaded,
                            "reload_error": reload_error,
                        }),
                    )
                }
                Err(DaemonError::InvalidInput(msg)) => {
                    IpcResponse::err(req_id, "invalid_input", msg)
                }
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::ClearPluginSecrets { plugin_id } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may clear plugin secrets",
                );
            }
            match clear_plugin_secrets(&rt.home, &plugin_id) {
                Ok(status) => {
                    let reloaded = rt.plugins.reload_plugin(&plugin_id).await.is_ok();
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "plugin_id": status.plugin_id,
                            "configured": status.configured,
                            "configured_keys": status.configured_keys,
                            "reloaded": reloaded,
                        }),
                    )
                }
                Err(DaemonError::InvalidInput(msg)) => {
                    IpcResponse::err(req_id, "invalid_input", msg)
                }
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::AuthStartPlugin {
            plugin_id,
            params,
            enable,
        } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may start plugin authentication",
                );
            }
            match rt
                .plugins
                .auth_start(&plugin_id, params, enable.unwrap_or(true))
                .await
            {
                Ok(resp) => IpcResponse::ok(req_id, json!(resp)),
                Err(DaemonError::InvalidInput(msg)) => {
                    IpcResponse::err(req_id, "invalid_input", msg)
                }
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::AuthPollPlugin {
            auth_session_id,
            params,
            enable,
        } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may poll plugin authentication",
                );
            }
            match rt.plugins.auth_poll(&auth_session_id, params, enable).await {
                Ok(resp) => IpcResponse::ok(req_id, json!(resp)),
                Err(DaemonError::InvalidInput(msg)) => {
                    IpcResponse::err(req_id, "invalid_input", msg)
                }
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::AuthCancelPlugin { auth_session_id } => {
            if req.actor.kind != ActorKind::Human {
                return IpcResponse::err(
                    req_id,
                    "forbidden",
                    "only the human owner may cancel plugin authentication",
                );
            }
            match rt.plugins.auth_cancel(&auth_session_id).await {
                Ok(canceled) => IpcResponse::ok(req_id, json!({ "canceled": canceled })),
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::ListPluginActions { channel } => {
            match rt.plugins.list_plugin_actions(channel.as_deref()).await {
                Ok(items) => {
                    let actions: Vec<_> = items
                        .into_iter()
                        .map(|(ch, spec)| {
                            json!({
                                "channel": ch,
                                "name": spec.name,
                                "description": spec.description,
                                "input_schema": spec.input_schema,
                                "requires_approval": spec.requires_approval,
                            })
                        })
                        .collect();
                    IpcResponse::ok(req_id, json!({ "actions": actions }))
                }
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::InvokePluginAction {
            channel,
            action,
            params,
            approved,
        } => {
            let is_human = req.actor.kind == ActorKind::Human;
            match rt
                .plugins
                .invoke_plugin_action(&channel, &action, params, is_human, approved)
                .await
            {
                Ok(data) => IpcResponse::ok(
                    req_id,
                    json!({
                        "channel": channel,
                        "action": action,
                        "data": data,
                    }),
                ),
                Err(DaemonError::Ipc { code, message }) => IpcResponse::err(req_id, code, message),
                Err(err) => IpcResponse::err(req_id, "plugin_error", err.to_string()),
            }
        }
        IpcCommand::RegisterActor {
            actor_id,
            display_name,
            capabilities,
            channels,
            latency_ms,
            max_concurrency,
            available,
            ttl_ms,
        } => {
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.dispatch.register_actor(
                &req.actor,
                actor_id,
                display_name,
                capabilities,
                channels,
                latency_ms,
                max_concurrency,
                available,
                ttl_ms,
                now_unix_ms(),
            ) {
                Ok(actor) => IpcResponse::ok(req_id, json!({ "actor": actor })),
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ListActors => {
            let guard = rt.core.lock().expect("core lock poisoned");
            let actors = guard.dispatch.list_actors(now_unix_ms());
            IpcResponse::ok(req_id, json!({ "actors": actors }))
        }
        IpcCommand::CreateGoal {
            description,
            channel,
            target,
            steps,
            budget,
            auto_dispatch,
        } => {
            let channels = if auto_dispatch {
                rt.plugins.list_channels().await.unwrap_or_default()
            } else {
                Vec::new()
            };
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            let created = match guard.dispatch.create_goal(
                &req.actor,
                description,
                channel,
                target,
                steps,
                budget,
                now_ms,
            ) {
                Ok(goal) => {
                    if let Err(err) = guard.store.upsert_goal(&goal) {
                        tracing::warn!(error = %err, "failed to persist created goal metadata");
                    }
                    goal
                }
                Err(err) => return IpcResponse::err(req_id, err.code(), err.to_string()),
            };

            if !auto_dispatch {
                return IpcResponse::ok(req_id, json!({ "goal": created }));
            }

            let dispatch_res = {
                let CoreState {
                    dispatch, collab, ..
                } = &mut *guard;
                dispatch.dispatch_goal(&req.actor, &created.goal_id, &channels, collab, now_ms)
            };
            match dispatch_res {
                Ok(outcome) => {
                    let CoreState { store, roster, .. } = &mut *guard;
                    persist_dispatch_outcome(store, roster, &channels, &outcome, now_ms);
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "goal": outcome.goal,
                            "dispatched_steps": outcome.dispatched_steps,
                            "handoffs": outcome.recorded_handoffs,
                            "circuit_broken": outcome.circuit_broken
                        }),
                    )
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ListGoals { state } => {
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            let timed_out = guard.dispatch.check_timeouts(now_ms);
            for g in &timed_out {
                let _ = guard.store.upsert_goal(g);
            }
            let goals = guard.dispatch.list_goals(state, now_ms);
            IpcResponse::ok(req_id, json!({ "goals": goals }))
        }
        IpcCommand::GetGoal { goal_id } => {
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            let timed_out = guard.dispatch.check_timeouts(now_ms);
            for g in &timed_out {
                let _ = guard.store.upsert_goal(g);
            }
            match guard.dispatch.get_goal(&req.actor, &goal_id, now_ms) {
                Ok(view) => IpcResponse::ok(
                    req_id,
                    json!({
                        "goal": view.goal,
                        "description": view.description
                    }),
                ),
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::DispatchGoal { goal_id } => {
            let channels = rt.plugins.list_channels().await.unwrap_or_default();
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            let timed_out = guard.dispatch.check_timeouts(now_ms);
            for g in &timed_out {
                let _ = guard.store.upsert_goal(g);
            }
            let res = {
                let CoreState {
                    dispatch, collab, ..
                } = &mut *guard;
                dispatch.dispatch_goal(&req.actor, &goal_id, &channels, collab, now_ms)
            };
            match res {
                Ok(outcome) => {
                    let CoreState { store, roster, .. } = &mut *guard;
                    persist_dispatch_outcome(store, roster, &channels, &outcome, now_ms);
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "goal": outcome.goal,
                            "dispatched_steps": outcome.dispatched_steps,
                            "handoffs": outcome.recorded_handoffs,
                            "circuit_broken": outcome.circuit_broken
                        }),
                    )
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::RunGoal { goal_id } => {
            let channels = rt.plugins.list_channels().await.unwrap_or_default();
            let declared_actions = rt
                .plugins
                .list_plugin_actions(None)
                .await
                .unwrap_or_default();
            let action_reqs: HashMap<(String, String), bool> = declared_actions
                .into_iter()
                .map(|(ch, spec)| ((ch, spec.name), spec.requires_approval))
                .collect();
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            let timed_out = guard.dispatch.check_timeouts(now_ms);
            for g in &timed_out {
                let _ = guard.store.upsert_goal(g);
            }
            let res = {
                let CoreState {
                    dispatch,
                    collab,
                    approvals,
                    ..
                } = &mut *guard;
                dispatch.run_goal(
                    &req.actor,
                    &goal_id,
                    &channels,
                    &action_reqs,
                    collab,
                    approvals,
                    now_ms,
                )
            };
            match res {
                Ok(outcome) => {
                    let CoreState { store, roster, .. } = &mut *guard;
                    persist_dispatch_outcome(store, roster, &channels, &outcome, now_ms);
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "goal": outcome.goal,
                            "topological_order": outcome.topological_order,
                            "dispatched_steps": outcome.dispatched_steps,
                            "receipts": outcome.receipts,
                            "pending_approvals": outcome.pending_approvals,
                            "handoffs": outcome.recorded_handoffs,
                            "circuit_broken": outcome.circuit_broken,
                            "routing_blocked": outcome.routing_blocked
                        }),
                    )
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::CancelGoal { goal_id } => {
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.dispatch.cancel_goal(&req.actor, &goal_id, now_ms) {
                Ok(goal) => {
                    let _ = guard.store.upsert_goal(&goal);
                    IpcResponse::ok(req_id, json!({ "goal": goal }))
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ClaimGoalStep { goal_id, step_id } => {
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            let timed_out = guard.dispatch.check_timeouts(now_ms);
            for g in &timed_out {
                let _ = guard.store.upsert_goal(g);
            }
            match guard.dispatch.claim_goal_step(
                &req.actor,
                goal_id.as_deref(),
                step_id.as_deref(),
                now_ms,
            ) {
                Ok(claimed) => IpcResponse::ok(
                    req_id,
                    json!({
                        "claimed": claimed.is_some(),
                        "step": claimed
                    }),
                ),
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ReportStepReceipt {
            goal_id,
            step_id,
            status,
            output,
            outbound_text,
            action_params,
            approval_id,
            error_code,
        } => {
            let channels = rt.plugins.list_channels().await.unwrap_or_default();
            let step_action_ctx = {
                let guard = rt.core.lock().expect("core lock poisoned");
                guard.dispatch.get_step_action_context(&goal_id, &step_id)
            };
            let mut action_requires_approval = false;
            if status == emo_proto::ReceiptStatus::Completed
                && let Some((sel_ch, Some(action_name))) = step_action_ctx
            {
                let ch_name = sel_ch.as_deref().unwrap_or("");
                let declared = rt
                    .plugins
                    .list_plugin_actions(sel_ch.as_deref())
                    .await
                    .unwrap_or_default();
                let Some((_, spec)) = declared
                    .into_iter()
                    .find(|(ch, spec)| ch == ch_name && spec.name == action_name)
                else {
                    return IpcResponse::err(
                        req_id,
                        "not_found",
                        format!(
                            "plugin `{ch_name}` does not declare extension action `{action_name}`"
                        ),
                    );
                };
                action_requires_approval = spec.requires_approval;
            }
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            let timed_out = guard.dispatch.check_timeouts(now_ms);
            for g in &timed_out {
                let _ = guard.store.upsert_goal(g);
            }
            let res = {
                let CoreState {
                    dispatch,
                    collab,
                    approvals,
                    ..
                } = &mut *guard;
                dispatch.report_step_receipt(
                    &req.actor,
                    &goal_id,
                    &step_id,
                    status,
                    output,
                    outbound_text,
                    action_params,
                    action_requires_approval,
                    approval_id,
                    error_code,
                    &channels,
                    collab,
                    approvals,
                    now_ms,
                )
            };
            match res {
                Ok(outcome) => {
                    let CoreState { store, roster, .. } = &mut *guard;
                    persist_dispatch_outcome(store, roster, &channels, &outcome, now_ms);
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "receipt": outcome.receipt,
                            "goal": outcome.goal,
                            "dispatched_steps": outcome.dispatched_steps,
                            "handoffs": outcome.recorded_handoffs,
                            "approval": outcome.pending_approval,
                            "retried": outcome.retried,
                            "circuit_broken": outcome.circuit_broken,
                            "routing_blocked": outcome.routing_blocked
                        }),
                    )
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ResponderGet {
            channel,
            conversation_id,
            contact_id,
            group_id,
        } => {
            let now_ms = now_unix_ms();
            let guard = rt.core.lock().expect("core lock poisoned");
            let effective = guard.responder.resolve(
                channel.as_deref(),
                conversation_id.as_deref(),
                contact_id.as_deref(),
                group_id.as_deref(),
            );
            let global_rule = guard
                .responder
                .get_rule(ResponderScope::Global, None, None)
                .cloned();
            let direct_rule = if let Some(ch) = channel.as_deref() {
                conversation_id
                    .as_deref()
                    .and_then(|c| {
                        guard
                            .responder
                            .get_rule(ResponderScope::Conversation, Some(ch), Some(c))
                    })
                    .or_else(|| {
                        group_id.as_deref().and_then(|g| {
                            guard
                                .responder
                                .get_rule(ResponderScope::Group, Some(ch), Some(g))
                        })
                    })
                    .or_else(|| {
                        contact_id.as_deref().and_then(|c| {
                            guard
                                .responder
                                .get_rule(ResponderScope::Contact, Some(ch), Some(c))
                        })
                    })
                    .cloned()
            } else {
                None
            };
            let circuit_breaker = match (channel.as_deref(), conversation_id.as_deref()) {
                (Some(ch), Some(conv)) => guard.responder.active_breaker_for(ch, conv, now_ms),
                _ => None,
            };
            IpcResponse::ok(
                req_id,
                json!({
                    "effective": effective,
                    "direct_rule": direct_rule,
                    "global_rule": global_rule,
                    "circuit_breaker": circuit_breaker,
                }),
            )
        }
        IpcCommand::ResponderSetGlobal {
            harness,
            model,
            policy,
            max_auto_turns_per_min,
        } => {
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.responder.set_global(
                &harness,
                &model,
                policy,
                max_auto_turns_per_min,
                now_ms,
            ) {
                Ok(rule) => {
                    if let Err(err) = guard.store.upsert_responder_rule(&rule) {
                        tracing::warn!(error = %err, "failed to persist global responder rule");
                    }
                    IpcResponse::ok(req_id, json!({ "rule": rule }))
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ResponderSetTarget {
            scope,
            channel,
            target_id,
            harness,
            model,
            policy,
            max_auto_turns_per_min,
        } => {
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.responder.set_target(
                scope,
                &channel,
                &target_id,
                &harness,
                &model,
                policy,
                max_auto_turns_per_min,
                now_ms,
            ) {
                Ok(rule) => {
                    if let Err(err) = guard.store.upsert_responder_rule(&rule) {
                        tracing::warn!(error = %err, "failed to persist target responder rule");
                    }
                    IpcResponse::ok(req_id, json!({ "rule": rule }))
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ResponderClearTarget {
            scope,
            channel,
            target_id,
        } => {
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.responder.clear_target(scope, &channel, &target_id) {
                Ok(cleared) => {
                    if cleared {
                        let _ = guard.store.delete_responder_rule(
                            scope,
                            Some(&channel),
                            Some(&target_id),
                        );
                    }
                    IpcResponse::ok(
                        req_id,
                        json!({
                            "cleared": cleared,
                            "scope": scope,
                            "channel": channel,
                            "target_id": target_id,
                        }),
                    )
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ResponderList { channel } => {
            let guard = rt.core.lock().expect("core lock poisoned");
            let rules = guard.responder.list(channel.as_deref());
            IpcResponse::ok(req_id, json!({ "rules": rules }))
        }
        IpcCommand::ResponderEvents {
            channel,
            conversation_id,
            limit,
        } => {
            let now_ms = now_unix_ms();
            let mut guard = rt.core.lock().expect("core lock poisoned");
            let events =
                guard
                    .responder
                    .list_events(channel.as_deref(), conversation_id.as_deref(), limit);
            let active_breakers = guard.responder.active_circuit_breakers(
                channel.as_deref(),
                conversation_id.as_deref(),
                now_ms,
            );
            IpcResponse::ok(
                req_id,
                json!({
                    "events": events,
                    "active_breakers": active_breakers,
                }),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn augmented_path_preserves_existing_and_includes_standard_dirs() {
        let home = Path::new("/Users/tester");
        let existing = OsStr::new("/custom/bin:/usr/bin:/opt/homebrew/bin:/usr/bin");
        let augmented = augmented_path_from(Some(existing), Some(home));
        let dirs: Vec<PathBuf> = std::env::split_paths(&augmented).collect();

        assert_eq!(dirs[0], PathBuf::from("/custom/bin"));
        assert_eq!(dirs[1], PathBuf::from("/usr/bin"));
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(dirs.contains(&PathBuf::from("/usr/local/bin")));
        assert!(dirs.contains(&PathBuf::from("/Users/tester/.local/bin")));
        assert!(dirs.contains(&PathBuf::from("/Users/tester/.emo/bin")));
        assert_eq!(
            dirs.iter()
                .filter(|d| *d == Path::new("/opt/homebrew/bin"))
                .count(),
            1
        );
        assert_eq!(
            dirs.iter().filter(|d| *d == Path::new("/usr/bin")).count(),
            1
        );

        let from_empty = augmented_path_from(None, Some(home));
        let empty_dirs: Vec<PathBuf> = std::env::split_paths(&from_empty).collect();
        assert!(empty_dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(empty_dirs.contains(&PathBuf::from("/usr/local/bin")));
        assert!(empty_dirs.contains(&PathBuf::from("/usr/bin")));
    }
}
