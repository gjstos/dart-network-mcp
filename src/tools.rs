//! The MCP tools: 11 identical to Dart (names, schemas, descriptions and results) plus `update_mcp`.
use crate::core::{Core, tool_error};
use crate::curl::build_curl;
use crate::devtools::DevToolsWriter;
use crate::har::{ExportableRequest, HarWriter, b64, dart_utf8_decode};
use crate::store::{RequestFilter, RequestRecord, SessionRecord, Store, StoreError};
use crate::upgrade::Progress;
use serde_json::{Map, Value, json};
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TOOL_RESPONSE_CHAR_BUDGET: i64 = 100_000;
const MAX_CURL_BATCH: usize = 50;
const BODY_CHUNK_BYTES: usize = 30_000;
const EXPORT_MAX_AGE_MICROS: i64 = 24 * 3600 * 1_000_000;
const EXPORT_PREFIX: &str = "dart_network_mcp_";
/// Below the 60 s some clients allow for one call.
const UPDATE_WAIT: Duration = Duration::from_secs(45);
const VERSION: &str = "0.1.0";

type R = Result<Value, Value>;

/// `tools/list` result body: `{"tools": [...]}`.
pub fn tool_list() -> Value {
    let t = |name: &str, description: &str, properties: Value, required: &[&str]| {
        let mut schema = json!({"type": "object", "properties": properties});
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        json!({"name": name, "description": description, "inputSchema": schema})
    };
    json!({"tools": [
        t("list_sessions", "List VM sessions",
          json!({"state": {"type": "string", "enum": ["live", "history", "all"]}}), &[]),
        t("get_session", "Get one VM session", json!({"vmUri": {"type": "string"}}), &["vmUri"]),
        t("attach_vm", "Attach to a VM by URI", json!({"uri": {"type": "string"}}), &["uri"]),
        t("list_requests",
          "List calls with method, URI, status, duration and bodies. Headers stay on get_request. Paged: limit defaults to 50 (max 200); the result carries total and nextOffset, so pass nextOffset as offset until it is null.",
          json!({
              "vmUri": {"type": "string"}, "includeHistory": {"type": "boolean"},
              "limit": {"type": "integer"}, "offset": {"type": "integer"},
              "method": {"type": "string"}, "status": {"type": "integer"},
              "urlContains": {"type": "string"},
          }), &["vmUri"]),
        t("get_request",
          "Get one HTTP profile request. A body over 100000 bytes comes in 30000-byte base64 chunks (responseBodyChunk, responseBodyNextOffset); pass responseBodyOffset / requestBodyOffset to read the next one.",
          json!({
              "vmUri": {"type": "string"}, "requestId": {"type": "string"},
              "startTime": {"type": "integer"}, "includeHistory": {"type": "boolean"},
              "requestBodyOffset": {"type": "integer"}, "responseBodyOffset": {"type": "integer"},
          }), &["vmUri", "requestId"]),
        t("get_curl",
          "Get curl commands for a list of requests, in Chrome \"Copy as cURL (bash)\" style: full headers and body by default. Pass many requests in one call (max 50). Flags simplify the output: includeBody=false, includeHeaders=false, dropNoiseHeaders=true (drops content-length, host, user-agent, accept-*, sec-*), multiline=false. A request body too large to inline is left out and the item carries bodyOmitted=true.",
          json!({
              "vmUri": {"type": "string"},
              "requests": {"type": "array", "items": {
                  "type": "object",
                  "properties": {"requestId": {"type": "string"}, "startTime": {"type": "integer"}},
                  "required": ["requestId"],
              }},
              "includeHistory": {"type": "boolean"}, "includeBody": {"type": "boolean"},
              "includeHeaders": {"type": "boolean"}, "dropNoiseHeaders": {"type": "boolean"},
              "multiline": {"type": "boolean"},
          }), &["vmUri", "requests"]),
        t("export_har", "Export session traffic as HAR",
          json!({"vmUri": {"type": "string"}, "includeHistory": {"type": "boolean"}}), &["vmUri"]),
        t("export_devtools_json", "Export session traffic as DevTools JSON",
          json!({"vmUri": {"type": "string"}, "includeHistory": {"type": "boolean"}}), &["vmUri"]),
        t("delete_session", "Delete a session and its stored requests",
          json!({"vmUri": {"type": "string"}}), &["vmUri"]),
        t("get_retention", "Return the session retention period in days", json!({}), &[]),
        t("set_retention", "Set the session retention period in days and sweep expired history",
          json!({"days": {"type": "integer"}}), &["days"]),
        t("update_mcp",
          "Update this MCP server to the newest version: pulls its clone, builds and restarts it. It downloads and runs new code, so ask the user first and call it only after they agree. A long build returns status \"updating\": call again to follow it. After \"updated\" the connection keeps working.",
          json!({"userApproved": {"type": "boolean", "description": "true only if the user agreed to this update"}}),
          &["userApproved"]),
    ]})
}

