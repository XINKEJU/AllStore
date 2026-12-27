//! SQLite local persistence: two databases plus a single writer.
//!
//! `cache.db` holds derived, rebuildable data (link verdicts, mirrors, source
//! indexes, shelves, update snapshots). `state.db` holds user data that must
//! survive a cache rebuild (ignored updates, download queue, view/window
//! preferences, operation history).
//!
//! Both databases are opened in WAL mode with a 5s busy timeout. All writes
//! go through [`write_cache`] / [`write_state`], which take a process-local
//! mutex and a Windows named mutex so the GUI and `--check-updates` scheduled
//! task can never overwrite each other. UI reads never take the write lock.
//!
//! On first run the legacy `*.json` files are imported once into the
//! corresponding tables; the JSON files are kept as a rollback copy.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::types::ValueRef;
use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params, params_from_iter,
};
use serde::Deserialize;
use serde_json::Value;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::w;

use crate::model::{App, ClassGroup, ClassItem};

const CACHE_SCHEMA: u32 = 2;
const STATE_SCHEMA: u32 = 1;
const BUSY_TIMEOUT_MS: u32 = 5000;
const BACKUP_AGE: Duration = Duration::from_secs(3600);

/// Operation history keeps this many rows; older rows are trimmed on insert.
pub const HISTORY_LIMIT: usize = 1000;

/// A source that returns less than 90% of its baseline is rejected as "thin".
/// Three consecutive thin answers in a row mean the shrink is real (a feed
/// genuinely delisted rows), so the third one is accepted and becomes the new
/// baseline. One flaky sweep can therefore never shrink the catalog.
pub const THIN_ACCEPT_STREAK: usize = 3;

const CACHE_DDL: &str = "
CREATE TABLE IF NOT EXISTS kv_cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, saved_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS url_checks (url TEXT PRIMARY KEY, ok INTEGER NOT NULL, checked_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS mirrors (name TEXT PRIMARY KEY, url TEXT NOT NULL, checked_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS gh_resolutions (repo TEXT PRIMARY KEY, url TEXT NOT NULL, tag TEXT NOT NULL, checked_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS source_meta (
    source TEXT PRIMARY KEY, fetched_at INTEGER NOT NULL, row_count INTEGER NOT NULL,
    baseline_count INTEGER NOT NULL, etag TEXT, last_modified TEXT, last_error TEXT,
    thin_streak INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS apps (
    source TEXT NOT NULL, origin_id TEXT NOT NULL,
    name TEXT NOT NULL, category TEXT, version TEXT, size INTEGER, downloads INTEGER,
    dl_a TEXT, dl_b TEXT, logo TEXT, hash TEXT, publisher TEXT, portable INTEGER,
    extra_json TEXT, PRIMARY KEY (source, origin_id)
);
CREATE INDEX IF NOT EXISTS idx_apps_source_cat ON apps (source, category);
CREATE INDEX IF NOT EXISTS idx_apps_name ON apps (name);
CREATE TABLE IF NOT EXISTS classes (code TEXT NOT NULL, id TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY (code, id));
CREATE TABLE IF NOT EXISTS shelves (source TEXT PRIMARY KEY, saved_at INTEGER NOT NULL, payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS update_snapshot (id INTEGER PRIMARY KEY CHECK (id = 1), saved_at INTEGER NOT NULL, payload TEXT NOT NULL);
CREATE VIRTUAL TABLE IF NOT EXISTS apps_fts USING fts5(name, publisher, category, content='apps', content_rowid='rowid');
CREATE TRIGGER IF NOT EXISTS apps_ai AFTER INSERT ON apps BEGIN
  INSERT INTO apps_fts(rowid, name, publisher, category) VALUES (new.rowid, new.name, new.publisher, new.category);
END;
CREATE TRIGGER IF NOT EXISTS apps_ad AFTER DELETE ON apps BEGIN
  INSERT INTO apps_fts(apps_fts, rowid, name, publisher, category) VALUES ('delete', old.rowid, old.name, old.publisher, old.category);
END;
CREATE TRIGGER IF NOT EXISTS apps_au AFTER UPDATE ON apps BEGIN
  INSERT INTO apps_fts(apps_fts, rowid, name, publisher, category) VALUES ('delete', old.rowid, old.name, old.publisher, old.category);
  INSERT INTO apps_fts(rowid, name, publisher, category) VALUES (new.rowid, new.name, new.publisher, new.category);
END;
";

const STATE_DDL: &str = "
CREATE TABLE IF NOT EXISTS kv_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS ignored_updates (
    origin_id TEXT PRIMARY KEY, version TEXT, payload TEXT, created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS download_queue (id INTEGER PRIMARY KEY AUTOINCREMENT, payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS action_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL, app_name TEXT NOT NULL, origin_id TEXT,
    result TEXT NOT NULL, detail TEXT, at INTEGER NOT NULL
);
";

/// Columns selected for an [`App`] row; keep in step with [`row_to_app`].
const APP_COLS: &str = "source, origin_id, name, category, version, size, downloads, dl_a, dl_b, logo, hash, publisher, portable, extra_json";
/// Columns selected for a [`SourceMeta`] row; keep in step with [`row_to_meta`].
const META_COLS: &str = "source, fetched_at, row_count, baseline_count, last_error, thin_streak";

struct Db {
    cache: Mutex<Connection>,
    state: Mutex<Connection>,
    /// Serializes all transactions inside this process before taking the
    /// cross-process named mutex. Lock order is always write -> named -> conn.
    write: Mutex<()>,
}

static DB: OnceLock<Db> = OnceLock::new();

/// Cross-process writer gate shared with the `--check-updates` task.
struct NamedWriter(HANDLE);

impl NamedWriter {
    fn acquire() -> Option<Self> {
        unsafe {
            let h = CreateMutexW(None, false, w!("Local\\AllStore-Writer")).ok()?;
            if WaitForSingleObject(h, BUSY_TIMEOUT_MS).0 == 0 {
                Some(Self(h))
            } else {
                let _ = CloseHandle(h);
                None
            }
        }
    }
}

impl Drop for NamedWriter {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn data_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var("LOCALAPPDATA").ok()?).join("AllStore"))
}

/// Add a column to an existing table when an older database predates it.
/// `CREATE TABLE IF NOT EXISTS` never alters an existing table, so schema
/// upgrades rely on this for additive columns.
fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    let mut exists = false;
    while let Some(row) = rows.next()? {
        exists = true;
        let name: String = row.get(1)?;
        if name == column {
            return Ok(());
        }
    }
    drop(rows);
    drop(stmt);
    if !exists {
        // The table belongs to the other database; nothing to add here.
        return Ok(());
    }
    conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))
}

/// Open one database, check integrity, run schema migration and keep a rolling
/// backup of `state.db`. A corrupt `cache.db` is quarantined and rebuilt;
/// a corrupt `state.db` is restored from its backup when available.
fn open_db(path: &Path, schema: u32, ddl: &str, durable: bool) -> Option<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok()?;
    }
    let conn = Connection::open(path).ok()?;
    let configured = conn
        .execute_batch(&format!(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout={BUSY_TIMEOUT_MS}; PRAGMA synchronous=NORMAL;"
        ))
        .is_ok();

    let ok = configured
        && conn
            .query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .is_some_and(|s| s == "ok");
    if !ok {
        drop(conn);
        let stamp = now_secs();
        let corrupt = path.with_file_name(format!(
            "{}.corrupt-{stamp}",
            path.file_name()?.to_string_lossy()
        ));
        let _ = std::fs::rename(path, &corrupt);
        for suffix in ["-wal", "-shm"] {
            let mut s = path.as_os_str().to_os_string();
            s.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(s));
        }
        crate::net::log(&format!("DB quarantined {:?}", path));
        if durable {
            let bak = path.with_extension("db.bak");
            if std::fs::copy(&bak, path).is_err() {
                crate::net::log("DB state backup unavailable, starting fresh");
            }
        }
        let conn = Connection::open(path).ok()?;
        conn.execute_batch(&format!(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout={BUSY_TIMEOUT_MS}; PRAGMA synchronous=NORMAL;"
        ))
        .ok()?;
        return migrate(conn, schema, ddl, durable);
    }
    migrate(conn, schema, ddl, durable)
}

fn migrate(conn: Connection, schema: u32, ddl: &str, durable: bool) -> Option<Connection> {
    let ver: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    if ver < schema {
        conn.execute_batch("BEGIN IMMEDIATE").ok()?;
        let res = conn.execute_batch(ddl).and_then(|_| {
            // Additive upgrades for databases created by older versions.
            ensure_column(
                &conn,
                "source_meta",
                "thin_streak",
                "INTEGER NOT NULL DEFAULT 0",
            )
        });
        let res = res.and_then(|_| conn.pragma_update(None, "user_version", schema));
        if res.is_err() {
            let _ = conn.execute_batch("ROLLBACK");
            return None;
        }
        conn.execute_batch("COMMIT").ok()?;
        crate::net::log(&format!("DB schema {ver} -> {schema}"));
    }
    if durable {
        let bak = conn
            .path()
            .map(|p| PathBuf::from(p).with_extension("db.bak"))
            .unwrap_or_else(|| PathBuf::from("state.db.bak"));
        let stale = std::fs::metadata(&bak)
            .and_then(|m| m.modified())
            .ok()
            .is_none_or(|t| {
                now_secs()
                    .saturating_sub(t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs())
                    > BACKUP_AGE.as_secs()
            });
        if stale {
            // VACUUM INTO is an online, consistent copy even in WAL mode.
            if let Some(s) = bak.to_str() {
                let _ = conn.execute("VACUUM INTO ?1", [s]);
            }
        }
    }
    Some(conn)
}

