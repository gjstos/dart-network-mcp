//! Finds DTDs and VM services on this machine (port of lib/src/discovery.dart) and the retry policy for dead ones.
use crate::vm::{RpcError, VmClient};
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    MacOs,
    Linux,
    Windows,
}

impl Os {
    pub fn current() -> Os {
        if cfg!(target_os = "macos") {
            Os::MacOs
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Linux
        }
    }
}

fn join(os: Os, base: &str, parts: &[&str]) -> PathBuf {
    let sep = if os == Os::Windows { '\\' } else { '/' };
    let mut s = base.trim_end_matches(sep).to_string();
    for p in parts {
        s.push(sep);
        s.push_str(p);
    }
    PathBuf::from(s)
}

/// Where `dart` writes one JSON file per running DTD.
pub fn default_dart_dtd_dir(env: &HashMap<String, String>, os: Os) -> PathBuf {
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty()).map(String::as_str);
    if let Some(o) = get("DART_NETWORK_MCP_DTD_DIR") {
        return PathBuf::from(o);
    }
    let home = get("HOME").or(get("USERPROFILE")).unwrap_or("");
    match os {
        Os::MacOs => join(os, home, &["Library", "Application Support", "Dart", "dtd"]),
        Os::Windows => match get("LOCALAPPDATA") {
            Some(l) => join(os, l, &["Dart", "dtd"]),
            None => join(os, home, &["AppData", "Local", "Dart", "dtd"]),
        },
        Os::Linux => match get("XDG_DATA_HOME") {
            Some(x) => join(os, x, &["Dart", "dtd"]),
            None => join(os, home, &[".local", "share", "Dart", "dtd"]),
        },
    }
}

fn is_ws_uri(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    ["ws://", "wss://"]
        .iter()
        .any(|p| lower.starts_with(p) && lower.len() > p.len())
}

fn json_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// DTD uris in priority order: env, modern `Dart/dtd` dir (every JSON file), legacy `~/.dart-tool` (name must hint at dtd).
pub fn discover_dtd_uris(
    dtd_uri_env: Option<&str>,
    dart_dtd_dir: Option<&Path>,
    dart_tool_dir: Option<&Path>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut add = |raw: Option<&str>| {
        let Some(raw) = raw.map(str::trim).filter(|r| is_ws_uri(r)) else {
            return;
        };
        if seen.insert(raw.to_string()) {
            out.push(raw.to_string());
        }
    };
    add(dtd_uri_env);
    let mut scan = |dir: Option<&Path>, require_name_hint: bool| {
        let Some(dir) = dir else { return };
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut files: Vec<PathBuf> = rd
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .collect();
        files.sort();
        for f in files {
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if require_name_hint && !name.contains("dtd") && !name.contains("tooling-daemon") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&f) else {
                continue;
            };
            let Ok(json) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if !json.is_object() {
                continue;
            }
            for key in ["wsUri", "uri", "dtdUri"] {
                add(json_str(&json, key));
            }
        }
    };
    scan(dart_dtd_dir, false);
    scan(dart_tool_dir, true);
    out
}

/// DevTools servers (IDEs, `flutter run`, agents) listen from 9100 up and expose their DTD over HTTP:
/// the only launcher-independent source, since `dart tooling-daemon --machine` prints it to stdout instead.
pub const DEVTOOLS_PORTS: std::ops::Range<u16> = 9100..9120;

pub async fn probe_devtools_dtd_uris(
    host: &str,
    ports: impl IntoIterator<Item = u16>,
) -> Vec<String> {
    let found = join_all(ports.into_iter().map(|p| devtools_dtd_uri(host, p))).await;
    let mut seen = HashSet::new();
    found
        .into_iter()
        .flatten()
        .filter(|u| seen.insert(u.clone()))
        .collect()
}

async fn devtools_dtd_uri(host: &str, port: u16) -> Option<String> {
    let body = http_get(host, port, "/api/getDtdUri").await?;
    let json: Value = serde_json::from_str(&body).ok()?;
    let raw = json_str(&json, "dtdUri")?.trim();
    is_ws_uri(raw).then(|| raw.to_string())
}

async fn http_get(host: &str, port: u16, path: &str) -> Option<String> {
    let mut s = tokio::time::timeout(Duration::from_millis(500), TcpStream::connect((host, port)))
        .await
        .ok()?
        .ok()?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), async {
        s.write_all(req.as_bytes()).await.ok()?;
        s.read_to_end(&mut raw).await.ok()
    })
    .await
    .ok()??;
    parse_http_200_body(&raw)
}

