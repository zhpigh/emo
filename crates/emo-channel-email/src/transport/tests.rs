//! Offline protocol tests and loopback-only TLS connector tests. Certificates
//! and account values are generated fixtures, never real credentials.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use emo_core::SecretBytes;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, KeyUsagePurpose};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::PrivateKeyDer;

use super::imap::{
    parse_fetch_literal, parse_fetch_uid, parse_uid_search, parse_uidnext, parse_uidvalidity, quote,
};
use super::oauth::{
    EnvOAuthTokenProvider, OAuthTokenProvider, StaticOAuthTokenProvider, validate_imap_username,
    validate_smtp_username,
};
use super::smtp::{dot_stuff, has_bcc_header, parse_capabilities};
use super::wire::{self, ImapResponse, ImapStatus, Part, SmtpResponse};
use crate::transport::ImapSession;
use crate::transport::{AuthCredentials, Endpoint, TlsImapConnector, TlsSmtpConnector};

static TLS_TEST_LOCK: Mutex<()> = Mutex::const_new(());

fn endpoint(host: &str, port: u16) -> Endpoint {
    Endpoint {
        host: host.to_owned(),
        port,
        implicit_tls: true,
    }
}

async fn line<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(10), wire::read_line(reader))
        .await
        .unwrap()
        .unwrap()
        .to_vec()
}

async fn write_line<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, value: &[u8]) {
    tokio::time::timeout(Duration::from_secs(5), wire::write_line(writer, value))
        .await
        .unwrap()
        .unwrap();
}

macro_rules! expect {
    ($reader:expr, $expected:expr $(,)?) => {{
        let caller = std::panic::Location::caller();
        let actual = tokio::time::timeout(Duration::from_secs(5), line($reader))
            .await
            .unwrap_or_else(|_| panic!("fixture timeout at {}:{}", caller.file(), caller.line()));
        assert_eq!(actual, $expected);
    }};
}

struct Identity {
    roots: rustls::RootCertStore,
    acceptor: TlsAcceptor,
}

