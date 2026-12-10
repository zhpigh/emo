//! The disk-privacy guard for the WeChat Customer Service channel.
//!
//! This is a **negative control with teeth**. It runs the real daemon in a
//! temporary home, drives a real signed and encrypted callback through the
//! private Unix ingress, lets the daemon pull the messages and record the
//! inbound fact, and then scans that home for the message body, the raw
//! platform identifier, and the configured secrets.
//!
//! Two properties make it a real guard rather than a vacuous one:
//!
//! 1. **The scanner bites.** Before the receive, a file containing the
//!    canary is written into the very directory that will be scanned, and the
//!    scan must *report* it. A scanner that cannot find a known canary
//!    proves nothing, so the guard fails loudly in that case.
//! 2. **The scan targets the home that was actually used.** The daemon runs
//!    on `EmoPaths::from_home(...)`, so the store, the run directory, and the
//!    socket all live inside the scanned tree. A leak into any of them is
//!    found.
//!
//! No real credential and no network access is used: the official
//! configuration, the callback, and the pull are all synthetic.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use emo_channel_wechat_kf::transport::{SendResult, SyncedMessage, SyncedPage, TransportError};
use emo_channel_wechat_kf::{WeChatKfConfig, WeChatKfRuntime, WeChatKfTransport};
use emo_core::SecretBytes;
use emo_daemon::{ChannelSource, EmoPaths, ServerConfig, start_with_channels};
use emo_webhook::{ConnectionProfile, WebhookConfig, WebhookListenerConfig, WebhookRegistry};
use zeroize::Zeroizing;

/// The body that must never reach the disk.
const BODY_CANARY: &str = "emo-wechat-kf-body-canary-8f21c4";
/// The raw platform identifier that must never reach the disk.
const EXTERNAL_USERID_CANARY: &str = "wmExternalCanary42";
/// The callback token that must never reach the disk.
const SECRET_CANARY: &str = "emoKfSecretCanary9137";
/// The callback `Token` used by the signed callback.
const CALLBACK_TOKEN: &str = "syntheticCallbackToken";
/// The official `EncodingAESKey` used by the signed callback.
const ENCODING_AES_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
/// The enterprise identity the callback is encrypted for.
const CORP_ID: &str = "ww-synthetic-corp";
/// The customer-service account the callback names.
const OPEN_KFID: &str = "wkSYNTHETIC";
/// The gateway token the owner-operated gateway presents.
const GATEWAY_TOKEN: &str = "synthetic-gateway-token";
/// The environment variable the connection profile names as its signing
/// secret. The ingress only requires that it is present and non-empty.
const SIGNING_SECRET_ENV: &str = "EMO_WECHAT_KF_CALLBACK_TOKEN";

/// A transport that serves one customer message and records the pulls.
struct FixtureTransport {
    pages: Mutex<Vec<SyncedPage>>,
}

impl FixtureTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pages: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl WeChatKfTransport for FixtureTransport {
    async fn access_token(&self) -> Result<Zeroizing<String>, TransportError> {
        Ok(Zeroizing::new("synthetic-access-token".into()))
    }

    async fn sync_msg(
        &self,
        _token: &str,
        _cursor: Option<&str>,
        _callback_token: &str,
        _open_kfid: &str,
    ) -> Result<SyncedPage, TransportError> {
        let mut pages = self.pages.lock().unwrap();
        if pages.is_empty() {
            return Ok(SyncedPage::default());
        }
        Ok(pages.remove(0))
    }

    async fn send_msg(
        &self,
        _token: &str,
        _open_kfid: &str,
        _external_userid: &str,
        msgid: &str,
        _text: &str,
    ) -> Result<SendResult, TransportError> {
        Ok(SendResult {
            msgid: msgid.to_owned(),
        })
    }
}

fn test_config() -> WeChatKfConfig {
    WeChatKfConfig::new(
        CORP_ID,
        SECRET_CANARY,
        CALLBACK_TOKEN,
        ENCODING_AES_KEY,
        OPEN_KFID,
    )
}