fn parse_http_200_body(raw: &[u8]) -> Option<String> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let mut lines = head.lines();
    let status = lines.next()?.split_whitespace().nth(1)?;
    if status != "200" {
        return None;
    }
    let chunked = lines.any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    let body = &raw[split + 4..];
    let bytes = if chunked {
        dechunk(body)?
    } else {
        body.to_vec()
    };
    String::from_utf8(bytes).ok()
}

fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let nl = b.windows(2).position(|w| w == b"\r\n")?;
        let size_str = std::str::from_utf8(&b[..nl])
            .ok()?
            .split(';')
            .next()?
            .trim();
        let size = usize::from_str_radix(size_str, 16).ok()?;
        b = &b[nl + 2..];
        if size == 0 {
            return Some(out);
        }
        if b.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size + 2..];
    }
}

pub fn is_http_or_ws_uri(raw: &str) -> bool {
    let l = raw.to_ascii_lowercase();
    ["http://", "https://", "ws://", "wss://"]
        .iter()
        .any(|p| l.starts_with(p))
}

/// First usable uri among the fields an editor's debug session may carry.
pub fn pick_vm_uri_field(session: &Value) -> Option<String> {
    ["vmServiceUri", "vmServiceWsUri", "uri"]
        .iter()
        .filter_map(|k| json_str(session, k))
        .find(|raw| !raw.is_empty() && is_http_or_ws_uri(raw))
        .map(String::from)
}

#[derive(Deserialize)]
struct VmServicesResponse {
    #[serde(rename = "vmServicesInfos", default)]
    infos: Vec<VmServiceInfo>,
}
#[derive(Deserialize)]
struct VmServiceInfo {
    uri: Option<String>,
    #[serde(rename = "exposedUri")]
    exposed_uri: Option<String>,
}
#[derive(Deserialize)]
struct DebugSessions {
    #[serde(rename = "debugSessions", default)]
    sessions: Vec<Value>,
}

const DTD_ASK_DEADLINE: Duration = Duration::from_secs(5);

async fn dtd_call<T: serde::de::DeserializeOwned>(
    dtd: &VmClient,
    method: &str,
) -> Result<T, RpcError> {
    tokio::time::timeout(DTD_ASK_DEADLINE, dtd.call::<T>(method, json!({})))
        .await
        .unwrap_or(Err(RpcError::Timeout))
}

/// DTDs answer differently by owner: a `flutter run` DTD lists apps via `ConnectedApp.getVmServices`, while VS Code's
/// never replies to it and only exposes them through `Editor.getDebugSessions`. Ask both with a deadline and merge.
pub async fn discover_vm_uris(dtd: &VmClient) -> Vec<String> {
    let (apps, editor) = tokio::join!(
        dtd_call::<VmServicesResponse>(dtd, "ConnectedApp.getVmServices"),
        dtd_call::<DebugSessions>(dtd, "Editor.getDebugSessions"),
    );
    let mut out: Vec<String> = Vec::new();
    let mut push = |u: String| {
        if !out.contains(&u) {
            out.push(u);
        }
    };
    if let Ok(r) = apps {
        for i in r.infos {
            if let Some(u) = i
                .exposed_uri
                .filter(|u| !u.is_empty())
                .or(i.uri.filter(|u| !u.is_empty()))
            {
                push(u);
            }
        }
    }
    if let Ok(r) = editor {
        for s in &r.sessions {
            if let Some(u) = pick_vm_uri_field(s) {
                push(u);
            }
        }
    }
    out
}

/// Retry policy for endpoints that keep failing (a dead DTD or VM the machine still lists).
///
/// The Dart daemon retried every 2 s forever (`daemon.log` filled with the same "connect failed" line). Here each
/// consecutive failure doubles the wait up to `max_delay`; after `give_up_after` failures the key goes dormant and is
/// only retried every `dormant_retry`. A success or the key disappearing from discovery clears its state.
pub struct Backoff {
    pub base: Duration,
    pub max_delay: Duration,
    pub give_up_after: u32,
    pub dormant_retry: Duration,
    state: HashMap<String, Entry>,
}

struct Entry {
    failures: u32,
    next_try: Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// First failure of a streak: worth a log line.
    First,
    /// Crossed the give-up threshold: log once that it goes dormant.
    GaveUp,
    Repeat,
}

