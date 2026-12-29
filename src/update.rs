//! Update detection against the store catalog.
//!
//! The catalog is fetched through the already-whitelisted endpoints and
//! matched against the registry inventory on this machine. Some Lenovo apps
//! appear in search but not in any category shelf, so installed names that
//! no catalog row covers are looked up by name on Lenovo's public search
//! endpoint (see [`crate::sources::lenovo::supplement`]); nothing else from
//! the local inventory leaves the machine.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::installed::{self, Installed};
use crate::model::App;
use crate::net;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateItem {
    pub soft_id: String,
    pub name: String,
    pub current: String,
    pub latest: String,
    pub size: Option<String>,
    pub logo: Option<String>,
    pub url: String,
    /// Digest advertised by the source, if any. Absent in older caches.
    #[serde(default)]
    pub hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Cache {
    pub checked_at: u64,
    pub items: Vec<UpdateItem>,
    pub ignored: Vec<String>,
    /// Catalog snapshot. Keeping it lets the app re-match the local registry
    /// after an install without re-downloading the whole store catalog.
    #[serde(default)]
    pub catalog: Vec<App>,
    /// Display copies of the ignored rows. `ignored` stays the source of
    /// truth; this only lets the "ignored updates" page show names offline.
    /// `default` keeps caches written by 0.6.0 and earlier readable.
    #[serde(default)]
    pub ignored_items: Vec<UpdateItem>,
}

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub catalog: Vec<App>,
    pub items: Vec<UpdateItem>,
    /// Same local snapshot used for the comparison, so the store page can
    /// refresh its "installed" badges without a second registry walk.
    pub local: Vec<Installed>,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn cache_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("updates.json"))
}

pub fn load_cache() -> Cache {
    let mut c = if crate::db::ready()
        && let Some((_, payload)) = crate::db::snapshot_load()
    {
        serde_json::from_value::<Cache>(payload).unwrap_or_default()
    } else {
        let Some(p) = cache_path() else {
            return Cache::default();
        };
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str::<Cache>(&s).ok())
            .unwrap_or_default()
    };
    if crate::db::ready() {
        let (ids, items) = crate::db::ignored_all();
        if !ids.is_empty() {
            c.ignored = ids;
            c.ignored_items = items;
        } else if !c.ignored.is_empty() {
            let _ = crate::db::save_ignored(&c.ignored, &c.ignored_items);
        }
    }
    c
}

pub fn save_cache(cache: &Cache) {
    // Ignored updates are user state: keep them in state.db so a cache rebuild
    // or a stale updates.json can never resurrect an ignored update.
    if crate::db::ready() {
        let _ = crate::db::save_ignored(&cache.ignored, &cache.ignored_items);
        if let Ok(v) = serde_json::to_value(cache) {
            crate::db::snapshot_save(&v);
        }
    }
    let Some(p) = cache_path() else {
        return;
    };
    if let Ok(s) = serde_json::to_string_pretty(cache) {
        let _ = crate::persist::atomic_write(&p, &s);
    }
}

/// A merged catalogue this young is reused for the comparison instead of
/// re-fetching every source. The same freshness window governs start-up, so
/// a "check again" click minutes later is a pure local re-scan: instant, and
/// immune to a flaky network right when the user is retrying.
fn snapshot_is_fresh(saved_at: u64, now: u64) -> bool {
    saved_at > 0 && now > saved_at && now - saved_at < crate::catcache::CATALOG_FRESH
}

/// Pull a broad catalog from every enabled source. A failed source is skipped
/// (its warning is logged) instead of aborting the whole check, so the store
/// still opens when one feed is down.
fn catalog(
    token: &str,
    progress: &mut (dyn FnMut(usize, usize) + Send),
) -> Result<Vec<App>, String> {
    if let Some(c) = crate::catcache::load()
        && snapshot_is_fresh(c.saved_at, now())
    {
        net::log(&format!(
            "CATALOG fresh snapshot reuse apps={} saved_at={}",
            c.apps.len(),
            c.saved_at
        ));
        progress(1, 1);
        return Ok(c.apps);
    }
    let mut quiet = |_: &str| {};
    let merged = crate::source::catalog(token, progress, &mut quiet);
    net::log(&format!(
        "CATALOG merged={} sources={:?}",
        merged.apps.len(),
        merged.sources
    ));
    for w in &merged.warnings {
        net::log(&format!("SOURCE warn {}", w));
    }
    if merged.apps.is_empty() {
        return Err(if merged.warnings.is_empty() {
            "无法获取应用目录".to_string()
        } else {
            merged.warnings.join("；")
        });
    }
    Ok(merged.apps)
}

