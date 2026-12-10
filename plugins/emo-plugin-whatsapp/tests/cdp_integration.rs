use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emo_proto::{
    AuthChallengeKind, HostToPlugin, PROTOCOL_VERSION, PluginContactKind, PluginConversationKind,
    PluginToHost,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;

const ZERO_PERSIST_SENTINEL: &str = "EMO_ZERO_PERSIST_SENTINEL_7c4a9b1e";
const MISROUTE_SECRET_SENTINEL: &str = "EMO_TOP_SECRET_NEVER_SEND_TO_MALLORY_99a1";

#[derive(Default)]
struct MockServerState {
    auth_stage: String,
    qr_token: String,
    misroute_map: HashMap<String, String>,
    pending_inbound: Vec<Value>,
    sent_log: Vec<Value>,
    reactions_log: Vec<Value>,
    mark_read_log: Vec<String>,
}

struct MockWhatsAppServer {
    base_url: String,
    state: Arc<Mutex<MockServerState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockWhatsAppServer {
    async fn start(initial_stage: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(MockServerState {
            auth_stage: initial_stage.to_owned(),
            qr_token: "2@MOCK_WHATSAPP_MULTI_DEVICE_QR_ALPHA,pubKey1,id1".to_owned(),
            ..Default::default()
        }));
        let state_srv = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&state_srv);
                tokio::spawn(async move {
                    let _ = handle_http_conn(stream, st).await;
                });
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            state,
            handle,
        }
    }

    fn set_auth_stage(&self, stage: &str, qr_token: Option<&str>) {
        let mut st = self.state.lock().unwrap();
        st.auth_stage = stage.to_owned();
        if let Some(tok) = qr_token {
            st.qr_token = tok.to_owned();
        }
    }

    fn push_inbound(&self, item: Value) {
        self.state.lock().unwrap().pending_inbound.push(item);
    }

    fn set_misroute(&self, target_chat_id: &str, wrong_header_title: &str) {
        self.state
            .lock()
            .unwrap()
            .misroute_map
            .insert(target_chat_id.to_owned(), wrong_header_title.to_owned());
    }

    fn clear_misroute(&self) {
        self.state.lock().unwrap().misroute_map.clear();
    }

    fn sent_log(&self) -> Vec<Value> {
        self.state.lock().unwrap().sent_log.clone()
    }

    fn reactions_log(&self) -> Vec<Value> {
        self.state.lock().unwrap().reactions_log.clone()
    }

    fn mark_read_log(&self) -> Vec<String> {
        self.state.lock().unwrap().mark_read_log.clone()
    }
}

