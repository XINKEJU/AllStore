//! GitHub releases / open-source catalog source and lazy-link resolution.
use crate::model::App;
use crate::net;
use crate::sources::custom::hash;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const GITHUB: &str = "GitHub";

/// One line of the built-in open-source catalogue.
///
/// The list lives in `assets/github.json` and is compiled into the binary, so
/// the shelf paints instantly and costs zero requests. Every repo in it was
/// checked to publish a `.exe`/`.msi` in its latest release; the *link* is not
/// stored because GitHub's asset URLs carry a version — it is resolved the
/// first time somebody downloads, then cached for a day.
#[derive(Debug, Deserialize)]
pub(crate) struct GhSeed {
    pub(crate) repo: String,
    pub(crate) name: String,
    pub(crate) cat: String,
    pub(crate) desc: String,
    /// Release tag recorded when the shelf was curated. Without it a
    /// GitHub row can never take part in update matching.
    #[serde(default)]
    pub(crate) version: Option<String>,
}

pub(crate) const GH_SEEDS: &str = include_str!("../../assets/github.json");

pub fn fetch() -> Result<Vec<App>, String> {
    let seeds: Vec<GhSeed> =
        serde_json::from_str(GH_SEEDS).map_err(|e| format!("内置开源清单损坏：{}", e))?;
    let cache = GhCache::load();
    let mut out = Vec::with_capacity(seeds.len());
    for s in seeds {
        let owner = s.repo.split('/').next().unwrap_or("").to_string();
        out.push(App {
            id: format!("G{:016x}", hash(&s.repo)),
            name: s.name,
            // The curated seed already carries a release tag. Prefer a
            // freshly resolved one from the download cache, then fall back
            // to the seed so every GitHub row can take part in matching.
            version: gh_cached_version(&cache, &s.repo)
                .or_else(|| s.version.as_deref().and_then(version_from_tag)),
            // The organisation avatar is the closest thing GitHub has to a
            // project logo. Ask the avatar CDN directly: `github.com/<owner>.png`
            // is a 302 pointer to this same host, and on networks where the
            // main github.com site is slow or blocked that redirect never
            // resolves, which left every GitHub card on the letter tile.
            logo: if owner.is_empty() {
                None
            } else {
                Some(format!(
                    "https://avatars.githubusercontent.com/{}?size=256",
                    owner
                ))
            },
            desc: Some(s.desc),
            category: Some(s.cat),
            dl_a: Some(format!("gh:{}", s.repo)),
            source: Some(GITHUB.into()),
            ..Default::default()
        });
    }
    if out.is_empty() {
        return Err("内置清单为空".into());
    }
    if let Some(row) = vscode_row() {
        out.push(row);
    }
    Ok(out)
}

/// Visual Studio Code ships its installers on the official update CDN: every
/// GitHub release since 1.146 has zero assets, so the generic release
/// resolver finds nothing. One request yields the latest version, and a
/// stable `latest` URL redirects to the current per-user setup — the scope
/// that needs no admin prompt and cannot clash with a machine install.
const VSCODE_RELEASES: &str = "https://update.code.visualstudio.com/api/releases/stable";
pub(crate) const VSCODE_USER_SETUP: &str =
    "https://update.code.visualstudio.com/latest/win32-x64-user/stable";

