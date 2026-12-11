#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const FETCH_HISTORY_CANARY: &str = "DESKTOP_PARITY_HISTORY_CANARY_774411";
const CONTACT_NAME_CANARY: &str = "CONTACT_CANARY_FRIEND_ZHANGSAN_552299";
const UI_COMPOSE_CANARY: &str = "UI_COMPOSER_DRAFT_CANARY_338811";
const ALPHA_SECRET_VAL: &str = "ALPHA_ISOLATED_SECRET_TOKEN_991122";
const BETA_SECRET_VAL: &str = "BETA_ISOLATED_SECRET_TOKEN_883344";
const FIELDS_SECRET_VAL: &str = "LOOPBACK_FIELDS_SECRET_554433";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct McpClient {
    child: ChildGuard,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn spawn(emo_bin: &Path, emo_home: &Path, actor: &str) -> Self {
        let mut child = Command::new(emo_bin)
            .args(["mcp", "--actor", actor])
            .env("EMO_HOME", emo_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn emo mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child: ChildGuard(child),
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let mut bytes = serde_json::to_vec(&req).unwrap();
        bytes.push(b'\n');
        self.stdin.write_all(&bytes).unwrap();
        self.stdin.flush().unwrap();

        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("valid JSON-RPC response")
    }

    fn call_tool(&mut self, name: &str, args: Value) -> (bool, Value) {
        let resp = self.rpc("tools/call", json!({ "name": name, "arguments": args }));
        let result = &resp["result"];
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool content text");
        let parsed: Value = serde_json::from_str(text).expect("tool JSON text");
        (is_error, parsed)
    }

    fn close(mut self) {
        drop(self.stdin);
        let _ = self.child.0.wait();
    }
}

fn find_or_build_loopback_plugin(emo_bin: &Path) -> PathBuf {
    let bin_dir = emo_bin.parent().expect("emo bin has parent dir");
    let candidate = bin_dir.join("emo-plugin-loopback");
    let status = Command::new("cargo")
        .args([
            "build",
            "-p",
            "emo-plugin-loopback",
            "--bin",
            "emo-plugin-loopback",
        ])
        .env("CARGO_BUILD_JOBS", "2")
        .status()
        .expect("build emo-plugin-loopback");
    assert!(status.success(), "building emo-plugin-loopback failed");
    assert!(candidate.is_file());
    candidate
}

fn run_emo(
    emo_bin: &Path,
    emo_home: &Path,
    args: &[&str],
    stdin_data: Option<&str>,
) -> (bool, Value, String) {
    let mut cmd = Command::new(emo_bin);
    cmd.args(args)
        .env("EMO_HOME", emo_home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn emo");
    if let Some(input) = stdin_data {
        let mut s = child.stdin.take().unwrap();
        s.write_all(input.as_bytes()).unwrap();
        drop(s);
    }
    let output = child.wait_with_output().expect("wait emo");
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let val = if stdout.is_empty() {
        json!({ "stderr": stderr })
    } else {
        serde_json::from_str(&stdout).unwrap_or_else(|_| json!({ "raw": stdout, "stderr": stderr }))
    };
    (output.status.success(), val, stderr)
}

fn control_call(sock: &Path, payload: Value) -> Value {
    let mut stream = UnixStream::connect(sock).expect("connect control sock");
    let mut line = serde_json::to_vec(&payload).unwrap();
    line.push(b'\n');
    stream.write_all(&line).unwrap();
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).unwrap();
    serde_json::from_str(&resp).expect("valid control JSON")
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {}", path.display());
}

fn http_request(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect emo ui");
    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(tok) = token {
        req.push_str(&format!("X-Emo-Token: {tok}\r\n"));
    }
    if !body_bytes.is_empty() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body_bytes.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).unwrap();
    }
    stream.flush().unwrap();

    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("valid HTTP response");
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, resp_body.to_string())
}

