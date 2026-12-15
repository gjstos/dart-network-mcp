#![allow(dead_code)]
//! Helpers do tester de ciclo de vida: só falam com o binário por CLI, daemon.json, socket e MCP.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const BIN: &str = env!("CARGO_BIN_EXE_dnm");

pub fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    f()
}

pub fn pid_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

pub fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

pub fn sha256_hex(b: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(b))
}

pub fn sha1_8(s: &str) -> String {
    use sha1::{Digest, Sha1};
    hex::encode(Sha1::digest(s.as_bytes()))[..8].to_string()
}

/// Ambiente isolado: dados, chave e HOME dentro de um diretório temporário próprio.
pub struct Env {
    pub root: PathBuf,
    pub data: PathBuf,
    pub key_file: PathBuf,
    pub idle_ms: u64,
}

impl Env {
    pub fn new(idle_ms: u64) -> Env {
        let root =
            std::env::temp_dir().join(format!("dnm-t2-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("dtd")).unwrap();
        Env {
            data: root.join("data"),
            key_file: root.join("key"),
            root,
            idle_ms,
        }
    }

    pub fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        c.env("HOME", self.root.join("home"))
            .env("DART_NETWORK_MCP_DATA", &self.data)
            .env("DART_NETWORK_MCP_KEY_FILE", &self.key_file)
            .env("DART_NETWORK_MCP_IDLE_EXIT_MS", self.idle_ms.to_string())
            .env("DART_NETWORK_MCP_DTD_DIR", self.root.join("dtd"))
            .env_remove("DTD_URI");
        c
    }

    pub fn spawn_daemon(&self) -> Child {
        let log = std::fs::File::create(self.root.join("daemon.stdio")).unwrap();
        let mut c = self.cmd();
        c.arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        c.spawn().unwrap()
    }

    pub fn daemon_json(&self) -> Option<Value> {
        let s = std::fs::read_to_string(self.data.join("daemon.json")).ok()?;
        serde_json::from_str(&s).ok()
    }

    /// Espera o daemon `pid` publicar o daemon.json.
    pub fn wait_daemon_json(&self, pid: u32) -> Value {
        let mut out = None;
        wait_until(Duration::from_secs(20), || {
            if let Some(j) = self.daemon_json()
                && j["pid"].as_u64() == Some(pid as u64)
            {
                out = Some(j);
                return true;
            }
            false
        });
        out.expect("daemon.json do daemon recém-criado não apareceu")
    }

    pub fn key_hex(&self) -> String {
        std::fs::read_to_string(&self.key_file)
            .unwrap()
            .trim()
            .to_string()
    }

    pub fn open_db(&self, key_hex: &str) -> rusqlite::Result<rusqlite::Connection> {
        open_db(&self.data.join("network.sqlite"), key_hex)
    }

    /// Derruba o daemon publicado em daemon.json pelo `shutdown` com runtime.
    pub fn shutdown(&self) {
        if let Some(j) = self.daemon_json() {
            let pid = j["pid"].as_i64().unwrap_or(0) as i32;
            if pid > 0 && pid_alive(pid) {
                let _ = send_line(
                    j["port"].as_u64().unwrap() as u16,
                    &json!({"token": j["token"], "build": "x", "shutdown": true, "runtime": "rust"}),
                );
                wait_until(Duration::from_secs(15), || !pid_alive(pid));
            }
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.shutdown();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub fn rand_suffix() -> String {
    let mut b = [0u8; 6];
    getrandom::fill(&mut b).unwrap();
    hex::encode(b)
}

pub fn open_db(path: &Path, key_hex: &str) -> rusqlite::Result<rusqlite::Connection> {
    let c = rusqlite::Connection::open(path)?;
    if !key_hex.is_empty() {
        c.execute_batch(&format!("PRAGMA key = \"x'{key_hex}'\";"))?;
    }
    // Força a leitura da primeira página: é aqui que chave errada/sem chave falha.
    c.execute_batch("PRAGMA busy_timeout = 5000;")?;
    c.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
        r.get::<_, i64>(0)
    })?;
    Ok(c)
}

pub fn send_line(port: u16, v: &Value) -> std::io::Result<String> {
    let mut s = TcpStream::connect(("127.0.0.1", port))?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    s.write_all(format!("{v}\n").as_bytes())?;
    let mut buf = Vec::new();
    let mut b = [0u8; 512];
    loop {
        match s.read(&mut b) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&b[..n]);
                if buf.contains(&b'\n') {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    Ok(String::from_utf8_lossy(&buf).to_string())
}

pub fn all_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(all_files(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

pub fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

// ---------------------------------------------------------------- MCP via proxy

pub struct Mcp {
    pub child: Child,
    stdin: Option<std::process::ChildStdin>,
    rx: Receiver<String>,
    next: i64,
}

impl Mcp {
    pub fn start(env: &Env) -> Mcp {
        let mut c = env.cmd();
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = c.spawn().unwrap();
        let stdin = child.stdin.take();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        let mut m = Mcp {
            child,
            stdin,
            rx,
            next: 1,
        };
        m.request(
            "initialize",
            json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}),
        );
        m.notify("notifications/initialized");
        m
    }

    fn write(&mut self, v: Value) {
        let s = self.stdin.as_mut().unwrap();
        s.write_all(format!("{v}\n").as_bytes()).unwrap();
        s.flush().unwrap();
    }

    fn notify(&mut self, method: &str) {
        self.write(json!({"jsonrpc":"2.0","method":method}));
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let line = self
                .rx
                .recv_timeout(left)
                .expect("proxy não respondeu em 30 s");
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && v["id"] == json!(id)
            {
                return v;
            }
        }
    }

    /// Resultado JSON do texto da tool (sucesso ou `{error:{code,..}}`).
    pub fn tool(&mut self, name: &str, args: Value) -> Value {
        let r = self.request("tools/call", json!({"name": name, "arguments": args}));
        let text = r["result"]["content"][0]["text"].as_str().unwrap_or("null");
        serde_json::from_str(text).unwrap_or(Value::Null)
    }

    pub fn close(mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------- VM falso

pub struct FakeVm {
    pub port: u16,
    pub ws_uri: String,
    pub drop_all: Arc<AtomicBool>,
}

pub struct Marker {
    pub url: &'static str,
    pub header: &'static str,
    pub req_body: &'static str,
    pub resp_body: &'static str,
}

pub const MARKER: Marker = Marker {
    url: "https://api.example.test/marker-url-9f3a",
    header: "hdr-marker-77c1",
    req_body: "req-body-marker-55d2",
    resp_body: "resp-body-marker-31e8",
};

fn ints(s: &str) -> Value {
    Value::Array(s.bytes().map(|b| json!(b)).collect())
}

fn profile_entry() -> (Value, Value) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    let base = json!({
        "id": "req-1", "isolateId": "isolates/1", "method": "POST", "uri": MARKER.url,
        "startTime": now - 200_000, "endTime": now - 100_000,
        "request": {"startTime": now - 200_000, "endTime": now - 190_000,
            "headers": {"x-marker": [MARKER.header], "content-type": ["application/json"]},
            "contentLength": MARKER.req_body.len(), "connectionInfo": {}, "cookies": [],
            "followRedirects": true, "maxRedirects": 5, "persistentConnection": true},
        "response": {"startTime": now - 150_000, "endTime": now - 100_000,
            "headers": {"x-resp": ["v"]}, "statusCode": 200, "reasonPhrase": "OK",
            "contentLength": MARKER.resp_body.len(), "compressionState": "decompressed",
            "connectionInfo": {}, "cookies": [], "isRedirect": false,
            "persistentConnection": true, "redirects": []},
    });
    let mut full = base.clone();
    full["requestBody"] = ints(MARKER.req_body);
    full["responseBody"] = ints(MARKER.resp_body);
    full["events"] = json!([]);
    (base, full)
}

impl FakeVm {
    pub fn start() -> FakeVm {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let drop_all = Arc::new(AtomicBool::new(false));
        let d2 = drop_all.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let l = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let Ok((s, _)) = l.accept().await else {
                        continue;
                    };
                    let d = d2.clone();
                    tokio::spawn(async move { serve(s, d).await });
                }
            });
        });
        FakeVm {
            port,
            ws_uri: format!("ws://127.0.0.1:{port}/tok=/ws"),
            drop_all,
        }
    }
}

