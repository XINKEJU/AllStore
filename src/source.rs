//! Catalog aggregation across several independent software sources.
//!
//! Every feed is normalised into [`crate::model::App`] so the cards, the update
//! matcher and the downloader never need to know where an entry came from.
//! Three kinds are supported:
//!
//! * **Lenovo** – the original token API (`net::class_apps`). Richest data
//!   (description, rating, install count) and the only source with details.
//! * **Tencent** – the public `softlistcgi.php` JSON used by 腾讯软件中心.
//!   No token, no ads, direct CDN links, verified to answer `Range` requests.
//! * **Custom** – any URL that returns a JSON array of apps; users add these
//!   in `%LOCALAPPDATA%\AllStore\sources.json`.
//!
//! A failing source degrades to a warning instead of an empty store: the
//! catalog is the union of whatever answered.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::model::App;
use crate::net;

pub use crate::sources::github::{GITHUB, resolve_github_asset};
#[cfg(test)]
pub use crate::sources::tencent::TENCNET_CATEGORIES;
#[cfg(test)]
use crate::sources::{
    custom::parse_custom,
    github::{
        GH_SEEDS, GhSeed, VSCODE_USER_SETUP, fetch as github, latest_stable_version,
        pick_windows_asset, release_hrefs, version_from_tag, vscode_row,
    },
};

pub const LENOVO: &str = "联想";
pub const TENCENT: &str = "腾讯";
/// Microsoft Store shelf. Fetched through its own cache (see `store`) because
/// a full refresh is ~45 requests and the result barely changes in a day.
pub const STORE: &str = crate::store::NAME;
/// Chocolatey Community Repository. Its listing is cheap (eight Atom pages),
/// but a row is only a package name: the installer itself is extracted from
/// the package when the user asks for it (see `choco`).
pub const CHOCO: &str = crate::choco::NAME;
/// Scoop's main bucket. Its manifests carry the real vendor URL and a SHA-256,
/// so rows point straight at the download and need no resolution step.
pub const SCOOP: &str = crate::scoop::NAME;

/// Where a lazy link (`gh:`, `ms:`, `choco:`) finally points.
pub enum Lazy {
    /// A real address the streaming downloader can fetch, plus the digest the
    /// source publishes for it when there is one.
    Link(String, Option<String>),
    /// Bytes the resolver already holds: a Chocolatey package that ships its
    /// installer inside the `.nupkg` instead of linking to it.
    Bytes { bytes: Vec<u8>, ext: String },
}

/// Resolve a promise-link into something installable. Runs on the download
/// worker, never on the UI thread.
pub fn resolve_lazy(spec: &str) -> Result<Lazy, String> {
    if spec.starts_with("ms:") {
        let (url, hash) = crate::msstore::resolve(spec)?;
        return Ok(Lazy::Link(url, hash));
    }
    if spec.starts_with("choco:") {
        return match crate::choco::resolve(spec)? {
            crate::choco::Install::Link { url, hash } => Ok(Lazy::Link(url, hash)),
            crate::choco::Install::Embedded { bytes, ext } => Ok(Lazy::Bytes { bytes, ext }),
        };
    }
    resolve_github_asset(spec).map(|(url, hash)| Lazy::Link(url, hash))
}

/// Tencent category ids shown on pc.qq.com. One request each; the API always
/// returns the most popular 28 entries of a category regardless of `p`/`n`.
/// Tencent category id → the category name the sidebar already uses (Lenovo's
/// vocabulary). Keeping one shared label is what lets a category page mix both
/// sources with a plain string comparison and no extra request.

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomSource {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follow the Windows "app mode" setting (default).
    #[default]
    System,
    Light,
    Dark,
}

/// Which accent the controls (buttons, chips, the logo tile, link-like labels)
/// are painted with. `System` follows the Windows personalisation colour,
/// including the wallpaper-derived "automatic" choice; `Brand` pins the
/// AllStore blue. The accent is independent of the light/dark switch: Windows
/// stores them separately and so does this file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccentMode {
    #[default]
    System,
    Brand,
}

/// How much motion the interface uses. `Soft` is the Windows-like default;
/// `Lively` adds a longer, springier transition; `Reduced` keeps only a short
/// colour fade. The system accessibility flag always wins over this choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MotionStyle {
    Lively,
    #[default]
    Soft,
    Reduced,
}

/// User-editable configuration. Absent file = every built-in source on and
/// every option at its default.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// Display names to switch off (`联想`, `腾讯`, or a custom source name).
    #[serde(default)]
    pub disabled: Vec<String>,
    #[serde(default)]
    pub custom: Vec<CustomSource>,
    #[serde(default)]
    pub theme: Theme,
    #[serde(default)]
    pub accent: AccentMode,
    #[serde(default)]
    pub motion: MotionStyle,
    /// Empty = `%LOCALAPPDATA%\AllStoreiles\downloads`.
    #[serde(default)]
    pub download_dir: String,
    /// 0 = built-in default (3).
    #[serde(default)]
    pub max_concurrent: usize,
    /// Keep a Windows scheduled task that checks for updates without opening
    /// the window, so the desktop badge is not stale. Defaults on; portable
    /// copies never register it (their path can move).
    #[serde(default = "default_true")]
    pub background_check: bool,
    /// Hours between background checks when the task is on: 6, 12 or 24.
    /// Clamped on use so a hand-edited file cannot ask for a task every
    /// minute; the interval is baked into the scheduled task, not the binary.
    #[serde(default = "default_interval")]
    pub background_interval: u8,
    /// Keep 23:00–07:00 quiet: no check, no toast, no wakeup. An update found
    /// at 06:55 can wait until the morning.
    #[serde(default = "default_true")]
    pub quiet_hours: bool,
}

fn default_true() -> bool {
    true
}

fn default_interval() -> u8 {
    6
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            disabled: Vec::new(),
            custom: Vec::new(),
            theme: Theme::System,
            accent: AccentMode::System,
            motion: MotionStyle::Soft,
            download_dir: String::new(),
            max_concurrent: 0,
            background_check: true,
            background_interval: default_interval(),
            quiet_hours: true,
        }
    }
}

impl Settings {
    /// Background interval actually used: one of the three offered, never zero.
    pub fn background_hours(&self) -> u8 {
        match self.background_interval {
            12 => 12,
            24 => 24,
            _ => 6,
        }
    }

    /// Concurrency actually used by the download queue. Kept inside what the
    /// UI offers so a hand-edited file cannot open a hundred sockets.
    pub fn concurrency(&self) -> usize {
        match self.max_concurrent {
            0 => DEFAULT_CONCURRENT,
            n => n.clamp(1, 6),
        }
    }

    /// Download folder, falling back to `files\downloads` inside the app data.
    pub fn download_dir(&self) -> String {
        if !self.download_dir.trim().is_empty() {
            return self.download_dir.trim().to_string();
        }
        // Default to the app's own `files\downloads` so clearing the cache
        // database never touches finished installers, and the `.part` staging
        // file sits on the same volume as the final rename.
        crate::persist::downloads_dir()
            .map(|p| p.to_string_lossy().to_string())
            .or_else(|| {
                std::env::var("USERPROFILE")
                    .ok()
                    .map(|p| format!("{}\\Downloads", p))
            })
            .unwrap_or_else(|| ".".into())
    }
}

pub const DEFAULT_CONCURRENT: usize = 3;

/// HEAD-probe verdicts, so a launch costs nothing after the first check.
/// The Tencent list API keeps returning links to files its CDN already
/// deleted (~half of them in testing), and downloading those fails instantly
/// with HTTP 404. Probing once and hiding the corpses is the only fix that
/// does not require an undocumented API.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct UrlVerdict {
    ok: bool,
    /// Unix seconds of the probe that produced this verdict.
    ts: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct UrlCheck {
    #[serde(default)]
    checks: std::collections::HashMap<String, UrlVerdict>,
}

/// A verdict older than this is re-probed on the next launch.
const VERDICT_TTL: u64 = 24 * 3600;
/// Verdicts this old are dropped from the file entirely.
const VERDICT_KEEP: u64 = 7 * 24 * 3600;

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn check_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("urlcheck.json"))
}

