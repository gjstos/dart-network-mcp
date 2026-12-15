//! Live VM sessions: attach, poll, isolate events, recovery and DTD auto attach (port of vm_session.dart,
//! `attachVm`, `_recoverLiveSessions` and `_DtdDiscovery`).
use crate::core::tool_error;
use crate::discovery::{self, Backoff, Failure};
use crate::store::{RequestRecord, SessionRecord, Store, StoreError};
use crate::vm::{DEFAULT_RPC_TIMEOUT, Notification, RpcError, VmClient};
use serde::Deserialize;
use serde::de::{Deserializer, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// A request still open after this long no longer holds back `clearHttpProfile`.
const DEFAULT_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(600);
const EXT_GET_PROFILE: &str = "ext.dart.io.getHttpProfile";
const EXT_ENABLE_LOGGING: &str = "ext.dart.io.httpEnableTimelineLogging";

fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64
}

fn log(msg: &str) {
    eprintln!("{msg}");
}

// ---------------------------------------------------------------------------------------------------------------
// URI handling

/// Port of `canonicalizeVmUri`: ws/wss only (http maps to ws), path always ends in `/ws`, fragment dropped.
pub fn canonical_vm_uri(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let (scheme, rest) = raw
        .split_once("://")
        .ok_or_else(|| "unsupported vm uri scheme: ".to_string())?;
    let scheme = scheme.to_ascii_lowercase();
    let (out_scheme, default_port) = match scheme.as_str() {
        "http" => ("ws", Some("80")),
        "https" => ("wss", Some("443")),
        "ws" => ("ws", None),
        "wss" => ("wss", None),
        s => return Err(format!("unsupported vm uri scheme: {s}")),
    };
    let rest = rest.split('#').next().unwrap_or("");
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let authority = authority.to_ascii_lowercase();
    // Dart's Uri drops the scheme's default port before the scheme is swapped.
    let authority = match (default_port, authority.rsplit_once(':')) {
        (Some(d), Some((h, p))) if p == d => h.to_string(),
        _ => authority,
    };
    let mut segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.last() != Some(&"ws") {
        segs.push("ws");
    }
    let mut out = format!("{out_scheme}://{authority}/{}", segs.join("/"));
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    Ok(out)
}

fn host_of(canonical: &str) -> String {
    let rest = canonical.split_once("://").map_or(canonical, |x| x.1);
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    let hostport = authority.rsplit_once('@').map_or(authority, |x| x.1);
    if let Some(v6) = hostport.strip_prefix('[') {
        return v6.split(']').next().unwrap_or("").to_string();
    }
    hostport
        .rsplit_once(':')
        .map_or(hostport, |x| x.0)
        .to_string()
}

pub fn is_loopback_uri(canonical: &str) -> bool {
    let host = host_of(canonical);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

// ---------------------------------------------------------------------------------------------------------------
// Wire types. Bodies are read straight into bytes, never into a `Value` tree.

#[derive(Deserialize)]
struct VmInfo {
    #[serde(default)]
    isolates: Vec<IsoRef>,
}
#[derive(Deserialize)]
struct IsoRef {
    id: String,
    name: Option<String>,
}
#[derive(Deserialize, Default)]
struct IsolateInfo {
    #[serde(rename = "rootLib")]
    root_lib: Option<RootLib>,
    #[serde(rename = "extensionRPCs", default)]
    extension_rpcs: Vec<String>,
}
#[derive(Deserialize)]
struct RootLib {
    uri: Option<String>,
}
#[derive(Deserialize)]
struct Profile {
    timestamp: i64,
    #[serde(default)]
    requests: Vec<ProfReq>,
}
#[derive(Deserialize)]
struct ProfReq {
    id: String,
    method: String,
    uri: String,
    #[serde(rename = "startTime")]
    start: i64,
    #[serde(rename = "endTime")]
    end: Option<i64>,
    request: Option<ReqData>,
    response: Option<RespData>,
    #[serde(rename = "requestBody", default, deserialize_with = "opt_bytes")]
    request_body: Option<Vec<u8>>,
    #[serde(rename = "responseBody", default, deserialize_with = "opt_bytes")]
    response_body: Option<Vec<u8>>,
}
#[derive(Deserialize)]
struct ReqData {
    headers: Option<Map<String, Value>>,
    error: Option<String>,
}
#[derive(Deserialize)]
struct RespData {
    #[serde(rename = "endTime")]
    end: Option<i64>,
    #[serde(rename = "statusCode")]
    status: Option<i64>,
    #[serde(rename = "reasonPhrase")]
    reason: Option<String>,
    headers: Option<Map<String, Value>>,
    error: Option<String>,
}

fn opt_bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
    struct Seq;
    impl<'de> Visitor<'de> for Seq {
        type Value = Vec<u8>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("byte array")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Vec<u8>, A::Error> {
            let mut out = Vec::with_capacity(a.size_hint().unwrap_or(0).min(1 << 24));
            while let Some(b) = a.next_element::<u8>()? {
                out.push(b);
            }
            Ok(out)
        }
    }
    struct Opt;
    impl<'de> Visitor<'de> for Opt {
        type Value = Option<Vec<u8>>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("optional byte array")
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_seq(Seq).map(Some)
        }
    }
    d.deserialize_option(Opt)
}

