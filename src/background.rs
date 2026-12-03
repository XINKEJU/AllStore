//! Windows scheduled task that keeps the update badge honest while the window
//! is closed.
//!
//! The red dot lives on the shortcut's icon and the taskbar overlay, and both
//! are only refreshed by a running process. A packaged app could ask the shell
//! for a badge; an unpackaged Win32 app cannot, so the cheapest honest answer
//! is a per-user task that runs `--check-updates`: no resident process, no
//! window, and `schtasks` needs no elevation for a task that runs as the
//! current user.
//!
//! Two triggers, on purpose. A calendar trigger repeats every few hours, and
//! an event trigger fires about a minute after Windows reports a network
//! connection — the moment a laptop lands in a new café, the badge is refreshed
//! without waiting for the next tick. `MultipleInstancesPolicy=IgnoreNew`
//! keeps a flapping VPN from stacking runs.
//!
//! Only the installed copy registers it. A portable exe can be moved or deleted
//! between runs, which would leave a task pointing at a path that no longer
//! exists — worse than no badge at all.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::source::Settings;

pub const TASK_NAME: &str = "AllStore Update Check";

/// Event 10000 in this channel is "network connected"; 10001 is the
/// disconnect, which we deliberately do not subscribe to.
const NETWORK_EVENT_QUERY: &str =
    "*[System[Provider[@Name='Microsoft-Windows-NetworkProfile'] and EventID=10000]]";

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

/// Make the task match `settings`. Best-effort: a locked-down machine that
/// refuses `schtasks` simply keeps the in-app behaviour, and the settings row
/// still reflects the preference.
pub fn sync(settings: &Settings) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if !is_installed(&exe) {
        return;
    }
    if !settings.background_check {
        let ok = run(&["/Delete", "/F", "/TN", TASK_NAME]).is_some_and(|ok| ok);
        crate::net::log(&format!("TASK sync enabled=false deleted={ok}"));
        return;
    }
    let xml = task_xml(&exe, settings.background_hours());
    let ok = match write_xml(&xml) {
        Some(path) => {
            let created = run(&[
                "/Create",
                "/XML",
                &path.to_string_lossy(),
                "/TN",
                TASK_NAME,
                "/F",
            ])
            .is_some_and(|ok| ok);
            let _ = std::fs::remove_file(&path);
            created
        }
        None => false,
    };
    if ok {
        crate::net::log(&format!(
            "TASK sync enabled=true xml ok hours={}",
            settings.background_hours()
        ));
        return;
    }
    // XML can be refused by a hardened policy that still allows a plain
    // interval task; falling back keeps the badge alive, just less cleverly.
    let minutes = (settings.background_hours() as u32 * 60).to_string();
    let action = format!("\"{}\" --check-updates", exe.display());
    let fallback = run(&[
        "/Create", "/F", "/SC", "MINUTE", "/MO", &minutes, "/TN", TASK_NAME, "/TR", &action,
    ])
    .is_some_and(|ok| ok);
    crate::net::log(&format!("TASK sync xml failed, fallback={fallback}"));
}

/// Full task definition. Built as text and unit-tested so a change in the
/// triggers or the command line is visible without opening Task Scheduler.
fn task_xml(exe: &Path, hours: u8) -> String {
    let interval = format!("PT{hours}H");
    let start = next_midnight_stamp();
    let exe = xml_escape(&exe.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>AllStore 后台更新检查：不开窗口也能刷新桌面图标的更新红点。</Description>
  </RegistrationInfo>
  <Triggers>
    <CalendarTrigger>
      <StartBoundary>{start}</StartBoundary>
      <Enabled>true</Enabled>
      <ScheduleByDay>
        <DaysInterval>1</DaysInterval>
      </ScheduleByDay>
      <Repetition>
        <Interval>{interval}</Interval>
        <StopAtDurationEnd>false</StopAtDurationEnd>
      </Repetition>
    </CalendarTrigger>
    <EventTrigger>
      <Enabled>true</Enabled>
      <Delay>PT1M</Delay>
      <Subscription>&lt;QueryList&gt;&lt;Query Id="0" Path="Microsoft-Windows-NetworkProfile/Operational"&gt;&lt;Select Path="Microsoft-Windows-NetworkProfile/Operational"&gt;{NETWORK_EVENT_QUERY}&lt;/Select&gt;&lt;/Query&gt;&lt;/QueryList&gt;</Subscription>
    </EventTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT5M</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>--check-updates</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `schtasks` wants a Unicode XML file; UTF-16LE with a BOM is the dialect it
/// is documented against. Returns the temp path it wrote.
fn write_xml(xml: &str) -> Option<PathBuf> {
    let path = std::env::temp_dir().join("allstore-task.xml");
    let mut bytes = Vec::with_capacity(2 + xml.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in xml.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(&path, bytes).ok()?;
    Some(path)
}

/// Daily trigger start boundary, tomorrow 08:05 local — just after the quiet
/// window, so the first tick of the day is a useful one instead of a run that
/// exits on the quiet-hours gate.
fn next_midnight_stamp() -> String {
    // Task Scheduler stores boundaries in local time, so a wall-clock time a
    // day ahead is all this needs to be valid.
    let secs = crate::update::now() + 24 * 3600;
    let (y, m, d) = civil_from_unix(secs);
    format!("{y:04}-{m:02}-{d:02}T08:05:00")
}

/// Days since epoch to a civil date, the standard Howard Hinnant algorithm —
/// no time crate for one timestamp.
fn civil_from_unix(secs: u64) -> (i64, u32, u32) {
    let z = (secs / 86400) as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

fn run(args: &[&str]) -> Option<bool> {
    let out = Command::new("schtasks")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .ok()?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        crate::net::log(&format!("TASK schtasks {:?}: {}", args, msg.trim()));
    }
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

    #[test]
    fn task_definition_carries_both_triggers() {
        let xml = task_xml(Path::new("C:/Apps/AllStore/allstore.exe"), 12);
        assert!(xml.contains("PT12H"), "interval must follow the setting");
        assert!(
            xml.contains("EventID=10000"),
            "network connect must be a trigger, not just a hope"
        );
        assert!(xml.contains("<Command>C:/Apps/AllStore/allstore.exe</Command>"));
        assert!(xml.contains("<Arguments>--check-updates</Arguments>"));
        assert!(xml.contains("IgnoreNew"));
        // Six hours is the default; a stale 12 leaking in would be silent.
        assert!(task_xml(Path::new("C:/x/a.exe"), 6).contains("PT6H"));
    }

    #[test]
    fn task_definition_escapes_an_ampersand_path() {
        let xml = task_xml(Path::new("C:/A&B/<x>/allstore.exe"), 6);
        assert!(xml.contains("C:/A&amp;B/&lt;x&gt;/allstore.exe"));
        assert!(!xml.contains("C:/A&B/"));
    }

    #[test]
    fn start_boundary_is_a_day_ahead_and_valid() {
        let stamp = next_midnight_stamp();
        assert_eq!(stamp.len(), 19, "{stamp}");
        assert!(stamp.ends_with("T08:05:00"), "{stamp}");
        let year: i32 = stamp[..4].parse().unwrap();
        assert!(year >= 2026);
    }
}
