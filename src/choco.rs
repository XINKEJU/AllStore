//! Chocolatey Community Repository as a catalog source.
//!
//! The community feed is a NuGet v2 OData endpoint: one Atom request per page,
//! ordered by download count, with `$select` trimming each row to the fields a
//! card needs. It is the largest curated Win32 catalogue on Windows (~10k
//! packages) and every package is moderated for malicious content, which is
//! why it is worth carrying next to the Chinese portals.
//!
//! **A package is not an installer.** `7zip` is a meta package that depends on
//! `7zip.install`, which embeds the real EXE inside the `.nupkg`; `GoogleChrome`
//! instead carries a `chocolateyInstall.ps1` whose `$packageArgs` block holds
//! the vendor URL and its SHA-256. So a row here is a *promise* (`choco:id`),
//! resolved at download time:
//!
//! 1. fetch the latest `.nupkg` for the id,
//! 2. read every `.ps1` in it and pick the installer URL (preferring x64,
//!    rejecting ARM/portable/archive links) plus the matching digest,
//! 3. if the package embeds the installer instead, hand back those bytes,
//! 4. if it has neither, follow its `.install` dependency once.
//!
//! Everything here runs off the UI thread and only when the user asks for a
//! download, so browsing the shelf costs nothing beyond the 12-hourly listing.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::model::App;
use crate::net;

pub const NAME: &str = "Chocolatey";

const FEED: &str = "https://community.chocolatey.org/api/v2";
/// Rows per page. The endpoint silently caps a page at 40 regardless of `top`.
const PAGE: usize = 40;
/// Pages walked at startup: 320 of the most-installed packages, which after
/// dropping sub-packages and infrastructure is about 250 products.
const PAGES: usize = 8;
/// The listing changes when a maintainer ships a release; once a day is plenty.
const TTL: u64 = 12 * 3600;
/// A `.nupkg` is a script plus, sometimes, an embedded installer. Anything
/// larger than this is not something a card click should pull into memory.
const MAX_NUPKG: u64 = 96 * 1024 * 1024;