impl Backoff {
    pub fn new(
        base: Duration,
        max_delay: Duration,
        give_up_after: u32,
        dormant_retry: Duration,
    ) -> Backoff {
        Backoff {
            base,
            max_delay,
            give_up_after,
            dormant_retry,
            state: HashMap::new(),
        }
    }

    pub fn standard() -> Backoff {
        Backoff::new(
            Duration::from_secs(2),
            Duration::from_secs(60),
            6,
            Duration::from_secs(600),
        )
    }

    pub fn should_try(&self, key: &str, now: Instant) -> bool {
        self.state.get(key).is_none_or(|e| now >= e.next_try)
    }

    pub fn record_failure(&mut self, key: &str, now: Instant) -> Failure {
        let e = self.state.entry(key.to_string()).or_insert(Entry {
            failures: 0,
            next_try: now,
        });
        e.failures += 1;
        let dormant = e.failures > self.give_up_after;
        let delay = if dormant {
            self.dormant_retry
        } else {
            self.base
                .saturating_mul(1u32 << (e.failures - 1).min(20))
                .min(self.max_delay)
        };
        e.next_try = now + delay;
        match e.failures {
            1 => Failure::First,
            n if n == self.give_up_after + 1 => Failure::GaveUp,
            _ => Failure::Repeat,
        }
    }

    pub fn record_success(&mut self, key: &str) {
        self.state.remove(key);
    }

    pub fn retain(&mut self, keep: &HashSet<String>) {
        self.state.retain(|k, _| keep.contains(k));
    }