impl UrlCheck {
    pub fn load() -> Self {
        if crate::db::ready() {
            return Self {
                checks: crate::db::url_checks_all()
                    .into_iter()
                    .map(|(url, (ok, ts))| (url, UrlVerdict { ok, ts }))
                    .collect(),
            };
        }
        let Some(p) = check_path() else {
            return Self::default();
        };
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// `Some(true/false)` when the verdict is still trusted, `None` when the
    /// link has never been probed or the verdict went stale.
    pub fn verdict(&self, url: &str) -> Option<bool> {
        let v = self.checks.get(url)?;
        (now_secs().saturating_sub(v.ts) < VERDICT_TTL).then_some(v.ok)
    }

    pub fn record(&mut self, url: &str, ok: bool) {
        self.checks
            .insert(url.to_string(), UrlVerdict { ok, ts: now_secs() });
    }

    pub fn save(&self) {
        if crate::db::ready() {
            let rows: Vec<(String, bool, u64)> = self
                .checks
                .iter()
                .map(|(url, v)| (url.clone(), v.ok, v.ts))
                .collect();
            let _ = crate::db::save_url_checks(&rows, VERDICT_KEEP);
            return;
        }
        let Some(p) = check_path() else { return };
        let now = now_secs();
        let mut pruned = Self::default();
        for (url, v) in &self.checks {
            if now.saturating_sub(v.ts) < VERDICT_KEEP {
                pruned.checks.insert(url.clone(), *v);
            }
        }
        if let Ok(s) = serde_json::to_string(&pruned) {
            let _ = crate::persist::atomic_write(&p, &s);
        }
    }
}

/// Probe every URL with a bounded number of workers. Probing sequentially
/// would take a minute for a full catalog; this finishes in a few seconds.
pub fn probe_urls(urls: Vec<String>) -> Vec<(String, bool)> {
    const WORKERS: usize = 12;
    if urls.is_empty() {
        return Vec::new();
    }
    let queue = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
        urls,
    )));
    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(queue.lock().map(|q| q.len()).unwrap_or(0)) {
            let queue = std::sync::Arc::clone(&queue);
            let out = std::sync::Arc::clone(&out);
            scope.spawn(move || {
                loop {
                    let next = queue.lock().ok().and_then(|mut q| q.pop_front());
                    let Some(url) = next else { break };
                    let ok = net::url_alive(&url);
                    if let Ok(mut o) = out.lock() {
                        o.push((url, ok));
                    }
                }
            });
        }
    });
    std::sync::Arc::try_unwrap(out)
        .map(|m| m.into_inner().unwrap_or_default())
        .unwrap_or_default()
}

/// A replacement installer for a row whose original link rotted, learned once
/// and kept on disk so later launches skip both the probe and the search.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Mirror {
    url: String,
    ts: u64,
}

/// `name -> working installer`, written by [`repair_links`].
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Mirrors {
    #[serde(default)]
    map: std::collections::HashMap<String, Mirror>,
}

/// A mirror found two weeks ago may itself be gone; re-resolve then.
const MIRROR_TTL: u64 = 14 * 24 * 3600;

fn mirror_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("mirrors.json"))
}

impl Mirrors {
    pub fn load() -> Self {
        if crate::db::ready() {
            return Self {
                map: crate::db::mirrors_all()
                    .into_iter()
                    .map(|(name, (url, ts))| (name, Mirror { url, ts }))
                    .collect(),
            };
        }
        let Some(p) = mirror_path() else {
            return Self::default();
        };
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        let m = self.map.get(name)?;
        (now_secs().saturating_sub(m.ts) < MIRROR_TTL).then_some(m.url.as_str())
    }

    pub fn put(&mut self, name: &str, url: &str) {
        self.map.insert(
            name.to_string(),
            Mirror {
                url: url.to_string(),
                ts: now_secs(),
            },
        );
    }

    pub fn save(&self) {
        if crate::db::ready() {
            let rows: Vec<(String, String, u64)> = self
                .map
                .iter()
                .map(|(name, m)| (name.clone(), m.url.clone(), m.ts))
                .collect();
            let _ = crate::db::save_mirrors(&rows, MIRROR_TTL);
            return;
        }
        let Some(p) = mirror_path() else { return };
        let now = now_secs();
        let mut pruned = Mirrors::default();
        for (name, m) in &self.map {
            if now.saturating_sub(m.ts) < MIRROR_TTL {
                pruned.map.insert(name.clone(), m.clone());
            }
        }
        if let Ok(s) = serde_json::to_string(&pruned) {
            let _ = crate::persist::atomic_write(&p, &s);
        }
    }
}

/// What [`repair_links`] did, for the log line and the status bar.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RepairStats {
    /// Links that had no verdict yet and were HEAD-probed this run.
    pub probed: usize,
    /// Links that answered 4xx/5xx or refused to resolve.
    pub dead: usize,
    /// Dead links replaced by another source's copy of the same software.
    pub rehomed: usize,
    /// Dead links nobody else carried, so the row was removed.
    pub dropped: usize,
}

/// Turn "the catalog lies about download links" into "every row downloads".
///
/// Tencent's list API still advertises installers that their CDN deleted years
/// ago — roughly a third of its rows. Their own web page is equally broken for
/// those, so there is no fresher endpoint to ask: the only reliable answer is
/// to look the software up on another source and keep that link instead.
///
/// Probes and lookups are concurrent and both answers are cached
/// (`urlcheck.json` / `mirrors.json`), so only the first launch pays the cost.
pub fn repair_links(token: &str, apps: &mut Vec<App>, note: &mut dyn FnMut(&str)) -> RepairStats {
    let mut check = UrlCheck::load();
    let mut mirrors = Mirrors::load();
    let mut stats = RepairStats::default();

    // Lenovo links are minted per request, and lazy rows carry a promise
    // (`gh:owner/repo`, `ms:PRODUCTID`) rather than an address, so neither
    // can be probed. Scoop rows are skipped for the opposite reason: their
    // address comes from a bucket snapshot fetched minutes ago, so probing 330
    // of them would spend a minute of the first paint to learn nothing.
    let mut unknown: Vec<String> = Vec::new();
    for a in apps.iter() {
        if a.origin() == LENOVO || a.origin() == SCOOP || a.is_lazy_link() {
            continue;
        }
        let url = a.download_url();
        if check.verdict(&url).is_none() {
            unknown.push(url);
        }
    }
    if !unknown.is_empty() {
        note(&format!("正在确认 {} 个下载地址…", unknown.len()));
        stats.probed = unknown.len();
        for (url, ok) in probe_urls(unknown) {
            check.record(&url, ok);
        }
    }

    // Apply what we already know, then look up whatever is still unexplained.
    // Only third-party rows need a lookup; Lenovo repairs itself from its id.
    let mut replacements: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut unresolved: Vec<String> = Vec::new();
    for a in apps.iter() {
        if a.origin() == LENOVO
            || a.origin() == SCOOP
            || a.is_lazy_link()
            || check.verdict(&a.download_url()) != Some(false)
        {
            continue;
        }
        match mirrors.get(&a.name) {
            Some(url) => {
                replacements.insert(a.name.clone(), url.to_string());
            }
            None => unresolved.push(a.name.clone()),
        }
    }
    unresolved.sort();
    unresolved.dedup();

    if !unresolved.is_empty() {
        note(&format!(
            "正在为 {} 个失效链接寻找替代安装包…",
            unresolved.len()
        ));
        const WORKERS: usize = 8;
        let found = std::sync::Mutex::new(std::collections::HashMap::<String, String>::new());
        let found_r = &found;
        std::thread::scope(|scope| {
            for chunk in unresolved.chunks(WORKERS) {
                scope.spawn(move || {
                    for name in chunk {
                        // Prefer a result from a source that hosts its own
                        // packages; another Tencent row would likely be just as
                        // stale.
                        let hit = net::search(token, name).ok().and_then(|list| {
                            let mut fallback = None;
                            for x in list {
                                let url = x.download_url();
                                if url.is_empty() {
                                    continue;
                                }
                                if x.origin() != TENCENT {
                                    return Some(url);
                                }
                                fallback.get_or_insert(url);
                            }
                            fallback
                        });
                        if let Some(url) = hit
                            && let Ok(mut f) = found_r.lock()
                        {
                            f.insert(name.clone(), url);
                        }
                    }
                });
            }
        });
        for (name, url) in found.into_inner().unwrap_or_default() {
            mirrors.put(&name, &url);
            replacements.insert(name, url);
        }
    }

    // Swap live links in, drop the rows that have no usable installer left.
    let (kept, rehomed, dropped) = apply_repairs(
        std::mem::take(apps),
        &|a| check.verdict(&a.download_url()) == Some(false),
        &replacements,
    );
    *apps = kept;
    stats.rehomed = rehomed;
    stats.dropped = dropped;
    stats.dead = rehomed + dropped;

    check.save();
    mirrors.save();
    invalidate_repair_snapshot();
    if stats.dead > 0 {
        net::log(&format!(
            "REPAIR probed={} dead={} rehomed={} dropped={}",
            stats.probed, stats.dead, stats.rehomed, stats.dropped
        ));
    }
    stats
}

