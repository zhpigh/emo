use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use emo_core::{EmoError, EmoResult, PROTOCOL_VERSION};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::ipc::{Command, Request, Response, ResponseBody};
use crate::paths::EmoPaths;

const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
const LINE_RESPONSE_TIMEOUT_MARGIN: Duration = Duration::from_secs(10);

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
        let response_timeout = response_timeout(&command);
        self.request_with_timeout(command, response_timeout).await
    }

    async fn request_with_timeout(
        &self,
        command: Command,
        response_timeout: Duration,
    ) -> EmoResult<ResponseBody> {
        let line_confirmation = matches!(&command, Command::ConfirmLineSend { .. });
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
        writer.write_all(&encoded).await.map_err(|_| {
            if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::Ipc("failed to write request".into())
            }
        })?;
        writer.flush().await.map_err(|_| {
            if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::Ipc("failed to flush request".into())
            }
        })?;

        let mut line = String::new();
        let mut lines = BufReader::new(reader).lines();
        let read = tokio::time::timeout(response_timeout, lines.next_line())
            .await
            .map_err(|_| {
                if line_confirmation {
                    EmoError::DeliveryOutcomeUnknown
                } else {
                    EmoError::Ipc("daemon response timed out".into())
                }
            })?
            .map_err(|_| {
                if line_confirmation {
                    EmoError::DeliveryOutcomeUnknown
                } else {
                    EmoError::Ipc("failed to read daemon response".into())
                }
            })?;
        if let Some(line_ref) = read {
            line.push_str(&line_ref);
        }
        if line.is_empty() {
            return Err(if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::Ipc("daemon closed the connection".into())
            });
        }
        let response: Response = serde_json::from_str(&line).map_err(|error| {
            if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::Json(error)
            }
        })?;
        if response.id != id {
            return Err(if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::Ipc("daemon response id mismatch".into())
            });
        }
        match response.body {
            ResponseBody::Error { code, message } => Err(match code.as_str() {
                "unauthorized" => EmoError::Unauthorized,
                "send_failed" => EmoError::Channel(message),
                "channel_unavailable" => EmoError::ChannelUnavailable,
                "channel_authorization_revoked" => EmoError::ChannelAuthorizationRevoked,
                "delivery_outcome_unknown" => EmoError::DeliveryOutcomeUnknown,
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
            ResponseBody::SentButRecordingFailed { sent } => {
                Err(EmoError::SentButRecordingFailed { sent })
            }
            ResponseBody::Sent { sent } => Ok(ResponseBody::Sent { sent }),
            _body if line_confirmation => Err(EmoError::DeliveryOutcomeUnknown),
            body => Ok(body),
        }
    }
}

