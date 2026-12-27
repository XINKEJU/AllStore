//! Tencent software center catalog source, with conditional GET support.
use crate::model::App;
use crate::source::{FetchOutcome, TENCENT};

pub const TENCNET_CATEGORIES: [(u32, &str); 18] = [
    (1, "聊天社交"),
    (2, "输入法"),
    (3, "浏览器"),
    (4, "下载工具"),
    (5, "视频软件"),
    (6, "音乐软件"),
    (7, "图片图形"),
    (8, "安全防护"),
    (9, "解压刻录"),
    (10, "系统工具"),
    (11, "驱动工具"),
    (12, "办公教育"),
    (13, "编程软件"),
    (14, "理财金融"),
    (15, "剪辑工具"),
    (16, "游戏"),
    (17, "助手工具"),
    (18, "桌面美化"),
];

const TENCENT_LIST: &str = "https://s.pcmgr.qq.com/tapi/web/softlistcgi.php";

/// Tencent's list endpoint. Fields: `s` id, `sn` name, `ver`, `fs` size,
/// `url` CDN link, `lg` protocol-relative logo, `star` 0-100.
///
/// Conditional variant: when every category endpoint answers 304 we report
/// `NotModified` and the index layer keeps the previous rows untouched.
pub fn fetch_cond() -> Result<FetchOutcome, String> {
    let mut all_not_modified = true;
    let rows = tencent_with(&mut |url| match crate::source::fetch_json_cond(url)? {
        Some(v) => {
            all_not_modified = false;
            Ok(Some(v))
        }
        None => Ok(None),
    })?;
    if all_not_modified && rows.is_empty() {
        return Ok(FetchOutcome::NotModified);
    }
    Ok(FetchOutcome::Fresh(rows, None, None))
}

fn tencent_with(
    get: &mut dyn FnMut(&str) -> Result<Option<serde_json::Value>, String>,
) -> Result<Vec<App>, String> {
    let mut out: Vec<App> = Vec::new();
    let mut failures = 0usize;
    for (cat, label) in TENCNET_CATEGORIES {
        let url = format!("{}?c={}&p=1&n=60&type=0", TENCENT_LIST, cat);
        let v = match get(&url) {
            Ok(Some(v)) => v,
            Ok(None) => continue,
            Err(_) => {
                failures += 1;
                continue;
            }
        };
        for item in v
            .get("list")
            .and_then(|l| l.as_array())
            .into_iter()
            .flatten()
        {
            let text = |k: &str| {
                item.get(k)
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string()
            };
            let name = text("sn");
            let url = text("url");
            if name.is_empty() || !url.starts_with("http") {
                continue;
            }
            let id = item
                .get("s")
                .map(|x| match x {
                    serde_json::Value::Number(n) => n.to_string(),
                    serde_json::Value::String(s) => s.clone(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            if id.is_empty() {
                continue;
            }
            let logo = text("lg");
            let logo = if logo.starts_with("//") {
                Some(format!("https:{}", logo))
            } else if logo.starts_with("http") {
                Some(logo)
            } else {
                None
            };
            let star = item.get("star").and_then(|x| x.as_u64()).unwrap_or(0);
            out.push(App {
                // Prefix keeps the id unique across sources and tells the
                // detail page that no rich detail endpoint exists.
                id: format!("T{}", id),
                name,
                introduction: None,
                desc: Some(format!("腾讯软件中心 · {}", label)),
                version: Some(text("ver")).filter(|v| !v.is_empty()),
                size: Some(text("fs")).filter(|s| !s.is_empty()),
                downloads: None,
                score: (star > 0).then(|| serde_json::json!(format!("{:.1}", star as f64 / 10.0))),
                logo,
                dl_a: Some(url),
                dl_b: None,
                is_advert: None,
                source: Some(TENCENT.into()),
                category: Some(label.to_string()),
                hash: None,
                publisher: None,
                portable: false,
            });
        }
    }
    if out.is_empty() && failures > 0 {
        return Err("列表接口无响应".into());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// GitHub releases — the open-source shelf
// ---------------------------------------------------------------------------
