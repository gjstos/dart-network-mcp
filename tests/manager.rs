//! Manager against a scripted VM service (and DTD) in-process, with a real encrypted store in a temp dir.
use dnm::manager::{Config, DiscoveryConfig, Manager};
use dnm::store::{RequestFilter, RequestRecord, SessionRecord, Store};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::{accept_async, tungstenite::Message};

const GET_PROFILE: &str = "ext.dart.io.getHttpProfile";
const ENABLE: &str = "ext.dart.io.httpEnableTimelineLogging";

// ------------------------------------------------------------------------------------------------ fake VM service

#[derive(Clone)]
struct Iso {
    id: String,
    name: String,
    root_lib: Option<String>,
    rpcs: Vec<String>,
}

#[derive(Clone)]
struct Req {
    id: String,
    start: i64,
    complete: bool,
    error: Option<String>,
    req_body: Vec<u8>,
    resp_body: Vec<u8>,
    updated: i64,
}

#[derive(Default)]
struct State {
    isolates: Vec<Iso>,
    reqs: HashMap<String, Vec<Req>>,
    clock: i64,
    calls: HashMap<String, usize>,
    fetches: HashMap<String, usize>,
    profile_since: Vec<Option<i64>>,
    enabled: Vec<String>,
    cleared: usize,
    fail_fetch: HashSet<String>,
    fail_profile_isolates: HashSet<String>,
    delay_profile: Duration,
    return_all: bool,
    ignore_clear: bool,
    ts_override: Option<i64>,
    collected: HashSet<String>,
    connections: usize,
    total_connections: usize,
    profile_running: usize,
    max_profile_running: usize,
}

struct FakeVm {
    port: u16,
    state: Arc<Mutex<State>>,
    close_tx: broadcast::Sender<()>,
    ev_tx: broadcast::Sender<String>,
}

fn flutter_iso(id: &str) -> Iso {
    Iso {
        id: id.into(),
        name: "main".into(),
        root_lib: Some("package:merx/main.dart".into()),
        rpcs: vec![GET_PROFILE.into(), ENABLE.into()],
    }
}

impl FakeVm {
    async fn start() -> FakeVm {
        Self::start_with(vec![flutter_iso("isolates/1")]).await
    }

    async fn start_with(isolates: Vec<Iso>) -> FakeVm {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            isolates,
            ..Default::default()
        }));
        let (close_tx, _) = broadcast::channel(4);
        let (ev_tx, _) = broadcast::channel(16);
        let (st, ctx, etx) = (state.clone(), close_tx.clone(), ev_tx.clone());
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                tokio::spawn(serve(s, st.clone(), ctx.subscribe(), etx.subscribe()));
            }
        });
        FakeVm {
            port,
            state,
            close_tx,
            ev_tx,
        }
    }

    /// The console http uri a user would paste.
    fn uri(&self) -> String {
        format!("http://127.0.0.1:{}/abc=/", self.port)
    }
    fn canon(&self) -> String {
        format!("ws://127.0.0.1:{}/abc=/ws", self.port)
    }
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }
    fn add_request(&self, iso: &str, id: &str, start: i64, complete: bool, resp_body: &[u8]) {
        self.with(|s| {
            s.clock += 1;
            let updated = s.clock;
            s.reqs.entry(iso.into()).or_default().push(Req {
                id: id.into(),
                start,
                complete,
                error: None,
                req_body: b"REQ".to_vec(),
                resp_body: resp_body.to_vec(),
                updated,
            });
        });
    }
    fn complete(&self, id: &str, resp_body: &[u8]) {
        self.with(|s| {
            s.clock += 1;
            let c = s.clock;
            for r in s.reqs.values_mut().flatten().filter(|r| r.id == id) {
                r.complete = true;
                r.resp_body = resp_body.to_vec();
                r.updated = c;
            }
        });
    }
    fn calls(&self, m: &str) -> usize {
        self.with(|s| s.calls.get(m).copied().unwrap_or(0))
    }
    fn fetches(&self, id: &str) -> usize {
        self.with(|s| s.fetches.get(id).copied().unwrap_or(0))
    }
    fn close_connections(&self) {
        let _ = self.close_tx.send(());
    }
    fn push_event(&self, ev: Value) {
        let msg = json!({"jsonrpc": "2.0", "method": "streamNotify", "params": {"streamId": "Isolate", "event": ev}});
        let _ = self.ev_tx.send(msg.to_string());
    }
}

fn req_json(iso: &str, r: &Req) -> Value {
    let mut v = json!({
        "id": r.id, "isolateId": iso, "method": "GET", "uri": format!("https://example.com/{}", r.id),
        "startTime": r.start, "endTime": r.start + 50,
        "request": {"startTime": r.start, "endTime": r.start + 50, "headers": {"x-req": ["1", "2"]}}
    });
    if let Some(e) = &r.error {
        v["request"]["error"] = json!(e);
    } else if r.complete {
        v["response"] = json!({"startTime": r.start + 10, "endTime": r.start + 60, "statusCode": 200, "reasonPhrase": "OK", "headers": {"content-type": ["application/json"]}});
    } else {
        v["response"] = json!({"startTime": r.start + 10, "statusCode": 200, "headers": {"content-type": ["text/plain"]}});
    }
    v
}

