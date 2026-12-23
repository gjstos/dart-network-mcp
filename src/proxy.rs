//! Stdio on one side, the shared daemon on the other; starts the daemon only when none answers.
use crate::daemon::{DaemonInfo, current_build_id, exe_path, read_daemon_info};
use crate::takeover;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Stdout};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;

type Reader = BufReader<OwnedReadHalf>;

enum Hello {
    Ok(Reader, OwnedWriteHalf),
    BuildMismatch,
    Refused,
}

async fn connect(info: &DaemonInfo) -> Option<TcpStream> {
    let c = TcpStream::connect(("127.0.0.1", info.port));
    tokio::time::timeout(Duration::from_secs(1), c)
        .await
        .ok()?
        .ok()
}

async fn handshake(sock: TcpStream, info: &DaemonInfo) -> Hello {
    let (r, mut w) = sock.into_split();
    let mut reader = BufReader::new(r);
    let msg = json!({"token": info.token, "build": current_build_id()}).to_string() + "\n";
    if w.write_all(msg.as_bytes()).await.is_err() {
        return Hello::Refused;
    }
    let mut line = String::new();
    let read = tokio::time::timeout(
        Duration::from_secs(5),
        (&mut reader).take(4096).read_line(&mut line),
    )
    .await;
    if !matches!(read, Ok(Ok(n)) if n > 0) {
        return Hello::Refused;
    }
    match serde_json::from_str::<Value>(line.trim()) {
        Ok(v) if v.get("ok") == Some(&Value::Bool(true)) => Hello::Ok(reader, w),
        Ok(_) => Hello::BuildMismatch,
        Err(_) => Hello::Refused,
    }
}

