//! Key storage (Keychain / Secret Service / Credential Manager, file fallback). Stream A.
use crate::store::StoreError;
use std::path::{Path, PathBuf};

// Same service/account the Dart version used, so the key it stored keeps working.
const SERVICE: &str = "dart-network-mcp";
const ACCOUNT: &str = "data-key";

/// A place that can hold the data key as a short string.
trait SecretBackend {
    /// Ok(None) when nothing is stored; Err when the backend is unavailable or denies access.
    fn read(&self) -> Result<Option<String>, String>;
    /// Err when the backend is unavailable.
    fn write(&self, value: &str) -> Result<(), String>;
}

struct FileBackend(PathBuf);

impl SecretBackend for FileBackend {
    fn read(&self) -> Result<Option<String>, String> {
        match std::fs::read_to_string(&self.0) {
            // An empty file is a crash between create and write, not a stored value.
            Ok(t) => Ok(Some(t).filter(|t| !t.trim().is_empty())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", self.0.display())),
        }
    }

    fn write(&self, value: &str) -> Result<(), String> {
        use std::io::Write;
        if let Some(parent) = self.0.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&self.0).map_err(|e| e.to_string())?;
        // A pre-existing file keeps its old mode on open; tighten before the key lands in it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
        }
        f.write_all(value.as_bytes()).map_err(|e| e.to_string())
    }
}

struct KeyringBackend;

impl SecretBackend for KeyringBackend {
    fn read(&self) -> Result<Option<String>, String> {
        match keyring::Entry::new(SERVICE, ACCOUNT).and_then(|e| e.get_password()) {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(format!("OS keystore: {e}")),
        }
    }

    fn write(&self, value: &str) -> Result<(), String> {
        keyring::Entry::new(SERVICE, ACCOUNT)
            .and_then(|e| e.set_password(value))
            .map_err(|e| e.to_string())
    }
}

/// Dart stored Linux keys through `secret-tool` with an `account` attribute, which the keyring
/// crate does not match (it uses `username`); read-only so an old key is still found.
#[cfg(target_os = "linux")]
struct SecretToolReadBackend;