/// Latest stable version out of the releases API payload (`["1.149.1", …]`).
/// Pure so the selection rule is testable without a network.
pub fn latest_stable_version(payload: &serde_json::Value) -> Option<String> {
    payload
        .as_array()?
        .first()?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// One live row for VS Code. The name keeps "Microsoft … User" so it both
/// matches the per-user uninstall key ("Microsoft Visual Studio Code (User)")
/// and dedups away from Lenovo's "Visual Studio Code User" row, whose public
/// catalogue version often trails a release by a day. A failing version API
/// must not sink the whole GitHub shelf, so the row is optional.
pub fn vscode_row() -> Option<App> {
    let payload = match net::fetch_json(VSCODE_RELEASES) {
        Ok(p) => p,
        Err(e) => {
            net::log(&format!("VSCODE FAIL {e}"));
            return None;
        }
    };
    let latest = latest_stable_version(&payload)?;
    net::log(&format!("VSCODE latest={latest}"));
    Some(App {
        id: format!("V{:016x}", hash("microsoft/vscode")),
        name: "Microsoft Visual Studio Code User".into(),
        version: Some(latest),
        logo: Some("https://avatars.githubusercontent.com/microsoft?size=256".into()),
        desc: Some("微软官方开源代码编辑器（用户版安装包，官方更新通道）".into()),
        category: Some("编程软件".into()),
        dl_a: Some(VSCODE_USER_SETUP.into()),
        source: Some(GITHUB.into()),
        ..Default::default()
    })
}

/// File-name fragments that disqualify an asset: signatures, checksums,
/// sources, other architectures and packages that cannot be double-clicked.
const ASSET_BLOCK: [&str; 22] = [
    ".sig",
    ".sha",
    ".asc",
    "checksums",
    "arm64",
    "arm-64",
    "arm_64",
    "aarch64",
    "armv7",
    "win-arm",
    "windows-arm",
    "symbols",
    "debug",
    ".pdb",
    ".nupkg",
    ".zip",
    ".7z",
    ".msix",
    ".txt",
    ".json",
    ".blockmap",
    "source",
];

const ASSET_64: [&str; 7] = [
    "x64", "amd64", "win64", "x86_64", "x86-64", "64-bit", "64bit",
];
const ASSET_32: [&str; 8] = [
    "win32", "i386", "i686", "ia32", "32bit", "32-bit", "x86.exe", "x86.msi",
];
const ASSET_INSTALL: [&str; 3] = ["setup", "installer", "install"];
const ASSET_MEH: [&str; 4] = ["portable", "-cli", "_cli", "patch"];

/// Pick the one asset a user would double-click out of a release's file list.
///
/// Pure so it can be unit-tested without a network: the same rule decides what
/// the download resolves to and what the verifier would have chosen.
pub(crate) fn pick_windows_asset<'a>(names: &[&'a str], app: &str) -> Option<&'a str> {
    let key: String = app
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let mut best: Option<(&'a str, f32)> = None;
    for name in names {
        let low = name.to_ascii_lowercase();
        if !(low.ends_with(".exe") || low.ends_with(".msi")) {
            continue;
        }
        if ASSET_BLOCK.iter().any(|b| low.contains(b)) || is_delta_patch(&low) {
            continue;
        }
        let mut s = 0.0f32;
        if ASSET_64.iter().any(|g| low.contains(g)) {
            s += 4.0;
        }
        if ASSET_32.iter().any(|b| low.contains(b)) {
            s -= 5.0;
        }
        if ASSET_INSTALL.iter().any(|g| low.contains(g)) {
            s += 3.0;
        }
        // When a release ships both install scopes (VS Code does: UserSetup
        // and Setup), prefer the per-user one — no admin prompt, and it never
        // spawns a second machine-wide copy next to an existing user install.
        if low.contains("usersetup") {
            s += 1.5;
        }
        if low.ends_with(".msi") {
            s += 1.0;
        }
        let flat: String = low.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        if !key.is_empty() && flat.contains(&key) {
            s += 3.0;
        }
        if ASSET_MEH.iter().any(|b| low.contains(b)) {
            s -= 3.0;
        }
        // Shorter names are usually the canonical build.
        s -= low.len() as f32 / 200.0;
        if best.is_none_or(|(_, bs)| s > bs) {
            best = Some((name, s));
        }
    }
    best.map(|(n, _)| n)
}

/// `1061to1064.exe` is an in-place updater, not an installer.
fn is_delta_patch(low: &str) -> bool {
    let b = low.as_bytes();
    b.windows(3)
        .any(|w| w[0].is_ascii_digit() && w[1].eq_ignore_ascii_case(&b't') && w[2].is_ascii_digit())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhResolved {
    url: String,
    #[serde(default)]
    tag: String,
    ts: u64,
}

/// Repo → installer URL, so a second click on the same card costs nothing.
#[derive(Debug, Default, Serialize, Deserialize)]
struct GhCache {
    #[serde(default)]
    items: std::collections::HashMap<String, GhResolved>,
}

const GH_TTL: u64 = 24 * 3600;

fn gh_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("github.json"))
}

