//! Owner-operated WhatsApp Cloud callback gateway.
//!
//! This crate is a **separate process** from `emo-daemon`. It owns the public
//! edge that Meta pushes webhooks to, and forwards each request, untouched, to
//! the daemon's private `0600` Unix-domain socket.
//!
//! The boundary this crate preserves:
//!
//! - The daemon never binds a TCP listener. The gateway may, but only on
//!   loopback, and only while the owner explicitly runs it.
//! - The gateway verifies Meta's `X-Hub-Signature-256` over the untouched raw
//!   body before forwarding, so a forged request never reaches the daemon.
//! - The gateway forwards the original method, the complete query string, the
//!   untouched body bytes, and the signature header. It never parses,
//!   re-serializes, or reorders the payload.
//! - The gateway writes no body, phone number, token, cookie, or query value
//!   to any log, file, or crash artifact. Its access log carries metadata
//!   only: method, path, status, byte count.
//! - The gateway never relays outbound. It is not a proxy for Meta's Graph
//!   API and it holds no Meta credential.
//!
//! What the gateway does **not** do: it does not start a tunnel, does not
//! register a webhook with Meta, does not manage DNS or certificates, and
//! does not own any public infrastructure. A `cloudflared` recipe is
//! documentation only and is never launched automatically.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixStream};
use zeroize::Zeroizing;

/// Upper bound on the request head (request line plus headers).
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Upper bound on the forwarded body.
const MAX_BODY_BYTES: usize = 1024 * 1024;
/// Upper bound on the daemon's response body.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Deadline for one complete forward to the daemon's private socket.
const FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Deadline for reading one TLS connection's request.
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Header names the daemon uses to authenticate a local forwarder.
pub const GATEWAY_TOKEN_HEADER: &str = "x-emo-gateway-token";
/// Meta's raw-body signature header.
pub const SIGNATURE_HEADER: &str = "x-hub-signature-256";
/// Meta's app-secret header, sent by some Meta webhook configurations.
pub const APP_SECRET_HEADER: &str = "x-hub-app-secret";

/// Headers the gateway owns rather than copies.
///
/// The daemon's private socket rejects a request that carries any of these
/// twice, and it rejects `transfer-encoding` outright. Meta's own POST
/// carries `content-length`, so copying it and then adding another one would
/// make every real callback fail as a malformed request. These are hop-by-hop
/// headers: they describe one connection, not the message, so the gateway
/// replaces them rather than forwarding them.
const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "content-length",
    "expect",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// The local configuration of one gateway process.
///
/// Nothing here is a Meta credential the gateway acts on. The app secret is
/// used only to verify Meta's own signature on an inbound callback.
#[derive(Clone)]
pub struct GatewayConfig {
    /// The public path this gateway serves, for example `/whatsapp`.
    pub public_path: String,
    /// The webhook connection id this gateway serves.
    ///
    /// The daemon's private socket routes on `/v1/webhooks/<channel>/<id>`.
    /// The public path is the owner's choice and is not the daemon's route,
    /// so the gateway rewrites the public path into the daemon's private
    /// route. This id names the connection the callback belongs to.
    pub connection_id: String,
    /// The daemon's private socket path (`run/webhook.sock`).
    pub socket_path: PathBuf,
    /// The local forwarder token shared with the daemon.
    pub gateway_token: Zeroizing<String>,
    /// The Meta app secret used to verify `X-Hub-Signature-256`.
    pub app_secret: Zeroizing<String>,
    /// The loopback address and port to listen on.
    pub listen: SocketAddr,
    /// Optional per-connection and total deadline overrides, in seconds.
    pub max_connections: usize,
}

impl std::fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("public_path", &self.public_path)
            .field("connection_id", &self.connection_id)
            .field("socket_path", &self.socket_path)
            .field("gateway_token", &"<redacted>")
            .field("app_secret", &"<redacted>")
            .field("listen", &self.listen)
            .field("max_connections", &self.max_connections)
            .finish()
    }
}

