//! Download centre: a real task queue with live progress, speed, cancel,
//! retry and "open containing folder". Every visible surface (app cards,
//! detail page, status bar, this page) reads the same task list.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, w};

use crate::app::{
    AppState, FocusHit, GAP, HIT_DL_CANCEL, HIT_DL_CLEAR, HIT_DL_INSTALL, HIT_DL_OPEN,
    HIT_DL_PAUSE, HIT_DL_REMOVE, HIT_DL_RETRY, NAV_W, PAD, Payload, STATUS_H, TOP_H,
    WM_APP_DL_DONE, WM_APP_DL_PROGRESS, WM_APP_FALLBACK, WM_APP_INSTALL_DONE,
    WM_APP_INSTALL_STARTED, draw_button, in_rect, post,
};
use crate::failure::{Failure, FailureKind};
use crate::gfx::{self, Color, Gfx, Palette};
use crate::net;
use crate::updates_ui;

/// Rewrite a legacy error string (`服务器返回 HTTP 404（{"errorcode":…}）`) into
/// the short wording the list rows expect. Anything already readable, or any
/// non-HTTP failure (disk full, cancelled), is passed through untouched.
pub(crate) fn sanitize_error(msg: &str) -> String {
    const MARK: &str = "服务器返回 HTTP ";
    if let Some(pos) = msg.find(MARK) {
        let digits: String = msg[pos + MARK.len()..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(code) = digits.parse::<u32>() {
            return crate::net::friendly_http_error(code, b"");
        }
    }
    // 0.9.1 stored WinHTTP failures verbatim ("发送请求失败：0x80072EE7").
    if let Some(pos) = msg.find("0x") {
        let hex: String = msg[pos + 2..]
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if hex.len() == 8
            && let Ok(code) = u32::from_str_radix(&hex, 16)
        {
            return crate::net::friendly_transport_code(code);
        }
    }
    msg.to_string()
}

/// Whether a failed transfer is worth re-resolving on another source: a static
/// third-party link is worth exactly one retry, a per-request Lenovo link is
/// not (its URL is generated fresh and would just fail again).
///
/// Only a link/server failure ([`FailureKind::LinkDead`] or a transient one
/// that already exhausted its retries) qualifies. Local failures (disk full,
/// write errors, proxy auth), integrity failures (digest or signature) and a
/// user cancellation are the same on every source, so switching would just
/// repeat the failure.
pub(crate) fn link_retryable(already_failed_over: bool, url: &str, kind: FailureKind) -> bool {
    if already_failed_over || url.contains("lenovomm.cn") {
        return false;
    }
    matches!(kind, FailureKind::Transient | FailureKind::LinkDead)
}

/// Backoff that still honours Pause. A plain `sleep(4s)` kept the worker alive
/// after the task had already been marked paused, so its progress state lied.
fn sleep_cancelable(secs: u64, cancel: &AtomicBool) -> bool {
    for _ in 0..(secs.saturating_mul(10)) {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    !cancel.load(Ordering::Relaxed)
}

/// Only a resolvable address can survive a restart. `gh:`, `ms:` and `choco:`
/// are lazy addresses resolved at download time; dropping them here silently
/// loses tasks the user already queued.
fn is_restorable_url(url: &str) -> bool {
    url.starts_with("http")
        || url.starts_with("gh:")
        || url.starts_with("ms:")
        || url.starts_with("choco:")
}

pub(crate) const DL_ROW_H: f32 = 100.0;
/// How many transfers may hold a slot at once by default. Three keeps a fast
/// line busy without opening a dozen sockets for a batch of updates. The user
/// can change it on the settings page.
pub(crate) const MAX_CONCURRENT: usize = 3;
static CONCURRENCY: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(MAX_CONCURRENT);

pub(crate) fn max_concurrent() -> usize {
    CONCURRENCY.load(Ordering::Relaxed)
}

/// Applied when settings load or the user picks another value. Clamped so a
/// hand-edited config cannot flood the network or stall the queue.
pub(crate) fn set_max_concurrent(n: usize) {
    CONCURRENCY.store(n.clamp(1, 6), Ordering::Relaxed);
}
/// Automatic retries per task after a transport failure (2 s/4 s/6 s/8 s
/// backoff). Every attempt resumes from the `.part`, so retries are cheap;
/// four of them ride out a Wi-Fi roam or a CDN hiccup on a bad link.
const MAX_RETRIES: u32 = 4;
/// One sample every 500 ms -> a 36 second rolling window.
pub(crate) const SPEED_SAMPLES: usize = 72;
pub(crate) const DL_CHART_TOP: f32 = TOP_H + 96.0;
pub(crate) const DL_CHART_H: f32 = 172.0;
pub(crate) const DL_ROWS_TOP: f32 = DL_CHART_TOP + DL_CHART_H + GAP;
const _: () = assert!(DL_ROWS_TOP >= DL_CHART_TOP + DL_CHART_H);

#[derive(Clone, Copy, Default, Debug)]
pub struct SpeedSample {
    pub net: f64,
    pub disk: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DlState {
    Queued,
    Downloading,
    /// Manually paused or restored from disk after a restart. Resuming keeps
    /// the bytes already written to the `.part` file (HTTP Range).
    Paused,
    Done,
    Failed,
    Canceled,
}

pub struct DlTask {
    pub id: u64,
    pub name: String,
    pub url: String,
    pub logo: Option<String>,
    /// Expected SHA-256 from the source, when it publishes one.
    pub hash: Option<String>,
    pub state: DlState,
    pub done: u64,
    pub total: u64,
    /// Smoothed bytes per second received from the network.
    pub speed: f64,
    /// Smoothed bytes per second actually committed to disk.
    pub disk_speed: f64,
    pub path: Option<String>,
    pub error: Option<String>,
    /// An installer has been launched and its exit is still being awaited.
    /// The button shows "安装中…" and ignores further clicks: without this a
    /// double click (or an UAC prompt that has not appeared yet) can start the
    /// same installer twice.
    pub installing: bool,
    pub cancel: Arc<AtomicBool>,
    /// A dead third-party link was already replaced by a Lenovo one; a second
    /// failure is final so we never loop between sources.
    pub failover: bool,
    /// A standalone tool rather than an installer (Scoop `bin` row). The file
    /// is the deliverable: nothing is launched when it finishes.
    pub portable: bool,
    /// The vendor the feed named. Claims nothing on its own; it is what a
    /// drifted digest's signature is checked against.
    pub publisher: Option<String>,
    /// Set when the source's digest turned out to be stale and the file was
    /// accepted on its signature instead. Rendered as a small "why" line so
    /// the row never looks as if the digest had matched.
    pub note: Option<String>,
    /// What was proven about the file that landed: signature, digest, or
    /// nothing beyond the link (see [`crate::trust`]).
    pub verified: Option<crate::trust::Trust>,
    /// True from Pause until the old worker reports back. Resuming earlier
    /// would clear the shared cancel flag and let two workers write one file.
    pub stopping: bool,
}

impl DlTask {
    pub fn frac(&self) -> f32 {
        match self.state {
            DlState::Done => 1.0,
            DlState::Downloading | DlState::Queued if self.total == 0 => 0.10,
            DlState::Paused if self.total == 0 => 0.0,
            _ if self.total == 0 => 0.0,
            _ => (self.done as f64 / self.total as f64).clamp(0.0, 1.0) as f32,
        }
    }
    pub fn percent(&self) -> String {
        if self.total == 0 && self.state == DlState::Downloading {
            return "…".into();
        }
        format!("{}%", (self.frac() * 100.0).round() as i32)
    }
}

pub fn fmt_size(n: u64) -> String {
    const K: f64 = 1024.0;
    let b = n as f64;
    if b < K {
        format!("{} B", n)
    } else if b < K * K {
        format!("{:.1} KB", b / K)
    } else if b < K * K * K {
        format!("{:.1} MB", b / (K * K))
    } else {
        format!("{:.2} GB", b / (K * K * K))
    }
}

pub fn fmt_speed(bps: f64) -> String {
    if bps <= 0.0 {
        String::new()
    } else {
        format!("{}/s", fmt_size(bps.max(1.0) as u64))
    }
}

/// Round a peak up to the next power-of-two binary step (64 KiB, 128 KiB,
/// 256 KiB …). `fmt_size` is 1024-based, so decimal 1/2/5 steps would print
/// awkward labels like "4.8 MB/s" at the top gridline.
pub(crate) fn nice_scale(v: f64) -> f64 {
    const FLOOR: f64 = 64.0 * 1024.0;
    const CEILING: f64 = 1024.0 * 1024.0 * 1024.0;
    if !v.is_finite() || v <= 0.0 {
        return FLOOR;
    }
    let mut step = FLOOR;
    while step < v && step < CEILING {
        step *= 2.0;
    }
    step
}

/// Horizontal anchors for the three header columns of the speed panel.
fn speed_header_columns(l: f32, r: f32) -> (f32, f32, f32) {
    let pw = r - l;
    let c1 = (pw * 0.28).max(130.0);
    let c2 = (pw * 0.26).max(120.0);
    let x1 = l;
    let x2 = l + c1;
    let x3 = (x2 + c2).min(r - 180.0).max(x2 + 8.0);
    (x1, x2, x3)
}

/// A rounded progress bar. `color` lets finished/failed tasks keep their own
/// identity instead of every bar looking "in progress".
pub fn progress_bar(g: &mut Gfx, p: Palette, r: D2D_RECT_F, frac: f32, color: Color) {
    if r.right <= r.left || r.bottom <= r.top {
        return;
    }
    let rad = (r.bottom - r.top) / 2.0;
    g.round(r, rad, p.subtle);
    let f = frac.clamp(0.0, 1.0);
    if f > 0.0 {
        let w = ((r.right - r.left) * f).max(r.bottom - r.top);
        g.round(gfx::rect(r.left, r.top, r.left + w, r.bottom), rad, color);
    }
}

/// Emits throttled progress from the worker thread. Posting on every
/// WinHttpReadData chunk would flood the message queue for fast connections;
/// 80 ms or 1% of the file is enough for a smooth bar.
pub struct Progress {
    id: Option<u64>,
    hwnd: usize,
    name: String,
    done: u64,
    total: u64,
    speed: f64,
    disk_speed: f64,
    written: u64,
    last_written: u64,
    tick: Instant,
    last_done: u64,
    last_pct: i32,
    pub posts: usize,
}

impl Progress {
    pub fn new(id: Option<u64>, hwnd: usize, name: &str) -> Self {
        Self {
            id,
            hwnd,
            name: name.to_string(),
            done: 0,
            total: 0,
            speed: 0.0,
            disk_speed: 0.0,
            written: 0,
            last_written: 0,
            tick: Instant::now(),
            last_done: 0,
            last_pct: -1,
            posts: 0,
        }
    }

    /// Bytes confirmed by `write_all`. Counting over wall-clock windows (not
    /// the duration of the write call) keeps disk throughput comparable to
    /// network throughput: a slow disk makes this number lag behind.
    pub fn written(&mut self, n: usize) {
        self.written += n as u64;
    }

    pub fn set_total(&mut self, total: u64) {
        self.total = total;
        self.emit(true);
    }

    /// Seed the counter with already-persisted bytes so a resumed download
    /// starts its bar at the correct percentage instead of jumping from 0.
    pub fn set_done(&mut self, done: u64) {
        self.done = done;
        self.written = done;
        self.last_done = done;
        self.last_written = done;
        self.last_pct = -1;
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn add(&mut self, n: usize) {
        self.done += n as u64;
        let now = Instant::now();
        let elapsed = now.duration_since(self.tick).as_secs_f64();
        if elapsed >= 0.08 {
            let delta = self.done.saturating_sub(self.last_done);
            let delta_disk = self.written.saturating_sub(self.last_written);
            let instant = if elapsed > 0.0 {
                delta as f64 / elapsed
            } else {
                0.0
            };
            let instant_disk = if elapsed > 0.0 {
                delta_disk as f64 / elapsed
            } else {
                0.0
            };
            self.speed = if self.speed == 0.0 {
                instant
            } else {
                self.speed * 0.65 + instant * 0.35
            };
            self.disk_speed = if self.disk_speed == 0.0 {
                instant_disk
            } else {
                self.disk_speed * 0.65 + instant_disk * 0.35
            };
            self.tick = now;
            self.last_done = self.done;
            self.last_written = self.written;
        }
        let pct = self
            .done
            .checked_mul(100)
            .and_then(|v| v.checked_div(self.total))
            .map(|v| v as i32)
            .unwrap_or(-1);
        if pct >= 0 && pct != self.last_pct {
            self.last_pct = pct;
            self.emit(false);
        }
    }

    fn emit(&mut self, _force: bool) {
        self.posts += 1;
        if self.hwnd == 0 {
            return;
        }
        match self.id {
            Some(id) => post(
                self.hwnd,
                WM_APP_DL_PROGRESS,
                Payload::DlProgress {
                    id,
                    done: self.done,
                    total: self.total,
                    speed: self.speed,
                    disk: self.disk_speed,
                },
            ),
            None => post(
                self.hwnd,
                crate::app::WM_APP_STATUS,
                Payload::Status(format!("正在下载 {} … {}", self.name, fmt_size(self.done))),
            ),
        }
    }
}

pub fn open_folder(path: &str) {
    // Selects the file in Explorer without executing it — the low-risk
    // secondary action for users who want the installer file itself.
    //
    // `/select,` and the path MUST be two separate arguments. On Windows
    // `Command` quotes each argument independently: passing them as one
    // string makes it emit `"/select,C:\Program Files\App\app.exe"` — a
    // single quoted token whose switch name literally starts with a quote,
    // which Explorer cannot parse, so it silently falls back to Documents.
    // The reported "定位 always lands in Documents" bug came from exactly
    // that. With two arguments Rust emits `/select, "C:\Program Files\..."`
    // and Explorer selects the file correctly even when the path has spaces.
    let _ = std::process::Command::new("explorer.exe")
        .args(explorer_select_args(path))
        .spawn();
}

/// The two arguments Explorer needs. Kept separate on purpose: Windows
/// `Command` quotes each argument on its own, and joining these into one
/// string makes the whole `/select,C:\…` token get quoted — which Explorer
/// cannot parse and answers by opening Documents.
fn explorer_select_args(path: &str) -> [&str; 2] {
    ["/select,", path]
}

/// Launch a downloaded package through the shell. `ShellExecuteExW` respects
/// the file association and, unlike `CreateProcess`, honours the installer's
/// manifest: a package that requests elevation triggers the normal UAC prompt,
/// `.msi` goes through msiexec, and archives open in Explorer.
///
/// `SEE_MASK_NOCLOSEPROCESS` is requested so the caller can wait for the
/// installer to actually finish before rescanning the uninstall registry —
/// a scan right after launch would still see the old version. The handle is
/// `None` when the shell handed the file to an already-running process (DDE)
/// and there is nothing to wait on.
///
/// Only paths produced by our own verified downloader reach this function.
pub fn run_installer(path: &str) -> Result<Option<HANDLE>, String> {
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        return Err("安装包文件不存在，可能已被移动或删除".into());
    }
    let file = HSTRING::from(path);
    let verb = w!("open");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // A failed call leaves `hInstApp` holding the legacy ShellExecute error
    // code, which is what `shell_error` translates.
    unsafe {
        if ShellExecuteExW(&mut info).is_err() {
            let code = info.hInstApp.0 as isize;
            return Err(shell_error(if code > 0 { code } else { 31 }));
        }
    }
    if info.hProcess.is_invalid() {
        Ok(None)
    } else {
        Ok(Some(info.hProcess))
    }
}

/// Translate the small integer error codes documented for ShellExecute into a
/// message an end user can act on. Unknown codes keep the raw number so a
/// support report is still useful.
fn shell_error(code: isize) -> String {
    match code {
        0 => "系统内存不足，无法启动安装程序".into(),
        2 => "找不到安装包文件".into(),
        3 => "安装包的路径无效".into(),
        5 => "系统拒绝访问该安装包".into(),
        8 => "系统资源不足，无法启动安装程序".into(),
        11 => "安装包格式无效，不是可执行的程序".into(),
        26 => "安装包正被其他程序占用，请稍后重试".into(),
        27 => "缺少文件关联，无法打开该安装包".into(),
        31 => "没有关联的程序可以打开该安装包".into(),
        _ => format!("系统未能启动安装程序（错误码 {}）", code),
    }
}

impl AppState {
    /// Start the installer for a finished download. Only a `Done` task with a
    /// verified path can reach here, so we never launch a half-written `.part`.
    /// Validation, hashing and the launch itself run on a worker thread: the
    /// UAC prompt can stay open for as long as the user likes without freezing
    /// the window. The result arrives as `WM_APP_INSTALL_STARTED`.
    pub fn install_task(&mut self, id: u64) {
        // A portable package is finished the moment the file lands. Running it
        // would flash a console and print help, so the primary action becomes
        // "show me the file".
        if let Some(t) = self
            .downloads
            .iter()
            .find(|t| t.id == id && t.portable && t.state == DlState::Done)
        {
            let (name, path) = (t.name.clone(), t.path.clone());
            self.status = match path {
                Some(p) => {
                    open_folder(&p);
                    format!("{} 是便携包，已保存到下载目录", name)
                }
                None => format!("{} 的下载文件已丢失，请重新获取", name),
            };
            return;
        }
        let Some(t) = self.downloads.iter().find(|t| t.id == id) else {
            return;
        };
        if t.state != DlState::Done || t.installing {
            return;
        }
        let name = t.name.clone();
        // Single-writer install queue: never launch two installers at once.
        // A second click while the first installer is running queues the app
        // once (persisted in state.db.download_queue) and does not duplicate.
        if crate::queue::active_name().is_some() {
            if !crate::queue::pending_contains(&name, "install") {
                crate::queue::enqueue(&name, "install");
            }
            let waiting = crate::queue::pending_count();
            self.status = format!("{} 已加入安装队列（{} 个等待中）", name, waiting);
            self.invalidate();
            return;
        }
        // Nothing is running. Rows left over from a crashed session are stale
        // (the per-task busy flag is not persisted and would never clear), so
        // they must not sit in front of what was just clicked.
        crate::queue::clear_pending();
        crate::queue::enqueue(&name, "install");
        let Some(op) = crate::queue::take_next() else {
            self.invalidate();
            return;
        };
        self.launch_active_install(op);
    }

    /// Start the next waiting operation once the writer slot is free. Entries
    /// whose task no longer exists (removed, or a different state) are dropped
    /// instead of blocking the queue forever.
    fn start_next_queued_install(&mut self) {
        loop {
            let Some(op) = crate::queue::next_pending() else {
                return;
            };
            let exists = self
                .downloads
                .iter()
                .any(|t| t.name == op.name && t.state == DlState::Done && !t.installing);
            if !exists {
                crate::queue::cancel(op.id);
                continue;
            }
            let Some(active) = crate::queue::take_next() else {
                return;
            };
            self.launch_active_install(active);
            return;
        }
    }

    /// Launch the installer for the active queue operation on a worker thread.
    /// Everything that can block — file hashing, `ShellExecuteEx` waiting on
    /// the UAC consent dialog — happens there, never on the UI thread.
    fn launch_active_install(&mut self, op: crate::queue::Operation) {
        let Some(t) = self
            .downloads
            .iter_mut()
            .rev()
            .find(|t| t.name == op.name && t.state == DlState::Done)
        else {
            // The task vanished between queueing and starting; release the slot
            // so the rest of the queue keeps moving.
            crate::queue::finish_active("cancelled", Some("任务已不存在"));
            self.start_next_queued_install();
            return;
        };
        t.installing = true;
        let id = t.id;
        let name = t.name.clone();
        let path = t.path.clone();
        let expected = t.hash.clone();
        let publisher = t.publisher.clone();
        self.status = format!("正在启动 {} 的安装程序…", name);
        self.invalidate();
        let hwnd = self.hwnd_usize();
        std::thread::spawn(move || {
            let checked = match path.as_deref() {
                None => Err("安装包路径已丢失".to_string()),
                Some(p) => updates_ui::validate_package_file(p).and_then(|_| {
                    if let Some(want) = expected.as_deref() {
                        updates_ui::verify_hash(p, want, &name, publisher.as_deref())
                            .map(|_| ())
                            .map_err(|e| e.message)?;
                    }
                    Ok(())
                }),
            };
            let (handle, error, validation_failed) = match checked {
                Err(e) => (None, Some(e), true),
                Ok(()) => {
                    let p = path.as_deref().unwrap_or_default();
                    match crate::queue::with_writer(|| run_installer(p)) {
                        Ok(h) => (h.map(|h| h.0 as usize), None, false),
                        Err(e) => (None, Some(e), false),
                    }
                }
            };
            post(
                hwnd,
                WM_APP_INSTALL_STARTED,
                Payload::InstallStarted {
                    id,
                    name,
                    handle,
                    error,
                    validation_failed,
                },
            );
        });
    }

    /// Worker result for an install launch. On failure the writer slot is
    /// released here, so a bad package can never freeze every later install;
    /// on success a waiter thread posts `InstallDone` when the installer exits.
    pub(crate) fn on_install_started(
        &mut self,
        id: u64,
        name: String,
        handle: Option<usize>,
        error: Option<String>,
        validation_failed: bool,
    ) {
        if let Some(e) = error {
            if let Some(t) = self.downloads.iter_mut().find(|t| t.id == id) {
                t.installing = false;
                if validation_failed {
                    t.state = DlState::Failed;
                    t.error = Some(e.clone());
                }
            }
            crate::queue::finish_active("failed", Some(&e));
            self.status = format!("无法启动 {} 的安装程序：{}", name, e);
            self.start_next_queued_install();
            self.invalidate();
            return;
        }
        crate::installed::invalidate_cache();
        // Rescan only once the installer has exited: a scan now would still
        // read the old version from the uninstall keys, and the user would
        // keep seeing the same update listed.
        let hwnd = self.hwnd_usize();
        std::thread::spawn(move || {
            match handle {
                // `HANDLE` is a raw pointer and not `Send`, so it was carried
                // into the UI payload as an integer and back again here.
                Some(p) => unsafe {
                    let h = HANDLE(p as *mut std::ffi::c_void);
                    WaitForSingleObject(h, INFINITE);
                    let _ = CloseHandle(h);
                },
                // The shell used DDE and gave us no process to watch. Give the
                // installer time to finish, then rescan once.
                None => std::thread::sleep(std::time::Duration::from_secs(30)),
            }
            post(hwnd, WM_APP_INSTALL_DONE, Payload::InstallDone);
        });
        self.status = format!("已启动 {} 的安装程序  ·  安装完成后会自动刷新列表", name);
        self.invalidate();
    }

    /// The awaited installer exited. Clear every busy flag, release the writer
    /// slot and immediately start the next queued install, if any.
    pub fn finish_installs(&mut self) {
        for t in &mut self.downloads {
            t.installing = false;
        }
        let finished = crate::queue::finish_active("ok", None);
        if finished.is_some() && crate::queue::pending_count() > 0 {
            self.start_next_queued_install();
        }
    }

    /// Reuse an existing task instead of downloading the same app twice.
    /// A Paused task is reused too, so re-clicking "获取" on a half-downloaded
    /// app resumes it instead of creating a duplicate.
    #[allow(clippy::too_many_arguments)]
    pub fn new_download(
        &mut self,
        name: &str,
        url: &str,
        logo: Option<String>,
        hash: Option<String>,
        publisher: Option<String>,
        portable: bool,
    ) -> u64 {
        if let Some(t) = self.downloads.iter_mut().rev().find(|t| {
            t.name == name
                && matches!(
                    t.state,
                    DlState::Queued | DlState::Downloading | DlState::Paused
                )
        }) {
            // A source may republish the same URL with a new digest. Keep the
            // stricter value so a resumed task is still verified.
            if hash.is_some() {
                t.hash = hash;
            }
            t.portable |= portable;
            if t.publisher.is_none() {
                t.publisher = publisher;
            }
            return t.id;
        }
        self.next_dl_id += 1;
        let id = self.next_dl_id;
        self.downloads.push(DlTask {
            id,
            name: name.to_string(),
            url: url.to_string(),
            logo,
            hash,
            state: DlState::Queued,
            done: 0,
            total: 0,
            speed: 0.0,
            disk_speed: 0.0,
            path: None,
            error: None,
            installing: false,
            cancel: Arc::new(AtomicBool::new(false)),
            failover: false,
            portable,
            publisher,
            note: None,
            verified: None,
            stopping: false,
        });
        id
    }

    /// Bytes free on the volume that holds the temporary `.part` files.
    /// `None` when the query fails, in which case the transfer proceeds and a
    /// real write error reports the problem.
    fn free_space(dir: &str) -> Option<u64> {
        let wide = HSTRING::from(dir);
        let mut free = 0u64;
        let mut total = 0u64;
        let mut free_total = 0u64;
        unsafe {
            GetDiskFreeSpaceExW(
                &wide,
                Some(&mut free),
                Some(&mut total),
                Some(&mut free_total),
            )
            .ok()?;
        }
        Some(free)
    }

    /// A full disk should fail before the first byte, not after a long wait
    /// and a truncated `.part`. Keep the same 64 MB headroom the update path
    /// uses so both flows behave the same.
    pub(crate) fn disk_headroom_ok() -> Result<(), String> {
        const HEADROOM: u64 = 64 * 1024 * 1024;
        let dir = updates_ui::temp_dir();
        match Self::free_space(&dir.to_string_lossy()) {
            Some(free) if free < HEADROOM => Err(format!(
                "磁盘空间不足（剩余 {}，至少需要 {}+）",
                fmt_size(free),
                fmt_size(HEADROOM)
            )),
            _ => Ok(()),
        }
    }

    /// Queue a task and let the pump decide when it actually runs. Keeping
    /// the concurrency cap here (instead of "one thread per click") is what
    /// stops a batch of twenty clicks from saturating the line.
    pub fn start_task(&mut self, id: u64) {
        let Some(t) = self.downloads.iter_mut().find(|t| t.id == id) else {
            return;
        };
        // Already transferring: nothing to do. A Queued task must still fall
        // through to `pump()`, otherwise a freshly created task (which is born
        // Queued) would sit in the list forever waiting for someone to kick the
        // scheduler.
        if t.state == DlState::Downloading || t.stopping {
            return;
        }
        if let Err(e) = Self::disk_headroom_ok() {
            t.state = DlState::Failed;
            t.error = Some(e);
            return;
        }
        let resume_from = updates_ui::partial_bytes(&t.name, &t.url);
        t.state = DlState::Queued;
        t.done = resume_from;
        // Keep the known total across a resume so the bar doesn't collapse;
        // a fresh download probes it from the first response header.
        if resume_from == 0 {
            t.total = 0;
        }
        t.speed = 0.0;
        t.disk_speed = 0.0;
        t.error = None;
        t.cancel.store(false, Ordering::Relaxed);
        self.save_downloads();
        self.pump();
    }

    /// Transfers currently holding a download slot (queued tasks do not).
    pub fn running_count(&self) -> usize {
        self.downloads
            .iter()
            .filter(|t| t.state == DlState::Downloading)
            .count()
    }

    /// Start queued tasks while there is a free slot. Called after queueing,
    /// after a task finishes and after a pause frees its slot.
    pub(crate) fn pump(&mut self) {
        while self.running_count() < max_concurrent() {
            let Some(id) = self
                .downloads
                .iter()
                .find(|t| t.state == DlState::Queued)
                .map(|t| t.id)
            else {
                break;
            };
            self.spawn_task(id);
        }
        // Recompute the status line only when something is actually waiting.
        let waiting = self
            .downloads
            .iter()
            .filter(|t| t.state == DlState::Queued)
            .count();
        if waiting > 0 {
            self.status = format!("{} 个下载正在排队，完成后自动开始", waiting);
            self.invalidate();
        }
    }

    fn spawn_task(&mut self, id: u64) {
        let Some(t) = self.downloads.iter_mut().find(|t| t.id == id) else {
            return;
        };
        let resume_from = updates_ui::partial_bytes(&t.name, &t.url);
        t.state = DlState::Downloading;
        t.stopping = false;
        t.done = resume_from;
        t.speed = 0.0;
        t.disk_speed = 0.0;
        t.error = None;
        t.cancel.store(false, Ordering::Relaxed);
        let (name, url, hash, cancel, publisher) = (
            t.name.clone(),
            t.url.clone(),
            t.hash.clone(),
            t.cancel.clone(),
            t.publisher.clone(),
        );
        let h = self.hwnd_usize();
        self.status = if resume_from > 0 {
            format!("继续下载 {}（已保存 {}）…", name, fmt_size(resume_from))
        } else {
            format!("开始下载 {} …", name)
        };
        self.save_downloads();
        self.invalidate();
        std::thread::spawn(move || {
            // `gh:owner/repo`, `ms:PRODUCTID` and `choco:PACKAGE` are promises,
            // not addresses: the current asset only exists at download time, so
            // resolution runs here rather than during catalog building.
            let part_key = url.clone();
            let mut url = url;
            let mut hash = hash;
            if url.starts_with("gh:") || url.starts_with("ms:") || url.starts_with("choco:") {
                post(
                    h,
                    crate::app::WM_APP_STATUS,
                    Payload::Status(format!("正在解析 {} 的最新安装包…", name)),
                );
                match crate::source::resolve_lazy(&url) {
                    Ok(crate::source::Lazy::Link(real, digest)) => {
                        url = real;
                        // Store digests change with every version, so a feed
                        // that pinned one must not outlive a fresh manifest.
                        if hash.is_none() {
                            hash = digest;
                        }
                    }
                    // Some Chocolatey packages ship the installer inside the
                    // package itself; those bytes are written out here.
                    Ok(crate::source::Lazy::Bytes { bytes, ext }) => {
                        let result = crate::updates_ui::save_local_package(
                            &name,
                            &bytes,
                            &ext,
                            hash.as_deref(),
                        )
                        .map(|path| crate::updates_ui::Delivered {
                            path,
                            note: None,
                            trust: if hash.is_some() {
                                crate::trust::Trust::Hash
                            } else {
                                crate::trust::Trust::Link
                            },
                        });
                        post(h, WM_APP_DL_DONE, Payload::DlDone { id, result });
                        return;
                    }
                    Err(e) => {
                        let failure = Failure::link_dead(e);
                        post(
                            h,
                            WM_APP_DL_DONE,
                            Payload::DlDone {
                                id,
                                result: Err(failure),
                            },
                        );
                        return;
                    }
                }
            }
            // Transient failures (server hiccup, Wi-Fi roam) are common for
            // multi-hundred-MB installers. Retry twice with backoff; every
            // attempt resumes from the `.part` left by the previous one, so a
            // retry never re-downloads what already landed on disk.
            let mut attempt = 0u32;
            let result = loop {
                let already = updates_ui::partial_bytes(&name, &url);
                let r = updates_ui::download_package_ex(
                    &name,
                    &url,
                    h,
                    Some(id),
                    Some(cancel.clone()),
                    already > 0,
                    hash.as_deref(),
                    publisher.as_deref(),
                    Some(&part_key),
                );
                // Only a transient failure (network hiccup, 5xx, truncated
                // stream) is worth retrying the same address. A dead link, a
                // digest mismatch or a local disk error is deterministic.
                if r.is_ok()
                    || cancel.load(Ordering::Relaxed)
                    || attempt >= MAX_RETRIES
                    || r.as_ref().is_err_and(|e| !e.retry_same_url())
                {
                    break r;
                }
                attempt += 1;
                let wait = 2u64 * attempt as u64;
                post(
                    h,
                    crate::app::WM_APP_STATUS,
                    Payload::Status(format!(
                        "{} 中断，{} 秒后自动重试（{}/{}）…",
                        name, wait, attempt, MAX_RETRIES
                    )),
                );
                if !sleep_cancelable(wait, &cancel) {
                    break Err(Failure::cancelled("已暂停"));
                }
            };
            // A checksum that never matches the served bytes is a broken
            // mirror pair, not a flaky link: remember it so the row stops
            // being offered instead of failing on every retry.
            if let Err(e) = &result
                && e.kind == FailureKind::Integrity
                && part_key.starts_with("choco:")
            {
                crate::choco::poison_broken_link(&part_key, &url);
            }
            post(h, WM_APP_DL_DONE, Payload::DlDone { id, result });
        });
    }

    /// Persist the durable part of every task. Called whenever state changes
    /// (start / pause / finish / remove). Cheap: a handful of small JSON rows.
    pub(crate) fn save_downloads(&self) {
        use crate::persist::{self, SavedState, TaskSnapshot};
        let snap: Vec<TaskSnapshot> = self
            .downloads
            .iter()
            .map(|t| TaskSnapshot {
                name: t.name.clone(),
                url: t.url.clone(),
                logo: t.logo.clone(),
                hash: t.hash.clone(),
                state: SavedState::from(t.state),
                done: updates_ui::partial_bytes(&t.name, &t.url),
                total: t.total,
                path: t.path.clone(),
                error: t.error.clone(),
                portable: t.portable,
                publisher: t.publisher.clone(),
                note: t.note.clone(),
                verified: t.verified,
            })
            .collect();
        persist::save(&snap);
    }

    /// Rebuild tasks from `downloads.json` on startup. A "Downloading" state
    /// saved by a killed process becomes `Paused` (never auto-reconnect), and
    /// a done task whose file vanished is marked failed with a clear message.
    pub(crate) fn restore_downloads(&mut self) {
        let restored_queue = crate::queue::restore();
        if restored_queue > 0 {
            net::log(&format!("QUEUE restored={restored_queue} from state.db"));
        }
        let snaps = crate::persist::load();
        if snaps.is_empty() {
            return;
        }
        let mut restored = 0usize;
        let mut resumed_bytes = 0u64;
        for s in snaps {
            if s.name.is_empty() || !is_restorable_url(&s.url) {
                continue;
            }
            self.next_dl_id += 1;
            let mut state = DlState::from(s.state);
            let mut path = s.path.clone();
            // Snapshots written by 0.9.1 and earlier keep the raw CDN body in
            // `error`; rewrite them on the way in so an upgrade immediately
            // shows a readable line instead of a JSON blob.
            let mut error = s.error.clone().map(|e| sanitize_error(&e));
            let saved_done = updates_ui::partial_bytes(&s.name, &s.url);
            match state {
                DlState::Done => {
                    let alive = path
                        .as_deref()
                        .is_some_and(|p| std::path::Path::new(p).is_file());
                    if !alive {
                        state = DlState::Failed;
                        error = Some("安装包已不在下载目录中，请重新下载".into());
                        path = None;
                    }
                }
                DlState::Paused | DlState::Downloading | DlState::Queued => {
                    if saved_done > 0 {
                        state = DlState::Paused;
                        resumed_bytes += saved_done;
                    } else {
                        state = DlState::Canceled;
                    }
                }
                _ => {}
            }
            self.downloads.push(DlTask {
                id: self.next_dl_id,
                name: s.name,
                url: s.url,
                logo: s.logo,
                hash: s.hash,
                state,
                done: saved_done,
                total: if saved_done > 0 { s.total } else { 0 },
                speed: 0.0,
                disk_speed: 0.0,
                path,
                error,
                installing: false,
                cancel: Arc::new(AtomicBool::new(false)),
                failover: false,
                portable: s.portable,
                publisher: s.publisher,
                note: s.note,
                verified: s.verified,
                stopping: false,
            });
            restored += 1;
        }
        if restored > 0 {
            Self::net_log_restore(restored, resumed_bytes);
            self.sync_taskbar();
        }
    }

    /// Pause a running task: flip the cancel flag, let the worker stop, and
    /// keep its `.part` bytes. The state becomes `Paused` on the DONE callback.
    pub fn pause_task(&mut self, id: u64) {
        if let Some(t) = self.downloads.iter_mut().find(|t| t.id == id)
            && matches!(t.state, DlState::Downloading | DlState::Queued)
        {
            let name = t.name.clone();
            t.cancel.store(true, Ordering::Relaxed);
            t.state = DlState::Paused;
            t.stopping = true;
            t.speed = 0.0;
            t.disk_speed = 0.0;
            self.status = format!("已暂停 {}，进度已保存，可稍后继续", name);
            self.save_downloads();
            self.pump();
            self.invalidate();
        }
    }

    /// Resume a paused task (or retry a failed/cancelled one) from disk.
    pub fn resume_task(&mut self, id: u64) {
        self.start_task(id);
    }

    fn net_log_restore(restored: usize, resumed_bytes: u64) {
        crate::net::log(&format!(
            "RESTORE tasks={} resumable_bytes={}",
            restored, resumed_bytes
        ));
    }

    /// Mirror the queue onto the taskbar button: green while anything is
    /// transferring, amber when only paused jobs remain, hidden otherwise.
    /// Mirrors Explorer's own copy-dialog behaviour.
    pub(crate) fn sync_taskbar(&self) {
        let Some(tb) = &self.taskbar else { return };
        use windows::Win32::UI::Shell::{
            TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED,
        };
        let (mut done, mut total) = (0u64, 0u64);
        let (mut active, mut paused) = (0usize, 0usize);
        for t in &self.downloads {
            match t.state {
                DlState::Downloading | DlState::Queued => active += 1,
                DlState::Paused => paused += 1,
                _ => continue,
            }
            done += t.done;
            total += t.total;
        }
        unsafe {
            let hwnd = self.hwnd;
            if active > 0 {
                if total > 0 {
                    let _ = tb.SetProgressState(hwnd, TBPF_NORMAL);
                    let _ = tb.SetProgressValue(hwnd, done, total);
                } else {
                    let _ = tb.SetProgressState(hwnd, TBPF_INDETERMINATE);
                }
            } else if paused > 0 {
                let _ = tb.SetProgressState(hwnd, TBPF_PAUSED);
                if total > 0 {
                    let _ = tb.SetProgressValue(hwnd, done, total);
                }
            } else {
                let _ = tb.SetProgressState(hwnd, TBPF_NOPROGRESS);
            }
        }
    }

    pub fn on_dl_progress(&mut self, id: u64, done: u64, total: u64, speed: f64, disk: f64) {
        let Some(t) = self.downloads.iter_mut().find(|t| t.id == id) else {
            return;
        };
        // A batch job flips from "waiting" to "downloading" on its first
        // progress tick, so the page never shows nine bars moving at once.
        if t.state == DlState::Queued {
            t.state = DlState::Downloading;
        } else if t.state != DlState::Downloading {
            return;
        }
        t.done = done;
        if total > 0 {
            t.total = total;
        }
        t.speed = speed;
        t.disk_speed = disk;
        self.sync_taskbar();
        self.invalidate();
    }

    /// Result of the cross-source lookup started when a link died. `None`
    /// means no source could offer a replacement, so the task stays failed
    /// with the original error.
    pub fn on_fallback(&mut self, id: u64, url: Option<String>) {
        let Some(t) = self.downloads.iter_mut().find(|t| t.id == id) else {
            return;
        };
        let name = t.name.clone();
        match url {
            Some(u) if u != t.url => {
                t.url = u;
                t.error = None;
                t.done = 0;
                t.total = 0;
                // Failed (not Queued) so `start_task` does not short-circuit.
                t.state = DlState::Failed;
                self.status = format!("已为 {} 找到替代下载地址，正在重试…", name);
                self.start_task(id);
                self.invalidate();
            }
            Some(_) => {
                self.status = format!("{} 的下载链接仍然不可用", name);
                self.invalidate();
            }
            None => {
                self.status = format!("{} 的下载链接已失效，其他源也没有可用安装包", name);
                self.invalidate();
            }
        }
    }

    pub fn on_dl_done(&mut self, id: u64, result: Result<updates_ui::Delivered, Failure>) {
        let Some(t) = self.downloads.iter_mut().find(|t| t.id == id) else {
            return;
        };
        t.stopping = false;
        match result {
            Ok(done) => {
                let path = done.path.clone();
                t.state = DlState::Done;
                t.path = Some(path.clone());
                t.error = None;
                t.note = done.note.clone();
                t.verified = Some(done.trust);
                t.done = t.total.max(t.done);
                t.speed = 0.0;
                t.disk_speed = 0.0;
                // The installer now lives in the download folder; the staging partial
                // is redundant. Remove it after the rename/copy succeeded.
                let _ = std::fs::remove_file(updates_ui::part_path(&t.name, &t.url));
                let short = path.rsplit(['\\', '/']).next().unwrap_or(&path);
                self.status = match &done.note {
                    Some(signer) => format!("✓ {} 已下载（已核验发布者 {}）", t.name, signer),
                    None => format!("✓ {} 已下载到下载目录（{}）", t.name, short),
                };
                crate::toast::download_done(&t.name, short);
            }
            Err(e) => {
                // A pause pre-set this to Paused and flipped the cancel flag;
                // keep it Paused so "继续" is offered (bytes are on disk).
                t.state = if t.state == DlState::Paused {
                    DlState::Paused
                } else if t.cancel.load(Ordering::Relaxed) {
                    DlState::Canceled
                } else {
                    DlState::Failed
                };
                t.error = Some(e.message.clone());
                t.speed = 0.0;
                t.disk_speed = 0.0;
                // A third-party CDN object can disappear while the catalog
                // still advertises it. Ask the Lenovo source for the same app
                // once before giving up.
                let retryable = link_retryable(t.failover, &t.url, e.kind);
                let (name, id) = (t.name.clone(), t.id);
                self.status = format!("{} 下载未完成：{}", name, e.message);
                if retryable {
                    if let Some(t) = self.downloads.iter_mut().find(|t| t.id == id) {
                        t.failover = true;
                    }
                    let h = self.hwnd_usize();
                    let token = self.token.clone();
                    self.status = format!("{} 的直链已失效，正在从其他源重试…", name);
                    std::thread::spawn(move || {
                        let found = net::search(&token, &name).ok().and_then(|list| {
                            list.into_iter()
                                .filter(|a| {
                                    crate::source::normalise(&a.name)
                                        == crate::source::normalise(&name)
                                })
                                .find(|a| !a.download_url().is_empty())
                                .map(|a| a.download_url())
                        });
                        post(h, WM_APP_FALLBACK, Payload::Fallback { id, url: found });
                    });
                }
            }
        }
        // An installer may have just been run from Downloads. Re-scan the
        // uninstall keys so the updates badge does not keep nagging.
        if self.mode == crate::app::Mode::Updates {
            self.background_local_scan();
        }
        self.save_downloads();
        // A finished task frees its slot; give it to the next queued job.
        self.pump();
        self.sync_taskbar();
        self.invalidate();
    }

    pub fn cancel_task(&mut self, id: u64) {
        if let Some(t) = self.downloads.iter().find(|t| t.id == id) {
            t.cancel.store(true, Ordering::Relaxed);
            self.status = format!("正在取消 {} 的下载…", t.name);
            self.save_downloads();
            self.invalidate();
        }
    }

    pub fn retry_task(&mut self, id: u64) {
        self.start_task(id);
    }

    pub fn remove_task(&mut self, id: u64) {
        if let Some(t) = self.downloads.iter().find(|t| t.id == id) {
            t.cancel.store(true, Ordering::Relaxed);
            // Drop the partial file too — removing a task is an explicit
            // "forget this download" action, not a pause.
            let _ = std::fs::remove_file(updates_ui::part_path(&t.name, &t.url));
        }
        self.downloads.retain(|t| t.id != id);
        self.save_downloads();
        self.sync_taskbar();
        self.invalidate();
    }

    pub fn clear_finished(&mut self) {
        for t in &self.downloads {
            if !matches!(t.state, DlState::Queued | DlState::Downloading) {
                let _ = std::fs::remove_file(updates_ui::part_path(&t.name, &t.url));
            }
        }
        self.downloads
            .retain(|t| matches!(t.state, DlState::Queued | DlState::Downloading));
        self.status = "已清空下载记录".into();
        self.save_downloads();
        self.invalidate();
    }

    /// Newest task for an app — drives the card / detail button state.
    pub fn task_for(&self, name: &str) -> Option<&DlTask> {
        self.downloads.iter().rev().find(|t| t.name == name)
    }

    pub fn active_task(&self) -> Option<&DlTask> {
        self.downloads
            .iter()
            .rev()
            .find(|t| t.state == DlState::Downloading)
            .or_else(|| {
                self.downloads
                    .iter()
                    .rev()
                    .find(|t| t.state == DlState::Queued)
            })
    }

    pub fn active_count(&self) -> usize {
        self.downloads
            .iter()
            .filter(|t| matches!(t.state, DlState::Downloading | DlState::Queued))
            .count()
    }

    /// Called by the 500 ms window timer. Sampling on a fixed clock (rather
    /// than on each progress message) keeps the graph evenly spaced even when
    /// a fast connection emits dozens of updates per second.
    pub fn sample_speeds(&mut self) {
        let mut net = 0.0f64;
        let mut disk = 0.0f64;
        for t in &self.downloads {
            if t.state == DlState::Downloading {
                net += t.speed;
                disk += t.disk_speed;
            }
        }
        if self.speed_history.len() >= SPEED_SAMPLES {
            self.speed_history.pop_front();
        }
        self.speed_history.push_back(SpeedSample { net, disk });
    }

    pub fn dl_max_scroll(&self) -> i32 {
        let visible = (self.height as f32 - STATUS_H - DL_ROWS_TOP).max(0.0);
        let content = self.downloads.len() as f32 * (DL_ROW_H + GAP);
        (content - visible).max(0.0) as i32
    }

    // -----------------------------------------------------------------------
    // Download centre page
    // -----------------------------------------------------------------------

    pub fn dl_row_rect(&self, i: usize) -> Option<D2D_RECT_F> {
        let w = self.width as f32;
        let h = self.height as f32;
        let x0 = NAV_W + PAD;
        let x1 = w - PAD;
        // Three 80px actions + the icon/text band need ~450 px. MIN_W guarantees
        // 752, but keep the guard honest so no band can go negative.
        if x1 <= x0 + 460.0 {
            return None;
        }
        let top = DL_ROWS_TOP + i as f32 * (DL_ROW_H + GAP) - self.scroll_px();
        if top + DL_ROW_H < DL_ROWS_TOP || top > h - STATUS_H {
            return None;
        }
        Some(gfx::rect(x0, top, x1, top + DL_ROW_H))
    }

    /// Three right-aligned slots: primary (安装/取消/重试), secondary
    /// (打开位置/移除) and tertiary (移除). Kept disjoint at every width so a
    /// finished row can offer "安装" and "打开位置" at the same time.
    pub fn dl_buttons(r: D2D_RECT_F) -> (D2D_RECT_F, D2D_RECT_F, D2D_RECT_F) {
        (
            gfx::rect(r.right - 96.0, r.top + 32.0, r.right - 16.0, r.top + 64.0),
            gfx::rect(r.right - 180.0, r.top + 32.0, r.right - 104.0, r.top + 64.0),
            gfx::rect(r.right - 264.0, r.top + 32.0, r.right - 188.0, r.top + 64.0),
        )
    }

    fn clear_rect(&self) -> D2D_RECT_F {
        let w = self.width as f32;
        gfx::rect(w - 158.0, TOP_H + 20.0, w - PAD, TOP_H + 52.0)
    }

    /// Steam-style transfer monitor: two translucent bar series (instantaneous
    /// network / disk throughput) plus two smoothed trend lines, over a 36 s
    /// rolling window sampled by the window timer.
    fn render_speed_panel(&mut self, w: f32) {
        let p = self.gfx.pal;
        let panel = gfx::rect(
            NAV_W + PAD,
            DL_CHART_TOP,
            w - PAD,
            DL_CHART_TOP + DL_CHART_H,
        );
        if panel.right <= panel.left + 320.0 {
            return;
        }
        self.gfx.round(panel, 14.0, p.card);
        self.gfx.outline(panel, 14.0, p.border, 0.8);
        let l = panel.left + 16.0;
        let r = panel.right - 16.0;
        let t = panel.top;

        let hist: Vec<SpeedSample> = self.speed_history.iter().copied().collect();
        let mut net = 0.0f64;
        let mut disk = 0.0f64;
        let mut total_bytes = 0u64;
        for task in &self.downloads {
            total_bytes = total_bytes.saturating_add(task.done);
            if task.state == DlState::Downloading {
                net += task.speed;
                disk += task.disk_speed;
            }
        }
        let peak = hist
            .iter()
            .fold(net.max(disk), |m, s| m.max(s.net).max(s.disk));
        let scale = nice_scale(peak);
        let speed_text = |v: f64| {
            if v > 0.0 {
                fmt_speed(v)
            } else {
                "0 B/s".into()
            }
        };
        let net_text = speed_text(net);
        let disk_text = speed_text(disk);
        let peak_text = speed_text(peak);

        // Three proportional columns. Fixed offsets used to collide on a
        // 1000 DIP window: "累计/峰值" ran into the disk-speed label.
        let (x1, x2, x3) = speed_header_columns(l, r);

        self.gfx.text(
            "实时传输",
            gfx::rect(x1, t + 8.0, x2 - 8.0, t + 28.0),
            12,
            true,
            p.text,
        );
        self.gfx.text(
            &net_text,
            gfx::rect(x1, t + 26.0, x2 - 8.0, t + 54.0),
            21,
            true,
            p.accent,
        );
        self.gfx.text(
            "网络接收",
            gfx::rect(x1, t + 52.0, x2 - 8.0, t + 66.0),
            10,
            false,
            p.sub,
        );
        self.gfx.text(
            "写盘速度",
            gfx::rect(x2, t + 8.0, x3 - 8.0, t + 28.0),
            10,
            false,
            p.sub,
        );
        self.gfx.text(
            &disk_text,
            gfx::rect(x2, t + 26.0, x3 - 8.0, t + 52.0),
            16,
            true,
            p.disk_line,
        );
        self.gfx.text(
            &format!("累计 {}  ·  峰值 {}", fmt_size(total_bytes), peak_text),
            gfx::rect(x3, t + 8.0, r, t + 30.0),
            11,
            false,
            p.sub,
        );
        self.gfx
            .fill(gfx::rect(x3, t + 38.0, x3 + 8.0, t + 46.0), p.net_line);
        self.gfx.text(
            "网络",
            gfx::rect(x3 + 13.0, t + 32.0, x3 + 51.0, t + 54.0),
            10,
            false,
            p.sub,
        );
        self.gfx.fill(
            gfx::rect(x3 + 57.0, t + 38.0, x3 + 65.0, t + 46.0),
            p.disk_line,
        );
        self.gfx.text(
            "写盘",
            gfx::rect(x3 + 70.0, t + 32.0, x3 + 108.0, t + 54.0),
            10,
            false,
            p.sub,
        );
        self.gfx.text(
            "柱 = 瞬时  ·  线 = 趋势",
            gfx::rect(x3 + 114.0, t + 32.0, r, t + 54.0),
            10,
            false,
            p.sub,
        );

        let graph = gfx::rect(l, t + 70.0, r, t + 148.0);
        let gh = graph.bottom - graph.top;
        for i in 0..=3 {
            let y = graph.top + gh * i as f32 / 3.0;
            self.gfx
                .fill(gfx::rect(graph.left, y, graph.right, y + 0.6), p.border);
        }
        let slot = (graph.right - graph.left) / SPEED_SAMPLES as f32;
        let bar_w = (slot * 0.30).max(1.0);
        for (i, s) in hist.iter().enumerate() {
            let x = graph.left + i as f32 * slot;
            let hn = (s.net / scale).clamp(0.0, 1.0) as f32 * gh;
            let hd = (s.disk / scale).clamp(0.0, 1.0) as f32 * gh;
            if hn > 0.0 {
                self.gfx.fill(
                    gfx::rect(
                        x + slot * 0.10,
                        graph.bottom - hn,
                        x + slot * 0.10 + bar_w,
                        graph.bottom,
                    ),
                    p.net,
                );
            }
            if hd > 0.0 {
                self.gfx.fill(
                    gfx::rect(
                        x + slot * 0.55,
                        graph.bottom - hd,
                        x + slot * 0.55 + bar_w,
                        graph.bottom,
                    ),
                    p.disk,
                );
            }
        }
        // Smoothed trend lines over the same window.
        let smooth = |hist: &[SpeedSample], net_series: bool| -> Vec<f64> {
            let pick = |s: &SpeedSample| if net_series { s.net } else { s.disk };
            (0..hist.len())
                .map(|i| {
                    let a = pick(&hist[i.saturating_sub(1)]);
                    let b = pick(&hist[i]);
                    let c = pick(&hist[(i + 1).min(hist.len() - 1)]);
                    (a + 2.0 * b + c) / 4.0
                })
                .collect()
        };
        let y_of = |v: f64| graph.bottom - (v / scale).clamp(0.0, 1.0) as f32 * gh;
        if peak > 0.0 {
            for (series, color) in [(true, p.net_line), (false, p.disk_line)] {
                let values = smooth(&hist, series);
                for i in 1..values.len() {
                    let x0 = graph.left + (i as f32 - 0.5) * slot;
                    let x1 = graph.left + (i as f32 + 0.5) * slot;
                    self.gfx
                        .line(x0, y_of(values[i - 1]), x1, y_of(values[i]), color, 1.6);
                }
            }
        }
        self.gfx.text(
            &fmt_speed(scale),
            gfx::rect(
                graph.left + 4.0,
                graph.top + 2.0,
                graph.left + 96.0,
                graph.top + 18.0,
            ),
            10,
            false,
            p.sub,
        );
        // Axis labels sit on top of the newest bars; give them an opaque chip
        // so the numbers stay legible at full speed.
        self.gfx.fill(
            gfx::rect(
                graph.left + 2.0,
                graph.bottom - 17.0,
                graph.left + 28.0,
                graph.bottom - 1.0,
            ),
            p.card,
        );
        self.gfx.text(
            "0",
            gfx::rect(
                graph.left + 4.0,
                graph.bottom - 16.0,
                graph.left + 26.0,
                graph.bottom - 2.0,
            ),
            10,
            false,
            p.sub,
        );
        self.gfx.fill(
            gfx::rect(
                graph.right - 58.0,
                graph.bottom - 17.0,
                graph.right - 2.0,
                graph.bottom - 1.0,
            ),
            p.card,
        );
        self.gfx.text(
            "-36s",
            gfx::rect(
                graph.right - 56.0,
                graph.bottom - 16.0,
                graph.right - 4.0,
                graph.bottom - 2.0,
            ),
            10,
            false,
            p.sub,
        );
        if peak <= 0.0 {
            self.gfx.center_text(
                "开始下载后，这里会显示最近 36 秒的网络与写盘速度",
                gfx::rect(
                    graph.left,
                    graph.top + 18.0,
                    graph.right,
                    graph.bottom - 16.0,
                ),
                12,
                false,
                p.sub,
            );
        }
        self.gfx.text(
            "每 0.5 秒采样  ·  柱为瞬时速度（网络 / 写盘），折线为平滑趋势  ·  仅在本机统计",
            gfx::rect(l, t + 150.0, r, t + 166.0),
            10,
            false,
            p.sub,
        );
    }

    pub fn render_downloads(&mut self, w: f32, _h: f32) {
        let p = self.gfx.pal;
        let active = self.active_count();
        self.gfx.text(
            "下载管理",
            gfx::rect(NAV_W + PAD, TOP_H + 12.0, w - 200.0, TOP_H + 44.0),
            19,
            true,
            p.text,
        );
        let sub = if active > 0 {
            format!(
                "{} 个任务进行中  ·  共 {} 个任务  ·  文件保存在下载目录",
                active,
                self.downloads.len()
            )
        } else {
            format!(
                "共 {} 个任务  ·  完成后点「安装」运行安装包，或「打开位置」查看文件",
                self.downloads.len()
            )
        };
        self.gfx.text(
            &sub,
            gfx::rect(NAV_W + PAD, TOP_H + 46.0, w - 200.0, TOP_H + 72.0),
            11,
            false,
            p.sub,
        );
        let cr = self.clear_rect();
        draw_button(
            &mut self.gfx,
            p,
            cr,
            "清空已完成",
            false,
            self.hover == Some((HIT_DL_CLEAR, 0)),
            self.downloads
                .iter()
                .all(|t| matches!(t.state, DlState::Queued | DlState::Downloading)),
        );
        self.render_speed_panel(w);

        if self.downloads.is_empty() {
            let top = DL_ROWS_TOP;
            self.gfx.round(
                gfx::rect(NAV_W + PAD, top, w - PAD, top + 108.0),
                14.0,
                p.accent_soft,
            );
            self.gfx.center_text(
                "还没有下载任务",
                gfx::rect(NAV_W + PAD, top + 14.0, w - PAD, top + 56.0),
                17,
                true,
                p.text,
            );
            self.gfx.center_text(
                "在应用卡片或详情页点「获取」，这里会实时显示进度、速度和剩余大小",
                gfx::rect(NAV_W + PAD, top + 56.0, w - PAD, top + 94.0),
                12,
                false,
                p.sub,
            );
            return;
        }

        self.gfx.push_clip(gfx::rect(
            NAV_W,
            DL_ROWS_TOP,
            w,
            self.height as f32 - STATUS_H,
        ));
        for (i, t) in self.downloads.iter().enumerate() {
            let Some(r) = self.dl_row_rect(i) else {
                continue;
            };
            let hovered = self.hover.is_some_and(|(k, n)| n == i && is_dl_hit(k));
            self.gfx
                .round(r, 14.0, if hovered { p.hover } else { p.card });
            self.gfx
                .outline(r, 14.0, p.border, if hovered { 1.2 } else { 0.8 });

            let icon = gfx::rect(r.left + 16.0, r.top + 22.0, r.left + 72.0, r.top + 78.0);
            let key = t.logo.as_deref().unwrap_or("");
            if !self.gfx.bitmap(key, icon) {
                let (tile, ink) = crate::app::monogram_colors(&p, &t.name);
                self.gfx.round(icon, 12.0, tile);
                let ch: String = t.name.chars().take(1).collect();
                self.gfx.center_text(&ch, icon, 22, true, ink);
            }

            let tx = r.left + 88.0;
            // Three button slots occupy the right 264 px; keep every text and
            // progress band strictly to their left (0.4.0 negative-width bug).
            let text_right = r.right - 276.0;
            // Finished rows carry a trust badge; the name yields space to it.
            let trust = (t.state == DlState::Done).then(|| {
                t.verified.unwrap_or(if t.hash.is_some() {
                    crate::trust::Trust::Hash
                } else {
                    crate::trust::Trust::Link
                })
            });
            let badge_w = trust
                .map(|tr| (self.gfx.measure_width(tr.short(), 10, true) + 18.0).min(140.0))
                .unwrap_or(0.0);
            let name_right = if badge_w > 0.0 {
                text_right - badge_w - 8.0
            } else {
                text_right
            };
            self.gfx.text(
                &t.name,
                gfx::rect(tx, r.top + 14.0, name_right, r.top + 38.0),
                14,
                true,
                p.text,
            );
            if let Some(tr) = trust {
                let (bg, fg) = match tr {
                    crate::trust::Trust::Link => (p.subtle, p.sub),
                    _ => (p.accent_soft, p.accent),
                };
                let pill = gfx::rect(text_right - badge_w, r.top + 18.0, text_right, r.top + 38.0);
                self.gfx.round(pill, 9.0, bg);
                self.gfx.center_text(tr.short(), pill, 10, true, fg);
            }

            let (label, color) = match t.state {
                DlState::Queued => ("等待下载…".to_string(), p.sub),
                DlState::Downloading => {
                    let mut parts = vec![fmt_size(t.done)];
                    if t.total > 0 {
                        parts.push(fmt_size(t.total));
                    }
                    let mut s = parts.join(" / ");
                    if !fmt_speed(t.speed).is_empty() {
                        s.push_str(&format!("  ·  网络 {}", fmt_speed(t.speed)));
                    }
                    if !fmt_speed(t.disk_speed).is_empty() {
                        s.push_str(&format!("  ·  写盘 {}", fmt_speed(t.disk_speed)));
                    }
                    (s, p.sub)
                }
                DlState::Done => (
                    match &t.note {
                        Some(signer) => format!("已完成  ·  已核验发布者 {}", signer),
                        None => format!("已完成  ·  {}", fmt_size(t.done.max(t.total))),
                    },
                    p.success,
                ),
                DlState::Failed => (
                    format!("失败：{}", t.error.as_deref().unwrap_or("未知错误")),
                    p.danger,
                ),
                DlState::Paused => {
                    let mut s = format!("已暂停  ·  {}", fmt_size(t.done));
                    if t.total > 0 {
                        s.push_str(&format!(" / {}", fmt_size(t.total)));
                    }
                    s.push_str("  ·  进度已保存，可继续");
                    (s, p.sub)
                }
                DlState::Canceled => ("已取消下载".to_string(), p.sub),
            };
            self.gfx.text(
                &label,
                gfx::rect(tx, r.top + 42.0, text_right, r.top + 64.0),
                11,
                false,
                color,
            );

            let bar = gfx::rect(tx, r.top + 72.0, text_right, r.top + 80.0);
            let bar_color = if t.state == DlState::Failed {
                p.danger
            } else {
                p.accent
            };
            progress_bar(&mut self.gfx, p, bar, t.frac(), bar_color);
            // 0.4.0 used `r.right - 196` for the right edge while the left
            // edge was `text_right + 8` (= r.right - 192), producing a rect
            // with negative width and an invisible percentage.
            self.gfx.text(
                &t.percent(),
                gfx::rect(
                    text_right + 10.0,
                    r.top + 64.0,
                    text_right + 64.0,
                    r.top + 88.0,
                ),
                12,
                true,
                bar_color,
            );

            let (primary, secondary, tertiary) = Self::dl_buttons(r);
            match t.state {
                DlState::Downloading | DlState::Queued => {
                    draw_button(
                        &mut self.gfx,
                        p,
                        primary,
                        "暂停",
                        false,
                        self.hover == Some((HIT_DL_PAUSE, i)),
                        false,
                    );
                    draw_button(
                        &mut self.gfx,
                        p,
                        secondary,
                        "取消",
                        false,
                        self.hover == Some((HIT_DL_CANCEL, i)),
                        false,
                    );
                }
                DlState::Paused => {
                    draw_button(
                        &mut self.gfx,
                        p,
                        primary,
                        "继续",
                        true,
                        self.hover == Some((HIT_DL_RETRY, i)),
                        false,
                    );
                    draw_button(
                        &mut self.gfx,
                        p,
                        tertiary,
                        "移除",
                        false,
                        self.hover == Some((HIT_DL_REMOVE, i)),
                        false,
                    );
                }
                DlState::Done => {
                    let busy = t.installing;
                    // A portable package has nothing to install; the row keeps
                    // the same button position but names what it really does.
                    let label = if busy {
                        "安装中…"
                    } else if t.portable {
                        "打开位置"
                    } else {
                        "安装"
                    };
                    draw_button(
                        &mut self.gfx,
                        p,
                        primary,
                        label,
                        true,
                        self.hover == Some((HIT_DL_INSTALL, i)),
                        busy,
                    );
                    draw_button(
                        &mut self.gfx,
                        p,
                        secondary,
                        "打开位置",
                        false,
                        self.hover == Some((HIT_DL_OPEN, i)),
                        false,
                    );
                    draw_button(
                        &mut self.gfx,
                        p,
                        tertiary,
                        "移除",
                        false,
                        self.hover == Some((HIT_DL_REMOVE, i)),
                        false,
                    );
                }
                DlState::Failed | DlState::Canceled => {
                    draw_button(
                        &mut self.gfx,
                        p,
                        primary,
                        "重试",
                        true,
                        self.hover == Some((HIT_DL_RETRY, i)),
                        false,
                    );
                    draw_button(
                        &mut self.gfx,
                        p,
                        tertiary,
                        "移除",
                        false,
                        self.hover == Some((HIT_DL_REMOVE, i)),
                        false,
                    );
                }
            }
        }
        self.gfx.pop_clip();
    }

    /// Compact live progress shown in the bottom bar on every page.
    pub fn render_status_progress(&mut self, w: f32, h: f32) {
        let p = self.gfx.pal;
        let Some((name, pct, speed, disk, frac)) = self.active_task().map(|t| {
            (
                t.name.clone(),
                t.percent(),
                fmt_speed(t.speed),
                fmt_speed(t.disk_speed),
                t.frac(),
            )
        }) else {
            return;
        };
        let x0 = (w - 400.0).max(200.0);
        let x1 = w - 196.0;
        if x1 <= x0 + 120.0 {
            return;
        }
        let caption = if disk.is_empty() {
            format!("{}  {}  {}", name, pct, speed)
        } else {
            format!("{}  {}  网 {}  盘 {}", name, pct, speed, disk)
        };
        self.gfx.text(
            &caption,
            gfx::rect(x0, h - STATUS_H + 2.0, x1, h - STATUS_H + 18.0),
            10,
            false,
            p.sub,
        );
        progress_bar(
            &mut self.gfx,
            p,
            gfx::rect(x0, h - STATUS_H + 23.0, x1, h - STATUS_H + 29.0),
            frac,
            p.accent,
        );
    }
}

fn is_dl_hit(k: u8) -> bool {
    matches!(
        k,
        HIT_DL_CANCEL | HIT_DL_RETRY | HIT_DL_INSTALL | HIT_DL_OPEN | HIT_DL_REMOVE | HIT_DL_PAUSE
    )
}

pub(crate) fn focus_targets(st: &AppState) -> Vec<FocusHit> {
    let mut out = Vec::with_capacity(1 + st.downloads.len() * 3);
    out.push(FocusHit::new(st.clear_rect(), HIT_DL_CLEAR, 0));
    for i in 0..st.downloads.len() {
        let Some(r) = st.dl_row_rect(i) else {
            continue;
        };
        let (primary, secondary, tertiary) = AppState::dl_buttons(r);
        let t = &st.downloads[i];
        let kind = match t.state {
            DlState::Downloading | DlState::Queued => HIT_DL_PAUSE,
            DlState::Done => HIT_DL_INSTALL,
            _ => HIT_DL_RETRY,
        };
        out.push(FocusHit::new(primary, kind, i));
        // A running row puts "取消" (throw the partial bytes away) in the
        // second slot, right next to "暂停" (keep them for later).
        if matches!(t.state, DlState::Downloading | DlState::Queued) {
            out.push(FocusHit::new(secondary, HIT_DL_CANCEL, i));
        }
        // "打开位置" only exists on a finished row; "移除" lives in the
        // leftmost slot so it stays put across Done and Failed states.
        if t.state == DlState::Done {
            out.push(FocusHit::new(secondary, HIT_DL_OPEN, i));
        }
        if matches!(
            t.state,
            DlState::Done | DlState::Failed | DlState::Canceled | DlState::Paused
        ) {
            out.push(FocusHit::new(tertiary, HIT_DL_REMOVE, i));
        }
    }
    out
}

pub(crate) fn hit_targets(st: &AppState, x: f32, y: f32) -> Option<(u8, usize)> {
    focus_targets(st)
        .into_iter()
        .find(|f| in_rect(x, y, f.rect))
        .map(|f| f.target)
}

pub(crate) fn apply(st: &mut AppState, kind: u8, i: usize) {
    let Some(id) = st.downloads.get(i).map(|t| t.id) else {
        return;
    };
    let path = st.downloads.get(i).and_then(|t| t.path.clone());
    match kind {
        HIT_DL_CANCEL => st.cancel_task(id),
        HIT_DL_PAUSE => st.pause_task(id),
        HIT_DL_RETRY => st.retry_task(id),
        HIT_DL_REMOVE => st.remove_task(id),
        HIT_DL_INSTALL => st.install_task(id),
        HIT_DL_OPEN => {
            if let Some(p) = path {
                open_folder(&p);
                st.status = "已在资源管理器中选中安装包".into();
                st.invalidate();
            }
        }
        HIT_DL_CLEAR => st.clear_finished(),
        _ => {}
    }
}

/// Status bar hit: jumping straight to the download centre.
pub(crate) fn status_hit(st: &AppState, x: f32, y: f32) -> bool {
    let w = st.width as f32;
    let h = st.height as f32;
    st.active_task().is_some()
        && y >= h - STATUS_H
        && y <= h
        && x >= (w - 400.0).max(200.0)
        && x <= w - 196.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_select_keeps_switch_and_path_as_separate_args() {
        // Joining these into a single `/select,C:\Program Files\...` string is
        // the bug: Windows then quotes the entire token and Explorer opens
        // Documents. They must stay as two args so only the path is quoted.
        let path = r"C:\Program Files\JetBrains\IntelliJ IDEA 2026.2.2\bin\idea64.exe";
        let args = explorer_select_args(path);
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "/select,");
        assert_eq!(args[1], path);
        // The switch must never absorb the path.
        assert!(!args[0].contains("Program Files"));
    }

    fn task(state: DlState, done: u64, total: u64) -> DlTask {
        DlTask {
            id: 1,
            name: "Test".into(),
            url: String::new(),
            logo: None,
            hash: None,
            state,
            done,
            total,
            speed: 0.0,
            disk_speed: 0.0,
            path: None,
            error: None,
            installing: false,
            cancel: Arc::new(AtomicBool::new(false)),
            failover: false,
            portable: false,
            publisher: None,
            note: None,
            verified: None,
            stopping: false,
        }
    }

    #[test]
    fn backoff_sleep_stops_when_the_task_is_paused() {
        let cancel = AtomicBool::new(true);
        let start = std::time::Instant::now();
        assert!(!sleep_cancelable(30, &cancel));
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn lazy_and_http_urls_survive_a_restart() {
        for url in [
            "https://example.com/a.exe",
            "http://example.com/a.exe",
            "gh:owner/repo",
            "ms:9NBLGGH4NNS1",
        ] {
            assert!(is_restorable_url(url), "{url}");
        }
        for url in ["", "ftp://example.com/a.exe", "javascript:alert(1)"] {
            assert!(!is_restorable_url(url), "{url}");
        }
    }

    #[test]
    fn legacy_error_snapshots_are_rewritten_on_restore() {
        let legacy =
            "服务器返回 HTTP 404（{\"errorcode\":-46628,\"errormsg\":\"file not found\"}）";
        let clean = sanitize_error(legacy);
        assert_eq!(clean, "下载地址已失效，请重新获取");
        // Already-readable and non-HTTP failures must survive verbatim.
        let short = "下载地址已失效，请重新获取";
        assert_eq!(sanitize_error(short), short);
        assert_eq!(sanitize_error("磁盘空间不足"), "磁盘空间不足");
        assert_eq!(
            sanitize_error("发送请求失败：0x80072EE7"),
            "无法解析下载服务器域名（0x80072EE7）"
        );
        assert_eq!(
            sanitize_error("服务器返回 HTTP 但状态码缺失"),
            "服务器返回 HTTP 但状态码缺失"
        );
    }

    #[test]
    fn only_dead_or_transient_transfers_trigger_a_failover() {
        let url = "https://webcdn.m.qq.com/x.exe";
        // A 404/410/403 endpoint and a host that fails to resolve are equally
        // dead and must fan out to another source.
        assert!(link_retryable(false, url, FailureKind::LinkDead));
        // A transient failure only reaches failover after its retries ran out.
        assert!(link_retryable(false, url, FailureKind::Transient));
        // Disk, user-driven and integrity failures stay put.
        for kind in [
            FailureKind::Local,
            FailureKind::Integrity,
            FailureKind::Cancelled,
            FailureKind::InvalidPackage,
        ] {
            assert!(
                !link_retryable(false, url, kind),
                "{kind:?} must not trigger a failover"
            );
        }
        assert!(
            !link_retryable(true, url, FailureKind::LinkDead),
            "a second failure must be final"
        );
        assert!(
            !link_retryable(false, url, FailureKind::Integrity),
            "a digest mismatch is the same on every source"
        );
        assert!(
            !link_retryable(
                false,
                "https://pc-store.lenovomm.cn/dlservice/download?softid=L1",
                FailureKind::LinkDead
            ),
            "Lenovo links are generated per request"
        );
        assert!(
            link_retryable(false, "gh:owner/repo", FailureKind::Transient),
            "a lazy GitHub address can resolve to nothing and should fail over"
        );
    }

    #[test]
    fn sizes_and_speeds_are_human_readable() {
        assert_eq!(fmt_size(0), "0 B");
        assert_eq!(fmt_size(1536), "1.5 KB");
        assert_eq!(fmt_size(1024 * 1024), "1.0 MB");
        assert_eq!(fmt_speed(2.0 * 1024.0 * 1024.0), "2.0 MB/s");
        assert_eq!(fmt_speed(0.0), "");
    }

    /// Regression: the old downloader posted once per 8 MB, so a 1.1 MB
    /// installer produced *zero* progress updates. Now every percent emits.
    #[test]
    fn small_downloads_still_emit_many_progress_updates() {
        let mut p = Progress::new(Some(7), 0, "MiniApp");
        let total = 1_136_096u64;
        p.set_total(total);
        let before = p.posts;
        let mut sent = 0u64;
        for _ in 0..110 {
            p.add(10_000);
            sent += 10_000;
        }
        assert!(sent < total, "test models a small, incomplete download");
        assert!(
            p.posts - before >= 50,
            "a 1.1 MB download must produce many visible updates, got {}",
            p.posts - before
        );
        assert_eq!(p.total(), total);
    }

    #[test]
    fn task_fraction_and_percent_track_state() {
        assert_eq!(task(DlState::Done, 0, 100).frac(), 1.0);
        assert!((task(DlState::Downloading, 25, 100).frac() - 0.25).abs() < 1e-6);
        assert_eq!(task(DlState::Downloading, 25, 100).percent(), "25%");
        assert_eq!(task(DlState::Downloading, 1, 0).percent(), "…");
        assert_eq!(task(DlState::Failed, 50, 100).percent(), "50%");
    }

    #[test]
    fn speed_scale_uses_binary_steps_matching_fmt_size() {
        let k = 1024.0f64;
        assert_eq!(nice_scale(0.0), 64.0 * k);
        assert_eq!(nice_scale(100.0 * k), 128.0 * k);
        assert_eq!(nice_scale(3.0 * k * k), 4.0 * k * k);
        assert_eq!(nice_scale(8.0 * k * k), 8.0 * k * k);
        assert_eq!(nice_scale(1.7 * k * k), 2.0 * k * k);
        assert!(nice_scale(1.7 * k * k) >= 1.7 * k * k);
    }

    #[test]
    fn speed_graph_never_overlaps_the_task_rows() {
        assert!(DL_ROWS_TOP + DL_ROW_H < crate::app::MIN_H as f32 - STATUS_H);
        assert_eq!(SPEED_SAMPLES, 72, "72 samples x 500 ms = 36 s window");
    }

    #[test]
    fn speed_header_columns_stay_disjoint_at_every_window_width() {
        // Panel = [NAV_W + PAD + 16, w - PAD - 16] for the supported widths.
        for w in [1000.0f32, 1100.0, 1600.0, 2048.0, 2560.0] {
            let (l, r) = (NAV_W + PAD + 16.0, w - PAD - 16.0);
            let (x1, x2, x3) = speed_header_columns(l, r);
            assert!(x1 < x2 && x2 < x3 && x3 < r, "columns collide at w={w}");
            assert!(r - x3 >= 180.0 || x3 >= x2 + 8.0, "right column too narrow");
            // Legend needs 114 + label width inside the right column.
            assert!(r - x3 >= 114.0, "legend overflows at w={w}");
        }
    }

    #[test]
    fn disk_throughput_is_sampled_independently_of_network() {
        let mut p = Progress::new(Some(3), 0, "App");
        p.set_total(1 << 20);
        for _ in 0..10 {
            p.written(10_000);
            p.add(10_000);
        }
        // Written bytes are tracked separately so a slow disk can lag.
        assert_eq!(p.written, p.done);
        assert!(p.disk_speed >= 0.0);
    }

    /// A finished row must fit three disjoint actions (安装 / 打开位置 /
    /// 移除) and the progress percentage, with real (positive) widths.
    #[test]
    fn download_row_has_three_disjoint_actions_at_every_width() {
        for w in [1000.0f32, 1100.0, 1600.0, 2560.0] {
            let r = gfx::rect(NAV_W + PAD, 0.0, w - PAD, DL_ROW_H);
            let (primary, secondary, tertiary) = AppState::dl_buttons(r);
            assert!(
                secondary.right < primary.left,
                "w={w}: 打开位置 crosses 安装"
            );
            assert!(
                tertiary.right < secondary.left,
                "w={w}: 移除 crosses 打开位置"
            );
            for b in [primary, secondary, tertiary] {
                assert!(b.right - b.left >= 56.0, "w={w}: action button too narrow");
                assert!(b.right <= r.right - 16.0);
            }
            // Text and progress stop 12px before the leftmost button.
            let text_right = r.right - 276.0;
            assert!(text_right < tertiary.left, "w={w}: text crosses actions");
            assert!(
                text_right > r.left + 88.0 + 100.0,
                "w={w}: text band too narrow"
            );
            let pct = gfx::rect(text_right + 10.0, 0.0, text_right + 64.0, 24.0);
            assert!(pct.right > pct.left, "w={w}: percentage rect inverted");
        }
    }

    #[test]
    fn missing_installer_path_is_reported_not_launched() {
        // A path that cannot exist must fail before any shell call.
        let err = run_installer("C:\\__allstore_no_such_installer__.exe").unwrap_err();
        assert!(err.contains("不存在"), "unexpected message: {err}");
    }

    #[test]
    fn shell_error_codes_are_actionable() {
        assert!(shell_error(2).contains("找不到"));
        assert!(shell_error(5).contains("拒绝"));
        assert!(shell_error(11).contains("格式"));
        assert!(shell_error(99).contains("99"));
    }
}