impl Drop for MockWhatsAppServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn handle_http_conn(
    mut stream: TcpStream,
    state: Arc<Mutex<MockServerState>>,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; 65536];
    let n = stream.read(&mut buf).await?;
    if n == 0 {
        return Ok(());
    }
    let req_str = String::from_utf8_lossy(&buf[..n]);
    let mut lines = req_str.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");

    let body_str = req_str.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");

    let (status, content_type, resp_body) = match (method, path) {
        ("GET", "/") => ("200 OK", "text/html; charset=utf-8", mock_whatsapp_html()),
        ("GET", "/api/poll") => {
            let mut st = state.lock().unwrap();
            let inbound: Vec<Value> = std::mem::take(&mut st.pending_inbound);
            let payload = json!({
                "auth_stage": st.auth_stage,
                "qr_token": st.qr_token,
                "misroute_map": st.misroute_map,
                "inbound": inbound,
            });
            ("200 OK", "application/json", payload.to_string())
        }
        ("POST", "/api/sent") => {
            if let Ok(val) = serde_json::from_str::<Value>(body_str) {
                state.lock().unwrap().sent_log.push(val);
            }
            ("200 OK", "application/json", r#"{"ok":true}"#.to_owned())
        }
        ("POST", "/api/react") => {
            if let Ok(val) = serde_json::from_str::<Value>(body_str) {
                state.lock().unwrap().reactions_log.push(val);
            }
            ("200 OK", "application/json", r#"{"ok":true}"#.to_owned())
        }
        ("POST", "/api/mark-read") => {
            if let Ok(val) = serde_json::from_str::<Value>(body_str)
                && let Some(cid) = val.get("conversation_id").and_then(Value::as_str)
            {
                state.lock().unwrap().mark_read_log.push(cid.to_owned());
            }
            ("200 OK", "application/json", r#"{"ok":true}"#.to_owned())
        }
        _ => ("404 Not Found", "text/plain", "not found".to_owned()),
    };

    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

fn mock_whatsapp_html() -> String {
    format!(
        r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Mock WhatsApp Web</title></head>
<body>
<div id="app"></div>
<script>
const SENTINEL = "{ZERO_PERSIST_SENTINEL}";
const state = {{
  authStage: 'loading',
  qrToken: '',
  misrouteMap: {{}},
  activeChatId: 'alice@c.us',
  activeTab: 'chats',
  outSeq: 1,
  chats: [
    {{
      id: 'alice@c.us',
      title: 'Alice',
      kind: 'direct',
      handle: '+15550001111',
      unread: 2,
      lastActivityMs: 1733875200000,
      messages: [
        {{ id: 'm_alice_1', dir: 'in', sender: 'Alice', text: 'Hello from Alice ' + SENTINEL, ts: 1733875100000 }},
        {{ id: 'm_alice_2', dir: 'out', sender: 'self', text: 'Hey Alice!', ts: 1733875150000 }}
      ]
    }},
    {{
      id: 'bob@c.us',
      title: 'Bob',
      kind: 'direct',
      handle: '+15550002222',
      unread: 0,
      lastActivityMs: 1733875180000,
      messages: [
        {{ id: 'm_bob_1', dir: 'in', sender: 'Bob', text: 'Lunch today?', ts: 1733875180000 }}
      ]
    }},
    {{
      id: 'charlie@c.us',
      title: 'Charlie',
      kind: 'direct',
      handle: '+15550003333',
      unread: 1,
      lastActivityMs: 1733875170000,
      messages: [
        {{ id: 'm_charlie_1', dir: 'in', sender: 'Charlie', text: 'Ping!', ts: 1733875170000 }}
      ]
    }},
    {{
      id: 'eng@g.us',
      title: 'Engineering Team',
      kind: 'group',
      handle: '',
      unread: 3,
      lastActivityMs: 1733875210000,
      messages: [
        {{ id: 'm_eng_1', dir: 'in', sender: 'Dave', text: 'Deploy passed!', ts: 1733875210000 }}
      ]
    }}
  ],
  statuses: [
    {{ id: 'st_1', author: 'Alice', ts: 1733875000000, viewed: false, caption: 'Morning coffee' }},
    {{ id: 'st_2', author: 'Bob', ts: 1733874000000, viewed: true, caption: 'Shipping v2' }}
  ]
}};

function renderAuthView() {{
  const app = document.getElementById('app');
  if (state.authStage === 'qr') {{
    app.innerHTML = `<div id="qr-screen">
      <div data-testid="qrcode" data-ref="${{state.qrToken}}"><canvas width="200" height="200"></canvas></div>
    </div>`;
  }} else if (state.authStage === 'syncing') {{
    app.innerHTML = `<div data-wa-state="syncing" data-testid="startup-progress">Syncing chats...</div>`;
  }} else if (state.authStage === 'authenticated') {{
    if (!document.getElementById('pane-side')) {{
      renderWorkspace();
    }}
  }} else {{
    app.innerHTML = `<div id="loading">Loading...</div>`;
  }}
}}

function renderWorkspace() {{
  const app = document.getElementById('app');
  app.innerHTML = `
    <div data-wa-authenticated="true" id="workspace">
      <nav>
        <button data-wa-tab="chats" data-testid="menu-bar-chats" onclick="switchTab('chats')">Chats</button>
        <button data-wa-tab="status" data-testid="menu-bar-status" onclick="switchTab('status')">Status</button>
      </nav>
      <div id="pane-side"></div>
      <div id="status-panel" style="display:none"></div>
      <div id="main" data-wa-active-chat-id="" data-wa-active-kind="direct">
        <header><span data-wa-header-title="" data-testid="conversation-info-header-chat-title" title=""></span></header>
        <div id="messages"></div>
        <footer>
          <div contenteditable="true" data-wa-composer="true" data-testid="conversation-compose-box-input"></div>
          <button data-wa-send-btn="true" data-testid="compose-btn-send" onclick="submitMessage()">Send</button>
        </footer>
      </div>
    </div>
  `;
  renderSidebar();
  renderStatuses();
  selectChat(state.activeChatId);
}}

function switchTab(tab) {{
  state.activeTab = tab;
  const sp = document.getElementById('status-panel');
  if (!sp) return;
  if (tab === 'status') {{
    sp.style.display = 'block';
    sp.setAttribute('data-wa-status-panel', 'open');
  }} else {{
    sp.style.display = 'none';
    sp.removeAttribute('data-wa-status-panel');
  }}
}}

function renderStatuses() {{
  const sp = document.getElementById('status-panel');
  if (!sp) return;
  sp.innerHTML = state.statuses.map(s => `
    <div data-wa-status-item="true" data-wa-status-id="${{s.id}}" data-wa-author="${{s.author}}" data-wa-ts="${{s.ts}}" data-wa-viewed="${{s.viewed}}" data-wa-caption="${{s.caption}}">
      <span data-wa-status-author>${{s.author}}</span>
      <span data-wa-status-caption>${{s.caption}}</span>
    </div>
  `).join('');
}}

function renderSidebar() {{
  const pane = document.getElementById('pane-side');
  if (!pane) return;
  pane.innerHTML = '';
  for (const chat of state.chats) {{
    const row = document.createElement('div');
    row.setAttribute('role', 'listitem');
    row.setAttribute('data-wa-chat-id', chat.id);
    row.setAttribute('data-wa-kind', chat.kind);
    if (chat.handle) row.setAttribute('data-wa-handle', chat.handle);
    row.setAttribute('data-wa-last-activity-ms', String(chat.lastActivityMs));
    const lastMsg = chat.messages[chat.messages.length - 1];
    if (lastMsg) {{
      row.setAttribute('data-wa-last-msg-id', lastMsg.id);
      row.setAttribute('data-wa-last-msg-dir', lastMsg.dir);
      row.setAttribute('data-wa-last-msg-text', lastMsg.text);
      row.setAttribute('data-wa-last-msg-sender', lastMsg.sender);
    }}
    row.innerHTML = `
      <span data-wa-title title="${{chat.title}}">${{chat.title}}</span>
      <span data-wa-unread="${{chat.unread}}" class="unread-count">${{chat.unread > 0 ? chat.unread : ''}}</span>
    `;
    row.addEventListener('click', () => selectChat(chat.id));
    row.addEventListener('emo:mark-read', () => {{
      chat.unread = 0;
      fetch('/api/mark-read', {{
        method: 'POST',
        headers: {{ 'Content-Type': 'application/json' }},
        body: JSON.stringify({{ conversation_id: chat.id }})
      }});
    }});
    pane.appendChild(row);
  }}
}}

function selectChat(chatId) {{
  const chat = state.chats.find(c => c.id === chatId);
  if (!chat) return;
  state.activeChatId = chat.id;
  const main = document.getElementById('main');
  if (!main) return;
  const misroutedTitle = state.misrouteMap[chat.id];
  const headerTitle = misroutedTitle || chat.title;
  main.setAttribute('data-wa-active-chat-id', misroutedTitle ? 'mallory@c.us' : chat.id);
  main.setAttribute('data-wa-active-kind', chat.kind);
  const h = main.querySelector('[data-wa-header-title]');
  if (h) {{
    h.setAttribute('title', headerTitle);
    h.textContent = headerTitle;
  }}
  const msgContainer = document.getElementById('messages');
  msgContainer.innerHTML = '';
  for (const m of chat.messages) {{
    msgContainer.appendChild(makeMessageNode(m));
  }}
}}

function makeMessageNode(m) {{
  const div = document.createElement('div');
  div.className = m.dir === 'out' ? 'message-out' : 'message-in';
  div.setAttribute('data-wa-msg-id', m.id);
  div.setAttribute('data-wa-direction', m.dir);
  div.setAttribute('data-wa-sender', m.sender);
  div.setAttribute('data-wa-ts', String(m.ts));
  div.innerHTML = `<span class="selectable-text" data-wa-msg-text></span>`;
  div.querySelector('[data-wa-msg-text]').textContent = m.text;
  return div;
}}

function submitMessage() {{
  const main = document.getElementById('main');
  const composer = document.querySelector('[data-wa-composer]');
  const text = (composer ? composer.textContent : '').trim();
  if (!text) return;
  const activeId = main.getAttribute('data-wa-active-chat-id');
  const activeTitle = main.querySelector('[data-wa-header-title]').textContent;
  const chat = state.chats.find(c => c.id === activeId);
  const msgId = 'm_out_' + (state.outSeq++);
  const msg = {{ id: msgId, dir: 'out', sender: 'self', text, ts: Date.now() }};
  if (chat) {{
    chat.messages.push(msg);
  }}
  document.getElementById('messages').appendChild(makeMessageNode(msg));
  composer.textContent = '';
  fetch('/api/sent', {{
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{ chat_id: activeId, header_title: activeTitle, message_id: msgId, text }})
  }});
}}

window.__waApplyReaction = function(messageId, emoji) {{
  const el = document.querySelector('#main [data-wa-msg-id="' + CSS.escape(messageId) + '"]');
  if (!el) return false;
  el.setAttribute('data-wa-reaction', emoji);
  fetch('/api/react', {{
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{ chat_id: state.activeChatId, message_id: messageId, emoji }})
  }});
  return true;
}};

function applyInboundPush(ev) {{
  const chat = state.chats.find(c => c.id === ev.conversation_id);
  if (!chat) return;
  const msg = {{
    id: ev.message_id,
    dir: 'in',
    sender: ev.sender || chat.title,
    text: ev.text,
    ts: ev.timestamp_ms || Date.now()
  }};
  chat.messages.push(msg);
  chat.unread += 1;
  chat.lastActivityMs = msg.ts;

  if (state.activeChatId === chat.id) {{
    const container = document.getElementById('messages');
    if (container) container.appendChild(makeMessageNode(msg));
  }} else {{
    const row = document.querySelector('#pane-side [data-wa-chat-id="' + CSS.escape(chat.id) + '"]');
    if (row) {{
      row.setAttribute('data-wa-last-msg-dir', 'in');
      row.setAttribute('data-wa-last-msg-sender', msg.sender);
      row.setAttribute('data-wa-last-msg-text', msg.text);
      row.setAttribute('data-wa-last-activity-ms', String(msg.ts));
      const badge = row.querySelector('[data-wa-unread]');
      if (badge) {{
        badge.setAttribute('data-wa-unread', String(chat.unread));
        badge.textContent = String(chat.unread);
      }}
      row.setAttribute('data-wa-last-msg-id', msg.id);
    }}
  }}
}}

async function pollServer() {{
  try {{
    const res = await fetch('/api/poll', {{ cache: 'no-store' }});
    const data = await res.json();
    state.misrouteMap = data.misroute_map || {{}};
    const stageChanged = data.auth_stage !== state.authStage || data.qr_token !== state.qrToken;
    state.authStage = data.auth_stage;
    state.qrToken = data.qr_token;
    if (stageChanged) {{
      renderAuthView();
    }}
    if (Array.isArray(data.inbound)) {{
      for (const ev of data.inbound) {{
        applyInboundPush(ev);
      }}
    }}
  }} catch (_) {{}}
}}

pollServer();
setInterval(pollServer, 120);
</script>
</body>
</html>"#
    )
}