fn scan_dir_for_canaries(dir: &Path, skip_subdir: Option<&str>, canaries: &[&str]) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if let Some(skip) = skip_subdir
            && path.file_name().and_then(|n| n.to_str()) == Some(skip)
        {
            continue;
        }
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            scan_dir_for_canaries(&path, None, canaries);
        } else if meta.is_file() {
            let bytes = fs::read(&path).unwrap();
            for canary in canaries {
                assert!(
                    !bytes.windows(canary.len()).any(|w| w == canary.as_bytes()),
                    "FORBIDDEN CANARY `{canary}` FOUND ON DISK AT {}",
                    path.display()
                );
            }
        }
    }
}

fn package_custom_loopback(
    plugin_bin: &Path,
    dest_dir: &Path,
    id: &str,
    required_env: &[&str],
    optional_env: &[&str],
) {
    fs::create_dir_all(dest_dir.join("bin")).unwrap();
    let entry_rel = format!("bin/emo-plugin-{id}");
    fs::copy(plugin_bin, dest_dir.join(&entry_rel)).unwrap();
    let manifest = json!({
        "manifest_version": 1,
        "id": id,
        "channel_id": id,
        "display_name": format!("Plugin {id}"),
        "version": "0.2.0",
        "protocol_version": 1,
        "entrypoint": entry_rel,
        "capabilities": [
            "receive_text",
            "send_text",
            "auth_qr",
            "auth_discover",
            "list_conversations",
            "list_contacts",
            "fetch_messages"
        ],
        "required_env": required_env,
        "optional_env": optional_env
    });
    fs::write(
        dest_dir.join("plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

#[test]
fn e2e_daemon_lifecycle_secret_isolation_generic_auth_desktop_parity_and_ui() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let plugin_bin = find_or_build_loopback_plugin(&emo_bin);

    let temp_root = tempfile::tempdir().unwrap();
    let emo_home = temp_root.path().join("emo-home");
    let fake_user_home = temp_root.path().join("user-home");
    fs::create_dir_all(&fake_user_home).unwrap();

    // 1. Daemon status before start -> running: false.
    let (ok, st0, _) = run_emo(&emo_bin, &emo_home, &["daemon", "status"], None);
    assert!(ok, "daemon status before start should exit 0: {st0}");
    assert_eq!(st0["running"], json!(false));

    // 2. Service LaunchAgent install/uninstall (strictly inside fake_user_home).
    let (ok, svc_dry, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "service",
            "install",
            "--dry-run",
            "--home-dir",
            fake_user_home.to_str().unwrap(),
        ],
        None,
    );
    assert!(ok, "service install --dry-run failed: {svc_dry}");
    assert_eq!(svc_dry["status"], json!("would_write"));
    let plist_path = fake_user_home.join("Library/LaunchAgents/io.emo.daemon.plist");
    assert!(!plist_path.exists());

    let (ok, svc_inst, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "service",
            "install",
            "--home-dir",
            fake_user_home.to_str().unwrap(),
        ],
        None,
    );
    assert!(ok, "service install failed: {svc_inst}");
    assert!(plist_path.is_file());

    let (ok, svc_un, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "service",
            "uninstall",
            "--home-dir",
            fake_user_home.to_str().unwrap(),
        ],
        None,
    );
    assert!(ok, "service uninstall failed: {svc_un}");
    assert!(!plist_path.exists());

    // 3. `emo daemon start` detached lifecycle + 0600 PID file + `emo daemon status`.
    let (ok, started, stderr) = run_emo(&emo_bin, &emo_home, &["daemon", "start"], None);
    assert!(ok, "daemon start failed: {started} {stderr}");
    assert_eq!(started["running"], json!(true));
    assert_eq!(started["started"], json!(true));
    let daemon_pid = started["pid"].as_u64().expect("daemon pid");
    assert!(daemon_pid > 0);

    let pid_path = emo_home.join("run/daemon.pid");
    assert!(pid_path.is_file(), "daemon.pid must exist");
    let pid_mode = fs::metadata(&pid_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(pid_mode, 0o600, "daemon.pid must be 0600");

    // Second `emo daemon start` is idempotent and reports already_running.
    let (ok, started2, _) = run_emo(&emo_bin, &emo_home, &["daemon", "start"], None);
    assert!(ok);
    assert_eq!(started2["already_running"], json!(true));
    assert_eq!(started2["pid"], json!(daemon_pid));

    let (ok, status_running, _) = run_emo(&emo_bin, &emo_home, &["daemon", "status"], None);
    assert!(ok);
    assert_eq!(status_running["running"], json!(true));
    assert_eq!(status_running["pid"], json!(daemon_pid));
    assert!(status_running["rss_kb"].as_u64().unwrap_or(0) > 0);

    // 4. Per-plugin isolated secret store + strict isolation between plugin `alpha` and `beta`.
    let alpha_pkg = temp_root.path().join("pkg-alpha");
    let beta_pkg = temp_root.path().join("pkg-beta");
    let loopback_pkg = temp_root.path().join("pkg-loopback");
    let ctrl_dir = temp_root.path().join("ctrl");
    fs::create_dir_all(&ctrl_dir).unwrap();

    package_custom_loopback(
        &plugin_bin,
        &alpha_pkg,
        "alpha",
        &["EMO_ALPHA_SECRET"],
        &["EMO_LOOPBACK_CONTROL_SOCK"],
    );
    package_custom_loopback(
        &plugin_bin,
        &beta_pkg,
        "beta",
        &["EMO_BETA_SECRET"],
        &["EMO_LOOPBACK_CONTROL_SOCK"],
    );
    package_custom_loopback(
        &plugin_bin,
        &loopback_pkg,
        "loopback",
        &[],
        &[
            "EMO_LOOPBACK_CONTROL_SOCK",
            "EMO_LOOPBACK_TOKEN",
            "EMO_LOOPBACK_USER",
            "EMO_LOOPBACK_ACCOUNT",
            "EMO_LOOPBACK_SECRET",
        ],
    );

    for pkg in [&alpha_pkg, &beta_pkg, &loopback_pkg] {
        let (ok, out, _) = run_emo(
            &emo_bin,
            &emo_home,
            &["plugin", "install", pkg.to_str().unwrap()],
            None,
        );
        assert!(ok, "install failed: {out}");
    }

    let alpha_sock = ctrl_dir.join("alpha.sock");
    let beta_sock = ctrl_dir.join("beta.sock");
    let lb_sock = ctrl_dir.join("loopback.sock");

    // Connect alpha & beta using `--env-stdin` (secrets stay out of argv!).
    let (ok, conn_a, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["connect", "alpha", "--env-stdin"],
        Some(&format!(
            "EMO_ALPHA_SECRET={ALPHA_SECRET_VAL}\nEMO_LOOPBACK_CONTROL_SOCK={}\n",
            alpha_sock.display()
        )),
    );
    assert!(ok, "connect alpha failed: {conn_a}");
    assert_eq!(conn_a["configured"], json!(true));
    assert_eq!(conn_a["enabled"], json!(true));
    assert_eq!(conn_a["reloaded"], json!(true));
    assert!(
        !conn_a.to_string().contains(ALPHA_SECRET_VAL),
        "IPC/CLI must NEVER echo secret values!"
    );

    let (ok, conn_b, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["connect", "beta", "--env-stdin"],
        Some(&format!(
            "{{\"EMO_BETA_SECRET\":\"{BETA_SECRET_VAL}\",\"EMO_LOOPBACK_CONTROL_SOCK\":\"{}\"}}",
            beta_sock.display()
        )),
    );
    assert!(ok, "connect beta failed: {conn_b}");
    assert_eq!(conn_b["reloaded"], json!(true));
    assert!(!conn_b.to_string().contains(BETA_SECRET_VAL));

    wait_for_file(&alpha_sock, Duration::from_secs(5));
    wait_for_file(&beta_sock, Duration::from_secs(5));

    // Verify 0700 secrets dir and 0600 per-plugin secret files.
    let secrets_dir_mode = fs::metadata(emo_home.join("secrets"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let alpha_secret_mode = fs::metadata(emo_home.join("secrets/alpha.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(secrets_dir_mode, 0o700);
    assert_eq!(alpha_secret_mode, 0o600);

    // STRICT PROCESS-LEVEL SECRET ISOLATION:
    // Plugin `alpha` sees ONLY `EMO_ALPHA_SECRET` and NEVER `EMO_BETA_SECRET`, and vice versa!
    let alpha_env = control_call(
        &alpha_sock,
        json!({ "cmd": "check_env", "keys": ["EMO_ALPHA_SECRET", "EMO_BETA_SECRET"] }),
    );
    assert_eq!(
        alpha_env["env"]["EMO_ALPHA_SECRET"],
        json!(ALPHA_SECRET_VAL)
    );
    assert!(
        alpha_env["env"]["EMO_BETA_SECRET"].is_null(),
        "alpha MUST NEVER receive beta's secret: {alpha_env}"
    );

    let beta_env = control_call(
        &beta_sock,
        json!({ "cmd": "check_env", "keys": ["EMO_ALPHA_SECRET", "EMO_BETA_SECRET"] }),
    );
    assert_eq!(beta_env["env"]["EMO_BETA_SECRET"], json!(BETA_SECRET_VAL));
    assert!(
        beta_env["env"]["EMO_ALPHA_SECRET"].is_null(),
        "beta MUST NEVER receive alpha's secret: {beta_env}"
    );

    // Verify `emo plugin list` never echoes secret values.
    let (ok, plist, _) = run_emo(&emo_bin, &emo_home, &["plugin", "list"], None);
    assert!(ok);
    let plist_str = plist.to_string();
    assert!(!plist_str.contains(ALPHA_SECRET_VAL));
    assert!(!plist_str.contains(BETA_SECRET_VAL));

    // 5. Generic channel-agnostic `AuthStart`/`AuthPoll` QR flow via CLI `emo connect loopback`.
    let (ok, qr_conn, qr_stderr) = run_emo(
        &emo_bin,
        &emo_home,
        &["connect", "loopback", "--poll-interval-ms", "25"],
        None,
    );
    assert!(ok, "generic QR connect failed: {qr_conn} {qr_stderr}");
    assert_eq!(qr_conn["status"], json!("complete"));
    assert_eq!(qr_conn["configured"], json!(true));
    assert_eq!(qr_conn["enabled"], json!(true));
    assert!(
        qr_stderr.contains('█'),
        "terminal QR must be rendered to stderr"
    );
    assert!(
        !qr_conn
            .to_string()
            .contains("LOOPBACK_QR_SECRET_TOKEN_987654"),
        "QR auth secret MUST NEVER be echoed in CLI/IPC output"
    );
    assert!(emo_home.join("secrets/loopback.json").is_file());

    // Generic channel-agnostic `AuthStart`/`AuthPoll` fields flow via CLI `--param` + `--param-stdin`.
    let (ok, fields_conn, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "connect",
            "loopback",
            "--param",
            "mode=fields",
            "--param",
            "account=demo@example.invalid",
            "--param-stdin",
            "secret",
        ],
        Some(FIELDS_SECRET_VAL),
    );
    assert!(ok, "generic fields connect failed: {fields_conn}");
    assert_eq!(fields_conn["status"], json!("complete"));
    assert!(!fields_conn.to_string().contains(FIELDS_SECRET_VAL));

    // Attach loopback control sock via `--merge` so loopback restarts with control sock + kept secrets.
    let (ok, _, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "connect",
            "loopback",
            "--merge",
            "--set",
            &format!("EMO_LOOPBACK_CONTROL_SOCK={}", lb_sock.display()),
        ],
        None,
    );
    assert!(ok);
    wait_for_file(&lb_sock, Duration::from_secs(5));

    // 6. Desktop-parity pull frames (`ListConversations`, `ListContacts`, `FetchMessages`).
    assert_eq!(
        control_call(
            &lb_sock,
            json!({
                "cmd": "seed_conversation",
                "conversation_id": "group_42",
                "title": "Product Team Group",
                "kind": "group",
                "unread_count": 3
            })
        )["ok"],
        json!(true)
    );
    assert_eq!(
        control_call(
            &lb_sock,
            json!({
                "cmd": "seed_contact",
                "contact_id": "friend_1",
                "display_name": CONTACT_NAME_CANARY,
                "kind": "friend",
                "handle": "@zhangsan"
            })
        )["ok"],
        json!(true)
    );
    assert_eq!(
        control_call(
            &lb_sock,
            json!({
                "cmd": "seed_history",
                "conversation_id": "group_42",
                "sender_hash": "sha256:alice",
                "text": FETCH_HISTORY_CANARY
            })
        )["ok"],
        json!(true)
    );

    // CLI `emo conversations`, `emo contacts`, `emo history` (human sees full text).
    let (ok, convs_cli, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["conversations", "--channel", "loopback"],
        None,
    );
    assert!(ok, "emo conversations failed: {convs_cli}");
    assert!(
        convs_cli["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["conversation_id"] == json!("group_42")
                && c["title"] == json!("Product Team Group")
                && c["unread_count"] == json!(3))
    );

    let (ok, contacts_cli, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["contacts", "--channel", "loopback", "--query", "zhangsan"],
        None,
    );
    assert!(ok, "emo contacts failed: {contacts_cli}");
    assert_eq!(
        contacts_cli["contacts"][0]["display_name"],
        json!(CONTACT_NAME_CANARY)
    );

    let (ok, hist_cli, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "history",
            "--channel",
            "loopback",
            "--conversation",
            "group_42",
        ],
        None,
    );
    assert!(ok, "emo history failed: {hist_cli}");
    assert_eq!(hist_cli["source"], json!("plugin"));
    assert_eq!(hist_cli["messages"][0]["text"], json!(FETCH_HISTORY_CANARY));

    // MCP `list_conversations`, `list_contacts`, `fetch_messages` with Stage 2 visibility enforcement!
    let mut ai_a = McpClient::spawn(&emo_bin, &emo_home, "ai-a");
    let _ = ai_a.rpc("initialize", json!({"protocolVersion": "2025-06-18"}));

    let (err_c, mcp_convs) = ai_a.call_tool("list_conversations", json!({ "channel": "loopback" }));
    assert!(!err_c);
    assert_eq!(
        mcp_convs["conversations"][0]["title"],
        json!("Product Team Group")
    );

    let (err_ct, mcp_contacts) = ai_a.call_tool("list_contacts", json!({ "channel": "loopback" }));
    assert!(!err_ct);
    assert_eq!(
        mcp_contacts["contacts"][0]["display_name"],
        json!(CONTACT_NAME_CANARY)
    );

    // Before session assignment: unauthorized AI-A calling `fetch_messages` MUST get `text: null`!
    let (err_f0, mcp_hist_redacted) = ai_a.call_tool(
        "fetch_messages",
        json!({ "channel": "loopback", "conversation_id": "group_42" }),
    );
    assert!(!err_f0);
    assert!(
        mcp_hist_redacted["messages"][0]["text"].is_null(),
        "unauthorized agent MUST receive redacted text: null from fetch_messages: {mcp_hist_redacted}"
    );

    // After human creates session granting AI-A `source_body` on `group_42`: AI-A sees fetched body!
    let (ok, _, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "session",
            "create",
            "--channel",
            "loopback",
            "--conversation",
            "group_42",
            "--assign",
            "ai-a",
            "--visibility",
            "source-body",
        ],
        None,
    );
    assert!(ok);
    let (err_f1, mcp_hist_allowed) = ai_a.call_tool(
        "fetch_messages",
        json!({ "channel": "loopback", "conversation_id": "group_42" }),
    );
    assert!(!err_f1);
    assert_eq!(
        mcp_hist_allowed["messages"][0]["text"],
        json!(FETCH_HISTORY_CANARY)
    );

    // 6b. Plugin-declared extension actions (`ListPluginActions` + `InvokePluginAction` + approval gating).
    let (ok, acts_cli, _) = run_emo(
        &emo_bin,
        &emo_home,
        &["action", "list", "--channel", "loopback"],
        None,
    );
    assert!(ok, "emo action list failed: {acts_cli}");
    assert!(
        acts_cli["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["name"] == json!("ping_ext") && a["requires_approval"] == json!(false))
    );
    assert!(
        acts_cli["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["name"] == json!("publish_ext") && a["requires_approval"] == json!(true))
    );

    let (ok, ping_cli, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "action",
            "invoke",
            "--channel",
            "loopback",
            "--action",
            "ping_ext",
            "--params-json",
            r#"{"message":"hi-ext"}"#,
        ],
        None,
    );
    assert!(ok, "emo action invoke ping_ext failed: {ping_cli}");
    assert_eq!(ping_cli["data"]["pong"], json!(true));
    assert_eq!(ping_cli["data"]["echo"], json!("hi-ext"));

    // Privileged action without `--approve` fails closed; with `--approve` succeeds for human.
    let (ok_no_apr, no_apr_out, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "action",
            "invoke",
            "--channel",
            "loopback",
            "--action",
            "publish_ext",
            "--params-json",
            r#"{"title":"release"}"#,
        ],
        None,
    );
    assert!(
        !ok_no_apr,
        "publish_ext without --approve must fail closed: {no_apr_out}"
    );

    let (ok_apr, apr_out, _) = run_emo(
        &emo_bin,
        &emo_home,
        &[
            "action",
            "invoke",
            "--channel",
            "loopback",
            "--action",
            "publish_ext",
            "--params-json",
            r#"{"title":"release"}"#,
            "--approve",
        ],
        None,
    );
    assert!(ok_apr, "publish_ext with --approve failed: {apr_out}");
    assert_eq!(apr_out["data"]["published"], json!(true));

    // MCP agent discovers actions, can invoke `ping_ext`, and is FORBIDDEN on `publish_ext`!
    let (err_la, mcp_acts) =
        ai_a.call_tool("list_plugin_actions", json!({ "channel": "loopback" }));
    assert!(!err_la);
    assert!(mcp_acts["actions"].as_array().unwrap().len() >= 2);

    let (err_ip, mcp_ping) = ai_a.call_tool(
        "invoke_plugin_action",
        json!({ "channel": "loopback", "action": "ping_ext", "params": { "message": "mcp-ok" } }),
    );
    assert!(!err_ip, "MCP ping_ext failed: {mcp_ping}");
    assert_eq!(mcp_ping["data"]["echo"], json!("mcp-ok"));

    let (err_pub, mcp_pub_denied) = ai_a.call_tool(
        "invoke_plugin_action",
        json!({ "channel": "loopback", "action": "publish_ext", "params": { "title": "rogue" } }),
    );
    assert!(
        err_pub,
        "MCP agent MUST be blocked on requires_approval action"
    );
    assert_eq!(mcp_pub_denied["error_code"], json!("forbidden"));

    ai_a.close();

    // 7. Verify `emo ui` API endpoints (Channels/Connect/QR + Contacts + History + Composer + Sessions + Goals).
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emo ui");
    let mut ui_out = BufReader::new(ui_child.stdout.take().unwrap());
    let mut url_line = String::new();
    ui_out.read_line(&mut url_line).unwrap();
    let _ui_guard = ChildGuard(ui_child);
    let (ui_addr, ui_token) = url_line
        .trim()
        .strip_prefix("http://")
        .unwrap()
        .split_once("/?token=")
        .unwrap();

    // GET /api/state contains plugins (write-only, zero secret values), conversations, contacts, daemon status.
    let (st, state_raw) = http_request(ui_addr, "GET", "/api/state", Some(ui_token), None);
    assert_eq!(st, 200);
    assert!(!state_raw.contains(ALPHA_SECRET_VAL));
    assert!(!state_raw.contains(BETA_SECRET_VAL));
    let state_json: Value = serde_json::from_str(&state_raw).unwrap();
    assert_eq!(state_json["daemon"]["running"], json!(true));
    assert!(state_json["plugins"].as_array().unwrap().len() >= 3);

    // UI on-demand history & contacts endpoints (before QR auth hot-reloads loopback).
    let (st_h, h_raw) = http_request(
        ui_addr,
        "GET",
        "/api/history?channel=loopback&conversation=group_42",
        Some(ui_token),
        None,
    );
    assert_eq!(st_h, 200);
    assert!(h_raw.contains(FETCH_HISTORY_CANARY));

    let (st_ct, ct_raw) = http_request(
        ui_addr,
        "GET",
        "/api/contacts?include_unscoped=1&query=zhangsan",
        Some(ui_token),
        None,
    );
    assert_eq!(st_ct, 200);
    assert!(ct_raw.contains(CONTACT_NAME_CANARY));

    // Generic plugin QR auth over UI HTTP API -> SVG QR rendered -> poll -> complete (never echoes token).
    let (st_as, as_raw) = http_request(
        ui_addr,
        "POST",
        "/api/plugins/loopback/auth/start",
        Some(ui_token),
        Some(r#"{"params":{},"enable":true}"#),
    );
    assert_eq!(st_as, 200, "UI auth/start failed: {as_raw}");
    let as_json: Value = serde_json::from_str(&as_raw).unwrap();
    assert_eq!(as_json["status"], json!("challenge"));
    assert_eq!(as_json["kind"], json!("qr"));
    assert!(as_json["qr"]["svg"].as_str().unwrap().starts_with("<svg "));
    let auth_sid = as_json["auth_session_id"].as_str().unwrap();

    let (st_p1, p1_raw) = http_request(
        ui_addr,
        "POST",
        &format!("/api/plugins/auth/{auth_sid}/poll"),
        Some(ui_token),
        Some(r#"{"params":{"confirm":true},"enable":true}"#),
    );
    assert_eq!(st_p1, 200, "UI auth/poll failed: {p1_raw}");
    assert!(!p1_raw.contains("LOOPBACK_QR_SECRET_TOKEN_987654"));
    let p1_json: Value = serde_json::from_str(&p1_raw).unwrap();
    assert_eq!(p1_json["status"], json!("complete"));

    // UI composer stages pending approval (never auto-sends).
    let (st_cmp, cmp_raw) = http_request(
        ui_addr,
        "POST",
        "/api/messages/prepare",
        Some(ui_token),
        Some(
            &json!({
                "channel": "loopback",
                "target": "group_42",
                "text": UI_COMPOSE_CANARY
            })
            .to_string(),
        ),
    );
    assert_eq!(st_cmp, 200, "UI prepare failed: {cmp_raw}");
    let cmp_json: Value = serde_json::from_str(&cmp_raw).unwrap();
    assert_eq!(cmp_json["status"], json!("pending_approval"));

    // UI session create + handoff + resolve.
    let (st_s, s_raw) = http_request(
        ui_addr,
        "POST",
        "/api/sessions",
        Some(ui_token),
        Some(
            r#"{"channel":"loopback","conversation_id":"ui_conv_1","assigned_actor":"ai-x","assigned_visibility":"source_body"}"#,
        ),
    );
    assert_eq!(st_s, 200, "UI session create failed: {s_raw}");
    let s_id = serde_json::from_str::<Value>(&s_raw).unwrap()["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (st_h2, _) = http_request(
        ui_addr,
        "POST",
        &format!("/api/sessions/{s_id}/handoff"),
        Some(ui_token),
        Some(r#"{"to_actor":"ai-y","target_visibility":"source_body","expected_revision":1}"#),
    );
    assert_eq!(st_h2, 200);
    let (st_r, _) = http_request(
        ui_addr,
        "POST",
        &format!("/api/sessions/{s_id}/resolve"),
        Some(ui_token),
        Some("{}"),
    );
    assert_eq!(st_r, 200);

    // UI goal create + cancel.
    let (st_g, g_raw) = http_request(
        ui_addr,
        "POST",
        "/api/goals",
        Some(ui_token),
        Some(
            r#"{"description":"UI test goal","steps":[{"step_id":"s1","depends_on":[],"required_capabilities":["analyze"],"outbound_delivery":false,"input":"hello"}],"auto_dispatch":false}"#,
        ),
    );
    assert_eq!(st_g, 200, "UI goal create failed: {g_raw}");
    let g_id = serde_json::from_str::<Value>(&g_raw).unwrap()["goal"]["goal_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (st_gc, _) = http_request(
        ui_addr,
        "POST",
        &format!("/api/goals/{g_id}/cancel"),
        Some(ui_token),
        Some("{}"),
    );
    assert_eq!(st_gc, 200);

    // UI extension actions endpoints.
    let (st_act_list, act_list_raw) = http_request(
        ui_addr,
        "GET",
        "/api/actions?channel=loopback",
        Some(ui_token),
        None,
    );
    assert_eq!(st_act_list, 200);
    assert!(act_list_raw.contains("ping_ext"));

    let (st_act_inv, act_inv_raw) = http_request(
        ui_addr,
        "POST",
        "/api/actions/invoke",
        Some(ui_token),
        Some(r#"{"channel":"loopback","action":"ping_ext","params":{"message":"ui-ext"}}"#),
    );
    assert_eq!(st_act_inv, 200, "UI action invoke failed: {act_inv_raw}");
    assert!(act_inv_raw.contains("ui-ext"));

    drop(_ui_guard);

    // 8. `emo daemon stop` shuts down detached daemon cleanly.
    let (ok, stopped, _) = run_emo(&emo_bin, &emo_home, &["daemon", "stop"], None);
    assert!(ok, "daemon stop failed: {stopped}");
    assert_eq!(stopped["stopped"], json!(true));
    assert_eq!(stopped["was_running"], json!(true));
    assert!(!emo_home.join("run/emo.sock").exists());
    assert!(!emo_home.join("run/daemon.pid").exists());

    let (ok, st_after, _) = run_emo(&emo_bin, &emo_home, &["daemon", "status"], None);
    assert!(ok);
    assert_eq!(st_after["running"], json!(false));

    // 9. ZERO message bodies, fetched history, or contacts persisted in $EMO_HOME / facts.db!
    assert!(emo_home.join("facts.db").is_file());
    scan_dir_for_canaries(
        &emo_home,
        Some("secrets"),
        &[
            FETCH_HISTORY_CANARY,
            CONTACT_NAME_CANARY,
            UI_COMPOSE_CANARY,
            ALPHA_SECRET_VAL,
            BETA_SECRET_VAL,
            FIELDS_SECRET_VAL,
        ],
    );
}

#[test]
fn core_crates_remain_strictly_channel_agnostic() {
    let crates_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();

    let forbidden = [
        "StartWechatLogin",
        "PollWechatLogin",
        "ilinkai.weixin.qq.com",
        "imap.gmail.com",
        "smtp.office365.com",
        "EMO_WECHAT_TOKEN",
        "EMO_EMAIL_CREDENTIAL",
        "EMO_FEISHU_APP_SECRET",
        "EMO_DINGTALK_CLIENT_SECRET",
        "EMO_TELEGRAM_BOT_TOKEN",
        "EMO_SLACK_BOT_TOKEN",
        "EMO_WHATSAPP_ACCESS_TOKEN",
    ];

    fn check_dir(dir: &Path, forbidden: &[&str]) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.file_name().and_then(|n| n.to_str()) == Some("target") {
                continue;
            }
            if path.is_dir() {
                check_dir(&path, forbidden);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs")
                || path.extension().and_then(|e| e.to_str()) == Some("html")
            {
                // Skip this test file itself since it lists the forbidden literals.
                if path.file_name().and_then(|n| n.to_str()) == Some("e2e_ux.rs") {
                    continue;
                }
                let content = fs::read_to_string(&path).unwrap();
                for token in forbidden {
                    assert!(
                        !content.contains(token),
                        "channel-specific literal `{token}` must NOT appear in core file {}",
                        path.display()
                    );
                }
            }
        }
    }

    check_dir(&crates_dir, &forbidden);
}
