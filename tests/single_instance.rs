//! Black-box checks of the one-daemon-per-data-dir contract; every process here is started by the test.
#![cfg(unix)]
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_dnm");

struct Env {
    tmp: tempfile::TempDir,
    clients: Vec<Child>,
}

impl Env {
    fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("home")).unwrap();
        Env {
            tmp,
            clients: Vec::new(),
        }
    }

    fn data(&self) -> PathBuf {
        self.tmp.path().join("data")
    }

    fn command(&self) -> Command {
        let mut c = Command::new(EXE);
        c.env("HOME", self.tmp.path().join("home"))
            .env("DART_NETWORK_MCP_DATA", self.data())
            .env("DART_NETWORK_MCP_KEY_FILE", self.tmp.path().join("key"))
            .env("DART_NETWORK_MCP_IDLE_EXIT_MS", "500")
            .env_remove("LOCALAPPDATA");
        c
    }

    fn daemon_json(&self) -> Option<Value> {
        serde_json::from_slice(&std::fs::read(self.data().join("daemon.json")).ok()?).ok()
    }

    fn start(&mut self) -> Client {
        let mut child = self
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        self.clients.push(child);
        Client {
            stdin: Some(stdin),
            lines: rx,
        }
    }

    fn pids_of_clients(&self) -> Vec<u32> {
        self.clients.iter().map(Child::id).collect()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for c in &mut self.clients {
            let _ = c.kill();
            let _ = c.wait();
        }
        // The daemon is a detached grandchild started by our proxies, under this temp data dir only.
        if let Some(pid) = self.daemon_json().and_then(|j| j["pid"].as_u64())
            && alive(pid as u32)
        {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    }
}

struct Client {
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Client {
    fn request(&mut self, id: u64, method: &str) -> Value {
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": {
            "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}});
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).expect("reply within 30s");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == json!(id) {
                return v;
            }
        }
    }

    fn close(&mut self) {
        self.stdin = None;
    }
}

fn alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

fn wait_for(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    cond()
}

fn daemon_pid(env: &Env) -> u32 {
    env.daemon_json().expect("daemon.json")["pid"]
        .as_u64()
        .unwrap() as u32
}

/// Sends one handshake line and returns whatever the daemon answers before closing.
fn raw_hello(port: u64, hello: Value) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    writeln!(s, "{hello}").unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

#[test]
fn two_proxies_share_one_daemon() {
    let mut env = Env::new();
    let mut a = env.start();
    let mut b = env.start();
    let ra = a.request(1, "initialize");
    let rb = b.request(1, "initialize");
    for r in [&ra, &rb] {
        assert_eq!(r["result"]["serverInfo"]["name"], "dart-network-mcp");
    }
    let info = env.daemon_json().unwrap();
    assert_eq!(info["runtime"], "rust");
    let pid = info["pid"].as_u64().unwrap() as u32;
    assert!(alive(pid));
    assert!(!env.pids_of_clients().contains(&pid));
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(daemon_pid(&env), pid);
    assert!(
        alive(pid),
        "daemon outlives the idle timer while clients are connected"
    );
}

fn seed_database(env: &Env, key: Option<&str>) {
    std::fs::create_dir_all(env.data()).unwrap();
    let db = rusqlite::Connection::open(env.data().join("network.sqlite")).unwrap();
    if let Some(k) = key {
        db.pragma_update(None, "key", format!("x'{k}'")).unwrap();
    }
    db.execute_batch("CREATE TABLE marker (v TEXT); INSERT INTO marker VALUES ('kept');")
        .unwrap();
}