struct PluginProcess {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: BufReader<tokio::process::ChildStdout>,
    stderr_task: tokio::task::JoinHandle<String>,
}

impl PluginProcess {
    async fn spawn(emo_home: &Path, extra_env: &[(&str, &str)]) -> Self {
        let bin = env!("CARGO_BIN_EXE_emo-plugin-whatsapp");
        let mut cmd = Command::new(bin);
        cmd.env("EMO_HOME", emo_home)
            .env("EMO_WHATSAPP_AUTO_LAUNCH", "false")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("failed to spawn emo-plugin-whatsapp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut stderr = child.stderr.take().unwrap();
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).into_owned()
        });
        Self {
            child,
            stdin,
            stdout,
            stderr_task,
        }
    }

    async fn send_frame(&mut self, frame: &HostToPlugin) {
        let mut bytes = serde_json::to_vec(frame).unwrap();
        bytes.push(b'\n');
        self.stdin.write_all(&bytes).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn recv_frame(&mut self, timeout: Duration) -> PluginToHost {
        let mut line = String::new();
        tokio::time::timeout(timeout, self.stdout.read_line(&mut line))
            .await
            .expect("timed out waiting for plugin NDJSON frame")
            .expect("failed reading plugin stdout");
        assert!(!line.is_empty(), "plugin closed stdout unexpectedly");
        serde_json::from_str(&line).expect("invalid PluginToHost NDJSON frame")
    }

    async fn shutdown_and_collect_stderr(mut self) -> String {
        self.send_frame(&HostToPlugin::Shutdown {
            reason: Some("test_complete".into()),
        })
        .await;
        loop {
            let f = self.recv_frame(Duration::from_secs(5)).await;
            if matches!(f, PluginToHost::Shutdown { ok: true }) {
                break;
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
        self.stderr_task.await.unwrap_or_default()
    }
}

fn scan_dir_for_secret_leak(root: &Path, needles: &[&str]) -> Vec<String> {
    let mut hits = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file()
                && meta.len() < 16 * 1024 * 1024
                && let Ok(bytes) = std::fs::read(&path)
            {
                for needle in needles {
                    if bytes.windows(needle.len()).any(|w| w == needle.as_bytes()) {
                        hits.push(format!("{}: matched {}", path.display(), needle));
                    }
                }
            }
        }
    }
    hits
}

