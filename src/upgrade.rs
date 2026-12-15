//! `--upgrade` / `--check-update`: atualiza pelo checkout git de onde o binário foi compilado.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// O caminho do checkout fica gravado na compilação; mover a pasta desativa o upgrade.
const SOURCE_DIR: &str = env!("CARGO_MANIFEST_DIR");

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn checkout() -> Result<PathBuf, String> {
    let dir = PathBuf::from(SOURCE_DIR);
    if !dir.join(".git").exists() {
        return Err(format!(
            "checkout not found at {SOURCE_DIR}; run `git pull && ./install.sh --claude` in your clone"
        ));
    }
    Ok(dir)
}

/// Commits novos no remoto em relação ao HEAD local.
fn behind(dir: &Path) -> Result<u64, String> {
    git(dir, &["fetch", "--quiet"])?;
    git(dir, &["rev-list", "--count", "HEAD..@{u}"])?
        .parse()
        .map_err(|_| "unexpected git output".to_string())
}

fn upgrade(dir: &Path) -> Result<(), String> {
    git(dir, &["pull", "--ff-only", "--quiet"])?;
    let status = Command::new("cargo")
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
    let old = exe.with_extension("old");
    // Renomeia antes de copiar: o macOS mata binário assinado sobrescrito no mesmo inode.
    std::fs::rename(&exe, &old).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::copy(&built, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(e.to_string());
    }
    let _ = std::fs::remove_file(&old);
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
    match upgrade(&dir) {
        Ok(()) => {
            println!("Upgraded. Reconnect the MCP in Claude (e.g. /mcp).");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}
