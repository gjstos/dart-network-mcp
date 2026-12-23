// Contrato das tools (docs/mcp.md): uma classe de equivalência por teste, fronteiras em pares.
mod common;
use common::*;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

fn keys(v: &Value) -> Vec<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

// ------------------------------------------------------------ tools/list

#[tokio::test]
async fn tools_list_has_every_tool() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    let mut n = c.tool_names().await;
    n.sort();
    let mut want = vec![
        "attach_vm",
        "list_sessions",
        "get_session",
        "list_requests",
        "get_request",
        "get_curl",
        "export_har",
        "export_devtools_json",
        "delete_session",
        "get_retention",
        "set_retention",
        "update_mcp",
    ];
    want.sort();
    assert_eq!(n, want);
}

// ------------------------------------------------------------ attach_vm

#[tokio::test]
async fn attach_ws_ok() {
    let env = Env::new();
    let vm = FakeVm::start().await;
    vm.add(vec![req("1", "GET", "https://h/a", 1)]);
    let mut c = Client::spawn(&env).await;
    let r = c.call("attach_vm", json!({"uri": vm.ws_uri()})).await;
    let v = r.ok();
    assert_eq!(v["vmUri"], vm.ws_uri().as_str());
    assert_eq!(v["state"], "live");
    assert_eq!(v["appName"], "app");
    assert_eq!(v["httpProfileAvailable"], true);
}

#[tokio::test]
async fn attach_http_form_is_canonicalized_to_ws() {
    let env = Env::new();
    let vm = FakeVm::start().await;
    let mut c = Client::spawn(&env).await;
    let r = c
        .call(
            "attach_vm",
            json!({"uri": format!("http://127.0.0.1:{}/tok=/", vm.port)}),
        )
        .await;
    assert_eq!(r.ok()["vmUri"], vm.ws_uri().as_str());
}

#[tokio::test]
async fn attach_invalid_uri_is_an_error() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    let r = c.call("attach_vm", json!({"uri": "::not a uri::"})).await;
    assert!(r.is_error, "URI inválida devia dar erro: {}", r.v);
    assert!(
        ["attach_failed", "invalid_params"].contains(&r.code().as_str()),
        "code {}",
        r.code()
    );
}

#[tokio::test]
async fn attach_dead_port_fails_without_creating_a_row() {
    let env = Env::new();
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut c = Client::spawn(&env).await;
    let r = c
        .call(
            "attach_vm",
            json!({"uri": format!("ws://127.0.0.1:{port}/tok=/ws")}),
        )
        .await;
    assert!(r.is_error);
    assert_eq!(r.code(), "attach_failed");
    let all = c.sessions("all").await;
    assert!(
        !all.iter()
            .any(|s| s["vmUri"].as_str().unwrap().contains(&port.to_string())),
        "criou linha: {all:?}"
    );
}

// 0.0.0.0 não está na lista de loopback do contrato, mas chega no listener local.
#[tokio::test]
async fn attach_non_loopback_host_is_refused_without_connecting() {
    let env = Env::new();
    let vm = FakeVm::start().await;
    let mut c = Client::spawn(&env).await;
    let r = c
        .call(
            "attach_vm",
            json!({"uri": format!("ws://0.0.0.0:{}/tok=/ws", vm.port)}),
        )
        .await;
    assert!(r.is_error, "host não-loopback devia ser recusado: {}", r.v);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(vm.accepted(), 0, "conectou no host remoto mesmo recusando");
}

#[tokio::test]
async fn attach_non_loopback_host_allowed_with_flag() {
    let env = Env::new().with("DART_NETWORK_MCP_ALLOW_REMOTE", "1");
    let vm = FakeVm::start().await;
    let mut c = Client::spawn(&env).await;
    let uri = format!("ws://0.0.0.0:{}/tok=/ws", vm.port);
    let r = c.call("attach_vm", json!({"uri": uri})).await;
    assert_eq!(r.ok()["state"], "live");
    assert_eq!(r.v["vmUri"], uri.as_str());
}

#[tokio::test]
async fn attach_existing_live_does_not_open_a_second_socket() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://h/a", 1)]).await;
    let r = fx.c.call("attach_vm", json!({"uri": fx.vm.ws_uri()})).await;
    assert_eq!(r.ok()["state"], "live");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fx.vm.accepted(), 1);
    let live = fx.c.sessions("live").await;
    assert_eq!(
        live.iter()
            .filter(|s| s["vmUri"] == fx.uri.as_str())
            .count(),
        1
    );
}

#[tokio::test]
async fn attach_history_session_reopens_as_live_and_keeps_rows() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://h/a", 1)]).await;
    fx.to_history().await;
    fx.vm.revive().await;
    let r = fx.c.call("attach_vm", json!({"uri": fx.vm.ws_uri()})).await;
    assert_eq!(r.ok()["state"], "live");
    let u = fx.uri.clone();
    let l = fx.c.list(&u, json!({})).await;
    assert_eq!(l.ok()["total"], 1);
}

// ------------------------------------------------------------ list_sessions

async fn two_sessions() -> (Env, Client, FakeVm, FakeVm, String, String) {
    let env = Env::new();
    let a = FakeVm::start().await;
    let mut b = FakeVm::start().await;
    let mut c = Client::spawn(&env).await;
    let ua = c.call("attach_vm", json!({"uri": a.ws_uri()})).await.ok()["vmUri"]
        .as_str()
        .unwrap()
        .to_string();
    let ub = c.call("attach_vm", json!({"uri": b.ws_uri()})).await.ok()["vmUri"]
        .as_str()
        .unwrap()
        .to_string();
    b.kill().await;
    c.wait_state(&ub, "history").await;
    (env, c, a, b, ua, ub)
}

#[tokio::test]
async fn list_sessions_default_is_live_only_without_hint() {
    let (_env, mut c, _a, _b, ua, ub) = two_sessions().await;
    let r = c.call("list_sessions", json!({})).await;
    let v = r.ok();
    let s = v["sessions"].as_array().unwrap();
    assert!(s.iter().any(|x| x["vmUri"] == ua.as_str()
        && x["state"] == "live"
        && x["appName"] == "app"
        && x["httpProfileAvailable"] == true));
    assert!(!s.iter().any(|x| x["vmUri"] == ub.as_str()));
    assert!(
        v.get("historyHint").is_none(),
        "historyHint só com lista live vazia: {v}"
    );
}

