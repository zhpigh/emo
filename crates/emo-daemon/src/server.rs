use std::fs::{self, File};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use emo_core::{
    ApprovalEngine, CollabEngine, DispatchEngine, DispatchOutcome, RingBuffer, constant_time_eq,
    generate_hex_token, now_unix_ms,
};
use emo_proto::{
    ActorKind, DeliveryStatus, IpcCommand, IpcRequest, IpcResponse, MAX_FRAME_BYTES,
    PROTOCOL_VERSION,
};
use emo_store::FactStore;
use fs2::FileExt;
use serde_json::json;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use zeroize::Zeroizing;

use crate::paths::write_private_file_atomic;
use crate::plugin_host::{PluginHost, read_bounded_line};
use crate::{DaemonError, EmoHome};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub home: EmoHome,
}

struct CoreState {
    ring: RingBuffer,
    approvals: ApprovalEngine,
    collab: CollabEngine,
    dispatch: DispatchEngine,
    store: FactStore,
}

fn persist_dispatch_outcome(store: &FactStore, outcome: &DispatchOutcome) {
    if let Err(err) = store.upsert_goal(&outcome.goal) {
        tracing::warn!(error = %err, "failed to persist goal metadata");
    }
    if let Some(ref receipt) = outcome.receipt
        && let Err(err) = store.record_step_receipt(receipt)
    {
        tracing::warn!(error = %err, "failed to persist step receipt metadata");
    }
    if let Some(ref approval) = outcome.pending_approval
        && let Err(err) = store.upsert_approval(approval)
    {
        tracing::warn!(error = %err, "failed to persist goal approval metadata");
    }
    for session in &outcome.created_or_updated_sessions {
        let _ = store.upsert_session(session);
    }
    for handoff in &outcome.recorded_handoffs {
        let _ = store.record_handoff(handoff);
    }
}

struct DaemonRuntime {
    home: EmoHome,
    token: Zeroizing<String>,
    core: Arc<StdMutex<CoreState>>,
    plugins: Arc<PluginHost>,
    inbound_notify: Arc<Notify>,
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

    // Clean any stale socket only after acquiring exclusive home lock.
    let sock_path = config.home.socket_path();
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    let listener = UnixListener::bind(&sock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
    }

    let core = Arc::new(StdMutex::new(CoreState {
        ring: RingBuffer::default(),
        approvals: ApprovalEngine::new(),
        collab: CollabEngine::new(),
        dispatch: DispatchEngine::new(),
        store,
    }));
    let inbound_notify = Arc::new(Notify::new());

    let core_for_cb = Arc::clone(&core);
    let notify_for_cb = Arc::clone(&inbound_notify);
    let inbound_cb = Arc::new(move |envelope: emo_proto::Envelope, text: String| {
        let mut guard = core_for_cb.lock().expect("core lock poisoned");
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
                "ingested inbound message metadata"
            );
            notify_for_cb.notify_waiters();
        }
    });

    let plugins = Arc::new(PluginHost::new(config.home.clone(), inbound_cb));
    plugins.reload().await?;

    let runtime = Arc::new(DaemonRuntime {
        home: config.home.clone(),
        token,
        core,
        plugins,
        inbound_notify,
    });

    tracing::info!(
        socket = %sock_path.display(),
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
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    };

    tokio::pin!(shutdown_signal);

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

    runtime.plugins.shutdown_all().await;
    let _ = fs::remove_file(runtime.home.socket_path());
    let _ = fs::remove_file(runtime.home.token_path());
    drop(lock_file);
    Ok(())
}

async fn handle_connection(
    stream: UnixStream,
    runtime: Arc<DaemonRuntime>,
) -> Result<(), DaemonError> {
    let (reader, mut writer) = stream.into_split();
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

async fn dispatch_request(req: IpcRequest, rt: &DaemonRuntime) -> IpcResponse {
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

    match req.command {
        IpcCommand::Ping => IpcResponse::ok(
            req_id,
            json!({
                "pong": true,
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
            }),
        ),
        IpcCommand::Doctor => {
            let channels = rt.plugins.list_channels().await.unwrap_or_default();
            let now_ms = now_unix_ms();
            let (ring_len, latest_seq, facts_count, goal_facts_count, actor_count) = {
                let guard = rt.core.lock().expect("core lock poisoned");
                (
                    guard.ring.len(),
                    guard.ring.latest_seq(),
                    guard.store.count_task_facts().unwrap_or(0),
                    guard.store.count_goal_facts().unwrap_or(0),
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
            let guard = rt.core.lock().expect("core lock poisoned");
            let conversations = guard.ring.conversations(channel.as_deref());
            IpcResponse::ok(req_id, json!({ "conversations": conversations }))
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
                .map(|e| guard.collab.project_message(&req.actor, e))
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
                            .map(|e| guard.collab.project_message(&req.actor, e))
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
        } => {
            let mut guard = rt.core.lock().expect("core lock poisoned");
            if let Err(err) = guard.collab.authorize_prepare_send(
                &req.actor,
                &channel,
                &target,
                session_id.as_deref(),
            ) {
                return IpcResponse::err(req_id, err.code(), err.to_string());
            }
            let now_ms = now_unix_ms();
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
                        persist_dispatch_outcome(&guard.store, outcome);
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
                        persist_dispatch_outcome(&guard.store, outcome);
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
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.collab.create_session(
                &req.actor,
                &channel,
                &conversation_id,
                assigned_actor,
                assigned_visibility,
                now_unix_ms(),
            ) {
                Ok(session) => {
                    let _ = guard.store.upsert_session(&session);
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
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.collab.assign_session(
                &req.actor,
                &session_id,
                &actor_id,
                visibility,
                now_unix_ms(),
            ) {
                Ok(session) => {
                    let _ = guard.store.upsert_session(&session);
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
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard.collab.handoff_session(
                &req.actor,
                &session_id,
                &to_actor,
                target_visibility,
                expected_revision,
                note,
                now_unix_ms(),
            ) {
                Ok((session, handoff)) => {
                    let _ = guard.store.upsert_session(&session);
                    let _ = guard.store.record_handoff(&handoff);
                    IpcResponse::ok(req_id, json!({ "session": session, "handoff": handoff }))
                }
                Err(err) => IpcResponse::err(req_id, err.code(), err.to_string()),
            }
        }
        IpcCommand::ResolveSession { session_id } => {
            let mut guard = rt.core.lock().expect("core lock poisoned");
            match guard
                .collab
                .resolve_session(&req.actor, &session_id, now_unix_ms())
            {
                Ok(session) => {
                    let _ = guard.store.upsert_session(&session);
                    IpcResponse::ok(req_id, json!({ "session": session }))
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
                    persist_dispatch_outcome(&guard.store, &outcome);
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
                    persist_dispatch_outcome(&guard.store, &outcome);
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
            approval_id,
            error_code,
        } => {
            let channels = rt.plugins.list_channels().await.unwrap_or_default();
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
                    persist_dispatch_outcome(&guard.store, &outcome);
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
    }
}
