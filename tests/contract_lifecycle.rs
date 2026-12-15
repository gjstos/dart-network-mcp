//! Contrato de ciclo de vida: cripto em repouso, chave, permissões, legado, retenção, exports, instância única, CLI.
mod common2;
use common2::*;
use serde_json::{Value, json};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

const T20: Duration = Duration::from_secs(20);

// ================================================================ fixture: tráfego capturado

struct Fixture {
    env: Env,
    live_hits: Vec<String>,
    har: PathBuf,
    devtools: PathBuf,
    key: String,
}

const NEEDLES: [&str; 5] = [
    "marker-url-9f3a",
    "api.example.test",
    "hdr-marker-77c1",
    "req-body-marker-55d2",
    "resp-body-marker-31e8",
];

/// Arquivos de <DATA> (exceto exports/, texto puro por contrato) que contêm algum marcador.
fn plaintext_hits(env: &Env) -> Vec<String> {
    let mut hits = vec![];
    for f in all_files(&env.data) {
        if f.starts_with(env.data.join("exports")) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&f) else {
            continue;
        };
        for n in NEEDLES {
            if contains(&bytes, n.as_bytes()) {
                hits.push(format!("{} contém {n}", f.display()));
            }
        }
    }
    hits
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let env = Env::new(60_000);
        let vm = FakeVm::start();
        let mut m = Mcp::start(&env);
        let a = m.tool("attach_vm", json!({"uri": vm.ws_uri}));
        assert_eq!(a["state"], "live", "attach_vm falhou: {a}");
        assert!(
            wait_until(Duration::from_secs(30), || {
                m.tool("list_requests", json!({"vmUri": vm.ws_uri}))["total"]
                    .as_i64()
                    .unwrap_or(0)
                    >= 1
            }),
            "tráfego do VM falso não foi capturado"
        );
        let r = m.tool(
            "get_request",
            json!({"vmUri": vm.ws_uri, "requestId": "req-1"}),
        );
        assert_eq!(
            r["request"]["responseBody"], MARKER.resp_body,
            "captura sem body: {r}"
        );
        let har = m.tool("export_har", json!({"vmUri": vm.ws_uri}));
        let dt = m.tool("export_devtools_json", json!({"vmUri": vm.ws_uri}));
        let live_hits = plaintext_hits(&env);
        m.close();
        env.shutdown();
        let key = env.key_hex();
        Fixture {
            har: PathBuf::from(har["path"].as_str().expect("export_har sem path")),
            devtools: PathBuf::from(dt["path"].as_str().expect("export_devtools_json sem path")),
            live_hits,
            key,
            env,
        }
    })
}

// ================================================================ (1) cripto em repouso

#[test]
fn crypto_no_plaintext_marker_in_data_dir_while_daemon_is_live() {
    assert_eq!(fixture().live_hits, Vec::<String>::new());
}

#[test]
fn crypto_no_plaintext_marker_in_data_dir_after_shutdown() {
    let f = fixture();
    assert_eq!(plaintext_hits(&f.env), Vec::<String>::new());
}

#[test]
fn crypto_open_without_key_fails() {
    let f = fixture();
    assert!(f.env.open_db("").is_err());
}

#[test]
fn crypto_open_with_wrong_key_fails() {
    let f = fixture();
    assert!(f.env.open_db(&"ab".repeat(32)).is_err());
}