#[tokio::test]
async fn list_sessions_history_and_all() {
    let (_env, mut c, _a, _b, ua, ub) = two_sessions().await;
    let h = c.sessions("history").await;
    assert!(
        h.iter()
            .any(|x| x["vmUri"] == ub.as_str() && x["state"] == "history")
    );
    assert!(!h.iter().any(|x| x["vmUri"] == ua.as_str()));
    let all = c.sessions("all").await;
    assert!(
        all.iter().any(|x| x["vmUri"] == ua.as_str())
            && all.iter().any(|x| x["vmUri"] == ub.as_str())
    );
}

#[tokio::test]
async fn list_sessions_invalid_state_is_invalid_params() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    let r = c.call("list_sessions", json!({"state":"bogus"})).await;
    assert!(r.is_error);
    assert_eq!(r.code(), "invalid_params");
}

#[tokio::test]
async fn list_sessions_history_hint_when_no_live() {
    let env = Env::new();
    let mut vm = FakeVm::start().await;
    let mut c = Client::spawn(&env).await;
    let u = c.call("attach_vm", json!({"uri": vm.ws_uri()})).await.ok()["vmUri"]
        .as_str()
        .unwrap()
        .to_string();
    vm.kill().await;
    c.wait_state(&u, "history").await;
    let r = c.call("list_sessions", json!({})).await;
    let hint = r.ok()["historyHint"]["vmUris"]
        .as_array()
        .expect("historyHint.vmUris");
    assert!(hint.iter().any(|x| x == u.as_str()));
}

