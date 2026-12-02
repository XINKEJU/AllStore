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
    HIT_LIB_LOCATE, HIT_LIB_OPEN, HIT_LIB_UNINSTALL, HIT_LIB_UPDATE, HIT_NAV, HIT_REINSTALL,
    HIT_ROW_IGNORE, HIT_ROW_UPDATE, HIT_SEARCH_BOX, HIT_SOURCE, Mode,
};

type Menu = windows::Win32::UI::WindowsAndMessaging::HMENU;
type MenuItem = (u32, &'static str);
/// Primary and secondary command targets are stored explicitly. Deriving the
/// secondary target from the last menu label made a harmless text tweak able
/// to fire "卸载" where the user asked for "打开文件位置".
type Dispatch = (u8, Option<u8>);

fn menu_target(cmd: u32, primary: u8, secondary: Option<u8>) -> Option<u8> {
    match cmd {
        CMD_DETAILS => Some(HIT_CARD),
        CMD_PRIMARY => Some(primary),
        CMD_SECONDARY => secondary,
        _ => None,
    }
}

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

    let (items, (primary, secondary)): (Vec<MenuItem>, Dispatch) = match (st.mode, kind) {
        (Mode::Browse, HIT_CARD | HIT_INSTALL) => (
            vec![(CMD_DETAILS, "查看详情"), (CMD_PRIMARY, "获取 / 安装")],
            (HIT_INSTALL, None),
        ),
        (Mode::Detail, HIT_DOWNLOAD) => (vec![(CMD_PRIMARY, "获取 / 安装")], (HIT_DOWNLOAD, None)),
        (Mode::Updates, HIT_ROW_IGNORE) => (
            vec![
                (CMD_PRIMARY, "下载并安装更新"),
                (CMD_SECONDARY, "恢复更新提醒"),
            ],
            (crate::app::HIT_ROW_UPDATE, Some(HIT_IGNORED_RESTORE)),
        ),
        (Mode::Updates, k) if k == HIT_ROW_UPDATE || k == crate::app::HIT_ROW => (
            vec![
                (CMD_PRIMARY, "下载并安装更新"),
                (CMD_SECONDARY, "忽略此更新"),
            ],
            (crate::app::HIT_ROW_UPDATE, Some(HIT_ROW_IGNORE)),
        ),
        (Mode::Library, HIT_LIB_OPEN) => (
            vec![(CMD_PRIMARY, "打开软件"), (CMD_SECONDARY, "打开文件位置")],
            (HIT_LIB_OPEN, Some(HIT_LIB_LOCATE)),
        ),
        (Mode::Library, HIT_LIB_LOCATE) => (
            vec![(CMD_PRIMARY, "打开文件位置"), (CMD_SECONDARY, "卸载")],
            (HIT_LIB_LOCATE, Some(HIT_LIB_UNINSTALL)),
        ),
        (Mode::Library, HIT_LIB_UPDATE) => (
            vec![
                (CMD_PRIMARY, "检查该软件更新"),
                (CMD_SECONDARY, "打开文件位置"),
            ],
            (HIT_LIB_UPDATE, Some(HIT_LIB_LOCATE)),
        ),
        (Mode::Library, HIT_LIB_UNINSTALL) => (
            vec![(CMD_PRIMARY, "卸载"), (CMD_SECONDARY, "打开文件位置")],
            (HIT_LIB_UNINSTALL, Some(HIT_LIB_LOCATE)),
        ),
        _ => return false,
    };

    let cmd = popup(st.hwnd, &items);
    if cmd == 0 {
        return false;
    }
    let Some(kind) = menu_target(cmd, primary, secondary) else {
        return false;
    };
    st.dispatch(Some((kind, i)));
    true
}

/// Tooltip text for a hit target, shown on hover after a short delay.
pub fn tooltip(st: &AppState, target: Option<(u8, usize)>) -> Option<String> {
    let (kind, i) = target?;
    match kind {
        HIT_CARD => {
            let a = st.apps.get(i)?;
            Some(format!("查看「{}」的详情与版本信息", a.name))
        }
        HIT_INSTALL => {
            let a = st.apps.get(i)?;
            Some(
                if st.inventory.status(&a.name, a.version.as_deref()).is_some() {
                    format!("「{}」已安装，查看本机版本", a.name)
                } else {
                    format!("下载并安装「{}」", a.name)
                },
            )
        }
        HIT_SOURCE => {
            let s = st.sources.get(i)?;
            Some(format!("只看「{s}」来源的应用"))
        }
        HIT_NAV => {
            let n = st.nav.get(i)?;
            Some(format!("浏览「{}」", n.label))
        }
        HIT_DOWNLOAD => Some("下载安装包".to_string()),
        HIT_REINSTALL => Some("重新安装该应用".to_string()),
        crate::app::HIT_TOP_DL => Some("下载管理".to_string()),
        crate::app::HIT_TOP_UPDATES => Some("更新中心".to_string()),
        crate::app::HIT_SET_GEAR => Some("设置".to_string()),
        crate::app::HIT_CHECK => Some("检查本机软件更新".to_string()),
        crate::app::HIT_LIB_REFRESH => Some("重新扫描本机已安装软件".to_string()),
        HIT_IGNORED_LIST => Some("查看已忽略的更新".to_string()),
        HIT_IGNORED_RESTORE => Some("恢复更新提醒".to_string()),
        HIT_ROW_IGNORE if st.mode == Mode::Updates => Some("忽略此更新".to_string()),
        HIT_LIB_UPDATE => Some("检查该软件更新".to_string()),
        HIT_LIB_UNINSTALL => Some("卸载该软件".to_string()),
        crate::app::HIT_BACK => Some("返回列表（Esc）".to_string()),
        HIT_SEARCH_BOX => Some("搜索应用（Ctrl+F 聚焦）".to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_commands_map_to_explicit_targets() {
        assert_eq!(
            menu_target(CMD_PRIMARY, HIT_LIB_OPEN, Some(HIT_LIB_UNINSTALL)),
            Some(HIT_LIB_OPEN)
        );
        assert_eq!(
            menu_target(CMD_SECONDARY, HIT_LIB_OPEN, Some(HIT_LIB_UNINSTALL)),
            Some(HIT_LIB_UNINSTALL)
        );
        assert_eq!(menu_target(CMD_SECONDARY, HIT_LIB_OPEN, None), None);
        assert_eq!(menu_target(CMD_DETAILS, HIT_INSTALL, None), Some(HIT_CARD));
        assert_eq!(menu_target(99, HIT_LIB_OPEN, Some(HIT_LIB_LOCATE)), None);
    }
}
