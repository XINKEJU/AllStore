//! Scoop 主桶（`ScoopInstaller/Main`）作为目录源。
//!
//! Scoop 的清单是逐个应用手写的 JSON，而且它比任何一条商业源都诚实：每个
//! 条目自带**真实下载地址和 SHA-256**，没有中间层、没有跳转页、没有登录墙。
//! 所以这里不需要像 Chocolatey 那样在下载时现去解析包，整桶就是一个 1.2 MB
//! 的归档，拉一次、本地解析、直接得到可下载的行。
//!
//! 一个清单不是一款软件：`hash` 可能是 sha512，`url` 可能是多文件数组，
//! `installer.script` 意味着安装过程是一段只能由 Scoop 执行的 PowerShell，
//! 1010 个条目发放的是 zip（Scoop 解压后做 shim），这些客户端都装不了，直接
//! 不上架。留下来的分成两类：
//!
//! - **安装包**（msi，或名字里带 setup/installer 的 exe）：下载后运行安装。
//! - **便携包**（单文件 CLI，如 `buf.exe`）：运行它只会闪一个控制台，所以
//!   行上带 `portable` 标记，下载完只把文件交到 Downloads，不执行。
//!
//! 清单地址是版本固定的（`…/releases/download/v1.9.0/…`），会随时间失效；
//! 缓存半天下架重取一次，失效的条目由启动时的链接巡检摘掉，和别的源一样。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::App;

pub const NAME: &str = "Scoop";

/// GitHub 打好的分支归档，比逐个取 1700 个 JSON 便宜得多。
const SNAPSHOT: &str = "https://github.com/ScoopInstaller/Main/archive/refs/heads/master.zip";
/// 归档实测 1.2 MB；上限留足余量，也挡住 CDN 的意外返回。
const MAX_SNAPSHOT: u64 = 48 * 1024 * 1024;
const TTL: u64 = 12 * 3600;

/// 清单里描述一次下载所需的最小信息。
struct Parsed {
    name: String,
    version: Option<String>,
    url: String,
    hash: String,
    portable: bool,
    intro: Option<String>,
    category: &'static str,
    homepage: Option<String>,
}

/// A manifest's `homepage` is the vendor's site; `/favicon.ico` is the one icon
/// every site is expected to serve. The icon pipeline already caches failures,
/// so a site without one falls back to the monogram and is never asked twice.
fn favicon(homepage: &str) -> Option<String> {
    let rest = homepage
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(homepage);
    let host = rest.split('/').next()?.trim();
    if host.is_empty() || !host.contains('.') || host.contains(' ') {
        return None;
    }
    Some(format!("https://{host}/favicon.ico"))
}

/// 清单解析结果转成一张卡片。
fn row(p: Parsed) -> App {
    let kind = if p.portable { "便携包" } else { "安装包" };
    let desc = match p.intro.as_deref() {
        Some(i) if !i.is_empty() => format!("{kind} · {i}"),
        _ => format!("开源软件 · {kind}"),
    };
    App {
        // 前缀让 id 跨源唯一，也说明这个地址来自 Scoop 清单而非门户目录。
        id: format!("scoop:{}", p.name),
        name: p.name,
        introduction: p.intro,
        desc: Some(desc),
        version: p.version,
        size: None,
        downloads: None,
        score: None,
        // 清单不带图标。官网首页的 favicon 是唯一能推断出来的官方图标；
        // 没有 homepage 的条目仍回退到按名称配色的字标。
        logo: p.homepage.as_deref().and_then(favicon),
        dl_a: Some(p.url),
        dl_b: None,
        is_advert: None,
        source: Some(NAME.into()),
        category: Some(p.category.to_string()),
        hash: Some(p.hash),
        publisher: None,
        portable: p.portable,
    }
}