async fn serve(
    sock: tokio::net::TcpStream,
    st: Arc<Mutex<State>>,
    mut close: broadcast::Receiver<()>,
    mut events: broadcast::Receiver<String>,
) {
    let Ok(ws) = accept_async(sock).await else {
        return;
    };
    {
        let mut s = st.lock().unwrap();
        s.connections += 1;
        s.total_connections += 1;
    }
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if sink.send(Message::Text(m.into())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    loop {
        tokio::select! {
            _ = close.recv() => break,
            Ok(ev) = events.recv() => { let _ = out_tx.send(ev); }
            msg = stream.next() => {
                let Some(Ok(Message::Text(t))) = msg else { break };
                let m: Value = serde_json::from_str(t.as_str()).unwrap();
                let (st, out) = (st.clone(), out_tx.clone());
                tokio::spawn(async move {
                    let id = m["id"].clone();
                    let reply = match answer(&st, m["method"].as_str().unwrap_or(""), &m["params"]).await {
                        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
                        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e}}),
                    };
                    let _ = out.send(reply.to_string());
                });
            }
        }
    }
    writer.abort();
    st.lock().unwrap().connections -= 1;
}

async fn answer(st: &Arc<Mutex<State>>, method: &str, p: &Value) -> Result<Value, String> {
    let iso = p["isolateId"].as_str().unwrap_or("").to_string();
    {
        *st.lock().unwrap().calls.entry(method.into()).or_default() += 1;
    }
    match method {
        "getVM" => {
            let s = st.lock().unwrap();
            Ok(
                json!({"type": "VM", "isolates": s.isolates.iter().map(|i| json!({"id": i.id, "name": i.name})).collect::<Vec<_>>()}),
            )
        }
        "getIsolate" => {
            let s = st.lock().unwrap();
            match s
                .isolates
                .iter()
                .find(|i| i.id == iso && !s.collected.contains(&i.id))
            {
                Some(i) => Ok(
                    json!({"type": "Isolate", "id": i.id, "rootLib": i.root_lib.as_ref().map(|u| json!({"uri": u})), "extensionRPCs": i.rpcs}),
                ),
                None => Ok(json!({"type": "Sentinel", "kind": "Collected"})),
            }
        }
        ENABLE => {
            st.lock().unwrap().enabled.push(iso);
            Ok(json!({"type": "Success"}))
        }
        GET_PROFILE => {
            let delay = {
                let mut s = st.lock().unwrap();
                s.profile_running += 1;
                s.max_profile_running = s.max_profile_running.max(s.profile_running);
                s.profile_since.push(p["updatedSince"].as_i64());
                s.delay_profile
            };
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let mut s = st.lock().unwrap();
            s.profile_running -= 1;
            if s.fail_profile_isolates.contains(&iso) {
                return Err("isolate gone".into());
            }
            let since = p["updatedSince"]
                .as_i64()
                .filter(|_| !s.return_all)
                .unwrap_or(0);
            let ts = s.ts_override.unwrap_or(s.clock);
            let list: Vec<Value> = s
                .reqs
                .get(&iso)
                .into_iter()
                .flatten()
                .filter(|r| r.updated >= since)
                .map(|r| req_json(&iso, r))
                .collect();
            Ok(json!({"type": "HttpProfile", "timestamp": ts, "requests": list}))
        }
        "ext.dart.io.getHttpProfileRequest" => {
            let rid = p["id"].as_str().unwrap_or("").to_string();
            let mut s = st.lock().unwrap();
            *s.fetches.entry(rid.clone()).or_default() += 1;
            if s.fail_fetch.contains(&rid) {
                return Err("no such request".into());
            }
            let r = s
                .reqs
                .get(&iso)
                .into_iter()
                .flatten()
                .find(|r| r.id == rid)
                .cloned()
                .ok_or("unknown request")?;
            let mut v = req_json(&iso, &r);
            v["requestBody"] = json!(r.req_body);
            v["responseBody"] = json!(r.resp_body);
            Ok(v)
        }
        "ext.dart.io.clearHttpProfile" => {
            let mut s = st.lock().unwrap();
            s.cleared += 1;
            if !s.ignore_clear {
                s.reqs.remove(&iso);
            }
            Ok(json!({"type": "Success"}))
        }
        _ => Ok(json!({"type": "Success"})),
    }
}

// ------------------------------------------------------------------------------------------------ fake DTD

struct FakeDtd {
    port: u16,
    vm_uris: Arc<Mutex<Vec<String>>>,
}

impl FakeDtd {
    async fn start(vm_uris: Vec<String>) -> FakeDtd {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let vm_uris = Arc::new(Mutex::new(vm_uris));
        let uris = vm_uris.clone();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                let uris = uris.clone();
                tokio::spawn(async move {
                    let Ok(ws) = accept_async(s).await else {
                        return;
                    };
                    let (mut sink, mut stream) = ws.split();
                    while let Some(Ok(Message::Text(t))) = stream.next().await {
                        let m: Value = serde_json::from_str(t.as_str()).unwrap();
                        let id = m["id"].clone();
                        let reply = match m["method"].as_str().unwrap_or("") {
                            "ConnectedApp.getVmServices" => {
                                let infos: Vec<Value> = uris
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .map(|u| json!({"uri": u, "exposedUri": null}))
                                    .collect();
                                json!({"jsonrpc": "2.0", "id": id, "result": {"type": "VmServicesResponse", "vmServicesInfos": infos}})
                            }
                            "Editor.getDebugSessions" => {
                                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "no editor"}})
                            }
                            _ => json!({"jsonrpc": "2.0", "id": id, "result": {"type": "Success"}}),
                        };
                        if sink
                            .send(Message::Text(reply.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        FakeDtd { port, vm_uris }
    }
    fn ws(&self) -> String {
        format!("ws://127.0.0.1:{}/dtd=", self.port)
    }
}

/// Accepts TCP connections and drops them at once, counting attempts: a "dead" endpoint that still shows each try.
async fn dead_endpoint() -> (u16, Arc<Mutex<usize>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let n = Arc::new(Mutex::new(0usize));
    let n2 = n.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            *n2.lock().unwrap() += 1;
            drop(s);
        }
    });
    (port, n)
}

