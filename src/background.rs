//! Windows scheduled task that keeps the update badge honest while the window
//! is closed.
//!
//! The red dot lives on the shortcut's icon and the taskbar overlay, and both
//! are only refreshed by a running process. A packaged app could ask the shell
//! for a badge; an unpackaged Win32 app cannot, so the cheapest honest answer
//! is a per-user task that runs `--check-updates` every few hours: no resident
//! process, no window, and `schtasks` needs no elevation for a task that runs
//! as the current user.
//!
//! Only the installed copy registers it. A portable exe can be moved or deleted
//! between runs, which would leave a task pointing at a path that no longer
//! exists — worse than no badge at all.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

use windows::Win32::System::Threading::CREATE_NO_WINDOW;

pub const TASK_NAME: &str = "AllStore Update Check";
/// Minutes between runs. Six hours matches the in-app watchdog, so a machine
/// that stays closed overnight still shows fresh badges in the morning.
const INTERVAL_MINUTES: &str = "360";

/// The MSI installs into `%LOCALAPPDATA%\AllStore`; anything else is treated as
/// portable and gets no task.
pub fn is_installed(exe: &Path) -> bool {
    let Some(dir) = exe.parent() else {
        return false;
    };
    let Ok(base) = std::env::var("LOCALAPPDATA") else {
        return false;
    };
    dir == Path::new(&base).join("AllStore")
}

/// Make the task match `enabled`. Best-effort: a locked-down machine that
/// refuses `schtasks` simply keeps the in-app behaviour, and the settings row
/// still reflects the preference.
pub fn sync(enabled: bool) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if !is_installed(&exe) {
        return;
    }
    if enabled {
        let action = format!("\"{}\" --check-updates", exe.display());
        // `/F` rewrites an existing task, so a moved install or a changed
        // command never leaves a stale action behind.
        let ok = run(&[
            "/Create",
            "/F",
            "/SC",
            "MINUTE",
            "/MO",
            INTERVAL_MINUTES,
            "/TN",
            TASK_NAME,
            "/TR",
            &action,
        ])
        .is_some_and(|ok| ok);
        crate::net::log(&format!("TASK sync enabled={enabled} ok={ok}"));
    } else {
        let ok = run(&["/Delete", "/F", "/TN", TASK_NAME]).is_some_and(|ok| ok);
        crate::net::log(&format!("TASK sync enabled=false deleted={ok}"));
    }
}

fn run(args: &[&str]) -> Option<bool> {
    let out = Command::new("schtasks")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .ok()?;
    Some(out.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_layouts_never_register_a_task() {
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
        assert!(!is_installed(Path::new(
            "C:/Users/x/Downloads/AllStore.exe"
        )));
        assert!(!is_installed(Path::new(
            "C:/Program Files/AllStore/allstore.exe"
        )));
        if !local.is_empty() {
            let installed = Path::new(&local).join("AllStore").join("allstore.exe");
            assert!(is_installed(&installed));
        }
    }
}