/// 一个清单 → 一张卡片，或者在它无法被这个客户端安装时返回 `None`。
///
/// 只做纯粹的判断，不碰网络，所以每一种「装不了」的情形都能在测试里钉住。
fn parse(name: &str, json: &str) -> Option<Parsed> {
    let v: Value = serde_json::from_str(json).ok()?;

    // Scoop 专属的安装方式：定制 PowerShell、依赖别的包、PS 模块。这些不是
    // 一个地址能表达的东西，装作能装只会让用户点到一个必然失败的行。
    if non_empty(&v, &["installer", "script"]) || non_empty(&v, &["psmodule"]) {
        return None;
    }
    if v.get("depends").is_some_and(not_empty) {
        return None;
    }

    // 64 位优先（x64 上跑不了 arm64），其次无架构区分的默认地址。
    let arch = v.get("architecture");
    let (url, hash) = ["64bit", "32bit"]
        .into_iter()
        .find_map(|key| arch.and_then(|a| a.get(key)).and_then(pair))
        .or_else(|| pair(&v))?;

    let url = strip_fragment(&url);
    let ext = extension(&url)?;
    if !matches!(ext.as_str(), "exe" | "msi") || !url.starts_with("https://") {
        return None;
    }
    // 只有 sha256 能直接喂给现有的校验器；sha512/非 64 位长度的条目跳过。
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    let intro = v
        .get("description")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| clip(&s, 90));
    let version = v
        .get("version")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // 一个 exe 是安装包还是便携工具，清单本身不标：`bin` 说明 Scoop 要把这些
    // 可执行文件 shim 进 PATH（解压即用），文件名带 setup/installer 才是安装
    // 程序。其余一律按便携处理——多标一个便携包只是少一次「安装」按钮，标错
    // 成安装包却会真的执行一个 CLI。
    let portable = match ext.as_str() {
        "msi" => false,
        _ => {
            let shimmed = v.get("bin").is_some_and(not_empty);
            shimmed || !looks_like_installer(&url)
        }
    };

    let hay = format!("{name} {}", intro.as_deref().unwrap_or(""));
    let homepage = v.get("homepage").and_then(single).or_else(|| {
        v.get("homepage")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    Some(Parsed {
        name: name.to_string(),
        version,
        hash,
        portable,
        intro,
        category: crate::classify::category(&hay),
        url,
        homepage,
    })
}

/// `url` + `hash` 成对取出。两者必须同时是一元或同为单值：多文件包（`url`
/// 是数组）需要配套的多个摘要，客户端装不了。
fn pair(v: &Value) -> Option<(String, String)> {
    let url = single(v.get("url")?)?;
    let hash = single(v.get("hash")?)?;
    Some((url, hash))
}

fn single(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Array(a) if a.len() == 1 => a[0].as_str().map(|s| s.trim().to_string()),
        _ => None,
    }
}

/// Scoop 的 `url` 允许在 `#` 后面写运行时的文件名（`…/agg.exe#/agg.exe`），
/// 那一截不是地址的一部分。
fn strip_fragment(url: &str) -> String {
    url.split('#').next().unwrap_or(url).trim().to_string()
}