#[tokio::test]
async fn list_sessions_history_hint_caps_at_5_most_recent_first() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    let mut uris = vec![];
    for _ in 0..6 {
        let mut vm = FakeVm::start().await;
        let u = c.call("attach_vm", json!({"uri": vm.ws_uri()})).await.ok()["vmUri"]
            .as_str()
            .unwrap()
            .to_string();
        vm.kill().await;
        c.wait_state(&u, "history").await;
        uris.push(u);
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    let r = c.call("list_sessions", json!({})).await;
    let hint: Vec<String> = r.ok()["historyHint"]["vmUris"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect();
    let want: Vec<String> = uris[1..].iter().rev().cloned().collect();
    assert_eq!(hint, want);
}

// ------------------------------------------------------------ get_session

#[tokio::test]
async fn get_session_live_detail() {
    let mut fx = Fx::new(vec![]).await;
    let r = fx.c.call("get_session", json!({"vmUri": fx.uri})).await;
    let v = r.ok();
    assert_eq!(v["vmUri"], fx.uri.as_str());
    assert_eq!(v["state"], "live");
    assert_eq!(v["appName"], "app");
    assert_eq!(v["isolates"], json!(["isolates/1"]));
    assert_eq!(v["httpProfileAvailable"], true);
}

#[tokio::test]
async fn get_session_history_has_disconnect_reason() {
    let mut fx = Fx::new(vec![]).await;
    fx.to_history().await;
    let r = fx.c.call("get_session", json!({"vmUri": fx.uri})).await;
    assert_eq!(r.ok()["state"], "history");
    assert!(
        r.v["disconnectReason"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{}",
        r.v
    );
}

#[tokio::test]
async fn get_session_accepts_http_form_of_the_key() {
    let mut fx = Fx::new(vec![]).await;
    let r =
        fx.c.call(
            "get_session",
            json!({"vmUri": format!("http://127.0.0.1:{}/tok=/", fx.vm.port)}),
        )
        .await;
    assert_eq!(r.ok()["vmUri"], fx.uri.as_str());
}

#[tokio::test]
async fn get_session_unknown_is_vm_not_found() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    let r = c
        .call("get_session", json!({"vmUri":"ws://127.0.0.1:1/x/ws"}))
        .await;
    assert!(r.is_error);
    assert_eq!(r.code(), "vm_not_found");
    assert_eq!(r.v["error"]["vmUri"], "ws://127.0.0.1:1/x/ws");
}

// ------------------------------------------------------------ list_requests

fn five() -> Vec<FakeReq> {
    // Fora de ordem de propósito: a saída é por startTime crescente.
    [3, 1, 4, 0, 2]
        .iter()
        .map(|n| req(&format!("r{n}"), "GET", &format!("https://h/r{n}"), *n))
        .collect()
}

#[tokio::test]
async fn list_requests_paginates_by_start_time() {
    let mut fx = Fx::new(five()).await;
    let u = fx.uri.clone();
    let mut seen = vec![];
    let mut off = 0;
    let mut nexts = vec![];
    loop {
        let r = fx.c.list(&u, json!({"limit":2,"offset":off})).await;
        let v = r.ok().clone();
        assert_eq!(v["total"], 5);
        assert_eq!(v["limit"], 2);
        assert_eq!(v["offset"], off);
        assert_eq!(v["state"], "live");
        for i in v["requests"].as_array().unwrap() {
            seen.push(i["requestId"].as_str().unwrap().to_string());
        }
        nexts.push(v["nextOffset"].clone());
        match v["nextOffset"].as_u64() {
            Some(n) => off = n,
            None => break,
        }
    }
    assert_eq!(seen, ["r0", "r1", "r2", "r3", "r4"]);
    assert_eq!(nexts, [json!(2), json!(4), Value::Null]);
}

#[tokio::test]
async fn list_requests_limit_default_50_and_cap_200() {
    let reqs: Vec<_> = (0..201)
        .map(|n| req(&n.to_string(), "GET", "https://h/x", n))
        .collect();
    let mut fx = Fx::new(reqs).await;
    let u = fx.uri.clone();
    let d = fx.c.list(&u, json!({})).await;
    assert_eq!(
        (
            d.ok()["limit"].clone(),
            d.v["requests"].as_array().unwrap().len(),
            d.v["nextOffset"].clone()
        ),
        (json!(50), 50, json!(50))
    );
    let a = fx.c.list(&u, json!({"limit":200})).await;
    assert_eq!(
        (
            a.ok()["limit"].clone(),
            a.v["requests"].as_array().unwrap().len(),
            a.v["nextOffset"].clone(),
            a.v["total"].clone()
        ),
        (json!(200), 200, json!(200), json!(201))
    );
    let b = fx.c.list(&u, json!({"limit":201})).await;
    assert_eq!(
        (
            b.ok()["limit"].clone(),
            b.v["requests"].as_array().unwrap().len()
        ),
        (json!(200), 200)
    );
}

#[tokio::test]
async fn list_requests_filter_method() {
    let mut fx = Fx::new(vec![
        req("1", "GET", "https://h/a", 1),
        req("2", "POST", "https://h/b", 2),
    ])
    .await;
    let u = fx.uri.clone();
    let r = fx.c.list(&u, json!({"method":"POST"})).await;
    assert_eq!(r.ok()["total"], 1);
    assert_eq!(r.v["requests"][0]["requestId"], "2");
}

#[tokio::test]
async fn list_requests_filter_status() {
    let mut nf = req("2", "GET", "https://h/b", 2);
    nf.status = Some(404);
    nf.reason = "Not Found".into();
    let mut fx = Fx::new(vec![req("1", "GET", "https://h/a", 1), nf]).await;
    let u = fx.uri.clone();
    let r = fx.c.list(&u, json!({"status":404})).await;
    assert_eq!(r.ok()["total"], 1);
    assert_eq!(r.v["requests"][0]["statusCode"], 404);
}

async fn like_fixture() -> Fx {
    let uris = [
        "https://h/a%b",
        "https://h/aXb",
        "https://h/a_b",
        "https://h/aZb",
        "https://h/a\\b",
    ];
    Fx::new(
        uris.iter()
            .enumerate()
            .map(|(i, u)| req(&i.to_string(), "GET", u, i as i64))
            .collect(),
    )
    .await
}

async fn only_uri(fx: &mut Fx, needle: &str, want: &str) {
    let u = fx.uri.clone();
    let r = fx.c.list(&u, json!({"urlContains": needle})).await;
    let got: Vec<&str> = r.ok()["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["uri"].as_str().unwrap())
        .collect();
    assert_eq!(got, [want], "urlContains {needle:?}");
    assert_eq!(r.v["total"], 1);
}

#[tokio::test]
async fn list_requests_url_contains_percent_is_literal() {
    only_uri(&mut like_fixture().await, "%", "https://h/a%b").await;
}

#[tokio::test]
async fn list_requests_url_contains_underscore_is_literal() {
    only_uri(&mut like_fixture().await, "_", "https://h/a_b").await;
}

#[tokio::test]
async fn list_requests_url_contains_backslash_is_literal() {
    only_uri(&mut like_fixture().await, "\\", "https://h/a\\b").await;
}

#[tokio::test]
async fn list_requests_item_shape_and_duration() {
    let mut q = req("1", "POST", "https://h/a", 1);
    q.req_body = b"abc".to_vec();
    q.resp_body = b"{\"x\":1}".to_vec();
    let mut fx = Fx::new(vec![q]).await;
    let u = fx.uri.clone();
    let r = fx.c.list(&u, json!({})).await;
    let i = &r.ok()["requests"][0];
    assert_eq!(i["method"], "POST");
    assert_eq!(i["statusCode"], 200);
    assert_eq!(i["durationMs"], 120);
    assert_eq!(i["requestBodySize"], 3);
    assert_eq!(i["responseBodySize"], 7);
    assert_eq!(i["bodyUnavailable"], false);
    for banned in [
        "requestHeaders",
        "responseHeaders",
        "requestBody",
        "responseBody",
        "headersPath",
    ] {
        assert!(i.get(banned).is_none(), "{banned} não pertence à listagem");
    }
}

#[tokio::test]
async fn list_requests_in_flight_has_no_duration() {
    let mut q = req("1", "GET", "https://h/a", 1);
    q.end = None;
    q.status = None;
    let mut fx = Fx::new(vec![q]).await;
    let u = fx.uri.clone();
    let r = fx.c.list(&u, json!({})).await;
    let i = &r.ok()["requests"][0];
    assert!(i.get("durationMs").is_none(), "{i}");
    assert_eq!(i["requestBodySize"], 0);
}

#[tokio::test]
async fn list_requests_history_requires_flag() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://h/a", 1)]).await;
    fx.to_history().await;
    let u = fx.uri.clone();
    let r = fx.c.list(&u, json!({})).await;
    assert!(r.is_error);
    assert_eq!(r.code(), "history_requires_flag");
    assert!(r.v.get("requests").is_none());
    let ok = fx.c.list(&u, json!({"includeHistory":true})).await;
    assert_eq!(ok.ok()["state"], "history");
    assert_eq!(ok.v["total"], 1);
}

#[tokio::test]
async fn list_requests_include_history_ignored_on_live() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://h/a", 1)]).await;
    let u = fx.uri.clone();
    let r = fx.c.list(&u, json!({"includeHistory":true})).await;
    assert_eq!(r.ok()["state"], "live");
}

#[tokio::test]
async fn list_requests_unknown_vm_is_vm_not_found() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    let r = c.list("ws://127.0.0.1:1/x/ws", json!({})).await;
    assert_eq!(r.code(), "vm_not_found");
}

#[tokio::test]
async fn list_requests_profile_unavailable() {
    let env = Env::new();
    let vm = FakeVm::start().await;
    vm.state.lock().unwrap().profile = false;
    let mut c = Client::spawn(&env).await;
    let a = c.call("attach_vm", json!({"uri": vm.ws_uri()})).await;
    assert_eq!(a.ok()["httpProfileAvailable"], false);
    let r = c.list(&vm.ws_uri(), json!({})).await;
    assert!(r.is_error);
    assert_eq!(r.code(), "http_profile_unavailable");
}

// ------------------------------------------------------------ get_request

async fn one_body(resp: &[u8], req_body: &[u8]) -> Fx {
    let mut q = req("1", "POST", "https://h/a", 1);
    q.resp_body = resp.to_vec();
    q.req_body = req_body.to_vec();
    Fx::new(vec![q]).await
}

