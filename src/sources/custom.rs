//! User-defined JSON feed source.
use crate::model::App;
use crate::source::{CustomSource, FetchOutcome};

pub fn fetch_cond(src: &CustomSource) -> Result<crate::source::FetchOutcome, String> {
    let Some(v) = crate::source::fetch_json_cond(&src.url)? else {
        return Ok(FetchOutcome::NotModified);
    };
    Ok(FetchOutcome::Fresh(
        parse_custom_rows(v, &src.name)?,
        None,
        None,
    ))
}

fn parse_custom_rows(v: serde_json::Value, name: &str) -> Result<Vec<App>, String> {
    let arr = v
        .as_array()
        .cloned()
        .or_else(|| v.get("apps").and_then(|a| a.as_array()).cloned())
        .ok_or_else(|| "不是数组格式".to_string())?;
    let mut out = Vec::new();
    for item in arr {
        let Some(a) = parse_custom(&item, name) else {
            continue;
        };
        out.push(a);
    }
    if out.is_empty() {
        return Err("没有可用条目".into());
    }
    Ok(out)
}

pub fn parse_custom(item: &serde_json::Value, source: &str) -> Option<App> {
    let text = |k: &str| {
        item.get(k)
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
    };
    let name = text("name").filter(|s| !s.is_empty())?;
    let url = text("url")
        .or_else(|| text("download"))
        // `ms:PRODUCTID` is a lazy link: the Store manifest is resolved only
        // when the user downloads, so the card itself needs no live URL.
        .filter(|u| {
            u.starts_with("http") || (u.starts_with("ms:") && crate::msstore::valid_id(u))
        })?;
    let id = format!(
        "C{}",
        item.get("id")
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{:x}", hash(&format!("{}|{}", source, name))))
    );
    Some(App {
        id,
        name,
        introduction: None,
        desc: text("desc").or_else(|| text("description")),
        version: text("version"),
        size: text("size"),
        downloads: text("downloads"),
        score: item.get("score").cloned(),
        logo: text("logo").filter(|l| l.starts_with("http")),
        dl_a: Some(url),
        dl_b: None,
        is_advert: None,
        source: Some(source.to_string()),
        category: text("category").map(|c| {
            if crate::app::CATEGORIES
                .iter()
                .any(|item| item.aliases.contains(&c.as_str()))
            {
                c
            } else {
                crate::classify::category(&format!(
                    "{} {}",
                    item.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    c
                ))
                .to_string()
            }
        }),
        // A malformed digest is ignored (the file is simply not verified)
        // instead of making every download from the feed fail forever.
        hash: item
            .get("hash")
            .or_else(|| item.get("sha256"))
            .or_else(|| item.get("sha256sum"))
            .and_then(|v| v.as_str())
            .and_then(crate::hash::normalize),
        // A custom feed may name the vendor; when it does, a stale digest can
        // be settled by the file's signature instead of failing the download.
        publisher: text("publisher")
            .or_else(|| text("author"))
            .or_else(|| text("vendor")),
        portable: false,
    })
}

pub fn hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