async fn serve(s: tokio::net::TcpStream, drop_all: Arc<AtomicBool>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let Ok(ws) = tokio_tungstenite::accept_async(s).await else {
        return;
    };
    let (mut tx, mut rx) = ws.split();
    let (base, full) = profile_entry();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if drop_all.load(Ordering::SeqCst) { return; }
            }
            m = rx.next() => {
                let Some(Ok(Message::Text(t))) = m else {
                    match m { Some(Ok(Message::Ping(p))) => { let _ = tx.send(Message::Pong(p)).await; continue; }
                              Some(Ok(_)) => continue, _ => return } };
                let Ok(req) = serde_json::from_str::<Value>(&t) else { continue };
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() as i64;
                let result = match method {
                    "getVM" => json!({"type":"VM","name":"vm","version":"3.9.0","pid":1,
                        "isolates":[{"type":"@Isolate","id":"isolates/1","name":"main","number":"1"}],
                        "systemIsolates":[]}),
                    "getIsolate" => json!({"type":"Isolate","id":"isolates/1","name":"main","number":"1",
                        "rootLib":{"type":"@Library","id":"libraries/1","name":"main","uri":"package:app/main.dart"},
                        "extensionRPCs":["ext.dart.io.getHttpProfile","ext.dart.io.httpEnableTimelineLogging",
                            "ext.dart.io.getHttpProfileRequest","ext.dart.io.clearHttpProfile","ext.dart.io.getVersion"]}),
                    "getVersion" => json!({"type":"Version","major":4,"minor":0}),
                    "streamListen" | "streamCancel" => json!({"type":"Success"}),
                    "ext.dart.io.getVersion" => json!({"type":"Version","major":1,"minor":6}),
                    "ext.dart.io.httpEnableTimelineLogging" =>
                        json!({"type":"HttpTimelineLoggingState","enabled":true}),
                    "ext.dart.io.getHttpProfile" =>
                        json!({"type":"HttpProfile","timestamp":now,"requests":[base.clone()]}),
                    "ext.dart.io.getHttpProfileRequest" => full.clone(),
                    "ext.dart.io.clearHttpProfile" => json!({"type":"Success"}),
                    _ => {
                        let e = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}});
                        let _ = tx.send(Message::Text(e.to_string().into())).await;
                        continue;
                    }
                };
                let r = json!({"jsonrpc":"2.0","id":id,"result":result});
                if tx.send(Message::Text(r.to_string().into())).await.is_err() { return; }
            }
        }
    }
}