#[tokio::test]
async fn get_request_metadata_and_json_body() {
    let mut fx = one_body(b"{\"id\":1}", b"").await;
    let r = fx.get("1", json!({})).await;
    let q = &r.ok()["request"];
    assert_eq!(r.v["state"], "live");
    assert_eq!(q["requestId"], "1");
    assert_eq!(q["isolateId"], "isolates/1");
    assert_eq!(q["method"], "POST");
    assert_eq!(q["uri"], "https://h/a");
    assert_eq!(q["startTime"], BASE + 1000);
    assert_eq!(q["endTime"], BASE + 1000 + 120_000);
    assert_eq!(q["statusCode"], 200);
    assert_eq!(q["reasonPhrase"], "OK");
    assert_eq!(q["bodyUnavailable"], false);
    assert_eq!(q["responseBodySize"], 8);
    assert_eq!(q["responseBody"], json!({"id":1}));
    assert_eq!(q["responseBodyEncoding"], "json");
}

#[tokio::test]
async fn get_request_non_json_text_body_is_utf8() {
    // JSON truncado é a fronteira json/utf8: tem que cair em utf8.
    let mut fx = one_body(b"{\"a\":", b"").await;
    let r = fx.get("1", json!({})).await;
    assert_eq!(r.ok()["request"]["responseBody"], "{\"a\":");
    assert_eq!(r.v["request"]["responseBodyEncoding"], "utf8");
}

#[tokio::test]
async fn get_request_invalid_utf8_body_is_base64() {
    let mut fx = one_body(&[0xff, 0xfe, 0x00], b"").await;
    let r = fx.get("1", json!({})).await;
    assert_eq!(
        r.ok()["request"]["responseBody"],
        b64(&[0xff, 0xfe, 0x00]).as_str()
    );
    assert_eq!(r.v["request"]["responseBodyEncoding"], "base64");
}

#[tokio::test]
async fn get_request_request_body_decoded_with_own_encoding() {
    let mut fx = one_body(b"", b"{\"k\":true}").await;
    let r = fx.get("1", json!({})).await;
    assert_eq!(r.ok()["request"]["requestBody"], json!({"k":true}));
    assert_eq!(r.v["request"]["requestBodyEncoding"], "json");
}

#[tokio::test]
async fn get_request_with_empty_body_returns_empty_text_fields() {
    let mut fx = one_body(b"", b"").await;
    let r = fx.get("1", json!({})).await;
    let q = &r.ok()["request"];
    assert_eq!(q["responseBodySize"], 0);
    assert_eq!(q["requestBodySize"], 0);
    // Contract (decided): a body the VM returned empty is stored, so fields exist and are "".
    assert_eq!(
        (
            q["responseBody"].as_str(),
            q["responseBodyEncoding"].as_str()
        ),
        (Some(""), Some("utf8"))
    );
    assert_eq!(
        (q["requestBody"].as_str(), q["requestBodyEncoding"].as_str()),
        (Some(""), Some("utf8"))
    );
}

#[tokio::test]
async fn get_request_unknown_id_is_request_not_found() {
    let mut fx = one_body(b"", b"").await;
    let r = fx.get("nope", json!({})).await;
    assert!(r.is_error);
    assert_eq!(r.code(), "request_not_found");
}

#[tokio::test]
async fn get_request_history_requires_flag() {
    let mut fx = one_body(b"", b"").await;
    fx.to_history().await;
    let r = fx.get("1", json!({})).await;
    assert_eq!(r.code(), "history_requires_flag");
    let ok = fx.get("1", json!({"includeHistory":true})).await;
    assert_eq!(ok.ok()["state"], "history");
}

#[tokio::test]
async fn get_request_same_id_in_two_isolates_is_ambiguous() {
    let mut a = req("7", "GET", "https://h/old", 1);
    a.resp_body = b"old".to_vec();
    let mut b = req("7", "GET", "https://h/new", 2);
    b.isolate = "isolates/2".into();
    b.resp_body = b"new".to_vec();
    let env = Env::new();
    let vm = FakeVm::start().await;
    vm.state.lock().unwrap().isolates.push("isolates/2".into());
    let mut fx = Fx::build(env, vm, vec![a, b.clone()]).await;
    let r = fx.get("7", json!({})).await;
    assert!(r.is_error);
    assert_eq!(r.code(), "ambiguous_request");
    let mut st: Vec<i64> = r.v["error"]["startTimes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_i64().unwrap())
        .collect();
    st.sort();
    assert_eq!(st, [BASE + 1000, BASE + 2000]);
    assert!(r.v.get("request").is_none());
    let ok = fx.get("7", json!({"startTime": b.start})).await;
    assert_eq!(ok.ok()["request"]["uri"], "https://h/new");
    assert_eq!(ok.v["request"]["isolateId"], "isolates/2");
}

#[tokio::test]
async fn get_request_preserves_header_order() {
    let mut q = req("1", "GET", "https://h/a", 1);
    q.req_headers = ["z-first", "a-second", "m-third"]
        .iter()
        .map(|k| (k.to_string(), vec!["v".to_string()]))
        .collect();
    q.resp_headers = ["y-one", "b-two", "k-three"]
        .iter()
        .map(|k| (k.to_string(), vec!["v".to_string()]))
        .collect();
    let mut fx = Fx::new(vec![q]).await;
    let r = fx.get("1", json!({})).await;
    assert_eq!(
        keys(&r.ok()["request"]["requestHeaders"]),
        ["z-first", "a-second", "m-third"]
    );
    assert_eq!(
        keys(&r.v["request"]["responseHeaders"]),
        ["y-one", "b-two", "k-three"]
    );
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8 ^ 0x80).collect()
}