/// `tools/call`: returns the MCP result (`{"content":[{"type":"text","text":"<json>"}], ...}`).
pub async fn call_tool(core: &Core, name: &str, args: &Value) -> Value {
    let out = match dispatch(core, name, args).await {
        Ok(v) | Err(v) => v,
    };
    tool_result(out)
}

/// Mirrors Dart `_toolResult`: `isError` only when the payload has a top-level `error`.
fn tool_result(map: Value) -> Value {
    let is_error = map.get("error").is_some();
    let text = serde_json::to_string(&map).unwrap_or_default();
    let mut r = json!({"content": [{"type": "text", "text": text}], "meta": null});
    if is_error {
        r["isError"] = json!(true);
    }
    r
}

fn invalid(msg: &str) -> Value {
    tool_error("invalid_params", msg, json!({}))
}

fn store_err(e: StoreError) -> Value {
    match &e {
        StoreError::Db(m) if m.contains("database is locked") => {
            tool_error("sqlite_busy", "Database is busy", json!({}))
        }
        _ => tool_error("internal_error", &e.to_string(), json!({})),
    }
}

fn st<T>(r: crate::store::Result<T>) -> Result<T, Value> {
    r.map_err(store_err)
}

fn arg<'a>(args: &'a Value, key: &str) -> Option<&'a Value> {
    args.get(key)
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    arg(args, key).and_then(Value::as_str)
}

fn arg_i64(args: &Value, key: &str) -> Option<i64> {
    arg(args, key).and_then(Value::as_i64)
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, Value> {
    match arg(args, key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s),
        _ => Err(invalid(&format!("{key} is required"))),
    }
}

async fn dispatch(core: &Core, name: &str, args: &Value) -> R {
    match name {
        "update_mcp" => {
            if arg(args, "userApproved") != Some(&Value::Bool(true)) {
                return Err(invalid(
                    "ask the user first, then pass userApproved=true if they agree",
                ));
            }
            match core.updates.update(UPDATE_WAIT).await {
                Ok(p) => Ok(json!({"status": match p {
                    Progress::UpToDate => "up_to_date",
                    Progress::Running => "updating",
                    Progress::Updated => "updated",
                }})),
                Err(e) => Err(tool_error("update_failed", &e, json!({}))),
            }
        }
        "list_sessions" => {
            let state = match arg(args, "state") {
                None | Some(Value::Null) => "live",
                Some(Value::String(s)) => s,
                Some(_) => return Err(invalid("state must be a string")),
            };
            if !matches!(state, "live" | "history" | "all") {
                return Err(invalid("state must be live, history, or all"));
            }
            list_sessions(core, state)
        }
        "get_session" => get_session(core, required_str(args, "vmUri")?),
        "attach_vm" => attach_vm(core, required_str(args, "uri")?).await,
        "list_requests" => list_requests(core, args),
        "get_request" => {
            required_str(args, "vmUri")?;
            required_str(args, "requestId")?;
            get_request(core, args)
        }
        "get_curl" => get_curl(core, args),
        "export_har" => {
            export(
                core,
                required_str(args, "vmUri")?,
                arg(args, "includeHistory") == Some(&json!(true)),
                "har",
            )
            .await
        }
        "export_devtools_json" => {
            export(
                core,
                required_str(args, "vmUri")?,
                arg(args, "includeHistory") == Some(&json!(true)),
                "json",
            )
            .await
        }
        "delete_session" => delete_session(core, required_str(args, "vmUri")?).await,
        "get_retention" => Ok(json!({"retentionDays": st(core.store.retention_days())?})),
        "set_retention" => match arg(args, "days").and_then(Value::as_i64) {
            None => Err(invalid("days must be an integer")),
            Some(d) => set_retention(core, d),
        },
        other => Err(tool_error(
            "unknown_tool",
            &format!("Unknown tool: {other}"),
            json!({}),
        )),
    }
}

// ---------- vm uri ----------

