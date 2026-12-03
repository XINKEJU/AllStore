//! `allstore.exe --check-updates`: one silent pass for the scheduled task.
//!
//! Same check the Updates page runs, minus the window: refresh the cache, move
//! the shortcut/taskbar badges, and toast only when a *new* update row appeared.
//! The task fires every six hours, so the toast must not repeat the same list
//! forever — a user who ignores one update should not be told again at noon.

use std::collections::HashSet;

use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
use windows::core::w;

/// Returns a process exit code. `schtasks` records the last one, which makes a
/// failing check visible in Task Scheduler instead of silently doing nothing.
pub fn run_update_check() -> i32 {
    if gui_open() {
        // The open window owns the badge and the cache; a second writer would
        // race it for both.
        crate::net::log("UPDATE skip: window is open");
        return 0;
    }
    crate::toast::init();
    let token = match crate::net::register() {
        Ok(t) => t,
        Err(e) => {
            crate::net::log(&format!("UPDATE headless register failed: {e}"));
            return 1;
        }
    };
    let cache = crate::update::load_cache();
    let result = match crate::update::check(&token, &mut |_, _| {}) {
        Ok(r) => r,
        Err(e) => {
            crate::net::log(&format!("UPDATE headless check failed: {e}"));
            return 1;
        }
    };
    let items: Vec<_> = result
        .items
        .into_iter()
        .filter(|i| !cache.ignored.contains(&i.soft_id))
        .collect();
    let known: HashSet<&str> = cache.items.iter().map(|i| i.soft_id.as_str()).collect();
    let fresh = items
        .iter()
        .filter(|i| !known.contains(i.soft_id.as_str()))
        .count();
    let n = items.len();

    crate::update::save_cache(&crate::update::Cache {
        checked_at: crate::update::now(),
        items,
        ignored: cache.ignored,
        ignored_items: cache.ignored_items,
        catalog: result.catalog,
    });
    crate::net::log(&format!("UPDATE headless done n={n} fresh={fresh}"));

    let Ok(exe) = std::env::current_exe() else {
        return 0;
    };
    if n == 0 {
        crate::badge::install(0, None, &exe);
    } else if let Some(art) = crate::badge::build(n as u32, crate::app::BRAND_ICON_PNG) {
        crate::badge::install(n as u32, Some(&art.ico), &exe);
        // No taskbar in this process; the HICON would only leak.
        if let Some(icon) = art.overlay {
            crate::badge::destroy_icon(icon);
        }
        if fresh > 0 {
            let body = if fresh == n {
                format!("发现 {n} 个可更新应用，红点已标在桌面图标上")
            } else {
                format!("新增 {fresh} 个可更新应用，共 {n} 个待更新")
            };
            crate::toast::notify("发现软件更新", &body);
        }
    }
    0
}

fn gui_open() -> bool {
    unsafe { matches!(FindWindowW(w!("AllStoreWindow"), None), Ok(h) if !h.is_invalid()) }
}
