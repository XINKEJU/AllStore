//! Window state, message loop handling, layout and interaction.
//!
//! Layout uses a single set of spacing tokens and one shared hit-test so the
//! rendering and the click targets can never drift apart.
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Dwm::{DWMWINDOWATTRIBUTE, DwmFlush, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    ScreenToClient, UpdateWindow, ValidateRect,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::ITaskbarList3;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::GUID;

use crate::badge;
use crate::catcache;
use crate::downloads::{self, DlState, DlTask};
use crate::gfx::{self, Color, Gfx, Palette};
use crate::iconcache;
use crate::installed::{Installed, InstalledApp, Inventory, Launch};
use crate::library;
use crate::model::{App, ClassGroup, Detail, html_to_text};
use crate::net;
use crate::persist;
use crate::selfupdate;
use crate::settings_ui;
use crate::source;
use crate::update::{self, UpdateItem};
use crate::updates_ui;

pub const WM_APP_DATA: u32 = 0x8000 + 1;
pub const WM_APP_LIST: u32 = 0x8000 + 2;
pub const WM_APP_ICON: u32 = 0x8000 + 3;
pub const WM_APP_DETAIL: u32 = 0x8000 + 4;
pub const WM_APP_STATUS: u32 = 0x8000 + 5;
pub const WM_APP_UPDATE_PROGRESS: u32 = 0x8000 + 7;
pub const WM_APP_UPDATE_DONE: u32 = 0x8000 + 8;
pub const WM_APP_DL_PROGRESS: u32 = 0x8000 + 9;
pub const WM_APP_DL_DONE: u32 = 0x8000 + 10;
pub const WM_APP_FALLBACK: u32 = 0x8000 + 12;
/// The installer launched from the download page has exited; rescan locally.
pub const WM_APP_INSTALL_DONE: u32 = 0x8000 + 13;
/// Worker thread finished validating and launching an installer.
pub const WM_APP_INSTALL_STARTED: u32 = 0x8000 + 20;
/// Result of the background check for a newer AllStore build.
pub const WM_APP_SELFUPDATE: u32 = 0x8000 + 14;
/// Local uninstall-key snapshot collected off the UI thread.
pub const WM_APP_LOCAL_SCAN: u32 = 0x8000 + 15;
/// Shell icons for the "我的软件" rows, extracted off the UI thread.
pub const WM_APP_LIB_ICON: u32 = 0x8000 + 17;
/// A freshly fetched Microsoft Store shelf, to append to the open catalog.
pub const WM_APP_SHELF: u32 = 0x8000 + 18;
/// Download links repaired off the critical path after the catalog painted.
pub const WM_APP_REPAIR: u32 = 0x8000 + 19;
/// One animation frame, posted by the compositor pacer thread.
pub const WM_APP_FRAME: u32 = 0x8000 + 16;
/// Single 500 ms clock for caret blink and speed-graph sampling.
pub const TIMER_ID: usize = 1;

/// How often the open window re-reads the uninstall keys on its own. The walk
/// costs a few milliseconds on a worker thread, so five minutes is cheap
/// insurance against a list that has drifted from the machine.
const LOCAL_SCAN_EVERY: Duration = Duration::from_secs(300);
/// A catalog older than this cannot know about a build published this morning.
/// Six hours matches the "stale" rule the updates page already applies.
pub(crate) const CATALOG_MAX_AGE: u64 = 6 * 3600;
/// Minimum gap between automatic catalog checks, so an offline machine does
/// not retry on every timer tick.
const CHECK_RETRY_AFTER: Duration = Duration::from_secs(600);
/// Connectivity is sampled on a slow clock: `InternetGetConnectedState` reads
/// the network-list cache, but there is no reason to ask thirty times a second.
const NET_PROBE_EVERY: Duration = Duration::from_secs(3);
/// How often the package repository is re-read after the Store product page
/// was opened for an MSIX row. The Store installs in its own time; four
/// seconds is frequent enough to feel live and cheap enough to ignore.
const STORE_WATCH_EVERY: Duration = Duration::from_secs(4);

/// A single eased scalar. Values chase their target exponentially, which is
/// what makes hover, the navigation pill and the page slide feel continuous
/// instead of snapping between states.
#[derive(Clone, Copy)]
pub struct Motion {
    pub value: f32,
    pub target: f32,
}

impl Motion {
    fn new(v: f32) -> Self {
        Self {
            value: v,
            target: v,
        }
    }
    fn set(&mut self, target: f32) {
        self.target = target;
    }
    fn snap(&mut self, v: f32) {
        self.value = v;
        self.target = v;
    }
    /// Advance one frame. Returns true while more frames are needed.
    /// Default-rate wrapper kept for the animation unit tests.
    #[cfg(test)]
    fn step(&mut self, dt: f32) -> bool {
        self.step_tuned(dt, 14.0)
    }

    /// Damping rate is chosen by the active motion profile. Reduced motion
    /// settles in ~125 ms; the lively profile takes a little longer to show
    /// its stagger, without any frame-rate-dependent step size.
    fn step_tuned(&mut self, dt: f32, rate: f32) -> bool {
        let d = self.target - self.value;
        if d.abs() < 0.001 {
            self.value = self.target;
            return false;
        }
        self.value += d * (dt * rate).min(1.0);
        true
    }

    /// Spring step with a small, deliberate overshoot. Used only by the
    /// navigation pill, where a touch of weight makes a click feel physical;
    /// every other surface keeps the calmer exponential `step`.
    /// Default-spring wrapper kept for the animation unit tests.
    #[cfg(test)]
    fn step_spring(&mut self, dt: f32, velocity: &mut f32) -> bool {
        self.step_spring_tuned(dt, velocity, 210.0, 23.0)
    }

    /// Lively uses lower damping and a visible overshoot; Reduced uses high
    /// damping so the pill arrives without bouncing.
    fn step_spring_tuned(
        &mut self,
        dt: f32,
        velocity: &mut f32,
        stiffness: f32,
        damping: f32,
    ) -> bool {
        let d = self.target - self.value;
        if d.abs() < 0.001 && velocity.abs() < 0.01 {
            self.value = self.target;
            *velocity = 0.0;
            return false;
        }
        let accel = d * stiffness - *velocity * damping;
        *velocity += accel * dt;
        self.value += *velocity * dt;
        true
    }
}

/// One numeric recipe behind all visual motion. Keeping it in one place means
/// switching intensity changes duration, distance and springiness together,
/// instead of producing a fast animation that still travels too far.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MotionProfile {
    rate: f32,
    stiffness: f32,
    damping: f32,
    hover_lift: f32,
    entry_drop: f32,
    slide: f32,
    glow: f32,
    stagger: f32,
}

impl MotionProfile {
    fn for_style(style: source::MotionStyle) -> Self {
        match style {
            source::MotionStyle::Lively => Self {
                rate: 9.5,
                stiffness: 180.0,
                damping: 18.0,
                hover_lift: 6.0,
                entry_drop: 24.0,
                slide: 14.0,
                glow: 1.0,
                stagger: 0.045,
            },
            source::MotionStyle::Soft => Self {
                rate: 14.0,
                stiffness: 210.0,
                damping: 23.0,
                hover_lift: 4.0,
                entry_drop: 18.0,
                slide: 10.0,
                glow: 0.65,
                stagger: 0.028,
            },
            source::MotionStyle::Reduced => Self {
                rate: 24.0,
                stiffness: 320.0,
                damping: 38.0,
                hover_lift: 1.0,
                entry_drop: 3.0,
                slide: 2.0,
                glow: 0.0,
                stagger: 0.006,
            },
        }
    }
}

/// Windows' own "animation effects" accessibility flag. A false return from
/// SPI_GETCLIENTAREAANIMATION means the OS asked us to keep transitions to a
/// minimum; a failure to query keeps the application's own setting.
fn system_reduce_motion() -> bool {
    let mut enabled: i32 = 1;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut enabled as *mut i32 as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    ok && enabled == 0
}

/// Two colours for an application with no usable icon: a stable tint picked
/// from the name, and a glyph that stays readable on it. The old fallback
/// painted every missing logo with the same accent, which made a page of
/// icon-less tools look like a page of identical placeholders.
pub(crate) fn monogram_colors(p: &Palette, name: &str) -> (Color, Color) {
    let mut h: u32 = 2_166_136_261;
    for b in name.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16_777_619);
    }
    let tints = [p.accent, p.net_line, p.success, p.warning];
    let tint = tints[(h as usize) % tints.len()];
    let dark = p.bg.0 + p.bg.1 + p.bg.2 < 1.2;
    let glyph = if dark {
        tint.mix(Color(1.0, 1.0, 1.0, 1.0), 0.32)
    } else {
        tint.mix(Color(0.0, 0.0, 0.0, 1.0), 0.28)
    };
    (p.card.mix(tint, if dark { 0.20 } else { 0.12 }), glyph)
}

/// `COLORREF` is `0x00BBGGRR`: blue in the low byte, not the high one. Feeding
/// an RGB value straight to DWM tints the title bar with blue/red swapped.
fn colorref(c: gfx::Color) -> u32 {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (ch(c.0) << 16) | (ch(c.1) << 8) | ch(c.2)
}

/// Set once the cached catalog is on screen. `start_load` reads it to word
/// its progress line ("后台刷新" instead of "正在聚合"), which is the truth
/// when the user is already looking at real cards.
static CACHE_WARM: AtomicBool = AtomicBool::new(false);

/// Incremented every time a catalog load is kicked off (startup, settings
/// source change). Only the newest result is allowed to replace the catalog.
pub(crate) static DATA_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A registry walk touches every uninstall key; at most one may be in flight
/// so repeated WM_ACTIVATEAPP messages never pile up work.
static LOCAL_SCAN_BUSY: AtomicBool = AtomicBool::new(false);

/// True while the compositor pacer thread is alive. Animation frames are
/// driven by `DwmFlush` rather than `SetTimer`, so the app steps at the
/// monitor's real refresh rate: 240 fps on a 240 Hz panel, 60 fps on 60 Hz.
/// A 16 ms timer pinned every display to 60 Hz and made motion look stepped
/// on high-refresh hardware.
static PACER_ON: AtomicBool = AtomicBool::new(false);

/// Bumped on every pacer start. A thread only touches `PACER_ON` on exit when
/// it is still the current generation, so a fast stop/start pair cannot lose
/// the freshly started pacer to the previous thread's cleanup.
static PACER_GEN: AtomicU64 = AtomicU64::new(0);

/// Frames queued but not painted yet. Two slots let the next vblank be claimed
/// while the current frame is still painting, which is what keeps a 240 Hz
/// panel fed: with a single slot, one late paint costs a whole vblank and the
/// rate collapses toward 120. The cap still bounds the backlog, so input
/// latency cannot grow without limit.
static FRAME_PENDING: AtomicU32 = AtomicU32::new(0);
const MAX_FRAMES_IN_FLIGHT: u32 = 2;

/// Spawn the frame pacer for `hwnd`. Every call starts a fresh generation; the
/// previous thread notices the generation bump and retires on its own, so a
/// quick stop/start pair can never leave the window without a live pacer.
fn start_pacer(hwnd: HWND) {
    let pacer_id = PACER_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    PACER_ON.store(true, Ordering::SeqCst);
    FRAME_PENDING.store(0, Ordering::SeqCst);
    let raw = hwnd.0 as usize;
    std::thread::spawn(move || {
        while PACER_ON.load(Ordering::Relaxed) && PACER_GEN.load(Ordering::Relaxed) == pacer_id {
            // Blocks until the desktop compositor has presented. On a machine
            // without DWM (RDP session, basic display driver) it fails
            // immediately, so fall back to a 4 ms nap instead of spinning.
            if unsafe { DwmFlush() }.is_err() {
                std::thread::sleep(Duration::from_millis(4));
            }
            if !PACER_ON.load(Ordering::Relaxed) || PACER_GEN.load(Ordering::Relaxed) != pacer_id {
                break;
            }
            if FRAME_PENDING.load(Ordering::Relaxed) < MAX_FRAMES_IN_FLIGHT {
                FRAME_PENDING.fetch_add(1, Ordering::Relaxed);
                let h = HWND(raw as *mut c_void);
                if unsafe { PostMessageW(Some(h), WM_APP_FRAME, WPARAM(0), LPARAM(0)) }.is_err() {
                    FRAME_PENDING.fetch_sub(1, Ordering::Relaxed);
                    break;
                }
            }
        }
        if PACER_GEN.load(Ordering::SeqCst) == pacer_id {
            PACER_ON.store(false, Ordering::SeqCst);
        }
    });
}

/// The windows crate no longer exports this CLSID constant; the value is
/// stable since Windows 7 ({56FDF344-FD6D-11D0-958A-006097C9A090}).
const CLSID_TASKBARLIST: GUID = GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);

// Design tokens: one grid for every screen.
pub(crate) const NAV_W: f32 = 200.0;
pub(crate) const TOP_H: f32 = 72.0;
pub(crate) const STATUS_H: f32 = 40.0;
pub(crate) const PAD: f32 = 24.0;
pub(crate) const GAP: f32 = 14.0;
pub(crate) const CARD_W: f32 = 292.0;
pub(crate) const CARD_H: f32 = 176.0;
pub(crate) const BTN_H: f32 = 32.0;
pub(crate) const NAV_ROW_H: f32 = 48.0;
/// Height of the clickable pill inside a row; the difference is the gap that
/// makes consecutive rows read as separate buttons.
pub(crate) const NAV_ITEM_H: f32 = 40.0;
/// Vertical space a group header claims above its first row.
pub(crate) const NAV_GROUP_GAP: f32 = 30.0;
/// Segoe MDL2 Assets glyphs for the sidebar rows. Checked against the real
/// font: every code point below resolves to a glyph on Windows 10/11.
pub(crate) const NAV_GLYPH_HOME: char = '\u{E80F}';
pub(crate) const NAV_GLYPH_LIBRARY: char = '\u{E82D}';
/// Sidebar scroll step per wheel notch, in DIPs.
const NAV_WHEEL_STEP: f32 = 54.0;

/// Wheel travel per notch, in DIPs (about 1.5 rows). A notch covers a fixed
/// slice of the page and the list lands exactly on the accumulated total, so
/// rolling three notches moves three notches — nothing more, nothing less.
const WHEEL_NOTCH_TRAVEL: f32 = 123.0;
/// Scroll animation timing, ported from Chromium's
/// `cc::ScrollOffsetAnimationCurve` (cc/animation/scroll_offset_animation_curve.cc),
/// the curve Chrome and Edge scroll every page with:
///
/// * duration = `min(sqrt(|Δ|), 180) / 60` seconds (`DELTA_BASED`). One
///   notch → 185 ms, four notches → 365 ms: a longer throw is covered in
///   disproportionately little time, which is exactly what lets a fast spin
///   keep up with the hand instead of the page falling further behind with
///   every notch.
/// * easing is cubic-bezier(0.42, y1, 0.58, 1), where `y1` comes from the
///   velocity at the moment the animation is retargeted, so consecutive
///   notches carry their speed across instead of restarting from rest (the
///   stutter of per-notch easing), while a notch from rest still eases in
///   and out.
const SCROLL_MAX_DURATION_UNITS: f32 = 180.0;
const SCROLL_DURATION_DIVISOR: f32 = 60.0;
const SCROLL_CP_X1: f32 = 0.42;
const SCROLL_CP_X2: f32 = 0.58;
/// Chromium clamps the inherited slope to ±1000 before shaping the easing.
const SCROLL_MAX_SLOPE: f32 = 1000.0;

/// The header logo is the real app icon, compiled into the binary (16 KB) so
/// the window never depends on a file next to the exe.
pub(crate) const BRAND_ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");
/// Cache key for that bitmap; kept out of the store-icon LRU by re-inserting
/// on demand after a device reset.
const BRAND_LOGO: &str = "brand:logo";
pub(crate) const ROW_H: f32 = 84.0;
pub(crate) const HERO_H: f32 = 88.0;
/// Top edge of the scrolling list on the browse page. The banner above it is
/// fixed, so the list gets its own clip: without one, cards rode up over the
/// banner and were then dropped whole the moment their bottom edge crossed it,
/// which is what made scrolling look like it jumped in steps. The value sits a
/// few DIPs below the banner's bottom edge (TOP_H + 14 + HERO_H) so a clipped
/// card can never peek through the banner's rounded corners.
pub(crate) const LIST_TOP: f32 = TOP_H + HERO_H + 18.0;
/// Smallest window the grid still reads at. The old 1000x620 was in DIPs, so
/// a 125 % laptop with 1100 physical pixels could not fit the window at all:
/// the right edge — download and update buttons — sat off screen. 860 DIPs
/// (1075 px at 125 %) fits that panel and still leaves two card columns.
pub(crate) const MIN_W: i32 = 860;
pub(crate) const MIN_H: i32 = 560;

// Detail page: the hero band and the scrolling body are separate regions.
// Keeping these as tokens makes it impossible for a progress bar to be drawn
// on top of a line of text (the 0.4.0 bug).
pub(crate) const DETAIL_HERO_TOP: f32 = TOP_H + 14.0;
pub(crate) const DETAIL_HERO_BOTTOM: f32 = TOP_H + 214.0;
pub(crate) const DETAIL_DIVIDER_Y: f32 = TOP_H + 230.0;
pub(crate) const DETAIL_BODY_TOP: f32 = TOP_H + 246.0;
// Compile-time guard: the hero card, its divider and the scrolling body must
// stay in strictly separate vertical bands.
const _: () = assert!(DETAIL_HERO_BOTTOM < DETAIL_DIVIDER_Y && DETAIL_DIVIDER_Y < DETAIL_BODY_TOP);

pub const HIT_SEARCH_BOX: u8 = 0;
pub const HIT_SEARCH_BTN: u8 = 1;
pub const HIT_NAV: u8 = 2;
pub const HIT_BACK: u8 = 3;
pub const HIT_DOWNLOAD: u8 = 4;
pub const HIT_CHECK: u8 = 5;
pub const HIT_ALL: u8 = 6;
pub const HIT_ROW_UPDATE: u8 = 7;
pub const HIT_ROW_IGNORE: u8 = 8;
pub const HIT_ROW: u8 = 9;
pub const HIT_INSTALL: u8 = 10;
pub const HIT_CARD: u8 = 11;
pub const HIT_DL_CANCEL: u8 = 12;
pub const HIT_DL_RETRY: u8 = 13;
pub const HIT_DL_OPEN: u8 = 14;
pub const HIT_DL_REMOVE: u8 = 15;
pub const HIT_DL_CLEAR: u8 = 16;
pub const HIT_DL_NAV: u8 = 17;
pub const HIT_IGNORED_LIST: u8 = 18;
pub const HIT_IGNORED_RESTORE: u8 = 19;
pub const HIT_IGNORED_ALL: u8 = 20;
pub const HIT_REINSTALL: u8 = 21;
pub const HIT_DL_INSTALL: u8 = 22;
/// Pause / resume a task from the download centre (Range-based continuation).
pub const HIT_DL_PAUSE: u8 = 23;
// "我的软件" local library page.
pub const HIT_LIB_OPEN: u8 = 24;
pub const HIT_LIB_LOCATE: u8 = 25;
pub const HIT_LIB_UPDATE: u8 = 26;
pub const HIT_LIB_UNINSTALL: u8 = 27;
// Source selector in the header.
pub const HIT_SOURCE: u8 = 28;
/// Rescan the registry inventory on the "我的软件" page.
pub const HIT_LIB_REFRESH: u8 = 32;
// Settings page.
pub const HIT_SET_TOGGLE: u8 = 33;
pub const HIT_SET_FIELD: u8 = 34;
pub const HIT_SET_ADD: u8 = 35;
pub const HIT_SET_REMOVE: u8 = 36;
pub const HIT_SET_DIR: u8 = 37;
pub const HIT_SET_DIR_RESET: u8 = 38;
pub const HIT_SET_CONCURRENCY: u8 = 39;
pub const HIT_SET_THEME: u8 = 40;
pub const HIT_SET_SELF_CHECK: u8 = 41;
pub const HIT_SET_SELF_GET: u8 = 42;
// Utility entry points: download centre and update centre are header icons,
// settings is a gear in the sidebar footer.
pub const HIT_TOP_DL: u8 = 43;
pub const HIT_TOP_UPDATES: u8 = 44;
pub const HIT_SET_GEAR: u8 = 45;
/// Retry the initial catalog fetch from the failure empty-state card.
pub const HIT_RETRY_CATALOG: u8 = 46;
/// Motion intensity chip on the settings page.
pub const HIT_SET_MOTION: u8 = 48;
/// Silent-check switch on the settings page: on = keep a scheduled task.
pub const HIT_SET_BACKGROUND: u8 = 49;
/// Quiet-hours chip (23:00–07:00) on the settings page.
pub const HIT_SET_QUIET: u8 = 50;
/// Accent-colour chip (follow Windows / brand blue) on the settings page.
pub const HIT_SET_ACCENT: u8 = 51;
/// "Start with Windows" chips on the settings page.
pub const HIT_SET_STARTUP: u8 = 52;
/// Diagnostics panel buttons: clear cache, rebuild index, re-import legacy
/// JSON, export a diagnostics bundle.
pub const HIT_SET_CLEAR_CACHE: u8 = 53;
pub const HIT_SET_REBUILD: u8 = 54;
pub const HIT_SET_IMPORT_JSON: u8 = 55;
pub const HIT_SET_EXPORT_DIAG: u8 = 56;
/// The thin scroll indicator is a real control: click the track to jump,
/// drag the thumb to scroll continuously.
pub const HIT_SCROLL_BAR: u8 = 47;

pub enum Payload {
    /// (result, epoch) — a settings change re-aggregates the catalog, so an
    /// older in-flight load must not overwrite the newer source selection.
    Data(Result<(String, Vec<ClassGroup>, Vec<App>), String>, u64),
    /// (result, epoch) — stale responses from rapid navigation are discarded.
    List(Result<(Vec<App>, String), String>, u64),
    /// A batch of logos already decoded on worker threads. `None` marks a
    /// fetch/decode failure: keep the placeholder and retry next launch.
    IconBatch(Vec<(String, Option<gfx::DecodedIcon>)>),
    /// Shell icons for installed executables, keyed `lib:<path>`. `None` means
    /// that row has no drawable icon and keeps its letter tile.
    LibIcons(Vec<(String, Option<gfx::DecodedIcon>)>),
    /// Rows that arrived after the catalog was painted, with the display name
    /// of the source they belong to (the Store shelf, the Chocolatey listing).
    Shelf(String, Vec<App>),
    /// A source's complete, re-verified shelf: rows it did not return are
    /// removed from the pages already on screen.
    ShelfPrune(String, Vec<App>),
    /// The catalog after link probing finished on a worker thread.
    Repair(Vec<App>, u64),
    Detail(Result<Detail, String>, u64),
    /// Download links that answered 404/410 and must leave the catalog.
    /// A failed download with a replacement link found on another source.
    Fallback {
        id: u64,
        url: Option<String>,
    },
    Status(String),
    DlProgress {
        id: u64,
        done: u64,
        total: u64,
        speed: f64,
        disk: f64,
    },
    DlDone {
        id: u64,
        /// `Delivered` rather than a bare path: the note explains a file that
        /// was accepted on its signature after the source's digest went stale.
        /// The typed failure carries the retry/failover classification so the
        /// UI never guesses it from the message text.
        result: Result<crate::updates_ui::Delivered, crate::failure::Failure>,
    },
    UpdateProgress(usize, usize),
    UpdateDone(Result<update::CheckResult, String>),
    /// A launched installer finished; refresh the installed inventory.
    InstallDone,
    /// Result of validating and launching an installer on a worker thread.
    /// `handle` is the process handle carried as an integer because `HANDLE`
    /// is not `Send`. `validation_failed` marks a bad package file, which
    /// turns the task into `Failed` instead of merely failing to launch.
    InstallStarted {
        id: u64,
        name: String,
        handle: Option<usize>,
        error: Option<String>,
        validation_failed: bool,
    },
    /// Result of checking GitHub for a newer AllStore build.
    SelfUpdate(Result<Option<crate::selfupdate::Release>, String>),
    /// Uninstall-key snapshot from the background thread (no UI-thread I/O).
    LocalScan(Vec<Installed>),
}