impl GatewayConfig {
    /// The only address the gateway may bind.
    ///
    /// A public bind would make emo the operator of a public listener, which
    /// the product boundary forbids. The owner reaches the loopback listener
    /// through their own edge (a reverse proxy, a tunnel, or a host-level
    /// port forward), and that edge is theirs, not emo's.
    pub fn loopback(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    /// Validate the configuration without touching the network.
    pub fn validate(&self) -> io::Result<()> {
        if !self.public_path.starts_with('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "gateway public path must start with '/'",
            ));
        }
        if self.public_path.len() > 512 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "gateway public path is too long",
            ));
        }
        if self.gateway_token.is_empty() || self.gateway_token.len() > 4096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "gateway token must be a non-empty bounded value",
            ));
        }
        if self.app_secret.is_empty() || self.app_secret.len() > 4096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "app secret must be a non-empty bounded value",
            ));
        }
        if !self.listen.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the gateway may only bind a loopback address",
            ));
        }
        if self.max_connections == 0 || self.max_connections > 4_096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "gateway connection limit is outside its allowed range",
            ));
        }
        if self.connection_id.is_empty()
            || self.connection_id.len() > 128
            || !self.connection_id.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':')
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "gateway connection id must be a bounded identifier",
            ));
        }
        Ok(())
    }

    /// The daemon's private route for this gateway's callbacks.
    ///
    /// The daemon's socket routes on `/v1/webhooks/<channel>/<connection-id>`.
    /// The public path is the owner's choice, so the gateway rewrites it here
    /// instead of forwarding Meta's original path. Meta's public path never
    /// reaches the daemon, and no other connection's route can be reached
    /// through this gateway.
    pub fn daemon_target(&self, query: &str) -> String {
        let mut target = format!("/v1/webhooks/whatsapp/{}", self.connection_id);
        if !query.is_empty() {
            target.push('?');
            target.push_str(query);
        }
        target
    }
}

/// The TLS material the owner supplies.
///
/// The gateway never generates a certificate for a public name and never
/// ships one. The owner provides a CA-issued certificate (or a
/// Cloudflare Origin CA certificate, which only Cloudflare's edge trusts) and
/// its private key.
pub struct TlsMaterial {
    pub certificate_chain: Vec<u8>,
    pub private_key: Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for TlsMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsMaterial")
            .field("certificate_chain_bytes", &self.certificate_chain.len())
            .field("private_key", &"<redacted>")
            .finish()
    }
}

/// Read the owner's TLS material from disk.
///
/// The files are read once at startup and the private key is held in a
/// zeroizing buffer. Nothing is written, copied, or logged.
pub fn read_tls_material(
    certificate_path: &Path,
    private_key_path: &Path,
) -> io::Result<TlsMaterial> {
    let certificate_chain = std::fs::read(certificate_path)?;
    let private_key = Zeroizing::new(std::fs::read(private_key_path)?);
    if certificate_chain.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "gateway certificate file is empty",
        ));
    }
    if private_key.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "gateway private key file is empty",
        ));
    }
    Ok(TlsMaterial {
        certificate_chain,
        private_key,
    })
}

/// Build the rustls server configuration from the owner's material.
pub fn server_config(material: &TlsMaterial) -> io::Result<rustls::ServerConfig> {
    let mut reader = io::BufReader::new(&material.certificate_chain[..]);
    let chain: Vec<rustls::pki_types::CertificateDer<'static>> = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "gateway certificate file is not a readable PEM chain",
            )
        })?;
    if chain.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "gateway certificate file contains no certificate",
        ));
    }
    let mut reader = io::BufReader::new(&material.private_key[..]);
    let key = rustls_pemfile::private_key(&mut reader)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "gateway private key file is not a readable PEM key",
            )
        })?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "gateway private key file contains no key",
            )
        })?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "unsupported TLS version"))?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "gateway certificate and private key do not form a usable pair",
            )
        })?;
    Ok(config)
}

/// One parsed inbound HTTP request.
#[derive(Debug)]
pub struct InboundRequest {
    pub method: String,
    pub target: String,
    pub headers: HashMap<String, String>,
    pub body: Zeroizing<Vec<u8>>,
}

impl InboundRequest {
    /// The header value for `name`, matched case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// The outcome of one forwarded request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForwardOutcome {
    pub status: u16,
    pub body_bytes: usize,
}

/// A forwarded response, ready to write back to Meta.
#[derive(Debug)]
pub struct ForwardResponse {
    pub status: u16,
    pub body: Zeroizing<Vec<u8>>,
    pub content_type: String,
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Response",
    }
}