/// Stores from the first Dart versions are plaintext and never had a key.
#[test]
fn plaintext_database_without_a_key_is_encrypted_and_served() {
    let mut env = Env::new();
    seed_database(&env, None);
    let mut a = env.start();
    let r = a.request(1, "initialize");
    assert_eq!(r["result"]["serverInfo"]["name"], "dart-network-mcp");

    let key = std::fs::read_to_string(env.tmp.path().join("key")).unwrap();
    let db = rusqlite::Connection::open(env.data().join("network.sqlite")).unwrap();
    db.pragma_update(None, "key", format!("x'{key}'")).unwrap();
    let v: String = db
        .query_row("SELECT v FROM marker", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, "kept");
}

#[test]
fn encrypted_database_without_its_key_is_refused_and_left_alone() {
    let env = Env::new();
    seed_database(&env, Some(&"ab".repeat(32)));
    let path = env.data().join("network.sqlite");
    let before = std::fs::read(&path).unwrap();
    let status = env.command().arg("--daemon").status().unwrap();
    assert_eq!(status.code(), Some(1));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!env.tmp.path().join("key").exists());
}

#[test]
fn daemon_json_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let mut env = Env::new();
    let mut a = env.start();
    a.request(1, "initialize");
    let mode = std::fs::metadata(env.data().join("daemon.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn daemon_exits_after_last_client() {
    let mut env = Env::new();
    let mut a = env.start();
    a.request(1, "initialize");
    let pid = daemon_pid(&env);
    a.close();
    assert!(
        wait_for(Duration::from_secs(10), || !alive(pid)),
        "daemon still alive after idle exit"
    );
    assert!(env.daemon_json().is_none(), "daemon.json removed on exit");
}

#[test]
fn shutdown_needs_the_rust_runtime_marker() {
    let mut env = Env::new();
    let mut a = env.start();
    a.request(1, "initialize");
    let info = env.daemon_json().unwrap();
    let (port, token, pid) = (
        info["port"].as_u64().unwrap(),
        info["token"].clone(),
        daemon_pid(&env),
    );

    // What an old Dart proxy sends on a build mismatch.
    let reply = raw_hello(port, json!({"token": token, "shutdown": true}));
    assert_eq!(reply, "");
    std::thread::sleep(Duration::from_millis(500));
    assert!(alive(pid));
    assert_eq!(a.request(2, "ping")["result"], json!({}));

    let reply = raw_hello(
        port,
        json!({"token": token, "shutdown": true, "runtime": "rust"}),
    );
    assert_eq!(reply.trim(), r#"{"ok":true}"#);
    assert!(wait_for(Duration::from_secs(10), || !alive(pid)));
}

#[test]
fn wrong_token_closes_without_reply_and_stale_build_gets_the_daemon_build() {
    let mut env = Env::new();
    let mut a = env.start();
    a.request(1, "initialize");
    let info = env.daemon_json().unwrap();
    let port = info["port"].as_u64().unwrap();
    assert_eq!(
        raw_hello(port, json!({"token": "nope", "build": info["build"]})),
        ""
    );
    let reply: Value = serde_json::from_str(
        raw_hello(port, json!({"token": info["token"], "build": "1-2"})).trim(),
    )
    .unwrap();
    assert_eq!(reply, json!({"ok": false, "build": info["build"]}));
}

/// A sleeper we compile ourselves: copies of system binaries are killed by macOS code signing.
fn sleeper() -> &'static Path {
    static BIN: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
    &BIN.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("sleeper.rs");
        std::fs::write(
            &src,
            "fn main() { std::thread::sleep(std::time::Duration::from_secs(300)); }",
        )
        .unwrap();
        let out = dir.path().join("sleeper");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let st = Command::new(rustc)
            .arg(&src)
            .arg("-o")
            .arg(&out)
            .status()
            .unwrap();
        assert!(st.success());
        (dir, out)
    })
    .1
}

fn spawn_fake_legacy(dir: &Path, name: &str) -> (Child, PathBuf) {
    let bin_dir = dir.join(name);
    std::fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("dart_network_mcp");
    std::fs::copy(sleeper(), &bin).unwrap();
    let child = Command::new(&bin).stdin(Stdio::null()).spawn().unwrap();
    (child, bin)
}

