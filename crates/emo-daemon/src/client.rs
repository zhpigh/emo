use std::fs;

use emo_core::generate_hex_token;
use emo_proto::{Actor, IpcCommand, IpcRequest, IpcResponse, MAX_FRAME_BYTES};
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf as IpcReadHalf, OwnedWriteHalf as IpcWriteHalf};
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
#[cfg(windows)]
type IpcReadHalf = tokio::io::ReadHalf<NamedPipeClient>;
#[cfg(windows)]
type IpcWriteHalf = tokio::io::WriteHalf<NamedPipeClient>;
use zeroize::Zeroizing;

use crate::plugin_host::read_bounded_line;
use crate::{DaemonError, EmoHome};

/// Stateless IPC client talking to `emo-daemon` over `$EMO_HOME/run/emo.sock`.
#[derive(Debug, Clone)]
pub struct IpcClient {
    home: EmoHome,
    actor: Actor,
}

impl IpcClient {
    pub fn new(home: EmoHome, actor: Actor) -> Self {
        Self { home, actor }
    }

    pub fn home(&self) -> &EmoHome {
        &self.home
    }

    pub async fn connect(&self) -> Result<IpcSession, DaemonError> {
        IpcSession::connect(&self.home, self.actor.clone()).await
    }

    pub async fn call(&self, command: IpcCommand) -> Result<Value, DaemonError> {
        let mut session = self.connect().await?;
        session.call(command).await
    }
}

/// Persistent authenticated local IPC session with `emo-daemon`.
/// Reuses one connection and capability token across multiple `IpcCommand` frames
/// for `emo batch` and `emo rpc`, enforcing a fixed `Actor` identity on every request.
pub struct IpcSession {
    actor: Actor,
    token: Zeroizing<String>,
    reader: BufReader<IpcReadHalf>,
    writer: IpcWriteHalf,
}

impl IpcSession {
    pub async fn connect(home: &EmoHome, actor: Actor) -> Result<Self, DaemonError> {
        let sock_path = home.socket_path();
        if !sock_path.exists() {
            return Err(DaemonError::NotRunning(sock_path.display().to_string()));
        }
        let token = Zeroizing::new(
            fs::read_to_string(home.token_path())
                .map_err(|_| DaemonError::Unauthorized)?
                .trim()
                .to_string(),
        );

        #[cfg(unix)]
        let (reader, writer) = {
            let stream = UnixStream::connect(&sock_path).await.map_err(|e| {
                if e.kind() == std::io::ErrorKind::ConnectionRefused
                    || e.kind() == std::io::ErrorKind::NotFound
                {
                    DaemonError::NotRunning(sock_path.display().to_string())
                } else {
                    DaemonError::Io(e)
                }
            })?;
            stream.into_split()
        };

        #[cfg(windows)]
        let (reader, writer) = {
            let pipe_name = fs::read_to_string(&sock_path)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| s.starts_with(r"\\.\pipe\emo-"))
                .unwrap_or_else(|| home.windows_pipe_name());
            const ERROR_PIPE_BUSY: i32 = 231;
            let mut attempts = 0u32;
            let client = loop {
                match ClientOptions::new().open(&pipe_name) {
                    Ok(c) => break c,
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 50 => {
                        attempts += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(DaemonError::NotRunning(sock_path.display().to_string()));
                    }
                    Err(e) => return Err(DaemonError::Io(e)),
                }
            };
            tokio::io::split(client)
        };

        Ok(Self {
            actor,
            token,
            reader: BufReader::new(reader),
            writer,
        })
    }

    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    pub async fn send_raw(
        &mut self,
        request_id: Option<String>,
        command: IpcCommand,
    ) -> Result<IpcResponse, DaemonError> {
        let request_id = request_id.unwrap_or_else(|| format!("ipc_{}", generate_hex_token(8)));
        let request = IpcRequest::new(request_id, self.token.as_str(), self.actor.clone(), command);

        let mut encoded = serde_json::to_vec(&request)?;
        encoded.push(b'\n');
        self.writer.write_all(&encoded).await?;
        self.writer.flush().await?;

        let mut line = Vec::new();
        let n = read_bounded_line(&mut self.reader, &mut line, MAX_FRAME_BYTES).await?;
        if n == 0 {
            return Err(DaemonError::Ipc {
                code: "eof".into(),
                message: "daemon closed connection without response".into(),
            });
        }
        let resp: IpcResponse = serde_json::from_slice(&line)?;
        Ok(resp)
    }

    pub async fn call(&mut self, command: IpcCommand) -> Result<Value, DaemonError> {
        let resp = self.send_raw(None, command).await?;
        if resp.ok {
            Ok(resp.data.unwrap_or(Value::Null))
        } else {
            Err(DaemonError::Ipc {
                code: resp.error_code.unwrap_or_else(|| "unknown".into()),
                message: resp
                    .error_message
                    .unwrap_or_else(|| "IPC call failed".into()),
            })
        }
    }
}