fn headers() -> [(&'static str, String); 2] {
    [
        // The feed rejects `application/json`: Atom is the only wire format.
        ("Accept", "application/atom+xml, application/xml".into()),
        ("User-Agent", "AllStore".into()),
    ]
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

/// Category keywords, in the sidebar's vocabulary. Same rules as the Scoop
/// converter so a product lands on the same page whichever feed names it.
const CATEGORY_RULES: &[(&str, &[&str])] = &[
    (
        "编程软件",
        &[
            "development",
            "developer",
            "compiler",
            "programming",
            "git",
            "python",
            "nodejs",
            "sdk",
            "ide",
            "build",
            "java",
            "runtime",
            "dotnet",
            "powershell",
            "terminal",
            "docker",
        ],
    ),
    (
        "安全防护",
        &[
            "security",
            "antivirus",
            "privacy",
            "password",
            "firewall",
            "vpn",
            "malware",
            "encryption",
        ],
    ),
    (
        "解压刻录",
        &[
            "compression",
            "archive",
            "zip",
            "7zip",
            "rar",
            "burn",
            "iso",
        ],
    ),
    (
        "图片图形",
        &[
            "image",
            "graphics",
            "photo",
            "design",
            "drawing",
            "screenshot",
            "icon",
            "paint",
        ],
    ),
    (
        "剪辑工具",
        &["video", "media", "encoder", "ffmpeg", "streaming", "codec"],
    ),
    ("音乐软件", &["music", "audio", "podcast", "sound"]),
    ("浏览器", &["browser", "web", "chrome", "firefox", "edge"]),
    (
        "下载工具",
        &["download", "torrent", "ftp", "netdisk", "wget", "curl"],
    ),
    ("游戏", &["game", "gaming", "emulator", "steam"]),
    (
        "办公教育",
        &[
            "office",
            "education",
            "pdf",
            "note",
            "productivity",
            "language",
            "reader",
            "acrobat",
            "libreoffice",
        ],
    ),
    (
        "系统工具",
        &[
            "system",
            "utility",
            "admin",
            "shell",
            "driver",
            "monitor",
            "cleaner",
            "backup",
            "uninstall",
            "update",
            "file",
            "disk",
            "registry",
        ],
    ),
];

const DEFAULT_CATEGORY: &str = "系统工具";

fn category_of(tags: &str, summary: &str) -> &'static str {
    let hay = format!("{} {}", tags, summary).to_ascii_lowercase();
    for (label, words) in CATEGORY_RULES {
        if words.iter().any(|w| hay.contains(w)) {
            return label;
        }
    }
    DEFAULT_CATEGORY
}

/// Package id behind a card, if it is a Chocolatey row.
fn id_of(app: &App) -> Option<&str> {
    app.dl_a.as_deref()?.strip_prefix("choco:")
}

/// Rows that are still worth showing: everything except packages that were
/// *proven* to deliver nothing a double-click can run.
fn installable(apps: Vec<App>, verdicts: &Verdicts) -> Vec<App> {
    apps.into_iter()
        .filter(|a| {
            !matches!(
                id_of(a).and_then(|id| verdicts.get(id)),
                Some(Verdict::Unusable)
            )
        })
        .collect()
}

/// Rows from the shelf already on disk, when it is still fresh.
///
/// Verification may still be in progress — the rows it has already condemned
/// are filtered out here, and the rest keep their place so the shelf is never
/// half-empty because a background pass was interrupted.
pub fn cached() -> Vec<App> {
    match load_cache() {
        Some((saved_at, apps, verdicts)) if now().saturating_sub(saved_at) < TTL => {
            installable(apps, &verdicts)
        }
        _ => Vec::new(),
    }
}

/// True when every listed package has been judged. Until then a background
/// pass is still worth running.
pub fn is_complete() -> bool {
    match load_cache() {
        Some((saved_at, apps, verdicts)) if now().saturating_sub(saved_at) < TTL => apps
            .iter()
            .all(|a| id_of(a).is_none_or(|id| verdicts.contains_key(id))),
        _ => false,
    }
}

/// Fetch the listing and put it on screen before verification runs. The rows
/// are honest but not yet checked, so the caller shows them and then calls
/// [`catalog`] to finish the job.
pub fn refresh_listing(
    progress: &mut (dyn FnMut(usize, usize) + Send),
) -> Result<Vec<App>, String> {
    let listed = listing(progress)?;
    save_cache(&listed, &Verdicts::new());
    Ok(listed)
}

/// The listing, plus whatever verification has not happened yet.
///
/// A package name is not an installable thing: `choco install curl` unpacks a
/// zip and shims it, which this client cannot do. Every row is therefore
/// probed once (~200 small requests, a dozen at a time) and the ones that lead
/// to no EXE/MSI are hidden. Verdicts are cached with the listing and saved as
/// the pass advances, so an interrupted run resumes instead of restarting.
pub fn catalog(progress: &mut (dyn FnMut(usize, usize) + Send)) -> Result<Vec<App>, String> {
    let (apps, verdicts) = match load_cache() {
        Some((saved_at, apps, verdicts))
            if now().saturating_sub(saved_at) < TTL && !apps.is_empty() =>
        {
            (apps, verdicts)
        }
        _ => {
            let listed = listing(progress)?;
            // Persist the shelf before spending minutes on verification: an
            // app closed early still has its catalogue next launch.
            save_cache(&listed, &Verdicts::new());
            (listed, Verdicts::new())
        }
    };

    let pending: Vec<String> = apps
        .iter()
        .filter_map(id_of)
        .filter(|id| !verdicts.contains_key(*id))
        .map(str::to_string)
        .collect();
    if pending.is_empty() {
        net::log(&format!("CHOCO cache apps={}", apps.len()));
        progress(1, 1);
        return Ok(installable(apps, &verdicts));
    }

    let total = pending.len();
    let judged = verify(&pending, &apps, &verdicts, progress, total);
    let newly = judged.len();
    let mut verdicts = verdicts;
    verdicts.extend(judged);
    save_cache(&apps, &verdicts);
    let kept = installable(apps, &verdicts);
    net::log(&format!(
        "CHOCO verified newly={} installable={}",
        newly,
        kept.len()
    ));
    if kept.is_empty() {
        return Err("社区源里的包都无法直接安装".into());
    }
    Ok(kept)
}

/// Fetch every page of the most-installed packages.
fn listing(progress: &mut (dyn FnMut(usize, usize) + Send)) -> Result<Vec<App>, String> {
    let mut out: Vec<App> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut failures = 0usize;
    for page in 0..PAGES {
        progress(page + 1, PAGES);
        let rows = match fetch_page(page * PAGE) {
            Ok(rows) => rows,
            Err(e) => {
                failures += 1;
                net::log(&format!("CHOCO page {} FAIL {}", page, e));
                continue;
            }
        };
        // A short page means the catalogue ended, not a failure.
        let short = rows.len() < PAGE;
        for entry in rows {
            let Some(app) = parse_entry(&entry) else {
                continue;
            };
            if seen.insert(app.id.clone()) {
                out.push(app);
            }
        }
        if short {
            break;
        }
    }
    if out.is_empty() {
        return Err(if failures > 0 {
            "社区源没有响应".into()
        } else {
            "社区源没有返回应用".to_string()
        });
    }
    Ok(out)
}

/// Probe every pending package with a bounded number of workers, saving the
/// verdicts as it goes so an interrupted pass is not wasted.
fn verify(
    ids: &[String],
    apps: &[App],
    known: &Verdicts,
    progress: &mut (dyn FnMut(usize, usize) + Send),
    total: usize,
) -> Verdicts {
    const WORKERS: usize = 12;
    // Save after this many verdicts: frequent enough that quitting early keeps
    // the work done so far, rare enough to stay out of the way.
    const CHECKPOINT: usize = 16;
    if ids.is_empty() {
        return Verdicts::new();
    }
    let queue = std::sync::Mutex::new(std::collections::VecDeque::from(ids.to_vec()));
    let done = std::sync::atomic::AtomicUsize::new(0);
    let progress = std::sync::Arc::new(std::sync::Mutex::new(progress));
    let judged = std::sync::Mutex::new(Verdicts::new());
    let judged_r = &judged;
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(ids.len()) {
            let queue = &queue;
            let done = &done;
            let progress = &progress;
            scope.spawn(move || {
                loop {
                    let next = queue.lock().ok().and_then(|mut q| q.pop_front());
                    let Some(id) = next else { break };
                    let verdict = probe(&id);
                    let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let checkpoint = if let Ok(mut map) = judged_r.lock() {
                        map.insert(id, verdict);
                        n.is_multiple_of(CHECKPOINT).then(|| map.clone())
                    } else {
                        None
                    };
                    if let Some(snapshot) = checkpoint {
                        let mut all = known.clone();
                        all.extend(snapshot);
                        save_cache(apps, &all);
                    }
                    (progress.lock().unwrap())(n.min(total), total);
                }
            });
        }
    });
    judged.into_inner().unwrap_or_default()
}

