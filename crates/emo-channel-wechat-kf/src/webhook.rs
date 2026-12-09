//! The official WeChat Customer Service callback adapter.
//!
//! WeChat Customer Service POSTs an encrypted event callback to the
//! owner-operated public HTTPS gateway. The gateway forwards the untouched
//! request to emo's private local Unix ingress, and this adapter verifies
//! the official signature and decrypts the official body.
//!
//! The callback body carries no message text. It names the customer-service
//! account (`OpenKfId`) and hands back an encrypted `Token` that the adapter
//! must present to the official `kf/sync_msg` endpoint to read the actual
//! messages. The adapter therefore performs the official pull itself and
//! forwards the customer messages as in-memory events.
//!
//! The adapter never opens a public listener, a relay, a tunnel, or a cloud
//! endpoint. It runs behind `emo-webhook`'s private Unix socket.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use emo_webhook::{
    AckResponse, ConnectionProfile, RawWebhookRequest, VerifiedRequest, WebhookAdapter,
    WebhookCapability, WebhookReject,
};
use zeroize::Zeroizing;

use crate::config::WeChatKfConfig;
use crate::crypto::{decrypt_payload, verify_signature};
use crate::runtime::WeChatKfRuntime;
use crate::state::KfState;
use crate::transport::WeChatKfTransport;
use crate::xml;

/// Upper bound on the callback query string.
const MAX_QUERY_BYTES: usize = 8 * 1024;
/// Upper bound on one query parameter value.
const MAX_PARAM_BYTES: usize = 4 * 1024;
/// Upper bound on the callback body before decryption.
const MAX_BODY_BYTES: usize = 128 * 1024;

/// The WeChat Customer Service callback adapter.
///
/// The adapter holds the official configuration, the transport, and the shared
/// in-memory state. The channel adapter holds the same three objects, so the
/// two halves of the official contract agree on the per-person mapping and on
/// the pull cursor.
///
/// The daemon registers the callback adapter before it builds the channel set,
/// because the private ingress is part of the daemon's configuration. The
/// runtime handle bridges that ordering: the adapter holds the handle and
/// resolves the connection's parts when a callback arrives, which happens
/// only after the channel set has been built.
pub struct WeChatKfWebhookAdapter {
    /// The runtime handle, resolved per callback.
    runtime: Option<Arc<WeChatKfRuntime>>,
    /// The parts, when the adapter was built with them directly.
    parts: Option<WeChatKfRuntimeParts>,
}

/// The parts one connection's callback half needs.
#[derive(Clone)]
pub struct WeChatKfRuntimeParts {
    /// The webhook connection the private ingress routes by. The opaque
    /// per-person refs are scoped by it.
    pub connection_id: String,
    /// The official configuration. It is `None` when the channel is not
    /// configured, which makes every callback unavailable rather than
    /// unauthorized.
    pub config: Arc<WeChatKfConfig>,
    pub transport: Arc<dyn WeChatKfTransport>,
    pub state: Arc<KfState>,
}

impl WeChatKfWebhookAdapter {
    /// Build the adapter from a connection profile.
    ///
    /// The profile's `signing_secret_env` names the environment variable that
    /// holds the official callback `Token`. The official `EncodingAESKey`
    /// comes from the adapter's own environment-variable name.
    ///
    /// The adapter built this way has no connection parts, so it refuses every
    /// callback as unavailable. The daemon installs the runtime before the
    /// ingress accepts a request.
    pub fn new(profile: ConnectionProfile) -> Self {
        let _ = profile;
        Self {
            runtime: None,
            parts: None,
        }
    }

    /// Build an adapter that resolves the connection's parts through the
    /// runtime handle.
    ///
    /// This is how the daemon wires the channel: the callback half and the
    /// channel half receive the same configuration, transport, and state, so a
    /// message pulled after a callback and a send prepared later address the
    /// same per-person registry.
    #[doc(hidden)]
    pub fn with_runtime_handle(runtime: Arc<WeChatKfRuntime>) -> Arc<Self> {
        Arc::new(Self {
            runtime: Some(runtime),
            parts: None,
        })
    }

