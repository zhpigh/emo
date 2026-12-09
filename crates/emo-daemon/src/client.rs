use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use emo_core::{EmoError, EmoResult, PROTOCOL_VERSION};
use serde::Serialize;
use serde::ser::Error as _;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use zeroize::{Zeroize, Zeroizing};

use crate::ipc::{Command, Request, Response, ResponseBody};
use crate::paths::EmoPaths;

const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
/// Sends may legitimately wait for a remote channel's bounded HTTP timeout and
/// a local metadata write. Keep the IPC deadline above that whole operation so
/// the client receives the daemon's explicit sent/ambiguous/failed outcome.
const SEND_RESPONSE_TIMEOUT: Duration = Duration::from_secs(45);
/// A LINE confirmation waits for the channel's own bounded HTTP deadline, so
/// the IPC deadline must cover that deadline plus a small margin. The daemon
/// does not link the LINE adapter crate (channels load through plugins), so the
/// adapter's documented 20-second HTTP deadline is mirrored here.
const LINE_HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const LINE_RESPONSE_TIMEOUT_MARGIN: Duration = Duration::from_secs(10);
/// A WeChat iLink login status step is one official long poll (35 s on the
/// server side) under the login HTTP client's 40-second overall deadline; the
/// QR fetch uses the same client. Mirror that deadline plus a margin so the
/// owner sees the daemon's explicit state instead of an IPC timeout.
const WECHAT_LOGIN_HTTP_TIMEOUT: Duration = Duration::from_secs(40);
const WECHAT_LOGIN_RESPONSE_TIMEOUT_MARGIN: Duration = Duration::from_secs(10);

