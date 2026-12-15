// Fake Dart VM service: N apps generating HTTP traffic, to drive both servers with the same load.
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64
}

struct Req {
    id: String,
    start: i64,
    end: Option<i64>,
    updated: i64,
}

struct App {
    reqs: Mutex<Vec<Req>>,
    seq: Mutex<u64>,
    body: usize,
    app_id: usize,
}

fn headers() -> Value {
    json!({"content-type": ["application/json"], "authorization": ["Bearer abc.def.ghi"], "user-agent": ["Dart/3.10 (dart:io)"]})
}

fn data(r: &Req, app: &App) -> Value {
    let mut v = json!({"id": r.id, "isolateId": "isolates/1", "method": "GET",
        "uri": format!("https://api.example.com/app{}/items/{}", app.app_id, r.id),
        "events": [], "startTime": r.start,
        "request": {"startTime": r.start, "endTime": r.start + 1000, "headers": headers(), "connectionInfo": {},
            "contentLength": 0, "cookies": [], "followRedirects": true, "maxRedirects": 5, "persistentConnection": true}});
    if let Some(e) = r.end {
        v["endTime"] = json!(r.start + 1000);
        v["response"] = json!({"startTime": r.start + 2000, "endTime": e, "headers": headers(), "connectionInfo": {},
            "contentLength": app.body, "compressionState": "identity", "cookies": [], "isRedirect": false,
            "persistentConnection": true, "reasonPhrase": "OK", "redirects": [], "statusCode": 200});
    }
    v
}

fn body_ints(n: usize) -> Value {
    let mut s = String::from("{\"data\":\"");
    s.push_str(&"x".repeat(n.saturating_sub(12)));
    s.push_str("\"}");
    Value::Array(s.bytes().map(|b| json!(b)).collect())
}

async fn serve(app: Arc<App>, sock: tokio::net::TcpStream) {
    let Ok(ws) = accept_async(sock).await else {
        return;
    };
    let (mut sink, mut stream) = ws.split();
    while let Some(Ok(msg)) = stream.next().await {
        let Message::Text(t) = msg else { continue };
        let Ok(m) = serde_json::from_str::<Value>(t.as_str()) else {
            continue;
        };
        let id = m["id"].clone();
        let p = &m["params"];
        let result = match m["method"].as_str().unwrap_or("") {
            "getVM" => {
                json!({"type": "VM", "isolates": [{"type": "@Isolate", "id": "isolates/1", "name": "main"}]})
            }
            "getIsolate" => json!({"type": "Isolate", "id": "isolates/1", "name": "main",
                "rootLib": {"uri": "package:merx/main.dart"},
                "extensionRPCs": ["ext.dart.io.getHttpProfile", "ext.dart.io.httpEnableTimelineLogging", "ext.flutter.version"]}),
            "ext.dart.io.getVersion" => json!({"type": "Version", "major": 1, "minor": 6}),
            "ext.dart.io.httpEnableTimelineLogging" => {
                json!({"type": "HttpTimelineLoggingState", "enabled": true})
            }
            "ext.dart.io.getHttpProfile" => {
                let since = p["updatedSince"].as_i64().unwrap_or(0);
                let reqs: Vec<Value> = app
                    .reqs
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.updated >= since)
                    .map(|r| data(r, &app))
                    .collect();
                json!({"type": "HttpProfile", "timestamp": now_us(), "requests": reqs})
            }
            "ext.dart.io.getHttpProfileRequest" => {
                let rid = p["id"].as_str().unwrap_or("");
                let reqs = app.reqs.lock().unwrap();
                match reqs.iter().find(|r| r.id == rid) {
                    Some(r) => {
                        let mut v = data(r, &app);
                        v["type"] = json!("HttpProfileRequest");
                        v["requestBody"] = body_ints(32);
                        v["responseBody"] = body_ints(app.body);
                        v
                    }
                    None => json!({"type": "Sentinel"}),
                }
            }
            "ext.dart.io.clearHttpProfile" => {
                app.reqs.lock().unwrap().clear();
                json!({"type": "Success"})
            }
            _ => json!({"type": "Success"}),
        };
        if sink
            .send(Message::Text(
                json!({"jsonrpc": "2.0", "id": id, "result": result})
                    .to_string()
                    .into(),
            ))
            .await
            .is_err()
        {
            break;
        }
    }
}

#[tokio::main]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (base, apps, rate, body): (u16, usize, f64, usize) = (
        a[1].parse().unwrap(),
        a[2].parse().unwrap(),
        a[3].parse().unwrap(),
        a[4].parse().unwrap(),
    );
    for i in 0..apps {
        let app = Arc::new(App {
            reqs: Mutex::default(),
            seq: Mutex::default(),
            body,
            app_id: i,
        });
        let l = TcpListener::bind(("127.0.0.1", base + i as u16))
            .await
            .unwrap();
        let g = app.clone();
        tokio::spawn(async move {
            let mut t = tokio::time::interval(Duration::from_secs_f64(1.0 / rate));
            loop {
                t.tick().await;
                let mut seq = g.seq.lock().unwrap();
                *seq += 1;
                let now = now_us();
                // Every 50th request never finishes, so the profile is never cleared (merx-like).
                let end = if (*seq).is_multiple_of(50) {
                    None
                } else {
                    Some(now + 5000)
                };
                g.reqs.lock().unwrap().push(Req {
                    id: format!("{}{}", i, *seq),
                    start: now,
                    end,
                    updated: now,
                });
            }
        });
        tokio::spawn(async move {
            loop {
                let (s, _) = l.accept().await.unwrap();
                tokio::spawn(serve(app.clone(), s));
            }
        });
    }
    println!("fakevm ready");
    std::future::pending::<()>().await;
}
