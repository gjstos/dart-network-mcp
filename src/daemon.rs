//! The one background process per data directory that owns the store, the VM sessions and discovery.
use crate::core::Core;
use crate::manager::Manager;
use crate::{
    keystore, mcp,
    store::{self, Store},
    takeover, tools,
};
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

pub const RUNTIME: &str = "rust";

#[derive(Clone, Debug, PartialEq)]
pub struct DaemonInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub build: String,
    /// Absent in daemon.json written by the Dart implementation.
    pub runtime: Option<String>,
}

impl DaemonInfo {
    pub fn is_rust(&self) -> bool {
        self.runtime.as_deref() == Some(RUNTIME)
    }

    fn to_json(&self) -> Value {
        json!({"pid": self.pid, "port": self.port, "token": self.token,
               "build": self.build, "runtime": RUNTIME})
    }
}

pub fn resolve_data_dir() -> PathBuf {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(p) = env("DART_NETWORK_MCP_DATA") {
        return PathBuf::from(p);
    }
    if let Some(p) = env("LOCALAPPDATA") {
        return PathBuf::from(p).join("dart-network-mcp");
    }
    let home = env("HOME")
        .or_else(|| env("USERPROFILE"))
        .unwrap_or_default();
    PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("dart-network-mcp")
}

pub fn daemon_info_path(dir: &Path) -> PathBuf {
    dir.join("daemon.json")
}

pub fn read_daemon_info(dir: &Path) -> Option<DaemonInfo> {
    let v: Value = serde_json::from_slice(&std::fs::read(daemon_info_path(dir)).ok()?).ok()?;
    Some(DaemonInfo {
        pid: u32::try_from(v.get("pid")?.as_u64()?).ok()?,
        port: u16::try_from(v.get("port")?.as_u64()?).ok()?,
        token: v.get("token")?.as_str()?.to_string(),
        build: v.get("build")?.as_str()?.to_string(),
        runtime: v.get("runtime").and_then(Value::as_str).map(str::to_string),
    })
}

/// Resolved once at startup: after an upgrade Linux reports the replaced file as "(deleted)".
pub fn exe_path() -> Option<&'static Path> {
    static EXE: OnceLock<Option<PathBuf>> = OnceLock::new();
    EXE.get_or_init(|| std::env::current_exe().ok()).as_deref()
}

/// Identifies the binary installed now, which may be newer than the running process.
/// A daemon left over from an older install must not keep serving new clients.
pub fn current_build_id() -> String {
    match exe_path().and_then(|p| std::fs::metadata(p).ok()) {
        Some(m) => {
            let ms = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis());
            format!("rust-{}-{}-{}", env!("CARGO_PKG_VERSION"), m.len(), ms)
        }
        None => "rust-unknown".to_string(),
    }
}

pub fn ensure_data_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    chmod(dir, 0o700);
    Ok(())
}

pub fn chmod(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

fn create_private(path: &Path, truncate: bool) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true)
        .write(true)
        .truncate(truncate)
        .append(!truncate);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

static LOG: OnceLock<Mutex<File>> = OnceLock::new();

pub fn log(msg: &str) {
    match LOG.get() {
        Some(f) => {
            if let Ok(mut f) = f.lock() {
                let _ = writeln!(f, "{msg}");
            }
        }
        None => eprintln!("{msg}"),
    }
}

/// None when another daemon already holds the lock; the OS drops it if that process dies.
fn acquire(dir: &Path) -> Option<File> {
    let f = create_private(&dir.join("daemon.lock"), false).ok()?;
    f.try_lock().ok().map(|_| f)
}

fn random_token() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("os rng");
    hex::encode(b)
}

fn write_info(dir: &Path, info: &DaemonInfo) -> std::io::Result<()> {
    let target = daemon_info_path(dir);
    let tmp = dir.join("daemon.json.tmp");
    let mut f = create_private(&tmp, true)?;
    f.write_all(info.to_json().to_string().as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, &target)
}

