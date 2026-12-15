#![allow(dead_code)]
// Helpers de contrato: cliente MCP stdio, VM Service falso e fixture. Só fala o protocolo público.
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::watch,
    task::JoinHandle,
};
use tokio_tungstenite::tungstenite::Message;

pub const BASE: i64 = 1_790_000_000_000_000;

pub fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn unb64(s: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD.decode(s).unwrap()
}

pub fn hash8(vm_uri: &str) -> String {
    use sha1::{Digest, Sha1};
    hex::encode(Sha1::digest(vm_uri.as_bytes()))[..8].to_string()
}

// ---------------------------------------------------------------- ambiente

pub struct Env {
    pub dir: tempfile::TempDir,
    pub data: PathBuf,
    pub extra: Vec<(String, String)>,
}

impl Env {
    pub fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        for d in ["home", "dtd"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        let key = dir.path().join("key");
        std::fs::write(&key, "11".repeat(32)).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let data = dir.path().join("data");
        Env {
            dir,
            data,
            extra: vec![],
        }
    }

    pub fn with(mut self, k: &str, v: &str) -> Env {
        self.extra.push((k.into(), v.into()));
        self
    }

    pub fn exports(&self) -> PathBuf {
        self.data.join("exports")
    }
}

impl Drop for Env {
    // O daemon sai sozinho (idle curto); esperar evita que ele escreva num diretório já removido.
    fn drop(&mut self) {
        let pid = std::fs::read_to_string(self.data.join("daemon.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["pid"].as_i64());
        if let Some(pid) = pid {
            for _ in 0..60 {
                if unsafe { libc::kill(pid as i32, 0) } != 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

// ---------------------------------------------------------------- cliente MCP

pub struct Reply {
    pub is_error: bool,
    pub v: Value,
}

impl Reply {
    pub fn code(&self) -> String {
        self.v["error"]["code"].as_str().unwrap_or("").to_string()
    }
    pub fn ok(&self) -> &Value {
        assert!(!self.is_error, "esperava sucesso, veio erro: {}", self.v);
        &self.v
    }
}

pub struct Client {
    child: Child,
    stdin: ChildStdin,
    out: tokio::io::Lines<BufReader<ChildStdout>>,
    next: i64,
}

impl Client {
    pub async fn spawn(env: &Env) -> Client {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_dnm"));
        cmd.env("DART_NETWORK_MCP_DATA", &env.data)
            .env("DART_NETWORK_MCP_KEY_FILE", env.dir.path().join("key"))
            .env("DART_NETWORK_MCP_IDLE_EXIT_MS", "1500")
            .env("DART_NETWORK_MCP_DTD_DIR", env.dir.path().join("dtd"))
            .env("HOME", env.dir.path().join("home"))
            .env_remove("DTD_URI")
            .env_remove("DART_NETWORK_MCP_ALLOW_REMOTE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (k, v) in &env.extra {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut c = Client {
            child,
            stdin,
            out,
            next: 1,
        };
        c.rpc(
            "initialize",
            json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"contract","version":"1"}}),
        )
        .await;
        c.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await;
        c
    }

    async fn send(&mut self, v: Value) {
        let mut s = v.to_string();
        s.push('\n');
        self.stdin.write_all(s.as_bytes()).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    pub async fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        let fut = async {
            loop {
                let line = self
                    .out
                    .next_line()
                    .await
                    .unwrap()
                    .expect("proxy fechou o stdout");
                let v: Value = serde_json::from_str(&line).unwrap();
                if v["id"] == json!(id) {
                    return v;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(40), fut)
            .await
            .expect("timeout esperando resposta MCP")
    }

    pub async fn call(&mut self, name: &str, args: Value) -> Reply {
        let r = self
            .rpc("tools/call", json!({"name":name,"arguments":args}))
            .await;
        let res = &r["result"];
        assert!(!res.is_null(), "sem result: {r}");
        let text = res["content"][0]["text"].as_str().expect("content[0].text");
        Reply {
            is_error: res["isError"].as_bool().unwrap_or(false),
            v: serde_json::from_str(text).unwrap_or_else(|_| panic!("texto não é JSON: {text}")),
        }
    }

    pub async fn tool_names(&mut self) -> Vec<String> {
        let r = self.rpc("tools/list", json!({})).await;
        r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    pub async fn sessions(&mut self, state: &str) -> Vec<Value> {
        let r = self.call("list_sessions", json!({"state":state})).await;
        r.ok()["sessions"].as_array().unwrap().clone()
    }

    pub async fn wait_state(&mut self, uri: &str, state: &str) {
        for _ in 0..80 {
            let all = self.sessions("all").await;
            if all.iter().any(|s| s["vmUri"] == uri && s["state"] == state) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("sessão {uri} não chegou a {state}");
    }

    pub async fn list(&mut self, uri: &str, extra: Value) -> Reply {
        let mut a = json!({"vmUri":uri});
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        self.call("list_requests", a).await
    }
}

// ---------------------------------------------------------------- VM falso

#[derive(Clone)]
pub struct FakeReq {
    pub id: String,
    pub isolate: String,
    pub method: String,
    pub uri: String,
    pub start: i64,
    pub end: Option<i64>,
    pub status: Option<i64>,
    pub reason: String,
    pub req_headers: Vec<(String, Vec<String>)>,
    pub resp_headers: Vec<(String, Vec<String>)>,
    pub req_body: Vec<u8>,
    pub resp_body: Vec<u8>,
}

pub fn req(id: &str, method: &str, uri: &str, n: i64) -> FakeReq {
    let start = BASE + n * 1000;
    FakeReq {
        id: id.into(),
        isolate: "isolates/1".into(),
        method: method.into(),
        uri: uri.into(),
        start,
        end: Some(start + 120_000),
        status: Some(200),
        reason: "OK".into(),
        req_headers: vec![("accept".into(), vec!["*/*".into()])],
        resp_headers: vec![("content-type".into(), vec!["application/json".into()])],
        req_body: vec![],
        resp_body: vec![],
    }
}

pub struct VmState {
    pub requests: Vec<FakeReq>,
    pub isolates: Vec<String>,
    pub profile: bool,
    pub flutter: bool,
    pub open: AtomicUsize,
    pub accepted: AtomicUsize,
}

pub struct FakeVm {
    pub port: u16,
    pub state: Arc<Mutex<VmState>>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

fn headers_json(h: &[(String, Vec<String>)]) -> Value {
    let mut m = serde_json::Map::new();
    for (k, v) in h {
        m.insert(k.clone(), json!(v));
    }
    Value::Object(m)
}

fn summary(r: &FakeReq) -> Value {
    let mut request = json!({
        "method": r.method, "uri": r.uri, "headers": headers_json(&r.req_headers), "events": [],
        "contentLength": r.req_body.len(), "startTime": r.start, "cookies": [],
        "followRedirects": true, "maxRedirects": 5, "persistentConnection": true
    });
    if let Some(e) = r.end {
        request["endTime"] = json!(e);
    }
    let mut v = json!({"id":r.id,"isolateId":r.isolate,"method":r.method,"uri":r.uri,"startTime":r.start,"request":request});
    if let Some(e) = r.end {
        v["endTime"] = json!(e);
    }
    if let Some(s) = r.status {
        v["response"] = json!({
            "statusCode": s, "reasonPhrase": r.reason, "headers": headers_json(&r.resp_headers),
            "startTime": r.start + 50_000, "endTime": r.end, "contentLength": r.resp_body.len(),
            "compressionState": "notCompressed", "isRedirect": false, "persistentConnection": true,
            "redirects": [], "cookies": []
        });
    }
    v
}

fn handle(st: &VmState, method: &str, p: &Value) -> Result<Value, (i64, String)> {
    let iso = p["isolateId"].as_str().unwrap_or("isolates/1").to_string();
    match method {
        "getVM" => Ok(json!({"type":"VM","name":"fake","version":"3.9.0","pid":1,
            "isolates": st.isolates.iter().enumerate().map(|(i,id)| json!({"type":"@Isolate","id":id,"name":"main","number":(i+1).to_string()})).collect::<Vec<_>>(),
            "isolateGroups": []})),
        "getVersion" => Ok(json!({"type":"Version","major":4,"minor":16})),
        "getIsolate" => {
            let mut ext = vec![];
            if st.profile {
                for e in [
                    "getHttpProfile",
                    "httpEnableTimelineLogging",
                    "getHttpProfileRequest",
                    "clearHttpProfile",
                    "getVersion",
                ] {
                    ext.push(format!("ext.dart.io.{e}"));
                }
            }
            if st.flutter {
                ext.push("ext.flutter.reassemble".into());
            }
            Ok(
                json!({"type":"Isolate","id":iso,"name":"main","number":"1","extensionRPCs":ext,
                "rootLib":{"type":"@Library","id":"libraries/1","name":"","uri":"package:app/main.dart"},"libraries":[]}),
            )
        }
        "streamListen" => Ok(json!({"type":"Success"})),
        m if m.starts_with("ext.dart.io.") && !st.profile => {
            Err((113, format!("Extension {m} not registered")))
        }
        "ext.dart.io.getVersion" => Ok(json!({"type":"SocketProfile","major":1,"minor":6})),
        "ext.dart.io.httpEnableTimelineLogging" => {
            Ok(json!({"type":"HttpTimelineLoggingState","enabled":true}))
        }
        "ext.dart.io.clearHttpProfile" => Ok(json!({"type":"Success"})),
        "ext.dart.io.getHttpProfile" => Ok(json!({"type":"HttpProfile","timestamp":BASE,
            "requests": st.requests.iter().filter(|r| r.isolate == iso).map(summary).collect::<Vec<_>>()})),
        "ext.dart.io.getHttpProfileRequest" => {
            let id = p["id"].as_str().unwrap_or("");
            match st.requests.iter().find(|r| r.isolate == iso && r.id == id) {
                Some(r) => {
                    let mut v = summary(r);
                    v["type"] = json!("HttpProfileRequest");
                    v["requestBody"] = json!(r.req_body);
                    v["responseBody"] = json!(r.resp_body);
                    Ok(v)
                }
                None => Err((-32602, "no such request".into())),
            }
        }
        m => Err((-32601, format!("Method not found: {m}"))),
    }
}

async fn serve(l: TcpListener, st: Arc<Mutex<VmState>>, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            a = l.accept() => {
                let Ok((s, _)) = a else { continue };
                let st = st.clone();
                let mut stop2 = stop.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(s).await else { return };
                    {
                        let g = st.lock().unwrap();
                        g.open.fetch_add(1, Ordering::SeqCst);
                        g.accepted.fetch_add(1, Ordering::SeqCst);
                    }
                    loop {
                        tokio::select! {
                            _ = stop2.changed() => break,
                            m = ws.next() => {
                                let Some(Ok(m)) = m else { break };
                                let Message::Text(t) = m else { continue };
                                let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else { continue };
                                let res = handle(&st.lock().unwrap(), v["method"].as_str().unwrap_or(""), &v["params"]);
                                let out = match res {
                                    Ok(r) => json!({"jsonrpc":"2.0","id":v["id"],"result":r}),
                                    Err((c, m)) => json!({"jsonrpc":"2.0","id":v["id"],"error":{"code":c,"message":m}}),
                                };
                                if ws.send(Message::Text(out.to_string().into())).await.is_err() { break; }
                            }
                        }
                    }
                    st.lock().unwrap().open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        }
    }
}

impl FakeVm {
    pub async fn start() -> FakeVm {
        Self::start_on("127.0.0.1", 0, None).await
    }

    pub async fn start_lan(ip: &str) -> FakeVm {
        Self::start_on("0.0.0.0", 0, Some(ip)).await
    }

    async fn start_on(bind: &str, port: u16, _ip: Option<&str>) -> FakeVm {
        let state = Arc::new(Mutex::new(VmState {
            requests: vec![],
            isolates: vec!["isolates/1".into()],
            profile: true,
            flutter: false,
            open: AtomicUsize::new(0),
            accepted: AtomicUsize::new(0),
        }));
        Self::spawn_on(bind, port, state).await
    }

    async fn spawn_on(bind: &str, port: u16, state: Arc<Mutex<VmState>>) -> FakeVm {
        let l = TcpListener::bind((bind, port)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(serve(l, state.clone(), rx));
        FakeVm {
            port,
            state,
            stop,
            task: Some(task),
        }
    }

    pub fn ws_uri(&self) -> String {
        format!("ws://127.0.0.1:{}/tok=/ws", self.port)
    }

    pub fn add(&self, rs: Vec<FakeReq>) {
        self.state.lock().unwrap().requests.extend(rs);
    }

    pub fn open_conns(&self) -> usize {
        self.state.lock().unwrap().open.load(Ordering::SeqCst)
    }

    pub fn accepted(&self) -> usize {
        self.state.lock().unwrap().accepted.load(Ordering::SeqCst)
    }

    pub async fn kill(&mut self) {
        let _ = self.stop.send(true);
        if let Some(t) = self.task.take() {
            let _ = t.await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Volta a ouvir na mesma porta com o mesmo estado (VM "reaparece" após queda).
    pub async fn revive(&mut self) {
        let (stop, rx) = watch::channel(false);
        let l = TcpListener::bind(("127.0.0.1", self.port)).await.unwrap();
        self.task = Some(tokio::spawn(serve(l, self.state.clone(), rx)));
        self.stop = stop;
    }
}

impl Drop for FakeVm {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// IP não-loopback da máquina (sem enviar pacote), se existir.
pub fn lan_ip() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
}

// ---------------------------------------------------------------- fixture

pub struct Fx {
    pub c: Client,
    pub vm: FakeVm,
    pub env: Env,
    pub uri: String,
    pub reqs: Vec<FakeReq>,
}

impl Fx {
    pub async fn new(reqs: Vec<FakeReq>) -> Fx {
        Self::build(Env::new(), FakeVm::start().await, reqs).await
    }

    pub async fn build(env: Env, vm: FakeVm, reqs: Vec<FakeReq>) -> Fx {
        vm.add(reqs.clone());
        let mut c = Client::spawn(&env).await;
        let r = c.call("attach_vm", json!({"uri": vm.ws_uri()})).await;
        let uri = r.ok()["vmUri"].as_str().unwrap().to_string();
        let mut fx = Fx {
            c,
            vm,
            env,
            uri,
            reqs,
        };
        fx.wait_ingested().await;
        fx
    }

    /// Espera o total e, até 200 requests, os tamanhos de body já gravados.
    pub async fn wait_ingested(&mut self) {
        let n = self.reqs.len();
        for _ in 0..120 {
            let uri = self.uri.clone();
            let r = self.c.list(&uri, json!({"limit":200})).await;
            if !r.is_error && r.v["total"].as_u64() == Some(n as u64) {
                let items = r.v["requests"].as_array().unwrap();
                let ok = n > 200
                    || self.reqs.iter().filter(|q| q.status.is_some()).all(|q| {
                        items.iter().any(|i| {
                            i["requestId"] == q.id.as_str()
                                && i["startTime"] == q.start
                                && i["requestBodySize"] == q.req_body.len()
                                && i["responseBodySize"] == q.resp_body.len()
                        })
                    });
                if ok {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("ingestão não terminou para {n} requests");
    }

    pub async fn get(&mut self, id: &str, extra: Value) -> Reply {
        let mut a = json!({"vmUri":self.uri,"requestId":id});
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        self.c.call("get_request", a).await
    }

    pub async fn curl(&mut self, extra: Value) -> Reply {
        let mut a = json!({"vmUri":self.uri,"requests":[{"requestId": self.reqs[0].id}]});
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        self.c.call("get_curl", a).await
    }

    pub async fn to_history(&mut self) {
        self.vm.kill().await;
        let u = self.uri.clone();
        self.c.wait_state(&u, "history").await;
    }
}