fn response_timeout(command: &Command) -> Duration {
    match command {
        Command::SendMessage { .. } | Command::SendMessageConfirmed { .. } => SEND_RESPONSE_TIMEOUT,
        Command::ConfirmLineSend { .. } => LINE_HTTP_REQUEST_TIMEOUT + LINE_RESPONSE_TIMEOUT_MARGIN,
        Command::WechatLoginStart | Command::WechatLoginStatus { .. } => {
            WECHAT_LOGIN_HTTP_TIMEOUT + WECHAT_LOGIN_RESPONSE_TIMEOUT_MARGIN
        }
        _ => DEFAULT_RESPONSE_TIMEOUT,
    }
}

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
        let (mut reader, mut writer, token) = self.connect().await?;
        self.require_detection_contract(&mut reader, &mut writer, &token)
            .await
    }

    async fn connect(
        &self,
    ) -> EmoResult<(
        IpcLineReader<tokio::net::unix::OwnedReadHalf>,
        tokio::net::unix::OwnedWriteHalf,
        Zeroizing<String>,
    )> {
        let token_path = self.token_path.clone();
        let token = tokio::task::spawn_blocking(move || read_token(&token_path))
            .await
            .map_err(|_| EmoError::Unavailable)?
            .map_err(|_| EmoError::Unavailable)?;
        let stream = tokio::time::timeout(
            Duration::from_secs(5),
            UnixStream::connect(&self.socket_path),
        )
        .await
        .map_err(|_| EmoError::Unavailable)?
        .map_err(|_| EmoError::Unavailable)?;
        let (reader, writer) = stream.into_split();
        Ok((IpcLineReader::new(reader), writer, token))
    }

    async fn require_detection_contract(
        &self,
        reader: &mut IpcLineReader<tokio::net::unix::OwnedReadHalf>,
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        token: &Zeroizing<String>,
    ) -> EmoResult<()> {
        let probe = Request {
            protocol: PROTOCOL_VERSION,
            token: token.clone(),
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            command: Command::Ping,
        };
        match Self::exchange(reader, writer, probe, DEFAULT_RESPONSE_TIMEOUT).await {
            Ok(ResponseBody::Pong {
                desktop_contract: Some(contract),
                ..
            }) if contract == crate::ipc::WECHAT_DETECTION_ONLY => Ok(()),
            // Never surface unknown peer data as an upgrade diagnostic, and
            // never interpret an unproven peer as permission to start a daemon.
            _ => Err(EmoError::DaemonIncompatible),
        }
    }

    pub async fn request(&self, command: Command) -> EmoResult<ResponseBody> {
        // Read the per-command deadline before the command is moved into the
        // request: `Command` is not `Copy`, so the borrow must end first.
        let timeout = response_timeout(&command);
        self.request_with_timeout(command, timeout).await
    }

    /// Send one request and wait up to `timeout` for the daemon response.
    /// Long server-side waits use this with a deadline longer than the
    /// wait itself, so a timeout is reported as a timeout and not as a
    /// disconnect.
    pub async fn request_with_timeout(
        &self,
        command: Command,
        timeout: Duration,
    ) -> EmoResult<ResponseBody> {
        let (mut reader, mut writer, token) = self.connect().await?;
        // Generic operations can expose personal WeChat data even without
        // naming a channel. Verify every operational request on the same
        // stream, not a cached result from a potentially different daemon.
        // Allow liveness probing and manual Stop for legacy migration.
        if !matches!(&command, Command::Ping | Command::Stop) {
            self.require_detection_contract(&mut reader, &mut writer, &token)
                .await?;
        }
        let request = Request {
            protocol: PROTOCOL_VERSION,
            token,
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            command,
        };
        Self::exchange(&mut reader, &mut writer, request, timeout).await
    }

    async fn exchange(
        reader: &mut IpcLineReader<tokio::net::unix::OwnedReadHalf>,
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        request: Request,
        timeout: Duration,
    ) -> EmoResult<ResponseBody> {
        // LINE failures after transmission must preserve unknown delivery.
        // The probe runs separately, before sending any confirmation bytes.
        let line_confirmation = matches!(&request.command, Command::ConfirmLineSend { .. });
        let id = request.id;
        // A caller-supplied deadline covers server-side waits; a send needs at
        // least the daemon's own send budget. Use whichever is longer so a
        // slow but successful send is never reported as a disconnect.
        let timeout = timeout.max(response_timeout(&request.command));
        let encoded = encode_line(&request)?;
        drop(request);

        writer.write_all(&encoded).await.map_err(|_| {
            if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::IpcDisconnected
            }
        })?;
        drop(encoded);
        writer.flush().await.map_err(|_| {
            if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::IpcDisconnected
            }
        })?;

        let line = tokio::time::timeout(timeout, reader.read_line(false))
            .await
            .map_err(|_| {
                if line_confirmation {
                    EmoError::DeliveryOutcomeUnknown
                } else {
                    EmoError::TimedOut
                }
            })?
            .map_err(|_| {
                if line_confirmation {
                    EmoError::DeliveryOutcomeUnknown
                } else {
                    EmoError::IpcDisconnected
                }
            })?
            .ok_or(if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::IpcDisconnected
            })?;
        if matches!(line.as_slice(), b"\n" | b"\r\n") {
            return Err(if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::IpcDisconnected
            });
        }
        let response: Response = serde_json::from_slice(&line).map_err(|error| {
            if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::Json(error)
            }
        })?;
        drop(line);
        if response.id != id || response.protocol != PROTOCOL_VERSION {
            return Err(if line_confirmation {
                EmoError::DeliveryOutcomeUnknown
            } else {
                EmoError::Ipc("daemon response id or protocol mismatch".into())
            });
        }
        match response.body {
            ResponseBody::Error {
                code,
                message,
                size,
                limit,
            } => Err(match code.as_str() {
                "unauthorized" => EmoError::Unauthorized,
                "human_approval_unavailable" => EmoError::HumanApprovalUnavailable,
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
                "send_confirmation_required" => EmoError::SendConfirmationRequired,
                "invalid_send_confirmation" => EmoError::InvalidSendConfirmation,
                "send_failed" => EmoError::Channel(message),
                "channel_unavailable" => EmoError::ChannelUnavailable,
                "channel_authorization_revoked" => EmoError::ChannelAuthorizationRevoked,
                "delivery_outcome_unknown" => EmoError::DeliveryOutcomeUnknown,
                "response_too_large" => EmoError::MessageTooLarge {
                    size: MAX_IPC_LINE_BYTES.saturating_add(1),
                    limit: MAX_IPC_LINE_BYTES,
                },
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
            // The channel already accepted this send. Returning an error here
            // would make a delivered message look like a failure, inviting a
            // duplicate retry. Keep it a success and preserve the distinguishable
            // `SentButRecordingFailed` body for callers that render it.
            ResponseBody::SentButRecordingFailed { sent } => {
                Ok(ResponseBody::SentButRecordingFailed { sent })
            }
            ResponseBody::Sent { sent } => Ok(ResponseBody::Sent { sent }),
            _body if line_confirmation => Err(EmoError::DeliveryOutcomeUnknown),
            body => Ok(body),
        }
    }
}