struct Host {
    dir: PathBuf,
    token: String,
    build: String,
    idle: Duration,
    clients: AtomicUsize,
    /// Bumped on every connect so a stale idle timer can tell it was superseded.
    epoch: AtomicU64,
    stop: Notify,
}

impl Host {
    fn arm_idle(self: &Arc<Self>) {
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let host = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(host.idle).await;
            if host.clients.load(Ordering::SeqCst) == 0
                && host.epoch.load(Ordering::SeqCst) == epoch
            {
                host.stop.notify_one();
            }
        });
    }

    async fn on_connection(self: Arc<Self>, core: Arc<Core>, socket: TcpStream) {
        let (r, mut w) = tokio::io::split(socket);
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        let first = tokio::time::timeout(
            Duration::from_secs(5),
            (&mut reader).take(4096).read_line(&mut line),
        )
        .await;
        if !matches!(first, Ok(Ok(n)) if n > 0) || !line.ends_with('\n') {
            return;
        }
        let Ok(hello) = serde_json::from_str::<Value>(line.trim()) else {
            return;
        };
        if hello.get("token").and_then(Value::as_str) != Some(self.token.as_str()) {
            return;
        }
        if hello.get("shutdown") == Some(&Value::Bool(true)) {
            // A Dart proxy sends no runtime: its build-mismatch eviction must not kill this daemon.
            if hello.get("runtime").and_then(Value::as_str) == Some(RUNTIME) {
                let _ = w.write_all(b"{\"ok\":true}\n").await;
                let _ = w.flush().await;
                self.stop.notify_one();
            }
            return;
        }
        if hello.get("build").and_then(Value::as_str) != Some(self.build.as_str()) {
            let reply = json!({"ok": false, "build": self.build}).to_string() + "\n";
            let _ = w.write_all(reply.as_bytes()).await;
            let _ = w.flush().await;
            return;
        }
        if w.write_all(b"{\"ok\":true}\n").await.is_err() {
            return;
        }
        self.clients.fetch_add(1, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        mcp::serve_lines(core, reader, w).await;
        if self.clients.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.arm_idle();
        }
    }
}

