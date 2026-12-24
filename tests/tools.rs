//! Tool-level checks against a real encrypted store in a temp dir.
use base64::Engine;
use dnm::core::Core;
use dnm::manager::Manager;
use dnm::store::{RequestRecord, SessionRecord, Store};
use dnm::tools::{call_tool, sweep_retention_at, tool_list};
use serde_json::{Value, json};
use std::sync::Arc;

const VM: &str = "ws://127.0.0.1:8181/abc=/ws";

fn setup() -> (tempfile::TempDir, Core) {
    let dir = tempfile::tempdir().unwrap();
    let store =
        Arc::new(Store::open(&dir.path().join("network.sqlite"), dir.path(), &[7u8; 32]).unwrap());
    store
        .upsert_session(&SessionRecord {
            vm_uri: VM.into(),
            state: "live".into(),
            app_name: "app".into(),
            isolate_ids: vec!["isolates/1".into()],
            started_at: 1,
            disconnected_at: None,
            disconnect_reason: None,
            http_profile_available: true,
        })
        .unwrap();
    let core = Core {
        updates: Default::default(),
        manager: std::sync::Arc::new(Manager::new(store.clone())),
        store,
        data_dir: dir.path().to_path_buf(),
    };
    (dir, core)
}

fn seed(core: &Core, id: &str, start: i64, req: Option<&[u8]>, res: Option<&[u8]>) {
    let headers = vec![("content-type".to_string(), "text/plain".to_string())];
    let w = core
        .store
        .write_traffic(VM, id, start, &headers, &[], req, res)
        .unwrap();
    core.store
        .upsert_request(&RequestRecord {
            vm_uri: VM.into(),
            request_id: id.into(),
            isolate_id: "isolates/1".into(),
            method: "POST".into(),
            uri: "https://example.com/1?a=1".into(),
            start_time: start,
            end_time: Some(start + 5000),
            status_code: Some(200),
            reason_phrase: Some("OK".into()),
            headers_path: w.headers_path,
            request_body_path: w.request_body_path,
            response_body_path: w.response_body_path,
            request_body_size: w.request_body_size,
            response_body_size: w.response_body_size,
            body_unavailable: false,
            error: None,
        })
        .unwrap();
}

async fn call(core: &Core, name: &str, args: Value) -> Value {
    let r = call_tool(core, name, &args).await;
    serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| b'a' + (i % 26) as u8).collect()
}

#[test]
fn list_has_every_tool() {
    assert_eq!(tool_list()["tools"].as_array().unwrap().len(), 12);
}

#[tokio::test]
async fn small_body_is_inline_and_large_one_is_chunked() {
    let (_d, core) = setup();
    seed(&core, "1", 10, None, Some(&bytes(90_000)));
    let r = call(&core, "get_request", json!({"vmUri": VM, "requestId": "1"})).await;
    assert_eq!(r["request"]["responseBody"].as_str().unwrap().len(), 90_000);
    assert_eq!(r["request"]["responseBodyEncoding"], "utf8");

    let (_d, core) = setup();
    let body = bytes(100_001);
    seed(&core, "1", 10, None, Some(&body));
    let r = call(
        &core,
        "get_request",
        json!({"vmUri": VM, "requestId": "1", "responseBodyOffset": 90_000}),
    )
    .await;
    let q = &r["request"];
    assert!(q.get("responseBody").is_none());
    assert_eq!(q["responseBodyOffset"], 90_000);
    assert!(q["responseBodyNextOffset"].is_null());
    let chunk = base64::engine::general_purpose::STANDARD
        .decode(q["responseBodyChunk"].as_str().unwrap())
        .unwrap();
    assert_eq!(chunk, body[90_000..]);
}

#[tokio::test]
async fn history_needs_flag_and_error_is_flagged() {
    let (_d, core) = setup();
    core.store.mark_history(VM, "socket closed", 5).unwrap();
    let r = call_tool(&core, "list_requests", &json!({"vmUri": VM})).await;
    assert_eq!(r["isError"], true);
    let body: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "history_requires_flag");
    let ok = call(
        &core,
        "list_requests",
        json!({"vmUri": VM, "includeHistory": true}),
    )
    .await;
    assert_eq!(ok["state"], "history");
}

