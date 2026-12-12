use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use emo_core::{generate_hex_token, now_unix_ms};
use emo_proto::{
    AuthChallengeKind, AuthFieldSpec, ChannelStatus, Envelope, HostToPlugin, MAX_FRAME_BYTES,
    MessageView, PROTOCOL_VERSION, PluginActionSpec, PluginContact, PluginConversation, PluginInfo,
    PluginToHost, resolve_host_apps_icon, sanitize_avatar_data_uri,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::plugin_mgmt::{InstalledPlugin, enable_plugin, list_installed_plugins, load_plugin_dir};
use crate::qr::{RenderedQr, render_qr};
use crate::secrets::{inspect_plugin_secrets, load_plugin_secrets, set_plugin_secrets};
use crate::{DaemonError, EmoHome};

pub type InboundCallback = Arc<dyn Fn(Envelope, String, String) + Send + Sync>;
type PendingSendsMap = Arc<Mutex<HashMap<String, oneshot::Sender<Result<SentOutcome, String>>>>>;
type PendingConversationsMap =
    Arc<Mutex<HashMap<String, oneshot::Sender<Result<Vec<PluginConversation>, String>>>>>;
type PendingContactsMap =
    Arc<Mutex<HashMap<String, oneshot::Sender<Result<Vec<PluginContact>, String>>>>>;
type PendingMessagesMap =
    Arc<Mutex<HashMap<String, oneshot::Sender<Result<Vec<MessageView>, String>>>>>;
type PendingActionsMap = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, String>>>>>;

const MAX_AUTH_SESSIONS: usize = 8;
const AUTH_SESSION_TTL_MS: i64 = 5 * 60 * 1000;
const AUTH_FRAME_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone)]
pub struct SentOutcome {
    pub message_id: String,
    pub timestamp_ms: i64,
}

/// Sanitized response returned by `auth_start` / `auth_poll`.
/// NEVER contains any secret values — only challenge metadata or configured key names.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginAuthResponse {
    pub plugin_id: String,
    /// `"challenge"` or `"complete"`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AuthChallengeKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenge_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr: Option<RenderedQr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<AuthFieldSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub configured_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reloaded: Option<bool>,
}

struct RunningPlugin {
    installed: InstalledPlugin,
    actions: Vec<PluginActionSpec>,
    tx: mpsc::Sender<HostToPlugin>,
    pending_sends: PendingSendsMap,
    pending_conversations: PendingConversationsMap,
    pending_contacts: PendingContactsMap,
    pending_messages: PendingMessagesMap,
    pending_actions: PendingActionsMap,
    status: Arc<Mutex<LiveStatus>>,
    child: Arc<Mutex<Child>>,
}

struct ActiveAuthSession {
    plugin_id: String,
    plugin_session_id: String,
    enable_on_complete: bool,
    created_at_ms: i64,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    child: Child,
}

impl ActiveAuthSession {
    async fn shutdown(mut self) {
        let _ = write_ndjson_frame(
            &mut self.stdin,
            &HostToPlugin::Shutdown {
                reason: Some("auth_session_closed".into()),
            },
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_millis(250), self.child.wait()).await;
        let _ = self.child.kill().await;
    }
}

#[derive(Debug, Default, Clone)]
struct LiveStatus {
    connected: bool,
    last_error: Option<String>,
    /// Strictly in-memory sanitized runtime channel icon override (<= 32 KiB).
    icon: Option<String>,
}

pub struct PluginHost {
    home: EmoHome,
    inbound_cb: InboundCallback,
    plugins: Mutex<HashMap<String, Arc<RunningPlugin>>>,
    spawn_errors: Mutex<HashMap<String, String>>,
    auth_sessions: Mutex<HashMap<String, Arc<Mutex<Option<ActiveAuthSession>>>>>,
}

