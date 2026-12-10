use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::config::is_loopback_host;

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub session_id: Option<String>,
    pub method: String,
    pub params: Value,
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct CdpClient {
    next_id: AtomicU64,
    ws_tx: mpsc::Sender<Message>,
    pending: PendingMap,
    op_timeout: Duration,
    io_tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl CdpClient {
    /// Connects to a local loopback CDP WebSocket endpoint (`ws://127.0.0.1:<port>/...`).
    /// Rejects any non-loopback or non-`ws` URL fail-closed.
    pub async fn connect(
        ws_url: &str,
        op_timeout: Duration,
    ) -> Result<(Self, mpsc::Receiver<CdpEvent>), String> {
        let parsed = validate_loopback_ws_url(ws_url)?;
        let (ws_stream, _) = tokio::time::timeout(
            op_timeout,
            tokio_tungstenite::connect_async(parsed.as_str()),
        )
        .await
        .map_err(|_| "timed out connecting to local CDP WebSocket".to_owned())?
        .map_err(|e| format!("failed to connect to local CDP WebSocket: {e}"))?;

        let (mut ws_write, mut ws_read) = ws_stream.split();
        let (ws_tx, mut ws_rx) = mpsc::channel::<Message>(256);
        let (event_tx, event_rx) = mpsc::channel::<CdpEvent>(512);
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));

        let pending_writer = Arc::clone(&pending);
        let writer_task = tokio::spawn(async move {
            while let Some(msg) = ws_rx.recv().await {
                if ws_write.send(msg).await.is_err() {
                    break;
                }
            }
            let _ = ws_write.close().await;
            fail_all_pending(&pending_writer, "CDP WebSocket writer closed").await;
        });

        let pending_reader = Arc::clone(&pending);
        let ws_tx_pong = ws_tx.clone();
        let reader_task = tokio::spawn(async move {
            while let Some(item) = ws_read.next().await {
                match item {
                    Ok(Message::Text(text)) => {
                        let Ok(val) = serde_json::from_str::<Value>(text.as_str()) else {
                            continue;
                        };
                        if let Some(id) = val.get("id").and_then(Value::as_u64) {
                            let waiter = pending_reader.lock().await.remove(&id);
                            if let Some(tx) = waiter {
                                let reply = if let Some(err) = val.get("error") {
                                    let msg = err
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("CDP command error");
                                    Err(msg.to_owned())
                                } else {
                                    Ok(val.get("result").cloned().unwrap_or(Value::Null))
                                };
                                let _ = tx.send(reply);
                            }
                        } else if let Some(method) = val.get("method").and_then(Value::as_str) {
                            let ev = CdpEvent {
                                session_id: val
                                    .get("sessionId")
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned),
                                method: method.to_owned(),
                                params: val.get("params").cloned().unwrap_or(Value::Null),
                            };
                            let _ = event_tx.try_send(ev);
                        }
                    }
                    Ok(Message::Ping(payload)) => {
                        let _ = ws_tx_pong.try_send(Message::Pong(payload));
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            fail_all_pending(&pending_reader, "CDP WebSocket disconnected").await;
        });

        Ok((
            Self {
                next_id: AtomicU64::new(1),
                ws_tx,
                pending,
                op_timeout,
                io_tasks: Mutex::new(vec![writer_task, reader_task]),
            },
            event_rx,
        ))
    }

    pub async fn call_raw(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("sessionId".into(), Value::String(sid.to_owned()));
        }

        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let wire = serde_json::to_string(&payload)
            .map_err(|e| format!("failed to serialize CDP command: {e}"))?;
        if self.ws_tx.send(Message::Text(wire.into())).await.is_err() {
            self.pending.lock().await.remove(&id);
            return Err("CDP WebSocket channel closed".into());
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!("CDP response dropped for {method}")),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(format!("CDP command timed out: {method}"))
            }
        }
    }

    pub async fn call_browser(&self, method: &str, params: Value) -> Result<Value, String> {
        self.call_raw(None, method, params, self.op_timeout).await
    }

    pub async fn call_session(
        &self,
        session_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.call_raw(Some(session_id), method, params, self.op_timeout)
            .await
    }

    /// Finds an existing page target or creates one, attaches with `flatten: true`,
    /// and enables `Page` and `Runtime` domains.
    pub async fn attach_page_target(&self) -> Result<String, String> {
        let targets = self.call_browser("Target.getTargets", json!({})).await?;
        let existing_id = targets
            .get("targetInfos")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find_map(|info| {
                    if info.get("type").and_then(Value::as_str) == Some("page") {
                        info.get("targetId")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                    } else {
                        None
                    }
                })
            });

        let target_id = match existing_id {
            Some(id) => id,
            None => {
                let created = self
                    .call_browser("Target.createTarget", json!({ "url": "about:blank" }))
                    .await?;
                created
                    .get("targetId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| "Target.createTarget returned no targetId".to_owned())?
            }
        };

        let attached = self
            .call_browser(
                "Target.attachToTarget",
                json!({
                    "targetId": target_id,
                    "flatten": true,
                }),
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| "Target.attachToTarget returned no sessionId".to_owned())?;

        self.call_session(&session_id, "Page.enable", json!({}))
            .await?;
        self.call_session(&session_id, "Runtime.enable", json!({}))
            .await?;
        Ok(session_id)
    }

    pub async fn navigate(&self, session_id: &str, url: &str) -> Result<(), String> {
        let res = self
            .call_session(session_id, "Page.navigate", json!({ "url": url }))
            .await?;
        if let Some(err_text) = res.get("errorText").and_then(Value::as_str)
            && !err_text.is_empty()
        {
            return Err(format!("page navigation failed: {err_text}"));
        }
        Ok(())
    }

    pub async fn eval_json(&self, session_id: &str, expression: &str) -> Result<Value, String> {
        let res = self
            .call_session(
                session_id,
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(Value::as_str)
                .or_else(|| exc.get("text").and_then(Value::as_str))
                .unwrap_or("JavaScript evaluation exception");
            // Keep exception summary short and free of bulk DOM/message dumps.
            let short = desc.lines().next().unwrap_or(desc);
            let bounded: String = short.chars().take(180).collect();
            return Err(format!("CDP eval error: {bounded}"));
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn add_binding(&self, session_id: &str, name: &str) -> Result<(), String> {
        self.call_session(session_id, "Runtime.addBinding", json!({ "name": name }))
            .await?;
        Ok(())
    }

    /// Inserts text directly into the focused DOM input via CDP without touching the system clipboard.
    pub async fn insert_text(&self, session_id: &str, text: &str) -> Result<(), String> {
        self.call_session(session_id, "Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    /// Dispatches a synthetic key press directly to the isolated page.
    pub async fn dispatch_key(
        &self,
        session_id: &str,
        key: &str,
        code: &str,
        windows_vk: i64,
        modifiers: i64,
    ) -> Result<(), String> {
        self.call_session(
            session_id,
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": windows_vk,
                "nativeVirtualKeyCode": windows_vk,
                "modifiers": modifiers,
            }),
        )
        .await?;
        self.call_session(
            session_id,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": windows_vk,
                "nativeVirtualKeyCode": windows_vk,
                "modifiers": modifiers,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn close_browser(&self) {
        let _ = self
            .call_raw(None, "Browser.close", json!({}), Duration::from_millis(300))
            .await;
        let _ = self.ws_tx.try_send(Message::Close(None));
        let mut tasks = self.io_tasks.lock().await;
        for h in tasks.drain(..) {
            h.abort();
        }
    }
}

async fn fail_all_pending(pending: &PendingMap, reason: &str) {
    let mut guard = pending.lock().await;
    for (_, tx) in guard.drain() {
        let _ = tx.send(Err(reason.to_owned()));
    }
}

pub fn validate_loopback_ws_url(ws_url: &str) -> Result<Url, String> {
    let parsed = Url::parse(ws_url).map_err(|e| format!("invalid CDP WebSocket URL: {e}"))?;
    if parsed.scheme() != "ws" {
        return Err("CDP WebSocket URL must use ws:// scheme".into());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "CDP WebSocket URL missing host".to_owned())?;
    if !is_loopback_host(host) {
        return Err("CDP WebSocket URL must bind strictly to loopback".into());
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_ws_url_guard_rejects_remote_hosts() {
        assert!(validate_loopback_ws_url("ws://127.0.0.1:42311/devtools/browser/abc").is_ok());
        assert!(validate_loopback_ws_url("ws://localhost:9222/devtools/browser/abc").is_ok());
        assert!(validate_loopback_ws_url("ws://0.0.0.0:9222/devtools/browser/abc").is_err());
        assert!(validate_loopback_ws_url("ws://10.0.0.2:9222/devtools/browser/abc").is_err());
        assert!(validate_loopback_ws_url("wss://127.0.0.1:9222/devtools/browser/abc").is_err());
    }
}
