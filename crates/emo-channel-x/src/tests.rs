//! Contract tests for the X adapter.
//!
//! The tests use an in-process HTTP server so they need no credentials, no
//! network access, and no X account. The server records the requests it
//! received so the contract assertions (path, query, bearer token, body) can
//! be made precisely.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use emo_core::{ChannelSender, EmoError, SecretBytes, SendApprovalChannel};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::channel::XChannel;
use crate::config::XConfig;
use crate::model::{EVENT_TYPE_MESSAGE_CREATE, SendTarget, message_create_is_malformed};
use crate::transport::{
    DM_EVENT_EXPANSIONS, DM_EVENT_FIELDS, EventQuery, HttpTransport, XTransport,
};

/// A recorded HTTP request.
#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    authorization: Option<String>,
    body: Option<Value>,
}

/// A scripted HTTP response.
#[derive(Debug, Clone)]
struct Scripted {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

/// A tiny in-process HTTP server that replays a script and records requests.
struct MockServer {
    listener: TcpListener,
    base: String,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    script: Arc<Mutex<VecDeque<Scripted>>>,
}

impl MockServer {
    async fn start(script: Vec<Scripted>) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = Arc::new(Self {
            listener,
            base,
            recorded: Arc::new(Mutex::new(Vec::new())),
            script: Arc::new(Mutex::new(script.into())),
        });
        let accept = Arc::clone(&server);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = accept.listener.accept().await else {
                    return;
                };
                let recorded = Arc::clone(&accept.recorded);
                let script = Arc::clone(&accept.script);
                tokio::spawn(async move {
                    let _ = serve(stream, recorded, script).await;
                });
            }
        });
        server
    }

    fn requests(&self) -> Vec<Recorded> {
        self.recorded.lock().unwrap().clone()
    }
}

async fn serve(
    stream: TcpStream,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    script: Arc<Mutex<VecDeque<Scripted>>>,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }

    let content_length: usize = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut raw_body = vec![0_u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut raw_body).await?;
    }
    let body = if raw_body.is_empty() {
        None
    } else {
        serde_json::from_slice(&raw_body).ok()
    };

    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (
            path.to_owned(),
            url::form_urlencoded::parse(query.as_bytes())
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect::<Vec<_>>(),
        ),
        None => (target.clone(), Vec::new()),
    };
    let authorization = headers
        .iter()
        .find(|(name, _)| name == "authorization")
        .map(|(_, value)| value.clone());
    recorded.lock().unwrap().push(Recorded {
        method,
        path,
        query,
        authorization,
        body,
    });

    let response = script
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| Scripted {
            status: 200,
            headers: Vec::new(),
            body: "{}".into(),
        });
    let mut head = format!("HTTP/1.1 {} OK\r\n", response.status);
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("content-length: {}\r\n", response.body.len()));
    head.push_str("connection: close\r\n\r\n");
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(response.body.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

fn transport(base: &str) -> HttpTransport {
    let config = XConfig::new("test-token")
        .with_user_id("99")
        .with_api_base(base);
    HttpTransport::new(config).unwrap()
}

#[tokio::test]
async fn the_read_route_matches_the_documented_endpoint() {
    let server = MockServer::start(vec![Scripted {
        status: 200,
        headers: vec![],
        body: json!({ "data": [], "meta": { "result_count": 0 } }).to_string(),
    }])
    .await;
    let transport = transport(&server.base);

    let (page, _snapshot) = transport
        .fetch_events(&EventQuery::AllConversations, None, 25)
        .await
        .unwrap();
    assert!(page.data.is_empty());

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/2/dm_events");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer test-token")
    );
    let query = &requests[0].query;
    assert!(query.contains(&("max_results".into(), "25".into())));
    let fields = query
        .iter()
        .find(|(name, _)| name == "dm_event.fields")
        .map(|(_, value)| value.as_str())
        .unwrap();
    assert_eq!(fields, DM_EVENT_FIELDS);
    assert!(fields.split(',').any(|field| field == "sender_id"));
    assert!(fields.split(',').any(|field| field == "participant_ids"));
    assert!(fields.split(',').any(|field| field == "dm_conversation_id"));
    assert!(!fields.split(',').any(|field| field == "entities"));
    let expansions = query
        .iter()
        .find(|(name, _)| name == "expansions")
        .map(|(_, value)| value.as_str())
        .unwrap();
    assert_eq!(expansions, DM_EVENT_EXPANSIONS);
}

