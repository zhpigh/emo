use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use emo_core::SecretBytes;
use zeroize::Zeroizing;

use crate::config::WebhookListenerConfig;
use crate::model::{
    AckResponse, ContentScope, RawWebhookRequest, VerifiedRequest, WebhookCapability, WebhookReject,
};
use crate::queue::{
    BoundedDedup, DedupConfig, DedupReservation, EventAcceptance, EventAcceptanceHandle,
    EventQueue, PendingWebhookEvent, QueuePushError,
};
use crate::registry::WebhookRegistry;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

struct Shared {
    registry: WebhookRegistry,
    token: SecretBytes,
    queue: EventQueue,
    dedup: Arc<BoundedDedup>,
    max_body_bytes: usize,
    verify_timeout: Duration,
    accept_timeout: Duration,
    accepting: Arc<AtomicBool>,
}

struct ListenerStateGuard {
    accepting: Arc<AtomicBool>,
    closed_tx: watch::Sender<bool>,
}

impl Drop for ListenerStateGuard {
    fn drop(&mut self) {
        self.accepting.store(false, Ordering::Release);
        let _ = self.closed_tx.send(true);
    }
}

/// The only Webhook listener in emo's foundation. It is a Unix domain socket in
/// the daemon's private run directory, not a TCP port. A stale socket cannot be
/// squatted on a reusable loopback port, and filesystem permissions restrict it
/// to the same OS user as the daemon.
pub struct WebhookServer {
    socket_path: PathBuf,
    socket_identity: (u64, u64),
    shutdown_tx: watch::Sender<bool>,
    closed_rx: watch::Receiver<bool>,
    join: Option<JoinHandle<io::Result<()>>>,
    accepting: Arc<AtomicBool>,
    pub inbound: mpsc::Receiver<PendingWebhookEvent>,
}

impl std::fmt::Debug for WebhookServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookServer")
            .field("socket_path", &self.socket_path)
            .field("accepting", &self.accepting.load(Ordering::Acquire))
            .finish()
    }
}

impl WebhookServer {
    pub async fn start(
        config: WebhookListenerConfig,
        registry: WebhookRegistry,
        socket_path: impl Into<PathBuf>,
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
            || config.verify_timeout.is_zero()
            || config.verify_timeout > Duration::from_secs(60)
            || config.accept_timeout.is_zero()
            || config.accept_timeout > Duration::from_secs(60)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "webhook listener limits are outside their allowed range",
            ));
        }
        let socket_path = socket_path.into();
        if socket_path.exists() {
            std::fs::remove_file(&socket_path)?;
        }
        let listener = UnixListener::bind(&socket_path)?;
        set_socket_permissions(&socket_path)?;
        let socket_identity = socket_identity(&socket_path)?;
        if Instant::now().checked_add(config.accept_timeout).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "webhook acceptance timeout overflows the clock",
            ));
        }
        let (queue, inbound) = EventQueue::new(config.queue_capacity);
        let dedup = Arc::new(BoundedDedup::new(
            DedupConfig {
                capacity: config.dedup_capacity,
                ttl: config.dedup_ttl,
            },
            config.gateway_token.as_bytes(),
        ));
        let accepting = Arc::new(AtomicBool::new(true));
        let shared = Arc::new(Shared {
            registry,
            token: config.gateway_token,
            queue,
            dedup,
            max_body_bytes: config.max_body_bytes,
            verify_timeout: config.verify_timeout,
            accept_timeout: config.accept_timeout,
            accepting: Arc::clone(&accepting),
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (closed_tx, closed_rx) = watch::channel(false);
        let accept_shared = Arc::clone(&shared);
        let semaphore = Arc::new(Semaphore::new(config.max_concurrent_connections));
        let join = tokio::spawn(async move {
            let _state_guard = ListenerStateGuard {
                accepting: Arc::clone(&accept_shared.accepting),
                closed_tx,
            };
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
                        let (stream, _) = match accepted {
                            Ok(accepted) => accepted,
                            Err(_) => return Err(io::Error::other("webhook accept failed")),
                        };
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
                                )
                                .await;
                            }
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
            connections.shutdown().await;
            Ok(())
        });
        Ok(Self {
            socket_path,
            socket_identity,
            shutdown_tx,
            closed_rx,
            join: Some(join),
            accepting,
            inbound,
        })
    }

    pub fn local_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn take_inbound(&mut self) -> mpsc::Receiver<PendingWebhookEvent> {
        let (_, replacement) = mpsc::channel(1);
        std::mem::replace(&mut self.inbound, replacement)
    }

    pub fn set_accepting(&self, accepting: bool) {
        self.accepting.store(accepting, Ordering::Release);
    }

    pub async fn wait_closed(&mut self) {
        while !*self.closed_rx.borrow() {
            if self.closed_rx.changed().await.is_err() {
                break;
            }
        }
    }

    pub async fn shutdown(mut self) -> io::Result<()> {
        self.accepting.store(false, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
        let join = self.join.take().expect("webhook task is present");
        join.await.map_err(io::Error::other)??;
        remove_owned_socket(&self.socket_path, self.socket_identity);
        Ok(())
    }
}