fn identity(subject_alt_name: &str) -> Identity {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let mut names = ca_params.distinguished_name.clone();
    names.push(rcgen::DnType::CommonName, "emo offline test CA");
    ca_params.distinguished_name = names;
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let server_key = KeyPair::generate().unwrap();
    let mut server_params = CertificateParams::new(vec![subject_alt_name.to_owned()]).unwrap();
    let mut names = server_params.distinguished_name.clone();
    names.push(rcgen::DnType::CommonName, subject_alt_name);
    server_params.distinguished_name = names;
    let server = server_params.signed_by(&server_key, &ca, &ca_key).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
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

async fn imap_server(
    listener: TcpListener,
    identity: Identity,
) -> (Arc<Notify>, tokio::task::JoinHandle<()>) {
    let started = Arc::new(Notify::new());
    let server_started = Arc::clone(&started);
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let stream = identity.acceptor.accept(tcp).await.unwrap();
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = BufReader::new(reader);
        write_line(&mut writer, b"* OK offline IMAP ready").await;
        expect!(&mut reader, b"A2 CAPABILITY");
        write_line(&mut writer, b"* CAPABILITY IMAP4rev1 IDLE").await;
        write_line(&mut writer, b"A2 OK capability complete").await;
        expect!(
            &mut reader,
            b"A3 LOGIN \"owner@example.test\" \"app-secret\"",
        );
        write_line(&mut writer, b"A3 OK authenticated").await;
        for tag in ["A4", "A5"] {
            expect!(&mut reader, format!("{tag} SELECT \"INBOX\"").as_bytes());
            write_line(&mut writer, b"* 2 EXISTS").await;
            write_line(&mut writer, b"* OK [UIDNEXT 8]").await;
            write_line(
                &mut writer,
                format!("{tag} OK [UIDVALIDITY 42] selected").as_bytes(),
            )
            .await;
        }
        expect!(&mut reader, b"A6 UID SEARCH UID 1:7");
        write_line(&mut writer, b"* SEARCH 7").await;
        write_line(&mut writer, b"A6 OK search complete").await;
        expect!(&mut reader, b"A7 UID FETCH 7 (UID BODY.PEEK[])");
        let mime = b"From: sender@example.test\r\nTo: owner@example.test\r\nSubject: fixture\r\n\r\nhello\r\n";
        write_line(
            &mut writer,
            format!("* 5 FETCH (UID 7 BODY[] {{{}}}", mime.len()).as_bytes(),
        )
        .await;
        writer.write_all(mime).await.unwrap();
        write_line(&mut writer, b")").await;
        write_line(&mut writer, b"A7 OK fetch complete").await;
        let select = line(&mut reader).await;
        let (select_tag, select_command) =
            select.split_at(select.iter().position(|byte| *byte == b' ').unwrap());
        assert_eq!(select_command, b" SELECT \"INBOX\"");
        let select_tag = String::from_utf8(select_tag.to_vec()).unwrap();
        write_line(&mut writer, b"* 2 EXISTS").await;
        write_line(&mut writer, b"* OK [UIDNEXT 8]").await;
        write_line(
            &mut writer,
            format!("{select_tag} OK [UIDVALIDITY 42] selected").as_bytes(),
        )
        .await;
        let idle = line(&mut reader).await;
        let (idle_tag, idle_command) =
            idle.split_at(idle.iter().position(|byte| *byte == b' ').unwrap());
        assert_eq!(idle_command, b" IDLE");
        let idle_tag = String::from_utf8(idle_tag.to_vec()).unwrap();
        write_line(&mut writer, b"+ idling").await;
        server_started.notify_one();
        expect!(&mut reader, b"DONE");
        write_line(&mut writer, b"* 1 EXISTS").await;
        write_line(
            &mut writer,
            format!("{idle_tag} OK idle complete").as_bytes(),
        )
        .await;
        let logout = line(&mut reader).await;
        let (logout_tag, logout_command) =
            logout.split_at(logout.iter().position(|byte| *byte == b' ').unwrap());
        assert_eq!(logout_command, b" LOGOUT");
        let logout_tag = String::from_utf8(logout_tag.to_vec()).unwrap();
        write_line(&mut writer, b"* BYE logging out").await;
        write_line(&mut writer, format!("{logout_tag} OK logout").as_bytes()).await;
    });
    (started, server)
}