// ------------------------------------------------------------------------------------------------ helpers

struct Env {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let store =
        Arc::new(Store::open(&dir.path().join("network.sqlite"), dir.path(), &[9u8; 32]).unwrap());
    Env { _dir: dir, store }
}

fn cfg() -> Config {
    Config {
        poll_interval: None,
        rpc_timeout: Duration::from_secs(3),
        ..Config::default()
    }
}

fn mgr(e: &Env) -> Manager {
    Manager::with_config(e.store.clone(), cfg())
}

fn rows(e: &Env, vm: &str) -> Vec<RequestRecord> {
    e.store
        .list_requests(vm, &RequestFilter::default(), 100, 0)
        .unwrap()
}

fn row(e: &Env, vm: &str, id: &str) -> RequestRecord {
    e.store
        .find_by_request_id(vm, id)
        .unwrap()
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("no row {id}"))
}

async fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..250 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn attach(m: &Manager, vm: &FakeVm) -> Value {
    let r = m.attach_vm(&vm.uri()).await;
    assert!(r.get("error").is_none(), "attach failed: {r}");
    r
}

// ------------------------------------------------------------------------------------------------ attach

#[tokio::test]
async fn attach_returns_session_context_and_enables_logging() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = mgr(&e);
    let r = m.attach_vm(&vm.uri()).await;
    assert_eq!(
        r,
        json!({"vmUri": vm.canon(), "state": "live", "appName": "merx", "httpProfileAvailable": true})
    );
    assert_eq!(vm.with(|s| s.enabled.clone()), ["isolates/1"]);
    assert!(vm.calls("streamListen") >= 1);
    let rec = e.store.get_session(&vm.canon()).unwrap().unwrap();
    assert_eq!(rec.isolate_ids, ["isolates/1"]);
    assert_eq!(rec.state, "live");
}

#[tokio::test]
async fn attach_to_live_session_does_not_open_a_second_connection() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = mgr(&e);
    let a = attach(&m, &vm).await;
    let b = m.attach_vm(&vm.canon()).await;
    assert_eq!(a, b);
    assert_eq!(vm.with(|s| s.total_connections), 1);
}

#[tokio::test]
async fn app_name_falls_back_to_isolate_name_without_package_root_lib() {
    let mut iso = flutter_iso("isolates/1");
    iso.root_lib = Some("file:///x/main.dart".into());
    iso.name = "worker".into();
    let (e, vm) = (env(), FakeVm::start_with(vec![iso]).await);
    let r = attach(&mgr(&e), &vm).await;
    assert_eq!(r["appName"], "worker");
}

#[tokio::test]
async fn app_name_comes_from_first_isolate_with_a_package_root_lib() {
    let mut a = flutter_iso("isolates/1");
    a.root_lib = None;
    let b = flutter_iso("isolates/2");
    let (e, vm) = (env(), FakeVm::start_with(vec![a, b]).await);
    assert_eq!(attach(&mgr(&e), &vm).await["appName"], "merx");
}

#[tokio::test]
async fn flutter_app_is_detected_from_ext_flutter_version() {
    let mut flutter = flutter_iso("isolates/1");
    flutter.rpcs.push("ext.flutter.version".into());
    let (e, with_flutter, plain) = (
        env(),
        FakeVm::start_with(vec![flutter]).await,
        FakeVm::start().await,
    );
    let m = mgr(&e);
    attach(&m, &with_flutter).await;
    attach(&m, &plain).await;
    assert!(
        m.session_info(&with_flutter.canon())
            .await
            .unwrap()
            .is_flutter_app
    );
    assert!(!m.session_info(&plain.canon()).await.unwrap().is_flutter_app);
}

#[tokio::test]
async fn vm_without_http_profile_is_live_but_unavailable_and_never_polled() {
    let mut iso = flutter_iso("isolates/1");
    iso.rpcs.clear();
    let (e, vm) = (env(), FakeVm::start_with(vec![iso]).await);
    let m = mgr(&e);
    let r = attach(&m, &vm).await;
    assert_eq!(r["httpProfileAvailable"], false);
    assert!(!m.session_info(&vm.canon()).await.unwrap().logging_enabled);
    vm.add_request("isolates/1", "x", 1, true, b"b");
    m.poll_now(&vm.uri()).await;
    assert!(rows(&e, &vm.canon()).is_empty());
    assert_eq!(vm.calls(GET_PROFILE), 0);
}

