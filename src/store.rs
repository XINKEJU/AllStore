//! Microsoft Store as a catalog source.
//!
//! The Store's own edge endpoint answers a keyword search with the same rows
//! the Store app shows: product id, title, publisher, official logo, price and
//! a rating. Two things make it worth carrying:
//!
//! * **Trust.** Every row is a package Microsoft distributes and signs. There
//!   is no third-party mirror in the chain, which is exactly what "do not hand
//!   me a repacked installer" means.
//! * **Reach.** The Store carries thousands of titles the Chinese download
//!   portals never list.
//!
//! Rows split by product id. `XP…` are Win32 manifests: those resolve to a
//! plain vendor installer with a SHA-256 through [`crate::msstore`], so the
//! normal download path handles them. `9…` are MSIX packages, which only the
//! Store client may install — the card opens the product page instead of
//! pretending to download something we cannot run.
//!
//! The endpoint starts answering with empty pages when it is hammered, so the
//! shelf is fetched a page at a time, never in parallel, and kept on disk for
//! half a day: one slow refresh, then instant starts.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::App;
use crate::net;

pub const NAME: &str = "微软商店";

const HOST: &str = "https://storeedgefd.dsx.mp.microsoft.com";
const UA: &str = "WindowsStore/22303.1401.2.0";
/// Pages per query. 20 rows come back per page; three pages mostly repeat the
/// same long tail under different ranks.
const PAGES: usize = 2;
/// A Store shelf does not change hour to hour, and the whole fetch is ~45
/// requests, so half a day is the right trade against launch bandwidth.
const TTL: u64 = 12 * 3600;

struct Query {
    text: &'static str,
    /// Category in the sidebar's vocabulary — one of the `CATEGORIES` aliases,
    /// so these rows join the right page without another request.
    category: &'static str,
}

/// Keyword per shelf. Both languages are used: the endpoint matches titles in
/// the market's language, and an English keyword still finds the international
/// releases that Chinese users install anyway.
const QUERIES: &[Query] = &[
    Query {
        text: "聊天",
        category: "聊天社交",
    },
    Query {
        text: "messenger",
        category: "聊天社交",
    },
    Query {
        text: "浏览器",
        category: "浏览器",
    },
    Query {
        text: "browser",
        category: "浏览器",
    },
    Query {
        text: "视频播放器",
        category: "视频软件",
    },
    Query {
        text: "音乐播放器",
        category: "音乐软件",
    },
    Query {
        text: "photo editor",
        category: "图片图形",
    },
    Query {
        text: "视频剪辑",
        category: "剪辑工具",
    },
    Query {
        text: "office",
        category: "办公教育",
    },
    Query {
        text: "pdf",
        category: "办公教育",
    },
    Query {
        text: "笔记",
        category: "办公教育",
    },
    Query {
        text: "developer tools",
        category: "编程软件",
    },
    Query {
        text: "代码编辑器",
        category: "编程软件",
    },
    Query {
        text: "压缩软件",
        category: "系统工具",
    },
    Query {
        text: "文件管理",
        category: "系统工具",
    },
    Query {
        text: "file manager",
        category: "系统工具",
    },
    Query {
        text: "游戏",
        category: "游戏",
    },
    Query {
        text: "game",
        category: "游戏",
    },
    Query {
        text: "AI 助手",
        category: "助手工具",
    },
    Query {
        text: "chatbot",
        category: "助手工具",
    },
    Query {
        text: "记账",
        category: "理财金融",
    },
    Query {
        text: "finance",
        category: "理财金融",
    },
];

fn headers() -> [(&'static str, String); 2] {
    [("User-Agent", UA.into()), ("Accept", "*/*".into())]
}

/// (locale, market) as Windows spells them: `zh-CN` / `CN`. Taken from the
/// user's own regional settings — asking a Russian machine for the Chinese
/// shelf would list products its Store client then refuses to install.
fn region() -> (String, String) {
    let locale = reg_string(r"Control Panel\International", "LocaleName")
        .filter(|s| s.len() >= 2)
        .unwrap_or_else(|| "en-US".into());
    let market = reg_string(r"Control Panel\International\Geo", "Name")
        .filter(|s| s.len() == 2)
        .or_else(|| {
            locale
                .rsplit('-')
                .next()
                .filter(|c| c.len() == 2)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "US".into());
    (locale, market.to_uppercase())
}

fn reg_string(subkey: &str, name: &str) -> Option<String> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::HSTRING;
    unsafe {
        let key = HSTRING::from(subkey);
        let value = HSTRING::from(name);
        let mut size = 0u32;
        let rc = RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            &value,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        );
        if rc.is_err() || !(4..=4096).contains(&size) {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        let rc = RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            &value,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            Some(&mut size),
        );
        if rc.is_err() {
            return None;
        }
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]).trim().to_string())
    }
}

