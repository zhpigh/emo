//! Localhost-only (`127.0.0.1`), token-gated HTTP/1.1 UI & API server.
//! Zero external HTTP framework dependencies; embeds `ui.html` via `include_str!`.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use emo_core::{constant_time_eq, generate_hex_token};
use emo_daemon::{EmoHome, IpcClient};
use emo_proto::{Actor, IpcCommand};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const UI_HTML: &str = include_str!("ui.html");
const MAX_HTTP_BODY: usize = 256 * 1024;

pub async fn run_ui(home: EmoHome, port: u16) -> Result<(), String> {
    // Hard invariant: bind strictly to loopback 127.0.0.1, never 0.0.0.0 or ::.
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("failed to bind 127.0.0.1:{port}: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("cannot read bound address: {e}"))?;

    let token = Arc::new(generate_hex_token(32));
    let client = Arc::new(IpcClient::new(home, Actor::human()));

    // Print the local token-gated URL to stdout and flush immediately.
    println!("http://{}/?token={}", local_addr, token);
    let _ = std::io::Write::flush(&mut std::io::stdout());

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let token = Arc::clone(&token);
                        let client = Arc::clone(&client);
                        tokio::spawn(async move {
                            let _ = handle_http(stream, &token, &client).await;
                        });
                    }
                    Err(_) => break,
                }
            }
        }
    }
    Ok(())
}