#[tokio::test]
async fn tls_imap_authenticates_selects_polls_and_cancels_idle() {
    let _guard = TLS_TEST_LOCK.lock().await;
    let tls_identity = identity("localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (started, mut server) = imap_server(
        listener,
        Identity {
            roots: tls_identity.roots.clone(),
            acceptor: tls_identity.acceptor,
        },
    )
    .await;
    let connector = TlsImapConnector::with_oauth_and_roots(
        "owner@example.test",
        Arc::new(StaticOAuthTokenProvider),
        tls_identity.roots,
    );
    let mut session = connector
        .connect_test(&endpoint("localhost", port))
        .await
        .unwrap();
    session
        .authenticate(&AuthCredentials::AppPassword(SecretBytes::from_text(
            "app-secret",
        )))
        .await
        .unwrap();
    assert_eq!(session.select("INBOX").await.unwrap(), Some(42));
    let poll = session.poll_new("INBOX", 0).await.unwrap();
    assert_eq!(poll.uidvalidity, 42);
    assert!(poll.idle_supported);
    assert_eq!(poll.search_cursor, 7);
    assert!(!poll.backlog_remaining);
    assert_eq!(poll.envelopes.len(), 1);
    assert_eq!(poll.envelopes[0].uid, 7);
    assert_eq!(
        poll.envelopes[0].raw.as_bytes(),
        b"From: sender@example.test\r\nTo: owner@example.test\r\nSubject: fixture\r\n\r\nhello\r\n"
    );
    let control = session.idle_control().unwrap();
    {
        let idle = session.idle("INBOX", Duration::from_secs(2));
        tokio::pin!(idle);
        tokio::select! {
            _ = started.notified() => {}
            result = &mut idle => panic!("IMAP IDLE ended before continuation: {result:?}"),
            result = &mut server => panic!("IMAP fixture ended before IDLE: {result:?}"),
        }
        control.cancel().await.unwrap();
        assert!(
            !tokio::time::timeout(Duration::from_secs(5), &mut idle)
                .await
                .unwrap()
                .unwrap()
        );
    }
    // Cancellation consumed DONE and the tagged result, so LOGOUT stays aligned.
    session.logout().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

async fn bounded_imap_server(
    listener: TcpListener,
    identity: Identity,
    snapshot_upper: u32,
    existing: Vec<u32>,
    omitted_fetch: Option<u32>,
    rejected_fetch: Option<u32>,
    oversized_search: bool,
    expected_searches: usize,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let stream = identity.acceptor.accept(tcp).await.unwrap();
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = BufReader::new(reader);
        write_line(&mut writer, b"* OK offline IMAP ready").await;
        expect!(&mut reader, b"A2 CAPABILITY");
        write_line(&mut writer, b"* CAPABILITY IMAP4rev1").await;
        write_line(&mut writer, b"A2 OK capability complete").await;
        expect!(
            &mut reader,
            b"A3 LOGIN \"owner@example.test\" \"app-secret\"",
        );
        write_line(&mut writer, b"A3 OK authenticated").await;

        let mut search_count = 0;
        loop {
            let command = line(&mut reader).await;
            let command_text = String::from_utf8(command.clone()).unwrap();
            let mut tokens = command_text.split_whitespace();
            let tag = tokens.next().unwrap().to_owned();
            let verb = tokens.next().unwrap_or_default();
            match verb {
                "SELECT" => {
                    write_line(&mut writer, b"* 0 EXISTS").await;
                    write_line(
                        &mut writer,
                        format!("* OK [UIDNEXT {}]", snapshot_upper.saturating_add(1)).as_bytes(),
                    )
                    .await;
                    write_line(
                        &mut writer,
                        format!("{tag} OK [UIDVALIDITY 42] selected").as_bytes(),
                    )
                    .await;
                }
                "UID" if command_text.contains(" SEARCH UID ") => {
                    assert_eq!(tokens.next(), Some("SEARCH"));
                    assert_eq!(tokens.next(), Some("UID"));
                    let range = tokens.next().unwrap();
                    let (start, end) = range.split_once(':').unwrap();
                    let start = start
                        .parse::<u32>()
                        .unwrap_or_else(|error| panic!("bad start token {start:?}: {error}"));
                    let end = end
                        .parse::<u32>()
                        .unwrap_or_else(|error| panic!("bad end token {end:?}: {error}"));
                    assert_eq!(start, search_count as u32 * 256 + 1);
                    assert_eq!(end, start.saturating_add(255).min(snapshot_upper));
                    search_count += 1;
                    if oversized_search {
                        let mut oversized = b"* SEARCH ".to_vec();
                        oversized.extend(std::iter::repeat_n(b'1', wire::MAX_LINE_BYTES));
                        oversized.extend_from_slice(b"\r\n");
                        writer.write_all(&oversized).await.unwrap();
                        return;
                    }
                    let mut result = b"* SEARCH".to_vec();
                    for uid in existing
                        .iter()
                        .copied()
                        .filter(|uid| *uid >= start && *uid <= end)
                    {
                        result.extend_from_slice(format!(" {uid}").as_bytes());
                    }
                    write_line(&mut writer, &result).await;
                    write_line(&mut writer, format!("{tag} OK search complete").as_bytes()).await;
                }
                "UID" if command_text.contains(" FETCH ") => {
                    assert_eq!(tokens.next(), Some("FETCH"));
                    let uid = tokens.next().unwrap().parse::<u32>().unwrap();
                    if rejected_fetch == Some(uid) {
                        write_line(&mut writer, format!("{tag} NO fetch rejected").as_bytes())
                            .await;
                        continue;
                    }
                    if omitted_fetch == Some(uid) {
                        write_line(&mut writer, b"* 0 EXISTS").await;
                    } else {
                        write_line(
                            &mut writer,
                            format!("* 1 FETCH (UID {uid} BODY[] {{0}}").as_bytes(),
                        )
                        .await;
                        write_line(&mut writer, b")").await;
                    }
                    write_line(&mut writer, format!("{tag} OK fetch complete").as_bytes()).await;
                }
                "LOGOUT" => {
                    write_line(&mut writer, b"* BYE logging out").await;
                    write_line(&mut writer, format!("{tag} OK logout").as_bytes()).await;
                    assert_eq!(search_count, expected_searches);
                    return;
                }
                _ => panic!("unexpected IMAP command: {command_text}"),
            }
        }
    })
}

