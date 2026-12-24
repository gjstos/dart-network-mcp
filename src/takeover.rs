//! Exclusivity: no legacy (Dart) MCP process may stay alive once the Rust runtime is in charge.
use crate::daemon::{DaemonInfo, RUNTIME, current_build_id, daemon_info_path, read_daemon_info};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

const BIN_NAME: &str = "dart_network_mcp";

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub shutdown_requested: bool,
    pub killed: Vec<u32>,
    /// Legacy processes that survived; takeover only succeeds when this is empty.
    pub remaining: Vec<u32>,
}

#[derive(Debug, Clone)]
struct Proc {
    pid: u32,
    uid: Option<u32>,
    elapsed_secs: u64,
    zombie: bool,
    /// Linux only: the file behind the process was replaced since it started.
    deleted: bool,
    path: PathBuf,
}

/// Which executables count as "the MCP binary".
struct Identity {
    /// Every process running one of these is legacy (an old install path).
    legacy_paths: Vec<PathBuf>,
    /// The running binary: only processes older than the file are legacy.
    current: Option<(PathBuf, SystemTime)>,
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

fn is_mcp_name(p: &Path) -> bool {
    p.file_stem().and_then(|s| s.to_str()) == Some(BIN_NAME)
}

fn identity() -> Identity {
    let mut legacy_paths = Vec::new();
    if let Ok(p) = std::env::var("DART_NETWORK_MCP_LEGACY_EXE")
        && !p.is_empty()
    {
        legacy_paths.push(PathBuf::from(p));
    }
    let mut current = None;
    // Only the installed binary sweeps the machine: a dev build must never reach the user's real install.
    if let Ok(exe) = std::env::current_exe()
        && is_mcp_name(&exe)
    {
        if let Ok(m) = std::fs::metadata(&exe).and_then(|m| m.modified()) {
            current = Some((exe.clone(), m));
        }
        let bin_dir = std::env::var_os("DART_NETWORK_MCP_BIN_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
                Some(PathBuf::from(home).join(".local").join("bin"))
            });
        if let Some(d) = bin_dir {
            let installed = d.join(exe.file_name().unwrap_or_default());
            if !same_file(&installed, &exe) {
                legacy_paths.push(installed);
            }
        }
    }
    Identity {
        legacy_paths,
        current,
    }
}

impl Identity {
    fn matches_path(&self, p: &Proc) -> bool {
        is_mcp_name(&p.path)
            && (self.legacy_paths.iter().any(|l| same_file(l, &p.path))
                || self
                    .current
                    .as_ref()
                    .is_some_and(|(c, _)| same_file(c, &p.path)))
    }

    /// Legacy = an old install path, or the current path but started before (or with the file gone from) the binary now installed.
    fn is_legacy(&self, p: &Proc) -> bool {
        if !self.matches_path(p) {
            return false;
        }
        if self.legacy_paths.iter().any(|l| same_file(l, &p.path)) || p.deleted {
            return true;
        }
        let Some((_, mtime)) = &self.current else {
            return false;
        };
        let age = SystemTime::now()
            .duration_since(*mtime)
            .map_or(0, |d| d.as_secs());
        p.elapsed_secs > age + 1
    }
}

#[cfg(unix)]
fn my_uid() -> Option<u32> {
    Some(unsafe { libc::geteuid() })
}
#[cfg(not(unix))]
fn my_uid() -> Option<u32> {
    None
}

fn parent_pid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(unsafe { libc::getppid() } as u32)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn parse_etime(s: &str) -> u64 {
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().unwrap_or(0), r),
        None => (0, s),
    };
    let secs = rest
        .split(':')
        .fold(0u64, |acc, p| acc * 60 + p.parse::<u64>().unwrap_or(0));
    days * 86400 + secs
}

