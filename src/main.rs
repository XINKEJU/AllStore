#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(unsafe_op_in_unsafe_fn)]
//! AllStore — a pure native Windows app store client.
//! Single executable, one process, no runtime, no browser, no telemetry.

mod app;
mod appx;
mod autostart;
mod background;
mod badge;
mod catcache;
mod choco;
mod classify;
mod contextmenu;
mod db;
mod downloads;
mod failure;
mod fileicons;
mod gfx;
mod hash;
mod headless;
mod iconcache;
mod inflate;
mod installed;
mod library;
mod model;
mod msstore;
mod net;
mod persist;
mod queue;
mod scheduler;
mod scoop;
mod selfupdate;
mod settings_ui;
mod signature;
mod source;
mod sources;
mod store;
mod toast;
mod trust;
mod update;
mod updates_ui;
mod zip;

use std::ffi::c_void;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::UpdateWindow;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Shell::ExtractIconExW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

#[link(name = "user32")]
unsafe extern "system" {
    fn SetProcessDPIAware() -> i32;
}

fn fatal(text: &str) {
    unsafe {
        let _ = MessageBoxW(
            None,
            &HSTRING::from(text),
            w!("AllStore"),
            MB_ICONERROR | MB_OK,
        );
    }
}

/// Keep a restored window rectangle on a monitor that still exists: the last
/// session may have been on an external display that is now unplugged.
fn clamp_placement(p: persist::WindowPlacement) -> (i32, i32, i32, i32) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
    };
    unsafe {
        // The saved rectangle is in physical pixels from the last session. On a
        // 125–150 % display the same 1100×720 is smaller than the 1000×620 DIP
        // layout minimum, which squeezed every page (and made the settings
        // cards overlap the right edge). Scale the minimum by the current DPI.
        let dpi = GetDpiForSystem().max(96) as f32;
        let min_w = (app::MIN_W as f32 * dpi / 96.0).round() as i32;
        let min_h = (app::MIN_H as f32 * dpi / 96.0).round() as i32;
        let r = RECT {
            left: p.x,
            top: p.y,
            right: p.x + p.w,
            bottom: p.y + p.h,
        };
        let mon = MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let wa = mi.rcWork;
            let max_w = wa.right - wa.left;
            let max_h = wa.bottom - wa.top;
            let w = p.w.clamp(min_w.min(max_w), max_w);
            let h = p.h.clamp(min_h.min(max_h), max_h);
            let x = p.x.clamp(wa.left, (wa.right - w).max(wa.left));
            let y = p.y.clamp(wa.top, (wa.bottom - h).max(wa.top));
            return (x, y, w, h);
        }
    }
    (p.x, p.y, p.w, p.h)
}

/// One-time data migration from the pre-rename layout (`MindosShop`) to the
/// current one (`AllStore`). Copies every `*.json` state file (downloads,
/// urlcheck, mirrors, sources, github, updates) so an upgrade keeps the
/// download queue, dead-link verdicts and update cache intact. Best-effort:
/// any failure simply falls back to a fresh state dir.
fn migrate_legacy_data() {
    use std::path::PathBuf;
    let Some(base) = std::env::var("LOCALAPPDATA").ok() else {
        return;
    };
    let old = PathBuf::from(&base).join("MindosShop");
    let new = PathBuf::from(&base).join("AllStore");
    if !old.is_dir() || new.exists() {
        return;
    }
    if std::fs::create_dir_all(&new).is_err() {
        return;
    }
    let _ = std::fs::read_dir(&old).map(|rd| {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "json") {
                let _ = std::fs::copy(e.path(), new.join(e.file_name()));
            }
        }
    });
    // Stale `.part` fragments live under `%TEMP%\MindosShop`; the old cleanup
    // pass will not run anymore after the rename, so sweep the dir once here.
    let legacy_tmp = std::env::temp_dir().join("MindosShop");
    if legacy_tmp.is_dir() {
        let _ = std::fs::remove_dir_all(legacy_tmp);
    }
}