/// Rows from the shelf already on disk, when it is still fresh. This is what
/// the catalog merge uses: the live fetch is far too slow to sit in front of
/// the window, so it runs separately and the page picks the rows up when they
/// land (`app::merge_store_shelf`).
pub fn cached() -> Vec<App> {
    match load_cache() {
        Some((saved_at, apps)) if now().saturating_sub(saved_at) < TTL => apps,
        _ => Vec::new(),
    }
}

pub fn is_fresh() -> bool {
    load_cache()
        .is_some_and(|(saved_at, apps)| !apps.is_empty() && now().saturating_sub(saved_at) < TTL)
}

/// The whole Store shelf: cached, then fetched one query at a time.
pub fn catalog(progress: &mut dyn FnMut(usize, usize)) -> Result<Vec<App>, String> {
    if let Some((saved_at, apps)) = load_cache()
        && now().saturating_sub(saved_at) < TTL
        && !apps.is_empty()
    {
        net::log(&format!("STORE cache apps={}", apps.len()));
        return Ok(apps);
    }
    let (locale, market) = region();
    let mut out: Vec<App> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut failures = 0usize;
    let mut empty = 0usize;
    for (i, q) in QUERIES.iter().enumerate() {
        progress(i + 1, QUERIES.len());
        let rows = search(q.text, &locale, &market);
        if rows.is_empty() {
            // Empty answer under load is the endpoint's rate limiter, not a
            // category with no apps: one slow retry, then move on.
            std::thread::sleep(std::time::Duration::from_millis(700));
            failures += 1;
            continue;
        }
        let mut added = 0usize;
        for item in rows {
            let Some(app) = parse(&item, q.category) else {
                continue;
            };
            if seen.insert(app.id.clone()) {
                out.push(app);
                added += 1;
            }
        }
        if added == 0 {
            empty += 1;
        }
    }
    if out.is_empty() {
        return Err(if failures > 0 {
            "商店接口没有响应".into()
        } else {
            "商店没有返回应用".to_string()
        });
    }
    net::log(&format!(
        "STORE fetched apps={} queries={} empty={} failed={} market={}",
        out.len(),
        QUERIES.len(),
        empty,
        failures,
        market
    ));
    save_cache(&out);
    Ok(out)
}

/// One query, following `NextUri` for `PAGES` pages.
fn search(keyword: &str, locale: &str, market: &str) -> Vec<Value> {
    let mut url = format!(
        "{HOST}/v9.0/search?appVersion=22303.1401.2.0&market={}&locale={}&deviceFamily=Windows.Desktop&query={}",
        market,
        locale,
        crate::model::urlencode(keyword)
    );
    let mut out: Vec<Value> = Vec::new();
    for _ in 0..PAGES {
        let Ok(v) = net::get_json_with(&url, &headers()) else {
            break;
        };
        let payload = v.get("Payload");
        if let Some(list) = payload
            .and_then(|p| p.get("SearchResults"))
            .and_then(Value::as_array)
        {
            out.extend(list.iter().cloned());
        }
        match payload
            .and_then(|p| p.get("NextUri"))
            .and_then(Value::as_str)
            .filter(|s| s.starts_with('/'))
        {
            Some(next) => url = format!("{HOST}{next}"),
            None => break,
        }
    }
    out
}

