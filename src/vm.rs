//! JSON-RPC 2.0 client over a websocket, used for both the Dart VM service and the DTD.
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::Utf8Bytes;
use tokio_tungstenite::{connect_async_with_config, tungstenite::Message};

/// Service RPCs share the app's event loop and were seen taking 10s on a busy Flutter app.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
// Bodies arrive as JSON int arrays (~4 chars per byte), so the library defaults are too small.
const MAX_MESSAGE_BYTES: usize = 512 << 20;

#[derive(Debug, Clone, PartialEq)]
pub enum RpcError {
    /// The socket is gone (or went away while the call was pending).
    Closed,
    /// No answer within the RPC timeout; only `closed` proves the socket is dead.
    Timeout,
    /// The peer answered with a JSON-RPC error.
    Remote(String),
    /// The answer did not have the expected shape (e.g. a `Sentinel` for a collected isolate).
    Parse(String),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Closed => f.write_str("connection closed"),
            RpcError::Timeout => f.write_str("timeout"),
            RpcError::Remote(m) => write!(f, "rpc error: {m}"),
            RpcError::Parse(m) => write!(f, "bad response: {m}"),
        }
    }
}
impl std::error::Error for RpcError {}

/// A server-initiated message (`streamNotify`); `params` is left raw so each consumer parses its own shape.
pub struct Notification {
    pub method: String,
    pub params: Option<Box<RawValue>>,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Utf8Bytes>>>>;

// Routing only needs the id: `result` is skipped without allocating, then the caller parses the text itself.
#[derive(Deserialize)]
struct Head {
    id: Option<Value>,
    method: Option<String>,
    params: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct Reply<T> {
    result: Option<T>,
    error: Option<ErrBody>,
}
#[derive(Deserialize)]
struct ErrBody {
    code: Option<i64>,
    message: Option<String>,
}

pub struct VmClient {
    tx: mpsc::UnboundedSender<Message>,
    pending: Pending,
    next: AtomicU64,
    closed_tx: Arc<watch::Sender<bool>>,
    closed_rx: watch::Receiver<bool>,
    events: Mutex<Option<mpsc::UnboundedReceiver<Notification>>>,
    reader: AbortHandle,
    rpc_timeout: Duration,
}

impl VmClient {
    pub async fn connect(url: &str) -> Result<Arc<VmClient>, String> {
        Self::connect_with(url, DEFAULT_RPC_TIMEOUT, DEFAULT_CONNECT_TIMEOUT).await
    }

    pub async fn connect_with(
        url: &str,
        rpc_timeout: Duration,
        connect_timeout: Duration,
    ) -> Result<Arc<VmClient>, String> {
        let cfg = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES))
            // Library defaults are 128 KiB each way per socket; with dozens of apps that alone is megabytes.
            .read_buffer_size(16 << 10)
            .write_buffer_size(0);
        let (ws, _) = tokio::time::timeout(
            connect_timeout,
            connect_async_with_config(url, Some(cfg), false),
        )
        .await
        .map_err(|_| "connect timeout".to_string())?
        .map_err(|e| e.to_string())?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<Notification>();
        let pending: Pending = Arc::default();
        let (closed_tx, closed_rx) = watch::channel(false);
        let closed_tx = Arc::new(closed_tx);
        tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                let is_close = matches!(m, Message::Close(_));
                if sink.send(m).await.is_err() || is_close {
                    break;
                }
            }
        });
        let (p2, c2) = (pending.clone(), closed_tx.clone());
        let reader = tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let Message::Text(t) = msg else { continue };
                let Ok(head) = serde_json::from_str::<Head>(t.as_str()) else {
                    continue;
                };
                if let Some(method) = head.method {
                    let _ = ev_tx.send(Notification {
                        method,
                        params: head.params,
                    });
                    continue;
                }
                let Some(id) = head.id.as_ref().and_then(Value::as_u64) else {
                    continue;
                };
                if let Some(s) = p2.lock().unwrap().remove(&id) {
                    let _ = s.send(t);
                }
            }
            c2.send_replace(true);
            p2.lock().unwrap().clear();
        });
        Ok(Arc::new(VmClient {
            tx,
            pending,
            next: AtomicU64::new(1),
            closed_tx,
            closed_rx,
            events: Mutex::new(Some(ev_rx)),
            reader: reader.abort_handle(),
            rpc_timeout,
        }))
    }

    /// Hands out the notification channel once; later calls get `None`.
    pub fn take_events(&self) -> Option<mpsc::UnboundedReceiver<Notification>> {
        self.events.lock().unwrap().take()
    }

    pub fn is_closed(&self) -> bool {
        *self.closed_rx.borrow()
    }

    /// Resolves when the socket is gone (immediately if it already is).
    pub async fn wait_closed(&self) {
        let mut rx = self.closed_rx.clone();
        let _ = rx.wait_for(|c| *c).await;
    }

    /// Closes the socket; pending calls fail with `Closed`.
    pub fn close(&self) {
        self.closed_tx.send_replace(true);
        self.pending.lock().unwrap().clear();
        let _ = self.tx.send(Message::Close(None));
        self.reader.abort();
    }

    async fn request(&self, method: &str, params: Value) -> Result<Utf8Bytes, RpcError> {
        if self.is_closed() {
            return Err(RpcError::Closed);
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (s, r) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, s);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if self.tx.send(Message::Text(msg.to_string().into())).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(RpcError::Closed);
        }
        match tokio::time::timeout(self.rpc_timeout, r).await {
            Ok(Ok(t)) => Ok(t),
            Ok(Err(_)) => Err(RpcError::Closed),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(RpcError::Timeout)
            }
        }
    }

    pub async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, RpcError> {
        let text = self.request(method, params).await?;
        let reply: Reply<T> = serde_json::from_str(text.as_str())
            .map_err(|e| RpcError::Parse(format!("{method}: {e}")))?;
        if let Some(e) = reply.error {
            return Err(RpcError::Remote(
                format!("{} {}", e.code.unwrap_or(0), e.message.unwrap_or_default())
                    .trim()
                    .to_string(),
            ));
        }
        reply
            .result
            .ok_or_else(|| RpcError::Parse(format!("{method}: empty result")))
    }
}