/// 扩展名统一小写：CDN 上的文件名大小写不一致（`.MSI`、`.Exe` 都有），
/// 按原样比较会静默漏掉一整批包。
fn extension(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let file = path.rsplit('/').next()?;
    let (stem, ext) = file.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

fn looks_like_installer(url: &str) -> bool {
    let file = url.rsplit('/').next().unwrap_or(url).to_ascii_lowercase();
    ["setup", "install", "installer"]
        .iter()
        .any(|w| file.contains(w))
}

fn non_empty(v: &Value, path: &[&str]) -> bool {
    path.iter()
        .try_fold(v, |cur, key| cur.get(*key))
        .is_some_and(not_empty)
}

fn not_empty(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

/// 描述截断到一句能进卡片的话，按字符而不是字节切，免得把中文劈成半个。
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// 从整桶归档里挑出所有能上架的条目。
fn shelves(data: &[u8], progress: &mut (dyn FnMut(usize, usize) + Send)) -> Vec<App> {
    let Ok(zip) = crate::zip::Zip::new(data) else {
        crate::net::log("SCOOP archive is not a zip");
        return Vec::new();
    };
    // 归档里的一切都在 `Main-master/bucket/` 下；其余是 README、CI 配置之类。
    let manifests: Vec<&crate::zip::ZipEntry> = zip
        .entries
        .iter()
        .filter(|e| e.name.contains("/bucket/") && e.name.ends_with(".json"))
        .collect();
    let total = manifests.len();
    let mut rows = Vec::with_capacity(total / 4);
    for (i, entry) in manifests.iter().enumerate() {
        if i.is_multiple_of(64) {
            progress(i, total);
        }
        let Some(stem) = entry
            .name
            .rsplit('/')
            .next()
            .and_then(|f| f.strip_suffix(".json"))
        else {
            continue;
        };
        let Ok(text) = zip.read_text(entry) else {
            continue;
        };
        if let Some(p) = parse(stem, &text) {
            rows.push(row(p));
        }
    }
    progress(total, total);
    crate::net::log(&format!(
        "SCOOP parsed manifests={} installable={}",
        total,
        rows.len()
    ));
    rows
}

// ---------------------------------------------------------------------------
// 缓存
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct Shelf {
    saved_at: u64,
    apps: Vec<App>,
}

fn cache_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("scoop.json"))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn load_cache() -> Option<(u64, Vec<App>)> {
    if crate::db::ready()
        && let Some((ts, payload)) = crate::db::shelf_load(NAME)
        && let Ok(shelf) = serde_json::from_value::<Shelf>(payload)
    {
        return Some((shelf.saved_at.max(ts), shelf.apps));
    }
    let path = cache_path()?;
    let shelf: Shelf = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Some((shelf.saved_at, shelf.apps))
}

fn save_cache(apps: &[App]) {
    let shelf = Shelf {
        saved_at: now(),
        apps: apps.to_vec(),
    };
    if let Ok(v) = serde_json::to_value(&shelf) {
        crate::db::shelf_save(NAME, &v);
    }
    let Some(path) = cache_path() else { return };
    if let Ok(json) = serde_json::to_string(&shelf) {
        crate::persist::atomic_write(&path, &json);
    }
}

/// Older snapshots baked the package manager's name into the card subtitle,
/// which meant nothing to someone who just wants the app. Strip it on the way
/// out of the cache so an update is not required to fix the label.
fn plain(mut apps: Vec<App>) -> Vec<App> {
    for a in &mut apps {
        if let Some(d) = &mut a.desc {
            for (from, to) in [
                ("Scoop 安装包 · ", "安装包 · "),
                ("Scoop 便携包 · ", "便携包 · "),
            ] {
                if let Some(rest) = d.strip_prefix(from) {
                    *d = format!("{to}{rest}");
                    break;
                }
            }
        }
    }
    apps
}

/// 已上架的行。冷启动返回空，由 [`refresh`] 在后台补上。
pub fn cached() -> Vec<App> {
    load_cache()
        .map(|(_, apps)| plain(apps))
        .unwrap_or_default()
}

/// 缓存是否还在有效期内。过期后仍然用旧行铺第一屏，只是会顺手重取。
pub fn is_fresh() -> bool {
    load_cache()
        .is_some_and(|(saved_at, apps)| !apps.is_empty() && now().saturating_sub(saved_at) < TTL)
}

/// 下载整桶、解析、落盘。只在后台线程调用。
pub fn refresh(progress: &mut (dyn FnMut(usize, usize) + Send)) -> Result<Vec<App>, String> {
    let bytes = crate::net::fetch_binary_limited(SNAPSHOT, MAX_SNAPSHOT)
        .map_err(|e| format!("无法获取 Scoop 清单归档：{}", e))?;
    let rows = shelves(&bytes, progress);
    if rows.is_empty() {
        return Err("Scoop 清单归档里没有可安装的条目".into());
    }
    save_cache(&rows);
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(extra: &str) -> String {
        format!("{{\"version\": \"1.0\", \"description\": \"A tool\", {extra}}}")
    }

    #[test]
    fn a_manifest_homepage_supplies_the_icon() {
        let json = manifest(
            "\"url\": \"https://example.org/tool-1.0-x64.msi\", \
             \"homepage\": \"https://tool.example.org/docs/\", \
             \"hash\": \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
        );
        let p = parse("tool", &json).expect("installable");
        assert_eq!(
            p.homepage.as_deref(),
            Some("https://tool.example.org/docs/")
        );
        assert_eq!(
            row(p).logo.as_deref(),
            Some("https://tool.example.org/favicon.ico")
        );
    }

    #[test]
    fn a_plain_msi_becomes_an_installer_row() {
        let json = manifest(
            "\"url\": \"https://example.org/tool-1.0-x64.msi\", \
             \"hash\": \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
        );
        let p = parse("tool", &json).expect("installable");
        assert_eq!(p.url, "https://example.org/tool-1.0-x64.msi");
        assert!(!p.portable);
        assert_eq!(p.category, "系统工具");
    }

    /// 便携包的判据是「Scoop 要 shim 它」，不是文件大小或后缀：`buf.exe`
    /// 运行一次只会打印帮助，标成安装包会让「安装」按钮真的执行它。
    #[test]
    fn shimmed_binaries_are_marked_portable() {
        let json = manifest(
            "\"url\": \"https://example.org/buf.exe\", \
             \"bin\": [\"buf.exe\"], \
             \"hash\": \"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"",
        );
        let p = parse("buf", &json).expect("installable");
        assert!(p.portable);
        assert!(row(p).portable);
    }

    #[test]
    fn setup_executables_are_installers() {
        let json = manifest(
            "\"url\": \"https://example.org/Graphviz-12.0-win64.exe\", \
             \"hash\": \"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc\"",
        );
        // 名字里没有 setup/install，也没有 bin：按便携处理（运行即用）。
        assert!(parse("graphviz", &json).unwrap().portable);

        let json = manifest(
            "\"url\": \"https://example.org/Graphviz-install-12.0.exe\", \
             \"hash\": \"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc\"",
        );
        assert!(!parse("graphviz", &json).unwrap().portable);
    }

    /// 64 位地址和它自己的摘要成对取出，绝不能按距离去猜。
    #[test]
    fn the_64_bit_build_keeps_its_own_digest() {
        let json = manifest(
            "\"architecture\": {\
               \"32bit\": {\"url\": \"https://example.org/tool-x86.msi\", \
                          \"hash\": \"1111111111111111111111111111111111111111111111111111111111111111\"}, \
               \"64bit\": {\"url\": \"https://example.org/tool-x64.msi\", \
                          \"hash\": \"2222222222222222222222222222222222222222222222222222222222222222\"}}",
        );
        let p = parse("tool", &json).unwrap();
        assert_eq!(p.url, "https://example.org/tool-x64.msi");
        assert!(p.hash.starts_with("2222"));
    }

    /// 归档、多文件、脚本安装、依赖包：都不是这个客户端能装的东西。
    #[test]
    fn packages_we_cannot_install_stay_off_the_shelf() {
        let hash = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
        for json in [
            // zip：Scoop 解压后做 shim
            manifest(&format!(
                "\"url\": \"https://example.org/t.zip\", \"hash\": \"{hash}\""
            )),
            // 多文件
            manifest(&format!(
                "\"url\": [\"https://example.org/a.exe\", \"https://example.org/b.exe\"], \"hash\": \"{hash}\""
            )),
            // Scoop 专属安装脚本
            manifest(&format!(
                "\"url\": \"https://example.org/a.exe\", \"hash\": \"{hash}\", \
                 \"installer\": {{\"script\": [\"setup.ps1\"]}}"
            )),
            // 依赖别的包
            manifest(&format!(
                "\"url\": \"https://example.org/a.exe\", \"hash\": \"{hash}\", \
                 \"depends\": [\"extras/vcredist\"]"
            )),
            // sha512
            manifest("\"url\": \"https://example.org/a.exe\", \"hash\": \"abcd\""),
            // 明文 http
            manifest(&format!(
                "\"url\": \"http://example.org/a.exe\", \"hash\": \"{hash}\""
            )),
        ] {
            assert!(parse("x", &json).is_none(), "should be skipped: {json}");
        }
    }

    #[test]
    fn the_runtime_fragment_is_not_part_of_the_address() {
        let json = manifest(
            "\"url\": \"https://example.org/agg-x86_64.exe#/agg.exe\", \
             \"hash\": \"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\"",
        );
        let p = parse("agg", &json).unwrap();
        assert_eq!(p.url, "https://example.org/agg-x86_64.exe");
        assert_eq!(extension(&p.url).as_deref(), Some("exe"));
        // CDN 上大小写不一致，读取时统一掉。
        assert_eq!(extension("https://e.org/Setup.MSI").as_deref(), Some("msi"));
    }

    #[test]
    fn long_descriptions_are_cut_on_a_character_boundary() {
        let s = "一二三四五六七八九十".repeat(12);
        let cut = clip(&s, 20);
        assert_eq!(cut.chars().count(), 20);
        assert!(cut.ends_with('…'));
    }

    /// 联网：拉一次真归档，确认解析率与实测相符（345 / 1732）。
    #[test]
    #[ignore]
    fn live_snapshot_yields_installable_rows() {
        let bytes = crate::net::fetch_binary_limited(SNAPSHOT, MAX_SNAPSHOT).unwrap();
        let rows = shelves(&bytes, &mut |_, _| {});
        let portable = rows.iter().filter(|a| a.portable).count();
        println!(
            "scoop rows={} portable={} installers={}",
            rows.len(),
            portable,
            rows.len() - portable
        );
        assert!(rows.len() > 300, "expected the measured ~345 rows");
        assert!(portable > 200);
        assert!(
            rows.iter()
                .all(|a| a.hash.as_deref().is_some_and(|h| h.len() == 64))
        );
        assert!(rows.iter().any(|a| a.name == "7zip"));
    }
}