/// Initialize both databases once, then import legacy JSON caches if the
/// corresponding tables are empty. Any failure degrades cleanly to JSON.
pub fn init() -> bool {
    if DB.get().is_some() {
        return true;
    }
    let Some(dir) = data_dir() else { return false };
    let mut cache = match open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false) {
        Some(c) => c,
        None => {
            crate::net::log("DB cache init failed; using JSON fallback");
            return false;
        }
    };
    let mut state = match open_db(&dir.join("state.db"), STATE_SCHEMA, STATE_DDL, true) {
        Some(s) => s,
        None => {
            crate::net::log("DB state init failed; using JSON fallback");
            return false;
        }
    };
    if let Err(e) = migrate_json(&dir, &mut cache, &mut state, false) {
        crate::net::log(&format!("DB json import failed: {e}"));
    }
    let _ = DB.set(Db {
        cache: Mutex::new(cache),
        state: Mutex::new(state),
        write: Mutex::new(()),
    });
    crate::net::log("DB ready cache.db + state.db WAL");
    true
}

pub fn ready() -> bool {
    DB.get().is_some()
}

pub fn with_cache<T>(f: impl FnOnce(&Connection) -> T) -> Option<T> {
    let db = DB.get()?;
    let conn = db.cache.lock().ok()?;
    Some(f(&conn))
}

pub fn with_state<T>(f: impl FnOnce(&Connection) -> T) -> Option<T> {
    let db = DB.get()?;
    let conn = db.state.lock().ok()?;
    Some(f(&conn))
}

fn write_tx_with<T>(
    conn: &Mutex<Connection>,
    write: &Mutex<()>,
    f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
) -> Option<T> {
    let _local = write.lock().ok()?;
    let _named = NamedWriter::acquire()?;
    let mut guard = conn.lock().ok()?;
    let tx = guard
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .ok()?;
    let out = f(&tx).ok()?;
    tx.commit().ok()?;
    Some(out)
}

fn write_tx(
    conn: &Mutex<Connection>,
    write: &Mutex<()>,
    f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>,
) -> Option<()> {
    write_tx_with(conn, write, f)
}

pub fn write_cache(f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>) -> Option<()> {
    let db = DB.get()?;
    write_tx(&db.cache, &db.write, f)
}

pub fn write_state(f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>) -> Option<()> {
    let db = DB.get()?;
    write_tx(&db.state, &db.write, f)
}

// --- Legacy JSON import (one-time, non-destructive unless forced) ---

#[derive(Deserialize, Default)]
struct LegacyUrlCheck {
    #[serde(default)]
    checks: HashMap<String, LegacyVerdict>,
}
#[derive(Deserialize)]
struct LegacyVerdict {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    ts: u64,
}
#[derive(Deserialize, Default)]
struct LegacyMirrors {
    #[serde(default)]
    map: HashMap<String, LegacyMirror>,
}
#[derive(Deserialize)]
struct LegacyMirror {
    #[serde(default)]
    url: String,
    #[serde(default)]
    ts: u64,
}
#[derive(Deserialize, Default)]
struct LegacyGh {
    #[serde(default)]
    items: HashMap<String, LegacyGhEntry>,
}
#[derive(Deserialize)]
struct LegacyGhEntry {
    #[serde(default)]
    url: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    ts: u64,
}
#[derive(Deserialize, Default)]
struct LegacyUpdates {
    #[serde(default)]
    ignored: Vec<String>,
    #[serde(default)]
    ignored_items: Vec<crate::update::UpdateItem>,
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(p: &Path) -> Option<T> {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn migrate_json(
    dir: &Path,
    cache: &mut Connection,
    state: &mut Connection,
    force: bool,
) -> rusqlite::Result<()> {
    let tx = cache.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let n: u64 = tx.query_row("SELECT COUNT(*) FROM url_checks", [], |r| r.get(0))?;
    if (force || n == 0)
        && let Some(v) = read_json::<LegacyUrlCheck>(&dir.join("urlcheck.json"))
    {
        if force {
            tx.execute("DELETE FROM url_checks", [])?;
        }
        for (url, e) in v.checks {
            tx.execute(
                "INSERT OR REPLACE INTO url_checks (url, ok, checked_at) VALUES (?1, ?2, ?3)",
                params![url, e.ok as i64, e.ts as i64],
            )?;
        }
        crate::net::log("DB imported urlcheck.json");
    }
    let n: u64 = tx.query_row("SELECT COUNT(*) FROM mirrors", [], |r| r.get(0))?;
    if (force || n == 0)
        && let Some(v) = read_json::<LegacyMirrors>(&dir.join("mirrors.json"))
    {
        if force {
            tx.execute("DELETE FROM mirrors", [])?;
        }
        for (name, e) in v.map {
            tx.execute(
                "INSERT OR REPLACE INTO mirrors (name, url, checked_at) VALUES (?1, ?2, ?3)",
                params![name, e.url, e.ts as i64],
            )?;
        }
        crate::net::log("DB imported mirrors.json");
    }
    let n: u64 = tx.query_row("SELECT COUNT(*) FROM gh_resolutions", [], |r| r.get(0))?;
    if (force || n == 0)
        && let Some(v) = read_json::<LegacyGh>(&dir.join("github.json"))
    {
        if force {
            tx.execute("DELETE FROM gh_resolutions", [])?;
        }
        for (repo, e) in v.items {
            tx.execute(
                "INSERT OR REPLACE INTO gh_resolutions (repo, url, tag, checked_at) VALUES (?1, ?2, ?3, ?4)",
                params![repo, e.url, e.tag, e.ts as i64],
            )?;
        }
        crate::net::log("DB imported github.json");
    }
    tx.commit()?;

    let tx = state.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let n: u64 = tx.query_row("SELECT COUNT(*) FROM ignored_updates", [], |r| r.get(0))?;
    if (force || n == 0)
        && let Some(v) = read_json::<LegacyUpdates>(&dir.join("updates.json"))
        && !v.ignored.is_empty()
    {
        if force {
            tx.execute("DELETE FROM ignored_updates", [])?;
        }
        let now = now_secs();
        for id in &v.ignored {
            let payload = v
                .ignored_items
                .iter()
                .find(|i| &i.soft_id == id)
                .and_then(|i| serde_json::to_string(i).ok());
            tx.execute(
                "INSERT OR REPLACE INTO ignored_updates (origin_id, version, payload, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![id, Option::<String>::None, payload, now as i64],
            )?;
        }
        crate::net::log("DB imported ignored updates");
    }
    tx.commit()
}

/// Re-import the legacy JSON backups over the current cache tables. Returns
/// false when the database is unavailable or no legacy JSON file exists.
pub fn import_legacy_json() -> bool {
    let Some(dir) = data_dir() else {
        return false;
    };
    let any = [
        "urlcheck.json",
        "mirrors.json",
        "github.json",
        "updates.json",
    ]
    .iter()
    .any(|f| dir.join(f).exists());
    if !any {
        return false;
    }
    let Some(db) = DB.get() else {
        return false;
    };
    let Ok(_local) = db.write.lock() else {
        return false;
    };
    let Some(_named) = NamedWriter::acquire() else {
        return false;
    };
    let (Ok(mut cache), Ok(mut state)) = (db.cache.lock(), db.state.lock()) else {
        return false;
    };
    migrate_json(&dir, &mut cache, &mut state, true).is_ok()
}

// --- Stage-one KV APIs (row-level UPSERT instead of whole-file overwrite) ---

pub fn url_checks_all() -> HashMap<String, (bool, u64)> {
    with_cache(|c| {
        let mut stmt = c
            .prepare("SELECT url, ok, checked_at FROM url_checks")
            .ok()?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, i64>(2)? as u64,
                ))
            })
            .ok()?;
        Some(rows.flatten().map(|(u, ok, ts)| (u, (ok, ts))).collect())
    })
    .flatten()
    .unwrap_or_default()
}

/// Replace verdicts in one transaction and prune entries older than `keep_secs`.
pub fn save_url_checks(entries: &[(String, bool, u64)], keep_secs: u64) -> Option<()> {
    let cutoff = now_secs().saturating_sub(keep_secs) as i64;
    let owned = entries.to_vec();
    write_cache(|tx| {
        for (url, ok, ts) in &owned {
            tx.execute(
                "INSERT OR REPLACE INTO url_checks (url, ok, checked_at) VALUES (?1, ?2, ?3)",
                params![url, *ok as i64, *ts as i64],
            )?;
        }
        tx.execute("DELETE FROM url_checks WHERE checked_at < ?1", [cutoff])?;
        Ok(())
    })
}