async fn handle_http(
    stream: TcpStream,
    expected_token: &str,
    client: &IpcClient,
) -> Result<(), String> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let mut request_line = String::new();
    let n = reader
        .read_line(&mut request_line)
        .await
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return write_json(&mut write_half, 400, &json!({"error": "bad request"})).await;
    }
    let method = parts[0];
    let target = parts[1];
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };

    let mut header_token: Option<String> = None;
    let mut content_length: usize = 0;

    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|e| e.to_string())?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "x-emo-token" {
                header_token = Some(val.to_string());
            } else if key == "authorization"
                && let Some(bearer) = val.strip_prefix("Bearer ")
            {
                header_token = Some(bearer.trim().to_string());
            } else if key == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0);
            }
        }
    }

    if content_length > MAX_HTTP_BODY {
        return write_json(&mut write_half, 413, &json!({"error": "payload too large"})).await;
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader
            .read_exact(&mut body_bytes)
            .await
            .map_err(|e| e.to_string())?;
    }

    let query_token = query.and_then(|q| {
        q.split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| *k == "token")
            .map(|(_, v)| v.to_string())
    });

    let provided_token = header_token.or(query_token).unwrap_or_default();
    if !constant_time_eq(&provided_token, expected_token) {
        return write_json(
            &mut write_half,
            401,
            &json!({"error": "unauthorized: valid per-start token required"}),
        )
        .await;
    }

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_response(
                &mut write_half,
                200,
                "text/html; charset=utf-8",
                UI_HTML.as_bytes(),
            )
            .await
        }
        ("GET", "/api/state") => {
            let channels = client
                .call(IpcCommand::ListChannels)
                .await
                .map(|v| v["channels"].clone())
                .unwrap_or_else(|_| json!([]));
            let conversations = client
                .call(IpcCommand::ListConversations { channel: None })
                .await
                .map(|v| v["conversations"].clone())
                .unwrap_or_else(|_| json!([]));
            let messages = client
                .call(IpcCommand::ReadMessages {
                    channel: None,
                    conversation_id: None,
                    since_seq: None,
                    limit: Some(100),
                })
                .await
                .map(|v| v["messages"].clone())
                .unwrap_or_else(|_| json!([]));
            let sessions = client
                .call(IpcCommand::ListSessions)
                .await
                .map(|v| v["sessions"].clone())
                .unwrap_or_else(|_| json!([]));
            let approvals = client
                .call(IpcCommand::ListApprovals {
                    pending_only: false,
                })
                .await
                .map(|v| v["approvals"].clone())
                .unwrap_or_else(|_| json!([]));
            let goals = client
                .call(IpcCommand::ListGoals { state: None })
                .await
                .map(|v| v["goals"].clone())
                .unwrap_or_else(|_| json!([]));
            let actors = client
                .call(IpcCommand::ListActors)
                .await
                .map(|v| v["actors"].clone())
                .unwrap_or_else(|_| json!([]));
            write_json(
                &mut write_half,
                200,
                &json!({
                    "channels": channels,
                    "conversations": conversations,
                    "messages": messages,
                    "sessions": sessions,
                    "approvals": approvals,
                    "goals": goals,
                    "actors": actors
                }),
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/goals/") && p.ends_with("/dispatch") => {
            let goal_id = p
                .trim_start_matches("/api/goals/")
                .trim_end_matches("/dispatch")
                .to_string();
            match client.call(IpcCommand::DispatchGoal { goal_id }).await {
                Ok(data) => write_json(&mut write_half, 200, &data).await,
                Err(emo_daemon::DaemonError::Ipc { code, message }) => {
                    write_json(
                        &mut write_half,
                        409,
                        &json!({"error_code": code, "error": message}),
                    )
                    .await
                }
                Err(err) => {
                    write_json(&mut write_half, 502, &json!({"error": err.to_string()})).await
                }
            }
        }
        ("POST", p) if p.starts_with("/api/goals/") && p.ends_with("/cancel") => {
            let goal_id = p
                .trim_start_matches("/api/goals/")
                .trim_end_matches("/cancel")
                .to_string();
            match client.call(IpcCommand::CancelGoal { goal_id }).await {
                Ok(data) => write_json(&mut write_half, 200, &data).await,
                Err(emo_daemon::DaemonError::Ipc { code, message }) => {
                    write_json(
                        &mut write_half,
                        409,
                        &json!({"error_code": code, "error": message}),
                    )
                    .await
                }
                Err(err) => {
                    write_json(&mut write_half, 502, &json!({"error": err.to_string()})).await
                }
            }
        }
        ("POST", p) if p.starts_with("/api/approvals/") && p.ends_with("/approve") => {
            let approval_id = p
                .trim_start_matches("/api/approvals/")
                .trim_end_matches("/approve")
                .to_string();
            let req_body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let expected_sha = req_body
                .get("expected_body_sha256")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            match client
                .call(IpcCommand::ApproveSend {
                    approval_id,
                    expected_body_sha256: expected_sha,
                })
                .await
            {
                Ok(data) => write_json(&mut write_half, 200, &data).await,
                Err(emo_daemon::DaemonError::Ipc { code, message }) => {
                    write_json(
                        &mut write_half,
                        409,
                        &json!({"error_code": code, "error": message}),
                    )
                    .await
                }
                Err(err) => {
                    write_json(&mut write_half, 502, &json!({"error": err.to_string()})).await
                }
            }
        }
        ("POST", p) if p.starts_with("/api/approvals/") && p.ends_with("/reject") => {
            let approval_id = p
                .trim_start_matches("/api/approvals/")
                .trim_end_matches("/reject")
                .to_string();
            match client.call(IpcCommand::RejectSend { approval_id }).await {
                Ok(data) => write_json(&mut write_half, 200, &data).await,
                Err(emo_daemon::DaemonError::Ipc { code, message }) => {
                    write_json(
                        &mut write_half,
                        409,
                        &json!({"error_code": code, "error": message}),
                    )
                    .await
                }
                Err(err) => {
                    write_json(&mut write_half, 502, &json!({"error": err.to_string()})).await
                }
            }
        }
        _ => write_json(&mut write_half, 404, &json!({"error": "not found"})).await,
    }
}

async fn write_json<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    status: u16,
    value: &Value,
) -> Result<(), String> {
    let body = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    write_response(writer, status, "application/json; charset=utf-8", &body).await
}

async fn write_response<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    writer
        .write_all(header.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    writer.write_all(body).await.map_err(|e| e.to_string())?;
    writer.flush().await.map_err(|e| e.to_string())
}
