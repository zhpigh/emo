use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use emo_core::{EmoError, EmoResult, PROTOCOL_VERSION};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use zeroize::{Zeroize, Zeroizing};

use crate::ipc::{Command, Request, Response, ResponseBody, encode_json_line};
use crate::paths::EmoPaths;

const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
/// Sends may legitimately wait for a remote channel's bounded HTTP timeout and
/// a local metadata write. Keep the IPC deadline above that whole operation so
/// the client receives the daemon's explicit sent/ambiguous/failed outcome.
const SEND_RESPONSE_TIMEOUT: Duration = Duration::from_secs(45);

fn response_timeout(command: &Command) -> Duration {
    match command {
        Command::SendMessage { .. } | Command::SendMessageConfirmed { .. } => SEND_RESPONSE_TIMEOUT,
        _ => DEFAULT_RESPONSE_TIMEOUT,
    }
}

#[derive(Debug)]
pub struct IpcClient {
    socket_path: PathBuf,
    token_path: PathBuf,
    next_id: AtomicU64,
}

impl IpcClient {
    pub fn new(paths: &EmoPaths) -> Self {
        Self::from_paths(paths.socket(), paths.token())
    }

    pub fn from_paths(socket_path: PathBuf, token_path: PathBuf) -> Self {
        Self {
            socket_path,
            token_path,
            next_id: AtomicU64::new(1),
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
        let token = tokio::fs::read_to_string(&self.token_path)
            .await
            .map_err(|_| EmoError::Unavailable)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let response_timeout = response_timeout(&command);
        let request = Request {
            protocol: PROTOCOL_VERSION,
            token: token.trim().to_owned(),
            id,
            command,
        };
        let mut encoded = encode_json_line(&request)?;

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
            .map_err(|_| EmoError::Ipc("failed to write request".into()))?;
        writer
            .flush()
            .await
            .map_err(|_| EmoError::Ipc("failed to flush request".into()))?;
        encoded.zeroize();

        let mut line = Zeroizing::new(Vec::new());
        let mut reader = BufReader::new(reader);
        let read = tokio::time::timeout(response_timeout, reader.read_until(b'\n', &mut *line))
            .await
            .map_err(|_| EmoError::Ipc("daemon response timed out".into()))?
            .map_err(|_| EmoError::Ipc("failed to read daemon response".into()))?;
        if read == 0 {
            return Err(EmoError::Ipc("daemon closed the connection".into()));
        }
        let response: Response = serde_json::from_slice(&line)?;
        line.zeroize();
        if response.id != id {
            return Err(EmoError::Ipc("daemon response id mismatch".into()));
        }
        match response.body {
            ResponseBody::Error { code, message } => Err(match code.as_str() {
                "unauthorized" => EmoError::Unauthorized,
                "send_confirmation_required" => EmoError::SendConfirmationRequired,
                "invalid_send_confirmation" => EmoError::InvalidSendConfirmation,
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
        ResponseBody::Sent { .. } => "sent",
        ResponseBody::SentButRecordingFailed { .. } => "sent_but_recording_failed",
        ResponseBody::ApprovalPending { .. } => "approval_pending",
        ResponseBody::Subscribed => "subscribed",
        ResponseBody::Event { .. } => "event",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_commands_wait_longer_than_ordinary_ipc_commands() {
        let direct = Command::SendMessage {
            channel: "x".into(),
            conversation_id: "user:42".into(),
            body_base64: "c3ludGhldGlj".into(),
            file_name: None,
            reply_to: None,
        };
        let confirmed = Command::SendMessageConfirmed {
            channel: "x".into(),
            conversation_id: "user:42".into(),
            body_base64: "c3ludGhldGlj".into(),
            approval_id: "synthetic-approval".into(),
            confirmation_code: "00000000".into(),
        };

        assert_eq!(response_timeout(&direct), SEND_RESPONSE_TIMEOUT);
        assert_eq!(response_timeout(&confirmed), SEND_RESPONSE_TIMEOUT);
        assert_eq!(response_timeout(&Command::Ping), DEFAULT_RESPONSE_TIMEOUT);
        assert!(SEND_RESPONSE_TIMEOUT > Duration::from_secs(30));
    }
}