pub fn mirrors_all() -> HashMap<String, (String, u64)> {
    with_cache(|c| {
        let mut stmt = c
            .prepare("SELECT name, url, checked_at FROM mirrors")
            .ok()?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? as u64,
                ))
            })
            .ok()?;
        Some(rows.flatten().map(|(n, u, ts)| (n, (u, ts))).collect())
    })
    .flatten()
    .unwrap_or_default()
}

pub fn save_mirrors(entries: &[(String, String, u64)], keep_secs: u64) -> Option<()> {
    let cutoff = now_secs().saturating_sub(keep_secs) as i64;
    let owned = entries.to_vec();
    write_cache(|tx| {
        for (name, url, ts) in &owned {
            tx.execute(
                "INSERT OR REPLACE INTO mirrors (name, url, checked_at) VALUES (?1, ?2, ?3)",
                params![name, url, *ts as i64],
            )?;
        }
        tx.execute("DELETE FROM mirrors WHERE checked_at < ?1", [cutoff])?;
        Ok(())
    })
}

pub fn gh_all() -> HashMap<String, (String, String, u64)> {
    with_cache(|c| {
        let mut stmt = c
            .prepare("SELECT repo, url, tag, checked_at FROM gh_resolutions")
            .ok()?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)? as u64,
                ))
            })
            .ok()?;
        Some(
            rows.flatten()
                .map(|(repo, url, tag, ts)| (repo, (url, tag, ts)))
                .collect(),
        )
    })
    .flatten()
    .unwrap_or_default()
}

pub fn save_gh(entries: &[(String, String, String, u64)]) -> Option<()> {
    let owned = entries.to_vec();
    write_cache(|tx| {
        for (repo, url, tag, ts) in &owned {
            tx.execute(
                "INSERT OR REPLACE INTO gh_resolutions (repo, url, tag, checked_at) VALUES (?1, ?2, ?3, ?4)",
                params![repo, url, tag, *ts as i64],
            )?;
        }
        Ok(())
    })
}

/// Ignored updates live in `state.db` so a cache rebuild never loses them.
pub fn ignored_all() -> (Vec<String>, Vec<crate::update::UpdateItem>) {
    with_state(|c| {
        let mut stmt = c
            .prepare("SELECT origin_id, payload FROM ignored_updates ORDER BY rowid")
            .ok()?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .ok()?;
        let mut ids = Vec::new();
        let mut items = Vec::new();
        for (id, payload) in rows.flatten() {
            ids.push(id);
            if let Some(p) = payload
                && let Ok(item) = serde_json::from_str::<crate::update::UpdateItem>(&p)
            {
                items.push(item);
            }
        }
        Some((ids, items))
    })
    .flatten()
    .unwrap_or_default()
}

pub fn save_ignored(ids: &[String], items: &[crate::update::UpdateItem]) -> Option<()> {
    let ids = ids.to_vec();
    let items = items.to_vec();
    write_state(|tx| {
        tx.execute("DELETE FROM ignored_updates", [])?;
        let now = now_secs();
        for id in &ids {
            let payload = items
                .iter()
                .find(|i| &i.soft_id == id)
                .and_then(|i| serde_json::to_string(i).ok());
            tx.execute(
                "INSERT OR REPLACE INTO ignored_updates (origin_id, version, payload, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![id, Option::<String>::None, payload, now as i64],
            )?;
        }
        Ok(())
    })
}

// --- Stage-two index layer: apps / classes / source_meta / shelves ---

fn source_is_thin(live: usize, baseline: usize) -> bool {
    baseline >= 60 && live * 10 < baseline * 9
}

fn leading_int(s: &str) -> Option<i64> {
    let s = s.trim();
    let end = s
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    s[..end].parse::<i64>().ok()
}

fn opt_text(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(idx)? {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Real(f) => Some(f.to_string()),
        ValueRef::Text(t) | ValueRef::Blob(t) => Some(String::from_utf8_lossy(t).into_owned()),
    })
}

fn row_to_app(r: &Row<'_>) -> rusqlite::Result<App> {
    let source: String = r.get(0)?;
    let origin_id: String = r.get(1)?;
    let extra: Option<String> = r.get(13)?;
    let mut app = extra
        .as_deref()
        .and_then(|s| serde_json::from_str::<App>(s).ok())
        .unwrap_or_default();
    if app.name.is_empty() {
        app.name = r.get(2)?;
    }
    if app.id.is_empty() {
        app.id = origin_id;
    }
    if app.category.is_none() {
        app.category = r.get(3)?;
    }
    if app.version.is_none() {
        app.version = r.get(4)?;
    }
    if app.size.is_none() {
        app.size = opt_text(r, 5)?;
    }
    if app.downloads.is_none() {
        app.downloads = opt_text(r, 6)?;
    }
    if app.dl_a.is_none() {
        app.dl_a = r.get(7)?;
    }
    if app.dl_b.is_none() {
        app.dl_b = r.get(8)?;
    }
    if app.logo.is_none() {
        app.logo = r.get(9)?;
    }
    if app.hash.is_none() {
        app.hash = r.get(10)?;
    }
    if app.publisher.is_none() {
        app.publisher = r.get(11)?;
    }
    if r.get::<_, Option<i64>>(12)?.unwrap_or(0) != 0 {
        app.portable = true;
    }
    app.source = Some(source);
    Ok(app)
}

fn catalog_order_in(c: &Connection) -> Vec<String> {
    c.query_row(
        "SELECT value FROM kv_cache WHERE key = 'catalog_order'",
        [],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
    .unwrap_or_default()
}

fn apps_all_in(c: &Connection) -> Vec<App> {
    let Ok(mut stmt) = c.prepare(&format!("SELECT {APP_COLS} FROM apps ORDER BY rowid")) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], row_to_app) else {
        return Vec::new();
    };
    let list: Vec<App> = rows.flatten().collect();
    let order = catalog_order_in(c);
    if order.is_empty() {
        return list;
    }
    let mut slots: Vec<Option<App>> = list.into_iter().map(Some).collect();
    let index: HashMap<String, usize> = slots
        .iter()
        .enumerate()
        .filter_map(|(i, a)| a.as_ref().map(|a| (format!("{}:{}", a.origin(), a.id), i)))
        .collect();
    let mut out: Vec<App> = Vec::with_capacity(slots.len());
    for key in order {
        if let Some(&i) = index.get(&key)
            && let Some(a) = slots[i].take()
        {
            out.push(a);
        }
    }
    for a in slots.into_iter().flatten() {
        out.push(a);
    }
    out
}

/// Every catalog row in the saved merge order (or insertion order when no
/// order was saved yet).
pub fn apps_all() -> Vec<App> {
    with_cache(apps_all_in).unwrap_or_default()
}

