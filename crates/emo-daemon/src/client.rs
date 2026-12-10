use std::fs;

use emo_core::generate_hex_token;
use emo_proto::{Actor, IpcCommand, IpcRequest, IpcResponse, MAX_FRAME_BYTES};
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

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

    pub async fn call(&self, command: IpcCommand) -> Result<Value, DaemonError> {
        let sock_path = self.home.socket_path();
        if !sock_path.exists() {
            return Err(DaemonError::NotRunning(sock_path.display().to_string()));
        }
        let token = fs::read_to_string(self.home.token_path())
            .map_err(|_| DaemonError::Unauthorized)?
            .trim()
            .to_string();

        let request_id = format!("ipc_{}", generate_hex_token(8));
        let request = IpcRequest::new(request_id, token, self.actor.clone(), command);

        let stream = UnixStream::connect(&sock_path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::ConnectionRefused
                || e.kind() == std::io::ErrorKind::NotFound
            {
                DaemonError::NotRunning(sock_path.display().to_string())
            } else {
                DaemonError::Io(e)
            }
        })?;

        let (reader, mut writer) = stream.into_split();
        let mut encoded = serde_json::to_vec(&request)?;
        encoded.push(b'\n');
        writer.write_all(&encoded).await?;
        writer.flush().await?;

        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();
        let n = read_bounded_line(&mut reader, &mut line, MAX_FRAME_BYTES).await?;
        if n == 0 {
            return Err(DaemonError::Ipc {
                code: "eof".into(),
                message: "daemon closed connection without response".into(),
            });
        }
        let resp: IpcResponse = serde_json::from_slice(&line)?;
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