pub(crate) const MAX_IPC_LINE_BYTES: usize = 8 * 1024 * 1024;
const READ_CHUNK_BYTES: usize = 8 * 1024;

// Reserving on a populated Vec can release the old allocation without wiping
// it. Move to a new zeroizing allocation instead, before appending bytes.
fn append_bytes(buffer: &mut Zeroizing<Vec<u8>>, bytes: &[u8]) {
    let required = buffer.len() + bytes.len();
    if required > buffer.capacity() {
        let mut next = Zeroizing::new(Vec::with_capacity(required.max(buffer.capacity() * 2)));
        next.extend_from_slice(buffer);
        *buffer = next;
    }
    buffer.extend_from_slice(bytes);
}

#[doc(hidden)]
pub fn encode_line(value: &impl Serialize) -> serde_json::Result<Zeroizing<Vec<u8>>> {
    struct WipingWriter(Zeroizing<Vec<u8>>);

    impl Write for WipingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            append_bytes(&mut self.0, bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut writer = WipingWriter(Zeroizing::new(Vec::with_capacity(128)));
    serde_json::to_writer(&mut writer, value)?;
    append_bytes(&mut writer.0, b"\n");
    if writer.0.len() > MAX_IPC_LINE_BYTES {
        return Err(serde_json::Error::custom("invalid IPC line length"));
    }
    Ok(writer.0)
}

// Unlike a BufReader (or read_line's UTF-8 staging buffer), both the read-ahead
// storage and the returned line have wiping owners, including on cancellation.
#[doc(hidden)]
pub struct IpcLineReader<R> {
    reader: R,
    buffer: Zeroizing<Vec<u8>>,
    start: usize,
    end: usize,
}

impl<R: AsyncRead + Unpin> IpcLineReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: Zeroizing::new(vec![0; READ_CHUNK_BYTES]),
            start: 0,
            end: 0,
        }
    }

    pub async fn read_line(
        &mut self,
        require_newline: bool,
    ) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        let mut line = Zeroizing::new(Vec::new());
        loop {
            if self.start == self.end {
                // Read into the buffer and only then publish the new bounds.
                // `read_line` is awaited inside `tokio::select!`, so this
                // future can be dropped at any await point. Committing
                // `start`/`end` before the read completes would leave a
                // half-updated region behind: the next call would believe it
                // still holds unconsumed bytes and hand back the stale,
                // already-zeroized part of the buffer instead of reading
                // again.
                let read = self.reader.read(&mut self.buffer).await?;
                if read == 0 {
                    // The peer closed the stream. A partial line without a
                    // newline is only acceptable when the caller does not
                    // require one.
                    return if line.is_empty() {
                        Ok(None)
                    } else if require_newline {
                        Err(invalid_line())
                    } else {
                        Ok(Some(line))
                    };
                }
                self.start = 0;
                self.end = read;
            }
            let chunk = &mut self.buffer[self.start..self.end];
            let newline = chunk.iter().position(|&byte| byte == b'\n');
            let used = newline.map_or(chunk.len(), |index| index + 1);
            if used > MAX_IPC_LINE_BYTES - line.len() {
                return Err(invalid_line());
            }
            append_bytes(&mut line, &chunk[..used]);
            chunk[..used].zeroize();
            self.start += used;
            if newline.is_some() {
                return Ok(Some(line));
            }
        }
    }
}

