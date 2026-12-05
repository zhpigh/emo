use std::sync::Arc;
use std::time::Duration;

use emo_core::Policy;
use emo_daemon::{EmoPaths, IpcClient, ServerConfig, start};
use emo_mcp::serve;
use emo_testkit::FakeChannel;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

#[tokio::test]
async fn stdio_session_proxies_required_tools_to_the_daemon() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));
    let (channel, injector) = FakeChannel::new();
    let channel = Arc::new(channel);
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![channel.clone()],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);

    let (client_reader, server_writer) = duplex(64 * 1024);
    let (server_reader, mut client_writer) = duplex(64 * 1024);
    let server = tokio::spawn(serve(server_reader, server_writer, client));
    let mut responses = BufReader::new(client_reader).lines();

    async fn call(
        writer: &mut tokio::io::DuplexStream,
        lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
        id: u64,
        method: &str,
        params: Value,
    ) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut bytes = serde_json::to_vec(&request).unwrap();
        bytes.push(b'\n');
        writer.write_all(&bytes).await.unwrap();
        writer.flush().await.unwrap();
        let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    let initialized = call(
        &mut client_writer,
        &mut responses,
        1,
        "initialize",
        json!({}),
    )
    .await;
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert!(
        initialized["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("untrusted")
    );

    let tools = call(
        &mut client_writer,
        &mut responses,
        2,
        "tools/list",
        json!({}),
    )
    .await;
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for required in [
        "list_channels",
        "list_conversations",
        "read_messages",
        "send_message",
    ] {
        assert!(names.contains(&required));
    }

    injector
        .inject_text("conv-1", "msg-mcp-1", "mcp round trip")
        .unwrap();
    let mut read_body = String::new();
    for _ in 0..50 {
        let read = call(
            &mut client_writer,
            &mut responses,
            3,
            "tools/call",
            json!({
                "name": "read_messages",
                "arguments": { "conversation_id": "conv-1", "limit": 10 }
            }),
        )
        .await;
        read_body = read["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        if read_body.contains("mcp round trip") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(read_body.contains("mcp round trip"));

    let sent = call(
        &mut client_writer,
        &mut responses,
        4,
        "tools/call",
        json!({
            "name": "send_message",
            "arguments": { "channel": "fake", "conversation_id": "conv-1", "text": "reply" }
        }),
    )
    .await;
    assert_eq!(sent["result"]["isError"], false);
    assert!(
        sent["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("fake-sent-")
    );
    assert_eq!(channel.outbound().len(), 1);

    drop(client_writer);
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    handle.shutdown().await.unwrap();
}