impl ForwardResponse {
    fn json(status: u16, body: &'static str) -> Self {
        Self {
            status,
            body: Zeroizing::new(body.as_bytes().to_vec()),
            content_type: "application/json".to_owned(),
        }
    }

    fn bad_request() -> Self {
        Self::json(400, "{\"error\":\"bad_request\"}")
    }

    fn unauthorized() -> Self {
        Self::json(401, "{\"error\":\"unauthorized\"}")
    }

    fn not_found() -> Self {
        Self::json(404, "{\"error\":\"not_found\"}")
    }

    fn too_large() -> Self {
        Self::json(413, "{\"error\":\"payload_too_large\"}")
    }

    fn unavailable() -> Self {
        Self::json(503, "{\"error\":\"unavailable\"}")
    }

    /// Render the response as an HTTP/1.1 message.
    pub fn to_http(&self) -> Vec<u8> {
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.status,
            reason(self.status),
            self.content_type,
            self.body.len()
        );
        let mut out = head.into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

/// Verify Meta's raw-body signature.
///
/// The signature is `sha256=<hex>` over the untouched body, keyed with the
/// Meta app secret. The comparison is constant-time.
pub fn verify_signature(app_secret: &[u8], body: &[u8], header: &str) -> bool {
    let Some(signature) = header.strip_prefix("sha256=") else {
        return false;
    };
    if signature.len() != 64 || !signature.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    let mut mac =
        Hmac::<Sha256>::new_from_slice(app_secret).expect("HMAC accepts every key length");
    mac.update(body);
    let expected = hex::encode(mac.finalize().into_bytes());
    // Constant-time comparison over equal-length hex strings.
    use subtle::ConstantTimeEq;
    expected.as_bytes().ct_eq(signature.as_bytes()).into()
}

/// Parse one HTTP/1.1 request from a byte stream.
///
/// The parser is deliberately strict: it rejects a request with a body whose
/// `Content-Length` disagrees with the bytes actually delivered, and it
/// rejects duplicate headers. Forwarding a request whose framing is ambiguous
/// would let a proxy reinterpret what Meta signed.
pub fn parse_request(head: &[u8], body: &[u8]) -> Result<InboundRequest, ForwardResponse> {
    let header_text = std::str::from_utf8(head).map_err(|_| ForwardResponse::bad_request())?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let version = parts.next().unwrap_or_default();
    if parts.next().is_some() || version != "HTTP/1.1" {
        return Err(ForwardResponse::bad_request());
    }
    if !matches!(method.as_str(), "GET" | "POST") {
        return Err(ForwardResponse::json(
            405,
            "{\"error\":\"method_not_allowed\"}",
        ));
    }
    if target.is_empty() || target.len() > 4096 {
        return Err(ForwardResponse::bad_request());
    }
    let mut headers = HashMap::new();
    let mut content_length: Option<usize> = None;
    for line in lines {
        // A real HTTP head ends with an empty segment after the final CRLF.
        // Skip it rather than treating it as a malformed header line.
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(ForwardResponse::bad_request());
        };
        let name = name.to_ascii_lowercase();
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-'))
            || value
                .bytes()
                .any(|byte| byte.is_ascii_control() && byte != b'\t')
        {
            return Err(ForwardResponse::bad_request());
        }
        if headers
            .insert(name.clone(), value.trim_matches([' ', '\t']).to_owned())
            .is_some()
        {
            return Err(ForwardResponse::bad_request());
        }
        if name == "content-length" {
            let parsed = value
                .trim()
                .parse::<usize>()
                .map_err(|_| ForwardResponse::bad_request())?;
            if content_length.replace(parsed).is_some() {
                return Err(ForwardResponse::bad_request());
            }
        }
        if name == "transfer-encoding" {
            return Err(ForwardResponse::bad_request());
        }
    }
    let content_length = content_length.unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return Err(ForwardResponse::too_large());
    }
    if content_length != body.len() {
        return Err(ForwardResponse::bad_request());
    }
    Ok(InboundRequest {
        method,
        target,
        headers,
        body: Zeroizing::new(body.to_vec()),
    })
}