#[tokio::test]
async fn attach_to_dead_port_is_attach_failed_and_leaves_no_session() {
    let e = env();
    let (port, _) = dead_endpoint().await;
    let uri = format!("http://127.0.0.1:{port}/abc=/");
    let canon = format!("ws://127.0.0.1:{port}/abc=/ws");
    let r = mgr(&e).attach_vm(&uri).await;
    assert_eq!(
        r,
        json!({"error": {"code": "attach_failed", "message": "Attach failed", "vmUri": canon}})
    );
    assert!(e.store.get_session(&canon).unwrap().is_none());
}

#[tokio::test]
async fn attach_with_unsupported_scheme_echoes_the_raw_uri() {
    let r = mgr(&env()).attach_vm("ftp://127.0.0.1/x").await;
    assert_eq!(
        r,
        json!({"error": {"code": "attach_failed", "message": "Attach failed", "vmUri": "ftp://127.0.0.1/x"}})
    );
}

#[tokio::test]
async fn attach_to_non_loopback_host_is_refused_without_connecting() {
    let r = mgr(&env()).attach_vm("http://192.0.2.1:8181/abc=/").await;
    assert_eq!(r["error"]["code"], "attach_failed");
    assert_eq!(r["error"]["vmUri"], "ws://192.0.2.1:8181/abc=/ws");
}

#[tokio::test]
async fn attach_after_socket_closed_reconnects_and_goes_live_again() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = mgr(&e);
    attach(&m, &vm).await;
    vm.close_connections();
    eventually("history", || {
        e.store.get_session(&vm.canon()).unwrap().unwrap().state == "history"
    })
    .await;
    let r = m.attach_vm(&vm.uri()).await;
    assert_eq!(r["state"], "live");
    assert_eq!(vm.with(|s| s.total_connections), 2);
}

// ------------------------------------------------------------------------------------------------ poll and persistence

#[tokio::test]
async fn attach_polls_once_and_stores_headers_and_bodies_as_bytes() {
    let (e, vm) = (env(), FakeVm::start().await);
    let body: Vec<u8> = (0..=255u8).collect();
    vm.add_request("isolates/1", "a", 100, true, &body);
    attach(&mgr(&e), &vm).await;
    let r = row(&e, &vm.canon(), "a");
    assert_eq!(
        (r.method.as_str(), r.uri.as_str(), r.status_code, r.end_time),
        ("GET", "https://example.com/a", Some(200), Some(160))
    );
    assert_eq!(r.reason_phrase.as_deref(), Some("OK"));
    assert!(!r.body_unavailable);
    assert_eq!(
        e.store
            .read_bytes(r.response_body_path.as_deref().unwrap())
            .unwrap(),
        body
    );
    assert_eq!(
        e.store
            .read_bytes(r.request_body_path.as_deref().unwrap())
            .unwrap(),
        b"REQ"
    );
    assert_eq!(r.response_body_size, 256);
    let h = e.store.read_headers(&r.headers_path);
    assert_eq!(
        h.request_headers,
        [("x-req".to_string(), "1, 2".to_string())]
    );
    assert_eq!(
        h.response_headers,
        [("content-type".to_string(), "application/json".to_string())]
    );
}

#[tokio::test]
async fn large_body_survives_a_poll_intact() {
    let (e, vm) = (env(), FakeVm::start().await);
    let body: Vec<u8> = (0..3_000_000u32).map(|i| (i % 253) as u8).collect();
    vm.add_request("isolates/1", "big", 1, true, &body);
    attach(&mgr(&e), &vm).await;
    let r = row(&e, &vm.canon(), "big");
    assert_eq!(r.response_body_size, 3_000_000);
    assert_eq!(
        e.store
            .read_bytes(r.response_body_path.as_deref().unwrap())
            .unwrap(),
        body
    );
}

#[tokio::test]
async fn same_request_id_with_different_start_time_makes_two_rows() {
    let (e, vm) = (env(), FakeVm::start().await);
    vm.with(|s| s.ignore_clear = true);
    vm.add_request("isolates/1", "a", 100, true, b"one");
    let m = mgr(&e);
    attach(&m, &vm).await;
    vm.with(|s| s.reqs.clear());
    vm.add_request("isolates/1", "a", 200, true, b"two");
    m.poll_now(&vm.uri()).await;
    assert_eq!(
        e.store.find_by_request_id(&vm.canon(), "a").unwrap().len(),
        2
    );
}

#[tokio::test]
async fn settled_request_is_fetched_once_over_three_polls() {
    let (e, vm) = (env(), FakeVm::start().await);
    vm.with(|s| {
        s.return_all = true;
        s.ignore_clear = true;
    });
    vm.add_request("isolates/1", "a", 100, true, b"abc");
    let m = mgr(&e);
    attach(&m, &vm).await;
    m.poll_now(&vm.uri()).await;
    m.poll_now(&vm.uri()).await;
    assert_eq!(vm.fetches("a"), 1);
    assert_eq!(rows(&e, &vm.canon()).len(), 1);
}

