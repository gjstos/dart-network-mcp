//! Stdio on one side, the shared daemon on the other; starts the daemon only when none answers.
use crate::daemon::{DaemonInfo, current_build_id, read_daemon_info};
use crate::takeover;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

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

/// A Rust daemon from an older build is replaced; its clients lose the connection.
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
    let Ok(exe) = std::env::current_exe() else {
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
    if let Err(e) = cmd.spawn() {
        eprintln!("dart-network-mcp: cannot start daemon: {e}");
    }
}

/// One shutdown path: stdout is written by a single task so flushes never race.
async fn pipe(mut reader: Reader, mut writer: OwnedWriteHalf) -> i32 {
    let mut down = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if out.write_all(&buf[..n]).await.is_err() || out.flush().await.is_err() {
                        return;
                    }
                }
            }
        }
    });
    let mut up = tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if writer.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            }
        }
        // Dropping the write half after the loop closes the daemon's read side.
    });
    tokio::select! {
        _ = &mut up => {
            // Stdin closed: give in-flight replies a moment to drain.
            let _ = tokio::time::timeout(Duration::from_secs(5), &mut down).await;
            0
        }
        _ = &mut down => 1,
    }
}

pub async fn run(dir: PathBuf, timeout: Duration) -> i32 {
    let deadline = Instant::now() + timeout;
    let mut last_spawn: Option<Instant> = None;
    while Instant::now() < deadline {
        if let Some(info) = read_daemon_info(&dir) {
            if !info.is_rust() {
                // A Dart daemon registered: the lock and the database must be freed for Rust first.
                let d = dir.clone();
                let _ = tokio::task::spawn_blocking(move || takeover::evict_legacy(&d)).await;
                continue;
            }
            if let Some(sock) = connect(&info).await {
                match handshake(sock, &info).await {
                    Hello::Ok(r, w) => return pipe(r, w).await,
                    Hello::BuildMismatch => {
                        replace_daemon(&dir, &info).await;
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
    eprintln!("dart-network-mcp: could not reach or start the daemon");
    1
}
