//! Lenovo store catalog source.
use crate::model::App;
use crate::net;
use crate::source::LENOVO;

pub fn fetch(token: &str) -> Result<Vec<App>, String> {
    let groups = net::classes(token)?;
    let mut targets: Vec<(String, String)> = vec![("soft".into(), "-1".into())];
    if let Some(g) = groups.iter().find(|g| g.code == "soft") {
        // The six categories used to stop at 音乐软件. PDFgear lives under
        // 办公教育, Notepad-- and 微信开发者工具 under 编程软件 — all public
        // rows, just further down the sidebar. Walk the whole tree; batches
        // of four keep the extra requests off the startup critical path.
        for c in &g.list {
            if c.name == "全部" || c.id.is_empty() {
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
                .map(|(code, id)| scope.spawn(move || net::class_apps(token, code, id, 60)))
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
    if out.is_empty() && failures > 0 {
        return Err("目录接口无响应".into());
    }
    for a in &mut out {
        a.source = Some(LENOVO.into());
    }
    Ok(out)
}
