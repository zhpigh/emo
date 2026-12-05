use std::sync::Arc;
use std::time::Duration;

use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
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
        ServerConfig::default(),
        vec![channel.clone()],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);

    let (client_reader, server_writer) = duplex(64 * 1024);
    let (server_reader, mut client_writer) = duplex(64 * 1024);
    let server = tokio::spawn(serve(server_reader, server_writer, client.clone()));
    let mut responses = BufReader::new(client_reader).lines();

    async fn send(writer: &mut tokio::io::DuplexStream, id: u64, method: &str, params: Value) {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut bytes = serde_json::to_vec(&request).unwrap();
        bytes.push(b'\n');
        writer.write_all(&bytes).await.unwrap();
        writer.flush().await.unwrap();
    }

    async fn call(
        writer: &mut tokio::io::DuplexStream,
        lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
        id: u64,
        method: &str,
        params: Value,
    ) -> Value {
        send(writer, id, method, params).await;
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
        "wait_messages",
        "cancel_wait",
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

    let timed_out = call(
        &mut client_writer,
        &mut responses,
        4,
        "tools/call",
        json!({
            "name": "wait_messages",
            "arguments": { "conversation_id": "missing", "timeout_seconds": 1 }
        }),
    )
    .await;
    assert_eq!(timed_out["result"]["isError"], false);
    let timed_out_body: Value =
        serde_json::from_str(timed_out["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(timed_out_body["timed_out"], true);
    assert_eq!(timed_out_body["messages"], json!([]));

    let sent = call(
        &mut client_writer,
        &mut responses,
        5,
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

    let invalid_send = call(
        &mut client_writer,
        &mut responses,
        6,
        "tools/call",
        json!({
            "name": "send_message",
            "arguments": { "channel": "fake", "conversation_id": "conv-1" }
        }),
    )
    .await;
    assert_eq!(invalid_send["result"]["isError"], true);
    let invalid_send_body: Value = serde_json::from_str(
        invalid_send["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(invalid_send_body["ok"], false);
    assert_eq!(invalid_send_body["error"]["code"], "invalid_input");

    let wait_id = "mcp-cancel-wait";
    send(
        &mut client_writer,
        7,
        "tools/call",
        json!({
            "name": "wait_messages",
            "arguments": {
                "conversation_id": "never",
                "timeout_seconds": 5,
                "wait_id": wait_id
            }
        }),
    )
    .await;
    for _ in 0..100 {
        let status = client.request(Command::Status).await.unwrap();
        if let ResponseBody::Status { waiters, .. } = status
            && waiters > 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Cancel over the same MCP connection while the first tool call is still
    // in flight. A serial request loop would time out before processing this.
    send(
        &mut client_writer,
        8,
        "tools/call",
        json!({ "name": "cancel_wait", "arguments": { "wait_id": wait_id } }),
    )
    .await;
    let mut cancelled = None;
    let mut cancel_result = None;
    while cancelled.is_none() || cancel_result.is_none() {
        let line = tokio::time::timeout(Duration::from_secs(2), responses.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        match response["id"].as_u64() {
            Some(7) => cancelled = Some(response),
            Some(8) => cancel_result = Some(response),
            _ => panic!("unexpected response: {response}"),
        }
    }
    let cancelled = cancelled.unwrap();
    let cancel_result = cancel_result.unwrap();
    assert_eq!(cancelled["result"]["isError"], true);
    let cancelled_body: Value =
        serde_json::from_str(cancelled["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(cancelled_body["ok"], false);
    assert_eq!(cancelled_body["error"]["code"], "cancelled");
    assert_eq!(cancel_result["result"]["isError"], false);
    let cancel_body: Value = serde_json::from_str(
        cancel_result["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cancel_body["cancelled"], true);

    let no_longer_active = call(
        &mut client_writer,
        &mut responses,
        9,
        "tools/call",
        json!({ "name": "cancel_wait", "arguments": { "wait_id": wait_id } }),
    )
    .await;
    assert_eq!(no_longer_active["result"]["isError"], false);
    let inactive_body: Value = serde_json::from_str(
        no_longer_active["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(inactive_body["cancelled"], false);

    drop(client_writer);
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    handle.shutdown().await.unwrap();
}