fn invalid_line() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid IPC line length")
}

fn read_token(path: &Path) -> io::Result<Zeroizing<String>> {
    // Tokio's async file reader stages data in an ordinary buffer. Read inside
    // the blocking worker into buffers we own, even for invalid UTF-8 or I/O errors.
    let mut file = std::fs::File::open(path)?;
    let mut chunk = Zeroizing::new([0; READ_CHUNK_BYTES]);
    let mut bytes = Zeroizing::new(Vec::with_capacity(64));
    loop {
        let count = match file.read(&mut *chunk) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            break;
        }
        if count > MAX_IPC_LINE_BYTES - bytes.len() {
            return Err(invalid_line());
        }
        append_bytes(&mut bytes, &chunk[..count]);
        chunk[..count].zeroize();
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid_line())?;
    let trimmed = text.trim_start();
    let start = text.len() - trimmed.len();
    let len = trimmed.trim_end().len();
    bytes.copy_within(start..start + len, 0);
    bytes[len..].zeroize();
    bytes.truncate(len);
    // The bytes were validated above and trimming only removes complete chars.
    match String::from_utf8(std::mem::take(&mut *bytes)) {
        Ok(token) => Ok(Zeroizing::new(token)),
        Err(error) => {
            drop(Zeroizing::new(error.into_bytes()));
            Err(invalid_line())
        }
    }
}