async fn authenticated_test_session(
    port: u16,
    roots: rustls::RootCertStore,
) -> Box<dyn ImapSession> {
    let connector = TlsImapConnector::with_oauth_and_roots(
        "owner@example.test",
        Arc::new(StaticOAuthTokenProvider),
        roots,
    );
    let mut session = connector
        .connect_test(&endpoint("localhost", port))
        .await
        .unwrap();
    session
        .authenticate(&AuthCredentials::AppPassword(SecretBytes::from_text(
            "app-secret",
        )))
        .await
        .unwrap();
    session
}

#[tokio::test]
async fn tls_imap_drains_bounded_pages_and_advances_sparse_windows() {
    let _guard = TLS_TEST_LOCK.lock().await;
    let tls_identity = identity("localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = bounded_imap_server(
        listener,
        Identity {
            roots: tls_identity.roots.clone(),
            acceptor: tls_identity.acceptor,
        },
        400,
        (1..=400).collect(),
        None,
        None,
        false,
        2,
    )
    .await;
    let mut session = authenticated_test_session(port, tls_identity.roots).await;
    let first = session.poll_new("INBOX", 0).await.unwrap();
    assert_eq!(first.envelopes.len(), 256);
    assert_eq!(first.search_cursor, 256);
    assert!(first.backlog_remaining);
    let second = session
        .poll_new("INBOX", first.search_cursor)
        .await
        .unwrap();
    assert_eq!(second.envelopes.len(), 144);
    assert_eq!(second.search_cursor, 400);
    assert!(!second.backlog_remaining);
    session.logout().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();

    let tls_identity = identity("localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = bounded_imap_server(
        listener,
        Identity {
            roots: tls_identity.roots.clone(),
            acceptor: tls_identity.acceptor,
        },
        1000,
        vec![900],
        None,
        None,
        false,
        4,
    )
    .await;
    let mut session = authenticated_test_session(port, tls_identity.roots).await;
    let mut cursor = 0;
    for expected_cursor in [256, 512, 768] {
        let poll = session.poll_new("INBOX", cursor).await.unwrap();
        assert!(poll.envelopes.is_empty());
        assert_eq!(poll.search_cursor, expected_cursor);
        assert!(poll.backlog_remaining);
        cursor = poll.search_cursor;
    }
    let poll = session.poll_new("INBOX", cursor).await.unwrap();
    assert_eq!(poll.envelopes.len(), 1);
    assert_eq!(poll.envelopes[0].uid, 900);
    assert_eq!(poll.search_cursor, 1000);
    assert!(!poll.backlog_remaining);
    session.logout().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn tls_imap_quarantines_deterministic_fetch_rejection_and_continues() {
    let _guard = TLS_TEST_LOCK.lock().await;
    let tls_identity = identity("localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = bounded_imap_server(
        listener,
        Identity {
            roots: tls_identity.roots.clone(),
            acceptor: tls_identity.acceptor,
        },
        7,
        vec![2, 7],
        None,
        Some(2),
        false,
        1,
    )
    .await;
    let mut session = authenticated_test_session(port, tls_identity.roots).await;
    let poll = session.poll_new("INBOX", 0).await.unwrap();
    assert_eq!(poll.failed_uids, [2]);
    assert_eq!(poll.envelopes.len(), 1);
    assert_eq!(poll.envelopes[0].uid, 7);
    assert_eq!(poll.search_cursor, 7);
    assert!(!poll.backlog_remaining);
    session.logout().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn tls_imap_fails_closed_on_missing_fetch_and_rejects_oversized_search() {
    let _guard = TLS_TEST_LOCK.lock().await;
    let tls_identity = identity("localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = bounded_imap_server(
        listener,
        Identity {
            roots: tls_identity.roots.clone(),
            acceptor: tls_identity.acceptor,
        },
        7,
        vec![7],
        Some(7),
        None,
        false,
        1,
    )
    .await;
    let mut session = authenticated_test_session(port, tls_identity.roots).await;
    assert!(session.poll_new("INBOX", 0).await.is_err());
    session.logout().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();

    let tls_identity = identity("localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = bounded_imap_server(
        listener,
        Identity {
            roots: tls_identity.roots.clone(),
            acceptor: tls_identity.acceptor,
        },
        1,
        vec![1],
        None,
        None,
        true,
        1,
    )
    .await;
    let mut session = authenticated_test_session(port, tls_identity.roots).await;
    assert!(session.poll_new("INBOX", 0).await.is_err());
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn tls_imap_deduplicates_search_uids_and_handles_max_uid_cursor() {
    let _guard = TLS_TEST_LOCK.lock().await;
    let tls_identity = identity("localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = bounded_imap_server(
        listener,
        Identity {
            roots: tls_identity.roots.clone(),
            acceptor: tls_identity.acceptor,
        },
        7,
        vec![2, 7, 7],
        None,
        None,
        false,
        1,
    )
    .await;
    let mut session = authenticated_test_session(port, tls_identity.roots).await;
    let poll = session.poll_new("INBOX", 0).await.unwrap();
    assert_eq!(
        poll.envelopes
            .iter()
            .map(|item| item.uid)
            .collect::<Vec<_>>(),
        [2, 7]
    );
    assert_eq!(poll.search_cursor, 7);
    assert!(!poll.backlog_remaining);
    session.logout().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();

    let tls_identity = identity("localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = bounded_imap_server(
        listener,
        Identity {
            roots: tls_identity.roots.clone(),
            acceptor: tls_identity.acceptor,
        },
        u32::MAX - 1,
        Vec::new(),
        None,
        None,
        false,
        0,
    )
    .await;
    let mut session = authenticated_test_session(port, tls_identity.roots).await;
    let poll = session.poll_new("INBOX", u32::MAX as u64).await.unwrap();
    assert!(poll.envelopes.is_empty());
    assert_eq!(poll.search_cursor, u32::MAX as u64);
    assert!(!poll.backlog_remaining);
    session.logout().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
}

async fn smtp_server(listener: TcpListener, identity: Identity) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let stream = identity.acceptor.accept(tcp).await.unwrap();
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = BufReader::new(reader);
        write_line(&mut writer, b"220 offline SMTP ready").await;
        expect!(&mut reader, b"EHLO localhost");
        write_line(&mut writer, b"250-offline SMTP").await;
        write_line(&mut writer, b"250-AUTH PLAIN XOAUTH2").await;
        write_line(&mut writer, b"250 8BITMIME").await;
        let auth = line(&mut reader).await;
        assert!(auth.starts_with(b"AUTH PLAIN "));
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&auth[11..])
            .unwrap();
        assert_eq!(decoded, b"\0owner@example.test\0app-secret");
        write_line(&mut writer, b"235 authenticated").await;
        expect!(&mut reader, b"MAIL FROM:<approved@example.test>");
        write_line(&mut writer, b"250 sender accepted").await;
        expect!(&mut reader, b"RCPT TO:<visible@example.test>");
        write_line(&mut writer, b"250 recipient accepted").await;
        expect!(&mut reader, b"RCPT TO:<hidden@example.test>");
        write_line(&mut writer, b"250 recipient accepted").await;
        expect!(&mut reader, b"DATA");
        write_line(&mut writer, b"354 send data").await;
        let mut received = Vec::new();
        loop {
            let current = line(&mut reader).await;
            if current == b"." {
                break;
            }
            received.extend_from_slice(&current);
            received.extend_from_slice(b"\r\n");
        }
        assert_eq!(received, b"From: approved@example.test\r\nTo: visible@example.test\r\nSubject: fixture\r\n\r\n..dot\r\nlast\r\n");
        write_line(&mut writer, b"250 queued").await;
        expect!(&mut reader, b"QUIT");
        write_line(&mut writer, b"221 bye").await;
    })
}