/// The mechanical half of [`repair_links`], split out so the swap/drop rules
/// can be tested without a network: every row the caller marks dead either gets
/// a replacement link (keeping its name/icon/category) or disappears.
///
/// Lenovo rows never need a lookup: when their vendor-supplied `dl_a` rots, the
/// store can mint its own `dlservice?softid=` link from the id it already has.
fn apply_repairs(
    apps: Vec<App>,
    is_dead: &dyn Fn(&App) -> bool,
    replacements: &std::collections::HashMap<String, String>,
) -> (Vec<App>, usize, usize) {
    let mut kept = Vec::with_capacity(apps.len());
    let mut rehomed = 0usize;
    let mut dropped = 0usize;
    for mut a in apps {
        if !is_dead(&a) {
            kept.push(a);
            continue;
        }
        if a.origin() == LENOVO {
            // Clearing both slots makes `download_url()` fall back to the
            // softid link, which the store mints on demand.
            a.dl_a = None;
            a.dl_b = None;
            rehomed += 1;
            kept.push(a);
            continue;
        }
        match replacements.get(&a.name) {
            Some(url) => {
                a.dl_a = Some(url.clone());
                a.dl_b = None;
                rehomed += 1;
                kept.push(a);
            }
            None => dropped += 1,
        }
    }
    (kept, rehomed, dropped)
}

/// Last repair knowledge handed to search. Loading every verdict row and
/// mirror for each keystroke would make typing lag; the snapshot is refreshed
/// after a repair pass and expires so newly learned verdicts show up quickly.
struct RepairCache {
    loaded_at: std::time::Instant,
    check: UrlCheck,
    mirrors: Mirrors,
}

const REPAIR_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn repair_cell() -> &'static std::sync::Mutex<Option<RepairCache>> {
    static CELL: std::sync::OnceLock<std::sync::Mutex<Option<RepairCache>>> =
        std::sync::OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(None))
}

fn with_repair_snapshot<T>(f: impl FnOnce(&UrlCheck, &Mirrors) -> T) -> T {
    let mut guard = repair_cell().lock().unwrap_or_else(|e| e.into_inner());
    let stale = guard
        .as_ref()
        .is_none_or(|c| c.loaded_at.elapsed() > REPAIR_CACHE_TTL);
    if stale {
        *guard = Some(RepairCache {
            loaded_at: std::time::Instant::now(),
            check: UrlCheck::load(),
            mirrors: Mirrors::load(),
        });
    }
    let c = guard.as_ref().expect("snapshot filled above");
    f(&c.check, &c.mirrors)
}

/// Forget the cached snapshot after a repair pass wrote new verdicts/mirrors.
fn invalidate_repair_snapshot() {
    let mut guard = repair_cell().lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

/// Apply cached link verdicts and mirrors to rows that never went through the
/// repair phase — search answers straight from the SQLite index. A dead link
/// with a learned mirror is swapped in; one without any replacement is
/// dropped, matching what the browse list already shows.
fn repair_from_cache(apps: &mut Vec<App>, check: &UrlCheck, mirrors: &Mirrors) -> (usize, usize) {
    let mut replacements = std::collections::HashMap::new();
    for a in apps.iter() {
        if check.verdict(&a.download_url()) == Some(false)
            && let Some(url) = mirrors.get(&a.name)
        {
            replacements.insert(a.name.clone(), url.to_string());
        }
    }
    let (kept, rehomed, dropped) = apply_repairs(
        std::mem::take(apps),
        &|a| {
            a.origin() != LENOVO
                && a.origin() != SCOOP
                && !a.is_lazy_link()
                && check.verdict(&a.download_url()) == Some(false)
        },
        &replacements,
    );
    *apps = kept;
    (rehomed, dropped)
}

fn settings_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("sources.json"))
}

pub fn load_settings() -> Settings {
    let Some(p) = settings_path() else {
        return Settings::default();
    };
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<Settings>(&s).ok())
        .unwrap_or_default()
}

/// Persist settings. Written to a sibling temp file first so a crash or a
/// full disk cannot leave a truncated JSON behind (which would silently reset
/// the user's whole configuration on the next launch).
pub fn save_settings(settings: &Settings) -> Result<(), String> {
    let Some(path) = settings_path() else {
        return Err("无法定位配置目录".into());
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("无法创建配置目录：{}", e))?;
    }
    let json =
        serde_json::to_string_pretty(settings).map_err(|e| format!("配置序列化失败：{}", e))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("写入配置失败：{}", e))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存配置失败：{}", e)
    })
}

pub struct Catalog {
    pub apps: Vec<App>,
    /// Source names that actually contributed at least one app.
    pub sources: Vec<String>,
    /// Human-readable per-source failures, surfaced in the status bar/log.
    pub warnings: Vec<String>,
}

/// A snapshot older than this is no longer trusted to describe current
/// versions; a week is enough to survive a transient outage without keeping
/// a release from months ago on screen.
const FALLBACK_MAX_AGE: u64 = 7 * 24 * 3600;

/// Put the rows of failed feeds back from the last successful merged catalog.
/// Live rows were appended first, so `dedup` keeps them on a name collision.
fn restore_failed_sources(
    out: &mut Vec<App>,
    failed: &[String],
    cache: Option<&crate::catcache::CatalogCache>,
    now: u64,
) -> usize {
    let Some(cache) = cache else { return 0 };
    if failed.is_empty() {
        return 0;
    }
    if cache.saved_at == 0 || now.saturating_sub(cache.saved_at) > FALLBACK_MAX_AGE {
        return 0;
    }
    let before = out.len();
    out.extend(
        cache
            .apps
            .iter()
            .filter(|a| failed.iter().any(|f| a.origin() == f))
            .cloned(),
    );
    out.len() - before
}

/// A source that answers with noticeably fewer rows than its last good
/// snapshot is not healthy: Lenovo's "all categories" call alone yields 60
/// rows, and on a bad network the per-category calls can time out behind it.
/// Treating that as success would replace a 1200-row catalogue with a 60-row
/// one and quietly shrink the shelf on every weak connection. Keep the live
/// rows in front (they carry the freshest versions) and top up from the
/// snapshot behind them when fewer than 90% of the usual rows came back.
fn source_is_thin(live: usize, snapshot: usize) -> bool {
    snapshot >= 60 && live * 10 < snapshot * 9
}

/// A source answered with far fewer rows than its last good snapshot: keep
/// the live rows (they are the freshest) and re-add the snapshot rows behind
/// them so the comparison still sees the whole catalogue. Live rows win on a
/// name collision because dedup keeps the first occurrence.
fn restore_thin_sources(
    out: &mut Vec<App>,
    live_counts: &[(String, usize)],
    cache: Option<&crate::catcache::CatalogCache>,
) -> usize {
    let Some(cache) = cache else { return 0 };
    let mut fixed = 0usize;
    for (name, live) in live_counts {
        let snapshot = cache
            .apps
            .iter()
            .filter(|a| a.origin() == name.as_str())
            .count();
        if source_is_thin(*live, snapshot) {
            net::log(&format!(
                "SOURCE {name} thin apps={live} snapshot={snapshot} restoring"
            ));
            let rows: Vec<App> = cache
                .apps
                .iter()
                .filter(|a| a.origin() == name.as_str())
                .cloned()
                .collect();
            // A verified shelf is legitimately much smaller than its old
            // snapshot: most community packages are scripts, not installers.
            // Keep the top-up, but never bring back a row already judged
            // unusable — it would reappear as an update that can only fail.
            let rows = if *name == CHOCO {
                crate::choco::usable_from_snapshot(rows)
            } else {
                rows
            };
            if rows.is_empty() {
                continue;
            }
            out.extend(rows);
            fixed += 1;
        }
    }
    fixed
}

/// Fetch every enabled source and merge the results. `progress(done, total)`
/// counts requests so the UI can show a determinate bar during start-up, while
/// `note(text)` carries the free-form stage line ("正在确认 227 个下载地址…").
/// Outcome of fetching one source, distinguishing "unchanged" (HTTP 304) from
/// a fresh payload and from an error, so the index layer can keep old rows.
#[derive(Debug)]
pub enum FetchOutcome {
    Fresh(Vec<App>, Option<String>, Option<String>),
    NotModified,
    Failed(String),
}