fn fetch_page(skip: usize) -> Result<Vec<String>, String> {
    let url = format!(
        "{FEED}/Packages()?$filter=IsLatestVersion%20and%20IsPrerelease%20eq%20false\
         &$orderby=DownloadCount%20desc&$top={PAGE}&$skip={skip}\
         &$select=Id,Version,Title,Summary,IconUrl,Tags,DownloadCount"
    );
    let body = net::get_with(&url, &headers())?.bytes;
    let xml = String::from_utf8_lossy(&body);
    if !xml.contains("<entry>") && !xml.contains(":entry>") {
        return Err("返回内容不是 Atom 列表".into());
    }
    Ok(entries(&xml))
}

/// Split a feed document into `<entry>` chunks. A full XML parser would be
/// overkill: the payload is machine-generated and the shape is fixed.
fn entries(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<entry>") {
        let body = &rest[i + "<entry>".len()..];
        let Some(j) = body.find("</entry>") else {
            break;
        };
        out.push(body[..j].to_string());
        rest = &body[j + "</entry>".len()..];
    }
    out
}

/// Text of the first `<name ...>value</name>` in `chunk`, entity-decoded.
fn tag_text(chunk: &str, name: &str) -> Option<String> {
    let open = format!("<{name}");
    let mut from = 0usize;
    loop {
        let i = chunk[from..].find(&open)? + from;
        let after = &chunk[i + open.len()..];
        // `<d:Title` must not match `<d:TitleX`; the next byte decides.
        if !after.starts_with('>') && !after.starts_with(' ') && !after.starts_with('/') {
            from = i + open.len();
            continue;
        }
        let gt = after.find('>')?;
        if after[..gt].ends_with('/') {
            return Some(String::new());
        }
        let body = &after[gt + 1..];
        let close = format!("</{name}>");
        let j = body.find(&close)?;
        return Some(crate::model::html_to_text(&decode_entities(&body[..j])));
    }
}

/// The `<author><name>` line, which sits outside the property bag.
fn author_of(entry: &str) -> String {
    let Some(start) = entry.find("<author>") else {
        return String::new();
    };
    let rest = &entry[start + "<author>".len()..];
    let Some(end) = rest.find("</author>") else {
        return String::new();
    };
    tag_text(&rest[..end], "name").unwrap_or_default()
}

fn decode_entities(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Turn one Atom entry into a card. Returns `None` for rows that would only
/// clutter the shelf.
fn parse_entry(entry: &str) -> Option<App> {
    let id = tag_text(entry, "title")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !valid_id(&id) || !wanted(&id) {
        return None;
    }
    let title = tag_text(entry, "d:Title").unwrap_or_default();
    let title = title.trim();
    let name = if title.is_empty() {
        id.clone()
    } else {
        title.to_string()
    };
    let summary = tag_text(entry, "d:Summary")
        .or_else(|| tag_text(entry, "summary"))
        .unwrap_or_default();
    let summary = summary.trim().to_string();
    let tags = tag_text(entry, "d:Tags").unwrap_or_default();
    let version = tag_text(entry, "d:Version").unwrap_or_default();
    let author = author_of(entry);
    let icon = tag_text(entry, "d:IconUrl").unwrap_or_default();
    // Vector art cannot be drawn by the icon pipeline (WIC has no SVG codec),
    // so only raster logos are worth a request.
    let logo = {
        let low = icon.to_ascii_lowercase();
        (low.starts_with("https://")                // an http logo would be blocked anyway
            && (low.contains(".png") || low.contains(".jpg") || low.contains(".jpeg") || low.contains(".ico")))
        .then_some(icon.trim().to_string())
    };
    let category = category_of(&tags, &summary);
    let desc = if author.trim().is_empty() {
        format!("Chocolatey 社区包 · {category}")
    } else {
        format!("Chocolatey 社区包 · {}", author.trim())
    };
    Some(App {
        // `choco:` keeps the id unique across sources and tells the downloader
        // that the real installer has to be resolved from the package.
        id: format!("CT{}", id),
        name,
        introduction: (!summary.is_empty()).then_some(summary),
        desc: Some(desc),
        version: Some(version.trim().to_string()).filter(|v| !v.is_empty()),
        size: None,
        downloads: None,
        score: None,
        logo,
        dl_a: Some(format!("choco:{}", id)),
        dl_b: None,
        is_advert: None,
        source: Some(NAME.into()),
        category: Some(category.to_string()),
        hash: None,
    })
}

/// Package ids are `[A-Za-z0-9._-]`. Anything else is not a package and must
/// never reach a URL.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Which rows belong on a shelf of *applications*.
///
/// A dotted id (`7zip.install`, `vlc.portable`) is a component of a product
/// that already has a plain row, and listing both shows "7-Zip" twice. The
/// `chocolatey*` family is the tooling itself, and `kb…` rows are Windows
/// updates rather than software.
fn wanted(id: &str) -> bool {
    let low = id.to_ascii_lowercase();
    if low.contains('.') || low.starts_with("chocolatey") {
        return false;
    }
    if low.starts_with("kb") && low[2..].chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    // Visual Studio / Office deployment wrappers and redistributables are
    // legitimate packages but not something a store should lead with.
    const HIDDEN: [&str; 6] = [
        "vcredist",
        "dotnetfx",
        "visualstudio-installer",
        "office-deployment",
        "windows-adk",
        "microsoft-buildtools",
    ];
    !HIDDEN.iter().any(|h| low.contains(h))
}

// ---------------------------------------------------------------------------
// Resolving a package into something the user can install
// ---------------------------------------------------------------------------

/// What a package actually delivers. Decided once per listing refresh, so the
/// shelf only ever shows rows that can be installed, and a download does not
/// have to walk the package again.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Verdict {
    /// The package points at the vendor's own download.
    Link {
        url: String,
        #[serde(default)]
        hash: Option<String>,
    },
    /// The installer is stored inside the package (or inside the `.install`
    /// package it depends on); the bytes are read only when somebody
    /// downloads it.
    Embedded {
        #[serde(default)]
        package: String,
    },
    /// Nothing a double-click could run: a zip shim, a script-only meta
    /// package, or a link that is assembled at install time.
    Unusable,
}