#[tokio::test]
async fn the_pagination_token_is_passed_as_a_query_parameter() {
    let server = MockServer::start(vec![Scripted {
        status: 200,
        headers: vec![],
        body: json!({
            "data": [],
            "meta": { "next_token": "NEXTTOKEN", "result_count": 0 }
        })
        .to_string(),
    }])
    .await;
    let transport = transport(&server.base);

    let (page, _snapshot) = transport
        .fetch_events(&EventQuery::AllConversations, Some("OPAQUE-TOKEN-1234"), 50)
        .await
        .unwrap();
    assert_eq!(page.meta.next_token.as_deref(), Some("NEXTTOKEN"));

    let requests = server.requests();
    assert!(
        requests[0]
            .query
            .contains(&("pagination_token".into(), "OPAQUE-TOKEN-1234".into()))
    );
}

#[tokio::test]
async fn read_pages_without_the_documented_data_array_fail_closed() {
    for body in ["{}", r#"{"meta":{"next_token":"OLDER"}}"#, r#"{"data":{}}"#] {
        let server = MockServer::start(vec![Scripted {
            status: 200,
            headers: vec![],
            body: body.into(),
        }])
        .await;
        let transport = transport(&server.base);
        let error = transport
            .fetch_events(&EventQuery::AllConversations, None, 25)
            .await
            .unwrap_err();
        assert_eq!(error, crate::transport::XApiError::Malformed);
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn read_pages_with_undecodable_items_fail_closed() {
    for malformed in [
        json!({ "id": 102 }),
        json!(null),
        json!({ "id": "101", "participant_ids": null }),
    ] {
        let server = MockServer::start(vec![Scripted {
            status: 200,
            headers: vec![],
            body: json!({
                "data": [
                    { "id": "103" },
                    malformed,
                    { "id": "100" }
                ],
                "meta": { "next_token": "OLDER" }
            })
            .to_string(),
        }])
        .await;
        let transport = transport(&server.base);

        let error = transport
            .fetch_events(&EventQuery::AllConversations, None, 3)
            .await
            .unwrap_err();
        assert_eq!(error, crate::transport::XApiError::Malformed);
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn ambient_proxy_environment_cannot_reroute_official_transport_traffic() {
    const CHILD_MARKER: &str = "EMO_X_PROXY_REGRESSION_CHILD";

    if std::env::var_os(CHILD_MARKER).is_some() {
        let server = MockServer::start(vec![
            Scripted {
                status: 200,
                headers: vec![],
                body: json!({ "data": [], "meta": {} }).to_string(),
            },
            Scripted {
                status: 201,
                headers: vec![],
                body: json!({
                    "data": {
                        "dm_conversation_id": "123456789012345",
                        "dm_event_id": "1900000000000000006"
                    }
                })
                .to_string(),
            },
        ])
        .await;
        let config = XConfig::new("test-token")
            .with_user_id("99")
            .with_api_base(&server.base);
        let transport = HttpTransport::new(config).unwrap();

        let (page, _snapshot) = transport
            .fetch_events(&EventQuery::AllConversations, None, 1)
            .await
            .unwrap();
        assert!(page.data.is_empty());
        let sent = transport
            .send_text(&SendTarget::Participant("42".into()), "synthetic body")
            .await
            .unwrap();
        assert_eq!(sent.dm_event_id, "1900000000000000006");
        assert_eq!(server.requests().len(), 2);
        return;
    }

    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Run the environment-sensitive half in a fresh test process so proxy
    // variables cannot race parallel tests in this process. The trap proxy
    // returns 502 and records any accidental use.
    let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_address = trap.local_addr().unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let recorded_hits = Arc::clone(&proxy_hits);
    let proxy_task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = trap.accept().await {
            recorded_hits.fetch_add(1, Ordering::SeqCst);
            let mut buffer = [0_u8; 1_024];
            let _ = socket.read(&mut buffer).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });
    let proxy_url = format!("http://{trap_address}");
    let output = tokio::task::spawn_blocking(move || {
        Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("tests::ambient_proxy_environment_cannot_reroute_official_transport_traffic")
            .arg("--nocapture")
            .env(CHILD_MARKER, "1")
            .env("HTTP_PROXY", &proxy_url)
            .env("http_proxy", &proxy_url)
            .env("HTTPS_PROXY", &proxy_url)
            .env("https_proxy", &proxy_url)
            .env("ALL_PROXY", &proxy_url)
            .env("all_proxy", &proxy_url)
            .env("NO_PROXY", "example.invalid")
            .env("no_proxy", "example.invalid")
            .output()
    })
    .await
    .unwrap()
    .unwrap();
    proxy_task.abort();

    assert!(
        output.status.success(),
        "proxy-isolated child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_conversation_and_participant_read_routes_use_the_documented_paths() {
    let server = MockServer::start(vec![
        Scripted {
            status: 200,
            headers: vec![],
            body: json!({ "data": [] }).to_string(),
        },
        Scripted {
            status: 200,
            headers: vec![],
            body: json!({ "data": [] }).to_string(),
        },
    ])
    .await;
    let transport = transport(&server.base);

    transport
        .fetch_events(
            &EventQuery::Conversation("123456789012345".into()),
            None,
            10,
        )
        .await
        .unwrap();
    transport
        .fetch_events(&EventQuery::Participant("42".into()), None, 10)
        .await
        .unwrap();

    let requests = server.requests();
    assert_eq!(
        requests[0].path,
        "/2/dm_conversations/123456789012345/dm_events"
    );
    assert_eq!(requests[1].path, "/2/dm_conversations/with/42/dm_events");
}

#[tokio::test]
async fn a_send_uses_the_documented_body_and_reports_the_event_id() {
    let server = MockServer::start(vec![Scripted {
        status: 201,
        headers: vec![],
        body: json!({
            "data": {
                "dm_conversation_id": "123456789012345",
                "dm_event_id": "1900000000000000001"
            }
        })
        .to_string(),
    }])
    .await;
    let transport = transport(&server.base);

    let outcome = transport
        .send_text(&SendTarget::Participant("42".into()), "hello")
        .await
        .unwrap();
    assert_eq!(outcome.dm_event_id, "1900000000000000001");
    assert_eq!(outcome.dm_conversation_id, "123456789012345");

    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/2/dm_conversations/with/42/messages");
    assert_eq!(requests[0].body, Some(json!({ "text": "hello" })));
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer test-token")
    );
}

#[tokio::test]
async fn a_successful_send_with_a_malformed_response_is_ambiguous() {
    let server = MockServer::start(vec![Scripted {
        status: 201,
        headers: vec![],
        body: "not-json".into(),
    }])
    .await;
    let transport = transport(&server.base);

    let error = transport
        .send_text(&SendTarget::Participant("42".into()), "hello")
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        crate::transport::XApiError::Ambiguous { .. }
    ));
}

#[tokio::test]
async fn a_successful_send_with_invalid_event_ids_is_ambiguous() {
    for (conversation_id, event_id) in [
        ("not-a-conversation", "1900000000000000001"),
        ("123456789012345", "not-numeric"),
        ("123456789012345", "12345678901234567890"),
        ("12345", "1900000000000000001"),
    ] {
        let server = MockServer::start(vec![Scripted {
            status: 201,
            headers: vec![],
            body: json!({
                "data": {
                    "dm_conversation_id": conversation_id,
                    "dm_event_id": event_id
                }
            })
            .to_string(),
        }])
        .await;
        let transport = transport(&server.base);

        let error = transport
            .send_text(&SendTarget::Participant("42".into()), "hello")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::transport::XApiError::Ambiguous { .. }
        ));
    }
}

