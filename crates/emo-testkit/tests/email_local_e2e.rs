//! Offline email E2E over loopback TLS using an ephemeral, in-memory CA.
//!
//! This is a seam-level integration test, not a hosted CI proof by itself: it
//! drives the real rustls IMAP/SMTP client code, the real daemon IPC, and the
//! real `emo` CLI against a minimal protocol fixture on `127.0.0.1`. The
//! container/network isolation and hosted evidence notes live in
//! `docs/testing/email-local-e2e.md`.
//!
//! Message plaintext stays in process memory or in fixture memory. Only
//! hashes, counts, and non-secret references are printed.

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use emo_channel_email::EmailChannel;
use emo_channel_email::config::{EmailAccount, EmailConfig};
use emo_channel_email::transport::{
    AuthCredentials, Endpoint, ImapConnector, SmtpConnector, StaticOAuthTokenProvider,
    TlsImapConnector, TlsSmtpConnector,
};
use emo_core::{Channel, SecretBytes};
use emo_daemon::{
    Command, EmoPaths, IpcClient, ResponseBody, ServerConfig as DaemonServerConfig, start,
};
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, KeyUsagePurpose};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::TcpListener;
use tokio::process::Child;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::PrivateKeyDer;
use tokio_rustls::rustls::{RootCertStore, ServerConfig};
use walkdir::WalkDir;

const HOST: &str = "localhost";
const IMAP_PORT: u16 = 993;
const SMTP_PORT: u16 = 465;
const ACCOUNT_ID: &str = "local_e2e";
const OWNER: &str = "owner@example.test";
const PEER: &str = "peer@example.test";
const UIDVALIDITY: u64 = 42;
const UID: u64 = 1;

fn evidence(fields: &[(&str, String)]) {
    let mut line = String::new();
    for (key, value) in fields {
        line.push(' ');
        line.push_str(key);
        line.push('=');
        line.push_str(value);
    }
    println!("[email-local-e2e]{line}");
}

fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{}-{nanos}", std::process::id())
}

fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

struct Identity {
    roots: RootCertStore,
    acceptor: TlsAcceptor,
}

/// Mirrors the in-memory CA and leaf generation already used by the email
/// crate's own transport tests. Keys and certificates never touch disk.
fn identity(subject_alt_name: &str) -> Identity {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let mut names = ca_params.distinguished_name.clone();
    names.push(rcgen::DnType::CommonName, "emo loopback test CA");
    ca_params.distinguished_name = names;
    let ca = ca_params.self_signed(&ca_key).unwrap();

    let server_key = KeyPair::generate().unwrap();
    let mut server_params = CertificateParams::new(vec![subject_alt_name.to_owned()]).unwrap();
    let mut names = server_params.distinguished_name.clone();
    names.push(rcgen::DnType::CommonName, subject_alt_name);
    server_params.distinguished_name = names;
    let server = server_params.signed_by(&server_key, &ca, &ca_key).unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![server.der().clone()],
            PrivateKeyDer::try_from(server_key.serialize_der()).unwrap(),
        )
        .unwrap();
    Identity {
        roots,
        acceptor: TlsAcceptor::from(Arc::new(config)),
    }
}

fn endpoint(port: u16) -> Endpoint {
    Endpoint {
        host: HOST.to_owned(),
        port,
        implicit_tls: true,
    }
}

async fn bind(port: u16) -> TcpListener {
    TcpListener::bind(("127.0.0.1", port)).await.unwrap()
}

async fn send<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) {
    let owned = bytes.to_vec();
    writer.write_all(&owned).await.unwrap();
    writer.flush().await.unwrap();
}

async fn next_line<R: AsyncBufRead + Unpin>(reader: &mut R, line: &mut Vec<u8>) -> Option<String> {
    line.clear();
    if reader.read_until(b'\n', line).await.ok()? == 0 {
        return None;
    }
    Some(
        String::from_utf8_lossy(line)
            .trim_end_matches(['\r', '\n'])
            .to_owned(),
    )
}