/// Start the daemon if it is not already answering, then wait for its socket
/// and capability file to become usable.
pub async fn ensure_running(paths: &EmoPaths) -> EmoResult<IpcClient> {
    let client = IpcClient::new(paths);
    match client.ping().await {
        Ok(()) => return Ok(client),
        Err(EmoError::Unavailable) => {}
        Err(error) => return Err(error),
    }
    spawn_daemon(paths)?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        match client.ping().await {
            Ok(()) => return Ok(client),
            Err(EmoError::Unavailable) => {}
            Err(error) => return Err(error),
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
        // Older binaries must reject this argument before starting a connector.
        .arg("--require-desktop-contract")
        .arg(crate::ipc::WECHAT_DETECTION_ONLY)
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

    #[tokio::test]
    async fn ipc_line_boundary_is_exact_and_never_truncates() {
        let exact_payload = "x".repeat(MAX_IPC_LINE_BYTES - 3);
        let exact = encode_line(&exact_payload).unwrap();
        assert_eq!(exact.len(), MAX_IPC_LINE_BYTES);
        let mut reader = IpcLineReader::new(exact.as_slice());
        let decoded = reader.read_line(true).await.unwrap().unwrap();
        assert_eq!(decoded.len(), MAX_IPC_LINE_BYTES);
        assert_eq!(decoded[0], b'"');
        assert_eq!(decoded[MAX_IPC_LINE_BYTES - 1], b'\n');

        let oversized_payload = "x".repeat(MAX_IPC_LINE_BYTES - 2);
        assert!(encode_line(&oversized_payload).is_err());
        let mut oversized = Zeroizing::new(vec![b'x'; MAX_IPC_LINE_BYTES]);
        oversized.push(b'\n');
        let mut reader = IpcLineReader::new(oversized.as_slice());
        assert!(reader.read_line(true).await.is_err());
    }

    /// A `read_line` future that is dropped mid-read (as `tokio::select!`
    /// does when another branch wins) must not leave the reader believing it
    /// still holds unconsumed bytes. Otherwise the next call hands back the
    /// stale, already-zeroized part of the buffer instead of reading again.
    #[tokio::test]
    async fn a_cancelled_read_never_resurrects_the_zeroized_buffer() {
        use std::sync::{Arc, Mutex};

        /// A scripted reader: it hands out the queued chunks in order and can
        /// stall one read so a pending future can be abandoned deterministically.
        struct Script {
            chunks: Vec<Vec<u8>>,
            stall_next: bool,
        }
        struct ScriptedReader(Arc<Mutex<Script>>);

        impl tokio::io::AsyncRead for ScriptedReader {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _context: &mut std::task::Context<'_>,
                buffer: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                let mut script = self.0.lock().expect("script lock");
                if script.stall_next {
                    script.stall_next = false;
                    return std::task::Poll::Pending;
                }
                if script.chunks.is_empty() {
                    // End of stream.
                    return std::task::Poll::Ready(Ok(()));
                }
                let chunk = script.chunks.remove(0);
                let written = chunk.len().min(buffer.remaining());
                buffer.put_slice(&chunk[..written]);
                std::task::Poll::Ready(Ok(()))
            }
        }

        let script = Arc::new(Mutex::new(Script {
            chunks: vec![b"{\"id\":1}\n".to_vec(), b"{\"id\":2}\n".to_vec()],
            stall_next: false,
        }));
        let mut reader = IpcLineReader::new(ScriptedReader(Arc::clone(&script)));

        let line = reader.read_line(true).await.unwrap().unwrap();
        assert_eq!(line.as_slice(), b"{\"id\":1}\n");

        // Abandon a pending read the way a losing `select!` branch does.
        script.lock().expect("script lock").stall_next = true;
        let mut pending = Box::pin(reader.read_line(true));
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        assert!(
            pending.as_mut().poll(&mut context).is_pending(),
            "the second read must still be waiting for bytes"
        );
        drop(pending);

        let line = reader.read_line(true).await.unwrap().unwrap();
        assert_eq!(line.as_slice(), b"{\"id\":2}\n");
    }

    #[test]
    fn send_commands_wait_longer_than_ordinary_ipc_commands() {
        let direct = Command::SendMessage {
            channel: "x".into(),
            conversation_id: "user:42".into(),
            body_base64: String::from("c3ludGhldGlj").into(),
            file_name: None,
            reply_to: None,
            email: None,

            desktop_target_label: None,
        };
        let confirmed = Command::SendMessageConfirmed {
            channel: "x".into(),
            conversation_id: "user:42".into(),
            body_base64: String::from("c3ludGhldGlj").into(),
            approval_id: "synthetic-approval".into(),
            confirmation_code: "00000000".into(),
        };

        assert_eq!(response_timeout(&direct), SEND_RESPONSE_TIMEOUT);
        assert_eq!(response_timeout(&confirmed), SEND_RESPONSE_TIMEOUT);
        assert_eq!(response_timeout(&Command::Ping), DEFAULT_RESPONSE_TIMEOUT);
        assert!(SEND_RESPONSE_TIMEOUT > Duration::from_secs(30));
    }
}