impl PluginHost {
    pub fn new(home: EmoHome, inbound_cb: InboundCallback) -> Self {
        Self {
            home,
            inbound_cb,
            plugins: Mutex::new(HashMap::new()),
            spawn_errors: Mutex::new(HashMap::new()),
            auth_sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Creates a lightweight standalone host (no inbound callback) suitable for
    /// offline `emo connect <plugin-id>` when no resident daemon is running.
    pub fn standalone_auth(home: EmoHome) -> Self {
        Self::new(home, Arc::new(|_, _, _| {}))
    }

    pub async fn reload(&self) -> Result<(), DaemonError> {
        self.shutdown_plugins_only().await;
        self.spawn_errors.lock().await.clear();
        let installed = list_installed_plugins(&self.home)?;
        for plugin in installed {
            if !plugin.enabled {
                continue;
            }
            let plugin_id = plugin.manifest.id.clone();
            let channel_id = plugin.manifest.channel_id.clone();
            match self.spawn_plugin(plugin).await {
                Ok(running) => {
                    self.plugins
                        .lock()
                        .await
                        .insert(channel_id, Arc::new(running));
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.spawn_errors
                        .lock()
                        .await
                        .insert(plugin_id.clone(), msg);
                    tracing::warn!(
                        channel_id = %channel_id,
                        error = %err,
                        "failed to start enabled channel plugin"
                    );
                }
            }
        }
        Ok(())
    }

    /// Hot-reloads a single plugin without disrupting other running channels.
    /// Returns `Ok(true)` if the plugin is enabled and running after reload,
    /// `Ok(false)` if disabled or not installed.
    pub async fn reload_plugin(&self, plugin_id: &str) -> Result<bool, DaemonError> {
        // Stop any existing running instance matching this plugin_id or channel_id.
        let existing: Option<Arc<RunningPlugin>> = {
            let mut guard = self.plugins.lock().await;
            let key = guard
                .iter()
                .find(|(ch, rp)| ch.as_str() == plugin_id || rp.installed.manifest.id == plugin_id)
                .map(|(ch, _)| ch.clone());
            key.and_then(|k| guard.remove(&k))
        };
        if let Some(rp) = existing {
            shutdown_running_plugin(rp).await;
        }
        self.spawn_errors.lock().await.remove(plugin_id);

        let dir = self.home.plugins_dir().join(plugin_id);
        if !dir.join("plugin.json").is_file() {
            return Ok(false);
        }
        let installed = load_plugin_dir(&dir)?;
        if !installed.enabled {
            return Ok(false);
        }
        let channel_id = installed.manifest.channel_id.clone();
        match self.spawn_plugin(installed).await {
            Ok(running) => {
                self.plugins
                    .lock()
                    .await
                    .insert(channel_id, Arc::new(running));
                Ok(true)
            }
            Err(err) => {
                let msg = err.to_string();
                self.spawn_errors
                    .lock()
                    .await
                    .insert(plugin_id.to_string(), msg);
                Err(err)
            }
        }
    }

    async fn spawn_plugin(&self, installed: InstalledPlugin) -> Result<RunningPlugin, DaemonError> {
        let mut cmd = Command::new(&installed.entrypoint_path);
        cmd.env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Minimal baseline environment variables with Finder-safe augmented PATH.
        cmd.env("PATH", crate::server::augmented_path());
        for base_var in ["HOME", "TMPDIR", "LANG", "LC_ALL"] {
            if let Ok(val) = std::env::var(base_var) {
                cmd.env(base_var, val);
            }
        }
        #[cfg(windows)]
        for win_var in [
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "SYSTEMROOT",
            "WINDIR",
            "TEMP",
            "TMP",
            "COMSPEC",
        ] {
            if let Ok(val) = std::env::var(win_var) {
                cmd.env(win_var, val);
            }
        }

        // Strict per-plugin secret isolation: load ONLY `$EMO_HOME/secrets/<plugin_id>.json`.
        // Plugin A NEVER receives plugin B's secrets.
        let plugin_secrets = load_plugin_secrets(&self.home, &installed.manifest.id)?;
        for (key, val) in &plugin_secrets {
            cmd.env(key, val.as_str());
        }

        // Fail closed if any required credential/env var is absent from BOTH
        // this plugin's isolated secret file and the host environment.
        for req in &installed.manifest.required_env {
            if plugin_secrets.contains_key(req) {
                continue;
            }
            match std::env::var(req) {
                Ok(val) if !val.is_empty() => {
                    cmd.env(req, val);
                }
                _ => {
                    return Err(DaemonError::Plugin(format!(
                        "missing required environment variable `{req}` for plugin `{}`",
                        installed.manifest.id
                    )));
                }
            }
        }

        // Inject optional env vars from host env only if not overridden by plugin secrets.
        for opt in &installed.manifest.optional_env {
            if plugin_secrets.contains_key(opt) {
                continue;
            }
            if let Ok(val) = std::env::var(opt)
                && !val.is_empty()
            {
                cmd.env(opt, val);
            }
        }

        let mut child = cmd.spawn().map_err(|e| {
            DaemonError::Plugin(format!("failed to spawn `{}`: {e}", installed.manifest.id))
        })?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| DaemonError::Plugin("plugin stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DaemonError::Plugin("plugin stdout unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| DaemonError::Plugin("plugin stderr unavailable".into()))?;

        // Drain stderr so the plugin never blocks on a full pipe; never log body content.
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut sink = Vec::new();
            while let Ok(n) = reader.read_until(b'\n', &mut sink).await {
                if n == 0 {
                    break;
                }
                sink.clear();
            }
        });

        let mut stdout_reader = BufReader::new(stdout);

        // Step 1: Protocol v1 handshake (Hello).
        let hello_actions =
            perform_hello_handshake(&mut stdin, &mut stdout_reader, &installed).await?;
        let actions = merge_action_specs(&installed.manifest.actions, &hello_actions);

        // Step 2: Send Connect command.
        let connect = HostToPlugin::Connect {
            channel_id: installed.manifest.channel_id.clone(),
            config: serde_json::json!({}),
        };
        write_ndjson_frame(&mut stdin, &connect).await?;

        let (tx, mut rx) = mpsc::channel::<HostToPlugin>(128);
        let pending_sends: PendingSendsMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_conversations: PendingConversationsMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_contacts: PendingContactsMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_messages: PendingMessagesMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_actions: PendingActionsMap = Arc::new(Mutex::new(HashMap::new()));
        let status = Arc::new(Mutex::new(LiveStatus::default()));

        // Writer task
        let status_writer = Arc::clone(&status);
        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                let is_shutdown = matches!(frame, HostToPlugin::Shutdown { .. });
                if write_ndjson_frame(&mut stdin, &frame).await.is_err() {
                    let mut st = status_writer.lock().await;
                    st.connected = false;
                    st.last_error = Some("stdin write failed".into());
                    break;
                }
                if is_shutdown {
                    break;
                }
            }
        });

        // Reader task
        let pending_reader = Arc::clone(&pending_sends);
        let pending_convs_reader = Arc::clone(&pending_conversations);
        let pending_contacts_reader = Arc::clone(&pending_contacts);
        let pending_msgs_reader = Arc::clone(&pending_messages);
        let pending_actions_reader = Arc::clone(&pending_actions);
        let status_reader = Arc::clone(&status);
        let inbound_cb = Arc::clone(&self.inbound_cb);
        let expected_channel = installed.manifest.channel_id.clone();
        let channel_display_name = installed.manifest.display_name.clone();

        tokio::spawn(async move {
            loop {
                match read_plugin_frame(&mut stdout_reader).await {
                    Ok(Some(frame)) => match frame {
                        PluginToHost::Inbound { envelope, text } => {
                            if envelope.source != expected_channel || envelope.validate().is_err() {
                                tracing::warn!(
                                    channel = %expected_channel,
                                    "dropped invalid inbound envelope from plugin"
                                );
                                continue;
                            }
                            {
                                let mut st = status_reader.lock().await;
                                st.connected = true;
                                st.last_error = None;
                            }
                            (inbound_cb)(envelope, text, channel_display_name.clone());
                        }
                        PluginToHost::SendResult {
                            request_id,
                            ok,
                            message_id,
                            timestamp_ms,
                            error,
                        } => {
                            if ok {
                                let mut st = status_reader.lock().await;
                                st.connected = true;
                                st.last_error = None;
                            }
                            let outcome = if ok {
                                Ok(SentOutcome {
                                    message_id: message_id
                                        .unwrap_or_else(|| format!("sent_{request_id}")),
                                    timestamp_ms: timestamp_ms
                                        .unwrap_or_else(emo_core::now_unix_ms),
                                })
                            } else {
                                Err(error.unwrap_or_else(|| "plugin send failed".into()))
                            };
                            if let Some(waiter) = pending_reader.lock().await.remove(&request_id) {
                                let _ = waiter.send(outcome);
                            }
                        }
                        PluginToHost::Status {
                            connected, detail, ..
                        } => {
                            let mut st = status_reader.lock().await;
                            st.connected = connected;
                            st.last_error = if connected { None } else { detail };
                        }
                        PluginToHost::Shutdown { .. } => {
                            let mut st = status_reader.lock().await;
                            st.connected = false;
                            break;
                        }
                        PluginToHost::Conversations {
                            request_id,
                            conversations,
                            error,
                        } => {
                            let res = match error {
                                Some(err) => Err(err),
                                None => Ok(conversations),
                            };
                            if let Some(waiter) =
                                pending_convs_reader.lock().await.remove(&request_id)
                            {
                                let _ = waiter.send(res);
                            }
                        }
                        PluginToHost::Contacts {
                            request_id,
                            contacts,
                            error,
                        } => {
                            let res = match error {
                                Some(err) => Err(err),
                                None => Ok(contacts),
                            };
                            if let Some(waiter) =
                                pending_contacts_reader.lock().await.remove(&request_id)
                            {
                                let _ = waiter.send(res);
                            }
                        }
                        PluginToHost::Messages {
                            request_id,
                            messages,
                            error,
                            ..
                        } => {
                            let res = match error {
                                Some(err) => Err(err),
                                None => Ok(messages),
                            };
                            if let Some(waiter) =
                                pending_msgs_reader.lock().await.remove(&request_id)
                            {
                                let _ = waiter.send(res);
                            }
                        }
                        PluginToHost::ActionResult {
                            request_id,
                            ok,
                            data,
                            error,
                        } => {
                            let res = if ok {
                                Ok(data.unwrap_or(Value::Null))
                            } else {
                                Err(error.unwrap_or_else(|| "plugin action failed".into()))
                            };
                            if let Some(waiter) =
                                pending_actions_reader.lock().await.remove(&request_id)
                            {
                                let _ = waiter.send(res);
                            }
                        }
                        PluginToHost::ChannelIcon { icon } => {
                            let sanitized = icon.as_deref().and_then(sanitize_avatar_data_uri);
                            let mut st = status_reader.lock().await;
                            st.icon = sanitized;
                        }
                        PluginToHost::Hello { .. }
                        | PluginToHost::AuthChallenge { .. }
                        | PluginToHost::AuthComplete { .. }
                        | PluginToHost::AuthError { .. } => {}
                    },
                    Ok(None) => {
                        let mut st = status_reader.lock().await;
                        st.connected = false;
                        break;
                    }
                    Err(err) => {
                        let mut st = status_reader.lock().await;
                        st.connected = false;
                        st.last_error = Some(err.to_string());
                        break;
                    }
                }
            }
            // Fail any remaining pending requests.
            let mut map = pending_reader.lock().await;
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("plugin disconnected".into()));
            }
            for (_, tx) in pending_convs_reader.lock().await.drain() {
                let _ = tx.send(Err("plugin disconnected".into()));
            }
            for (_, tx) in pending_contacts_reader.lock().await.drain() {
                let _ = tx.send(Err("plugin disconnected".into()));
            }
            for (_, tx) in pending_msgs_reader.lock().await.drain() {
                let _ = tx.send(Err("plugin disconnected".into()));
            }
            for (_, tx) in pending_actions_reader.lock().await.drain() {
                let _ = tx.send(Err("plugin disconnected".into()));
            }
        });

        Ok(RunningPlugin {
            installed,
            actions,
            tx,
            pending_sends,
            pending_conversations,
            pending_contacts,
            pending_messages,
            pending_actions,
            status,
            child: Arc::new(Mutex::new(child)),
        })
    }

    /// Generic, channel-agnostic interactive auth start (`HostToPlugin::AuthStart`).
    /// Spawns a dedicated isolated auth subprocess for `plugin_id` (receiving ONLY that
    /// plugin's own secrets), performs `Hello`, sends `AuthStart`, and returns either
    /// a rendered challenge (QR / fields / oauth_url) or completes immediately by storing
    /// returned secrets directly into `$EMO_HOME/secrets/<plugin_id>.json` (`0600`).
    pub async fn auth_start(
        &self,
        plugin_id: &str,
        params: Value,
        enable: bool,
    ) -> Result<PluginAuthResponse, DaemonError> {
        self.prune_expired_auth_sessions().await;

        let dir = self.home.plugins_dir().join(plugin_id);
        let installed = load_plugin_dir(&dir)?;

        let mut cmd = Command::new(&installed.entrypoint_path);
        cmd.env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        cmd.env("PATH", crate::server::augmented_path());
        for base_var in ["HOME", "TMPDIR", "LANG", "LC_ALL"] {
            if let Ok(val) = std::env::var(base_var) {
                cmd.env(base_var, val);
            }
        }
        #[cfg(windows)]
        for win_var in [
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "SYSTEMROOT",
            "WINDIR",
            "TEMP",
            "TMP",
            "COMSPEC",
        ] {
            if let Ok(val) = std::env::var(win_var) {
                cmd.env(win_var, val);
            }
        }
        // Strictly isolated: load ONLY this plugin's existing secrets if any.
        let plugin_secrets = load_plugin_secrets(&self.home, &installed.manifest.id)?;
        for (k, v) in &plugin_secrets {
            cmd.env(k, v.as_str());
        }
        // Also forward host env only for this plugin's declared optional/required vars.
        for env_name in installed
            .manifest
            .required_env
            .iter()
            .chain(installed.manifest.optional_env.iter())
        {
            if !plugin_secrets.contains_key(env_name)
                && let Ok(val) = std::env::var(env_name)
                && !val.is_empty()
            {
                cmd.env(env_name, val);
            }
        }

        let mut child = cmd.spawn().map_err(|e| {
            DaemonError::Plugin(format!(
                "failed to spawn auth subprocess for `{}`: {e}",
                installed.manifest.id
            ))
        })?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| DaemonError::Plugin("plugin auth stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DaemonError::Plugin("plugin auth stdout unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| DaemonError::Plugin("plugin auth stderr unavailable".into()))?;
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut sink = Vec::new();
            while let Ok(n) = reader.read_until(b'\n', &mut sink).await {
                if n == 0 {
                    break;
                }
                sink.clear();
            }
        });

        let mut stdout_reader = BufReader::new(stdout);
        perform_hello_handshake(&mut stdin, &mut stdout_reader, &installed).await?;

        let request_id = format!("auth_{}", generate_hex_token(8));
        write_ndjson_frame(
            &mut stdin,
            &HostToPlugin::AuthStart {
                request_id: request_id.clone(),
                params,
            },
        )
        .await?;

        let reply = read_auth_reply(&mut stdout_reader, &request_id).await?;
        match reply {
            PluginToHost::AuthChallenge {
                session_id,
                kind,
                status,
                qr_url,
                oauth_url,
                fields,
                detail,
                ..
            } => {
                let qr = match qr_url.as_deref() {
                    Some(url) if !url.trim().is_empty() => Some(render_qr(url.trim())?),
                    _ => None,
                };
                let auth_session_id = format!("auths_{}", generate_hex_token(12));
                let active = ActiveAuthSession {
                    plugin_id: installed.manifest.id.clone(),
                    plugin_session_id: session_id,
                    enable_on_complete: enable,
                    created_at_ms: now_unix_ms(),
                    stdin,
                    stdout: stdout_reader,
                    child,
                };
                {
                    let mut sessions = self.auth_sessions.lock().await;
                    if sessions.len() >= MAX_AUTH_SESSIONS {
                        // Drop oldest session slot to bound resource usage.
                        if let Some(evict_key) = sessions.keys().next().cloned()
                            && let Some(evicted) = sessions.remove(&evict_key)
                        {
                            tokio::spawn(async move {
                                if let Some(s) = evicted.lock().await.take() {
                                    s.shutdown().await;
                                }
                            });
                        }
                    }
                    sessions.insert(auth_session_id.clone(), Arc::new(Mutex::new(Some(active))));
                }

                Ok(PluginAuthResponse {
                    plugin_id: installed.manifest.id,
                    status: "challenge".into(),
                    auth_session_id: Some(auth_session_id),
                    kind: Some(kind),
                    challenge_status: status,
                    qr_url,
                    qr,
                    oauth_url,
                    fields,
                    detail,
                    configured: None,
                    configured_keys: Vec::new(),
                    enabled: None,
                    reloaded: None,
                })
            }
            PluginToHost::AuthComplete {
                secrets, detail, ..
            } => {
                let session = ActiveAuthSession {
                    plugin_id: installed.manifest.id.clone(),
                    plugin_session_id: String::new(),
                    enable_on_complete: enable,
                    created_at_ms: now_unix_ms(),
                    stdin,
                    stdout: stdout_reader,
                    child,
                };
                session.shutdown().await;
                self.finalize_auth_complete(&installed.manifest.id, secrets, enable, detail)
                    .await
            }
            PluginToHost::AuthError { error, .. } => {
                let _ = child.kill().await;
                Err(DaemonError::Plugin(error))
            }
            other => {
                let _ = child.kill().await;
                Err(DaemonError::Plugin(format!(
                    "unexpected plugin response to auth_start: {other:?}"
                )))
            }
        }
    }

    /// Generic interactive auth poll (`HostToPlugin::AuthPoll`).
    pub async fn auth_poll(
        &self,
        auth_session_id: &str,
        params: Value,
        enable_override: Option<bool>,
    ) -> Result<PluginAuthResponse, DaemonError> {
        self.prune_expired_auth_sessions().await;

        let slot = {
            let guard = self.auth_sessions.lock().await;
            guard.get(auth_session_id).cloned()
        }
        .ok_or_else(|| {
            DaemonError::InvalidInput(format!(
                "unknown or expired auth session `{auth_session_id}`"
            ))
        })?;

        let mut slot_guard = slot.lock().await;
        let session = slot_guard.as_mut().ok_or_else(|| {
            DaemonError::InvalidInput(format!("auth session `{auth_session_id}` already closed"))
        })?;

        let plugin_id = session.plugin_id.clone();
        let enable = enable_override.unwrap_or(session.enable_on_complete);
        let request_id = format!("authp_{}", generate_hex_token(8));
        let frame = HostToPlugin::AuthPoll {
            request_id: request_id.clone(),
            session_id: session.plugin_session_id.clone(),
            params,
        };

        if let Err(err) = write_ndjson_frame(&mut session.stdin, &frame).await {
            if let Some(s) = slot_guard.take() {
                s.shutdown().await;
            }
            self.auth_sessions.lock().await.remove(auth_session_id);
            return Err(err);
        }

        let reply = match read_auth_reply(&mut session.stdout, &request_id).await {
            Ok(r) => r,
            Err(err) => {
                if let Some(s) = slot_guard.take() {
                    s.shutdown().await;
                }
                self.auth_sessions.lock().await.remove(auth_session_id);
                return Err(err);
            }
        };

        match reply {
            PluginToHost::AuthChallenge {
                session_id,
                kind,
                status,
                qr_url,
                oauth_url,
                fields,
                detail,
                ..
            } => {
                if !session_id.is_empty() {
                    session.plugin_session_id = session_id;
                }
                let qr = match qr_url.as_deref() {
                    Some(url) if !url.trim().is_empty() => Some(render_qr(url.trim())?),
                    _ => None,
                };
                Ok(PluginAuthResponse {
                    plugin_id,
                    status: "challenge".into(),
                    auth_session_id: Some(auth_session_id.to_string()),
                    kind: Some(kind),
                    challenge_status: status,
                    qr_url,
                    qr,
                    oauth_url,
                    fields,
                    detail,
                    configured: None,
                    configured_keys: Vec::new(),
                    enabled: None,
                    reloaded: None,
                })
            }
            PluginToHost::AuthComplete {
                secrets, detail, ..
            } => {
                if let Some(s) = slot_guard.take() {
                    s.shutdown().await;
                }
                drop(slot_guard);
                self.auth_sessions.lock().await.remove(auth_session_id);
                self.finalize_auth_complete(&plugin_id, secrets, enable, detail)
                    .await
            }
            PluginToHost::AuthError {
                error, retryable, ..
            } => {
                if !retryable {
                    if let Some(s) = slot_guard.take() {
                        s.shutdown().await;
                    }
                    drop(slot_guard);
                    self.auth_sessions.lock().await.remove(auth_session_id);
                }
                Err(DaemonError::Plugin(error))
            }
            other => {
                if let Some(s) = slot_guard.take() {
                    s.shutdown().await;
                }
                drop(slot_guard);
                self.auth_sessions.lock().await.remove(auth_session_id);
                Err(DaemonError::Plugin(format!(
                    "unexpected plugin response to auth_poll: {other:?}"
                )))
            }
        }
    }

    pub async fn auth_cancel(&self, auth_session_id: &str) -> Result<bool, DaemonError> {
        let removed = self.auth_sessions.lock().await.remove(auth_session_id);
        if let Some(slot) = removed {
            if let Some(s) = slot.lock().await.take() {
                s.shutdown().await;
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn finalize_auth_complete(
        &self,
        plugin_id: &str,
        secrets: std::collections::BTreeMap<String, String>,
        enable: bool,
        detail: Option<String>,
    ) -> Result<PluginAuthResponse, DaemonError> {
        // Store returned secrets strictly under `$EMO_HOME/secrets/<plugin_id>.json` (0600).
        // Secrets are NEVER echoed back in the response.
        let secret_status = if secrets.is_empty() {
            inspect_plugin_secrets(&self.home, plugin_id)?
        } else {
            set_plugin_secrets(&self.home, plugin_id, secrets, true)?
        };

        let mut enabled = false;
        let mut reloaded = false;
        if enable {
            if enable_plugin(&self.home, plugin_id).is_ok() {
                enabled = true;
                reloaded = self.reload_plugin(plugin_id).await.unwrap_or(false);
            }
        } else {
            let dir = self.home.plugins_dir().join(plugin_id);
            if dir.join("enabled").exists() {
                enabled = true;
                reloaded = self.reload_plugin(plugin_id).await.unwrap_or(false);
            }
        }

        Ok(PluginAuthResponse {
            plugin_id: plugin_id.to_string(),
            status: "complete".into(),
            auth_session_id: None,
            kind: None,
            challenge_status: Some("complete".into()),
            qr_url: None,
            qr: None,
            oauth_url: None,
            fields: Vec::new(),
            detail,
            configured: Some(secret_status.configured),
            configured_keys: secret_status.configured_keys,
            enabled: Some(enabled),
            reloaded: Some(reloaded),
        })
    }

    async fn prune_expired_auth_sessions(&self) {
        let now = now_unix_ms();
        let mut to_close = Vec::new();
        {
            let mut guard = self.auth_sessions.lock().await;
            let keys: Vec<String> = guard.keys().cloned().collect();
            for key in keys {
                let expired = guard.get(&key).is_some_and(|slot| {
                    slot.try_lock()
                        .is_ok_and(|slot_guard| match slot_guard.as_ref() {
                            Some(s) => now.saturating_sub(s.created_at_ms) > AUTH_SESSION_TTL_MS,
                            None => true,
                        })
                });
                if expired && let Some(removed) = guard.remove(&key) {
                    to_close.push(removed);
                }
            }
        }
        for slot in to_close {
            if let Some(s) = slot.lock().await.take() {
                s.shutdown().await;
            }
        }
    }

    pub async fn send_text(
        &self,
        channel_id: &str,
        conversation_id: &str,
        text: String,
        reply_to: Option<String>,
    ) -> Result<SentOutcome, DaemonError> {
        let plugin = {
            let guard = self.plugins.lock().await;
            guard.get(channel_id).cloned()
        }
        .ok_or_else(|| {
            DaemonError::Plugin(format!("channel `{channel_id}` has no active plugin"))
        })?;

        if !plugin
            .installed
            .manifest
            .capabilities
            .iter()
            .any(|c| c == "send_text")
        {
            return Err(DaemonError::Plugin(format!(
                "channel `{channel_id}` does not declare send_text capability"
            )));
        }

        let request_id = format!("req_{}", generate_hex_token(8));
        let (resp_tx, resp_rx) = oneshot::channel();
        plugin
            .pending_sends
            .lock()
            .await
            .insert(request_id.clone(), resp_tx);

        let frame = HostToPlugin::Send {
            request_id: request_id.clone(),
            conversation_id: conversation_id.to_string(),
            text,
            reply_to,
        };
        if plugin.tx.send(frame).await.is_err() {
            plugin.pending_sends.lock().await.remove(&request_id);
            return Err(DaemonError::Plugin("plugin channel closed".into()));
        }

        let outcome = tokio::time::timeout(Duration::from_secs(15), resp_rx)
            .await
            .map_err(|_| DaemonError::Timeout)?
            .map_err(|_| DaemonError::Plugin("plugin dropped send response".into()))?;

        outcome.map_err(DaemonError::Plugin)
    }

    /// Pulls live conversation lists from running plugins that declare `list_conversations`.
    /// Plugins without the capability are skipped cleanly (fallback).
    pub async fn list_plugin_conversations(
        &self,
        channel: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<(String, PluginConversation)>, DaemonError> {
        let targets: Vec<(String, Arc<RunningPlugin>)> = {
            let guard = self.plugins.lock().await;
            guard
                .iter()
                .filter(|(ch, _)| channel.is_none_or(|wanted| wanted == ch.as_str()))
                .map(|(ch, rp)| (ch.clone(), Arc::clone(rp)))
                .collect()
        };

        let mut all = Vec::new();
        for (channel_id, plugin) in targets {
            if !plugin
                .installed
                .manifest
                .capabilities
                .iter()
                .any(|c| c == "list_conversations")
            {
                continue;
            }
            let request_id = format!("conv_{}", generate_hex_token(8));
            let (tx, rx) = oneshot::channel();
            plugin
                .pending_conversations
                .lock()
                .await
                .insert(request_id.clone(), tx);
            if plugin
                .tx
                .send(HostToPlugin::ListConversations {
                    request_id: request_id.clone(),
                    limit,
                })
                .await
                .is_err()
            {
                plugin
                    .pending_conversations
                    .lock()
                    .await
                    .remove(&request_id);
                continue;
            }
            match tokio::time::timeout(Duration::from_secs(12), rx).await {
                Ok(Ok(Ok(items))) => {
                    for mut item in items {
                        item.avatar = item
                            .avatar
                            .as_deref()
                            .and_then(emo_proto::sanitize_avatar_data_uri);
                        item.owner_avatar = item
                            .owner_avatar
                            .as_deref()
                            .and_then(emo_proto::sanitize_avatar_data_uri);
                        item.owner_name = item
                            .owner_name
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                            .map(str::to_owned);
                        all.push((channel_id.clone(), item));
                    }
                }
                _ => {
                    plugin
                        .pending_conversations
                        .lock()
                        .await
                        .remove(&request_id);
                }
            }
        }
        Ok(all)
    }

    /// Pulls live contacts/groups directory from running plugins that declare `list_contacts`.
    /// Strictly in-memory; never persisted to disk.
    pub async fn list_contacts(
        &self,
        channel: Option<&str>,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<(String, PluginContact)>, DaemonError> {
        let targets: Vec<(String, Arc<RunningPlugin>)> = {
            let guard = self.plugins.lock().await;
            guard
                .iter()
                .filter(|(ch, _)| channel.is_none_or(|wanted| wanted == ch.as_str()))
                .map(|(ch, rp)| (ch.clone(), Arc::clone(rp)))
                .collect()
        };

        let mut all = Vec::new();
        for (channel_id, plugin) in targets {
            if !plugin
                .installed
                .manifest
                .capabilities
                .iter()
                .any(|c| c == "list_contacts")
            {
                continue;
            }
            let request_id = format!("ct_{}", generate_hex_token(8));
            let (tx, rx) = oneshot::channel();
            plugin
                .pending_contacts
                .lock()
                .await
                .insert(request_id.clone(), tx);
            if plugin
                .tx
                .send(HostToPlugin::ListContacts {
                    request_id: request_id.clone(),
                    query: query.map(ToOwned::to_owned),
                    limit,
                })
                .await
                .is_err()
            {
                plugin.pending_contacts.lock().await.remove(&request_id);
                continue;
            }
            match tokio::time::timeout(Duration::from_secs(12), rx).await {
                Ok(Ok(Ok(items))) => {
                    for mut item in items {
                        item.avatar = item
                            .avatar
                            .as_deref()
                            .and_then(emo_proto::sanitize_avatar_data_uri);
                        all.push((channel_id.clone(), item));
                    }
                }
                _ => {
                    plugin.pending_contacts.lock().await.remove(&request_id);
                }
            }
        }
        Ok(all)
    }

    /// Pulls recent messages on-demand from a running plugin declaring `fetch_messages`.
    /// Returns `Ok(None)` when the plugin does not declare `fetch_messages` so the
    /// daemon falls back cleanly to the in-memory ring buffer.
    pub async fn fetch_messages(
        &self,
        channel_id: &str,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Option<Vec<MessageView>>, DaemonError> {
        let plugin = {
            let guard = self.plugins.lock().await;
            guard.get(channel_id).cloned()
        };
        let Some(plugin) = plugin else {
            return Ok(None);
        };
        if !plugin
            .installed
            .manifest
            .capabilities
            .iter()
            .any(|c| c == "fetch_messages")
        {
            return Ok(None);
        }

        let request_id = format!("hist_{}", generate_hex_token(8));
        let (tx, rx) = oneshot::channel();
        plugin
            .pending_messages
            .lock()
            .await
            .insert(request_id.clone(), tx);
        if plugin
            .tx
            .send(HostToPlugin::FetchMessages {
                request_id: request_id.clone(),
                conversation_id: conversation_id.to_string(),
                limit,
            })
            .await
            .is_err()
        {
            plugin.pending_messages.lock().await.remove(&request_id);
            return Err(DaemonError::Plugin("plugin channel closed".into()));
        }

        let outcome = tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .map_err(|_| {
                // Clean up pending waiter asynchronously if timed out.
                DaemonError::Timeout
            })?
            .map_err(|_| DaemonError::Plugin("plugin dropped fetch_messages response".into()))?;

        let raw_msgs = outcome.map_err(DaemonError::Plugin)?;
        // Enforce source/envelope integrity before returning to daemon visibility projection.
        let valid: Vec<MessageView> = raw_msgs
            .into_iter()
            .filter(|m| m.envelope.source == channel_id && m.envelope.validate().is_ok())
            .collect();
        Ok(Some(valid))
    }

    /// Lists plugin-declared extension actions (merging running `Hello.actions` and manifest `actions`).
    pub async fn list_plugin_actions(
        &self,
        channel: Option<&str>,
    ) -> Result<Vec<(String, PluginActionSpec)>, DaemonError> {
        let installed = list_installed_plugins(&self.home)?;
        let running = self.plugins.lock().await;
        let mut out = Vec::new();
        for item in installed {
            if let Some(wanted) = channel
                && item.manifest.channel_id != wanted
                && item.manifest.id != wanted
            {
                continue;
            }
            let actions = if let Some(rp) = running.get(&item.manifest.channel_id) {
                rp.actions.clone()
            } else {
                item.manifest.actions.clone()
            };
            for spec in actions {
                out.push((item.manifest.channel_id.clone(), spec));
            }
        }
        Ok(out)
    }

    /// Invokes a plugin-declared extension action (`HostToPlugin::InvokeAction`).
    /// Enforces fail-closed approval gating when `spec.requires_approval == true`:
    /// non-human actors are always forbidden; human owner must explicitly pass `approved: true`.
    pub async fn invoke_plugin_action(
        &self,
        channel_id: &str,
        action: &str,
        params: Value,
        is_human: bool,
        approved: bool,
    ) -> Result<Value, DaemonError> {
        let plugin = {
            let guard = self.plugins.lock().await;
            guard.get(channel_id).cloned()
        }
        .ok_or_else(|| {
            DaemonError::Plugin(format!("channel `{channel_id}` has no active plugin"))
        })?;

        let spec = plugin
            .actions
            .iter()
            .find(|a| a.name == action)
            .ok_or_else(|| DaemonError::Ipc {
                code: "not_found".into(),
                message: format!(
                    "plugin `{channel_id}` does not declare extension action `{action}`"
                ),
            })?;

        if spec.requires_approval {
            if !is_human {
                return Err(DaemonError::Ipc {
                    code: "forbidden".into(),
                    message: format!(
                        "action `{channel_id}.{action}` requires explicit human owner approval"
                    ),
                });
            }
            if !approved {
                return Err(DaemonError::Ipc {
                    code: "approval_required".into(),
                    message: format!(
                        "action `{channel_id}.{action}` declares requires_approval=true; pass approved=true / --approve to confirm"
                    ),
                });
            }
        }

        let request_id = format!("act_{}", generate_hex_token(8));
        let (tx, rx) = oneshot::channel();
        plugin
            .pending_actions
            .lock()
            .await
            .insert(request_id.clone(), tx);
        if plugin
            .tx
            .send(HostToPlugin::InvokeAction {
                request_id: request_id.clone(),
                action: action.to_string(),
                params,
            })
            .await
            .is_err()
        {
            plugin.pending_actions.lock().await.remove(&request_id);
            return Err(DaemonError::Plugin("plugin channel closed".into()));
        }

        let outcome = tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| DaemonError::Timeout)?
            .map_err(|_| DaemonError::Plugin("plugin dropped action response".into()))?;

        outcome.map_err(DaemonError::Plugin)
    }

    /// Resolves the human-readable display name for `channel_id` from running or
    /// installed plugin manifests, falling back cleanly to `channel_id`.
    pub async fn resolve_channel_display_name(&self, channel_id: &str) -> String {
        {
            let running = self.plugins.lock().await;
            if let Some(rp) = running.get(channel_id) {
                return rp.installed.manifest.display_name.clone();
            }
        }
        if let Ok(installed) = list_installed_plugins(&self.home) {
            for item in installed {
                if item.manifest.channel_id == channel_id || item.manifest.id == channel_id {
                    return item.manifest.display_name;
                }
            }
        }
        channel_id.to_string()
    }

    pub async fn list_channels(&self) -> Result<Vec<ChannelStatus>, DaemonError> {
        let installed = list_installed_plugins(&self.home)?;
        let running = self.plugins.lock().await;
        let spawn_errors = self.spawn_errors.lock().await;
        let mut out = Vec::with_capacity(installed.len());
        for item in installed {
            let (connected, last_error, live_icon) =
                if let Some(rp) = running.get(&item.manifest.channel_id) {
                    let st = rp.status.lock().await;
                    (st.connected, st.last_error.clone(), st.icon.clone())
                } else {
                    (false, spawn_errors.get(&item.manifest.id).cloned(), None)
                };
            let icon = live_icon.or_else(|| resolve_host_apps_icon(&item.manifest.host_apps));
            out.push(ChannelStatus {
                channel_id: item.manifest.channel_id,
                plugin_id: item.manifest.id,
                display_name: item.manifest.display_name,
                connected,
                enabled: item.enabled,
                capabilities: item.manifest.capabilities,
                last_error,
                icon,
            });
        }
        Ok(out)
    }

    pub async fn list_plugins(&self) -> Result<Vec<PluginInfo>, DaemonError> {
        let installed = list_installed_plugins(&self.home)?;
        let running = self.plugins.lock().await;
        let spawn_errors = self.spawn_errors.lock().await;
        let mut out = Vec::with_capacity(installed.len());
        for item in installed {
            let (connected, last_error, actions, live_icon) =
                if let Some(rp) = running.get(&item.manifest.channel_id) {
                    let st = rp.status.lock().await;
                    (
                        st.connected,
                        st.last_error.clone(),
                        rp.actions.clone(),
                        st.icon.clone(),
                    )
                } else {
                    (
                        false,
                        spawn_errors.get(&item.manifest.id).cloned(),
                        item.manifest.actions.clone(),
                        None,
                    )
                };
            let icon = live_icon.or_else(|| resolve_host_apps_icon(&item.manifest.host_apps));
            let secret_status = inspect_plugin_secrets(&self.home, &item.manifest.id).ok();
            out.push(PluginInfo {
                id: item.manifest.id,
                channel_id: item.manifest.channel_id,
                display_name: item.manifest.display_name,
                version: item.manifest.version,
                enabled: item.enabled,
                connected,
                capabilities: item.manifest.capabilities,
                required_env: item.manifest.required_env,
                optional_env: item.manifest.optional_env,
                configured: secret_status.as_ref().is_some_and(|s| s.configured),
                configured_keys: secret_status.map(|s| s.configured_keys).unwrap_or_default(),
                last_error,
                actions,
                icon,
            });
        }
        Ok(out)
    }

    async fn shutdown_plugins_only(&self) {
        let drained: Vec<Arc<RunningPlugin>> = {
            let mut guard = self.plugins.lock().await;
            guard.drain().map(|(_, p)| p).collect()
        };
        for rp in drained {
            shutdown_running_plugin(rp).await;
        }
    }

    pub async fn shutdown_all(&self) {
        self.shutdown_plugins_only().await;
        let auth_drained: Vec<Arc<Mutex<Option<ActiveAuthSession>>>> = {
            let mut guard = self.auth_sessions.lock().await;
            guard.drain().map(|(_, s)| s).collect()
        };
        for slot in auth_drained {
            if let Some(s) = slot.lock().await.take() {
                s.shutdown().await;
            }
        }
    }
}

async fn shutdown_running_plugin(rp: Arc<RunningPlugin>) {
    let _ = rp
        .tx
        .send(HostToPlugin::Shutdown {
            reason: Some("daemon_shutdown".into()),
        })
        .await;
    let mut child = rp.child.lock().await;
    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
    let _ = child.kill().await;
}

async fn perform_hello_handshake<W: tokio::io::AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    stdin: &mut W,
    stdout_reader: &mut BufReader<R>,
    installed: &InstalledPlugin,
) -> Result<Vec<PluginActionSpec>, DaemonError> {
    let hello = HostToPlugin::Hello {
        protocol_version: PROTOCOL_VERSION,
        host_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    write_ndjson_frame(stdin, &hello).await?;

    let hello_reply =
        tokio::time::timeout(Duration::from_secs(5), read_plugin_frame(stdout_reader))
            .await
            .map_err(|_| DaemonError::Timeout)??
            .ok_or_else(|| DaemonError::Plugin("plugin exited before hello".into()))?;

    match hello_reply {
        PluginToHost::Hello {
            protocol_version,
            plugin_id,
            channel_id,
            actions,
            ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(DaemonError::Plugin(format!(
                    "plugin protocol version mismatch: {protocol_version}"
                )));
            }
            if plugin_id != installed.manifest.id || channel_id != installed.manifest.channel_id {
                return Err(DaemonError::Plugin(
                    "plugin hello identity does not match manifest".into(),
                ));
            }
            Ok(actions)
        }
        _ => Err(DaemonError::Plugin(
            "expected hello frame from plugin".into(),
        )),
    }
}

fn merge_action_specs(
    manifest_actions: &[PluginActionSpec],
    hello_actions: &[PluginActionSpec],
) -> Vec<PluginActionSpec> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for spec in hello_actions.iter().chain(manifest_actions.iter()) {
        if seen.insert(spec.name.clone()) {
            out.push(spec.clone());
        }
    }
    out
}

async fn read_auth_reply<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    expected_request_id: &str,
) -> Result<PluginToHost, DaemonError> {
    let deadline = tokio::time::Instant::now() + AUTH_FRAME_TIMEOUT;
    loop {
        let frame = tokio::time::timeout_at(deadline, read_plugin_frame(reader))
            .await
            .map_err(|_| DaemonError::Timeout)??
            .ok_or_else(|| {
                DaemonError::Plugin("plugin exited before replying to auth request".into())
            })?;
        match &frame {
            PluginToHost::AuthChallenge { request_id, .. }
            | PluginToHost::AuthComplete { request_id, .. }
            | PluginToHost::AuthError { request_id, .. } => {
                if request_id == expected_request_id || request_id.is_empty() {
                    return Ok(frame);
                }
            }
            PluginToHost::Status { .. } => {
                // Ignore informational status frames while awaiting auth response.
                continue;
            }
            _ => return Ok(frame),
        }
    }
}

async fn write_ndjson_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &HostToPlugin,
) -> Result<(), DaemonError> {
    let mut line = serde_json::to_vec(frame)?;
    if line.len() + 1 > MAX_FRAME_BYTES {
        return Err(DaemonError::Plugin(
            "outbound plugin frame too large".into(),
        ));
    }
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_plugin_frame<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<Option<PluginToHost>, DaemonError> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = read_bounded_line(reader, &mut buf, MAX_FRAME_BYTES).await?;
        if n == 0 {
            return Ok(None);
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let frame: PluginToHost = serde_json::from_slice(&buf)?;
        return Ok(Some(frame));
    }
}

pub(crate) async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, DaemonError> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                return Err(DaemonError::Plugin(
                    "NDJSON frame exceeds 2 MiB limit".into(),
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            total += take;
            return Ok(total);
        }
        let len = available.len();
        if total + len > max_bytes {
            return Err(DaemonError::Plugin(
                "NDJSON frame exceeds 2 MiB limit".into(),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}
