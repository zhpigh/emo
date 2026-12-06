//! Exercise the binary's actual factory before `connect()` starts any platform I/O.
use super::*;
use sha2::{Digest, Sha256};
use std::{fs, process::Command};

const EMAIL: &[(&str, &str)] = &[
    ("EMO_EMAIL_ACCOUNTS", "local"),
    ("EMO_EMAIL_ACCOUNT_LOCAL_IMAP_HOST", "imap.example.invalid"),
    ("EMO_EMAIL_ACCOUNT_LOCAL_SMTP_HOST", "smtp.example.invalid"),
    ("EMO_EMAIL_ACCOUNT_LOCAL_FROM", "owner@example.invalid"),
    ("EMO_EMAIL_ACCOUNT_LOCAL_AUTH_MODE", "app_password"),
    ("EMO_EMAIL_ACCOUNT_LOCAL_CREDENTIAL", "fixture"),
];
const TEAMS: &[(&str, &str)] = &[
    ("EMO_TEAMS_TENANT_ID", "botframework.com"),
    (
        "EMO_TEAMS_CLIENT_ID",
        "00000000-0000-0000-0000-000000000001",
    ),
    ("EMO_TEAMS_CLIENT_SECRET", "fixture"),
];
const X: &[(&str, &str)] = &[("EMO_X_ACCESS_TOKEN", "fixture"), ("EMO_X_USER_ID", "1234")];
const LINE: &[(&str, &str)] = &[("EMO_LINE_CHANNEL_ACCESS_TOKEN", "fixture-line-token")];
const WHATSAPP: &[(&str, &str)] = &[
    ("EMO_WHATSAPP_ACCESS_TOKEN", "fixture"),
    ("EMO_WHATSAPP_PHONE_NUMBER_ID", "1234567890"),
    ("EMO_WHATSAPP_ALLOWED_RECIPIENTS", "phone:12345678901"),
    ("EMO_WHATSAPP_SEND_AUTHORIZED", "true"),
];

#[test]
fn frozen_channel_loading_contract() {
    // Never read ambient credentials or race the process-wide environment.
    for (case, vars) in [
        ("empty", &[][..]),
        ("email", EMAIL),
        ("teams", TEAMS),
        ("x", X),
        ("line", LINE),
        ("whatsapp", WHATSAPP),
        ("collision", LINE),
        ("reserved", &[][..]),
        ("plugin", &[][..]),
        ("missing-whatsapp-grant", &WHATSAPP[..3]),
    ] {
        let home = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "loader_tests::factory_probe",
                "--ignored",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", home.path())
            .env("CASE", case)
            .envs(vars.iter().copied())
            .status()
            .unwrap();
        assert!(status.success(), "factory fixture {case} failed");
        // A misspelled test filter would otherwise succeed with zero tests.
        assert!(
            home.path().join("probe-completed").exists(),
            "probe did not run"
        );
    }
}

fn enable_fixture(paths: &EmoPaths, id: &str) {
    let package = paths.root.join("fixture-package");
    fs::create_dir_all(package.join("bin")).unwrap();
    // Intentionally not an executable image. Loading must not run it.
    let entry = b"not executable code";
    fs::write(package.join("bin/emo-plugin-wecom"), entry).unwrap();
    let manifest = include_str!("../../../packaging/plugins/wecom/plugin.json.in")
        .replace("\"id\": \"wecom\"", &format!("\"id\": \"{id}\""))
        .replace("@SHA256@", &hex::encode(Sha256::digest(entry)));
    fs::write(package.join("plugin.json"), manifest).unwrap();
    let manager = PluginManager::new(paths.root.join("plugins"), env!("CARGO_PKG_VERSION"));
    manager.install(&package).unwrap();
    manager.enable(id).unwrap();
}

#[tokio::test]
#[ignore = "isolated subprocess fixture invoked by frozen_channel_loading_contract"]
async fn factory_probe() {
    let paths = EmoPaths::from_home(std::path::PathBuf::from(std::env::var_os("HOME").unwrap()));
    let case = std::env::var("CASE").unwrap();
    match case.as_str() {
        "reserved" | "collision" => enable_fixture(&paths, "line"),
        "plugin" => enable_fixture(&paths, "example"),
        _ => {}
    }
    let result = load_channels(&paths);
    match case.as_str() {
        "reserved" | "collision" => {
            assert!(matches!(result, Err(emo_core::EmoError::InvalidInput(_))))
        }
        "missing-whatsapp-grant" => assert!(result.is_err()),
        "empty" => assert!(result.unwrap().is_empty()),
        id => {
            let channels = result.unwrap();
            assert_eq!(channels.len(), 1);
            let channel = &channels[0];
            assert_eq!(channel.id(), if id == "plugin" { "example" } else { id });
            assert_eq!(channel.info().id, channel.id());
            if id == "x" {
                assert!(channel.send_approval().is_some());
            }
            assert!(!policy_from_env().unwrap().permits_channel(channel.id()));
        }
    }
    if case == "line" {
        // LINE has neither a network connect hook nor an inbound poller. Exercise
        // routing and authorization over the real Unix socket. Even if global
        // policy regresses, direct LINE sends cannot transmit without confirmation.
        let line = load_channels(&paths).unwrap().pop().unwrap();
        let duplicate = emo_daemon::start(
            paths.clone(),
            ServerConfig::default(),
            vec![line.clone(), line],
        )
        .await;
        assert!(
            matches!(duplicate, Err(emo_core::EmoError::InvalidInput(detail)) if detail == "duplicate channel id")
        );
        assert!(!paths.socket().exists() && !paths.token().exists());
        let discovery_paths = paths.clone();
        let handle = start_with_channels(
            paths.clone(),
            ServerConfig {
                policy: policy_from_env().unwrap(),
                ..ServerConfig::default()
            },
            ChannelSource::Factory(Box::new(move || load_channels(&discovery_paths))),
        )
        .await
        .unwrap();
        let client = IpcClient::new(&paths);
        assert!(
            matches!(client.request(emo_daemon::Command::ListChannels).await.unwrap(),
            emo_daemon::ResponseBody::Channels { channels } if channels.len() == 1 && channels[0].id == "line")
        );
        assert!(matches!(
            client
                .request(emo_daemon::Command::SendMessage {
                    channel: "line".into(),
                    conversation_id: "user:U00000000000000000000000000000000".into(),
                    body_base64: String::from("YQ==").into(),
                    file_name: None,
                    reply_to: None,
                    email: None,
                })
                .await,
            Err(emo_core::EmoError::NotPermitted)
        ));
        handle.shutdown().await.unwrap();
    }
    fs::write(paths.root.join("probe-completed"), []).unwrap();
}