/// `package id -> verdict`, kept on disk beside the listing.
type Verdicts = std::collections::HashMap<String, Verdict>;

/// What a `choco:` row turned out to contain, ready for the downloader.
pub enum Install {
    Link { url: String, hash: Option<String> },
    Embedded { bytes: Vec<u8>, ext: String },
}

/// Walk a package (and its `.install` dependency) until something installable
/// shows up. Cheap: it reads the manifest, never the embedded payload.
fn probe(id: &str) -> Verdict {
    let mut current = id.to_string();
    let mut walked: Vec<String> = Vec::new();
    for _ in 0..3 {
        walked.push(current.clone());
        let bytes = match package(&current) {
            Ok(bytes) => bytes,
            // One retry: a dropped request must not silently delete a product
            // from the shelf for half a day.
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(400));
                match package(&current) {
                    Ok(bytes) => bytes,
                    Err(_) => return Verdict::Unusable,
                }
            }
        };
        let Ok(zip) = Zip::new(&bytes) else {
            return Verdict::Unusable;
        };
        let mut scripts = String::new();
        for entry in zip.entries.iter() {
            if !entry.name.to_ascii_lowercase().ends_with(".ps1") {
                continue;
            }
            if let Ok(text) = zip.read_text(entry) {
                scripts.push_str(&text);
                scripts.push('\n');
            }
        }
        if let Some((url, hash)) = pick_installer(&scripts) {
            return Verdict::Link { url, hash };
        }
        if has_embedded(&zip) {
            return Verdict::Embedded {
                package: current.clone(),
            };
        }
        match next_package(&zip) {
            Ok(Some(next)) if !walked.contains(&next) => current = next,
            _ => break,
        }
    }
    net::log(&format!("CHOCO unusable {}", walked.join(" -> ")));
    Verdict::Unusable
}

/// Resolve `choco:id` to an installer. Runs on the download thread.
pub fn resolve(spec: &str) -> Result<Install, String> {
    let id = spec.strip_prefix("choco:").unwrap_or(spec).trim();
    if !valid_id(id) {
        return Err(format!("无法识别的 Chocolatey 包名：{spec}"));
    }
    match verdict(id) {
        Verdict::Link { url, hash } => Ok(Install::Link { url, hash }),
        Verdict::Embedded { package: holder } => {
            // Fetch the package that holds the payload — for a meta package
            // that is its `.install` dependency, not the row itself.
            let holder = if holder.is_empty() {
                id.to_string()
            } else {
                holder
            };
            let bytes = package(&holder)?;
            let zip = Zip::new(&bytes).map_err(|e| format!("{} 的包体无法解压：{}", id, e))?;
            match pick_embedded(&zip)? {
                Some((bytes, ext)) => Ok(Install::Embedded { bytes, ext }),
                None => Err(format!("{} 的包内没有找到安装程序", id)),
            }
        }
        Verdict::Unusable => Err(format!(
            "{} 只提供脚本或压缩包，没有可直接运行的安装程序",
            id
        )),
    }
}

/// Best knowledge about a package: the cached verdict when it is still fresh,
/// otherwise a live probe.
fn verdict(id: &str) -> Verdict {
    if let Some((saved_at, _, verdicts)) = load_cache()
        && now().saturating_sub(saved_at) < TTL
        && let Some(v) = verdicts.get(id)
    {
        return v.clone();
    }
    probe(id)
}

/// Download the latest `.nupkg` for a package id.
fn package(id: &str) -> Result<Vec<u8>, String> {
    net::fetch_binary_limited(&format!("{FEED}/package/{id}"), MAX_NUPKG)
}

/// `.install` is Chocolatey's convention for "this package really installs
/// something"; a meta package without one has nothing to run.
fn next_package(zip: &Zip) -> Result<Option<String>, String> {
    let Some(nuspec) = zip
        .entries
        .iter()
        .find(|e| e.name.to_ascii_lowercase().ends_with(".nuspec"))
    else {
        return Ok(None);
    };
    let Ok(text) = zip.read_text(nuspec) else {
        return Ok(None);
    };
    let mut fallback = None;
    for id in dependency_ids(&text) {
        let low = id.to_ascii_lowercase();
        if low.ends_with(".install") {
            return Ok(Some(id));
        }
        // `chocolatey-core.extension` etc. are helpers, not installers.
        if !low.contains('.') && low != "chocolatey" && fallback.is_none() {
            fallback = Some(id);
        }
    }
    Ok(fallback)
}

fn dependency_ids(nuspec: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = nuspec;
    while let Some(i) = rest.find("<dependency") {
        let tag_end = match rest[i..].find('>') {
            Some(j) => i + j,
            None => break,
        };
        let tag = &rest[i..tag_end];
        if let Some(id) = attr(tag, "id") {
            out.push(id);
        }
        rest = &rest[tag_end..];
    }
    out
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let key = format!("{name}=\"");
    let i = tag.find(&key)? + key.len();
    let rest = &tag[i..];
    let j = rest.find('"')?;
    Some(rest[..j].to_string())
}

// ---------------------------------------------------------------------------
// Installer URL + digest extraction
// ---------------------------------------------------------------------------