pub fn check(
    token: &str,
    progress: &mut (dyn FnMut(usize, usize) + Send),
) -> Result<CheckResult, String> {
    let mut catalog = catalog(token, progress)?;
    let local = installed::scan_cached();
    let lenovo_on = !crate::source::load_settings()
        .disabled
        .iter()
        .any(|d| d == crate::source::LENOVO);
    if lenovo_on {
        let extra = crate::sources::lenovo::supplement(token, &catalog, &local);
        if !extra.is_empty() {
            catalog.extend(extra);
        }
    }
    Ok(CheckResult {
        items: match_updates(&catalog, &local),
        catalog,
        local,
    })
}

/// Re-read the local uninstall keys and compare them with a cached catalog.
/// This is what makes the "N updates" badge drop right after an installer
/// finishes — the old code only ever refreshed the list on a full network
/// check, so a freshly updated app kept showing as outdated for hours.
pub fn rescan_with(catalog: &[App], local: &[Installed], ignored: &[String]) -> Vec<UpdateItem> {
    match_updates(catalog, local)
        .into_iter()
        .filter(|i| !ignored.contains(&i.soft_id))
        .collect()
}

/// Chocolatey and Scoop are volunteer-maintained package mirrors. Their
/// version numbers occasionally follow the *next* channel — Chocolatey listed
/// Chrome `159.0.8154.59` on this machine while Chrome itself answered
/// `158.0.8127.108` as the latest stable and the installer-carrying feeds
/// still shipped 158. A whole-major jump from them is therefore a claim, not
/// evidence.
fn community_source(a: &App) -> bool {
    matches!(a.source.as_deref(), Some("Chocolatey") | Some("Scoop"))
}

/// First numeric segment of a version (`159.0.8154.59` → `159`).
fn major_of(v: &str) -> Option<u64> {
    let s = v.trim().trim_start_matches(['v', 'V']);
    let head: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    head.parse().ok()
}

/// Keep a community mirror from pulling the update list a whole major ahead
/// while a first-party feed still carries the installed major. In that state
/// the mirror is describing a build the vendor has not rolled out; the honest
/// answer is the in-line version, even when it means no update today.
///
/// Patch-level claims are untouched (`158.0.8000` → `158.0.8127.59` still
/// counts). A whole-major jump is held back whenever a first-party shelf
/// carries the product, even under a sibling label; only apps no first-party
/// feed carries keep mirror-only major updates.
/// True when a first-party shelf carries the product at all, even under a
/// sibling label such as "Google Chrome Canary". A mirror is trusted with a
/// whole-major jump only when nobody else sells the product: if a vendor
/// channel exists but has not moved to the new major, the mirror is describing
/// a build that has not reached the stable track.
fn first_party_covers(name: &str, catalog: &[App], catalog_norm: &[String]) -> bool {
    catalog.iter().zip(catalog_norm).any(|(a, n)| {
        !community_source(a)
            && (n == name || n.strip_prefix(name).is_some_and(|r| r.starts_with(' ')))
    })
}