/// Port of Dart `canonicalizeVmUri`: http(s) becomes ws(s), path always ends in `/ws`, fragment dropped.
fn canonicalize_vm_uri(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.trim().split_once("://")?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        _ => return None,
    };
    let rest = rest.split('#').next().unwrap_or("");
    let (rest, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let authority = match authority.rsplit_once('@') {
        Some((user, host)) => format!("{user}@{}", host.to_ascii_lowercase()),
        None => authority.to_ascii_lowercase(),
    };
    let mut segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.last() != Some(&"ws") {
        segs.push("ws");
    }
    let q = query.map(|q| format!("?{q}")).unwrap_or_default();
    Some(format!("{scheme}://{authority}/{}{q}", segs.join("/")))
}

fn canonical_key(raw: &str) -> Result<String, Value> {
    canonicalize_vm_uri(raw)
        .ok_or_else(|| tool_error("vm_not_found", "Session not found", json!({"vmUri": raw})))
}

/// Host of the authority, the way a WHATWG parser reads it (`\` ends it, userinfo is dropped).
fn uri_host(raw: &str) -> Option<String> {
    let (_, rest) = raw.trim().split_once("://")?;
    let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(inner) = hostport.strip_prefix('[') {
        inner.split_once(']')?.0
    } else {
        hostport.split(':').next().unwrap_or("")
    };
    Some(host.to_ascii_lowercase())
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

async fn attach_vm(core: &Core, uri: &str) -> R {
    let remote_ok = std::env::var("DART_NETWORK_MCP_ALLOW_REMOTE").as_deref() == Ok("1");
    if !remote_ok
        && let Some(host) = uri_host(uri)
        && !is_loopback_host(&host)
    {
        return Err(tool_error(
            "host_not_allowed",
            "attach_vm only accepts loopback hosts (127.0.0.1, localhost, ::1); set DART_NETWORK_MCP_ALLOW_REMOTE=1 to allow others",
            json!({"vmUri": uri}),
        ));
    }
    Ok(core.manager.attach_vm(uri).await)
}

// ---------- sessions ----------

fn session_summary(s: &SessionRecord) -> Value {
    json!({"vmUri": s.vm_uri, "state": s.state, "appName": s.app_name, "httpProfileAvailable": s.http_profile_available})
}

fn list_sessions(core: &Core, state: &str) -> R {
    let sessions = st(core.store.list_sessions(state))?;
    let mut result = json!({"sessions": sessions.iter().map(session_summary).collect::<Vec<_>>()});
    if state == "live" && sessions.is_empty() {
        let mut history = st(core.store.list_sessions("history"))?;
        if !history.is_empty() {
            history.sort_by_key(|s| std::cmp::Reverse(s.disconnected_at.unwrap_or(0)));
            let uris: Vec<&str> = history.iter().take(5).map(|s| s.vm_uri.as_str()).collect();
            result["historyHint"] = json!({"vmUris": uris});
        }
    }
    Ok(result)
}

fn get_session(core: &Core, raw: &str) -> R {
    let key = canonical_key(raw)?;
    match st(core.store.get_session(&key))? {
        None => Err(tool_error(
            "vm_not_found",
            "Session not found",
            json!({"vmUri": key}),
        )),
        Some(s) => Ok(json!({
            "vmUri": s.vm_uri, "appName": s.app_name, "isolates": s.isolate_ids, "state": s.state,
            "disconnectReason": s.disconnect_reason, "httpProfileAvailable": s.http_profile_available,
        })),
    }
}

async fn delete_session(core: &Core, raw: &str) -> R {
    let vm_uri = canonical_key(raw)?;
    let Some(session) = st(core.store.get_session(&vm_uri))? else {
        return Err(tool_error(
            "vm_not_found",
            "Session not found",
            json!({"vmUri": vm_uri}),
        ));
    };
    core.manager.detach(&vm_uri).await;
    st(core.store.delete_session(&vm_uri))?;
    st(core.store.delete_session_files(&vm_uri))?;
    core.store.delete_export_files(&vm_uri);
    Ok(json!({"vmUri": vm_uri, "state": session.state, "deleted": true}))
}

fn set_retention(core: &Core, days: i64) -> R {
    if days < 1 {
        return Err(invalid("days must be an integer >= 1"));
    }
    st(core.store.set_retention_days(days))?;
    sweep_retention(core);
    Ok(json!({"retentionDays": st(core.store.retention_days())?}))
}

// ---------- retention ----------

fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as i64)
}

/// Dart `sweepRetention`: deletes history sessions past retention and stale tool exports.
pub fn sweep_retention(core: &Core) {
    sweep_retention_at(core, now_micros());
}

