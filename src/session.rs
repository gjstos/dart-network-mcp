use crate::store::{RequestRow, Store};
use crate::vm::VmClient;
use serde::de::{Deserializer, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now_us() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as i64
}

pub fn canonical_vm_uri(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let (scheme, rest) = raw.split_once("://").ok_or("unsupported vm uri")?;
    let scheme = match scheme {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        s => return Err(format!("unsupported vm uri scheme: {s}")),
    };
    let rest = rest.split('#').next().unwrap();
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let mut segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.last() != Some(&"ws") {
        segs.push("ws");
    }
    Ok(format!("{scheme}://{host}/{}", segs.join("/")))
}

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
#[derive(Deserialize)]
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
pub struct ProfReq {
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

// The VM sends bodies as JSON int arrays; read them straight into bytes, never a Value tree.
fn opt_bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
    struct Seq;
    impl<'de> Visitor<'de> for Seq {
        type Value = Vec<u8>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("byte array") }
        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Vec<u8>, A::Error> {
            let mut out = Vec::with_capacity(a.size_hint().unwrap_or(0).min(1 << 24));
            while let Some(b) = a.next_element::<u8>()? { out.push(b); }
            Ok(out)
        }
    }
    struct Opt;
    impl<'de> Visitor<'de> for Opt {
        type Value = Option<Vec<u8>>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("optional byte array") }
        fn visit_none<E>(self) -> Result<Self::Value, E> { Ok(None) }
        fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(None) }
        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> { d.deserialize_seq(Seq).map(Some) }
    }
    d.deserialize_option(Opt)
}

fn headers(v: Option<&Map<String, Value>>) -> Value {
    let mut out = Map::new();
    if let Some(m) = v {
        for (k, val) in m {
            out.insert(k.clone(), Value::String(match val {
                Value::Array(a) => format!("[{}]", a.iter().map(|x| x.as_str().map(String::from).unwrap_or(x.to_string())).collect::<Vec<_>>().join(", ")),
                Value::String(s) => s.clone(),
                o => o.to_string(),
            }));
        }
    }
    Value::Object(out)
}

fn completed_at(r: &ProfReq) -> Option<i64> {
    if let Some(e) = r.response.as_ref().and_then(|x| x.end) {
        return Some(e);
    }
    let failed = r.request.as_ref().is_some_and(|x| x.error.is_some()) || r.response.as_ref().is_some_and(|x| x.error.is_some());
    if failed { r.end } else { None }
}

pub async fn attach(store: Arc<Store>, raw: &str) -> Result<String, String> {
    let vm_uri = canonical_vm_uri(raw)?;
    let client = VmClient::connect(&vm_uri).await?;
    let vm: VmInfo = client.call("getVM", json!({})).await?;
    let isolates: Vec<String> = vm.isolates.iter().map(|i| i.id.clone()).collect();
    let root_name = vm.isolates.first().and_then(|i| i.name.clone()).unwrap_or_else(|| "main".into());
    let mut app = root_name.clone();
    let mut available = false;
    let mut enabled: Vec<String> = vec![];
    for id in &isolates {
        let iso: IsolateInfo = client.call("getIsolate", json!({"isolateId": id})).await?;
        if app == root_name {
            if let Some(rest) = iso.root_lib.as_ref().and_then(|r| r.uri.as_deref()).and_then(|u| u.strip_prefix("package:")) {
                if let Some((pkg, _)) = rest.split_once('/') { app = pkg.to_string(); }
            }
        }
        if iso.extension_rpcs.iter().any(|x| x == "ext.dart.io.getHttpProfile") {
            available = true;
            let _: Value = client.call("ext.dart.io.httpEnableTimelineLogging", json!({"isolateId": id, "enabled": true})).await?;
            enabled.push(id.clone());
        }
    }
    let _: Result<Value, _> = client.call("streamListen", json!({"streamId": "Isolate"})).await;
    store.upsert_session(&vm_uri, "live", &app, &isolates, now_us(), available).map_err(|e| e.to_string())?;
    let uri = vm_uri.clone();
    tokio::spawn(poll_loop(store, client, uri, enabled));
    Ok(vm_uri)
}