#[tokio::test]
async fn list_requests_pages() {
    let (_d, core) = setup();
    for i in 0..3 {
        seed(&core, &i.to_string(), 10 + i, None, None);
    }
    let r = call(&core, "list_requests", json!({"vmUri": VM, "limit": 2})).await;
    assert_eq!(
        (
            r["total"].clone(),
            r["limit"].clone(),
            r["nextOffset"].clone()
        ),
        (json!(3), json!(2), json!(2))
    );
    let r = call(
        &core,
        "list_requests",
        json!({"vmUri": VM, "limit": 2, "offset": 2}),
    )
    .await;
    assert!(r["nextOffset"].is_null());
    assert_eq!(r["requests"][0]["durationMs"], 5);
}

#[tokio::test]
async fn curl_omits_oversized_body_and_reports_missing() {
    let (_d, core) = setup();
    seed(&core, "1", 10, Some(&bytes(100_001)), None);
    let r = call(
        &core,
        "get_curl",
        json!({"vmUri": VM, "requests": [{"requestId": "1"}, {"requestId": "nope"}]}),
    )
    .await;
    assert_eq!(r["curls"][0]["bodyOmitted"], true);
    assert!(!r["curls"][0]["curl"].as_str().unwrap().contains("--data"));
    assert_eq!(r["errors"][0]["code"], "request_not_found");
    assert_eq!(r["errors"][0]["requestId"], "nope");
    let r = call(&core, "get_curl", json!({"vmUri": VM, "requests": []})).await;
    assert_eq!(r["error"]["code"], "invalid_params");
}

#[cfg(unix)]
#[tokio::test]
async fn exports_are_0600_and_sweep_follows_age_and_prefix() {
    use std::os::unix::fs::PermissionsExt;
    let (d, core) = setup();
    seed(&core, "1", 10, Some(b"{}"), Some(&[0xff, 0x00]));
    for (tool, ext) in [("export_har", "har"), ("export_devtools_json", "json")] {
        let r = call(&core, tool, json!({"vmUri": VM})).await;
        let path = r["path"].as_str().unwrap();
        assert!(path.ends_with(&format!(".{ext}")));
        assert_eq!(r["requestCount"], 1);
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let parsed: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(parsed.is_object());
    }
    let dir = d.path().join("exports");
    let old = dir.join("dart_network_mcp_old.json");
    let user = dir.join("mine.json");
    let kept = dir.join("dart_network_mcp_new.json");
    for f in [&old, &user, &kept] {
        std::fs::write(f, "{}").unwrap();
    }
    let now = std::time::SystemTime::now();
    let set = |f: &std::path::PathBuf, age_secs: u64| {
        std::fs::File::options()
            .write(true)
            .open(f)
            .unwrap()
            .set_modified(now - std::time::Duration::from_secs(age_secs))
            .unwrap();
    };
    set(&old, 24 * 3600);
    set(&user, 30 * 24 * 3600);
    set(&kept, 24 * 3600 - 1);
    let now_us = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    sweep_retention_at(&core, now_us);
    assert!(!old.exists());
    assert!(user.exists());
    assert!(kept.exists());
}

#[tokio::test]
async fn attach_rejects_remote_hosts_and_delete_removes_session() {
    let (_d, core) = setup();
    let r = call(
        &core,
        "attach_vm",
        json!({"uri": "ws://example.com:1/x/ws"}),
    )
    .await;
    assert_eq!(r["error"]["code"], "host_not_allowed");
    let r = call(&core, "delete_session", json!({"vmUri": VM})).await;
    assert_eq!(r["deleted"], true);
    let r = call(&core, "get_session", json!({"vmUri": VM})).await;
    assert_eq!(r["error"]["code"], "vm_not_found");
}

#[tokio::test]
async fn retention_round_trip_and_validation() {
    let (_d, core) = setup();
    assert_eq!(
        call(&core, "set_retention", json!({"days": 3})).await["retentionDays"],
        3
    );
    assert_eq!(
        call(&core, "get_retention", json!({})).await["retentionDays"],
        3
    );
    assert_eq!(
        call(&core, "set_retention", json!({"days": 0})).await["error"]["code"],
        "invalid_params"
    );
    assert_eq!(
        call(&core, "set_retention", json!({"days": "x"})).await["error"]["message"],
        "days must be an integer"
    );
}