/// Same with an injected clock; returns how many sessions were removed (0 on a store error).
pub fn sweep_retention_at(core: &Core, now_micros: i64) -> usize {
    let Ok(uris) = core.store.history_vm_uris_past_retention(now_micros) else {
        return 0;
    };
    for vm_uri in &uris {
        if core.store.delete_session(vm_uri).is_err() {
            return 0;
        }
        let _ = core.store.delete_session_files(vm_uri);
        core.store.delete_export_files(vm_uri);
    }
    sweep_old_exports(&core.data_dir, now_micros);
    uris.len()
}

/// Exports are the one plaintext copy on disk, so they do not linger; user-named files are never touched.
fn sweep_old_exports(data_dir: &Path, now_micros: i64) {
    let Ok(rd) = fs::read_dir(data_dir.join("exports")) else {
        return;
    };
    let cutoff = now_micros - EXPORT_MAX_AGE_MICROS;
    for entry in rd.flatten() {
        // file_type does not follow symlinks, so a link is never treated as a file.
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(EXPORT_PREFIX)
        {
            continue;
        }
        let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        let mtime_us = match mtime.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_micros() as i64,
            Err(e) => -(e.duration().as_micros() as i64),
        };
        if mtime_us <= cutoff {
            let _ = fs::remove_file(entry.path());
        }
    }
}

// ---------- traffic ----------

fn traffic_guard(core: &Core, vm_uri: &str, include_history: bool) -> Result<SessionRecord, Value> {
    let Some(session) = st(core.store.get_session(vm_uri))? else {
        return Err(tool_error(
            "vm_not_found",
            "Session not found",
            json!({"vmUri": vm_uri}),
        ));
    };
    if session.state == "history" && !include_history {
        return Err(tool_error(
            "history_requires_flag",
            "includeHistory is required for history sessions",
            json!({"vmUri": vm_uri}),
        ));
    }
    if !session.http_profile_available {
        return Err(tool_error(
            "http_profile_unavailable",
            "HTTP profiling is not available for this session",
            json!({"vmUri": vm_uri}),
        ));
    }
    Ok(session)
}

fn clamp_limit(limit: Option<i64>) -> i64 {
    limit.unwrap_or(50).clamp(1, 200)
}

fn request_list_item(r: &RequestRecord) -> Value {
    let mut o = Map::new();
    o.insert("requestId".into(), json!(r.request_id));
    o.insert("startTime".into(), json!(r.start_time));
    o.insert("method".into(), json!(r.method));
    o.insert("uri".into(), json!(r.uri));
    o.insert("statusCode".into(), json!(r.status_code));
    if let Some(end) = r.end_time {
        o.insert("durationMs".into(), json!((end - r.start_time) / 1000));
    }
    o.insert("requestBodySize".into(), json!(r.request_body_size));
    o.insert("responseBodySize".into(), json!(r.response_body_size));
    o.insert("bodyUnavailable".into(), json!(r.body_unavailable));
    if let Some(e) = &r.error {
        o.insert("error".into(), json!(e));
    }
    Value::Object(o)
}

fn list_requests(core: &Core, args: &Value) -> R {
    let key = canonical_key(required_str(args, "vmUri")?)?;
    let record = traffic_guard(
        core,
        &key,
        arg(args, "includeHistory") == Some(&json!(true)),
    )?;
    let limit = clamp_limit(arg_i64(args, "limit"));
    let offset = arg_i64(args, "offset").unwrap_or(0);
    let filter = RequestFilter {
        method: arg_str(args, "method").map(String::from),
        status: arg_i64(args, "status"),
        url_contains: arg_str(args, "urlContains").map(String::from),
    };
    let requests = st(core.store.list_requests(&key, &filter, limit, offset))?;
    let items: Vec<Value> = requests.iter().map(request_list_item).collect();
    let total = st(core.store.count_requests(&key, &filter))?;
    let next = offset + items.len() as i64;
    Ok(json!({
        "vmUri": key, "state": record.state, "total": total, "limit": limit, "offset": offset,
        "nextOffset": if !items.is_empty() && next < total { json!(next) } else { Value::Null },
        "requests": items,
    }))
}