/// Lê todos os pedaços do lado `side` ("response" ou "request"); devolve (offset, bytes, nextOffset).
async fn read_chunks(fx: &mut Fx, side: &str) -> Vec<(i64, Vec<u8>, Value)> {
    let mut out = vec![];
    let mut off: Option<i64> = None;
    loop {
        let extra = match off {
            Some(o) => json!({ format!("{side}BodyOffset"): o }),
            None => json!({}),
        };
        let r = fx.get("1", extra).await;
        let q = &r.ok()["request"];
        assert!(
            q.get(format!("{side}Body")).is_none(),
            "body grande não vai inline"
        );
        assert_eq!(q[format!("{side}BodyChunkEncoding")], "base64");
        let o = q[format!("{side}BodyOffset")].as_i64().unwrap();
        assert_eq!(o, off.unwrap_or(0));
        let bytes = unb64(q[format!("{side}BodyChunk")].as_str().unwrap());
        let next = q[format!("{side}BodyNextOffset")].clone();
        out.push((o, bytes, next.clone()));
        match next.as_i64() {
            Some(n) => off = Some(n),
            None => return out,
        }
    }
}

#[tokio::test]
async fn get_request_large_body_chunks_30000_last_chunk_partial() {
    let body = pattern(120_001);
    let mut fx = one_body(&body, b"").await;
    let ch = read_chunks(&mut fx, "response").await;
    let sizes: Vec<usize> = ch.iter().map(|c| c.1.len()).collect();
    assert_eq!(sizes, [30000, 30000, 30000, 30000, 1]);
    let nexts: Vec<Value> = ch.iter().map(|c| c.2.clone()).collect();
    assert_eq!(
        nexts,
        [
            json!(30000),
            json!(60000),
            json!(90000),
            json!(120000),
            Value::Null
        ]
    );
    let joined: Vec<u8> = ch.into_iter().flat_map(|c| c.1).collect();
    assert_eq!(joined, body);
}

#[tokio::test]
async fn get_request_large_body_exact_multiple_ends_with_null_next() {
    let body = pattern(120_000);
    let mut fx = one_body(&body, b"").await;
    let ch = read_chunks(&mut fx, "response").await;
    let sizes: Vec<usize> = ch.iter().map(|c| c.1.len()).collect();
    assert_eq!(sizes, [30000, 30000, 30000, 30000]);
    assert_eq!(ch.last().unwrap().2, Value::Null);
}

#[tokio::test]
async fn get_request_large_request_body_chunks_via_request_offset() {
    let body = pattern(100_001);
    let mut fx = one_body(b"", &body).await;
    let ch = read_chunks(&mut fx, "request").await;
    let joined: Vec<u8> = ch.into_iter().flat_map(|c| c.1).collect();
    assert_eq!(joined, body);
}

#[tokio::test]
async fn get_request_body_under_cap_is_inline() {
    let text = "a".repeat(90_000);
    let mut fx = one_body(text.as_bytes(), b"").await;
    let r = fx.get("1", json!({})).await;
    assert_eq!(r.ok()["request"]["responseBody"], text.as_str());
    assert_eq!(r.v["request"]["responseBodyEncoding"], "utf8");
    assert!(r.v["request"].get("responseBodyChunk").is_none());
}

#[tokio::test]
async fn get_request_envelope_over_100000_chars_turns_body_into_chunk() {
    // 99_990 bytes cabem no teto sozinhos, mas o JSON completo passa de 100000 caracteres.
    let text = "a".repeat(99_990);
    let mut fx = one_body(text.as_bytes(), b"").await;
    let r = fx.get("1", json!({})).await;
    let q = &r.ok()["request"];
    assert!(q.get("responseBody").is_none(), "devia ter virado pedaço");
    assert!(q.get("responseBodyChunk").is_some());
    assert_eq!(q["responseBodySize"], 99_990);
    assert!(serde_json::to_string(&r.v).unwrap().len() <= 100_000 + 200);
}

// ------------------------------------------------------------ get_curl

fn lines(curl: &str) -> Vec<String> {
    curl.lines().map(|l| l.trim().to_string()).collect()
}

#[tokio::test]
async fn curl_get_is_chrome_style_without_x_and_compressed() {
    let mut q = req("1", "GET", "https://api.test/x", 1);
    q.req_headers = vec![
        ("accept".into(), vec!["*/*".into()]),
        ("authorization".into(), vec!["Bearer tk".into()]),
    ];
    let mut fx = Fx::new(vec![q]).await;
    let r = fx.curl(json!({})).await;
    let v = r.ok();
    assert_eq!(v["vmUri"], fx.uri.as_str());
    let item = &v["curls"][0];
    assert_eq!(item["requestId"], "1");
    assert_eq!(item["startTime"], BASE + 1000);
    let curl = item["curl"].as_str().unwrap();
    assert!(curl.starts_with("curl 'https://api.test/x'"), "{curl}");
    let l = lines(curl);
    assert!(
        l.contains(&"-H 'accept: */*' \\".to_string())
            || l.contains(&"-H 'accept: */*'".to_string()),
        "{curl}"
    );
    assert!(curl.contains("-H 'authorization: Bearer tk'"), "{curl}");
    assert!(
        !curl.contains("-X") && !curl.contains("--compressed") && !curl.contains("--head"),
        "{curl}"
    );
    assert!(
        l[..l.len() - 1].iter().all(|x| x.ends_with('\\')),
        "linhas intermediárias terminam em \\: {curl}"
    );
    assert_eq!(v["errors"], json!([]));
}

#[tokio::test]
async fn curl_post_with_body_uses_data_raw_without_x() {
    let mut q = req("1", "POST", "https://api.test/x", 1);
    q.req_body = b"{\"a\":1}".to_vec();
    let mut fx = Fx::new(vec![q]).await;
    let r = fx.curl(json!({})).await;
    let curl = r.ok()["curls"][0]["curl"].as_str().unwrap();
    assert!(curl.contains("--data-raw '{\"a\":1}'"), "{curl}");
    assert!(!curl.contains("-X"), "{curl}");
    assert_ne!(r.v["curls"][0]["bodyOmitted"], json!(true));
}

#[tokio::test]
async fn curl_put_needs_explicit_x() {
    let mut q = req("1", "PUT", "https://api.test/x", 1);
    q.req_body = b"zz".to_vec();
    let mut fx = Fx::new(vec![q]).await;
    let r = fx.curl(json!({})).await;
    let curl = r.ok()["curls"][0]["curl"].as_str().unwrap();
    assert!(
        curl.contains("-X PUT") || curl.contains("-X 'PUT'"),
        "{curl}"
    );
}