/// dart:io header values are lists; HTTP semantics (and docs/mcp.md) want them joined, not `[a, b]`.
fn string_headers(h: Option<&Map<String, Value>>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in h.into_iter().flatten() {
        let s = match v {
            Value::String(s) => s.clone(),
            Value::Array(a) => {
                let items: Vec<String> = a
                    .iter()
                    .map(|x| x.as_str().map_or_else(|| x.to_string(), String::from))
                    .collect();
                items.join(", ")
            }
            o => o.to_string(),
        };
        out.push((k.clone(), s));
    }
    out
}

/// `endTime` only marks the request being sent; the exchange is over once the response finished or the request failed.
fn completed_at(r: &ProfReq) -> Option<i64> {
    if let Some(e) = r.response.as_ref().and_then(|x| x.end) {
        return Some(e);
    }
    let failed = r.request.as_ref().is_some_and(|x| x.error.is_some())
        || r.response.as_ref().is_some_and(|x| x.error.is_some());
    if failed { r.end } else { None }
}

fn package_name_from_root_lib(uri: Option<&str>) -> Option<String> {
    let rest = uri?.strip_prefix("package:")?;
    let (pkg, _) = rest.split_once('/')?;
    (!pkg.is_empty()).then(|| pkg.to_string())
}

#[derive(Deserialize)]
struct StreamNotify {
    event: Option<VmEvent>,
}
#[derive(Deserialize)]
struct VmEvent {
    kind: Option<String>,
    isolate: Option<IsoRefOnly>,
    #[serde(rename = "extensionRPC")]
    extension_rpc: Option<String>,
}
#[derive(Deserialize)]
struct IsoRefOnly {
    id: Option<String>,
}

// ---------------------------------------------------------------------------------------------------------------
// Config

#[derive(Clone)]
pub struct DiscoveryConfig {
    /// `None` reads the process environment when discovery starts.
    pub env: Option<HashMap<String, String>>,
    pub devtools_host: String,
    pub devtools_ports: Vec<u16>,
    pub tick: Duration,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        DiscoveryConfig {
            env: None,
            devtools_host: "127.0.0.1".into(),
            devtools_ports: discovery::DEVTOOLS_PORTS.collect(),
            tick: Duration::from_secs(2),
        }
    }
}

#[derive(Clone)]
pub struct Config {
    /// `None` disables the timer: tests (and `Manager::poll_now`) drive polling by hand.
    pub poll_interval: Option<Duration>,
    pub rpc_timeout: Duration,
    pub in_flight_timeout: Duration,
    /// PLAN decision 4: only loopback VM hosts unless this is set (the one intentional divergence from Dart).
    pub allow_remote: bool,
    pub discovery: DiscoveryConfig,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            poll_interval: Some(Duration::from_secs(1)),
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            in_flight_timeout: DEFAULT_IN_FLIGHT_TIMEOUT,
            allow_remote: std::env::var("DART_NETWORK_MCP_ALLOW_REMOTE").is_ok_and(|v| v == "1"),
            discovery: DiscoveryConfig::default(),
        }
    }
}

async fn blocking<T: Send + 'static>(
    store: &Arc<Store>,
    f: impl FnOnce(&Store) -> T + Send + 'static,
) -> T {
    let s = store.clone();
    tokio::task::spawn_blocking(move || f(&s))
        .await
        .expect("store task panicked")
}

// ---------------------------------------------------------------------------------------------------------------
// One live VM session

#[derive(Default)]
struct Shared {
    isolate_ids: Vec<String>,
    logging_ids: HashSet<String>,
    http_available: bool,
    logging_enabled: bool,
}

#[derive(Default)]
struct PollState {
    last_timestamp: HashMap<String, i64>,
    in_flight: HashMap<String, HashMap<String, Instant>>,
}