async fn serve_imap(listener: TcpListener, acceptor: TlsAcceptor, raw_message: SecretBytes) {
    loop {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(stream) = acceptor.accept(tcp).await else {
            continue;
        };
        tokio::spawn(serve_imap_session(stream, raw_message.clone()));
    }
}

async fn serve_imap_session<S>(stream: S, raw_message: SecretBytes)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut writer = writer;
    let mut line = Vec::new();
    send(&mut writer, b"* OK loopback IMAP ready\r\n").await;
    loop {
        let Some(text) = next_line(&mut reader, &mut line).await else {
            return;
        };
        let Some((tag, command)) = text.split_once(' ') else {
            continue;
        };
        let upper = command.to_ascii_uppercase();
        if upper.starts_with("CAPABILITY") {
            send(&mut writer, b"* CAPABILITY IMAP4rev1\r\n").await;
            send(
                &mut writer,
                format!("{tag} OK capability complete\r\n").as_bytes(),
            )
            .await;
        } else if upper.starts_with("LOGIN ") || upper.starts_with("AUTHENTICATE ") {
            send(
                &mut writer,
                format!("{tag} OK authenticated\r\n").as_bytes(),
            )
            .await;
        } else if upper.starts_with("SELECT ") {
            send(&mut writer, b"* 1 EXISTS\r\n").await;
            send(&mut writer, b"* OK [UIDNEXT 2]\r\n").await;
            send(
                &mut writer,
                format!("{tag} OK [UIDVALIDITY {UIDVALIDITY}] selected\r\n").as_bytes(),
            )
            .await;
        } else if upper.starts_with("UID SEARCH ") {
            send(&mut writer, b"* SEARCH 1\r\n").await;
            send(
                &mut writer,
                format!("{tag} OK search complete\r\n").as_bytes(),
            )
            .await;
        } else if upper.starts_with("UID FETCH ") {
            let bytes = raw_message.as_bytes();
            send(
                &mut writer,
                format!("* 1 FETCH (UID {UID} BODY[] {{{}}}\r\n", bytes.len()).as_bytes(),
            )
            .await;
            writer.write_all(bytes).await.unwrap();
            send(&mut writer, b")\r\n").await;
            send(
                &mut writer,
                format!("{tag} OK fetch complete\r\n").as_bytes(),
            )
            .await;
        } else if upper.starts_with("LOGOUT") {
            send(&mut writer, b"* BYE logout\r\n").await;
            send(&mut writer, format!("{tag} OK logout\r\n").as_bytes()).await;
            return;
        } else {
            send(
                &mut writer,
                format!("{tag} BAD unsupported command\r\n").as_bytes(),
            )
            .await;
        }
    }
}

#[derive(Clone, Default)]
struct SmtpSubmission {
    envelope_sender: String,
    recipients: Vec<String>,
    message: SecretBytes,
}

#[derive(Clone, Default)]
struct SmtpState {
    submissions: Arc<Mutex<Vec<SmtpSubmission>>>,
}

async fn serve_smtp(listener: TcpListener, acceptor: TlsAcceptor, state: SmtpState) {
    loop {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(stream) = acceptor.accept(tcp).await else {
            continue;
        };
        tokio::spawn(serve_smtp_session(stream, state.clone()));
    }
}