/// The gateway's decision about one inbound request.
///
/// The gateway verifies Meta's signature before it forwards anything. A
/// request without a valid signature never reaches the daemon, so a forged
/// callback cannot occupy the daemon's queue or trigger a duplicate-replay
/// attempt.
pub fn verify_inbound(
    config: &GatewayConfig,
    request: &InboundRequest,
) -> Result<(), ForwardResponse> {
    if request.method == "GET" {
        // A GET challenge carries no body to sign. The daemon owns the
        // verify-token comparison, so the gateway forwards it unchanged.
        return Ok(());
    }
    let Some(signature) = request.header(SIGNATURE_HEADER) else {
        return Err(ForwardResponse::unauthorized());
    };
    if !verify_signature(config.app_secret.as_bytes(), &request.body, signature) {
        return Err(ForwardResponse::unauthorized());
    }
    Ok(())
}

/// Forward one request to the daemon's private socket.
///
/// The forwarded request preserves the original method, the query string, the
/// signature header, and the untouched body bytes. The daemon re-verifies the
/// signature as defense in depth.
///
/// Two things are deliberately *not* copied from Meta's request:
///
/// - **The public path.** The daemon's socket routes on
///   `/v1/webhooks/whatsapp/<connection-id>`. Meta's public path is the
///   owner's choice, so the gateway rewrites it into the daemon's route.
///   Forwarding it unchanged would make every callback unroutable.
/// - **Hop-by-hop headers.** The daemon rejects a request that carries the
///   same header twice, and rejects `transfer-encoding` outright. Meta's own
///   POST carries `content-length`, so copying it and then adding another one
///   would make every real callback fail as malformed. The gateway owns
///   `content-length` and `connection` and writes exactly one of each.
pub async fn forward(
    config: &GatewayConfig,
    request: &InboundRequest,
) -> Result<ForwardResponse, ForwardResponse> {
    // Split the public target into its path and its query. The path is
    // replaced by the daemon's route; the query is preserved exactly,
    // because Meta's GET challenge carries its parameters there.
    let (public_path, query) = match request.target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (request.target.as_str(), ""),
    };
    if public_path != config.public_path {
        return Err(ForwardResponse::not_found());
    }
    let target = config.daemon_target(query);
    let mut head = format!("{} {} HTTP/1.1\r\n", request.method, target);
    for (name, value) in &request.headers {
        // The gateway token is the gateway's own credential toward the
        // daemon. It is not the Meta signature and must not replace it.
        if name.eq_ignore_ascii_case(GATEWAY_TOKEN_HEADER) {
            continue;
        }
        // Hop-by-hop headers describe one connection, not the message. The
        // daemon rejects a duplicated header, so the gateway replaces them
        // rather than forwarding them.
        if HOP_BY_HOP_HEADERS
            .iter()
            .any(|hop| name.eq_ignore_ascii_case(hop))
        {
            continue;
        }
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str(GATEWAY_TOKEN_HEADER);
    head.push_str(": ");
    head.push_str(config.gateway_token.as_str());
    head.push_str("\r\n");
    // Exactly one content-length, and exactly one connection header. The
    // gateway owns both.
    head.push_str(&format!("Content-Length: {}\r\n", request.body.len()));
    head.push_str("Connection: close\r\n\r\n");

    let forward = async {
        let mut stream = UnixStream::connect(&config.socket_path)
            .await
            .map_err(|_| ForwardResponse::unavailable())?;
        let mut wire = head.into_bytes();
        wire.extend_from_slice(&request.body);
        stream
            .write_all(&wire)
            .await
            .map_err(|_| ForwardResponse::unavailable())?;
        stream
            .flush()
            .await
            .map_err(|_| ForwardResponse::unavailable())?;

        let mut raw = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = stream
                .read(&mut chunk)
                .await
                .map_err(|_| ForwardResponse::unavailable())?;
            if read == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..read]);
            if raw.len() > MAX_RESPONSE_BYTES {
                return Err(ForwardResponse::unavailable());
            }
        }
        Ok::<_, ForwardResponse>(raw)
    };

    let raw = tokio::time::timeout(FORWARD_TIMEOUT, forward)
        .await
        .map_err(|_| ForwardResponse::unavailable())??;

    parse_response(&raw)
}

