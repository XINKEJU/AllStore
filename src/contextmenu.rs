//! Right-click menus for the list surfaces.
//!
//! The app is a single owner-drawn HWND, so there are no native controls to
//! supply a context menu. A small popup is built on demand and its selection
//! is fed through `AppState::dispatch`, the same path a left click takes.

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, MF_STRING, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN,
    TrackPopupMenu,
};
use windows::core::PCWSTR;

use crate::app::{
    AppState, HIT_CARD, HIT_DOWNLOAD, HIT_IGNORED_LIST, HIT_IGNORED_RESTORE, HIT_INSTALL,
    HIT_LIB_LOCATE, HIT_LIB_OPEN, HIT_LIB_UNINSTALL, HIT_LIB_UPDATE, HIT_ROW_IGNORE,
    HIT_ROW_UPDATE, HIT_SEARCH_BOX, Mode,
};

type Menu = windows::Win32::UI::WindowsAndMessaging::HMENU;
type MenuItem = (u32, &'static str);
type Dispatch = Option<(u8, usize)>;

const CMD_DETAILS: u32 = 1;
const CMD_PRIMARY: u32 = 2;
const CMD_SECONDARY: u32 = 3;

fn append(menu: Menu, id: u32, label: &str) {
    let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::AppendMenuW(
            menu,
            MF_STRING,
            id as usize,
            PCWSTR(wide.as_ptr()),
        );
    }
}

/// Build, show and tear down a popup; returns the chosen command id.
fn popup(hwnd: HWND, items: &[(u32, &str)]) -> u32 {
    unsafe {
        let menu = match CreatePopupMenu() {
            Ok(m) => m,
            Err(_) => return 0,
        };
        for (id, label) in items {
            append(menu, *id, label);
        }
        let mut pt = POINT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
        let picked = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        picked.0 as u32
    }
}

/// Show the context menu for whatever is under the pointer. Returns true when
/// a command was chosen and dispatched.
pub fn show(st: &mut AppState, x: f32, y: f32) -> bool {
    let Some((kind, i)) = st.hit_test(x, y) else {
        return false;
    };
    // The search box keeps the standard edit menu.
    if kind == HIT_SEARCH_BOX {
        return false;
    }

    let (items, dispatch): (Vec<MenuItem>, Dispatch) = match (st.mode, kind) {
        (Mode::Browse, HIT_CARD | HIT_INSTALL) => (
            vec![(CMD_DETAILS, "查看详情"), (CMD_PRIMARY, "获取 / 安装")],
            Some((HIT_CARD, i)),
        ),
        (Mode::Detail, HIT_DOWNLOAD) => {
            (vec![(CMD_PRIMARY, "获取 / 安装")], Some((HIT_DOWNLOAD, i)))
        }
        (Mode::Updates, HIT_ROW_IGNORE) => (
            vec![
                (CMD_PRIMARY, "下载并安装更新"),
                (CMD_SECONDARY, "恢复更新提醒"),
            ],
            Some((HIT_IGNORED_RESTORE, i)),
        ),
        (Mode::Updates, k) if k == HIT_ROW_UPDATE || k == crate::app::HIT_ROW => (
            vec![
                (CMD_PRIMARY, "下载并安装更新"),
                (CMD_SECONDARY, "忽略此更新"),
            ],
            Some((k, i)),
        ),
        (Mode::Library, HIT_LIB_OPEN) => (
            vec![(CMD_PRIMARY, "打开软件"), (CMD_SECONDARY, "打开文件位置")],
            Some((HIT_LIB_OPEN, i)),
        ),
        (Mode::Library, HIT_LIB_LOCATE) => (
            vec![(CMD_PRIMARY, "打开文件位置"), (CMD_SECONDARY, "卸载")],
            Some((HIT_LIB_LOCATE, i)),
        ),
        (Mode::Library, HIT_LIB_UPDATE) => (
            vec![
                (CMD_PRIMARY, "检查该软件更新"),
                (CMD_SECONDARY, "打开文件位置"),
            ],
            Some((HIT_LIB_UPDATE, i)),
        ),
        (Mode::Library, HIT_LIB_UNINSTALL) => (
            vec![(CMD_PRIMARY, "卸载"), (CMD_SECONDARY, "打开文件位置")],
            Some((HIT_LIB_UNINSTALL, i)),
        ),
        _ => return false,
    };

    let cmd = popup(st.hwnd, &items);
    if cmd == 0 {
        return false;
    }
    let target = match (dispatch, cmd) {
        // "查看详情" maps to a card click; the primary action to install.
        (Some((HIT_CARD, i)), CMD_DETAILS) => Some((HIT_CARD, i)),
        (Some((HIT_CARD, i)), CMD_PRIMARY) => Some((HIT_INSTALL, i)),
        (Some((base, i)), CMD_PRIMARY) => Some((base, i)),
        (Some((_, i)), CMD_SECONDARY) => {
            // Secondary item: ignore/restore on the updates page, file
            // location or uninstall in the library. Derive from the menu.
            let kind = match items.last().map(|x| x.1) {
                Some("恢复更新提醒") => HIT_IGNORED_RESTORE,
                Some("忽略此更新") => HIT_ROW_IGNORE,
                Some("打开文件位置") => HIT_LIB_LOCATE,
                Some("卸载") => HIT_LIB_UNINSTALL,
                _ => return false,
            };
            Some((kind, i))
        }
        _ => return false,
    };
    st.dispatch(target);
    true
}

/// Tooltip text for a hit target, shown on hover after a short delay.
pub fn tooltip(st: &AppState, target: Option<(u8, usize)>) -> Option<String> {
    let text = match target? {
        (crate::app::HIT_TOP_DL, _) => "下载管理",
        (crate::app::HIT_TOP_UPDATES, _) => "更新中心",
        (crate::app::HIT_SET_GEAR, _) => "设置",
        (crate::app::HIT_CHECK, _) => "检查本机软件更新",
        (crate::app::HIT_LIB_REFRESH, _) => "重新扫描本机已安装软件",
        (HIT_IGNORED_LIST, _) => "查看已忽略的更新",
        (HIT_IGNORED_RESTORE, _) => "恢复更新提醒",
        (HIT_ROW_IGNORE, _) if st.mode == Mode::Updates => "忽略此更新",
        (HIT_LIB_UPDATE, _) => "检查该软件更新",
        (HIT_LIB_UNINSTALL, _) => "卸载该软件",
        (crate::app::HIT_BACK, _) => "返回列表（Esc）",
        (HIT_SEARCH_BOX, _) => "搜索应用（Ctrl+F 聚焦）",
        _ => return None,
    };
    Some(text.to_string())
}
