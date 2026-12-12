#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use emo_proto::{MAX_AVATAR_DATA_URI_BYTES, PluginManifest, sanitize_avatar_data_uri};
use serde_json::{Value, json};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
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

fn http_get(addr: &str, path: &str, token: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).expect("connect ui");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nX-Emo-Token: {token}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").expect("valid HTTP response");
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("HTTP status code");
    let val = serde_json::from_str(body).unwrap_or_else(|_| json!({ "raw": body }));
    (status, val)
}

#[test]
fn all_production_plugin_manifests_declare_valid_host_apps() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let expected_plugins = [
        "wechat", "feishu", "dingtalk", "slack", "email", "telegram", "whatsapp", "harness",
    ];
    for id in expected_plugins {
        let path = repo_root
            .join("plugins")
            .join(format!("emo-plugin-{id}"))
            .join("plugin.json");
        let raw = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let manifest: PluginManifest = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
        manifest
            .validate()
            .unwrap_or_else(|e| panic!("manifest {} failed validation: {e}", path.display()));
        assert!(
            !manifest.host_apps.is_empty(),
            "plugin `{id}` must declare host_apps in plugin.json"
        );
    }
}

#[test]
fn ui_and_mobile_html_render_real_channel_and_harness_icons_everywhere() {
    let ui_html = include_str!("../src/ui.html");
    for marker in [
        "function resolveChannelIcon(",
        "function makeChannelIcon(",
        "function resolveAiHarnessIcon(",
        "function getAiHarnessCatalog(",
        ".ch-app-icon",
        ".ch-micro.has-icon",
        ".apple-dd-icon",
        ".avatar.app-squircle",
        "data-channel-icon",
        "data-channel-badge",
        "latestState.ai_harnesses",
    ] {
        assert!(
            ui_html.contains(marker),
            "desktop ui.html missing real-icon marker `{marker}`"
        );
    }

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let mobile_html =
        fs::read_to_string(repo_root.join("apps/emo-mobile/shared-ui/index.html")).unwrap();
    for marker in [
        "function resolveMobileChannelIcon(",
        ".ch-micro.has-icon",
        "badge.classList.add(\"has-icon\")",
    ] {
        assert!(
            mobile_html.contains(marker),
            "mobile shared-ui/index.html missing real-icon marker `{marker}`"
        );
    }
}