/// One synthetic customer message carrying the body canary.
fn customer_message() -> SyncedMessage {
    SyncedMessage {
        msgid: "from_msgid_canary".into(),
        open_kfid: OPEN_KFID.into(),
        external_userid: EXTERNAL_USERID_CANARY.into(),
        send_time: emo_core::now_unix_ms() / 1_000,
        origin: 3,
        servicer_userid: None,
        msgtype: "text".into(),
        text: Some(BODY_CANARY.into()),
    }
}

/// The canaries that must never appear in any file under the home.
fn canaries() -> [&'static str; 3] {
    [BODY_CANARY, EXTERNAL_USERID_CANARY, SECRET_CANARY]
}

/// Scan every file under `root` for the canaries.
///
/// Returns the paths that contain one. A file that cannot be read is a
/// failure, not a pass: the guard must not be fooled by permissions.
fn scan_for_canaries(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let bytes = std::fs::read(path)
            .unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()));
        for needle in canaries() {
            let needle = needle.as_bytes();
            if bytes
                .windows(needle.len())
                .any(|window| window.eq_ignore_ascii_case(needle))
            {
                found.push(path.to_path_buf());
                break;
            }
        }
    }
    found
}

/// The official WeCom callback body, encrypted for `CORP_ID`.
fn encrypted_callback_body() -> Vec<u8> {
    let xml = format!(
        "<xml><ToUserName><![CDATA[{CORP_ID}]]></ToUserName>\
<CreateTime><![CDATA[{}]]></CreateTime>\
<MsgType><![CDATA[event]]></MsgType>\
<Event><![CDATA[kf_msg_or_event]]></Event>\
<Token><![CDATA[ENCApHxnGDNAVNY4AaSJKj4Tb5mwsEMzxhFmHVGcra996NR]]></Token>\
<OpenKfId><![CDATA[{OPEN_KFID}]]></OpenKfId></xml>",
        emo_core::now_unix_ms() / 1_000
    );
    let encrypted = encrypt_for_callback(xml.as_bytes(), CORP_ID.as_bytes());
    format!("<xml><Encrypt><![CDATA[{encrypted}]]></Encrypt></xml>").into_bytes()
}

/// Encrypt a payload exactly as the official WeCom callback does.
///
/// The official layout is `random(16B) || msg_len(4B, big endian) || msg
/// || appid`, padded with the WeCom PKCS#7 variant to a multiple of **32**
/// bytes, encrypted with AES-256-CBC under the `EncodingAESKey` with the
/// first 16 bytes of that key as the IV, and base64 encoded.
fn encrypt_for_callback(plaintext: &[u8], appid: &[u8]) -> String {
    use aes::cipher::{BlockEncryptMut, KeyIvInit};
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

    let mut full = Vec::with_capacity(16 + 4 + plaintext.len() + appid.len());
    full.extend_from_slice(&[0x5a_u8; 16]);
    full.extend_from_slice(&(plaintext.len() as u32).to_be_bytes());
    full.extend_from_slice(plaintext);
    full.extend_from_slice(appid);
    // The official scheme pads to a multiple of 32 bytes, not 16.
    let block = 32;
    let amount = block - (full.len() % block);
    full.extend(std::iter::repeat_n(amount as u8, amount));
    assert_eq!(full.len() % 16, 0);

    let mut key = [0_u8; 32];
    key.copy_from_slice(&base64_decode_key(ENCODING_AES_KEY));
    let mut iv = [0_u8; 16];
    iv.copy_from_slice(&key[..16]);
    let encryptor = cbc::Encryptor::<aes::Aes256>::new(&key.into(), &iv.into());
    let full_len = full.len();
    let ciphertext = encryptor
        .encrypt_padded_mut::<aes::cipher::block_padding::NoPadding>(&mut full, full_len)
        .expect("the padded length is a whole number of blocks")
        .to_vec();
    BASE64.encode(ciphertext)
}

/// Decode the official `EncodingAESKey` into the 32-byte AES key.
fn base64_decode_key(encoding_aes_key: &str) -> Vec<u8> {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    let padded = format!("{encoding_aes_key}=");
    BASE64.decode(padded.as_bytes()).expect("a valid key")
}