pub(crate) fn fetch_json_cond(url: &str) -> Result<Option<serde_json::Value>, String> {
    let cond = crate::db::url_conditional_headers(url);
    match net::fetch_json_conditional(url, &cond)? {
        net::Conditional::NotModified => Ok(None),
        net::Conditional::Fresh(v, etag, lm) => {
            crate::db::save_url_conditional(url, etag, lm);
            Ok(Some(v))
        }
    }
}

pub fn catalog(
    token: &str,
    progress: &mut (dyn FnMut(usize, usize) + Send),
    note: &mut dyn FnMut(&str),
) -> Catalog {
    catalog_inner(token, progress, note, true)
}

/// Same catalog without the link-probing phase. Used by the storefront so the
/// list can paint before any HEAD probe or replacement lookup finishes; the
/// caller runs [`repair_links`] on a worker afterwards and swaps the rows in.
pub fn catalog_unrepaired(
    token: &str,
    progress: &mut (dyn FnMut(usize, usize) + Send),
    note: &mut dyn FnMut(&str),
) -> Catalog {
    catalog_inner(token, progress, note, false)
}

fn catalog_inner(
    token: &str,
    progress: &mut (dyn FnMut(usize, usize) + Send),
    note: &mut dyn FnMut(&str),
    repair_first: bool,
) -> Catalog {
    let settings = load_settings();
    let on = |name: &str| !settings.disabled.iter().any(|d| d == name);
    let sources = crate::sources::registry(&settings);
    // Each job carries the source's declared capability instead of the merger
    // comparing source ids against STORE/CHOCO/SCOOP.
    let jobs: Vec<(usize, String, bool)> = sources
        .iter()
        .enumerate()
        .filter(|(_, s)| on(s.id()))
        .map(|(i, s)| (i, s.id().to_string(), s.is_shelf()))
        .collect();
    let total = jobs.len().max(1);
    progress(0, total);

    // Fetch sources in parallel and report each one as soon as it finishes.
    // Advancing the bar in join order made a fast source look as slow as the
    // slowest one. Results are still collected in `jobs` order, so merging is
    // deterministic even though the callbacks arrive out of order.
    let progress = std::sync::Arc::new(std::sync::Mutex::new(progress));
    let completed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tick = {
        let progress = std::sync::Arc::clone(&progress);
        let completed = std::sync::Arc::clone(&completed);
        move || {
            let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            (progress.lock().unwrap())(done, total);
        }
    };
    let results: Vec<(String, bool, FetchOutcome)> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|&(index, ref name, shelf)| {
                let source: &dyn crate::sources::Source = sources[index].as_ref();
                let tick = &tick;
                scope.spawn(move || {
                    let ctx = crate::sources::FetchContext { token };
                    let r = source.fetch(&ctx).unwrap_or_else(FetchOutcome::Failed);
                    tick();
                    (name.clone(), shelf, r)
                })
            })
            .collect();
        handles
            .into_iter()
            .enumerate()
            .map(|(i, h)| {
                h.join().unwrap_or_else(|_| {
                    // A panicked worker never reaches its own tick; keep the
                    // counter honest so the bar still ends at total/total.
                    tick();
                    let (_, name, shelf) = &jobs[i];
                    (
                        name.clone(),
                        *shelf,
                        FetchOutcome::Failed(format!("{} 暂时无法加载", name)),
                    )
                })
            })
            .collect()
    });

    let mut out: Vec<App> = Vec::new();
    let mut sources: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut live_counts: Vec<(String, usize)> = Vec::new();
    let db_on = crate::db::ready();
    let snapshot = (!db_on).then(crate::catcache::load).flatten();
    for (name, shelf, outcome) in results {
        match outcome {
            FetchOutcome::Fresh(list, etag, lm) if !list.is_empty() => {
                net::log(&format!("SOURCE {} apps={}", name, list.len()));
                live_counts.push((name.clone(), list.len()));
                let rows = if db_on {
                    match crate::db::commit_source_apps(
                        &name,
                        &list,
                        etag.as_deref(),
                        lm.as_deref(),
                        false,
                    ) {
                        crate::db::CommitOutcome::RejectedThin { live, baseline } => {
                            warnings.push(format!(
                                "{name} 源只返回 {live}/{baseline} 行，已保留上次目录"
                            ));
                            crate::db::source_rows(&name)
                        }
                        crate::db::CommitOutcome::Unavailable => list,
                        _ => crate::db::source_rows(&name),
                    }
                } else {
                    list
                };
                if !rows.is_empty() {
                    sources.push(name);
                    out.extend(rows);
                }
            }
            FetchOutcome::NotModified => {
                let rows = if db_on {
                    crate::db::commit_source_apps(&name, &[], None, None, true);
                    crate::db::source_rows(&name)
                } else {
                    Vec::new()
                };
                if !rows.is_empty() {
                    net::log(&format!(
                        "SOURCE {} 304 not modified rows={}",
                        name,
                        rows.len()
                    ));
                    sources.push(name);
                    out.extend(rows);
                } else {
                    warnings.push(format!("{name} 源无缓存可用，已跳过"));
                    failed.push(name);
                }
            }
            // A cold shelf is expected on the first run of the day: it warms
            // itself in the background, so it is not a warning.
            FetchOutcome::Fresh(_, _, _) if shelf => {}
            FetchOutcome::Fresh(_, _, _) => {
                warnings.push(format!("{name} 源没有返回任何应用"));
                failed.push(name);
            }
            FetchOutcome::Failed(e) => {
                net::log(&format!("SOURCE {} FAIL {}", name, e));
                crate::db::source_error(&name, &e);
                warnings.push(format!("{name} 来源暂时不可用，已跳过"));
                failed.push(name.clone());
                if db_on {
                    let rows = crate::db::source_rows(&name);
                    if !rows.is_empty() {
                        sources.push(name);
                        out.extend(rows);
                    }
                }
            }
        }
    }

    // Every row must have a link that answers before it reaches the UI: the
    // catalog's own `url` fields are not trustworthy on their own.
    // Probe before name deduplication: if the preferred source is dead, a
    // same-named row from another source must still be available to survive.
    let mut merged = out;
    let repair = if repair_first {
        repair_links(token, &mut merged, note)
    } else {
        RepairStats::default()
    };
    // DB mode isolates each source's rows transactionally above. The snapshot
    // top-up remains as the degradation path when SQLite is unavailable.
    if !db_on {
        let thin_restored = restore_thin_sources(&mut merged, &live_counts, snapshot.as_ref());
        if thin_restored > 0 {
            warnings.push(format!(
                "网络不稳：{} 个来源只返回了部分目录，已用上次快照补齐",
                thin_restored
            ));
        }
        let restored = restore_failed_sources(
            &mut merged,
            &failed,
            snapshot.as_ref(),
            crate::update::now(),
        );
        if restored > 0 {
            net::log(&format!(
                "CATALOG restored={} sources={:?}",
                restored, failed
            ));
        }
    }
    let merged = dedup(merged);
    if repair.dropped > 0 {
        warnings.push(format!(
            "{} 个应用没有可用的下载地址，已隐藏",
            repair.dropped
        ));
    }

    // Concatenating the sources keeps Lenovo's 300+ rows in front, which makes
    // "全部源" look identical to "联想" on the first screen. Round-robin the
    // sources instead so the mixed list is visibly mixed.
    let merged = interleave(merged);
    Catalog {
        apps: merged,
        sources,
        warnings,
    }
}

/// Round-robin one entry per source at a time, preserving each source's own
/// order. Sources are taken in first-seen order, so the flagship rows of every
/// source land on the first screen of the merged list.
pub fn interleave(list: Vec<App>) -> Vec<App> {
    let mut order: Vec<String> = Vec::new();
    for a in &list {
        let src = a.origin().to_string();
        if !order.contains(&src) {
            order.push(src);
        }
    }
    if order.len() < 2 {
        return list;
    }
    let mut buckets: Vec<std::collections::VecDeque<App>> = order
        .iter()
        .map(|_| std::collections::VecDeque::new())
        .collect();
    for a in list {
        let idx = order
            .iter()
            .position(|s| s == a.origin())
            .unwrap_or_default();
        buckets[idx].push_back(a);
    }
    let mut out = Vec::new();
    while buckets.iter().any(|b| !b.is_empty()) {
        for b in buckets.iter_mut() {
            if let Some(a) = b.pop_front() {
                out.push(a);
            }
        }
    }
    out
}