struct Session {
    vm_uri: String,
    store: Arc<Store>,
    client: Arc<VmClient>,
    in_flight_timeout: Duration,
    is_flutter_app: bool,
    disposed: AtomicBool,
    history_marked: AtomicBool,
    shared: Mutex<Shared>,
    poll: tokio::sync::Mutex<PollState>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

enum AttachError {
    Store(StoreError),
    Other(String),
}
impl From<RpcError> for AttachError {
    fn from(e: RpcError) -> Self {
        AttachError::Other(e.to_string())
    }
}

impl Session {
    async fn attach(
        store: Arc<Store>,
        canonical: &str,
        cfg: &Config,
    ) -> Result<Arc<Session>, AttachError> {
        let client = VmClient::connect_with(canonical, cfg.rpc_timeout, Duration::from_secs(10))
            .await
            .map_err(AttachError::Other)?;
        let vm: VmInfo = client.call("getVM", json!({})).await?;
        let ids: Vec<String> = vm.isolates.iter().map(|i| i.id.clone()).collect();
        let root_name = vm
            .isolates
            .first()
            .and_then(|i| i.name.clone())
            .unwrap_or_else(|| "main".into());
        let mut app_name = root_name.clone();
        let (mut available, mut logging, mut flutter) = (false, false, false);
        let mut logging_ids = HashSet::new();
        for id in &ids {
            let iso: IsolateInfo = client.call("getIsolate", json!({"isolateId": id})).await?;
            if app_name == root_name
                && let Some(pkg) =
                    package_name_from_root_lib(iso.root_lib.as_ref().and_then(|r| r.uri.as_deref()))
            {
                app_name = pkg;
            }
            if iso
                .extension_rpcs
                .iter()
                .any(|x| x.starts_with("ext.flutter."))
            {
                flutter = true;
            }
            if iso.extension_rpcs.iter().any(|x| x == EXT_GET_PROFILE) {
                available = true;
                let _: Value = client
                    .call(
                        EXT_ENABLE_LOGGING,
                        json!({"isolateId": id, "enabled": true}),
                    )
                    .await?;
                logging_ids.insert(id.clone());
                logging = true;
            }
        }
        let _: Value = client
            .call("streamListen", json!({"streamId": "Isolate"}))
            .await?;

        let record = SessionRecord {
            vm_uri: canonical.to_string(),
            state: "live".into(),
            app_name,
            isolate_ids: ids.clone(),
            started_at: now_us(),
            disconnected_at: None,
            disconnect_reason: None,
            http_profile_available: available,
        };
        blocking(&store, move |s| s.upsert_session(&record))
            .await
            .map_err(AttachError::Store)?;

        let session = Arc::new(Session {
            vm_uri: canonical.to_string(),
            store,
            client: client.clone(),
            in_flight_timeout: cfg.in_flight_timeout,
            is_flutter_app: flutter,
            disposed: AtomicBool::new(false),
            history_marked: AtomicBool::new(false),
            shared: Mutex::new(Shared {
                isolate_ids: ids,
                logging_ids,
                http_available: available,
                logging_enabled: logging,
            }),
            poll: Default::default(),
            tasks: Default::default(),
        });
        let mut tasks = vec![];
        if let Some(rx) = client.take_events() {
            tasks.push(tokio::spawn(session.clone().event_loop(rx)));
        }
        tasks.push(tokio::spawn(session.clone().watch_closed()));
        if let Some(iv) = cfg.poll_interval {
            tasks.push(tokio::spawn(session.clone().poll_loop(iv)));
        }
        *session.tasks.lock().unwrap() = tasks;
        Ok(session)
    }

    fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    /// Stops the tasks and the socket; does not touch the stored session (Dart `dispose`).
    fn dispose(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
        self.client.close();
    }

    async fn mark_history_once(&self) {
        if self.history_marked.swap(true, Ordering::SeqCst) {
            return;
        }
        let uri = self.vm_uri.clone();
        if let Err(e) = blocking(&self.store, move |s| {
            s.mark_history(&uri, "socket closed", now_us())
        })
        .await
        {
            log(&format!("markHistory failed for {}: {e}", self.vm_uri));
        }
    }

    async fn handle_connection_failure(&self) {
        if self.is_disposed() {
            return;
        }
        self.mark_history_once().await;
        self.dispose();
    }

    // The only proof the socket is gone; RPC timeouts alone never drop a session.
    async fn watch_closed(self: Arc<Self>) {
        self.client.wait_closed().await;
        if self.is_disposed() {
            return;
        }
        self.mark_history_once().await;
    }

    async fn poll_loop(self: Arc<Self>, interval: Duration) {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tick.tick().await;
            self.poll_once().await;
            if self.is_disposed() {
                return;
            }
        }
    }

    async fn event_loop(self: Arc<Self>, mut rx: mpsc::UnboundedReceiver<Notification>) {
        while let Some(n) = rx.recv().await {
            if n.method != "streamNotify" {
                continue;
            }
            let Some(p) = n.params else { continue };
            let Ok(sn) = serde_json::from_str::<StreamNotify>(p.get()) else {
                continue;
            };
            let Some(ev) = sn.event else { continue };
            let Some(iso) = ev.isolate.and_then(|i| i.id) else {
                continue;
            };
            let kind = ev.kind.as_deref().unwrap_or("");
            let session = self.clone();
            if kind == "ServiceExtensionAdded"
                && ev.extension_rpc.as_deref() == Some(EXT_ENABLE_LOGGING)
            {
                tokio::spawn(async move { session.enable_http_logging(&iso, true).await });
            } else if kind == "IsolateRunnable" || kind == "IsolateStart" {
                tokio::spawn(async move { session.enable_http_logging(&iso, false).await });
            }
        }
    }

    async fn enable_http_logging(&self, isolate_id: &str, assume_available: bool) {
        if self.is_disposed() || self.shared.lock().unwrap().logging_ids.contains(isolate_id) {
            return;
        }
        if !assume_available && !self.profiling_available(isolate_id).await.unwrap_or(false) {
            return;
        }
        let r: Result<Value, _> = self
            .client
            .call(
                EXT_ENABLE_LOGGING,
                json!({"isolateId": isolate_id, "enabled": true}),
            )
            .await;
        if r.is_err() {
            return;
        }
        let mut sh = self.shared.lock().unwrap();
        sh.logging_ids.insert(isolate_id.to_string());
        if !sh.isolate_ids.iter().any(|i| i == isolate_id) {
            sh.isolate_ids.push(isolate_id.to_string());
        }
    }

    async fn profiling_available(&self, isolate_id: &str) -> Result<bool, RpcError> {
        let iso: IsolateInfo = self
            .client
            .call("getIsolate", json!({"isolateId": isolate_id}))
            .await?;
        Ok(iso.extension_rpcs.iter().any(|x| x == EXT_GET_PROFILE))
    }

    /// One poll over every isolate; a poll already running makes this a no-op.
    async fn poll_once(&self) {
        if self.is_disposed() {
            return;
        }
        let Ok(mut st) = self.poll.try_lock() else {
            return;
        };
        match self.poll_all(&mut st).await {
            Ok(()) | Err(RpcError::Timeout) => {}
            Err(e) => {
                log(&format!(
                    "poll failed, dropping session {}: {e}",
                    self.vm_uri
                ));
                self.handle_connection_failure().await;
            }
        }
    }