#[tokio::test]
async fn in_flight_request_is_refetched_every_poll_then_once_more_on_completion() {
    let (e, vm) = (env(), FakeVm::start().await);
    vm.with(|s| {
        s.return_all = true;
        s.ignore_clear = true;
    });
    vm.add_request("isolates/1", "a", 100, false, b"part");
    let m = mgr(&e);
    attach(&m, &vm).await; // fetch 1
    m.poll_now(&vm.uri()).await;
    m.poll_now(&vm.uri()).await;
    assert_eq!(vm.fetches("a"), 3);
    assert_eq!(row(&e, &vm.canon(), "a").end_time, None);
    vm.complete("a", b"whole");
    m.poll_now(&vm.uri()).await;
    assert_eq!(vm.fetches("a"), 4);
    m.poll_now(&vm.uri()).await;
    assert_eq!(vm.fetches("a"), 4);
    let r = row(&e, &vm.canon(), "a");
    assert_eq!(
        e.store
            .read_bytes(r.response_body_path.as_deref().unwrap())
            .unwrap(),
        b"whole"
    );
}

#[tokio::test]
async fn failed_body_fetch_is_flagged_keeps_the_stored_body_and_is_retried() {
    let (e, vm) = (env(), FakeVm::start().await);
    vm.with(|s| {
        s.return_all = true;
        s.ignore_clear = true;
    });
    vm.add_request("isolates/1", "a", 100, false, b"early");
    let m = mgr(&e);
    attach(&m, &vm).await;
    let before = row(&e, &vm.canon(), "a");
    assert!(before.response_body_path.is_some());

    vm.complete("a", b"final");
    vm.with(|s| s.fail_fetch.insert("a".into()));
    m.poll_now(&vm.uri()).await;
    let mid = row(&e, &vm.canon(), "a");
    assert!(mid.body_unavailable);
    assert_eq!(mid.end_time, Some(160));
    assert_eq!(mid.response_body_path, before.response_body_path);
    assert_eq!(mid.response_body_size, before.response_body_size);
    assert_eq!(
        e.store
            .read_bytes(mid.response_body_path.as_deref().unwrap())
            .unwrap(),
        b"early"
    );

    m.poll_now(&vm.uri()).await;
    assert!(row(&e, &vm.canon(), "a").body_unavailable);
    vm.with(|s| s.fail_fetch.clear());
    m.poll_now(&vm.uri()).await;
    let done = row(&e, &vm.canon(), "a");
    assert!(!done.body_unavailable);
    assert_eq!(
        e.store
            .read_bytes(done.response_body_path.as_deref().unwrap())
            .unwrap(),
        b"final"
    );
}

#[tokio::test]
async fn failed_body_fetch_on_a_new_request_stores_the_row_without_bodies() {
    let (e, vm) = (env(), FakeVm::start().await);
    vm.add_request("isolates/1", "a", 100, true, b"x");
    vm.with(|s| s.fail_fetch.insert("a".into()));
    attach(&mgr(&e), &vm).await;
    let r = row(&e, &vm.canon(), "a");
    assert!(r.body_unavailable);
    assert_eq!(r.status_code, Some(200));
    assert_eq!(r.response_body_path, None);
}

#[tokio::test]
async fn profile_is_cleared_only_when_nothing_is_in_flight_or_pending_retry() {
    let (e, vm) = (env(), FakeVm::start().await);
    vm.with(|s| s.ignore_clear = true);
    vm.add_request("isolates/1", "open", 1, false, b"");
    let m = mgr(&e);
    attach(&m, &vm).await;
    assert_eq!(vm.with(|s| s.cleared), 0);

    vm.complete("open", b"x");
    vm.with(|s| s.fail_fetch.insert("open".into()));
    m.poll_now(&vm.uri()).await;
    assert_eq!(
        vm.with(|s| s.cleared),
        0,
        "a pending body retry blocks the clear"
    );

    vm.with(|s| s.fail_fetch.clear());
    m.poll_now(&vm.uri()).await;
    assert_eq!(vm.with(|s| s.cleared), 1);
}

#[tokio::test]
async fn a_request_that_never_finishes_stops_blocking_the_clear_after_the_timeout() {
    let (e, vm) = (env(), FakeVm::start().await);
    vm.with(|s| s.ignore_clear = true);
    vm.add_request("isolates/1", "hung", 1, false, b"");
    let m = Manager::with_config(
        e.store.clone(),
        Config {
            in_flight_timeout: Duration::from_millis(150),
            ..cfg()
        },
    );
    attach(&m, &vm).await;
    assert_eq!(vm.with(|s| s.cleared), 0);
    tokio::time::sleep(Duration::from_millis(250)).await;
    m.poll_now(&vm.uri()).await;
    assert_eq!(vm.with(|s| s.cleared), 1);
}

#[tokio::test]
async fn incremental_poll_sends_updated_since_and_restarts_when_the_clock_steps_back() {
    let (e, vm) = (env(), FakeVm::start().await);
    vm.add_request("isolates/1", "a", 1, false, b"");
    vm.with(|s| s.ignore_clear = true);
    let m = mgr(&e);
    attach(&m, &vm).await;
    let ts = vm.with(|s| s.profile_since.clone());
    assert_eq!(ts, [None]);
    m.poll_now(&vm.uri()).await;
    let since = vm.with(|s| s.profile_since.clone());
    assert_eq!(since.len(), 2);
    assert!(since[1].is_some());

    vm.with(|s| s.ts_override = Some(-5));
    m.poll_now(&vm.uri()).await;
    let since = vm.with(|s| s.profile_since.clone());
    assert_eq!(
        since.len(),
        4,
        "the step-back triggers a second, unfiltered call"
    );
    assert_eq!(since[3], None);
}

