use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use emo_core::{EmoError, EmoResult, PROTOCOL_VERSION};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::ipc::{Command, Request, Response, ResponseBody};
use crate::paths::EmoPaths;

#[derive(Debug, Clone)]
pub struct IpcClient {
    socket_path: PathBuf,
    token_path: PathBuf,
    next_id: std::sync::Arc<AtomicU64>,
}

impl IpcClient {
    pub fn new(paths: &EmoPaths) -> Self {
        Self::from_paths(paths.socket(), paths.token())
    }

    pub fn from_paths(socket_path: PathBuf, token_path: PathBuf) -> Self {
        Self {
            socket_path,
            token_path,
            next_id: std::sync::Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn ping(&self) -> EmoResult<()> {
        match self.request(Command::Ping).await? {
            ResponseBody::Pong { .. } => Ok(()),
            other => Err(EmoError::Ipc(format!(
                "unexpected ping response: {}",
                response_kind(&other)
            ))),
        }
    }

    pub async fn request(&self, command: Command) -> EmoResult<ResponseBody> {
        self.request_with_timeout(command, Duration::from_secs(15))
            .await
    }

    pub async fn request_with_timeout(
        &self,
        command: Command,
        timeout: Duration,
    ) -> EmoResult<ResponseBody> {
        let token = tokio::fs::read_to_string(&self.token_path)
            .await
            .map_err(|_| EmoError::Unavailable)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = Request {
            protocol: PROTOCOL_VERSION,
            token: token.trim().to_owned(),
            id,
            command,
        };
        let mut encoded = serde_json::to_vec(&request)?;
        encoded.push(b'\n');

        let stream = tokio::time::timeout(
            Duration::from_secs(5),
            UnixStream::connect(&self.socket_path),
        )
        .await
        .map_err(|_| EmoError::Unavailable)?
        .map_err(|_| EmoError::Unavailable)?;
        let (reader, mut writer) = stream.into_split();
        writer
            .write_all(&encoded)
            .await
            .map_err(|_| EmoError::IpcDisconnected)?;
        writer
            .flush()
            .await
            .map_err(|_| EmoError::IpcDisconnected)?;

        let mut line = String::new();
        let mut lines = BufReader::new(reader).lines();
        let read = tokio::time::timeout(timeout, lines.next_line())
            .await
            .map_err(|_| EmoError::TimedOut)?
            .map_err(|_| EmoError::IpcDisconnected)?;
        if let Some(line_ref) = read {
            line.push_str(&line_ref);
        }
        if line.is_empty() {
            return Err(EmoError::IpcDisconnected);
        }
        let response: Response = serde_json::from_str(&line)?;
        if response.id != id {
            return Err(EmoError::Ipc("daemon response id mismatch".into()));
        }
        match response.body {
            ResponseBody::Error {
                code,
                message,
                size,
                limit,
            } => Err(match code.as_str() {
                "unauthorized" => EmoError::Unauthorized,
                // Older daemons used this code before the explicit send call
                // itself became the confirmation boundary.
                "confirmation_required" => EmoError::NotPermitted,
                "timed_out" => EmoError::TimedOut,
                "cancelled" => EmoError::Cancelled,
                "waiter_limit" | "subscription_limit" => EmoError::WaiterLimit,
                "daemon_stopping" => EmoError::DaemonStopping,
                "not_found" => EmoError::NotFound,
                "invalid_input" => EmoError::InvalidInput(message),
                "message_too_large" => match (size, limit) {
                    (Some(size), Some(limit)) => EmoError::MessageTooLarge { size, limit },
                    // Older daemons did not carry structured details. Their
                    // message is content-free, so use it as the stable class
                    // diagnostic rather than inventing policy measurements.
                    _ => EmoError::InvalidInput(message),
                },
                "policy_denied" => EmoError::NotPermitted,
                "rate_limited" => EmoError::BudgetExceeded { scope: "send" },
                "send_failed" => EmoError::Channel(message),
                "desktop_not_found" => EmoError::DesktopNotFound(message),
                "desktop_internal" => EmoError::DesktopInternal(message),
                _ => {
                    if let Some(rest) = code.strip_prefix("desktop_") {
                        if let Some((state, reason)) = rest.split_once('_') {
                            // Codes are `desktop_<state>_<reason>`; states are
                            // single tokens, reasons may contain underscores.
                            if let (Some(state), Some(reason)) = (
                                emo_core::DesktopConnectorState::from_code(state),
                                emo_core::DesktopReasonCode::from_code(reason),
                            ) {
                                return Err(EmoError::Desktop { state, reason });
                            }
                        }
                        EmoError::DesktopUnsupported
                    } else {
                        EmoError::Ipc(message)
                    }
                }
            }),
            body => Ok(body),
        }
    }
}

fn response_kind(body: &ResponseBody) -> &'static str {
    match body {
        ResponseBody::Pong { .. } => "pong",
        ResponseBody::Status { .. } => "status",
        ResponseBody::Stopping => "stopping",
        ResponseBody::Channels { .. } => "channels",
        ResponseBody::Connections { .. } => "connections",
        ResponseBody::Connection { .. } => "connection",
        ResponseBody::Conversations { .. } => "conversations",
        ResponseBody::Messages { .. } => "messages",
        ResponseBody::WaitResult { .. } => "wait_result",
        ResponseBody::WaitCancelled { .. } => "wait_cancelled",
        ResponseBody::Sent { .. } => "sent",
        ResponseBody::Subscribed => "subscribed",
        ResponseBody::Event { .. } => "event",
        ResponseBody::SubscriptionOverflow { .. } => "subscription_overflow",
        ResponseBody::DesktopStatus { .. } => "desktop_status",
        ResponseBody::DesktopConversations { .. } => "desktop_conversations",
        ResponseBody::DesktopConversation { .. } => "desktop_conversation",
        ResponseBody::Error { .. } => "error",
    }
}

/// Start the daemon if it is not already answering, then wait for its socket
/// and capability file to become usable.
pub async fn ensure_running(paths: &EmoPaths) -> EmoResult<IpcClient> {
    let client = IpcClient::new(paths);
    if client.ping().await.is_ok() {
        return Ok(client);
    }
    spawn_daemon(paths)?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if client.ping().await.is_ok() {
            return Ok(client);
        }
    }
    Err(EmoError::Unavailable)
}

fn spawn_daemon(paths: &EmoPaths) -> EmoResult<()> {
    let binary = daemon_binary()?;
    let mut command = std::process::Command::new(binary);
    command
        .arg("run")
        .arg("--home")
        .arg(&paths.root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
        .spawn()
        .map(|_| ())
        .map_err(|_| EmoError::Unavailable)
}

fn daemon_binary() -> EmoResult<PathBuf> {
    if let Some(path) = std::env::var_os("EMO_DAEMON_BIN") {
        return Ok(PathBuf::from(path));
    }
    if let Ok(current) = std::env::current_exe()
        && let Some(parent) = current.parent()
    {
        let sibling = parent.join(format!("emo-daemon{}", std::env::consts::EXE_SUFFIX));
        if sibling.is_file() {
            return Ok(sibling);
        }
    }
    Ok(PathBuf::from(format!(
        "emo-daemon{}",
        std::env::consts::EXE_SUFFIX
    )))
}
