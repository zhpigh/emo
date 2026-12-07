use std::time::Duration;

use emo_core::PROTOCOL_VERSION;
use emo_daemon::{Command, EmoPaths, Request, Response, ResponseBody, ServerConfig, start};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[tokio::test]
async fn accepted_request_is_flushed_after_client_write_half_close() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));
    let handle = start(paths.clone(), ServerConfig::default(), Vec::new())
        .await
        .unwrap();
    let token = tokio::fs::read_to_string(paths.token()).await.unwrap();
    let stream = UnixStream::connect(paths.socket()).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let request = Request {
        protocol: PROTOCOL_VERSION,
        token: zeroize::Zeroizing::new(token.trim().to_owned()),
        id: 71,
        command: Command::Ping,
    };
    let mut bytes = serde_json::to_vec(&request).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();
    writer.shutdown().await.unwrap();

    let mut lines = BufReader::new(reader).lines();
    let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let response: Response = serde_json::from_str(&line).unwrap();
    assert_eq!(response.id, 71);
    assert!(matches!(response.body, ResponseBody::Pong { .. }));
    assert!(
        tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    handle.shutdown().await.unwrap();
}
