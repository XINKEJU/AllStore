//! `allstore.exe --check-updates`: one silent pass for the scheduled task.
//!
//! Same check the Updates page runs, minus the window: refresh the cache, move
//! the shortcut/taskbar badges, and toast only when a *new* update row appeared.
//! The task also fires when Windows reports a new network connection, so the
//! pass has to decide quickly whether it is worth starting at all: an offline
//! laptop should cost nothing, and 23:00–07:00 is quiet time unless the user
//! asks for a check by hand (`--force`).

use std::collections::HashSet;

use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
use windows::core::w;

/// Quiet window, local time. 23:00–06:59 inclusive of the start hour; the task
/// itself can still fire, it just exits in a few milliseconds.
const QUIET_FROM: u16 = 23;
const QUIET_UNTIL: u16 = 7;

/// Returns a process exit code. `schtasks` records the last one, which makes a
/// failing check visible in Task Scheduler instead of silently doing nothing.
pub fn run_update_check(force: bool) -> i32 {
    if gui_open() {
        // The open window owns the badge and the cache; a second writer would
        // race it for both.
        crate::net::log("UPDATE skip: window is open");
        return 0;
    }
    let settings = crate::source::load_settings();
    if !force && settings.quiet_hours && quiet_now() {
        crate::net::log("UPDATE skip: quiet hours");
        return 0;
    }
    if !crate::net::online() {
        // Cheaper and quieter than waiting out a DHCP-less link: no socket, no
        // toast, badge stays as it was.
        crate::net::log("UPDATE skip: no network");
        return 0;
    }
    crate::toast::init();
    let token = match crate::net::register() {
        Ok(t) => t,
        Err(e) => {
            crate::net::error(&format!("UPDATE headless register failed: {e}"));
            return 1;
        }
    };
    let cache = crate::update::load_cache();
    let result = match crate::update::check(&token, &mut |_, _| {}) {
        Ok(r) => r,
        Err(e) => {
            crate::net::error(&format!("UPDATE headless check failed: {e}"));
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

/// Local hour, 0–23. `GetLocalTime` follows the same DST rules as the clock in
/// the corner of the screen, which is the one the quiet window promises.
fn quiet_now() -> bool {
    let now = unsafe { GetLocalTime() };
    is_quiet_hour(now.wHour)
}

fn is_quiet_hour(hour: u16) -> bool {
    !(QUIET_UNTIL..QUIET_FROM).contains(&hour)
}

fn gui_open() -> bool {
    unsafe { matches!(FindWindowW(w!("AllStoreWindow"), None), Ok(h) if !h.is_invalid()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_window_is_the_night_shift() {
        assert!(is_quiet_hour(23) && is_quiet_hour(0) && is_quiet_hour(3));
        assert!(is_quiet_hour(6), "06:59 has to stay quiet");
        assert!(!is_quiet_hour(7), "07:00 has to be awake");
        assert!(!(is_quiet_hour(12) || is_quiet_hour(22)));
    }
}
