//! Durable download-queue state.
//!
//! Tasks live in memory as `DlTask` (which holds non-serializable runtime
//! handles). This module mirrors just the durable fields into a small JSON
//! file under `%LOCALAPPDATA%\AllStore\downloads.json`, so a restart can
//! restore the list and resume an interrupted transfer from its `.part` file.
//!
//! Nothing about the local machine is transmitted: this is a local cache only.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::downloads::DlState;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub logo: Option<String>,
    /// Expected SHA-256 kept so a resumed task is still verified after restart.
    #[serde(default)]
    pub hash: Option<String>,
    pub state: SavedState,
    /// Bytes committed to the `.part` file at the time of the last save.
    #[serde(default)]
    pub done: u64,
    /// Whole-file size when known (keeps the bar honest before a re-probe).
    #[serde(default)]
    pub total: u64,
    /// Final path in Downloads for a completed task.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    /// A standalone tool rather than an installer; a restored task must keep
    /// opening the file instead of running it (see `downloads::install_task`).
    #[serde(default)]
    pub portable: bool,
    /// Vendor the feed named, kept so a resumed task can still settle a stale
    /// digest against the file's signature.
    #[serde(default)]
    pub publisher: Option<String>,
    /// "digest was stale, signature vouched for it" — persisted so the badge
    /// does not disappear on restart and make the file look verified.
    #[serde(default)]
    pub note: Option<String>,
    /// Trust level proven when the file landed (signature / digest / link).
    #[serde(default)]
    pub verified: Option<crate::trust::Trust>,
}

/// A stable, textual form of `DlState` so a future state addition cannot make
/// old files unreadable (unknown values simply restore as `Canceled`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SavedState {
    Queued,
    Downloading,
    Paused,
    Done,
    Failed,
    Canceled,
}

impl From<DlState> for SavedState {
    fn from(s: DlState) -> Self {
        match s {
            DlState::Queued => SavedState::Queued,
            DlState::Downloading => SavedState::Downloading,
            DlState::Paused => SavedState::Paused,
            DlState::Done => SavedState::Done,
            DlState::Failed => SavedState::Failed,
            DlState::Canceled => SavedState::Canceled,
        }
    }
}

impl From<SavedState> for DlState {
    fn from(s: SavedState) -> Self {
        match s {
            SavedState::Queued => DlState::Queued,
            SavedState::Downloading => DlState::Paused, // never auto-resume a network job
            SavedState::Paused => DlState::Paused,
            SavedState::Done => DlState::Done,
            SavedState::Failed => DlState::Failed,
            SavedState::Canceled => DlState::Canceled,
        }
    }
}

/// Root of everything the app stores under `%LOCALAPPDATA%\AllStore`.
pub fn app_dir() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore"))
}

/// Binary assets live under `files\`, apart from the databases next to them:
/// wiping `cache.db` must never touch downloaded installers.
pub fn files_dir() -> Option<PathBuf> {
    Some(app_dir()?.join("files"))
}

/// Icon cache under `files\icons`; safe to delete and rebuild at any time.
pub fn icons_dir() -> Option<PathBuf> {
    let p = files_dir()?.join("icons");
    let _ = std::fs::create_dir_all(&p);
    Some(p)
}

/// Default download folder under `files\downloads`; completed packages and
/// their `.part` staging files share it so the final rename stays local.
pub fn downloads_dir() -> Option<PathBuf> {
    let p = files_dir()?.join("downloads");
    let _ = std::fs::create_dir_all(&p);
    Some(p)
}

fn path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("downloads.json"))
}

/// Write-temp-then-rename: a crash mid-save must not leave a truncated cache.
/// Shared by every JSON cache under `%LOCALAPPDATA%\AllStore`.
pub fn atomic_write(path: &Path, s: &str) -> bool {
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_err()
    {
        return false;
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, s).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    std::fs::rename(&tmp, path).is_ok()
}

pub fn save(tasks: &[TaskSnapshot]) {
    let Some(p) = path() else { return };
    if let Ok(s) = serde_json::to_string_pretty(tasks) {
        let _ = atomic_write(&p, &s);
    }
}

pub fn load() -> Vec<TaskSnapshot> {
    let Some(p) = path() else { return Vec::new() };
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<TaskSnapshot>>(&s).ok())
        .unwrap_or_default()
}

/// Last window rectangle, in physical pixels.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct WindowPlacement {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    #[serde(default)]
    pub maximized: bool,
}

fn window_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("window.json"))
}

pub fn load_window() -> Option<WindowPlacement> {
    let p = window_path()?;
    let s = std::fs::read_to_string(p).ok()?;
    let w: WindowPlacement = serde_json::from_str(&s).ok()?;
    (w.w > 0 && w.h > 0).then_some(w)
}

pub fn save_window(w: WindowPlacement) {
    let Some(p) = window_path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string(&w) {
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// Small view preferences that survive a restart: source chip, active tab and
/// the scroll offset of each page. Kept apart from `sources.json` so a bad
/// hand-edit of one file cannot reset the other.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ViewState {
    #[serde(default)]
    pub source_filter: Option<String>,
    #[serde(default)]
    pub active_nav: usize,
    /// Label of the selected sidebar row. Indices move whenever the category
    /// taxonomy is edited, and restoring a stale index drops the user on an
    /// unrelated page, so the label is what the selection is restored from.
    #[serde(default)]
    pub nav_label: String,
    /// Indexed by `AppState::mode_slot`; 0 = browse, 1 = detail, etc.
    #[serde(default)]
    pub scroll: Vec<i32>,
}

fn view_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("view.json"))
}

pub fn load_view() -> ViewState {
    let Some(p) = view_path() else {
        return ViewState::default();
    };
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<ViewState>(&s).ok())
        .unwrap_or_default()
}

pub fn save_view(v: &ViewState) {
    let Some(p) = view_path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string(v) {
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_downloading_task_restores_as_paused() {
        // A restart must never silently reopen a network connection.
        assert_eq!(DlState::from(SavedState::Downloading), DlState::Paused);
        assert_eq!(DlState::from(SavedState::Paused), DlState::Paused);
        assert_eq!(DlState::from(SavedState::Done), DlState::Done);
    }

    #[test]
    fn snapshot_round_trips_through_json() {
        let v = vec![TaskSnapshot {
            name: "7-Zip".into(),
            url: "https://example.test/a.exe".into(),
            logo: None,
            hash: Some("a".repeat(64)),
            state: SavedState::Paused,
            done: 1_048_576,
            total: 4_194_304,
            path: None,
            error: None,
            portable: false,
            publisher: None,
            note: None,
            verified: Some(crate::trust::Trust::Hash),
        }];
        let s = serde_json::to_string(&v).unwrap();
        let back: Vec<TaskSnapshot> = serde_json::from_str(&s).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].done, 1_048_576);
        assert_eq!(back[0].state, SavedState::Paused);
        assert_eq!(back[0].hash.as_deref(), Some("a".repeat(64).as_str()));
    }

    #[test]
    fn atomic_write_replaces_an_existing_cache_without_a_temp_file() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("allstore-atomic-{unique}"));
        let p = dir.join("cache.json");
        assert!(super::atomic_write(&p, "old"));
        assert!(super::atomic_write(&p, "new"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        assert!(!p.with_extension("json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn older_snapshot_without_optional_fields_is_readable() {
        let s = r#"[{"name":"X","url":"https://e/x.exe","state":"Done"}]"#;
        let back: Vec<TaskSnapshot> = serde_json::from_str(s).unwrap();
        assert_eq!(back[0].done, 0);
        assert_eq!(back[0].path, None);
    }
}