#[tokio::test]
async fn curl_head_uses_head_flag() {
    let mut fx = Fx::new(vec![req("1", "HEAD", "https://api.test/x", 1)]).await;
    let r = fx.curl(json!({})).await;
    let curl = r.ok()["curls"][0]["curl"].as_str().unwrap();
    assert!(
        curl.contains("--head") && !curl.contains("-X HEAD"),
        "{curl}"
    );
}

#[tokio::test]
async fn curl_accept_encoding_gzip_adds_compressed() {
    let mut q = req("1", "GET", "https://api.test/x", 1);
    q.req_headers = vec![("accept-encoding".into(), vec!["gzip, deflate, br".into()])];
    let mut fx = Fx::new(vec![q]).await;
    let r = fx.curl(json!({})).await;
    assert!(
        r.ok()["curls"][0]["curl"]
            .as_str()
            .unwrap()
            .contains("--compressed")
    );
}

#[tokio::test]
async fn curl_binary_body_uses_data_binary_with_hex_escapes() {
    let mut q = req("1", "POST", "https://api.test/x", 1);
    q.req_body = vec![0xff, 0x00, 0xfe];
    let mut fx = Fx::new(vec![q]).await;
    let r = fx.curl(json!({})).await;
    let curl = r.ok()["curls"][0]["curl"].as_str().unwrap();
    assert!(
        curl.contains("--data-binary $'") && curl.contains("\\xff"),
        "{curl}"
    );
}

fn post_with_headers() -> FakeReq {
    let mut q = req("1", "POST", "https://api.test/x", 1);
    q.req_body = b"payload".to_vec();
    q.req_headers = [
        ("content-length", "7"),
        ("host", "api.test"),
        ("connection", "keep-alive"),
        ("user-agent", "Dart"),
        ("accept-encoding", "gzip"),
        ("accept-language", "pt"),
        ("sec-fetch-mode", "cors"),
        ("authorization", "Bearer tk"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), vec![v.to_string()]))
    .collect();
    q
}

#[tokio::test]
async fn curl_default_keeps_noise_headers_including_content_length() {
    let mut fx = Fx::new(vec![post_with_headers()]).await;
    let r = fx.curl(json!({})).await;
    let curl = r.ok()["curls"][0]["curl"].as_str().unwrap().to_lowercase();
    assert!(
        curl.contains("-h 'content-length: 7'") && curl.contains("-h 'host: api.test'"),
        "{curl}"
    );
}

#[tokio::test]
async fn curl_drop_noise_headers_keeps_authorization_only() {
    let mut fx = Fx::new(vec![post_with_headers()]).await;
    let r = fx.curl(json!({"dropNoiseHeaders":true})).await;
    let curl = r.ok()["curls"][0]["curl"].as_str().unwrap().to_lowercase();
    for gone in [
        "content-length",
        "host:",
        "connection",
        "user-agent",
        "accept-encoding",
        "accept-language",
        "sec-fetch-mode",
    ] {
        assert!(
            !curl.contains(&format!("-h '{gone}")),
            "{gone} devia sair: {curl}"
        );
    }
    assert!(curl.contains("-h 'authorization: bearer tk'"), "{curl}");
}

#[tokio::test]
async fn curl_include_body_false_drops_data() {
    let mut fx = Fx::new(vec![post_with_headers()]).await;
    let r = fx.curl(json!({"includeBody":false})).await;
    assert!(
        !r.ok()["curls"][0]["curl"]
            .as_str()
            .unwrap()
            .contains("--data")
    );
}

#[tokio::test]
async fn curl_include_headers_false_drops_h() {
    let mut fx = Fx::new(vec![post_with_headers()]).await;
    let r = fx.curl(json!({"includeHeaders":false})).await;
    assert!(!r.ok()["curls"][0]["curl"].as_str().unwrap().contains("-H "));
}

#[tokio::test]
async fn curl_multiline_false_is_one_line() {
    let mut fx = Fx::new(vec![post_with_headers()]).await;
    let r = fx.curl(json!({"multiline":false})).await;
    let curl = r.ok()["curls"][0]["curl"].as_str().unwrap();
    assert!(!curl.contains('\n') && !curl.contains(" \\"), "{curl}");
}

#[tokio::test]
async fn curl_item_error_does_not_drop_the_batch() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://api.test/x", 1)]).await;
    let r = fx
        .curl(json!({"requests":[{"requestId":"1"},{"requestId":"missing"}]}))
        .await;
    let v = r.ok();
    assert_eq!(v["curls"].as_array().unwrap().len(), 1);
    assert_eq!(v["errors"].as_array().unwrap().len(), 1);
    assert_eq!(v["errors"][0]["requestId"], "missing");
    assert_eq!(v["errors"][0]["code"], "request_not_found");
}

#[tokio::test]
async fn curl_ambiguous_item_reported_in_errors() {
    let a = req("7", "GET", "https://h/old", 1);
    let mut b = req("7", "GET", "https://h/new", 2);
    b.isolate = "isolates/2".into();
    let vm = FakeVm::start().await;
    vm.state.lock().unwrap().isolates.push("isolates/2".into());
    let mut fx = Fx::build(Env::new(), vm, vec![a, b]).await;
    let r = fx.curl(json!({"requests":[{"requestId":"7"}]})).await;
    assert_eq!(r.ok()["errors"][0]["code"], "ambiguous_request");
}

#[tokio::test]
async fn curl_batch_boundary_50_ok_51_invalid() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://api.test/x", 1)]).await;
    let many = |n: usize| json!({"requests": (0..n).map(|_| json!({"requestId":"1"})).collect::<Vec<_>>()});
    let ok = fx.curl(many(50)).await;
    assert_eq!(ok.ok()["curls"].as_array().unwrap().len(), 50);
    let bad = fx.curl(many(51)).await;
    assert!(bad.is_error, "51 itens devia ser recusado: {}", bad.v);
    assert_eq!(bad.code(), "invalid_params");
}

