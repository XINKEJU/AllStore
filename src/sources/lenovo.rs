//! Lenovo store catalog source.
use std::thread;
use std::time::Duration;

use crate::installed::{self, Installed};
use crate::model::App;
use crate::net;
use crate::source::LENOVO;

/// The category endpoint answers at most ~300 rows per request even when a
/// larger `limit` is sent, while most categories hold 200–300 apps and the
/// merged "全部" shelf holds ~969. Walking `skip` until `count` (or a short
/// page) is what keeps Lenovo's catalog from silently losing three quarters
/// of its apps — and with them the update rows for everything past rank 60.
const PAGE: u32 = 300;
const MAX_PAGES: usize = 12;

fn fetch_class(token: &str, code: &str, id: &str) -> Result<Vec<App>, String> {
    let mut out = Vec::new();
    let mut skip = 0u32;
    for _ in 0..MAX_PAGES {
        let (rows, count) = net::class_apps_page(token, code, id, PAGE, skip)?;
        let n = rows.len() as u32;
        out.extend(rows);
        skip += n;
        if n == 0 || n < PAGE || (count > 0 && skip >= count) {
            break;
        }
    }
    Ok(out)
}

pub fn fetch(token: &str) -> Result<Vec<App>, String> {
    let groups = net::classes(token)?;
    // Walk both groups (软件 and 游戏): some utility apps such as UU远程 are
    // filed under 游戏/平台工具, not under any 软件 category. "-1" is a
    // curated ranking subset of the categories, so skip it to avoid duplicate
    // rows and extra requests.
    let mut targets: Vec<(String, String)> = Vec::new();
    for g in &groups {
        for c in &g.list {
            if c.id.is_empty() || c.id == "-1" {
                continue;
            }
            targets.push((g.code.clone(), c.id.clone()));
        }
    }
    let mut out = Vec::new();
    let mut failures = 0usize;
    for batch in targets.chunks(4) {
        let results: Vec<Result<Vec<App>, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .map(|(code, id)| scope.spawn(move || fetch_class(token, code, id)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or(Err("分类请求异常".into())))
                .collect()
        });
        for r in results {
            match r {
                Ok(list) => out.extend(list),
                Err(_) => failures += 1,
            }
        }
    }
    if (out.is_empty() && failures > 0) || (failures == targets.len() && !targets.is_empty()) {
        return Err("目录接口无响应".into());
    }
    for a in &mut out {
        a.source = Some(LENOVO.into());
    }
    Ok(out)
}

/// Number of unmatched installed names to look up in one full check.
/// The search API rate-limits aggressive callers, and the result is cached
/// with the update snapshot, so a bounded serial walk keeps checks snappy.
const MAX_LOOKUPS: usize = 24;

/// A few Lenovo apps (e.g. `UU远程` / `L117525`) are listed in search but
/// absent from every category shelf. For installed apps that no catalog row
/// covers, look them up by name so the update comparison is not blind to them.
///
/// This is the only place where the local inventory leaves the machine: the
/// display name of an *uncovered* installed app is sent to Lenovo's public
/// search endpoint. No paths, registry keys, versions or device identifiers
/// are included.
pub fn supplement(token: &str, catalog: &[App], local: &[Installed]) -> Vec<App> {
    let mut out = Vec::new();
    for name in uncovered_names(catalog, local) {
        let rows = match net::search(token, &name) {
            Ok(rows) => rows,
            Err(e) => {
                net::log(&format!("SUPPLEMENT stop err={}", e));
                break;
            }
        };
        let target = installed::normalize(&name);
        let mut hits = 0usize;
        for mut a in rows {
            if a.id.is_empty()
                || a.version.as_deref().is_none_or(|v| v.trim().is_empty())
                || !installed::matches_normalized(&installed::normalize(&a.name), &target)
            {
                continue;
            }
            net::log(&format!("SUPPLEMENT hit id={}", a.id));
            a.source = Some(LENOVO.into());
            out.push(a);
            hits += 1;
        }
        if hits > 0 {
            net::log(&format!("SUPPLEMENT added={}", hits));
        }
        thread::sleep(Duration::from_millis(80));
    }
    if !out.is_empty() {
        net::log(&format!("SUPPLEMENT total={}", out.len()));
    }
    out
}

/// Names of installed apps that no catalog row with a version can match.
/// Pure so the coverage check is testable without network or registry access.
pub fn uncovered_names(catalog: &[App], local: &[Installed]) -> Vec<String> {
    let catalog_norm: Vec<String> = catalog
        .iter()
        .map(|a| installed::normalize(&a.name))
        .collect();
    let mut names: Vec<String> = Vec::new();
    for item in local {
        let name = item.name.trim();
        if name.is_empty() || item.version.trim().is_empty() {
            continue;
        }
        let norm = installed::normalize(name);
        let covered = catalog.iter().zip(&catalog_norm).any(|(a, n)| {
            a.version.as_deref().is_some_and(|v| !v.trim().is_empty())
                && installed::matches_normalized(n, &norm)
        });
        if !covered && !names.iter().any(|x| x.eq_ignore_ascii_case(name)) {
            names.push(name.to_string());
        }
    }
    // Short names first: they are more likely to be concise product names
    // than long Windows component / runtime entries.
    names.sort_by(|a, b| {
        a.chars()
            .count()
            .cmp(&b.chars().count())
            .then_with(|| a.cmp(b))
    });
    names.truncate(MAX_LOOKUPS);
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, version: Option<&str>) -> App {
        App {
            id: "L1".into(),
            name: name.into(),
            version: version.map(str::to_string),
            ..App::default()
        }
    }

    fn local(name: &str) -> Installed {
        Installed {
            name: name.into(),
            version: "1.0".into(),
            icon: None,
            location: None,
            publisher: None,
            uninstall: None,
        }
    }

    #[test]
    fn only_uncovered_installed_names_are_looked_up() {
        let catalog = vec![
            app("UU加速器", Some("6.26.2.100")),
            app("ima", Some("2.7.1.5550")),
            app("7-Zip", None),
        ];
        let local = vec![
            local("UU远程"),
            local("ima"),
            local("7-Zip"),
            local("UU远程"),
        ];
        assert_eq!(uncovered_names(&catalog, &local), vec!["UU远程", "7-Zip"]);
    }
}
