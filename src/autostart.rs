//! Per-user "start with Windows" registration.
//!
//! The installer deliberately does not create a Run entry: silent background
//! launch is a user choice, not something an app-store client should assume.
//! The toggle writes only HKCU and is removed on uninstall by `install.ps1`.

use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ, RegCreateKeyExW,
    RegDeleteValueW, RegGetValueW, RegSetValueExW,
};
use windows::core::PCWSTR;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "AllStore";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// True when a Run entry exists. It is not validated against the current exe:
/// a moved portable copy should still show the switch as on until the user
/// turns it off or Windows fails to launch it.
pub fn enabled() -> bool {
    let sub = wide(RUN_KEY);
    let name = wide(VALUE);
    let mut size = 0u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    rc.is_ok() && size > 0
}

/// Create or delete the Run entry. Returns a user-facing error on failure.
pub fn set_enabled(on: bool) -> Result<(), String> {
    if on {
        let exe = std::env::current_exe().map_err(|e| format!("找不到程序路径：{e}"))?;
        let value = format!("\"{}\" --startup", exe.display());
        let data: Vec<u16> = value.encode_utf16().collect();
        let sub = wide(RUN_KEY);
        let name = wide(VALUE);
        unsafe {
            let mut key = Default::default();
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(sub.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut key,
                None,
            )
            .ok()
            .map_err(|e| format!("无法写入启动项：{e}"))?;
            let bytes: &[u8] =
                std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
            let r = RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(bytes));
            let _ = windows::Win32::System::Registry::RegCloseKey(key);
            r.ok().map_err(|e| format!("无法写入启动项：{e}"))
        }
    } else {
        let sub = wide(RUN_KEY);
        let name = wide(VALUE);
        unsafe {
            let mut key = Default::default();
            if RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(sub.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut key,
                None,
            )
            .is_err()
            {
                return Ok(());
            }
            let r = RegDeleteValueW(key, PCWSTR(name.as_ptr()));
            let _ = windows::Win32::System::Registry::RegCloseKey(key);
            // ERROR_FILE_NOT_FOUND means it was already off.
            if r.is_err() {
                return Err("无法删除启动项".into());
            }
            Ok(())
        }
    }
}