// ---------------------------------------------------------------- legado

/// DDL do banco como o binário o cria (colunas não estão no contrato público).
pub fn fresh_schema() -> (Vec<(String, String, String)>, i64) {
    static S: Mutex<Option<(Vec<(String, String, String)>, i64)>> = Mutex::new(None);
    let mut g = S.lock().unwrap();
    if let Some(v) = g.as_ref() {
        return v.clone();
    }
    let env = Env::new(60_000);
    let mut d = env.spawn_daemon();
    env.wait_daemon_json(d.id());
    env.shutdown();
    let _ = d.wait();
    let db = env.open_db(&env.key_hex()).unwrap();
    let mut st = db
        .prepare("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'")
        .unwrap();
    let v: Vec<(String, String, String)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    let uv: i64 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    *g = Some((v.clone(), uv));
    (v, uv)
}

pub fn now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64
}

pub const DAY_US: i64 = 86_400 * 1_000_000;

/// Chave 256 bits em hex gravada 0600 no arquivo de chave do ambiente.
pub fn write_key(env: &Env) -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).unwrap();
    let k = hex::encode(b);
    std::fs::write(&env.key_file, &k).unwrap();
    std::fs::set_permissions(&env.key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    k
}

/// Cria o banco com o DDL do binário; `key` vazio = texto puro (legado). `uv` = user_version.
pub fn seed_db(env: &Env, key: &str, uv: i64) -> rusqlite::Connection {
    std::fs::create_dir_all(&env.data).unwrap();
    std::fs::set_permissions(&env.data, std::fs::Permissions::from_mode(0o700)).unwrap();
    let c = rusqlite::Connection::open(env.data.join("network.sqlite")).unwrap();
    if !key.is_empty() {
        c.execute_batch(&format!("PRAGMA key = \"x'{key}'\";"))
            .unwrap();
    }
    for (t, _, sql) in fresh_schema().0 {
        if t == "table" {
            c.execute_batch(&sql).unwrap();
        }
    }
    for (t, _, sql) in fresh_schema().0 {
        if t == "index" {
            c.execute_batch(&sql).unwrap();
        }
    }
    c.execute("INSERT INTO retention(days) VALUES (7)", [])
        .unwrap();
    c.execute_batch(&format!("PRAGMA user_version = {uv};"))
        .unwrap();
    c
}

