//! Allocation-lifecycle canaries for email plaintext. The allocator inspects
//! buffers immediately before release; no message bytes are printed or persisted.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emo_channel_email::config::{EmailAccount, EmailConfig};
use emo_channel_email::transport::{AuthCredentials, Endpoint, mock};
use emo_core::{Channel, Policy, SecretBytes};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PLAINTEXT_CANARY: &[u8] = b"EMAIL-ZEROIZE-CANARY-7f3a9c";
const ENCODED_CANARY: &[u8] = b"RU1BSUwtWkVST0laRS1DQU5BUlktN2YzYTlj";
static PLAINTEXT_LEAKED: AtomicBool = AtomicBool::new(false);
static ENCODED_LEAKED: AtomicBool = AtomicBool::new(false);
const TOKEN_CANARY: &[u8] = b"TOKEN-ZEROIZE-CANARY-cc21b7";
const CREDENTIAL_CANARY: &[u8] = b"CREDENTIAL-ZEROIZE-CANARY-1ca4";
const USERNAME_CANARY: &[u8] = b"USERNAME-ZEROIZE-CANARY-3b7e";
const OAUTH_CLIENT_ID_CANARY: &[u8] = b"OAUTH-CLIENT-ID-ZEROIZE-CANARY-91c2";
const OAUTH_CLIENT_SECRET_CANARY: &[u8] = b"OAUTH-CLIENT-SECRET-ZEROIZE-CANARY-5a4d";
// A TAB and NBSP canary also exercises the whitespace-only validation path.
const EMPTY_CREDENTIAL_CANARY: &[u8] =
    b"\t\xc2\xa0\t\t\xc2\xa0\t\xc2\xa0\xc2\xa0\t\t\xc2\xa0\t\t\t";
static TOKEN_LEAKED: AtomicBool = AtomicBool::new(false);
static CREDENTIAL_LEAKED: AtomicBool = AtomicBool::new(false);
static USERNAME_LEAKED: AtomicBool = AtomicBool::new(false);
static OAUTH_CLIENT_ID_LEAKED: AtomicBool = AtomicBool::new(false);
static OAUTH_CLIENT_SECRET_LEAKED: AtomicBool = AtomicBool::new(false);

struct InspectingAllocator;

unsafe impl GlobalAlloc for InspectingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let Ok(new_layout) = Layout::from_size_align(new_size, layout.align()) else {
            return std::ptr::null_mut();
        };
        let replacement = unsafe { System.alloc_zeroed(new_layout) };
        if replacement.is_null() {
            return replacement;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(pointer, replacement, layout.size().min(new_size));
            self.dealloc(pointer, layout);
        }
        replacement
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        let bytes = unsafe { std::slice::from_raw_parts(pointer, layout.size()) };
        for (canary, leaked) in [
            (PLAINTEXT_CANARY, &PLAINTEXT_LEAKED),
            (ENCODED_CANARY, &ENCODED_LEAKED),
            (TOKEN_CANARY, &TOKEN_LEAKED),
            (CREDENTIAL_CANARY, &CREDENTIAL_LEAKED),
            (USERNAME_CANARY, &USERNAME_LEAKED),
            (OAUTH_CLIENT_ID_CANARY, &OAUTH_CLIENT_ID_LEAKED),
            (OAUTH_CLIENT_SECRET_CANARY, &OAUTH_CLIENT_SECRET_LEAKED),
            (EMPTY_CREDENTIAL_CANARY, &CREDENTIAL_LEAKED),
        ] {
            if bytes.windows(canary.len()).any(|window| window == canary) {
                leaked.store(true, Ordering::SeqCst);
            }
        }
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: InspectingAllocator = InspectingAllocator;