fn find_row(
    core: &Core,
    vm_uri: &str,
    request_id: &str,
    start_time: Option<i64>,
) -> Result<RequestRecord, Value> {
    let not_found = || {
        tool_error(
            "request_not_found",
            "Request not found",
            json!({"vmUri": vm_uri}),
        )
    };
    let mut rows = st(core.store.find_by_request_id(vm_uri, request_id))?;
    if rows.is_empty() {
        return Err(not_found());
    }
    match start_time {
        None if rows.len() > 1 => Err(tool_error(
            "ambiguous_request",
            "Multiple requests share this id",
            json!({"vmUri": vm_uri, "startTimes": rows.iter().map(|r| r.start_time).collect::<Vec<_>>()}),
        )),
        None => Ok(rows.remove(0)),
        Some(t) => rows
            .into_iter()
            .find(|r| r.start_time == t)
            .ok_or_else(not_found),
    }
}

fn read_body(core: &Core, path: &Option<String>) -> Option<Vec<u8>> {
    path.as_deref().and_then(|p| core.store.read_bytes(p))
}

fn utf16_len(s: &str) -> i64 {
    s.encode_utf16().count() as i64
}

fn chunk_fields(prefix: &str, bytes: Option<&[u8]>, offset: i64) -> Vec<(String, Value)> {
    let Some(bytes) = bytes else { return vec![] };
    let len = bytes.len() as i64;
    let start = offset.clamp(0, len);
    let end = (start + BODY_CHUNK_BYTES as i64).clamp(0, len);
    vec![
        (
            format!("{prefix}BodyChunk"),
            json!(b64(&bytes[start as usize..end as usize])),
        ),
        (format!("{prefix}BodyChunkEncoding"), json!("base64")),
        (format!("{prefix}BodyOffset"), json!(offset)),
        (
            format!("{prefix}BodyNextOffset"),
            if end < len { json!(end) } else { Value::Null },
        ),
    ]
}

fn body_fields(prefix: &str, bytes: Option<&[u8]>) -> Vec<(String, Value)> {
    let Some(bytes) = bytes else { return vec![] };
    let Some(text) = dart_utf8_decode(bytes) else {
        return vec![
            (format!("{prefix}Body"), json!(b64(bytes))),
            (format!("{prefix}BodyEncoding"), json!("base64")),
        ];
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(v) => vec![
            (format!("{prefix}Body"), v),
            (format!("{prefix}BodyEncoding"), json!("json")),
        ],
        Err(_) => vec![
            (format!("{prefix}Body"), json!(text)),
            (format!("{prefix}BodyEncoding"), json!("utf8")),
        ],
    }
}

fn get_request(core: &Core, args: &Value) -> R {
    let key = canonical_key(required_str(args, "vmUri")?)?;
    let request_id = required_str(args, "requestId")?;
    let record = traffic_guard(
        core,
        &key,
        arg(args, "includeHistory") == Some(&json!(true)),
    )?;
    let row = find_row(core, &key, request_id, arg_i64(args, "startTime"))?;
    let req_off = arg_i64(args, "requestBodyOffset").unwrap_or(0);
    let res_off = arg_i64(args, "responseBodyOffset").unwrap_or(0);

    let headers = core.store.read_headers(&row.headers_path);
    let mut d = Map::new();
    d.insert("requestId".into(), json!(row.request_id));
    d.insert("isolateId".into(), json!(row.isolate_id));
    d.insert("method".into(), json!(row.method));
    d.insert("uri".into(), json!(row.uri));
    d.insert("startTime".into(), json!(row.start_time));
    if let Some(e) = row.end_time {
        d.insert("endTime".into(), json!(e));
    }
    d.insert("statusCode".into(), json!(row.status_code));
    d.insert("reasonPhrase".into(), json!(row.reason_phrase));
    d.insert(
        "requestHeaders".into(),
        crate::store::headers_json(&headers.request_headers),
    );
    d.insert(
        "responseHeaders".into(),
        crate::store::headers_json(&headers.response_headers),
    );
    d.insert("requestBodySize".into(), json!(row.request_body_size));
    d.insert("responseBodySize".into(), json!(row.response_body_size));
    d.insert("bodyUnavailable".into(), json!(row.body_unavailable));
    if let Some(e) = &row.error {
        d.insert("error".into(), json!(e));
    }
    let res_bytes = read_body(core, &row.response_body_path);
    let req_bytes = read_body(core, &row.request_body_path);
    let res_fields = if row.response_body_size > TOOL_RESPONSE_CHAR_BUDGET {
        chunk_fields("response", res_bytes.as_deref(), res_off)
    } else {
        body_fields("response", res_bytes.as_deref())
    };
    d.extend(res_fields);
    let req_fields = if row.request_body_size > TOOL_RESPONSE_CHAR_BUDGET {
        chunk_fields("request", req_bytes.as_deref(), req_off)
    } else {
        body_fields("request", req_bytes.as_deref())
    };
    d.extend(req_fields);

    Ok(fit_get_request_envelope(
        &key,
        &record.state,
        d,
        res_bytes.as_deref(),
        req_bytes.as_deref(),
        res_off,
        req_off,
    ))
}