async fn serve_smtp_session<S>(stream: S, state: SmtpState)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut writer = writer;
    let mut line = Vec::new();
    send(&mut writer, b"220 loopback SMTP ready\r\n").await;

    let Some(ehlo) = next_line(&mut reader, &mut line).await else {
        return;
    };
    if !ehlo.eq_ignore_ascii_case("EHLO localhost") {
        send(&mut writer, b"500 unexpected EHLO\r\n").await;
        return;
    }
    send(&mut writer, b"250-loopback SMTP\r\n").await;
    send(&mut writer, b"250-AUTH PLAIN\r\n").await;
    send(&mut writer, b"250 8BITMIME\r\n").await;

    let Some(auth) = next_line(&mut reader, &mut line).await else {
        return;
    };
    if !auth.starts_with("AUTH PLAIN ") {
        send(&mut writer, b"500 unsupported auth\r\n").await;
        return;
    }
    send(&mut writer, b"235 authenticated\r\n").await;

    let Some(from) = next_line(&mut reader, &mut line).await else {
        return;
    };
    let Some(envelope_sender) = from
        .strip_prefix("MAIL FROM:<")
        .and_then(|value| value.strip_suffix('>'))
    else {
        send(&mut writer, b"500 invalid sender\r\n").await;
        return;
    };
    let envelope_sender = envelope_sender.to_owned();
    send(&mut writer, b"250 sender accepted\r\n").await;

    let mut recipients = Vec::new();
    loop {
        let Some(rcpt) = next_line(&mut reader, &mut line).await else {
            return;
        };
        if rcpt.eq_ignore_ascii_case("DATA") {
            break;
        }
        let Some(recipient) = rcpt
            .strip_prefix("RCPT TO:<")
            .and_then(|value| value.strip_suffix('>'))
        else {
            send(&mut writer, b"500 invalid recipient\r\n").await;
            return;
        };
        recipients.push(recipient.to_owned());
        send(&mut writer, b"250 recipient accepted\r\n").await;
    }
    send(&mut writer, b"354 send data\r\n").await;

    let mut message = Vec::new();
    loop {
        let Some(data_line) = next_line(&mut reader, &mut line).await else {
            return;
        };
        if data_line == "." {
            break;
        }
        let data_line = data_line.strip_prefix('.').unwrap_or(&data_line);
        message.extend_from_slice(data_line.as_bytes());
        message.extend_from_slice(b"\r\n");
    }
    state.submissions.lock().unwrap().push(SmtpSubmission {
        envelope_sender,
        recipients,
        message: SecretBytes::from_text(
            String::from_utf8(message).expect("fixture SMTP data must be UTF-8"),
        ),
    });
    send(&mut writer, b"250 queued\r\n").await;
    if let Some(quit) = next_line(&mut reader, &mut line).await
        && quit.eq_ignore_ascii_case("QUIT")
    {
        send(&mut writer, b"221 bye\r\n").await;
    }
}

async fn rejected_handshake(port: u16, acceptor: TlsAcceptor) -> tokio::task::JoinHandle<()> {
    let listener = bind(port).await;
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        assert!(acceptor.accept(tcp).await.is_err());
    })
}

fn account(imap: Endpoint, smtp: Endpoint) -> EmailAccount {
    EmailAccount {
        account_id: ACCOUNT_ID.to_owned(),
        imap,
        smtp,
        credentials: AuthCredentials::AppPassword(SecretBytes::from_text("fixture-app-password")),
        from: OWNER.to_owned(),
        watched_folders: vec!["INBOX".to_owned()],
        default_identity: true,
        external_recipients: [PEER.to_owned()].into_iter().collect(),
    }
}

struct Cli {
    child: Child,
}