    /// Build an adapter around the shared configuration, transport, and
    /// state of one connection.
    #[doc(hidden)]
    pub fn with_parts(parts: WeChatKfRuntimeParts) -> Arc<Self> {
        Arc::new(Self {
            runtime: None,
            parts: Some(parts),
        })
    }

    /// Build an adapter around a configuration, a transport, and a state.
    ///
    /// This is the test seam; the daemon uses the runtime handle instead.
    #[doc(hidden)]
    pub fn with_transport(
        config: WeChatKfConfig,
        transport: Arc<dyn WeChatKfTransport>,
        state: Arc<KfState>,
    ) -> Arc<Self> {
        Self::with_parts(WeChatKfRuntimeParts {
            connection_id: crate::runtime::DEFAULT_CONNECTION_ID.to_owned(),
            config: Arc::new(config),
            transport,
            state,
        })
    }

    /// Perform the official pull for one customer-service account.
    ///
    /// This is the callback half's own pull, exposed so a test can drive the
    /// **daemon path** — the adapter resolving the runtime handle the channel
    /// factory installed into — and then check that the channel half, built
    /// from the same parts, resolves the very same person.
    ///
    /// The daemon never calls this: it goes through `verify`, which
    /// authenticates the callback first.
    #[doc(hidden)]
    pub async fn pull_for_test(
        &self,
        open_kfid: &str,
        callback_token: &str,
        connection_id: &str,
    ) -> Result<Vec<emo_webhook::WebhookEvent>, WebhookReject> {
        let parts = self.parts().ok_or(WebhookReject::Unavailable)?;
        self.pull(&parts, open_kfid, callback_token, connection_id)
            .await
    }

    /// The connection's parts, if the connection has been built.
    pub fn parts(&self) -> Option<WeChatKfRuntimeParts> {
        if let Some(parts) = self.parts.as_ref() {
            return Some(parts.clone());
        }
        self.runtime.as_ref().and_then(|runtime| runtime.parts())
    }

    /// The official `GET` URL-verification handshake.
    ///
    /// WeCom verifies the callback URL with `msg_signature`, `timestamp`,
    /// `nonce`, and `echostr`. The signature is the official
    /// `SHA1(sort(token, timestamp, nonce, echostr))`.
    ///
    /// The response body is the *decrypted* `echostr`, not the ciphertext: the
    /// platform compares the plaintext it sent with the plaintext that came
    /// back. Echoing the ciphertext fails the handshake.
    fn verify_challenge(
        request: &RawWebhookRequest,
        token: &[u8],
        encoding_aes_key: &str,
        expected_appid: Option<&str>,
    ) -> Result<VerifiedRequest, WebhookReject> {
        let query = query_params(request)?;
        let signature = query
            .get("msg_signature")
            .ok_or(WebhookReject::BadPayload)?;
        let timestamp = query.get("timestamp").ok_or(WebhookReject::BadPayload)?;
        let nonce = query.get("nonce").ok_or(WebhookReject::BadPayload)?;
        let echostr = query.get("echostr").ok_or(WebhookReject::BadPayload)?;
        if !verify_signature(token, timestamp, nonce, echostr, signature) {
            return Err(WebhookReject::Unauthorized);
        }
        let plain = decrypt_payload(encoding_aes_key, echostr, expected_appid)
            .ok_or(WebhookReject::Unauthorized)?;
        Ok(VerifiedRequest::Challenge {
            response: AckResponse::text(200, plain),
        })
    }