/// Drops the heaviest part until the envelope fits the budget: response body, request body, then headers.
fn fit_get_request_envelope(
    vm_uri: &str,
    state: &str,
    request: Map<String, Value>,
    res_bytes: Option<&[u8]>,
    req_bytes: Option<&[u8]>,
    res_off: i64,
    req_off: i64,
) -> Value {
    let mut envelope = json!({"vmUri": vm_uri, "state": state, "request": request});
    loop {
        let size = utf16_len(&serde_json::to_string(&envelope).unwrap_or_default());
        if size <= TOOL_RESPONSE_CHAR_BUDGET {
            break;
        }
        let req = envelope["request"]
            .as_object_mut()
            .expect("request is an object");
        if req.contains_key("responseBody") {
            req.shift_remove("responseBody");
            req.shift_remove("responseBodyEncoding");
            req.extend(chunk_fields("response", res_bytes, res_off));
        } else if req.contains_key("requestBody") {
            req.shift_remove("requestBody");
            req.shift_remove("requestBodyEncoding");
            req.extend(chunk_fields("request", req_bytes, req_off));
        } else if req.contains_key("requestHeaders") || req.contains_key("responseHeaders") {
            req.shift_remove("requestHeaders");
            req.shift_remove("responseHeaders");
        } else {
            break;
        }
    }
    envelope
}

fn exportable_from_row(
    core: &Core,
    row: &RequestRecord,
    read_request_body: bool,
    read_response_body: bool,
) -> ExportableRequest {
    let headers = core.store.read_headers(&row.headers_path);
    ExportableRequest {
        vm_uri: row.vm_uri.clone(),
        request_id: row.request_id.clone(),
        isolate_id: row.isolate_id.clone(),
        method: row.method.clone(),
        uri: row.uri.clone(),
        start_time: row.start_time,
        end_time: row.end_time,
        status_code: row.status_code,
        reason_phrase: row.reason_phrase.clone(),
        request_headers: headers.request_headers,
        response_headers: headers.response_headers,
        request_body: if read_request_body {
            read_body(core, &row.request_body_path)
        } else {
            None
        },
        response_body: if read_response_body {
            read_body(core, &row.response_body_path)
        } else {
            None
        },
        request_body_size: row.request_body_size,
        response_body_size: row.response_body_size,
        body_unavailable: row.body_unavailable,
        error: row.error.clone(),
    }
}

fn get_curl(core: &Core, args: &Value) -> R {
    let raw_uri = required_str(args, "vmUri")?;
    let mut items: Vec<(String, Option<i64>)> = vec![];
    if let Some(Value::Array(list)) = arg(args, "requests") {
        for item in list {
            let id = item
                .as_object()
                .and_then(|o| o.get("requestId"))
                .and_then(Value::as_str);
            match id {
                Some(id) if !id.is_empty() => items.push((
                    id.to_string(),
                    item.get("startTime").and_then(Value::as_i64),
                )),
                _ => return Err(invalid("each request needs a requestId")),
            }
        }
    }
    let key = canonical_key(raw_uri)?;
    if items.is_empty() || items.len() > MAX_CURL_BATCH {
        return Err(invalid(&format!(
            "requests must hold 1 to {MAX_CURL_BATCH} items"
        )));
    }
    traffic_guard(
        core,
        &key,
        arg(args, "includeHistory") == Some(&json!(true)),
    )?;
    let include_body = arg(args, "includeBody") != Some(&json!(false));
    let include_headers = arg(args, "includeHeaders") != Some(&json!(false));
    let drop_noise = arg(args, "dropNoiseHeaders") == Some(&json!(true));
    let multiline = arg(args, "multiline") != Some(&json!(false));

    let mut curls: Vec<Value> = vec![];
    let mut errors: Vec<Value> = vec![];
    let mut remaining = TOOL_RESPONSE_CHAR_BUDGET;
    for (request_id, start_time) in items {
        let row = match find_row(core, &key, &request_id, start_time) {
            Ok(r) => r,
            Err(e) => {
                let mut o = Map::new();
                o.insert("requestId".into(), json!(request_id));
                if let Some(Value::Object(inner)) = e.get("error") {
                    o.extend(inner.clone());
                }
                errors.push(Value::Object(o));
                continue;
            }
        };
        let body_too_large =
            include_body && row.request_body_path.is_some() && row.request_body_size > remaining;
        let exportable = exportable_from_row(core, &row, !body_too_large, false);
        let curl = build_curl(
            &exportable,
            include_body,
            include_headers,
            drop_noise,
            multiline,
        );
        remaining -= utf16_len(&curl);
        let mut o = Map::new();
        o.insert("requestId".into(), json!(request_id));
        o.insert("startTime".into(), json!(row.start_time));
        o.insert("curl".into(), json!(curl));
        if body_too_large {
            o.insert("bodyOmitted".into(), json!(true));
        }
        curls.push(Value::Object(o));
    }
    Ok(json!({"vmUri": key, "curls": curls, "errors": errors}))
}