/// Parse the daemon's HTTP response.
fn parse_response(raw: &[u8]) -> Result<ForwardResponse, ForwardResponse> {
    let Some(split) = find_bytes(raw, b"\r\n\r\n") else {
        return Err(ForwardResponse::unavailable());
    };
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| ForwardResponse::unavailable())?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(ForwardResponse::unavailable)?;
    let mut content_type = "application/json".to_owned();
    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-type") {
            content_type = value.trim().to_owned();
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().ok();
        }
    }
    let body = raw[split + 4..].to_vec();
    if let Some(expected) = content_length
        && expected != body.len()
    {
        return Err(ForwardResponse::unavailable());
    }
    Ok(ForwardResponse {
        status,
        body: Zeroizing::new(body),
        content_type,
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Read one complete request from a stream.
///
/// The reader returns the head and the body separately so the body bytes are
/// forwarded exactly as they arrived, without re-serialization.
pub async fn read_request<S>(
    stream: &mut S,
    max_body_bytes: usize,
) -> Result<(Vec<u8>, Vec<u8>), ForwardResponse>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut bytes = Zeroizing::new(Vec::with_capacity(4096));
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let read = tokio::time::timeout(READ_TIMEOUT, stream.read(&mut chunk))
            .await
            .map_err(|_| ForwardResponse::unavailable())?
            .map_err(|_| ForwardResponse::bad_request())?;
        if read == 0 {
            return Err(ForwardResponse::bad_request());
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > MAX_HEADER_BYTES + max_body_bytes {
            return Err(ForwardResponse::too_large());
        }
        if let Some(index) = find_bytes(&bytes, b"\r\n\r\n") {
            break index;
        }
    };
    let head = bytes[..header_end].to_vec();
    let head_text = std::str::from_utf8(&head).map_err(|_| ForwardResponse::bad_request())?;
    let content_length = head_text
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > max_body_bytes {
        return Err(ForwardResponse::too_large());
    }
    let body_start = header_end + 4;
    let expected = body_start
        .checked_add(content_length)
        .ok_or_else(ForwardResponse::bad_request)?;
    while bytes.len() < expected {
        let read = tokio::time::timeout(READ_TIMEOUT, stream.read(&mut chunk))
            .await
            .map_err(|_| ForwardResponse::unavailable())?
            .map_err(|_| ForwardResponse::bad_request())?;
        if read == 0 {
            return Err(ForwardResponse::bad_request());
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > MAX_HEADER_BYTES + max_body_bytes {
            return Err(ForwardResponse::too_large());
        }
    }
    let body = bytes[body_start..expected].to_vec();
    Ok((head, body))
}

/// Handle one request on an established TLS stream.
///
/// `serve_one` is the whole gateway request path: parse, verify, forward,
/// answer. It is exposed so a test can drive it over a loopback socket
/// without a public listener.
pub async fn serve_one<S>(
    config: &GatewayConfig,
    stream: &mut S,
) -> Result<ForwardResponse, ForwardResponse>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (head, body) = read_request(stream, MAX_BODY_BYTES).await?;
    let request = parse_request(&head, &body)?;
    // The public-path check and the rewrite into the daemon's route both live
    // in `forward`, so there is exactly one definition of which request is
    // routable.
    verify_inbound(config, &request)?;
    let response = forward(config, &request).await?;
    Ok(response)
}

/// Run the gateway until the process is asked to stop.
///
/// The listener binds loopback only. The caller owns the TLS acceptor.
pub async fn serve(
    config: GatewayConfig,
    tls: Arc<rustls::ServerConfig>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> io::Result<()> {
    config.validate()?;
    let listener = TcpListener::bind(config.listen).await?;
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    let config = Arc::new(config);
    let semaphore = Arc::new(tokio::sync::Semaphore::new(config.max_connections));
    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_ok() && *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else {
                    continue;
                };
                let Ok(permit) = semaphore.clone().try_acquire_owned() else {
                    // Backpressure at the edge: refuse rather than queue.
                    continue;
                };
                let acceptor = acceptor.clone();
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    let _permit = permit;
                    let Ok(mut tls_stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    let response = match serve_one(&config, &mut tls_stream).await {
                        Ok(response) => response,
                        Err(response) => response,
                    };
                    let _ = tls_stream.write_all(&response.to_http()).await;
                    let _ = tls_stream.flush().await;
                });
            }
        }
    }
    Ok(())
}