    /// The official `POST` event callback.
    ///
    /// The body is `encrypt` = `AES-256-CBC(random(16) || msg_len(4) ||
    /// msg || appid)`, base64 encoded. The decrypted XML names the
    /// customer-service account and carries the encrypted pull token.
    fn verify_event(
        request: &RawWebhookRequest,
        token: &[u8],
        encoding_aes_key: &str,
        expected_appid: Option<&str>,
    ) -> Result<KfCallbackEvent, WebhookReject> {
        let query = query_params(request)?;
        let signature = query
            .get("msg_signature")
            .ok_or(WebhookReject::BadPayload)?;
        let timestamp = query.get("timestamp").ok_or(WebhookReject::BadPayload)?;
        let nonce = query.get("nonce").ok_or(WebhookReject::BadPayload)?;
        if request.body.is_empty() || request.body.len() > MAX_BODY_BYTES {
            return Err(WebhookReject::BadPayload);
        }
        let document = parse_encrypted_envelope(request.body.as_bytes())?;
        // The official signature covers the encrypted payload itself.
        if !verify_signature(token, timestamp, nonce, &document, signature) {
            return Err(WebhookReject::Unauthorized);
        }
        let decrypted = decrypt_payload(encoding_aes_key, &document, expected_appid)
            .ok_or(WebhookReject::Unauthorized)?;
        let callback = xml::parse_callback_event(&decrypted).ok_or(WebhookReject::BadPayload)?;
        Ok(KfCallbackEvent {
            open_kfid: callback.open_kfid,
            token: Zeroizing::new(callback.token),
        })
    }

    /// Perform the official pull for one customer-service account.
    ///
    /// The pull is incremental: the cursor of the account is remembered in
    /// memory, so a repeated callback does not re-deliver old messages.
    async fn pull(
        &self,
        parts: &WeChatKfRuntimeParts,
        open_kfid: &str,
        callback_token: &str,
        connection_id: &str,
    ) -> Result<Vec<emo_webhook::WebhookEvent>, WebhookReject> {
        let cursor = parts.state.cursor(open_kfid);
        let events = crate::runtime::pull_once(
            &parts.transport,
            &parts.state,
            open_kfid,
            callback_token,
            cursor.as_deref(),
            connection_id,
        )
        .await
        .map_err(|_| WebhookReject::Unavailable)?;
        Ok(events)
    }
}

/// The verified callback event.
///
/// It carries the customer-service account id and the encrypted callback
/// token. It carries no message body and no customer identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KfCallbackEvent {
    /// The customer-service account id (`OpenKfId`).
    pub open_kfid: String,
    /// The encrypted callback token. It is valid for ten minutes and must be
    /// presented to the official pull endpoint.
    pub token: Zeroizing<String>,
}

/// Register the adapter for every enabled WeChat Customer Service profile.
///
/// Construction performs no environment, file, or network I/O. The adapter is
/// registered without a transport and without a state, so it refuses every
/// callback as unavailable until the daemon installs the connection's runtime.
pub fn register(registry: &mut emo_webhook::WebhookRegistry) -> emo_core::EmoResult<()> {
    let profiles: Vec<_> = registry
        .diagnostics()
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.profile.enabled && diagnostic.profile.channel == crate::CHANNEL_ID
        })
        .map(|diagnostic| diagnostic.profile)
        .collect();
    for profile in profiles {
        let connection_id = profile.connection_id.clone();
        let adapter: Arc<dyn WebhookAdapter> = Arc::new(WeChatKfWebhookAdapter::new(profile));
        registry.register_adapter(&connection_id, adapter)?;
    }
    Ok(())
}

/// Parse the `Encrypt` field of the official callback body.
///
/// The official field is base64, not hex.
fn parse_encrypted_envelope(body: &[u8]) -> Result<String, WebhookReject> {
    let text = std::str::from_utf8(body).map_err(|_| WebhookReject::BadPayload)?;
    let start = text.find("<Encrypt>").ok_or(WebhookReject::BadPayload)?;
    let start = start + "<Encrypt>".len();
    let end = text[start..]
        .find("</Encrypt>")
        .ok_or(WebhookReject::BadPayload)?
        + start;
    let encoded = text[start..end].trim();
    if encoded.is_empty() || encoded.len() > MAX_BODY_BYTES {
        return Err(WebhookReject::BadPayload);
    }
    // The official body wraps the field in a CDATA section.
    let plain = encoded
        .strip_prefix("<![CDATA[")
        .and_then(|value| value.strip_suffix("]]>"))
        .unwrap_or(encoded)
        .trim();
    if plain.is_empty() {
        return Err(WebhookReject::BadPayload);
    }
    Ok(plain.to_owned())
}