#[tokio::test]
async fn failed_request_with_error_counts_as_finished() {
    let (e, vm) = (env(), FakeVm::start().await);
    vm.add_request("isolates/1", "bad", 10, false, b"");
    vm.with(|s| s.reqs.get_mut("isolates/1").unwrap()[0].error = Some("connection refused".into()));
    attach(&mgr(&e), &vm).await;
    let r = row(&e, &vm.canon(), "bad");
    assert_eq!(r.end_time, Some(60));
    assert_eq!(r.error.as_deref(), Some("connection refused"));
    assert_eq!(vm.with(|s| s.cleared), 1);
}

// ------------------------------------------------------------------------------------------------ resilience

#[tokio::test]
async fn slow_profile_times_out_without_dropping_the_live_session() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = Manager::with_config(
        e.store.clone(),
        Config {
            rpc_timeout: Duration::from_millis(200),
            ..cfg()
        },
    );
    attach(&m, &vm).await;
    vm.with(|s| s.delay_profile = Duration::from_millis(800));
    vm.add_request("isolates/1", "a", 1, true, b"x");
    m.poll_now(&vm.uri()).await;
    assert_eq!(
        e.store.get_session(&vm.canon()).unwrap().unwrap().state,
        "live"
    );
    assert!(rows(&e, &vm.canon()).is_empty());
    vm.with(|s| s.delay_profile = Duration::ZERO);
    m.poll_now(&vm.uri()).await;
    assert_eq!(rows(&e, &vm.canon()).len(), 1);
}

#[tokio::test]
async fn an_isolate_that_fails_does_not_drop_the_session_or_its_siblings() {
    let (e, vm) = (
        env(),
        FakeVm::start_with(vec![flutter_iso("isolates/1"), flutter_iso("isolates/2")]).await,
    );
    vm.with(|s| s.fail_profile_isolates.insert("isolates/1".into()));
    vm.add_request("isolates/1", "lost", 1, true, b"x");
    vm.add_request("isolates/2", "kept", 2, true, b"y");
    attach(&mgr(&e), &vm).await;
    assert_eq!(
        e.store.get_session(&vm.canon()).unwrap().unwrap().state,
        "live"
    );
    let ids: Vec<String> = rows(&e, &vm.canon())
        .into_iter()
        .map(|r| r.request_id)
        .collect();
    assert_eq!(ids, ["kept"]);
}

#[tokio::test]
async fn overlapping_polls_do_not_run_concurrently() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = mgr(&e);
    attach(&m, &vm).await;
    vm.with(|s| s.delay_profile = Duration::from_millis(300));
    let uri = vm.uri();
    tokio::join!(m.poll_now(&uri), m.poll_now(&uri), m.poll_now(&uri));
    assert_eq!(vm.with(|s| s.max_profile_running), 1);
    assert_eq!(vm.calls(GET_PROFILE), 2);
}

#[tokio::test]
async fn socket_close_moves_the_session_to_history_and_keeps_its_requests() {
    let (e, vm) = (env(), FakeVm::start().await);
    vm.add_request("isolates/1", "a", 1, true, b"x");
    attach(&mgr(&e), &vm).await;
    vm.close_connections();
    eventually("history", || {
        e.store.get_session(&vm.canon()).unwrap().unwrap().state == "history"
    })
    .await;
    let rec = e.store.get_session(&vm.canon()).unwrap().unwrap();
    assert_eq!(rec.disconnect_reason.as_deref(), Some("socket closed"));
    assert!(rec.disconnected_at.is_some());
    assert_eq!(rows(&e, &vm.canon()).len(), 1);
}

#[tokio::test]
async fn closing_one_vm_leaves_the_other_live_and_traffic_stays_separate() {
    let (e, a, b) = (env(), FakeVm::start().await, FakeVm::start().await);
    a.add_request("isolates/1", "a", 1, true, b"x");
    b.add_request("isolates/1", "b", 2, true, b"y");
    let m = mgr(&e);
    attach(&m, &a).await;
    attach(&m, &b).await;
    a.close_connections();
    eventually("a history", || {
        e.store.get_session(&a.canon()).unwrap().unwrap().state == "history"
    })
    .await;
    assert_eq!(
        e.store.get_session(&b.canon()).unwrap().unwrap().state,
        "live"
    );
    assert_eq!(rows(&e, &a.canon())[0].request_id, "a");
    assert_eq!(rows(&e, &b.canon())[0].request_id, "b");
}

#[tokio::test]
async fn detach_stops_polling_and_closes_the_socket_without_marking_history() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = Manager::with_config(
        e.store.clone(),
        Config {
            poll_interval: Some(Duration::from_millis(40)),
            ..cfg()
        },
    );
    attach(&m, &vm).await;
    eventually("timer polling", || vm.calls(GET_PROFILE) >= 3).await;
    m.detach(&vm.uri()).await;
    eventually("socket closed", || vm.with(|s| s.connections) == 0).await;
    let n = vm.calls(GET_PROFILE);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(vm.calls(GET_PROFILE), n);
    assert_eq!(
        e.store.get_session(&vm.canon()).unwrap().unwrap().state,
        "live"
    );
    assert!(m.session_info(&vm.uri()).await.is_none());
}