pub fn add_session(c: &rusqlite::Connection, vm: &str, state: &str, disconnected_us: Option<i64>) {
    c.execute(
        "INSERT INTO sessions(vm_uri,state,app_name,isolate_ids,started_at,disconnected_at,disconnect_reason,http_profile_available)
         VALUES (?1,?2,'legacyapp','[]',?3,?4,?5,1)",
        rusqlite::params![vm, state, now_us() - 30 * DAY_US, disconnected_us, disconnected_us.map(|_| "socket closed")],
    )
    .unwrap();
}

pub fn blob_path(vm: &str, start: i64, rid: &str, kind: &str) -> String {
    format!(
        "blob:{}/{}_{}.{}",
        sha256_hex(vm.as_bytes()),
        start,
        sha256_hex(rid.as_bytes()),
        kind
    )
}

/// Linha de `requests` com os três caminhos dados.
pub fn add_request(
    c: &rusqlite::Connection,
    vm: &str,
    rid: &str,
    start: i64,
    hp: &str,
    rq: Option<&str>,
    rs: Option<&str>,
) {
    c.execute(
        "INSERT INTO requests(vm_uri,request_id,isolate_id,method,uri,start_time,end_time,status_code,reason_phrase,
            headers_path,request_body_path,response_body_path,request_body_size,response_body_size,body_unavailable,error)
         VALUES (?1,?2,'isolates/1','GET','https://legacy.example.test/x',?3,?4,200,'OK',?5,?6,?7,0,0,0,NULL)",
        rusqlite::params![vm, rid, start, start + 1000, hp, rq, rs],
    )
    .unwrap();
}

pub fn add_blob(c: &rusqlite::Connection, path: &str, data: &[u8]) {
    c.execute(
        "INSERT INTO blobs(path,data) VALUES (?1,?2)",
        rusqlite::params![path, data],
    )
    .unwrap();
}

/// Retrato lógico (todas as linhas de todas as tabelas) para comparar estados.
pub fn dump_tables(c: &rusqlite::Connection) -> Vec<String> {
    let mut out = vec![];
    for t in ["sessions", "requests", "blobs", "retention"] {
        let mut st = c.prepare(&format!("SELECT * FROM {t}")).unwrap();
        let n = st.column_count();
        let mut rows = st.query([]).unwrap();
        while let Some(r) = rows.next().unwrap() {
            let cols: Vec<String> = (0..n)
                .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                .collect();
            out.push(format!("{t}|{}", cols.join("|")));
        }
    }
    out.sort();
    out
}