fn write_legacy_daemon_json(env: &Env, pid: u32) {
    std::fs::create_dir_all(env.data()).unwrap();
    let body = json!({"pid": pid, "port": 1, "token": "t", "build": "123-456"});
    std::fs::write(env.data().join("daemon.json"), body.to_string()).unwrap();
}

fn takeover_cmd(env: &Env, legacy_exe: &Path) -> Command {
    let mut c = env.command();
    c.arg("--takeover")
        .env("DART_NETWORK_MCP_LEGACY_EXE", legacy_exe)
        .env("DART_NETWORK_MCP_TAKEOVER_WAIT_MS", "300")
        .env("DART_NETWORK_MCP_TAKEOVER_TERM_MS", "1000");
    c
}

#[test]
fn takeover_stops_the_registered_legacy_daemon_and_nothing_else() {
    let env = Env::new();
    let (mut legacy, bin) = spawn_fake_legacy(env.tmp.path(), "legacy");
    // Same binary name in another place, and a plain sleep: neither is the MCP legacy install.
    let (mut other_dir, _) = spawn_fake_legacy(env.tmp.path(), "unrelated");
    let mut bystander = Command::new(sleeper()).spawn().unwrap();
    assert!(legacy.try_wait().unwrap().is_none());
    write_legacy_daemon_json(&env, legacy.id());

    let status = takeover_cmd(&env, &bin).status().unwrap();
    assert!(status.success());
    assert!(
        legacy.try_wait().unwrap().is_some(),
        "legacy daemon should be gone"
    );
    assert!(env.daemon_json().is_none(), "stale registration removed");
    assert!(other_dir.try_wait().unwrap().is_none());
    assert!(bystander.try_wait().unwrap().is_none());
    let _ = other_dir.kill();
    let _ = other_dir.wait();
    let _ = bystander.kill();
    let _ = bystander.wait();
}

#[test]
fn takeover_stops_unregistered_legacy_processes_of_the_same_binary() {
    let env = Env::new();
    let (mut stray, bin) = spawn_fake_legacy(env.tmp.path(), "legacy");
    let status = takeover_cmd(&env, &bin).status().unwrap();
    assert!(status.success());
    assert!(stray.try_wait().unwrap().is_some());
}

#[test]
fn takeover_ignores_a_registered_pid_that_is_not_the_mcp() {
    let env = Env::new();
    let mut other = Command::new(sleeper()).spawn().unwrap();
    write_legacy_daemon_json(&env, other.id());
    let status = takeover_cmd(&env, Path::new("/nonexistent/dart_network_mcp"))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        other.try_wait().unwrap().is_none(),
        "reused pid must survive"
    );
    assert!(env.daemon_json().is_none());
    let _ = other.kill();
    let _ = other.wait();
}

#[test]
fn a_proxy_replaces_a_legacy_daemon_with_a_rust_one() {
    let env = Env::new();
    let (mut legacy, bin) = spawn_fake_legacy(env.tmp.path(), "legacy");
    write_legacy_daemon_json(&env, legacy.id());
    let mut proxy = env.command();
    proxy
        .env("DART_NETWORK_MCP_LEGACY_EXE", &bin)
        .env("DART_NETWORK_MCP_TAKEOVER_WAIT_MS", "300")
        .env("DART_NETWORK_MCP_TAKEOVER_TERM_MS", "1000");
    let mut proxy = proxy
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = proxy.stdin.take().unwrap();
    let out = proxy.stdout.take().unwrap();
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}})).unwrap();
    let line = BufReader::new(out).lines().next().unwrap().unwrap();
    assert!(line.contains("dart-network-mcp"));
    assert!(legacy.try_wait().unwrap().is_some());
    assert_eq!(env.daemon_json().unwrap()["runtime"], "rust");
    drop(stdin);
    let _ = proxy.wait();
}