#[cfg(all(test, unix))]
mod line_tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::UnixListener;

    async fn answer_probe(lines: &mut tokio::io::Lines<BufReader<UnixStream>>) {
        let probe: Request =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(matches!(probe.command, Command::Ping));
        let pong = Response::new(
            probe.id,
            ResponseBody::Pong {
                version: "fixture".into(),
                desktop_contract: Some(crate::ipc::WECHAT_DETECTION_ONLY.into()),
            },
        );
        lines
            .get_mut()
            .write_all(&encode_line(&pong).unwrap())
            .await
            .unwrap();
    }

    async fn silent_server(
        close_immediately: bool,
        negotiate: bool,
    ) -> (TempDir, IpcClient, tokio::task::JoinHandle<()>) {
        let directory = tempfile::tempdir().unwrap();
        let socket_path = directory.path().join("daemon.sock");
        let token_path = directory.path().join("capability");
        std::fs::write(&token_path, "fixture-capability\n").unwrap();
        let listener = UnixListener::bind(&socket_path).unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            if negotiate {
                answer_probe(&mut lines).await;
            }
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
            answer_probe(&mut lines).await;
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
            answer_probe(&mut lines).await;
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
        negotiate: bool,
    ) -> (TempDir, IpcClient, tokio::task::JoinHandle<()>) {
        let directory = tempfile::tempdir().unwrap();
        let socket_path = directory.path().join("daemon.sock");
        let token_path = directory.path().join("capability");
        std::fs::write(&token_path, "fixture-capability\n").unwrap();
        let listener = UnixListener::bind(&socket_path).unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            if negotiate {
                answer_probe(&mut lines).await;
            }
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
            LINE_HTTP_REQUEST_TIMEOUT + LINE_RESPONSE_TIMEOUT_MARGIN
        );
        assert!(response_timeout(&command) > LINE_HTTP_REQUEST_TIMEOUT);
        assert_eq!(response_timeout(&Command::Ping), Duration::from_secs(15));
    }

    #[test]
    fn wechat_login_timeout_covers_the_official_long_poll_with_margin() {
        let status = Command::WechatLoginStatus {
            login_id: "fixture-login".into(),
            verify_code: None,
        };
        let expected = WECHAT_LOGIN_HTTP_TIMEOUT + WECHAT_LOGIN_RESPONSE_TIMEOUT_MARGIN;
        assert_eq!(response_timeout(&status), expected);
        assert_eq!(response_timeout(&Command::WechatLoginStart), expected);
        // The server holds a status long poll for 35 s; the IPC deadline must
        // outlast the whole login HTTP deadline, not just the poll.
        assert!(response_timeout(&status) > WECHAT_LOGIN_HTTP_TIMEOUT);
        assert!(WECHAT_LOGIN_HTTP_TIMEOUT > Duration::from_secs(35));
        assert_eq!(
            response_timeout(&Command::WechatLogout),
            DEFAULT_RESPONSE_TIMEOUT
        );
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
    async fn sent_but_recording_failed_is_a_success_with_a_distinguishable_body() {
        let sent = emo_core::SentRef {
            channel: "line".into(),
            conversation_id: "user:U123".into(),
            message_id: "42".into(),
            timestamp: 1,
            size: 17,
        };
        let (_directory, client, server) = recording_failed_server(sent.clone()).await;
        let response = client
            .request(Command::ConfirmLineSend {
                operation_id: "fixture-operation".into(),
                owner_confirmation: "fixture-proof".into(),
            })
            .await
            .expect("a delivered send must not be reported as an error");
        let ResponseBody::SentButRecordingFailed { sent: recorded } = response else {
            panic!("expected the recording-failed body, got {response:?}");
        };
        assert_eq!(recorded, sent);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn line_confirmation_malformed_response_has_unknown_delivery_outcome() {
        let (_directory, client, server) = raw_response_server(b"not-json".to_vec(), true).await;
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
                desktop_contract: None,
            },
        );
        let (_directory, client, server) =
            raw_response_server(serde_json::to_vec(&response).unwrap(), true).await;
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
            2,
            ResponseBody::Pong {
                version: "fixture".into(),
                desktop_contract: None,
            },
        );
        let (_directory, client, server) =
            raw_response_server(serde_json::to_vec(&response).unwrap(), true).await;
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
        let (_directory, client, server) = raw_response_server(b"not-json".to_vec(), false).await;
        let error = client.request(Command::Ping).await.unwrap_err();
        assert!(matches!(error, EmoError::Json(_)));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn line_confirmation_response_timeout_has_unknown_delivery_outcome() {
        let (_directory, client, server) = silent_server(false, true).await;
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
        let (_directory, client, server) = silent_server(true, true).await;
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
    async fn ordinary_ipc_timeout_remains_a_typed_timeout_error() {
        let (_directory, client, server) = silent_server(false, false).await;
        let error = client
            .request_with_timeout(Command::Ping, Duration::from_millis(20))
            .await
            .unwrap_err();
        // A timeout is a typed timeout, not a generic transport failure: the
        // shared error taxonomy maps it to its own code and exit status.
        assert!(matches!(error, EmoError::TimedOut));
        server.abort();
    }
}