    async fn poll_all(&self, st: &mut PollState) -> Result<(), RpcError> {
        let vm: VmInfo = self.client.call("getVM", json!({})).await?;
        let ids: Vec<String> = vm.isolates.into_iter().map(|i| i.id).collect();
        self.shared.lock().unwrap().isolate_ids = ids.clone();
        for id in &ids {
            match self.poll_isolate(st, id).await {
                // A busy app answers slowly; an isolate can vanish between getVM and the profile call. Others are fine.
                Ok(()) | Err(RpcError::Timeout | RpcError::Remote(_) | RpcError::Parse(_)) => {}
                Err(RpcError::Closed) => return Err(RpcError::Closed),
            }
        }
        Ok(())
    }

    async fn poll_isolate(&self, st: &mut PollState, iso: &str) -> Result<(), RpcError> {
        if !self.profiling_available(iso).await? {
            return Ok(());
        }
        let first_available = {
            let mut sh = self.shared.lock().unwrap();
            !std::mem::replace(&mut sh.http_available, true)
        };
        if first_available {
            self.mark_http_profile_available().await;
        }
        let needs_logging = !self.shared.lock().unwrap().logging_ids.contains(iso);
        if needs_logging {
            let _: Value = self
                .client
                .call(
                    EXT_ENABLE_LOGGING,
                    json!({"isolateId": iso, "enabled": true}),
                )
                .await?;
            let mut sh = self.shared.lock().unwrap();
            sh.logging_ids.insert(iso.to_string());
            sh.logging_enabled = true;
        }
        let since = st.last_timestamp.get(iso).copied();
        let mut params = json!({"isolateId": iso});
        if let Some(s) = since {
            params["updatedSince"] = json!(s);
        }
        let mut profile: Profile = self
            .client
            .call("ext.dart.io.getHttpProfile", params)
            .await?;
        // The VM clock can step back past our cursor; start over rather than miss requests.
        if since.is_some_and(|s| profile.timestamp < s) {
            profile = self
                .client
                .call("ext.dart.io.getHttpProfile", json!({"isolateId": iso}))
                .await?;
        }

        // The profile keeps returning finished requests until it is cleared, so ask the store once for all of them.
        let finished: Vec<(String, i64)> = profile
            .requests
            .iter()
            .filter(|r| completed_at(r).is_some())
            .map(|r| (r.id.clone(), r.start))
            .collect();
        let uri = self.vm_uri.clone();
        let settled: HashSet<String> = blocking(&self.store, move |s| {
            finished
                .into_iter()
                .filter(|(id, start)| s.is_settled(&uri, id, *start))
                .map(|(id, _)| id)
                .collect()
        })
        .await;

        let flight = st.in_flight.entry(iso.to_string()).or_default();
        let mut needs_retry = false;
        for r in &profile.requests {
            if completed_at(r).is_none() {
                flight.entry(r.id.clone()).or_insert_with(Instant::now);
            } else {
                flight.remove(&r.id);
                if settled.contains(&r.id) {
                    continue;
                }
            }
            if !self.persist_request(iso, r).await {
                needs_retry = true;
            }
        }
        if !needs_retry {
            st.last_timestamp.insert(iso.to_string(), profile.timestamp);
        }
        flight.retain(|_, seen| seen.elapsed() < self.in_flight_timeout);
        if !needs_retry && flight.is_empty() {
            let _: Result<Value, _> = self
                .client
                .call("ext.dart.io.clearHttpProfile", json!({"isolateId": iso}))
                .await;
        }
        Ok(())
    }

    async fn mark_http_profile_available(&self) {
        let uri = self.vm_uri.clone();
        let r = blocking(&self.store, move |s| -> Result<(), StoreError> {
            if let Some(mut rec) = s.get_session(&uri)? {
                rec.http_profile_available = true;
                s.upsert_session(&rec)?;
            }
            Ok(())
        })
        .await;
        if let Err(e) = r {
            log(&format!(
                "could not mark http profile available for {}: {e}",
                self.vm_uri
            ));
        }
    }