/// A Rust daemon from an older build is replaced; its clients reconnect to the new one.
async fn replace_daemon(dir: &Path, info: &DaemonInfo) {
    if let Some(mut s) = connect(info).await {
        let msg = json!({"token": info.token, "shutdown": true, "runtime": crate::daemon::RUNTIME})
            .to_string()
            + "\n";
        if s.write_all(msg.as_bytes()).await.is_ok() {
            let mut buf = [0u8; 64];
            let _ = tokio::time::timeout(Duration::from_secs(3), s.read(&mut buf)).await;
        }
    }
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if read_daemon_info(dir).is_none_or(|c| c.pid != info.pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn spawn_daemon() {
    let Some(exe) = exe_path() else {
        return;
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A new session keeps the daemon alive when the client's terminal or process group goes away.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0000_0008 | 0x0000_0200);
    }
    match cmd.spawn() {
        // This proxy can outlive the daemon: without a wait it would stay behind as a zombie.
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => eprintln!("dart-network-mcp: cannot start daemon: {e}"),
    }
}

/// Just enough of a JSON-RPC message to pair requests with replies.
#[derive(serde::Deserialize)]
struct Head {
    id: Option<Value>,
    method: Option<serde::de::IgnoredAny>,
}

/// Requests sent to the daemon and not answered yet.
#[derive(Default)]
struct Pending(Vec<Value>);

impl Pending {
    fn sent(&mut self, line: &[u8]) {
        if let Ok(Head {
            id: Some(id),
            method: Some(_),
        }) = serde_json::from_slice(line)
        {
            self.0.push(id);
        }
    }

    fn answered(&mut self, line: &[u8]) {
        if let Ok(Head {
            id: Some(id),
            method: None,
        }) = serde_json::from_slice(line)
            && let Some(i) = self.0.iter().position(|p| *p == id)
        {
            self.0.swap_remove(i);
        }
    }
}

enum End {
    ClientGone,
    DaemonGone,
}

async fn emit(out: &mut Stdout, line: &[u8]) -> bool {
    out.write_all(line).await.is_ok() && out.flush().await.is_ok()
}

/// Relays whole lines until one side goes away. Only this task writes stdout, so lines never mix.
async fn pipe(
    mut reader: Reader,
    mut writer: OwnedWriteHalf,
    input: &mut mpsc::Receiver<Vec<u8>>,
    out: &mut Stdout,
    pending: &mut Pending,
) -> End {
    // Survives a cancelled `read_until`, which leaves a partial line here.
    let mut buf = Vec::new();
    loop {
        tokio::select! {
            read = reader.read_until(b'\n', &mut buf) => {
                if !matches!(read, Ok(n) if n > 0) || !buf.ends_with(b"\n") {
                    return End::DaemonGone;
                }
                pending.answered(&buf);
                if !emit(out, &buf).await {
                    return End::ClientGone;
                }
                buf.clear();
            }
            line = input.recv() => {
                let Some(line) = line else { break };
                pending.sent(&line);
                if writer.write_all(&line).await.is_err() {
                    return End::DaemonGone;
                }
            }
        }
    }
    // Stdin closed: the daemon sees EOF, and in-flight replies get a moment to drain.
    drop(writer);
    let drain = async {
        while matches!(reader.read_until(b'\n', &mut buf).await, Ok(n) if n > 0) {
            if !emit(out, &buf).await {
                return;
            }
            buf.clear();
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), drain).await;
    End::ClientGone
}

async fn establish(dir: &Path, timeout: Duration) -> Option<(Reader, OwnedWriteHalf)> {
    let deadline = Instant::now() + timeout;
    let mut last_spawn: Option<Instant> = None;
    while Instant::now() < deadline {
        if let Some(info) = read_daemon_info(dir) {
            if !info.is_rust() {
                // A Dart daemon registered: the lock and the database must be freed for Rust first.
                let d = dir.to_path_buf();
                let _ = tokio::task::spawn_blocking(move || takeover::evict_legacy(&d)).await;
                continue;
            }
            if let Some(sock) = connect(&info).await {
                match handshake(sock, &info).await {
                    Hello::Ok(r, w) => return Some((r, w)),
                    Hello::BuildMismatch => {
                        replace_daemon(dir, &info).await;
                        continue;
                    }
                    Hello::Refused => {}
                }
            }
        }
        if last_spawn.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
            last_spawn = Some(Instant::now());
            spawn_daemon();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

/// The daemon has no stdio of its own, so its log is the only place that says why it did not start.
fn report_unreachable(dir: &Path) {
    let path = dir.join("daemon.log");
    let reason = std::fs::read_to_string(&path).unwrap_or_default();
    eprintln!(
        "dart-network-mcp: could not reach or start the daemon (log: {})\n{}",
        path.display(),
        reason.trim()
    );
}

pub async fn run(dir: PathBuf, timeout: Duration) -> i32 {
    let _running = takeover::register(&dir);
    let (tx, mut input) = mpsc::channel(64);
    tokio::spawn(async move {
        let mut stdin = BufReader::new(tokio::io::stdin());
        let mut line = Vec::new();
        while matches!(stdin.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
            if !line.ends_with(b"\n") {
                line.push(b'\n');
            }
            if tx.send(std::mem::take(&mut line)).await.is_err() {
                return;
            }
        }
    });
    let mut out = tokio::io::stdout();
    let mut pending = Pending::default();
    let mut quick_losses = 0;
    let mut reconnecting = false;
    loop {
        let Some((r, w)) = establish(&dir, timeout).await else {
            report_unreachable(&dir);
            return 1;
        };
        if reconnecting {
            // Another build may offer other tools.
            let note = b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n";
            if !emit(&mut out, note).await {
                return 0;
            }
        }
        let since = Instant::now();
        if let End::ClientGone = pipe(r, w, &mut input, &mut out, &mut pending).await {
            return 0;
        }
        // The daemon was replaced or died. Its answers are lost, and a call may have taken effect,
        // so the client is told instead of the call being repeated.
        for id in pending.0.drain(..) {
            let e = json!({"jsonrpc": "2.0", "id": id, "error": {
                "code": -32000, "message": "the dart-network-mcp daemon restarted; try again"}});
            if !emit(&mut out, format!("{e}\n").as_bytes()).await {
                return 0;
            }
        }
        quick_losses = if since.elapsed() < Duration::from_secs(5) {
            quick_losses + 1
        } else {
            0
        };
        if quick_losses == 5 {
            report_unreachable(&dir);
            return 1;
        }
        reconnecting = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unanswered_requests_stay_pending() {
        let mut p = Pending::default();
        p.sent(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        p.sent(br#"{"jsonrpc":"2.0","id":"a","method":"tools/call","params":{"id":9}}"#);
        p.sent(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        p.sent(br#"{"jsonrpc":"2.0","id":5,"result":{}}"#);
        p.sent(b"garbage");
        assert_eq!(p.0, [json!(1), json!("a")]);
        p.answered(br#"{"jsonrpc":"2.0","id":1,"result":{"id":"a"}}"#);
        p.answered(br#"{"jsonrpc":"2.0","method":"notifications/x"}"#);
        assert_eq!(p.0, [json!("a")]);
    }
}