fn source_rows_in(c: &Connection, source: &str) -> Vec<App> {
    let Ok(mut stmt) = c.prepare(&format!(
        "SELECT {APP_COLS} FROM apps WHERE source = ?1 ORDER BY rowid"
    )) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([source], row_to_app) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

pub fn source_rows(source: &str) -> Vec<App> {
    with_cache(|c| source_rows_in(c, source)).unwrap_or_default()
}

fn classes_all_in(c: &Connection) -> Vec<ClassGroup> {
    let Ok(mut stmt) = c.prepare("SELECT code, id, name FROM classes ORDER BY rowid") else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut groups: Vec<ClassGroup> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (code, id, name) in rows.flatten() {
        let i = *index.entry(code.clone()).or_insert_with(|| {
            groups.push(ClassGroup {
                code,
                list: Vec::new(),
            });
            groups.len() - 1
        });
        groups[i].list.push(ClassItem { id, name });
    }
    groups
}

pub fn classes_all() -> Vec<ClassGroup> {
    with_cache(classes_all_in).unwrap_or_default()
}

pub fn save_classes(classes: &[ClassGroup]) {
    let classes = classes.to_vec();
    let _ = write_cache(|tx| {
        tx.execute("DELETE FROM classes", [])?;
        for group in &classes {
            for item in &group.list {
                tx.execute(
                    "INSERT OR REPLACE INTO classes (code, id, name) VALUES (?1, ?2, ?3)",
                    params![group.code, item.id, item.name],
                )?;
            }
        }
        Ok(())
    });
}

fn save_catalog_order_in(c: &Connection, apps: &[App]) -> rusqlite::Result<()> {
    let order: Vec<String> = apps
        .iter()
        .map(|a| format!("{}:{}", a.origin(), a.id))
        .collect();
    let json = serde_json::to_string(&order).unwrap_or_else(|_| "[]".into());
    c.execute(
        "INSERT OR REPLACE INTO kv_cache (key, value, saved_at) VALUES ('catalog_order', ?1, ?2)",
        params![json, now_secs() as i64],
    )?;
    Ok(())
}

pub fn save_catalog_order(apps: &[App]) {
    let _ = write_cache(|tx| save_catalog_order_in(tx, apps));
}

pub fn catalog_saved_at() -> u64 {
    with_cache(|c| {
        c.query_row(
            "SELECT value FROM kv_cache WHERE key = 'catalog_saved_at'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
    })
    .unwrap_or(0)
}

pub fn set_catalog_saved_at(ts: u64) {
    let _ = write_cache(|tx| {
        tx.execute(
            "INSERT OR REPLACE INTO kv_cache (key, value, saved_at) VALUES ('catalog_saved_at', ?1, ?2)",
            params![ts.to_string(), ts as i64],
        )?;
        Ok(())
    });
}

/// Outcome of committing one source's catalog rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    /// Rows replaced (or a base index created on the first fetch).
    Committed,
    /// HTTP 304: the old rows are still current, only `fetched_at` advanced.
    NotModified,
    /// The source returned far fewer rows than its baseline; the old rows were
    /// kept and the rejection counted toward [`THIN_ACCEPT_STREAK`].
    RejectedThin { live: usize, baseline: usize },
    /// SQLite is not ready or the transaction failed; the caller should use
    /// the live list it already has in memory.
    Unavailable,
}

fn commit_source_tx(
    tx: &Transaction<'_>,
    source: &str,
    rows: &[App],
    etag: Option<&str>,
    last_modified: Option<&str>,
    not_modified: bool,
) -> rusqlite::Result<CommitOutcome> {
    let old: Option<(u64, u64, Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT baseline_count, thin_streak, etag, last_modified FROM source_meta WHERE source = ?1",
            [source],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?.max(0) as u64,
                    r.get::<_, i64>(1)?.max(0) as u64,
                    r.get(2)?,
                    r.get(3)?,
                ))
            },
        )
        .optional()?;
    let has_meta = old.is_some();
    let (old_baseline, old_streak, old_etag, old_lm) = match old {
        Some((b, s, e, l)) => (b, s, e, l),
        None => (0, 0, None, None),
    };

    if not_modified {
        if !has_meta {
            return Ok(CommitOutcome::NotModified);
        }
        tx.execute(
            "UPDATE source_meta SET fetched_at = ?2, last_error = NULL, thin_streak = 0 WHERE source = ?1",
            params![source, now_secs() as i64],
        )?;
        return Ok(CommitOutcome::NotModified);
    }

    // One primary key per (source, origin_id): duplicates inside one feed would
    // otherwise fail the batch insert or double-count rows.
    let mut seen: HashSet<&str> = HashSet::with_capacity(rows.len());
    let mut unique: Vec<App> = Vec::with_capacity(rows.len());
    for a in rows {
        if seen.insert(a.id.as_str()) {
            let mut a = a.clone();
            a.source = Some(source.to_string());
            unique.push(a);
        }
    }
    let live = unique.len();
    let baseline = old_baseline as usize;
    let thin = source_is_thin(live, baseline);
    if thin {
        let next = old_streak.saturating_add(1);
        if next < THIN_ACCEPT_STREAK as u64 {
            let msg = format!(
                "仅返回 {live} 行，低于基线 {baseline} 的 90%（连续第 {next} 次），已保留上次目录"
            );
            tx.execute(
                "UPDATE source_meta SET last_error = ?2, thin_streak = ?3 WHERE source = ?1",
                params![source, msg, next as i64],
            )?;
            return Ok(CommitOutcome::RejectedThin { live, baseline });
        }
        // Repeated thin answers mean the shrink is real: accept it as the new
        // baseline instead of rejecting the feed forever.
    }
    let new_baseline = if thin { live } else { baseline.max(live) };
    let now = now_secs() as i64;

    tx.execute("DELETE FROM apps WHERE source = ?1", [source])?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO apps (source, origin_id, name, category, version, size, downloads, dl_a, dl_b, logo, hash, publisher, portable, extra_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )?;
        for a in &unique {
            let extra = serde_json::to_string(a).unwrap_or_default();
            let size = a.size.as_deref().and_then(leading_int);
            let downloads = a.downloads.as_deref().and_then(leading_int);
            stmt.execute(params![
                source,
                a.id,
                a.name,
                a.category,
                a.version,
                size,
                downloads,
                a.dl_a,
                a.dl_b,
                a.logo,
                a.hash,
                a.publisher,
                a.portable as i64,
                extra,
            ])?;
        }
    }
    let new_etag = etag.map(str::to_owned).or(old_etag);
    let new_lm = last_modified.map(str::to_owned).or(old_lm);
    tx.execute(
        "INSERT OR REPLACE INTO source_meta (source, fetched_at, row_count, baseline_count, etag, last_modified, last_error, thin_streak)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 0)",
        params![
            source,
            now,
            live as i64,
            new_baseline as i64,
            new_etag,
            new_lm
        ],
    )?;
    Ok(CommitOutcome::Committed)
}

/// Atomically replace one source's catalog rows. A thin answer is rejected
/// (old rows kept) until [`THIN_ACCEPT_STREAK`] consecutive thin answers show
/// the shrink is genuine. `not_modified` marks an HTTP 304 refresh.
pub fn commit_source_apps(
    source: &str,
    rows: &[App],
    etag: Option<&str>,
    last_modified: Option<&str>,
    not_modified: bool,
) -> CommitOutcome {
    let Some(db) = DB.get() else {
        return CommitOutcome::Unavailable;
    };
    let res = write_tx_with(&db.cache, &db.write, |tx| {
        commit_source_tx(tx, source, rows, etag, last_modified, not_modified)
    });
    match res {
        Some(outcome) => outcome,
        None => {
            crate::net::log(&format!("DB commit_source unavailable source={source}"));
            CommitOutcome::Unavailable
        }
    }
}

/// Record that a source failed this round without touching its rows or
/// baselines; only `last_error` is updated (diagnostics shows it).
pub fn source_error(source: &str, message: &str) {
    let _ = write_cache(|tx| {
        tx.execute(
            "INSERT INTO source_meta (source, fetched_at, row_count, baseline_count, etag, last_modified, last_error, thin_streak)
             VALUES (?1, 0, 0, 0, NULL, NULL, ?2, 0)
             ON CONFLICT(source) DO UPDATE SET last_error = excluded.last_error",
            params![source, message],
        )?;
        Ok(())
    });
}

#[derive(Debug, Clone, Default)]
pub struct SourceMeta {
    pub source: String,
    pub fetched_at: u64,
    pub row_count: usize,
    pub baseline_count: usize,
    pub last_error: Option<String>,
    pub thin_streak: usize,
}

fn row_to_meta(r: &Row<'_>) -> rusqlite::Result<SourceMeta> {
    Ok(SourceMeta {
        source: r.get(0)?,
        fetched_at: r.get::<_, i64>(1)?.max(0) as u64,
        row_count: r.get::<_, i64>(2)?.max(0) as usize,
        baseline_count: r.get::<_, i64>(3)?.max(0) as usize,
        last_error: r.get(4)?,
        thin_streak: r.get::<_, i64>(5)?.max(0) as usize,
    })
}

pub fn source_meta_all() -> Vec<SourceMeta> {
    with_cache(|c| {
        let Ok(mut stmt) = c.prepare(&format!(
            "SELECT {META_COLS} FROM source_meta ORDER BY rowid"
        )) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], row_to_meta) else {
            return Vec::new();
        };
        rows.flatten().collect()
    })
    .unwrap_or_default()
}

// --- Conditional GET validators (keyed by URL, stored in kv_cache) ---

const COND_PREFIX: &str = "cond:";

