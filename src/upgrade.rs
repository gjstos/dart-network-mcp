//! `--upgrade` / `--check-update`: atualiza pelo checkout git de onde o binário foi compilado.
use crate::daemon::{exe_path, log};
use crate::keystore;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, Notify, watch};

// O caminho do checkout fica gravado na compilação; mover a pasta desativa o upgrade.
const SOURCE_DIR: &str = env!("CARGO_MANIFEST_DIR");
const BUILT_COMMIT: &str = env!("DNM_COMMIT");

fn source_dir() -> PathBuf {
    std::env::var_os("DART_NETWORK_MCP_SOURCE_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from(SOURCE_DIR), PathBuf::from)
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        // Rede parada não pode prender o daemon, e não há terminal para pedir senha.
        .args([
            "-c",
            "http.lowSpeedLimit=1000",
            "-c",
            "http.lowSpeedTime=20",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn checkout() -> Result<PathBuf, String> {
    let dir = source_dir();
    if !dir.join(".git").exists() {
        return Err(format!(
            "checkout not found at {}; run `git pull && ./install.sh --claude` in your clone",
            dir.display()
        ));
    }
    Ok(dir)
}

/// Commits novos no remoto em relação ao binário instalado.
fn behind(dir: &Path) -> Result<u64, String> {
    git(dir, &["fetch", "--quiet"])?;
    // O commit compilado some do clone se o histórico foi reescrito; aí vale o HEAD local.
    let known = !BUILT_COMMIT.is_empty()
        && git(
            dir,
            &["cat-file", "-e", &format!("{BUILT_COMMIT}^{{commit}}")],
        )
        .is_ok();
    let base = if known { BUILT_COMMIT } else { "HEAD" };
    git(dir, &["rev-list", "--count", &format!("{base}..@{{u}}")])?
        .parse()
        .map_err(|_| "unexpected git output".to_string())
}

/// Quantos commits o binário instalado está atrás do remoto do clone.
pub fn pending() -> Result<u64, String> {
    behind(&checkout()?)
}

/// Clientes gráficos nem sempre passam o PATH do shell.
fn cargo() -> PathBuf {
    let in_path = std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("cargo").is_file()));
    match std::env::var_os("HOME") {
        Some(h) if !in_path => PathBuf::from(h).join(".cargo/bin/cargo"),
        _ => PathBuf::from("cargo"),
    }
}

/// Sem `restart`, quem chamou (o daemon) cuida de se reiniciar.
fn upgrade(dir: &Path, restart: bool) -> Result<(), String> {
    git(dir, &["pull", "--ff-only", "--quiet"])?;
    let status = Command::new(cargo())
        .args(["build", "--release", "--locked"])
        .current_dir(dir)
        .status()
        .map_err(|e| format!("cargo: {e}"))?;
    if !status.success() {
        return Err("cargo build failed; installed binary left untouched".into());
    }
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("target"));
    let built = target
        .join("release")
        .join(format!("dart_network_mcp{ext}"));
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let (old, new) = (exe.with_extension("old"), exe.with_extension("new"));
    // Arquivo novo e rename: o macOS mata binário assinado sobrescrito no mesmo inode.
    let _ = std::fs::remove_file(&new);
    std::fs::copy(&built, &new).map_err(|e| format!("{}: {e}", built.display()))?;
    std::fs::rename(&exe, &old).map_err(|e| e.to_string())?;
    let swapped = std::fs::rename(&new, &exe)
        .map_err(|e| e.to_string())
        .and_then(|()| keystore::hand_over(&exe));
    if let Err(e) = swapped {
        let _ = std::fs::rename(&old, &exe);
        let _ = std::fs::remove_file(&new);
        return Err(format!("{e}; the previous version was kept"));
    }
    let _ = std::fs::remove_file(&old);
    if !restart {
        return Ok(());
    }
    let ok = Command::new(&exe)
        .arg("--takeover")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        return Err("upgraded, but --takeover failed; run it manually".into());
    }
    Ok(())
}

type Outcome = Option<Result<(), String>>;