const BAD: [&str; 12] = [
    "arm64", "arm-64", "aarch64", "armv7", "win-arm", ".zip", ".msix", ".appx", ".7z", ".msu",
    "portable", "symbols",
];
const X64: [&str; 6] = ["x64", "amd64", "win64", "64bit", "64-bit", "x86_64"];
const X86: [&str; 5] = ["x86", "32bit", "32-bit", "i386", "ia32"];

/// Pick the URL a user would double-click out of every link in a package's
/// scripts. Pure, so the rules can be tested without a network.
fn pick_installer(text: &str) -> Option<(String, Option<String>)> {
    let mut best: Option<(String, f32, usize)> = None;
    for (url, pos) in urls(text) {
        let low = url.to_ascii_lowercase();
        if !(low.ends_with(".exe") || low.ends_with(".msi")) {
            continue;
        }
        if BAD.iter().any(|b| low.contains(b)) {
            continue;
        }
        // The key the URL is stored under is the strongest signal of all:
        // packages that ship both builds write `url64bit` next to `url`, and
        // the 64-bit file name often carries no other hint ("…enterprise64.msi"
        // matches none of the architecture words).
        let key = bound_key(text, pos, &url);
        let mut score = 0.0f32;
        if key.as_deref().is_some_and(|k| k.contains("64")) {
            score += 4.0;
        }
        if X64.iter().any(|g| low.contains(g)) {
            score += 3.0;
        }
        if X86.iter().any(|b| low.contains(b)) {
            score -= 2.0;
        }
        if low.ends_with(".msi") {
            score += 1.0;
        }
        if low.contains("setup") || low.contains("install") {
            score += 1.0;
        }
        // Shorter names are usually the canonical build.
        score -= low.len() as f32 / 500.0;
        if best.as_ref().is_none_or(|(_, s, _)| score > *s) {
            best = Some((url, score, pos));
        }
    }
    let (url, _, pos) = best?;
    let hash = checksum_for(text, pos, &url);
    Some((url, hash))
}

/// The `key = 'url'` name that holds this URL, when it is bound to one.
fn bound_key(text: &str, pos: usize, url: &str) -> Option<String> {
    let (start, end) = block_bounds(text, pos)?;
    assignments(&text[start..end])
        .into_iter()
        .find(|(_, value)| value.trim() == url)
        .map(|(key, _)| key.to_ascii_lowercase())
}

/// Every `http(s)://` address in `text`, with its byte offset.
fn urls(text: &str) -> Vec<(String, usize)> {
    let bytes = text.as_bytes();
    let mut out: Vec<(String, usize)> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'h' {
            let rest = &text[i..];
            let skip = if rest.starts_with("https://") {
                8
            } else if rest.starts_with("http://") {
                7
            } else {
                i += 1;
                continue;
            };
            let tail = &rest[skip..];
            let end = tail
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '\'' | '"' | '<' | '>' | '`' | '|' | ')' | ',' | ';')
                })
                .unwrap_or(tail.len());
            let url = rest[..skip + end].trim_end_matches(['.', ':']).to_string();
            // A PowerShell template is not an address yet: `$version` or
            // `{0}` would be sent verbatim and 404.
            if !url.contains('$') && !url.contains('{') {
                out.push((url, i));
            }
            i += skip + end;
            continue;
        }
        i += 1;
    }
    out
}

/// The digest that belongs to `url`, taken from the hashtable that holds it.
///
/// Chocolatey pairs `url` with `checksum` and `url64bit` with `checksum64`;
/// guessing by proximity would attach the 32-bit digest to the 64-bit file and
/// then reject a perfectly good download. So the pairing is by key name, and
/// when the URL is not bound to a key at all only an unambiguous single digest
/// in the same block is accepted.
fn checksum_for(text: &str, pos: usize, url: &str) -> Option<String> {
    let (start, end) = block_bounds(text, pos)?;
    let block = &text[start..end];
    let pairs = assignments(block);
    match bound_key(text, pos, url) {
        Some(key) => {
            let wanted = if key.contains("64") {
                "checksum64"
            } else {
                "checksum"
            };
            let value = pairs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(wanted))
                .map(|(_, v)| v)?;
            crate::hash::normalize(value)
        }
        None => {
            let digests = hex64_tokens(block);
            match digests.len() {
                1 => crate::hash::normalize(&digests[0]),
                _ => None,
            }
        }
    }
}

/// Byte range of the `@{ … }` hashtable around `pos`, if there is one.
fn block_bounds(text: &str, pos: usize) -> Option<(usize, usize)> {
    let start = text[..pos].rfind("@{")?;
    let end = text[pos..].find('}')? + pos;
    Some((start, end))
}

/// `key = 'value'` pairs inside a PowerShell fragment.
fn assignments(block: &str) -> Vec<(String, String)> {
    let bytes = block.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            // The key is the identifier before the `=`, padded by alignment
            // spaces in a hashtable (`url64bit        = '…'`).
            let mut key_end = i;
            while key_end > 0 && bytes[key_end - 1].is_ascii_whitespace() {
                key_end -= 1;
            }
            let mut key_start = key_end;
            while key_start > 0
                && (bytes[key_start - 1].is_ascii_alphanumeric() || bytes[key_start - 1] == b'_')
            {
                key_start -= 1;
            }
            let key = block[key_start..key_end].to_string();
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'\'' || bytes[j] == b'"') {
                let quote = bytes[j] as char;
                let value_start = j + 1;
                if let Some(off) = block[value_start..].find(quote) {
                    let value = block[value_start..value_start + off].to_string();
                    if !key.is_empty() {
                        out.push((key, value));
                    }
                    i = value_start + off;
                }
            }
        }
        i += 1;
    }
    out
}