#[tokio::test]
async fn curl_batch_boundary_0_invalid_1_ok() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://api.test/x", 1)]).await;
    let bad = fx.curl(json!({"requests":[]})).await;
    assert!(bad.is_error && bad.code() == "invalid_params", "{}", bad.v);
    let ok = fx.curl(json!({})).await;
    assert_eq!(ok.ok()["curls"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn curl_body_over_response_cap_is_omitted_with_flag() {
    let mut q = req("1", "POST", "https://api.test/x", 1);
    q.req_body = "a".repeat(100_500).into_bytes();
    let mut fx = Fx::new(vec![q]).await;
    let r = fx.curl(json!({})).await;
    let item = &r.ok()["curls"][0];
    assert_eq!(item["bodyOmitted"], true);
    assert!(!item["curl"].as_str().unwrap().contains("--data"));
}

// ------------------------------------------------------------ exports

fn parse_export_name(path: &str, ext: &str, vm_uri: &str) {
    let name = std::path::Path::new(path)
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let rest = name
        .strip_prefix("dart_network_mcp_")
        .unwrap_or_else(|| panic!("nome {name}"));
    let ts = &rest[..15];
    assert!(
        ts[..8].chars().all(|c| c.is_ascii_digit())
            && &ts[8..9] == "T"
            && ts[9..].chars().all(|c| c.is_ascii_digit()),
        "timestamp {ts}"
    );
    assert_eq!(&rest[15..], format!("_{}.{}", hash8(vm_uri), ext));
}

fn check_file(fx: &Fx, r: &Reply, ext: &str) -> Value {
    let v = r.ok();
    let path = v["path"].as_str().unwrap();
    parse_export_name(path, ext, &fx.uri);
    let canon = |p: &std::path::Path| p.canonicalize().unwrap();
    assert_eq!(
        canon(std::path::Path::new(path).parent().unwrap()),
        canon(&fx.env.exports())
    );
    let meta = std::fs::metadata(path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(v["bytes"], meta.len());
    assert_eq!(v["vmUri"], fx.uri.as_str());
    serde_json::from_slice(&std::fs::read(path).unwrap()).expect("export é JSON válido")
}

#[tokio::test]
async fn export_har_is_har_12_with_ordered_entries() {
    let mut q1 = req("1", "POST", "https://h/a", 1);
    q1.req_body = b"in".to_vec();
    q1.resp_body = b"{\"ok\":true}".to_vec();
    q1.req_headers = vec![
        ("x-b".into(), vec!["1".into()]),
        ("x-a".into(), vec!["2".into()]),
    ];
    let q2 = req("2", "GET", "https://h/b", 2);
    let mut fx = Fx::new(vec![q2, q1]).await;
    let r = fx.c.call("export_har", json!({"vmUri": fx.uri})).await;
    let har = check_file(&fx, &r, "har");
    assert_eq!(r.v["requestCount"], 2);
    assert_eq!(r.v["state"], "live");
    assert_eq!(har["log"]["version"], "1.2");
    let e = har["log"]["entries"].as_array().unwrap();
    assert_eq!(e.len(), 2);
    assert_eq!(
        (
            e[0]["request"]["method"].clone(),
            e[0]["request"]["url"].clone()
        ),
        (json!("POST"), json!("https://h/a"))
    );
    assert_eq!(e[0]["response"]["status"], 200);
    assert_eq!(e[0]["response"]["content"]["text"], "{\"ok\":true}");
    let names: Vec<&str> = e[0]["request"]["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["x-b", "x-a"]);
}

#[tokio::test]
async fn export_har_binary_body_is_base64_in_file() {
    let mut q = req("1", "GET", "https://h/a", 1);
    q.resp_body = vec![0xff, 0xfe, 0x00];
    let mut fx = Fx::new(vec![q]).await;
    let r = fx.c.call("export_har", json!({"vmUri": fx.uri})).await;
    let har = check_file(&fx, &r, "har");
    let c = &har["log"]["entries"][0]["response"]["content"];
    assert_eq!(c["encoding"], "base64");
    assert_eq!(unb64(c["text"].as_str().unwrap()), [0xff, 0xfe, 0x00]);
}

#[tokio::test]
async fn export_har_zero_requests_still_valid_file() {
    let mut fx = Fx::new(vec![]).await;
    let r = fx.c.call("export_har", json!({"vmUri": fx.uri})).await;
    let har = check_file(&fx, &r, "har");
    assert_eq!(r.v["requestCount"], 0);
    assert_eq!(har["log"]["entries"], json!([]));
}

#[tokio::test]
async fn export_devtools_json_is_json_file_not_flutter_on_plain_dart_vm() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://h/marker-uri", 1)]).await;
    let r =
        fx.c.call("export_devtools_json", json!({"vmUri": fx.uri}))
            .await;
    let j = check_file(&fx, &r, "json");
    assert_eq!(r.v["requestCount"], 1);
    assert_eq!(j["connectedApp"]["isFlutterApp"], false);
    assert!(j.to_string().contains("https://h/marker-uri"));
}

#[tokio::test]
async fn export_devtools_json_live_flutter_vm_is_flutter_app() {
    let vm = FakeVm::start().await;
    vm.state.lock().unwrap().flutter = true;
    let mut fx = Fx::build(Env::new(), vm, vec![req("1", "GET", "https://h/a", 1)]).await;
    let r =
        fx.c.call("export_devtools_json", json!({"vmUri": fx.uri}))
            .await;
    assert_eq!(
        check_file(&fx, &r, "json")["connectedApp"]["isFlutterApp"],
        true
    );
}

#[tokio::test]
async fn export_devtools_json_pure_history_is_never_flutter() {
    let vm = FakeVm::start().await;
    vm.state.lock().unwrap().flutter = true;
    let mut fx = Fx::build(Env::new(), vm, vec![req("1", "GET", "https://h/a", 1)]).await;
    fx.to_history().await;
    let r =
        fx.c.call(
            "export_devtools_json",
            json!({"vmUri": fx.uri, "includeHistory": true}),
        )
        .await;
    assert_eq!(r.ok()["state"], "history");
    assert_eq!(
        check_file(&fx, &r, "json")["connectedApp"]["isFlutterApp"],
        false
    );
}

#[tokio::test]
async fn export_history_requires_flag_and_unknown_vm() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://h/a", 1)]).await;
    fx.to_history().await;
    let r = fx.c.call("export_har", json!({"vmUri": fx.uri})).await;
    assert_eq!(r.code(), "history_requires_flag");
    let n =
        fx.c.call("export_har", json!({"vmUri": "ws://127.0.0.1:1/x/ws"}))
            .await;
    assert_eq!(n.code(), "vm_not_found");
}

#[tokio::test]
async fn export_profile_unavailable() {
    let env = Env::new();
    let vm = FakeVm::start().await;
    vm.state.lock().unwrap().profile = false;
    let mut c = Client::spawn(&env).await;
    c.call("attach_vm", json!({"uri": vm.ws_uri()})).await.ok();
    let r = c.call("export_har", json!({"vmUri": vm.ws_uri()})).await;
    assert_eq!(r.code(), "http_profile_unavailable");
}

// ------------------------------------------------------------ delete_session

#[tokio::test]
async fn delete_session_removes_row_disconnects_and_only_its_exports() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://h/a", 1)]).await;
    let har = fx.c.call("export_har", json!({"vmUri": fx.uri})).await.ok()["path"]
        .as_str()
        .unwrap()
        .to_string();
    let dt =
        fx.c.call("export_devtools_json", json!({"vmUri": fx.uri}))
            .await
            .ok()["path"]
            .as_str()
            .unwrap()
            .to_string();
    let other_session = fx
        .env
        .exports()
        .join("dart_network_mcp_20260101T000000_deadbeef.har");
    let user_named = fx.env.exports().join("checkout_limpo.har");
    std::fs::write(&other_session, "{}").unwrap();
    std::fs::write(&user_named, "{}").unwrap();
    let r = fx.c.call("delete_session", json!({"vmUri": fx.uri})).await;
    assert_eq!(r.ok()["state"], "live");
    assert_eq!(r.v["deleted"], true);
    assert_eq!(r.v["vmUri"], fx.uri.as_str());
    assert!(!std::path::Path::new(&har).exists() && !std::path::Path::new(&dt).exists());
    assert!(
        other_session.exists() && user_named.exists(),
        "só os exports desta sessão saem"
    );
    assert_eq!(
        fx.c.call("get_session", json!({"vmUri": fx.uri}))
            .await
            .code(),
        "vm_not_found"
    );
    assert_eq!(
        fx.c.list(&fx.uri.clone(), json!({})).await.code(),
        "vm_not_found"
    );
    for _ in 0..20 {
        if fx.vm.open_conns() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("socket da VM continuou aberto após delete_session");
}

#[tokio::test]
async fn delete_session_history_reports_previous_state() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://h/a", 1)]).await;
    fx.to_history().await;
    let r = fx.c.call("delete_session", json!({"vmUri": fx.uri})).await;
    assert_eq!(r.ok()["state"], "history");
    assert_eq!(r.v["deleted"], true);
}

#[tokio::test]
async fn delete_session_unknown_is_vm_not_found() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    let r = c
        .call("delete_session", json!({"vmUri":"ws://127.0.0.1:1/x/ws"}))
        .await;
    assert_eq!(r.code(), "vm_not_found");
}