    /// Returns `false` when the body fetch (or the store write) failed, so the next poll retries instead of settling a partial row.
    async fn persist_request(&self, iso: &str, r: &ProfReq) -> bool {
        let full: Result<ProfReq, RpcError> = self
            .client
            .call(
                "ext.dart.io.getHttpProfileRequest",
                json!({"isolateId": iso, "id": r.id}),
            )
            .await;
        let body_unavailable = full.is_err();
        let mut full = full.ok();
        let (request_body, response_body) = match full.as_mut() {
            Some(f) => (f.request_body.take(), f.response_body.take()),
            None => (None, None),
        };
        let req = full
            .as_ref()
            .and_then(|f| f.request.as_ref())
            .or(r.request.as_ref());
        let resp = r
            .response
            .as_ref()
            .or(full.as_ref().and_then(|f| f.response.as_ref()));
        let req_headers = string_headers(req.and_then(|x| x.headers.as_ref()));
        let resp_headers = string_headers(resp.and_then(|x| x.headers.as_ref()));
        let (status_code, reason_phrase) = (
            resp.and_then(|x| x.status),
            resp.and_then(|x| x.reason.clone()),
        );
        let error = resp
            .and_then(|x| x.error.clone())
            .or(req.and_then(|x| x.error.clone()));
        let (vm_uri, id, iso, method, uri) = (
            self.vm_uri.clone(),
            r.id.clone(),
            iso.to_string(),
            r.method.clone(),
            r.uri.clone(),
        );
        let (start, end) = (r.start, completed_at(r));

        let res = blocking(&self.store, move |s| -> Result<(), StoreError> {
            let w = s.write_traffic(
                &vm_uri,
                &id,
                start,
                &req_headers,
                &resp_headers,
                request_body.as_deref(),
                response_body.as_deref(),
            )?;
            // Without a fresh body fetch, keep what an earlier poll already stored.
            let prior = if body_unavailable {
                s.find_by_request_id(&vm_uri, &id)?
                    .into_iter()
                    .find(|x| x.start_time == start)
            } else {
                None
            };
            s.upsert_request(&RequestRecord {
                vm_uri,
                request_id: id,
                isolate_id: iso,
                method,
                uri,
                start_time: start,
                end_time: end,
                status_code,
                reason_phrase,
                headers_path: w.headers_path,
                request_body_path: prior
                    .as_ref()
                    .and_then(|p| p.request_body_path.clone())
                    .or(w.request_body_path),
                response_body_path: prior
                    .as_ref()
                    .and_then(|p| p.response_body_path.clone())
                    .or(w.response_body_path),
                request_body_size: prior
                    .as_ref()
                    .map_or(w.request_body_size, |p| p.request_body_size),
                response_body_size: prior
                    .as_ref()
                    .map_or(w.response_body_size, |p| p.response_body_size),
                body_unavailable,
                error,
            })
        })
        .await;
        match res {
            Ok(()) => !body_unavailable,
            Err(e) => {
                log(&format!("persist failed for {} {}: {e}", r.method, r.uri));
                false
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Manager

pub struct SessionInfo {
    pub is_flutter_app: bool,
    pub logging_enabled: bool,
    pub isolate_ids: Vec<String>,
}

pub struct Manager {
    store: Arc<Store>,
    cfg: Config,
    sessions: tokio::sync::Mutex<HashMap<String, Arc<Session>>>,
    attach_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    discovery_task: Mutex<Option<JoinHandle<()>>>,
}

fn attach_failed(vm_uri: &str) -> Value {
    tool_error("attach_failed", "Attach failed", json!({"vmUri": vm_uri}))
}

fn store_error_result(e: &StoreError, vm_uri: &str) -> Value {
    match e {
        StoreError::Db(m) | StoreError::Io(m) if m.contains("database is locked") => {
            tool_error("sqlite_busy", "Database is busy", json!({}))
        }
        _ => attach_failed(vm_uri),
    }
}

fn session_context(r: &SessionRecord) -> Value {
    json!({"vmUri": r.vm_uri, "state": r.state, "appName": r.app_name, "httpProfileAvailable": r.http_profile_available})
}

impl Manager {
    pub fn new(store: Arc<Store>) -> Manager {
        Manager::with_config(store, Config::default())
    }

    pub fn with_config(store: Arc<Store>, cfg: Config) -> Manager {
        Manager {
            store,
            cfg,
            sessions: Default::default(),
            attach_locks: Default::default(),
            discovery_task: Default::default(),
        }
    }

    fn attach_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.attach_locks
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_default()
            .clone()
    }

    /// Dart `attachVm`: returns the tool result JSON (success or `tool_error`).
    pub async fn attach_vm(&self, uri: &str) -> Value {
        let Ok(canonical) = canonical_vm_uri(uri) else {
            return attach_failed(uri);
        };
        if !self.cfg.allow_remote && !is_loopback_uri(&canonical) {
            return tool_error(
                "attach_failed",
                "Attach failed: only loopback VM hosts (127.0.0.1, localhost, ::1) are allowed",
                json!({"vmUri": canonical}),
            );
        }
        // Discovery and the user can ask for the same VM at once; one connection is enough.
        let lock = self.attach_lock(&canonical);
        let _guard = lock.lock().await;

        let existing = self.sessions.lock().await.get(&canonical).cloned();
        if let Some(s) = existing {
            let c = canonical.clone();
            match blocking(&self.store, move |st| st.get_session(&c)).await {
                Ok(Some(rec)) if rec.state == "live" => return session_context(&rec),
                Ok(_) => {
                    self.sessions.lock().await.remove(&canonical);
                    s.dispose();
                }
                Err(e) => return store_error_result(&e, &canonical),
            }
        }

        let c = canonical.clone();
        let before = match blocking(&self.store, move |st| st.get_session(&c)).await {
            Ok(b) => b,
            Err(e) => return store_error_result(&e, &canonical),
        };
        let session = match Session::attach(self.store.clone(), &canonical, &self.cfg).await {
            Ok(s) => s,
            Err(AttachError::Store(e)) => return store_error_result(&e, &canonical),
            Err(AttachError::Other(e)) => {
                log(&format!("attach failed for {canonical}: {e}"));
                return attach_failed(&canonical);
            }
        };
        session.poll_once().await;
        self.sessions
            .lock()
            .await
            .insert(canonical.clone(), session.clone());
        let c = canonical.clone();
        match blocking(&self.store, move |st| st.get_session(&c)).await {
            Ok(Some(rec)) => session_context(&rec),
            Ok(None) => {
                self.rollback_attach(&canonical, &session, before).await;
                attach_failed(&canonical)
            }
            Err(e) => {
                self.rollback_attach(&canonical, &session, before).await;
                store_error_result(&e, &canonical)
            }
        }
    }

    async fn rollback_attach(
        &self,
        canonical: &str,
        session: &Arc<Session>,
        before: Option<SessionRecord>,
    ) {
        self.sessions.lock().await.remove(canonical);
        session.dispose();
        let c = canonical.to_string();
        let r = blocking(&self.store, move |s| match before {
            None => s.delete_session(&c),
            Some(b) => s.upsert_session(&b),
        })
        .await;
        if let Err(e) = r {
            log(&format!("attach rollback failed for {canonical}: {e}"));
        }
    }

    /// Dart `_recoverLiveSessions`: reattach sessions the store still lists as live; those that do not answer become history.
    pub async fn recover_live_sessions(&self) {
        let live = match blocking(&self.store, |s| s.list_sessions("live")).await {
            Ok(l) => l,
            Err(e) => {
                log(&format!("recover: cannot list live sessions: {e}"));
                return;
            }
        };
        for rec in live {
            let result = self.attach_vm(&rec.vm_uri).await;
            if result["error"]["code"] == "attach_failed" {
                let uri = rec.vm_uri.clone();
                if let Err(e) = blocking(&self.store, move |s| {
                    s.mark_history(&uri, "process_restart", now_us())
                })
                .await
                {
                    log(&format!(
                        "recover: markHistory failed for {}: {e}",
                        rec.vm_uri
                    ));
                }
            }
        }
    }

    /// Stops polling a session and closes its socket; the stored session is left as it is.
    pub async fn detach(&self, vm_uri: &str) {
        let Ok(canonical) = canonical_vm_uri(vm_uri) else {
            return;
        };
        let s = self.sessions.lock().await.remove(&canonical);
        if let Some(s) = s {
            s.dispose();
        }
    }

    /// Dart `dispose`: stops discovery and every session.
    pub async fn shutdown(&self) {
        if let Some(t) = self.discovery_task.lock().unwrap().take() {
            t.abort();
        }
        let all: Vec<_> = self.sessions.lock().await.drain().map(|(_, s)| s).collect();
        for s in all {
            s.dispose();
        }
    }

    /// Runs one poll now (the timer does the same every second).
    pub async fn poll_now(&self, vm_uri: &str) {
        let Ok(canonical) = canonical_vm_uri(vm_uri) else {
            return;
        };
        let s = self.sessions.lock().await.get(&canonical).cloned();
        if let Some(s) = s {
            s.poll_once().await;
        }
    }

    pub async fn session_info(&self, vm_uri: &str) -> Option<SessionInfo> {
        let canonical = canonical_vm_uri(vm_uri).ok()?;
        let s = self.sessions.lock().await.get(&canonical).cloned()?;
        // A session whose socket closed is history, even while its entry lingers in the map.
        if s.is_disposed() || s.history_marked.load(Ordering::SeqCst) {
            return None;
        }
        let sh = s.shared.lock().unwrap();
        Some(SessionInfo {
            is_flutter_app: s.is_flutter_app,
            logging_enabled: sh.logging_enabled,
            isolate_ids: sh.isolate_ids.clone(),
        })
    }

    /// Dart `_DtdDiscovery.start`: background DTD discovery + auto attach.
    pub fn start_discovery(self: &Arc<Self>) {
        let mut slot = self.discovery_task.lock().unwrap();
        if slot.is_some() {
            return;
        }
        let me = self.clone();
        *slot = Some(tokio::spawn(async move { Discovery::new(me).run().await }));
    }
}

// ---------------------------------------------------------------------------------------------------------------
// DTD discovery and auto attach

struct DtdConn {
    client: Arc<VmClient>,
    events: Option<JoinHandle<()>>,
}

impl Drop for DtdConn {
    fn drop(&mut self) {
        if let Some(e) = &self.events {
            e.abort();
        }
        self.client.close();
    }
}

struct Discovery {
    mgr: Arc<Manager>,
    conns: HashMap<String, DtdConn>,
    last_listed: HashSet<String>,
    dtd_backoff: Backoff,
    vm_backoff: Backoff,
}

impl Discovery {
    fn new(mgr: Arc<Manager>) -> Discovery {
        Discovery {
            mgr,
            conns: HashMap::new(),
            last_listed: HashSet::new(),
            dtd_backoff: Backoff::standard(),
            vm_backoff: Backoff::standard(),
        }
    }

    async fn run(mut self) {
        let mut tick = tokio::time::interval(self.mgr.cfg.discovery.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.tick().await;
        }
    }

    fn env(&self) -> HashMap<String, String> {
        self.mgr
            .cfg
            .discovery
            .env
            .clone()
            .unwrap_or_else(|| std::env::vars().collect())
    }

    async fn tick(&mut self) {
        let env = self.env();
        let dtd_dir = discovery::default_dart_dtd_dir(&env, discovery::Os::current());
        let dtd_dir = dtd_dir.is_dir().then_some(dtd_dir);
        let tool_dir = env
            .get("HOME")
            .or(env.get("USERPROFILE"))
            .filter(|h| !h.is_empty())
            .map(|h| std::path::Path::new(h).join(".dart-tool"))
            .filter(|d| d.is_dir());
        let mut uris = discovery::discover_dtd_uris(
            env.get("DTD_URI").map(String::as_str),
            dtd_dir.as_deref(),
            tool_dir.as_deref(),
        );
        let cfg = &self.mgr.cfg.discovery;
        for u in discovery::probe_devtools_dtd_uris(
            &cfg.devtools_host,
            cfg.devtools_ports.iter().copied(),
        )
        .await
        {
            if !uris.contains(&u) {
                uris.push(u);
            }
        }
        let wanted: HashSet<String> = uris.iter().cloned().collect();
        let known: HashSet<String> = self.conns.keys().cloned().collect();
        if known != wanted {
            log(&if uris.is_empty() {
                "DTD discovery: (none)".to_string()
            } else {
                format!("DTD discovery: {}", uris.join(" "))
            });
        }
        self.conns
            .retain(|u, c| wanted.contains(u) && !c.client.is_closed());
        self.dtd_backoff.retain(&wanted);

        let mut listed = HashSet::new();
        for uri in &uris {
            if let Some(conn) = self.conns.get(uri) {
                let client = conn.client.clone();
                self.sync_vm_uris(&client, &mut listed).await;
                continue;
            }
            if !self.dtd_backoff.should_try(uri, Instant::now()) {
                continue;
            }
            match self.try_connect(uri).await {
                Ok(client) => {
                    self.dtd_backoff.record_success(uri);
                    self.sync_vm_uris(&client, &mut listed).await;
                }
                Err(e) => match self.dtd_backoff.record_failure(uri, Instant::now()) {
                    Failure::First => log(&format!("DTD connect failed for {uri}: {e}")),
                    Failure::GaveUp => log(&format!(
                        "DTD connect failed for {uri}: {e}; giving up, will retry rarely"
                    )),
                    Failure::Repeat => {}
                },
            }
        }
        self.vm_backoff.retain(&listed);
        self.last_listed = listed;
    }

    async fn try_connect(&mut self, ws_uri: &str) -> Result<Arc<VmClient>, String> {
        let client = VmClient::connect(ws_uri).await?;
        // Some DTDs (VS Code's) never answer the ConnectedApp calls; polling in `sync_vm_uris` still finds their apps.
        let mut events = None;
        let listen = tokio::time::timeout(
            Duration::from_secs(5),
            client.call::<Value>("streamListen", json!({"streamId": "ConnectedApp"})),
        )
        .await;
        match (&listen, client.take_events()) {
            (Ok(Ok(_)), Some(rx)) => events = Some(tokio::spawn(dtd_events(self.mgr.clone(), rx))),
            _ => {
                let why = match &listen {
                    Ok(Ok(_)) => "no event channel".to_string(),
                    Ok(Err(e)) => e.to_string(),
                    Err(_) => "timeout".to_string(),
                };
                log(&format!("DTD event stream unavailable for {ws_uri}: {why}"));
            }
        }
        self.conns.insert(
            ws_uri.to_string(),
            DtdConn {
                client: client.clone(),
                events,
            },
        );
        log(&format!("DTD connected: {ws_uri}"));
        Ok(client)
    }

    async fn sync_vm_uris(&mut self, dtd: &VmClient, listed: &mut HashSet<String>) {
        for uri in discovery::discover_vm_uris(dtd).await {
            let Ok(key) = canonical_vm_uri(&uri) else {
                continue;
            };
            listed.insert(key.clone());
            if !self.vm_backoff.should_try(&key, Instant::now()) {
                continue;
            }
            let result = self.mgr.attach_vm(&uri).await;
            if result.get("error").is_none() && result["state"] == "live" {
                self.vm_backoff.record_success(&key);
                continue;
            }
            // A VM the DTD still lists but that does not answer would otherwise be retried (and logged) every tick.
            match self.vm_backoff.record_failure(&key, Instant::now()) {
                Failure::First => log(&format!("attach failed for {uri}: {}", result["error"])),
                Failure::GaveUp => log(&format!(
                    "attach failed for {uri}: giving up, will retry rarely"
                )),
                Failure::Repeat => {}
            }
        }
    }
}

#[derive(Deserialize)]
struct DtdEvent {
    #[serde(rename = "eventKind")]
    kind: Option<String>,
    #[serde(rename = "eventData")]
    data: Option<Value>,
}

async fn dtd_events(mgr: Arc<Manager>, mut rx: mpsc::UnboundedReceiver<Notification>) {
    while let Some(n) = rx.recv().await {
        if n.method != "streamNotify" {
            continue;
        }
        let Some(p) = n.params else { continue };
        let Ok(ev) = serde_json::from_str::<DtdEvent>(p.get()) else {
            continue;
        };
        let Some(raw) = ev
            .data
            .as_ref()
            .and_then(|d| d.get("uri"))
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .map(String::from)
        else {
            continue;
        };
        let mgr = mgr.clone();
        match ev.kind.as_deref() {
            Some("VmServiceRegistered") => {
                tokio::spawn(async move {
                    mgr.attach_vm(&raw).await;
                });
            }
            Some("VmServiceUnregistered") => {
                tokio::spawn(async move { mgr.on_vm_unregistered(&raw).await });
            }
            _ => {}
        }
    }
}

impl Manager {
    // An unregister event can be a blip; only a socket that no longer accepts connections ends the session.
    async fn on_vm_unregistered(&self, raw: &str) {
        let Ok(canonical) = canonical_vm_uri(raw) else {
            return;
        };
        let c = canonical.clone();
        let live = matches!(blocking(&self.store, move |s| s.get_session(&c)).await, Ok(Some(r)) if r.state == "live");
        if !live || vm_socket_open(&canonical).await {
            return;
        }
        self.detach(&canonical).await;
        let c = canonical.clone();
        if let Err(e) = blocking(&self.store, move |s| {
            s.mark_history(&c, "socket closed", now_us())
        })
        .await
        {
            log(&format!("markHistory failed for {canonical}: {e}"));
        }
    }
}

async fn vm_socket_open(canonical: &str) -> bool {
    VmClient::connect_with(canonical, DEFAULT_RPC_TIMEOUT, Duration::from_secs(2))
        .await
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_console_uri_becomes_canonical_ws() {
        assert_eq!(
            canonical_vm_uri("http://127.0.0.1:8181/abc=/").unwrap(),
            "ws://127.0.0.1:8181/abc=/ws"
        );
    }

    #[test]
    fn ws_uri_gains_a_single_ws_suffix() {
        assert_eq!(
            canonical_vm_uri("ws://127.0.0.1:1/x=/ws").unwrap(),
            "ws://127.0.0.1:1/x=/ws"
        );
        assert_eq!(
            canonical_vm_uri("ws://127.0.0.1:1/x=").unwrap(),
            "ws://127.0.0.1:1/x=/ws"
        );
        assert_eq!(
            canonical_vm_uri("ws://127.0.0.1:1").unwrap(),
            "ws://127.0.0.1:1/ws"
        );
    }

    #[test]
    fn https_maps_to_wss_and_other_schemes_are_rejected() {
        assert_eq!(
            canonical_vm_uri("https://h:1/a/").unwrap(),
            "wss://h:1/a/ws"
        );
        assert!(canonical_vm_uri("ftp://h/a").is_err());
        assert!(canonical_vm_uri("not a uri").is_err());
    }

    #[test]
    fn fragment_is_dropped_and_whitespace_trimmed() {
        assert_eq!(
            canonical_vm_uri("  http://h:1/a=/#frag ").unwrap(),
            "ws://h:1/a=/ws"
        );
    }

    #[test]
    fn default_http_port_is_dropped_like_dart() {
        assert_eq!(canonical_vm_uri("http://h:80/a").unwrap(), "ws://h/a/ws");
        assert_eq!(canonical_vm_uri("ws://h:80/a").unwrap(), "ws://h:80/a/ws");
    }

    #[test]
    fn loopback_hosts_only() {
        for ok in [
            "ws://127.0.0.1:1/ws",
            "ws://localhost:1/ws",
            "ws://[::1]:1/ws",
            "ws://LOCALHOST/ws",
        ] {
            assert!(is_loopback_uri(ok), "{ok}");
        }
        for bad in [
            "ws://192.168.0.2:1/ws",
            "ws://example.com/ws",
            "ws://127.0.0.1@evil.com:1/ws",
            "ws://localhost.evil.com/ws",
        ] {
            assert!(!is_loopback_uri(bad), "{bad}");
        }
    }

    #[test]
    fn app_name_comes_from_package_root_lib() {
        assert_eq!(
            package_name_from_root_lib(Some("package:merx/main.dart")).as_deref(),
            Some("merx")
        );
        assert_eq!(
            package_name_from_root_lib(Some("file:///x/main.dart")),
            None
        );
        assert_eq!(package_name_from_root_lib(Some("package:/x")), None);
        assert_eq!(package_name_from_root_lib(None), None);
    }

    fn prof(json: &str) -> ProfReq {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn request_completes_when_the_response_ends_or_it_fails() {
        let open = prof(
            r#"{"id":"a","method":"GET","uri":"u","startTime":1,"endTime":5,"request":{"headers":{}}}"#,
        );
        assert_eq!(completed_at(&open), None);
        let done = prof(
            r#"{"id":"a","method":"GET","uri":"u","startTime":1,"endTime":5,"response":{"endTime":9}}"#,
        );
        assert_eq!(completed_at(&done), Some(9));
        let failed = prof(
            r#"{"id":"a","method":"GET","uri":"u","startTime":1,"endTime":5,"request":{"error":"boom"}}"#,
        );
        assert_eq!(completed_at(&failed), Some(5));
    }

    #[test]
    fn body_int_arrays_parse_straight_into_bytes_including_large_ones() {
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let json = format!(
            r#"{{"id":"a","method":"GET","uri":"u","startTime":1,"requestBody":null,"responseBody":{}}}"#,
            serde_json::to_string(&big).unwrap()
        );
        let r = prof(&json);
        assert_eq!(r.request_body, None);
        assert_eq!(r.response_body.unwrap(), big);
        let empty = prof(r#"{"id":"a","method":"GET","uri":"u","startTime":1,"responseBody":[]}"#);
        assert_eq!(empty.response_body, Some(vec![]));
        assert!(empty.request_body.is_none());
    }

    #[test]
    fn headers_stringify_like_dart() {
        let m: Map<String, Value> =
            serde_json::from_str(r#"{"a":["x","y"],"b":["z"],"c":"s","d":3}"#).unwrap();
        let h = string_headers(Some(&m));
        let got: Vec<(&str, &str)> = h.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(got, [("a", "x, y"), ("b", "z"), ("c", "s"), ("d", "3")]);
        assert!(string_headers(None).is_empty());
    }
}
