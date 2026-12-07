#![cfg(feature = "sync-fixture")]

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::Path,
    process::Stdio,
    thread,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use emo_plugin_host::{ProtocolResponse, read_protocol_frame};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, process::Command};
use url::Url;
use zeroize::Zeroizing;

const BINARY: &str = env!("CARGO_BIN_EXE_emo-plugin-matrix-pilot");
const ROOM: &str = "!room:example.invalid";
fn fixture_user(label: &str) -> String {
    format!("@fixture-{label}-{}:example.invalid", std::process::id())
}

fn text(id: &str, sender: &str, body: &str) -> Value {
    json!({"type":"m.room.message", "event_id":id, "sender":sender,
        "origin_server_ts":1700000000001_i64, "content":{"msgtype":"m.text", "body":body}})
}

fn page(cursor: &str, events: Vec<Value>, limited: bool) -> Value {
    json!({"next_batch":cursor,"rooms":{"join":{ROOM:{"timeline":{"limited":limited,"events":events}}}}})
}

fn command(socket: &Path, token: &str) -> Command {
    let mut cmd = Command::new(BINARY);
    cmd.env_clear()
        .env("EMO_MATRIX_PILOT_SYNC_FIXTURE", "1")
        .env("EMO_MATRIX_PILOT_SYNC_SOCKET", socket)
        .env("EMO_MATRIX_PILOT_SYNC_TOKEN", token)
        .env("EMO_MATRIX_PILOT_SYNC_ROOMS", ROOM)
        .env("EMO_MATRIX_PILOT_SYNC_USER", fixture_user("own"))
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

async fn call(
    child: &mut tokio::process::Child,
    id: u64,
    wait_ms: u64,
) -> (ProtocolResponse, Zeroizing<Vec<u8>>) {
    let frame = json!({"protocol_version":1,"request_id":id,"method":"channel.next_event","params":{"wait_ms":wait_ms}});
    let input = child.stdin.as_mut().unwrap();
    input
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
    let output = child.stdout.as_mut().unwrap();
    let raw = tokio::time::timeout(Duration::from_secs(3), read_protocol_frame(output))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let response: ProtocolResponse = serde_json::from_slice(&raw).unwrap();
    assert_eq!(response.request_id, id);
    assert_eq!(response.protocol_version, 1);
    (response, raw)
}

struct Fixture {
    _dir: tempfile::TempDir,
    socket: std::path::PathBuf,
    token: String,
    join: thread::JoinHandle<()>,
}

enum Reply {
    Json(Value),
    Redirect,
    OversizeLength,
    OversizeChunked,
    Stall,
}

fn fixture(replies: Vec<(Option<String>, Reply)>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("m.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let token = format!("matrix-fixture-{}-scoped", std::process::id());
    let bearer = format!("Bearer {token}");
    let join = thread::spawn(move || {
        for (since, reply) in replies {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(5) =>
                    {
                        thread::sleep(Duration::from_millis(5))
                    }
                    _ => panic!("missing fixture request"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            {
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut parts = line.split_whitespace();
                assert_eq!(parts.next(), Some("GET"));
                let target =
                    Url::parse(&format!("http://localhost{}", parts.next().unwrap())).unwrap();
                assert!(target.path() == "/_matrix/client/v3/sync");
                let query: std::collections::HashMap<_, _> = target.query_pairs().collect();
                assert!(
                    query.get("since").map(|s| s.as_ref()) == since.as_deref(),
                    "wrong since progression"
                );
                assert_eq!(query.get("timeout").map(|s| s.as_ref()), Some("1000"));
                let filter: Value = serde_json::from_str(query.get("filter").unwrap()).unwrap();
                assert_eq!(
                    filter,
                    json!({"room":{"rooms":[ROOM],"timeline":{"limit":128}}})
                );
                assert_eq!(query.len(), if since.is_some() { 3 } else { 2 });
                let mut auth = false;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    if name.eq_ignore_ascii_case("authorization") {
                        assert!(
                            !auth && value.trim() == bearer,
                            "invalid fixture bearer header"
                        );
                        auth = true;
                    }
                }
                assert!(auth, "missing fixture bearer header");
            }
            match reply {
                Reply::Json(body) => {
                    let body = Zeroizing::new(serde_json::to_vec(&body).unwrap());
                    write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()).unwrap();
                    stream.write_all(&body).unwrap();
                }
                Reply::Redirect => stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://outside.invalid/other\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").unwrap(),
                Reply::OversizeLength => stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 1048577\r\n\r\n").unwrap(),
                Reply::OversizeChunked => {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n80000\r\n").unwrap();
                    stream.write_all(&[b' '; 1 << 19]).unwrap();
                    stream.write_all(b"\r\n80001\r\n").unwrap();
                    // The client may close as soon as it reaches the bound.
                    let _ = stream.write_all(&vec![b' '; (1 << 19) + 1]);
                    let _ = stream.write_all(b"\r\n0\r\n\r\n");
                }
                Reply::Stall => {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{").unwrap();
                    thread::sleep(Duration::from_millis(2050));
                }
            }
        }
        assert!(listener.accept().is_err(), "unexpected extra connection");
    });
    Fixture {
        _dir: dir,
        socket,
        token,
        join,
    }
}

#[tokio::test]
async fn sync_filters_exact_rooms_and_only_advances_after_draining_a_valid_page() {
    let body = format!("matrix-body-{}-{}", std::process::id(), 91475);
    let peer = fixture_user("peer");
    let cursor = |step| format!("{step}/ + {}", std::process::id());
    let initial = cursor(1);
    let next = cursor(2);
    let mut redacted = text("$redacted", &peer, &body);
    redacted["unsigned"] = json!({"redacted_because": {}});
    let mut first = page(
        &initial,
        vec![
            text("$one", &peer, &body),
            text("$self", &fixture_user("own"), &body),
            redacted,
            json!({"type":"m.room.encrypted"}),
            text("$two", &fixture_user("another"), &body),
        ],
        false,
    );
    first["rooms"]["join"]["!Room:example.invalid"] =
        json!({"timeline":{"limited":false,"events":[text("$outside", &peer, &body)]}});
    let mut invalid = page(
        &cursor(3),
        vec![
            text("$should-not-emit", &peer, &body),
            text("$mismatch", &peer, &body),
        ],
        false,
    );
    invalid["rooms"]["join"][ROOM]["timeline"]["events"][1]["room_id"] =
        json!("!Room:example.invalid");
    let many = page(
        &cursor(4),
        vec![json!({"type":"m.room.encrypted"}); 129],
        false,
    );
    let fixture = fixture(vec![
        (None, Reply::Json(first)),
        (Some(initial.clone()), Reply::Json(invalid)),
        (
            Some(initial.clone()),
            Reply::Json(page(&cursor(5), vec![text("$gap", &peer, &body)], true)),
        ),
        (Some(initial.clone()), Reply::Json(many)),
        (
            Some(initial.clone()),
            Reply::Json(page(&initial, vec![text("$stalled", &peer, &body)], false)),
        ),
        (
            Some(initial.clone()),
            Reply::Json(page(&next, vec![], false)),
        ),
        (Some(next.clone()), Reply::Json(page(&next, vec![], false))),
    ]);
    let mut child = command(&fixture.socket, &fixture.token).spawn().unwrap();
    let canary64 = STANDARD.encode(body.as_bytes());
    for (id, expected) in [(1, "$one"), (2, "$two")] {
        let (mut response, _) = call(&mut child, id, u64::MAX).await;
        assert!(response.ok);
        let envelope = &response.result["envelope"];
        assert_eq!(envelope["source"], "matrix-pilot");
        assert_eq!(envelope["conversation_id"], ROOM);
        assert_eq!(envelope["message_id"], expected);
        assert!(
            response.result["body_base64"].as_str() == Some(canary64.as_str()),
            "body mismatch"
        );
        emo_plugin_host::zeroize_json_strings(&mut response.result);
    }
    for (id, expected) in [
        (3, "sync_invalid_page"),
        (4, "sync_limited"),
        (5, "sync_too_large"),
        (6, "sync_invalid_page"),
    ] {
        let (response, raw) = call(&mut child, id, 1000).await;
        assert!(!response.ok && response.result.is_null());
        assert_eq!(response.error_code.as_deref(), Some(expected));
        let output = std::str::from_utf8(&raw).unwrap();
        assert!(
            !output.contains(&body)
                && !output.contains(&canary64)
                && !output.contains(&fixture.token)
                && !output.contains(&initial)
                && !output.contains(&peer)
        );
    }
    for id in [7, 8] {
        let (response, _) = call(&mut child, id, 1000).await;
        assert!(response.ok && response.result.is_null());
    }
    fixture.join.join().unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success() && output.stderr.is_empty());
}

#[tokio::test]
async fn sync_bounds_wall_time_and_both_response_encodings_without_following_redirects() {
    let fixture = fixture(vec![
        (None, Reply::Redirect),
        (None, Reply::OversizeLength),
        (None, Reply::OversizeChunked),
        (None, Reply::Stall),
    ]);
    let mut child = command(&fixture.socket, &fixture.token).spawn().unwrap();
    for (id, code) in [
        (1, "sync_rejected"),
        (2, "sync_too_large"),
        (3, "sync_too_large"),
        (4, "connect_failed"),
    ] {
        let started = Instant::now();
        let (response, raw) = call(&mut child, id, 1000).await;
        assert!(!response.ok && response.result.is_null());
        assert_eq!(response.error_code.as_deref(), Some(code));
        let text = std::str::from_utf8(&raw).unwrap();
        assert!(!text.contains(&fixture.token) && !text.contains("outside.invalid"));
        if id == 4 {
            assert!(
                started.elapsed() >= Duration::from_millis(1500)
                    && started.elapsed() < Duration::from_secs(3)
            );
        }
    }
    fixture.join.join().unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success() && output.stderr.is_empty());
}

#[tokio::test]
async fn sync_opt_in_without_configuration_fails_closed() {
    let mut child = Command::new(BINARY)
        .env_clear()
        .env("EMO_MATRIX_PILOT_SYNC_FIXTURE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (response, _) = call(&mut child, 1, 1000).await;
    assert!(!response.ok && response.result.is_null());
    assert_eq!(response.error_code.as_deref(), Some("missing_config"));
    drop(child.stdin.take());
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success() && output.stderr.is_empty());
}