// ------------------------------------------------------------ retention

#[tokio::test]
async fn retention_default_is_7() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    assert_eq!(
        c.call("get_retention", json!({})).await.ok()["retentionDays"],
        7
    );
}

#[tokio::test]
async fn retention_set_valid_values_1_and_30_persist() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    assert_eq!(
        c.call("set_retention", json!({"days":1})).await.ok()["retentionDays"],
        1
    );
    assert_eq!(
        c.call("get_retention", json!({})).await.ok()["retentionDays"],
        1
    );
    assert_eq!(
        c.call("set_retention", json!({"days":30})).await.ok()["retentionDays"],
        30
    );
    assert_eq!(
        c.call("get_retention", json!({})).await.ok()["retentionDays"],
        30
    );
}

#[tokio::test]
async fn retention_set_zero_is_invalid_and_keeps_value() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    let r = c.call("set_retention", json!({"days":0})).await;
    assert!(r.is_error && r.code() == "invalid_params", "{}", r.v);
    assert_eq!(
        c.call("get_retention", json!({})).await.ok()["retentionDays"],
        7
    );
}

#[tokio::test]
async fn retention_set_wrong_type_is_invalid() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    let r = c.call("set_retention", json!({"days":"7"})).await;
    assert!(r.is_error && r.code() == "invalid_params", "{}", r.v);
}

#[tokio::test]
async fn retention_set_missing_days_is_invalid() {
    let env = Env::new();
    let mut c = Client::spawn(&env).await;
    let r = c.call("set_retention", json!({})).await;
    assert!(r.is_error && r.code() == "invalid_params", "{}", r.v);
}

#[tokio::test]
async fn retention_sweep_keeps_live_and_recent_history() {
    let mut fx = Fx::new(vec![req("1", "GET", "https://h/a", 1)]).await;
    fx.c.call("set_retention", json!({"days":1})).await.ok();
    let live = fx.c.sessions("live").await;
    assert!(
        live.iter().any(|s| s["vmUri"] == fx.uri.as_str()),
        "live não entra no prazo"
    );
}

// ------------------------------------------------------------ daemon único

#[tokio::test]
async fn two_proxies_share_one_daemon_and_one_socket() {
    let env = Env::new();
    let vm = FakeVm::start().await;
    vm.add(vec![req("1", "GET", "https://h/a", 1)]);
    let mut a = Client::spawn(&env).await;
    let mut b = Client::spawn(&env).await;
    let ua = a.call("attach_vm", json!({"uri": vm.ws_uri()})).await.ok()["vmUri"]
        .as_str()
        .unwrap()
        .to_string();
    let seen_by_b = b.sessions("live").await;
    assert!(
        seen_by_b.iter().any(|s| s["vmUri"] == ua.as_str()),
        "B não vê a sessão de A: {seen_by_b:?}"
    );
    let rb = b.call("attach_vm", json!({"uri": vm.ws_uri()})).await;
    assert_eq!(rb.ok()["state"], "live");
    drop(a);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let still = b.sessions("live").await;
    assert!(
        still.iter().any(|s| s["vmUri"] == ua.as_str()),
        "daemon morreu junto com o primeiro proxy"
    );
    assert_eq!(vm.accepted(), 1, "dois daemons teriam aberto dois sockets");
}