#[cfg(unix)]
fn list_procs() -> Vec<Proc> {
    let Ok(out) = Command::new("ps")
        .args(["-axo", "pid=,uid=,etime=,stat=,comm="])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let uid = it.next()?.parse().ok()?;
            let etime = parse_etime(it.next()?);
            let stat = it.next()?;
            // `comm` is the full path on macOS and may contain spaces.
            let mut comm = l.trim_start();
            for _ in 0..4 {
                comm = comm
                    .trim_start_matches(|c: char| !c.is_whitespace())
                    .trim_start();
            }
            let (mut path, mut deleted) = (PathBuf::from(comm), false);
            if cfg!(target_os = "linux") {
                match std::fs::read_link(format!("/proc/{pid}/exe")) {
                    Ok(p) => {
                        let s = p.to_string_lossy().into_owned();
                        match s.strip_suffix(" (deleted)") {
                            Some(t) => (path, deleted) = (PathBuf::from(t), true),
                            None => path = p,
                        }
                    }
                    Err(_) => return None,
                }
            }
            Some(Proc {
                pid,
                uid: Some(uid),
                elapsed_secs: etime,
                zombie: stat.starts_with('Z'),
                deleted,
                path,
            })
        })
        .collect()
}

#[cfg(windows)]
fn list_procs() -> Vec<Proc> {
    let script = "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId)|$($_.ExecutablePath)|$([int]((Get-Date) - $_.CreationDate).TotalSeconds)\" }";
    let Ok(out) = Command::new("powershell")
        .args(["-NoProfile", "-Command", script])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.trim().splitn(3, '|');
            let pid = it.next()?.parse().ok()?;
            let path = it.next()?;
            let elapsed_secs = it.next()?.parse().ok()?;
            (!path.is_empty()).then(|| Proc {
                pid,
                uid: None,
                elapsed_secs,
                zombie: false,
                deleted: false,
                path: PathBuf::from(path),
            })
        })
        .collect()
}

fn find_proc(pid: u32) -> Option<Proc> {
    list_procs().into_iter().find(|p| p.pid == pid && !p.zombie)
}

fn alive(pid: u32) -> bool {
    find_proc(pid).is_some()
}

#[cfg(unix)]
fn signal(pid: u32, force: bool) {
    unsafe {
        libc::kill(
            pid as i32,
            if force { libc::SIGKILL } else { libc::SIGTERM },
        )
    };
}
#[cfg(windows)]
fn signal(pid: u32, force: bool) {
    let mut c = Command::new("taskkill");
    if force {
        c.arg("/F");
    }
    let _ = c.args(["/PID", &pid.to_string()]).output();
}

fn env_ms(name: &str, default: u64) -> Duration {
    let ms = std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default);
    Duration::from_millis(ms)
}

fn wait_gone(pids: &[u32], limit: Duration) {
    let end = Instant::now() + limit;
    while Instant::now() < end && pids.iter().any(|p| alive(*p)) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Re-checks the executable right before each signal so a reused PID is never hit.
fn terminate(ident: &Identity, pids: &[u32], term_wait: Duration) -> (Vec<u32>, Vec<u32>) {
    let verified = |pid: u32| find_proc(pid).is_some_and(|p| ident.matches_path(&p));
    for &pid in pids {
        if verified(pid) {
            signal(pid, false);
        }
    }
    wait_gone(pids, term_wait);
    for &pid in pids {
        if verified(pid) {
            signal(pid, true);
        }
    }
    wait_gone(pids, Duration::from_secs(2));
    pids.iter().partition(|p| !alive(**p))
}

fn running_dir(dir: &Path) -> PathBuf {
    dir.join("running")
}

/// Marks this process as Rust while the guard lives. Binary path and age cannot tell a Rust proxy
/// that outlived an upgrade from a Dart one, and only the Dart one has to go.
pub fn register(dir: &Path) -> Registration {
    let path = running_dir(dir).join(std::process::id().to_string());
    let _ = std::fs::create_dir_all(running_dir(dir)).and_then(|()| std::fs::write(&path, ""));
    Registration(path)
}

pub struct Registration(PathBuf);

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Live registered PIDs; marks left by killed processes are removed.
fn registered(dir: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(running_dir(dir)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.parse().ok()?;
            if alive(pid) {
                return Some(pid);
            }
            let _ = std::fs::remove_file(e.path());
            None
        })
        .collect()
}

fn ask_shutdown(info: &DaemonInfo) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], info.port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(1)) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let msg = serde_json::json!({"token": info.token, "shutdown": true, "runtime": RUNTIME})
        .to_string()
        + "\n";
    if s.write_all(msg.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    let _ = s.read(&mut buf);
    true
}

