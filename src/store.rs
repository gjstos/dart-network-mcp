//! Encrypted store: API mirrors Dart `SessionStore` + `BlobTrafficFiles` 1:1 (snake_case).
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

pub const DEFAULT_RETENTION_DAYS: i64 = 7;

const BLOB_PREFIX: &str = "blob:";
const LEGACY_BATCH_BYTES: usize = 32 * 1024 * 1024;
const LEGACY_ROWS_WHERE: &str = "(headers_path NOT LIKE 'blob:%' OR request_body_path NOT LIKE 'blob:%' \
     OR response_body_path NOT LIKE 'blob:%')";

#[derive(Debug)]
pub enum StoreError {
    /// Wrong key, or file is not a database readable with this key.
    Key(String),
    Db(String),
    Io(String),
}
impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for StoreError {}
impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Db(e.to_string())
    }
}
impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e.to_string())
    }
}
pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Debug, PartialEq)]
pub struct SessionRecord {
    pub vm_uri: String,
    pub state: String, // "live" | "history"
    pub app_name: String,
    pub isolate_ids: Vec<String>,
    pub started_at: i64, // microseconds since epoch
    pub disconnected_at: Option<i64>,
    pub disconnect_reason: Option<String>,
    pub http_profile_available: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RequestRecord {
    pub vm_uri: String,
    pub request_id: String,
    pub isolate_id: String,
    pub method: String,
    pub uri: String,
    pub start_time: i64,
    pub end_time: Option<i64>,
    pub status_code: Option<i64>,
    pub reason_phrase: Option<String>,
    pub headers_path: String,
    pub request_body_path: Option<String>,
    pub response_body_path: Option<String>,
    pub request_body_size: i64,
    pub response_body_size: i64,
    pub body_unavailable: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct RequestFilter {
    pub method: Option<String>,
    pub status: Option<i64>,
    pub url_contains: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct HeaderMaps {
    pub request_headers: Vec<(String, String)>,
    pub response_headers: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct WrittenTraffic {
    pub headers_path: String,
    pub request_body_path: Option<String>,
    pub response_body_path: Option<String>,
    pub request_body_size: i64,
    pub response_body_size: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LegacyMigrationReport {
    pub migrated: usize,
    pub failed: usize,
    pub missing: usize,
    pub orphans_deleted: usize,
}

pub struct Store {
    db: Mutex<Connection>,
    data_dir: PathBuf,
}

pub fn sha_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// Raw-key text SQLCipher parses as a 256-bit key (no KDF).
fn key_text(key: &[u8; 32]) -> String {
    format!("x'{}'", hex::encode(key))
}

fn open_keyed(path: &Path, key: &[u8; 32]) -> rusqlite::Result<Connection> {
    let db = Connection::open(path)?;
    db.pragma_update(None, "key", key_text(key))?;
    db.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
        r.get::<_, i64>(0)
    })?;
    Ok(db)
}

/// True for a database without encryption, which therefore never had a key.
pub(crate) fn can_read_plaintext(path: &Path) -> bool {
    Connection::open(path)
        .and_then(|db| {
            db.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })
        })
        .is_ok()
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn file_non_empty(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

/// Re-encrypts a plaintext database as SQLCipher 4 beside the original and swaps the files.
fn convert_plaintext(path: &Path, key: &[u8; 32]) -> Result<()> {
    let tmp = sidecar(path, ".enc-tmp");
    let bak = sidecar(path, ".bak");
    let _ = fs::remove_file(&tmp);
    {
        let db = Connection::open(path)?;
        // WAL content must be in the main file before export reads it.
        let _ = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let tmp_text = tmp.to_string_lossy().into_owned();
        let result = (|| -> rusqlite::Result<()> {
            db.execute(
                "ATTACH DATABASE ?1 AS enc KEY ?2",
                params![tmp_text, key_text(key)],
            )?;
            db.query_row("SELECT sqlcipher_export('enc')", [], |_| Ok(()))?;
            db.execute_batch(&format!("PRAGMA enc.user_version = {version}"))?;
            db.execute_batch("DETACH DATABASE enc")?;
            Ok(())
        })();
        if let Err(e) = result {
            drop(db);
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
    }
    let _ = fs::remove_file(&bak);
    fs::rename(path, &bak)?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::rename(&bak, path);
        return Err(e.into());
    }
    match open_keyed(path, key) {
        Ok(db) => {
            drop(db);
            // The .bak only lives until the new file proves readable.
            let _ = fs::remove_file(&bak);
            let _ = fs::remove_file(sidecar(path, "-wal"));
            let _ = fs::remove_file(sidecar(path, "-shm"));
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(path);
            let _ = fs::rename(&bak, path);
            Err(StoreError::Db(format!(
                "plaintext conversion failed validation: {e}"
            )))
        }
    }
}

/// Moves an unreadable database (and WAL/SHM) aside without deleting it.
fn quarantine(path: &Path) -> Result<PathBuf> {
    let mut target = sidecar(path, ".unreadable");
    let mut n = 1;
    while target.exists() {
        target = sidecar(path, &format!(".unreadable.{n}"));
        n += 1;
    }
    fs::rename(path, &target)?;
    for suffix in ["-wal", "-shm"] {
        let side = sidecar(path, suffix);
        if side.exists() {
            let _ = fs::rename(&side, sidecar(&target, suffix));
        }
    }
    Ok(target)
}

fn normalize_abs(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
}

/// Deletes a regular file only when it lives (symlinks resolved) under `bodies_dir`.
fn delete_inside_bodies(path: &Path, bodies_dir: &Path) -> bool {
    let n = normalize_abs(path);
    if n == bodies_dir || !n.starts_with(bodies_dir) {
        return false;
    }
    match fs::symlink_metadata(&n) {
        Ok(m) if m.file_type().is_file() => {}
        _ => return false,
    }
    // A symlinked directory inside bodies would otherwise let a lexical match escape it.
    let inside = match (
        n.parent().map(fs::canonicalize),
        fs::canonicalize(bodies_dir),
    ) {
        (Some(Ok(parent)), Ok(root)) => parent.starts_with(&root),
        _ => false,
    };
    inside && fs::remove_file(&n).is_ok()
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

const SESSION_COLS: &str = "vm_uri, state, app_name, isolate_ids, started_at, disconnected_at, \
     disconnect_reason, http_profile_available";

fn session_from_row(r: &Row) -> rusqlite::Result<SessionRecord> {
    let ids: String = r.get("isolate_ids")?;
    let isolate_ids: Vec<String> = serde_json::from_str(&ids).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(SessionRecord {
        vm_uri: r.get("vm_uri")?,
        state: r.get("state")?,
        app_name: r.get("app_name")?,
        isolate_ids,
        started_at: r.get("started_at")?,
        disconnected_at: r.get("disconnected_at")?,
        disconnect_reason: r.get("disconnect_reason")?,
        http_profile_available: r.get::<_, i64>("http_profile_available")? == 1,
    })
}

fn request_from_row(r: &Row) -> rusqlite::Result<RequestRecord> {
    Ok(RequestRecord {
        vm_uri: r.get("vm_uri")?,
        request_id: r.get("request_id")?,
        isolate_id: r.get("isolate_id")?,
        method: r.get("method")?,
        uri: r.get("uri")?,
        start_time: r.get("start_time")?,
        end_time: r.get("end_time")?,
        status_code: r.get("status_code")?,
        reason_phrase: r.get("reason_phrase")?,
        headers_path: r.get("headers_path")?,
        request_body_path: r.get("request_body_path")?,
        response_body_path: r.get("response_body_path")?,
        request_body_size: r.get("request_body_size")?,
        response_body_size: r.get("response_body_size")?,
        body_unavailable: r.get::<_, i64>("body_unavailable")? == 1,
        error: r.get("error")?,
    })
}

fn filter_sql(vm_uri: &str, f: &RequestFilter) -> (String, Vec<rusqlite::types::Value>) {
    use rusqlite::types::Value as V;
    let mut conds = vec!["vm_uri = ?".to_string()];
    let mut args = vec![V::Text(vm_uri.to_string())];
    if let Some(m) = &f.method {
        conds.push("method = ?".into());
        args.push(V::Text(m.clone()));
    }
    if let Some(s) = f.status {
        conds.push("status_code = ?".into());
        args.push(V::Integer(s));
    }
    if let Some(u) = &f.url_contains {
        conds.push("uri LIKE ? ESCAPE '\\'".into());
        args.push(V::Text(format!("%{}%", escape_like(u))));
    }
    (conds.join(" AND "), args)
}

fn blob_stem(vm_uri: &str, request_id: &str, start_time: i64) -> String {
    format!(
        "{BLOB_PREFIX}{}/{start_time}_{}",
        sha_hex(vm_uri),
        sha_hex(request_id)
    )
}

fn put_blob(db: &Connection, path: &str, data: &[u8]) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO blobs(path, data) VALUES (?1, ?2)",
        params![path, data],
    )?;
    Ok(())
}

fn get_blob(db: &Connection, path: &str) -> Option<Vec<u8>> {
    db.query_row("SELECT data FROM blobs WHERE path = ?1", [path], |r| {
        r.get::<_, Vec<u8>>(0)
    })
    .optional()
    .ok()
    .flatten()
}

/// Insertion-ordered JSON object (serde_json `preserve_order`), as Dart's LinkedHashMap.
pub fn headers_json(h: &[(String, String)]) -> Value {
    Value::Object(
        h.iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect(),
    )
}

/// Mirrors Dart `mapOf`: any non-string value makes the whole document read as empty.
fn parse_headers(bytes: &[u8]) -> HeaderMaps {
    fn map_of(doc: &serde_json::Map<String, Value>, key: &str) -> Option<Vec<(String, String)>> {
        match doc.get(key) {
            None | Some(Value::Null) => Some(Vec::new()),
            Some(Value::Object(o)) => o
                .iter()
                .map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect(),
            _ => None,
        }
    }
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(bytes) else {
        return HeaderMaps::default();
    };
    match (
        map_of(&doc, "requestHeaders"),
        map_of(&doc, "responseHeaders"),
    ) {
        (Some(request_headers), Some(response_headers)) => HeaderMaps {
            request_headers,
            response_headers,
        },
        _ => HeaderMaps::default(),
    }
}

struct LegacyCopy {
    column: &'static str,
    blob_path: String,
    data: Vec<u8>,
    source: PathBuf,
}

enum RowOutcome {
    Migrated,
    Failed,
    Missing,
}

struct LegacyRow {
    rid: i64,
    vm_uri: String,
    request_id: String,
    start_time: i64,
    headers_path: String,
    request_body_path: Option<String>,
    response_body_path: Option<String>,
}

impl Store {
    /// Opens (creating if needed) the SQLCipher-4 database with a raw 256-bit key.
    /// A plaintext file is converted in place; an undecryptable file is a `StoreError::Key`
    /// (a wrong key and the old ChaCha20 format look the same, see `open_or_quarantine`).
    pub fn open(database_path: &Path, data_dir: &Path, key: &[u8; 32]) -> Result<Store> {
        if let Some(parent) = database_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let existed = file_non_empty(database_path);
        let db = match open_keyed(database_path, key) {
            Ok(db) => db,
            Err(e) if !existed => return Err(e.into()),
            Err(_) => {
                if !can_read_plaintext(database_path) {
                    return Err(StoreError::Key(format!(
                        "wrong key or not a database: {}",
                        database_path.display()
                    )));
                }
                convert_plaintext(database_path, key)?;
                open_keyed(database_path, key)?
            }
        };
        Self::init(db, data_dir)
    }

    /// Like `open`, but a file that opens neither with the key nor in plaintext is moved to
    /// `<db>.unreadable` (kept, never deleted) and a fresh database is created.
    pub fn open_or_quarantine(
        database_path: &Path,
        data_dir: &Path,
        key: &[u8; 32],
    ) -> Result<Store> {
        match Self::open(database_path, data_dir, key) {
            Err(StoreError::Key(msg)) => {
                let moved = quarantine(database_path)?;
                eprintln!(
                    "dart-network-mcp: {msg}; moved to {} and starting a new database",
                    moved.display()
                );
                Self::open(database_path, data_dir, key)
            }
            other => other,
        }
    }

    fn init(db: Connection, data_dir: &Path) -> Result<Store> {
        db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0))?;
        db.busy_timeout(std::time::Duration::from_millis(5000))?;
        db.execute_batch("PRAGMA foreign_keys=ON")?;
        // Tables from before blobs carried `raw_json` request columns; that format is not migrated.
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS blobs (
               path TEXT PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS sessions (
               vm_uri TEXT PRIMARY KEY, state TEXT NOT NULL, app_name TEXT NOT NULL,
               isolate_ids TEXT NOT NULL, started_at INTEGER NOT NULL,
               disconnected_at INTEGER, disconnect_reason TEXT,
               http_profile_available INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS requests (
               vm_uri TEXT NOT NULL, request_id TEXT NOT NULL, isolate_id TEXT NOT NULL,
               method TEXT NOT NULL, uri TEXT NOT NULL, start_time INTEGER NOT NULL,
               end_time INTEGER, status_code INTEGER, reason_phrase TEXT,
               headers_path TEXT NOT NULL, request_body_path TEXT, response_body_path TEXT,
               request_body_size INTEGER NOT NULL, response_body_size INTEGER NOT NULL,
               body_unavailable INTEGER NOT NULL, error TEXT,
               PRIMARY KEY (vm_uri, request_id, start_time),
               FOREIGN KEY (vm_uri) REFERENCES sessions(vm_uri) ON DELETE CASCADE);
             CREATE TABLE IF NOT EXISTS retention (days INTEGER NOT NULL);",
        )?;
        let n: i64 = db.query_row("SELECT COUNT(*) FROM retention", [], |r| r.get(0))?;
        if n == 0 {
            db.execute(
                "INSERT INTO retention(days) VALUES (?1)",
                [DEFAULT_RETENTION_DAYS],
            )?;
        }
        // Stores from before the cap kept 90 days of plaintext-era traffic.
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            db.execute(
                "UPDATE retention SET days = ?1 WHERE days > ?1",
                [DEFAULT_RETENTION_DAYS],
            )?;
            db.execute_batch("PRAGMA user_version = 1")?;
        }
        Ok(Store {
            db: Mutex::new(db),
            data_dir: data_dir.to_path_buf(),
        })
    }