fn hold_back_major_jump(
    best: Option<usize>,
    best_store: Option<usize>,
    current: &str,
    current_norm: &str,
    catalog: &[App],
    catalog_norm: &[String],
) -> Option<usize> {
    let b = best?;
    if !community_source(&catalog[b]) {
        return best;
    }
    let claimed = catalog[b].version.as_deref().unwrap_or("");
    let (Some(installed_major), Some(claimed_major)) = (major_of(current), major_of(claimed))
    else {
        return best;
    };
    if claimed_major <= installed_major {
        return best;
    }
    if let Some(store) = best_store {
        let store_version = catalog[store].version.as_deref().unwrap_or("");
        if major_of(store_version) == Some(installed_major) {
            return Some(store);
        }
    }
    // No first-party row at the installed major. If the vendor's shelf has
    // this product at all — even as a Canary sibling — hold the mirror back.
    if first_party_covers(current_norm, catalog, catalog_norm) {
        net::log(&format!(
            "UPDATE hold name={} community={} vendor has no stable {}",
            catalog[b].name, claimed, installed_major
        ));
        return None;
    }
    best
}

/// Pure function so the matching rules can be exercised without network or
/// registry access.
///
/// Two directions of ambiguity are resolved here, and both used to produce a
/// wrong list:
///
/// * one catalog row can match several uninstall keys (`Git` next to a stale
///   `GitHub 1.0` entry, `Google Chrome` next to `Google Chrome Canary`) — the
///   highest local version wins, otherwise the leftover key reports the app as
///   forever outdated;
/// * one local app can match several catalog rows (`微信` and `微信电脑版`, a
///   Tencent 3.9 entry next to a Lenovo 4.2.1.9) — only the newest catalog row
///   is kept, otherwise the same product shows up twice.
///
/// A third ambiguity is *channel*, not version: see [`hold_back_major_jump`].
pub fn match_updates(catalog: &[App], local: &[Installed]) -> Vec<UpdateItem> {
    // Normalizing both names on every comparison would allocate ~255k short
    // strings for 150 installed apps × 850 catalog rows on the UI thread each
    // time the update list is rebuilt. Normalize once per row instead.
    let local_norm: Vec<String> = local
        .iter()
        .map(|l| installed::normalize(&l.name))
        .collect();
    let catalog_norm: Vec<String> = catalog
        .iter()
        .map(|a| installed::normalize(&a.name))
        .collect();

    // Best catalog row for each local app: the highest match rank first (an
    // exact normalised name beats a loose suffix/prefix match, so Notepad++
    // is never compared with Notepad-- or Notepad3), then the highest version.
    let mut best_for_local: Vec<Option<usize>> = vec![None; local.len()];
    for (li, l) in local.iter().enumerate() {
        if l.version.trim().is_empty() {
            continue;
        }
        let mut best: Option<(usize, u8)> = None;
        let mut best_store: Option<(usize, u8)> = None;
        for (ci, a) in catalog.iter().enumerate() {
            let Some(v) = a.version.as_deref() else {
                continue;
            };
            if v.trim().is_empty()
                || !installed::matches_normalized(&catalog_norm[ci], &local_norm[li])
            {
                continue;
            }
            let rank = if catalog_norm[ci] == local_norm[li] {
                2u8
            } else {
                1u8
            };
            let better = match best {
                None => true,
                Some((_, br)) if br != rank => rank > br,
                Some((b, _)) => match catalog[b].version.as_deref() {
                    Some(old) => installed::is_newer(v, old),
                    None => true,
                },
            };
            if better {
                best = Some((ci, rank));
            }
            if !community_source(a) {
                let store_better = match best_store {
                    None => true,
                    Some((_, br)) if br != rank => rank > br,
                    Some((b, _)) => match catalog[b].version.as_deref() {
                        Some(old) => installed::is_newer(v, old),
                        None => true,
                    },
                };
                if store_better {
                    best_store = Some((ci, rank));
                }
            }
        }
        best_for_local[li] = hold_back_major_jump(
            best.map(|(b, _)| b),
            best_store.map(|(b, _)| b),
            &l.version,
            &local_norm[li],
            catalog,
            &catalog_norm,
        );
    }

    // Group by catalog row, keeping the newest local version seen for it.
    struct Group<'a> {
        row: usize,
        current: &'a str,
    }
    let mut groups: Vec<Group> = Vec::new();
    for (li, picked) in best_for_local.iter().enumerate() {
        let Some(ci) = *picked else { continue };
        let version = local[li].version.trim();
        match groups.iter_mut().find(|g| g.row == ci) {
            Some(g) => {
                if installed::is_newer(version, g.current) {
                    g.current = version;
                }
            }
            None => groups.push(Group {
                row: ci,
                current: version,
            }),
        }
    }

    let mut out = Vec::new();
    for g in groups {
        let a = &catalog[g.row];
        let Some(latest) = a.version.clone() else {
            continue;
        };
        if !installed::is_newer(&latest, g.current) {
            continue;
        }
        out.push(UpdateItem {
            soft_id: a.id.clone(),
            name: a.name.clone(),
            current: g.current.to_string(),
            latest,
            size: a.size.clone(),
            logo: a.logo_url().map(str::to_string),
            url: a.download_url(),
            hash: a.hash.clone(),
        });
    }
    out.sort_by(|x, y| x.name.cmp(&y.name));
    out
}