/// Parse the callback query string into its parameters.
fn query_params(request: &RawWebhookRequest) -> Result<HashMap<String, String>, WebhookReject> {
    let query = request
        .target
        .split_once('?')
        .map(|(_, query)| query)
        .ok_or(WebhookReject::BadPayload)?;
    if query.len() > MAX_QUERY_BYTES {
        return Err(WebhookReject::BadPayload);
    }
    let mut params = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=').ok_or(WebhookReject::BadPayload)?;
        let name = percent_decode(name)?;
        let value = percent_decode(value)?;
        if name.is_empty() || name.len() > MAX_PARAM_BYTES || value.len() > MAX_PARAM_BYTES {
            return Err(WebhookReject::BadPayload);
        }
        if params.insert(name, value).is_some() {
            return Err(WebhookReject::BadPayload);
        }
    }
    Ok(params)
}

/// Decode one percent-encoded query value exactly once.
fn percent_decode(input: &str) -> Result<String, WebhookReject> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(WebhookReject::BadPayload);
                }
                let high = hex_value(bytes[index + 1]).ok_or(WebhookReject::BadPayload)?;
                let low = hex_value(bytes[index + 2]).ok_or(WebhookReject::BadPayload)?;
                decoded.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).map_err(|_| WebhookReject::BadPayload)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[async_trait]