pub fn evict_legacy(dir: &Path) -> Report {
    let ident = identity();
    let mut report = Report::default();
    let me = std::process::id();
    let mut protected = vec![me];
    protected.extend(parent_pid());
    protected.extend(registered(dir));
    let mut targets: Vec<u32> = Vec::new();

    if let Some(info) = read_daemon_info(dir) {
        if info.is_rust() {
            protected.push(info.pid);
        } else {
            report.shutdown_requested = ask_shutdown(&info);
            let end = Instant::now() + env_ms("DART_NETWORK_MCP_TAKEOVER_WAIT_MS", 10_000);
            while Instant::now() < end
                && alive(info.pid)
                && read_daemon_info(dir).is_some_and(|c| c.pid == info.pid)
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            match find_proc(info.pid) {
                Some(p) if ident.matches_path(&p) => targets.push(info.pid),
                // Dead or a reused PID: the registration is stale.
                _ => {
                    if read_daemon_info(dir).is_some_and(|c| c.pid == info.pid) {
                        let _ = std::fs::remove_file(daemon_info_path(dir));
                    }
                }
            }
        }
    }

    let uid = my_uid();
    for p in list_procs() {
        if p.zombie || protected.contains(&p.pid) || targets.contains(&p.pid) {
            continue;
        }
        if uid.is_some() && p.uid != uid {
            continue;
        }
        if ident.is_legacy(&p) {
            targets.push(p.pid);
        }
    }
    targets.retain(|p| !protected.contains(p));

    if !targets.is_empty() {
        let (gone, left) = terminate(
            &ident,
            &targets,
            env_ms("DART_NETWORK_MCP_TAKEOVER_TERM_MS", 5_000),
        );
        report.killed = gone;
        report.remaining = left;
    }
    if report.remaining.is_empty()
        && let Some(info) = read_daemon_info(dir)
        && !info.is_rust()
        && !alive(info.pid)
    {
        let _ = std::fs::remove_file(daemon_info_path(dir));
    }
    report
}

pub fn run(dir: &Path) -> i32 {
    let r = evict_legacy(dir);
    if !r.killed.is_empty() {
        eprintln!("dart-network-mcp: legacy processes stopped: {:?}", r.killed);
    }
    // A daemon of another build would keep serving the clients it already has.
    if let Some(info) = read_daemon_info(dir)
        && info.is_rust()
        && info.build != current_build_id()
    {
        ask_shutdown(&info);
    }
    if r.remaining.is_empty() {
        0
    } else {
        eprintln!(
            "dart-network-mcp: legacy processes still running: {:?}",
            r.remaining
        );
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etime_formats() {
        assert_eq!(parse_etime("00:05"), 5);
        assert_eq!(parse_etime("01:02:03"), 3723);
        assert_eq!(parse_etime("2-00:00:01"), 172_801);
    }

    fn proc(path: &str, elapsed: u64) -> Proc {
        Proc {
            pid: 1,
            uid: None,
            elapsed_secs: elapsed,
            zombie: false,
            deleted: false,
            path: PathBuf::from(path),
        }
    }

    #[test]
    fn name_must_match_even_for_declared_paths() {
        let ident = Identity {
            legacy_paths: vec![PathBuf::from("/x/sleep")],
            current: None,
        };
        assert!(!ident.is_legacy(&proc("/x/sleep", 100)));
        let ident = Identity {
            legacy_paths: vec![PathBuf::from("/x/dart_network_mcp")],
            current: None,
        };
        assert!(ident.is_legacy(&proc("/x/dart_network_mcp", 0)));
        assert!(!ident.is_legacy(&proc("/y/dart_network_mcp", 100)));
    }

    #[test]
    fn current_path_only_legacy_when_older_than_the_binary() {
        let mtime = SystemTime::now() - Duration::from_secs(100);
        let ident = Identity {
            legacy_paths: vec![],
            current: Some((PathBuf::from("/x/dart_network_mcp"), mtime)),
        };
        assert!(ident.is_legacy(&proc("/x/dart_network_mcp", 500)));
        assert!(!ident.is_legacy(&proc("/x/dart_network_mcp", 10)));
    }
}