#[test]
fn api_plugins_and_state_serve_ram_only_real_app_icons_with_zero_disk_persistence() {
    let emo_bin = PathBuf::from(env!("CARGO_BIN_EXE_emo"));
    let loopback_bin = find_or_build_loopback_plugin(&emo_bin);
    let tmp = tempfile::tempdir().unwrap();
    let emo_home = tmp.path().join("emo_home");
    fs::create_dir_all(&emo_home).unwrap();

    // Install a plugin with declarative `host_apps` pointing to macOS Mail.app (always present on macOS).
    // Keep it DISABLED to prove real OS app icons resolve cleanly even when the plugin is toggled off!
    let pkg_dir = tmp.path().join("pkg_mail_demo");
    fs::create_dir_all(pkg_dir.join("bin")).unwrap();
    fs::copy(&loopback_bin, pkg_dir.join("bin/emo-plugin-loopback")).unwrap();
    fs::write(
        pkg_dir.join("plugin.json"),
        serde_json::to_string_pretty(&json!({
            "manifest_version": 1,
            "id": "maildemo",
            "channel_id": "maildemo",
            "display_name": "Mail Demo",
            "version": "0.3.0",
            "protocol_version": 1,
            "entrypoint": "bin/emo-plugin-loopback",
            "host_apps": ["/System/Applications/Mail.app", "Mail.app"],
            "capabilities": ["receive_text", "send_text"]
        }))
        .unwrap(),
    )
    .unwrap();

    let install_status = Command::new(&emo_bin)
        .args(["plugin", "install", pkg_dir.to_str().unwrap()])
        .env("EMO_HOME", &emo_home)
        .status()
        .expect("install plugin");
    assert!(install_status.success(), "plugin install must succeed");

    // Start daemon
    let mut daemon = ChildGuard(
        Command::new(&emo_bin)
            .arg("daemon")
            .env("EMO_HOME", &emo_home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon"),
    );

    // Wait for daemon ready
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let out = Command::new(&emo_bin)
            .args(["status", "--json"])
            .env("EMO_HOME", &emo_home)
            .output()
            .expect("check daemon status");
        if out.status.success()
            && let Ok(v) = serde_json::from_slice::<Value>(&out.stdout)
            && v["daemon_running"] == json!(true)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not become ready in time"
        );
        std::thread::sleep(Duration::from_millis(80));
    }

    // Start UI server on ephemeral port
    let mut ui_child = Command::new(&emo_bin)
        .args(["ui", "--port", "0"])
        .env("EMO_HOME", &emo_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ui");
    let mut ui_stdout = BufReader::new(ui_child.stdout.take().unwrap());
    let mut ui_url_line = String::new();
    ui_stdout.read_line(&mut ui_url_line).unwrap();
    let _ui_guard = ChildGuard(ui_child);
    let url = ui_url_line.trim();
    let (addr, token) = url
        .strip_prefix("http://")
        .expect("http:// prefix")
        .split_once("/?token=")
        .expect("/?token= separator");

    // 1. Check GET /api/plugins
    let (status, plugins_resp) = http_get(addr, "/api/plugins", token);
    assert_eq!(status, 200);
    let plugins = plugins_resp["plugins"].as_array().expect("plugins array");
    let demo = plugins
        .iter()
        .find(|p| p["id"].as_str() == Some("maildemo"))
        .expect("maildemo present in /api/plugins");
    assert_eq!(demo["enabled"].as_bool(), Some(false));

    #[cfg(target_os = "macos")]
    let extracted_icon_opt: Option<String> = {
        let icon = demo["icon"]
            .as_str()
            .expect("disabled plugin with macOS Mail.app host_apps must expose real icon in RAM");
        assert!(icon.starts_with("data:image/png;base64,"));
        assert!(icon.len() <= MAX_AVATAR_DATA_URI_BYTES);
        assert_eq!(sanitize_avatar_data_uri(icon).as_deref(), Some(icon));
        Some(icon.to_owned())
    };
    #[cfg(not(target_os = "macos"))]
    let extracted_icon_opt: Option<String> = {
        let _ = (MAX_AVATAR_DATA_URI_BYTES, sanitize_avatar_data_uri);
        None
    };

    // 2. Check GET /api/state includes `ai_harnesses` and the same sanitized plugin icon
    let (st_status, state_resp) = http_get(addr, "/api/state", token);
    assert_eq!(st_status, 200);
    assert!(state_resp["ai_harnesses"].is_array());
    if let Some(ref expected_icon) = extracted_icon_opt {
        let state_demo = state_resp["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"].as_str() == Some("maildemo"))
            .unwrap();
        assert_eq!(state_demo["icon"].as_str(), Some(expected_icon.as_str()));
    }

    // 3. Check GET /api/ai-harnesses endpoint responds cleanly
    let (h_status, harnesses_resp) = http_get(addr, "/api/ai-harnesses", token);
    assert_eq!(h_status, 200);
    assert!(harnesses_resp["harnesses"].is_array());

    // Stop daemon cleanly before scanning disk files
    let _ = daemon.0.kill();
    let _ = daemon.0.wait();

    // 4. Zero-disk icon verification: scan every file under EMO_HOME (including facts.db)
    let mut stack = vec![emo_home.clone()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let raw = fs::read(&path).unwrap();
                assert!(
                    !raw.windows(b"data:image/png;base64,".len())
                        .any(|w| w == b"data:image/png;base64,"),
                    "icon data URI leaked to disk at {:?}",
                    path
                );
                if let Some(ref ic) = extracted_icon_opt {
                    let probe = &ic.as_bytes()[..ic.len().min(64)];
                    assert!(
                        !raw.windows(probe.len()).any(|w| w == probe),
                        "extracted icon bytes leaked to disk at {:?}",
                        path
                    );
                }
            }
        }
    }
}