#[test]
fn crypto_open_with_right_key_shows_captured_request() {
    let f = fixture();
    let db = f.env.open_db(&f.key).unwrap();
    let n: i64 = db
        .query_row("SELECT count(*) FROM requests", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
}

// ================================================================ (2) chave

#[test]
fn key_file_is_created_0600_when_missing_and_no_database() {
    let env = Env::new(60_000);
    assert!(!env.key_file.exists());
    let mut d = env.spawn_daemon();
    env.wait_daemon_json(d.id());
    assert!(env.key_file.exists());
    assert_eq!(mode(&env.key_file), 0o600);
    env.shutdown();
    let _ = d.wait();
}

#[test]
fn key_missing_with_existing_database_fails_without_creating_key_or_touching_db() {
    let f = fixture();
    let env = Env::new(60_000);
    std::fs::create_dir_all(&env.data).unwrap();
    let db = env.data.join("network.sqlite");
    std::fs::copy(f.env.data.join("network.sqlite"), &db).unwrap();
    let before = sha256_hex(&std::fs::read(&db).unwrap());
    let mut d = env.spawn_daemon();
    let end = std::time::Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(s) = d.try_wait().unwrap() {
            break Some(s);
        }
        if std::time::Instant::now() > end {
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if status.is_none() {
        let _ = d.kill();
        let _ = d.wait();
    }
    let status = status.expect("daemon deveria sair com erro, mas continuou rodando");
    assert!(!status.success(), "saiu com sucesso sem chave");
    // O contrato exige erro claro, não o canal: vale stderr ou daemon.log.
    let err = std::fs::read_to_string(env.root.join("daemon.stdio")).unwrap_or_default()
        + &std::fs::read_to_string(env.data.join("daemon.log")).unwrap_or_default();
    assert!(!err.trim().is_empty(), "erro sem mensagem");
    assert!(
        !env.key_file.exists(),
        "criou chave nova por cima do banco existente"
    );
    assert_eq!(
        sha256_hex(&std::fs::read(&db).unwrap()),
        before,
        "banco foi alterado"
    );
}

// ================================================================ (3) permissões

#[test]
fn perms_data_dir_0700_daemon_files_0600_and_runtime_rust() {
    let env = Env::new(60_000);
    let mut d = env.spawn_daemon();
    let j = env.wait_daemon_json(d.id());
    assert_eq!(j["runtime"], "rust");
    assert_eq!(mode(&env.data), 0o700);
    assert_eq!(mode(&env.data.join("daemon.json")), 0o600);
    assert_eq!(mode(&env.data.join("daemon.log")), 0o600);
    env.shutdown();
    let _ = d.wait();
}

#[test]
fn perms_exports_are_0600() {
    let f = fixture();
    assert_eq!(mode(&f.har), 0o600);
    assert_eq!(mode(&f.devtools), 0o600);
}

// ================================================================ (4) migração de legado

const VM: &str = "ws://127.0.0.1:1/legacy=/ws";

fn start_and_wait_json(env: &Env) -> std::process::Child {
    let d = env.spawn_daemon();
    env.wait_daemon_json(d.id());
    d
}

fn stop(env: &Env, mut d: std::process::Child) {
    env.shutdown();
    let _ = d.wait();
}

#[test]
fn legacy_plaintext_database_becomes_encrypted_preserving_content() {
    let env = Env::new(60_000);
    let key = write_key(&env);
    let uv = 0;
    {
        let c = seed_db(&env, "", uv);
        add_session(&c, VM, "history", Some(now_us() - 3_600_000_000));
        let hp = blob_path(VM, 111, "r1", "headers.json");
        let rs = blob_path(VM, 111, "r1", "response.body");
        add_request(&c, VM, "r1", 111, &hp, None, Some(&rs));
        add_blob(&c, &hp, b"{}");
        add_blob(&c, &rs, b"legacy-plain-marker");
    }
    let header = std::fs::read(env.data.join("network.sqlite")).unwrap();
    assert!(
        header.starts_with(b"SQLite format 3\0"),
        "pré-condição: banco de teste deveria ser texto puro"
    );
    let d = start_and_wait_json(&env);
    let ok = wait_until(T20, || {
        std::fs::read(env.data.join("network.sqlite"))
            .map(|b| !b.starts_with(b"SQLite format 3\0"))
            .unwrap_or(false)
    });
    assert!(ok, "banco continuou em texto puro");
    env.shutdown();
    let raw = std::fs::read(env.data.join("network.sqlite")).unwrap();
    assert!(!contains(&raw, b"legacy-plain-marker"));
    let db = env.open_db(&key).unwrap();
    let app: String = db
        .query_row("SELECT app_name FROM sessions WHERE vm_uri=?1", [VM], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(app, "legacyapp");
    let body: Vec<u8> = db
        .query_row(
            "SELECT data FROM blobs WHERE path=?1",
            [blob_path(VM, 111, "r1", "response.body")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(body, b"legacy-plain-marker");
    let n: i64 = db
        .query_row("SELECT count(*) FROM requests", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
    stop(&env, d);
}

struct BodiesScenario {
    env: Env,
    key: String,
    outside: PathBuf,
    h1: PathBuf,
    h2: PathBuf,
}

const H1: &[u8] = b"{\"h1\":[\"v\"]}";
const B1: &[u8] = b"response-body-one";

fn seed_bodies_scenario() -> BodiesScenario {
    let env = Env::new(60_000);
    let key = write_key(&env);
    let c = seed_db(&env, &key, 0);
    add_session(&c, VM, "history", Some(now_us() - 3_600_000_000));
    let bodies = env.data.join("bodies");
    let h1 = bodies.join("aaa");
    let h2 = bodies.join("bbb");
    let h3 = bodies.join("ccc");
    for d in [&h1, &h2, &h3] {
        std::fs::create_dir_all(d).unwrap();
    }
    // r1: tudo dentro de bodies/
    std::fs::write(h1.join("r1.headers.json"), H1).unwrap();
    std::fs::write(h1.join("r1.response.body"), B1).unwrap();
    add_request(
        &c,
        VM,
        "r1",
        111,
        h1.join("r1.headers.json").to_str().unwrap(),
        None,
        Some(h1.join("r1.response.body").to_str().unwrap()),
    );
    // r2: body fora de bodies/ (nunca pode ser apagado)
    let outside = env.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let outside_file = outside.join("secret.body");
    std::fs::write(&outside_file, b"fora-de-bodies").unwrap();
    std::fs::write(h2.join("r2.headers.json"), b"{}").unwrap();
    add_request(
        &c,
        VM,
        "r2",
        222,
        h2.join("r2.headers.json").to_str().unwrap(),
        None,
        Some(outside_file.to_str().unwrap()),
    );
    // r3: arquivo ausente conta como falha, sem derrubar o daemon
    add_request(
        &c,
        VM,
        "r3",
        333,
        h3.join("r3.headers.json").to_str().unwrap(),
        None,
        None,
    );
    // órfão
    std::fs::write(h3.join("orphan.response.body"), b"orfao").unwrap();
    BodiesScenario {
        env,
        key,
        outside: outside_file,
        h1,
        h2,
    }
}

fn wait_bodies_migrated(s: &BodiesScenario) {
    assert!(
        wait_until(Duration::from_secs(30), || !s.h1.exists()),
        "diretório migrado de bodies/ não foi apagado"
    );
}

#[test]
fn legacy_body_files_inside_bodies_are_copied_to_blobs_then_deleted() {
    let s = seed_bodies_scenario();
    let d = start_and_wait_json(&s.env);
    wait_bodies_migrated(&s);
    assert!(!s.h2.join("r2.headers.json").exists());
    s.env.shutdown();
    let db = s.env.open_db(&s.key).unwrap();
    let get = |p: String| -> Option<Vec<u8>> {
        db.query_row("SELECT data FROM blobs WHERE path=?1", [p], |r| r.get(0))
            .ok()
    };
    assert_eq!(
        get(blob_path(VM, 111, "r1", "headers.json")).as_deref(),
        Some(H1)
    );
    assert_eq!(
        get(blob_path(VM, 111, "r1", "response.body")).as_deref(),
        Some(B1)
    );
    let hp: String = db
        .query_row(
            "SELECT headers_path FROM requests WHERE request_id='r1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hp, blob_path(VM, 111, "r1", "headers.json"));
    stop(&s.env, d);
}

#[test]
fn legacy_file_outside_bodies_referenced_by_path_is_never_deleted() {
    let s = seed_bodies_scenario();
    let d = start_and_wait_json(&s.env);
    wait_bodies_migrated(&s);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(std::fs::read(&s.outside).unwrap(), b"fora-de-bodies");
    stop(&s.env, d);
}

#[test]
fn legacy_missing_file_counts_as_failure_without_killing_the_daemon() {
    let s = seed_bodies_scenario();
    let mut d = start_and_wait_json(&s.env);
    wait_bodies_migrated(&s);
    assert!(
        d.try_wait().unwrap().is_none(),
        "daemon caiu com arquivo ausente"
    );
    let pid = s.env.daemon_json().unwrap()["pid"].as_i64().unwrap() as i32;
    assert!(pid_alive(pid));
    stop(&s.env, d);
}

#[test]
fn legacy_orphan_files_in_bodies_are_deleted_but_data_dir_siblings_stay() {
    let env = Env::new(60_000);
    let key = write_key(&env);
    drop(seed_db(&env, &key, 0));
    let orphan_dir = env.data.join("bodies").join("zzz");
    std::fs::create_dir_all(&orphan_dir).unwrap();
    let orphan = orphan_dir.join("lost.response.body");
    std::fs::write(&orphan, b"orfao").unwrap();
    let notes = env.data.join("notes.txt");
    std::fs::write(&notes, b"meu").unwrap();
    let d = start_and_wait_json(&env);
    assert!(
        wait_until(Duration::from_secs(30), || !orphan.exists()),
        "órfão não foi apagado"
    );
    assert!(notes.exists(), "apagou arquivo fora de bodies/");
    stop(&env, d);
}

fn logical_state(s: &BodiesScenario) -> (Vec<String>, Vec<String>) {
    let db = s.env.open_db(&s.key).unwrap();
    let mut files: Vec<String> = all_files(&s.env.data)
        .into_iter()
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy().to_string();
            !n.starts_with("daemon.") && !n.starts_with("network.sqlite")
        })
        .map(|p| p.display().to_string())
        .collect();
    files.sort();
    (dump_tables(&db), files)
}

#[test]
fn legacy_migration_is_idempotent_on_second_start() {
    let s = seed_bodies_scenario();
    let d = start_and_wait_json(&s.env);
    wait_bodies_migrated(&s);
    stop(&s.env, d);
    let first = logical_state(&s);
    let d = start_and_wait_json(&s.env);
    std::thread::sleep(Duration::from_secs(4));
    stop(&s.env, d);
    assert_eq!(logical_state(&s), first);
}

fn assert_unreadable_is_moved(setup: impl FnOnce(&Env) -> Vec<u8>) {
    let env = Env::new(60_000);
    let key = write_key(&env);
    std::fs::create_dir_all(&env.data).unwrap();
    std::fs::set_permissions(&env.data, std::fs::Permissions::from_mode(0o700)).unwrap();
    let original = setup(&env);
    let d = env.spawn_daemon();
    let moved = env.data.join("network.sqlite.unreadable");
    assert!(
        wait_until(T20, || moved.exists()),
        "banco ilegível não foi movido"
    );
    assert_eq!(
        std::fs::read(&moved).unwrap(),
        original,
        "o original foi alterado"
    );
    assert!(
        wait_until(T20, || env.open_db(&key).is_ok()),
        "banco novo não abre com a chave"
    );
    env.wait_daemon_json(d.id());
    stop(&env, d);
}

#[test]
fn legacy_garbage_database_is_moved_to_unreadable_and_a_new_one_is_created() {
    assert_unreadable_is_moved(|env| {
        let mut junk = vec![0u8; 8192];
        getrandom::fill(&mut junk).unwrap();
        std::fs::write(env.data.join("network.sqlite"), &junk).unwrap();
        junk
    });
}

#[test]
fn legacy_database_encrypted_with_another_key_is_moved_to_unreadable() {
    assert_unreadable_is_moved(|env| {
        let other = "cd".repeat(32);
        drop(seed_db(env, &other, 0));
        std::fs::read(env.data.join("network.sqlite")).unwrap()
    });
}

// ================================================================ (5) retenção

fn exports_name(vm: &str, ts_us: i64) -> String {
    format!(
        "dart_network_mcp_{}_{}.har",
        local_stamp(ts_us / 1_000_000),
        sha1_8(vm)
    )
}

fn local_stamp(secs: i64) -> String {
    unsafe {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

fn touch(p: &std::path::Path, age_secs: i64) {
    let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(age_secs.max(0) as u64))
        .unwrap();
}

#[test]
fn retention_sweep_deletes_expired_history_with_blobs_rows_and_exports_keeps_the_rest() {
    let env = Env::new(60_000);
    let key = write_key(&env);
    let (_, uv) = fresh_schema();
    let now = now_us();
    let vm = |n: &str| format!("ws://127.0.0.1:1/{n}=/ws");
    let (old, over, under, live, fresh) =
        (vm("old"), vm("over"), vm("under"), vm("live"), vm("fresh"));
    {
        let c = seed_db(&env, &key, uv);
        // fronteira de 7 dias: exatamente no limite expira; 120 s antes dele fica.
        add_session(&c, &old, "history", Some(now - 8 * DAY_US));
        add_session(&c, &over, "history", Some(now - 7 * DAY_US));
        add_session(&c, &under, "history", Some(now - 7 * DAY_US + 120_000_000));
        add_session(&c, &live, "live", None);
        add_session(&c, &fresh, "history", Some(now - DAY_US));
        for v in [&old, &over, &under, &live, &fresh] {
            let hp = blob_path(v, 1, "r", "headers.json");
            add_request(&c, v, "r", 1, &hp, None, None);
            add_blob(&c, &hp, b"{}");
        }
    }
    std::fs::create_dir_all(env.data.join("exports")).unwrap();
    let mk = |v: &str| {
        let p = env.data.join("exports").join(exports_name(v, now));
        std::fs::write(&p, b"{}").unwrap();
        p
    };
    let (e_old, e_over, e_under, e_other) = (
        mk(&old),
        mk(&over),
        mk(&under),
        mk("ws://127.0.0.1:1/other=/ws"),
    );
    let d = start_and_wait_json(&env);
    assert!(
        wait_until(Duration::from_secs(30), || {
            env.open_db(&key)
                .and_then(|db| {
                    db.query_row(
                        "SELECT count(*) FROM sessions WHERE vm_uri=?1",
                        [&old],
                        |r| r.get::<_, i64>(0),
                    )
                })
                .map(|n| n == 0)
                .unwrap_or(false)
        }),
        "sessão history vencida não foi apagada no sweep inicial"
    );
    env.shutdown();
    let db = env.open_db(&key).unwrap();
    let has = |v: &String| -> (i64, i64, i64) {
        let s = db
            .query_row("SELECT count(*) FROM sessions WHERE vm_uri=?1", [v], |r| {
                r.get(0)
            })
            .unwrap();
        let q = db
            .query_row("SELECT count(*) FROM requests WHERE vm_uri=?1", [v], |r| {
                r.get(0)
            })
            .unwrap();
        let b = db
            .query_row(
                "SELECT count(*) FROM blobs WHERE path LIKE ?1",
                [format!("blob:{}/%", sha256_hex(v.as_bytes()))],
                |r| r.get(0),
            )
            .unwrap();
        (s, q, b)
    };
    assert_eq!(has(&old), (0, 0, 0), "8 dias deveria expirar");
    assert_eq!(has(&over), (0, 0, 0), "exatamente 7 dias deveria expirar");
    assert_eq!(has(&under), (1, 1, 1), "7 dias menos 120 s deveria ficar");
    assert_eq!(has(&fresh), (1, 1, 1));
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sessions WHERE vm_uri=?1",
            [&live],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1,
        "sessão live foi apagada"
    );
    assert!(
        !e_old.exists() && !e_over.exists(),
        "exports da sessão expirada ficaram"
    );
    assert!(
        e_under.exists() && e_other.exists(),
        "export de sessão que ficou foi apagado"
    );
    stop(&env, d);
}

// ================================================================ (6) exports com 24 h

#[test]
fn exports_sweep_deletes_generated_names_at_24h_and_never_other_names() {
    let env = Env::new(60_000);
    let key = write_key(&env);
    let (_, uv) = fresh_schema();
    drop(seed_db(&env, &key, uv));
    let ex = env.data.join("exports");
    std::fs::create_dir_all(&ex).unwrap();
    let now = now_us() / 1_000_000;
    let mk = |name: String, age: i64| {
        let p = ex.join(name);
        std::fs::write(&p, b"{}").unwrap();
        touch(&p, age);
        p
    };
    let h = 3600;
    let g_old = mk(
        format!(
            "dart_network_mcp_{}_aaaaaaaa.har",
            local_stamp(now - 25 * h)
        ),
        25 * h,
    );
    // fronteira: exatamente 24 h expira; 120 s antes fica.
    let g_edge = mk(
        format!(
            "dart_network_mcp_{}_bbbbbbbb.json",
            local_stamp(now - 24 * h)
        ),
        24 * h,
    );
    let g_young = mk(
        format!(
            "dart_network_mcp_{}_cccccccc.har",
            local_stamp(now - 24 * h + 120)
        ),
        24 * h - 120,
    );
    let u1 = mk("checkout_limpo.har".into(), 30 * 24 * h);
    let u2 = mk(
        format!(
            "meu_dart_network_mcp_{}_dddddddd.har",
            local_stamp(now - 30 * 24 * h)
        ),
        30 * 24 * h,
    );
    let d = start_and_wait_json(&env);
    assert!(
        wait_until(Duration::from_secs(30), || !g_old.exists()),
        "export gerado com 25 h não foi apagado"
    );
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        !g_edge.exists(),
        "export com exatamente 24 h deveria ser apagado"
    );
    assert!(g_young.exists(), "export com 24 h menos 120 s foi apagado");
    assert!(
        u1.exists() && u2.exists(),
        "arquivo com outro nome foi apagado"
    );
    stop(&env, d);
}

// ================================================================ (7) instância única

fn handshake_build(env: &Env) -> (u16, String, String) {
    let j = env.daemon_json().unwrap();
    (
        j["port"].as_u64().unwrap() as u16,
        j["token"].as_str().unwrap().to_string(),
        j["build"].as_str().unwrap().to_string(),
    )
}

#[test]
fn single_instance_two_proxies_share_one_daemon_and_it_exits_after_the_last_client() {
    let env = Env::new(2500);
    let mut a = Mcp::start(&env);
    let j1 = env.daemon_json().expect("proxy não subiu o daemon");
    let mut b = Mcp::start(&env);
    let j2 = env.daemon_json().unwrap();
    assert_eq!(j1["pid"], j2["pid"], "segundo proxy criou outro daemon");
    assert_eq!(j1["token"], j2["token"]);
    assert!(a.tool("list_sessions", json!({})).get("sessions").is_some());
    assert!(b.tool("list_sessions", json!({})).get("sessions").is_some());
    let pid = j1["pid"].as_i64().unwrap() as i32;
    a.close();
    std::thread::sleep(Duration::from_millis(500));
    assert!(pid_alive(pid), "daemon saiu com cliente ainda conectado");
    b.close();
    assert!(
        wait_until(Duration::from_secs(20), || !pid_alive(pid)),
        "daemon não saiu após o último cliente"
    );
}

#[test]
fn single_instance_second_daemon_on_same_data_dir_does_not_replace_the_first() {
    let env = Env::new(60_000);
    let mut d1 = env.spawn_daemon();
    let j1 = env.wait_daemon_json(d1.id());
    let mut d2 = env.spawn_daemon();
    let end = std::time::Instant::now() + Duration::from_secs(15);
    while d2.try_wait().unwrap().is_none() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    let exited = d2.try_wait().unwrap().is_some();
    if !exited {
        let _ = d2.kill();
        let _ = d2.wait();
    }
    assert!(exited, "segundo daemon ficou de pé no mesmo diretório");
    assert_eq!(env.daemon_json().unwrap()["pid"], j1["pid"]);
    assert!(pid_alive(d1.id() as i32));
    env.shutdown();
    let _ = d1.wait();
}

#[test]
fn handshake_wrong_token_closes_without_reply_and_divergent_build_replies_ok_false() {
    let env = Env::new(60_000);
    let mut d = env.spawn_daemon();
    env.wait_daemon_json(d.id());
    let (port, token, build) = handshake_build(&env);
    let r = send_line(port, &json!({"token": "errado", "build": build})).unwrap();
    assert_eq!(r, "", "token errado recebeu resposta");
    let r = send_line(port, &json!({"token": token, "build": "outro-build"})).unwrap();
    let v: Value = serde_json::from_str(r.trim()).unwrap_or(Value::Null);
    assert_eq!(v["ok"], json!(false), "build divergente: {r:?}");
    let r = send_line(port, &json!({"token": token, "build": build})).unwrap();
    let v: Value = serde_json::from_str(r.trim()).unwrap_or(Value::Null);
    assert_eq!(v["ok"], json!(true), "build igual: {r:?}");
    assert!(d.try_wait().unwrap().is_none());
    env.shutdown();
    let _ = d.wait();
}

#[test]
fn shutdown_without_runtime_is_ignored() {
    let env = Env::new(60_000);
    let mut d = env.spawn_daemon();
    env.wait_daemon_json(d.id());
    let (port, token, build) = handshake_build(&env);
    let _ = send_line(
        port,
        &json!({"token": token, "build": "x", "shutdown": true}),
    );
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        d.try_wait().unwrap().is_none(),
        "shutdown sem runtime derrubou o daemon"
    );
    let r = send_line(port, &json!({"token": token, "build": build})).unwrap();
    assert!(r.contains("true"), "daemon deixou de responder: {r:?}");
    env.shutdown();
    let _ = d.wait();
}

#[test]
fn shutdown_with_runtime_rust_stops_the_daemon() {
    let env = Env::new(60_000);
    let mut d = env.spawn_daemon();
    env.wait_daemon_json(d.id());
    let (port, token, _) = handshake_build(&env);
    let _ = send_line(
        port,
        &json!({"token": token, "build": "x", "shutdown": true, "runtime": "rust"}),
    );
    let end = std::time::Instant::now() + Duration::from_secs(15);
    while d.try_wait().unwrap().is_none() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        d.try_wait().unwrap().is_some(),
        "daemon não saiu no shutdown com runtime"
    );
}

// ---- takeover: só contra processos que o teste cria

fn spawn_sleeper() -> std::process::Child {
    std::process::Command::new("sleep")
        .arg("300")
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn takeover_sends_token_shutdown_to_a_registered_non_rust_daemon_and_exits_0() {
    let env = Env::new(60_000);
    std::fs::create_dir_all(&env.data).unwrap();
    let mut legacy = spawn_sleeper();
    let lpid = legacy.id();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::fs::write(
        env.data.join("daemon.json"),
        json!({"pid": lpid, "port": port, "token": "tok-legacy", "build": "dart-fake-build"})
            .to_string(),
    )
    .unwrap();
    let h = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        let (mut s, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(s.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        let _ = s.write_all(b"{\"ok\":true}\n");
        // simula o Dart fechando depois do shutdown
        unsafe { libc::kill(lpid as i32, libc::SIGTERM) };
        line
    });
    let mut c = env.cmd();
    c.arg("--takeover")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = c.spawn().unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    let st = child.try_wait().unwrap();
    if st.is_none() {
        let _ = child.kill();
    }
    let _ = legacy.kill();
    let _ = legacy.wait();
    let line = h.join().unwrap();
    let v: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
    assert_eq!(v["token"], "tok-legacy", "pedido recebido: {line:?}");
    assert_eq!(v["shutdown"], json!(true), "pedido recebido: {line:?}");
    assert!(st.expect("--takeover não terminou").success());
}

#[test]
fn takeover_does_not_kill_a_pid_that_is_not_the_mcp_binary() {
    let env = Env::new(60_000);
    std::fs::create_dir_all(&env.data).unwrap();
    let mut other = spawn_sleeper();
    let dead_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(
        env.data.join("daemon.json"),
        json!({"pid": other.id(), "port": dead_port, "token": "t", "build": "dart-fake-build"})
            .to_string(),
    )
    .unwrap();
    let mut c = env.cmd();
    c.arg("--takeover")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = c.spawn().unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(40);
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
    let alive = other.try_wait().unwrap().is_none();
    let _ = other.kill();
    let _ = other.wait();
    assert!(alive, "matou um processo que não é o binário do MCP");
}

// ================================================================ (8) CLI

#[test]
fn cli_version_prints_name_and_semver_and_touches_nothing() {
    let env = Env::new(60_000);
    let out = env.cmd().arg("--version").output().unwrap();
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    let parts: Vec<&str> = s.trim().split(' ').collect();
    assert_eq!(parts[0], "dart_network_mcp", "saída: {s:?}");
    assert_eq!(parts[1].split('.').count(), 3, "saída: {s:?}");
    assert!(!env.data.exists() && !env.key_file.exists());
}

#[test]
fn cli_help_exit_0_lists_every_command_and_touches_nothing() {
    let env = Env::new(60_000);
    let out = env.cmd().arg("--help").output().unwrap();
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    for f in [
        "--daemon",
        "--takeover",
        "--upgrade",
        "--check-update",
        "--version",
    ] {
        assert!(s.contains(f), "ajuda sem {f}: {s}");
    }
    assert!(!env.data.exists() && !env.key_file.exists());
}

#[test]
fn cli_check_update_without_network_fails_cleanly_and_touches_nothing() {
    let env = Env::new(60_000);
    let out = env
        .cmd()
        .arg("--check-update")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("https_proxy", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "sem rede deveria sair com 1");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("panicked"), "entrou em pânico: {err}");
    assert!(!env.data.exists() && !env.key_file.exists());
}
