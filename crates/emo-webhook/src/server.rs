use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use emo_core::SecretBytes;
use zeroize::Zeroizing;

use crate::config::WebhookListenerConfig;
use crate::model::{
    AckResponse, ContentScope, RawWebhookRequest, VerifiedRequest, WebhookCapability, WebhookEvent,
    WebhookReject,
};
use crate::queue::{BoundedDedup, DedupConfig, DedupReservation, EventQueue, QueuePushError};
use crate::registry::WebhookRegistry;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

struct Shared {
    registry: WebhookRegistry,
    token: SecretBytes,
    queue: EventQueue,
    dedup: BoundedDedup,
    enqueue_lock: tokio::sync::Mutex<()>,
    max_body_bytes: usize,
    accepting: Arc<AtomicBool>,
}

/// The only listener in emo's webhook foundation. Its listen address is always
/// an OS-selected ephemeral port on `127.0.0.1`; there is no host or port
/// override and no `0.0.0.0` code path. Publishing the unpredictable port only
/// through the daemon's private run directory prevents other local OS users
/// from squatting a well-known port and capturing gateway payloads.
pub struct WebhookServer {
    local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    join: Option<JoinHandle<io::Result<()>>>,
    accepting: Arc<AtomicBool>,
    pub inbound: mpsc::Receiver<WebhookEvent>,
}

impl std::fmt::Debug for WebhookServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookServer")
            .field("local_addr", &self.local_addr)
            .field("accepting", &self.accepting.load(Ordering::Acquire))
            .finish()
    }
}