/// Metadata-only access log line.
///
/// The gateway logs no body, no phone number, no token, no cookie, and no
/// query value. The path is the configured public path, and the query string
/// is never included.
pub fn access_line(method: &str, status: u16, body_bytes: usize) -> String {
    format!("gateway request method={method} status={status} body_bytes={body_bytes}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> GatewayConfig {
        GatewayConfig {
            public_path: "/whatsapp".to_owned(),
            connection_id: "wa-main".to_owned(),
            socket_path: PathBuf::from("/tmp/webhook.sock"),
            gateway_token: Zeroizing::new("synthetic-gateway-token".to_owned()),
            app_secret: Zeroizing::new("synthetic-app-secret".to_owned()),
            listen: GatewayConfig::loopback(8443),
            max_connections: 64,
        }
    }

    fn signature(secret: &[u8], body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("hmac accepts any key");
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    #[test]
    fn a_signature_over_the_untouched_body_is_required() {
        let secret = b"synthetic-app-secret";
        let body = br#"{"object":"whatsapp_business_account"}"#;
        let header = signature(secret, body);
        assert!(verify_signature(secret, body, &header));
        // A tampered body fails.
        assert!(!verify_signature(
            secret,
            br#"{"object":"whatsapp_business_account "}"#,
            &header
        ));
        // A wrong secret fails.
        assert!(!verify_signature(b"other-secret", body, &header));
        // A malformed header fails.
        assert!(!verify_signature(secret, body, "sha256=nothex"));
        assert!(!verify_signature(secret, body, "md5=abc"));
        assert!(!verify_signature(secret, body, ""));
    }

    #[test]
    fn the_configuration_only_permits_a_loopback_bind() {
        let mut public = config();
        public.validate().unwrap();
        public.listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8443);
        assert!(public.validate().is_err());
        public.listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 8443);
        assert!(public.validate().is_err());
    }

    #[test]
    fn the_configuration_requires_a_bounded_token_and_secret() {
        let mut no_token = config();
        no_token.gateway_token = Zeroizing::new(String::new());
        assert!(no_token.validate().is_err());
        let mut no_secret = config();
        no_secret.app_secret = Zeroizing::new(String::new());
        assert!(no_secret.validate().is_err());
        let mut no_path = config();
        no_path.public_path = "whatsapp".to_owned();
        assert!(no_path.validate().is_err());
    }

    #[test]
    fn a_request_keeps_its_untouched_body_and_query() {
        let body = br#"{"object":"whatsapp_business_account"}"#;
        let head = format!(
            "POST /whatsapp?hub.mode=subscribe HTTP/1.1\r\nHost: example.test\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let request = parse_request(head.as_bytes(), body).unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, "/whatsapp?hub.mode=subscribe");
        assert_eq!(&*request.body, body);
    }

    #[test]
    fn a_request_with_mismatched_framing_is_refused() {
        let head = b"POST /whatsapp HTTP/1.1\r\nContent-Length: 5\r\n\r\n";
        assert!(parse_request(head, b"{}").is_err());
        let head = b"POST /whatsapp HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert!(parse_request(head, b"").is_err());
        let head = b"POST /whatsapp HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n";
        assert!(parse_request(head, b"").is_err());
        let head = b"DELETE /whatsapp HTTP/1.1\r\n\r\n";
        assert!(parse_request(head, b"").is_err());
    }

    #[test]
    fn an_unsigned_post_is_never_forwarded() {
        let config = config();
        let body = br#"{"object":"whatsapp_business_account"}"#;
        let head = format!(
            "POST /whatsapp HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let request = parse_request(head.as_bytes(), body).unwrap();
        assert!(verify_inbound(&config, &request).is_err());
        // A correctly signed POST passes.
        let mut request = request;
        request.headers.insert(
            SIGNATURE_HEADER.to_owned(),
            signature(config.app_secret.as_bytes(), body),
        );
        assert!(verify_inbound(&config, &request).is_ok());
    }

    #[test]
    fn the_access_log_carries_no_body_or_query() {
        let line = access_line("POST", 200, 42);
        assert!(line.contains("status=200"));
        assert!(line.contains("body_bytes=42"));
        assert!(!line.contains("hub.mode"));
        assert!(!line.contains("verify_token"));
    }
}