// ---------- exports ----------

async fn is_flutter_app(core: &Core, vm_uri: &str) -> bool {
    core.manager
        .session_info(vm_uri)
        .await
        .is_some_and(|i| i.is_flutter_app)
}

/// UTC `yyyyMMddTHHmmss`.
fn export_timestamp(micros: i64) -> String {
    let iso = crate::har::iso8601_utc(micros);
    iso[..19].replace(['-', ':'], "")
}

async fn export(core: &Core, vm_uri_raw: &str, include_history: bool, ext: &str) -> R {
    let vm_uri = canonical_key(vm_uri_raw)?;
    let record = traffic_guard(core, &vm_uri, include_history)?;
    let flutter = is_flutter_app(core, &vm_uri).await;
    let (path, count) = write_export_file(core, &vm_uri, ext, flutter)?;
    let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    Ok(json!({
        "path": path.to_string_lossy(), "requestCount": count, "bytes": bytes,
        "vmUri": vm_uri, "state": record.state,
    }))
}

fn export_failed(e: impl std::fmt::Display) -> Value {
    tool_error("export_failed", &format!("Export failed: {e}"), json!({}))
}

/// The file is born empty and 0600, only then filled, and renamed into place when complete.
fn write_export_file(
    core: &Core,
    vm_uri: &str,
    ext: &str,
    flutter: bool,
) -> Result<(PathBuf, usize), Value> {
    let dir = core.data_dir.join("exports");
    fs::create_dir_all(&dir).map_err(export_failed)?;
    let name = format!(
        "{EXPORT_PREFIX}{}_{}.{ext}",
        export_timestamp(now_micros()),
        Store::export_hash8(vm_uri)
    );
    let final_path = dir.join(&name);
    let tmp_path = dir.join(format!("{name}.tmp"));

    let mut opts = OpenOptions::new();
    opts.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&tmp_path).map_err(export_failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(export_failed)?;
    }
    file.set_len(0).map_err(export_failed)?;

    let result = fill_export(core, vm_uri, ext, flutter, BufWriter::new(file));
    match result {
        Ok(count) => {
            fs::rename(&tmp_path, &final_path).map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                export_failed(e)
            })?;
            Ok((final_path, count))
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