#[tokio::test]
async fn tls_smtp_uses_explicit_envelope_and_dot_stuffs_data() {
    let _guard = TLS_TEST_LOCK.lock().await;
    let tls_identity = identity("localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = smtp_server(
        listener,
        Identity {
            roots: tls_identity.roots.clone(),
            acceptor: tls_identity.acceptor,
        },
    )
    .await;
    let connector = TlsSmtpConnector::with_oauth_and_roots(
        "owner@example.test",
        Arc::new(StaticOAuthTokenProvider),
        tls_identity.roots,
    );
    let mut session = connector
        .connect_test(&endpoint("localhost", port))
        .await
        .unwrap();
    session
        .authenticate(&AuthCredentials::AppPassword(SecretBytes::from_text(
            "app-secret",
        )))
        .await
        .unwrap();
    let message = SecretBytes::from_text(
        "From: approved@example.test\nTo: visible@example.test\nSubject: fixture\n\n.dot\nlast",
    );
    let recipients = vec![
        "visible@example.test".to_owned(),
        "hidden@example.test".to_owned(),
    ];
    assert_eq!(
        session
            .submit(&message, "approved@example.test", &recipients)
            .await
            .unwrap(),
        "smtp-250"
    );
    session.quit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

async fn rejected_handshake() -> (Endpoint, tokio::task::JoinHandle<()>) {
    let tls_identity = identity("localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        assert!(tls_identity.acceptor.accept(tcp).await.is_err());
    });
    (endpoint("localhost", port), server)
}