fn idle_exit() -> Duration {
    let ms = std::env::var("DART_NETWORK_MCP_IDLE_EXIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30_000);
    Duration::from_millis(ms)
}

/// Waits for a Dart daemon that holds the lock to be evicted, then takes it.
async fn acquire_with_takeover(dir: &Path) -> Option<File> {
    if let Some(f) = acquire(dir) {
        return Some(f);
    }
    if read_daemon_info(dir).is_some_and(|i| i.is_rust()) {
        return None;
    }
    let d = dir.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || takeover::evict_legacy(&d)).await;
    for _ in 0..50 {
        if let Some(f) = acquire(dir) {
            return Some(f);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

/// Returns the process exit code.
pub async fn run(dir: PathBuf) -> i32 {
    if ensure_data_dir(&dir).is_err() {
        eprintln!(
            "dart-network-mcp: cannot create data directory {}",
            dir.display()
        );
        return 1;
    }
    let Some(lock) = acquire_with_takeover(&dir).await else {
        return 0;
    };
    // Stdio is discarded for a detached process, so keep a log the user can read.
    if let Ok(f) = create_private(&dir.join("daemon.log"), true) {
        let _ = LOG.set(Mutex::new(f));
    }
    let _ = std::fs::remove_file(daemon_info_path(&dir));

    let report = {
        let d = dir.clone();
        tokio::task::spawn_blocking(move || takeover::evict_legacy(&d)).await
    };
    if let Ok(r) = report
        && (!r.killed.is_empty() || !r.remaining.is_empty())
    {
        log(&format!(
            "takeover: killed={:?} remaining={:?}",
            r.killed, r.remaining
        ));
    }

    let db_path = dir.join("network.sqlite");
    // A plaintext database gets its first key here; only an encrypted one can have lost it.
    let key_required = db_path.exists() && !store::can_read_plaintext(&db_path);
    let key = match keystore::load_or_create_key(&dir, key_required) {
        Ok(k) => k,
        Err(e) => {
            log(&format!(
                "{e}\nThe data key for {} was not found. Restore it from the OS keychain or the key file, or move the database away.",
                db_path.display()
            ));
            return 1;
        }
    };
    // Unreadable with the right-looking key (old cipher, garbage): set aside, never delete.
    let store = match Store::open_or_quarantine(&db_path, &dir, &key) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            log(&format!("cannot open the store: {e}"));
            return 1;
        }
    };
    chmod(&db_path, 0o600);

    let manager = Arc::new(Manager::new(store.clone()));
    let core = Arc::new(Core {
        store: store.clone(),
        data_dir: dir.clone(),
        manager: manager.clone(),
        updates: Default::default(),
    });
    {
        let m = manager.clone();
        if let Err(e) = tokio::spawn(async move { m.recover_live_sessions().await }).await {
            log(&format!("recover live sessions error (ignored): {e}"));
        }
    }
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| manager.start_discovery())).is_err()
    {
        log("start_discovery failed (ignored)");
    }

    let listener = match TcpListener::bind(("127.0.0.1", 0)).await {
        Ok(l) => l,
        Err(e) => {
            log(&format!("cannot listen: {e}"));
            return 1;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    let host = Arc::new(Host {
        dir: dir.clone(),
        token: random_token(),
        build: current_build_id(),
        idle: idle_exit(),
        clients: AtomicUsize::new(0),
        epoch: AtomicU64::new(0),
        stop: Notify::new(),
    });
    let info = DaemonInfo {
        pid: std::process::id(),
        port,
        token: host.token.clone(),
        build: host.build.clone(),
        runtime: Some(RUNTIME.to_string()),
    };
    if let Err(e) = write_info(&dir, &info) {
        log(&format!("cannot write daemon.json: {e}"));
        return 1;
    }
    host.arm_idle();

    spawn_background(core.clone());

    let accept_host = host.clone();
    let accept_core = core.clone();
    let accept = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((sock, _)) => {
                    tokio::spawn(accept_host.clone().on_connection(accept_core.clone(), sock));
                }
                Err(e) => {
                    log(&format!("accept: {e}"));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    });

    tokio::select! {
        _ = host.stop.notified() => {}
        _ = core.updates.restart.notified() => {}
    }
    accept.abort();
    if read_daemon_info(&host.dir).is_some_and(|i| i.pid == info.pid) {
        let _ = std::fs::remove_file(daemon_info_path(&host.dir));
    }
    drop(lock);
    0
}

fn spawn_background(core: Arc<Core>) {
    let c = core.clone();
    tokio::spawn(async move {
        // After listen: the first sweep after an upgrade can delete a lot.
        sweep(&c, "startup").await;
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        tick.tick().await;
        loop {
            tick.tick().await;
            sweep(&c, "hourly").await;
        }
    });
    let c = core.clone();
    tokio::spawn(async move { c.updates.watch_remote().await });
    tokio::spawn(async move {
        // Runs after listen so old plaintext traffic never delays the server.
        let store = core.store.clone();
        let res = tokio::task::spawn_blocking(move || {
            if !store.has_legacy_files() {
                return None;
            }
            Some(store.migrate_legacy_files(200))
        })
        .await;
        match res {
            Ok(Some(r)) if r.migrated + r.failed + r.missing + r.orphans_deleted > 0 => {
                log(&format!(
                    "legacy migration: migrated={} failed={} missing={} orphansDeleted={}",
                    r.migrated, r.failed, r.missing, r.orphans_deleted
                ))
            }
            Ok(_) => {}
            Err(e) => log(&format!("legacy migration error (ignored): {e}")),
        }
    });
}

async fn sweep(core: &Arc<Core>, label: &str) {
    let c = core.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || tools::sweep_retention(&c)).await {
        log(&format!("{label} sweepRetention error (ignored): {e}"));
    }
}