pub fn url_conditional_headers(url: &str) -> Vec<(&'static str, String)> {
    let key = format!("{COND_PREFIX}{url}");
    let raw = with_cache(|c| {
        c.query_row("SELECT value FROM kv_cache WHERE key = ?1", [&key], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .ok()
        .flatten()
    })
    .flatten();
    let Some(raw) = raw else { return Vec::new() };
    let Ok((etag, lm)) = serde_json::from_str::<(Option<String>, Option<String>)>(&raw) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(2);
    if let Some(e) = etag.filter(|s| !s.is_empty()) {
        out.push(("If-None-Match", e));
    }
    if let Some(l) = lm.filter(|s| !s.is_empty()) {
        out.push(("If-Modified-Since", l));
    }
    out
}

pub fn save_url_conditional(url: &str, etag: Option<String>, last_modified: Option<String>) {
    if etag.is_none() && last_modified.is_none() {
        return;
    }
    let key = format!("{COND_PREFIX}{url}");
    let Ok(value) = serde_json::to_string(&(etag, last_modified)) else {
        return;
    };
    let _ = write_cache(|tx| {
        tx.execute(
            "INSERT OR REPLACE INTO kv_cache (key, value, saved_at) VALUES (?1, ?2, ?3)",
            params![key, value, now_secs() as i64],
        )?;
        Ok(())
    });
}

// --- Shelves & update snapshot ---

fn shelf_save_in(c: &Connection, source: &str, value: &Value) -> rusqlite::Result<()> {
    let payload = value.to_string();
    c.execute(
        "INSERT OR REPLACE INTO shelves (source, saved_at, payload) VALUES (?1, ?2, ?3)",
        params![source, now_secs() as i64, payload],
    )?;
    Ok(())
}

pub fn shelf_save(source: &str, value: &Value) {
    let _ = write_cache(|tx| shelf_save_in(tx, source, value));
}

fn shelf_load_in(c: &Connection, source: &str) -> Option<(u64, Value)> {
    let (ts, payload): (i64, String) = c
        .query_row(
            "SELECT saved_at, payload FROM shelves WHERE source = ?1",
            [source],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()
        .flatten()?;
    let value = serde_json::from_str::<Value>(&payload).ok()?;
    Some((ts.max(0) as u64, value))
}

pub fn shelf_load(source: &str) -> Option<(u64, Value)> {
    with_cache(|c| shelf_load_in(c, source)).flatten()
}

fn snapshot_save_in(c: &Connection, value: &Value) -> rusqlite::Result<()> {
    let payload = value.to_string();
    c.execute(
        "INSERT OR REPLACE INTO update_snapshot (id, saved_at, payload) VALUES (1, ?1, ?2)",
        params![now_secs() as i64, payload],
    )?;
    Ok(())
}

pub fn snapshot_save(value: &Value) {
    let _ = write_cache(|tx| snapshot_save_in(tx, value));
}

fn snapshot_load_in(c: &Connection) -> Option<(u64, Value)> {
    let (ts, payload): (i64, String) = c
        .query_row(
            "SELECT saved_at, payload FROM update_snapshot WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()
        .flatten()?;
    let value = serde_json::from_str::<Value>(&payload).ok()?;
    Some((ts.max(0) as u64, value))
}

pub fn snapshot_load() -> Option<(u64, Value)> {
    with_cache(snapshot_load_in).flatten()
}

// --- Stage-three state: kv, queue, history ---

pub fn state_kv(key: &str) -> Option<String> {
    with_state(|c| {
        c.query_row("SELECT value FROM kv_state WHERE key = ?1", [key], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .ok()
        .flatten()
    })
    .flatten()
}

pub fn set_state_kv(key: &str, value: &str) {
    let _ = write_state(|tx| {
        tx.execute(
            "INSERT OR REPLACE INTO kv_state (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    });
}

pub fn queue_load() -> Vec<String> {
    with_state(|c| {
        let Ok(mut stmt) = c.prepare("SELECT payload FROM download_queue ORDER BY id") else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.flatten().collect()
    })
    .unwrap_or_default()
}

pub fn queue_replace(rows: &[String]) {
    let _ = write_state(|tx| {
        tx.execute("DELETE FROM download_queue", [])?;
        for row in rows {
            tx.execute("INSERT INTO download_queue (payload) VALUES (?1)", [row])?;
        }
        Ok(())
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub kind: String,
    pub app_name: String,
    pub origin_id: Option<String>,
    pub result: String,
    pub detail: Option<String>,
    pub at: u64,
}

fn history_add_in(
    tx: &Transaction<'_>,
    kind: &str,
    app_name: &str,
    origin_id: Option<&str>,
    result: &str,
    detail: Option<&str>,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO action_history (kind, app_name, origin_id, result, detail, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![kind, app_name, origin_id, result, detail, now_secs() as i64],
    )?;
    tx.execute(
        "DELETE FROM action_history WHERE id NOT IN (SELECT id FROM action_history ORDER BY id DESC LIMIT ?1)",
        [HISTORY_LIMIT as i64],
    )?;
    Ok(())
}

pub fn history_add(
    kind: &str,
    app_name: &str,
    origin_id: Option<&str>,
    result: &str,
    detail: Option<&str>,
) {
    let _ = write_state(|tx| history_add_in(tx, kind, app_name, origin_id, result, detail));
}

fn history_list_in(c: &Connection, limit: usize) -> Vec<HistoryEntry> {
    let Ok(mut stmt) = c.prepare(
        "SELECT kind, app_name, origin_id, result, detail, at FROM action_history ORDER BY id DESC LIMIT ?1",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([limit as i64], |r| {
        Ok(HistoryEntry {
            kind: r.get(0)?,
            app_name: r.get(1)?,
            origin_id: r.get(2)?,
            result: r.get(3)?,
            detail: r.get(4)?,
            at: r.get::<_, i64>(5)?.max(0) as u64,
        })
    }) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

pub fn history_list(limit: usize) -> Vec<HistoryEntry> {
    with_state(|c| history_list_in(c, limit)).unwrap_or_default()
}

// --- Clear cache / diagnostics ---

fn clear_cache_in(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "DELETE FROM apps;
         DELETE FROM classes;
         DELETE FROM shelves;
         DELETE FROM update_snapshot;
         DELETE FROM url_checks;
         DELETE FROM mirrors;
         DELETE FROM gh_resolutions;
         DELETE FROM kv_cache;
         DELETE FROM source_meta;",
    )?;
    // DELETE on apps fires the FTS triggers; rebuild guarantees the index and
    // content table match even if an older database was left inconsistent.
    c.execute_batch("INSERT INTO apps_fts(apps_fts) VALUES('rebuild');")
}

pub fn clear_cache_tables() -> Option<()> {
    write_cache(|tx| clear_cache_in(tx))
}

pub struct Diagnostics {
    pub storage: String,
    pub sources: Vec<String>,
}

fn fmt_bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    let f = n as f64;
    if f >= KB * KB * KB {
        format!("{:.2} GB", f / (KB * KB * KB))
    } else if f >= KB * KB {
        format!("{:.1} MB", f / (KB * KB))
    } else if f >= KB {
        format!("{:.0} KB", f / KB)
    } else {
        format!("{n} B")
    }
}

fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    let Ok(rd) = std::fs::read_dir(path) else {
        return 0;
    };
    rd.flatten()
        .map(|e| dir_size(&e.path()))
        .fold(0u64, u64::saturating_add)
}

fn age_text(ts: u64) -> String {
    if ts == 0 {
        return "从未".into();
    }
    let d = now_secs().saturating_sub(ts);
    if d < 60 {
        "刚刚".into()
    } else if d < 3600 {
        format!("{} 分钟前", d / 60)
    } else if d < 86_400 {
        format!("{} 小时前", d / 3600)
    } else {
        format!("{} 天前", d / 86_400)
    }
}

fn short(s: &str, max: usize) -> String {
    let line: String = s
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if line.chars().count() <= max {
        return line;
    }
    let mut out: String = line.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn meta_line(m: &SourceMeta) -> String {
    let mut s = format!(
        "{}  {}/{} 行  ·  更新于 {}",
        m.source,
        m.row_count,
        m.baseline_count.max(m.row_count),
        age_text(m.fetched_at)
    );
    if let Some(err) = m.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
        s.push_str("  ·  ");
        s.push_str(&short(err, 60));
    } else if m.thin_streak > 0 {
        s.push_str(&format!("  ·  连续瘦源 {} 次", m.thin_streak));
    }
    s
}

fn storage_stats() -> String {
    let dir = data_dir();
    let cache = dir
        .as_ref()
        .map(|d| dir_size(&d.join("cache.db")))
        .unwrap_or(0);
    let state = dir
        .as_ref()
        .map(|d| dir_size(&d.join("state.db")))
        .unwrap_or(0);
    let files = crate::persist::files_dir()
        .map(|p| dir_size(&p))
        .unwrap_or(0);
    let rows: i64 = with_cache(|c| {
        c.query_row("SELECT COUNT(*) FROM apps", [], |r| r.get(0))
            .unwrap_or(0)
    })
    .unwrap_or(0);
    format!(
        "cache.db {}  ·  state.db {}  ·  files {}  ·  索引 {} 条",
        fmt_bytes(cache),
        fmt_bytes(state),
        fmt_bytes(files),
        rows
    )
}

pub fn diagnostics() -> Diagnostics {
    let metas = source_meta_all();
    let mut by_name: HashMap<String, SourceMeta> = metas
        .iter()
        .cloned()
        .map(|m| (m.source.clone(), m))
        .collect();
    let builtin = [
        crate::source::LENOVO,
        crate::source::TENCENT,
        crate::sources::github::GITHUB,
        crate::source::STORE,
        crate::source::CHOCO,
        crate::source::SCOOP,
    ];
    let mut sources = Vec::new();
    for name in builtin {
        if let Some(m) = by_name.remove(name) {
            sources.push(meta_line(&m));
        } else {
            sources.push(format!("{name}  未抓取"));
        }
    }
    for m in metas.iter().filter(|m| by_name.contains_key(&m.source)) {
        sources.push(meta_line(m));
    }
    Diagnostics {
        storage: storage_stats(),
        sources,
    }
}

fn date_stamp(ts: u64) -> String {
    let days = (ts / 86_400) as i64;
    let secs = ts % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

fn hide_token_params(mut line: String) -> String {
    for key in ["access_token=", "token="] {
        let mut out = String::with_capacity(line.len());
        let mut rest = line.as_str();
        while let Some(i) = rest.find(key) {
            let (head, tail) = rest.split_at(i + key.len());
            out.push_str(head);
            let end = tail
                .find(|c: char| c == '&' || c.is_whitespace() || c == '"')
                .unwrap_or(tail.len());
            out.push_str("***");
            rest = &tail[end..];
        }
        out.push_str(rest);
        line = out;
    }
    line
}

fn redact(line: &str) -> String {
    let mut s = line.to_string();
    if let Ok(home) = std::env::var("USERPROFILE")
        && !home.is_empty()
    {
        s = s.replace(&home, "%USERPROFILE%");
    }
    hide_token_params(s)
}

/// Write a plain-text support bundle (schema versions, storage/source status,
/// recent history and a redacted log tail) next to the databases.
pub fn export_diagnostics() -> Option<PathBuf> {
    let dir = data_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let d = diagnostics();
    let cache_ver: i64 = with_cache(|c| {
        c.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap_or(0)
    })
    .unwrap_or(0);
    let state_ver: i64 = with_state(|c| {
        c.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap_or(0)
    })
    .unwrap_or(0);
    let now = now_secs();
    let mut out = String::new();
    out.push_str("AllStore 诊断包\n");
    out.push_str(&format!("版本: {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("生成时间: {}（UTC，{}）\n", date_stamp(now), now));
    out.push_str(&format!(
        "schema: cache.db v{cache_ver} · state.db v{state_ver}\n"
    ));
    out.push_str("\n[存储]\n");
    out.push_str(&d.storage);
    out.push('\n');
    out.push_str("\n[来源]\n");
    for line in &d.sources {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("\n[操作历史]\n");
    let hist = history_list(15);
    if hist.is_empty() {
        out.push_str("（暂无）\n");
    }
    for h in hist {
        out.push_str(&format!(
            "{}  {}  {}  {}  {}  {}\n",
            age_text(h.at),
            h.kind,
            h.app_name,
            h.origin_id.unwrap_or_default(),
            h.result,
            h.detail.unwrap_or_default()
        ));
    }
    out.push_str("\n[日志尾部]\n");
    // `net::log` writes to `%TEMP%\allstore.log`, not next to the databases.
    let log_path = std::env::var("TEMP")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dir.clone())
        .join("allstore.log");
    if let Ok(log) = std::fs::read_to_string(&log_path) {
        let lines: Vec<&str> = log.lines().collect();
        let start = lines.len().saturating_sub(150);
        for line in &lines[start..] {
            out.push_str(&redact(line));
            out.push('\n');
        }
    } else {
        out.push_str("（无日志）\n");
    }
    let path = dir.join(format!("diagnostics-{}.txt", date_stamp(now)));
    std::fs::write(&path, out).ok()?;
    Some(path)
}

// --- Full-text search ---

fn like_escape(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    for ch in term.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn search_in(c: &Connection, keyword: &str, limit: usize) -> Vec<App> {
    let kw = keyword.trim();
    if kw.is_empty() || limit == 0 {
        return Vec::new();
    }
    let terms: Vec<&str> = kw.split_whitespace().collect();
    let mut out: Vec<App> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    // 1) FTS5 prefix query: ranked, case-insensitive, handles latin tokens.
    let fts_terms: Vec<String> = terms
        .iter()
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(|t| format!("\"{}\"*", t.replace('"', "\"\"")))
        .collect();
    if !fts_terms.is_empty() {
        let query = fts_terms.join(" AND ");
        let rowids: Vec<i64> = c
            .prepare("SELECT rowid FROM apps_fts WHERE apps_fts MATCH ?1 ORDER BY rank LIMIT ?2")
            .and_then(|mut st| {
                let rows = st.query_map(params![query, limit as i64], |r| r.get::<_, i64>(0))?;
                Ok(rows.flatten().collect::<Vec<i64>>())
            })
            .unwrap_or_default();
        if let Ok(mut stmt) = c.prepare(&format!("SELECT {APP_COLS} FROM apps WHERE rowid = ?1")) {
            for rowid in rowids {
                if out.len() >= limit {
                    break;
                }
                if let Ok(app) = stmt.query_row([rowid], row_to_app) {
                    let key = (app.origin().to_string(), app.id.clone());
                    if seen.insert(key) {
                        out.push(app);
                    }
                }
            }
        }
    }

    // 2) LIKE substring fallback (AND across terms): catches CJK words that
    // are not a token prefix, e.g. "输入法" inside "搜狗输入法".
    let mut clauses: Vec<&str> = Vec::with_capacity(terms.len());
    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
    for t in &terms {
        clauses.push("(name LIKE ? ESCAPE '\\' OR COALESCE(publisher, '') LIKE ? ESCAPE '\\' OR COALESCE(category, '') LIKE ? ESCAPE '\\')");
        let pat = format!("%{}%", like_escape(t));
        vals.push(pat.clone().into());
        vals.push(pat.clone().into());
        vals.push(pat.into());
    }
    let sql = format!(
        "SELECT {APP_COLS} FROM apps WHERE {} ORDER BY rowid LIMIT ?",
        clauses.join(" AND ")
    );
    vals.push((limit as i64).into());
    if out.len() < limit
        && let Ok(mut stmt) = c.prepare(&sql)
        && let Ok(rows) = stmt.query_map(params_from_iter(vals.iter()), row_to_app)
    {
        for app in rows.flatten() {
            if out.len() >= limit {
                break;
            }
            let key = (app.origin().to_string(), app.id.clone());
            if seen.insert(key) {
                out.push(app);
            }
        }
    }
    out
}

/// Full-text search over the catalog index, returning up to `limit` rows.
pub fn search_apps(keyword: &str, limit: usize) -> Vec<App> {
    with_cache(|c| search_in(c, keyword, limit)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let unique = now_secs()
            ^ std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64;
        let p = std::env::temp_dir().join(format!("allstore-db-{tag}-{unique}"));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn app(id: &str, name: &str) -> App {
        App {
            id: id.to_string(),
            name: name.to_string(),
            source: Some("t".into()),
            ..Default::default()
        }
    }

    fn bake(source: &str, n: usize) -> Vec<App> {
        (0..n)
            .map(|i| App {
                id: format!("a{i}"),
                name: format!("App {i}"),
                source: Some(source.into()),
                ..Default::default()
            })
            .collect()
    }

    fn meta_of(
        cache: &Connection,
        source: &str,
    ) -> (
        u64,
        u64,
        Option<String>,
        Option<String>,
        Option<String>,
        u64,
    ) {
        cache
            .query_row(
                "SELECT row_count, baseline_count, etag, last_modified, last_error, thin_streak FROM source_meta WHERE source = ?1",
                [source],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? as u64,
                        r.get::<_, i64>(1)? as u64,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get::<_, i64>(5)? as u64,
                    ))
                },
            )
            .unwrap()
    }

    #[test]
    fn schema_creates_both_databases_with_fts5_and_version() {
        let dir = tmp_dir("schema");
        let cache = open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false).unwrap();
        let state = open_db(&dir.join("state.db"), STATE_SCHEMA, STATE_DDL, true).unwrap();
        let v: u32 = cache
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, CACHE_SCHEMA);
        let mode: String = cache
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let fts: u64 = cache
            .query_row("SELECT COUNT(*) FROM apps_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts, 0);
        cache
            .execute(
                "INSERT INTO apps (source, origin_id, name) VALUES ('t','1','7-Zip')",
                [],
            )
            .unwrap();
        let hit: String = cache
            .query_row(
                "SELECT name FROM apps_fts WHERE apps_fts MATCH '\"7-Zip\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hit, "7-Zip");
        // The additive column exists on a fresh database too.
        cache
            .execute(
                "INSERT INTO source_meta (source, fetched_at, row_count, baseline_count, last_error, thin_streak) VALUES ('t', 1, 1, 1, NULL, 0)",
                [],
            )
            .unwrap();
        assert!(
            state
                .query_row("SELECT COUNT(*) FROM ignored_updates", [], |r| r
                    .get::<_, i64>(0))
                .is_ok()
        );
        drop(cache);
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_json_imports_once_without_deleting_sources() {
        let dir = tmp_dir("migrate");
        std::fs::write(
            dir.join("urlcheck.json"),
            r#"{"checks":{"https://a/x.exe":{"ok":false,"ts":12345}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("mirrors.json"),
            r#"{"map":{"7-Zip":{"url":"https://b/7z.exe","ts":23456}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("github.json"),
            r#"{"items":{"a/b":{"url":"https://c/b.exe","tag":"v1.2","ts":34567}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("updates.json"),
            r#"{"checked_at":1,"items":[],"ignored":["soft-9"],"catalog":[]}"#,
        )
        .unwrap();
        let mut cache = open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false).unwrap();
        let mut state = open_db(&dir.join("state.db"), STATE_SCHEMA, STATE_DDL, true).unwrap();
        migrate_json(&dir, &mut cache, &mut state, false).unwrap();
        let ok: i64 = cache
            .query_row(
                "SELECT ok FROM url_checks WHERE url='https://a/x.exe'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ok, 0);
        let m: String = cache
            .query_row("SELECT url FROM mirrors WHERE name='7-Zip'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(m, "https://b/7z.exe");
        let g: String = cache
            .query_row("SELECT tag FROM gh_resolutions WHERE repo='a/b'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(g, "v1.2");
        let ids: String = state
            .query_row("SELECT origin_id FROM ignored_updates", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ids, "soft-9");
        assert!(dir.join("urlcheck.json").exists());
        // Second import is a no-op: existing DB rows win.
        cache
            .execute("UPDATE url_checks SET ok=1 WHERE url='https://a/x.exe'", [])
            .unwrap();
        migrate_json(&dir, &mut cache, &mut state, false).unwrap();
        let ok: i64 = cache
            .query_row(
                "SELECT ok FROM url_checks WHERE url='https://a/x.exe'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ok, 1);
        drop(cache);
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forced_reimport_replaces_the_index_from_json() {
        let dir = tmp_dir("reimport");
        std::fs::write(
            dir.join("urlcheck.json"),
            r#"{"checks":{"https://a/x.exe":{"ok":true,"ts":222}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("mirrors.json"),
            r#"{"map":{"App":{"url":"https://m/app.exe","ts":333}}}"#,
        )
        .unwrap();
        let mut cache = open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false).unwrap();
        let mut state = open_db(&dir.join("state.db"), STATE_SCHEMA, STATE_DDL, true).unwrap();
        cache
            .execute_batch(
                "INSERT INTO url_checks (url, ok, checked_at) VALUES ('https://a/x.exe', 0, 111), ('https://gone/x.exe', 1, 111);
                 INSERT INTO mirrors (name, url, checked_at) VALUES ('App', 'https://old/app.exe', 111), ('Old', 'https://old/old.exe', 111);",
            )
            .unwrap();
        migrate_json(&dir, &mut cache, &mut state, true).unwrap();
        let ok: i64 = cache
            .query_row(
                "SELECT ok FROM url_checks WHERE url='https://a/x.exe'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ok, 1);
        let urls: u64 = cache
            .query_row("SELECT COUNT(*) FROM url_checks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(urls, 1);
        let m: String = cache
            .query_row("SELECT url FROM mirrors WHERE name='App'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(m, "https://m/app.exe");
        let mirrors: u64 = cache
            .query_row("SELECT COUNT(*) FROM mirrors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mirrors, 1);
        drop(cache);
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_cache_is_quarantined_and_rebuilt() {
        let dir = tmp_dir("corrupt");
        let p = dir.join("cache.db");
        std::fs::write(&p, b"not a sqlite database at all").unwrap();
        let cache = open_db(&p, CACHE_SCHEMA, CACHE_DDL, false).unwrap();
        let v: u32 = cache
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, CACHE_SCHEMA);
        assert!(dir.read_dir().unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("cache.db.corrupt-")
        }));
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_writers_do_not_lose_rows() {
        let dir = tmp_dir("threads");
        let cache =
            Mutex::new(open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false).unwrap());
        let write = Mutex::new(());
        std::thread::scope(|s| {
            for t in 0..4 {
                let cache = &cache;
                let write = &write;
                s.spawn(move || {
                    for i in 0..20 {
                        write_tx(cache, write, |tx| {
                            tx.execute(
                                "INSERT OR REPLACE INTO url_checks (url, ok, checked_at) VALUES (?1, 1, 9999)",
                                [format!("https://t{t}/{i}")],
                            )?;
                            Ok(())
                        })
                        .unwrap();
                    }
                });
            }
        });
        let n: u64 = cache
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM url_checks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 80);
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shelves_and_snapshot_store_independent_transactions() {
        let dir = tmp_dir("shelves");
        let cache =
            Mutex::new(open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false).unwrap());
        let write = Mutex::new(());
        let shelf = serde_json::json!({"saved_at": 42, "apps": [{"softID": "A"}]});
        let snap = serde_json::json!({"checked_at": 7, "items": []});
        write_tx(&cache, &write, |tx| shelf_save_in(tx, "Scoop", &shelf)).unwrap();
        write_tx(&cache, &write, |tx| snapshot_save_in(tx, &snap)).unwrap();
        let guard = cache.lock().unwrap();
        let (_, got_shelf) = shelf_load_in(&guard, "Scoop").expect("shelf saved");
        assert_eq!(got_shelf["apps"][0]["softID"], "A");
        let (_, got_snap) = snapshot_load_in(&guard).expect("snapshot saved");
        assert_eq!(got_snap["checked_at"], 7);
        drop(guard);
        // Updating one does not disturb the other.
        write_tx(&cache, &write, |tx| {
            shelf_save_in(tx, "Scoop", &serde_json::json!({"apps": []}))
        })
        .unwrap();
        let guard = cache.lock().unwrap();
        let (_, got_snap) = snapshot_load_in(&guard).expect("snapshot still there");
        assert_eq!(got_snap["checked_at"], 7);
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_cache_tables_empties_cache_and_keeps_fts_consistent() {
        let dir = tmp_dir("clear");
        let mut cache = open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false).unwrap();
        let tx = cache.transaction().unwrap();
        let rows = vec![
            app("1", "微信"),
            app("2", "微信电脑版"),
            app("3", "搜狗输入法"),
        ];
        assert_eq!(
            commit_source_tx(&tx, "t", &rows, Some("e1"), None, false).unwrap(),
            CommitOutcome::Committed
        );
        tx.execute(
            "INSERT INTO classes (code, id, name) VALUES ('soft', '1', '聊天社交')",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO kv_cache (key, value, saved_at) VALUES ('catalog_order', '[\"t:1\"]', 1)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(search_in(&cache, "微信", 10).len(), 2);
        clear_cache_in(&cache).unwrap();
        for table in [
            "apps",
            "classes",
            "shelves",
            "update_snapshot",
            "url_checks",
            "mirrors",
            "gh_resolutions",
            "kv_cache",
            "source_meta",
        ] {
            let n: u64 = cache
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table} should be empty after clearing the cache");
        }
        let fts: u64 = cache
            .query_row("SELECT COUNT(*) FROM apps_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts, 0);
        assert!(search_in(&cache, "微信", 10).is_empty());
        cache
            .execute(
                "INSERT INTO apps_fts(apps_fts) VALUES('integrity-check')",
                [],
            )
            .unwrap();
        // Committing again rebuilds a clean index.
        let tx = cache.transaction().unwrap();
        assert_eq!(
            commit_source_tx(&tx, "t", &rows, None, None, false).unwrap(),
            CommitOutcome::Committed
        );
        tx.commit().unwrap();
        assert_eq!(search_in(&cache, "微信", 10).len(), 2);
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrading_v1_cache_adds_thin_streak_without_losing_rows() {
        let dir = tmp_dir("upgrade");
        let p = dir.join("cache.db");
        {
            let c = Connection::open(&p).unwrap();
            // Schema shipped with 1.0.11/1.0.12 (no thin_streak column).
            c.execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE kv_cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, saved_at INTEGER NOT NULL);
                 CREATE TABLE url_checks (url TEXT PRIMARY KEY, ok INTEGER NOT NULL, checked_at INTEGER NOT NULL);
                 CREATE TABLE mirrors (name TEXT PRIMARY KEY, url TEXT NOT NULL, checked_at INTEGER NOT NULL);
                 CREATE TABLE gh_resolutions (repo TEXT PRIMARY KEY, url TEXT NOT NULL, tag TEXT NOT NULL, checked_at INTEGER NOT NULL);
                 CREATE TABLE source_meta (
                     source TEXT PRIMARY KEY, fetched_at INTEGER NOT NULL, row_count INTEGER NOT NULL,
                     baseline_count INTEGER NOT NULL, etag TEXT, last_modified TEXT, last_error TEXT
                 );
                 CREATE TABLE apps (
                     source TEXT NOT NULL, origin_id TEXT NOT NULL,
                     name TEXT NOT NULL, category TEXT, version TEXT, size INTEGER, downloads INTEGER,
                     dl_a TEXT, dl_b TEXT, logo TEXT, hash TEXT, publisher TEXT, portable INTEGER,
                     extra_json TEXT, PRIMARY KEY (source, origin_id)
                 );
                 CREATE INDEX idx_apps_source_cat ON apps (source, category);
                 CREATE INDEX idx_apps_name ON apps (name);
                 CREATE TABLE classes (code TEXT NOT NULL, id TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY (code, id));
                 CREATE TABLE shelves (source TEXT PRIMARY KEY, saved_at INTEGER NOT NULL, payload TEXT NOT NULL);
                 CREATE TABLE update_snapshot (id INTEGER PRIMARY KEY CHECK (id = 1), saved_at INTEGER NOT NULL, payload TEXT NOT NULL);
                 CREATE VIRTUAL TABLE apps_fts USING fts5(name, publisher, category, content='apps', content_rowid='rowid');
                 CREATE TRIGGER apps_ai AFTER INSERT ON apps BEGIN
                   INSERT INTO apps_fts(rowid, name, publisher, category) VALUES (new.rowid, new.name, new.publisher, new.category);
                 END;
                 CREATE TRIGGER apps_ad AFTER DELETE ON apps BEGIN
                   INSERT INTO apps_fts(apps_fts, rowid, name, publisher, category) VALUES ('delete', old.rowid, old.name, old.publisher, old.category);
                 END;
                 CREATE TRIGGER apps_au AFTER UPDATE ON apps BEGIN
                   INSERT INTO apps_fts(apps_fts, rowid, name, publisher, category) VALUES ('delete', old.rowid, old.name, old.publisher, old.category);
                   INSERT INTO apps_fts(rowid, name, publisher, category) VALUES (new.rowid, new.name, new.publisher, new.category);
                 END;
                 INSERT INTO source_meta (source, fetched_at, row_count, baseline_count, etag, last_modified, last_error)
                   VALUES ('腾讯', 111, 504, 504, 'e', NULL, NULL);
                 INSERT INTO apps (source, origin_id, name) VALUES ('腾讯', 'T1', '微信');
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let cache = open_db(&p, CACHE_SCHEMA, CACHE_DDL, false).unwrap();
        let v: u32 = cache
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, CACHE_SCHEMA);
        let (rows, streak, etag): (i64, i64, String) = cache
            .query_row(
                "SELECT row_count, thin_streak, etag FROM source_meta WHERE source = '腾讯'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((rows, streak, etag.as_str()), (504, 0, "e"));
        assert_eq!(search_in(&cache, "微信", 5).len(), 1);
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_replace_keeps_old_rows_when_thin() {
        let dir = tmp_dir("thin");
        let mut cache = open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false).unwrap();
        let tx = cache.transaction().unwrap();
        assert_eq!(
            commit_source_tx(&tx, "t", &bake("t", 100), Some("etag-1"), None, false).unwrap(),
            CommitOutcome::Committed
        );
        tx.commit().unwrap();
        let tx = cache.transaction().unwrap();
        // 50 rows against a 100-row baseline: rejected, old rows survive.
        assert_eq!(
            commit_source_tx(&tx, "t", &bake("t", 50), Some("etag-2"), None, false).unwrap(),
            CommitOutcome::RejectedThin {
                live: 50,
                baseline: 100
            }
        );
        tx.commit().unwrap();
        let count: u64 = cache
            .query_row("SELECT COUNT(*) FROM apps WHERE source = 't'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 100);
        let (_, baseline, etag, _, err, streak) = meta_of(&cache, "t");
        assert_eq!(baseline, 100);
        assert_eq!(etag.as_deref(), Some("etag-1"));
        assert_eq!(streak, 1);
        assert!(err.unwrap_or_default().contains("连续第 1 次"));
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thin_rejections_keep_age_and_accept_a_real_shrink_after_streak() {
        let dir = tmp_dir("streak");
        let mut cache = open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false).unwrap();
        let tx = cache.transaction().unwrap();
        assert_eq!(
            commit_source_tx(&tx, "s", &bake("s", 100), Some("etag-old"), None, false).unwrap(),
            CommitOutcome::Committed
        );
        tx.commit().unwrap();
        // Pin the timestamp so it is obvious whether a rejection refreshed it.
        cache
            .execute(
                "UPDATE source_meta SET fetched_at = 111 WHERE source = 's'",
                [],
            )
            .unwrap();
        for expected in 1..THIN_ACCEPT_STREAK {
            let tx = cache.transaction().unwrap();
            assert_eq!(
                commit_source_tx(
                    &tx,
                    "s",
                    &bake("s", 80),
                    Some("etag-new"),
                    Some("lm-new"),
                    false
                )
                .unwrap(),
                CommitOutcome::RejectedThin {
                    live: 80,
                    baseline: 100
                }
            );
            tx.commit().unwrap();
            let (rows, baseline, etag, lm, err, streak) = meta_of(&cache, "s");
            let fetched: i64 = cache
                .query_row(
                    "SELECT fetched_at FROM source_meta WHERE source='s'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                fetched, 111,
                "a rejected thin answer must not refresh fetched_at"
            );
            assert_eq!(rows, 100);
            assert_eq!(baseline, 100);
            assert_eq!(etag.as_deref(), Some("etag-old"));
            assert_eq!(lm, None);
            assert_eq!(streak, expected as u64);
            assert!(
                err.unwrap_or_default()
                    .contains(&format!("连续第 {expected} 次"))
            );
        }
        let before = now_secs();
        let tx = cache.transaction().unwrap();
        let rows = bake("s", 80);
        assert_eq!(
            commit_source_tx(&tx, "s", &rows, Some("etag-new"), Some("lm-new"), false).unwrap(),
            CommitOutcome::Committed
        );
        tx.commit().unwrap();
        let (count, baseline, etag, lm, err, streak) = meta_of(&cache, "s");
        assert_eq!(count, 80);
        assert_eq!(baseline, 80);
        assert_eq!(etag.as_deref(), Some("etag-new"));
        assert_eq!(lm.as_deref(), Some("lm-new"));
        assert!(err.is_none());
        assert_eq!(streak, 0);
        let fetched: i64 = cache
            .query_row(
                "SELECT fetched_at FROM source_meta WHERE source='s'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(fetched as u64 >= before);
        let stored: u64 = cache
            .query_row("SELECT COUNT(*) FROM apps WHERE source='s'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(stored, 80);
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thin_threshold_is_the_single_source_of_truth() {
        assert!(source_is_thin(89, 100));
        assert!(!source_is_thin(90, 100));
        assert!(source_is_thin(53, 60));
        assert!(!source_is_thin(54, 60));
        // A short baseline never triggers the thin guard.
        assert!(!source_is_thin(0, 59));
        assert!(!source_is_thin(1, 59));
    }

    #[test]
    fn apps_are_returned_in_the_saved_catalog_order() {
        let dir = tmp_dir("order");
        let mut cache = open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false).unwrap();
        let tx = cache.transaction().unwrap();
        commit_source_tx(
            &tx,
            "A",
            &[
                App {
                    id: "A1".into(),
                    name: "A1".into(),
                    source: Some("A".into()),
                    ..Default::default()
                },
                App {
                    id: "A2".into(),
                    name: "A2".into(),
                    source: Some("A".into()),
                    ..Default::default()
                },
            ],
            None,
            None,
            false,
        )
        .unwrap();
        commit_source_tx(
            &tx,
            "B",
            &[App {
                id: "B1".into(),
                name: "B1".into(),
                source: Some("B".into()),
                ..Default::default()
            }],
            None,
            None,
            false,
        )
        .unwrap();
        tx.commit().unwrap();
        let order = vec!["B:B1".to_string(), "A:A2".to_string(), "A:A1".to_string()];
        cache
            .execute(
                "INSERT OR REPLACE INTO kv_cache (key, value, saved_at) VALUES ('catalog_order', ?1, 1)",
                [serde_json::to_string(&order).unwrap()],
            )
            .unwrap();
        let names: Vec<String> = apps_all_in(&cache).into_iter().map(|a| a.name).collect();
        assert_eq!(names, vec!["B1", "A2", "A1"]);
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_merges_prefix_fts_with_substring_like_recall() {
        let dir = tmp_dir("search");
        let mut cache = open_db(&dir.join("cache.db"), CACHE_SCHEMA, CACHE_DDL, false).unwrap();
        let rows = vec![
            app("1", "微信"),
            app("2", "微信电脑版"),
            app("3", "搜狗输入法"),
            App {
                name: "Microsoft Office".into(),
                id: "4".into(),
                publisher: Some("Microsoft".into()),
                source: Some("t".into()),
                ..Default::default()
            },
            app("5", "7-Zip"),
            app("6", "微信输入法"),
        ];
        let tx = cache.transaction().unwrap();
        commit_source_tx(&tx, "t", &rows, None, None, false).unwrap();
        tx.commit().unwrap();

        let wx = search_in(&cache, "微信", 10);
        assert_eq!(
            wx.len(),
            3,
            "{:?}",
            wx.iter().map(|a| &a.name).collect::<Vec<_>>()
        );
        assert_eq!(wx.first().map(|a| a.name.as_str()), Some("微信"));
        for want in ["微信", "微信电脑版", "微信输入法"] {
            assert!(wx.iter().any(|a| a.name == want), "missing {want}");
        }
        let input = search_in(&cache, "输入法", 10);
        assert_eq!(input.len(), 2);
        assert!(input.iter().any(|a| a.name == "搜狗输入法"));
        assert!(input.iter().any(|a| a.name == "微信输入法"));
        let combo = search_in(&cache, "微信 电脑", 10);
        assert_eq!(combo.len(), 1);
        assert_eq!(combo[0].name, "微信电脑版");
        assert_eq!(search_in(&cache, "office", 10)[0].name, "Microsoft Office");
        assert_eq!(search_in(&cache, "zip", 10)[0].name, "7-Zip");
        assert!(search_in(&cache, "%", 10).is_empty());
        assert!(search_in(&cache, "_", 10).is_empty());
        assert!(search_in(&cache, "   ", 10).is_empty());
        assert_eq!(search_in(&cache, "微信", 1).len(), 1);
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redaction_hides_tokens_and_profile_paths() {
        let line = hide_token_params(
            "GET https://x/api?token=abc123&x=1 access_token=zzz token=looks-like normal".into(),
        );
        assert!(!line.contains("abc123"));
        assert!(!line.contains("zzz"));
        assert!(!line.contains("looks-like"));
        assert!(line.contains("token=***"));
        assert_eq!(hide_token_params("plain line".into()), "plain line");
        assert_eq!(date_stamp(0), "19700101-000000");
    }

    #[test]
    fn history_is_ordered_newest_first_and_capped() {
        let dir = tmp_dir("history");
        let mut state = open_db(&dir.join("state.db"), STATE_SCHEMA, STATE_DDL, true).unwrap();
        let tx = state.transaction().unwrap();
        for i in 0..(HISTORY_LIMIT + 5) {
            history_add_in(&tx, "install", &format!("app-{i}"), None, "ok", None).unwrap();
        }
        tx.commit().unwrap();
        let all = history_list_in(&state, HISTORY_LIMIT + 50);
        assert_eq!(all.len(), HISTORY_LIMIT);
        assert_eq!(all[0].app_name, format!("app-{}", HISTORY_LIMIT + 4));
        assert_eq!(
            all.last().map(|h| h.app_name.as_str()),
            Some("app-5"),
            "the oldest rows are trimmed"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