/// Every standalone 64-character hex run in `text` (a SHA-256 digest).
fn hex64_tokens(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_hexdigit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            if i - start == 64 {
                out.push(text[start..i].to_string());
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Index of the installer shipped inside the package (Chocolatey's `.install`
/// style), if there is one.
fn embedded_index(zip: &Zip) -> Option<usize> {
    let mut best: Option<(f32, usize)> = None;
    for (i, entry) in zip.entries.iter().enumerate() {
        let low = entry.name.to_ascii_lowercase();
        let ext = if low.ends_with(".exe") {
            ".exe"
        } else if low.ends_with(".msi") {
            ".msi"
        } else {
            continue;
        };
        if low.contains("uninstall") || low.contains("/legal/") {
            continue;
        }
        let mut score = 0.0f32;
        if low.starts_with("tools/") {
            score += 2.0;
        }
        if X64.iter().any(|g| low.contains(g)) {
            score += 3.0;
        }
        if X86.iter().any(|b| low.contains(b)) && !low.contains("x86_64") {
            score -= 1.0;
        }
        if ext == ".msi" {
            score += 1.0;
        }
        if best.is_none_or(|(s, _)| score > s) {
            best = Some((score, i));
        }
    }
    best.map(|(_, i)| i)
}

fn has_embedded(zip: &Zip) -> bool {
    embedded_index(zip).is_some()
}

fn pick_embedded(zip: &Zip) -> Result<Option<(Vec<u8>, String)>, String> {
    let Some(i) = embedded_index(zip) else {
        return Ok(None);
    };
    let entry = &zip.entries[i];
    let ext = if entry.name.to_ascii_lowercase().ends_with(".msi") {
        ".msi"
    } else {
        ".exe"
    };
    Ok(Some((zip.read(entry)?, ext.to_string())))
}

// ---------------------------------------------------------------------------
// ZIP reading (nupkg is a plain ZIP)
// ---------------------------------------------------------------------------

pub struct ZipEntry {
    pub name: String,
    method: u16,
    compressed: u32,
    /// Offset of the entry's local file header.
    header: u32,
}

pub struct Zip<'a> {
    data: &'a [u8],
    pub entries: Vec<ZipEntry>,
}

impl<'a> Zip<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self, String> {
        let eocd = find_eocd(data).ok_or_else(|| "不是有效的 zip 包".to_string())?;
        let count = u16::from_le_bytes([data[eocd + 10], data[eocd + 11]]) as usize;
        let cd = u32::from_le_bytes([
            data[eocd + 16],
            data[eocd + 17],
            data[eocd + 18],
            data[eocd + 19],
        ]) as usize;
        let mut entries = Vec::new();
        let mut p = cd;
        for _ in 0..count {
            if p + 46 > data.len() || &data[p..p + 4] != b"PK\x01\x02" {
                break;
            }
            let method = u16::from_le_bytes([data[p + 10], data[p + 11]]);
            let compressed =
                u32::from_le_bytes([data[p + 20], data[p + 21], data[p + 22], data[p + 23]]);
            let name_len = u16::from_le_bytes([data[p + 28], data[p + 29]]) as usize;
            let extra_len = u16::from_le_bytes([data[p + 30], data[p + 31]]) as usize;
            let comment_len = u16::from_le_bytes([data[p + 32], data[p + 33]]) as usize;
            let header =
                u32::from_le_bytes([data[p + 42], data[p + 43], data[p + 44], data[p + 45]]);
            if p + 46 + name_len > data.len() {
                break;
            }
            let name = String::from_utf8_lossy(&data[p + 46..p + 46 + name_len]).to_string();
            entries.push(ZipEntry {
                name,
                method,
                compressed,
                header,
            });
            p += 46 + name_len + extra_len + comment_len;
        }
        if entries.is_empty() {
            return Err("包体是空的".into());
        }
        Ok(Self { data, entries })
    }

    pub fn read(&self, entry: &ZipEntry) -> Result<Vec<u8>, String> {
        let head = entry.header as usize;
        if head + 30 > self.data.len() || &self.data[head..head + 4] != b"PK\x03\x04" {
            return Err(format!("{} 的数据块损坏", entry.name));
        }
        if entry.compressed == u32::MAX {
            return Err(format!("{} 使用了 zip64，暂不支持", entry.name));
        }
        let name_len = u16::from_le_bytes([self.data[head + 26], self.data[head + 27]]) as usize;
        let extra_len = u16::from_le_bytes([self.data[head + 28], self.data[head + 29]]) as usize;
        let start = head + 30 + name_len + extra_len;
        let end = start + entry.compressed as usize;
        if end > self.data.len() {
            return Err(format!("{} 的数据超出包体", entry.name));
        }
        let raw = &self.data[start..end];
        match entry.method {
            0 => Ok(raw.to_vec()),
            // ZIP stores a bare DEFLATE stream, with no zlib header.
            8 => crate::inflate::raw(raw),
            m => Err(format!("{} 使用了不支持的压缩方式 {}", entry.name, m)),
        }
    }

    fn read_text(&self, entry: &ZipEntry) -> Result<String, String> {
        let bytes = self.read(entry)?;
        Ok(String::from_utf8_lossy(&bytes).replace("\r\n", "\n"))
    }
}

fn find_eocd(data: &[u8]) -> Option<usize> {
    if data.len() < 22 {
        return None;
    }
    let floor = data.len().saturating_sub(22 + 65535);
    let mut i = data.len() - 22;
    loop {
        if &data[i..i + 4] == b"PK\x05\x06" {
            return Some(i);
        }
        if i == floor {
            return None;
        }
        i -= 1;
    }
}