impl GhCache {
    fn load() -> Self {
        if crate::db::ready() {
            return Self {
                items: crate::db::gh_all()
                    .into_iter()
                    .map(|(repo, (url, tag, ts))| (repo, GhResolved { url, tag, ts }))
                    .collect(),
            };
        }
        let Some(p) = gh_path() else {
            return Self::default();
        };
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    fn save(&self) {
        if crate::db::ready() {
            let rows: Vec<(String, String, String, u64)> = self
                .items
                .iter()
                .map(|(repo, e)| (repo.clone(), e.url.clone(), e.tag.clone(), e.ts))
                .collect();
            let _ = crate::db::save_gh(&rows);
            return;
        }
        let Some(p) = gh_path() else { return };
        if let Ok(s) = serde_json::to_string(self) {
            let _ = crate::persist::atomic_write(&p, &s);
        }
    }
}

/// Release tags are written as `v1.19.0`; the comparator strips that marker
/// itself, but normalising here keeps catalog rows consistent across sources.
pub(crate) fn version_from_tag(tag: &str) -> Option<String> {
    let t = tag.trim();
    let t = t.strip_prefix(['v', 'V']).unwrap_or(t).trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// A resolved installer's tag is fresher than the compiled-in seed. Expired
/// entries are ignored so a long-since-replaced resolution cannot pin a row
/// to an old build.
fn gh_cached_version(cache: &GhCache, repo: &str) -> Option<String> {
    let entry = cache.items.get(repo)?;
    if crate::source::now_secs().saturating_sub(entry.ts) >= GH_TTL {
        return None;
    }
    version_from_tag(&entry.tag)
}

pub fn gh_headers() -> [(&'static str, String); 2] {
    [
        ("User-Agent", "AllStore".into()),
        ("Accept", "application/vnd.github+json".into()),
    ]
}

/// Turn `gh:owner/repo` into today's installer.
///
/// Two roads to the same answer: the REST API resolves in one round trip but
/// the anonymous quota is 60/h, while the release page's asset fragment needs
/// two requests and has no quota. API first, page as the fallback — and the
/// answer is cached for a day either way.
///
/// Returns the URL plus the SHA-256 the GitHub release API publishes for that
/// asset (`digest`), so a freshly resolved download is verified rather than
/// merely trusted. A cached resolution only carries its URL (the cache has no
/// digest column, and re-querying the API on every click would burn the
/// anonymous hourly quota).
pub fn resolve_github_asset(spec: &str) -> Result<(String, Option<String>), String> {
    let repo = spec.strip_prefix("gh:").unwrap_or(spec).trim();
    if !repo.contains('/') {
        return Err(format!("无法识别的开源地址：{}", spec));
    }
    let mut cache = GhCache::load();
    if let Some(e) = cache.items.get(repo)
        && crate::source::now_secs().saturating_sub(e.ts) < GH_TTL
        && !e.url.is_empty()
    {
        return Ok((e.url.clone(), None));
    }
    let (url, tag, hash) = gh_latest_asset(repo).map_err(|e| {
        net::log(&format!("GH {} FAIL {}", repo, e));
        e
    })?;
    cache.items.insert(
        repo.to_string(),
        GhResolved {
            url: url.clone(),
            tag,
            ts: crate::source::now_secs(),
        },
    );
    cache.save();
    net::log(&format!("GH {} -> {} digest={}", repo, url, hash.is_some()));
    Ok((url, hash))
}

fn gh_latest_asset(repo: &str) -> Result<(String, String, Option<String>), String> {
    if let Ok(v) = net::get_json_with(
        &format!("https://api.github.com/repos/{}/releases/latest", repo),
        &gh_headers(),
    ) {
        return pick_release_asset(&v, repo);
    }
    gh_scrape(repo).map(|(url, tag)| (url, tag, None))
}

/// Pick the Windows installer out of a GitHub `releases/latest` document.
/// The asset's own `digest` is paired with the URL it belongs to (GitHub
/// publishes `sha256:<hex>`); a malformed or missing digest is ignored rather
/// than failing the download, which then falls back to signature checks.
fn pick_release_asset(
    v: &serde_json::Value,
    repo: &str,
) -> Result<(String, String, Option<String>), String> {
    let tag = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let assets: Vec<(String, String, Option<String>)> = v
        .get("assets")
        .and_then(|a| a.as_array())
        .into_iter()
        .flatten()
        .filter_map(|a| {
            Some((
                a.get("name")?.as_str()?.to_string(),
                a.get("browser_download_url")?.as_str()?.to_string(),
                a.get("digest")
                    .and_then(|d| d.as_str())
                    .and_then(crate::hash::normalize),
            ))
        })
        .collect();
    let names: Vec<&str> = assets.iter().map(|(n, _, _)| n.as_str()).collect();
    let leaf = repo.rsplit('/').next().unwrap_or(repo);
    match pick_windows_asset(&names, leaf) {
        Some(pick) => {
            let (_, url, hash) = assets
                .iter()
                .find(|(n, _, _)| n == pick)
                .ok_or("资产列表不一致")?;
            Ok((url.clone(), tag, hash.clone()))
        }
        None if assets.is_empty() => Err("该版本没有任何附件".into()),
        None => Err("最新版本没有 Windows 安装包".into()),
    }
}

/// Fallback: the release page redirects to `/releases/tag/<tag>`, and the
/// asset list lives in the `releases/expanded_assets/<tag>` fragment.
pub(crate) fn gh_scrape(repo: &str) -> Result<(String, String), String> {
    let hdrs = gh_headers();
    let page = net::get_with(
        &format!("https://github.com/{}/releases/latest", repo),
        &hdrs,
    )?;
    let tag = page
        .final_url
        .split_once("/releases/tag/")
        .map(|(_, t)| t.split(['?', '#']).next().unwrap_or(t).to_string())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "该仓库还没有发布版本".to_string())?;
    let frag = net::get_with(
        &format!(
            "https://github.com/{}/releases/expanded_assets/{}",
            repo,
            tag.replace(' ', "%20")
        ),
        &hdrs,
    )?;
    let html = String::from_utf8_lossy(&frag.bytes);
    let hrefs = release_hrefs(&html);
    let names: Vec<(&str, &str)> = hrefs
        .iter()
        .map(|h| (h.rsplit('/').next().unwrap_or(h), h.as_str()))
        .collect();
    let flat: Vec<&str> = names.iter().map(|(n, _)| *n).collect();
    let leaf = repo.rsplit('/').next().unwrap_or(repo);
    let pick = pick_windows_asset(&flat, leaf).ok_or("最新版本没有 Windows 安装包")?;
    let (_, href) = names
        .iter()
        .find(|(n, _)| *n == pick)
        .ok_or("资产列表不一致")?;
    let url = if href.starts_with("http") {
        href.to_string()
    } else {
        format!("https://github.com{}", href)
    };
    Ok((url, tag))
}

/// Every `href` in a fragment that points at a release asset.
pub(crate) fn release_hrefs(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("href=\"") {
        rest = &rest[i + "href=\"".len()..];
        let Some(end) = rest.find('"') else { break };
        let href = &rest[..end];
        if href.contains("/releases/download/") && !out.iter().any(|h| h == href) {
            out.push(href.to_string());
        }
        rest = &rest[end..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The digest belongs to the asset it sits next to: an MSI row must never
    /// borrow the EXE's SHA-256 just because both shipped in one release.
    #[test]
    fn release_asset_carries_its_own_normalised_digest() {
        let doc: serde_json::Value = serde_json::from_str(
            r#"{
              "tag_name": "v8.9.9.1",
              "assets": [
                {"name": "npp.8.9.9.1.Installer.x64.exe",
                 "browser_download_url": "https://github.com/o/r/releases/download/v8.9.9.1/npp.8.9.9.1.Installer.x64.exe",
                 "digest": "sha256:CE3267F5C4E7E42F847E00F4B20234DA6150647203033CDDE34A69593EFC3152"},
                {"name": "npp.8.9.9.1.Installer.x64.msi",
                 "browser_download_url": "https://github.com/o/r/releases/download/v8.9.9.1/npp.8.9.9.1.Installer.x64.msi",
                 "digest": "sha256:e3b0607a092ce2604fbdac027db2c94915995e8e568ebd226f8c5493c2f61a80"}
              ]
            }"#,
        )
        .unwrap();
        let (url, tag, hash) =
            pick_release_asset(&doc, "notepad-plus-plus/notepad-plus-plus").unwrap();
        assert_eq!(tag, "v8.9.9.1");
        assert!(url.ends_with("npp.8.9.9.1.Installer.x64.msi"));
        assert_eq!(
            hash.as_deref(),
            Some("e3b0607a092ce2604fbdac027db2c94915995e8e568ebd226f8c5493c2f61a80")
        );
    }

    #[test]
    fn a_broken_digest_is_ignored_not_fatal() {
        let doc: serde_json::Value = serde_json::from_str(
            r#"{
              "tag_name": "v1.0",
              "assets": [
                {"name": "app-setup.exe",
                 "browser_download_url": "https://github.com/o/r/releases/download/v1.0/app-setup.exe",
                 "digest": "sha256:not-hex"}
              ]
            }"#,
        )
        .unwrap();
        let (_, _, hash) = pick_release_asset(&doc, "o/r").unwrap();
        assert!(hash.is_none());
    }
}