async fn poll_loop(store: Arc<Store>, client: Arc<VmClient>, vm_uri: String, enabled: Vec<String>) {
    let mut last: HashMap<String, i64> = HashMap::new();
    let mut in_flight: HashMap<String, HashMap<String, Instant>> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = client.closed_notify.notified() => {}
        }
        if client.closed.load(Ordering::SeqCst) {
            store.mark_history(&vm_uri, "socket closed", now_us());
            return;
        }
        for iso in &enabled {
            if let Err(e) = poll_isolate(&store, &client, &vm_uri, iso, &mut last, &mut in_flight).await {
                if e == "connection closed" {
                    store.mark_history(&vm_uri, "socket closed", now_us());
                    return;
                }
            }
        }
    }
}

async fn poll_isolate(
    store: &Arc<Store>, client: &Arc<VmClient>, vm_uri: &str, iso: &str,
    last: &mut HashMap<String, i64>, in_flight: &mut HashMap<String, HashMap<String, Instant>>,
) -> Result<(), String> {
    let since = last.get(iso).copied();
    let mut params = json!({"isolateId": iso});
    if let Some(s) = since { params["updatedSince"] = json!(s); }
    let mut profile: Profile = client.call("ext.dart.io.getHttpProfile", params).await?;
    if since.is_some_and(|s| profile.timestamp < s) {
        profile = client.call("ext.dart.io.getHttpProfile", json!({"isolateId": iso})).await?;
    }
    let flight = in_flight.entry(iso.to_string()).or_default();
    let mut retry = false;
    for r in &profile.requests {
        if completed_at(r).is_none() {
            flight.entry(r.id.clone()).or_insert_with(Instant::now);
        } else {
            flight.remove(&r.id);
            if store.is_settled(vm_uri, &r.id, r.start) { continue; }
        }
        match persist(store, client, vm_uri, iso, r).await {
            Ok(true) => {}
            _ => retry = true,
        }
    }
    if !retry { last.insert(iso.to_string(), profile.timestamp); }
    flight.retain(|_, t| t.elapsed() < Duration::from_secs(600));
    if !retry && flight.is_empty() {
        let _: Result<Value, _> = client.call("ext.dart.io.clearHttpProfile", json!({"isolateId": iso})).await;
    }
    Ok(())
}

async fn persist(store: &Arc<Store>, client: &Arc<VmClient>, vm_uri: &str, iso: &str, r: &ProfReq) -> Result<bool, String> {
    let full: Result<ProfReq, String> = client.call("ext.dart.io.getHttpProfileRequest", json!({"isolateId": iso, "id": r.id})).await;
    let (unavailable, mut full) = match full { Ok(f) => (false, Some(f)), Err(_) => (true, None) };
    let (request_body, response_body) = match full.as_mut() {
        Some(f) => (f.request_body.take(), f.response_body.take()),
        None => (None, None),
    };
    let req = full.as_ref().and_then(|f| f.request.as_ref()).or(r.request.as_ref());
    let resp = r.response.as_ref().or(full.as_ref().and_then(|f| f.response.as_ref()));
    let row = RequestRow {
        vm_uri: vm_uri.into(), request_id: r.id.clone(), isolate_id: iso.into(),
        method: r.method.clone(), uri: r.uri.clone(),
        start_time: r.start, end_time: completed_at(r),
        status_code: resp.and_then(|x| x.status), reason_phrase: resp.and_then(|x| x.reason.clone()),
        request_headers: headers(req.and_then(|x| x.headers.as_ref())), response_headers: headers(resp.and_then(|x| x.headers.as_ref())),
        request_body, response_body,
        body_unavailable: unavailable,
        error: resp.and_then(|x| x.error.clone()).or(req.and_then(|x| x.error.clone())),
    };
    let st = store.clone();
    tokio::task::spawn_blocking(move || st.write_request(&row)).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
    Ok(!unavailable)
}