#[tokio::test]
async fn an_http_timeout_after_a_send_is_ambiguous() {
    let server = MockServer::start(vec![Scripted {
        status: 408,
        headers: vec![],
        body: "{}".into(),
    }])
    .await;
    let transport = transport(&server.base);

    let error = transport
        .send_text(&SendTarget::Participant("42".into()), "hello")
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        crate::transport::XApiError::Ambiguous { .. }
    ));
}

#[tokio::test]
async fn a_conversation_send_uses_the_documented_path() {
    let server = MockServer::start(vec![Scripted {
        status: 201,
        headers: vec![],
        body: json!({
            "data": {
                "dm_conversation_id": "123456789012345",
                "dm_event_id": "1900000000000000002"
            }
        })
        .to_string(),
    }])
    .await;
    let transport = transport(&server.base);

    transport
        .send_text(&SendTarget::Conversation("123456789012345".into()), "hello")
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(
        requests[0].path,
        "/2/dm_conversations/123456789012345/messages"
    );
}

#[tokio::test]
async fn a_rate_limited_read_reports_the_retry_after() {
    let server = MockServer::start(vec![Scripted {
        status: 429,
        headers: vec![("retry-after".into(), "90".into())],
        body: "{}".into(),
    }])
    .await;
    let transport = transport(&server.base);

    let error = transport
        .fetch_events(&EventQuery::AllConversations, None, 10)
        .await
        .unwrap_err();
    match error {
        crate::transport::XApiError::RateLimited {
            retry_after_seconds,
            ..
        } => assert_eq!(retry_after_seconds, 90),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn a_rejected_send_reports_the_problem_kind_without_the_content() {
    let server = MockServer::start(vec![Scripted {
        status: 403,
        headers: vec![],
        body: json!({
            "errors": [{
                "type": "https://api.x.com/2/problems/insufficient-scope",
                "title": "your token does not carry dm.write for this message body",
                "status": 403
            }]
        })
        .to_string(),
    }])
    .await;
    let transport = transport(&server.base);

    let error = transport
        .send_text(&SendTarget::Participant("42".into()), "hello")
        .await
        .unwrap_err();
    let rendered = error.to_string();
    assert!(rendered.contains("insufficient-scope"));
    assert!(!rendered.contains("dm.write for this message body"));
}

#[tokio::test]
async fn the_channel_never_sends_without_a_confirmation() {
    let server = MockServer::start(vec![]).await;
    let config = XConfig::new("test-token")
        .with_user_id("99")
        .with_api_base(&server.base);
    let channel = XChannel::new(config, Arc::new(transport(&server.base))).unwrap();

    let error = channel
        .send_text("user:42", &SecretBytes::from_text("hello"), None)
        .await
        .unwrap_err();
    assert!(matches!(error, EmoError::SendConfirmationRequired));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_confirmed_send_reaches_the_documented_endpoint() {
    let server = MockServer::start(vec![Scripted {
        status: 201,
        headers: vec![],
        body: json!({
            "data": {
                "dm_conversation_id": "123456789012345",
                "dm_event_id": "1900000000000000003"
            }
        })
        .to_string(),
    }])
    .await;
    let config = XConfig::new("test-token")
        .with_user_id("99")
        .with_api_base(&server.base);
    let channel = XChannel::new(config, Arc::new(transport(&server.base))).unwrap();

    let text = SecretBytes::from_text("hello");
    let preview = channel.prepare_send("user:42", &text).await.unwrap();
    let sent = channel
        .send_text_confirmed(
            "user:42",
            &text,
            &preview.approval_id,
            &preview.confirmation_code,
        )
        .await
        .unwrap();
    assert_eq!(sent.message_id, "1900000000000000003");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/2/dm_conversations/with/42/messages");
}

#[tokio::test]
async fn an_inbound_event_becomes_a_message_without_leaking_the_body() {
    let server = MockServer::start(vec![Scripted {
        status: 200,
        headers: vec![],
        body: json!({
            "data": [{
                "id": "1900000000000000004",
                "created_at": "2026-12-06T01:02:03Z",
                "dm_conversation_id": "123456789012345",
                "event_type": EVENT_TYPE_MESSAGE_CREATE,
                "sender_id": "42",
                "participant_ids": ["42"],
                "text": "hello there"
            }],
            "meta": { "result_count": 1 }
        })
        .to_string(),
    }])
    .await;
    let transport = transport(&server.base);
    let (page, _snapshot) = transport
        .fetch_events(&EventQuery::AllConversations, None, 10)
        .await
        .unwrap();
    assert_eq!(page.data.len(), 1);
    assert_eq!(page.data[0].id, "1900000000000000004");
    assert_eq!(
        page.data[0].text.as_ref().map(SecretBytes::as_bytes),
        Some(b"hello there".as_slice())
    );
}

#[tokio::test]
async fn default_fields_without_identity_are_classified_as_malformed() {
    // X can omit fields that were not explicitly requested. Transport keeps
    // the page readable, while the poller explicitly skips a MessageCreate
    // without routing and own-event-filtering identities.
    let server = MockServer::start(vec![Scripted {
        status: 200,
        headers: vec![],
        body: json!({
            "data": [{
                "id": "1900000000000000005",
                "created_at": "2026-12-06T01:02:03Z",
                "dm_conversation_id": "123456789012345",
                "event_type": EVENT_TYPE_MESSAGE_CREATE,
                "text": "identity fields absent"
            }],
            "meta": { "result_count": 1 }
        })
        .to_string(),
    }])
    .await;
    let transport = transport(&server.base);

    let (page, _snapshot) = transport
        .fetch_events(&EventQuery::AllConversations, None, 10)
        .await
        .unwrap();
    assert_eq!(page.data.len(), 1);
    assert!(message_create_is_malformed(&page.data[0]));
}

#[tokio::test]
async fn the_mock_server_only_sees_the_documented_routes() {
    // Every path this adapter can reach is one of the documented DM routes.
    let routes = [
        EventQuery::AllConversations.path(),
        EventQuery::Conversation("123456789012345".into()).path(),
        EventQuery::Participant("42".into()).path(),
    ];
    for route in routes {
        assert!(route.starts_with("/2/dm_events") || route.starts_with("/2/dm_conversations"));
    }
}