#[tokio::test]
async fn timer_polls_without_manual_calls() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = Manager::with_config(
        e.store.clone(),
        Config {
            poll_interval: Some(Duration::from_millis(40)),
            ..cfg()
        },
    );
    attach(&m, &vm).await;
    vm.add_request("isolates/1", "late", 1, true, b"x");
    eventually("row", || {
        e.store
            .find_by_request_id(&vm.canon(), "late")
            .unwrap()
            .len()
            == 1
    })
    .await;
    m.shutdown().await;
}

// ------------------------------------------------------------------------------------------------ isolates and http availability

#[tokio::test]
async fn poll_enables_logging_on_isolates_that_appeared_after_attach() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = mgr(&e);
    attach(&m, &vm).await;
    vm.with(|s| s.isolates.push(flutter_iso("isolates/2")));
    vm.add_request("isolates/2", "n", 5, true, b"x");
    m.poll_now(&vm.uri()).await;
    assert!(vm.with(|s| s.enabled.contains(&"isolates/2".to_string())));
    assert_eq!(row(&e, &vm.canon(), "n").isolate_id, "isolates/2");
    assert!(
        m.session_info(&vm.uri())
            .await
            .unwrap()
            .isolate_ids
            .contains(&"isolates/2".to_string())
    );
}

#[tokio::test]
async fn isolate_runnable_event_enables_logging_before_any_poll() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = mgr(&e);
    attach(&m, &vm).await;
    vm.with(|s| s.isolates.push(flutter_iso("isolates/7")));
    vm.push_event(json!({"kind": "IsolateRunnable", "isolate": {"id": "isolates/7"}}));
    eventually("logging on isolates/7", || {
        vm.with(|s| s.enabled.contains(&"isolates/7".to_string()))
    })
    .await;
    eventually("isolate tracked", || {
        futures_util::FutureExt::now_or_never(m.session_info(&vm.uri()))
            .flatten()
            .is_some_and(|i| i.isolate_ids.contains(&"isolates/7".to_string()))
    })
    .await;
}

#[tokio::test]
async fn isolate_start_event_for_isolate_without_http_support_changes_nothing() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = mgr(&e);
    attach(&m, &vm).await;
    let mut plain = flutter_iso("isolates/8");
    plain.rpcs.clear();
    vm.with(|s| s.isolates.push(plain));
    vm.push_event(json!({"kind": "IsolateStart", "isolate": {"id": "isolates/8"}}));
    eventually("availability check", || vm.calls("getIsolate") >= 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!vm.with(|s| s.enabled.contains(&"isolates/8".to_string())));
}

#[tokio::test]
async fn service_extension_added_event_enables_logging_without_checking_the_isolate() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = mgr(&e);
    attach(&m, &vm).await;
    let mut late = flutter_iso("isolates/9");
    late.rpcs.clear();
    vm.with(|s| s.isolates.push(late));
    let before = vm.calls("getIsolate");
    vm.push_event(json!({"kind": "ServiceExtensionAdded", "isolate": {"id": "isolates/9"}, "extensionRPC": ENABLE}));
    eventually("logging on isolates/9", || {
        vm.with(|s| s.enabled.contains(&"isolates/9".to_string()))
    })
    .await;
    assert_eq!(vm.calls("getIsolate"), before);
}

#[tokio::test]
async fn service_extension_added_for_another_extension_is_ignored() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = mgr(&e);
    attach(&m, &vm).await;
    vm.push_event(json!({"kind": "ServiceExtensionAdded", "isolate": {"id": "isolates/9"}, "extensionRPC": "ext.flutter.reassemble"}));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!vm.with(|s| s.enabled.contains(&"isolates/9".to_string())));
}

#[tokio::test]
async fn http_profiling_that_becomes_available_after_attach_is_picked_up() {
    let mut iso = flutter_iso("isolates/1");
    iso.rpcs.clear();
    let (e, vm) = (env(), FakeVm::start_with(vec![iso]).await);
    let m = mgr(&e);
    assert_eq!(attach(&m, &vm).await["httpProfileAvailable"], false);
    vm.with(|s| s.isolates[0].rpcs = vec![GET_PROFILE.into(), ENABLE.into()]);
    vm.add_request("isolates/1", "a", 1, true, b"x");
    m.poll_now(&vm.uri()).await;
    assert!(
        e.store
            .get_session(&vm.canon())
            .unwrap()
            .unwrap()
            .http_profile_available
    );
    assert!(m.session_info(&vm.uri()).await.unwrap().logging_enabled);
    assert_eq!(rows(&e, &vm.canon()).len(), 1);
}

#[tokio::test]
async fn collected_isolate_in_poll_is_skipped_quietly() {
    let (e, vm) = (env(), FakeVm::start().await);
    let m = mgr(&e);
    attach(&m, &vm).await;
    // getVM still lists it, but getIsolate answers with a Sentinel once it is collected.
    vm.with(|s| {
        s.isolates.push(flutter_iso("isolates/3"));
        s.collected.insert("isolates/3".into());
    });
    m.poll_now(&vm.uri()).await;
    assert_eq!(
        e.store.get_session(&vm.canon()).unwrap().unwrap().state,
        "live"
    );
    assert!(!vm.with(|s| s.enabled.contains(&"isolates/3".to_string())));
}

// ------------------------------------------------------------------------------------------------ recovery