/// Restore one ignored update. Pure so the "restore" path is unit-testable
/// without a window; the caller re-scans afterwards to bring the row back.
pub fn unignore(
    ignored: &mut Vec<String>,
    items: &mut Vec<UpdateItem>,
    index: usize,
) -> Option<UpdateItem> {
    if index >= ignored.len() {
        return None;
    }
    let id = ignored.remove(index);
    let entry = items
        .iter()
        .position(|x| x.soft_id == id)
        .map(|p| items.remove(p))
        .unwrap_or(UpdateItem {
            soft_id: id.clone(),
            name: format!("应用 {}", id),
            current: String::new(),
            latest: String::new(),
            size: None,
            logo: None,
            url: String::new(),
            hash: None,
        });
    Some(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::installed::Installed;

    #[test]
    fn only_a_recent_snapshot_counts_as_fresh() {
        let t = 1_800_000_000;
        assert!(snapshot_is_fresh(t - 60, t), "1 分钟前的快照可复用");
        assert!(snapshot_is_fresh(t - 29 * 60, t), "29 分钟内的快照可复用");
        assert!(
            !snapshot_is_fresh(t - 31 * 60, t),
            "超过 30 分钟必须重新拉目录"
        );
        assert!(!snapshot_is_fresh(0, t), "没有时间戳的快照不可信");
        assert!(!snapshot_is_fresh(t + 400, t), "来自未来的时间戳不可信");
    }

    fn app(name: &str, ver: &str, id: &str) -> App {
        App {
            id: id.into(),
            name: name.into(),
            version: Some(ver.into()),
            ..Default::default()
        }
    }

    fn installed(name: &str, ver: &str) -> Installed {
        Installed {
            name: name.into(),
            version: ver.into(),
            ..Default::default()
        }
    }

    #[test]
    fn detects_only_newer_versions() {
        let catalog = vec![
            app("微信 Windows 版", "3.9.10", "1"),
            app("Chrome", "120.0", "2"),
        ];
        let local = vec![
            installed("微信", "3.9.8"),
            installed("Chrome", "120.0"),
            installed("商店里没有的软件", "1.0"),
        ];
        let out = match_updates(&catalog, &local);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].soft_id, "1");
        assert_eq!(out[0].current, "3.9.8");
        assert_eq!(out[0].latest, "3.9.10");
    }

    #[test]
    fn skips_apps_without_a_version() {
        let catalog = vec![app("微信", "", "1")];
        let local = vec![installed("微信", "1.0")];
        assert!(match_updates(&catalog, &local).is_empty());
    }

    #[test]
    fn picks_the_newest_catalog_entry() {
        let catalog = vec![app("QQ", "9.9.35", "old"), app("QQ", "9.9.37", "new")];
        let local = vec![installed("QQ", "9.9.30")];
        let out = match_updates(&catalog, &local);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].soft_id, "new");
        assert_eq!(out[0].latest, "9.9.37");
    }

    /// The reported case: Chocolatey claimed Chrome 159 while the first-party
    /// feeds shipped 158 and Chrome itself reported 158 as the latest.
    #[test]
    fn community_major_jump_is_held_back_by_a_same_major_store_row() {
        let mut store = app("谷歌浏览器 稳定版（64位）", "158.0.8127.89", "lenovo");
        store.source = Some("联想".into());
        let mut choco = app("Google Chrome", "159.0.8154.59", "choco");
        choco.source = Some("Chocolatey".into());
        let catalog = vec![store, choco];
        let local = vec![installed("Google Chrome", "158.0.8127.108")];
        assert!(
            match_updates(&catalog, &local).is_empty(),
            "a whole-major jump from a volunteer mirror is not an update"
        );
    }

    /// Patch-level claims from a community feed still count.
    #[test]
    fn community_patch_update_survives_the_hold_back() {
        let mut store = app("谷歌浏览器 稳定版", "158.0.7000.10", "lenovo");
        store.source = Some("联想".into());
        let mut choco = app("Google Chrome", "158.0.8127.59", "choco");
        choco.source = Some("Chocolatey".into());
        let catalog = vec![store, choco];
        let local = vec![installed("Google Chrome", "158.0.8000.20")];
        let out = match_updates(&catalog, &local);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].latest, "158.0.8127.59");
    }

    /// With no first-party row at all, the community feed is all we have.
    #[test]
    fn community_only_apps_keep_their_updates() {
        let mut choco = app("7-Zip", "25.01", "choco");
        choco.source = Some("Chocolatey".into());
        let catalog = vec![choco];
        let local = vec![installed("7-Zip", "24.09")];
        let out = match_updates(&catalog, &local);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].latest, "25.01");
    }

    /// The reported case: Lenovo carries only Chrome Canary, so there is no
    /// stable store row at the installed major to hold Chocolatey's 159 back.
    #[test]
    fn community_major_jump_is_held_back_by_a_sibling_store_row() {
        let mut canary = app("Google Chrome Canary", "161.0.8199.2", "lenovo");
        canary.source = Some("联想".into());
        let mut choco = app("Google Chrome", "159.0.8154.59", "choco");
        choco.source = Some("Chocolatey".into());
        let catalog = vec![canary, choco];
        let local = vec![installed("Google Chrome", "158.0.8127.108")];
        let out = match_updates(&catalog, &local);
        assert!(out.is_empty(), "offered: {out:?}");
    }

    /// When the first-party feeds have moved to the new major, it is a real
    /// release and the jump must go through.
    #[test]
    fn real_major_release_passes_the_guard() {
        let mut store = app("谷歌浏览器 稳定版", "159.0.8154.59", "lenovo");
        store.source = Some("联想".into());
        let mut choco = app("Google Chrome", "159.0.8154.59", "choco");
        choco.source = Some("Chocolatey".into());
        let catalog = vec![store, choco];
        let local = vec![installed("Google Chrome", "158.0.8127.108")];
        let out = match_updates(&catalog, &local);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].latest, "159.0.8154.59");
    }

    /// Reproduces the report on the machine it came from: the cached catalog,
    /// the Chocolatey listing that carried 159, and the real registry.
    #[test]
    #[ignore = "reads this machine's caches and registry"]
    fn real_caches_do_not_offer_a_mirror_only_chrome() {
        let Some(cache) = crate::catcache::load() else {
            return;
        };
        let Ok(base) = std::env::var("LOCALAPPDATA") else {
            return;
        };
        #[derive(serde::Deserialize)]
        struct ChocoCache {
            #[serde(default)]
            apps: Vec<App>,
        }
        let Ok(text) = std::fs::read_to_string(PathBuf::from(base).join("AllStore/choco.json"))
        else {
            return;
        };
        let Ok(choco) = serde_json::from_str::<ChocoCache>(&text) else {
            return;
        };
        let mut catalog = cache.apps;
        catalog.extend(choco.apps);
        assert!(
            catalog
                .iter()
                .any(|a| a.name == "Google Chrome" && a.source.as_deref() == Some("Chocolatey")),
            "the Chocolatey row has to be present for this test to mean anything"
        );
        let local = crate::installed::scan();
        let out = match_updates(&catalog, &local);
        let chrome: Vec<&UpdateItem> = out
            .iter()
            .filter(|i| i.name.to_lowercase().contains("chrome"))
            .collect();
        assert!(chrome.is_empty(), "offered: {chrome:?}");
    }

    #[test]
    fn rescan_drops_an_app_once_the_installed_version_catches_up() {
        let catalog = vec![app("微信", "3.9.10", "1"), app("QQ", "9.9.37", "2")];
        let before = vec![installed("微信", "3.9.8"), installed("QQ", "9.9.30")];
        assert_eq!(rescan_with(&catalog, &before, &[]).len(), 2);

        // The user ran the installer: only the registry version changed.
        let after = vec![installed("微信", "3.9.10"), installed("QQ", "9.9.30")];
        let items = rescan_with(&catalog, &after, &[]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].soft_id, "2");

        let ignored = vec!["2".to_string()];
        assert!(rescan_with(&catalog, &after, &ignored).is_empty());
    }

    #[test]
    fn an_app_installed_later_joins_the_next_local_match() {
        // The cached catalog is reused for hours; what changes between two
        // rescans is the machine. A freshly installed app with an older build
        // than the catalog offers has to appear, and an up-to-date one must
        // not.
        let catalog = vec![
            app("OBS Studio", "33.0.3", "obs"),
            app("Kimi", "3.3.0", "kimi"),
            app("Nmap", "7.991", "nmap"),
        ];
        let before = vec![
            installed("OBS Studio", "33.0.3"),
            installed("Nmap", "7.991"),
        ];
        assert!(match_updates(&catalog, &before).is_empty());

        let after = vec![
            installed("OBS Studio", "33.0.3"),
            installed("Nmap", "7.991"),
            installed("Kimi", "3.2.24"),
        ];
        let out = match_updates(&catalog, &after);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].soft_id, "kimi");
        assert_eq!(out[0].current, "3.2.24");
    }

    #[test]
    fn an_empty_catalog_never_produces_rows() {
        // Without a catalog the local match has nothing to compare against;
        // the caller drops the cached list rather than keeping it as truth.
        let local = vec![installed("微信", "4.2.0.53")];
        assert!(rescan_with(&[], &local, &[]).is_empty());
    }

    #[test]
    fn stale_duplicate_keys_do_not_report_an_update() {
        // The machine has Git 2.56.1 plus a leftover "GitHub 1.0" key that
        // used to match "Git" and kept it in the list forever.
        let catalog = vec![app("Git", "2.56.1", "git")];
        let local = vec![installed("Git", "2.56.1"), installed("GitHub", "1.0")];
        assert!(match_updates(&catalog, &local).is_empty());
    }

    #[test]
    fn one_local_app_uses_the_newest_catalog_row() {
        // Tencent still lists 微信 3.9 while Lenovo lists 微信电脑版 4.2.1.9;
        // an installed 4.2.0.13 must be compared against the newest row only.
        let catalog = vec![
            app("微信", "3.9", "tencent"),
            app("微信电脑版", "4.2.1.9", "lenovo"),
        ];
        let local = vec![installed("微信", "4.2.0.13")];
        let out = match_updates(&catalog, &local);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].soft_id, "lenovo");
        assert_eq!(out[0].latest, "4.2.1.9");
    }

    #[test]
    fn deeper_lenovo_categories_cover_the_three_reported_updates() {
        // These rows sit under 办公教育 / 编程软件, past the six categories
        // the old Lenovo fetch stopped at. Names are the real DisplayName
        // values from this machine, including winget's "版本" marker.
        let catalog = vec![
            app("PDFgear", "3.0.2", "L106619"),
            app("Notepad--", "3.9.3", "L116867"),
            app("微信开发者工具", "2.02.2611301", "L100672"),
        ];
        let local = vec![
            installed("PDFgear 3.0.1", "3.0.1"),
            installed("Notepad-- 版本 3.9.1", "3.9.1"),
            installed("微信开发者工具 2.02.2609250", "2.02.2609250"),
        ];
        let out = match_updates(&catalog, &local);
        assert_eq!(out.len(), 3);
        for (name, latest) in [
            ("PDFgear", "3.0.2"),
            ("Notepad--", "3.9.3"),
            ("微信开发者工具", "2.02.2611301"),
        ] {
            assert_eq!(
                out.iter()
                    .find(|i| i.name == name)
                    .map(|i| i.latest.as_str()),
                Some(latest)
            );
        }
    }

    #[test]
    fn plus_plus_and_minus_minus_are_different_products() {
        // Three notepad products coexist in the catalogue; the installed
        // Notepad++ 8.9.9.1 and Notepad-- 3.9.3 must each be compared only
        // with their own row, never reported as an endless Notepad++ update.
        let catalog = vec![
            app("Notepad3", "RELEASE_7.26.602.1", "gh3"),
            app("Notepad--", "3.9.3", "L116867"),
            app("Notepad++", "8.9.9.1", "ghpp"),
        ];
        let local = vec![
            installed("Notepad++ (64-bit x64)", "8.9.9.1"),
            installed("Notepad-- 版本 3.9.3", "3.9.3"),
        ];
        assert!(match_updates(&catalog, &local).is_empty());

        // Only Notepad-- is installed: its older build updates Notepad--, not
        // the Notepad++ row.
        let local = vec![installed("Notepad-- 版本 3.9.1", "3.9.1")];
        let out = match_updates(&catalog, &local);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].soft_id, "L116867");
        assert_eq!(out[0].name, "Notepad--");
        assert_eq!(out[0].latest, "3.9.3");

        // An old Notepad++ points at its own row.
        let local = vec![installed("Notepad++ (x64)", "8.9.9.0")];
        let out = match_updates(&catalog, &local);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].soft_id, "ghpp");
        assert_eq!(out[0].latest, "8.9.9.1");
    }

    #[test]
    fn unignore_removes_the_id_and_its_display_row() {
        let mut ignored = vec!["1".to_string(), "2".to_string()];
        let mut items = vec![
            UpdateItem {
                soft_id: "1".into(),
                name: "微信".into(),
                current: "3.9.8".into(),
                latest: "3.9.10".into(),
                size: None,
                logo: None,
                url: String::new(),
                hash: None,
            },
            UpdateItem {
                soft_id: "2".into(),
                name: "QQ".into(),
                current: "9.9.30".into(),
                latest: "9.9.37".into(),
                size: None,
                logo: None,
                url: String::new(),
                hash: None,
            },
        ];
        let restored = unignore(&mut ignored, &mut items, 1).unwrap();
        assert_eq!(restored.name, "QQ");
        assert_eq!(ignored, vec!["1".to_string()]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].soft_id, "1");
        assert!(unignore(&mut ignored, &mut items, 9).is_none());
        // A legacy cache may have an id without a display row.
        let legacy = unignore(&mut ignored, &mut items, 0).unwrap();
        assert_eq!(legacy.soft_id, "1");
        assert!(ignored.is_empty());
    }

    #[test]
    fn old_cache_without_ignored_items_still_loads() {
        let json = r#"{"checked_at":123,"items":[],"ignored":["7"],"catalog":[]}"#;
        let c: Cache = serde_json::from_str(json).unwrap();
        assert_eq!(c.checked_at, 123);
        assert_eq!(c.ignored, vec!["7".to_string()]);
        assert!(c.ignored_items.is_empty());
        assert!(c.catalog.is_empty());
    }

    /// Diagnostic against the real registry and the cached catalog.
    #[test]
    #[ignore = "reads the local registry and the cached catalog"]
    fn diag_local_cache() {
        let cache = load_cache();
        let local = installed::scan();
        let items = match_updates(&cache.catalog, &local);
        println!(
            "{} updates from {} catalog rows, {} local keys",
            items.len(),
            cache.catalog.len(),
            local.len()
        );
        for i in &items {
            println!("  {} : {} -> {}", i.name, i.current, i.latest);
        }
    }

    /// Diagnostic for the real update check. Run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "requires live network"]
    fn live_catalog_matches_local_inventory() {
        let token = net::register().expect("token registration");
        let mut progress = |_, _| {};
        let result = check(&token, &mut progress).expect("update check");
        println!("matched {} updatable apps", result.items.len());
        for u in result.items.iter().take(12) {
            println!("  {} : {} -> {}", u.name, u.current, u.latest);
        }
    }
}