/// One product can appear in several categories (and in several sources).
/// Keep the first occurrence: the order is Lenovo → Tencent → custom, i.e.
/// richest metadata first.
pub fn dedup(list: Vec<App>) -> Vec<App> {
    let mut out: Vec<App> = Vec::with_capacity(list.len());
    for a in list {
        if a.name.trim().is_empty() {
            continue;
        }
        // Lenovo rows can omit both URL fields and still be downloadable via
        // the dlservice fallback; a GitHub row holds a `gh:` spec that is
        // resolved at download time. Everything else must ship a real link.
        let linked = a.id.starts_with('L')
            || a.is_lazy_link()
            || [&a.dl_a, &a.dl_b]
                .into_iter()
                .flatten()
                .any(|u| u.starts_with("http"));
        if !linked {
            continue;
        }
        let key = normalise(&a.name);
        if out.iter().any(|x| normalise(&x.name) == key) {
            continue;
        }
        out.push(a);
    }
    out
}

pub(crate) fn normalise(name: &str) -> String {
    // Brand punctuation distinguishes real products ("Notepad++" vs
    // "Notepad--" vs "Notepad3"); dropping it made the dedup pass treat them
    // as one app and hide the later one from every list and search.
    let mut out = String::new();
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if c == '+' || c == '#' {
            out.push(c);
        } else if c == '-' && chars.peek() == Some(&'-') {
            while matches!(chars.peek(), Some('-')) {
                chars.next();
            }
            out.push_str("--");
        }
    }
    out
}

/// Case-insensitive substring match used for the local part of a search, so
/// Tencent and custom entries are findable without a per-source search API.
pub fn search_local(list: &[App], keyword: &str) -> Vec<App> {
    let kw = keyword.trim().to_lowercase();
    if kw.is_empty() {
        return Vec::new();
    }
    // The catalog is not consistent about language: Chrome's stable channel is
    // filed as "谷歌浏览器 稳定版（64位）" next to a "Google Chrome Canary" row.
    // A plain substring test finds the second and misses the first, so the
    // same alias rules that decide "is this app installed" get a second pass.
    let norm_kw = crate::installed::normalize(keyword);
    list.iter()
        .filter(|a| {
            a.name.to_lowercase().contains(&kw)
                || (!norm_kw.is_empty() && {
                    let n = crate::installed::normalize(&a.name);
                    crate::installed::matches_normalized(&n, &norm_kw)
                })
        })
        .cloned()
        .collect()
}