    pub fn failures(&self, key: &str) -> u32 {
        self.state.get(key).map_or(0, |e| e.failures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn dtd_dir_env_override_wins() {
        let e = env(&[("DART_NETWORK_MCP_DTD_DIR", "/x/y"), ("HOME", "/h")]);
        assert_eq!(default_dart_dtd_dir(&e, Os::MacOs), PathBuf::from("/x/y"));
    }

    #[test]
    fn dtd_dir_per_os() {
        assert_eq!(
            default_dart_dtd_dir(&env(&[("HOME", "/Users/a")]), Os::MacOs),
            PathBuf::from("/Users/a/Library/Application Support/Dart/dtd")
        );
        assert_eq!(
            default_dart_dtd_dir(
                &env(&[("HOME", "/h"), ("XDG_DATA_HOME", "/xdg")]),
                Os::Linux
            ),
            PathBuf::from("/xdg/Dart/dtd")
        );
        assert_eq!(
            default_dart_dtd_dir(&env(&[("HOME", "/h")]), Os::Linux),
            PathBuf::from("/h/.local/share/Dart/dtd")
        );
        assert_eq!(
            default_dart_dtd_dir(&env(&[("LOCALAPPDATA", "C:\\L")]), Os::Windows),
            PathBuf::from("C:\\L\\Dart\\dtd")
        );
        assert_eq!(
            default_dart_dtd_dir(&env(&[("USERPROFILE", "C:\\U")]), Os::Windows),
            PathBuf::from("C:\\U\\AppData\\Local\\Dart\\dtd")
        );
    }

    #[test]
    fn discovers_env_then_modern_dir_then_legacy_with_name_hint() {
        let d = tempfile::tempdir().unwrap();
        let modern = d.path().join("modern");
        let legacy = d.path().join("legacy");
        std::fs::create_dir_all(&modern).unwrap();
        std::fs::create_dir_all(legacy.join("nested")).unwrap();
        std::fs::write(modern.join("b.json"), r#"{"wsUri":"ws://127.0.0.1:2/b="}"#).unwrap();
        std::fs::write(
            modern.join("a.json"),
            r#"{"uri":"ws://127.0.0.1:1/a=","dtdUri":"ws://127.0.0.1:1/a="}"#,
        )
        .unwrap();
        std::fs::write(modern.join("bad.json"), "not json").unwrap();
        std::fs::write(
            modern.join("http.json"),
            r#"{"wsUri":"http://127.0.0.1:3/"}"#,
        )
        .unwrap();
        std::fs::write(modern.join("num.json"), r#"{"wsUri":5}"#).unwrap();
        std::fs::write(
            legacy.join("dtd.json"),
            r#"{"wsUri":"ws://127.0.0.1:4/d="}"#,
        )
        .unwrap();
        std::fs::write(
            legacy.join("other.json"),
            r#"{"wsUri":"ws://127.0.0.1:5/o="}"#,
        )
        .unwrap();
        std::fs::write(
            legacy.join("nested").join("dtd.json"),
            r#"{"wsUri":"ws://127.0.0.1:6/n="}"#,
        )
        .unwrap();
        let got = discover_dtd_uris(Some("ws://127.0.0.1:9/env="), Some(&modern), Some(&legacy));
        assert_eq!(
            got,
            [
                "ws://127.0.0.1:9/env=",
                "ws://127.0.0.1:1/a=",
                "ws://127.0.0.1:2/b=",
                "ws://127.0.0.1:4/d="
            ]
        );
    }

    #[test]
    fn missing_dirs_and_non_ws_env_yield_nothing() {
        assert!(
            discover_dtd_uris(Some("http://x"), Some(Path::new("/nonexistent-dnm")), None)
                .is_empty()
        );
    }

    #[test]
    fn picks_first_valid_vm_uri_field() {
        let s = json!({"vmServiceUri": "", "vmServiceWsUri": "ftp://x", "uri": "http://127.0.0.1:1/a="});
        assert_eq!(
            pick_vm_uri_field(&s).as_deref(),
            Some("http://127.0.0.1:1/a=")
        );
        assert_eq!(pick_vm_uri_field(&json!({"uri": "nope"})), None);
    }

    #[test]
    fn http_parser_handles_content_length_chunked_and_non_200() {
        let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(parse_http_200_body(ok).as_deref(), Some("hello"));
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nhel\r\n2\r\nlo\r\n0\r\n\r\n";
        assert_eq!(parse_http_200_body(chunked).as_deref(), Some("hello"));
        assert_eq!(
            parse_http_200_body(b"HTTP/1.1 404 Not Found\r\n\r\nx"),
            None
        );
    }

    async fn http_server(body: &'static str, status: &'static str) -> u16 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn probe_reads_dtd_uri_and_skips_closed_ports_and_bad_answers() {
        let good = http_server(r#"{"dtdUri":"ws://127.0.0.1:7/tok="}"#, "200 OK").await;
        let non_ws = http_server(r#"{"dtdUri":"http://127.0.0.1:7/"}"#, "200 OK").await;
        let missing = http_server("{}", "404 Not Found").await;
        let malformed = http_server("<html>", "200 OK").await;
        let dead = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let got =
            probe_devtools_dtd_uris("127.0.0.1", [good, good, non_ws, missing, malformed, dead])
                .await;
        assert_eq!(got, ["ws://127.0.0.1:7/tok="]);
    }

    fn b() -> Backoff {
        Backoff::new(
            Duration::from_secs(2),
            Duration::from_secs(10),
            3,
            Duration::from_secs(600),
        )
    }

    #[test]
    fn backoff_doubles_up_to_cap_then_goes_dormant() {
        let mut b = b();
        let t0 = Instant::now();
        assert!(b.should_try("k", t0));
        assert_eq!(b.record_failure("k", t0), Failure::First);
        assert!(!b.should_try("k", t0 + Duration::from_secs(1)));
        assert!(b.should_try("k", t0 + Duration::from_secs(2)));
        b.record_failure("k", t0);
        assert!(!b.should_try("k", t0 + Duration::from_secs(3)));
        assert!(b.should_try("k", t0 + Duration::from_secs(4)));
        assert_eq!(b.record_failure("k", t0), Failure::Repeat);
        assert!(b.should_try("k", t0 + Duration::from_secs(8)));
        assert_eq!(b.record_failure("k", t0), Failure::GaveUp);
        assert!(!b.should_try("k", t0 + Duration::from_secs(599)));
        assert!(b.should_try("k", t0 + Duration::from_secs(600)));
        assert_eq!(b.record_failure("k", t0), Failure::Repeat);
    }

    #[test]
    fn backoff_delay_is_capped_below_dormancy() {
        let mut b = Backoff::new(
            Duration::from_secs(4),
            Duration::from_secs(10),
            10,
            Duration::from_secs(600),
        );
        let t0 = Instant::now();
        for _ in 0..4 {
            b.record_failure("k", t0);
        }
        assert!(b.should_try("k", t0 + Duration::from_secs(10)));
        assert!(!b.should_try("k", t0 + Duration::from_secs(9)));
    }

    #[test]
    fn backoff_success_and_disappearance_clear_state() {
        let mut b = b();
        let t0 = Instant::now();
        b.record_failure("a", t0);
        b.record_failure("b", t0);
        b.record_success("a");
        assert!(b.should_try("a", t0));
        b.retain(&HashSet::new());
        assert_eq!(b.failures("b"), 0);
        assert!(b.should_try("b", t0));
    }
}