impl Drop for VmClient {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    // Echo-style server: answers each request by method; `slow` never answers; `boom` closes the socket.
    async fn server() -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let ws = accept_async(s).await.unwrap();
                    let (mut sink, mut stream) = ws.split();
                    while let Some(Ok(Message::Text(t))) = stream.next().await {
                        let m: Value = serde_json::from_str(t.as_str()).unwrap();
                        let id = m["id"].clone();
                        let reply = match m["method"].as_str().unwrap() {
                            "slow" => continue,
                            "boom" => break,
                            "err" => {
                                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"nope"}})
                            }
                            "event" => {
                                let ev = json!({"jsonrpc":"2.0","method":"streamNotify","params":{"streamId":"Isolate","event":{"kind":"IsolateStart","isolate":{"id":"isolates/9"}}}});
                                sink.send(Message::Text(ev.to_string().into()))
                                    .await
                                    .unwrap();
                                json!({"jsonrpc":"2.0","id":id,"result":{"type":"Success"}})
                            }
                            "big" => {
                                let body: Vec<u8> = vec![7; 200_000];
                                json!({"jsonrpc":"2.0","id":id,"result":{"requestBody":body}})
                            }
                            _ => json!({"jsonrpc":"2.0","id":id,"result":{"echo":m["params"]}}),
                        };
                        sink.send(Message::Text(reply.to_string().into()))
                            .await
                            .unwrap();
                    }
                });
            }
        });
        format!("ws://{addr}/ws")
    }

    #[derive(Deserialize)]
    struct Echo {
        echo: Value,
    }

    #[tokio::test]
    async fn routes_replies_by_id_to_concurrent_callers() {
        let c = VmClient::connect(&server().await).await.unwrap();
        let (a, b) = tokio::join!(
            c.call::<Echo>("m", json!({"n": 1})),
            c.call::<Echo>("m", json!({"n": 2}))
        );
        assert_eq!(a.unwrap().echo["n"], 1);
        assert_eq!(b.unwrap().echo["n"], 2);
    }

    #[tokio::test]
    async fn remote_error_is_not_a_closed_socket() {
        let c = VmClient::connect(&server().await).await.unwrap();
        let e = c.call::<Value>("err", json!({})).await.unwrap_err();
        assert!(
            matches!(e, RpcError::Remote(ref m) if m.contains("nope")),
            "{e:?}"
        );
        assert!(!c.is_closed());
    }

    #[tokio::test]
    async fn unanswered_call_times_out_without_closing() {
        let c = VmClient::connect_with(
            &server().await,
            Duration::from_millis(150),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(
            c.call::<Value>("slow", json!({})).await.unwrap_err(),
            RpcError::Timeout
        );
        assert!(!c.is_closed());
        assert!(c.call::<Echo>("m", json!({})).await.is_ok());
    }

    #[tokio::test]
    async fn peer_close_fails_pending_call_and_signals_closed() {
        let c = VmClient::connect(&server().await).await.unwrap();
        let e = c.call::<Value>("boom", json!({})).await.unwrap_err();
        assert_eq!(e, RpcError::Closed);
        tokio::time::timeout(Duration::from_secs(2), c.wait_closed())
            .await
            .unwrap();
        assert_eq!(
            c.call::<Value>("m", json!({})).await.unwrap_err(),
            RpcError::Closed
        );
    }

    #[tokio::test]
    async fn notifications_arrive_on_the_event_channel() {
        let c = VmClient::connect(&server().await).await.unwrap();
        let mut rx = c.take_events().unwrap();
        assert!(c.take_events().is_none());
        c.call::<Value>("event", json!({})).await.unwrap();
        let n = rx.recv().await.unwrap();
        assert_eq!(n.method, "streamNotify");
        let p: Value = serde_json::from_str(n.params.unwrap().get()).unwrap();
        assert_eq!(p["event"]["isolate"]["id"], "isolates/9");
    }

    #[tokio::test]
    async fn large_result_parses_straight_into_typed_struct() {
        #[derive(Deserialize)]
        struct Big {
            #[serde(rename = "requestBody")]
            body: Vec<u8>,
        }
        let c = VmClient::connect(&server().await).await.unwrap();
        let b: Big = c.call("big", json!({})).await.unwrap();
        assert_eq!(b.body.len(), 200_000);
    }

    #[tokio::test]
    async fn close_makes_later_calls_fail_with_closed() {
        let c = VmClient::connect(&server().await).await.unwrap();
        c.close();
        assert!(c.is_closed());
        assert_eq!(
            c.call::<Value>("m", json!({})).await.unwrap_err(),
            RpcError::Closed
        );
    }

    #[tokio::test]
    async fn connect_to_dead_port_fails() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        assert!(
            VmClient::connect(&format!("ws://127.0.0.1:{port}/ws"))
                .await
                .is_err()
        );
    }
}