fn response_timeout(command: &Command) -> Duration {
    match command {
        Command::ConfirmLineSend { .. } => {
            emo_channel_line::HTTP_REQUEST_TIMEOUT + LINE_RESPONSE_TIMEOUT_MARGIN
        }
        _ => DEFAULT_RESPONSE_TIMEOUT,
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
        ResponseBody::LineSendPrepared { .. } => "line_send_prepared",
        ResponseBody::LineSendPending { .. } => "line_send_pending",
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::AsyncBufReadExt;
    use tokio::net::UnixListener;

    async fn silent_server(
        close_immediately: bool,
    ) -> (TempDir, IpcClient, tokio::task::JoinHandle<()>) {
        let directory = tempfile::tempdir().unwrap();
        let socket_path = directory.path().join("daemon.sock");
        let token_path = directory.path().join("capability");
        std::fs::write(&token_path, "fixture-capability\n").unwrap();
        let listener = UnixListener::bind(&socket_path).unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            assert!(lines.next_line().await.unwrap().is_some());
            if !close_immediately {
                std::future::pending::<()>().await;
            }
        });
        (
            directory,
            IpcClient::from_paths(socket_path, token_path),
            task,
        )
    }

    async fn error_server(code: &'static str) -> (TempDir, IpcClient, tokio::task::JoinHandle<()>) {
        let directory = tempfile::tempdir().unwrap();
        let socket_path = directory.path().join("daemon.sock");
        let token_path = directory.path().join("capability");
        std::fs::write(&token_path, "fixture-capability\n").unwrap();
        let listener = UnixListener::bind(&socket_path).unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let request: Request = serde_json::from_str(&line).unwrap();
            let response = Response::error(request.id, code, "fixture delivery outcome");
            let mut encoded = serde_json::to_vec(&response).unwrap();
            encoded.push(b'\n');
            lines.get_mut().write_all(&encoded).await.unwrap();
            lines.get_mut().flush().await.unwrap();
        });
        (
            directory,
            IpcClient::from_paths(socket_path, token_path),
            task,
        )
    }

    async fn recording_failed_server(
        sent: emo_core::SentRef,
    ) -> (TempDir, IpcClient, tokio::task::JoinHandle<()>) {
        let directory = tempfile::tempdir().unwrap();
        let socket_path = directory.path().join("daemon.sock");
        let token_path = directory.path().join("capability");
        std::fs::write(&token_path, "fixture-capability\n").unwrap();
        let listener = UnixListener::bind(&socket_path).unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let request: Request = serde_json::from_str(&line).unwrap();
            let response = Response::new(request.id, ResponseBody::SentButRecordingFailed { sent });
            let mut encoded = serde_json::to_vec(&response).unwrap();
            encoded.push(b'\n');
            lines.get_mut().write_all(&encoded).await.unwrap();
            lines.get_mut().flush().await.unwrap();
        });
        (
            directory,
            IpcClient::from_paths(socket_path, token_path),
            task,
        )
    }

    async fn raw_response_server(
        mut response: Vec<u8>,
    ) -> (TempDir, IpcClient, tokio::task::JoinHandle<()>) {
        let directory = tempfile::tempdir().unwrap();
        let socket_path = directory.path().join("daemon.sock");
        let token_path = directory.path().join("capability");
        std::fs::write(&token_path, "fixture-capability\n").unwrap();
        let listener = UnixListener::bind(&socket_path).unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            assert!(lines.next_line().await.unwrap().is_some());
            response.push(b'\n');
            lines.get_mut().write_all(&response).await.unwrap();
            lines.get_mut().flush().await.unwrap();
        });
        (
            directory,
            IpcClient::from_paths(socket_path, token_path),
            task,
        )
    }

    #[test]
    fn line_confirmation_timeout_covers_http_deadline_with_margin() {
        let command = Command::ConfirmLineSend {
            operation_id: "fixture-operation".into(),
            owner_confirmation: "fixture-proof".into(),
        };
        assert_eq!(
            response_timeout(&command),
            emo_channel_line::HTTP_REQUEST_TIMEOUT + LINE_RESPONSE_TIMEOUT_MARGIN
        );
        assert!(response_timeout(&command) > emo_channel_line::HTTP_REQUEST_TIMEOUT);
        assert_eq!(response_timeout(&Command::Ping), Duration::from_secs(15));
    }

    #[tokio::test]
    async fn line_confirmation_unknown_outcome_code_maps_to_the_typed_error() {
        let (_directory, client, server) = error_server("delivery_outcome_unknown").await;
        let error = client
            .request(Command::ConfirmLineSend {
                operation_id: "fixture-operation".into(),
                owner_confirmation: "fixture-proof".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::DeliveryOutcomeUnknown));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn line_confirmation_authorization_revocation_maps_to_the_typed_error() {
        let (_directory, client, server) = error_server("channel_authorization_revoked").await;
        let error = client
            .request(Command::ConfirmLineSend {
                operation_id: "fixture-operation".into(),
                owner_confirmation: "fixture-proof".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::ChannelAuthorizationRevoked));
        assert!(
            error
                .to_string()
                .contains("do not retry or reapprove automatically")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn line_confirmation_rejected_remains_distinct_from_authorization_revocation() {
        let (_directory, client, server) = error_server("line_confirmation_rejected").await;
        let error = client
            .request(Command::ConfirmLineSend {
                operation_id: "fixture-operation".into(),
                owner_confirmation: "fixture-proof".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(&error, EmoError::Ipc(_)));
        assert!(!matches!(&error, EmoError::ChannelAuthorizationRevoked));
        assert!(!matches!(&error, EmoError::DeliveryOutcomeUnknown));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sent_but_recording_failed_maps_to_the_typed_error_with_reference() {
        let sent = emo_core::SentRef {
            channel: "line".into(),
            conversation_id: "user:U123".into(),
            message_id: "42".into(),
            timestamp: 1,
            size: 17,
        };
        let (_directory, client, server) = recording_failed_server(sent.clone()).await;
        let error = client
            .request(Command::ConfirmLineSend {
                operation_id: "fixture-operation".into(),
                owner_confirmation: "fixture-proof".into(),
            })
            .await
            .unwrap_err();
        let rendered = error.to_string();
        assert!(rendered.contains("message was sent"));
        assert!(rendered.contains("message_id: \"42\""));
        assert!(rendered.contains("do not retry or reapprove automatically"));
        match error {
            EmoError::SentButRecordingFailed { sent: recorded } => assert_eq!(recorded, sent),
            other => panic!("unexpected error: {other:?}"),
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn line_confirmation_malformed_response_has_unknown_delivery_outcome() {
        let (_directory, client, server) = raw_response_server(b"not-json".to_vec()).await;
        let error = client
            .request(Command::ConfirmLineSend {
                operation_id: "fixture-operation".into(),
                owner_confirmation: "fixture-proof".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::DeliveryOutcomeUnknown));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn line_confirmation_mismatched_response_id_has_unknown_delivery_outcome() {
        let response = Response::new(
            999,
            ResponseBody::Pong {
                version: "fixture".into(),
            },
        );
        let (_directory, client, server) =
            raw_response_server(serde_json::to_vec(&response).unwrap()).await;
        let error = client
            .request(Command::ConfirmLineSend {
                operation_id: "fixture-operation".into(),
                owner_confirmation: "fixture-proof".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::DeliveryOutcomeUnknown));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn line_confirmation_unexpected_response_has_unknown_delivery_outcome() {
        let response = Response::new(
            1,
            ResponseBody::Pong {
                version: "fixture".into(),
            },
        );
        let (_directory, client, server) =
            raw_response_server(serde_json::to_vec(&response).unwrap()).await;
        let error = client
            .request(Command::ConfirmLineSend {
                operation_id: "fixture-operation".into(),
                owner_confirmation: "fixture-proof".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::DeliveryOutcomeUnknown));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ordinary_ipc_malformed_response_remains_a_json_error() {
        let (_directory, client, server) = raw_response_server(b"not-json".to_vec()).await;
        let error = client.request(Command::Ping).await.unwrap_err();
        assert!(matches!(error, EmoError::Json(_)));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn line_confirmation_response_timeout_has_unknown_delivery_outcome() {
        let (_directory, client, server) = silent_server(false).await;
        let error = client
            .request_with_timeout(
                Command::ConfirmLineSend {
                    operation_id: "fixture-operation".into(),
                    owner_confirmation: "fixture-proof".into(),
                },
                Duration::from_millis(20),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::DeliveryOutcomeUnknown));
        assert!(
            error
                .to_string()
                .contains("do not retry or reapprove automatically")
        );
        server.abort();
    }

    #[tokio::test]
    async fn line_confirmation_connection_close_has_unknown_delivery_outcome() {
        let (_directory, client, server) = silent_server(true).await;
        let error = client
            .request(Command::ConfirmLineSend {
                operation_id: "fixture-operation".into(),
                owner_confirmation: "fixture-proof".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::DeliveryOutcomeUnknown));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ordinary_ipc_timeout_remains_an_ipc_error() {
        let (_directory, client, server) = silent_server(false).await;
        let error = client
            .request_with_timeout(Command::Ping, Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::Ipc(_)));
        server.abort();
    }
}