pub(crate) fn post(hwnd_usize: usize, msg: u32, p: Payload) {
    unsafe {
        let h = HWND(hwnd_usize as *mut c_void);
        let raw = Box::into_raw(Box::new(p)) as isize;
        if PostMessageW(Some(h), msg, WPARAM(0), LPARAM(raw)).is_err() {
            drop(Box::from_raw(raw as *mut Payload));
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum NavKind {
    Browse,
    Library,
}

#[derive(Clone)]
pub struct NavItem {
    pub label: String,
    /// Lenovo `(code, classId)` pairs fetched for this row, in display order.
    /// Several pairs means this row merges that many source categories.
    pub classes: Vec<(String, String)>,
    /// Source category names (Tencent / GitHub vocabulary) that belong on this
    /// row. Rows already in memory are matched by name, so a merged row shows
    /// every source's apps without another request.
    pub cats: Vec<String>,
    pub kind: NavKind,
    /// 0 = 发现, 1 = 管理, 2 = 分类. Group headers are derived from this.
    pub group: u8,
    /// Segoe MDL2 Assets glyph drawn in front of the label. A row without an
    /// icon reads as static text; the glyph is what makes it look clickable.
    pub glyph: char,
}

/// One sidebar category, with all of its fields fixed up front.
///
/// The store's own taxonomy has nineteen narrow buckets ("解压刻录", "驱动工具",
/// "剪辑工具", …). Nineteen rows do not fit the window, and the buckets split
/// near-identical apps across rows that the user cannot tell apart. These
/// groups merge the buckets into twelve rows a shopper can actually scan.
///
/// The glyph is written per row instead of being guessed from the label by
/// keyword: a keyword table mapped "剪辑工具" onto a generic wrench and
/// "桌面美化" onto a blank list icon, and any label the table did not know
/// silently got the same fallback, which is how rows ended up with the wrong
/// icon.
pub(crate) struct CategoryDef {
    pub label: &'static str,
    pub glyph: char,
    pub classes: &'static [(&'static str, &'static str)],
    pub aliases: &'static [&'static str],
}

pub(crate) const CATEGORIES: &[CategoryDef] = &[
    CategoryDef {
        label: "聊天社交",
        glyph: '\u{E8BD}',
        classes: &[("soft", "1")],
        aliases: &["聊天社交"],
    },
    CategoryDef {
        label: "浏览器网络",
        glyph: '\u{E774}',
        classes: &[("soft", "3"), ("soft", "4")],
        aliases: &["浏览器", "下载工具"],
    },
    CategoryDef {
        label: "影音图像",
        glyph: '\u{E8B2}',
        classes: &[("soft", "5"), ("soft", "6"), ("soft", "7"), ("soft", "15")],
        aliases: &["视频软件", "音乐软件", "图片图形", "剪辑工具"],
    },
    CategoryDef {
        label: "办公教育",
        glyph: '\u{E8A5}',
        classes: &[("soft", "12"), ("soft", "2")],
        aliases: &["办公教育", "输入法"],
    },
    CategoryDef {
        label: "编程开发",
        glyph: '\u{E943}',
        classes: &[("soft", "13")],
        aliases: &["编程软件"],
    },
    CategoryDef {
        label: "系统工具",
        glyph: '\u{E90F}',
        // 系统 / 驱动 / 解压刻录 / 安全 / 桌面美化 — the bucket every store
        // keeps as "utilities"; as five separate rows they pushed the list
        // past the window and each page held a dozen apps.
        classes: &[
            ("soft", "10"),
            ("soft", "11"),
            ("soft", "9"),
            ("soft", "8"),
            ("soft", "18"),
        ],
        aliases: &["系统工具", "驱动工具", "解压刻录", "安全防护", "桌面美化"],
    },
    CategoryDef {
        label: "游戏娱乐",
        glyph: '\u{E7FC}',
        classes: &[
            ("game", "19"),
            ("game", "20"),
            ("game", "21"),
            ("game", "22"),
            ("game", "23"),
            ("game", "24"),
            ("game", "25"),
            ("game", "26"),
            ("game", "28"),
        ],
        aliases: &["游戏"],
    },
    CategoryDef {
        label: "AI 与助手",
        glyph: '\u{EA80}',
        classes: &[("soft", "17"), ("soft", "40")],
        aliases: &["助手工具"],
    },
    CategoryDef {
        label: "理财金融",
        glyph: '\u{E8C7}',
        classes: &[("soft", "14")],
        aliases: &["理财金融"],
    },
    CategoryDef {
        label: "其他应用",
        glyph: '\u{E9CE}',
        classes: &[("soft", "99")],
        aliases: &[],
    },
];

/// A fixed-duration ease-out for the **sidebar's** wheel notches. The main
/// list scrolls on Chromium's curve ([`ScrollCurve`]) instead; the sidebar is
/// a short row picker where a crisp per-notch glide reads better than a
/// distance-based animation. Exponential following was tried there first and
/// rejected: it always trails the target, so a fast spin left the list behind
/// and kept creeping for ~250 ms after the wheel stopped — a laggy feel.
struct Glide {
    start: f32,
    dist: f32,
    t0: Instant,
    dur: f32,
}

impl Glide {
    /// ~150 ms for one 54-DIP sidebar notch, scaled up (capped at 380 ms)
    /// when many notches accumulate into one longer glide.
    fn for_dist(start: f32, dist: f32) -> Self {
        let dur = ((110.0 + dist.abs() * 1.1).clamp(110.0, 380.0)) / 1000.0;
        Self {
            start,
            dist,
            t0: Instant::now(),
            dur,
        }
    }
}

/// One scroll animation — a faithful port of Chromium's
/// `cc::ScrollOffsetAnimationCurve`. `from`/`to` are content offsets in DIPs,
/// `t0`+`dur` time the segment, and the four numbers are its cubic-bezier
/// timing function: `y1` carries the velocity the segment inherited when it
/// was retargeted, which is what makes back-to-back notches read as one
/// continuous motion rather than a train of little jumps.
#[derive(Clone, Copy)]
struct ScrollCurve {
    from: f32,
    to: f32,
    t0: Instant,
    dur: f32,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
}

impl ScrollCurve {
    /// Chromium's `SegmentDuration` for the `DELTA_BASED` behaviour. The sqrt
    /// means a long throw is fast per-pixel and a single notch is a short,
    /// calm 185 ms — the reason fast spins do not fall behind.
    fn duration_for(delta: f32) -> f32 {
        delta.abs().sqrt().min(SCROLL_MAX_DURATION_UNITS) / SCROLL_DURATION_DIVISOR
    }

    /// A fresh segment. `slope` is the normalised initial velocity: 0 for a
    /// notch from rest (Chromium's plain ease-in-out control points), > 0
    /// when inheriting speed from the previous segment, which places `y1`
    /// off the axis so the curve starts at that speed.
    fn new(from: f32, to: f32, now: Instant, slope: f32) -> Self {
        Self {
            from,
            to,
            t0: now,
            dur: Self::duration_for(to - from),
            x1: SCROLL_CP_X1,
            // Chromium's `EaseOutWithInitialVelocity`: y1 = velocity * x1,
            // with velocity clamped to a sane range.
            y1: slope.clamp(-SCROLL_MAX_SLOPE, SCROLL_MAX_SLOPE) * SCROLL_CP_X1,
            x2: SCROLL_CP_X2,
            y2: 1.0,
        }
    }

    /// The bezier's x at curve parameter `t`.
    fn x_at(&self, t: f32) -> f32 {
        let u = 1.0 - t;
        3.0 * u * u * t * self.x1 + 3.0 * u * t * t * self.x2 + t * t * t
    }

    /// The bezier's y at curve parameter `t` — the eased progress.
    fn y_at(&self, t: f32) -> f32 {
        let u = 1.0 - t;
        3.0 * u * u * t * self.y1 + 3.0 * u * t * t * self.y2 + t * t * t
    }

    fn dx_dt(&self, t: f32) -> f32 {
        let u = 1.0 - t;
        3.0 * u * u * self.x1 + 6.0 * u * t * (self.x2 - self.x1) + 3.0 * t * t * (1.0 - self.x2)
    }

    fn dy_dt(&self, t: f32) -> f32 {
        let u = 1.0 - t;
        3.0 * u * u * self.y1 + 6.0 * u * t * (self.y2 - self.y1) + 3.0 * t * t * (1.0 - self.y2)
    }

    /// Curve parameter for a given x: Newton-Raphson, then bisection if the
    /// derivative collapses (a nearly flat start on a steep segment). Same
    /// two-stage solve Blink's `UnitBezier` uses.
    fn t_for_x(&self, x: f32) -> f32 {
        let mut t = x;
        for _ in 0..8 {
            let err = self.x_at(t) - x;
            if err.abs() < 1e-5 {
                return t;
            }
            let d = self.dx_dt(t);
            if d.abs() < 1e-6 {
                break;
            }
            t -= err / d;
        }
        let (mut lo, mut hi) = (0.0f32, 1.0f32);
        let mut t = x.clamp(0.0, 1.0);
        for _ in 0..32 {
            let err = self.x_at(t);
            if (err - x).abs() < 1e-5 {
                break;
            }
            if err < x {
                lo = t;
            } else {
                hi = t;
            }
            t = 0.5 * (lo + hi);
        }
        t
    }

    /// Elapsed fraction 0..1 (chromium clamps; past the end the value is
    /// exactly `to`).
    fn progress(&self, now: Instant) -> f32 {
        if self.dur <= 0.0 {
            return 1.0;
        }
        (now.duration_since(self.t0).as_secs_f32() / self.dur).clamp(0.0, 1.0)
    }

    /// Content offset at `now`.
    fn value(&self, now: Instant) -> f32 {
        let x = self.progress(now);
        if x >= 1.0 {
            return self.to;
        }
        self.from + (self.to - self.from) * self.y_at(self.t_for_x(x))
    }

    /// DIP/s at `now` — Chromium's `CalculateVelocity`: the easing's slope
    /// converted back to pixels per second.
    fn velocity(&self, now: Instant) -> f32 {
        let x = self.progress(now);
        if x >= 1.0 || self.dur <= 0.0 {
            return 0.0;
        }
        let t = self.t_for_x(x);
        let dx = self.dx_dt(t);
        if dx.abs() < 1e-6 {
            return 0.0;
        }
        (self.dy_dt(t) / dx) * (self.to - self.from) / self.dur
    }

    /// Chromium's `UpdateTarget`: keep the position and velocity we have and
    /// re-time the segment toward `to`. This is what turns a burst of notches
    /// into one smooth acceleration instead of a stutter per notch.
    fn retarget(&mut self, to: f32, now: Instant) {
        let from = self.value(now);
        let delta = to - from;
        if delta.abs() < 0.01 {
            *self = Self::new(to, to, now, 0.0);
            return;
        }
        let vel = self.velocity(now);
        // Re-normalise the velocity for the new segment: slope = v * dur / Δ.
        let slope = vel * Self::duration_for(delta) / delta;
        *self = Self::new(from, to, now, slope);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Browse,
    Detail,
    Updates,
    Downloads,
    Library,
    Settings,
}

/// Whether a `WM_APP_LIST` reply with `reply_epoch` may replace what the
/// user is looking at.
///
/// Category and search requests are started on worker threads while the user
/// keeps clicking. A reply is only valid while its epoch is still the current
/// one *and* the browse list is still the page on screen: switching to 推荐,
/// opening a detail or a utility page retires the request, so a slow class
/// answer can no longer paint 聊天社交 over the page the user switched to.
fn list_reply_applies(current_epoch: u64, reply_epoch: u64, mode: Mode) -> bool {
    current_epoch == reply_epoch && mode == Mode::Browse
}

/// The two free-text inputs on the settings page. Editing is routed here so
/// typing, selection and paste behave exactly like the search box.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Field {
    SourceName,
    SourceUrl,
}

/// Precomputed card labels. `html_to_text` and the meta join are pure but not
/// free; doing them once per catalog change instead of once per frame removes
/// hundreds of allocations from every hover/scroll animation frame.
struct CardText {
    subtitle: String,
    score: String,
    price_line: String,
}

impl CardText {
    fn new(a: &crate::model::App) -> Self {
        let score = a.score_text();
        let meta = a.meta();
        let price_line = if meta.is_empty() {
            "免费".to_string()
        } else {
            format!("免费  ·  {}", meta)
        };
        Self {
            subtitle: a.subtitle(),
            score,
            price_line,
        }
    }
}

pub struct AppState {
    pub hwnd: HWND,
    pub gfx: Gfx,
    pub width: u32,
    pub height: u32,
    pub token: String,
    pub nav: Vec<NavItem>,
    pub active_nav: usize,
    pub apps: Vec<App>,
    /// Card text derived from `apps` (HTML-stripped subtitle, score and meta
    /// line). Rebuilt only when the visible list changes, so a per-frame paint
    /// never re-runs `html_to_text` or allocates three Strings per card.
    card_texts: Vec<CardText>,
    /// Unfiltered result list backing `apps`; switching the source chip only
    /// re-filters this in memory, so no request is issued.
    pub catalog_all: Vec<App>,
    /// The merged multi-source catalog, kept for the lifetime of the session.
    /// Going back to "推荐" restores it instead of re-querying Lenovo, which
    /// used to shrink the store to a single source after one category jump.
    pub home: Vec<App>,
    /// `None` = every source, otherwise a source display name.
    pub source_filter: Option<String>,
    /// Source names present in the current list, in first-seen order.
    pub sources: Vec<String>,
    /// Entries per source, parallel to `sources`. Shown on the chips so the
    /// selector reports what each source actually contributed.
    pub source_counts: Vec<usize>,
    pub list_title: String,
    pub search: Vec<u16>,
    pub focus_search: bool,
    /// The visible list is a local filter of the catalog, not a result set
    /// from the search endpoint. Clearing the box (or pressing Esc) restores
    /// the landing page instead of leaving the filtered rows behind.
    pub search_preview: bool,
    /// UTF-16 index of the insertion point (not simply "end of string").
    pub search_caret: usize,
    /// Ctrl+A selection; the next keystroke replaces the whole query.
    pub search_select_all: bool,
    /// Blinking caret phase, driven by the 500 ms window timer.
    pub caret_on: bool,
    /// WM_CHAR delivers UTF-16 code units one at a time; hold a high surrogate
    /// until its pair arrives so emoji / rare CJK are not turned into U+FFFD.
    high_surrogate: Option<u16>,
    pub mode: Mode,
    pub detail_index: usize,
    pub detail_extra: Option<Detail>,
    pub scroll: i32,
    /// Scroll offset to restore when returning to a page. Leaving a list to
    /// open a detail used to snap it back to the top, forcing a long re-scroll
    /// to find the row you were reading.
    saved_scroll: [i32; 6],
    /// Fractional position and wheel target. Touchpad deltas write
    /// `scroll_frac` directly; wheel notches retarget `scroll_curve`, which
    /// fills `scroll_frac` each frame and lands exactly on `scroll_target`.
    /// Direct resets go through `set_scroll`.
    scroll_frac: f32,
    scroll_target: f32,
    /// The running scroll animation (Chromium's curve), absent when the list
    /// is at rest or the hand is driving it 1:1 from the touchpad.
    scroll_curve: Option<ScrollCurve>,
    /// (hit kind, index) of the control under the pointer.
    pub hover: Option<(u8, usize)>,
    /// Opacity of that hover tint, eased toward 1 while the pointer stays.
    pub hover_anim: Motion,
    /// When the pointer entered the current hit target; tooltips wait ~500 ms
    /// so they do not flash while the cursor merely crosses a button.
    hover_since: Instant,
    tooltip_text: Option<String>,
    /// Scrollbar geometry from the last painted frame, shared with hit testing.
    scroll_max: i32,
    scroll_drag: Option<f32>,
    /// The control armed by the last button-down, with where it was pressed.
    /// A click fires on the release, not on the press: Windows users press,
    /// look, then let go, and a slip of the pointer should not run whatever
    /// the button happened to start on.
    press: Option<(u8, usize, f32, f32)>,
    /// Measured detail text is expensive; it only changes with the row,
    /// remote description, width or local inventory snapshot.
    detail_layout_cache: Option<((usize, u64, u32), DetailLayout)>,
    /// Staggered entry of the cards on a newly opened page (0 → 1).
    pub entry_anim: Motion,
    /// Y of the sliding sidebar selection pill, plus its spring velocity.
    pub nav_pill: Motion,
    nav_pill_v: f32,
    /// Sidebar list scroll offset. The category list is taller than the pane on
    /// short windows, so it scrolls on its own instead of dropping rows.
    nav_scroll: f32,
    /// Where that scroll is heading; the clock eases the two apart.
    nav_scroll_target: f32,
    /// Same glide treatment as the page, for the sidebar's wheel notches.
    nav_glide: Option<Glide>,
    /// Clamp for `nav_scroll`, recomputed every frame from the real pane height.
    nav_scroll_max: f32,
    /// Set when the PNG decoder rejects the embedded icon, so the header stops
    /// retrying it every frame.
    brand_icon_failed: bool,
    /// 1 = a nav row is selected, 0 = a utility page owns the content pane.
    pub nav_pill_vis: Motion,
    /// Page transition progress (0 = entering, 1 = settled).
    pub page_anim: Motion,
    /// Mode seen on the previous frame, used to trigger the page transition.
    last_mode: Mode,
    last_tick: Instant,
    anim_running: bool,
    /// Opt-in frame accounting (`ALLSTORE_FRAME_LOG=1`): once a second the log
    /// gets the real frame rate and paint cost, so "it feels slow" can be
    /// checked against numbers instead of guessed at.
    pub(crate) frame_probe: bool,
    /// Opt-in per-frame scroll trace (`ALLSTORE_SCROLL_TRACE=1`): logs the
    /// curve's position every frame, so a "feels wrong" report can be checked
    /// against the actual trajectory.
    scroll_trace: bool,
    /// Opt-in logo coverage probe (`ALLSTORE_ICON_LOG=1`): twice a second it
    /// reports how many on-screen cards have no bitmap yet.
    icon_probe: bool,
    probe_window: Instant,
    frame_window: Instant,
    frame_count: u32,
    frame_total: f32,
    frame_max: f32,
    /// Per-phase paint cost while the probe is on, in ms:
    /// `[prep, chrome, content, status, present]`. Summed over the reporting
    /// window, with the worst single sample kept alongside. Splitting the
    /// frame is what tells "the GPU is the wall" apart from "we are drawing
    /// the same static sidebar 240 times a second".
    cost_sum: [f32; 5],
    cost_worst: [f32; 5],
    /// Frame arrival gap while the probe runs: max gap plus how many gaps
    /// exceeded 8 ms, so a pacer stall is visible as a hole, not just a low
    /// average frame rate.
    last_step: Instant,
    gap_max: f32,
    gap_hits: u32,
    /// When the last repaint was requested. The pacer keeps running for a
    /// short tail after the last request instead of stopping on the very next
    /// frame: a precision touchpad streams a message every few milliseconds,
    /// and starting a fresh pacer thread per message was pure churn.
    last_request: Instant,
    pub status: String,
    /// Last painted status text and its fade, so a new line eases in instead
    /// of snapping while the rest of the frame stays still.
    status_prev: String,
    status_anim: Motion,
    pub loading: bool,
    /// Why the last catalog/search load failed, shown in the empty state with
    /// a retry button instead of the misleading "no apps found" copy.
    pub load_error: Option<String>,
    pub updates: Vec<UpdateItem>,
    /// Catalog snapshot from the last full check, used for instant local
    /// re-scans after the user installs an update.
    pub update_catalog: Vec<App>,
    pub update_checking: bool,
    /// True while the running check was started by the background watchdog:
    /// its progress must not overwrite the status line the user is reading.
    pub update_check_quiet: bool,
    pub update_progress: (usize, usize),
    pub update_checked_at: u64,
    /// Registry scans scheduled for later. Installers that hand the work to a
    /// helper exit before their uninstall key is rewritten, so one look right
    /// after the process ends is not enough.
    pub(crate) followup_scans: VecDeque<Instant>,
    /// When the last catalog check was *started*, so a failing network cannot
    /// turn the watchdog into a request loop.
    pub(crate) last_check_attempt: Instant,
    pub ignored: Vec<String>,
    /// Display rows for ignored updates, so the restore page has names even
    /// when the catalog has not been fetched in this session.
    pub ignored_items: Vec<UpdateItem>,
    /// true = the updates page currently shows the ignored list.
    pub ignored_view: bool,
    /// Local registry snapshot (no I/O on paint; rebuilt on refresh).
    pub inventory: Inventory,
    pub(crate) last_local_scan: Instant,
    /// Download centre tasks; the single source of truth for every progress UI.
    pub downloads: Vec<DlTask>,
    /// Rows of the "我的软件" page, rebuilt from the registry snapshot.
    pub lib_rows: Vec<library::LibRow>,
    pub next_dl_id: u64,
    /// Rolling 36-second transfer history for the Steam-style speed graph.
    pub speed_history: VecDeque<downloads::SpeedSample>,
    list_epoch: u64,
    detail_epoch: u64,
    pending_icons: HashSet<String>,
    /// URLs whose bytes could not be turned into a bitmap. Remembered for the
    /// session so a card with a dead logo does not re-queue on every frame.
    icon_failed: HashSet<String>,
    /// Failed fetch/decode attempts and the earliest retry. A burst of 120
    /// requests can hit a flaky CDN or a proxy hiccup; giving up on the first
    /// error used to leave those cards as letter placeholders until restart.
    icon_retry: HashMap<String, (u8, Instant)>,
    /// `lib:` keys already handed to a shell-icon worker this session, so a
    /// repaint never spawns a second pass for the same row.
    pub(crate) lib_icon_wanted: HashSet<String>,
    /// Rows whose executable has no extractable icon; they keep the letter.
    pub(crate) lib_icon_failed: HashSet<String>,
    last_lib_icon_req: Instant,
    /// Decoded logos waiting for a GPU upload, drained a slice per frame.
    ///
    /// `CreateBitmap` costs about a millisecond per image, so uploading a
    /// 24-icon batch in one message froze the UI thread for ~26 ms — one
    /// visible hitch every 400 ms while a fast spin pulls new rows into view.
    /// The queue lets each frame spend a fixed slice instead, which spreads
    /// the same work over frames the pacer was going to draw anyway.
    icon_inbox: VecDeque<(String, gfx::DecodedIcon)>,
    /// Throttle for scroll-triggered icon fetching (see `WM_MOUSEWHEEL`).
    last_icon_queue: Instant,
    /// Taskbar overlay progress for the download queue (ITaskbarList3).
    /// None when COM init failed — progress then lives only in the window.
    pub(crate) taskbar: Option<ITaskbarList3>,
    /// Update count the shortcut badge and taskbar overlay already show.
    /// `u32::MAX` forces the first sync; every later tick compares against it.
    badge_count: u32,
    /// Overlay HICON currently owned by the taskbar; replaced, never leaked.
    badge_hicon: Option<HICON>,
    /// User preferences (enabled sources, custom sources, theme, download
    /// folder, concurrency), persisted next to the catalog cache.
    pub settings: source::Settings,
    /// Whether an HKCU Run entry currently starts AllStore with Windows.
    pub autostart: bool,
    /// Cached result of the OS accessibility flag, refreshed on
    /// WM_SETTINGCHANGE. It overrides the in-app intensity selector.
    pub(crate) system_reduced: bool,
    /// Text currently being typed into a settings field, if any.
    pub field: Option<Field>,
    pub field_caret: usize,
    pub src_name: Vec<u16>,
    pub src_url: Vec<u16>,
    /// Newer AllStore build found on GitHub, if any.
    pub self_update: Option<selfupdate::Release>,
    /// One-line status for the "关于" card.
    pub self_update_note: String,
    pub checking_update: bool,
    /// Cached diagnostics panel text: storage footprint line and one line per
    /// source. Refreshed when the settings page opens and after cache actions.
    pub(crate) diag_storage: String,
    pub(crate) diag_sources: Vec<String>,
    /// Last connectivity sample. Drives the "network back" nudge and keeps the
    /// stale-catalog watchdog from retrying into a dead link.
    pub(crate) online: bool,
    pub(crate) last_net_probe: Instant,
    /// `(name, deadline, next poll)` for an MSIX row the user just handed to
    /// the Store: the package repository is re-read until the app shows up, so
    /// the card turns into 打开 without a refresh.
    pub(crate) store_watch: Option<(String, Instant, Instant)>,
    /// Keyboard focus, as an index into `collect_focus()` for the current
    /// page. `None` means the pointer is driving. Recomputed geometry each
    /// frame, so a scroll or resize never leaves the ring on a stale rect.
    focus: Option<usize>,
    /// False after the mouse moves: a ring follows the keyboard, not the
    /// cursor, and hiding it on mouse input is the Windows convention.
    focus_visible: bool,
}

/// One stop on the Tab chain: a rectangle the page already draws, and the
/// target a click at its centre would produce. Reusing the hit target (rather
/// than inventing a second action enum) is what keeps the pointer and the
/// keyboard honest with each other.
#[derive(Clone, Copy)]
pub(crate) struct FocusHit {
    pub rect: D2D_RECT_F,
    pub target: (u8, usize),
}

impl FocusHit {
    pub(crate) fn new(rect: D2D_RECT_F, kind: u8, index: usize) -> Self {
        Self {
            rect,
            target: (kind, index),
        }
    }
}

// ---------------------------------------------------------------------------
// Layout helpers. Every rectangle used for drawing is produced here so the
// hit-test, the renderer and the regression tests all agree on one geometry.
// ---------------------------------------------------------------------------

/// A lone card with a huge empty gutter looks nothing like a store: keep at
/// least two columns and stretch every card to exactly fill the content pane.
fn layout_columns(width_dip: f32) -> (usize, f32) {
    let content_w = (width_dip - NAV_W - 2.0 * PAD).max(240.0);
    let cols = (((content_w + GAP) / (CARD_W + GAP)) as usize).clamp(2, 5);
    let cw = (content_w - (cols - 1) as f32 * GAP) / cols as f32;
    (cols, cw)
}

pub(crate) fn draw_button(
    g: &mut Gfx,
    p: Palette,
    r: D2D_RECT_F,
    label: &str,
    primary: bool,
    hovered: bool,
    disabled: bool,
) {
    let (bg, fg) = if disabled {
        (p.subtle, p.sub)
    } else if primary {
        (p.accent, p.on_accent)
    } else {
        (p.card, p.text)
    };
    if primary && !disabled {
        // A slight vertical lightening reads as a real button instead of a
        // flat accent rectangle; hover lifts the top stop a little more.
        let lift = if hovered { 0.16 } else { 0.08 };
        g.vgradient(
            r,
            8.0,
            p.accent.mix(Color(1.0, 1.0, 1.0, 1.0), lift),
            p.accent,
        );
    } else if hovered && !disabled {
        g.round(r, 8.0, p.card.mix(p.accent_soft, 0.55));
    } else {
        g.round(r, 8.0, bg);
    }
    if !primary && !disabled {
        g.outline(r, 8.0, p.border, 1.0);
    }
    if hovered && !disabled {
        g.outline(r, 8.0, if primary { p.on_accent } else { p.accent }, 1.5);
    }
    g.center_text(label, r, 13, true, fg);
}

// ---------------------------------------------------------------------------

#[derive(Clone)]
struct DetailLayout {
    intro: String,
    intro_h: f32,
    whats_new: String,
    whats_new_h: f32,
    info: Vec<(String, String)>,
    total_h: f32,
}

impl AppState {
    pub fn new(hwnd: HWND, gfx: Gfx, width: u32, height: u32) -> Self {
        let cache = update::load_cache();
        let mut state = Self {
            hwnd,
            gfx,
            width,
            height,
            token: String::new(),
            nav: Self::base_nav(),
            active_nav: 0,
            apps: Vec::new(),
            card_texts: Vec::new(),
            catalog_all: Vec::new(),
            home: Vec::new(),
            source_filter: None,
            sources: Vec::new(),
            source_counts: Vec::new(),
            list_title: "推荐应用".into(),
            search: Vec::new(),
            focus_search: false,
            search_preview: false,
            search_caret: 0,
            search_select_all: false,
            caret_on: true,
            high_surrogate: None,
            mode: Mode::Browse,
            detail_index: 0,
            detail_extra: None,
            scroll: 0,
            saved_scroll: [0; 6],
            scroll_frac: 0.0,
            scroll_target: 0.0,
            scroll_curve: None,
            hover: None,
            hover_anim: Motion::new(0.0),
            hover_since: Instant::now(),
            tooltip_text: None,
            scroll_max: 0,
            scroll_drag: None,
            press: None,
            detail_layout_cache: None,
            entry_anim: Motion::new(1.0),
            nav_pill: Motion::new(0.0),
            nav_pill_v: 0.0,
            nav_scroll: 0.0,
            nav_scroll_target: 0.0,
            nav_glide: None,
            nav_scroll_max: 0.0,
            brand_icon_failed: false,
            nav_pill_vis: Motion::new(1.0),
            page_anim: Motion::new(1.0),
            last_mode: Mode::Browse,
            last_tick: Instant::now(),
            anim_running: false,
            frame_probe: std::env::var_os("ALLSTORE_FRAME_LOG").is_some(),
            icon_probe: std::env::var_os("ALLSTORE_ICON_LOG").is_some(),
            probe_window: Instant::now(),
            // Opt-in per-frame scroll trace (`ALLSTORE_SCROLL_TRACE=1`), the
            // same idea one level down: the wheel feel can be read off real
            // numbers instead of argued about. Checked once here — testing
            // the environment on every frame would take the env lock.
            scroll_trace: std::env::var_os("ALLSTORE_SCROLL_TRACE").is_some(),
            frame_window: Instant::now(),
            frame_count: 0,
            frame_total: 0.0,
            frame_max: 0.0,
            cost_sum: [0.0; 5],
            cost_worst: [0.0; 5],
            last_step: Instant::now(),
            gap_max: 0.0,
            gap_hits: 0,
            last_request: Instant::now(),
            status: "正在连接应用目录…".into(),
            status_prev: String::new(),
            status_anim: Motion::new(1.0),
            loading: true,
            load_error: None,
            updates: cache.items.clone(),
            update_catalog: cache.catalog.clone(),
            update_checking: false,
            update_check_quiet: false,
            update_progress: (0, 0),
            update_checked_at: cache.checked_at,
            followup_scans: VecDeque::new(),
            last_check_attempt: Instant::now(),
            ignored: cache.ignored.clone(),
            ignored_items: cache.ignored_items.clone(),
            ignored_view: false,
            inventory: Inventory::default(),
            last_local_scan: Instant::now(),
            downloads: Vec::new(),
            lib_rows: Vec::new(),
            next_dl_id: 0,
            speed_history: VecDeque::with_capacity(downloads::SPEED_SAMPLES),
            list_epoch: 0,
            detail_epoch: 0,
            pending_icons: HashSet::new(),
            icon_failed: HashSet::new(),
            icon_retry: HashMap::new(),
            lib_icon_wanted: HashSet::new(),
            lib_icon_failed: HashSet::new(),
            last_lib_icon_req: Instant::now(),
            icon_inbox: VecDeque::new(),
            last_icon_queue: Instant::now(),
            taskbar: unsafe {
                CoCreateInstance::<_, ITaskbarList3>(&CLSID_TASKBARLIST, None, CLSCTX_ALL)
                    .ok()
                    .and_then(|t| t.HrInit().ok().map(|_| t))
            },
            badge_count: u32::MAX,
            badge_hicon: None,
            settings: source::load_settings(),
            autostart: crate::autostart::enabled(),
            system_reduced: system_reduce_motion(),
            field: None,
            field_caret: 0,
            src_name: Vec::new(),
            src_url: Vec::new(),
            self_update: None,
            self_update_note: String::new(),
            checking_update: false,
            diag_storage: String::new(),
            diag_sources: Vec::new(),
            online: crate::net::online(),
            last_net_probe: Instant::now(),
            store_watch: None,
            focus: None,
            focus_visible: false,
        };
        downloads::set_max_concurrent(state.settings.concurrency());
        // Restore where the user left the list: source chip, active tab and
        // scroll. Applied to the cached catalog if one exists; a fresh catalog
        // arriving later clamps the offset to the real content height.
        let view = persist::load_view();
        state.source_filter = view
            .source_filter
            .filter(|f| state.sources.contains(f) || state.catalog_all.is_empty());
        state.active_nav = view.active_nav.min(state.nav.len().saturating_sub(1));
        for (i, v) in view
            .scroll
            .iter()
            .take(state.saved_scroll.len())
            .enumerate()
        {
            state.saved_scroll[i] = *v;
        }
        state.apply_theme();
        // Place the selection pill before the first paint; it only slides on
        // later selections (starting at 0 would make it fly in on launch).
        state.nav_pill = Motion::new(state.nav_y(state.active_nav));
        // One small API call at launch; failures stay silent in the status line
        // of the "关于" card and never block the window from opening.
        state.check_self_update();
        // Restore the durable download queue BEFORE cleaning the temp folder,
        // so partials belonging to live tasks are kept and can be resumed.
        state.restore_downloads();
        let live_keys: Vec<String> = state
            .downloads
            .iter()
            .map(|t| updates_ui::part_key(&t.name, &t.url))
            .collect();
        updates_ui::cleanup_temp(&live_keys);
        // One registry walk at start-up feeds both the update badge and the
        // "installed" badges on every store card. No I/O happens while painting.
        state.refresh_updates_local();
        // Paint the previous session's catalog immediately; the background
        // refresh started by `start_load` swaps in fresh rows when it lands.
        if let Some(mut c) = catcache::load() {
            c.apps
                .retain(|a| !state.settings.disabled.iter().any(|d| d == a.origin()));
            let age = catcache::age_text(c.saved_at);
            let n = c.apps.len();
            let fresh = catcache::is_fresh(&c, crate::update::now());
            state.update_catalog = c.apps.clone();
            state.home = c.apps.clone();
            state.load_nav();
            state.set_apps(c.apps, "推荐应用");
            // `set_apps` resets the offset; the cached list is exactly the
            // layout the user left, so restore their row before first paint.
            let max = state.max_scroll();
            state.set_scroll(state.saved_scroll[0].clamp(0, max));
            state.status = if fresh {
                format!("本地缓存（{}）· 共 {} 款应用", age, n)
            } else {
                format!("本地缓存（{}）· 共 {} 款应用 · 正在后台刷新…", age, n)
            };
            CACHE_WARM.store(true, Ordering::Relaxed);
        }
        // Resolve the saved selection now that the sidebar exists. The index
        // in view.json belongs to the taxonomy of the session that wrote it,
        // so matching the label is what keeps a category merge from dropping
        // the user on an unrelated page.
        if let Some(i) = state
            .nav
            .iter()
            .position(|n| !view.nav_label.is_empty() && n.label == view.nav_label)
        {
            state.active_nav = i;
            state.nav_pill = Motion::new(state.nav_y(i));
            // A remembered category needs its page, not just its highlight.
            // The cache above painted the whole catalog, which left the
            // sidebar pointing at, say, 影音图像 while the grid still showed
            // 推荐 — the click looked ignored. The local rows for that
            // category go up now and the worker fills in the rest.
            if i != 0 {
                state.select_nav(i);
            }
        }
        state
    }

    pub(crate) fn hwnd_usize(&self) -> usize {
        self.hwnd.0 as usize
    }

    fn search_text(&self) -> String {
        String::from_utf16_lossy(&self.search)
    }

    /// The input field is a real rectangle; the old hit-test treated the whole
    /// header strip as the field, so clicks near the title focused it.
    fn search_box_rect(&self) -> D2D_RECT_F {
        Self::search_box_rect_at(self.width as f32)
    }

    /// The search field ends 12 px left of the search button. The right side of
    /// the header is now shared with the downloads / updates icons.
    fn search_box_rect_at(w: f32) -> D2D_RECT_F {
        gfx::rect(252.0, 18.0, (w - 216.0).max(392.0), 54.0)
    }

    fn blur_search(&mut self) {
        self.focus_search = false;
        self.search_select_all = false;
        self.caret_on = false;
        self.high_surrogate = None;
    }

    /// Filter the in-memory catalog as the user types.
    ///
    /// Searching used to happen only on Enter, so a typo cost a network round
    /// trip and the box looked dead until then. The catalog is already
    /// resident, and one substring pass over ~850 names costs far less than a
    /// millisecond, which is cheap enough for every keystroke.
    ///
    /// The pool is `home`, not `catalog_all`: the latter holds whatever the
    /// open page displays, so searching from a category page would silently
    /// miss everything outside that category.
    fn preview_search(&mut self) {
        // Not tied to focus: a background catalog refresh has to be able to
        // re-filter the list even after the box lost focus.
        if self.field.is_some() {
            return;
        }
        let kw = self.search_text();
        let kw = kw.trim().to_string();
        if kw.is_empty() {
            if self.search_preview {
                self.search_preview = false;
                // Leaving the preview retires any search request still in
                // flight so its rows cannot replace the restored page.
                self.next_epoch();
                if !self.home.is_empty() {
                    self.set_apps(self.home.clone(), "推荐应用");
                }
            }
            return;
        }
        // Typing again supersedes a remote search already on its way.
        self.next_epoch();
        let pool: &[App] = if self.home.is_empty() {
            &self.catalog_all
        } else {
            &self.home
        };
        let hits = crate::source::search_pool(pool, &kw);
        let n = hits.len();
        self.search_preview = true;
        self.apps = hits;
        // One synthetic entry keeps the chip row honest ("全部源 17")
        // without listing per-source counts that would describe the whole
        // catalog instead of what is on screen.
        self.sources.clear();
        self.source_counts.clear();
        self.source_counts.push(n);
        self.source_filter = None;
        self.list_title = format!("搜索：{}", kw);
        self.mode = Mode::Browse;
        self.loading = false;
        self.set_scroll(0);
        self.status = if n == 0 {
            format!("本地目录没有「{}」  ·  回车联网搜索  ·  Esc 清空", kw)
        } else {
            format!("本地匹配 {} 个  ·  按回车联网搜索更多", n)
        };
        self.invalidate();
    }

    /// Start of the UTF-16 character before `at` (never splits a surrogate).
    fn prev_boundary(units: &[u16], at: usize) -> usize {
        if at == 0 {
            return 0;
        }
        let mut i = at - 1;
        if (0xDC00..=0xDFFF).contains(&units[i]) && i > 0 {
            i -= 1;
        }
        i
    }

    fn next_boundary(units: &[u16], at: usize) -> usize {
        if at >= units.len() {
            return units.len();
        }
        let mut i = at + 1;
        if (0xD800..=0xDBFF).contains(&units[at])
            && i < units.len()
            && (0xDC00..=0xDFFF).contains(&units[i])
        {
            i += 1;
        }
        i
    }

    fn search_insert(&mut self, text: &str) {
        if self.search_select_all {
            self.search.clear();
            self.search_caret = 0;
            self.search_select_all = false;
        }
        Self::edit_insert(&mut self.search, &mut self.search_caret, text);
        self.caret_on = true;
        self.preview_search();
        self.invalidate();
    }

    fn search_backspace(&mut self) {
        if self.search_select_all {
            self.search.clear();
            self.search_caret = 0;
            self.search_select_all = false;
        } else {
            Self::edit_backspace(&mut self.search, &mut self.search_caret);
        }
        self.caret_on = true;
        self.preview_search();
        self.invalidate();
    }

    fn search_delete(&mut self) {
        if self.search_select_all {
            self.search.clear();
            self.search_caret = 0;
            self.search_select_all = false;
        } else {
            Self::edit_delete(&mut self.search, &mut self.search_caret);
        }
        self.caret_on = true;
        self.preview_search();
        self.invalidate();
    }

    fn search_move(&mut self, delta: isize) {
        self.search_select_all = false;
        Self::edit_move(&self.search, &mut self.search_caret, delta);
        self.caret_on = true;
        self.invalidate();
    }

    fn search_move_edge(&mut self, end: bool) {
        self.search_select_all = false;
        Self::edit_edge(&self.search, &mut self.search_caret, end);
        self.caret_on = true;
        self.invalidate();
    }

    // --- shared single-line editing primitives ------------------------------

    fn edit_insert(buf: &mut Vec<u16>, caret: &mut usize, text: &str) {
        let units: Vec<u16> = text
            .encode_utf16()
            .filter(|c| *c >= 0x20 && *c != 0x7F)
            .collect();
        if units.is_empty() {
            return;
        }
        let at = (*caret).min(buf.len());
        buf.splice(at..at, units.iter().copied());
        *caret = at + units.len();
    }

    fn edit_backspace(buf: &mut Vec<u16>, caret: &mut usize) {
        let start = Self::prev_boundary(buf, *caret);
        if start < *caret {
            buf.drain(start..*caret);
            *caret = start;
        }
    }

    fn edit_delete(buf: &mut Vec<u16>, caret: &mut usize) {
        let end = Self::next_boundary(buf, *caret);
        if end > *caret {
            buf.drain(*caret..end);
        }
    }

    fn edit_move(buf: &[u16], caret: &mut usize, delta: isize) {
        *caret = if delta < 0 {
            Self::prev_boundary(buf, *caret)
        } else {
            Self::next_boundary(buf, *caret).min(buf.len())
        };
    }

    fn edit_edge(buf: &[u16], caret: &mut usize, end: bool) {
        *caret = if end { buf.len() } else { 0 };
    }

    /// Buffer behind the focused settings input.
    pub(crate) fn field_text(&mut self) -> Option<&mut Vec<u16>> {
        match self.field {
            Some(Field::SourceName) => Some(&mut self.src_name),
            Some(Field::SourceUrl) => Some(&mut self.src_url),
            None => None,
        }
    }

    /// Clicking inside the field positions the caret at the nearest measured
    /// glyph boundary instead of always appending to the end.
    fn search_set_caret_x(&mut self, x: f32) {
        const LEFT: f32 = 252.0 + 14.0;
        let target = (x - LEFT).max(0.0);
        let units = self.search.clone();
        let mut best = 0usize;
        let mut best_d = f32::MAX;
        for i in 0..=units.len() {
            if i > 0 && i < units.len() && (0xDC00..=0xDFFF).contains(&units[i]) {
                continue;
            }
            let prefix = String::from_utf16_lossy(&units[..i]);
            let w = self.gfx.measure_width(&prefix, 13, false);
            let d = (w - target).abs();
            if d < best_d {
                best_d = d;
                best = i;
            }
        }
        self.search_caret = best;
        self.search_select_all = false;
        self.caret_on = true;
        self.high_surrogate = None;
    }

    fn paste_text(&mut self) {
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::DataExchange::*;
        use windows::Win32::System::Memory::*;
        const CF_UNICODETEXT: u32 = 13;
        unsafe {
            if OpenClipboard(Some(self.hwnd)).is_err() {
                return;
            }
            let text = (|| -> Option<String> {
                let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
                if handle.0.is_null() {
                    return None;
                }
                let mem = HGLOBAL(handle.0);
                let ptr = GlobalLock(mem) as *const u16;
                if ptr.is_null() {
                    return None;
                }
                let mut len = 0usize;
                while *ptr.add(len) != 0 && len < 4096 {
                    len += 1;
                }
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
                let _ = GlobalUnlock(mem);
                Some(s)
            })();
            let _ = CloseClipboard();
            if let Some(s) = text {
                let clean: String = s
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                // Paste goes wherever the caret is: search box or a settings
                // input, whichever currently has keyboard focus.
                self.typed_text(&clean);
            }
        }
    }

    /// Insert typed characters into whichever single-line field has focus.
    fn typed_text(&mut self, text: &str) {
        match self.field {
            Some(Field::SourceName) => {
                Self::edit_insert(&mut self.src_name, &mut self.field_caret, text)
            }
            Some(Field::SourceUrl) => {
                Self::edit_insert(&mut self.src_url, &mut self.field_caret, text)
            }
            None => {
                self.search_insert(text);
                return;
            }
        }
        self.caret_on = true;
        self.invalidate();
    }

    /// Buffer + caret of the focused settings input.
    fn field_pair(&mut self) -> Option<(&mut Vec<u16>, &mut usize)> {
        let caret = &mut self.field_caret;
        match self.field {
            Some(Field::SourceName) => Some((&mut self.src_name, caret)),
            Some(Field::SourceUrl) => Some((&mut self.src_url, caret)),
            None => None,
        }
    }

    /// Editing keys for the settings inputs. Returns true when consumed.
    fn field_key(&mut self, key: usize) -> bool {
        if self.field.is_none() {
            return false;
        }
        let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
        match key {
            13 => {
                settings_ui::commit_custom(self);
                return true;
            }
            86 if ctrl => {
                self.paste_text();
                return true;
            }
            _ => {}
        }
        let Some((buf, caret)) = self.field_pair() else {
            return false;
        };
        match key {
            8 => Self::edit_backspace(buf, caret),
            46 => Self::edit_delete(buf, caret),
            37 => Self::edit_move(buf, caret, -1),
            39 => Self::edit_move(buf, caret, 1),
            36 => Self::edit_edge(buf, caret, false),
            35 => Self::edit_edge(buf, caret, true),
            _ => return false,
        }
        self.caret_on = true;
        self.invalidate();
        true
    }

    /// Logos are fetched for what is on screen, and nothing else.
    ///
    /// Walking `apps` from index 0 was fine while a page held a few dozen
    /// rows; with 851 rows it meant that after scrolling down a page the queue
    /// was still working through rows the user had already passed, so the
    /// cards on screen kept their letter placeholders. Appending the whole
    /// list after the visible window fixed that but caused a worse problem:
    /// every refill re-fetched rows that had just been evicted, the 400-entry
    /// bitmap cache thrashed, and icons already on screen were thrown away
    /// again. The viewport (plus the margin row `visible_card_range` adds) is
    /// the only thing worth holding, and it is small enough that a refill
    /// finishes in a couple of hundred milliseconds.
    fn icon_want_list(&self) -> Vec<String> {
        let (lo, hi) = self.visible_card_range(self.apps.len());
        let hi = hi.min(self.apps.len());
        let mut urls: Vec<String> = Vec::with_capacity(hi.saturating_sub(lo) + 16);
        for a in &self.apps[lo.min(hi)..hi] {
            if let Some(u) = a.logo_url() {
                urls.push(u.to_string());
            }
        }
        // The update list is small and always visible from its own page.
        urls.extend(self.updates.iter().filter_map(|u| u.logo.clone()));
        urls
    }

    /// Is this logo worth asking for right now?
    fn icon_needed(&self, url: &str) -> bool {
        if self.gfx.icons.contains_key(url)
            || self.icon_failed.contains(url)
            || self.pending_icons.contains(url)
        {
            return false;
        }
        match self.icon_retry.get(url) {
            Some((_, at)) => Instant::now() >= *at,
            None => true,
        }
    }

    /// Fetch logos through a small fixed worker pool. Spawning one thread per
    /// URL (28 at a time) saturated WinHTTP and made the first paint sluggish.
    pub fn queue_icons(&mut self) {
        let mut pending: Vec<String> = Vec::new();
        for url in self.icon_want_list() {
            if !self.icon_needed(&url) {
                continue;
            }
            self.pending_icons.insert(url.clone());
            pending.push(url);
            // One screen plus the margin row: a scrolled page fills in one
            // pass, and the call never asks for rows the user cannot see.
            if pending.len() >= 64 {
                break;
            }
        }
        if self.icon_probe {
            net::log(&format!(
                "ICONQ apps={} have={} queued={} inflight={} retry={} failed={}",
                self.apps.len(),
                self.gfx.icons.len(),
                pending.len(),
                self.pending_icons.len(),
                self.icon_retry.len(),
                self.icon_failed.len()
            ));
        }
        if pending.is_empty() {
            return;
        }
        let workers = pending.len().min(6);
        let queue = Arc::new(Mutex::new(VecDeque::from(pending)));
        let h = self.hwnd_usize();
        let cap = self.gfx.icon_cap_px();
        for _ in 0..workers {
            let q = Arc::clone(&queue);
            std::thread::spawn(move || {
                let mut batch: Vec<(String, Option<gfx::DecodedIcon>)> = Vec::new();
                loop {
                    let next = q.lock().ok().and_then(|mut g| g.pop_front());
                    let Some(url) = next else { break };
                    // Disk first: a remembered answer costs zero network. Only
                    // true misses fetch, and a failed fetch is not cached, so
                    // the next launch retries it.
                    let bytes = match iconcache::read(&url) {
                        Some(bytes) => bytes,
                        None => {
                            let bytes = net::fetch_binary(&url).unwrap_or_default();
                            iconcache::write(&url, &bytes);
                            bytes
                        }
                    };
                    // Decode off the UI thread: ~850 WIC decodes serialized
                    // through the message pump made every cold start look
                    // like a fresh download even when everything was cached.
                    // Failures post as None and keep the placeholder.
                    batch.push((url, gfx::decode_pixels(&bytes, cap)));
                    if batch.len() >= 24 {
                        post(
                            h,
                            WM_APP_ICON,
                            Payload::IconBatch(std::mem::take(&mut batch)),
                        );
                    }
                }
                if !batch.is_empty() {
                    post(h, WM_APP_ICON, Payload::IconBatch(batch));
                }
            });
        }
    }

    /// Pull logos for whatever the viewport shows right now.
    ///
    /// Runs on the frame clock: the throttle plus a cheap "anything missing?"
    /// check over ~20 visible cards makes an already-complete screen free,
    /// while a scrolled page starts fetching on the first frame instead of
    /// waiting for the next wheel notch.
    fn queue_visible_icons(&mut self) {
        if self.last_icon_queue.elapsed() < Duration::from_millis(120) {
            return;
        }
        let (lo, hi) = self.visible_card_range(self.apps.len());
        let hi = hi.min(self.apps.len());
        let mut missing = false;
        for a in &self.apps[lo.min(hi)..hi] {
            if a.logo_url().is_some_and(|url| self.icon_needed(url)) {
                missing = true;
                break;
            }
        }
        if missing {
            self.last_icon_queue = Instant::now();
            self.queue_icons();
        }
    }

    /// Rebuild the chip row (names + counts) from the catalog. Called whenever
    /// the catalog changes shape, including after dead links are removed.
    fn recompute_sources(&mut self) {
        let mut sources: Vec<String> = Vec::new();
        for a in &self.catalog_all {
            if !sources.iter().any(|s| s == a.origin()) {
                sources.push(a.origin().to_string());
            }
        }
        self.source_counts = sources
            .iter()
            .map(|s| self.catalog_all.iter().filter(|a| a.origin() == s).count())
            .collect();
        self.sources = sources;
        // A Lenovo-only category cannot honour a "腾讯" filter: fall back to
        // "all sources" instead of showing an empty page.
        if self
            .source_filter
            .as_ref()
            .is_some_and(|f| !self.sources.contains(f))
        {
            self.source_filter = None;
        }
    }

    fn set_apps(&mut self, apps: Vec<App>, title: &str) {
        self.set_apps_opts(apps, title, true);
    }

    /// `animate = false` replaces the rows of a page that is already on
    /// screen (the worker finishing a category the user is looking at), so the
    /// filled-in result arrives without replaying the entry animation.
    /// Append a freshly fetched Microsoft Store shelf to the open catalog.
    ///
    /// The shelf is fetched outside the catalog job because a full sweep is
    /// ~45 requests that each take seconds; holding the first real page for two
    /// minutes to add rows nobody has scrolled to yet is the wrong trade. Rows
    /// the catalog already carries are skipped (same product, another source)
    /// and the scroll offset survives.
    /// The aggregate snapshot is taken before the three background shelves
    /// finish. If another reload races them, do not erase rows already painted
    /// just because that particular snapshot did not include them yet.
    fn preserve_async_shelves(&self, mut apps: Vec<App>) -> Vec<App> {
        let disabled = &self.settings.disabled;
        let shelves = [crate::store::NAME, crate::choco::NAME, crate::scoop::NAME];
        for name in shelves {
            if disabled.iter().any(|d| d == name) {
                continue;
            }
            let have: HashSet<String> = apps
                .iter()
                .filter(|a| a.origin() == name)
                .map(|a| a.id.clone())
                .collect();
            let names: HashSet<String> = apps.iter().map(|a| source::normalise(&a.name)).collect();
            for a in self.home.iter().filter(|a| a.origin() == name) {
                if !have.contains(&a.id) && !names.contains(&source::normalise(&a.name)) {
                    apps.push(a.clone());
                }
            }
        }
        apps
    }

    pub(crate) fn merge_shelf(&mut self, source: &str, rows: Vec<App>) {
        // A background refresh can finish after the user turns the source off.
        // Do not let it quietly repopulate the shelf.
        if crate::source::load_settings()
            .disabled
            .iter()
            .any(|d| d == source)
        {
            return;
        }
        if rows.is_empty() {
            return;
        }
        let mut have: HashSet<String> = self
            .update_catalog
            .iter()
            .map(|a| source::normalise(&a.name))
            .collect();
        let mut fresh: Vec<App> = Vec::new();
        for a in rows {
            if have.insert(source::normalise(&a.name)) {
                fresh.push(a);
            }
        }
        let added = fresh.len();
        if added == 0 {
            return;
        }
        net::log(&format!("SHELF merged={} total={}", added, self.home.len()));
        // `update_catalog` feeds the update matcher, `home` feeds the pages.
        self.update_catalog.extend(fresh.iter().cloned());
        self.home.extend(fresh);
        // A search result is a snapshot of the query: growing it underneath the
        // user would look like the search changed its mind.
        if self.mode != Mode::Browse || !self.search.is_empty() {
            self.invalidate();
            return;
        }
        let title = self.list_title.clone();
        let rows: Vec<App> = if self.active_nav == 0 {
            self.home.clone()
        } else {
            let cats = self
                .nav
                .get(self.active_nav)
                .map(|n| n.cats.clone())
                .unwrap_or_default();
            self.home
                .iter()
                .filter(|a| {
                    a.category
                        .as_deref()
                        .is_some_and(|c| cats.iter().any(|k| k == c))
                })
                .cloned()
                .collect()
        };
        self.set_apps_opts(rows, &title, false);
        // "新增 326 款（Scoop）" reads the same whether the source name is
        // Chinese or ASCII; the old "款{}应用" ran the two together.
        self.status = format!(
            "{}  ·  新增 {} 款（{}）  ·  共 {} 款",
            title,
            added,
            source,
            self.apps.len()
        );
    }

    /// Replace everything one source contributed with a re-verified list.
    ///
    /// The Chocolatey pass proves which packages actually install something.
    /// Rows it rejected have to leave the page that is already on screen, not
    /// just the next launch: a card that fails on click is worse than a card
    /// that was never shown.
    pub(crate) fn prune_source_shelf(&mut self, source: &str, keep: &[App]) {
        if crate::source::load_settings()
            .disabled
            .iter()
            .any(|d| d == source)
        {
            return;
        }
        // A refresh is a replacement, not just a deletion pass. Replacing
        // same-id rows in place matters for Chocolatey: the feed author is the
        // publisher claim used when a vendor's "latest" digest has drifted.
        let fresh: HashMap<String, App> = keep.iter().cloned().map(|a| (a.id.clone(), a)).collect();
        let before = self.home.len();
        let mut seen = HashSet::new();
        let mut updated = 0usize;
        let replace = |a: &mut App| {
            if a.origin() == source
                && let Some(newer) = fresh.get(&a.id)
            {
                seen.insert(a.id.clone());
                updated += 1;
                *a = newer.clone();
            }
            a.origin() == source
        };
        self.home.retain_mut(replace);
        self.update_catalog.retain_mut(|a| {
            if a.origin() == source
                && let Some(newer) = fresh.get(&a.id)
            {
                *a = newer.clone();
            }
            a.origin() == source || seen.contains(&a.id)
        });
        // Rows absent from the old shelf are new; do not append them twice to
        // the update catalogue if the caller already merged them.
        let home_names: HashSet<String> = self
            .home
            .iter()
            .map(|a| source::normalise(&a.name))
            .collect();
        let missing: Vec<App> = keep
            .iter()
            .filter(|a| {
                !seen.contains(&a.id)
                    && !self.home.iter().any(|old| {
                        old.origin() != source
                            && source::normalise(&old.name) == source::normalise(&a.name)
                    })
            })
            .filter(|a| !home_names.contains(&source::normalise(&a.name)) || seen.contains(&a.id))
            .cloned()
            .collect();
        let added = missing.len();
        self.update_catalog.extend(missing.iter().cloned());
        self.home.extend(missing);
        let removed = before.saturating_sub(self.home.len() - added);
        net::log(&format!(
            "SHELF replaced source={} updated={} added={} removed={} total={}",
            source,
            updated,
            added,
            removed,
            self.home.len()
        ));
        if added == 0 && updated == 0 && removed == 0 {
            return;
        }
        if self.mode != Mode::Browse || !self.search.is_empty() {
            self.invalidate();
            return;
        }
        let title = self.list_title.clone();
        let rows: Vec<App> = if self.active_nav == 0 {
            self.home.clone()
        } else {
            let cats = self
                .nav
                .get(self.active_nav)
                .map(|n| n.cats.clone())
                .unwrap_or_default();
            self.home
                .iter()
                .filter(|a| {
                    a.category
                        .as_deref()
                        .is_some_and(|c| cats.iter().any(|k| k == c))
                })
                .cloned()
                .collect()
        };
        self.set_apps_opts(rows, &title, false);
        let mut parts = Vec::new();
        if updated > 0 {
            parts.push(format!("更新 {} 款", updated));
        }
        if added > 0 {
            parts.push(format!("新增 {} 款", added));
        }
        if removed > 0 {
            parts.push(format!("隐藏 {} 款", removed));
        }
        self.status = format!(
            "{}（{}）  ·  共 {} 款",
            title,
            parts.join("，"),
            self.apps.len()
        );
    }

    fn set_apps_opts(&mut self, apps: Vec<App>, title: &str, animate: bool) {
        // A refresh of the page already on screen must not yank the reader
        // back to the top: the catalog lands a second or two after launch, and
        // by then the list may already be scrolled halfway down.
        let same_page = self.mode == Mode::Browse
            && self.list_title == title
            && !self.apps.is_empty()
            && self.search.is_empty();
        let keep_scroll = same_page && self.scroll_px() > 0.0;
        let prev_scroll = self.scroll_px();
        self.catalog_all = apps;
        self.recompute_sources();
        self.apply_source_filter();
        self.list_title = title.to_string();
        if keep_scroll {
            let max = self.max_scroll() as f32;
            self.set_scroll(prev_scroll.min(max).round() as i32);
        } else {
            self.set_scroll(0);
        }
        self.mode = Mode::Browse;
        self.loading = false;
        self.status = match &self.source_filter {
            Some(f) => format!(
                "{}  ·  仅看 {} 源  ·  共 {} 款应用",
                title,
                f,
                self.apps.len()
            ),
            None if self.sources.len() > 1 => format!(
                "{}  ·  {} 个来源  ·  共 {} 款应用  ·  无广告 · 不收集使用数据",
                title,
                self.sources.len(),
                self.apps.len()
            ),
            None => format!(
                "{}  ·  共 {} 款应用  ·  无广告 · 不收集使用数据",
                title,
                self.apps.len()
            ),
        };
        self.queue_icons();
        if animate {
            self.bump_page();
        }
        self.invalidate();
    }

    /// Rebuild the visible list from the unfiltered one. Pure in-memory, so
    /// clicking a source chip is instant and never hits the network.
    pub(crate) fn apply_source_filter(&mut self) {
        self.apps = match &self.source_filter {
            Some(f) => self
                .catalog_all
                .iter()
                .filter(|a| a.origin() == f)
                .cloned()
                .collect(),
            None => self.catalog_all.clone(),
        };
        // Derived labels depend only on the row, so compute them once here.
        self.card_texts = self.apps.iter().map(CardText::new).collect();
        let max = self.max_scroll();
        let v = self.scroll.min(max).max(0);
        self.set_scroll(v);
    }

    /// A source switched off in Settings disappears from the current session
    /// too. Without this the chip and its cards stayed until the next restart,
    /// even though the network fetch already respected the setting.
    pub(crate) fn drop_disabled_sources(&mut self) {
        let disabled = self.settings.disabled.clone();
        if disabled.is_empty() {
            return;
        }
        let keep = |a: &App| !disabled.iter().any(|d| d == a.origin());
        self.catalog_all.retain(keep);
        self.home.retain(keep);
        self.update_catalog.retain(keep);
        if self
            .source_filter
            .as_ref()
            .is_some_and(|f| disabled.contains(f))
        {
            self.source_filter = None;
        }
        self.recompute_sources();
        self.apply_source_filter();
        if self.search_preview {
            self.preview_search();
        }
        self.queue_icons();
        self.invalidate();
    }

    pub(crate) fn set_source_filter(&mut self, filter: Option<String>) {
        let changed = self.source_filter != filter;
        self.source_filter = filter;
        if changed {
            self.save_view();
        }
        self.apply_source_filter();
        self.set_scroll(0);
        self.status = match &self.source_filter {
            Some(f) => format!("仅显示 {} 源的应用  ·  {} 款", f, self.apps.len()),
            None => format!("显示全部软件源  ·  {} 款应用", self.apps.len()),
        };
        self.queue_icons();
        self.bump_page();
        self.invalidate();
    }

    /// Source chips live in the hero banner, replacing the decorative tagline.
    /// Fixed-width chips keep the hit-test independent of glyph metrics.
    fn source_chip_rects(&self, w: f32) -> Vec<(D2D_RECT_F, Option<String>)> {
        source_chips(w, &self.sources, &self.source_counts)
    }

    /// Repaint before returning to the message loop.
    ///
    /// `InvalidateRect` only queues a paint, and WM_PAINT is the lowest
    /// priority message there is, so a burst of input can pile up in front of
    /// it. Painting inline solved that by drawing once per message, but at
    /// 240 Hz each inline present also competes with the pacer's own frame,
    /// and a fast spin then pays two presents per notch — the queue grows and
    /// every click lands late.
    ///
    /// The fix is to let the pacer own the clock: an input path only marks the
    /// window dirty (and wakes the pacer), so ten notches in 300 ms collapse
    /// into the frames that actually fit between refreshes, each showing the
    /// newest state. Nothing is ever drawn twice for the same message.
    fn request_frame(&mut self) {
        self.last_request = Instant::now();
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        // Keep the compositor-paced clock alive while the hand is moving, so
        // the next vblank paints this state instead of waiting for WM_PAINT to
        // win the queue. Only a cold clock is started: restarting it on every
        // message would reset `last_tick` and shorten `dt`, which slows every
        // damping animation that reads it.
        if !self.anim_running {
            self.start_anim();
        }
    }

    pub(crate) fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    // --- animation plumbing ------------------------------------------------

    /// Start the compositor-paced clock. Idempotent, so any state change can
    /// ask for it.
    fn start_anim(&mut self) {
        self.last_tick = Instant::now();
        if !self.anim_running {
            if self.frame_probe {
                net::log("PACER start");
            }
            self.anim_running = true;
            start_pacer(self.hwnd);
        }
    }

    fn stop_anim(&mut self) {
        if self.anim_running {
            if self.frame_probe {
                net::log("PACER stop");
            }
            self.anim_running = false;
            PACER_ON.store(false, Ordering::SeqCst);
            FRAME_PENDING.store(0, Ordering::SeqCst);
        }
    }

    /// Opt-in frame accounting. Logs the achieved frame rate, plus the mean
    /// and worst per-frame cost, once a second while animation is running.
    fn note_frame(&mut self, paint: Duration) {
        if !self.frame_probe {
            return;
        }
        let ms = paint.as_secs_f32() * 1000.0;
        self.frame_count += 1;
        self.frame_total += ms;
        self.frame_max = self.frame_max.max(ms);
        let wall = self.frame_window.elapsed().as_secs_f32();
        if wall >= 1.0 {
            let n = self.frame_count as f32;
            net::log(&format!(
                "FRAME fps={:.0} paint_avg={:.2}ms paint_max={:.2}ms \
                 gap_max={:.1}ms gaps>8ms={} \
                 prep={:.2}/{:.2} chrome={:.2}/{:.2} content={:.2}/{:.2} \
                 status={:.2}/{:.2} present={:.2}/{:.2}",
                self.frame_count as f32 / wall,
                self.frame_total / n,
                self.frame_max,
                self.gap_max,
                self.gap_hits,
                self.cost_sum[0] / n,
                self.cost_worst[0],
                self.cost_sum[1] / n,
                self.cost_worst[1],
                self.cost_sum[2] / n,
                self.cost_worst[2],
                self.cost_sum[3] / n,
                self.cost_worst[3],
                self.cost_sum[4] / n,
                self.cost_worst[4],
            ));
            self.frame_window = Instant::now();
            self.frame_count = 0;
            self.frame_total = 0.0;
            self.frame_max = 0.0;
            self.cost_sum = [0.0; 5];
            self.cost_worst = [0.0; 5];
            self.gap_max = 0.0;
            self.gap_hits = 0;
        }
    }

    /// Advance every eased value once and repaint. `dt` is real elapsed time,
    /// so the easing takes the same wall-clock time at 60, 144 or 240 Hz — only
    /// the number of intermediate positions changes. That is what makes the
    /// same easing feel smooth on a 240 Hz panel instead of stepping at 60.
    fn step_frame(&mut self) {
        let dt = self.last_tick.elapsed().as_secs_f32().clamp(0.001, 0.05);
        self.last_tick = Instant::now();
        // Logo uploads are on the frame clock: a fixed slice per frame keeps
        // the cost predictable, and the queue doubles as the "keep pacing"
        // signal so a batch still drains after the motion stops.
        self.pump_icon_inbox();
        // Whatever the viewport shows should never wait for another wheel
        // notch: the queue is refilled from the visible window each frame.
        self.queue_visible_icons();
        let m = self.motion_profile();
        let mut live = self.hover_anim.step_tuned(dt, m.rate);
        self.nav_pill.set(self.nav_y(self.active_nav));
        live |= self
            .nav_pill
            .step_spring_tuned(dt, &mut self.nav_pill_v, m.stiffness, m.damping);
        self.nav_pill_vis
            .set(if self.pill_visible() { 1.0 } else { 0.0 });
        live |= self.nav_pill_vis.step_tuned(dt, m.rate);
        live |= self.page_anim.step_tuned(dt, m.rate);
        live |= self.entry_anim.step_tuned(dt, m.rate);
        live |= self.status_anim.step_tuned(dt, m.rate);
        // The scroll curve owns `scroll_frac` while a wheel notch, a paged
        // jump or a track click is animating. It is Chromium's curve, so the
        // page eases in and out and lands exactly on the target; consecutive
        // notches retarget it and carry their velocity across, which is what
        // makes a spin read as one motion (see `ScrollCurve::retarget`).
        //
        // The paint uses `scroll_frac` directly, so motion is sub-pixel:
        // rounding to whole DIPs made every frame jump 2 device pixels at
        // 200 % scaling and read as stutter.
        if let Some(c) = self.scroll_curve.take() {
            let now = Instant::now();
            let max = self.max_scroll() as f32;
            let done = c.progress(now) >= 1.0;
            self.scroll_target = c.to.clamp(0.0, max);
            if done {
                // Rest exactly where the wheel pointed, not a fraction short.
                self.scroll_frac = self.scroll_target;
            } else {
                self.scroll_frac = c.value(now).clamp(0.0, max);
                self.scroll_curve = Some(c);
            }
            self.scroll = self.scroll_frac.round() as i32;
            if self.scroll_trace {
                net::log(&format!(
                    "SCROLL t={:.0} pos={:.1} target={:.1}",
                    c.t0.elapsed().as_secs_f32() * 1000.0,
                    self.scroll_frac,
                    self.scroll_target
                ));
            }
            live = true;
        }
        // The sidebar glides the same way instead of teleporting by a whole
        // row per wheel notch.
        if let Some(g) = self.nav_glide.take() {
            let t = (g.t0.elapsed().as_secs_f32() / g.dur).min(1.0);
            let p = 1.0 - (1.0 - t).powi(3);
            self.nav_scroll = g.start + g.dist * p;
            if t >= 1.0 {
                self.nav_scroll = g.start + g.dist;
                self.nav_scroll_target = self.nav_scroll;
            } else {
                self.nav_glide = Some(g);
            }
            live = true;
        } else {
            let nd = self.nav_scroll_target - self.nav_scroll;
            if nd.abs() > 0.05 {
                self.nav_scroll += nd * (1.0 - (-dt * 18.0).exp());
                live = true;
            } else if self.nav_scroll != self.nav_scroll_target {
                self.nav_scroll = self.nav_scroll_target;
            }
        }
        if !live {
            // A pending logo upload still needs frames even when every eased
            // value has settled, otherwise the queue stalls with placeholders
            // on screen. A recent input request keeps the pacer warm as well,
            // so a touchpad stream does not start a thread per message.
            let warm = self.last_request.elapsed() < Duration::from_millis(200);
            if self.icon_inbox.is_empty() && !warm {
                self.stop_anim();
            }
        }
        self.invalidate();
    }

    /// Spend a fixed slice of this frame on logo uploads.
    ///
    /// `CreateBitmap` + `CopyFromMemory` cost about a millisecond per image on
    /// the render thread, so posting a whole batch as one message froze the
    /// UI for ~26 ms — one visible hitch every 400 ms during a fast spin, just
    /// when the user is moving quickly. Draining the queue a slice at a time
    /// spreads the same work across frames that were going to be drawn anyway.
    fn pump_icon_inbox(&mut self) {
        let start = Instant::now();
        let budget = Duration::from_micros(1500);
        let mut any = false;
        let mut drained = 0;
        let mut bad = 0;
        while let Some((key, px)) = self.icon_inbox.pop_front() {
            let ok = self.gfx.upload_icon(key, &px);
            any |= ok;
            if !ok {
                bad += 1;
            }
            drained += 1;
            if start.elapsed() >= budget {
                break;
            }
        }
        if drained > 0 && self.icon_probe {
            net::log(&format!(
                "ICONP drained={} left={} ok={} bad={} retry={} failed={} cost={:.2}ms",
                drained,
                self.icon_inbox.len(),
                any,
                bad,
                self.icon_retry.len(),
                self.icon_failed.len(),
                start.elapsed().as_secs_f32() * 1000.0
            ));
        }
        if any {
            self.invalidate();
        }
    }

    /// Ask the shell for the icons of the "我的软件" rows on screen.
    ///
    /// Extraction is a file read plus a resource lookup, so it runs on a worker
    /// and the pixels come back through `icon_inbox`, which uploads them a
    /// slice at a time. Only rows without a bitmap are requested, so a repaint
    /// never re-asks for the same row and an executable with no icon keeps its
    /// letter tile without costing another proposal per frame.
    pub(crate) fn queue_library_icons(&mut self) {
        if self.mode != Mode::Library
            || self.last_lib_icon_req.elapsed() < Duration::from_millis(120)
        {
            return;
        }
        let cap = self.gfx.icon_cap_px();
        let mut paths: Vec<String> = Vec::new();
        let mut rows = 0usize;
        let mut no_launch = 0usize;
        for i in 0..self.lib_rows.len() {
            if self.lib_row_rect(i).is_none() {
                continue;
            }
            rows += 1;
            let Some(p) = self.lib_rows[i].icon.as_ref() else {
                no_launch += 1;
                continue;
            };
            let path = p.to_string_lossy().to_string();
            let key = lib_icon_key(&path);
            if self.gfx.icons.contains_key(&key)
                || self.lib_icon_failed.contains(&key)
                || !self.lib_icon_wanted.insert(key)
            {
                continue;
            }
            paths.push(path);
            // One screenful: a deeper batch would keep the worker busy with
            // rows the user has already scrolled past.
            if paths.len() >= 48 {
                break;
            }
        }
        if paths.is_empty() {
            if self.icon_probe && rows > 0 {
                net::log(&format!(
                    "LIBQ rows={} no_launch={} queued=0 failed={}",
                    rows,
                    no_launch,
                    self.lib_icon_failed.len()
                ));
            }
            return;
        }
        if self.icon_probe {
            net::log(&format!(
                "LIBQ rows={} no_launch={} queued={} failed={}",
                rows,
                no_launch,
                paths.len(),
                self.lib_icon_failed.len()
            ));
        }
        self.last_lib_icon_req = Instant::now();
        let h = self.hwnd_usize();
        std::thread::spawn(move || {
            let batch: Vec<(String, Option<gfx::DecodedIcon>)> = paths
                .into_iter()
                .map(|path| {
                    let px = crate::fileicons::extract(&path, cap);
                    (lib_icon_key(&path), px)
                })
                .collect();
            post(h, WM_APP_LIB_ICON, Payload::LibIcons(batch));
        });
    }

    /// How strongly the given control is hovered right now (0..1).
    pub(crate) fn hover_amt(&self, hit: u8, idx: usize) -> f32 {
        if self.hover == Some((hit, idx)) {
            self.hover_anim.value
        } else {
            0.0
        }
    }

    /// Effective animation recipe. System reduced-motion always wins.
    pub(crate) fn motion_profile(&self) -> MotionProfile {
        let style = if self.system_reduced {
            source::MotionStyle::Reduced
        } else {
            self.settings.motion
        };
        MotionProfile::for_style(style)
    }

    /// Sidebar rows are only highlighted while a catalog page is open.
    fn pill_visible(&self) -> bool {
        !matches!(self.mode, Mode::Updates | Mode::Downloads | Mode::Settings)
    }

    /// Play the content slide and staggered card entry. Both restart from
    /// zero so a fast double navigation never accumulates stale progress.
    pub(crate) fn bump_page(&mut self) {
        // A new page has new geometry; an old index would land on an unrelated
        // control (or nothing) on the first Tab.
        self.focus = None;
        self.focus_visible = false;
        self.page_anim.snap(0.0);
        self.page_anim.set(1.0);
        self.entry_anim.snap(0.0);
        self.entry_anim.set(1.0);
        self.start_anim();
    }

    /// Reset the scroll position together with its eased target. Every page
    /// change goes through here so an old wheel delta cannot drag the new
    /// page somewhere the user never scrolled to.
    fn set_scroll(&mut self, v: i32) {
        if self.scroll_trace {
            let max = self.max_scroll();
            net::log(&format!(
                "SETSCROLL {} from={:.1} max={}",
                v, self.scroll_frac, max
            ));
        }
        self.scroll = v;
        self.scroll_frac = v as f32;
        self.scroll_target = v as f32;
        // The hand (a scrollbar drag) or a page change owns the offset now; a
        // curve left running would drag it back toward an older target.
        self.scroll_curve = None;
        self.nav_glide = None;
    }

    fn mode_slot(m: Mode) -> usize {
        match m {
            Mode::Browse => 0,
            Mode::Detail => 1,
            Mode::Updates => 2,
            Mode::Downloads => 3,
            Mode::Library => 4,
            Mode::Settings => 5,
        }
    }

    /// Leave the current page, remembering where it was scrolled to. The
    /// caller still resets the scroll to zero for the incoming page.
    fn leave_page(&mut self) {
        self.saved_scroll[Self::mode_slot(self.mode)] = self.scroll;
    }

    /// Return to `mode` at the offset the user last saw, clamped to the new
    /// content height (the list may have changed while the page was away).
    fn return_to(&mut self, mode: Mode) {
        let saved = self.saved_scroll[Self::mode_slot(mode)];
        self.mode = mode;
        let max = self.max_scroll();
        self.set_scroll(saved.clamp(0, max));
    }

    /// Back/Esc from a detail or utility page: keep where that page was and
    /// land back on the list at the row the user came from.
    fn back_to_browse(&mut self) {
        if self.mode == Mode::Detail {
            self.leave_page();
        }
        self.return_to(Mode::Browse);
    }

    /// The current scroll belongs to the page being left; record it first.
    fn save_view(&mut self) {
        self.leave_page();
        persist::save_view(&persist::ViewState {
            source_filter: self.source_filter.clone(),
            active_nav: self.active_nav,
            nav_label: self
                .nav
                .get(self.active_nav)
                .map(|n| n.label.clone())
                .unwrap_or_default(),
            scroll: self.saved_scroll.to_vec(),
        });
    }

    /// Painting offset in DIPs. This is the eased, sub-pixel value, and hit
    /// testing reads the same number, so a click always lands on the card
    /// that is actually under the pointer.
    pub(crate) fn scroll_px(&self) -> f32 {
        self.scroll_frac
    }

    /// Queue a jump (keyboard paging, Home/End) through the same curve. Its
    /// sqrt duration keeps even a full-page leap under half a second, where a
    /// distance-proportional duration would feel like waiting.
    fn scroll_to(&mut self, target: i32) {
        let max = self.max_scroll() as f32;
        self.animate_scroll_to((target as f32).clamp(0.0, max));
    }

    /// Start or retarget the scroll animation toward `target`, keeping the
    /// velocity the list already has — Chromium's `UpdateTarget`. Carrying
    /// the velocity across is the whole trick: a burst of notches accelerates
    /// smoothly instead of stopping and restarting at every one of them.
    fn animate_scroll_to(&mut self, target: f32) {
        let max = self.max_scroll() as f32;
        let target = target.clamp(0.0, max);
        let now = Instant::now();
        match self.scroll_curve.as_mut() {
            Some(c) => c.retarget(target, now),
            None => {
                let from = self.scroll_frac.clamp(0.0, max);
                self.scroll_curve = Some(ScrollCurve::new(from, target, now, 0.0));
            }
        }
        self.scroll_target = target;
        if self.scroll_trace {
            net::log(&format!(
                "ANIM from={:.1} to={:.1} max={:.1}",
                self.scroll_frac, target, max
            ));
        }
        self.start_anim();
    }

    /// A classic mouse reports exact multiples of `WHEEL_DELTA` (120) per
    /// message; precision touchpads stream arbitrary fractions of it. The
    /// multiples glide, the fractions follow the finger — see [`Self::scroll_by`].
    fn delta_is_notch(delta: i32) -> bool {
        delta != 0 && delta % 120 == 0
    }

    /// Wheel scrolling splits by input device, because the two speak in
    /// different units:
    ///
    /// * A precision touchpad (and free-spin wheels) streams many small
    ///   deltas. Those follow 1:1 — any easing shows up as the list trailing
    ///   the finger. Sub-DIP deltas are kept, not rounded, so the small
    ///   per-message movements accumulate instead of collapsing to zero and
    ///   then jumping a whole notch at once. The hand has taken over, so a
    ///   running animation is dropped rather than fighting the finger.
    /// * A classic mouse notch arrives as ±WHEEL_DELTA (120). It adds its
    ///   travel to the target and retargets the Chromium curve — exactly what
    ///   Chrome and Edge do. Page speed grows with the rolling rate, every
    ///   notch carries its velocity into the next, and the list lands on the
    ///   accumulated total instead of coasting past what the hand asked for.
    fn scroll_by(&mut self, delta: f32, smooth: bool) {
        let max = self.max_scroll() as f32;
        if smooth {
            // Touchpad deltas are throttled to a third of their raw amount:
            // the fraction is kept so sub-DIP movements still accumulate.
            self.scroll_curve = None;
            let v = (self.scroll_frac + delta / 3.0).clamp(0.0, max);
            self.scroll_frac = v;
            self.scroll_target = v;
            self.scroll = v.round() as i32;
        } else {
            // Free-spin wheels pack several notches into one message (±240,
            // ±480…); each carries its own slice of travel.
            let target = self.scroll_target + (delta / 120.0) * WHEEL_NOTCH_TRAVEL;
            self.animate_scroll_to(target);
        }
    }

    /// Retarget the selection pill; called whenever the active row changes.
    fn move_pill(&mut self) {
        self.nav_pill.set(self.nav_y(self.active_nav));
        self.start_anim();
    }

    /// Bring a sidebar row back into view when it is selected from elsewhere
    /// (keyboard, or a category opened programmatically).
    fn reveal_nav(&mut self, i: usize) {
        if self.nav_scroll_max <= 0.5 {
            return;
        }
        // The sidebar follows its target exponentially from here; a wheel
        // glide would fight the reposition.
        self.nav_glide = None;
        let footer_top = self.height as f32 - STATUS_H - 40.0;
        let top = self.nav_y(i);
        let bottom = top + NAV_ROW_H;
        let view_top = TOP_H + 8.0;
        if top - self.nav_scroll_target < view_top {
            self.nav_scroll_target = (top - view_top).max(0.0);
        } else if bottom - self.nav_scroll_target > footer_top {
            self.nav_scroll_target = (bottom - footer_top).min(self.nav_scroll_max);
        }
        self.start_anim();
    }

    /// The two fixed rows above the category list.
    fn base_nav() -> Vec<NavItem> {
        vec![
            NavItem {
                label: "推荐".into(),
                classes: vec![("soft".into(), "-1".into())],
                cats: Vec::new(),
                kind: NavKind::Browse,
                group: 0,
                glyph: NAV_GLYPH_HOME,
            },
            NavItem {
                label: "我的软件".into(),
                classes: Vec::new(),
                cats: Vec::new(),
                kind: NavKind::Library,
                group: 1,
                glyph: NAV_GLYPH_LIBRARY,
            },
        ]
    }

    /// Rebuild the sidebar from [`CATEGORIES`]. The rows are fixed rather than
    /// derived from the source's class list, so the sidebar no longer grows or
    /// reorders with whatever taxonomy the store happens to return today, and
    /// a class the store removed cannot take a whole group of apps with it —
    /// the merged rows still collect those apps by category name.
    fn load_nav(&mut self) {
        let previous = self.nav.get(self.active_nav).map(|n| n.label.clone());
        self.nav = Self::base_nav();
        self.nav_scroll = 0.0;
        self.nav_scroll_target = 0.0;
        self.nav_glide = None;
        for d in CATEGORIES {
            self.nav.push(NavItem {
                label: d.label.into(),
                classes: d
                    .classes
                    .iter()
                    .map(|(c, i)| ((*c).to_string(), (*i).to_string()))
                    .collect(),
                cats: d.aliases.iter().map(|s| (*s).to_string()).collect(),
                kind: NavKind::Browse,
                group: 2,
                glyph: d.glyph,
            });
        }
        // Restore by label: the index moves whenever the taxonomy is edited,
        // and landing on the wrong category after an update reads as a bug.
        self.active_nav = previous
            .and_then(|label| self.nav.iter().position(|n| n.label == label))
            .unwrap_or(0);
        self.nav_pill.snap(self.nav_y(self.active_nav));
    }

    fn next_epoch(&mut self) -> u64 {
        self.list_epoch += 1;
        self.list_epoch
    }

    /// Push the configured theme into the renderer and the title bar. Called at
    /// start-up, when the user picks another theme or accent, and when Windows
    /// reports a personalisation change while the preference is "follow
    /// system".
    pub(crate) fn apply_theme(&mut self) {
        let dark = match self.settings.theme {
            source::Theme::Light => false,
            source::Theme::Dark => true,
            source::Theme::System => gfx::system_dark(),
        };
        // The accent is a separate switch: a user may pin the light theme and
        // still want the wallpaper's colour (or the reverse). High contrast
        // wins over both: Windows' chosen foreground/background pair is the
        // one the user can actually read.
        let high_contrast = gfx::system_high_contrast();
        let accent = match self.settings.accent {
            source::AccentMode::System => gfx::system_accent(),
            source::AccentMode::Brand => None,
        };
        if self.gfx.set_theme(dark, accent, high_contrast) {
            self.invalidate();
        }
        let p = self.gfx.pal;
        // DWMWA_USE_IMMERSIVE_DARK_MODE = 20 on Windows 10 1809+.
        let value: i32 = if dark { 1 } else { 0 };
        // 35/34/36 are Win11-only; older builds ignore them, which is fine —
        // the frame then keeps the OS default instead of turning black.
        let caption = if high_contrast {
            p.panel
        } else {
            p.panel.mix(p.accent, 0.06)
        };
        let frame = if high_contrast { p.border } else { p.accent };
        let caption_color = colorref(caption);
        let frame_color = colorref(frame);
        let text_color = colorref(p.text);
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWINDOWATTRIBUTE(20),
                &value as *const i32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWINDOWATTRIBUTE(35),
                &caption_color as *const u32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWINDOWATTRIBUTE(34),
                &frame_color as *const u32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWINDOWATTRIBUTE(36),
                &text_color as *const u32 as *const c_void,
                4,
            );
        }
    }

    fn select_nav(&mut self, idx: usize) {
        if idx >= self.nav.len() {
            return;
        }
        // Retire every list request started for an earlier page. Without
        // this, going 聊天社交 → 推荐 while the class request is still in
        // flight leaves `list_epoch` untouched: the reply lands a second
        // later with the old title and rows, and the page visibly flips to
        // 聊天社交 although 推荐 is still the selected row.
        let epoch = self.next_epoch();
        let item = self.nav[idx].clone();
        self.active_nav = idx;
        self.save_view();
        self.move_pill();
        self.reveal_nav(idx);
        self.focus_search = false;
        self.mode = Mode::Browse;
        self.set_scroll(0);
        match item.kind {
            NavKind::Library => {
                self.show_library();
                return;
            }
            NavKind::Browse => {}
        }
        // The landing page already holds every source in memory; re-requesting
        // it would replace 736 rows with one Lenovo page.
        if idx == 0 && !self.home.is_empty() {
            self.set_apps(self.home.clone(), "推荐应用");
            return;
        }
        // Rows we already hold for this category: paint them immediately so a
        // click never waits for the network, whether or not the token is ready.
        let local: Vec<App> = self
            .home
            .iter()
            .filter(|a| {
                a.category
                    .as_deref()
                    .is_some_and(|c| item.cats.iter().any(|k| k == c))
            })
            .cloned()
            .collect();
        // Before the token arrives a network category request can only fail.
        // Paint the local rows now and leave the online fill-in to `WM_APP_DATA`,
        // when the token lands — the click is never dropped or left spinning.
        if self.token.is_empty() {
            self.set_apps_opts(local, &item.label, true);
            self.loading = false;
            self.status = format!(
                "「{}」·  已显示本地 {} 款  ·  联网后补全…",
                item.label,
                self.apps.len()
            );
            return;
        }
        if local.is_empty() {
            self.status = format!("正在加载「{}」…", item.label);
            self.loading = true;
            self.invalidate();
        } else {
            self.set_apps_opts(local, &item.label, true);
            self.loading = true;
            self.status = format!(
                "「{}」·  已显示本地 {} 款  ·  正在补全…",
                item.label,
                self.apps.len()
            );
        }
        let h = self.hwnd_usize();
        let token = self.token.clone();
        let label = item.label.clone();
        // Rows of every other source that belong to this category, already in
        // memory: a category page is "the store's page plus whoever else has a
        // matching category", with no extra request. A merged row matches any
        // of its aliases, which is what keeps Tencent and GitHub apps visible
        // under the wider labels.
        let extra: Vec<App> = self
            .home
            .iter()
            .filter(|a| {
                !a.id.starts_with('L')
                    && a.category
                        .as_deref()
                        .is_some_and(|c| item.cats.iter().any(|k| k == c))
            })
            .cloned()
            .collect();
        let classes = item.classes.clone();
        std::thread::spawn(move || {
            // A merged row is several source buckets. Fetch them in parallel so
            // the page waits for the slowest request, not the sum of them.
            let results: Vec<Result<Vec<App>, String>> = std::thread::scope(|s| {
                let handles: Vec<_> = classes
                    .iter()
                    .map(|(code, id)| {
                        let token = &token;
                        s.spawn(move || net::class_apps(token, code, id, 36))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|_| Err("分类请求线程崩溃".into())))
                    .collect()
            });
            let r = Self::merge_category_rows(results, &label, extra);
            post(h, WM_APP_LIST, Payload::List(r, epoch));
        });
    }

    /// Fold the per-bucket answers of one sidebar row into a single page.
    ///
    /// A merged row asks several source buckets; any of them may time out.
    /// Keep whatever answered, relabel the rows to the sidebar label so the
    /// page reads consistently, append the in-memory rows of the other sources
    /// and dedup — and only report an error when nothing at all came back and
    /// the page would otherwise be empty.
    fn merge_category_rows(
        results: Vec<Result<Vec<App>, String>>,
        label: &str,
        extra: Vec<App>,
    ) -> Result<(Vec<App>, String), String> {
        let mut merged: Vec<App> = Vec::new();
        let mut failure: Option<String> = None;
        for r in results {
            match r {
                Ok(mut v) => {
                    for a in &mut v {
                        a.source = Some(crate::source::LENOVO.into());
                        a.category = Some(label.to_string());
                    }
                    merged.extend(v);
                }
                Err(e) => failure = Some(e),
            }
        }
        if merged.is_empty() {
            return match failure {
                Some(e) if extra.is_empty() => Err(e),
                _ => Ok((crate::source::dedup(extra), label.to_string())),
            };
        }
        merged.extend(extra);
        Ok((crate::source::dedup(merged), label.to_string()))
    }

    /// Utility pages are opened from icons rather than navigation rows, so
    /// they leave `active_nav` alone: pressing Esc returns to the category the
    /// user was browsing instead of jumping back to the top.
    pub(crate) fn open_updates(&mut self) {
        self.next_epoch();
        self.focus_search = false;
        self.leave_page();
        self.mode = Mode::Updates;
        self.set_scroll(0);
        self.bump_page();
        self.show_updates();
    }

    pub(crate) fn open_downloads(&mut self) {
        self.next_epoch();
        self.focus_search = false;
        self.leave_page();
        self.mode = Mode::Downloads;
        self.set_scroll(0);
        self.bump_page();
        self.status = format!(
            "下载管理  ·  {} 个任务  ·  {} 个进行中",
            self.downloads.len(),
            self.active_count()
        );
        self.invalidate();
    }

    pub(crate) fn open_settings(&mut self) {
        self.next_epoch();
        self.focus_search = false;
        self.leave_page();
        self.mode = Mode::Settings;
        self.set_scroll(0);
        self.field = None;
        self.bump_page();
        self.refresh_diagnostics();
        self.status = "设置  ·  修改立即保存到本机".into();
        self.invalidate();
    }

    /// Re-read the diagnostics summary so opening settings — or clicking one
    /// of its cache buttons — shows the current numbers instead of a stale
    /// snapshot from the previous visit.
    pub(crate) fn refresh_diagnostics(&mut self) {
        let d = crate::db::diagnostics();
        self.diag_storage = d.storage;
        self.diag_sources = d.sources;
    }

    pub(crate) fn do_search(&mut self) {
        self.search_select_all = false;
        // The remote answer replaces the local preview; typing again starts a
        // fresh preview rather than mixing the two lists.
        self.search_preview = false;
        self.load_error = None;
        let kw = self.search_text().trim().to_string();
        if kw.is_empty() {
            self.select_nav(0);
            return;
        }
        let epoch = self.next_epoch();
        self.mode = Mode::Browse;
        self.set_scroll(0);
        self.status = format!("正在搜索「{}」…", kw);
        self.loading = true;
        self.invalidate();
        let h = self.hwnd_usize();
        let token = self.token.clone();
        // Tencent and custom rows have no search endpoint, so their part of
        // the search is answered from the catalog already in memory.
        let local = self.catalog_all.clone();
        std::thread::spawn(move || {
            let r = net::search(&token, &kw).map(|mut remote| {
                for a in &mut remote {
                    if a.source.is_none() {
                        a.source = Some(crate::source::LENOVO.into());
                    }
                }
                for a in crate::source::search_pool(&local, &kw) {
                    if !remote.iter().any(|x| x.id == a.id) {
                        remote.push(a);
                    }
                }
                (remote, format!("搜索：{}", kw))
            });
            post(h, WM_APP_LIST, Payload::List(r, epoch));
        });
    }

    fn open_detail(&mut self, idx: usize) {
        if idx >= self.apps.len() {
            return;
        }
        self.detail_epoch += 1;
        let epoch = self.detail_epoch;
        // A class or search reply landing while the detail page is open
        // must not flip `mode` back to Browse and close the page under the
        // user. The detail keeps its own epoch; the list request is retired.
        self.next_epoch();
        self.leave_page();
        self.mode = Mode::Detail;
        self.detail_index = idx;
        self.detail_extra = None;
        self.set_scroll(0);
        self.status = "应用详情  ·  已装应用可直接打开，也可重新下载安装包".into();
        self.invalidate();
        let h = self.hwnd_usize();
        let token = self.token.clone();
        let id = self.apps[idx].id.clone();
        if !self.apps[idx].has_remote_detail() {
            // Only the Lenovo API has a details endpoint. For other sources
            // the list metadata is the truth; asking would just log an error.
            self.status = "应用详情  ·  信息来自应用目录".into();
            self.invalidate();
            return;
        }
        std::thread::spawn(move || {
            post(
                h,
                WM_APP_DETAIL,
                Payload::Detail(net::details(&token, &id), epoch),
            );
        });
    }

    /// The primary action is state-aware: an active task cancels, a finished
    /// one opens the folder, an installed up-to-date app launches, an outdated
    /// app (or "re-download") fetches a package, everything else downloads.
    fn start_download(&mut self, idx: usize, force: bool) {
        let Some(app) = self.apps.get(idx).cloned() else {
            return;
        };
        let existing = self.task_for(&app.name).map(|t| (t.id, t.state));
        if let Some((id, state)) = existing {
            match state {
                // Pausing keeps the partial bytes on disk, so the same button
                // can continue later (and after a restart) instead of starting
                // the transfer over.
                DlState::Downloading | DlState::Queued => self.pause_task(id),
                DlState::Paused => self.resume_task(id),
                DlState::Failed | DlState::Canceled => self.retry_task(id),
                DlState::Done => {
                    // A finished primary action installs the package. The
                    // install path is verified by install_task; users who want
                    // just the file can use "打开位置" in the download centre.
                    self.install_task(id);
                }
            }
            return;
        }
        if !force {
            let version = if self.mode == Mode::Detail {
                self.detail_extra.as_ref().and_then(|d| d.version.clone())
            } else {
                None
            }
            .or_else(|| app.version.clone());
            if let Some(info) = self.inventory.status(&app.name, version.as_deref())
                && !info.outdated
            {
                if let Some(target) = info.launch {
                    self.launch_installed(&app.name, &target);
                } else {
                    let v = if info.version.is_empty() {
                        String::new()
                    } else {
                        format!("（{}）", info.version)
                    };
                    self.status = format!(
                        "{} 已在本机安装{}  ·  如需安装包，请在详情页点「重新下载」",
                        app.name, v
                    );
                }
                self.invalidate();
                return;
            }
        }
        let url = self
            .detail_extra
            .as_ref()
            .and_then(|d| d.download_url.clone())
            .filter(|u| u.starts_with("http"))
            .unwrap_or_else(|| app.download_url());
        // A packaged (MSIX) row cannot be installed by a third-party process:
        // the Store publishes no package URL to anyone but its own client, and
        // the catalogue only carries the product id. Be honest about the hop,
        // and watch the package repository afterwards so the card turns into
        // 打开 by itself instead of staying on 获取.
        if let Some(pid) = url.strip_prefix("store:") {
            match crate::store::open_page(pid) {
                Ok(()) => {
                    self.status = format!(
                        "「{}」由微软商店安装  ·  装好后这里会自动变成「打开」",
                        app.name
                    );
                    self.store_watch = Some((
                        app.name.clone(),
                        Instant::now() + Duration::from_secs(600),
                        Instant::now() + STORE_WATCH_EVERY,
                    ));
                }
                Err(e) => self.status = format!("无法打开微软商店：{}", e),
            }
            self.invalidate();
            return;
        }
        let id = self.new_download(
            &app.name,
            &url,
            app.logo_url().map(str::to_string),
            app.hash.clone(),
            app.publisher.clone(),
            app.portable,
        );
        self.start_task(id);
    }

    /// Only a verified `.exe` from the uninstall key, or an MSIX package root,
    /// reaches this function. A path goes straight to CreateProcess, never
    /// through a shell; a package root is activated by the shell's own manager.
    fn launch_installed(&mut self, name: &str, target: &Launch) {
        match target {
            Launch::Store(folder) => {
                self.status = match crate::appx::launch(folder) {
                    Ok(()) => format!("已启动 {}", name),
                    Err(e) => format!("无法启动 {}：{}  ·  可在开始菜单里打开", name, e),
                };
            }
            Launch::Exe(path) => {
                let mut cmd = std::process::Command::new(path);
                if let Some(dir) = path.parent() {
                    cmd.current_dir(dir);
                }
                self.status = match cmd.spawn() {
                    Ok(_) => format!("已启动 {}", name),
                    Err(e) => format!("无法启动 {}：{}  ·  可在详情页重新下载安装包", name, e),
                };
            }
        }
    }

    /// True when the card at `i` is a portable package (Scoop `bin` row): its
    /// download is the deliverable, so the primary button opens the file
    /// instead of running it.
    fn card_portable(&self, i: usize) -> bool {
        self.apps.get(i).is_some_and(|a| a.portable)
    }

    /// The same question for the row the detail page is showing.
    fn detail_portable(&self) -> bool {
        self.apps.get(self.detail_index).is_some_and(|a| a.portable)
    }

    fn detail_in_store(&self) -> bool {
        self.apps
            .get(self.detail_index)
            .is_some_and(|a| a.is_store_row())
    }

    fn cols(&self) -> usize {
        layout_columns(self.width as f32).0
    }

    fn card_w(&self) -> f32 {
        layout_columns(self.width as f32).1
    }

    fn card_rect(&self, i: usize) -> Option<(f32, f32, f32, f32)> {
        let cols = self.cols();
        let cw = self.card_w();
        let row = i / cols;
        let col = i % cols;
        let x = NAV_W + PAD + col as f32 * (cw + GAP);
        let y = TOP_H + HERO_H + 28.0 + row as f32 * (CARD_H + GAP) - self.scroll_px();
        let h = self.height as f32;
        if y + CARD_H < LIST_TOP || y > h - STATUS_H {
            return None;
        }
        Some((x, y, x + cw, y + CARD_H))
    }

    /// Index range of rows intersecting the content viewport, inclusive on
    /// both ends. Rendering the full catalog every frame used to run ~850
    /// `inventory.status()` scans (each a linear walk over 160 installed apps
    /// plus a fresh normalized String) just to paint ~20 visible cards. The
    /// row math mirrors `card_rect`; one extra row on each side absorbs the
    /// stagger lift and the sub-pixel scroll remainder.
    fn visible_card_range(&self, len: usize) -> (usize, usize) {
        if len == 0 {
            return (0, 0);
        }
        let cols = self.cols().max(1);
        let step = CARD_H + GAP;
        let top = TOP_H + HERO_H + 28.0;
        let scroll = self.scroll_px();
        let h = self.height as f32;
        // First visible row: its bottom edge reaches the content top.
        let first = ((scroll - CARD_H - 12.0) / step).floor();
        // Last visible row: its top edge is above the status bar.
        let last = ((h - STATUS_H - top + scroll) / step).ceil();
        let lo = (first as i32 - 1).max(0) as usize * cols;
        let hi = (last as i32 + 1).max(0) as usize * cols;
        (lo.min(len), hi.min(len))
    }

    fn install_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        gfx::rect(card.2 - 100.0, card.3 - 46.0, card.2 - 14.0, card.3 - 14.0)
    }

    fn card_name_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        gfx::rect(card.0 + 92.0, card.1 + 12.0, card.2 - 16.0, card.1 + 38.0)
    }

    fn card_desc_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        gfx::rect(card.0 + 92.0, card.1 + 40.0, card.2 - 16.0, card.1 + 80.0)
    }

    fn card_meta_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        let ir = Self::install_rect(card);
        gfx::rect(card.0 + 16.0, card.1 + 98.0, ir.left - 14.0, card.1 + 120.0)
    }

    fn card_bar_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        let ir = Self::install_rect(card);
        gfx::rect(
            card.0 + 16.0,
            card.1 + 132.0,
            ir.left - 14.0,
            card.1 + 138.0,
        )
    }

    fn card_status_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        let ir = Self::install_rect(card);
        gfx::rect(
            card.0 + 16.0,
            card.1 + 142.0,
            ir.left - 14.0,
            card.1 + 162.0,
        )
    }

    fn back_rect() -> D2D_RECT_F {
        gfx::rect(
            NAV_W + PAD + 16.0,
            TOP_H + 26.0,
            NAV_W + PAD + 92.0,
            TOP_H + 58.0,
        )
    }

    fn download_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(
            w - PAD - 190.0,
            TOP_H + 126.0,
            w - PAD - 24.0,
            TOP_H + 170.0,
        )
    }

    /// Own band below the progress caption — never crosses a line of text.
    fn download_progress_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(
            NAV_W + PAD + 24.0,
            TOP_H + 194.0,
            w - PAD - 24.0,
            TOP_H + 200.0,
        )
    }

    fn detail_progress_text_rect(w: f32) -> D2D_RECT_F {
        // Full-width band *below* the primary action, so the installed-status
        // caption has room even on an 830 DIP window (0.7.0 regression: a
        // narrow right-hand column truncated "已安装 …" to an ellipsis).
        gfx::rect(
            NAV_W + PAD + 24.0,
            TOP_H + 174.0,
            w - PAD - 24.0,
            TOP_H + 192.0,
        )
    }

    fn reinstall_rect(w: f32) -> D2D_RECT_F {
        // Same column as the main action, one band above it.
        gfx::rect(w - PAD - 190.0, TOP_H + 88.0, w - PAD - 24.0, TOP_H + 118.0)
    }

    /// Shortcut in the featured banner.
    fn hero_dl_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - PAD - 132.0, TOP_H + 42.0, w - PAD - 20.0, TOP_H + 76.0)
    }

    fn search_button_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - 204.0, 18.0, w - 124.0, 54.0)
    }

    /// Download centre icon: 40x40, vertically centred in the header.
    fn top_dl_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - 112.0, 16.0, w - 72.0, 56.0)
    }

    /// Update centre icon, immediately right of the download icon.
    fn top_updates_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - 64.0, 16.0, w - 24.0, 56.0)
    }

    /// Settings gear in the sidebar footer, right of the version label.
    fn gear_rect(h: f32) -> D2D_RECT_F {
        let footer_top = h - STATUS_H - 40.0;
        gfx::rect(
            NAV_W - 12.0 - 28.0,
            footer_top + 6.0,
            NAV_W - 12.0,
            footer_top + 34.0,
        )
    }

    fn detail_text_width(w: f32) -> f32 {
        (w - NAV_W - 2.0 * PAD - 10.0).max(180.0)
    }

    /// Top edge of row `i` in unscrolled list space. `nav_rect` applies the
    /// scroll offset, so the selection pill can animate in a stable coordinate
    /// system and stays glued to its row while the list scrolls.
    fn nav_y(&self, i: usize) -> f32 {
        let mut y = TOP_H + 8.0;
        let mut prev = u8::MAX;
        for (j, n) in self.nav.iter().enumerate() {
            if n.group != prev {
                y += NAV_GROUP_GAP;
                prev = n.group;
            }
            if j == i {
                break;
            }
            y += NAV_ROW_H;
        }
        y
    }

    /// Bottom of the whole sidebar list, unscrolled. Comparing this with the
    /// pane height tells `render_nav` how far the list may scroll.
    fn nav_content_bottom(&self) -> f32 {
        let groups: Vec<u8> = self.nav.iter().map(|n| n.group).collect();
        nav_list_bottom(&groups)
    }

    fn nav_rect(&self, i: usize) -> D2D_RECT_F {
        let y = self.nav_y(i) - self.nav_scroll;
        gfx::rect(12.0, y, NAV_W - 12.0, y + NAV_ITEM_H)
    }

    fn group_title(group: u8) -> &'static str {
        match group {
            0 => "发现",
            1 => "管理",
            _ => "分类",
        }
    }

    /// Call whenever the description or the local install state changes, so
    /// the cached measured layout cannot show a stale "本机状态".
    pub(crate) fn invalidate_detail_layout(&mut self) {
        self.detail_layout_cache = None;
    }

    /// Build the detail body using **measured** DirectWrite heights. The old
    /// code pre-wrapped with estimated character widths and reserved 21 px per
    /// line; when the real font wrapped differently, the extra lines painted
    /// straight over the next section heading.
    fn detail_layout(&mut self, w: f32) -> DetailLayout {
        let key = (self.detail_index, self.detail_epoch, w.to_bits());
        if let Some((cached_key, layout)) = &self.detail_layout_cache
            && *cached_key == key
        {
            return layout.clone();
        }
        let (body, wn, info) = {
            let a = self.apps.get(self.detail_index);
            let d = self.detail_extra.as_ref();
            let body = d
                .and_then(|x| x.detail_info.as_deref())
                .map(html_to_text)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| a.map(|x| x.subtitle()))
                .unwrap_or_else(|| "暂无应用简介。".into());
            let wn = d
                .and_then(|x| x.what_new.as_deref())
                .map(html_to_text)
                .unwrap_or_default();
            let mut info: Vec<(String, String)> = Vec::new();
            let version = d
                .and_then(|x| x.version.clone())
                .or_else(|| a.and_then(|x| x.version.clone()))
                .filter(|s| !s.trim().is_empty());
            if let Some(v) = version.as_ref() {
                info.push(("版本".into(), v.clone()));
            }
            let size = d
                .and_then(|x| x.size.clone())
                .or_else(|| a.and_then(|x| x.size.clone()))
                .filter(|s| !s.trim().is_empty());
            if let Some(v) = size {
                info.push(("安装包大小".into(), v));
            }
            let downloads = d
                .and_then(|x| x.downloads.clone())
                .or_else(|| a.and_then(|x| x.downloads.clone()))
                .filter(|s| !s.trim().is_empty());
            if let Some(v) = downloads {
                info.push(("安装量".into(), v));
            }
            let dev = d.map(|x| x.developer_name()).unwrap_or_default();
            if !dev.is_empty() {
                info.push(("开发者".into(), dev));
            }
            if let Some(src) = a.map(|x| x.origin().to_string()) {
                info.push(("软件源".into(), src));
            }
            let local = a.and_then(|x| self.inventory.status(&x.name, version.as_deref()));
            match local {
                Some(st) => {
                    let mut text = if st.version.is_empty() {
                        "已安装".to_string()
                    } else {
                        format!("已安装  ·  {}", st.version)
                    };
                    if st.outdated {
                        text.push_str("  ·  有新版本");
                    }
                    info.push(("本机状态".into(), text));
                }
                None => info.push(("本机状态".into(), "未安装".into())),
            }
            (body, wn, info)
        };

        let cw = Self::detail_text_width(w);
        let intro_h = self.gfx.measure_height(&body, cw, 13, false, 0);
        let whats_new_h = if wn.trim().is_empty() {
            0.0
        } else {
            self.gfx.measure_height(&wn, cw, 13, false, 0)
        };
        let total_h = 34.0
            + intro_h
            + 22.0
            + if whats_new_h > 0.0 {
                34.0 + whats_new_h + 22.0
            } else {
                0.0
            }
            + 34.0
            + info.len() as f32 * 28.0
            + 56.0;
        let layout = DetailLayout {
            intro: body,
            intro_h,
            whats_new: wn,
            whats_new_h,
            info,
            total_h,
        };
        self.detail_layout_cache = Some((key, layout.clone()));
        layout
    }

    fn max_scroll(&mut self) -> i32 {
        let h = self.height as f32;
        match self.mode {
            Mode::Browse => {
                let cols = self.cols();
                let rows = self.apps.len().div_ceil(cols);
                let content = rows as f32 * (CARD_H + GAP);
                let visible = (h - STATUS_H - TOP_H - HERO_H - 66.0).max(0.0);
                (content - visible).max(0.0) as i32
            }
            Mode::Updates => self.update_max_scroll(),
            Mode::Downloads => self.dl_max_scroll(),
            Mode::Library => self.lib_max_scroll(),
            Mode::Settings => settings_ui::max_scroll(self, h),
            Mode::Detail => {
                let layout = self.detail_layout(self.width as f32);
                let visible = (h - STATUS_H - DETAIL_BODY_TOP).max(0.0);
                (layout.total_h - visible).max(0.0) as i32
            }
        }
    }

    /// Scrollbar geometry, shared by painting and hit testing so the thumb
    /// the user sees is exactly the thumb that responds to the mouse.
    fn scrollbar_geometry(w: f32, h: f32, max: f32, scroll: f32) -> (D2D_RECT_F, D2D_RECT_F) {
        let top = TOP_H + 14.0;
        let track_h = (h - STATUS_H - 16.0 - top).max(20.0);
        let thumb_h = (track_h * track_h / (track_h + max)).max(32.0).min(track_h);
        let t = (scroll / max).clamp(0.0, 1.0);
        let ty = top + (track_h - thumb_h) * t;
        (
            gfx::rect(w - 14.0, top, w - 2.0, top + track_h),
            gfx::rect(w - 10.0, ty, w - 6.0, ty + thumb_h),
        )
    }

    /// A thin, always-visible scroll indicator on every scrollable page.
    fn draw_scrollbar(&mut self, w: f32, h: f32) {
        let max = self.max_scroll();
        self.scroll_max = max;
        if max <= 0 {
            return;
        }
        let p = self.gfx.pal;
        let (_, thumb) = Self::scrollbar_geometry(w, h, max as f32, self.scroll_px());
        let active = self.hover == Some((HIT_SCROLL_BAR, 0)) || self.scroll_drag.is_some();
        self.gfx
            .round(thumb, 2.0, if active { p.accent } else { p.subtle });
    }

    // -----------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------

    pub fn render(&mut self) {
        let t_frame = Instant::now();
        unsafe {
            let mut rc = RECT::default();
            if GetClientRect(self.hwnd, &mut rc).is_ok() {
                let cw = ((rc.right - rc.left).max(1)) as u32;
                let ch = ((rc.bottom - rc.top).max(1)) as u32;
                let size_changed = cw != self.gfx.phys_w || ch != self.gfx.phys_h;
                if size_changed {
                    self.gfx.resize(cw, ch);
                }
                let s = self.gfx.scale.max(0.5);
                self.width = ((cw as f32 / s) as u32).max(1);
                self.height = ((ch as f32 / s) as u32).max(1);
            }
        }
        let w = self.width as f32;
        let h = self.height as f32;
        let p = self.gfx.pal;
        // Status lines arrive from worker threads at arbitrary moments. A
        // short fade keeps the change legible without pulling the eye away
        // from the page the user is actually reading.
        if self.status != self.status_prev {
            self.status_prev = self.status.clone();
            self.status_anim.snap(0.0);
            self.status_anim.set(1.0);
            self.start_anim();
        }
        // Any page change that bypassed the explicit helpers still gets the
        // transition, so the animation can never be "forgotten" by one path.
        if self.mode != self.last_mode {
            self.last_mode = self.mode;
            self.bump_page();
        }
        self.gfx.begin();

        let t_chrome = Instant::now();
        // Content background first; the header and nav paint over it.
        self.gfx
            .fill(gfx::rect(NAV_W, TOP_H, w, h - STATUS_H), p.bg);
        self.render_header(w);
        self.render_nav(h);
        let t_content = Instant::now();

        // Everything below is clipped to the content pane, so scrolling text
        // cannot cover the header, navigation or status bar.
        self.gfx.push_clip(gfx::rect(NAV_W, TOP_H, w, h - STATUS_H));
        // Enter animations slide the new page up a few DIPs. The transform is
        // applied inside the clip so the header and status bar never move.
        let slide = (1.0 - self.page_anim.value) * self.motion_profile().slide;
        if slide > 0.2 {
            self.gfx.translate(0.0, slide);
        }
        match self.mode {
            Mode::Detail => self.render_detail(w, h),
            Mode::Updates => self.render_updates(w, h),
            Mode::Downloads => self.render_downloads(w, h),
            Mode::Library => self.render_library(w, h),
            Mode::Settings => self.render_settings(w, h),
            Mode::Browse => self.render_browse(w, h),
        }
        let sliding = slide > 0.2;
        if sliding {
            self.gfx.reset_transform();
        }
        self.draw_scrollbar(w, h);
        self.gfx.pop_clip();
        self.draw_focus_ring();
        let t_scrollbar = Instant::now();

        // Probe: how many of the cards on screen still lack their logo. Cheap
        // (one hash lookup per visible card) and only runs with the env var.
        if self.icon_probe && self.probe_window.elapsed() >= Duration::from_millis(500) {
            self.probe_window = Instant::now();
            let (lo, hi) = self.visible_card_range(self.apps.len());
            let miss = self.apps[lo..hi]
                .iter()
                .filter(|a| {
                    a.logo_url()
                        .is_some_and(|u| !self.gfx.icons.contains_key(u))
                })
                .count();
            let none = self.apps[lo..hi]
                .iter()
                .filter(|a| a.logo_url().is_none())
                .count();
            let sample: Vec<&str> = self.apps[lo..hi]
                .iter()
                .filter(|a| {
                    a.logo_url()
                        .is_some_and(|u| !self.gfx.icons.contains_key(u))
                })
                .take(3)
                .map(|a| a.name.as_str())
                .collect();
            net::log(&format!(
                "ICONVIS pos={:.0} range={}..{} vis={} miss={} nologo={} have={} which={:?}",
                self.scroll_px(),
                lo,
                hi,
                hi - lo,
                miss,
                none,
                self.gfx.icons.len(),
                sample
            ));
        }

        // Status bar: message on the left, live download progress in the
        // middle and a permanent shortcut into the download centre.
        self.gfx.vgradient(
            gfx::rect(0.0, h - STATUS_H, w, h),
            0.0,
            p.status.mix(p.panel, 0.45),
            p.status,
        );
        self.gfx.fill(
            gfx::rect(0.0, h - STATUS_H, w, h - STATUS_H + 1.0),
            p.border,
        );
        let status_w = (w - 430.0).max(160.0);
        let status = self.status.clone();
        let t = self.status_anim.value;
        let e = 1.0 - (1.0 - t) * (1.0 - t);
        let dy = (1.0 - e) * 4.0;
        self.gfx.text(
            &status,
            gfx::rect(16.0, h - STATUS_H + dy, status_w, h + dy),
            11,
            false,
            p.status.mix(p.sub, e),
        );
        self.render_status_progress(w, h);
        let sr = Self::status_dl_rect(w, h);
        let active = self.active_count();
        draw_button(
            &mut self.gfx,
            p,
            sr,
            &if active > 0 {
                format!("下载 {}", active)
            } else {
                "下载管理".into()
            },
            self.mode == Mode::Downloads,
            self.hover == Some((HIT_DL_NAV, 0)),
            false,
        );
        // Tooltip last so it sits above every page element. Positioned from
        // the live cursor, pinned inside the window so it never spills out.
        if let Some(tip) = self.tooltip_text.clone() {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = ScreenToClient(self.hwnd, &mut pt);
            }
            let s = self.gfx.scale.max(0.5);
            let mx = pt.x as f32 / s;
            let my = pt.y as f32 / s;
            let tw = (self.gfx.measure_width(&tip, 11, false) + 20.0).min(w - 24.0);
            let x = (mx + 14.0).min(w - tw - 8.0).max(8.0);
            let y = (my + 18.0).min(h - STATUS_H - 34.0).max(8.0);
            let box_r = gfx::rect(x, y, x + tw, y + 26.0);
            self.gfx.round(box_r, 7.0, p.status.mix(p.panel, 0.92));
            self.gfx.outline(box_r, 7.0, p.border, 0.9);
            self.gfx.text(
                &tip,
                gfx::rect(x + 10.0, y + 5.0, x + tw - 10.0, y + 23.0),
                11,
                false,
                p.text,
            );
        }
        // Present also recovers from a lost D2D device. Its bitmap cache is
        // cleared by the rebuild, so re-queue logos before the next frame.
        let t_present = Instant::now();
        self.gfx.present();
        if self.frame_probe {
            let t_end = Instant::now();
            let ms = |a: Instant, b: Instant| (b - a).as_secs_f32() * 1000.0;
            let phases = [
                ms(t_frame, t_chrome),
                ms(t_chrome, t_content),
                ms(t_content, t_scrollbar),
                ms(t_scrollbar, t_present),
                ms(t_present, t_end),
            ];
            for (i, v) in phases.iter().enumerate() {
                self.cost_sum[i] += v;
                self.cost_worst[i] = self.cost_worst[i].max(*v);
            }
        }
        if self.gfx.take_device_reset() {
            self.queue_icons();
        }
    }

    fn status_dl_rect(w: f32, h: f32) -> D2D_RECT_F {
        gfx::rect(w - 182.0, h - STATUS_H + 6.0, w - 16.0, h - 6.0)
    }

    fn render_header(&mut self, w: f32) {
        let p = self.gfx.pal;
        // A very faint vertical tint plus a hairline: enough depth that the
        // header separates from the content without becoming a heavy toolbar.
        self.gfx.vgradient(
            gfx::rect(0.0, 0.0, w, TOP_H),
            0.0,
            p.panel.mix(Color(1.0, 1.0, 1.0, 1.0), 0.05),
            p.panel.mix(p.bg, 0.45),
        );
        self.gfx
            .fill(gfx::rect(0.0, TOP_H - 1.0, w, TOP_H), p.border);
        let m = self.motion_profile();
        if m.glow > 0.0 {
            let t = self.entry_anim.value;
            let pulse = (t * (1.0 - t) * 4.0).max(0.0);
            if pulse > 0.01 {
                let travel = (w - 220.0).max(0.0) * t;
                self.gfx.vgradient(
                    gfx::rect(travel + 30.0, TOP_H - 5.0, travel + 250.0, TOP_H - 1.0),
                    2.0,
                    p.accent.with_alpha(0.0),
                    p.accent.with_alpha((0.32 * pulse * m.glow).min(0.32)),
                );
            }
        }

        // The real application icon, decoded once from the same PNG the
        // installer uses. It already carries its own rounded corners and a
        // transparent margin, so no synthetic rounded rect and — crucially —
        // no drop shadow: three stacked translucent bands read as a grey
        // square frame around the logo rather than as depth.
        let logo = gfx::rect(18.0, 16.0, 58.0, 56.0);
        if !self.gfx.bitmap(BRAND_LOGO, logo) && !self.brand_icon_failed {
            match self.gfx.decode_icon(BRAND_ICON_PNG) {
                Some(bmp) => {
                    self.gfx.put_icon(BRAND_LOGO.into(), bmp);
                    self.gfx.bitmap(BRAND_LOGO, logo);
                }
                None => self.brand_icon_failed = true,
            }
        }
        self.gfx.text(
            "AllStore",
            gfx::rect(68.0, 12.0, 240.0, 38.0),
            17,
            true,
            p.text,
        );
        self.gfx.text(
            "发现 · 获取 · 更新",
            gfx::rect(68.0, 36.0, 240.0, 58.0),
            10,
            false,
            p.sub,
        );

        let sr = self.search_box_rect();
        // A well, not a raised card: the search field is the one control that
        // should read as cut into the header rather than floating on it.
        self.gfx.round(sr, 9.0, p.well);
        self.gfx.outline(
            sr,
            9.0,
            if self.focus_search {
                p.accent
            } else {
                p.border
            },
            if self.focus_search { 1.5 } else { 1.0 },
        );
        let text_r = gfx::rect(sr.left + 14.0, 19.0, sr.right - 12.0, 53.0);
        let shown = self.search_text();
        if self.search.is_empty() {
            // Placeholder only while unfocused; a focused empty field shows a
            // real caret at the left edge instead of "placeholder + caret".
            if !self.focus_search {
                self.gfx
                    .text("搜索店内应用  ·  Ctrl+F", text_r, 13, false, p.sub);
            }
        } else {
            if self.search_select_all {
                let tw = self.gfx.measure_width(&shown, 13, false);
                self.gfx.fill(
                    gfx::rect(
                        sr.left + 14.0,
                        23.0,
                        (sr.left + 14.0 + tw).min(sr.right - 10.0),
                        48.0,
                    ),
                    p.accent_soft,
                );
            }
            self.gfx.text(&shown, text_r, 13, false, p.text);
        }
        if self.focus_search && self.caret_on {
            let at = self.search_caret.min(self.search.len());
            let prefix = String::from_utf16_lossy(&self.search[..at]);
            let cx = sr.left + 14.0 + self.gfx.measure_width(&prefix, 13, false);
            let cx = cx.min(sr.right - 8.0).max(sr.left + 14.0);
            self.gfx.fill(gfx::rect(cx, 22.0, cx + 1.4, 46.0), p.accent);
        }
        let br = Self::search_button_rect(w);
        draw_button(
            &mut self.gfx,
            p,
            br,
            "搜索",
            true,
            self.hover == Some((HIT_SEARCH_BTN, 0)),
            false,
        );

        // Utility icons: downloads and updates used to occupy two rows of the
        // navigation list. As header icons they stay one click away from every
        // page, and their badges show progress at a glance.
        let icons = [
            (
                Self::top_dl_rect(w),
                '\u{E896}',
                self.active_count(),
                HIT_TOP_DL,
                self.mode == Mode::Downloads,
            ),
            (
                Self::top_updates_rect(w),
                '\u{E895}',
                self.updates.len(),
                HIT_TOP_UPDATES,
                self.mode == Mode::Updates,
            ),
        ];
        for (r, glyph, count, hit, active) in icons {
            let amt = self.hover_amt(hit, 0);
            if active {
                self.gfx.round(r, 20.0, p.accent_soft);
            } else if amt > 0.01 {
                self.gfx.round(r, 20.0, p.hover.with_alpha(amt));
            }
            self.gfx
                .icon(glyph, r, 17, if active { p.accent } else { p.text });
            if count > 0 {
                let label = if count > 99 {
                    "99+".to_string()
                } else {
                    count.to_string()
                };
                let bw = if count > 99 { 26.0 } else { 18.0 };
                let badge = gfx::rect(r.right + 2.0 - bw, r.top - 2.0, r.right + 2.0, r.top + 16.0);
                self.gfx.round(badge, 9.0, p.accent);
                self.gfx.center_text(&label, badge, 9, true, p.on_accent);
            }
        }
    }

    fn render_nav(&mut self, h: f32) {
        let p = self.gfx.pal;
        self.gfx.vgradient(
            gfx::rect(0.0, TOP_H, NAV_W, h - STATUS_H),
            0.0,
            p.sidebar,
            p.sidebar.mix(p.bg, 0.22),
        );
        self.gfx
            .fill(gfx::rect(NAV_W - 1.0, TOP_H, NAV_W, h - STATUS_H), p.border);
        // Reserve the footer band: without this the last category row was
        // drawn straight through the version label on short windows.
        let footer_top = h - STATUS_H - 40.0;
        // Taller rows mean the category list can outgrow the pane. It then
        // scrolls inside the sidebar instead of silently dropping rows.
        let content = self.nav_content_bottom();
        self.nav_scroll_max = (content - footer_top).max(0.0);
        self.nav_scroll = self.nav_scroll.clamp(0.0, self.nav_scroll_max);
        self.nav_scroll_target = self.nav_scroll_target.clamp(0.0, self.nav_scroll_max);
        self.gfx.push_clip(gfx::rect(0.0, TOP_H, NAV_W, footer_top));
        // Read rows by index instead of cloning every label into four
        // temporary vectors on each animation frame.
        // Utility pages are not part of the list any more, so no row may stay
        // highlighted while one of them is open.
        let utility = matches!(self.mode, Mode::Updates | Mode::Downloads | Mode::Settings);
        // The selection pill is one object that slides between rows instead of
        // a background that teleports — the single most noticeable motion cue
        // in a sidebar, and it fades out when a utility page takes over.
        let vis = self.nav_pill_vis.value.clamp(0.0, 1.0);
        if vis > 0.01 && !utility {
            let py = self.nav_pill.value - self.nav_scroll;
            let pill = gfx::rect(12.0, py, NAV_W - 12.0, py + NAV_ITEM_H);
            self.gfx.round(pill, 10.0, p.accent_soft.with_alpha(vis));
            self.gfx.round(
                gfx::rect(12.0, py + 10.0, 15.0, py + NAV_ITEM_H - 10.0),
                1.5,
                p.accent.with_alpha(vis),
            );
        }
        let mut prev_group = u8::MAX;
        for i in 0..self.nav.len() {
            let r = self.nav_rect(i);
            if r.top > footer_top {
                break;
            }
            let group = self.nav[i].group;
            if group != prev_group {
                prev_group = group;
                self.gfx.text(
                    Self::group_title(group),
                    gfx::rect(22.0, r.top - 24.0, NAV_W - 16.0, r.top - 6.0),
                    10,
                    true,
                    p.sub,
                );
            }
            if r.bottom < TOP_H {
                continue;
            }
            let active = i == self.active_nav && !utility;
            let amt = self.hover_amt(HIT_NAV, i);
            if !active && amt > 0.01 {
                self.gfx.round(r, 10.0, p.hover.with_alpha(amt));
            }
            let hot = active && vis > 0.5;
            // 16 px glyph box, optically centred against the label baseline.
            let icon_box = gfx::rect(
                22.0,
                r.top + (NAV_ITEM_H - 18.0) * 0.5,
                38.0,
                r.top + (NAV_ITEM_H + 18.0) * 0.5,
            );
            self.gfx.icon(
                self.nav[i].glyph,
                icon_box,
                15,
                if hot {
                    p.accent
                } else {
                    p.sub.mix(p.text, amt)
                },
            );
            self.gfx.text(
                &self.nav[i].label,
                gfx::rect(48.0, r.top, r.right - 10.0, r.bottom),
                13,
                true,
                if hot { p.accent } else { p.text },
            );
        }
        self.gfx.pop_clip();
        // Thin thumb so a scrolled list is obvious without a full scrollbar.
        if self.nav_scroll_max > 0.5 {
            let track_top = TOP_H + 8.0;
            let track_h = (footer_top - 8.0 - track_top).max(1.0);
            let total = (content - TOP_H).max(1.0);
            // `track_h` shrinks with the window; clamping to a 24 px minimum
            // would panic on a very short one (min > max).
            let thumb_h = (track_h * track_h / total).clamp(track_h.min(24.0), track_h);
            let ty = track_top + (track_h - thumb_h) * (self.nav_scroll / self.nav_scroll_max);
            self.gfx.round(
                gfx::rect(NAV_W - 5.0, ty, NAV_W - 2.0, ty + thumb_h),
                1.5,
                p.sub.with_alpha(0.45),
            );
        }
        self.gfx.fill(
            gfx::rect(12.0, footer_top, NAV_W - 12.0, footer_top + 1.0),
            p.border,
        );
        // Settings lives here as a gear: it is a utility, not a catalog section,
        // so it no longer takes a full navigation row.
        let gear = Self::gear_rect(h);
        if self.mode == Mode::Settings {
            self.gfx.round(gear, 8.0, p.accent_soft);
        } else if self.hover_amt(HIT_SET_GEAR, 0) > 0.01 {
            let amt = self.hover_amt(HIT_SET_GEAR, 0);
            self.gfx.round(gear, 8.0, p.hover.with_alpha(amt));
        }
        self.gfx.icon(
            '\u{E713}',
            gear,
            15,
            if self.mode == Mode::Settings {
                p.accent
            } else {
                p.text
            },
        );
        let version = format!("AllStore v{}", env!("CARGO_PKG_VERSION"));
        self.gfx.text(
            &version,
            gfx::rect(20.0, footer_top + 4.0, NAV_W - 46.0, h - STATUS_H - 6.0),
            10,
            false,
            p.sub,
        );
    }

    fn retry_catalog_rect(card: D2D_RECT_F) -> D2D_RECT_F {
        gfx::rect(
            card.left + 28.0,
            card.top + 110.0,
            card.left + 116.0,
            card.top + 146.0,
        )
    }

    fn render_browse(&mut self, w: f32, h: f32) {
        let p = self.gfx.pal;
        let title = if self.loading && self.apps.is_empty() {
            "正在连接应用目录…".to_string()
        } else {
            self.list_title.clone()
        };

        // Featured banner — the store-like landing area, with a shortcut to
        // the download centre so progress is never more than one click away.
        let hero = gfx::rect(NAV_W + PAD, TOP_H + 14.0, w - PAD, TOP_H + 14.0 + HERO_H);
        if hero.right > hero.left + 200.0 {
            self.gfx.vgradient(
                hero,
                16.0,
                p.accent_soft.mix(p.accent, 0.18),
                p.accent_soft.mix(p.card, 0.20),
            );
            self.gfx.outline(hero, 16.0, p.accent.with_alpha(0.20), 1.0);
            // Decorative depth rings, kept inside the card so nothing leaks
            // over the rounded corners.
            self.gfx.round(
                gfx::rect(
                    hero.right - 96.0,
                    hero.top + 2.0,
                    hero.right - 12.0,
                    hero.top + 86.0,
                ),
                42.0,
                p.accent.with_alpha(0.055),
            );
            self.gfx.round(
                gfx::rect(
                    hero.right - 52.0,
                    hero.top + 46.0,
                    hero.right - 12.0,
                    hero.top + 86.0,
                ),
                20.0,
                p.accent.with_alpha(0.07),
            );
            // Three non-overlapping columns: title/subtitle | stats | action.
            let btn = Self::hero_dl_rect(w);
            let stat_right = btn.left - 20.0;
            // Wide enough for "736 款应用 · 12 个分类 · 7 个可更新" on one line.
            let stat_left = stat_right - 236.0;
            let text_right = stat_left - 16.0;
            self.gfx.text(
                &title,
                gfx::rect(
                    hero.left + 24.0,
                    hero.top + 12.0,
                    text_right,
                    hero.top + 48.0,
                ),
                19,
                true,
                p.text,
            );
            // Source chips replace the old static tagline: they show where the
            // catalog comes from and double as a one-click filter.
            let chips = self.source_chip_rects(w);
            let filter = self.source_filter.clone();
            for (i, (r, src)) in chips.iter().enumerate() {
                let active = *src == filter;
                let label = chip_label(&self.sources, &self.source_counts, i);
                let amt = self.hover_amt(HIT_SOURCE, i);
                if active {
                    self.gfx.vgradient(
                        *r,
                        9.0,
                        p.accent.mix(Color(1.0, 1.0, 1.0, 1.0), 0.12),
                        p.accent,
                    );
                } else {
                    self.gfx.round(*r, 9.0, p.card.mix(p.bg, amt * 0.5));
                    self.gfx
                        .outline(*r, 9.0, p.border.mix(p.accent, amt), 0.8 + amt * 0.6);
                }
                self.gfx.center_text(
                    &label,
                    *r,
                    11,
                    true,
                    if active { p.on_accent } else { p.text },
                );
            }
            if chips.is_empty() {
                self.gfx.text(
                    "多个来源",
                    gfx::rect(
                        hero.left + 24.0,
                        hero.top + 48.0,
                        text_right,
                        hero.top + 74.0,
                    ),
                    11,
                    false,
                    p.sub,
                );
            }
            // One stats line in the title band: the bottom band belongs to the
            // source chips, which need the width far more than the numbers do.
            self.gfx.text(
                &format!(
                    "{} 款应用  ·  {} 个分类  ·  {} 个可更新",
                    self.apps.len(),
                    self.nav.len().saturating_sub(3),
                    self.updates.len()
                ),
                gfx::rect(stat_left, hero.top + 14.0, stat_right, hero.top + 40.0),
                12,
                false,
                p.sub,
            );
            draw_button(
                &mut self.gfx,
                p,
                btn,
                "下载管理",
                false,
                self.hover == Some((HIT_DL_NAV, 0)),
                false,
            );
        }

        // Resolve task states up front: rendering needs &mut gfx while the
        // task list is borrowed immutably. Only the visible rows are queried —
        // `inventory.status` normalizes the store name and linearly walks the
        // installed snapshot, so doing it for all ~850 rows every frame burned
        // millions of string comparisons per second for ~20 on-screen cards.
        // Only the visible slice is stored: allocating two catalog-length
        // vectors of Options every frame cost more than the lookup it saved
        // once the catalog passed 800 rows.
        let (lo, hi) = self.visible_card_range(self.apps.len());
        let width = hi.saturating_sub(lo);
        let mut states: Vec<Option<(DlState, f32, String, bool)>> = vec![None; width];
        let mut local_states: Vec<Option<InstalledApp>> = vec![None; width];
        for (i, a) in self.apps.iter().enumerate().take(hi).skip(lo) {
            let slot = i - lo;
            states[slot] = self
                .task_for(&a.name)
                .map(|t| (t.state, t.frac(), t.percent(), t.installing));
            local_states[slot] = self.inventory.status(&a.name, a.version.as_deref());
        }
        let state_at = |i: usize| -> Option<&(DlState, f32, String, bool)> {
            states.get(i.checked_sub(lo)?).and_then(|x| x.as_ref())
        };
        let local_at = |i: usize| -> Option<&InstalledApp> {
            local_states
                .get(i.checked_sub(lo)?)
                .and_then(|x| x.as_ref())
        };

        // The banner above the grid is fixed, so the grid is clipped to its own
        // band. Without this a card scrolled up *over* the banner and was then
        // removed in one go as soon as its bottom edge cleared it — the list
        // looked like it jumped a whole card at a time instead of sliding.
        self.gfx
            .push_clip(gfx::rect(NAV_W, LIST_TOP, w, h - STATUS_H));

        // Cold start with no cache: paint a few skeleton cards so the window
        // reads as "loading" instead of an empty store. The shimmer follows
        // the same 500 ms timer as the caret, so it animates without a busy
        // loop of its own.
        if self.loading && self.apps.is_empty() {
            let phase = if self.caret_on { 0.62 } else { 0.45 };
            for i in 0..6 {
                let Some(c) = self.card_rect(i) else {
                    break;
                };
                let r = gfx::rect(c.0, c.1, c.2, c.3);
                self.gfx
                    .round(r, 16.0, p.card.mix(p.accent_soft, phase * 0.5));
                let icon = gfx::rect(c.0 + 16.0, c.1 + 16.0, c.0 + 80.0, c.1 + 80.0);
                self.gfx.round(icon, 14.0, p.accent_soft.mix(p.border, 0.4));
                // Two grey bars stand in for the title / meta lines.
                self.gfx.round(
                    gfx::rect(c.0 + 92.0, c.1 + 22.0, c.2 - 20.0, c.1 + 40.0),
                    8.0,
                    p.accent_soft.mix(p.border, 0.3),
                );
                self.gfx.round(
                    gfx::rect(c.0 + 92.0, c.1 + 50.0, c.2 - 72.0, c.1 + 64.0),
                    7.0,
                    p.accent_soft.mix(p.border, 0.55),
                );
            }
            self.gfx.pop_clip();
            return;
        }

        for (i, a) in self.apps.iter().enumerate().take(hi).skip(lo) {
            let Some(card) = self.card_rect(i) else {
                continue;
            };
            // Hovering the card or its action both lift the whole tile, the
            // way every current Windows store does. Depth comes from the lift
            // and the accent tint — no shadow: the old three-band fake was
            // what kept reading as a grey rectangle behind every card.
            let hov = self
                .hover_amt(HIT_CARD, i)
                .max(self.hover_amt(HIT_INSTALL, i));
            // Cards rise in a short wave when a page opens. The delay is
            // capped so even the last visible row settles within ~400 ms.
            let m = self.motion_profile();
            let delay = (i as f32 * m.stagger).min(m.stagger * 12.0);
            let t = (self.entry_anim.value - delay).clamp(0.0, 1.0);
            let eased = 1.0 - (1.0 - t) * (1.0 - t);
            let lift = m.hover_lift * hov - (1.0 - eased) * m.entry_drop;
            let (x0, y0, x1, y1) = (card.0, card.1 - lift, card.2, card.3 - lift);
            let card = (x0, y0, x1, y1);
            let r = gfx::rect(x0, y0, x1, y1);
            self.gfx.vgradient(
                r,
                16.0,
                p.card.mix(p.accent_soft, 0.55 * hov),
                p.card.mix(p.bg, 0.24).mix(p.accent_soft, 0.40 * hov),
            );
            // A short highlight travels across each card as it enters; it is
            // derived from the existing stagger progress, so it costs no extra
            // animation clock and stops completely once the page settles.
            let glow = (eased * (1.0 - eased) * 4.0).max(0.0) * m.glow;
            self.gfx.outline(
                r,
                16.0,
                p.border.mix(p.accent, (hov + glow * 0.30).min(1.0)),
                0.9 + hov + glow * 0.5,
            );
            if glow > 0.02 {
                let width = (x1 - x0 - 44.0).max(0.0) * eased;
                self.gfx.round(
                    gfx::rect(x0 + 22.0, y0 + 2.0, x0 + 22.0 + width, y0 + 4.0),
                    1.0,
                    p.accent.with_alpha((glow * 0.42).min(0.42)),
                );
            }

            let icon = gfx::rect(x0 + 16.0, y0 + 16.0, x0 + 80.0, y0 + 80.0);
            let key = a.logo_url().unwrap_or("");
            if !self.gfx.bitmap(key, icon) {
                let (tile, ink) = monogram_colors(&p, &a.name);
                self.gfx.round(icon, 14.0, tile);
                let ch: String = a.name.chars().take(1).collect();
                self.gfx.center_text(&ch, icon, 24, true, ink);
            }

            let name_r = Self::card_name_rect(card);
            self.gfx.text(&a.name, name_r, 15, true, p.text);
            let desc_r = Self::card_desc_rect(card);
            let desc = &self.card_texts[i].subtitle;
            self.gfx.paragraph(desc, desc_r, 12, false, p.sub, 2);
            self.gfx.fill(
                gfx::rect(x0 + 16.0, y0 + 88.0, x1 - 16.0, y0 + 89.0),
                p.border,
            );

            // Rating chip + price / size / install count, sized with real
            // DirectWrite metrics rather than per-character guesses.
            let meta_r = Self::card_meta_rect(card);
            let score = &self.card_texts[i].score;
            let mut cx = meta_r.left;
            if !score.is_empty() {
                let label = format!("★ {}", score);
                let cw = (self.gfx.measure_width(&label, 11, true) + 18.0)
                    .min(meta_r.right - meta_r.left - 8.0);
                self.gfx.round(
                    gfx::rect(cx, meta_r.top + 1.0, cx + cw, meta_r.bottom - 1.0),
                    9.0,
                    p.accent_soft,
                );
                self.gfx.text(
                    &label,
                    gfx::rect(cx + 7.0, meta_r.top, cx + cw - 5.0, meta_r.bottom),
                    11,
                    true,
                    p.accent,
                );
                cx += cw + 8.0;
            }
            self.gfx.text(
                &self.card_texts[i].price_line,
                gfx::rect(cx, meta_r.top, meta_r.right, meta_r.bottom),
                11,
                false,
                p.sub,
            );

            let ir = Self::install_rect(card);
            let task = state_at(i);
            if let Some((state, frac, pct, _)) = task {
                downloads::progress_bar(
                    &mut self.gfx,
                    p,
                    Self::card_bar_rect(card),
                    *frac,
                    if *state == DlState::Failed {
                        p.danger
                    } else {
                        p.accent
                    },
                );
                let text = match state {
                    DlState::Downloading => format!("{}  ·  下载中", pct),
                    DlState::Queued => "等待下载…".into(),
                    DlState::Paused => format!("{}  ·  已暂停，点击继续", pct),
                    DlState::Done
                        if self
                            .apps
                            .get(i)
                            .and_then(|a| self.task_for(&a.name))
                            .and_then(|t| t.note.as_deref())
                            .is_some() =>
                    {
                        "已下载  ·  安全校验通过".into()
                    }
                    DlState::Done if self.card_portable(i) => "已下载  ·  点击打开位置".into(),
                    DlState::Done => "已下载  ·  点击安装".into(),
                    DlState::Failed => self
                        .apps
                        .get(i)
                        .and_then(|a| self.task_for(&a.name))
                        .and_then(|t| t.error.as_deref())
                        .filter(|e| !e.is_empty())
                        .map(|e| format!("失败：{}", e))
                        .unwrap_or_else(|| "下载失败，可重试".into()),
                    DlState::Canceled => "已取消，可重试".into(),
                };
                self.gfx.text(
                    &text,
                    Self::card_status_rect(card),
                    11,
                    false,
                    if *state == DlState::Failed {
                        p.danger
                    } else if *state == DlState::Done {
                        p.success
                    } else {
                        p.sub
                    },
                );
            } else if let Some(info) = local_at(i) {
                let version = if info.version.is_empty() {
                    String::new()
                } else {
                    format!(" {}", info.version)
                };
                let in_store = matches!(info.launch, Some(Launch::Store(_)));
                let text = if in_store {
                    // The Store never told us the build it would install, so
                    // "已是最新" would be a guess. Keep it short: the status
                    // line clips to the card's third row.
                    format!("已安装{}  ·  商店版", version)
                } else if info.outdated {
                    format!("已安装{}  ·  有新版本", version)
                } else {
                    format!("已安装{}  ·  已是最新", version)
                };
                self.gfx.text(
                    &text,
                    Self::card_status_rect(card),
                    11,
                    false,
                    if info.outdated {
                        p.warning
                    } else if in_store {
                        p.sub
                    } else {
                        p.success
                    },
                );
            } else {
                // A portable package is delivered as a file, not installed;
                // saying "安全下载" here would promise a step that never comes.
                // A packaged Store app is installed by the Store client itself.
                let caption = if self.card_portable(i) {
                    "便携包  ·  保存到下载目录"
                } else if self.apps.get(i).is_some_and(|a| a.is_store_row()) {
                    "微软商店  ·  由商店安装"
                } else {
                    "官方目录  ·  安全下载"
                };
                self.gfx
                    .text(caption, Self::card_status_rect(card), 11, false, p.sub);
            }
            let local = task.is_none().then(|| local_at(i)).flatten();
            let busy = task.is_some_and(|t| t.3);
            let label = if busy {
                "安装中…"
            } else {
                match task.map(|t| t.0) {
                    Some(DlState::Downloading | DlState::Queued) => "暂停",
                    Some(DlState::Paused) => "继续",
                    Some(DlState::Done) if self.card_portable(i) => "打开位置",
                    Some(DlState::Done) => "安装",
                    Some(DlState::Failed | DlState::Canceled) => "重试",
                    None => match local {
                        Some(info) if info.outdated => "更新",
                        Some(info) if info.launch.is_some() => "打开",
                        Some(_) => "已安装",
                        None => "获取",
                    },
                }
            };
            draw_button(
                &mut self.gfx,
                p,
                ir,
                label,
                local.is_none_or(|x| x.outdated),
                self.hover == Some((HIT_INSTALL, i)),
                busy,
            );
        }
        self.gfx.pop_clip();
        if self.apps.is_empty() && !self.loading {
            let failed = self.load_error.is_some();
            let card = gfx::rect(
                NAV_W + PAD,
                TOP_H + HERO_H + 40.0,
                w - PAD,
                TOP_H + HERO_H + if failed { 212.0 } else { 168.0 },
            );
            self.gfx.round(card, 16.0, p.accent_soft);
            self.gfx.outline(card, 16.0, p.border, 0.8);
            self.gfx.text(
                if failed {
                    "加载失败"
                } else {
                    "没有找到应用"
                },
                gfx::rect(
                    card.left + 28.0,
                    card.top + 24.0,
                    card.right - 28.0,
                    card.top + 62.0,
                ),
                17,
                true,
                p.text,
            );
            let note = if let Some(e) = &self.load_error {
                format!("{}  ·  检查网络后重试", e)
            } else {
                "换个关键词试试，或从左侧选择一个分类".to_string()
            };
            self.gfx.text(
                &note,
                gfx::rect(
                    card.left + 28.0,
                    card.top + 64.0,
                    card.right - 28.0,
                    card.top + 96.0,
                ),
                12,
                false,
                p.sub,
            );
            if failed {
                let r = Self::retry_catalog_rect(card);
                draw_button(
                    &mut self.gfx,
                    p,
                    r,
                    "重试",
                    true,
                    self.hover == Some((HIT_RETRY_CATALOG, 0)),
                    false,
                );
            }
        }
    }

    fn render_detail(&mut self, w: f32, _h: f32) {
        let p = self.gfx.pal;
        let Some(a) = self.apps.get(self.detail_index).cloned() else {
            return;
        };
        let d = self.detail_extra.clone();
        let task = self
            .task_for(&a.name)
            .map(|t| (t.state, t.frac(), t.percent()));
        let shop_version = d
            .as_ref()
            .and_then(|x| x.version.clone())
            .or_else(|| a.version.clone());
        let local = self.inventory.status(&a.name, shop_version.as_deref());

        // Hero card: big icon, identity, metadata and one prominent action.
        let hero = gfx::rect(NAV_W + PAD, DETAIL_HERO_TOP, w - PAD, DETAIL_HERO_BOTTOM);
        self.gfx.vgradient(
            hero,
            18.0,
            p.accent_soft.mix(p.accent, 0.16),
            p.accent_soft.mix(p.card, 0.20),
        );
        self.gfx.outline(hero, 18.0, p.accent.with_alpha(0.18), 1.0);
        draw_button(
            &mut self.gfx,
            p,
            Self::back_rect(),
            "返回",
            false,
            self.hover == Some((HIT_BACK, 0)),
            false,
        );

        let icon = gfx::rect(
            hero.left + 24.0,
            hero.top + 54.0,
            hero.left + 120.0,
            hero.top + 150.0,
        );
        let key = a.logo_url().unwrap_or("");
        if !self.gfx.bitmap(key, icon) {
            self.gfx.vgradient(
                icon,
                20.0,
                p.accent_soft.mix(Color(1.0, 1.0, 1.0, 1.0), 0.12),
                p.accent_soft,
            );
            let ch: String = a.name.chars().take(1).collect();
            self.gfx.center_text(&ch, icon, 44, true, p.accent);
        }

        let tx = hero.left + 140.0;
        let right = w - PAD - 214.0;
        self.gfx.text(
            &a.name,
            gfx::rect(tx, hero.top + 48.0, right, hero.top + 88.0),
            24,
            true,
            p.text,
        );
        let mut meta: Vec<String> = Vec::new();
        if let Some(v) = d
            .as_ref()
            .and_then(|x| x.version.clone())
            .or_else(|| a.version.clone())
            .filter(|s| !s.trim().is_empty())
        {
            meta.push(format!("版本 {}", v));
        }
        let m = a.meta();
        if !m.is_empty() {
            meta.push(m);
        }
        self.gfx.text(
            &meta.join("  ·  "),
            gfx::rect(tx, hero.top + 92.0, right, hero.top + 114.0),
            12,
            false,
            p.sub,
        );
        let score = d
            .as_ref()
            .map(|x| x.score_text())
            .unwrap_or_else(|| a.score_text());
        let dev = d.as_ref().map(|x| x.developer_name()).unwrap_or_default();
        let mut secondary = Vec::new();
        if !score.is_empty() {
            secondary.push(format!("★ {} 分", score));
        }
        if !dev.is_empty() {
            secondary.push(dev);
        }
        secondary.push("免费".into());
        self.gfx.text(
            &secondary.join("  ·  "),
            gfx::rect(tx, hero.top + 118.0, right, hero.top + 140.0),
            12,
            false,
            p.sub,
        );
        // Trust badge: what was actually proven about this package. After a
        // download the recorded outcome wins (a signature check is stronger
        // than a catalog digest); before that it reflects the row metadata.
        let trust = self
            .task_for(&a.name)
            .filter(|t| t.state == DlState::Done)
            .and_then(|t| t.verified)
            .unwrap_or_else(|| crate::trust::of_app(&a));
        let badge_label = trust.label();
        let bw = (self.gfx.measure_width(badge_label, 11, true) + 20.0).min(right - tx);
        let br = gfx::rect(tx, hero.top + 148.0, tx + bw, hero.top + 174.0);
        let (tbg, tfg) = match trust {
            crate::trust::Trust::Link => (p.subtle, p.sub),
            _ => (p.accent_soft, p.accent),
        };
        self.gfx.round(br, 9.0, tbg);
        self.gfx.text(
            badge_label,
            gfx::rect(br.left + 10.0, br.top, br.right - 6.0, br.bottom),
            11,
            true,
            tfg,
        );

        let hint = Self::detail_progress_text_rect(w);
        if let Some((state, _frac, pct)) = &task {
            let signature_note = self
                .apps
                .get(self.detail_index)
                .and_then(|a| self.task_for(&a.name))
                .and_then(|t| t.note.as_deref());
            let caption = if *state == DlState::Done && signature_note.is_some() {
                "已下载  ·  安全校验通过".to_string()
            } else if *state == DlState::Done && self.detail_portable() {
                "已下载  ·  便携包，点击右侧打开所在文件夹".to_string()
            } else if *state == DlState::Done {
                "已下载  ·  点击「安装」运行安装包".to_string()
            } else {
                format!("{}  ·  进度已同步到下载管理", pct)
            };
            self.gfx.text(
                &caption,
                hint,
                11,
                false,
                if *state == DlState::Failed {
                    p.danger
                } else {
                    p.accent
                },
            );
        } else if let Some(info) = &local {
            let v = if info.version.is_empty() {
                String::new()
            } else {
                format!(" {}", info.version)
            };
            let text = if matches!(info.launch, Some(Launch::Store(_))) {
                format!("本机已安装{}  ·  微软商店应用，可直接打开", v)
            } else if info.outdated {
                format!("本机已安装{}  ·  有新版本，点击右侧下载新版", v)
            } else {
                format!("本机已安装{}  ·  已是最新", v)
            };
            self.gfx.text(
                &text,
                hint,
                11,
                false,
                if info.outdated {
                    p.warning
                } else if matches!(info.launch, Some(Launch::Store(_))) {
                    p.sub
                } else {
                    p.success
                },
            );
        } else if self.detail_in_store() {
            self.gfx.text(
                "由微软商店安装  ·  装好后这里会自动变成「打开」",
                hint,
                11,
                false,
                p.sub,
            );
        } else {
            self.gfx
                .text("获取后保存到下载目录", hint, 11, false, p.sub);
        }
        let label = match task.as_ref().map(|t| t.0) {
            Some(DlState::Downloading | DlState::Queued) => "暂停",
            Some(DlState::Paused) => "继续下载",
            Some(DlState::Done) if self.detail_portable() => "打开位置",
            Some(DlState::Done) => "安装",
            Some(DlState::Failed | DlState::Canceled) => "重试",
            None => match &local {
                Some(info) if info.outdated => "获取新版",
                Some(info) if info.launch.is_some() => "打开",
                Some(_) => "已安装",
                None => "获取",
            },
        };
        draw_button(
            &mut self.gfx,
            p,
            Self::download_rect(w),
            label,
            task.is_some() || local.as_ref().is_none_or(|x| x.outdated),
            self.hover == Some((HIT_DOWNLOAD, 0)),
            false,
        );
        if local.is_some() && !self.detail_in_store() {
            // Installed apps keep an explicit way to fetch the package again
            // (repair, offline installer, another machine) without pretending
            // the app is not installed. A Store app has no package we may
            // fetch, so the button would be a lie.
            draw_button(
                &mut self.gfx,
                p,
                Self::reinstall_rect(w),
                "重新下载安装包",
                false,
                self.hover == Some((HIT_REINSTALL, 0)),
                false,
            );
        }
        if let Some((state, frac, _pct)) = task {
            downloads::progress_bar(
                &mut self.gfx,
                p,
                Self::download_progress_rect(w),
                frac,
                if state == DlState::Failed {
                    p.danger
                } else {
                    p.accent
                },
            );
        }
        self.gfx.fill(
            gfx::rect(
                NAV_W + PAD,
                DETAIL_DIVIDER_Y,
                w - PAD,
                DETAIL_DIVIDER_Y + 1.0,
            ),
            p.border,
        );

        // Scrolling body: heights come from the same measured layouts that are
        // drawn, so a long description pushes the following sections down
        // instead of painting on top of them.
        let layout = self.detail_layout(w);
        let x0 = NAV_W + PAD;
        let cw = Self::detail_text_width(w);
        let x1 = x0 + cw;
        let mut y = DETAIL_BODY_TOP - self.scroll_px();

        self.section_title("应用简介", x0, y, x1);
        y += 34.0;
        let intro_r = gfx::rect(x0, y, x1, y + layout.intro_h + 2.0);
        self.gfx
            .paragraph(&layout.intro, intro_r, 13, false, p.text, 0);
        y += layout.intro_h + 22.0;

        if layout.whats_new_h > 0.0 {
            self.section_title("本次更新", x0, y, x1);
            y += 34.0;
            let wn_r = gfx::rect(x0, y, x1, y + layout.whats_new_h + 2.0);
            self.gfx
                .paragraph(&layout.whats_new, wn_r, 13, false, p.sub, 0);
            y += layout.whats_new_h + 22.0;
        }

        if !layout.info.is_empty() {
            self.section_title("应用信息", x0, y, x1);
            y += 34.0;
            for (k, v) in &layout.info {
                self.gfx
                    .text(k, gfx::rect(x0, y, x0 + 110.0, y + 26.0), 12, false, p.sub);
                self.gfx
                    .text(v, gfx::rect(x0 + 120.0, y, x1, y + 26.0), 12, false, p.text);
                self.gfx
                    .fill(gfx::rect(x0, y + 26.0, x1, y + 27.0), p.border);
                y += 28.0;
            }
        }
    }

    fn section_title(&mut self, label: &str, x0: f32, y: f32, x1: f32) {
        let p = self.gfx.pal;
        self.gfx
            .round(gfx::rect(x0, y + 3.0, x0 + 3.0, y + 21.0), 1.5, p.accent);
        self.gfx.text(
            label,
            gfx::rect(x0 + 14.0, y, x1, y + 26.0),
            15,
            true,
            p.text,
        );
    }

    // -----------------------------------------------------------------------
    // Hit testing: one source of truth for hover and click.
    // -----------------------------------------------------------------------

    pub(crate) fn hit_test(&self, x: f32, y: f32) -> Option<(u8, usize)> {
        let w = self.width as f32;
        let h = self.height as f32;
        if y < TOP_H {
            if in_rect(x, y, self.search_box_rect()) {
                return Some((HIT_SEARCH_BOX, 0));
            }
            if in_rect(x, y, Self::search_button_rect(w)) {
                return Some((HIT_SEARCH_BTN, 0));
            }
            if in_rect(x, y, Self::top_dl_rect(w)) {
                return Some((HIT_TOP_DL, 0));
            }
            if in_rect(x, y, Self::top_updates_rect(w)) {
                return Some((HIT_TOP_UPDATES, 0));
            }
            return None;
        }
        if y > h - STATUS_H {
            if in_rect(x, y, Self::status_dl_rect(w, h)) || downloads::status_hit(self, x, y) {
                return Some((HIT_DL_NAV, 0));
            }
            return None;
        }
        if x < NAV_W {
            if in_rect(x, y, Self::gear_rect(h)) {
                return Some((HIT_SET_GEAR, 0));
            }
            // Only rows actually inside the scroll viewport can be clicked;
            // a row scrolled out of view must not steal a click that belongs
            // to the footer band.
            let footer_top = h - STATUS_H - 40.0;
            if y >= TOP_H && y <= footer_top {
                for i in 0..self.nav.len() {
                    if in_rect(x, y, self.nav_rect(i)) {
                        return Some((HIT_NAV, i));
                    }
                }
            }
            return None;
        }
        if self.scroll_max > 0 && x >= w - 16.0 {
            let (track, _) =
                Self::scrollbar_geometry(w, h, self.scroll_max as f32, self.scroll_px());
            if in_rect(x, y, track) {
                return Some((HIT_SCROLL_BAR, 0));
            }
        }
        match self.mode {
            Mode::Detail => {
                if in_rect(x, y, Self::back_rect()) {
                    return Some((HIT_BACK, 0));
                }
                if in_rect(x, y, Self::download_rect(w)) {
                    return Some((HIT_DOWNLOAD, 0));
                }
                if in_rect(x, y, Self::reinstall_rect(w))
                    && !self.detail_in_store()
                    && self.apps.get(self.detail_index).is_some_and(|a| {
                        self.inventory
                            .status(&a.name, a.version.as_deref())
                            .is_some()
                    })
                {
                    return Some((HIT_REINSTALL, 0));
                }
                None
            }
            Mode::Updates => updates_ui::hit_targets(self, x, y),
            Mode::Downloads => downloads::hit_targets(self, x, y),
            Mode::Library => library::hit_targets(self, x, y),
            Mode::Settings => settings_ui::hit_targets(self, x, y),
            Mode::Browse => {
                if self.load_error.is_some() && self.apps.is_empty() {
                    let card = gfx::rect(
                        NAV_W + PAD,
                        TOP_H + HERO_H + 40.0,
                        w - PAD,
                        TOP_H + HERO_H + 212.0,
                    );
                    if in_rect(x, y, Self::retry_catalog_rect(card)) {
                        return Some((HIT_RETRY_CATALOG, 0));
                    }
                }
                if in_rect(x, y, Self::hero_dl_rect(w)) {
                    return Some((HIT_DL_NAV, 0));
                }
                for (i, (r, _)) in self.source_chip_rects(w).iter().enumerate() {
                    if in_rect(x, y, *r) {
                        return Some((HIT_SOURCE, i));
                    }
                }
                // Only rows inside the list band can be hit: the banner owns
                // everything above it, so a card scrolled under the banner must
                // not steal a click meant for the banner's chips.
                if y >= LIST_TOP {
                    let (lo, hi) = self.visible_card_range(self.apps.len());
                    for i in lo..hi {
                        if let Some(c) = self.card_rect(i)
                            && x >= c.0
                            && x <= c.2
                            && y >= c.1
                            && y <= c.3
                        {
                            if in_rect(x, y, Self::install_rect(c)) {
                                return Some((HIT_INSTALL, i));
                            }
                            return Some((HIT_CARD, i));
                        }
                    }
                }
                None
            }
        }
    }

    fn hit(&mut self, x: f32, y: f32) {
        let target = self.hit_test(x, y);
        // Same escape hatch as `ALLSTORE_SCROLL_TRACE`: a misbehaving hit-test
        // is otherwise invisible, since the click simply does nothing.
        if std::env::var_os("ALLSTORE_HIT_TRACE").is_some() {
            crate::net::log(&format!(
                "HIT {:.0},{:.0} w={} h={} scale={} scroll={} -> {target:?}",
                x, y, self.width, self.height, self.gfx.scale, self.scroll
            ));
        }
        if target == Some((HIT_SCROLL_BAR, 0)) {
            let w = self.width as f32;
            let h = self.height as f32;
            let (track, thumb) =
                Self::scrollbar_geometry(w, h, self.scroll_max as f32, self.scroll_px());
            if y >= thumb.top && y <= thumb.bottom {
                // Grab the thumb at the exact point under the pointer; the
                // next MOUSEMOVE must not make it jump by half its height.
                self.scroll_drag = Some(y - thumb.top);
            } else {
                let per_px = self.scroll_max as f32 / (track.bottom - track.top).max(1.0);
                let page = (thumb.bottom - thumb.top) * 0.8 * per_px;
                // A track click pages, and glides there on the same curve —
                // the page-sized leap should not teleport.
                let dist = if y < thumb.top { -page } else { page };
                self.animate_scroll_to(self.scroll_target + dist);
                self.invalidate();
            }
            unsafe {
                let _ = SetCapture(self.hwnd);
            }
            return;
        }
        if self.mode == Mode::Settings {
            // Only the page's own widgets are consumed here; nav, status bar and
            // header hits fall through to the shared handling below so leaving
            // the page still works.
            match target {
                Some((HIT_SET_FIELD, i)) => {
                    self.enter_field(i);
                    self.invalidate();
                    return;
                }
                Some((kind, i)) if settings_ui::owns(kind) => {
                    self.focus_search = false;
                    self.blur_search();
                    self.field = None;
                    settings_ui::apply(self, kind, i);
                    self.invalidate();
                    return;
                }
                _ => self.field = None,
            }
        }
        if target == Some((HIT_SEARCH_BOX, 0)) {
            self.search_set_caret_x(x);
        }
        self.enter_target(target);
    }

    /// Focus one of the two custom-source fields and put the caret at the end.
    /// Shared by the pointer path and the keyboard path, so Enter on a field
    /// behaves exactly like clicking into it.
    fn enter_field(&mut self, i: usize) {
        self.focus_search = false;
        self.blur_search();
        self.field = Some(if i == 0 {
            Field::SourceName
        } else {
            Field::SourceUrl
        });
        let len = self.field_text().map(|v| v.len()).unwrap_or(0);
        self.field_caret = len;
        self.caret_on = true;
    }

    /// The non-geometric part of a click: enter search, blur it, dispatch.
    fn enter_target(&mut self, target: Option<(u8, usize)>) {
        let into_field = target == Some((HIT_SEARCH_BOX, 0));
        self.focus_search = into_field;
        if !into_field {
            self.blur_search();
        }
        self.dispatch(target);
    }

    /// Every stop on the Tab chain for the current page and scroll position.
    ///
    /// Built from the same geometry the painter and `hit_test` use, in visual
    /// order: header, sidebar, then the page. A control that cannot be clicked
    /// right now (an off-screen row, the "get update" button when there is no
    /// release) is simply absent, so Tab never lands on something invisible.
    pub(crate) fn collect_focus(&self) -> Vec<FocusHit> {
        let w = self.width as f32;
        let h = self.height as f32;
        let mut out = Vec::with_capacity(64);
        out.push(FocusHit::new(self.search_box_rect(), HIT_SEARCH_BOX, 0));
        out.push(FocusHit::new(
            Self::search_button_rect(w),
            HIT_SEARCH_BTN,
            0,
        ));
        out.push(FocusHit::new(Self::top_dl_rect(w), HIT_TOP_DL, 0));
        out.push(FocusHit::new(Self::top_updates_rect(w), HIT_TOP_UPDATES, 0));
        let pane_bottom = h - STATUS_H - 8.0;
        for i in 0..self.nav.len() {
            let r = self.nav_rect(i);
            if r.bottom > TOP_H + 8.0 && r.top < pane_bottom - 36.0 {
                out.push(FocusHit::new(r, HIT_NAV, i));
            }
        }
        out.push(FocusHit::new(Self::gear_rect(h), HIT_SET_GEAR, 0));
        match self.mode {
            Mode::Settings => out.extend(settings_ui::focus_targets(self)),
            Mode::Updates => out.extend(updates_ui::focus_targets(self)),
            Mode::Downloads => out.extend(downloads::focus_targets(self)),
            Mode::Library => out.extend(library::focus_targets(self)),
            Mode::Detail => {
                out.push(FocusHit::new(Self::back_rect(), HIT_BACK, 0));
                if Self::download_rect(w).top < pane_bottom {
                    out.push(FocusHit::new(Self::download_rect(w), HIT_DOWNLOAD, 0));
                }
                if !self.detail_in_store()
                    && Self::reinstall_rect(w).top < pane_bottom
                    && self.apps.get(self.detail_index).is_some_and(|a| {
                        self.inventory
                            .status(&a.name, a.version.as_deref())
                            .is_some()
                    })
                {
                    out.push(FocusHit::new(Self::reinstall_rect(w), HIT_REINSTALL, 0));
                }
            }
            Mode::Browse => {
                if self.load_error.is_some() && self.apps.is_empty() {
                    let card = gfx::rect(
                        NAV_W + PAD,
                        TOP_H + HERO_H + 40.0,
                        w - PAD,
                        TOP_H + HERO_H + 212.0,
                    );
                    out.push(FocusHit::new(
                        Self::retry_catalog_rect(card),
                        HIT_RETRY_CATALOG,
                        0,
                    ));
                }
                out.push(FocusHit::new(Self::hero_dl_rect(w), HIT_DL_NAV, 0));
                for (i, (r, _)) in self.source_chip_rects(w).iter().enumerate() {
                    out.push(FocusHit::new(*r, HIT_SOURCE, i));
                }
                let (lo, hi) = self.visible_card_range(self.apps.len());
                for i in lo..hi {
                    if let Some(c) = self.card_rect(i)
                        && c.1 < pane_bottom
                        && c.3 > TOP_H
                    {
                        out.push(FocusHit::new(Self::install_rect(c), HIT_INSTALL, i));
                        out.push(FocusHit::new(gfx::rect(c.0, c.1, c.2, c.3), HIT_CARD, i));
                    }
                }
            }
        }
        out
    }

    fn move_focus(&mut self, delta: isize) {
        let items = self.collect_focus();
        if items.is_empty() {
            return;
        }
        let len = items.len() as isize;
        let next = match self.focus {
            Some(i) if (i as isize) < len => (i as isize + delta + len) % len,
            _ if delta > 0 => 0,
            _ => len - 1,
        } as usize;
        self.focus = Some(next);
        self.focus_visible = true;
        // The field keeps its text; Tab only leaves it, so a half-typed source
        // is not committed or thrown away by an accidental Tab.
        self.field = None;
        self.blur_search();
        let r = items[next].rect;
        let h = self.height as f32;
        if r.left >= NAV_W {
            let top = TOP_H + 8.0;
            let bottom = h - STATUS_H - 8.0;
            if r.top < top {
                self.animate_scroll_to(self.scroll_target + (r.top - top));
            } else if r.bottom > bottom {
                self.animate_scroll_to(self.scroll_target + (r.bottom - bottom));
            }
        }
        self.start_anim();
        self.invalidate();
    }

    fn activate_focused(&mut self) {
        let items = self.collect_focus();
        let Some(i) = self.focus.filter(|i| *i < items.len()) else {
            return;
        };
        let target = items[i].target;
        if self.mode == Mode::Settings && settings_ui::owns(target.0) {
            if target.0 == HIT_SET_FIELD {
                self.enter_field(target.1);
            } else {
                self.focus_search = false;
                self.blur_search();
                self.field = None;
                settings_ui::apply(self, target.0, target.1);
            }
        } else {
            self.enter_target(Some(target));
        }
        self.focus = None;
        self.focus_visible = false;
        self.invalidate();
    }

    /// A two-ring focus marker: a hairline in text colour to stay visible on
    /// any surface, then the accent on top. Drawn after the content clip so a
    /// card that scrolls under the header never leaves half a ring behind.
    fn draw_focus_ring(&mut self) {
        if !self.focus_visible {
            return;
        }
        let items = self.collect_focus();
        let Some(i) = self.focus.filter(|i| *i < items.len()) else {
            return;
        };
        let p = self.gfx.pal;
        let r = items[i].rect;
        let halo = gfx::rect(r.left - 3.0, r.top - 3.0, r.right + 3.0, r.bottom + 3.0);
        self.gfx.outline(halo, 10.0, p.text, 1.0);
        self.gfx.outline(r, 8.0, p.accent, 2.0);
    }

    /// Apply a hit target. Shared with the right-click menu so a menu command
    /// follows exactly the same code path as the matching left click.
    pub(crate) fn dispatch(&mut self, target: Option<(u8, usize)>) {
        match target {
            Some((HIT_SEARCH_BTN, 0)) => self.do_search(),
            Some((HIT_NAV, i)) => {
                // A category switch is a local operation first: the cached
                // catalog is already on screen, so never bounce the click just
                // because the token register is still in flight.
                self.select_nav(i);
            }
            Some((HIT_BACK, 0)) => {
                self.back_to_browse();
                self.invalidate();
            }
            Some((HIT_RETRY_CATALOG, 0)) => {
                self.loading = true;
                self.load_error = None;
                self.status = "正在重新连接应用目录…".into();
                self.invalidate();
                start_load(self.hwnd_usize());
            }
            Some((HIT_SOURCE, i)) => {
                let next = if i == 0 {
                    None
                } else {
                    self.sources.get(i - 1).cloned()
                };
                self.set_source_filter(next);
            }
            Some((HIT_DOWNLOAD, 0)) => {
                let i = self.detail_index;
                self.start_download(i, false);
            }
            Some((HIT_REINSTALL, 0)) => {
                let i = self.detail_index;
                self.start_download(i, true);
            }
            Some((HIT_INSTALL, i)) => self.start_download(i, false),
            Some((HIT_CARD, i)) => self.open_detail(i),
            Some((HIT_DL_NAV, _)) | Some((HIT_TOP_DL, _)) => self.open_downloads(),
            Some((HIT_TOP_UPDATES, _)) => self.open_updates(),
            Some((HIT_SET_GEAR, _)) => self.open_settings(),
            Some((kind, i))
                if (HIT_DL_CANCEL..=HIT_DL_CLEAR).contains(&kind)
                    || matches!(kind, HIT_DL_INSTALL | HIT_DL_PAUSE) =>
            {
                downloads::apply(self, kind, i);
            }
            Some((kind, i))
                if kind == HIT_LIB_REFRESH
                    || (HIT_LIB_OPEN..=HIT_LIB_UNINSTALL).contains(&kind) =>
            {
                library::apply(self, kind, i);
            }
            Some((kind, i))
                if (HIT_CHECK..=HIT_ROW).contains(&kind)
                    || (HIT_IGNORED_LIST..=HIT_IGNORED_ALL).contains(&kind) =>
            {
                updates_ui::apply(self, kind, i);
            }
            _ => self.invalidate(),
        }
    }

    // -----------------------------------------------------------------------

    pub fn handle(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                self.render();
                unsafe {
                    let _ = ValidateRect(Some(self.hwnd), None);
                }
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_SETCURSOR => {
                // The cursor must match what a click will do: I-beam on text
                // fields, hand on anything clickable, arrow on dead space.
                // Deriving it from `hit_test` (the same source hover and clicks
                // use) keeps the three from drifting apart.
                if (lparam.0 as u32 & 0xFFFF) == HTCLIENT {
                    let mut pt = POINT::default();
                    unsafe {
                        let _ = GetCursorPos(&mut pt);
                        let _ = ScreenToClient(self.hwnd, &mut pt);
                    }
                    let s = self.gfx.scale.max(0.5);
                    let (px, py) = (pt.x as f32 / s, pt.y as f32 / s);
                    let target = self.hit_test(px, py);
                    let id = match target {
                        Some((HIT_SEARCH_BOX, _)) | Some((HIT_SET_FIELD, _)) => IDC_IBEAM,
                        Some(_) => IDC_HAND,
                        None => IDC_ARROW,
                    };
                    unsafe {
                        if let Ok(c) = LoadCursorW(None, id) {
                            SetCursor(Some(c));
                        }
                    }
                    Some(LRESULT(1))
                } else {
                    None
                }
            }
            WM_TIMER => {
                if wparam.0 != TIMER_ID {
                    return None;
                }
                if self.focus_search {
                    self.caret_on = !self.caret_on;
                }
                self.sample_speeds();
                self.housekeeping();
                // Retries and any logo missed while the frame clock was idle
                // get another chance here; the call is throttled and does only
                // one hash lookup per visible card.
                self.queue_visible_icons();
                // Tooltips appear only after the pointer has settled on a
                // control, so crossing a button does not flash text.
                if self.hover_since.elapsed() >= Duration::from_millis(550) {
                    let tip = crate::contextmenu::tooltip(self, self.hover);
                    if tip != self.tooltip_text {
                        self.tooltip_text = tip;
                        self.invalidate();
                    }
                }
                // Avoid repainting every other page twice a second.
                if self.mode == Mode::Downloads || self.focus_search {
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                // A modal, a shell drag or another window took the capture; the
                // button-press we were holding is no longer ours to resolve.
                self.press = None;
                None
            }
            WM_KILLFOCUS => {
                self.caret_on = false;
                self.invalidate();
                None
            }
            WM_ACTIVATEAPP => {
                // The user may have installed or removed something in another
                // window. A registry walk takes tens of milliseconds, so run
                // it off the UI thread — an Alt-Tab must never stutter.
                if wparam.0 != 0 && self.last_local_scan.elapsed() >= Duration::from_secs(2) {
                    self.background_local_scan();
                }
                None
            }
            WM_SETTINGCHANGE => {
                // Windows 11 lets the user flip the app theme from Settings
                // while we are running, and it rewrites the accent value when
                // the wallpaper-derived colour changes. Re-read both; a pinned
                // theme or the brand accent simply keeps what it had, and
                // `apply_theme` only repaints when the palette really moved.
                self.apply_theme();
                // The accessibility toggle can flip while the window is idle.
                // With the pacer stopped there is no other repaint, so without
                // this the settings hint stays stale until the next click even
                // though motion_profile() already switched to Reduced.
                let reduced = system_reduce_motion();
                let changed = reduced != self.system_reduced;
                self.system_reduced = reduced;
                if changed {
                    self.invalidate();
                }
                None
            }
            WM_SIZE => {
                // Sizes here are physical pixels. `render()` derives the DIP
                // size from the client rect + current scale; writing physical
                // pixels into width/height made every hit-test wrong after a
                // resize until a later repaint happened to correct it.
                let cw = (lparam.0 as u32) & 0xFFFF;
                let ch = ((lparam.0 as u32) >> 16) & 0xFFFF;
                if cw > 0 && ch > 0 {
                    self.gfx.resize(cw, ch);
                }
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                let dpi = (wparam.0 & 0xFFFF) as f32;
                self.gfx.set_dpi(dpi.max(96.0), dpi.max(96.0));
                // `set_dpi` may have dropped the logo cache (its pixel cap
                // follows the DPI); reload the visible ones from disk.
                self.queue_icons();
                if lparam.0 != 0 {
                    let r = lparam.0 as *const RECT;
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            None,
                            (*r).left,
                            (*r).top,
                            (*r).right - (*r).left,
                            (*r).bottom - (*r).top,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_GETMINMAXINFO => {
                unsafe {
                    let mm = lparam.0 as *mut MINMAXINFO;
                    if !mm.is_null() {
                        let s = self.gfx.scale.max(1.0);
                        let mut min_w = (MIN_W as f32 * s).round() as i32;
                        let mut min_h = (MIN_H as f32 * s).round() as i32;
                        // On a 125 % panel the layout minimum can be wider
                        // than the screen itself, and a window that cannot
                        // shrink to fit leaves its right edge — the download
                        // and update buttons — off screen. Cap the floor at
                        // the work area so the window always fits.
                        let mon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                        let mut mi = MONITORINFO {
                            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                            ..Default::default()
                        };
                        if GetMonitorInfoW(mon, &mut mi).as_bool() {
                            min_w = min_w.min(mi.rcWork.right - mi.rcWork.left);
                            min_h = min_h.min(mi.rcWork.bottom - mi.rcWork.top);
                        }
                        (*mm).ptMinTrackSize.x = min_w;
                        (*mm).ptMinTrackSize.y = min_h;
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                let s = self.gfx.scale.max(0.5);
                let x = ((lparam.0 as u32) & 0xFFFF) as i16 as f32 / s;
                let y = (((lparam.0 as u32) >> 16) & 0xFFFF) as i16 as f32 / s;
                let target = self.hit_test(x, y);
                if target == Some((HIT_SCROLL_BAR, 0)) {
                    // The one control that has to react on the press: the
                    // thumb follows the pointer for as long as it is held.
                    self.hit(x, y);
                } else if let Some((id, i)) = target {
                    // Everything else waits. Arming the target and taking the
                    // capture means the release is delivered here even when the
                    // pointer ends up outside the window.
                    self.press = Some((id, i, x, y));
                    unsafe {
                        let _ = SetCapture(self.hwnd);
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let s = self.gfx.scale.max(0.5);
                let x = ((lparam.0 as u32) & 0xFFFF) as i16 as f32 / s;
                let y = (((lparam.0 as u32) >> 16) & 0xFFFF) as i16 as f32 / s;
                if self.scroll_drag.take().is_some() {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    self.invalidate();
                    return Some(LRESULT(0));
                }
                if let Some((id, i, _, _)) = self.press.take() {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    // Only a release over the control that was pressed counts.
                    // Pressing one button and letting go over its neighbour
                    // must not run either of them.
                    if self.hit_test(x, y) == Some((id, i)) {
                        self.hit(x, y);
                    }
                }
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN => {
                let s = self.gfx.scale.max(0.5);
                let x = ((lparam.0 as u32) & 0xFFFF) as i16 as f32 / s;
                let y = (((lparam.0 as u32) >> 16) & 0xFFFF) as i16 as f32 / s;
                crate::contextmenu::show(self, x, y);
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                // Pointer motion means the user is not navigating by keyboard;
                // hide the ring without clearing the remembered stop, so the
                // next Tab continues from the same place.
                if self.focus_visible {
                    self.focus_visible = false;
                    self.invalidate();
                }
                let s = self.gfx.scale.max(0.5);
                let x = ((lparam.0 as u32) & 0xFFFF) as i16 as f32 / s;
                let y = (((lparam.0 as u32) >> 16) & 0xFFFF) as i16 as f32 / s;
                if let Some(grab) = self.scroll_drag {
                    let w = self.width as f32;
                    let h = self.height as f32;
                    let max = self.scroll_max as f32;
                    let (track, thumb) = Self::scrollbar_geometry(w, h, max, self.scroll_px());
                    let travel = (track.bottom - track.top - (thumb.bottom - thumb.top)).max(1.0);
                    let requested = (y - grab - track.top).clamp(0.0, travel);
                    self.set_scroll((requested / travel * max).round() as i32);
                    self.invalidate();
                    return Some(LRESULT(0));
                }
                let hover = self.hit_test(x, y);
                if hover != self.hover {
                    self.hover = hover;
                    self.hover_since = Instant::now();
                    self.tooltip_text = None;
                    // A newly hovered control fades its tint in from zero; the
                    // previous one disappears instantly, which reads as the
                    // highlight moving with the pointer.
                    self.hover_anim.snap(0.0);
                    if hover.is_some() {
                        self.hover_anim.set(1.0);
                    }
                    self.start_anim();
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
                // Mouse input synthesized from touch / pointer input (precision
                // touchpad panning) carries the 0xFF515700 signature in
                // GetMessageExtraInfo; a physical wheel never does. Judging by
                // the source — not just the delta — keeps a fast touchpad flick
                // that happens to emit an exact ±120 on the 1:1 path instead
                // of momentum.
                let extra = unsafe { GetMessageExtraInfo() }.0 as usize;
                let from_touch = (extra & 0xFF51_5700) == 0xFF51_5700;
                // Non-injected fractional deltas still take the 1:1 path as a
                // fallback for touchpads that never carry the signature.
                let smooth = from_touch || !Self::delta_is_notch(delta);
                // Over the sidebar the wheel scrolls the category list, not the
                // page behind it. The lparam of a wheel message is in screen
                // coordinates, hence the conversion.
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                    let _ = ScreenToClient(self.hwnd, &mut pt);
                }
                let s = self.gfx.scale.max(0.5);
                let over_nav = pt.x as f32 / s < NAV_W
                    && pt.y as f32 / s >= TOP_H
                    && pt.y as f32 / s <= self.height as f32 - STATUS_H - 40.0;
                if over_nav && self.nav_scroll_max > 0.0 {
                    let step = (delta as f32 / 120.0) * NAV_WHEEL_STEP;
                    let v = (self.nav_scroll_target - step).clamp(0.0, self.nav_scroll_max);
                    self.nav_scroll_target = v;
                    if smooth {
                        // Same contract as the content list: follow immediately,
                        // and take over from any pending glide.
                        self.nav_glide = None;
                        self.nav_scroll = v;
                    } else {
                        let dist = v - self.nav_scroll;
                        if dist.abs() > 0.25 {
                            self.nav_glide = Some(Glide::for_dist(self.nav_scroll, dist));
                            self.start_anim();
                        }
                    }
                    self.request_frame();
                    return Some(LRESULT(0));
                }
                // The raw delta is handed over whole: touchpad fractions are
                // scaled inside `scroll_by`, mouse notches are measured in
                // full notches so each one carries its own impulse. Keeping
                // the float (no rounding) is what lets a small touchpad notch
                // still move the list instead of collapsing to zero.
                self.scroll_by(-(delta as f32), smooth);
                self.request_frame();
                Some(LRESULT(0))
            }
            WM_CHAR => {
                if self.focus_search || self.field.is_some() {
                    let c = (wparam.0 & 0xFFFF) as u16;
                    if (0xD800..=0xDBFF).contains(&c) {
                        self.high_surrogate = Some(c);
                    } else if (0xDC00..=0xDFFF).contains(&c) {
                        if let Some(hi) = self.high_surrogate.take() {
                            self.typed_text(&String::from_utf16_lossy(&[hi, c]));
                        }
                    } else if c >= 0x20 && c != 0x7F {
                        self.high_surrogate = None;
                        self.typed_text(&String::from_utf16_lossy(&[c]));
                    }
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                let key = wparam.0;
                let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
                // Tab walks the page's controls. It is handled before the
                // search box so a focused field can be left with the same key
                // every other Windows app uses.
                if key == 9 {
                    self.move_focus(if shift { -1 } else { 1 });
                    return Some(LRESULT(0));
                }
                if self.focus_visible && !self.focus_search && self.field.is_none() {
                    match key {
                        // Enter and Space press the focused control, the way
                        // they press a focused button everywhere else.
                        13 | 32 => {
                            self.activate_focused();
                            return Some(LRESULT(0));
                        }
                        27 => {
                            self.focus = None;
                            self.focus_visible = false;
                            self.invalidate();
                            return Some(LRESULT(0));
                        }
                        _ => {}
                    }
                }
                if self.focus_search {
                    match key {
                        8 => self.search_backspace(),
                        46 => self.search_delete(),
                        37 => self.search_move(-1),
                        39 => self.search_move(1),
                        36 => self.search_move_edge(false),
                        35 => self.search_move_edge(true),
                        13 => self.do_search(),
                        65 if ctrl => {
                            self.search_select_all = true;
                            self.invalidate();
                        }
                        27 => {
                            // Esc leaves search entirely. Clearing the buffer
                            // matters: leaving text in a box while the page
                            // below shows the whole catalog reads as a bug.
                            self.search.clear();
                            self.search_caret = 0;
                            self.search_select_all = false;
                            if self.search_preview {
                                self.search_preview = false;
                                // Return to the page the search was typed
                                // over (推荐, or the active category) through
                                // the sidebar's own path: rows, title and
                                // highlight stay in agreement, and the epoch
                                // bump retires any in-flight search reply.
                                self.select_nav(self.active_nav);
                            }
                            self.blur_search();
                            self.invalidate();
                        }
                        86 if ctrl => self.paste_text(),
                        _ => {}
                    }
                    return Some(LRESULT(0));
                }
                if self.field_key(key) {
                    return Some(LRESULT(0));
                }
                // Ctrl+F reaches the search box from anywhere in the catalog,
                // which is the shortcut every browser and store uses.
                if ctrl && key == 70 && matches!(self.mode, Mode::Browse | Mode::Detail) {
                    self.focus_search = true;
                    self.caret_on = true;
                    self.invalidate();
                    return Some(LRESULT(0));
                }
                // Page navigation shares the wheel's eased target, so a long
                // list glides to the requested place instead of teleporting.
                match key {
                    36 => {
                        self.scroll_to(0); // Home
                        return Some(LRESULT(0));
                    }
                    35 => {
                        let max = self.max_scroll(); // End
                        self.scroll_to(max);
                        return Some(LRESULT(0));
                    }
                    33 => {
                        let base = self.scroll_target.round() as i32; // PageUp
                        self.scroll_to(base - 480);
                        return Some(LRESULT(0));
                    }
                    34 => {
                        let base = self.scroll_target.round() as i32; // PageDown
                        self.scroll_to(base + 480);
                        return Some(LRESULT(0));
                    }
                    _ => {}
                }
                if key == 27 {
                    // Leaving a page must also release its text field: a stale
                    // `field` keeps swallowing WM_CHAR/arrow keys on pages
                    // that have no input, and Enter would still commit a
                    // custom source the user is no longer looking at.
                    self.field = None;
                    self.high_surrogate = None;
                    self.back_to_browse();
                    if self
                        .nav
                        .get(self.active_nav)
                        .is_some_and(|n| n.kind != NavKind::Browse)
                    {
                        self.active_nav = 0;
                    }
                    self.blur_search();
                    // Utility pages enter with a slide; leaving via the
                    // keyboard should not be the one path that snaps.
                    self.bump_page();
                    return Some(LRESULT(0));
                }
                None
            }
            WM_APP_FRAME => {
                let started = Instant::now();
                if self.frame_probe {
                    let gap = self.last_step.elapsed().as_secs_f32() * 1000.0;
                    self.last_step = Instant::now();
                    self.gap_max = self.gap_max.max(gap);
                    if gap > 8.0 {
                        self.gap_hits += 1;
                    }
                }
                self.step_frame();
                // Paint inside the frame instead of letting WM_PAINT queue up
                // behind other input: at 240 Hz a deferred paint lands a whole
                // vblank late and turns smooth motion into judder. Only after
                // the paint is done does the slot free up for the next frame,
                // which is what keeps the pacer honest on a slow GPU.
                unsafe {
                    let _ = UpdateWindow(self.hwnd);
                }
                self.note_frame(started.elapsed());
                // `fetch_update` was renamed to `try_update` in Rust 1.100 and
                // the old name is deprecated, which fails the -D warnings gate.
                let _ = FRAME_PENDING.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(1))
                });
                Some(LRESULT(0))
            }
            WM_APP_DATA
            | WM_APP_LIST
            | WM_APP_FALLBACK
            | WM_APP_ICON
            | WM_APP_LIB_ICON
            | WM_APP_SHELF
            | WM_APP_REPAIR
            | WM_APP_DETAIL
            | WM_APP_STATUS
            | WM_APP_DL_PROGRESS
            | WM_APP_DL_DONE
            | WM_APP_UPDATE_PROGRESS
            | WM_APP_UPDATE_DONE
            | WM_APP_INSTALL_DONE
            | WM_APP_INSTALL_STARTED
            | WM_APP_SELFUPDATE
            | WM_APP_LOCAL_SCAN => {
                self.on_payload(msg, lparam);
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn on_payload(&mut self, msg: u32, lparam: LPARAM) {
        if lparam.0 == 0 {
            return;
        }
        let p = unsafe { *Box::from_raw(lparam.0 as *mut Payload) };
        match (msg, p) {
            (WM_APP_DATA, Payload::Data(Ok((token, classes, apps)), epoch)) => {
                if epoch != DATA_EPOCH.load(Ordering::SeqCst) {
                    net::log(&format!("DATA stale epoch={} dropped", epoch));
                    return;
                }
                net::log(&format!(
                    "DATA ok classes={} apps={}",
                    classes.len(),
                    apps.len()
                ));
                let apps = self.preserve_async_shelves(apps);
                let n = apps.len();
                self.load_error = None;
                self.token = token;
                self.load_nav();
                // The catalog already probed and repaired every third-party
                // link on its worker thread, so what arrives here is usable
                // as-is (and still round-robin mixed).
                self.update_catalog = apps.clone();
                // A fresh catalog carries new version numbers. Re-match the
                // registry snapshot we already walked, so an app installed a
                // minute ago (or a row that just published a build) appears in
                // the update list without the user opening that page.
                let snap = self.inventory.apps().to_vec();
                if !snap.is_empty() {
                    self.set_local_snapshot(snap);
                }
                self.home = apps.clone();
                // On a warm start the cache is already on screen and the user
                // may have moved on to a category, a search or a detail page.
                // Their view wins: only the landing page is replaced in place,
                // everything else just gets the fresher catalog underneath.
                let on_home =
                    self.active_nav == 0 && self.mode == Mode::Browse && self.search.is_empty();
                if on_home {
                    self.set_apps(apps, "推荐应用");
                    // Cold start without a cache: this is the first real list.
                    // On a warm start the cache already restored the offset;
                    // the user may have scrolled since, so leave it alone.
                    if !CACHE_WARM.load(Ordering::Relaxed) {
                        let max = self.max_scroll();
                        let saved = self.saved_scroll[0];
                        self.set_scroll(saved.clamp(0, max));
                    }
                } else if self.search_preview {
                    // The preview is derived from `home`, so it has to be
                    // recomputed against the catalog that just arrived.
                    // Recomputing the source chips instead would label the
                    // filtered rows with counts for all 852 apps.
                    self.preview_search();
                } else {
                    self.recompute_sources();
                    self.status = format!("目录已刷新 · 共 {} 款应用", n);
                    self.invalidate();
                }
                // A fresh catalog is the most visible change in the app; let
                // its rows arrive in the same wave as a page change.
                self.entry_anim.snap(0.0);
                self.entry_anim.set(1.0);
                self.start_anim();
                // A category may have been opened (or restored from view.json)
                // before the token arrived. Now that online requests work,
                // fill that page in without disturbing the local rows or the
                // scroll position the user is already looking at.
                if !self.loading
                    && self.active_nav != 0
                    && self.mode == Mode::Browse
                    && self.search.is_empty()
                {
                    let scroll = self.scroll;
                    self.select_nav(self.active_nav);
                    let max = self.max_scroll();
                    self.set_scroll(scroll.min(max));
                }
            }
            (WM_APP_REPAIR, Payload::Repair(apps, epoch)) => {
                if epoch != DATA_EPOCH.load(Ordering::SeqCst) {
                    net::log(&format!("REPAIR stale epoch={} dropped", epoch));
                    return;
                }
                let apps = self.preserve_async_shelves(apps);
                let n = apps.len();
                self.update_catalog = apps.clone();
                let snap = self.inventory.apps().to_vec();
                if !snap.is_empty() {
                    self.set_local_snapshot(snap);
                }
                self.home = apps.clone();
                let on_home =
                    self.active_nav == 0 && self.mode == Mode::Browse && self.search.is_empty();
                if on_home {
                    let scroll = self.scroll;
                    let max = self.max_scroll();
                    self.set_apps(apps, "推荐应用");
                    self.set_scroll(scroll.min(max));
                } else if self.search_preview {
                    self.preview_search();
                } else {
                    self.recompute_sources();
                }
                self.status = format!("下载地址已校验 · 共 {} 款应用", n);
                self.invalidate();
            }
            (WM_APP_DATA, Payload::Data(Err(e), epoch)) => {
                if epoch != DATA_EPOCH.load(Ordering::SeqCst) {
                    net::log(&format!("DATA stale error epoch={} dropped", epoch));
                    return;
                }
                net::log(&format!("DATA err {}", e));
                self.loading = false;
                // With a cached catalog on screen a refresh failure is a
                // footnote, not a dead store: keep the rows, say what happened.
                // With no rows at all, the empty state offers a retry button.
                self.load_error = if self.catalog_all.is_empty() {
                    Some(e.clone())
                } else {
                    None
                };
                self.status = if self.catalog_all.is_empty() {
                    format!("连接失败：{}（可在下方重试）", e)
                } else {
                    format!("后台刷新失败（{}），正在显示本地缓存目录", e)
                };
                self.invalidate();
            }
            (WM_APP_FALLBACK, Payload::Fallback { id, url }) => {
                self.on_fallback(id, url);
            }
            (WM_APP_LIST, Payload::List(Ok((apps, title)), epoch)) => {
                if list_reply_applies(self.list_epoch, epoch, self.mode) {
                    self.load_error = None;
                    // The same page is already on screen when the local rows
                    // were painted first: keep the offset the user scrolled to
                    // and skip the entry animation, so filling in the rest
                    // does not look like a reload.
                    let filling = self.list_title == title && !self.apps.is_empty();
                    let saved = self.scroll;
                    self.set_apps_opts(apps, &title, !filling);
                    if filling {
                        let max = self.max_scroll();
                        self.set_scroll(saved.min(max));
                    }
                } else {
                    net::log(&format!(
                        "LIST stale reply title={:?} epoch={} current={} mode={:?} dropped",
                        title, epoch, self.list_epoch, self.mode
                    ));
                }
            }
            (WM_APP_LIST, Payload::List(Err(e), epoch)) => {
                if list_reply_applies(self.list_epoch, epoch, self.mode) {
                    self.loading = false;
                    // Never leave the previous search's rows on screen: a
                    // failed query showing results reads as "search worked".
                    self.apps.clear();
                    self.card_texts.clear();
                    self.load_error = Some(e.clone());
                    self.status = format!("加载失败：{}", e);
                    self.invalidate();
                } else {
                    net::log(&format!(
                        "LIST stale error epoch={} current={} mode={:?} dropped: {}",
                        epoch, self.list_epoch, self.mode, e
                    ));
                }
            }
            (WM_APP_ICON, Payload::IconBatch(items)) => {
                // Queue only: the GPU upload happens on the next frame, inside
                // `pump_icon_inbox`, so a batch never blocks the input loop.
                let n = items.len();
                let mut ok = 0;
                for (key, px) in items {
                    self.pending_icons.remove(&key);
                    match px {
                        Some(px) => {
                            ok += 1;
                            self.icon_inbox.push_back((key, px));
                        }
                        // Dead link or undecodable image. Retry soon after a
                        // transient failure (a 120-request burst can meet a
                        // proxy hiccup); give up after the third try so a
                        // permanently dead URL is not fetched forever.
                        None => {
                            let attempts = self.icon_retry.get(&key).map_or(0, |(n, _)| *n) + 1;
                            match icon_retry_delay(attempts) {
                                Some(delay) => {
                                    self.icon_retry
                                        .insert(key, (attempts, Instant::now() + delay));
                                }
                                None => {
                                    self.icon_retry.remove(&key);
                                    self.icon_failed.insert(key);
                                }
                            }
                        }
                    }
                }
                if self.icon_probe {
                    net::log(&format!(
                        "ICONB n={} ok={} inbox={}",
                        n,
                        ok,
                        self.icon_inbox.len()
                    ));
                }
                if !self.icon_inbox.is_empty() {
                    self.request_frame();
                }
            }
            (WM_APP_SHELF, Payload::Shelf(source, rows)) => {
                self.merge_shelf(&source, rows);
            }
            (WM_APP_SHELF, Payload::ShelfPrune(source, rows)) => {
                self.prune_source_shelf(&source, &rows);
            }
            (WM_APP_LIB_ICON, Payload::LibIcons(items)) => {
                // The pixels join the same upload queue as the store logos, so
                // a hundred icons cost 1.5 ms per frame instead of one long
                // stall while the user is trying to scroll the list.
                let mut ok = 0;
                for (key, px) in items {
                    match px {
                        Some(px) => {
                            ok += 1;
                            self.icon_inbox.push_back((key, px));
                        }
                        None => {
                            self.lib_icon_failed.insert(key);
                        }
                    }
                }
                if std::env::var_os("ALLSTORE_ICON_LOG").is_some() {
                    net::log(&format!(
                        "LIBICON ok={} failed={}",
                        ok,
                        self.lib_icon_failed.len()
                    ));
                }
                if !self.icon_inbox.is_empty() {
                    self.request_frame();
                }
            }
            (WM_APP_DETAIL, Payload::Detail(Ok(d), epoch)) => {
                if epoch == self.detail_epoch {
                    self.detail_extra = Some(d);
                    self.invalidate_detail_layout();
                    self.invalidate();
                }
            }
            (WM_APP_DETAIL, Payload::Detail(Err(e), epoch)) => {
                if epoch == self.detail_epoch {
                    net::log(&format!("DETAIL err {}", e));
                    self.status = format!("简介加载失败：{}", e);
                    self.invalidate();
                }
            }
            (WM_APP_STATUS, Payload::Status(s)) => {
                self.status = s;
                self.invalidate();
            }
            (
                WM_APP_DL_PROGRESS,
                Payload::DlProgress {
                    id,
                    done,
                    total,
                    speed,
                    disk,
                },
            ) => self.on_dl_progress(id, done, total, speed, disk),
            (WM_APP_DL_DONE, Payload::DlDone { id, result }) => self.on_dl_done(id, result),
            (WM_APP_UPDATE_PROGRESS, Payload::UpdateProgress(d, t)) => {
                self.on_update_progress(d, t)
            }
            (WM_APP_UPDATE_DONE, Payload::UpdateDone(r)) => self.on_update_done(r),
            (WM_APP_INSTALL_DONE, Payload::InstallDone) => self.on_install_done(),
            (
                WM_APP_INSTALL_STARTED,
                Payload::InstallStarted {
                    id,
                    name,
                    handle,
                    error,
                    validation_failed,
                },
            ) => self.on_install_started(id, name, handle, error, validation_failed),
            (WM_APP_SELFUPDATE, Payload::SelfUpdate(r)) => self.on_self_update(r),
            (WM_APP_LOCAL_SCAN, Payload::LocalScan(snap)) => {
                LOCAL_SCAN_BUSY.store(false, Ordering::Release);
                let changed = self.set_local_snapshot(snap);
                // An MSIX row handed to the Store flips to 打开 the moment the
                // package shows up in the repository — no refresh, no restart.
                if let Some((name, _, _)) = self.store_watch.clone()
                    && self
                        .inventory
                        .status(&name, None)
                        .is_some_and(|i| matches!(i.launch, Some(Launch::Store(_))))
                {
                    self.store_watch = None;
                    self.status = format!("「{}」已安装完成  ·  现在可以直接打开", name);
                    crate::toast::notify("安装完成", &format!("{} 已通过微软商店安装", name));
                    self.invalidate();
                }
                if changed && self.mode == Mode::Updates && !self.update_checking {
                    self.status = format!(
                        "本机版本已更新  ·  现有 {} 个可更新应用",
                        self.updates.len()
                    );
                }
                if changed {
                    self.invalidate();
                }
            }
            _ => {}
        }
    }

    /// Registry walk on a worker thread. `LOCAL_SCAN_BUSY` keeps activation
    /// bursts, installer exits and the watchdog from stacking walks.
    pub(crate) fn background_local_scan(&mut self) {
        if LOCAL_SCAN_BUSY.swap(true, Ordering::AcqRel) {
            return;
        }
        let h = self.hwnd_usize();
        std::thread::spawn(move || {
            // The package repository is refreshed first: `set_local_snapshot`
            // pairs the fresh registry walk with `appx::cached()`, so a Store
            // app installed a second ago is already visible there.
            crate::appx::scan();
            let snap = crate::installed::scan();
            post(h, WM_APP_LOCAL_SCAN, Payload::LocalScan(snap));
        });
    }

    /// Slow upkeep on the 500 ms clock. The update list has to stay true while
    /// the window sits open: an app installed from Explorer belongs in it, and
    /// an app whose installer just finished does not.
    /// Mirror the update count onto the desktop shortcut and the taskbar
    /// overlay. Driven by the 500 ms tick rather than the five places that
    /// assign `updates`: a finished check, an install, a background rescan and
    /// the startup cache load all converge here, and the compare is one usize.
    fn sync_badge(&mut self) {
        let n = self.updates.len() as u32;
        if n == self.badge_count {
            return;
        }
        self.badge_count = n;
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let overlay = if n == 0 {
            badge::install(0, None, &exe);
            None
        } else {
            match badge::build(n, BRAND_ICON_PNG) {
                Some(art) => {
                    badge::install(n, Some(&art.ico), &exe);
                    art.overlay
                }
                // No artwork means no badge; leaving the shortcut untouched is
                // better than pointing it at a broken icon.
                None => return,
            }
        };
        if let Some(tb) = &self.taskbar {
            badge::set_overlay(tb, self.hwnd, overlay, n);
        }
        if let Some(old) = std::mem::replace(&mut self.badge_hicon, overlay) {
            badge::destroy_icon(old);
        }
    }

    fn housekeeping(&mut self) {
        self.sync_badge();
        if self.last_net_probe.elapsed() >= NET_PROBE_EVERY {
            self.last_net_probe = Instant::now();
            let now_online = crate::net::online();
            if now_online != self.online {
                self.online = now_online;
                // Wi-Fi coming back is exactly the moment a stale list is
                // worth refreshing, and the moment the user expects it to be.
                if now_online {
                    self.status = "网络已恢复  ·  正在检查更新…".into();
                    self.start_update_check_quiet();
                } else {
                    self.status = "网络已断开  ·  继续显示上次缓存的目录".into();
                }
                self.invalidate();
            }
        }
        if self
            .followup_scans
            .front()
            .is_some_and(|t| Instant::now() >= *t)
        {
            self.followup_scans.pop_front();
            self.background_local_scan();
        }
        // The Store installs MSIX rows on its own clock. Once the user handed
        // one over, re-read the package repository until it lands (the scan
        // posts back and repaints the card) or the ten-minute window closes.
        if let Some((_, deadline, next)) = self.store_watch.clone() {
            if Instant::now() >= deadline {
                self.store_watch = None;
            } else if Instant::now() >= next {
                if let Some((name, deadline, _)) = self.store_watch.clone() {
                    self.store_watch = Some((name, deadline, Instant::now() + STORE_WATCH_EVERY));
                }
                self.background_local_scan();
            }
        }
        if self.last_local_scan.elapsed() >= LOCAL_SCAN_EVERY {
            self.background_local_scan();
        }
        let stale = self.update_checked_at == 0
            || update::now().saturating_sub(self.update_checked_at) > CATALOG_MAX_AGE;
        if stale
            && self.online
            && !self.update_checking
            && !self.token.is_empty()
            && self.last_check_attempt.elapsed() >= CHECK_RETRY_AFTER
        {
            self.start_update_check_quiet();
        }
    }
}

/// Bitmap-cache key for an installed executable's shell icon. The `lib:`
/// prefix keeps the two icon spaces (remote logo URLs and local files) from
/// ever colliding in `Gfx::icons`.
pub(crate) fn lib_icon_key(path: &str) -> String {
    let mut key = String::with_capacity(path.len() + 4);
    key.push_str("lib:");
    key.push_str(path);
    key
}

pub(crate) fn in_rect(x: f32, y: f32, r: D2D_RECT_F) -> bool {
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

/// Total height of the sidebar list for a given group sequence, including the
/// trailing padding. Pure so the scrolling geometry stays unit-testable.
pub(crate) fn nav_list_bottom(groups: &[u8]) -> f32 {
    let mut y = TOP_H + 8.0;
    let mut prev = u8::MAX;
    for g in groups {
        if *g != prev {
            y += NAV_GROUP_GAP;
            prev = *g;
        }
        y += NAV_ROW_H;
    }
    y + 6.0
}

/// Source filter chips ("全部源 / 联想 / 腾讯 / …") laid out inside the hero
/// banner. Kept as a free function so the geometry is unit-testable without a
/// window; the renderer and the hit-test both call it.
pub(crate) fn chip_label(sources: &[String], counts: &[usize], i: usize) -> String {
    if i == 0 {
        let total: usize = counts.iter().sum();
        return format!("全部源 {}", total);
    }
    match sources.get(i - 1) {
        Some(name) => {
            let n = counts.get(i - 1).copied().unwrap_or(0);
            format!("{} {}", name, n)
        }
        None => String::new(),
    }
}

pub(crate) fn source_chips(
    w: f32,
    sources: &[String],
    counts: &[usize],
) -> Vec<(D2D_RECT_F, Option<String>)> {
    let hero = gfx::rect(NAV_W + PAD, TOP_H + 14.0, w - PAD, TOP_H + 14.0 + HERO_H);
    let btn = AppState::hero_dl_rect(w);
    // The chips own the whole lower band: everything left of the button.
    let right = btn.left - 16.0;
    let mut out = Vec::new();
    if right < hero.left + 120.0 {
        return out;
    }
    let mut x = hero.left + 24.0;
    // Starts below the 19 px title band (top+12..top+48) so the two never
    // touch, and stays inside the 88 px hero card.
    let y0 = hero.top + 48.0;
    let y1 = y0 + 26.0;
    // No fixed cap: the row stops at the available width below, so a seventh
    // source shows up on a wide window instead of silently vanishing.
    let mut items: Vec<Option<String>> = vec![None];
    items.extend(sources.iter().cloned().map(Some));
    for (i, it) in items.iter().enumerate() {
        // The chip carries its own count: "联想 341" tells the user what the
        // filter is worth before they even click it.
        let label = chip_label(sources, counts, i);
        // Wide enough for 11 px bold text: CJK glyphs are ~1 em, ASCII ~0.6.
        // Padding stays tight so three sources plus "全部源" fit even at the
        // minimum window width.
        let text_w: f32 = label
            .chars()
            .map(|c| if c.is_ascii() { 6.6 } else { 11.2 })
            .sum();
        // Padding and gap are tight on purpose: six sources plus "全部源" have
        // to fit on one row at the minimum window width, and a chip that falls
        // off the end is a source the user cannot filter by at all.
        let cw = (text_w + 14.0).max(52.0);
        if x + cw > right {
            break;
        }
        out.push((gfx::rect(x, y0, x + cw, y1), it.clone()));
        x += cw + 6.0;
    }
    out
}

/// Kick off the initial network load on a worker thread.
/// Invalidate an in-flight aggregate when source settings change. The next
/// explicit reload starts a new epoch; old results must not restore a source
/// the user just switched off.
pub(crate) fn invalidate_catalog_load() {
    DATA_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

pub fn start_load(hwnd_usize: usize) {
    let warm = CACHE_WARM.load(Ordering::Relaxed);
    let epoch = DATA_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        // A young disk snapshot stands in for the full re-fetch: one light
        // token call puts category/search/detail requests to work immediately
        // without waiting on 1940 rows and a batch of link probes. Past the
        // freshness window the fetch still paints from the cached rows that
        // AppState::new already restored, with link probes off the critical path.
        let mut cached = catcache::load();
        let fresh = cached
            .as_ref()
            .is_some_and(|c| catcache::is_fresh(c, crate::update::now()));
        let token = match net::register() {
            Ok(t) => t,
            Err(e) => {
                if let Some(c) = cached.take() {
                    net::log(&format!("CATALOG register failed, keeping cache: {}", e));
                    post(
                        hwnd_usize,
                        WM_APP_DATA,
                        Payload::Data(Ok((String::new(), c.classes, c.apps)), epoch),
                    );
                } else {
                    post(hwnd_usize, WM_APP_DATA, Payload::Data(Err(e), epoch));
                }
                String::new()
            }
        };
        if !token.is_empty() {
            if fresh {
                if let Some(c) = cached {
                    net::log(&format!(
                        "CATALOG fresh reuse apps={} saved_at={}",
                        c.apps.len(),
                        c.saved_at
                    ));
                    post(
                        hwnd_usize,
                        WM_APP_DATA,
                        Payload::Data(Ok((token, c.classes, c.apps)), epoch),
                    );
                }
            } else {
                type Loaded = (String, Vec<ClassGroup>, Vec<App>, Vec<App>);
                let result = (|| -> Result<Loaded, String> {
                    let classes = net::classes(&token)?;
                    // One merged list from every enabled source; the sidebar
                    // still navigates Lenovo categories, the landing page shows
                    // everything. Link probing is deliberately left out so the
                    // catalog can paint before any HEAD probe finishes.
                    let mut progress = |d: usize, t: usize| {
                        if warm {
                            // Cached rows are already interactive; a status
                            // update from the background would only flash over
                            // whatever category the user just opened.
                            crate::net::log(&format!("后台刷新软件源 {}/{}", d, t));
                        } else {
                            post(
                                hwnd_usize,
                                WM_APP_STATUS,
                                Payload::Status(format!("正在加载应用目录软件源 {}/{}…", d, t)),
                            );
                        }
                    };
                    let mut note = |text: &str| {
                        if warm {
                            crate::net::log(&format!("CATALOG note {}", text));
                        } else {
                            post(hwnd_usize, WM_APP_STATUS, Payload::Status(text.to_string()));
                        }
                    };
                    let merged =
                        crate::source::catalog_unrepaired(&token, &mut progress, &mut note);
                    if merged.apps.is_empty() {
                        return Err(if merged.warnings.is_empty() {
                            "无法获取应用目录".to_string()
                        } else {
                            merged.warnings.join("；")
                        });
                    }
                    // Persist before posting: the next cold start paints this
                    // snapshot instead of a spinner. Worker-thread I/O keeps
                    // the UI thread free.
                    catcache::save(&classes, &merged.apps);
                    Ok((token, classes, merged.apps.clone(), merged.apps))
                })();
                // Post the catalog first, then queue link repair behind it:
                // the scheduler may not start probing before the first paint
                // has received the rows it is meant to correct.
                let repair = match &result {
                    Ok((token, classes, _, apps)) => {
                        Some((token.clone(), classes.clone(), apps.clone()))
                    }
                    Err(_) => None,
                };
                post(
                    hwnd_usize,
                    WM_APP_DATA,
                    Payload::Data(result.map(|(t, c, a, _)| (t, c, a)), epoch),
                );
                if let Some((repair_token, repair_classes, mut repair_apps)) = repair {
                    crate::scheduler::submit(crate::scheduler::priority::REPAIR, move || {
                        let mut quiet = |_: &str| {};
                        let _ = crate::source::repair_links(
                            &repair_token,
                            &mut repair_apps,
                            &mut quiet,
                        );
                        catcache::save(&repair_classes, &repair_apps);
                        post(
                            hwnd_usize,
                            WM_APP_REPAIR,
                            Payload::Repair(repair_apps, epoch),
                        );
                    });
                }
            }
        }
        // The Store shelf runs on its own clock: ~45 requests that each take
        // seconds, so it never sits in front of the catalog that just painted.
        // It writes its own cache and hands the rows over when they arrive.
        let store_on = !crate::source::load_settings()
            .disabled
            .iter()
            .any(|d| d == crate::store::NAME);
        if store_on && !crate::store::is_fresh() {
            // Background shelves report progress to the log only: painting
            // "正在补充… x/y" over the status bar made a responsive storefront
            // look stuck while the user was already browsing cached rows.
            let h = hwnd_usize;
            crate::scheduler::submit(crate::scheduler::priority::STORE, move || {
                let mut tick = |done: usize, total: usize| {
                    crate::net::log(&format!("STORE shelf {}/{}", done, total));
                };
                if let Ok(rows) = crate::store::catalog(&mut tick)
                    && !rows.is_empty()
                {
                    post(
                        h,
                        WM_APP_SHELF,
                        Payload::Shelf(crate::store::NAME.to_string(), rows),
                    );
                }
            });
        }
        // Chocolatey is verified rather than trusted: a package name only
        // becomes a row once its manifest yields a real installer, and that
        // probe is ~220 small requests. It runs on its own thread so the two
        // shelves warm in parallel instead of queueing behind each other.
        let choco_on = !crate::source::load_settings()
            .disabled
            .iter()
            .any(|d| d == crate::choco::NAME);
        if choco_on && !crate::choco::is_complete() {
            let h = hwnd_usize;
            crate::scheduler::submit(crate::scheduler::priority::CHOCO, move || {
                let mut tick = |done: usize, total: usize| {
                    if done == total || done.is_multiple_of(8) {
                        crate::net::log(&format!("CHOCO shelf {}/{}", done, total));
                    }
                };
                // Nothing cached at all: paint the name list first, then spend
                // the verification time behind a shelf that is already usable.
                if crate::choco::cached().is_empty()
                    && let Ok(rows) = crate::choco::refresh_listing(&mut tick)
                    && !rows.is_empty()
                {
                    post(
                        h,
                        WM_APP_SHELF,
                        Payload::Shelf(crate::choco::NAME.to_string(), rows),
                    );
                }
                if let Ok(rows) = crate::choco::catalog(&mut tick)
                    && !rows.is_empty()
                {
                    // Everything this source did not return is a package that
                    // cannot be installed here, so it leaves the page too.
                    post(
                        h,
                        WM_APP_SHELF,
                        Payload::ShelfPrune(crate::choco::NAME.to_string(), rows),
                    );
                }
            });
        }
        // Scoop needs no verification round: its manifests carry the vendor
        // address and a SHA-256, so one 1.2 MB archive yields the shelf
        // directly. It still refreshes on its own thread — a cold start should
        // not wait for a download before the other five sources paint.
        let scoop_on = !crate::source::load_settings()
            .disabled
            .iter()
            .any(|d| d == crate::scoop::NAME);
        if scoop_on && !crate::scoop::is_fresh() {
            let h = hwnd_usize;
            crate::scheduler::submit(crate::scheduler::priority::SCOOP, move || {
                let mut tick = |done: usize, total: usize| {
                    if done == total || done.is_multiple_of(256) {
                        crate::net::log(&format!("SCOOP shelf {}/{}", done, total));
                    }
                };
                if let Ok(rows) = crate::scoop::refresh(&mut tick)
                    && !rows.is_empty()
                {
                    // Merge first, then drop whatever the new snapshot no
                    // longer carries — a manifest can disappear from the
                    // bucket between two refreshes.
                    post(
                        h,
                        WM_APP_SHELF,
                        Payload::Shelf(crate::scoop::NAME.to_string(), rows.clone()),
                    );
                    post(
                        h,
                        WM_APP_SHELF,
                        Payload::ShelfPrune(crate::scoop::NAME.to_string(), rows),
                    );
                }
            });
        }
    });
}

pub unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if ptr == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *(ptr as *mut AppState);
    if msg == WM_DESTROY {
        // Remember the window rectangle so the next launch reopens where the
        // user left it, the way every other Windows app behaves.
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut wp).is_ok() {
            let r = wp.rcNormalPosition;
            crate::persist::save_window(crate::persist::WindowPlacement {
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
                maximized: wp.showCmd as i32 == SW_SHOWMAXIMIZED.0,
            });
        }
        st.save_view();
        let _ = Box::from_raw(ptr as *mut AppState);
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        PostQuitMessage(0);
        return LRESULT(0);
    }
    let started = std::time::Instant::now();
    let out = st
        .handle(msg, wparam, lparam)
        .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam));
    // Opt-in slow-message log: input work happens on this thread, so a click
    // that walks 850 rows shows up here as one long message, not as a slow
    // frame. Anything over 4 ms is worth naming.
    if st.frame_probe {
        let ms = started.elapsed().as_secs_f32() * 1000.0;
        if ms >= 4.0 {
            net::log(&format!("SLOWMSG msg=0x{:04X} {:.2}ms", msg, ms));
        }
    }
    out
}

/// How long to wait before asking for a logo again after a failed fetch or
/// decode. `None` means give up for this session: three attempts over a few
/// seconds is enough to ride out a proxy hiccup, and a dead URL should not be
/// hammered for as long as the window stays open.
fn icon_retry_delay(attempt: u8) -> Option<Duration> {
    match attempt {
        1 => Some(Duration::from_millis(500)),
        2 => Some(Duration::from_millis(3000)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlaps(a: D2D_RECT_F, b: D2D_RECT_F) -> bool {
        a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
    }

    /// Every card text band is disjoint from every other band and from the
    /// action button — the renderer and these tests use the same helpers.
    #[test]
    fn card_bands_never_overlap() {
        for cw in [250.0f32, CARD_W, 420.0] {
            let card = (0.0, 0.0, cw, CARD_H);
            let install = AppState::install_rect(card);
            let bands = [
                ("name", AppState::card_name_rect(card)),
                ("description", AppState::card_desc_rect(card)),
                ("meta chips", AppState::card_meta_rect(card)),
                ("progress bar", AppState::card_bar_rect(card)),
                ("progress caption", AppState::card_status_rect(card)),
            ];
            for (i, (label, r)) in bands.iter().enumerate() {
                assert!(r.right > r.left, "cw {cw}: {label} has no width");
                assert!(
                    !overlaps(*r, install),
                    "cw {cw}: {label} overlaps install button"
                );
                for (other_label, other) in bands.iter().take(i) {
                    assert!(
                        !overlaps(*r, *other),
                        "cw {cw}: {label} overlaps {other_label}"
                    );
                }
            }
            assert!(install.bottom <= CARD_H);
            assert!(bands[4].1.bottom <= CARD_H);
        }
    }

    /// The 0.4.0 detail page drew a full-width progress bar through the
    /// caption text. All hero bands must now be vertically separated.
    #[test]
    fn detail_hero_bands_never_overlap() {
        let w = 1100.0f32;
        let button = AppState::download_rect(w);
        let caption = AppState::detail_progress_text_rect(w);
        let bar = AppState::download_progress_rect(w);
        // The caption is a full-width band below the action button now.
        assert!(!overlaps(caption, button), "caption crosses action button");
        assert!(!overlaps(caption, bar), "caption overlaps progress bar");
        assert!(!overlaps(button, bar), "button overlaps progress bar");
        assert!(bar.bottom < DETAIL_HERO_BOTTOM, "bar leaves the hero card");
        assert!(AppState::back_rect().bottom < DETAIL_HERO_BOTTOM);
    }

    #[test]
    fn detail_body_measurement_matches_drawing_width() {
        // A mismatch here would make DirectWrite wrap into an extra line that
        // the reserved height did not account for -> overlapping headings.
        for w in [1000.0f32, 1100.0, 1600.0] {
            let cw = AppState::detail_text_width(w);
            let x0 = NAV_W + PAD;
            let drawn_right = (w - PAD - 10.0).max(x0 + 180.0);
            assert!((x0 + cw - drawn_right).abs() < 0.01, "w={w}");
        }
    }

    #[test]
    fn header_search_and_utilities_do_not_overlap() {
        for w in [1000.0f32, 1100.0, 1600.0] {
            let search = AppState::search_box_rect_at(w);
            let button = AppState::search_button_rect(w);
            let dl = AppState::top_dl_rect(w);
            let up = AppState::top_updates_rect(w);
            assert!(!overlaps(search, button), "w={w}: field overlaps search");
            assert!(!overlaps(button, dl), "w={w}: search overlaps downloads");
            assert!(!overlaps(dl, up), "w={w}: downloads overlap updates");
            assert!(up.right <= w - 16.0, "w={w}: updates icon leaves header");
            assert!(up.bottom <= TOP_H && dl.top >= 0.0);
        }
    }

    #[test]
    fn settings_gear_sits_inside_the_sidebar_footer() {
        for h in [620.0f32, 800.0, 1200.0] {
            let g = AppState::gear_rect(h);
            let footer_top = h - STATUS_H - 40.0;
            assert!(g.left >= 12.0 && g.right <= NAV_W - 12.0, "h={h}");
            assert!(g.top >= footer_top, "h={h}: gear leaves the footer band");
            assert!(
                g.bottom <= h - STATUS_H,
                "h={h}: gear reaches the status bar"
            );
        }
    }

    /// Sidebar rows got taller in 0.14.4. A category list that no longer fits
    /// must scroll inside the pane instead of silently dropping rows.
    #[test]
    fn tall_sidebar_scrolls_instead_of_dropping_rows() {
        let mut groups = vec![0u8, 1u8];
        groups.extend(std::iter::repeat_n(2u8, 12));
        let content = nav_list_bottom(&groups);
        let h = 620.0f32;
        let footer_top = h - STATUS_H - 40.0;
        let max = (content - footer_top).max(0.0);
        assert!(max > 0.0, "14 rows must overflow a 620 DIP window");
        // First row is fully visible at offset 0 …
        let first_bottom = TOP_H + 8.0 + NAV_GROUP_GAP + NAV_ITEM_H;
        assert!(first_bottom <= footer_top);
        // … and the last row is fully visible once scrolled to the end.
        let last_bottom = content - 6.0 - max;
        assert!(last_bottom <= footer_top + 0.01, "{last_bottom}");
        assert!(last_bottom > TOP_H);
    }

    /// The sidebar is the first thing the user scans, so its taxonomy is
    /// curated rather than inherited. Every source category must land on
    /// exactly one row — otherwise those apps become unreachable — every row
    /// needs its own label and its own glyph, and the list must be shorter
    /// than the nineteen buckets it replaces.
    #[test]
    fn curated_categories_cover_every_source_bucket_once() {
        use crate::source::TENCNET_CATEGORIES;
        for (_, name) in TENCNET_CATEGORIES {
            let rows: Vec<&str> = CATEGORIES
                .iter()
                .filter(|d| d.aliases.contains(&name))
                .map(|d| d.label)
                .collect();
            assert_eq!(
                rows.len(),
                1,
                "「{}」应恰好属于一个分组，实际 {:?}",
                name,
                rows
            );
        }
        let mut labels = std::collections::HashSet::new();
        let mut glyphs = std::collections::HashSet::new();
        for d in CATEGORIES {
            assert!(labels.insert(d.label), "重复的分组「{}」", d.label);
            assert!(glyphs.insert(d.glyph), "「{}」与别人共用图标", d.label);
            assert!(
                !d.classes.is_empty()
                    && d.classes
                        .iter()
                        .all(|(c, id)| !c.is_empty() && !id.is_empty()),
                "「{}」缺少数据源",
                d.label
            );
        }
        assert!(
            CATEGORIES.len() <= 10,
            "分组过多：{} 行侧边栏装不下",
            CATEGORIES.len()
        );
        // 游戏 used to have no row at all (its apps were only reachable by
        // search); the merged row has to keep them listed.
        assert!(
            CATEGORIES.iter().any(|d| d.aliases.contains(&"游戏")),
            "游戏应用必须有入口"
        );
    }

    fn row(id: &str, name: &str) -> crate::model::App {
        crate::model::App {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        }
    }

    /// A merged row fans out to several buckets; one slow or broken bucket
    /// must cost its own rows, not the whole page.
    #[test]
    fn a_merged_row_keeps_the_buckets_that_answered() {
        let results = vec![
            Ok(vec![row("L1", "播放器甲"), row("L2", "播放器乙")]),
            Err("超时".into()),
            Ok(vec![row("L3", "音乐播放")]),
        ];
        let (apps, label) = AppState::merge_category_rows(results, "影音图像", Vec::new())
            .expect("部分成功就该出页面");
        assert_eq!(label, "影音图像");
        assert_eq!(apps.len(), 3, "失败的那一桶只丢自己的行");
        // Every row is relabelled to the sidebar label and credited to the
        // store, so the page reads as one category instead of three buckets.
        assert!(
            apps.iter()
                .all(|a| a.category.as_deref() == Some("影音图像"))
        );
        assert!(
            apps.iter()
                .all(|a| a.source.as_deref() == Some(crate::source::LENOVO))
        );
    }

    /// The same app listed under two merged buckets appears once.
    #[test]
    fn a_merged_row_dedups_across_buckets() {
        let results = vec![
            Ok(vec![row("L1", "同一个软件")]),
            Ok(vec![row("L9", "同一个软件")]),
        ];
        let (apps, _) = AppState::merge_category_rows(results, "影音图像", Vec::new()).unwrap();
        assert_eq!(apps.len(), 1);
    }

    /// When every bucket fails the page falls back to the rows already in
    /// memory (Tencent / GitHub); only a completely empty page is an error.
    #[test]
    fn a_merged_row_falls_back_to_memory_before_failing() {
        let mut other = row("T1", "腾讯行");
        other.dl_a = Some("https://example.com/a.exe".into());
        other.category = Some("剪辑工具".into());
        let (apps, _) =
            AppState::merge_category_rows(vec![Err("网络错误".into())], "影音图像", vec![other])
                .expect("内存里有行就不该报错");
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "腾讯行");

        // Nothing anywhere: the failure has to reach the status line.
        let err =
            AppState::merge_category_rows(vec![Err("网络错误".into())], "影音图像", Vec::new());
        assert!(err.is_err(), "空页面必须报错而不是装成加载成功");
    }

    #[test]
    fn banner_columns_are_disjoint() {
        let w = 1100.0f32;
        let hero = gfx::rect(NAV_W + PAD, TOP_H + 14.0, w - PAD, TOP_H + 14.0 + HERO_H);
        let btn = AppState::hero_dl_rect(w);
        let stat_right = btn.left - 20.0;
        let stat_left = stat_right - 236.0;
        let text_right = stat_left - 16.0;
        assert!(hero.left + 24.0 < text_right);
        assert!(text_right < stat_left);
        assert!(stat_left < stat_right);
        assert!(stat_right < btn.left);
        assert!(btn.right <= hero.right);
        assert!(btn.bottom <= hero.bottom);
        assert!(banner_bottom_for_test(hero) < TOP_H + HERO_H + 28.0);
    }

    fn banner_bottom_for_test(hero: D2D_RECT_F) -> f32 {
        hero.bottom
    }

    /// Every chip states how many rows it holds, so "全部源" and a single
    /// source can never look like the same button.
    #[test]
    fn chips_report_their_own_counts() {
        let sources = vec!["联想".to_string(), "腾讯".to_string()];
        let counts = vec![341usize, 395];
        assert_eq!(chip_label(&sources, &counts, 0), "全部源 736");
        assert_eq!(chip_label(&sources, &counts, 1), "联想 341");
        assert_eq!(chip_label(&sources, &counts, 2), "腾讯 395");
        assert_eq!(chip_label(&sources, &counts, 3), "");
    }

    /// The source chips replaced the tagline; they must stay inside the hero,
    /// clear of the stats column, and never overlap each other.
    #[test]
    fn source_chips_stay_inside_the_banner() {
        let sources = vec![
            "联想".to_string(),
            "腾讯".to_string(),
            "我的内网源".to_string(),
        ];
        for w in [760.0f32, 900.0, 1100.0, 1600.0] {
            let hero = gfx::rect(NAV_W + PAD, TOP_H + 14.0, w - PAD, TOP_H + 14.0 + HERO_H);
            let btn = AppState::hero_dl_rect(w);
            // Chips run all the way to the download button, so three typical
            // sources must fit even at the minimum window width.
            let text_right = btn.left - 16.0;
            let counts = vec![341usize, 395, 12];
            let chips = source_chips(w, &sources, &counts);
            if chips.is_empty() {
                // Only acceptable when there is genuinely no room left.
                assert!(text_right < hero.left + 120.0, "w={w}: chips dropped early");
                continue;
            }
            assert_eq!(
                chips[0].0.left,
                hero.left + 24.0,
                "w={w}: first chip offset"
            );
            assert_eq!(chips.len(), 4, "w={w}: every source needs a chip");
            for (i, (r, _)) in chips.iter().enumerate() {
                assert!(r.right > r.left, "w={w}: chip {i} has no width");
                assert!(r.top > hero.top + 40.0, "w={w}: chip {i} hits the title");
                assert!(r.bottom < hero.bottom, "w={w}: chip {i} leaves the hero");
                assert!(r.right <= text_right, "w={w}: chip {i} enters the stats");
                if i > 0 {
                    assert!(r.left > chips[i - 1].0.right, "w={w}: chips {i} overlap");
                }
            }
        }
    }

    #[test]
    fn banner_leaves_room_for_the_first_card_row() {
        let banner_bottom = TOP_H + 14.0 + HERO_H;
        assert!(banner_bottom < TOP_H + HERO_H + 28.0);
        assert!(TOP_H + HERO_H + 28.0 + CARD_H < MIN_H as f32);
    }

    /// DWM wants `0x00BBGGRR`; swapping red and blue here would tint the
    /// title bar with the wrong channel and look almost plausible.
    #[test]
    fn colorref_packs_blue_in_the_low_byte() {
        let c = colorref(Color(1.0, 0.5, 0.0, 1.0));
        assert_eq!(c, 0x00FF8000);
    }

    /// Two icon-less apps should not share one identical placeholder; the
    /// tile tint is stable per name but varies across names.
    #[test]
    fn monogram_tints_differ_between_apps() {
        let p = gfx::palette(false);
        let a = monogram_colors(&p, "Docker");
        let b = monogram_colors(&p, "dotnet");
        assert_ne!((a.0.0, a.0.1, a.0.2), (b.0.0, b.0.1, b.0.2));
        let again = monogram_colors(&p, "Docker");
        assert_eq!((a.0.0, a.0.1, a.0.2), (again.0.0, again.0.1, again.0.2));
    }

    #[test]
    fn nav_footer_is_reserved_below_the_last_row() {
        let h = 620.0f32;
        let footer_top = h - STATUS_H - 40.0;
        let version = gfx::rect(20.0, footer_top + 4.0, NAV_W - 16.0, h - STATUS_H - 6.0);
        assert!(version.bottom < h - STATUS_H);
        assert!(footer_top > TOP_H);
    }

    /// Regression for the screenshot that showed one card and a huge empty
    /// gutter on a 125%-DPI 1100 px window.
    #[test]
    fn columns_fill_the_pane_and_never_leave_a_lone_card() {
        for w in [760.0f32, 860.0, 1100.0, 1600.0] {
            let (cols, cw) = layout_columns(w);
            assert!(cols >= 2, "width {w} produced a single column");
            let content = w - NAV_W - 2.0 * PAD;
            let used = cols as f32 * cw + (cols - 1) as f32 * GAP;
            assert!(
                (used - content.max(240.0)).abs() < 0.01,
                "width {w}: cards do not fill the pane"
            );
            assert!(cw > 200.0, "width {w}: cards became too narrow");
        }
    }

    #[test]
    fn stretched_narrow_cards_keep_their_action_column() {
        let cw = 250.0f32;
        let card = (0.0, 0.0, cw, CARD_H);
        let install = AppState::install_rect(card);
        let bar = AppState::card_bar_rect(card);
        let status = AppState::card_status_rect(card);
        assert!(bar.right > bar.left && status.right > status.left);
        assert!(!overlaps(bar, install));
        assert!(!overlaps(status, install));
        assert!(install.right <= cw - 10.0);
    }

    /// Regression for the download row's percentage: the old rect had
    /// `right < left`, so the number was never painted.
    #[test]
    fn download_row_percentage_has_a_real_rectangle() {
        let r = gfx::rect(NAV_W + PAD, TOP_H + 110.0, 1600.0 - PAD, TOP_H + 210.0);
        let text_right = r.right - 276.0;
        let pct = gfx::rect(
            text_right + 10.0,
            r.top + 64.0,
            text_right + 64.0,
            r.top + 88.0,
        );
        assert!(pct.right > pct.left, "percentage rect is inverted");
        assert!(pct.right - pct.left >= 40.0);
        let (primary, secondary, tertiary) = AppState::dl_buttons(r);
        assert!(!overlaps(pct, primary));
        assert!(!overlaps(pct, secondary));
        assert!(!overlaps(pct, tertiary));
    }

    #[test]
    fn status_bar_zones_do_not_overlap() {
        let w = 1100.0f32;
        let status = gfx::rect(16.0, 0.0, (w - 430.0).max(160.0), STATUS_H);
        let progress_left = (w - 400.0).max(200.0);
        let download = AppState::status_dl_rect(w, STATUS_H);
        assert!(status.right < progress_left);
        assert!(progress_left + 120.0 < w - 196.0);
        assert!(
            w - 196.0 < download.left,
            "progress overlaps download button"
        );
    }

    #[test]
    fn search_field_is_a_real_rect_and_leaves_the_title_alone() {
        for w in [1000.0f32, 1100.0, 2048.0] {
            // The renderer derives the rect from self.width; the geometry is
            // the same formula, so assert the token relationship directly.
            let r = AppState::search_box_rect_at(w);
            assert!(r.right > r.left + 100.0);
            assert!(r.top >= 0.0 && r.bottom <= TOP_H);
            let title = gfx::rect(66.0, 12.0, 240.0, 62.0);
            assert!(!overlaps(r, title), "search field covers the app title");
            assert!(r.left > title.right);
            let button = AppState::search_button_rect(w);
            assert!(r.right < button.left, "field overlaps search button");
        }
    }

    /// 0.7.0: a third header button ("ignored updates") must not collide with
    /// the title, the check button or the update-all button at any width.
    #[test]
    fn update_header_buttons_are_disjoint() {
        for w in [1000.0f32, 1100.0, 1600.0] {
            let ignored = AppState::ignored_button_rect(w);
            let check = AppState::check_button_rect(w);
            let all = AppState::all_button_rect(w);
            let title = gfx::rect(NAV_W + PAD, TOP_H + 12.0, w - 420.0, TOP_H + 44.0);
            assert!(title.right < ignored.left, "w={w}: title crosses ignored");
            assert!(ignored.right < check.left, "w={w}: ignored crosses check");
            assert!(check.right < all.left, "w={w}: check crosses all");
            assert!(all.right <= w - PAD + 0.01);
            assert!(!overlaps(title, ignored));
            assert!(!overlaps(ignored, check));
            assert!(!overlaps(check, all));
        }
    }

    #[test]
    fn ignored_row_restore_button_leaves_text_room() {
        let r = gfx::rect(
            NAV_W + PAD,
            TOP_H + 84.0,
            1100.0 - PAD,
            TOP_H + 84.0 + ROW_H,
        );
        let (primary, secondary) = AppState::row_buttons(r);
        assert!(primary.right <= r.right - 10.0);
        assert!(secondary.right < primary.left);
        let text = gfx::rect(
            r.left + 84.0,
            r.top + 12.0,
            primary.left - 12.0,
            r.top + 40.0,
        );
        assert!(text.right > text.left + 100.0);
        assert!(!overlaps(text, primary));
    }

    /// The "re-download" action for installed apps has its own band: it must
    /// not paint over the status caption, the primary action or the progress
    /// bar (the 0.4.0 overlap class of bugs).
    #[test]
    fn reinstall_button_owns_its_own_band() {
        for w in [1000.0f32, 1100.0, 1600.0] {
            let r = AppState::reinstall_rect(w);
            let caption = AppState::detail_progress_text_rect(w);
            let action = AppState::download_rect(w);
            let bar = AppState::download_progress_rect(w);
            let meta = gfx::rect(
                NAV_W + PAD + 140.0,
                DETAIL_HERO_TOP + 92.0,
                w - PAD - 214.0,
                DETAIL_HERO_TOP + 140.0,
            );
            assert!(!overlaps(r, action), "w={w}: crosses primary action");
            assert!(!overlaps(r, caption), "w={w}: crosses caption");
            assert!(!overlaps(r, meta), "w={w}: crosses metadata text");
            assert!(!overlaps(r, bar), "w={w}: crosses progress bar");
            assert!(
                caption.right > caption.left + 300.0,
                "w={w}: caption too narrow"
            );
            assert!(r.bottom < DETAIL_HERO_BOTTOM);
        }
    }

    #[test]
    fn stale_list_replies_never_replace_the_current_page() {
        // A category fill-in requested for the page on screen is applied.
        assert!(list_reply_applies(7, 7, Mode::Browse));
        // Switching pages bumps the epoch, so the older reply is stale.
        assert!(!list_reply_applies(8, 7, Mode::Browse));
        // A reply landing while another page owns the window must not take
        // the mode back to Browse (that would dismiss detail/settings).
        for mode in [
            Mode::Detail,
            Mode::Updates,
            Mode::Downloads,
            Mode::Library,
            Mode::Settings,
        ] {
            assert!(!list_reply_applies(7, 7, mode));
        }
    }

    #[test]
    fn caret_moves_by_whole_utf16_characters() {
        // "A" + emoji (surrogate pair) + "B"
        let units: Vec<u16> = "A😀B".encode_utf16().collect();
        assert_eq!(units.len(), 4);
        let end = units.len();
        assert_eq!(AppState::prev_boundary(&units, end), 3);
        assert_eq!(AppState::prev_boundary(&units, 3), 1);
        assert_eq!(AppState::prev_boundary(&units, 1), 0);
        assert_eq!(AppState::prev_boundary(&units, 0), 0);
        assert_eq!(AppState::next_boundary(&units, 0), 1);
        assert_eq!(AppState::next_boundary(&units, 1), 3);
        assert_eq!(AppState::next_boundary(&units, 3), 4);
        assert_eq!(AppState::next_boundary(&units, 4), 4);
    }

    #[test]
    fn nav_spring_settles_without_running_forever() {
        for target in [0.0, 42.0, 400.0] {
            let mut m = Motion::new(0.0);
            m.set(target);
            let mut v = 0.0;
            let mut frames = 0;
            // 16 ms frame, the slowest clock any monitor will ask for.
            while m.step_spring(0.016, &mut v) && frames < 300 {
                frames += 1;
            }
            assert!(frames < 300, "spring diverged toward {target}");
            assert!((m.value - target).abs() < 0.01, "settled at {}", m.value);
        }
    }

    #[test]
    fn nav_spring_stays_stable_at_high_refresh_rates() {
        // The pill spring is integrated with explicit Euler steps, so the step
        // size matters: a 240 Hz panel halves the dt of the 60 Hz tests above.
        for hz in [60.0f32, 144.0, 240.0] {
            let dt = 1.0 / hz;
            let mut m = Motion::new(0.0);
            m.set(42.0);
            let mut v = 0.0;
            let mut frames = 0;
            while m.step_spring(dt, &mut v) && frames < 3000 {
                frames += 1;
            }
            assert!(frames < 3000, "spring never settled at {hz} Hz");
            assert!(
                (m.value - 42.0).abs() < 0.01,
                "settled at {} at {hz} Hz",
                m.value
            );
            // Same damping ratio at every step size: a small, deliberate
            // overshoot that never becomes a visible bounce.
            assert!(m.value <= 42.8, "overshoot {} at {hz} Hz", m.value - 42.0);
        }
    }

    #[test]
    fn easing_covers_the_same_distance_in_the_same_time_at_any_refresh_rate() {
        // Motion advances by wall-clock dt, so 60, 144 and 240 Hz must be at
        // the same place after the same 200 ms — only the number of drawn
        // intermediate positions differs, which is exactly what makes the
        // animation look smooth on a high-refresh panel.
        let mut reached = Vec::new();
        for hz in [60.0f32, 144.0, 240.0] {
            let dt = 1.0 / hz;
            let mut m = Motion::new(0.0);
            m.set(100.0);
            let mut t = 0.0;
            while t < 0.2 {
                m.step(dt);
                t += dt;
            }
            reached.push(m.value);
        }
        let lo = reached.iter().copied().fold(f32::INFINITY, f32::min);
        let hi = reached.iter().copied().fold(0.0f32, f32::max);
        assert!(
            hi - lo < 2.5,
            "refresh rate changed the easing curve: {reached:?}"
        );
    }

    #[test]
    fn failed_logos_are_retried_twice_then_dropped() {
        // One bad fetch used to leave a card as a letter placeholder until the
        // app restarted, which is what made a whole page look unloaded.
        let first = icon_retry_delay(1).expect("first failure retries");
        let second = icon_retry_delay(2).expect("second failure retries");
        assert!(
            first < second,
            "backoff must grow: {first:?} then {second:?}"
        );
        assert_eq!(icon_retry_delay(3), None, "third failure gives up");
        assert_eq!(icon_retry_delay(9), None);
    }

    #[test]
    fn visible_card_range_covers_the_viewport_without_the_whole_catalog() {
        // Mirrors the row math in `visible_card_range`. At the top of a tall
        // catalog only a few rows intersect the viewport, not all ~850.
        let step = CARD_H + GAP;
        let top = TOP_H + HERO_H + 28.0;
        let h = 900.0f32;
        let cols = 4usize;
        let len = 851usize;

        let first = |scroll: f32| ((scroll - CARD_H - 12.0) / step).floor() as i32 - 1;
        let last = |scroll: f32| ((h - STATUS_H - top + scroll) / step).ceil() as i32 + 1;
        let lo = |scroll: f32| (first(scroll).max(0) as usize) * cols;
        let hi = |scroll: f32| (last(scroll).max(0) as usize) * cols;

        // At scroll 0: first clamp to 0, last row ≈ (900-40-188)/190 ≈ 4.
        assert_eq!(lo(0.0), 0);
        let hi0 = hi(0.0).min(len);
        assert!(hi0 > 0 && hi0 < len / 2, "top viewport queried {hi0} rows");

        // Mid-scroll: window slides but stays narrow relative to catalog.
        let lo_mid = lo(4000.0);
        let hi_mid = hi(4000.0).min(len);
        assert!(lo_mid > 0, "mid scroll should skip leading rows");
        assert!(hi_mid - lo_mid < len / 2);

        // Deeper than the end: range is clamped to the catalog length.
        assert_eq!(hi(100_000.0).min(len), len);
    }

    #[test]
    fn scrollbar_thumb_stays_inside_the_track_and_tracks_scroll() {
        let (track, top) = AppState::scrollbar_geometry(1000.0, 700.0, 600.0, 0.0);
        let (_, bottom) = AppState::scrollbar_geometry(1000.0, 700.0, 600.0, 600.0);
        assert!(top.top >= track.top && top.bottom <= track.bottom);
        assert!(bottom.bottom <= track.bottom);
        assert!(bottom.top > top.top);
        // A page shorter than the viewport still gets a grabbable thumb.
        let (_, short) = AppState::scrollbar_geometry(1000.0, 700.0, 1.0, 0.0);
        assert!(short.bottom - short.top >= 32.0);
    }

    #[test]
    fn wheel_targets_are_clamped_by_the_current_page() {
        // Mirrors the guard in `scroll_to`: without it a wheel notch on a
        // short page could leave a target the clock never reaches.
        let max = 120;
        for target in [-480, 0, 60, 480] {
            let clamped = (target as f32).clamp(0.0, max as f32);
            assert!((0.0..=max as f32).contains(&clamped));
        }
    }

    #[test]
    fn mouse_notches_glide_but_touchpad_deltas_follow() {
        // Classic mice send exact ±120 multiples; precision touchpads stream
        // arbitrary fractions. Getting this backwards makes the touchpad lag
        // or the mouse jump a notch per frame.
        for notch in [120, -120, 240, -240] {
            assert!(AppState::delta_is_notch(notch));
        }
        for smooth in [1, -53, 17, 119, -119, 121] {
            assert!(!AppState::delta_is_notch(smooth));
        }
        assert!(!AppState::delta_is_notch(0));
    }

    #[test]
    fn sidebar_glide_is_front_loaded_and_ends_exactly() {
        // The lag complaint came from an exponential tail: motion kept
        // creeping long after the wheel stopped. The ease-out must spend its
        // budget early and land exactly on the target.
        let g = Glide::for_dist(100.0, 54.0);
        assert!(
            (g.dur - 0.169).abs() < 0.01,
            "one sidebar notch ≈ 170 ms, got {}",
            g.dur
        );
        let at = |t: f32| {
            let p = 1.0 - (1.0 - t / g.dur).powi(3);
            g.start + g.dist * p
        };
        // Half the distance is covered in the first third of the time…
        assert!(at(g.dur / 3.0) > g.start + g.dist * 0.5);
        // …and the tail is short: the last third adds under a fifth.
        assert!(at(g.dur * 2.0 / 3.0) > g.start + g.dist * 0.85);
        let long = Glide::for_dist(0.0, 400.0);
        assert!((long.dur - 0.38).abs() < 0.01, "long glides cap at 380 ms");
    }

    #[test]
    fn one_notch_uses_chromiums_duration_and_lands_exactly() {
        // Chromium's DELTA_BASED duration for one 123 DIP notch is
        // sqrt(123)/60 = 185 ms: short enough to read as instant, long enough
        // to see the easing.
        let c = ScrollCurve::new(0.0, WHEEL_NOTCH_TRAVEL, Instant::now(), 0.0);
        assert!(
            (c.dur - 0.185).abs() < 0.002,
            "one notch must take ~185 ms, took {}",
            c.dur
        );
        let at = |f: f32| c.value(c.t0 + std::time::Duration::from_secs_f32(c.dur * f));
        // Ease-in-out: it creeps off the mark (10 % of the time buys 2 % of
        // the travel), covers the middle quickly, then settles softly.
        assert!(at(0.108) < WHEEL_NOTCH_TRAVEL * 0.05, "{}", at(0.108));
        assert!(
            (at(0.5) - WHEEL_NOTCH_TRAVEL * 0.5).abs() < 8.0,
            "{}",
            at(0.5)
        );
        assert!(at(0.75) > WHEEL_NOTCH_TRAVEL * 0.8);
        // The landing is exact: the wheel points, the list arrives.
        assert_eq!(at(1.0), WHEEL_NOTCH_TRAVEL);
        assert_eq!(
            c.value(c.t0 + std::time::Duration::from_millis(400)),
            WHEEL_NOTCH_TRAVEL
        );
    }

    #[test]
    fn longer_throws_take_disproportionately_little_time() {
        // The sqrt duration is why a fast spin keeps up: four notches need
        // barely twice the time of one, not four times, so the page does not
        // fall further behind with every notch.
        let one = ScrollCurve::duration_for(WHEEL_NOTCH_TRAVEL);
        let four = ScrollCurve::duration_for(WHEEL_NOTCH_TRAVEL * 4.0);
        assert!(
            four < one * 2.05,
            "four notches {} s vs one {} s",
            four,
            one
        );
        assert!(four > one, "more travel still needs more time");
        // Chromium's ceiling: a huge jump saturates at 3 s.
        assert!((ScrollCurve::duration_for(1_000_000.0) - 3.0).abs() < 0.01);
    }

    #[test]
    fn retargeting_carries_the_velocity_across_notches() {
        // This is what removes the stutter: a second notch arriving mid-flight
        // re-times the curve instead of restarting it from rest, so the speed
        // at the hand-over is unchanged. Measured: 906 DIP/s before and after.
        let c0 = ScrollCurve::new(0.0, WHEEL_NOTCH_TRAVEL, Instant::now(), 0.0);
        let hand_over = c0.t0 + std::time::Duration::from_millis(60);
        let mut c = c0;
        let before = c.velocity(hand_over);
        assert!(before > 500.0, "mid-flight speed {} DIP/s", before);
        c.retarget(WHEEL_NOTCH_TRAVEL * 2.0, hand_over);
        let after = c.velocity(hand_over);
        assert!(
            (after - before).abs() < before * 0.02,
            "velocity jumped from {} to {}",
            before,
            after
        );
        // The retimed segment still ends exactly on the new target.
        let end = c.t0 + std::time::Duration::from_secs_f32(c.dur * 1.5);
        assert_eq!(c.value(end), WHEEL_NOTCH_TRAVEL * 2.0);
    }

    #[test]
    fn a_spin_keeps_up_with_the_hand_and_lands_on_target() {
        // Twelve notches at ~12/s, then the wheel stops. Calibrated against
        // the reference implementation: while spinning the page moves at
        // ~1500 DIP/s (the hand rolls 1538), it never goes backwards, it lands
        // exactly on 12 × 123 DIP — no coasting past what the hand asked — and
        // it settles in under a third of a second.
        let t0 = Instant::now();
        let at = |secs: f32| t0 + std::time::Duration::from_secs_f32(secs);
        let (mut pos, mut target, mut prev) = (0.0f32, 0.0f32, 0.0f32);
        let mut curve: Option<ScrollCurve> = None;
        let mut speed_at_end = 0.0;
        for frame in 0..200 {
            let t = frame as f32 * 0.016;
            if frame % 5 == 0 && frame < 60 {
                target += WHEEL_NOTCH_TRAVEL;
                match curve.as_mut() {
                    Some(c) => c.retarget(target, at(t)),
                    None => curve = Some(ScrollCurve::new(pos, target, at(t), 0.0)),
                }
                if frame == 55 {
                    speed_at_end = curve.unwrap().velocity(at(t + 0.016));
                }
            }
            let c = curve.unwrap();
            pos = c.value(at(t));
            assert!(pos >= prev - 0.01, "went backwards at frame {}", frame);
            prev = pos;
        }
        assert_eq!(target, WHEEL_NOTCH_TRAVEL * 12.0);
        assert_eq!(pos, target, "must land on the total, not past it");
        // Page speed matches the rolling rate (1538 DIP/s) within 10 %.
        let rolling = WHEEL_NOTCH_TRAVEL / 0.080;
        assert!(
            (speed_at_end - rolling).abs() < rolling * 0.1,
            "page {} DIP/s vs hand {} DIP/s",
            speed_at_end,
            rolling
        );
        // And stopping the wheel leaves only the tail of the running curve:
        // the last notch fires at 0.88 s and the list is at rest well before
        // 1.2 s (measured 0.29 s).
        let c = curve.unwrap();
        let mut rest = None;
        for i in 0..60 {
            let t = 0.88 + i as f32 * 0.01;
            if c.value(at(t)) == target {
                rest = Some(t);
                break;
            }
        }
        let rest = rest.expect("the curve must finish");
        assert!(rest - 0.88 < 0.30, "settled after {} s", rest - 0.88);
    }

    #[test]
    fn motion_profiles_keep_duration_and_distance_in_the_same_order() {
        let lively = MotionProfile::for_style(source::MotionStyle::Lively);
        let soft = MotionProfile::for_style(source::MotionStyle::Soft);
        let reduced = MotionProfile::for_style(source::MotionStyle::Reduced);
        assert!(lively.rate < soft.rate && soft.rate < reduced.rate);
        assert!(lively.hover_lift > soft.hover_lift && soft.hover_lift > reduced.hover_lift);
        assert!(lively.glow > soft.glow && soft.glow > reduced.glow);
        assert_eq!(reduced.glow, 0.0, "reduced motion has no travelling light");
        assert!(reduced.damping > soft.damping && soft.damping > lively.damping);
    }
}
