//! Store packages: which MSIX apps are installed, and how to launch them.
//!
//! The uninstall keys only describe Win32 installers, so a Store app read as
//! "not installed" no matter how long it had been on the machine — the card
//! offered 获取 for something already sitting in the Start menu. Every MSIX
//! package is registered under the per-user package repository
//! (`...\AppModel\Repository\Packages`), which carries the display name, the
//! version inside the package full name and the package root. The root's
//! `AppxManifest.xml` names the application id, and `<family>!<app>` is the
//! AUMID the shell activates.
//!
//! Installing one is a different problem: see [`crate::store::open_page`].

use std::path::Path;
use std::sync::Mutex;

use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_VALUE_TYPE, RegCloseKey, RegEnumKeyW, RegOpenKeyExW,
    RegQueryValueExW,
};
use windows::core::HSTRING;

const REPO: &str = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";

/// One installed MSIX package, in the shape the catalog needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Local {
    pub name: String,
    pub version: String,
    /// Package root (`...\WindowsApps\<full name>`), resolved again only when
    /// the user actually launches the app.
    pub folder: String,
}

static CACHE: Mutex<Option<Vec<Local>>> = Mutex::new(None);

/// Read the repository and remember the answer. Called from the inventory
/// worker, never from the paint path: the UI asks [`cached`].
pub fn scan() -> Vec<Local> {
    let list = scan_packages();
    crate::net::log(&format!("STORE packages={}", list.len()));
    if let Ok(mut g) = CACHE.lock() {
        *g = Some(list.clone());
    }
    list
}

/// Last scan, cloned. Empty until the first inventory walk finishes; a miss
/// only means a Store row shows 获取 for another second.
pub fn cached() -> Vec<Local> {
    CACHE
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default()
}

fn read_string(key: HKEY, name: &str) -> Option<String> {
    unsafe {
        let n = HSTRING::from(name);
        let mut size = 0u32;
        if RegQueryValueExW(key, &n, None, None, None, Some(&mut size)).is_err() || size == 0 {
            return None;
        }
        if size > 4096 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let mut kind = REG_VALUE_TYPE(0);
        if RegQueryValueExW(
            key,
            &n,
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
        .is_err()
        {
            return None;
        }
        buf.truncate((size as usize).min(buf.len()));
        let units = buf.len() / 2;
        let wide: Vec<u16> = (0..units)
            .map(|i| u16::from_ne_bytes([buf[i * 2], buf[i * 2 + 1]]))
            .collect();
        let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        let s = String::from_utf16_lossy(&wide[..end]).trim().to_string();
        (!s.is_empty()).then_some(s)
    }
}

fn scan_packages() -> Vec<Local> {
    let mut out = Vec::new();
    unsafe {
        let sub = HSTRING::from(REPO);
        let mut h = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &sub, None, KEY_READ, &mut h).is_err() {
            return out;
        }
        for index in 0..8192u32 {
            let mut name_buf = [0u16; 256];
            if RegEnumKeyW(h, index, Some(&mut name_buf[..])).is_err() {
                break;
            }
            let nlen = name_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(name_buf.len());
            let full_name = String::from_utf16_lossy(&name_buf[..nlen]);
            let mut item = HKEY::default();
            let child = HSTRING::from(full_name.as_str());
            if RegOpenKeyExW(h, &child, None, KEY_READ, &mut item).is_err() {
                continue;
            }
            let display = read_string(item, "DisplayName");
            let folder = read_string(item, "PackageRootFolder");
            let _ = RegCloseKey(item);
            let (Some(name), Some(folder)) = (display, folder) else {
                continue;
            };
            if !usable_display_name(&name) {
                continue;
            }
            out.push(Local {
                name,
                version: version_of(&full_name).unwrap_or_default(),
                folder,
            });
        }
        let _ = RegCloseKey(h);
    }
    // Two packages can share a display name while an update is staging the
    // newer build next to the old one. Keep the newest of each name; the
    // version compare is the project's numeric one, not a string compare.
    out.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| version_order(&a.version, &b.version))
    });
    out.dedup_by(|a, b| a.name == b.name);
    out
}