#[tokio::test]
async fn recover_reattaches_answering_sessions_and_demotes_dead_ones() {
    let (e, vm) = (env(), FakeVm::start().await);
    let (dead_port, _) = dead_endpoint().await;
    let dead = format!("ws://127.0.0.1:{dead_port}/abc=/ws");
    for (uri, name) in [(vm.canon(), "alive"), (dead.clone(), "dead")] {
        e.store
            .upsert_session(&SessionRecord {
                vm_uri: uri,
                state: "live".into(),
                app_name: name.into(),
                isolate_ids: vec![],
                started_at: 1,
                disconnected_at: None,
                disconnect_reason: None,
                http_profile_available: false,
            })
            .unwrap();
    }
    vm.add_request("isolates/1", "a", 1, true, b"x");
    let m = mgr(&e);
    m.recover_live_sessions().await;
    let alive = e.store.get_session(&vm.canon()).unwrap().unwrap();
    assert_eq!(
        (alive.state.as_str(), alive.app_name.as_str()),
        ("live", "merx")
    );
    assert_eq!(rows(&e, &vm.canon()).len(), 1);
    let gone = e.store.get_session(&dead).unwrap().unwrap();
    assert_eq!(gone.state, "history");
    assert_eq!(gone.disconnect_reason.as_deref(), Some("process_restart"));
    assert!(m.session_info(&vm.canon()).await.is_some());
}

#[tokio::test]
async fn recover_leaves_history_sessions_alone() {
    let e = env();
    e.store
        .upsert_session(&SessionRecord {
            vm_uri: "ws://127.0.0.1:1/x=/ws".into(),
            state: "history".into(),
            app_name: "old".into(),
            isolate_ids: vec![],
            started_at: 1,
            disconnected_at: Some(2),
            disconnect_reason: Some("socket closed".into()),
            http_profile_available: true,
        })
        .unwrap();
    mgr(&e).recover_live_sessions().await;
    let r = e
        .store
        .get_session("ws://127.0.0.1:1/x=/ws")
        .unwrap()
        .unwrap();
    assert_eq!(r.disconnect_reason.as_deref(), Some("socket closed"));
}

// ------------------------------------------------------------------------------------------------ discovery

fn disc_cfg(dtd: &str) -> Config {
    let env: HashMap<String, String> = [
        ("DTD_URI".to_string(), dtd.to_string()),
        ("HOME".to_string(), "/nonexistent-dnm-home".to_string()),
    ]
    .into();
    Config {
        poll_interval: None,
        discovery: DiscoveryConfig {
            env: Some(env),
            devtools_host: "127.0.0.1".into(),
            devtools_ports: vec![],
            tick: Duration::from_millis(40),
        },
        ..cfg()
    }
}

#[tokio::test]
async fn discovery_connects_to_the_dtd_and_attaches_the_vms_it_lists() {
    let (e, vm) = (env(), FakeVm::start().await);
    let dtd = FakeDtd::start(vec![vm.uri()]).await;
    let m = Arc::new(Manager::with_config(e.store.clone(), disc_cfg(&dtd.ws())));
    m.start_discovery();
    eventually("auto attach", || {
        e.store
            .get_session(&vm.canon())
            .ok()
            .flatten()
            .is_some_and(|s| s.state == "live")
    })
    .await;
    assert_eq!(
        e.store.get_session(&vm.canon()).unwrap().unwrap().app_name,
        "merx"
    );
    m.shutdown().await;
}

#[tokio::test]
async fn discovery_picks_up_a_vm_the_dtd_lists_later() {
    let (e, vm) = (env(), FakeVm::start().await);
    let dtd = FakeDtd::start(vec![]).await;
    let m = Arc::new(Manager::with_config(e.store.clone(), disc_cfg(&dtd.ws())));
    m.start_discovery();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(e.store.get_session(&vm.canon()).unwrap().is_none());
    dtd.vm_uris.lock().unwrap().push(vm.uri());
    eventually("auto attach", || {
        e.store.get_session(&vm.canon()).ok().flatten().is_some()
    })
    .await;
    m.shutdown().await;
}

#[tokio::test]
async fn a_dead_dtd_is_not_retried_every_tick() {
    let e = env();
    let (port, attempts) = dead_endpoint().await;
    let m = Arc::new(Manager::with_config(
        e.store.clone(),
        disc_cfg(&format!("ws://127.0.0.1:{port}/dtd=")),
    ));
    m.start_discovery();
    tokio::time::sleep(Duration::from_millis(900)).await; // ~20 ticks
    let n = *attempts.lock().unwrap();
    assert!(
        (1..=2).contains(&n),
        "expected the first try and at most one backed-off retry, got {n}"
    );
    m.shutdown().await;
}

#[tokio::test]
async fn a_dead_vm_listed_by_the_dtd_is_not_retried_every_tick() {
    let e = env();
    let (port, attempts) = dead_endpoint().await;
    let dtd = FakeDtd::start(vec![format!("http://127.0.0.1:{port}/abc=/")]).await;
    let m = Arc::new(Manager::with_config(e.store.clone(), disc_cfg(&dtd.ws())));
    m.start_discovery();
    tokio::time::sleep(Duration::from_millis(900)).await;
    let n = *attempts.lock().unwrap();
    assert!(
        (1..=2).contains(&n),
        "expected the first try and at most one backed-off retry, got {n}"
    );
    m.shutdown().await;
}