#[cfg(unix)]
fn socket_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn socket_identity(_path: &Path) -> io::Result<(u64, u64)> {
    Ok((0, 0))
}

fn remove_owned_socket(path: &Path, identity: (u64, u64)) {
    #[cfg(unix)]
    if socket_identity(path).is_ok_and(|current| current == identity) {
        let _ = std::fs::remove_file(path);
    }
    #[cfg(not(unix))]
    let _ = (path, identity);
}

impl Drop for WebhookServer {
    fn drop(&mut self) {
        self.accepting.store(false, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
        if let Some(join) = self.join.take() {
            join.abort();
        }
        // Do not unlink by path from Drop: the daemon's home-lock owner handles
        // cleanup. A replacement listener may already own this pathname.
    }
}

async fn serve_connection(
    mut stream: UnixStream,
    shared: Arc<Shared>,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let request =
        match tokio::time::timeout(IO_TIMEOUT, read_request(&mut stream, shared.max_body_bytes))
            .await
        {
            Ok(Ok(request)) => request,
            Ok(Err(_)) | Err(_) => {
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
    let effective = profile
        .capabilities
        .effective(&profile.permissions, &adapter.implemented_capabilities());
    let verified = match tokio::time::timeout(
        shared.verify_timeout,
        adapter.verify(&request, profile),
    )
    .await
    {
        Ok(Ok(verified)) => verified,
        Ok(Err(WebhookReject::Unauthorized)) => return unauthorized(),
        Ok(Err(WebhookReject::BadPayload)) => return bad_request(),
        Ok(Err(WebhookReject::Unavailable)) | Err(_) => return unavailable(),
    };
    match verified {
        VerifiedRequest::Challenge { response }
            if response.status >= 200 && response.status < 300 =>
        {
            if !effective.contains(&WebhookCapability::Challenge) {
                return capability_forbidden();
            }
            response
        }
        VerifiedRequest::Event { event, ack } => {
            dispatch_events(
                shared,
                channel,
                connection_id,
                effective,
                vec![*event],
                0,
                ack,
            )
            .await
        }
        VerifiedRequest::Events {
            events,
            ignored,
            ack,
        } => {
            dispatch_events(
                shared,
                channel,
                connection_id,
                effective,
                events,
                ignored,
                ack,
            )
            .await
        }
        VerifiedRequest::Challenge { .. } => bad_request(),
    }
}

async fn dispatch_events(
    shared: &Shared,
    channel: &str,
    connection_id: &str,
    effective: Vec<WebhookCapability>,
    events: Vec<crate::model::WebhookEvent>,
    ignored: usize,
    ack: AckResponse,
) -> AckResponse {
    // A verified batch may legitimately contain only items the adapter does
    // not forward, such as delivery-status callbacks. It is acknowledged
    // without enqueueing anything. A batch with nothing verified is malformed.
    if ack.status < 200 || ack.status >= 300 || (events.is_empty() && ignored == 0) {
        return bad_request();
    }
    if !effective.contains(&WebhookCapability::InboundEvent)
        || events.iter().any(|event| {
            event.validate().is_err()
                || event.envelope.channel != channel
                || event.envelope.connection_id != connection_id
                || event.envelope.content_scope != ContentScope::MemoryOnly
                || !event
                    .envelope
                    .capabilities
                    .contains(&WebhookCapability::InboundEvent)
                || event
                    .envelope
                    .capabilities
                    .iter()
                    .any(|capability| !effective.contains(capability))
        })
    {
        return if !effective.contains(&WebhookCapability::InboundEvent) {
            capability_forbidden()
        } else {
            bad_request()
        };
    }

    // One absolute deadline covers the complete batch acceptance wait. The pump
    // owns final dedup commit/rollback; HTTP can cancel only work that the pump
    // has not started. A duplicate in a retried batch is already accepted.
    let deadline = Instant::now() + shared.accept_timeout;
    // A policy rejection of one event must not starve the rest of a verified
    // batch: later events are still offered so accepted ones commit to dedup
    // and a platform retry re-offers only the rejected event. The response
    // stays non-success so the gateway never reports the rejection as accepted.
    let mut rejected = false;
    for event in events {
        loop {
            if Instant::now() >= deadline {
                return unavailable();
            }
            match shared
                .dedup
                .reserve(connection_id, &event.envelope.event_id)
            {
                DedupReservation::Duplicate => break,
                DedupReservation::Backpressure => {
                    return AckResponse::json(429, "{\"error\":\"dedup_busy\"}");
                }
                DedupReservation::InFlight(accepted) => {
                    match tokio::time::timeout_at(deadline.into(), accepted).await {
                        Ok(Ok(EventAcceptance::Accepted)) => break,
                        Ok(Ok(_)) | Ok(Err(_)) => continue,
                        Err(_) => return unavailable(),
                    }
                }
                DedupReservation::Reserved(reservation) => {
                    let (acceptance, accepted) =
                        EventAcceptanceHandle::new(Arc::clone(&shared.dedup), reservation);
                    let cancellation = acceptance.clone();
                    match shared.queue.try_push(event, acceptance) {
                        Ok(()) => match tokio::time::timeout_at(deadline.into(), accepted).await {
                            Ok(Ok(EventAcceptance::Accepted)) => break,
                            Ok(Ok(EventAcceptance::Rejected)) => {
                                rejected = true;
                                break;
                            }
                            Ok(Ok(EventAcceptance::Failed)) | Ok(Err(_)) => {
                                return unavailable();
                            }
                            Err(_) => {
                                cancellation.cancel_if_pending();
                                return unavailable();
                            }
                        },
                        Err(QueuePushError::Full) => {
                            cancellation.cancel_if_pending();
                            cancellation.finish(EventAcceptance::Failed);
                            return AckResponse::json(429, "{\"error\":\"queue_full\"}");
                        }
                        Err(QueuePushError::Closed) => {
                            cancellation.cancel_if_pending();
                            cancellation.finish(EventAcceptance::Failed);
                            return unavailable();
                        }
                    }
                }
            }
        }
    }
    if rejected {
        // Accepted siblings are committed; only the rejected event remains
        // retryable. Never acknowledge a batch containing a policy rejection.
        return policy_rejected();
    }
    ack
}

/// Parse the daemon's private webhook route.
///
/// The route is `/v1/webhooks/<channel>/<connection-id>`. The gateway
/// rewrites the owner's public path into this shape, so the two sides must
/// agree on it exactly.
pub fn webhook_path(target: &str) -> Option<(&str, &str)> {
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

fn capability_forbidden() -> AckResponse {
    AckResponse::json(403, "{\"error\":\"capability_forbidden\"}")
}

fn policy_rejected() -> AckResponse {
    AckResponse::json(403, "{\"error\":\"policy_rejected\"}")
}

fn unavailable() -> AckResponse {
    AckResponse::json(503, "{\"error\":\"unavailable\"}")
}

async fn read_request(
    stream: &mut UnixStream,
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
    let target = request_parts.next().ok_or_else(invalid_request)?.to_owned();
    let version = request_parts.next().ok_or_else(invalid_request)?;
    if request_parts.next().is_some() || version != "HTTP/1.1" {
        return Err(invalid_request());
    }
    let mut headers = HashMap::new();
    let mut content_length = None;
    let mut expect_continue = false;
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
        if name == "expect" {
            if !value.trim().eq_ignore_ascii_case("100-continue") {
                return Err(invalid_request());
            }
            expect_continue = true;
        }
    }
    let content_length = content_length.unwrap_or(0);
    if content_length > max_body_bytes {
        return Err(invalid_request());
    }
    if expect_continue {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        stream.flush().await?;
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
    mut stream: UnixStream,
    status: u16,
    body: &[u8],
    content_type: &str,
    retryable: bool,
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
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

#[cfg(unix)]
fn set_socket_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_socket_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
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

    #[tokio::test]
    async fn listener_state_guard_clears_accepting_and_signals_closed_on_early_return() {
        let accepting = Arc::new(AtomicBool::new(true));
        let (closed_tx, closed_rx) = watch::channel(false);
        {
            let _guard = ListenerStateGuard {
                accepting: Arc::clone(&accepting),
                closed_tx,
            };
            assert!(accepting.load(Ordering::Acquire));
        }
        assert!(!accepting.load(Ordering::Acquire));
        assert!(*closed_rx.borrow());
    }
}