fn account() -> EmailAccount {
    EmailAccount {
        account_id: "zeroize".into(),
        imap: Endpoint {
            host: "imap.example.test".into(),
            port: 993,
            implicit_tls: true,
        },
        smtp: Endpoint {
            host: "smtp.example.test".into(),
            port: 465,
            implicit_tls: true,
        },
        credentials: AuthCredentials::OAuth2(SecretBytes::from_text("test-token")),
        from: "owner@example.test".into(),
        watched_folders: vec!["INBOX".into()],
        default_identity: true,
        external_recipients: ["recipient@example.test".to_owned()].into_iter().collect(),
    }
}

// One test keeps environment changes before any runtime/worker threads and
// ensures the allocator observes all releases before checking the flags.
#[test]
fn sensitive_buffers_are_zeroized_before_release() {
    check_env_credentials();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            check_email_buffers().await;
            check_daemon_buffers().await;
            check_client_buffers().await;
        });
    for (leaked, label) in [
        (&PLAINTEXT_LEAKED, "email plaintext"),
        (&ENCODED_LEAKED, "encoded email body"),
        (&TOKEN_LEAKED, "IPC token"),
        (&CREDENTIAL_LEAKED, "environment credential"),
        (&USERNAME_LEAKED, "IMAP/SMTP username"),
        (&OAUTH_CLIENT_ID_LEAKED, "OAuth client id"),
        (&OAUTH_CLIENT_SECRET_LEAKED, "OAuth client secret"),
    ] {
        assert!(!leaked.load(Ordering::SeqCst), "unwiped {label} allocation");
    }
}

async fn check_email_buffers() {
    let inbound = emo_channel_email::RawEnvelope {
        folder: "INBOX".into(),
        uid: 1,
        raw: SecretBytes::from_text(format!(
            "From: sender@example.test\r\nTo: owner@example.test\r\nSubject: fixture\r\n\r\n{}\r\n",
            std::str::from_utf8(PLAINTEXT_CANARY).unwrap(),
        )),
    };
    let parsed = emo_channel_email::model::parse_raw_envelope(
        &inbound,
        "zeroize",
        1,
        emo_core::DEFAULT_MAX_MESSAGE_BYTES,
        None,
    )
    .unwrap();
    drop(parsed);
    drop(inbound);

    let config = EmailConfig {
        accounts: vec![account()],
        allow_attachments: true,
        ..EmailConfig::default()
    };
    let smtp = Arc::new(Mutex::new(mock::MockSmtpState::default()));
    let channel = emo_channel_email::EmailChannel::with_transports(
        config,
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(mock::MockSmtpConnector {
            state: Arc::clone(&smtp),
        }),
        Duration::from_millis(1),
    )
    .unwrap();
    let request = serde_json::json!({
        "from": "owner@example.test",
        "to": ["recipient@example.test"],
        "subject": "fixture"
    });
    let attachment = SecretBytes::new(PLAINTEXT_CANARY.to_vec());
    let prepared = channel
        .prepare_email(&request, &attachment, Some("fixture.bin"))
        .await
        .unwrap();
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    channel
        .send_email_prepared(&prepared.conversation_id, &attachment, Some("fixture.bin"))
        .await
        .unwrap();
    drop(channel);
    drop(smtp);
    drop(attachment);

    let malformed = vec![
        SecretBytes::new(
            b"From: sender@example.test\r\n\r\n\xffEMAIL-ZEROIZE-CANARY-7f3a9c"
                .as_slice()
                .to_vec(),
        ),
        SecretBytes::from_text(format!(
            "From: sender@example.test\r\nContent-Transfer-Encoding: base64\r\n\r\n{}!",
            std::str::from_utf8(ENCODED_CANARY).unwrap(),
        )),
        SecretBytes::from_text(format!(
            "From: sender@example.test\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n{}=ZZ",
            std::str::from_utf8(PLAINTEXT_CANARY).unwrap(),
        )),
    ];
    for raw in malformed {
        let raw = emo_channel_email::RawEnvelope {
            folder: "INBOX".into(),
            uid: 2,
            raw,
        };
        assert!(
            emo_channel_email::model::parse_raw_envelope(
                &raw,
                "zeroize",
                1,
                emo_core::DEFAULT_MAX_MESSAGE_BYTES,
                None,
            )
            .is_err()
        );
    }
}

struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl EnvGuard {
    fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        if !self.0.iter().any(|(existing, _)| *existing == key) {
            self.0.push((key, std::env::var_os(key)));
        }
        // SAFETY: this test binary has a single test and has not started
        // the runtime or any concurrent environment readers.
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.0.drain(..) {
            // SAFETY: same constraints as EnvGuard::set.
            unsafe {
                if let Some(previous) = previous {
                    std::env::set_var(key, previous);
                } else {
                    std::env::remove_var(key);
                }
            }
        }
    }
}

fn check_env_credentials() {
    let mut env = EnvGuard(Vec::new());
    const AUTH_MODE: &str = "EMO_EMAIL_ACCOUNT_ZEROIZE_LIFECYCLE_AUTH_MODE";
    const CREDENTIAL: &str = "EMO_EMAIL_ACCOUNT_ZEROIZE_LIFECYCLE_CREDENTIAL";
    for (key, value) in [
        ("EMO_EMAIL_ACCOUNTS", "zeroize_lifecycle"),
        ("EMO_EMAIL_ALLOW_ATTACHMENTS", "0"),
        ("EMO_EMAIL_ALLOW_BCC", "0"),
        ("EMO_EMAIL_CONFIRM_TTL_SECONDS", "120"),
        ("EMO_EMAIL_POLL_MS", "250"),
        ("EMO_EMAIL_ACCOUNT_ZEROIZE_LIFECYCLE_IMAP_HOST", "imap.test"),
        ("EMO_EMAIL_ACCOUNT_ZEROIZE_LIFECYCLE_SMTP_HOST", "smtp.test"),
        (
            "EMO_EMAIL_ACCOUNT_ZEROIZE_LIFECYCLE_FROM",
            "owner@example.test",
        ),
        ("EMO_EMAIL_ACCOUNT_ZEROIZE_LIFECYCLE_WATCH_FOLDERS", "INBOX"),
        ("EMO_EMAIL_ACCOUNT_ZEROIZE_LIFECYCLE_DEFAULT_IDENTITY", "0"),
    ] {
        env.set(key, value);
    }
    env.set(CREDENTIAL, OsStr::from_bytes(CREDENTIAL_CANARY));
    for mode in ["oauth2", "app_password"] {
        env.set(AUTH_MODE, mode);
        let config = EmailConfig::from_env().unwrap().unwrap();
        assert!(config.accounts[0].credentials.as_secret().as_bytes() == CREDENTIAL_CANARY);
    }
    env.set(AUTH_MODE, "invalid");
    assert!(EmailConfig::from_env().is_err());
    check_transport_env_credentials(&mut env);
    env.set(AUTH_MODE, "oauth2");
    env.set(CREDENTIAL, OsStr::from_bytes(EMPTY_CREDENTIAL_CANARY));
    assert!(EmailConfig::from_env().is_err());
    env.set(
        CREDENTIAL,
        OsStr::from_bytes(b"\xffCREDENTIAL-ZEROIZE-CANARY-1ca4"),
    );
    assert!(EmailConfig::from_env().is_err());
}

