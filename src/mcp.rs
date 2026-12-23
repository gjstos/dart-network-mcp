//! MCP JSON-RPC (newline-delimited) served over one connection; every connection shares one `Core`.
use crate::core::Core;
use crate::tools;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const DEFAULT_PROTOCOL: &str = "2024-11-05";

pub fn server_info() -> Value {
    json!({"name": "dart-network-mcp", "version": env!("CARGO_PKG_VERSION")})
}

fn ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn err(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// `None` for notifications (no id): they never get a reply.
pub async fn handle(core: &Core, msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str);
    let id = msg.get("id").cloned();
    let Some(method) = method else {
        // A response or garbage from the client: nothing to answer.
        return id.map(|id| err(&id, -32600, "invalid request"));
    };
    let id = match id {
        Some(id) if !id.is_null() => id,
        _ => return None,
    };
    if method.starts_with("notifications/") {
        return None;
    }
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL);
            let mut result = json!({
                "protocolVersion": version,
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": server_info(),
            });
            if let Some(notice) = core.updates.notice() {
                result["instructions"] = json!(notice);
            }
            ok(&id, result)
        }
        "ping" => ok(&id, json!({})),
        "tools/list" => ok(&id, tools::tool_list()),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(err(&id, -32602, "missing tool name"));
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            ok(&id, tools::call_tool(core, name, &args).await)
        }
        _ => err(&id, -32601, &format!("method not found: {method}")),
    })
}

/// Adds the update notice to a tool result: a session may have started before the version existed.
fn attach_notice(core: &Core, msg: &Value, reply: &mut Value, notified: &AtomicBool) {
    if msg["method"] != "tools/call" || msg["params"]["name"] == "update_mcp" {
        return;
    }
    if let Some(notice) = core.updates.notice()
        && let Some(content) = reply["result"]["content"].as_array_mut()
        && !notified.swap(true, Ordering::Relaxed)
    {
        content.push(json!({"type": "text", "text": notice}));
    }
}

/// Serves one client until EOF; calls run concurrently, replies leave through a single writer.
pub async fn serve_lines<R, W>(core: Arc<Core>, mut reader: R, mut writer: W)
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer_task = tokio::spawn(async move {
        while let Some(v) = rx.recv().await {
            let mut line = v.to_string();
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });
    let notified = Arc::new(AtomicBool::new(false));
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(text) {
            Ok(msg) => {
                let core = core.clone();
                let tx = tx.clone();
                let notified = notified.clone();
                tokio::spawn(async move {
                    if let Some(mut reply) = handle(&core, &msg).await {
                        attach_notice(&core, &msg, &mut reply, &notified);
                        let _ = tx.send(reply);
                    }
                });
            }
            Err(_) => {
                let _ = tx.send(err(&Value::Null, -32700, "parse error"));
            }
        }
    }
    drop(tx);
    // In-flight calls still hold a sender: the writer ends when they finish or the peer is gone.
    let _ = writer_task.await;
}

pub async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(core: Arc<Core>, io: S) {
    let (r, w) = tokio::io::split(io);
    serve_lines(core, BufReader::new(r), w).await;
}