/// Resolve the CLI the same way the offline verification harness does: an
/// explicit `EMO_BIN` override, otherwise a sibling of this test binary, then
/// the current directory used by the workspace build.
fn emo_binary() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("EMO_BIN") {
        return std::path::PathBuf::from(path);
    }
    let current = std::env::current_exe().unwrap();
    let suffix = std::env::consts::EXE_SUFFIX;
    for parent in current.ancestors().take(4) {
        for candidate in [
            parent.join(format!("emo{suffix}")),
            parent.join(format!("target/debug/emo{suffix}")),
            parent.join(format!("target/release/emo{suffix}")),
        ] {
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    std::path::PathBuf::from(format!("emo{suffix}"))
}

impl Cli {
    async fn recv(home: &std::path::Path, conversation: &str) -> Self {
        let child = tokio::process::Command::new(emo_binary())
            .arg("--home")
            .arg(home)
            .args([
                "recv",
                "--conversation",
                conversation,
                "--json",
                "--wait",
                "--timeout",
                "5",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self { child }
    }

    async fn send(home: &std::path::Path, header: &str, body: &str) -> std::process::Output {
        let mut child = tokio::process::Command::new(emo_binary())
            .arg("--home")
            .arg(home)
            .args(["send", "--channel", "email"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(header.as_bytes()).await.unwrap();
        stdin.write_all(b"\n").await.unwrap();
        stdin.write_all(body.as_bytes()).await.unwrap();
        drop(stdin);
        child.wait_with_output().await.unwrap()
    }

    async fn finish(self) -> std::process::Output {
        self.child.wait_with_output().await.unwrap()
    }
}

fn scan_for_markers(root: &std::path::Path, markers: &[String]) -> (usize, usize, String) {
    let mut files = 0;
    let mut hits = Vec::new();
    let encoded: Vec<String> = markers
        .iter()
        .map(|marker| base64::engine::general_purpose::STANDARD.encode(marker))
        .collect();
    for entry in WalkDir::new(root) {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        files += 1;
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        let found = markers
            .iter()
            .any(|marker| bytes.windows(marker.len()).any(|w| w == marker.as_bytes()))
            || encoded
                .iter()
                .any(|value| bytes.windows(value.len()).any(|w| w == value.as_bytes()));
        if found {
            hits.push(entry.path().to_string_lossy().into_owned());
        }
    }
    hits.sort();
    hits.dedup();
    (files, hits.len(), hits.join(","))
}

#[tokio::test(flavor = "multi_thread")]
async fn email_loopback_tls_recv_send_and_no_persistence() {
    let tag = nonce();
    let inbound_marker = format!("EMO-E2E-IN-{tag}");
    let outbound_marker = format!("EMO-E2E-OUT-{tag}");
    let raw_message = format!(
        "From: {PEER}\r\nTo: {OWNER}\r\nSubject: loopback fixture\r\nMessage-ID: <fixture-message-id@example.test>\r\n\r\n{inbound_marker}\r\n"
    );

    // Negative controls: a different in-memory CA and a certificate with a
    // different DNS SAN must both be rejected by the real client verifier.
    let wrong_ca = identity(HOST);
    let server = rejected_handshake(IMAP_PORT, wrong_ca.acceptor.clone()).await;
    let wrong_client = TlsImapConnector::with_oauth_and_roots(
        OWNER,
        Arc::new(StaticOAuthTokenProvider),
        identity(HOST).roots,
    );
    assert!(
        wrong_client.connect(&endpoint(IMAP_PORT)).await.is_err(),
        "a different test CA must be rejected"
    );
    server.await.unwrap();

    let mismatched = identity("other.example.test");
    let server = rejected_handshake(SMTP_PORT, mismatched.acceptor.clone()).await;
    let mismatch_client = TlsSmtpConnector::with_oauth_and_roots(
        OWNER,
        Arc::new(StaticOAuthTokenProvider),
        mismatched.roots,
    );
    assert!(
        mismatch_client.connect(&endpoint(SMTP_PORT)).await.is_err(),
        "a hostname-mismatched test certificate must be rejected"
    );
    server.await.unwrap();
    evidence(&[
        (
            "controls",
            "wrong-ca=rejected;hostname-mismatch=rejected".to_owned(),
        ),
        (
            "tls",
            "rustls-full-chain-and-hostname-verification".to_owned(),
        ),
        ("host", HOST.to_owned()),
    ]);

    let trusted = identity(HOST);
    let roots = trusted.roots.clone();
    let smtp_state = SmtpState::default();
    tokio::spawn(serve_imap(
        bind(IMAP_PORT).await,
        trusted.acceptor.clone(),
        SecretBytes::from_text(raw_message),
    ));
    tokio::spawn(serve_smtp(
        bind(SMTP_PORT).await,
        trusted.acceptor,
        smtp_state.clone(),
    ));

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("emo-home");
    let paths = EmoPaths::from_home(&root);
    let channel = EmailChannel::with_transports(
        EmailConfig {
            accounts: vec![account(endpoint(IMAP_PORT), endpoint(SMTP_PORT))],
            ..EmailConfig::default()
        },
        Arc::new(TlsImapConnector::with_oauth_and_roots(
            OWNER,
            Arc::new(StaticOAuthTokenProvider),
            roots.clone(),
        )),
        Arc::new(TlsSmtpConnector::with_oauth_and_roots(
            OWNER,
            Arc::new(StaticOAuthTokenProvider),
            roots,
        )),
        Duration::from_millis(100),
    )
    .unwrap();
    let daemon = start(
        paths.clone(),
        DaemonServerConfig::default(),
        vec![channel.clone() as Arc<dyn Channel>],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);

    let mut conversation = None;
    for _ in 0..100 {
        let ResponseBody::Messages { messages, .. } = client
            .request(Command::ReadMessages {
                conversation_id: None,
                after: None,
                limit: Some(10),
            })
            .await
            .unwrap()
        else {
            panic!("expected messages response");
        };
        if let Some(message) = messages.first() {
            conversation = Some(message.envelope.conversation_id.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let conversation = conversation.expect("inbound marker did not reach the daemon ring");
    let recv = Cli::recv(&root, &conversation).await;
    let recv_output = recv.finish().await;
    assert!(recv_output.status.success());
    let recv_json: Value = serde_json::from_slice(&recv_output.stdout).unwrap();
    assert!(recv_json.to_string().contains(&inbound_marker));
    evidence(&[
        ("inbound", "cli-recv-json-marker=verified".to_owned()),
        ("conversation", conversation),
        ("marker_sha256", digest(&inbound_marker)),
        ("body_bytes", "in-memory-only".to_owned()),
    ]);

    let header = json!({
        "from": OWNER,
        "to": [PEER],
        "subject": format!("outbound {tag}")
    })
    .to_string();
    let prepared = Cli::send(&root, &header, &outbound_marker).await;
    assert!(prepared.status.success());
    let prepared_json: Value = serde_json::from_slice(&prepared.stdout).unwrap();
    let draft = prepared_json["prepared"]["conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(draft.starts_with("email:draft:"));

    let delivery = json!({ "draft": draft }).to_string();
    let denied = Cli::send(&root, &delivery, &outbound_marker).await;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("human_approval_unavailable"));
    assert_eq!(smtp_state.submissions.lock().unwrap().len(), 0);
    evidence(&[
        ("approval", "production-ipc-denied".to_owned()),
        ("smtp_submissions_before", "0".to_owned()),
    ]);

    // Test-only simulation. This is NOT human approval and is unreachable
    // through production IPC, CLI, MCP, or the daemon binary.
    channel.approve_email_for_test(&draft).await.unwrap();
    evidence(&[
        ("approval", "test-hook-simulated-not-human".to_owned()),
        ("draft", "server-issued".to_owned()),
    ]);
    let sent = Cli::send(&root, &delivery, &outbound_marker).await;
    assert!(
        sent.status.success(),
        "{}",
        String::from_utf8_lossy(&sent.stderr)
    );
    let submissions = smtp_state.submissions.lock().unwrap().clone();
    assert_eq!(submissions.len(), 1);
    let submission = &submissions[0];
    assert_eq!(submission.envelope_sender, OWNER);
    assert_eq!(submission.recipients, vec![PEER]);
    let wire = String::from_utf8(submission.message.as_bytes().to_vec()).unwrap();
    assert!(wire.contains(&outbound_marker));
    assert!(wire.contains(&format!("To: {PEER}")));
    evidence(&[
        ("smtp_submissions_after", "1".to_owned()),
        ("envelope", "owner-to-peer-verified".to_owned()),
        ("outbound_marker_sha256", digest(&outbound_marker)),
    ]);

    let replay = Cli::send(&root, &delivery, &outbound_marker).await;
    assert!(!replay.status.success());
    assert_eq!(smtp_state.submissions.lock().unwrap().len(), 1);

    let markers = vec![inbound_marker.clone(), outbound_marker.clone()];
    let (files, hits, hit_paths) = scan_for_markers(&root, &markers);
    assert_eq!(hits, 0, "message marker persisted in {hit_paths}");
    assert!(files >= 2, "expected facts.db and runtime state to exist");
    assert!(paths.database().is_file());
    assert!(paths.token().is_file());
    evidence(&[
        (
            "scan_scope",
            "temporary-EMO_HOME-all-regular-files".to_owned(),
        ),
        ("files_scanned", files.to_string()),
        ("plaintext_hits", "0".to_owned()),
        ("encoded_hits", "0".to_owned()),
        ("facts_db", "metadata-only".to_owned()),
    ]);

    daemon.shutdown().await.unwrap();
}