impl WebhookAdapter for WeChatKfWebhookAdapter {
    fn implemented_capabilities(&self) -> Vec<WebhookCapability> {
        vec![
            WebhookCapability::Challenge,
            WebhookCapability::InboundEvent,
        ]
    }

    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        if profile.channel != crate::CHANNEL_ID {
            return Err(WebhookReject::Unauthorized);
        }
        // The connection's parts are resolved per callback. Until the daemon
        // has built the channel set, there are none, and the callback is
        // unavailable rather than unauthorized.
        let parts = self.parts().ok_or(WebhookReject::Unavailable)?;
        let config = parts.config.clone();
        // The official callback values live in the shared configuration, which
        // the daemon built from the environment exactly once. The values are
        // read here, used, and never stored in the adapter.
        let token = config.callback_token();
        if token.is_empty() {
            return Err(WebhookReject::Unavailable);
        }
        let encoding_aes_key = config.encoding_aes_key();
        if encoding_aes_key.is_empty() {
            return Err(WebhookReject::Unavailable);
        }
        // The encrypted payload ends with the receiving enterprise's identity.
        // The configured CorpID is the authoritative value; the profile's
        // platform identity is the fallback for a deployment that configures
        // it instead.
        let expected_appid = if config.corp_id().is_empty() {
            profile.platform_identity.as_deref()
        } else {
            Some(config.corp_id())
        };
        match request.method.as_str() {
            "GET" => {
                Self::verify_challenge(request, token.as_bytes(), encoding_aes_key, expected_appid)
            }
            "POST" => {
                // The official event callback names the account and hands back
                // the encrypted pull token. The pull then reads the actual
                // messages.
                let callback = Self::verify_event(
                    request,
                    token.as_bytes(),
                    encoding_aes_key,
                    expected_appid,
                )?;
                // The callback names the customer-service account. emo serves
                // exactly one configured account, so a callback for another
                // account is refused rather than pulled into the wrong
                // connection.
                if callback.open_kfid != config.open_kfid() {
                    return Err(WebhookReject::Unauthorized);
                }
                let events = self
                    .pull(
                        &parts,
                        &callback.open_kfid,
                        &callback.token,
                        &profile.connection_id,
                    )
                    .await?;
                let ignored = usize::from(events.is_empty());
                Ok(VerifiedRequest::Events {
                    events,
                    // A verified callback with no forwarded customer message is
                    // still a verified platform item: it is acknowledged
                    // without enqueueing anything.
                    ignored,
                    ack: AckResponse::text(200, ""),
                })
            }
            _ => Err(WebhookReject::BadPayload),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{SendResult, SyncedPage, TransportError};
    use aes::cipher::{BlockEncryptMut, KeyIvInit};
    use async_trait::async_trait;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use emo_core::SecretBytes;
    use emo_webhook::ConnectionProfile;
    use sha1::Digest;
    use std::sync::Mutex as StdMutex;

    const TOKEN: &str = "syntheticCallbackToken";
    const AES_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const APPID: &str = "ww01";

    /// The synthetic official configuration.
    fn test_config() -> crate::config::WeChatKfConfig {
        crate::config::WeChatKfConfig::new(APPID, "synthetic-secret", TOKEN, AES_KEY, "wk1")
    }

    /// A transport that serves a fixed page and records the pull.
    struct FakeTransport {
        pages: StdMutex<Vec<SyncedPage>>,
        pulls: StdMutex<Vec<(String, String)>>,
    }

    impl FakeTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                pages: StdMutex::new(Vec::new()),
                pulls: StdMutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl WeChatKfTransport for FakeTransport {
        async fn access_token(&self) -> Result<Zeroizing<String>, TransportError> {
            Ok(Zeroizing::new("synthetic-token".into()))
        }

        async fn sync_msg(
            &self,
            _token: &str,
            _cursor: Option<&str>,
            callback_token: &str,
            open_kfid: &str,
        ) -> Result<SyncedPage, TransportError> {
            self.pulls
                .lock()
                .unwrap()
                .push((open_kfid.to_owned(), callback_token.to_owned()));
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

    fn profile() -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::new("kf-main", crate::CHANNEL_ID, "enterprise", "kf_api");
        profile.enabled = true;
        profile.ingress.configured = true;
        profile.capabilities.verified = true;
        profile.capabilities.challenge = true;
        profile.capabilities.inbound_event = true;
        profile.signing_secret_env = Some("EMO_TEST_WECHAT_KF_CALLBACK_TOKEN".into());
        profile.platform_identity = Some(APPID.into());
        profile
    }

    fn adapter(transport: Arc<FakeTransport>) -> Arc<WeChatKfWebhookAdapter> {
        WeChatKfWebhookAdapter::with_transport(
            test_config(),
            transport,
            KfState::new(b"synthetic-secret".to_vec(), "kf-main"),
        )
    }

    /// The official signature over the sorted callback values.
    fn signature(timestamp: &str, nonce: &str, encrypted: &str) -> String {
        let mut values = [TOKEN, timestamp, nonce, encrypted];
        values.sort_unstable();
        hex::encode(sha1::Sha1::digest(values.concat()))
    }

    fn request(method: &str, target: &str, body: Vec<u8>) -> RawWebhookRequest {
        RawWebhookRequest {
            method: method.into(),
            target: target.into(),
            headers: HashMap::new(),
            body: SecretBytes::new(body),
        }
    }

    /// Encrypt a plaintext in the official WeCom layout.
    fn encrypt_payload(plaintext: &str) -> String {
        use aes::cipher::block_padding::NoPadding;
        let (key, iv) = crate::crypto::derive_key(AES_KEY).unwrap();
        let body = plaintext.as_bytes();
        let mut full = Vec::new();
        full.extend_from_slice(&[0x5a_u8; 16]);
        full.extend_from_slice(&(body.len() as u32).to_be_bytes());
        full.extend_from_slice(body);
        full.extend_from_slice(APPID.as_bytes());
        let amount = 32 - (full.len() % 32);
        full.extend(std::iter::repeat_n(amount as u8, amount));
        let encryptor = cbc::Encryptor::<aes::Aes256>::new(&key.into(), &iv.into());
        let full_len = full.len();
        let ciphertext = encryptor
            .encrypt_padded_mut::<NoPadding>(&mut full, full_len)
            .unwrap()
            .to_vec();
        BASE64.encode(ciphertext)
    }

    const OFFICIAL_XML: &str = "<xml><ToUserName><![CDATA[ww01]]></ToUserName><CreateTime><![CDATA[1348831860]]></CreateTime><MsgType><![CDATA[event]]></MsgType><Event><![CDATA[kf_msg_or_event]]></Event><Token><![CDATA[ENCtoken]]></Token><OpenKfId><![CDATA[wk1]]></OpenKfId></xml>";

    /// The official callback body carrying the given encrypted payload.
    fn event_body_with(encrypted: &str) -> Vec<u8> {
        format!(
            "<xml><ToUserName><![CDATA[ww01]]></ToUserName><Encrypt><![CDATA[{encrypted}]]></Encrypt><AgentID><![CDATA[1]]></AgentID></xml>"
        )
        .into_bytes()
    }

    fn customer_message() -> crate::transport::SyncedMessage {
        crate::transport::SyncedMessage {
            msgid: "from_msgid_1".into(),
            open_kfid: "wk1".into(),
            external_userid: "wm1".into(),
            send_time: emo_core::now_unix_ms() / 1_000,
            origin: 3,
            servicer_userid: None,
            msgtype: "text".into(),
            text: Some("hello".into()),
        }
    }

    #[tokio::test]
    async fn the_official_challenge_is_echoed_as_the_decrypted_plaintext() {
        // The platform sends an encrypted `echostr` and expects the decrypted
        // plaintext back.
        let echostr = encrypt_payload("1616140317555161061");
        let target = format!(
            "/v1/webhooks/wechat-kf/kf-main?msg_signature={}&timestamp=1700000000&nonce=nonce&echostr={}",
            signature("1700000000", "nonce", &echostr),
            echostr
        );
        let result = adapter(FakeTransport::new())
            .verify(&request("GET", &target, Vec::new()), &profile())
            .await
            .unwrap();
        let VerifiedRequest::Challenge { response } = result else {
            panic!("the challenge must produce a challenge response");
        };
        assert_eq!(response.status, 200);
        assert_eq!(response.body.as_bytes(), b"1616140317555161061");
    }

    #[tokio::test]
    async fn a_forged_signature_is_refused() {
        let echostr = encrypt_payload("1616140317555161061");
        let target = format!(
            "/v1/webhooks/wechat-kf/kf-main?msg_signature={}&timestamp=1700000000&nonce=nonce&echostr={}",
            "0000000000000000000000000000000000000000", echostr
        );
        assert_eq!(
            adapter(FakeTransport::new())
                .verify(&request("GET", &target, Vec::new()), &profile())
                .await,
            Err(WebhookReject::Unauthorized)
        );
    }

    #[tokio::test]
    async fn a_missing_configuration_is_unavailable_rather_than_unauthorized() {
        let target = "/v1/webhooks/wechat-kf/kf-main?msg_signature=x&timestamp=1&nonce=n&echostr=y";
        // An adapter that was never given the connection's configuration
        // cannot verify anything, and it must say so as unavailable rather
        // than pretend the request was forged.
        let adapter = Arc::new(WeChatKfWebhookAdapter::new(profile()));
        assert_eq!(
            adapter
                .verify(&request("GET", target, Vec::new()), &profile())
                .await,
            Err(WebhookReject::Unavailable)
        );
    }

    #[tokio::test]
    async fn a_callback_for_another_customer_service_account_is_refused() {
        // The adapter serves exactly one configured account. A callback for
        // another account must not be pulled into this connection.
        let config = crate::config::WeChatKfConfig::new(
            APPID,
            "synthetic-secret",
            TOKEN,
            AES_KEY,
            "wk-other",
        );
        let adapter = WeChatKfWebhookAdapter::with_transport(
            config,
            FakeTransport::new(),
            KfState::new(b"synthetic-secret".to_vec(), "kf-main"),
        );
        let encrypted = encrypt_payload(OFFICIAL_XML);
        let target = format!(
            "/v1/webhooks/wechat-kf/kf-main?msg_signature={}&timestamp=1700000000&nonce=nonce",
            signature("1700000000", "nonce", &encrypted)
        );
        let result = adapter
            .verify(
                &request("POST", &target, event_body_with(&encrypted)),
                &profile(),
            )
            .await;
        assert_eq!(result, Err(WebhookReject::Unauthorized));
    }

    #[tokio::test]
    async fn the_official_event_is_verified_decrypted_and_pulled() {
        let transport = FakeTransport::new();
        transport.pages.lock().unwrap().push(SyncedPage {
            messages: vec![customer_message()],
            next_cursor: Some("cursor-1".into()),
            has_more: false,
        });
        let encrypted = encrypt_payload(OFFICIAL_XML);
        let target = format!(
            "/v1/webhooks/wechat-kf/kf-main?msg_signature={}&timestamp=1700000000&nonce=nonce",
            signature("1700000000", "nonce", &encrypted)
        );
        let result = adapter(transport.clone())
            .verify(
                &request("POST", &target, event_body_with(&encrypted)),
                &profile(),
            )
            .await
            .unwrap();
        let VerifiedRequest::Events {
            events, ignored, ..
        } = result
        else {
            panic!("the event callback must produce events");
        };
        assert_eq!(events.len(), 1);
        assert_eq!(ignored, 0);
        assert_eq!(events[0].body.as_bytes(), b"hello");
        // The official pull presented the encrypted callback token and the
        // customer-service account id.
        let pulls = transport.pulls.lock().unwrap();
        assert_eq!(pulls.len(), 1);
        assert_eq!(pulls[0].0, "wk1");
        assert_eq!(pulls[0].1, "ENCtoken");
    }

    #[tokio::test]
    async fn a_tampered_ciphertext_is_refused() {
        // Sign the original ciphertext but send a different one.
        let original = encrypt_payload(OFFICIAL_XML);
        let tampered = encrypt_payload("<xml><Event>other</Event></xml>");
        let target = format!(
            "/v1/webhooks/wechat-kf/kf-main?msg_signature={}&timestamp=1700000000&nonce=nonce",
            signature("1700000000", "nonce", &original)
        );
        let body = event_body_with(&tampered);
        let result = adapter(FakeTransport::new())
            .verify(&request("POST", &target, body), &profile())
            .await;
        assert_eq!(result, Err(WebhookReject::Unauthorized));
    }

    #[tokio::test]
    async fn a_callback_signed_for_another_tenant_is_refused() {
        let encrypted = encrypt_payload(OFFICIAL_XML);
        // A signature computed with a different token must not verify.
        let mut values = ["otherToken", "1700000000", "nonce", encrypted.as_str()];
        values.sort_unstable();
        let wrong = hex::encode(sha1::Sha1::digest(values.concat()));
        let target = format!(
            "/v1/webhooks/wechat-kf/kf-main?msg_signature={}&timestamp=1700000000&nonce=nonce",
            wrong
        );
        let result = adapter(FakeTransport::new())
            .verify(
                &request("POST", &target, event_body_with(&encrypted)),
                &profile(),
            )
            .await;
        assert_eq!(result, Err(WebhookReject::Unauthorized));
    }

    #[tokio::test]
    async fn a_callback_without_a_new_message_is_acknowledged_without_events() {
        let encrypted = encrypt_payload(OFFICIAL_XML);
        let target = format!(
            "/v1/webhooks/wechat-kf/kf-main?msg_signature={}&timestamp=1700000000&nonce=nonce",
            signature("1700000000", "nonce", &encrypted)
        );
        let result = adapter(FakeTransport::new())
            .verify(
                &request("POST", &target, event_body_with(&encrypted)),
                &profile(),
            )
            .await
            .unwrap();
        let VerifiedRequest::Events {
            events, ignored, ..
        } = result
        else {
            panic!("the event callback must produce events");
        };
        assert!(events.is_empty());
        assert_eq!(ignored, 1);
    }
}