#[tokio::test]
async fn tls_rejects_untrusted_and_hostname_mismatched_certificates() {
    let _guard = TLS_TEST_LOCK.lock().await;
    for host in ["localhost", "127.0.0.1"] {
        let trusted = identity("localhost");
        let other = identity("other.example.test");
        let imap = TlsImapConnector::with_oauth_and_roots(
            "owner@example.test",
            Arc::new(StaticOAuthTokenProvider),
            other.roots,
        );
        let (target, server) = rejected_handshake().await;
        assert!(
            imap.connect_test(&Endpoint {
                host: host.to_owned(),
                ..target
            })
            .await
            .is_err()
        );
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        let smtp = TlsSmtpConnector::with_oauth_and_roots(
            "owner@example.test",
            Arc::new(StaticOAuthTokenProvider),
            trusted.roots,
        );
        let (target, server) = rejected_handshake().await;
        assert!(
            smtp.connect_test(&Endpoint {
                host: host.to_owned(),
                ..target
            })
            .await
            .is_err()
        );
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[test]
fn whitespace_only_transport_usernames_are_rejected() {
    assert!(TlsImapConnector::new(" \t").is_err());
    assert!(TlsSmtpConnector::new(" \t").is_err());
}

#[test]
fn transport_username_validation_preserves_protocol_differences() {
    assert!(validate_imap_username("last,first").is_ok());
    assert!(validate_smtp_username("last,first").is_err());
    assert!(validate_imap_username("bad\nname").is_err());
    assert!(validate_smtp_username("bad\nname").is_err());
}

#[test]
fn whitespace_only_oauth_client_configuration_is_rejected() {
    let endpoint: reqwest::Url = "https://oauth.example.test/token".parse().unwrap();
    assert!(EnvOAuthTokenProvider::new(endpoint.clone(), " \t".into(), None, None).is_err());
    assert!(
        EnvOAuthTokenProvider::new(endpoint, "client-id".into(), Some(" \t".into()), None).is_err()
    );
}

#[test]
fn imap_command_encoding_rejects_injection() {
    assert_eq!(quote("INBOX").unwrap(), "\"INBOX\"");
    assert_eq!(quote("a\"b\\c").unwrap(), "\"a\\\"b\\\\c\"");
    for invalid in ["", "INBOX\r\nA1 LOGOUT", "bad\0name"] {
        assert!(quote(invalid).is_err());
    }
    assert!(endpoint("mail.example.test", 993).validate().is_ok());
    assert!(endpoint("mail.example.test", 143).validate().is_err());
    assert!(
        Endpoint {
            host: "mail.example.test".into(),
            port: 993,
            implicit_tls: false
        }
        .validate()
        .is_err()
    );
}

#[tokio::test]
async fn imap_parser_preserves_literal_and_rejects_ambiguous_results() {
    let mime = b"Subject: fixture\r\n\r\n.body\r\n";
    let mut input = format!("* 5 FETCH (UID 7 BODY[] {{{}}}\r\n", mime.len()).into_bytes();
    input.extend_from_slice(mime);
    input.extend_from_slice(b")\r\nA1 OK complete\r\n");
    let mut reader = BufReader::new(input.as_slice());
    let response = wire::read_imap_response(&mut reader, Some("A1"), None)
        .await
        .unwrap();
    assert_eq!(parse_fetch_uid(&response).unwrap(), Some(7));
    assert_eq!(parse_fetch_literal(response).unwrap().as_bytes(), mime);
    let search = ImapResponse {
        tag: Some("A6".into()),
        status: ImapStatus::Ok,
        parts: vec![Part::Text(b"* SEARCH 7".to_vec().into())],
    };
    assert_eq!(parse_uid_search(&search, 0, 1, 7).unwrap(), vec![7]);
    let duplicate_search = ImapResponse {
        tag: Some("A6".into()),
        status: ImapStatus::Ok,
        parts: vec![Part::Text(b"* SEARCH 7 2 7 2".to_vec().into())],
    };
    assert_eq!(
        parse_uid_search(&duplicate_search, 0, 1, 7).unwrap(),
        vec![2, 7]
    );
    let empty_search = ImapResponse {
        tag: Some("A6".into()),
        status: ImapStatus::Ok,
        parts: vec![Part::Text(b"* SEARCH".to_vec().into())],
    };
    assert!(parse_uid_search(&empty_search, 0, 1, 7).unwrap().is_empty());
    let missing_search = ImapResponse {
        tag: Some("A6".into()),
        status: ImapStatus::Ok,
        parts: vec![Part::Text(b"* 1 EXISTS".to_vec().into())],
    };
    assert!(parse_uid_search(&missing_search, 0, 1, 7).is_err());
    let malformed = ImapResponse {
        tag: Some("A1".into()),
        status: ImapStatus::Ok,
        parts: vec![Part::Text(b"* SEARCH 1 bad".to_vec().into())],
    };
    assert!(parse_uid_search(&malformed, 0, 1, 7).is_err());
    let too_many = format!(
        "* SEARCH {}",
        (1..=257)
            .map(|uid| uid.to_string())
            .collect::<Vec<_>>()
            .join(" ")
    );
    let too_many = ImapResponse {
        tag: Some("A6".into()),
        status: ImapStatus::Ok,
        parts: vec![Part::Text(too_many.into_bytes().into())],
    };
    assert!(parse_uid_search(&too_many, 0, 1, 256).is_err());
    let missing = ImapResponse {
        tag: Some("A1".into()),
        status: ImapStatus::Ok,
        parts: vec![Part::Text(b"* 1 EXISTS".to_vec().into())],
    };
    assert!(parse_uidvalidity(&missing).is_err());
    let valid = ImapResponse {
        tag: Some("A1".into()),
        status: ImapStatus::Ok,
        parts: vec![
            Part::Text(b"* 1 EXISTS".to_vec().into()),
            Part::Text(b"* OK [UIDNEXT 100]".to_vec().into()),
            Part::Text(b"A1 OK [UIDVALIDITY 99] selected".to_vec().into()),
        ],
    };
    assert_eq!(parse_uidvalidity(&valid).unwrap(), 99);
    assert_eq!(parse_uidnext(&valid).unwrap(), Some(100));
    let missing_uidnext = ImapResponse {
        tag: Some("A1".into()),
        status: ImapStatus::Ok,
        parts: vec![Part::Text(
            b"A1 OK [UIDVALIDITY 99] selected".to_vec().into(),
        )],
    };
    assert_eq!(parse_uidnext(&missing_uidnext).unwrap(), None);
    let invalid_uidnext = ImapResponse {
        tag: Some("A1".into()),
        status: ImapStatus::Ok,
        parts: vec![Part::Text(b"A1 OK [UIDNEXT 0]".to_vec().into())],
    };
    assert!(parse_uidnext(&invalid_uidnext).is_err());
}

#[tokio::test]
async fn wire_bounds_lines_literals_and_multiline_smtp() {
    let oversized = format!("{}\r\n", "x".repeat(wire::MAX_LINE_BYTES));
    assert_eq!(
        wire::read_line(&mut BufReader::new(oversized.as_bytes())).await,
        Err(wire::WireError::TooLarge)
    );
    assert!(wire::literal_size(b"* FETCH (BODY[] {12})").is_err());
    assert_eq!(
        wire::literal_size(b"* FETCH (BODY[] {12}").unwrap(),
        Some(12)
    );
    let input = b"250-SMTP\r\n250-AUTH PLAIN XOAUTH2\r\n250 8BITMIME\r\n";
    let response = wire::read_smtp_response(&mut BufReader::new(input.as_slice()))
        .await
        .unwrap();
    assert_eq!(
        parse_capabilities(&response),
        vec![
            "8BITMIME".to_owned(),
            "AUTH PLAIN".to_owned(),
            "AUTH XOAUTH2".to_owned(),
            "SMTP".to_owned()
        ]
    );
    let mixed = SmtpResponse {
        code: 250,
        lines: vec![b"250-one".to_vec().into(), b"251-two".to_vec().into()],
    };
    assert_eq!(
        parse_capabilities(&mixed),
        vec!["ONE".to_owned(), "TWO".to_owned()]
    );
}

#[test]
fn smtp_dot_stuffing_and_bcc_rejection_are_deterministic() {
    assert_eq!(
        dot_stuff(b"a\n.leading\r\nlast").unwrap().as_slice(),
        b"a\r\n..leading\r\nlast\r\n"
    );
    assert_eq!(dot_stuff(b"").unwrap().as_slice(), b"");
    assert!(has_bcc_header(
        b"To: visible@example.test\r\nBcc: hidden@example.test\r\n\r\nbody"
    ));
    assert!(has_bcc_header(b"Bcc : hidden@example.test\r\n\r\nbody"));
    assert!(!has_bcc_header(
        b"To: visible@example.test\r\n\r\nBcc: not-a-header"
    ));
    assert!(dot_stuff(&vec![b'x'; 25 * 1024 * 1024 + 1]).is_err());
}

#[tokio::test]
async fn oauth_static_provider_rejects_invalid_tokens() {
    let provider = StaticOAuthTokenProvider;
    let token = SecretBytes::from_text("fixture-token");
    assert_eq!(provider.access_token(&token).await.unwrap(), token);
    assert!(
        provider
            .access_token(&SecretBytes::from_text("bad\ntoken"))
            .await
            .is_err()
    );
    assert!(
        EnvOAuthTokenProvider::new(
            "http://insecure.example.test/token".parse().unwrap(),
            "id".into(),
            None,
            None
        )
        .is_err()
    );
    let provider = EnvOAuthTokenProvider::new(
        "https://oauth.example.test/token".parse().unwrap(),
        "id".into(),
        None,
        None,
    )
    .unwrap();
    let rendered = format!("{provider:?}");
    assert!(!rendered.contains("oauth.example.test"));
    assert!(!rendered.contains("client_secret\":\"id"));
}