impl WebhookServer {
    pub async fn start(
        config: WebhookListenerConfig,
        registry: WebhookRegistry,
    ) -> io::Result<Self> {
        if config.gateway_token.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "webhook gateway token is empty",
            ));
        }
        if config.queue_capacity == 0
            || config.queue_capacity > 65_536
            || config.dedup_capacity == 0
            || config.dedup_capacity > 1_000_000
            || config.max_body_bytes == 0
            || config.max_body_bytes > 16 * 1024 * 1024
            || config.dedup_ttl.is_zero()
            || config.dedup_ttl > Duration::from_secs(24 * 60 * 60)
            || config.max_concurrent_connections == 0
            || config.max_concurrent_connections > 4_096
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "webhook listener limits are outside their allowed range",
            ));
        }
        let listener =
            TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
        let local_addr = listener.local_addr()?;
        let (queue, inbound) = EventQueue::new(config.queue_capacity);
        let dedup = BoundedDedup::new(
            DedupConfig {
                capacity: config.dedup_capacity,
                ttl: config.dedup_ttl,
            },
            config.gateway_token.as_bytes(),
        );
        let accepting = Arc::new(AtomicBool::new(true));
        let shared = Arc::new(Shared {
            registry,
            token: config.gateway_token,
            queue,
            dedup,
            enqueue_lock: tokio::sync::Mutex::new(()),
            max_body_bytes: config.max_body_bytes,
            accepting: Arc::clone(&accepting),
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let accept_shared = Arc::clone(&shared);
        let semaphore = Arc::new(Semaphore::new(config.max_concurrent_connections));
        let join = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            let mut shutdown = shutdown_rx;
            loop {
                tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_ok() && *shutdown.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let (stream, peer) = accepted?;
                        if !peer.ip().is_loopback() {
                            continue;
                        }
                        let shared = Arc::clone(&accept_shared);
                        let semaphore = Arc::clone(&semaphore);
                        connections.spawn(async move {
                            if let Ok(permit) = semaphore.try_acquire_owned() {
                                serve_connection(stream, shared, permit).await;
                            } else {
                                let _ = write_response(
                                    stream,
                                    503,
                                    b"{\"error\":\"unavailable\"}",
                                    "application/json",
                                    true,
                                ).await;
                            }
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
            accept_shared.accepting.store(false, Ordering::Release);
            connections.shutdown().await;
            Ok(())
        });
        Ok(Self {
            local_addr,
            shutdown_tx,
            join: Some(join),
            accepting,
            inbound,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn take_inbound(&mut self) -> mpsc::Receiver<WebhookEvent> {
        let (_, replacement) = mpsc::channel(1);
        std::mem::replace(&mut self.inbound, replacement)
    }

    pub fn set_accepting(&self, accepting: bool) {
        self.accepting.store(accepting, Ordering::Release);
    }

    pub async fn shutdown(mut self) -> io::Result<()> {
        self.accepting.store(false, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
        let join = self.join.take().expect("webhook task is present");
        join.await.map_err(io::Error::other)?
    }
}

impl Drop for WebhookServer {
    fn drop(&mut self) {
        self.accepting.store(false, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    shared: Arc<Shared>,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let request =
        match tokio::time::timeout(IO_TIMEOUT, read_request(&mut stream, shared.max_body_bytes))
            .await
        {
            Ok(Ok(request)) => request,
            Ok(Err(_)) => {
                let _ = write_response(
                    stream,
                    400,
                    b"{\"error\":\"bad_request\"}",
                    "application/json",
                    false,
                )
                .await;
                return;
            }
            Err(_) => {
                let _ = write_response(
                    stream,
                    400,
                    b"{\"error\":\"bad_request\"}",
                    "application/json",
                    false,
                )
                .await;
                return;
            }
        };
    let response = dispatch(&shared, request).await;
    let _ = write_response(
        stream,
        response.status,
        response.body.as_bytes(),
        response.content_type,
        matches!(response.status, 429 | 503),
    )
    .await;
}

async fn dispatch(shared: &Shared, request: RawWebhookRequest) -> AckResponse {
    if !shared.accepting.load(Ordering::Acquire) {
        return unavailable();
    }
    let Some((channel, connection_id)) = webhook_path(&request.target) else {
        return bad_request();
    };
    let Some(profile) = shared.registry.get(connection_id) else {
        return unauthorized();
    };
    if profile.channel != channel || !profile.enabled {
        return unauthorized();
    }
    let Some(supplied_token) = request.header("x-emo-gateway-token") else {
        return unauthorized();
    };
    if !shared
        .registry
        .authorize_gateway(supplied_token, &shared.token)
    {
        return unauthorized();
    }
    if profile.configured_status().0 != crate::model::ConnectionStatus::Ready {
        return unavailable();
    }
    let Some(adapter) = shared.registry.adapter(connection_id) else {
        return unavailable();
    };
    let verified = match adapter.verify(&request, profile).await {
        Ok(verified) => verified,
        Err(WebhookReject::Unauthorized) => return unauthorized(),
        Err(WebhookReject::BadPayload) => return bad_request(),
        Err(WebhookReject::Unavailable) => return unavailable(),
    };
    match verified {
        VerifiedRequest::Challenge { response }
            if response.status >= 200 && response.status < 300 =>
        {
            response
        }
        VerifiedRequest::Event { event, ack } => {
            if ack.status < 200 || ack.status >= 300 {
                return bad_request();
            }
            if event.validate().is_err()
                || event.envelope.channel != channel
                || event.envelope.connection_id != connection_id
                || event.envelope.content_scope != ContentScope::MemoryOnly
                || !event
                    .envelope
                    .capabilities
                    .contains(&WebhookCapability::InboundEvent)
            {
                return bad_request();
            }
            // Keep reservation and enqueue atomic with respect to duplicate
            // requests. Otherwise a concurrent duplicate could ACK before the
            // first request discovers that the queue is full or closed.
            let _enqueue_guard = shared.enqueue_lock.lock().await;
            let reservation = match shared
                .dedup
                .reserve(connection_id, &event.envelope.event_id)
            {
                DedupReservation::Duplicate => return ack,
                DedupReservation::Reserved(token) => token,
            };
            match shared.queue.try_push(*event) {
                Ok(()) => ack,
                Err(QueuePushError::Full) => {
                    shared.dedup.rollback(reservation);
                    AckResponse::json(429, "{\"error\":\"queue_full\"}")
                }
                Err(QueuePushError::Closed) => {
                    shared.dedup.rollback(reservation);
                    unavailable()
                }
            }
        }
        VerifiedRequest::Challenge { .. } => bad_request(),
    }
}

fn webhook_path(target: &str) -> Option<(&str, &str)> {
    let path = target.split('?').next().unwrap_or(target);
    let mut parts = path.strip_prefix("/v1/webhooks/")?.split('/');
    let channel = parts.next()?;
    let connection_id = parts.next()?;
    if channel.is_empty() || connection_id.is_empty() || parts.next().is_some() {
        return None;
    }
    Some((channel, connection_id))
}

fn unauthorized() -> AckResponse {
    AckResponse::json(401, "{\"error\":\"unauthorized\"}")
}

fn bad_request() -> AckResponse {
    AckResponse::json(400, "{\"error\":\"bad_request\"}")
}

fn unavailable() -> AckResponse {
    AckResponse::json(503, "{\"error\":\"unavailable\"}")
}

async fn read_request(
    stream: &mut TcpStream,
    max_body_bytes: usize,
) -> io::Result<RawWebhookRequest> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(1024));
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if bytes.len() > MAX_HEADER_BYTES {
            return Err(invalid_request());
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(invalid_request());
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(index) = find_bytes(&bytes, b"\r\n\r\n") {
            break index;
        }
    };
    if header_end > MAX_HEADER_BYTES {
        return Err(invalid_request());
    }
    let header_text = std::str::from_utf8(&bytes[..header_end]).map_err(|_| invalid_request())?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().ok_or_else(invalid_request)?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next().ok_or_else(invalid_request)?.to_owned();
    let raw_target = Zeroizing::new(request_parts.next().ok_or_else(invalid_request)?.to_owned());
    let target = raw_target
        .split('?')
        .next()
        .unwrap_or(&raw_target)
        .to_owned();
    let version = request_parts.next().ok_or_else(invalid_request)?;
    if request_parts.next().is_some() || version != "HTTP/1.1" {
        return Err(invalid_request());
    }
    let mut headers = HashMap::new();
    let mut content_length = None;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(invalid_request)?;
        let name = name.to_ascii_lowercase();
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-'))
            || value
                .bytes()
                .any(|byte| byte.is_ascii_control() && byte != b'\t')
        {
            return Err(invalid_request());
        }
        if headers
            .insert(
                name.clone(),
                value.trim_matches([' ', '\t']).as_bytes().to_vec(),
            )
            .is_some()
        {
            return Err(invalid_request());
        }
        if name == "content-length" {
            let raw = value.trim();
            let parsed = raw.parse::<usize>().map_err(|_| invalid_request())?;
            if content_length.replace(parsed).is_some() {
                return Err(invalid_request());
            }
        }
        if name == "transfer-encoding" {
            return Err(invalid_request());
        }
    }
    let content_length = content_length.unwrap_or(0);
    if content_length > max_body_bytes {
        return Err(invalid_request());
    }
    let body_start = header_end + 4;
    let expected = body_start
        .checked_add(content_length)
        .ok_or_else(invalid_request)?;
    while bytes.len() < expected {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(invalid_request());
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > MAX_HEADER_BYTES + max_body_bytes {
            return Err(invalid_request());
        }
    }
    let body = bytes[body_start..expected].to_vec();
    let headers = headers
        .into_iter()
        .map(|(name, value)| (name, SecretBytes::new(value)))
        .collect();
    Ok(RawWebhookRequest {
        method,
        target,
        headers,
        body: SecretBytes::new(body),
    })
}

fn invalid_request() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid webhook request")
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn write_response(
    mut stream: TcpStream,
    status: u16,
    body: &[u8],
    content_type: &str,
    retryable: bool,
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Response",
    };
    let retry_after = if retryable { "Retry-After: 1\r\n" } else { "" };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{retry_after}\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_parser_rejects_extra_segments_and_ignores_query() {
        assert_eq!(
            webhook_path("/v1/webhooks/douyin/conn-1?token=never-log"),
            Some(("douyin", "conn-1"))
        );
        assert_eq!(webhook_path("/v1/webhooks/douyin"), None);
        assert_eq!(webhook_path("/v1/webhooks/douyin/conn-1/extra"), None);
        assert_eq!(webhook_path("/other/douyin/conn-1"), None);
    }
}
