//! Grava o commit compilado: `--check-update` compara com o remoto o que está instalado, não o que está no clone.
fn main() {
    let commit = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    println!("cargo:rustc-env=DNM_COMMIT={commit}");
    println!("cargo:rerun-if-changed=build.rs");
    // O reflog muda a cada commit, pull ou troca de branch.
    if std::path::Path::new(".git/logs/HEAD").exists() {
        println!("cargo:rerun-if-changed=.git/logs/HEAD");
    }
}
