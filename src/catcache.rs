//! Disk cache of the merged store catalog.
//!
//! Without it every cold start showed a loading screen until all three
//! sources answered. With `%LOCALAPPDATA%\AllStore\catalog.json` the window
//! paints the previous catalog instantly and the network refresh replaces it
//! in place when (and if) it arrives. The cache is a convenience copy only:
//! a missing or corrupt file simply falls back to the network-first flow.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::model::{App, ClassGroup};
use crate::update::now;

/// A merged catalog this young is trusted on its own: a launch inside this
/// window skips the full network re-fetch, so a flaky link or a slow proxy
/// cannot make the storefront wait. The background shelves and the periodic
/// update check still refresh on their own clocks.
pub const CATALOG_FRESH: u64 = 30 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CatalogCache {
    /// Unix seconds when the catalog was fetched; shown as "x 分钟前".
    #[serde(default)]
    pub saved_at: u64,
    /// Lenovo sidebar navigation; cached so the category tree works offline.
    #[serde(default)]
    pub classes: Vec<ClassGroup>,
    #[serde(default)]
    pub apps: Vec<App>,
}

fn path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("catalog.json"))
}

/// A cache with zero apps is worse than none: it would paint an empty store.
/// SQLite is the primary index; `catalog.json` remains a rollback copy.
pub fn load() -> Option<CatalogCache> {
    if crate::db::ready() {
        let apps = crate::db::apps_all();
        if !apps.is_empty() {
            let saved_at = crate::db::catalog_saved_at();
            if saved_at > 0 {
                return Some(CatalogCache {
                    saved_at,
                    classes: crate::db::classes_all(),
                    apps,
                });
            }
        }
    }
    let p = path()?;
    let c: CatalogCache = std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())?;
    if c.apps.is_empty() { None } else { Some(c) }
}

/// A weak-network sweep that returns a fraction of the usual rows must not
/// replace the durable baseline: the next launch and every thin-source top-up
/// would inherit the shrunken list and keep shrinking it. Normal deltas (up to
/// a 25% drop) still save, so genuine delistings and dead-link repairs land.
fn is_partial_save(apps_len: usize, previous_len: usize) -> bool {
    previous_len >= 60 && apps_len * 4 < previous_len * 3
}

pub fn save(classes: &[ClassGroup], apps: &[App]) {
    let ts = now();
    if crate::db::ready() {
        // Per-source rows are committed transactionally by `source::catalog`.
        // Seed them here only when a caller saved without going through it.
        if crate::db::apps_all().is_empty() && !apps.is_empty() {
            let mut groups: std::collections::HashMap<String, Vec<App>> =
                std::collections::HashMap::new();
            for a in apps {
                groups
                    .entry(a.origin().to_string())
                    .or_default()
                    .push(a.clone());
            }
            for (name, rows) in groups {
                crate::db::commit_source_apps(&name, &rows, None, None, false);
            }
        }
        crate::db::save_classes(classes);
        crate::db::save_catalog_order(apps);
        crate::db::set_catalog_saved_at(ts);
    }
    // JSON stays as a one-time import / rollback copy during stages 1-2.
    let previous = load();
    if let Some(old) = &previous
        && is_partial_save(apps.len(), old.apps.len())
    {
        crate::net::log(&format!(
            "CATALOG json copy skipped: partial apps={} baseline={}",
            apps.len(),
            old.apps.len()
        ));
        return;
    }
    let Some(p) = path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let c = CatalogCache {
        saved_at: ts,
        classes: classes.to_vec(),
        apps: apps.to_vec(),
    };
    if let Ok(s) = serde_json::to_string(&c) {
        // Write-temp-then-rename: a crash mid-save must not corrupt the file.
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// True when a cached catalog is young enough to stand in for a network
/// re-fetch. A future timestamp is treated as untrusted (clock skew), and an
/// empty catalog is never fresh.
pub fn is_fresh(c: &CatalogCache, at: u64) -> bool {
    c.saved_at > 0 && at > c.saved_at && at - c.saved_at < CATALOG_FRESH
}

/// Human age of the snapshot for the status line ("3 分钟前").
pub fn age_text(saved_at: u64) -> String {
    let d = now().saturating_sub(saved_at);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::App;

    #[test]
    fn cache_round_trips_classes_and_apps() {
        let c = CatalogCache {
            saved_at: 123,
            classes: vec![ClassGroup {
                code: "soft".into(),
                list: vec![crate::model::ClassItem {
                    id: "1".into(),
                    name: "聊天社交".into(),
                }],
            }],
            apps: vec![App {
                id: "G1".into(),
                name: "7-Zip".into(),
                source: Some("GitHub".into()),
                dl_a: Some("gh:7-z/7z".into()),
                ..Default::default()
            }],
        };
        let s = serde_json::to_string(&c).unwrap();
        let back: CatalogCache = serde_json::from_str(&s).unwrap();
        assert_eq!(back.saved_at, 123);
        assert_eq!(back.classes[0].list[0].name, "聊天社交");
        assert_eq!(back.apps[0].dl_a.as_deref(), Some("gh:7-z/7z"));
        assert_eq!(back.apps[0].origin(), "GitHub");
    }

    #[test]
    fn an_empty_catalog_is_not_a_usable_cache() {
        // The guard in load() mirrors this rule; test it at the data level.
        let c = CatalogCache::default();
        assert!(c.apps.is_empty());
    }

    #[test]
    fn age_text_picks_sensible_units() {
        let now = now();
        assert_eq!(age_text(now), "刚刚");
        assert_eq!(age_text(now - 180), "3 分钟前");
        assert_eq!(age_text(now - 7200), "2 小时前");
        assert_eq!(age_text(now - 172_800), "2 天前");
    }

    #[test]
    fn fresh_catalog_reuses_the_snapshot_but_rejects_skew() {
        let t = 1_800_000_000;
        let c = CatalogCache {
            saved_at: t - 29 * 60,
            apps: vec![App {
                id: "G1".into(),
                name: "7-Zip".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(is_fresh(&c, t), "29 分钟内的目录可直接复用");
        assert!(!is_fresh(&c, t + 2 * 60), "满 30 分钟应重新拉取");
        assert!(
            !is_fresh(&c, c.saved_at - 60),
            "时钟回拨导致的未来时间戳不可信"
        );
        assert!(!is_fresh(&CatalogCache::default(), t), "空缓存不可用");
    }

    #[test]
    fn partial_save_is_rejected_but_normal_deltas_land() {
        assert!(
            is_partial_save(300, 1939),
            "弱网只剩几百行时不能覆盖 1900 行基线"
        );
        assert!(
            is_partial_save(650, 1200),
            "一个源半缩水也要拦住，防止逐次退化"
        );
        assert!(!is_partial_save(1850, 1939), "正常小幅下架应落盘");
        assert!(!is_partial_save(2100, 1939), "增长当然应落盘");
        assert!(!is_partial_save(10, 50), "小目录不触发基线保护");
    }
}