/// Descending version order, so the first row of a name is the newest build.
fn version_order(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if crate::installed::is_newer(a, b) {
        Ordering::Less
    } else if crate::installed::is_newer(b, a) {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// `Microsoft.WindowsCalculator_11.2210.0.0_x64__8wekyb3d8bbwe` → `11.2210.0.0`.
/// The version is the second underscore field of the package full name.
pub fn version_of(full_name: &str) -> Option<String> {
    let v = full_name.split('_').nth(1)?.trim();
    let ok = !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == '-' || c.is_ascii_alphabetic());
    ok.then(|| v.to_string())
}

/// Unresolved manifest resources look like `@{<guid>?ms-resource://...}`. They
/// belong to system packages whose name literally cannot be shown, and none of
/// them are catalogue rows.
fn usable_display_name(name: &str) -> bool {
    !name.starts_with("@{") && !name.starts_with("ms-resource:")
}

/// `Name_1.2.3.0_x64__publisher` → `Name_publisher`, the package family name.
pub fn family_of(full_name: &str) -> Option<String> {
    let parts: Vec<&str> = full_name.split('_').collect();
    if parts.len() < 5 || parts[0].is_empty() || parts[4].is_empty() {
        return None;
    }
    Some(format!("{}_{}", parts[0], parts[4]))
}

/// The package root's last component is the package full name.
fn full_name_of(folder: &str) -> Option<String> {
    Path::new(folder)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
}

/// First `<Application Id="…">` in the manifest. Bounded to the tag itself so
/// an `Id` from a nested element cannot be mistaken for the application id.
pub fn app_id_of(xml: &str) -> Option<String> {
    let start = xml.find("<Application ")?;
    let tag = &xml[start..];
    let tag = &tag[..tag.find('>')?];
    let at = tag.find("Id=\"")?;
    let rest = &tag[at + 4..];
    let end = rest.find('"')?;
    let id = rest[..end].trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// `family!app`, the shell's application user model id.
pub fn aumid_of(folder: &str) -> Option<String> {
    let full = full_name_of(folder)?;
    let family = family_of(&full)?;
    let manifest = std::fs::read_to_string(Path::new(folder).join("AppxManifest.xml")).ok()?;
    let app = app_id_of(&manifest)?;
    Some(format!("{family}!{app}"))
}

/// Activate an installed Store app. `IApplicationActivationManager` is what the
/// Start menu uses; `shell:AppsFolder` is the fallback for machines where COM
/// activation is blocked by policy.
pub fn launch(folder: &str) -> Result<(), String> {
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    use windows::Win32::UI::Shell::{
        AO_NONE, ApplicationActivationManager, IApplicationActivationManager,
    };

    let aumid = aumid_of(folder).ok_or_else(|| "无法读取该商店应用的启动标识".to_string())?;
    let r = unsafe {
        let mgr: windows::core::Result<IApplicationActivationManager> =
            CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_ALL);
        match mgr {
            Ok(m) => m
                .ActivateApplication(&HSTRING::from(aumid.as_str()), None, AO_NONE)
                .map(|_| ())
                .map_err(|e| format!("{e}")),
            Err(e) => Err(format!("{e}")),
        }
    };
    r.or_else(|e| launch_through_shell(&aumid).map_err(|e2| format!("{e} / {e2}")))
}

fn launch_through_shell(aumid: &str) -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};
    let target = HSTRING::from(format!("shell:AppsFolder\\{aumid}"));
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from("explorer.exe"),
            &target,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if r.0 as isize > 32 {
        Ok(())
    } else {
        Err("系统没有接受该应用的启动请求".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comes_from_the_package_full_name() {
        assert_eq!(
            version_of("5319275A.WhatsAppDesktop_2.2646.104.0_x64__cv1g1gvanyjgm").as_deref(),
            Some("2.2646.104.0")
        );
        assert_eq!(version_of("nounderscore"), None);
        assert_eq!(version_of("name__x64__pub"), None, "empty version segment");
    }

    #[test]
    fn family_is_name_plus_publisher() {
        assert_eq!(
            family_of("5319275A.WhatsAppDesktop_2.2646.104.0_x64__cv1g1gvanyjgm").as_deref(),
            Some("5319275A.WhatsAppDesktop_cv1g1gvanyjgm")
        );
        assert_eq!(family_of("broken"), None);
    }

    #[test]
    fn manifest_application_id_is_read_from_the_tag_only() {
        let xml = concat!(
            "<Package><Applications><Application Id=\"App\" Executable=\"app.exe\">",
            "<uap:VisualElements Id=\"NotThis\"/></Application></Applications>",
            "<Application Id=\"Second\"/></Package>"
        );
        assert_eq!(app_id_of(xml).as_deref(), Some("App"));
        assert_eq!(app_id_of("<Package/>"), None);
    }

    #[test]
    fn aumid_is_family_and_app_id() {
        let folder = r"C:\Program Files\WindowsApps\5319275A.WhatsAppDesktop_2.2646.104.0_x64__cv1g1gvanyjgm";
        let full = full_name_of(folder).expect("last component");
        let family = family_of(&full).expect("family");
        assert_eq!(family, "5319275A.WhatsAppDesktop_cv1g1gvanyjgm");
    }

    #[test]
    fn unresolved_resources_are_not_names() {
        assert!(!usable_display_name(
            "@{1527c705-839a-4832-9118-54d4Bd6a0c89_10.0.19640.1000_neutral_neutral_cw5n1h2txyewy?ms-resource://FilePicker/Resources/AppxManifest_DisplayName}"
        ));
        assert!(usable_display_name("WhatsApp"));
        assert!(usable_display_name("腾讯视频"));
    }

    #[test]
    fn repository_scan_reads_real_packages() {
        let list = scan();
        println!("store packages={}", list.len());
        assert!(
            list.iter()
                .all(|p| !p.name.is_empty() && !p.folder.is_empty()),
            "every row must carry a name and a root"
        );
    }
}