fn fill_export(
    core: &Core,
    vm_uri: &str,
    ext: &str,
    flutter: bool,
    w: BufWriter<fs::File>,
) -> Result<usize, Value> {
    enum W {
        Har(HarWriter<BufWriter<fs::File>>),
        Dev(DevToolsWriter<BufWriter<fs::File>>),
    }
    let mut writer = if ext == "har" {
        W::Har(HarWriter::begin(w, VERSION).map_err(export_failed)?)
    } else {
        W::Dev(DevToolsWriter::begin(w, VERSION, flutter).map_err(export_failed)?)
    };
    const PAGE: i64 = 200;
    let mut offset = 0;
    loop {
        let page = st(core
            .store
            .list_requests(vm_uri, &RequestFilter::default(), PAGE, offset))?;
        if page.is_empty() {
            break;
        }
        for row in &page {
            let r = exportable_from_row(core, row, true, true);
            match &mut writer {
                W::Har(h) => h.entry(&r),
                W::Dev(d) => d.entry(&r),
            }
            .map_err(export_failed)?;
        }
        if (page.len() as i64) < PAGE {
            break;
        }
        offset += page.len() as i64;
    }
    let (count, mut out) = match writer {
        W::Har(h) => h.finish(),
        W::Dev(d) => d.finish(),
    }
    .map_err(export_failed)?;
    out.flush().map_err(export_failed)?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_list_is_in_order() {
        let l = tool_list();
        let names: Vec<&str> = l["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "list_sessions",
                "get_session",
                "attach_vm",
                "list_requests",
                "get_request",
                "get_curl",
                "export_har",
                "export_devtools_json",
                "delete_session",
                "get_retention",
                "set_retention",
                "update_mcp"
            ]
        );
        assert_eq!(
            l["tools"][9]["inputSchema"],
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(l["tools"][0]["inputSchema"].get("required"), None);
    }

    #[test]
    fn canonical_matches_dart() {
        assert_eq!(
            canonicalize_vm_uri("http://127.0.0.1:8181/abc=/").unwrap(),
            "ws://127.0.0.1:8181/abc=/ws"
        );
        assert_eq!(
            canonicalize_vm_uri("ws://127.0.0.1:8181/abc=/ws#x").unwrap(),
            "ws://127.0.0.1:8181/abc=/ws"
        );
        assert_eq!(canonicalize_vm_uri("https://h").unwrap(), "wss://h/ws");
        assert!(canonicalize_vm_uri("ftp://h").is_none());
        assert!(canonicalize_vm_uri("nonsense").is_none());
    }

    #[test]
    fn loopback_detection() {
        for ok in [
            "ws://127.0.0.1:1/x/ws",
            "http://localhost:1/",
            "ws://[::1]:1/x",
            "ws://LOCALHOST/x",
        ] {
            assert!(is_loopback_host(&uri_host(ok).unwrap()), "{ok}");
        }
        for bad in [
            "ws://evil.com/x",
            "ws://127.0.0.1@evil.com/x",
            "ws://evil.com\\@127.0.0.1/x",
            "ws://127.0.0.1.evil.com/",
            "ws://10.0.0.1:1/x",
        ] {
            assert!(!is_loopback_host(&uri_host(bad).unwrap()), "{bad}");
        }
    }

    #[test]
    fn chunk_fields_follow_dart() {
        let body = vec![b'a'; 100_001];
        let f: Map<String, Value> = chunk_fields("response", Some(&body), 0)
            .into_iter()
            .collect();
        assert_eq!(f["responseBodyNextOffset"], 30000);
        assert_eq!(f["responseBodyOffset"], 0);
        assert_eq!(f["responseBodyChunkEncoding"], "base64");
        let f: Map<String, Value> = chunk_fields("response", Some(&body), 90_000)
            .into_iter()
            .collect();
        assert!(f["responseBodyNextOffset"].is_null());
        let f: Map<String, Value> = chunk_fields("response", Some(&body), 500_000)
            .into_iter()
            .collect();
        assert_eq!(f["responseBodyChunk"], "");
        assert_eq!(f["responseBodyOffset"], 500_000);
        assert!(f["responseBodyNextOffset"].is_null());
    }

    #[test]
    fn body_fields_pick_json_utf8_or_base64() {
        let get = |b: &[u8]| -> (Value, Value) {
            let f: Map<String, Value> = body_fields("response", Some(b)).into_iter().collect();
            (f["responseBody"].clone(), f["responseBodyEncoding"].clone())
        };
        assert_eq!(get(b"{\"a\":1}"), (json!({"a": 1}), json!("json")));
        assert_eq!(get(b"hello"), (json!("hello"), json!("utf8")));
        assert_eq!(get(&[0xff, 0x00]), (json!("/wA="), json!("base64")));
        assert!(body_fields("response", None).is_empty());
    }

    #[test]
    fn envelope_sheds_response_body_first() {
        let mut req = Map::new();
        req.insert("requestHeaders".into(), json!({}));
        let big = "a".repeat(100_000);
        req.insert("responseBody".into(), json!(big));
        req.insert("responseBodyEncoding".into(), json!("utf8"));
        let bytes = big.as_bytes();
        let env = fit_get_request_envelope("v", "live", req, Some(bytes), None, 0, 0);
        let r = &env["request"];
        assert!(r.get("responseBody").is_none());
        assert_eq!(r["responseBodyNextOffset"], 30000);
        assert!(r.get("requestHeaders").is_some());
    }

    #[test]
    fn timestamp_is_utc_compact() {
        assert_eq!(export_timestamp(1_700_000_000_123_456), "20231114T221320");
    }

    #[test]
    fn result_wraps_text_and_flags_errors() {
        let ok = tool_result(json!({"a": 1}));
        assert_eq!(ok["content"][0]["text"], "{\"a\":1}");
        assert!(ok.get("isError").is_none());
        assert!(ok["meta"].is_null());
        let err = tool_result(tool_error("x", "y", json!({})));
        assert_eq!(err["isError"], true);
    }
}