/// O que o daemon sabe sobre versões novas e a atualização em andamento.
#[derive(Default)]
pub struct Updates {
    available: AtomicU64,
    job: Mutex<Option<watch::Receiver<Outcome>>>,
    /// Dois `git fetch` no mesmo clone disputam as refs e um deles falha.
    clone: Arc<Mutex<()>>,
    /// Disparado quando o binário novo já está no lugar e o daemon deve sair.
    pub restart: Arc<Notify>,
}

pub enum Progress {
    UpToDate,
    Running,
    Updated,
}

impl Updates {
    /// Texto para o agente. Só a contagem: mensagem de commit é texto remoto e viraria instrução.
    pub fn notice(&self) -> Option<String> {
        let n = self.available.load(Ordering::Relaxed);
        (n > 0).then(|| {
            format!(
                "A new version of dart-network-mcp is available ({n} new commit(s)). Tell the user and ask \
                 whether to update now. Only if they agree, call update_mcp; this connection keeps working."
            )
        })
    }

    async fn check(&self) -> Result<u64, String> {
        let _clone = self.clone.lock().await;
        let n = tokio::task::spawn_blocking(pending)
            .await
            .map_err(|e| e.to_string())??;
        self.available.store(n, Ordering::Relaxed);
        Ok(n)
    }

    /// Só o binário instalado consulta o remoto sozinho; build de desenvolvimento e testes, não.
    pub async fn watch_remote(&self) {
        let installed = exe_path().and_then(Path::file_stem) == Some("dart_network_mcp".as_ref());
        if !installed && std::env::var_os("DART_NETWORK_MCP_SOURCE_DIR").is_none() {
            return;
        }
        let mut tick = tokio::time::interval(Duration::from_secs(6 * 3600));
        loop {
            tick.tick().await;
            if let Err(e) = self.check().await {
                log(&format!("update check error (ignored): {e}"));
            }
        }
    }

    /// Começa a atualização, ou acompanha a que já está rodando, por no máximo `wait`.
    pub async fn update(&self, wait: Duration) -> Result<Progress, String> {
        let mut rx = {
            let mut job = self.job.lock().await;
            match job.as_ref() {
                Some(rx) if !matches!(*rx.borrow(), Some(Err(_))) => rx.clone(),
                _ => {
                    if self.check().await? == 0 {
                        return Ok(Progress::UpToDate);
                    }
                    let rx = self.start();
                    *job = Some(rx.clone());
                    rx
                }
            }
        };
        let done = tokio::time::timeout(wait, rx.wait_for(Option::is_some)).await;
        match done {
            Err(_) => Ok(Progress::Running),
            Ok(Err(_)) => Err("the update stopped unexpectedly".into()),
            Ok(Ok(outcome)) => match outcome.as_ref() {
                Some(Err(e)) => Err(e.clone()),
                _ => Ok(Progress::Updated),
            },
        }
    }

    fn start(&self) -> watch::Receiver<Outcome> {
        let (tx, rx) = watch::channel(None);
        let (restart, clone) = (self.restart.clone(), self.clone.clone());
        tokio::spawn(async move {
            let result = {
                let _clone = clone.lock().await;
                run_upgrade().await
            };
            let ok = result.is_ok();
            let _ = tx.send(Some(result));
            if ok {
                // Quem está esperando recebe a resposta antes de a conexão cair.
                tokio::time::sleep(Duration::from_secs(1)).await;
                restart.notify_one();
            }
        });
        rx
    }
}

/// Em outro processo: ele sobrevive se o daemon sair no meio e deixa a instalação inteira.
async fn run_upgrade() -> Result<(), String> {
    let exe = exe_path().ok_or("cannot locate the installed binary")?;
    let out = tokio::process::Command::new(exe)
        .args(["--upgrade", "--no-restart"])
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = text.trim().lines().collect();
    Err(lines[lines.len().saturating_sub(20)..].join("\n"))
}

pub fn run(args: &[String]) -> i32 {
    let dir = match checkout() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    if args.iter().any(|a| a == "--check-update") {
        return match behind(&dir) {
            Ok(0) => {
                println!("up to date");
                0
            }
            Ok(n) => {
                println!("{n} new commit(s) available; run --upgrade");
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        };
    }
    match upgrade(&dir, !args.iter().any(|a| a == "--no-restart")) {
        Ok(()) => {
            println!("Upgraded. Open clients reconnect on their own.");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}