/// Search helper for the UI: query the SQLite index when it is available and
/// merge the in-memory substring/alias pass (so "chrome" still finds
/// "谷歌浏览器"), falling back to memory alone when the database is not ready.
/// Rows are deduplicated by normalised name so a title carried by two feeds or
/// by both passes appears once. Index rows never went through the repair
/// phase, so cached verdicts are applied before they are shown.
pub fn search_pool(list: &[App], keyword: &str) -> Vec<App> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Vec::new();
    }
    const LIMIT: usize = 400;
    let mut out: Vec<App> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if crate::db::ready() {
        let mut hits = crate::db::search_apps(kw, LIMIT);
        with_repair_snapshot(|check, mirrors| {
            repair_from_cache(&mut hits, check, mirrors);
        });
        for a in hits {
            if seen.insert(normalise(&a.name)) {
                out.push(a);
            }
        }
    }
    for a in search_local(list, kw) {
        if out.len() >= LIMIT {
            break;
        }
        if seen.insert(normalise(&a.name)) {
            out.push(a);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live tests need the full Tencent list; the production path goes through
    /// the conditional variant, so unwrap a fresh answer here.
    fn tencent() -> Result<Vec<App>, String> {
        match crate::sources::tencent::fetch_cond()? {
            FetchOutcome::Fresh(v, _, _) => Ok(v),
            FetchOutcome::NotModified => Err("tencent feed reported not modified".into()),
            FetchOutcome::Failed(e) => Err(e),
        }
    }

    /// Diagnostic against the real shelves: a package judged unusable must
    /// stay out even when the thin-source top-up runs.
    #[test]
    #[ignore = "requires live network"]
    fn diag_thin_restore_keeps_unusable_rows_out() {
        let token = crate::net::register().expect("token registration");
        let mut progress = |_, _| {};
        let mut note = |_: &str| {};
        let merged = catalog(&token, &mut progress, &mut note);
        let ffmpeg: Vec<&App> = merged
            .apps
            .iter()
            .filter(|a| a.name.eq_ignore_ascii_case("FFmpeg"))
            .collect();
        assert!(ffmpeg.is_empty(), "resurrected: {ffmpeg:?}");
    }

    /// End-to-end check of the reported case. FFmpeg is a script-only
    /// Chocolatey package: whether it is still unproven (catalog merged while
    /// verification was in flight) or already judged unusable, it must never
    /// reach the merged catalog — and therefore never reach the update list.
    #[test]
    #[ignore = "requires live network"]
    fn diag_unverified_choco_row_never_reaches_the_catalog() {
        let token = crate::net::register().expect("token registration");
        let mut progress = |_, _| {};
        let mut note = |_: &str| {};
        let merged = catalog(&token, &mut progress, &mut note);
        let choco_ffmpeg: Vec<&App> = merged
            .apps
            .iter()
            .filter(|a| {
                a.name.eq_ignore_ascii_case("FFmpeg")
                    && a.source.as_deref() == Some(crate::choco::NAME)
            })
            .collect();
        assert!(
            choco_ffmpeg.is_empty(),
            "unverified/unusable Chocolatey row leaked into the catalog: {choco_ffmpeg:?}"
        );
    }

    fn app(name: &str, url: &str) -> App {
        App {
            id: name.into(),
            name: name.into(),
            dl_a: Some(url.into()),
            ..Default::default()
        }
    }

    fn sourced(name: &str, source: &str) -> App {
        App {
            id: format!("{}{}", source, name),
            name: name.into(),
            dl_a: Some(format!("https://e/{}.exe", name)),
            source: Some(source.into()),
            ..Default::default()
        }
    }

    #[test]
    fn link_verdicts_are_cached_and_reused() {
        let mut c = UrlCheck::default();
        assert_eq!(c.verdict("https://e/a.exe"), None, "unprobed link");
        c.record("https://e/a.exe", true);
        assert_eq!(c.verdict("https://e/a.exe"), Some(true));
        c.record("https://e/b.exe", false);
        assert_eq!(c.verdict("https://e/b.exe"), Some(false));
    }

    /// Tencent's category names must be spelled exactly like the sidebar's, or
    /// a category page silently loses every Tencent row.
    #[test]
    fn tencent_categories_match_the_sidebar_vocabulary() {
        let want = [
            "聊天社交",
            "输入法",
            "浏览器",
            "下载工具",
            "视频软件",
            "音乐软件",
            "图片图形",
            "安全防护",
            "解压刻录",
            "系统工具",
            "驱动工具",
            "办公教育",
            "编程软件",
            "理财金融",
            "剪辑工具",
            "游戏",
            "助手工具",
            "桌面美化",
        ];
        let got: Vec<&str> = TENCNET_CATEGORIES.iter().map(|(_, l)| *l).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn interleave_mixes_sources_without_dropping_any() {
        let list = vec![
            sourced("联想A", "联想"),
            sourced("联想B", "联想"),
            sourced("联想C", "联想"),
            sourced("腾讯A", "腾讯"),
            sourced("腾讯B", "腾讯"),
        ];
        let out = interleave(list);
        let names: Vec<&str> = out.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            ["联想A", "腾讯A", "联想B", "腾讯B", "联想C"],
            "one entry per source per round, order inside a source preserved"
        );
    }

    #[test]
    fn single_source_list_is_left_untouched() {
        let list = vec![sourced("A", "联想"), sourced("B", "联想")];
        let out = interleave(list);
        assert_eq!(out[0].name, "A");
        assert_eq!(out[1].name, "B");
    }

    #[test]
    fn a_failed_feed_reuses_its_last_good_rows() {
        let cache = crate::catcache::CatalogCache {
            saved_at: 1000,
            apps: vec![
                App {
                    version: Some("158.0.8127.108".into()),
                    ..sourced("谷歌浏览器 稳定版（64位）", LENOVO)
                },
                sourced("别的来源", TENCENT),
            ],
            ..Default::default()
        };
        let mut live = vec![sourced("Google Chrome", CHOCO)];
        let n = restore_failed_sources(&mut live, &[LENOVO.to_string()], Some(&cache), 4600);
        assert_eq!(n, 1);
        assert_eq!(live[1].version.as_deref(), Some("158.0.8127.108"));
    }

    #[test]
    fn an_old_snapshot_or_unrelated_failure_adds_nothing() {
        let cache = crate::catcache::CatalogCache {
            saved_at: 1000,
            apps: vec![sourced("谷歌浏览器 稳定版", LENOVO)],
            ..Default::default()
        };
        let mut live = vec![sourced("Google Chrome", CHOCO)];
        assert_eq!(
            restore_failed_sources(
                &mut live,
                &[LENOVO.to_string()],
                Some(&cache),
                1000 + 8 * 86400
            ),
            0,
            "a week-old snapshot must not dictate today's versions"
        );
        assert_eq!(
            restore_failed_sources(&mut live, &[TENCENT.to_string()], Some(&cache), 4600),
            0,
            "a Lenovo row cannot stand in for a failed Tencent feed"
        );
        assert_eq!(live.len(), 1);
    }

    #[test]
    fn a_thin_feed_is_topped_up_from_the_snapshot() {
        // The thin guard only fires for sources with a meaningful baseline
        // (60+ rows), so build a snapshot that size.
        let snapshot_apps: Vec<App> = (1..=70)
            .map(|i| sourced(&format!("联想{i:02}"), LENOVO))
            .chain(std::iter::once(sourced("腾讯A", TENCENT)))
            .collect();
        let cache = crate::catcache::CatalogCache {
            saved_at: 1000,
            apps: snapshot_apps,
            ..Default::default()
        };
        // Only the "all categories" batch answered: 1 row where the snapshot
        // carried 70. The live row stays first; the snapshot rows follow.
        let mut live = vec![sourced("联想00", LENOVO)];
        let n = restore_thin_sources(&mut live, &[("联想".to_string(), 1)], Some(&cache));
        assert_eq!(n, 1);
        assert_eq!(live.len(), 71);
        assert_eq!(live[0].name, "联想00", "live rows stay in front");
        assert_eq!(live[1].name, "联想01");
        // A half-empty feed (40 of 70) is also topped up: a weak connection
        // must not turn 1200 Lenovo rows into 650 and make that the new
        // baseline. `dedup` later collapses the duplicated live/snapshot rows.
        let mut partial: Vec<App> = (0..40)
            .map(|i| sourced(&format!("联想{i:02}"), LENOVO))
            .collect();
        assert_eq!(
            restore_thin_sources(&mut partial, &[("联想".to_string(), 40)], Some(&cache)),
            1
        );
        assert_eq!(crate::source::dedup(partial).len(), 71);
        // A healthy feed (64 of 70, 91%) is left alone.
        let mut healthy: Vec<App> = (0..64)
            .map(|i| sourced(&format!("联想{i:02}"), LENOVO))
            .collect();
        assert_eq!(
            restore_thin_sources(&mut healthy, &[("联想".to_string(), 64)], Some(&cache)),
            0
        );
        assert_eq!(healthy.len(), 64);
        // A source the snapshot barely knows is exempt: a genuinely small
        // feed must not get a big stale catalogue glued onto it.
        let mut small = vec![sourced("GitHubA", GITHUB)];
        assert_eq!(
            restore_thin_sources(&mut small, &[("GitHub".to_string(), 3)], Some(&cache)),
            0
        );
        assert_eq!(small.len(), 1);
    }

    #[test]
    fn dedup_keeps_the_richest_first_entry() {
        let list = vec![
            app("微信", "https://a/1.exe"),
            app("微 信", "https://b/2.exe"),
            app("WeChat", "https://c/3.exe"),
            app("坏条目", ""),
        ];
        let out = dedup(list);
        assert_eq!(out.len(), 2, "normalised names must collapse duplicates");
        assert_eq!(out[0].dl_a.as_deref(), Some("https://a/1.exe"));
        assert_eq!(out[1].name, "WeChat");
    }

    #[test]
    fn dedup_keeps_plus_plus_apart_from_minus_minus() {
        // The Lenovo shelf lists Notepad-- before the GitHub shelf's
        // Notepad++; collapsing them on the shared word "notepad" hid the
        // real Notepad++ from the whole catalogue.
        let list = vec![
            app(
                "Notepad--",
                "https://pc-store.lenovomm.cn/dlservice/download?softid=L116867",
            ),
            app("Notepad++", "gh:notepad-plus-plus/notepad-plus-plus"),
            app("Notepad3", "gh:rizonesoft/Notepad3"),
        ];
        let out = dedup(list);
        let names: Vec<&str> = out.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names.len(),
            3,
            "three distinct editors must survive: {names:?}"
        );
        assert!(names.contains(&"Notepad--"));
        assert!(names.contains(&"Notepad++"));
        assert!(names.contains(&"Notepad3"));
    }

    #[test]
    fn custom_entries_map_onto_the_app_model() {
        let v = serde_json::json!({
            "name": "私有工具",
            "version": "1.2.3",
            "url": "https://example.com/tool.exe",
            "size": "12 MB",
            "logo": "https://example.com/i.png",
            "desc": "内部分发",
            "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        });
        let a = parse_custom(&v, "内网").expect("valid entry");
        assert!(a.id.starts_with('C'));
        assert_eq!(a.source.as_deref(), Some("内网"));
        assert_eq!(a.desc.as_deref(), Some("内部分发"));
        assert_eq!(a.version.as_deref(), Some("1.2.3"));
        assert_eq!(
            a.hash.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        // A broken digest is ignored rather than making the feed unusable.
        let mut bad = v.clone();
        bad["sha256"] = serde_json::json!("not-a-digest");
        assert!(parse_custom(&bad, "内网").unwrap().hash.is_none());
        // Missing url / name are dropped instead of producing a dead card.
        assert!(parse_custom(&serde_json::json!({"name": "x"}), "内网").is_none());
        assert!(parse_custom(&serde_json::json!({"url": "https://e/x.exe"}), "内网").is_none());
    }

    /// End-to-end guard for the generated feed: a future change to the
    /// custom-source field names must not silently turn the whole Scoop list
    /// into zero cards. The artifact is optional in a fresh checkout.
    #[test]
    fn generated_scoop_feed_maps_onto_the_app_model() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("dist/scoop-main.json");
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&text).expect("feed must be valid JSON");
        let arr = v["apps"].as_array().expect("feed must contain apps[]");
        let parsed: Vec<App> = arr
            .iter()
            .filter_map(|item| parse_custom(item, "Scoop"))
            .collect();
        assert_eq!(parsed.len(), arr.len(), "some feed rows were dropped");
        assert!(parsed.len() > 1000, "feed is unexpectedly small");
        assert!(
            parsed.iter().filter(|a| a.hash.is_some()).count() > 1000,
            "digests must reach the model"
        );
        assert!(parsed.iter().all(|a| a.category.is_some()));
    }

    #[test]
    fn generated_store_feed_rows_are_lazy_links() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("dist/msstore-wpm.json");
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&text).expect("feed must be valid JSON");
        let arr = v["apps"].as_array().expect("feed must contain apps[]");
        let parsed: Vec<App> = arr
            .iter()
            .filter_map(|item| parse_custom(item, "微软商店"))
            .collect();
        assert_eq!(parsed.len(), arr.len(), "some feed rows were dropped");
        assert!(parsed.len() > 50, "feed is unexpectedly small");
        assert!(parsed.iter().all(App::is_lazy_link));
        assert!(parsed.iter().all(|a| a.download_url().starts_with("ms:")));
    }

    #[test]
    fn local_search_is_case_insensitive_and_partial() {
        let list = vec![
            app("谷歌浏览器 稳定版", "https://a/1.exe"),
            app("Chrome Beta", "https://a/2.exe"),
            app("微信", "https://a/3.exe"),
            app("GitHub Desktop", "https://a/4.exe"),
        ];
        // Both rows answer to "chrome": the Chinese name normalizes to
        // "google chrome", and the alias rule matches on the word boundary.
        assert_eq!(search_local(&list, "chrome").len(), 2);
        assert_eq!(search_local(&list, "CHROME").len(), 2);
        assert_eq!(search_local(&list, "浏览").len(), 1);
        assert_eq!(search_local(&list, "   ").len(), 0);
        // Typing is not the same question as "is this app installed": a
        // partial word is meant to widen the result ("git" should surface
        // GitHub Desktop), so the substring rule stays ahead of the alias
        // rule here.
        assert_eq!(search_local(&list, "git").len(), 1);
    }

    #[test]
    fn cached_repairs_rehome_and_drop_dead_search_rows() {
        let mut check = UrlCheck::default();
        let mut mirrors = Mirrors::default();
        check.record("https://dead/qq.exe", false);
        check.record("https://dead/orphan.exe", false);
        check.record("https://dead/lenovo.exe", false);
        mirrors.put("QQ", "https://live/qq.exe");
        let mut apps = vec![
            App {
                id: "T1".into(),
                name: "QQ".into(),
                dl_a: Some("https://dead/qq.exe".into()),
                source: Some(TENCENT.into()),
                ..Default::default()
            },
            App {
                id: "T2".into(),
                name: "孤儿".into(),
                dl_a: Some("https://dead/orphan.exe".into()),
                source: Some(TENCENT.into()),
                ..Default::default()
            },
            App {
                id: "T3".into(),
                name: "正常".into(),
                dl_a: Some("https://live/ok.exe".into()),
                source: Some(TENCENT.into()),
                ..Default::default()
            },
            // Lenovo links are minted per request and never probed, so a stale
            // verdict must not touch (or drop) that row here either.
            App {
                id: "L9".into(),
                name: "联想应用".into(),
                dl_a: Some("https://dead/lenovo.exe".into()),
                source: Some(LENOVO.into()),
                ..Default::default()
            },
        ];
        let (rehomed, dropped) = repair_from_cache(&mut apps, &check, &mirrors);
        assert_eq!((rehomed, dropped), (1, 1));
        let qq = apps.iter().find(|a| a.name == "QQ").expect("QQ kept");
        assert_eq!(qq.download_url(), "https://live/qq.exe");
        assert!(apps.iter().all(|a| a.name != "孤儿"), "无替代的死链行隐藏");
        assert!(apps.iter().any(|a| a.name == "正常"));
        assert!(apps.iter().any(|a| a.name == "联想应用"));
    }

    #[test]
    fn settings_file_is_optional() {
        let s = Settings::default();
        assert!(s.disabled.is_empty() && s.custom.is_empty());
        let parsed: Settings = serde_json::from_str(
            r#"{"disabled":["腾讯"],"custom":[{"name":"我的内网源","url":"https://e/a.json"}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.custom[0].name, "我的内网源");
        assert_eq!(parsed.disabled, vec!["腾讯".to_string()]);
        assert_eq!(s.motion, MotionStyle::Soft);
        assert_eq!(parsed.motion, MotionStyle::Soft);
        let lively: Settings = serde_json::from_str(r#"{"motion":"lively"}"#).unwrap();
        assert_eq!(lively.motion, MotionStyle::Lively);
    }

    /// Live check: the Tencent feed must answer with usable rows. Run with
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore = "requires live network"]
    fn live_tencent_returns_direct_links() {
        let list = tencent().expect("tencent feed must answer");
        println!("tencent apps={}", list.len());
        assert!(list.len() > 100, "feed returned too few rows");
        assert!(list.iter().all(|a| a.download_url().starts_with("http")));
        assert!(list.iter().any(|a| a.logo.is_some()));
    }

    #[test]
    #[ignore = "requires live network"]
    fn live_vscode_row_carries_the_real_latest_version() {
        let row = vscode_row().expect("vscode update feed must answer");
        println!("vscode v={:?} dl={:?}", row.version, row.dl_a);
        let v = row.version.expect("a version");
        assert!(
            v.chars().next().is_some_and(|c| c.is_ascii_digit()) && v.contains('.'),
            "not a version string: {v}"
        );
        assert_eq!(row.dl_a.as_deref(), Some(VSCODE_USER_SETUP));
        // The row must match the per-user uninstall key and stay distinct
        // from Lenovo's catalogue row in the name dedup.
        assert!(crate::installed::name_matches(
            &row.name,
            "Microsoft Visual Studio Code (User)"
        ));
        assert_ne!(
            crate::source::normalise(&row.name),
            crate::source::normalise("Visual Studio Code User")
        );
    }

    fn row(name: &str, source: &str, url: &str) -> App {
        App {
            id: "T1".into(),
            name: name.into(),
            introduction: None,
            version: Some("1.0".into()),
            size: None,
            downloads: None,
            score: None,
            logo: None,
            dl_a: Some(url.into()),
            dl_b: Some("https://webcdn.m.qq.com/old.exe".into()),
            is_advert: None,
            source: Some(source.into()),
            desc: None,
            category: None,
            hash: None,
            portable: false,
            publisher: None,
        }
    }

    #[test]
    fn dead_rows_swap_in_a_mirror_and_keep_their_identity() {
        let apps = vec![
            row("腾讯QQ", TENCENT, "https://webcdn.m.qq.com/gone.exe"),
            row("微信", TENCENT, "https://webcdn.m.qq.com/ok.exe"),
            row(
                "千问",
                LENOVO,
                "https://pc-store.lenovomm.cn/dlservice?softid=L1",
            ),
        ];
        let dead_urls = ["https://webcdn.m.qq.com/gone.exe"];
        let mut repl = std::collections::HashMap::new();
        repl.insert(
            "腾讯QQ".to_string(),
            "https://pc-store.lenovomm.cn/dl?softid=L9".to_string(),
        );
        let (kept, rehomed, dropped) = apply_repairs(
            apps,
            &|a| dead_urls.contains(&a.download_url().as_str()),
            &repl,
        );
        assert_eq!((rehomed, dropped), (1, 0));
        assert_eq!(kept.len(), 3);
        let qq = kept.iter().find(|a| a.name == "腾讯QQ").unwrap();
        // The row keeps its Tencent identity but now points at a live file...
        assert_eq!(qq.origin(), TENCENT);
        assert_eq!(
            qq.download_url(),
            "https://pc-store.lenovomm.cn/dl?softid=L9"
        );
        // ...and the stale secondary link cannot come back to life.
        assert!(qq.dl_b.is_none());
    }

    #[test]
    fn a_dead_lenovo_vendor_link_falls_back_to_the_softid_link() {
        // Lenovo's rows sometimes carry the vendor's own CDN link, which rots
        // exactly like Tencent's. No lookup is needed: the id is enough.
        let mut a = row("千问", LENOVO, "https://vendor.example.com/gone.exe");
        a.id = "L123".into();
        let (kept, rehomed, dropped) =
            apply_repairs(vec![a], &|_| true, &std::collections::HashMap::new());
        assert_eq!((rehomed, dropped), (1, 0));
        assert_eq!(
            kept[0].download_url(),
            format!("{}/dlservice/download?softid=L123", crate::model::BASE)
        );
    }

    #[test]
    fn dead_rows_without_a_mirror_are_dropped() {
        let apps = vec![
            row("无人收录", TENCENT, "https://webcdn.m.qq.com/gone.exe"),
            row("微信", TENCENT, "https://webcdn.m.qq.com/ok.exe"),
        ];
        let (kept, rehomed, dropped) = apply_repairs(
            apps,
            &|a| a.download_url().contains("gone"),
            &std::collections::HashMap::new(),
        );
        assert_eq!((rehomed, dropped), (0, 1));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "微信");
    }

    /// Live measurement: of the Tencent links that answer 4xx, how many can be
    /// replaced by the same software on another source? Run with
    /// `cargo test -- --ignored live_rehome_coverage --nocapture`.
    #[test]
    #[ignore = "requires live network"]
    fn live_rehome_coverage() {
        use std::time::Instant;

        let token = net::register().expect("token");
        let list = tencent().expect("tencent feed");
        let all: Vec<App> = list;
        let urls: Vec<String> = all.iter().map(|a| a.download_url()).collect();
        let t0 = Instant::now();
        let verdicts = probe_urls(urls);
        let probe_secs = t0.elapsed().as_secs_f32();

        let dead: Vec<&App> = all
            .iter()
            .filter(|a| {
                verdicts
                    .iter()
                    .find(|(u, _)| *u == a.download_url())
                    .is_some_and(|(_, ok)| !ok)
            })
            .collect();
        println!(
            "tencent={} dead={} probe={:.1}s",
            all.len(),
            dead.len(),
            probe_secs
        );

        // Eight workers, same shape as the startup repair.
        let t1 = Instant::now();
        let hits = std::sync::atomic::AtomicUsize::new(0);
        let missing = std::sync::Mutex::new(Vec::<String>::new());
        let (hits_r, missing_r, token_r) = (&hits, &missing, &token);
        std::thread::scope(|s| {
            for chunk in dead.chunks(8) {
                s.spawn(move || {
                    for a in chunk {
                        let hit = net::search(token_r, &a.name)
                            .ok()
                            .and_then(|r| r.into_iter().find(|x| !x.download_url().is_empty()));
                        match hit {
                            Some(x) => {
                                hits_r.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                println!("REHOME {} -> {} ({})", a.name, x.name, x.origin());
                            }
                            None => missing_r.lock().unwrap().push(a.name.clone()),
                        }
                    }
                });
            }
        });
        let hits = hits.load(std::sync::atomic::Ordering::Relaxed);
        println!(
            "re-homed {}/{} in {:.1}s; no replacement: {:?}",
            hits,
            dead.len(),
            t1.elapsed().as_secs_f32(),
            missing.lock().unwrap()
        );
        assert!(
            hits > dead.len() / 2,
            "re-homing must rescue most dead rows"
        );
    }

    /// Live check that the merged catalog is strictly larger than Lenovo alone.
    #[test]
    #[ignore = "requires live network"]
    fn live_catalog_merges_sources() {
        let token = net::register().expect("token");
        let mut progress = |_, _| {};
        let mut note = |_: &str| {};
        let c = catalog(&token, &mut progress, &mut note);
        println!(
            "merged={} sources={:?} warnings={:?}",
            c.apps.len(),
            c.sources,
            c.warnings
        );
        assert!(
            c.sources.contains(&LENOVO.to_string()) && c.sources.contains(&TENCENT.to_string())
        );
        assert!(c.apps.len() > 400);
    }

    /// The sidebar is built from Lenovo's class list, so a row whose category
    /// is not one of those names never shows up under a category at all.
    #[test]
    fn every_open_source_seed_uses_a_real_category() {
        let cats: Vec<&str> = TENCNET_CATEGORIES.iter().map(|(_, c)| *c).collect();
        let seeds: Vec<GhSeed> = serde_json::from_str(GH_SEEDS).expect("内置清单可解析");
        assert!(seeds.len() >= 90, "清单过小：{}", seeds.len());
        let mut seen = std::collections::HashSet::new();
        for s in &seeds {
            assert!(
                cats.contains(&s.cat.as_str()),
                "{} 的分类「{}」不在侧边栏里",
                s.name,
                s.cat
            );
            assert!(s.repo.contains('/'), "{} 缺少 owner/repo", s.name);
            assert!(seen.insert(s.repo.to_lowercase()), "{} 重复", s.repo);
            assert!(!s.desc.trim().is_empty() && !s.name.trim().is_empty());
        }
    }

    #[test]
    fn a_github_row_carries_its_spec_instead_of_a_link() {
        let a = github().expect("内置清单可用");
        let row = a
            .iter()
            .find(|x| x.name == "7-Zip")
            .expect("7-Zip 在清单里");
        assert_eq!(row.download_url(), "gh:ip7z/7zip");
        assert!(row.is_lazy_link(), "解析型链接不该被 HEAD 探测");
        assert_eq!(row.origin(), GITHUB);
        // The org avatar stands in for a project logo, fetched from the avatar
        // CDN rather than through a github.com redirect.
        assert_eq!(
            row.logo_url(),
            Some("https://avatars.githubusercontent.com/ip7z?size=256")
        );
    }

    #[test]
    fn github_rows_carry_release_versions() {
        let seeds: Vec<GhSeed> = serde_json::from_str(GH_SEEDS).expect("内置清单可解析");
        assert_eq!(seeds.len(), 200);
        assert!(
            seeds
                .iter()
                .all(|s| s.version.as_deref().is_some_and(|v| !v.is_empty())),
            "a seed without a tag can never join update matching"
        );
        let rows = github().expect("内置清单可用");
        let localsend = rows
            .iter()
            .find(|r| r.name == "LocalSend")
            .expect("LocalSend 在清单里");
        assert_eq!(localsend.version.as_deref(), Some("1.19.0"));
    }

    #[test]
    fn release_tags_drop_the_leading_v() {
        assert_eq!(version_from_tag("v1.19.0").as_deref(), Some("1.19.0"));
        assert_eq!(version_from_tag("  V26.06 ").as_deref(), Some("26.06"));
        assert_eq!(version_from_tag("").as_deref(), None);
    }

    /// Release pages mix installers with signatures, deltas, ARM builds and
    /// portable archives; picking the wrong one means a button that does
    /// nothing when double-clicked.
    #[test]
    fn picks_the_installer_and_skips_noise() {
        let cases: [(&[&str], &str, &str); 4] = [
            (
                &[
                    "app-1.0-x64.exe",
                    "app-1.0-x64.exe.sig",
                    "app-1.0-win-arm64.exe",
                    "app-1.0-x64.exe.sha256",
                ],
                "App",
                "app-1.0-x64.exe",
            ),
            (
                &[
                    "LocalSend-CLI-1.18.2-windows-arm-64.exe",
                    "LocalSend-1.18.2-setup.exe",
                ],
                "LocalSend",
                "LocalSend-1.18.2-setup.exe",
            ),
            (
                &["1061to1064.exe", "Playnite-Setup-1.0-x64.exe"],
                "Playnite",
                "Playnite-Setup-1.0-x64.exe",
            ),
            (
                &[
                    "tool-portable.exe",
                    "tool-setup-x86.exe",
                    "tool-setup-x64.exe",
                ],
                "tool",
                "tool-setup-x64.exe",
            ),
        ];
        for (names, app, want) in cases {
            assert_eq!(pick_windows_asset(names, app), Some(want), "{app}");
        }
    }

    #[test]
    fn installers_only_are_considered() {
        // A repository that ships nothing but source archives has no row the
        // installer can run, so the picker must say "nothing" rather than
        // hand back a tarball.
        assert_eq!(
            pick_windows_asset(&["src-1.0.zip", "src-1.0.tar.gz", "notes.txt"], "x"),
            None
        );
        assert_eq!(pick_windows_asset(&[], "x"), None);
    }

    #[test]
    fn vscode_version_takes_the_first_release_entry() {
        let p: serde_json::Value =
            serde_json::from_str(r#"["1.149.1","1.149.0","1.148.0"]"#).unwrap();
        assert_eq!(
            latest_stable_version(&p).as_deref(),
            Some("1.149.1"),
            "the API lists newest first"
        );
        let spaced: serde_json::Value =
            serde_json::from_str(r#"["  1.150.0 ", "1.149.0"]"#).unwrap();
        assert_eq!(latest_stable_version(&spaced).as_deref(), Some("1.150.0"));
        assert_eq!(latest_stable_version(&serde_json::Value::Null), None);
        assert_eq!(
            latest_stable_version(&serde_json::json!([])),
            None,
            "an empty payload means no row"
        );
    }

    #[test]
    fn vs_code_user_setup_wins_over_the_machine_installer() {
        // Every VS Code release ships both scopes; a per-user setup needs no
        // admin prompt and cannot clash with an existing user install.
        assert_eq!(
            pick_windows_asset(
                &[
                    "VSCodeUserSetup-x64-1.149.1.exe",
                    "VSCodeSetup-x64-1.149.1.exe",
                    "VSCode-win32-x64-1.149.1.zip",
                ],
                "Visual Studio Code"
            ),
            Some("VSCodeUserSetup-x64-1.149.1.exe")
        );
    }

    #[test]
    fn release_fragments_are_scanned_for_asset_links() {
        let html = r#"<a href="/o/r/releases/download/v1/a.exe">a</a>
            <a href="/o/r/releases/download/v1/b.msi">b</a>
            <a href="/o/r/releases/tag/v1">tag</a>"#;
        let hrefs = release_hrefs(html);
        assert_eq!(hrefs.len(), 2);
        assert!(hrefs[0].ends_with("/a.exe"));
    }

    /// Merging drops rows without a usable link; a `gh:` spec *is* a usable
    /// link, just a deferred one — treating it as missing hid the whole shelf.
    #[test]
    fn a_lazy_github_row_survives_the_merge() {
        let list = dedup(vec![
            App {
                id: "G0001".into(),
                name: "Zed".into(),
                dl_a: Some("gh:zed-industries/zed".into()),
                source: Some(GITHUB.into()),
                ..Default::default()
            },
            app("Zed", "https://webcdn.m.qq.com/zed.exe"),
            app("Solo", "https://webcdn.m.qq.com/solo.exe"),
        ]);
        assert_eq!(list.len(), 2, "开源行不该被当成「没有链接」删掉");
        assert_eq!(list[0].download_url(), "gh:zed-industries/zed");
        assert!(list[0].is_lazy_link());
    }
}