#[tokio::test]
async fn real_cdp_auth_qr_extraction_refresh_syncing_and_complete() {
    let server = MockWhatsAppServer::start("qr").await;
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProcess::spawn(
        tmp.path(),
        &[
            ("EMO_WHATSAPP_MODE", "web"),
            ("EMO_WHATSAPP_WEB_URL", &server.base_url),
        ],
    )
    .await;

    proc.send_frame(&HostToPlugin::Hello {
        protocol_version: PROTOCOL_VERSION,
        host_version: "0.2.0".into(),
    })
    .await;
    let hello = proc.recv_frame(Duration::from_secs(5)).await;
    assert!(matches!(hello, PluginToHost::Hello { .. }));

    // 1. AuthStart -> extracts initial Multi-Device QR token from isolated headless Chrome.
    proc.send_frame(&HostToPlugin::AuthStart {
        request_id: "auth_1".into(),
        params: json!({}),
    })
    .await;
    let ch1 = proc.recv_frame(Duration::from_secs(20)).await;
    let session_id = match ch1 {
        PluginToHost::AuthChallenge {
            request_id,
            session_id,
            kind,
            status,
            qr_url,
            ..
        } => {
            assert_eq!(request_id, "auth_1");
            assert_eq!(kind, AuthChallengeKind::Qr);
            assert_eq!(status.as_deref(), Some("waiting_scan"));
            assert_eq!(
                qr_url.as_deref(),
                Some("2@MOCK_WHATSAPP_MULTI_DEVICE_QR_ALPHA,pubKey1,id1")
            );
            session_id
        }
        other => panic!("expected AuthChallenge QR, got {other:?}"),
    };

    // Verify isolated browser profile exists under $EMO_HOME/browser-profiles/whatsapp with 0700.
    let profile_dir = tmp.path().join("browser-profiles").join("whatsapp");
    assert!(profile_dir.is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&profile_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }

    // 2. QR rotates -> AuthPoll surfaces refreshed QR token.
    server.set_auth_stage(
        "qr",
        Some("2@MOCK_WHATSAPP_MULTI_DEVICE_QR_BETA,pubKey2,id2"),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    proc.send_frame(&HostToPlugin::AuthPoll {
        request_id: "poll_1".into(),
        session_id: session_id.clone(),
        params: json!({}),
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::AuthChallenge { qr_url, .. } => {
            assert_eq!(
                qr_url.as_deref(),
                Some("2@MOCK_WHATSAPP_MULTI_DEVICE_QR_BETA,pubKey2,id2")
            );
        }
        other => panic!("expected refreshed AuthChallenge, got {other:?}"),
    }

    // 3. Phone scans QR -> syncing state.
    server.set_auth_stage("syncing", None);
    tokio::time::sleep(Duration::from_millis(300)).await;
    proc.send_frame(&HostToPlugin::AuthPoll {
        request_id: "poll_2".into(),
        session_id: session_id.clone(),
        params: json!({}),
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::AuthChallenge { status, qr_url, .. } => {
            assert_eq!(status.as_deref(), Some("syncing"));
            assert!(qr_url.is_none());
        }
        other => panic!("expected syncing AuthChallenge, got {other:?}"),
    }

    // 4. Sync finishes -> AuthComplete!
    server.set_auth_stage("authenticated", None);
    tokio::time::sleep(Duration::from_millis(300)).await;
    proc.send_frame(&HostToPlugin::AuthPoll {
        request_id: "poll_3".into(),
        session_id,
        params: json!({}),
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::AuthComplete {
            request_id,
            secrets,
            ..
        } => {
            assert_eq!(request_id, "poll_3");
            assert_eq!(
                secrets.get("EMO_WHATSAPP_AUTH_SOURCE").map(String::as_str),
                Some("web_profile")
            );
        }
        other => panic!("expected AuthComplete, got {other:?}"),
    }

    let stderr = proc.shutdown_and_collect_stderr().await;
    assert!(
        stderr.is_empty(),
        "expected zero stderr noise, got: {stderr}"
    );
}

#[tokio::test]
async fn real_cdp_full_parity_inbound_send_fail_closed_actions_and_zero_persistence() {
    let server = MockWhatsAppServer::start("authenticated").await;
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProcess::spawn(
        tmp.path(),
        &[
            ("EMO_WHATSAPP_MODE", "web"),
            ("EMO_WHATSAPP_WEB_URL", &server.base_url),
        ],
    )
    .await;

    // 1. Hello handshake + verify actions & capabilities.
    proc.send_frame(&HostToPlugin::Hello {
        protocol_version: PROTOCOL_VERSION,
        host_version: "0.2.0".into(),
    })
    .await;
    match proc.recv_frame(Duration::from_secs(5)).await {
        PluginToHost::Hello {
            capabilities,
            actions,
            ..
        } => {
            for cap in [
                "receive_text",
                "send_text",
                "auth_qr",
                "list_conversations",
                "list_contacts",
                "fetch_messages",
            ] {
                assert!(capabilities.iter().any(|c| c == cap));
            }
            assert_eq!(actions.len(), 3);
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "chat.mark_read" && !a.requires_approval)
            );
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "message.react" && a.requires_approval)
            );
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "status.list" && !a.requires_approval)
            );
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Connect -> isolated headless Chrome attaches & installs real-time MutationObserver.
    proc.send_frame(&HostToPlugin::Connect {
        channel_id: "whatsapp".into(),
        config: json!({}),
    })
    .await;
    match proc.recv_frame(Duration::from_secs(20)).await {
        PluginToHost::Status { connected, .. } => assert!(connected),
        other => panic!("expected Status connected=true, got {other:?}"),
    }

    // 3. ListContacts (all + filtered).
    proc.send_frame(&HostToPlugin::ListContacts {
        request_id: "ct_all".into(),
        query: None,
        limit: None,
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::Contacts {
            request_id,
            contacts,
            error,
        } => {
            assert_eq!(request_id, "ct_all");
            assert!(error.is_none());
            assert_eq!(contacts.len(), 4);
            assert!(
                contacts
                    .iter()
                    .any(|c| c.contact_id == "alice@c.us" && c.kind == PluginContactKind::Friend)
            );
            assert!(
                contacts
                    .iter()
                    .any(|c| c.contact_id == "eng@g.us" && c.kind == PluginContactKind::Group)
            );
        }
        other => panic!("expected Contacts, got {other:?}"),
    }

    proc.send_frame(&HostToPlugin::ListContacts {
        request_id: "ct_eng".into(),
        query: Some("engineering".into()),
        limit: Some(5),
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::Contacts { contacts, .. } => {
            assert_eq!(contacts.len(), 1);
            assert_eq!(contacts[0].contact_id, "eng@g.us");
        }
        other => panic!("expected filtered Contacts, got {other:?}"),
    }

    // 4. ListConversations (direct + group + unread counts).
    proc.send_frame(&HostToPlugin::ListConversations {
        request_id: "conv_1".into(),
        limit: None,
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::Conversations {
            conversations,
            error,
            ..
        } => {
            assert!(error.is_none());
            assert_eq!(conversations.len(), 4);
            let alice = conversations
                .iter()
                .find(|c| c.conversation_id == "alice@c.us")
                .unwrap();
            assert_eq!(alice.title, "Alice");
            assert_eq!(alice.kind, PluginConversationKind::Direct);
            assert_eq!(alice.unread_count, 2);

            let eng = conversations
                .iter()
                .find(|c| c.conversation_id == "eng@g.us")
                .unwrap();
            assert_eq!(eng.title, "Engineering Team");
            assert_eq!(eng.kind, PluginConversationKind::Group);
            assert_eq!(eng.unread_count, 3);
        }
        other => panic!("expected Conversations, got {other:?}"),
    }

    // 5. FetchMessages strictly in memory.
    proc.send_frame(&HostToPlugin::FetchMessages {
        request_id: "hist_1".into(),
        conversation_id: "alice@c.us".into(),
        limit: Some(10),
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::Messages {
            conversation_id,
            messages,
            error,
            ..
        } => {
            assert_eq!(conversation_id, "alice@c.us");
            assert!(error.is_none());
            assert_eq!(messages.len(), 2);
            assert!(messages[0].envelope.sender_hash.starts_with("sha256:"));
            assert!(
                messages[0]
                    .text
                    .as_deref()
                    .unwrap()
                    .contains(ZERO_PERSIST_SENTINEL)
            );
            assert_eq!(messages[1].text.as_deref(), Some("Hey Alice!"));
        }
        other => panic!("expected Messages, got {other:?}"),
    }

    // 6. Real-time Inbound push: active friend chat + background group chat!
    server.push_inbound(json!({
        "conversation_id": "alice@c.us",
        "message_id": "m_in_rt_friend_1",
        "sender": "Alice",
        "text": format!("Realtime friend push {ZERO_PERSIST_SENTINEL}"),
        "timestamp_ms": 1733875300000_i64
    }));
    server.push_inbound(json!({
        "conversation_id": "eng@g.us",
        "message_id": "m_in_rt_group_1",
        "sender": "Eve",
        "text": format!("Realtime group push {ZERO_PERSIST_SENTINEL}"),
        "timestamp_ms": 1733875301000_i64
    }));

    let mut inbound_received = Vec::new();
    for _ in 0..2 {
        match proc.recv_frame(Duration::from_secs(10)).await {
            PluginToHost::Inbound { envelope, text } => {
                assert_eq!(envelope.source, "whatsapp");
                assert!(envelope.validate().is_ok());
                assert!(envelope.sender_hash.starts_with("sha256:"));
                inbound_received.push((envelope.conversation_id, envelope.message_id, text));
            }
            other => panic!("expected real-time Inbound frame, got {other:?}"),
        }
    }
    assert!(inbound_received.iter().any(|(c, m, t)| {
        c == "alice@c.us" && m == "m_in_rt_friend_1" && t.contains("Realtime friend push")
    }));
    assert!(inbound_received.iter().any(|(c, m, t)| {
        c == "eng@g.us" && m == "m_in_rt_group_1" && t.contains("Realtime group push")
    }));

    // 7. Send: single friend, group, AND multi-recipient!
    proc.send_frame(&HostToPlugin::Send {
        request_id: "send_single".into(),
        conversation_id: "alice@c.us".into(),
        text: format!("Direct reply {ZERO_PERSIST_SENTINEL}"),
        reply_to: None,
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::SendResult {
            request_id,
            ok,
            message_id,
            ..
        } => {
            assert_eq!(request_id, "send_single");
            assert!(ok);
            assert!(message_id.is_some());
        }
        other => panic!("expected SendResult ok, got {other:?}"),
    }

    proc.send_frame(&HostToPlugin::Send {
        request_id: "send_group".into(),
        conversation_id: "eng@g.us".into(),
        text: "Group update: build green!".into(),
        reply_to: None,
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::SendResult { request_id, ok, .. } => {
            assert_eq!(request_id, "send_group");
            assert!(ok);
        }
        other => panic!("expected group SendResult ok, got {other:?}"),
    }

    proc.send_frame(&HostToPlugin::Send {
        request_id: "send_multi".into(),
        conversation_id: "multi:alice@c.us,charlie@c.us".into(),
        text: "Multi-recipient announcement".into(),
        reply_to: None,
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::SendResult {
            request_id,
            ok,
            message_id,
            ..
        } => {
            assert_eq!(request_id, "send_multi");
            assert!(ok);
            assert!(message_id.unwrap().contains(','));
        }
        other => panic!("expected multi SendResult ok, got {other:?}"),
    }

    // 8. Fail-closed target-verification guard: simulate UI opening wrong chat ("Mallory")!
    server.set_misroute("bob@c.us", "Mallory");
    tokio::time::sleep(Duration::from_millis(250)).await;
    proc.send_frame(&HostToPlugin::Send {
        request_id: "send_misrouted".into(),
        conversation_id: "bob@c.us".into(),
        text: MISROUTE_SECRET_SENTINEL.into(),
        reply_to: None,
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::SendResult {
            request_id,
            ok,
            error,
            ..
        } => {
            assert_eq!(request_id, "send_misrouted");
            assert!(!ok, "misrouted send MUST fail closed!");
            let err = error.unwrap_or_default();
            assert!(
                err.contains("fail-closed"),
                "expected fail-closed error, got: {err}"
            );
        }
        other => panic!("expected fail-closed SendResult, got {other:?}"),
    }
    server.clear_misroute();

    // Verify sent log: Alice, Engineering Team, Alice+Charlie received messages; Mallory received ZERO!
    let sent_log = server.sent_log();
    assert_eq!(sent_log.len(), 4);
    assert!(sent_log.iter().all(|entry| {
        entry.get("text").and_then(Value::as_str) != Some(MISROUTE_SECRET_SENTINEL)
            && entry.get("header_title").and_then(Value::as_str) != Some("Mallory")
    }));

    // 9. Extension Actions: chat.mark_read, message.react, status.list.
    proc.send_frame(&HostToPlugin::InvokeAction {
        request_id: "act_mark".into(),
        action: "chat.mark_read".into(),
        params: json!({ "conversation_id": "alice@c.us" }),
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::ActionResult {
            request_id,
            ok,
            data,
            ..
        } => {
            assert_eq!(request_id, "act_mark");
            assert!(ok);
            let d = data.unwrap();
            assert_eq!(d["marked_read"], true);
            assert!(d["previous_unread"].as_u64().unwrap() >= 2);
        }
        other => panic!("expected ActionResult for chat.mark_read, got {other:?}"),
    }

    proc.send_frame(&HostToPlugin::InvokeAction {
        request_id: "act_react".into(),
        action: "message.react".into(),
        params: json!({
            "conversation_id": "alice@c.us",
            "message_id": "m_alice_1",
            "emoji": "🔥"
        }),
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::ActionResult {
            request_id,
            ok,
            data,
            ..
        } => {
            assert_eq!(request_id, "act_react");
            assert!(ok);
            let d = data.unwrap();
            assert_eq!(d["reacted"], true);
            assert_eq!(d["emoji"], "🔥");
        }
        other => panic!("expected ActionResult for message.react, got {other:?}"),
    }

    proc.send_frame(&HostToPlugin::InvokeAction {
        request_id: "act_status".into(),
        action: "status.list".into(),
        params: json!({ "limit": 10 }),
    })
    .await;
    match proc.recv_frame(Duration::from_secs(10)).await {
        PluginToHost::ActionResult {
            request_id,
            ok,
            data,
            ..
        } => {
            assert_eq!(request_id, "act_status");
            assert!(ok);
            let d = data.unwrap();
            let statuses = d["statuses"].as_array().unwrap();
            assert_eq!(statuses.len(), 2);
            assert_eq!(statuses[0]["author_name"], "Alice");
            assert_eq!(statuses[0]["viewed"], false);
            assert!(
                statuses[0]["author_hash"]
                    .as_str()
                    .unwrap()
                    .starts_with("sha256:")
            );
        }
        other => panic!("expected ActionResult for status.list, got {other:?}"),
    }

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(server.mark_read_log().contains(&"alice@c.us".to_owned()));
    assert!(
        server
            .reactions_log()
            .iter()
            .any(|r| r["message_id"] == "m_alice_1" && r["emoji"] == "🔥")
    );

    // 10. Shutdown cleanly & audit ZERO message bodies persisted on disk or leaked in stderr!
    let stderr = proc.shutdown_and_collect_stderr().await;
    assert!(
        !stderr.contains(ZERO_PERSIST_SENTINEL) && !stderr.contains(MISROUTE_SECRET_SENTINEL),
        "plugin leaked message content to stderr!"
    );

    let leaks = scan_dir_for_secret_leak(
        tmp.path(),
        &[ZERO_PERSIST_SENTINEL, MISROUTE_SECRET_SENTINEL],
    );
    assert!(
        leaks.is_empty(),
        "message content persisted on disk under EMO_HOME: {leaks:?}"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn anonymized_macos_desktop_probe_and_auto_fallback_smoke() {
    let probe = emo_plugin_whatsapp::probe_local_desktop().await;
    // Print ONLY anonymized numeric metrics & booleans — NEVER any chat text or names!
    eprintln!(
        "[anonymized-desktop-smoke] running={} logged_in={} ax_trusted={} size={}x{} capture_ms={} ocr_ms={} ocr_blocks={} ax_items={} chats={} detail={}",
        probe.running,
        probe.logged_in,
        probe.ax_trusted,
        probe.window_width,
        probe.window_height,
        probe.capture_ms,
        probe.ocr_ms,
        probe.ocr_block_count,
        probe.ax_item_count,
        probe.conversation_count,
        probe.detail,
    );

    // If local WhatsApp.app is not currently logged in, verify `EMO_WHATSAPP_MODE=auto`
    // seamlessly falls back to Priority 2 isolated headless CDP WhatsApp Web!
    if !probe.logged_in {
        let server = MockWhatsAppServer::start("authenticated").await;
        let tmp = tempfile::tempdir().unwrap();
        let mut proc = PluginProcess::spawn(
            tmp.path(),
            &[
                ("EMO_WHATSAPP_MODE", "auto"),
                ("EMO_WHATSAPP_WEB_URL", &server.base_url),
            ],
        )
        .await;
        proc.send_frame(&HostToPlugin::Hello {
            protocol_version: PROTOCOL_VERSION,
            host_version: "0.2.0".into(),
        })
        .await;
        let _ = proc.recv_frame(Duration::from_secs(5)).await;

        proc.send_frame(&HostToPlugin::Connect {
            channel_id: "whatsapp".into(),
            config: json!({}),
        })
        .await;
        match proc.recv_frame(Duration::from_secs(20)).await {
            PluginToHost::Status {
                connected, detail, ..
            } => {
                assert!(connected);
                assert!(
                    detail.as_deref().unwrap_or("").contains("backend=web"),
                    "expected auto mode fallback to web backend, got: {detail:?}"
                );
            }
            other => panic!("expected Status connected=true on auto fallback, got {other:?}"),
        }
        let _ = proc.shutdown_and_collect_stderr().await;
    }
}