fn check_transport_env_credentials(env: &mut EnvGuard) {
    env.set("EMO_EMAIL_ACCOUNT_ZEROIZE_LIFECYCLE_AUTH_MODE", "oauth2");
    env.set(
        "EMO_EMAIL_IMAP_USERNAME",
        OsStr::from_bytes(USERNAME_CANARY),
    );
    env.set(
        "EMO_EMAIL_SMTP_USERNAME",
        OsStr::from_bytes(USERNAME_CANARY),
    );
    env.set(
        "EMO_EMAIL_OAUTH_TOKEN_URL",
        "https://oauth.example.test/token",
    );
    env.set(
        "EMO_EMAIL_OAUTH_CLIENT_ID",
        OsStr::from_bytes(OAUTH_CLIENT_ID_CANARY),
    );
    env.set(
        "EMO_EMAIL_OAUTH_CLIENT_SECRET",
        OsStr::from_bytes(OAUTH_CLIENT_SECRET_CANARY),
    );
    // Ignore allocations retired while preparing the process environment; this
    // assertion covers only application-owned credential copies after retrieval.
    OAUTH_CLIENT_SECRET_LEAKED.store(false, Ordering::SeqCst);
    OAUTH_CLIENT_ID_LEAKED.store(false, Ordering::SeqCst);
    USERNAME_LEAKED.store(false, Ordering::SeqCst);
    let channel =
        emo_channel_email::EmailChannel::new(EmailConfig::from_env().unwrap().unwrap()).unwrap();
    drop(channel);
    let provider = emo_channel_email::transport::oauth::EnvOAuthTokenProvider::from_env().unwrap();
    drop(provider);
    assert!(!OAUTH_CLIENT_SECRET_LEAKED.load(Ordering::SeqCst));
    assert!(!OAUTH_CLIENT_ID_LEAKED.load(Ordering::SeqCst));

    env.set(
        "EMO_EMAIL_OAUTH_CLIENT_SECRET",
        OsStr::from_bytes(b"\xffinvalid-oauth-secret"),
    );
    assert!(emo_channel_email::transport::oauth::EnvOAuthTokenProvider::from_env().is_err());
}

fn prepare(body: &str) -> Command {
    Command::PrepareEmail {
        email: serde_json::json!({
            "from": "owner@example.test",
            "to": ["recipient@example.test"],
            "subject": "fixture"
        }),
        body_base64: String::from(body).into(),
        file_name: Some("fixture.bin".into()),
    }
}

fn send(body: &str, draft: &str) -> Command {
    Command::SendMessage {
        channel: "email".into(),
        conversation_id: draft.into(),
        body_base64: String::from(body).into(),
        file_name: Some("fixture.bin".into()),
        reply_to: None,
        email: Some(serde_json::json!({"draft": draft})),

        desktop_target_label: None,
    }
}