    pub fn close(self) {}

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn upsert_session(&self, s: &SessionRecord) -> Result<()> {
        self.conn().execute(
            "INSERT INTO sessions (
               vm_uri, state, app_name, isolate_ids, started_at,
               disconnected_at, disconnect_reason, http_profile_available
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(vm_uri) DO UPDATE SET
               state = excluded.state,
               app_name = excluded.app_name,
               isolate_ids = excluded.isolate_ids,
               started_at = excluded.started_at,
               disconnected_at = excluded.disconnected_at,
               disconnect_reason = excluded.disconnect_reason,
               http_profile_available = excluded.http_profile_available",
            params![
                s.vm_uri,
                s.state,
                s.app_name,
                json!(s.isolate_ids).to_string(),
                s.started_at,
                s.disconnected_at,
                s.disconnect_reason,
                s.http_profile_available as i64,
            ],
        )?;
        Ok(())
    }

    pub fn get_session(&self, vm_uri: &str) -> Result<Option<SessionRecord>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {SESSION_COLS} FROM sessions WHERE vm_uri = ?1"),
                [vm_uri],
                session_from_row,
            )
            .optional()?)
    }

    /// state: "live" | "history" | "all"; anything else is an error.
    pub fn list_sessions(&self, state: &str) -> Result<Vec<SessionRecord>> {
        let (sql, args): (String, Vec<&str>) = match state {
            "live" | "history" => (
                format!("SELECT {SESSION_COLS} FROM sessions WHERE state = ?1 ORDER BY started_at"),
                vec![state],
            ),
            "all" => (
                format!("SELECT {SESSION_COLS} FROM sessions ORDER BY started_at"),
                vec![],
            ),
            _ => {
                return Err(StoreError::Db(format!(
                    "invalid state {state:?}: must be live, history, or all"
                )));
            }
        };
        let db = self.conn();
        let mut stmt = db.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn mark_history(&self, vm_uri: &str, reason: &str, disconnected_at: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE sessions SET state = 'history', disconnect_reason = ?1, disconnected_at = ?2 WHERE vm_uri = ?3",
            params![reason, disconnected_at, vm_uri],
        )?;
        Ok(())
    }

    /// Rows only (requests cascade); blobs go through `delete_session_files`.
    pub fn delete_session(&self, vm_uri: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM sessions WHERE vm_uri = ?1", [vm_uri])?;
        Ok(())
    }

    pub fn retention_days(&self) -> Result<i64> {
        Ok(self
            .conn()
            .query_row("SELECT days FROM retention LIMIT 1", [], |r| r.get(0))?)
    }

    pub fn set_retention_days(&self, days: i64) -> Result<()> {
        self.conn()
            .execute("UPDATE retention SET days = ?1", [days])?;
        Ok(())
    }

    pub fn history_vm_uris_past_retention(&self, now_micros: i64) -> Result<Vec<String>> {
        let days = self.retention_days()?;
        let db = self.conn();
        let mut stmt = db.prepare(
            "SELECT vm_uri FROM sessions
             WHERE state = 'history'
               AND disconnected_at IS NOT NULL
               AND ?1 - disconnected_at >= ?2 * 86400000000",
        )?;
        let rows = stmt.query_map(params![now_micros, days], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn upsert_request(&self, r: &RequestRecord) -> Result<()> {
        self.conn().execute(
            "INSERT INTO requests (
               vm_uri, request_id, isolate_id, method, uri, start_time, end_time,
               status_code, reason_phrase, headers_path, request_body_path, response_body_path,
               request_body_size, response_body_size, body_unavailable, error
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(vm_uri, request_id, start_time) DO UPDATE SET
               isolate_id = excluded.isolate_id,
               method = excluded.method,
               uri = excluded.uri,
               end_time = excluded.end_time,
               status_code = excluded.status_code,
               reason_phrase = excluded.reason_phrase,
               headers_path = excluded.headers_path,
               request_body_path = excluded.request_body_path,
               response_body_path = excluded.response_body_path,
               request_body_size = excluded.request_body_size,
               response_body_size = excluded.response_body_size,
               body_unavailable = excluded.body_unavailable,
               error = excluded.error",
            params![
                r.vm_uri,
                r.request_id,
                r.isolate_id,
                r.method,
                r.uri,
                r.start_time,
                r.end_time,
                r.status_code,
                r.reason_phrase,
                r.headers_path,
                r.request_body_path,
                r.response_body_path,
                r.request_body_size,
                r.response_body_size,
                r.body_unavailable as i64,
                r.error,
            ],
        )?;
        Ok(())
    }

    pub fn list_requests(
        &self,
        vm_uri: &str,
        f: &RequestFilter,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<RequestRecord>> {
        let (where_sql, mut args) = filter_sql(vm_uri, f);
        args.push(rusqlite::types::Value::Integer(limit));
        args.push(rusqlite::types::Value::Integer(offset));
        let db = self.conn();
        let mut stmt = db.prepare(&format!(
            "SELECT * FROM requests WHERE {where_sql} ORDER BY start_time ASC LIMIT ? OFFSET ?"
        ))?;
        let rows = stmt.query_map(params_from_iter(args), request_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn count_requests(&self, vm_uri: &str, f: &RequestFilter) -> Result<i64> {
        let (where_sql, args) = filter_sql(vm_uri, f);
        Ok(self.conn().query_row(
            &format!("SELECT COUNT(*) FROM requests WHERE {where_sql}"),
            params_from_iter(args),
            |r| r.get(0),
        )?)
    }

    /// A finished request whose body was fetched: nothing left to learn from it.
    pub fn is_settled(&self, vm_uri: &str, request_id: &str, start_time: i64) -> bool {
        self.conn()
            .query_row(
                "SELECT 1 FROM requests
                 WHERE vm_uri = ?1 AND request_id = ?2 AND start_time = ?3
                   AND end_time IS NOT NULL AND body_unavailable = 0",
                params![vm_uri, request_id, start_time],
                |_| Ok(()),
            )
            .optional()
            .map(|o| o.is_some())
            .unwrap_or(false)
    }

    pub fn find_by_request_id(&self, vm_uri: &str, request_id: &str) -> Result<Vec<RequestRecord>> {
        let db = self.conn();
        let mut stmt = db.prepare(
            "SELECT * FROM requests WHERE vm_uri = ?1 AND request_id = ?2 ORDER BY start_time ASC",
        )?;
        let rows = stmt.query_map(params![vm_uri, request_id], request_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// BlobTrafficFiles.write: headers + bodies as encrypted blobs; paths are `blob:` keys.
    pub fn write_traffic(
        &self,
        vm_uri: &str,
        request_id: &str,
        start_time: i64,
        request_headers: &[(String, String)],
        response_headers: &[(String, String)],
        request_body: Option<&[u8]>,
        response_body: Option<&[u8]>,
    ) -> Result<WrittenTraffic> {
        let stem = blob_stem(vm_uri, request_id, start_time);
        let headers_path = format!("{stem}.headers.json");
        let request_body_path = request_body.map(|_| format!("{stem}.request.body"));
        let response_body_path = response_body.map(|_| format!("{stem}.response.body"));
        let headers_json = json!({"requestHeaders": headers_json(request_headers), "responseHeaders": headers_json(response_headers)}).to_string();

        let db = self.conn();
        // A savepoint, not BEGIN: callers (legacy migration) may already hold a transaction.
        db.execute_batch("SAVEPOINT blob_write")?;
        let result = (|| -> rusqlite::Result<()> {
            put_blob(&db, &headers_path, headers_json.as_bytes())?;
            if let (Some(p), Some(b)) = (&request_body_path, request_body) {
                put_blob(&db, p, b)?;
            }
            if let (Some(p), Some(b)) = (&response_body_path, response_body) {
                put_blob(&db, p, b)?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => db.execute_batch("RELEASE blob_write")?,
            Err(e) => {
                let _ = db.execute_batch("ROLLBACK TO blob_write; RELEASE blob_write");
                return Err(e.into());
            }
        }
        Ok(WrittenTraffic {
            headers_path,
            request_body_path,
            response_body_path,
            request_body_size: request_body.map_or(0, |b| b.len() as i64),
            response_body_size: response_body.map_or(0, |b| b.len() as i64),
        })
    }

    /// Reads a `blob:` key (or a legacy real file path as fallback).
    pub fn read_bytes(&self, path: &str) -> Option<Vec<u8>> {
        if !path.starts_with(BLOB_PREFIX) {
            return fs::read(path).ok();
        }
        get_blob(&self.conn(), path)
    }

    pub fn read_headers(&self, path: &str) -> HeaderMaps {
        self.read_bytes(path)
            .map(|b| parse_headers(&b))
            .unwrap_or_default()
    }

    pub fn delete_session_files(&self, vm_uri: &str) -> Result<()> {
        // sha256 hex keeps the prefix free of LIKE wildcards.
        let sha = sha_hex(vm_uri);
        self.conn().execute(
            "DELETE FROM blobs WHERE path LIKE ?1",
            [format!("{BLOB_PREFIX}{sha}/%")],
        )?;
        let legacy = self.data_dir.join("bodies").join(&sha);
        if is_real_dir(&legacy) {
            fs::remove_dir_all(&legacy)?;
        }
        Ok(())
    }

    /// Only the tool's own `dart_network_mcp_*_<hash8>.{har,json}` files; user-named exports stay.
    pub fn delete_export_files(&self, vm_uri: &str) {
        let Ok(entries) = fs::read_dir(self.data_dir.join("exports")) else {
            return;
        };
        let hash8 = Self::export_hash8(vm_uri);
        let (har, json) = (format!("_{hash8}.har"), format!("_{hash8}.json"));
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let matches = name.starts_with("dart_network_mcp_")
                && (name.ends_with(&har) || name.ends_with(&json));
            let is_file = entry
                .file_type()
                .map(|t| t.is_file() || t.is_symlink())
                .unwrap_or(false);
            if matches && is_file {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    pub fn export_hash8(vm_uri: &str) -> String {
        use sha1::{Digest as _, Sha1};
        hex::encode(Sha1::digest(vm_uri.as_bytes()))[..8].to_string()
    }

    /// Cheap check so the daemon skips the migration on already-migrated stores.
    pub fn has_legacy_files(&self) -> bool {
        if self.data_dir.join("bodies").is_dir() {
            return true;
        }
        self.conn()
            .query_row(
                &format!("SELECT 1 FROM requests WHERE {LEGACY_ROWS_WHERE} LIMIT 1"),
                [],
                |_| Ok(()),
            )
            .optional()
            .map(|o| o.is_some())
            .unwrap_or(false)
    }

    /// Same contract as Dart `migrateLegacyFiles` (see test/legacy_migration_test.dart).
    pub fn migrate_legacy_files(&self, batch_size: usize) -> LegacyMigrationReport {
        let bodies_dir = normalize_abs(&self.data_dir.join("bodies"));
        let mut report = LegacyMigrationReport::default();
        let mut last_rowid = 0i64;

        loop {
            let mut copies: Vec<LegacyCopy> = Vec::new();
            {
                let db = self.conn();
                let rows = match Self::legacy_batch(&db, last_rowid, batch_size.max(1)) {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("legacy migration: {e}");
                        break;
                    }
                };
                if rows.is_empty() {
                    break;
                }
                if let Err(e) = db.execute_batch("BEGIN") {
                    eprintln!("legacy migration: {e}");
                    break;
                }
                let mut accumulated = 0usize;
                for row in &rows {
                    last_rowid = row.rid;
                    let before = copies.len();
                    match self.migrate_legacy_row(&db, row, &mut copies) {
                        RowOutcome::Migrated => report.migrated += 1,
                        RowOutcome::Failed => report.failed += 1,
                        RowOutcome::Missing => report.missing += 1,
                    }
                    accumulated += copies[before..].iter().map(|c| c.data.len()).sum::<usize>();
                    if accumulated > LEGACY_BATCH_BYTES {
                        break;
                    }
                }
                if let Err(e) = db.execute_batch("COMMIT") {
                    let _ = db.execute_batch("ROLLBACK");
                    eprintln!("legacy migration: {e}");
                    break;
                }
            }
            // Originals go only once the committed copy reads back identical.
            for c in &copies {
                if self.read_bytes(&c.blob_path).as_deref() == Some(c.data.as_slice()) {
                    delete_inside_bodies(&c.source, &bodies_dir);
                }
            }
        }

        report.orphans_deleted = self.delete_legacy_orphans(&bodies_dir);
        report
    }

    fn legacy_batch(db: &Connection, after: i64, limit: usize) -> rusqlite::Result<Vec<LegacyRow>> {
        let mut stmt = db.prepare(&format!(
            "SELECT rowid AS rid, vm_uri, request_id, start_time, headers_path, \
             request_body_path, response_body_path FROM requests \
             WHERE rowid > ?1 AND {LEGACY_ROWS_WHERE} ORDER BY rowid LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![after, limit as i64], |r| {
            Ok(LegacyRow {
                rid: r.get("rid")?,
                vm_uri: r.get("vm_uri")?,
                request_id: r.get("request_id")?,
                start_time: r.get("start_time")?,
                headers_path: r.get("headers_path")?,
                request_body_path: r.get("request_body_path")?,
                response_body_path: r.get("response_body_path")?,
            })
        })?;
        rows.collect()
    }

    fn migrate_legacy_row(
        &self,
        db: &Connection,
        row: &LegacyRow,
        out: &mut Vec<LegacyCopy>,
    ) -> RowOutcome {
        let stem = blob_stem(&row.vm_uri, &row.request_id, row.start_time);
        let columns: [(&'static str, &str, Option<&String>); 3] = [
            ("headers_path", "headers.json", Some(&row.headers_path)),
            (
                "request_body_path",
                "request.body",
                row.request_body_path.as_ref(),
            ),
            (
                "response_body_path",
                "response.body",
                row.response_body_path.as_ref(),
            ),
        ];
        let mut pending: Vec<LegacyCopy> = Vec::new();
        let (mut any_failed, mut any_missing) = (false, false);
        for (column, suffix, path) in columns {
            let Some(path) = path else { continue };
            if path.starts_with(BLOB_PREFIX) {
                continue;
            }
            let Some(source) = self.legacy_source(path) else {
                any_missing = true;
                continue;
            };
            match fs::read(&source) {
                Ok(data) => pending.push(LegacyCopy {
                    column,
                    blob_path: format!("{stem}.{suffix}"),
                    data,
                    source,
                }),
                Err(_) => any_failed = true,
            }
        }
        if any_failed {
            return RowOutcome::Failed;
        }
        if any_missing {
            return RowOutcome::Missing;
        }
        if db.execute_batch("SAVEPOINT legacy_row").is_err() {
            return RowOutcome::Failed;
        }
        let result = (|| -> rusqlite::Result<()> {
            for item in &pending {
                put_blob(db, &item.blob_path, &item.data)?;
                db.execute(
                    &format!("UPDATE requests SET {} = ?1 WHERE rowid = ?2", item.column),
                    params![item.blob_path, row.rid],
                )?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                if db.execute_batch("RELEASE legacy_row").is_err() {
                    return RowOutcome::Failed;
                }
            }
            Err(_) => {
                let _ = db.execute_batch("ROLLBACK TO legacy_row; RELEASE legacy_row");
                return RowOutcome::Failed;
            }
        }
        out.extend(pending);
        RowOutcome::Migrated
    }

    // The data directory may have moved, so retry under the current bodies dir.
    fn legacy_source(&self, path: &str) -> Option<PathBuf> {
        let p = Path::new(path);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
        let alt = self
            .data_dir
            .join("bodies")
            .join(p.parent()?.file_name()?)
            .join(p.file_name()?);
        alt.is_file().then_some(alt)
    }

    fn delete_legacy_orphans(&self, bodies_dir: &Path) -> usize {
        if !is_real_dir(bodies_dir) {
            return 0;
        }
        let mut referenced: HashSet<PathBuf> = HashSet::new();
        {
            let db = self.conn();
            let sql = format!(
                "SELECT headers_path, request_body_path, response_body_path FROM requests WHERE {LEGACY_ROWS_WHERE}"
            );
            let Ok(mut stmt) = db.prepare(&sql) else {
                return 0;
            };
            let Ok(rows) = stmt.query_map([], |r| {
                Ok([r.get::<_, Option<String>>(0)?, r.get(1)?, r.get(2)?])
            }) else {
                return 0;
            };
            for row in rows.flatten() {
                for path in row.into_iter().flatten() {
                    if path.starts_with(BLOB_PREFIX) {
                        continue;
                    }
                    referenced.insert(normalize_abs(Path::new(&path)));
                    if let Some(alt) = self.legacy_source(&path) {
                        referenced.insert(normalize_abs(&alt));
                    }
                }
            }
        }
        let mut deleted = 0usize;
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut stack = vec![bodies_dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                return deleted;
            };
            for entry in entries.flatten() {
                let path = normalize_abs(&entry.path());
                let Ok(ft) = entry.file_type() else { continue };
                if ft.is_dir() {
                    dirs.push(path.clone());
                    stack.push(path);
                } else if ft.is_file()
                    && !referenced.contains(&path)
                    && delete_inside_bodies(&path, bodies_dir)
                {
                    deleted += 1;
                }
            }
        }
        dirs.sort_by_key(|d| std::cmp::Reverse(d.as_os_str().len()));
        for dir in dirs
            .iter()
            .map(PathBuf::as_path)
            .chain(std::iter::once(bodies_dir))
        {
            let empty = fs::read_dir(dir)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false);
            if empty {
                let _ = fs::remove_dir(dir);
            }
        }
        deleted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const KEY: [u8; 32] = [7; 32];
    const OTHER_KEY: [u8; 32] = [9; 32];
    const VM: &str = "ws://127.0.0.1:8181/abc=/ws";

    struct Env {
        dir: TempDir,
    }
    impl Env {
        fn new() -> Env {
            Env {
                dir: tempfile::tempdir().unwrap(),
            }
        }
        fn data(&self) -> &Path {
            self.dir.path()
        }
        fn db(&self) -> PathBuf {
            self.dir.path().join("network.sqlite")
        }
        fn open(&self) -> Store {
            Store::open(&self.db(), self.data(), &KEY).unwrap()
        }
    }

    fn session(uri: &str, state: &str, started: i64) -> SessionRecord {
        SessionRecord {
            vm_uri: uri.into(),
            state: state.into(),
            app_name: "app".into(),
            isolate_ids: vec!["isolates/1".into()],
            started_at: started,
            disconnected_at: None,
            disconnect_reason: None,
            http_profile_available: true,
        }
    }

    fn request(id: &str, start: i64, headers_path: &str) -> RequestRecord {
        RequestRecord {
            vm_uri: VM.into(),
            request_id: id.into(),
            isolate_id: "isolates/1".into(),
            method: "GET".into(),
            uri: format!("https://example.com/{id}"),
            start_time: start,
            end_time: Some(start + 5),
            status_code: Some(200),
            reason_phrase: Some("OK".into()),
            headers_path: headers_path.into(),
            request_body_path: None,
            response_body_path: None,
            request_body_size: 0,
            response_body_size: 0,
            body_unavailable: false,
            error: None,
        }
    }

    fn map(k: &str, v: &str) -> Vec<(String, String)> {
        vec![(k.to_string(), v.to_string())]
    }

    #[test]
    fn store_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<Store>();
    }

    #[test]
    fn reopens_with_right_key_and_rejects_wrong_key() {
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session(VM, "live", 1)).unwrap();
        s.close();
        let s = env.open();
        assert_eq!(s.get_session(VM).unwrap().unwrap().app_name, "app");
        s.close();
        let err = Store::open(&env.db(), env.data(), &OTHER_KEY)
            .err()
            .unwrap();
        assert!(matches!(err, StoreError::Key(_)), "{err:?}");
        // The file is left alone by a plain open.
        assert!(env.db().exists());
        assert!(!sidecar(&env.db(), ".unreadable").exists());
    }

    #[test]
    fn file_is_not_readable_without_key() {
        let env = Env::new();
        env.open().close();
        assert!(!can_read_plaintext(&env.db()));
    }

    #[test]
    fn plaintext_database_is_converted_keeping_data_and_version() {
        let env = Env::new();
        {
            let db = Connection::open(env.db()).unwrap();
            db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
                .unwrap();
            db.execute_batch(
                "CREATE TABLE sessions (vm_uri TEXT PRIMARY KEY, state TEXT NOT NULL, app_name TEXT NOT NULL,
                   isolate_ids TEXT NOT NULL, started_at INTEGER NOT NULL, disconnected_at INTEGER,
                   disconnect_reason TEXT, http_profile_available INTEGER NOT NULL);
                 INSERT INTO sessions VALUES ('ws://old', 'history', 'legacy', '[]', 3, NULL, NULL, 1);
                 CREATE TABLE retention (days INTEGER NOT NULL);
                 INSERT INTO retention VALUES (90);",
            )
            .unwrap();
        }
        let s = env.open();
        assert_eq!(
            s.get_session("ws://old").unwrap().unwrap().app_name,
            "legacy"
        );
        assert_eq!(s.retention_days().unwrap(), DEFAULT_RETENTION_DAYS);
        s.close();
        assert!(!can_read_plaintext(&env.db()));
        assert!(!sidecar(&env.db(), ".bak").exists());
        assert!(!sidecar(&env.db(), ".enc-tmp").exists());
        env.open().close();
    }

    #[test]
    fn unreadable_file_is_quarantined_not_overwritten() {
        let env = Env::new();
        let junk: Vec<u8> = (0..8192u32).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(env.db(), &junk).unwrap();
        let s = Store::open_or_quarantine(&env.db(), env.data(), &KEY).unwrap();
        assert!(s.list_sessions("all").unwrap().is_empty());
        s.close();
        assert_eq!(fs::read(sidecar(&env.db(), ".unreadable")).unwrap(), junk);
    }

    #[test]
    fn retention_defaults_to_seven_and_old_stores_are_capped_once() {
        let env = Env::new();
        let s = env.open();
        assert_eq!(s.retention_days().unwrap(), 7);
        s.set_retention_days(30).unwrap();
        assert_eq!(s.retention_days().unwrap(), 30);
        s.close();
        // user_version is already 1: a higher value the user chose survives reopen.
        let s = env.open();
        assert_eq!(s.retention_days().unwrap(), 30);
    }

    #[test]
    fn sessions_round_trip_list_and_history() {
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session("ws://b", "live", 2)).unwrap();
        s.upsert_session(&session("ws://a", "live", 1)).unwrap();
        let live = s.list_sessions("live").unwrap();
        assert_eq!(
            live.iter().map(|x| x.vm_uri.as_str()).collect::<Vec<_>>(),
            ["ws://a", "ws://b"]
        );
        s.mark_history("ws://a", "closed", 100).unwrap();
        let a = s.get_session("ws://a").unwrap().unwrap();
        assert_eq!(
            (
                a.state.as_str(),
                a.disconnected_at,
                a.disconnect_reason.as_deref()
            ),
            ("history", Some(100), Some("closed"))
        );
        assert_eq!(s.list_sessions("history").unwrap().len(), 1);
        assert_eq!(s.list_sessions("all").unwrap().len(), 2);
        assert!(s.list_sessions("bogus").is_err());
        assert!(s.get_session("ws://none").unwrap().is_none());
    }

    #[test]
    fn history_past_retention_boundary() {
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session("ws://a", "live", 1)).unwrap();
        s.mark_history("ws://a", "x", 1_000).unwrap();
        let day = 86_400_000_000i64;
        assert!(
            s.history_vm_uris_past_retention(1_000 + 7 * day - 1)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            s.history_vm_uris_past_retention(1_000 + 7 * day).unwrap(),
            ["ws://a"]
        );
    }

    #[test]
    fn requests_filters_paging_settled_and_cascade() {
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session(VM, "live", 1)).unwrap();
        let mut a = request("a", 10, "h");
        a.uri = "https://x.com/100%_done".into();
        let mut b = request("b", 5, "h");
        b.method = "POST".into();
        b.status_code = Some(500);
        b.end_time = None;
        let c = request("c", 20, "h");
        for r in [&a, &b, &c] {
            s.upsert_request(r).unwrap();
        }
        let all = RequestFilter::default();
        let ids: Vec<_> = s
            .list_requests(VM, &all, 50, 0)
            .unwrap()
            .into_iter()
            .map(|r| r.request_id)
            .collect();
        assert_eq!(ids, ["b", "a", "c"]);
        assert_eq!(s.list_requests(VM, &all, 1, 1).unwrap()[0].request_id, "a");
        assert_eq!(s.count_requests(VM, &all).unwrap(), 3);
        let post = RequestFilter {
            method: Some("POST".into()),
            ..Default::default()
        };
        assert_eq!(s.count_requests(VM, &post).unwrap(), 1);
        let st = RequestFilter {
            status: Some(200),
            ..Default::default()
        };
        assert_eq!(s.count_requests(VM, &st).unwrap(), 2);
        // `%` and `_` are literals, not wildcards.
        let like = RequestFilter {
            url_contains: Some("100%_done".into()),
            ..Default::default()
        };
        assert_eq!(s.count_requests(VM, &like).unwrap(), 1);
        let wild = RequestFilter {
            url_contains: Some("100__one".into()),
            ..Default::default()
        };
        assert_eq!(s.count_requests(VM, &wild).unwrap(), 0);
        assert!(s.is_settled(VM, "a", 10));
        assert!(!s.is_settled(VM, "b", 5));
        assert!(!s.is_settled(VM, "a", 11));
        assert_eq!(s.find_by_request_id(VM, "c").unwrap().len(), 1);
        // Upsert replaces on the same key.
        let mut a2 = a.clone();
        a2.status_code = Some(404);
        s.upsert_request(&a2).unwrap();
        assert_eq!(
            s.find_by_request_id(VM, "a").unwrap()[0].status_code,
            Some(404)
        );
        s.delete_session(VM).unwrap();
        assert_eq!(s.count_requests(VM, &all).unwrap(), 0);
    }

    #[test]
    fn traffic_blobs_round_trip_and_delete() {
        let env = Env::new();
        let s = env.open();
        let w = s
            .write_traffic(
                VM,
                "r1",
                10,
                &map("a", "1"),
                &map("b", "2"),
                Some(b"REQ"),
                Some(&[]),
            )
            .unwrap();
        let stem = format!("blob:{}/10_{}", sha_hex(VM), sha_hex("r1"));
        assert_eq!(w.headers_path, format!("{stem}.headers.json"));
        assert_eq!(
            w.request_body_path.as_deref(),
            Some(format!("{stem}.request.body").as_str())
        );
        assert_eq!(
            w.response_body_path.as_deref(),
            Some(format!("{stem}.response.body").as_str())
        );
        assert_eq!((w.request_body_size, w.response_body_size), (3, 0));
        assert_eq!(
            s.read_bytes(w.request_body_path.as_ref().unwrap()).unwrap(),
            b"REQ"
        );
        assert_eq!(
            s.read_bytes(w.response_body_path.as_ref().unwrap())
                .unwrap(),
            Vec::<u8>::new()
        );
        let raw = String::from_utf8(s.read_bytes(&w.headers_path).unwrap()).unwrap();
        assert_eq!(
            raw,
            r#"{"requestHeaders":{"a":"1"},"responseHeaders":{"b":"2"}}"#
        );
        let h = s.read_headers(&w.headers_path);
        assert_eq!(
            (h.request_headers, h.response_headers),
            (map("a", "1"), map("b", "2"))
        );
        let none = s.write_traffic(VM, "r2", 10, &[], &[], None, None).unwrap();
        assert!(none.request_body_path.is_none() && none.response_body_path.is_none());
        assert!(s.read_bytes("blob:missing").is_none());
        assert!(s.read_headers("blob:missing").request_headers.is_empty());
        s.delete_session_files(VM).unwrap();
        assert!(s.read_bytes(&w.headers_path).is_none());
        assert!(s.read_bytes(&none.headers_path).is_none());
    }

    #[test]
    fn other_sessions_blobs_survive_delete_session_files() {
        let env = Env::new();
        let s = env.open();
        let keep = s
            .write_traffic("ws://other", "r", 1, &[], &[], None, None)
            .unwrap();
        s.write_traffic(VM, "r", 1, &[], &[], None, None).unwrap();
        s.delete_session_files(VM).unwrap();
        assert!(s.read_bytes(&keep.headers_path).is_some());
    }

    #[test]
    fn delete_session_files_removes_legacy_folder() {
        let env = Env::new();
        let s = env.open();
        let dir = env.data().join("bodies").join(sha_hex(VM));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("x"), b"1").unwrap();
        s.delete_session_files(VM).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn legacy_file_paths_are_readable_and_bad_headers_are_empty() {
        let env = Env::new();
        let s = env.open();
        let f = env.data().join("h.json");
        let doc = br#"{"requestHeaders":{"a":"1"},"responseHeaders":{"b":2}}"#;
        fs::write(&f, doc).unwrap();
        assert_eq!(s.read_bytes(f.to_str().unwrap()).unwrap(), doc);
        assert!(
            s.read_headers(f.to_str().unwrap())
                .request_headers
                .is_empty()
        );
        fs::write(&f, br#"{"requestHeaders":{"a":"1"}}"#).unwrap();
        let h = s.read_headers(f.to_str().unwrap());
        assert_eq!(h.request_headers, map("a", "1"));
        assert!(h.response_headers.is_empty());
        assert!(
            s.read_bytes(env.data().join("nope").to_str().unwrap())
                .is_none()
        );
    }

    #[test]
    fn export_hash8_is_sha1_prefix() {
        assert_eq!(Store::export_hash8("abc"), "a9993e36");
    }

    #[test]
    fn delete_export_files_only_touches_tool_exports_of_that_session() {
        let env = Env::new();
        let s = env.open();
        let dir = env.data().join("exports");
        fs::create_dir_all(&dir).unwrap();
        let h = Store::export_hash8(VM);
        let mine = [
            format!("dart_network_mcp_1_{h}.har"),
            format!("dart_network_mcp_2_{h}.json"),
        ];
        let keep = [
            format!("checkout_{h}.har"),
            format!("dart_network_mcp_1_{h}.txt"),
            "dart_network_mcp_1_deadbeef.har".to_string(),
        ];
        for n in mine.iter().chain(keep.iter()) {
            fs::write(dir.join(n), b"x").unwrap();
        }
        s.delete_export_files(VM);
        for n in &mine {
            assert!(!dir.join(n).exists(), "{n}");
        }
        for n in &keep {
            assert!(dir.join(n).exists(), "{n}");
        }
    }

    // -- legacy migration --

    struct Legacy {
        headers: PathBuf,
        req: PathBuf,
        res: PathBuf,
    }

    fn make_legacy(env: &Env, s: &Store, id: &str, start: i64) -> Legacy {
        let dir = env.data().join("bodies").join(sha_hex(VM));
        fs::create_dir_all(&dir).unwrap();
        let stem = dir.join(format!("{start}_{}", sha_hex(id)));
        let l = Legacy {
            headers: sidecar(&stem, ".headers.json"),
            req: sidecar(&stem, ".request.body"),
            res: sidecar(&stem, ".response.body"),
        };
        fs::write(&l.headers, format!(r#"{{"requestHeaders":{{"x-req":"rq-{id}"}},"responseHeaders":{{"x-res":"rs-{id}"}}}}"#)).unwrap();
        fs::write(&l.req, format!("REQ-{id}")).unwrap();
        fs::write(&l.res, format!("RES-{id}")).unwrap();
        let mut r = request(id, start, l.headers.to_str().unwrap());
        r.request_body_path = Some(l.req.to_str().unwrap().into());
        r.response_body_path = Some(l.res.to_str().unwrap().into());
        r.request_body_size = 7;
        r.response_body_size = 7;
        s.upsert_request(&r).unwrap();
        l
    }

    fn files_under_bodies(env: &Env) -> Vec<PathBuf> {
        fn walk(d: &Path, out: &mut Vec<PathBuf>) {
            if let Ok(rd) = fs::read_dir(d) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk(&p, out)
                    } else {
                        out.push(p)
                    }
                }
            }
        }
        let mut v = vec![];
        walk(&env.data().join("bodies"), &mut v);
        v
    }

    #[test]
    fn migrates_legacy_rows_into_blobs_and_deletes_files() {
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session(VM, "live", 1)).unwrap();
        make_legacy(&env, &s, "r1", 10);
        assert!(s.has_legacy_files());
        let rep = s.migrate_legacy_files(200);
        assert_eq!(
            rep,
            LegacyMigrationReport {
                migrated: 1,
                failed: 0,
                missing: 0,
                orphans_deleted: 0
            }
        );
        let row = s.find_by_request_id(VM, "r1").unwrap().remove(0);
        let stem = format!("blob:{}/10_{}", sha_hex(VM), sha_hex("r1"));
        assert_eq!(row.headers_path, format!("{stem}.headers.json"));
        assert_eq!(
            row.request_body_path.unwrap(),
            format!("{stem}.request.body")
        );
        assert_eq!(
            s.read_bytes(&row.response_body_path.unwrap()).unwrap(),
            b"RES-r1"
        );
        assert_eq!(
            s.read_headers(&row.headers_path).request_headers,
            map("x-req", "rq-r1")
        );
        assert_eq!((row.status_code, row.request_body_size), (Some(200), 7));
        assert!(files_under_bodies(&env).is_empty());
        assert!(!env.data().join("bodies").exists());
        assert!(!s.has_legacy_files());
        assert_eq!(
            s.migrate_legacy_files(200),
            LegacyMigrationReport::default()
        );
    }

    #[test]
    fn batch_size_one_migrates_all_rows() {
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session(VM, "live", 1)).unwrap();
        for id in ["a", "b", "c"] {
            make_legacy(&env, &s, id, 10);
        }
        let rep = s.migrate_legacy_files(1);
        assert_eq!((rep.migrated, rep.failed, rep.missing), (3, 0, 0));
        assert!(files_under_bodies(&env).is_empty());
    }

    #[test]
    fn blob_rows_are_untouched() {
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session(VM, "live", 1)).unwrap();
        let w = s
            .write_traffic(VM, "r1", 10, &map("a", "1"), &[], None, None)
            .unwrap();
        s.upsert_request(&request("r1", 10, &w.headers_path))
            .unwrap();
        assert!(!s.has_legacy_files());
        assert_eq!(
            s.migrate_legacy_files(200),
            LegacyMigrationReport::default()
        );
        assert_eq!(
            s.find_by_request_id(VM, "r1").unwrap()[0].headers_path,
            w.headers_path
        );
    }

    #[test]
    fn missing_file_row_stays_and_others_migrate() {
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session(VM, "live", 1)).unwrap();
        make_legacy(&env, &s, "ok", 10);
        let gone = make_legacy(&env, &s, "gone", 10);
        fs::remove_file(&gone.res).unwrap();
        let rep = s.migrate_legacy_files(200);
        assert_eq!((rep.migrated, rep.missing, rep.failed), (1, 1, 0));
        let row = s.find_by_request_id(VM, "gone").unwrap().remove(0);
        assert_eq!(row.response_body_path.as_deref(), gone.res.to_str());
        assert!(gone.headers.exists() && gone.req.exists());
        assert!(
            s.find_by_request_id(VM, "ok").unwrap()[0]
                .headers_path
                .starts_with("blob:")
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_file_counts_as_failed() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session(VM, "live", 1)).unwrap();
        let l = make_legacy(&env, &s, "locked", 10);
        fs::set_permissions(&l.res, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&l.res).is_ok() {
            return; // running as root
        }
        let rep = s.migrate_legacy_files(200);
        fs::set_permissions(&l.res, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!((rep.failed, rep.migrated), (1, 0));
        assert!(l.res.exists());
        assert_eq!(
            s.find_by_request_id(VM, "locked").unwrap()[0]
                .response_body_path
                .as_deref(),
            l.res.to_str()
        );
    }

    #[test]
    fn orphans_are_deleted_with_empty_folders_and_outside_files_kept() {
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session(VM, "live", 1)).unwrap();
        make_legacy(&env, &s, "r1", 10);
        let orphan_dir = env.data().join("bodies").join(sha_hex("ws://dead"));
        fs::create_dir_all(&orphan_dir).unwrap();
        fs::write(orphan_dir.join("10_x.request.body"), [1, 2]).unwrap();
        fs::write(orphan_dir.join("10_x.response.body"), [3]).unwrap();
        let keep = env.data().join("keep.txt");
        fs::write(&keep, "keep").unwrap();
        let rep = s.migrate_legacy_files(200);
        assert_eq!((rep.migrated, rep.orphans_deleted), (1, 2));
        assert!(!orphan_dir.exists());
        assert_eq!(fs::read_to_string(&keep).unwrap(), "keep");
        assert!(files_under_bodies(&env).is_empty());
    }

    #[test]
    fn row_pointing_outside_bodies_is_copied_and_file_kept() {
        let env = Env::new();
        let s = env.open();
        s.upsert_session(&session(VM, "live", 1)).unwrap();
        let outside = env.data().join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        let f = outside.join("r1.response.body");
        fs::write(&f, "OUTSIDE").unwrap();
        let w = s.write_traffic(VM, "r1", 10, &[], &[], None, None).unwrap();
        let mut r = request("r1", 10, &w.headers_path);
        r.response_body_path = Some(f.to_str().unwrap().into());
        s.upsert_request(&r).unwrap();
        let rep = s.migrate_legacy_files(200);
        assert_eq!(rep.migrated, 1);
        let row = s.find_by_request_id(VM, "r1").unwrap().remove(0);
        assert_eq!(
            s.read_bytes(&row.response_body_path.unwrap()).unwrap(),
            b"OUTSIDE"
        );
        assert_eq!(fs::read_to_string(&f).unwrap(), "OUTSIDE");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_inside_bodies_are_never_followed() {
        let env = Env::new();
        let s = env.open();
        let target = env.data().join("precious");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("data.txt"), "keep").unwrap();
        let bodies = env.data().join("bodies");
        fs::create_dir_all(&bodies).unwrap();
        std::os::unix::fs::symlink(&target, bodies.join("link")).unwrap();
        std::os::unix::fs::symlink(target.join("data.txt"), bodies.join("filelink")).unwrap();
        s.migrate_legacy_files(200);
        assert_eq!(fs::read_to_string(target.join("data.txt")).unwrap(), "keep");
    }
}
