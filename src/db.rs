//! SQLite local persistence: two databases plus a single writer.
//!
//! `cache.db` holds derived, rebuildable data (link verdicts, mirrors, source
//! indexes). `state.db` holds user data that must survive a cache rebuild
//! (ignored updates, download queue, view/window preferences, history).
//!
//! Both databases are opened in WAL mode with a 5s busy timeout. All writes
//! go through [`write_cache`] / [`write_state`], which take a process-local
//! mutex and a Windows named mutex so the GUI and `--check-updates` scheduled
//! task can never overwrite each other. UI reads never take the write lock.
//!
//! On first run the legacy `*.json` files are imported once into the
//! corresponding tables; the JSON files are kept as a rollback copy.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::w;

const CACHE_SCHEMA: u32 = 1;
const STATE_SCHEMA: u32 = 1;
const BUSY_TIMEOUT_MS: u32 = 5000;
const BACKUP_AGE: Duration = Duration::from_secs(3600);

const CACHE_DDL: &str = "
CREATE TABLE IF NOT EXISTS kv_cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, saved_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS url_checks (url TEXT PRIMARY KEY, ok INTEGER NOT NULL, checked_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS mirrors (name TEXT PRIMARY KEY, url TEXT NOT NULL, checked_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS gh_resolutions (repo TEXT PRIMARY KEY, url TEXT NOT NULL, tag TEXT NOT NULL, checked_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS source_meta (
    source TEXT PRIMARY KEY, fetched_at INTEGER NOT NULL, row_count INTEGER NOT NULL,
    baseline_count INTEGER NOT NULL, etag TEXT, last_modified TEXT, last_error TEXT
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
CREATE TABLE IF NOT EXISTS installed_apps (
    origin_id TEXT PRIMARY KEY, name TEXT, version TEXT, location TEXT, scanned_at INTEGER NOT NULL
);
";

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
        let res = conn
            .execute_batch(ddl)
            .and_then(|_| conn.pragma_update(None, "user_version", schema));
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
    if let Err(e) = migrate_json(&dir, &mut cache, &mut state) {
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

fn write_tx(
    conn: &Mutex<Connection>,
    write: &Mutex<()>,
    f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>,
) -> Option<()> {
    let _local = write.lock().ok()?;
    let _named = NamedWriter::acquire()?;
    let mut guard = conn.lock().ok()?;
    let tx = guard
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .ok()?;
    f(&tx).ok()?;
    tx.commit().ok()
}

pub fn write_cache(f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>) -> Option<()> {
    let db = DB.get()?;
    write_tx(&db.cache, &db.write, f)
}

pub fn write_state(f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>) -> Option<()> {
    let db = DB.get()?;
    write_tx(&db.state, &db.write, f)
}

// --- Legacy JSON import (one-time, non-destructive) ---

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
) -> rusqlite::Result<()> {
    let tx = cache.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let n: u64 = tx.query_row("SELECT COUNT(*) FROM url_checks", [], |r| r.get(0))?;
    if n == 0
        && let Some(v) = read_json::<LegacyUrlCheck>(&dir.join("urlcheck.json"))
    {
        for (url, e) in v.checks {
            tx.execute(
                "INSERT OR REPLACE INTO url_checks (url, ok, checked_at) VALUES (?1, ?2, ?3)",
                params![url, e.ok as i64, e.ts as i64],
            )?;
        }
        crate::net::log("DB imported urlcheck.json");
    }
    let n: u64 = tx.query_row("SELECT COUNT(*) FROM mirrors", [], |r| r.get(0))?;
    if n == 0
        && let Some(v) = read_json::<LegacyMirrors>(&dir.join("mirrors.json"))
    {
        for (name, e) in v.map {
            tx.execute(
                "INSERT OR REPLACE INTO mirrors (name, url, checked_at) VALUES (?1, ?2, ?3)",
                params![name, e.url, e.ts as i64],
            )?;
        }
        crate::net::log("DB imported mirrors.json");
    }
    let n: u64 = tx.query_row("SELECT COUNT(*) FROM gh_resolutions", [], |r| r.get(0))?;
    if n == 0
        && let Some(v) = read_json::<LegacyGh>(&dir.join("github.json"))
    {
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
    if n == 0
        && let Some(v) = read_json::<LegacyUpdates>(&dir.join("updates.json"))
        && !v.ignored.is_empty()
    {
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
        migrate_json(&dir, &mut cache, &mut state).unwrap();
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
        migrate_json(&dir, &mut cache, &mut state).unwrap();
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
}