fn parse(item: &Value, category: &str) -> Option<App> {
    let pid = item.get("ProductId")?.as_str()?.trim();
    let title = item.get("Title")?.as_str()?.trim();
    if pid.is_empty() || title.is_empty() {
        return None;
    }
    // Paid titles are useless here: payment happens inside the Store client,
    // and a "获取" button that ends in a paywall is worse than no row.
    if item.get("Price").and_then(Value::as_f64).unwrap_or(0.0) > 0.0 {
        return None;
    }
    let publisher = item
        .get("PublisherName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let logo = item
        .get("Images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|i| i.get("ImageType").and_then(Value::as_str) == Some("logo"))
        .and_then(|i| i.get("Url"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let rating = item.get("AverageRating").and_then(Value::as_f64);
    let introduction = item
        .get("Description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // `XP…` ids are Win32 manifests that resolve to a vendor installer with a
    // hash; `9…` ids are MSIX packages only the Store client can install.
    let link = if pid.to_ascii_uppercase().starts_with("XP") {
        format!("ms:{pid}")
    } else {
        format!("store:{pid}")
    };
    Some(App {
        id: format!("S{pid}"),
        name: title.to_string(),
        introduction,
        desc: Some(if publisher.is_empty() {
            format!("微软商店 · {category}")
        } else {
            format!("微软商店 · {publisher}")
        }),
        version: None,
        size: None,
        // Ratings are not installs; the card would mislabel them.
        downloads: None,
        score: rating.map(|r| serde_json::json!(format!("{r:.1}"))),
        logo,
        dl_a: Some(link),
        dl_b: None,
        is_advert: None,
        source: Some(NAME.into()),
        category: Some(category.to_string()),
        hash: None,
        publisher: None,
        portable: false,
    })
}

// ---------------------------------------------------------------------------
// Disk cache
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct Shelf {
    saved_at: u64,
    apps: Vec<App>,
}

fn cache_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("store.json"))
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
        && let Ok(s) = serde_json::from_value::<Shelf>(payload)
    {
        return Some((s.saved_at.max(ts), s.apps));
    }
    let p = cache_path()?;
    let s: Shelf = serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()?;
    Some((s.saved_at, s.apps))
}

fn save_cache(apps: &[App]) {
    let shelf = Shelf {
        saved_at: now(),
        apps: apps.to_vec(),
    };
    if let Ok(v) = serde_json::to_value(&shelf) {
        crate::db::shelf_save(NAME, &v);
    }
    let Some(p) = cache_path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string(&shelf) {
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

// ---------------------------------------------------------------------------
// Store page
// ---------------------------------------------------------------------------

/// Open the product page in the Store client. This is the only honest way to
/// install an MSIX row: the signed package is fetched by the Store itself.
pub fn open_page(product_id: &str) -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, w};
    if !product_id.bytes().all(|b| b.is_ascii_alphanumeric())
        || product_id.len() < 8
        || product_id.len() > 32
    {
        return Err(format!("无法识别的商店 ID：{product_id}"));
    }
    let url = HSTRING::from(format!("ms-windows-store://pdp/?ProductId={product_id}"));
    // ShellExecuteW returns a value > 32 on success.
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &url,
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if r.0 as isize > 32 {
        Ok(())
    } else {
        Err("系统没有注册微软商店".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(pid: &str, title: &str, price: f64) -> Value {
        serde_json::json!({
            "ProductId": pid,
            "Title": title,
            "Price": price,
            "PublisherName": "Example Ltd.",
            "AverageRating": 4.25,
            "Images": [{"ImageType": "logo", "Url": "https://img/x.png"}],
            "Description": "说明"
        })
    }

    #[test]
    fn win32_ids_resolve_to_a_vendor_installer() {
        let a = parse(&item("XP8BSBGQW2DKS0", "PotPlayer", 0.0), "视频软件").expect("row");
        assert_eq!(a.id, "SXP8BSBGQW2DKS0");
        assert_eq!(a.dl_a.as_deref(), Some("ms:XP8BSBGQW2DKS0"));
        assert!(a.is_lazy_link());
        assert_eq!(a.category.as_deref(), Some("视频软件"));
        assert_eq!(a.score_text(), "4.2");
    }

    #[test]
    fn msix_ids_open_the_store_page() {
        let a = parse(&item("9NKSQGP7F2NH", "WhatsApp", 0.0), "聊天社交").expect("row");
        assert_eq!(a.dl_a.as_deref(), Some("store:9NKSQGP7F2NH"));
        assert!(a.is_lazy_link());
    }

    #[test]
    fn paid_rows_stay_out_of_a_free_store() {
        assert!(parse(&item("9NKSQGP7F2NH", "Paid App", 12.0), "游戏").is_none());
    }

    #[test]
    fn rows_without_identity_are_dropped() {
        assert!(parse(&item("", "No id", 0.0), "游戏").is_none());
        assert!(parse(&item("9NKSQGP7F2NH", "  ", 0.0), "游戏").is_none());
    }

    #[test]
    fn region_falls_back_to_a_usable_pair() {
        let (locale, market) = region();
        assert!(
            locale.contains('-'),
            "locale must look like xx-YY: {locale}"
        );
        assert_eq!(market.len(), 2, "market must be a two-letter code");
    }
}