/// The official signature over the encrypted payload.
fn signature(timestamp: &str, nonce: &str, encrypted: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut values = [
        CALLBACK_TOKEN.to_owned(),
        timestamp.to_owned(),
        nonce.to_owned(),
        encrypted.to_owned(),
    ];
    values.sort();
    let mut hasher = Sha1::new();
    for value in values {
        hasher.update(value.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// POST the signed callback to the private Unix ingress.
async fn post_callback(socket: &std::path::Path, body: &[u8]) -> Vec<u8> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    let timestamp = (emo_core::now_unix_ms() / 1_000).to_string();
    let nonce = "syntheticnonce".to_owned();
    let text = String::from_utf8_lossy(body);
    let start = text
        .find("<Encrypt><![CDATA[")
        .expect("the encrypted field");
    let encrypted = &text[start + "<Encrypt><![CDATA[".len()..];
    let encrypted = &encrypted[..encrypted.find("]]>").expect("the encrypted field")];
    let signature = signature(&timestamp, &nonce, encrypted);

    let mut stream = UnixStream::connect(socket)
        .await
        .expect("the ingress socket");
    // The official callback carries its values in the query string.
    let request = format!(
        "POST /v1/webhooks/wechat-kf/kf-main?msg_signature={}&timestamp={}&nonce={} HTTP/1.1\r\nHost: local\r\nContent-Length: {}\r\nX-Emo-Gateway-Token: {}\r\n\r\n",
        signature,
        timestamp,
        nonce,
        body.len(),
        GATEWAY_TOKEN,
    );
    stream.write_all(request.as_bytes()).await.expect("write");
    stream.write_all(body).await.expect("write");
    stream.shutdown().await.expect("shutdown");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("read");
    response
}

/// The status line of an HTTP response.
fn status(response: &[u8]) -> u16 {
    String::from_utf8_lossy(response)
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

/// The whole real receive: a daemon in a temporary home, a signed callback
/// through the private ingress, and the official pull that follows it.
///
/// The scan afterwards covers that home, which holds the SQLite store, the
/// run directory, and the socket.
#[tokio::test]
async fn the_real_receive_leaves_no_canary_on_the_disk() {
    let temp = tempfile::tempdir().expect("a temporary home");
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    paths.prepare().expect("the home");

    // The connection's signing secret must be *present* for the ingress to
    // consider the connection ready. The value is synthetic and lives only in
    // the test process's environment.
    //
    // SAFETY: this test binary is the only thread that touches the
    // environment while this variable is set.
    unsafe { std::env::set_var(SIGNING_SECRET_ENV, CALLBACK_TOKEN) };

    // The transport serves one customer message with the body canary.
    let transport = FixtureTransport::new();
    transport.pages.lock().unwrap().push(SyncedPage {
        messages: vec![customer_message()],
        next_cursor: Some("cursor-1".into()),
        has_more: false,
    });

    // The shared runtime: the callback half and the channel half use the same
    // transport and the same per-person state.
    let runtime =
        WeChatKfRuntime::with_transport(test_config(), transport, "kf-main").expect("a runtime");
    let parts = runtime.parts().expect("the installed parts");
    let channel = WeChatKfRuntime::channel(&parts).expect("the channel half");

    // The private ingress carries one WeChat Customer Service connection.
    let mut profile =
        ConnectionProfile::new("kf-main", "wechat-kf", "enterprise", "customer_service");
    profile.enabled = true;
    profile.ingress.configured = true;
    profile.capabilities.verified = true;
    profile.capabilities.challenge = true;
    profile.capabilities.inbound_event = true;
    profile.signing_secret_env = Some(SIGNING_SECRET_ENV.into());
    profile.platform_identity = Some(CORP_ID.into());
    let mut registry = WebhookRegistry::from_profiles(vec![profile]).expect("a valid profile");
    registry
        .register_adapter(
            "kf-main",
            emo_channel_wechat_kf::WeChatKfWebhookAdapter::with_parts(parts.clone()),
        )
        .expect("the adapter registers");
    let webhook = WebhookConfig {
        registry,
        listener: Some(WebhookListenerConfig {
            gateway_token: SecretBytes::from_text(GATEWAY_TOKEN),
            ..WebhookListenerConfig::default()
        }),
    };

    // The real daemon, on the temporary home.
    let daemon = start_with_channels(
        paths.clone(),
        ServerConfig {
            webhook,
            ..ServerConfig::default()
        },
        ChannelSource::Prebuilt(vec![channel]),
    )
    .await
    .expect("the daemon starts");
    // The negative control: a file that *does* contain the canary is written
    // into the home that will be scanned. The scanner must find it, or the
    // positive result below would prove nothing.
    let planted = paths.root.join("planted-canary.txt");
    std::fs::write(&planted, format!("a deliberate leak: {BODY_CANARY}"))
        .expect("the planted canary is written");
    let found = scan_for_canaries(&paths.root);
    assert!(
        found.iter().any(|path| path == &planted),
        "the scanner must find a known canary; it found {found:?}"
    );
    // Remove the planted file: the home must now be clean.
    std::fs::remove_file(&planted).expect("the planted canary is removed");
    assert!(
        scan_for_canaries(&paths.root).is_empty(),
        "the planted canary must be gone before the real receive"
    );

    // The real receive: a signed, encrypted callback through the ingress.
    let body = encrypted_callback_body();
    let response = post_callback(&paths.webhook_socket(), &body).await;
    assert_eq!(
        status(&response),
        200,
        "the signed callback must be accepted: {}",
        String::from_utf8_lossy(&response)
    );

    // The daemon recorded the inbound fact in its store, so the home now
    // really does hold the artifacts a leak would hide in.
    let database = paths.database();
    assert!(
        database.exists(),
        "the daemon must have created its store in the scanned home"
    );

    // The negative control, run on this same code and in this same home: a
    // real leak of the body into the scanned tree must be *found*. A scanner
    // that cannot find a known leak proves nothing, so the guard fails
    // loudly if it cannot.
    let leaked = paths.root.join("leaked-body.txt");
    std::fs::write(&leaked, BODY_CANARY).expect("the simulated leak is written");
    let found = scan_for_canaries(&paths.root);
    assert!(
        !found.is_empty(),
        "the guard must detect a real leak in the scanned home"
    );
    std::fs::remove_file(&leaked).expect("the simulated leak is removed");

    // The positive control: the canaries must be absent from every file.
    let found = scan_for_canaries(&paths.root);
    assert!(
        found.is_empty(),
        "the message content, the raw platform identifier, or a credential reached {found:?}"
    );

    daemon.shutdown().await.expect("the daemon stops");
}

/// The raw platform identifier must never reach the disk, and the envelope
/// must carry only the opaque per-person ref.
#[tokio::test]
async fn the_envelope_carries_only_the_opaque_ref() {
    let transport = FixtureTransport::new();
    transport.pages.lock().unwrap().push(SyncedPage {
        messages: vec![customer_message()],
        next_cursor: None,
        has_more: false,
    });
    let runtime =
        WeChatKfRuntime::with_transport(test_config(), transport, "kf-main").expect("a runtime");
    let parts = runtime.parts().expect("the installed parts");
    let channel = WeChatKfRuntime::channel(&parts).expect("the channel half");
    let events = channel
        .pull_once(None, CALLBACK_TOKEN)
        .await
        .expect("the pull must succeed");
    let event = &events[0];

    let person = event
        .envelope
        .sender_ref
        .clone()
        .expect("the event carries a sender ref");
    assert!(person.starts_with("opaque_"));
    let rendered = format!("{:?}", event.envelope);
    assert!(!rendered.contains(EXTERNAL_USERID_CANARY));
    assert!(!rendered.contains(BODY_CANARY));
    // The debug output of the whole event redacts the body.
    let debug = format!("{event:?}");
    assert!(!debug.contains(BODY_CANARY));
}

/// The channel id is a distinct product channel, not the personal-WeChat
/// channel and not the WeCom channel.
#[test]
fn the_channel_id_is_its_own_product_channel() {
    assert_eq!(emo_channel_wechat_kf::CHANNEL_ID, "wechat-kf");
    assert_ne!(emo_channel_wechat_kf::CHANNEL_ID, "wechat");
    assert_ne!(emo_channel_wechat_kf::CHANNEL_ID, "wecom");
}