async fn check_daemon_buffers() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let smtp = Arc::new(Mutex::new(mock::MockSmtpState::default()));
    let channel = emo_channel_email::EmailChannel::with_transports(
        EmailConfig {
            accounts: vec![account()],
            allow_attachments: true,
            ..EmailConfig::default()
        },
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(mock::MockSmtpConnector {
            state: smtp.clone(),
        }),
        Duration::from_millis(1),
    )
    .unwrap();
    let policy = Policy {
        // The owner enabled sending for this fixture; the assertions exercise
        // the zeroization and size limits, not the global kill switch.
        allow_send: true,
        max_message_bytes: PLAINTEXT_CANARY.len(),
        ..Policy::default()
    };
    let daemon = start(
        paths.clone(),
        ServerConfig {
            policy,
            ..ServerConfig::default()
        },
        vec![channel.clone()],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    let encoded = std::str::from_utf8(ENCODED_CANARY).unwrap();
    for body in [
        // A corrupt suffix leaves a decoded prefix in the output slice.
        "RU1BSUwtWkVST0laRS1DQU5BUlktN2YzYTljAAAAAAA!",
        // A valid canary followed by three bytes exceeds the policy limit.
        "RU1BSUwtWkVST0laRS1DQU5BUlktN2YzYTljAAAA",
        "",
    ] {
        assert!(client.request(prepare(body)).await.is_err());
        assert!(client.request(send(body, "invalid-draft")).await.is_err());
    }
    assert!(
        client
            .request(send(encoded, "invalid-draft"))
            .await
            .is_err()
    );
    let prepare_draft = || async {
        let ResponseBody::EmailPrepared { prepared } =
            client.request(prepare(encoded)).await.unwrap()
        else {
            panic!("expected email preparation");
        };
        prepared.conversation_id
    };
    let draft = prepare_draft().await;
    assert!(matches!(
        client
            .request(Command::ApproveEmail {
                draft: draft.clone(),
            })
            .await,
        Err(emo_core::EmoError::HumanApprovalUnavailable)
    ));
    channel.approve_email_for_test(&draft).await.unwrap();
    assert!(matches!(
        client.request(send(encoded, &draft)).await.unwrap(),
        ResponseBody::Sent { .. }
    ));
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
    smtp.lock().unwrap().fail = true;
    let draft = prepare_draft().await;
    assert!(matches!(
        client
            .request(Command::ApproveEmail {
                draft: draft.clone(),
            })
            .await,
        Err(emo_core::EmoError::HumanApprovalUnavailable)
    ));
    channel.approve_email_for_test(&draft).await.unwrap();
    assert!(client.request(send(encoded, &draft)).await.is_err());

    // These malformed requests never get as far as authorization. Put the
    // body before the tag and exercise escaped strings, bad types and bad syntax.
    for line in [
        br#"{"body_base64":"RU1BSUwtWkVST0laRS1DQU5BUlktN2YzYTlj\u0041","token":"TOKEN-ZEROIZE-CANARY-cc21b7\u0041","command":"invalid","id":1,"protocol":1}"#.as_slice(),
        br#"{"body_base64":{"bad":"RU1BSUwtWkVST0laRS1DQU5BUlktN2YzYTlj"},"token":"TOKEN-ZEROIZE-CANARY-cc21b7","command":"send_message","id":1,"protocol":1}"#,
        br#"{"body_base64":"RU1BSUwtWkVST0laRS1DQU5BUlktN2YzYTlj","token":"TOKEN-ZEROIZE-CANARY-cc21b7","command": "#,
    ] {
        let mut stream = tokio::net::UnixStream::connect(paths.socket()).await.unwrap();
        stream.write_all(line).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let response: emo_daemon::Response = serde_json::from_slice(&response).unwrap();
        assert!(matches!(response.body, ResponseBody::Error { ref code, .. } if code == "bad_request"));
    }
    daemon.shutdown().await.unwrap();
    drop(smtp);

    let denied = start(
        paths,
        ServerConfig {
            policy: Policy {
                allow_send: false,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        Vec::new(),
    )
    .await
    .unwrap();
    assert!(client.request(prepare(encoded)).await.is_err());
    assert!(
        client
            .request(send(encoded, "invalid-draft"))
            .await
            .is_err()
    );
    denied.shutdown().await.unwrap();
}

async fn check_client_buffers() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("ipc.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    // A synthetic capability only. The message canaries never touch disk.
    let mut token = tempfile::NamedTempFile::new_in(temp.path()).unwrap();
    token
        .write_all(b" \tTOKEN-ZEROIZE-CANARY-cc21b7\n")
        .unwrap();
    let client = IpcClient::from_paths(socket, token.path().into());
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 512];
        // Read into a test-only stack buffer; this is not an allocator copy.
        for index in 0..request.len() {
            stream
                .read_exact(&mut request[index..index + 1])
                .await
                .unwrap();
            if request[index] == b'\n' {
                let trimmed_token = b"\"token\":\"TOKEN-ZEROIZE-CANARY-cc21b7\"";
                assert!(
                    request[..index]
                        .windows(trimmed_token.len())
                        .any(|w| w == trimmed_token)
                );
                break;
            }
        }
        // Valid UTF-8 but invalid JSON: the client must wipe its partial read.
        stream
            .write_all(b"{TOKEN-ZEROIZE-CANARY-cc21b7\n")
            .await
            .unwrap();
    });
    assert!(
        client
            .request(prepare(std::str::from_utf8(ENCODED_CANARY).unwrap()))
            .await
            .is_err()
    );
    peer.await.unwrap();
    // Exercise an invalid UTF-8 capability file and request drop before encode.
    token.as_file_mut().set_len(0).unwrap();
    std::fs::write(token.path(), b"TOKEN-ZEROIZE-CANARY-cc21b7\xff").unwrap();
    assert!(
        client
            .request(prepare(std::str::from_utf8(ENCODED_CANARY).unwrap()))
            .await
            .is_err()
    );
}