// ---------------------------------------------------------------------------
// Disk cache
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct Shelf {
    saved_at: u64,
    apps: Vec<App>,
    /// `package id -> what it delivers`. Empty in a file written before
    /// verification existed; such a file is treated as cold.
    #[serde(default)]
    verdicts: Verdicts,
}

fn cache_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("choco.json"))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn load_cache() -> Option<(u64, Vec<App>, Verdicts)> {
    let path = cache_path()?;
    let shelf: Shelf = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Some((shelf.saved_at, shelf.apps, shelf.verdicts))
}

fn save_cache(apps: &[App], verdicts: &Verdicts) {
    let Some(path) = cache_path() else { return };
    let shelf = Shelf {
        saved_at: now(),
        apps: apps.to_vec(),
        verdicts: verdicts.clone(),
    };
    if let Ok(json) = serde_json::to_string(&shelf) {
        let _ = crate::persist::atomic_write(&path, &json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry_xml(id: &str, title: &str, summary: &str, tags: &str) -> String {
        format!(
            "<entry><id>x</id><title type=\"text\">{id}</title>\
             <summary type=\"text\">{summary}</summary>\
             <m:properties><d:Version>1.2.3</d:Version><d:Title>{title}</d:Title>\
             <d:Tags>{tags}</d:Tags><d:Author>Example Ltd.</d:Author>\
             <d:IconUrl>https://cdn.example.com/i.png</d:IconUrl></m:properties></entry>"
        )
    }

    #[test]
    fn feed_entries_become_cards() {
        let xml = entry_xml(
            "GoogleChrome",
            "Google Chrome",
            "Fast browser",
            "chrome browser web",
        );
        let app = parse_entry(&xml).expect("row");
        assert_eq!(app.id, "CTGoogleChrome");
        assert_eq!(app.name, "Google Chrome");
        assert_eq!(app.download_url(), "choco:GoogleChrome");
        assert!(app.is_lazy_link(), "解析型链接不该被 HEAD 探测");
        assert_eq!(app.category.as_deref(), Some("浏览器"));
        assert_eq!(app.version.as_deref(), Some("1.2.3"));
        assert_eq!(
            app.logo_url(),
            Some("https://cdn.example.com/i.png"),
            "raster logo kept"
        );
    }

    #[test]
    fn sub_packages_and_infrastructure_stay_off_the_shelf() {
        for id in [
            "7zip.install",
            "vlc.portable",
            "chocolatey-core.extension",
            "chocolatey",
            "KB2919442",
            "vcredist140",
        ] {
            assert!(!wanted(id), "{id} 不该作为独立应用出现在货架上");
        }
        for id in ["7zip", "GoogleChrome", "notepadplusplus", "python3"] {
            assert!(wanted(id), "{id} 应该出现");
        }
    }

    #[test]
    fn svg_logos_are_dropped_instead_of_polluting_the_cache() {
        let xml = entry_xml("7zip", "7-Zip", "archiver", "archive zip").replace(
            "https://cdn.example.com/i.png",
            "https://cdn.example.com/i.svg",
        );
        assert!(parse_entry(&xml).unwrap().logo.is_none());
    }

    #[test]
    fn text_of_a_tag_is_entity_decoded_and_bounded() {
        let chunk = "<d:Title>A &amp; B</d:Title><d:TitleX>no</d:TitleX>";
        assert_eq!(tag_text(chunk, "d:Title").as_deref(), Some("A & B"));
        assert_eq!(tag_text(chunk, "d:Missing"), None);
    }

    /// The real shape of `GoogleChrome`'s install script, trimmed.
    const CHROME: &str = r#"
$packageArgs = @{
  packageName            = 'googlechrome'
  fileType               = 'MSI'
  url                    = 'https://dl.google.com/dl/chrome/install/googlechromestandaloneenterprise.msi'
  url64bit               = 'https://dl.google.com/dl/chrome/install/googlechromestandaloneenterprise64.msi'
  checksum               = 'f8a1182ea78333a8790eb74a3a1c444f21bfbff3c7fa36337966c868a9d8829a'
  checksum64             = 'aa958c31c82a744eba52e1354bf2d97ae3b413d5ecd14125bdf7db1b1f44c99b'
  checksumType           = 'sha256'
  checksumType64         = 'sha256'
}
Install-ChocolateyPackage @packageArgs
"#;

    #[test]
    fn the_64_bit_url_keeps_its_own_digest() {
        let (url, hash) = pick_installer(CHROME).expect("installer");
        assert_eq!(
            url,
            "https://dl.google.com/dl/chrome/install/googlechromestandaloneenterprise64.msi"
        );
        assert_eq!(
            hash.as_deref(),
            Some("aa958c31c82a744eba52e1354bf2d97ae3b413d5ecd14125bdf7db1b1f44c99b"),
            "must not pair the 32-bit checksum with the 64-bit file"
        );
    }

    /// `vcredist140` keeps its data in a second script with different keys.
    #[test]
    fn data_scripts_with_url64_keys_are_understood() {
        let text = r#"
$installData64 = @{
  Url64 = 'https://download.visualstudio.microsoft.com/pr/1/VC_redist.x64.exe'
  Checksum64 = '9c02c9ed120f671b900e6b9471d890e3b2414117a7e53f4ae2e855466fa2b7c9'
  ChecksumType64 = 'sha256'
}
"#;
        let (url, hash) = pick_installer(text).expect("installer");
        assert!(url.ends_with("VC_redist.x64.exe"));
        assert_eq!(
            hash.as_deref(),
            Some("9c02c9ed120f671b900e6b9471d890e3b2414117a7e53f4ae2e855466fa2b7c9")
        );
    }

    #[test]
    fn templated_and_archive_links_are_not_installers() {
        let text = r#"
$url = "https://example.com/$version/app.exe"
$url64 = 'https://example.com/app-arm64.exe'
$zip = 'https://example.com/app.zip'
$portable = 'https://example.com/app-portable.exe'
"#;
        assert!(
            pick_installer(text).is_none(),
            "templated, ARM, zip and portable links must be skipped"
        );
    }

    /// A stored-only ZIP built in the test, so the reader is exercised without
    /// network or fixtures.
    fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        let mut central = Vec::new();
        for (name, data) in files {
            let offset = body.len() as u32;
            body.extend_from_slice(b"PK\x03\x04");
            body.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            body.extend_from_slice(&0u32.to_le_bytes()); // crc (unused here)
            body.extend_from_slice(&(data.len() as u32).to_le_bytes());
            body.extend_from_slice(&(data.len() as u32).to_le_bytes());
            body.extend_from_slice(&(name.len() as u16).to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(name.as_bytes());
            body.extend_from_slice(data);

            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes()); // extra
            central.extend_from_slice(&0u16.to_le_bytes()); // comment
            central.extend_from_slice(&0u16.to_le_bytes()); // disk
            central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = body.len() as u32;
        let mut out = body;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn a_stored_zip_round_trips() {
        let bytes = stored_zip(&[
            ("app.nuspec", b"<package/>"),
            ("tools/chocolateyInstall.ps1", CHROME.as_bytes()),
        ]);
        let zip = Zip::new(&bytes).expect("valid zip");
        assert_eq!(zip.entries.len(), 2);
        let script = zip
            .entries
            .iter()
            .find(|e| e.name.ends_with(".ps1"))
            .expect("script entry");
        assert_eq!(zip.read_text(script).unwrap().trim(), CHROME.trim());
        assert!(Zip::new(b"not a zip at all").is_err());
    }

    #[test]
    fn embedded_installers_prefer_the_64_bit_build() {
        let bytes = stored_zip(&[
            ("tools/7zip_x32.exe", b"MZ"),
            ("tools/7zip_x64.exe", b"MZ"),
            ("tools/chocolateyUninstall.ps1", b"# uninstall"),
        ]);
        let zip = Zip::new(&bytes).unwrap();
        let (data, ext) = pick_embedded(&zip).unwrap().expect("embedded exe");
        assert_eq!(data, b"MZ");
        assert_eq!(ext, ".exe");
        // The uninstall script is not mistaken for the installer.
        let no_installer = stored_zip(&[("tools/chocolateyUninstall.ps1", b"x")]);
        assert!(
            pick_embedded(&Zip::new(&no_installer).unwrap())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn dependency_chain_prefers_the_install_package() {
        let nuspec = r#"<package><metadata>
            <dependencies>
              <dependency id="chocolatey-core.extension" version="1.3.3" />
              <dependency id="7zip.install" version="[26.6.0]" />
            </dependencies>
        </metadata></package>"#;
        assert_eq!(dependency_ids(nuspec).len(), 2);
        let bytes = stored_zip(&[("7zip.nuspec", nuspec.as_bytes())]);
        let zip = Zip::new(&bytes).unwrap();
        assert_eq!(next_package(&zip).unwrap().as_deref(), Some("7zip.install"));
    }

    #[test]
    fn package_ids_are_strict() {
        assert!(valid_id("7zip"));
        assert!(valid_id("GoogleChrome"));
        assert!(valid_id("foo.bar-1_2"));
        assert!(!valid_id(""));
        assert!(!valid_id("bad/id"));
        assert!(!valid_id("has space"));
        assert!(!valid_id("../etc/passwd"));
    }

    /// Live check that an embedded installer really lands on disk as a file
    /// Windows can run. Writes to a temp folder, never to Downloads.
    #[test]
    #[ignore = "requires live network"]
    fn live_embedded_installer_is_written_out() {
        let bytes = match resolve("choco:7zip").expect("7zip must resolve") {
            Install::Embedded { bytes, ext } => {
                assert_eq!(ext, ".exe");
                bytes
            }
            Install::Link { url, .. } => panic!("expected an embedded installer, got {url}"),
        };
        let dir = std::env::temp_dir().join("allstore-choco-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = crate::updates_ui::write_package(
            &dir.to_string_lossy(),
            "AllStore 测试包",
            &bytes,
            ".exe",
            None,
        )
        .expect("write");
        let meta = std::fs::metadata(&path).expect("file exists");
        let mut head = [0u8; 2];
        std::io::Read::read_exact(&mut std::fs::File::open(&path).unwrap(), &mut head).unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        assert_eq!(&head, b"MZ", "not a PE file");
        assert!(meta.len() > 500_000, "installer looks truncated");
    }

    /// Live check that the listing answers and resolves like the prototype.
    /// Run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "requires live network"]
    fn live_choco_resolves_an_installer() {
        let mut progress = |_, _| {};
        let list = catalog(&mut progress).expect("feed must answer");
        println!("choco apps={}", list.len());
        assert!(list.len() > 100, "feed returned too few rows");
        assert!(list.iter().all(App::is_lazy_link));
        for spec in ["choco:googlechrome", "choco:7zip"] {
            match resolve(spec) {
                Ok(Install::Link { url, .. }) => println!("{spec} -> {url}"),
                Ok(Install::Embedded { bytes, ext }) => {
                    println!("{spec} -> embedded {ext} {} bytes", bytes.len())
                }
                Err(e) => panic!("{spec}: {e}"),
            }
        }
    }
}