fn main() {
    migrate_legacy_data();
    // Open both SQLite databases (and import legacy JSON once) before either
    // the scheduled task or the GUI can read any cache. Failure is non-fatal:
    // every caller falls back to the JSON path.
    db::init();
    // The scheduled task's entry point. Must run before the single-instance
    // guard: when the window is already open this pass simply exits.
    if std::env::args_os().any(|a| a == "--check-updates") {
        // `--force` skips the quiet-hours gate; nothing schedules it today,
        // but a user running the command by hand should always get a check.
        let force = std::env::args_os().any(|a| a == "--force");
        std::process::exit(headless::run_update_check(force));
    }
    unsafe {
        // Prefer per-monitor DPI v2 so a window dragged between monitors keeps
        // crisp text; fall back to the legacy system-DPI API on older Windows.
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            SetProcessDPIAware();
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

        let hmod = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let instance = HINSTANCE(hmod.0);
        let class_name = w!("AllStoreWindow");

        // One store at a time: a second launch raises the running window
        // instead of stacking another instance on the taskbar.
        if let Ok(existing) = FindWindowW(class_name, PCWSTR::null())
            && !existing.is_invalid()
        {
            let _ = ShowWindow(existing, SW_RESTORE);
            let _ = SetForegroundWindow(existing);
            return;
        }

        toast::init();

        // Reopen where the user left the window, unless that monitor is gone.
        // The default goes through the same clamp so it never lands below the
        // layout minimum on a high-DPI display.
        let placement = persist::load_window();
        let (win_x, win_y, win_w, win_h) =
            clamp_placement(placement.unwrap_or(persist::WindowPlacement {
                x: 120,
                y: 90,
                w: 1100,
                h: 720,
                maximized: false,
            }));

        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();

        // Title-bar / Alt-Tab icons come from the icon embedded in this exe
        // by build.rs, so the window chrome matches the taskbar button.
        let mut exe_path = [0u16; 260];
        let mut big = HICON::default();
        let mut small = HICON::default();
        if GetModuleFileNameW(None, &mut exe_path) > 0 {
            ExtractIconExW(
                PCWSTR::from_raw(exe_path.as_ptr()),
                0,
                Some(&mut big),
                Some(&mut small),
                1,
            );
        }

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(app::wndproc),
            hInstance: instance,
            hCursor: cursor,
            hIcon: big,
            hIconSm: small,
            lpszClassName: class_name,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            fatal("无法注册窗口类");
            return;
        }

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("AllStore"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            win_x,
            win_y,
            win_w,
            win_h,
            None,
            None,
            Some(instance),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                fatal(&format!("无法创建窗口：{}", e));
                return;
            }
        };

        // Fluent window treatment: Mica backdrop + immersive dark mode.
        let dark = gfx::system_dark();
        let backdrop: i32 = 2; // DWMSBT_MAINWINDOW
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(38),
            &backdrop as *const i32 as *const c_void,
            4,
        );
        let dark_value: i32 = if dark { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(20),
            &dark_value as *const i32 as *const c_void,
            4,
        );

        let mut r = RECT::default();
        let _ = GetClientRect(hwnd, &mut r);
        let cw = ((r.right - r.left).max(1)) as u32;
        let ch = ((r.bottom - r.top).max(1)) as u32;
        let graphics = match gfx::Gfx::new(hwnd, cw, ch, dark) {
            Ok(g) => g,
            Err(e) => {
                fatal(&format!("图形初始化失败：{}", e));
                return;
            }
        };
        // The client rect is physical pixels; `AppState` lays everything out in
        // DIPs so text, cards and the status bar line up with the D2D scale.
        let scale = graphics.scale.max(0.5);
        let dip_w = ((cw as f32 / scale) as u32).max(1);
        let dip_h = ((ch as f32 / scale) as u32).max(1);
        let state = Box::new(app::AppState::new(hwnd, graphics, dip_w, dip_h));
        // Keep the scheduled task in sync with the preference. Off the UI thread:
        // `schtasks` is a process spawn, and a locked-down machine that refuses
        // it must not delay the first frame.
        let settings = state.settings.clone();
        std::thread::spawn(move || background::sync(&settings));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

        // A Run entry passes `--startup`; the user asked the app to be
        // available at login, not to steal focus from the desktop. Open it
        // minimized on the taskbar and let the first click restore it.
        let startup = std::env::args_os().any(|a| a == "--startup");
        let _ = ShowWindow(
            hwnd,
            if startup {
                SW_SHOWMINNOACTIVE
            } else if placement.is_some_and(|p| p.maximized) {
                SW_MAXIMIZE
            } else {
                SW_SHOW
            },
        );
        let _ = UpdateWindow(hwnd);
        // 500 ms clock: caret blink + transfer-speed sampling for the graph.
        SetTimer(Some(hwnd), app::TIMER_ID, 500, None);
        // Stale partial cleanup + task restore happen in AppState::new, where
        // the live task keys are known (so resumable partials are preserved).
        app::start_load(hwnd.0 as usize);

        let mut msg = MSG::default();
        loop {
            // -1 means GetMessage failed rather than WM_QUIT; spinning on a
            // stale MSG would peg a core at 100%.
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = KillTimer(Some(hwnd), app::TIMER_ID);
        CoUninitialize();
    }
}
