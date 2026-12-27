//! Window state, message loop handling, layout and interaction.
//!
//! Layout uses a single set of spacing tokens and one shared hit-test so the
//! rendering and the click targets can never drift apart. The implementation
//! is split by concern: `input` (fields, focus, hit-testing), `render`
//! (geometry and painting), `catalog` (sources, shelves, icons), `nav`
//! (navigation, scrolling, theming) and `window` (messages and payloads).
//! This file keeps the shared types, state and lifecycle.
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

mod catalog;
mod input;
mod nav;
mod render;
mod window;

#[cfg(test)]
mod tests;

pub(crate) use catalog::invalidate_catalog_load;
pub use catalog::start_load;
pub use window::wndproc;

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
pub(crate) const BRAND_ICON_PNG: &[u8] = include_bytes!("../../assets/icon.png");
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
    /// Installed-state lookup per card, parallel to `apps`. `Inventory::status`
    /// normalizes the name and walks the installed snapshot, so doing it for
    /// every visible card on every frame spent ~milliseconds a second on the
    /// same strings; rebuild it only when the list or the snapshot changes.
    card_local: Vec<Option<InstalledApp>>,
    /// True while the visible steady cards still need to be rasterised into
    /// the card atlas. Keeps the pacer alive so warming finishes in small
    /// per-frame slices instead of one long hitch when scrolling stops.
    card_warm: bool,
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
            card_local: Vec::new(),
            card_warm: false,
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