#[cfg(target_os = "linux")]
impl SecretBackend for SecretToolReadBackend {
    fn read(&self) -> Result<Option<String>, String> {
        let out = std::process::Command::new("secret-tool")
            .args(["lookup", "service", SERVICE, "account", ACCOUNT])
            .output()
            .map_err(|e| format!("secret-tool: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((out.status.success() && !text.is_empty()).then_some(text))
    }

    fn write(&self, _value: &str) -> Result<(), String> {
        Err("read-only".into())
    }
}

/// Dart on Windows kept the key as a DPAPI-protected file; read-only so that key is still found.
#[cfg(windows)]
struct DpapiReadBackend(PathBuf);

#[cfg(windows)]
impl SecretBackend for DpapiReadBackend {
    fn read(&self) -> Result<Option<String>, String> {
        let Ok(blob) = std::fs::read_to_string(&self.0) else {
            return Ok(None);
        };
        // The protected blob travels in the environment, not argv.
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Add-Type -AssemblyName System.Security; $b=[Convert]::FromBase64String($env:DNM_SECRET);\
                 [Text.Encoding]::UTF8.GetString([Security.Cryptography.ProtectedData]::Unprotect($b,$null,'CurrentUser'))",
            ])
            .env("DNM_SECRET", blob.trim())
            .output()
            .map_err(|e| format!("powershell: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((out.status.success() && !text.is_empty()).then_some(text))
    }

    fn write(&self, _value: &str) -> Result<(), String> {
        Err("read-only".into())
    }
}

fn config_dir() -> PathBuf {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let home = var("HOME")
        .or_else(|| var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    let base = if cfg!(windows) {
        var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Roaming"))
    } else {
        var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
    };
    base.join("dart-network-mcp")
}

/// OS keystore first; a 0600 file outside the data directory as the fallback.
/// DART_NETWORK_MCP_KEY_FILE pins the file alone (CI, tests, no keystore).
fn default_backends() -> Vec<Box<dyn SecretBackend>> {
    if let Some(p) = std::env::var("DART_NETWORK_MCP_KEY_FILE")
        .ok()
        .filter(|v| !v.is_empty())
    {
        return vec![Box::new(FileBackend(PathBuf::from(p)))];
    }
    let mut v: Vec<Box<dyn SecretBackend>> = vec![Box::new(KeyringBackend)];
    #[cfg(target_os = "linux")]
    v.push(Box::new(SecretToolReadBackend));
    #[cfg(windows)]
    v.push(Box::new(DpapiReadBackend(config_dir().join("key.dpapi"))));
    v.push(Box::new(FileBackend(config_dir().join("key"))));
    v
}

fn parse_key(text: &str) -> Result<[u8; 32], StoreError> {
    let text = text.trim();
    // Regenerating over a corrupt value would orphan the encrypted data.
    let bad = || StoreError::Key("stored data key is not 64 hex characters".into());
    if text.len() != 64 {
        return Err(bad());
    }
    let bytes = hex::decode(text).map_err(|_| bad())?;
    bytes.try_into().map_err(|_| bad())
}

fn load_or_create(
    backends: &[Box<dyn SecretBackend>],
    key_required: bool,
) -> Result<[u8; 32], StoreError> {
    let mut unreadable = Vec::new();
    for b in backends {
        match b.read() {
            Ok(Some(v)) => return parse_key(&v),
            Ok(None) => {}
            Err(e) => unreadable.push(e),
        }
    }
    if key_required {
        let detail = if unreadable.is_empty() {
            String::new()
        } else {
            format!(" ({})", unreadable.join("; "))
        };
        return Err(StoreError::Key(format!(
            "encrypted database exists but its data key was not found in any key store{detail}; refusing to create a new one"
        )));
    }
    let mut key = [0u8; 32];
    getrandom::fill(&mut key)
        .map_err(|e| StoreError::Key(format!("random source unavailable: {e}")))?;
    let text = hex::encode(key);
    for b in backends {
        if b.write(&text).is_ok() {
            return Ok(key);
        }
    }
    Err(StoreError::Key(
        "no backend could store the data key".into(),
    ))
}

/// Loads the 256-bit key; creates and stores one unless encrypted data already depends on it.
pub fn load_or_create_key(_data_dir: &Path, key_required: bool) -> Result<[u8; 32], StoreError> {
    load_or_create(&default_backends(), key_required)
}

/// macOS ties a Keychain item to the exact build that wrote it: a rebuilt binary is a stranger and
/// raises a password prompt. The build that still has access deletes the item and has `new_exe`
/// write it again, so the new one becomes its owner.
#[cfg(target_os = "macos")]
pub fn hand_over(new_exe: &Path) -> Result<(), String> {
    use std::io::Write;
    if std::env::var_os("DART_NETWORK_MCP_KEY_FILE").is_some_and(|v| !v.is_empty()) {
        return Ok(());
    }
    let Some(key) = KeyringBackend.read()? else {
        return Ok(());
    };
    parse_key(&key).map_err(|e| e.to_string())?;
    let adopt = || -> Result<(), String> {
        let mut child = std::process::Command::new(new_exe)
            .arg("--adopt-key")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        // Through stdin, never argv: other processes can read a command line.
        let sent = child
            .stdin
            .take()
            .map(|mut i| i.write_all(key.as_bytes()))
            .unwrap_or(Ok(()));
        let status = child.wait().map_err(|e| e.to_string())?;
        sent.map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err("the new build could not store the data key".into())
        }
    };
    keyring::Entry::new(SERVICE, ACCOUNT)
        .and_then(|e| e.delete_credential())
        .map_err(|e| e.to_string())?;
    adopt().or_else(|e| {
        KeyringBackend
            .write(&key)
            .map_err(|w| format!("{e}; restoring the data key also failed: {w}"))?;
        Err(e)
    })
}

#[cfg(not(target_os = "macos"))]
pub fn hand_over(_new_exe: &Path) -> Result<(), String> {
    Ok(())
}

/// The receiving side of `hand_over`: the key arrives on stdin.
pub fn adopt_from_stdin() -> Result<(), String> {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text).map_err(|e| e.to_string())?;
    parse_key(&text).map_err(|e| e.to_string())?;
    // Never on top of an item another build owns.
    if KeyringBackend.read()?.is_some() {
        return Err("a data key is already stored".into());
    }
    KeyringBackend.write(text.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_backends(p: &Path) -> Vec<Box<dyn SecretBackend>> {
        vec![Box::new(FileBackend(p.to_path_buf()))]
    }

    #[test]
    fn creates_stores_hex_and_reuses_the_same_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("key");
        let b = file_backends(&path);
        let key = load_or_create(&b, false).unwrap();
        let stored = std::fs::read_to_string(&path).unwrap();
        assert_eq!(stored, hex::encode(key));
        assert_eq!(stored.len(), 64);
        // Second call finds it even when a database now exists.
        assert_eq!(load_or_create(&b, true).unwrap(), key);
    }

    #[cfg(unix)]
    #[test]
    fn key_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        load_or_create(&file_backends(&path), false).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn missing_key_with_existing_database_is_an_error_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        let err = load_or_create(&file_backends(&path), true).unwrap_err();
        assert!(matches!(err, StoreError::Key(_)));
        assert!(!path.exists());
    }

    #[test]
    fn a_denied_key_store_is_named_in_the_error() {
        struct Denied;
        impl SecretBackend for Denied {
            fn read(&self) -> Result<Option<String>, String> {
                Err("OS keystore: denied".into())
            }
            fn write(&self, _: &str) -> Result<(), String> {
                unreachable!()
            }
        }
        let backends: Vec<Box<dyn SecretBackend>> = vec![Box::new(Denied)];
        let err = load_or_create(&backends, true).unwrap_err().to_string();
        assert!(err.contains("OS keystore: denied"), "{err}");
    }

    #[test]
    fn corrupt_stored_key_is_an_error_not_a_new_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        for bad in ["abc", &"zz".repeat(32), &"ab".repeat(33)] {
            std::fs::write(&path, bad).unwrap();
            assert!(matches!(
                load_or_create(&file_backends(&path), false),
                Err(StoreError::Key(_))
            ));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
    }

    #[test]
    fn reads_key_with_trailing_newline_and_uppercase_hex() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        std::fs::write(&path, format!("{}\n", "AB".repeat(32))).unwrap();
        assert_eq!(
            load_or_create(&file_backends(&path), true).unwrap(),
            [0xab; 32]
        );
    }

    #[test]
    fn falls_back_to_next_backend_when_first_cannot_write() {
        struct Broken;
        impl SecretBackend for Broken {
            fn read(&self) -> Result<Option<String>, String> {
                Err("locked".into())
            }
            fn write(&self, _: &str) -> Result<(), String> {
                Err("down".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        let backends: Vec<Box<dyn SecretBackend>> =
            vec![Box::new(Broken), Box::new(FileBackend(path.clone()))];
        let key = load_or_create(&backends, false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), hex::encode(key));
    }
}
