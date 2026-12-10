use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use emo_core::generate_hex_token;
use emo_proto::{
    ChannelStatus, Envelope, HostToPlugin, MAX_FRAME_BYTES, PROTOCOL_VERSION, PluginInfo,
    PluginToHost,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::plugin_mgmt::{InstalledPlugin, list_installed_plugins};
use crate::{DaemonError, EmoHome};

pub type InboundCallback = Arc<dyn Fn(Envelope, String) + Send + Sync>;
type PendingSendsMap = Arc<Mutex<HashMap<String, oneshot::Sender<Result<SentOutcome, String>>>>>;

#[derive(Debug, Clone)]
pub struct SentOutcome {
    pub message_id: String,
    pub timestamp_ms: i64,
}

struct RunningPlugin {
    installed: InstalledPlugin,
    tx: mpsc::Sender<HostToPlugin>,
    pending_sends: PendingSendsMap,
    status: Arc<Mutex<LiveStatus>>,
    child: Arc<Mutex<Child>>,
}

#[derive(Debug, Default, Clone)]
struct LiveStatus {
    connected: bool,
    last_error: Option<String>,
}

pub struct PluginHost {
    home: EmoHome,
    inbound_cb: InboundCallback,
    plugins: Mutex<HashMap<String, Arc<RunningPlugin>>>,
}

impl PluginHost {
    pub fn new(home: EmoHome, inbound_cb: InboundCallback) -> Self {
        Self {
            home,
            inbound_cb,
            plugins: Mutex::new(HashMap::new()),
        }
    }

    pub async fn reload(&self) -> Result<(), DaemonError> {
        self.shutdown_all().await;
        let installed = list_installed_plugins(&self.home)?;
        for plugin in installed {
            if !plugin.enabled {
                continue;
            }
            let channel_id = plugin.manifest.channel_id.clone();
            match self.spawn_plugin(plugin).await {
                Ok(running) => {
                    self.plugins
                        .lock()
                        .await
                        .insert(channel_id, Arc::new(running));
                }
                Err(err) => {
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

    async fn spawn_plugin(&self, installed: InstalledPlugin) -> Result<RunningPlugin, DaemonError> {
        let mut cmd = Command::new(&installed.entrypoint_path);
        cmd.env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Minimal baseline environment variables.
        for base_var in ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL"] {
            if let Ok(val) = std::env::var(base_var) {
                cmd.env(base_var, val);
            }
        }

        // Fail closed if any required credential/env var is absent or empty.
        for req in &installed.manifest.required_env {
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

        for opt in &installed.manifest.optional_env {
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
        let hello = HostToPlugin::Hello {
            protocol_version: PROTOCOL_VERSION,
            host_version: env!("CARGO_PKG_VERSION").to_string(),
        };
        write_ndjson_frame(&mut stdin, &hello).await?;

        let hello_reply = tokio::time::timeout(
            Duration::from_secs(5),
            read_plugin_frame(&mut stdout_reader),
        )
        .await
        .map_err(|_| DaemonError::Timeout)??
        .ok_or_else(|| DaemonError::Plugin("plugin exited before hello".into()))?;

        match hello_reply {
            PluginToHost::Hello {
                protocol_version,
                plugin_id,
                channel_id,
                ..
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(DaemonError::Plugin(format!(
                        "plugin protocol version mismatch: {protocol_version}"
                    )));
                }
                if plugin_id != installed.manifest.id || channel_id != installed.manifest.channel_id
                {
                    return Err(DaemonError::Plugin(
                        "plugin hello identity does not match manifest".into(),
                    ));
                }
            }
            _ => {
                return Err(DaemonError::Plugin(
                    "expected hello frame from plugin".into(),
                ));
            }
        }

        // Step 2: Send Connect command.
        let connect = HostToPlugin::Connect {
            channel_id: installed.manifest.channel_id.clone(),
            config: serde_json::json!({}),
        };
        write_ndjson_frame(&mut stdin, &connect).await?;

        let (tx, mut rx) = mpsc::channel::<HostToPlugin>(128);
        let pending_sends: PendingSendsMap = Arc::new(Mutex::new(HashMap::new()));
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
        let status_reader = Arc::clone(&status);
        let inbound_cb = Arc::clone(&self.inbound_cb);
        let expected_channel = installed.manifest.channel_id.clone();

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
                            (inbound_cb)(envelope, text);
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
                        PluginToHost::Hello { .. } => {}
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
            // Fail any remaining pending sends.
            let mut map = pending_reader.lock().await;
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("plugin disconnected".into()));
            }
        });

        Ok(RunningPlugin {
            installed,
            tx,
            pending_sends,
            status,
            child: Arc::new(Mutex::new(child)),
        })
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

    pub async fn list_channels(&self) -> Result<Vec<ChannelStatus>, DaemonError> {
        let installed = list_installed_plugins(&self.home)?;
        let running = self.plugins.lock().await;
        let mut out = Vec::with_capacity(installed.len());
        for item in installed {
            let (connected, last_error) = if let Some(rp) = running.get(&item.manifest.channel_id) {
                let st = rp.status.lock().await;
                (st.connected, st.last_error.clone())
            } else {
                (false, None)
            };
            out.push(ChannelStatus {
                channel_id: item.manifest.channel_id,
                plugin_id: item.manifest.id,
                display_name: item.manifest.display_name,
                connected,
                enabled: item.enabled,
                capabilities: item.manifest.capabilities,
                last_error,
            });
        }
        Ok(out)
    }

    pub async fn list_plugins(&self) -> Result<Vec<PluginInfo>, DaemonError> {
        let installed = list_installed_plugins(&self.home)?;
        let running = self.plugins.lock().await;
        let mut out = Vec::with_capacity(installed.len());
        for item in installed {
            let connected = if let Some(rp) = running.get(&item.manifest.channel_id) {
                rp.status.lock().await.connected
            } else {
                false
            };
            out.push(PluginInfo {
                id: item.manifest.id,
                channel_id: item.manifest.channel_id,
                display_name: item.manifest.display_name,
                version: item.manifest.version,
                enabled: item.enabled,
                connected,
                capabilities: item.manifest.capabilities,
            });
        }
        Ok(out)
    }

    pub async fn shutdown_all(&self) {
        let drained: Vec<Arc<RunningPlugin>> = {
            let mut guard = self.plugins.lock().await;
            guard.drain().map(|(_, p)| p).collect()
        };
        for rp in drained {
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
