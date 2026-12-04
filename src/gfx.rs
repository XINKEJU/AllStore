//! Direct2D / DirectWrite / WIC rendering layer. Everything is drawn with
//! system components: no browser, no skia, no bundled fonts or TLS stack.
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::core::{Interface, w};
use windows_numerics::{Matrix3x2, Vector2};

#[derive(Clone, Copy, Debug)]
pub struct Color(pub f32, pub f32, pub f32, pub f32);

impl Color {
    fn d2(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: self.0,
            g: self.1,
            b: self.2,
            a: self.3,
        }
    }
    fn key(self) -> u32 {
        self.0.to_bits()
            ^ self.1.to_bits().rotate_left(8)
            ^ self.2.to_bits().rotate_left(16)
            ^ self.3.to_bits().rotate_left(24)
    }
    /// Same hue, different opacity. Used for hover tints and soft shadows.
    pub fn with_alpha(self, a: f32) -> Self {
        Color(self.0, self.1, self.2, a.clamp(0.0, 1.0))
    }
    /// Linear blend toward `other`; `t = 0` keeps `self`, `t = 1` gives `other`.
    pub fn mix(self, other: Color, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        Color(
            self.0 + (other.0 - self.0) * t,
            self.1 + (other.1 - self.1) * t,
            self.2 + (other.2 - self.2) * t,
            self.3 + (other.3 - self.3) * t,
        )
    }
}

/// Quantise a channel to 1/64 before using it as a brush cache key. Hover
/// easing produces a continuous stream of colours; without this the cache
/// would mint a new GPU object almost every frame.
pub(crate) fn quantize_channel(v: f32) -> f32 {
    (v.clamp(0.0, 1.0) * 64.0).round() / 64.0
}

impl Palette {
    fn all(self) -> [Color; 19] {
        [
            self.bg,
            self.panel,
            self.card,
            self.hover,
            self.text,
            self.sub,
            self.accent,
            self.on_accent,
            self.border,
            self.status,
            self.accent_soft,
            self.subtle,
            self.danger,
            self.success,
            self.warning,
            self.net,
            self.disk,
            self.net_line,
            self.disk_line,
        ]
    }
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Color,
    pub panel: Color,
    /// The navigation pane sits one step above the page background, so the
    /// sidebar, the content and the cards read as three planes instead of one
    /// flat neutral field.
    pub sidebar: Color,
    /// Inset surfaces (search field, status strip) sit one step below `bg`.
    pub well: Color,
    pub card: Color,
    pub hover: Color,
    pub text: Color,
    pub sub: Color,
    pub accent: Color,
    pub accent_soft: Color,
    pub subtle: Color,
    pub on_accent: Color,
    pub border: Color,
    pub status: Color,
    pub danger: Color,
    /// Positive terminal states ("已是最新", "已下载") and "needs attention"
    /// states ("有新版本"): semantic colours so a row no longer says both
    /// things in the same accent blue.
    pub success: Color,
    pub warning: Color,
    /// Transfer graph: translucent bars for each instantaneous sample and
    /// solid lines for the smoothed trend. Network = blue, disk = teal.
    pub net: Color,
    pub disk: Color,
    pub net_line: Color,
    pub disk_line: Color,
}

/// Near-black and white, the two inks a coloured fill can carry. The dark
/// palette uses the same near-black WinUI puts on its accent buttons.
const INK: Color = Color(0.098, 0.106, 0.129, 1.0);
const PAPER: Color = Color(1.0, 1.0, 1.0, 1.0);

fn luminance(c: Color) -> f32 {
    let ch = |v: f32| {
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(c.0) + 0.7152 * ch(c.1) + 0.0722 * ch(c.2)
}

fn contrast(a: Color, b: Color) -> f32 {
    let (x, y) = (luminance(a), luminance(b));
    let (hi, lo) = if x > y { (x, y) } else { (y, x) };
    (hi + 0.05) / (lo + 0.05)
}

/// The text colour with the better contrast on `fill`.
fn ink_on(fill: Color) -> Color {
    if contrast(INK, fill) >= contrast(PAPER, fill) {
        INK
    } else {
        PAPER
    }
}

/// Fit a user-chosen Windows accent into this palette.
///
/// Windows lets the user pick anything from near-black to pale yellow, and
/// takes the "automatic" choice from the wallpaper. Used raw, such a colour
/// either vanishes into the page (it is also the colour of body icons and
/// link-like labels) or leaves the button label unreadable. So the fill is
/// nudged toward white on the dark palette and toward black on the light one
/// until it stands off the background and carries legible text. The loop only
/// ever moves in the direction that improves both measures, so a colour that
/// already works is returned untouched.
fn fit_accent(base: Color, bg: Color, dark: bool) -> Color {
    let mut a = Color(
        base.0.clamp(0.0, 1.0),
        base.1.clamp(0.0, 1.0),
        base.2.clamp(0.0, 1.0),
        1.0,
    );
    let floor = if dark { 2.0 } else { 3.0 };
    let toward = if dark {
        PAPER
    } else {
        Color(0.0, 0.0, 0.0, 1.0)
    };
    for _ in 0..12 {
        if contrast(a, bg) >= floor && contrast(ink_on(a), a) >= 4.5 {
            break;
        }
        a = a.mix(toward, 0.10);
    }
    a
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            bg: Color(0.098, 0.106, 0.129, 1.0),
            panel: Color(0.137, 0.149, 0.176, 1.0),
            sidebar: Color(0.122, 0.133, 0.158, 1.0),
            well: Color(0.071, 0.078, 0.098, 1.0),
            card: Color(0.169, 0.184, 0.216, 1.0),
            hover: Color(0.216, 0.243, 0.298, 1.0),
            text: Color(0.961, 0.969, 0.980, 1.0),
            sub: Color(0.616, 0.651, 0.706, 1.0),
            accent: Color(0.353, 0.604, 1.0, 1.0),
            accent_soft: Color(0.196, 0.282, 0.424, 1.0),
            subtle: Color(0.239, 0.259, 0.302, 1.0),
            // The dark accent is a light blue; white text on it measures only
            // ~2.8:1. Near-black matches WinUI's dark accent buttons and lands
            // around 7.5:1 without touching the hue.
            on_accent: Color(0.098, 0.106, 0.129, 1.0),
            border: Color(0.243, 0.267, 0.310, 1.0),
            status: Color(0.118, 0.129, 0.157, 1.0),
            danger: Color(0.976, 0.447, 0.447, 1.0),
            success: Color(0.290, 0.870, 0.502, 1.0),
            warning: Color(0.984, 0.749, 0.141, 1.0),
            net: Color(0.353, 0.604, 1.0, 0.46),
            disk: Color(0.290, 0.855, 0.710, 0.34),
            net_line: Color(0.529, 0.741, 1.0, 1.0),
            disk_line: Color(0.400, 0.929, 0.780, 1.0),
        }
    } else {
        Palette {
            bg: Color(0.957, 0.965, 0.976, 1.0),
            panel: Color(0.992, 0.996, 1.0, 1.0),
            sidebar: Color(0.976, 0.984, 0.992, 1.0),
            well: Color(0.941, 0.949, 0.961, 1.0),
            card: Color(1.0, 1.0, 1.0, 1.0),
            hover: Color(0.929, 0.953, 0.992, 1.0),
            text: Color(0.094, 0.114, 0.149, 1.0),
            sub: Color(0.427, 0.463, 0.518, 1.0),
            accent: Color(0.145, 0.388, 0.898, 1.0),
            accent_soft: Color(0.882, 0.922, 0.992, 1.0),
            subtle: Color(0.878, 0.902, 0.933, 1.0),
            on_accent: Color(1.0, 1.0, 1.0, 1.0),
            border: Color(0.886, 0.906, 0.933, 1.0),
            status: Color(0.933, 0.949, 0.969, 1.0),
            danger: Color(0.843, 0.196, 0.224, 1.0),
            success: Color(0.055, 0.478, 0.235, 1.0),
            warning: Color(0.706, 0.325, 0.035, 1.0),
            net: Color(0.145, 0.388, 0.898, 0.42),
            disk: Color(0.055, 0.647, 0.545, 0.34),
            net_line: Color(0.098, 0.298, 0.780, 1.0),
            disk_line: Color(0.020, 0.478, 0.404, 1.0),
        }
    }
}

/// The palette, optionally tinted by the Windows personalisation colour.
/// `None` keeps the AllStore blue (the brand choice, and the fallback when the
/// registry value is missing or unreadable).
///
/// `high_contrast` replaces every surface with the system colour set. Windows'
/// accessibility mode is not "a darker theme": the user picked exact
/// foreground/background/highlight colours because they need them, so
/// honouring the accent would be worse than ignoring it.
pub fn palette_with(dark: bool, accent: Option<Color>, high_contrast: bool) -> Palette {
    if high_contrast {
        return palette_high_contrast();
    }
    let mut p = palette(dark);
    let Some(base) = accent else {
        return p;
    };
    let a = fit_accent(base, p.bg, dark);
    p.accent = a;
    p.on_accent = ink_on(a);
    // A tinted surface for tiles and hero panels: the accent mixed into the
    // card rather than a second hard-coded blue.
    p.accent_soft = p.card.mix(a, if dark { 0.22 } else { 0.12 });
    // The transfer graph keeps the accent for the network series; the disk
    // series stays teal so the two remain distinguishable.
    p.net = a.with_alpha(0.42);
    p.net_line = if dark { a.mix(PAPER, 0.35) } else { a };
    p
}

/// Windows' own colour set (`SPI_GETHIGHCONTRAST` / `GetSysColor`). Every
/// label uses window text; nothing is greyed out, because "disabled looking"
/// and "secondary" are the first things to disappear in this mode.
fn palette_high_contrast() -> Palette {
    use windows::Win32::Graphics::Gdi::*;
    fn sys(index: SYS_COLOR_INDEX) -> Color {
        let v = unsafe { GetSysColor(index) };
        Color(
            ((v >> 16) & 0xFF) as f32 / 255.0,
            ((v >> 8) & 0xFF) as f32 / 255.0,
            (v & 0xFF) as f32 / 255.0,
            1.0,
        )
    }
    let bg = sys(COLOR_WINDOW);
    let text = sys(COLOR_WINDOWTEXT);
    let face = sys(COLOR_BTNFACE);
    let accent = sys(COLOR_HIGHLIGHT);
    let on_accent = sys(COLOR_HIGHLIGHTTEXT);
    Palette {
        bg,
        panel: face,
        sidebar: bg,
        well: bg,
        card: bg,
        hover: face,
        text,
        sub: text,
        accent,
        accent_soft: face,
        subtle: face,
        on_accent,
        border: text,
        status: face,
        danger: text,
        success: text,
        warning: text,
        net: accent.with_alpha(0.55),
        disk: accent.with_alpha(0.35),
        net_line: accent,
        disk_line: accent,
    }
}

pub fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}

/// A cached DirectWrite layout. Building a layout is by far the most expensive
/// part of drawing a label (font fallback, shaping, line breaking). Rendering
/// the same static text on every mouse move used to rebuild all of them; now
/// each distinct (text, width, style, clamp) tuple is shaped exactly once.
#[derive(Clone, Hash, PartialEq, Eq)]
struct LayoutKey {
    text: String,
    size: u32,
    bold: bool,
    center: bool,
    wrap: bool,
    /// Width in half DIPs, so the key stays hashable.
    width: u32,
    /// 0 = unlimited; otherwise the number of visible lines.
    lines: u32,
}

#[derive(Clone)]
struct TextLayout {
    layout: IDWriteTextLayout,
    height: f32,
    width: f32,
    line_h: f32,
}

impl LayoutKey {
    fn new(
        text: &str,
        width: f32,
        size: u32,
        bold: bool,
        center: bool,
        wrap: bool,
        lines: u32,
    ) -> Self {
        Self {
            text: text.to_string(),
            size,
            bold,
            center,
            wrap,
            width: (width.max(1.0) * 2.0).round() as u32,
            lines,
        }
    }
    fn layout_width(&self) -> f32 {
        (self.width as f32 * 0.5).max(1.0)
    }
}

pub struct Gfx {
    // Kept alive so the D2D factory COM object is not released early.
    pub factory: ID2D1Factory,
    pub dwrite: IDWriteFactory,
    pub rt: ID2D1HwndRenderTarget,
    hwnd: HWND,
    /// Alignment is part of the key: `center_text` used to mutate a shared
    /// text format, which left every later label misaligned on early returns.
    formats: HashMap<(u32, bool, bool), IDWriteTextFormat>,
    /// Icon-font formats (Segoe MDL2 Assets), one per glyph size.
    icon_fmts: HashMap<u32, IDWriteTextFormat>,
    /// Solid brushes keyed by colour. The palette seeds this map, but any
    /// colour is created on demand: hover tints and fades pass `with_alpha`,
    /// and looking only at the pre-seeded palette silently skipped every
    /// translucent primitive (no hover highlight, no fading pill).
    brushes: RefCell<HashMap<u32, ID2D1SolidColorBrush>>,
    /// Vertical gradients keyed by the (top, bottom) colour pair. The brush is
    /// created in unit space and transformed per rectangle, so one brush
    /// serves every card / banner of the same palette.
    gradients: RefCell<HashMap<(u32, u32), ID2D1LinearGradientBrush>>,
    layouts: HashMap<LayoutKey, TextLayout>,
    ellipsis: HashMap<(u32, bool), IDWriteInlineObject>,
    line_heights: HashMap<(u32, bool), f32>,
    pub icons: HashMap<String, ID2D1Bitmap>,
    /// Glyph layouts are shaped once and reused. `icon()` runs for every nav
    /// row and every card button on every frame, and a fresh
    /// `CreateTextLayout` per call was a measurable slice of a 240 Hz frame
    /// budget (4.2 ms) on its own.
    icon_layouts: HashMap<(u32, u32, u32, u32), TextLayout>,
    /// Insertion order for a real LRU instead of dropping every icon at once.
    icon_order: Vec<String>,
    /// Last frame each logo was drawn on. Eviction follows this stamp, so the
    /// cards the user is looking at survive even while the fetcher keeps
    /// adding rows from elsewhere in an 851-app catalog.
    icon_used: HashMap<String, u64>,
    icon_tick: u64,
    pub pal: Palette,
    /// D2D scales DIPs by system DPI; keep physical size separate from layout.
    pub scale: f32,
    dpi: f32,
    pub phys_w: u32,
    pub phys_h: u32,
    dark: bool,
    /// The personalisation colour currently mixed into the palette. `None`
    /// means the brand blue; kept so a D3D device reset can rebuild the same
    /// brushes without another registry read.
    accent: Option<Color>,
    /// Windows high-contrast mode swaps the palette for the system colours.
    high_contrast: bool,
    /// Set by `recreate()` so the app can re-queue logos after a device loss.
    device_reset: bool,
}

impl Gfx {
    pub fn new(hwnd: HWND, width: u32, height: u32, dark: bool) -> Result<Self, String> {
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                .map_err(|e| format!("D2D1CreateFactory: {}", e))?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| format!("DWriteCreateFactory: {}", e))?;
            // Present must not block on the vertical retrace: the pacer thread
            // already waits on `DwmFlush`, and a second vsync wait inside
            // `EndDraw` turns every frame into a full refresh-period stall.
            // That stall is invisible while the app is idle, but during a fast
            // spin the UI thread spends ~95 % of each refresh period parked in
            // present, so wheel and click messages queue up behind it and the
            // whole app feels sticky. Letting DWM do the pacing keeps the loop
            // free to answer input between frames.
            let rt_props = D2D1_RENDER_TARGET_PROPERTIES::default();
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd,
                pixelSize: D2D_SIZE_U { width, height },
                presentOptions: D2D1_PRESENT_OPTIONS_IMMEDIATELY,
            };
            let rt = factory
                .CreateHwndRenderTarget(&rt_props, &hwnd_props)
                .map_err(|e| format!("CreateHwndRenderTarget: {}", e))?;
            let mut dpi_x = 96.0f32;
            let mut dpi_y = 96.0f32;
            // A per-monitor-v2 window does not inherit the system DPI into a
            // D2D HWND target: without this, text renders 1:1 pixel on a
            // 125%/150% display and looks tiny.
            let window_dpi = GetDpiForWindow(hwnd);
            if window_dpi >= 96 {
                dpi_x = window_dpi as f32;
                dpi_y = window_dpi as f32;
                rt.SetDpi(dpi_x, dpi_y);
            }
            rt.GetDpi(&mut dpi_x, &mut dpi_y);
            let scale = if dpi_x > 1.0 { dpi_x / 96.0 } else { 1.0 };
            let pal = palette(dark);
            let mut brushes = HashMap::new();
            for c in pal.all() {
                if let Ok(b) = rt.CreateSolidColorBrush(&c.d2(), None) {
                    brushes.insert(c.key(), b);
                }
            }
            Ok(Self {
                factory,
                dwrite,
                rt,
                hwnd,
                formats: HashMap::new(),
                icon_fmts: HashMap::new(),
                brushes: RefCell::new(brushes),
                gradients: RefCell::new(HashMap::new()),
                layouts: HashMap::with_capacity(256),
                ellipsis: HashMap::new(),
                line_heights: HashMap::new(),
                icons: HashMap::new(),
                icon_layouts: HashMap::new(),
                icon_order: Vec::new(),
                icon_used: HashMap::new(),
                icon_tick: 0,
                pal,
                scale,
                dpi: dpi_x,
                phys_w: width,
                phys_h: height,
                dark,
                accent: None,
                high_contrast: false,
                device_reset: false,
            })
        }
    }

    /// Rebuild GPU resources after D2DERR_RECREATE_TARGET (driver reset, RDP
    /// reconnect, monitor change). Without this the window turns black forever.
    pub fn recreate(&mut self) {
        unsafe {
            let props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd: self.hwnd,
                pixelSize: D2D_SIZE_U {
                    width: self.phys_w.max(1),
                    height: self.phys_h.max(1),
                },
                presentOptions: D2D1_PRESENT_OPTIONS_IMMEDIATELY,
            };
            let Ok(rt) = self
                .factory
                .CreateHwndRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES::default(), &props)
            else {
                return;
            };
            self.rt = rt;
            let mut dpi_x = self.dpi;
            let mut dpi_y = self.dpi;
            self.rt.SetDpi(dpi_x, dpi_y);
            self.rt.GetDpi(&mut dpi_x, &mut dpi_y);
            self.scale = if dpi_x > 1.0 { dpi_x / 96.0 } else { 1.0 };
            self.pal = palette_with(self.dark, self.accent, self.high_contrast);
            self.brushes.borrow_mut().clear();
            for c in self.pal.all() {
                if let Ok(b) = self.rt.CreateSolidColorBrush(&c.d2(), None) {
                    self.brushes.borrow_mut().insert(c.key(), b);
                }
            }
            self.gradients.borrow_mut().clear();
            // Bitmaps and layouts belong to the old target / factory state.
            self.icons.clear();
            self.icon_order.clear();
            self.icon_used.clear();
            self.layouts.clear();
            self.device_reset = true;
        }
    }

    /// True once since the last frame if GPU resources were rebuilt. The
    /// caller re-queues icons; without that, a driver reset or RDP reconnect
    /// leaves every logo as a letter placeholder until the user scrolls.
    pub fn take_device_reset(&mut self) -> bool {
        std::mem::take(&mut self.device_reset)
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.phys_w = width;
        self.phys_h = height;
        unsafe {
            let _ = self.rt.Resize(&D2D_SIZE_U { width, height });
        }
    }

    /// Keep DIP layout in sync when the window moves to a monitor with a
    /// different scale factor (per-monitor DPI v2).
    pub fn set_dpi(&mut self, dpi_x: f32, dpi_y: f32) {
        if dpi_x > 1.0 && dpi_y > 1.0 {
            let before = self.icon_cap_px();
            unsafe { self.rt.SetDpi(dpi_x, dpi_y) };
            self.dpi = dpi_x;
            self.scale = dpi_x / 96.0;
            self.layouts.clear();
            // Every cached bitmap was decoded for the old pixel cap. Drop them
            // so the next `queue_icons` re-decodes from the disk cache at the
            // new size: sharp when moving up to a denser monitor, and several
            // MB lighter when moving down. No network traffic involved.
            if self.icon_cap_px() != before {
                self.icons.clear();
                self.icon_order.clear();
                self.icon_used.clear();
            }
        }
    }

    /// Largest square a logo is ever drawn at, in physical pixels.
    ///
    /// The detail hero shows a 96 DIP icon and cards use 64 DIP, so a fixed
    /// 128 px decode carried 1.8x the pixels of the largest draw on a 100%
    /// display (29 KB of BGRA per bitmap wasted, ~400 cached → ~11 MB). Scaling
    /// the cap with the window DPI keeps the same sharpness and drops the waste.
    pub fn icon_cap_px(&self) -> u32 {
        icon_cap_for(self.scale)
    }

    /// Swap palettes when Windows switches light/dark mode or the user picks
    /// another personalisation colour. The render target stays alive; only the
    /// cached solid brushes and gradients are rebuilt. Returns whether anything
    /// actually changed, so a settings broadcast that leaves both alone does
    /// not force a repaint.
    pub fn set_theme(&mut self, dark: bool, accent: Option<Color>, high_contrast: bool) -> bool {
        let pal = palette_with(dark, accent, high_contrast);
        if self.dark == dark
            && self.high_contrast == high_contrast
            && self.accent.map(|c| c.key()) == accent.map(|c| c.key())
        {
            return false;
        }
        self.dark = dark;
        self.accent = accent;
        self.high_contrast = high_contrast;
        self.pal = pal;
        self.brushes.borrow_mut().clear();
        self.gradients.borrow_mut().clear();
        let mut map = self.brushes.borrow_mut();
        for c in self.pal.all() {
            unsafe {
                if let Ok(b) = self.rt.CreateSolidColorBrush(&c.d2(), None) {
                    map.insert(c.key(), b);
                }
            }
        }
        true
    }

    /// Brush for an arbitrary colour. Palette colours are pre-seeded, anything
    /// else (hover tints, faded pills, shadows) is created on demand and
    /// cached. Channel values are quantised to 1/64 so an easing animation
    /// does not mint a new GPU brush on every single frame.
    fn brush(&self, c: Color) -> Option<ID2D1SolidColorBrush> {
        let c = Color(
            quantize_channel(c.0),
            quantize_channel(c.1),
            quantize_channel(c.2),
            quantize_channel(c.3),
        );
        if let Some(b) = self.brushes.borrow().get(&c.key()) {
            return Some(b.clone());
        }
        let b = unsafe { self.rt.CreateSolidColorBrush(&c.d2(), None) }.ok()?;
        let mut map = self.brushes.borrow_mut();
        // Palette colours are re-created on demand, so a hard reset is safe.
        if map.len() >= 512 {
            map.clear();
        }
        map.insert(c.key(), b.clone());
        Some(b)
    }

    /// Insert an icon with a bounded LRU. Previously all 200 cached bitmaps
    /// were dropped at once, so scrolling re-downloaded every logo.
    pub fn put_icon(&mut self, key: String, bmp: ID2D1Bitmap) {
        // A 40-icon window is smaller than one screen of cards plus the update
        // list, so the cache used to evict icons that were still on screen and
        // they reappeared as letter placeholders. Keep several pages instead,
        // and never queue the same key twice (duplicates evicted live icons).
        const LIMIT: usize = 400;
        if !self.icons.contains_key(&key) {
            if self.icon_order.len() >= LIMIT {
                // Evict by last-drawn frame, not by insertion order. With an
                // 851-app catalog the fetcher adds rows far off screen while
                // the user scrolls; insertion order then threw away exactly
                // the logos being looked at, and the next frame re-requested
                // them — a permanent cycle of placeholders.
                let mut aged: Vec<(u64, usize)> = self
                    .icon_order
                    .iter()
                    .enumerate()
                    .map(|(i, k)| (self.icon_used.get(k).copied().unwrap_or(0), i))
                    .collect();
                aged.sort_unstable();
                aged.truncate(80);
                let mut drop = vec![false; self.icon_order.len()];
                for (_, i) in aged {
                    drop[i] = true;
                }
                let mut kept = Vec::with_capacity(self.icon_order.len() - 80);
                for (i, k) in self.icon_order.drain(..).enumerate() {
                    if drop[i] {
                        self.icons.remove(&k);
                        self.icon_used.remove(&k);
                    } else {
                        kept.push(k);
                    }
                }
                self.icon_order = kept;
            }
            self.icon_order.push(key.clone());
        }
        self.icon_tick += 1;
        self.icon_used.insert(key.clone(), self.icon_tick);
        self.icons.insert(key, bmp);
    }

    fn format(&mut self, size: u32, bold: bool, center: bool) -> Option<IDWriteTextFormat> {
        let key = (size, bold, center);
        if let Some(f) = self.formats.get(&key) {
            return Some(f.clone());
        }
        unsafe {
            let weight = if bold {
                DWRITE_FONT_WEIGHT_BOLD
            } else {
                DWRITE_FONT_WEIGHT_NORMAL
            };
            let f = self
                .dwrite
                .CreateTextFormat(
                    w!("Microsoft YaHei UI"),
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size as f32,
                    w!("zh-CN"),
                )
                .ok()?;
            if center {
                let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            }
            self.formats.insert(key, f.clone());
            Some(f)
        }
    }

    pub fn begin(&self) {
        unsafe {
            let c = self.pal.bg.d2();
            self.rt.BeginDraw();
            self.rt.Clear(Some(&c as *const D2D1_COLOR_F));
        }
    }

    pub fn end(&self) -> bool {
        unsafe { self.rt.EndDraw(None, None).is_ok() }
    }

    /// Wire the device-loss recovery into the frame loop.
    pub fn present(&mut self) {
        if !self.end() {
            self.recreate();
        }
    }

    pub fn fill(&self, r: D2D_RECT_F, c: Color) {
        if let Some(b) = self.brush(c) {
            unsafe { self.rt.FillRectangle(&r, &b) };
        }
    }

    pub fn round(&self, r: D2D_RECT_F, radius: f32, c: Color) {
        if let Some(b) = self.brush(c) {
            unsafe {
                let rr = D2D1_ROUNDED_RECT {
                    rect: r,
                    radiusX: radius,
                    radiusY: radius,
                };
                self.rt.FillRoundedRectangle(&rr, &b);
            }
        }
    }

    /// Straight line segment, used by the transfer-speed trend graph.
    pub fn line(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: Color, width: f32) {
        if let Some(b) = self.brush(c) {
            unsafe {
                self.rt.DrawLine(
                    Vector2 { X: x0, Y: y0 },
                    Vector2 { X: x1, Y: y1 },
                    &b,
                    width,
                    None,
                );
            }
        }
    }

    /// Hairline border that follows the fill it belongs to. Every card in the
    /// app is a rounded rectangle, so a square `DrawRectangle` border would
    /// leave four little right-angle corners sticking out past the fill —
    /// which reads as a stray frame around the card.
    pub fn outline(&self, r: D2D_RECT_F, radius: f32, c: Color, width: f32) {
        if let Some(b) = self.brush(c) {
            unsafe {
                let rr = D2D1_ROUNDED_RECT {
                    rect: r,
                    radiusX: radius,
                    radiusY: radius,
                };
                self.rt.DrawRoundedRectangle(&rr, &b, width, None);
            }
        }
    }

    /// Vertical two-stop gradient. The brush lives in unit space, so moving or
    /// resizing the rectangle never needs a new brush — just a new transform.
    pub fn vgradient(&self, r: D2D_RECT_F, radius: f32, top: Color, bottom: Color) {
        let Some(brush) = self.gradient(top, bottom) else {
            self.round(r, radius, bottom);
            return;
        };
        let h = (r.bottom - r.top).max(0.001);
        let m = Matrix3x2 {
            M11: 1.0,
            M12: 0.0,
            M21: 0.0,
            M22: h,
            M31: r.left,
            M32: r.top,
        };
        unsafe {
            brush.SetTransform(&m);
            let rr = D2D1_ROUNDED_RECT {
                rect: r,
                radiusX: radius,
                radiusY: radius,
            };
            self.rt.FillRoundedRectangle(&rr, &brush);
        }
    }

    fn gradient(&self, top: Color, bottom: Color) -> Option<ID2D1LinearGradientBrush> {
        let top = Color(
            quantize_channel(top.0),
            quantize_channel(top.1),
            quantize_channel(top.2),
            quantize_channel(top.3),
        );
        let bottom = Color(
            quantize_channel(bottom.0),
            quantize_channel(bottom.1),
            quantize_channel(bottom.2),
            quantize_channel(bottom.3),
        );
        let key = (top.key(), bottom.key());
        if let Some(g) = self.gradients.borrow().get(&key) {
            return Some(g.clone());
        }
        unsafe {
            let stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: top.d2(),
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: bottom.d2(),
                },
            ];
            let coll = self
                .rt
                .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
                .ok()?;
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: Vector2 { X: 0.0, Y: 0.0 },
                endPoint: Vector2 { X: 0.0, Y: 1.0 },
            };
            let brush = self
                .rt
                .CreateLinearGradientBrush(&props, None, &coll)
                .ok()?;
            let mut map = self.gradients.borrow_mut();
            // Palette gradients are re-created on demand, so a hard reset is
            // safe and keeps long hover sessions from growing without bound.
            if map.len() >= 256 {
                map.clear();
            }
            map.insert(key, brush.clone());
            Some(brush)
        }
    }

    /// Offset every following primitive; paired with `reset_transform`. Used
    /// for the short slide that plays when the user changes page.
    pub fn translate(&self, x: f32, y: f32) {
        let m = Matrix3x2 {
            M11: 1.0,
            M12: 0.0,
            M21: 0.0,
            M22: 1.0,
            M31: x,
            M32: y,
        };
        unsafe { self.rt.SetTransform(&m) };
    }

    pub fn reset_transform(&self) {
        let m = Matrix3x2 {
            M11: 1.0,
            M12: 0.0,
            M21: 0.0,
            M22: 1.0,
            M31: 0.0,
            M32: 0.0,
        };
        unsafe { self.rt.SetTransform(&m) };
    }

    /// Clip scrolling content to the content pane so long descriptions can
    /// never paint over the header, navigation or status bar.
    pub fn push_clip(&self, r: D2D_RECT_F) {
        unsafe {
            self.rt.PushAxisAlignedClip(&r, D2D1_ANTIALIAS_MODE_ALIASED);
        }
    }

    pub fn pop_clip(&self) {
        unsafe {
            self.rt.PopAxisAlignedClip();
        }
    }

    /// Exact line height for a style, measured with a mixed Latin/CJK probe so
    /// font fallback metrics are included.
    pub fn line_h(&mut self, size: u32, bold: bool) -> f32 {
        if let Some(&h) = self.line_heights.get(&(size, bold)) {
            return h;
        }
        let fallback = size as f32 * 1.35;
        let h = (|| {
            let f = self.format(size, bold, false)?;
            let probe: Vec<u16> = "Ag中文".encode_utf16().collect();
            let l = unsafe {
                self.dwrite
                    .CreateTextLayout(&probe, &f, 10000.0, 10000.0)
                    .ok()?
            };
            let mut m = DWRITE_TEXT_METRICS::default();
            unsafe { l.GetMetrics(&mut m).ok()? };
            Some(m.height.max(1.0))
        })()
        .unwrap_or(fallback);
        self.line_heights.insert((size, bold), h);
        h
    }

    fn ellipsis_sign(&mut self, size: u32, bold: bool) -> Option<IDWriteInlineObject> {
        if let Some(s) = self.ellipsis.get(&(size, bold)) {
            return Some(s.clone());
        }
        let f = self.format(size, bold, false)?;
        let sign = unsafe { self.dwrite.CreateEllipsisTrimmingSign(&f).ok()? };
        self.ellipsis.insert((size, bold), sign.clone());
        Some(sign)
    }

    /// Shape text once and reuse it. `wrap = false` guarantees a single line
    /// with a real ellipsis; `wrap = true` uses DirectWrite's own line breaker
    /// and clips to `lines` with an ellipsis on the last visible line.
    fn layout_for(&mut self, key: LayoutKey) -> Option<TextLayout> {
        if let Some(t) = self.layouts.get(&key) {
            return Some(t.clone());
        }
        let width = key.layout_width();
        let f = self.format(key.size, key.bold, false)?;
        let sign = self.ellipsis_sign(key.size, key.bold)?;
        let lh = self.line_h(key.size, key.bold);
        let text: Vec<u16> = key.text.encode_utf16().collect();
        let max_h = if key.wrap && key.lines > 0 {
            lh * key.lines as f32
        } else {
            1_000_000.0
        };
        let l = unsafe { self.dwrite.CreateTextLayout(&text, &f, width, max_h).ok()? };
        let tl = unsafe {
            let _ = l.SetWordWrapping(if key.wrap {
                DWRITE_WORD_WRAPPING_WRAP
            } else {
                DWRITE_WORD_WRAPPING_NO_WRAP
            });
            if key.center {
                let _ = l.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            }
            let trimming = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                delimiter: 0,
                delimiterCount: 0,
            };
            let _ = l.SetTrimming(&trimming, &sign);
            let mut m = DWRITE_TEXT_METRICS::default();
            let _ = l.GetMetrics(&mut m);
            TextLayout {
                layout: l,
                height: m.height.max(0.0),
                width: m.width,
                line_h: lh,
            }
        };
        // Bounded cache: a generational clear is cheap and avoids unbounded
        // growth from status strings that change on every progress tick.
        if self.layouts.len() >= 1024 {
            self.layouts.clear();
        }
        self.layouts.insert(key, tl.clone());
        Some(tl)
    }

    /// Exact rendered width of a single line (used to size chips/badges).
    pub fn measure_width(&mut self, s: &str, size: u32, bold: bool) -> f32 {
        let key = LayoutKey::new(s, 100_000.0, size, bold, false, false, 0);
        self.layout_for(key).map(|t| t.width).unwrap_or(0.0)
    }

    /// Exact rendered height of wrapped text, before drawing anything.
    pub fn measure_height(
        &mut self,
        s: &str,
        width: f32,
        size: u32,
        bold: bool,
        lines: u32,
    ) -> f32 {
        let key = LayoutKey::new(s, width, size, bold, false, true, lines);
        self.layout_for(key).map(|t| t.height).unwrap_or(0.0)
    }

    fn draw_layout(&self, t: &TextLayout, x: f32, y: f32, c: Color) {
        let Some(b) = self.brush(c) else { return };
        unsafe {
            self.rt.DrawTextLayout(
                Vector2 { X: x, Y: y },
                &t.layout,
                &b,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
        }
    }

    /// Single-line label. Never wraps, never overlaps the next element, and
    /// always ends in a real ellipsis when it does not fit.
    pub fn text(&mut self, s: &str, r: D2D_RECT_F, size: u32, bold: bool, c: Color) {
        self.label(s, r, size, bold, c, false);
    }

    pub fn center_text(&mut self, s: &str, r: D2D_RECT_F, size: u32, bold: bool, c: Color) {
        self.label(s, r, size, bold, c, true);
    }

    /// Centred icon glyph from Segoe MDL2 Assets, which ships with Windows 10
    /// and 11. Icons are glyphs rather than bitmaps, so they take the current
    /// palette colour and stay sharp at every DPI.
    pub fn icon(&mut self, glyph: char, r: D2D_RECT_F, size: u32, c: Color) {
        if r.right <= r.left || r.bottom <= r.top {
            return;
        }
        // Same glyph at the same size in a same-sized box: shape it once. The
        // rect is rounded because a card slides by whole device pixels and a
        // sub-pixel change would otherwise miss the cache every frame.
        let key = (
            glyph as u32,
            size,
            (r.right - r.left).round() as u32,
            (r.bottom - r.top).round() as u32,
        );
        if !self.icon_layouts.contains_key(&key) {
            let Some(f) = self.icon_format(size) else {
                return;
            };
            let mut buf = [0u16; 2];
            let units = glyph.encode_utf16(&mut buf);
            let Ok(l) = (unsafe {
                self.dwrite
                    .CreateTextLayout(units, &f, key.2 as f32, key.3 as f32)
            }) else {
                return;
            };
            if self.icon_layouts.len() >= 256 {
                self.icon_layouts.clear();
            }
            self.icon_layouts.insert(
                key,
                TextLayout {
                    layout: l,
                    height: key.3 as f32,
                    width: key.2 as f32,
                    line_h: 0.0,
                },
            );
        }
        let Some(l) = self.icon_layouts.get(&key).cloned() else {
            return;
        };
        let Some(b) = self.brush(c) else { return };
        unsafe {
            self.rt.DrawTextLayout(
                Vector2 {
                    X: r.left,
                    Y: r.top,
                },
                &l.layout,
                &b,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
        }
    }

    fn icon_format(&mut self, size: u32) -> Option<IDWriteTextFormat> {
        if let Some(f) = self.icon_fmts.get(&size) {
            return Some(f.clone());
        }
        unsafe {
            let f = self
                .dwrite
                .CreateTextFormat(
                    w!("Segoe MDL2 Assets"),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size as f32,
                    w!("en-US"),
                )
                .ok()?;
            let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            self.icon_fmts.insert(size, f.clone());
            Some(f)
        }
    }

    pub fn label(&mut self, s: &str, r: D2D_RECT_F, size: u32, bold: bool, c: Color, center: bool) {
        if s.is_empty() || r.right <= r.left || r.bottom <= r.top {
            return;
        }
        let key = LayoutKey::new(s, r.right - r.left, size, bold, center, false, 0);
        let Some(t) = self.layout_for(key) else {
            return;
        };
        let y = r.top + ((r.bottom - r.top) - t.line_h).max(0.0) * 0.5;
        self.draw_layout(&t, r.left, y, c);
    }

    /// Multi-line paragraph. DirectWrite performs the wrapping, so the height
    /// returned is the truth — callers can reserve exactly that much space and
    /// the following section can never be painted underneath the text.
    pub fn paragraph(
        &mut self,
        s: &str,
        r: D2D_RECT_F,
        size: u32,
        bold: bool,
        c: Color,
        lines: u32,
    ) -> f32 {
        let width = r.right - r.left;
        if s.is_empty() || width <= 0.0 {
            return 0.0;
        }
        let key = LayoutKey::new(s, width, size, bold, false, true, lines);
        let Some(t) = self.layout_for(key) else {
            return 0.0;
        };
        let h = t.height;
        self.draw_layout(&t, r.left, r.top, c);
        h
    }

    pub fn bitmap(&mut self, key: &str, r: D2D_RECT_F) -> bool {
        if let Some(bmp) = self.icons.get(key) {
            // Stamp the draw so eviction keeps whatever is on screen.
            self.icon_tick += 1;
            let tick = self.icon_tick;
            self.icon_used.insert(key.to_string(), tick);
            let bmp = bmp.clone();
            unsafe {
                self.rt.DrawBitmap(
                    &bmp,
                    Some(&r as *const D2D_RECT_F),
                    1.0,
                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                    None,
                );
            }
            true
        } else {
            false
        }
    }

    /// Decode PNG/JPEG bytes through WIC into a premultiplied BGRA D2D bitmap.
    pub fn decode_icon(&self, bytes: &[u8]) -> Option<ID2D1Bitmap> {
        let px = decode_pixels(bytes, self.icon_cap_px())?;
        self.bitmap_from_pixels(&px)
    }

    /// Upload raw pixels on the render thread: the expensive WIC decode
    /// already happened on a worker, so only the GPU upload remains.
    pub fn upload_icon(&mut self, key: String, px: &DecodedIcon) -> bool {
        match self.bitmap_from_pixels(px) {
            Some(bmp) => {
                self.put_icon(key, bmp);
                true
            }
            None => false,
        }
    }

    /// Turn decoded pixels into a D2D bitmap. Must run on the render thread —
    /// `CreateBitmap` belongs to the device — but is near-instant.
    fn bitmap_from_pixels(&self, px: &DecodedIcon) -> Option<ID2D1Bitmap> {
        unsafe {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            let bmp = self
                .rt
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: px.width,
                        height: px.height,
                    },
                    None,
                    0,
                    &props,
                )
                .ok()?;
            bmp.CopyFromMemory(None, px.buf.as_ptr() as *const c_void, px.stride)
                .ok()?;
            Some(bmp)
        }
    }
}

/// Raw premultiplied BGRA pixels, decoded off the UI thread so a fully cached
/// cold start does not serialize ~850 WIC decodes through the message pump —
/// that staggered popping is what read as "icons reload every launch".
pub struct DecodedIcon {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub buf: Vec<u8>,
}

/// WIC decode-to-pixels, usable from any thread: the factory is created per
/// call on an MTA-initialized worker, and nothing here touches the render
/// target. `cap_px` bounds the larger side (see [`icon_cap_for`]).
pub fn decode_pixels(bytes: &[u8], cap_px: u32) -> Option<DecodedIcon> {
    unsafe {
        // Worker threads have no COM apartment; MTA fits fire-and-forget use
        // and a balancing CoUninitialize on thread exit adds nothing.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = wic.CreateStream().ok()?;
        stream.InitializeFromMemory(bytes).ok()?;
        let istream: IStream = stream.cast().ok()?;
        let decoder = wic
            .CreateDecoderFromStream(&istream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let frame_src: IWICBitmapSource = frame.cast().ok()?;
        let mut raw_w = 0u32;
        let mut raw_h = 0u32;
        frame_src.GetSize(&mut raw_w, &mut raw_h).ok()?;
        if raw_w == 0 || raw_h == 0 || raw_w > 4096 || raw_h > 4096 {
            return None;
        }
        // Downscale before uploading to the GPU so a 2048x2048 GIF cannot
        // eat 16 MB of VRAM, and so the cache holds only what the current
        // display actually draws (see `icon_cap_px`).
        let (tw, th) = if raw_w.max(raw_h) > cap_px {
            let s = cap_px as f32 / raw_w.max(raw_h) as f32;
            (
                (raw_w as f32 * s).ceil() as u32,
                (raw_h as f32 * s).ceil() as u32,
            )
        } else {
            (raw_w, raw_h)
        };
        let scaled: Option<IWICBitmapSource> = if (tw, th) != (raw_w, raw_h) {
            let scaler = wic.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(
                    &frame_src,
                    tw.max(1),
                    th.max(1),
                    WICBitmapInterpolationModeFant,
                )
                .ok()?;
            Some(scaler.cast().ok()?)
        } else {
            None
        };
        let source: &IWICBitmapSource = scaled.as_ref().unwrap_or(&frame_src);
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(
            source,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )
        .ok()?;
        let src: IWICBitmapSource = conv.cast().ok()?;
        let mut width = 0u32;
        let mut height = 0u32;
        src.GetSize(&mut width, &mut height).ok()?;
        if width == 0 || height == 0 {
            return None;
        }
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        src.CopyPixels(std::ptr::null(), stride, &mut buf).ok()?;
        Some(DecodedIcon {
            width,
            height,
            stride,
            buf,
        })
    }
}

/// Pixel cap for a decoded logo at a given DPI scale.
///
/// 96 DIP is the largest a logo is ever drawn at (the detail hero; cards are
/// 64), so that is the ceiling in DIPs. Rounded up because D2D maps DIPs to
/// physical pixels by multiplying, and clamped so a bogus scale can neither
/// shrink the cap below a usable icon nor let a 2048 px source through.
fn icon_cap_for(scale: f32) -> u32 {
    ((96.0 * scale).ceil() as u32).clamp(48, 256)
}

/// Read the Windows light/dark preference.
pub fn system_dark() -> bool {
    use windows::Win32::System::Registry::*;
    use windows::core::HSTRING;
    unsafe {
        let mut key = HKEY::default();
        let sub = HSTRING::from(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        if RegOpenKeyExW(HKEY_CURRENT_USER, &sub, None, KEY_READ, &mut key).is_err() {
            return false;
        }
        let name = HSTRING::from("AppsUseLightTheme");
        let mut data: u32 = 1;
        let mut size = std::mem::size_of::<u32>() as u32;
        let mut kind = REG_VALUE_TYPE(0);
        let r = RegQueryValueExW(
            key,
            &name,
            None,
            Some(&mut kind),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut size),
        );
        let _ = RegCloseKey(key);
        r.is_ok() && data == 0
    }
}

/// The user's Windows accent colour, as stored by the personalisation page.
///
/// `HKCU\Software\Microsoft\Windows\DWM\AccentColor` is a DWORD in `0xAABBGGRR`
/// order — the blue channel sits in the low byte, not the high one. Windows
/// rewrites it both for a hand-picked colour and for "automatic" (wallpaper)
/// accents, and broadcasts `WM_SETTINGCHANGE` afterwards, which is what lets
/// the window follow live. `None` means the value is absent or all-zero, and
/// the caller keeps the brand blue.
pub fn system_accent() -> Option<Color> {
    use windows::Win32::System::Registry::*;
    use windows::core::HSTRING;
    unsafe {
        let mut key = HKEY::default();
        let sub = HSTRING::from(r"SOFTWARE\Microsoft\Windows\DWM");
        if RegOpenKeyExW(HKEY_CURRENT_USER, &sub, None, KEY_READ, &mut key).is_err() {
            return None;
        }
        let name = HSTRING::from("AccentColor");
        let mut data: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let mut kind = REG_VALUE_TYPE(0);
        let r = RegQueryValueExW(
            key,
            &name,
            None,
            Some(&mut kind),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut size),
        );
        let _ = RegCloseKey(key);
        if r.is_err() || size < 4 || data == 0 {
            return None;
        }
        Some(Color(
            (data & 0xFF) as f32 / 255.0,
            ((data >> 8) & 0xFF) as f32 / 255.0,
            ((data >> 16) & 0xFF) as f32 / 255.0,
            1.0,
        ))
    }
}

/// Is Windows running a high-contrast theme right now?
///
/// `SystemParametersInfoW(SPI_GETHIGHCONTRAST, …)` is the documented switch;
/// the registry's `HighContrast` values are a cache of the same setting and
/// can lag behind the accessibility dialog.
pub fn system_high_contrast() -> bool {
    use windows::Win32::UI::Accessibility::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let mut hc = HIGHCONTRASTW {
            cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
            ..Default::default()
        };
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            Some(&mut hc as *mut HIGHCONTRASTW as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
            && hc.dwFlags.0 & HCF_HIGHCONTRASTON.0 != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The logo cap must track the display: exact at 100/125/150/200 %, never
    /// so small that the 96 DIP hero gets upscaled, never so large that a
    /// huge source lands on the GPU unshrunk.
    #[test]
    fn icon_cap_follows_the_dpi_scale() {
        assert_eq!(icon_cap_for(1.0), 96);
        assert_eq!(icon_cap_for(1.25), 120);
        assert_eq!(icon_cap_for(1.5), 144);
        assert_eq!(icon_cap_for(2.0), 192);
        // A 96 DIP hero drawn at this scale must never need more pixels.
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            assert!(icon_cap_for(scale) as f32 >= 96.0 * scale);
        }
        assert_eq!(icon_cap_for(0.5), 48);
        assert_eq!(icon_cap_for(9.0), 256);
    }

    #[test]
    fn channel_quantization_collapses_easing_steps() {
        assert_eq!(
            super::quantize_channel(0.5001),
            super::quantize_channel(0.5078)
        );
        assert_eq!(super::quantize_channel(-1.0), 0.0);
        assert_eq!(super::quantize_channel(2.0), 1.0);
    }

    /// Every screen puts body text on a card and labels on accent fills
    /// (primary buttons, active chips, the logo). Both pairs must clear WCAG
    /// AA, and body text should stay comfortably above it.
    #[test]
    fn palette_text_is_readable_on_its_backgrounds() {
        for dark in [false, true] {
            let p = palette(dark);
            let pairs = [
                ("on_accent/accent", contrast(p.on_accent, p.accent), 4.5),
                ("text/card", contrast(p.text, p.card), 7.0),
                ("sub/card", contrast(p.sub, p.card), 4.5),
            ];
            for (name, ratio, min) in pairs {
                assert!(
                    ratio >= min,
                    "{name} in dark={dark} is {ratio:.2}:1, below {min}:1"
                );
            }
        }
    }

    /// The Windows accent picker accepts anything, including white, black and
    /// fluorescent yellow. Whatever it sends back must still leave the label
    /// readable and the fill visible against the page.
    #[test]
    fn arbitrary_windows_accents_stay_legible() {
        let picks = [
            Color(0.0, 0.47, 0.83, 1.0), // the Windows default blue
            Color(1.0, 0.0, 1.0, 1.0),   // magenta
            Color(1.0, 0.84, 0.0, 1.0),  // gold
            Color(0.0, 0.0, 0.0, 1.0),   // black
            Color(1.0, 1.0, 1.0, 1.0),   // white
        ];
        for dark in [false, true] {
            for pick in picks {
                let p = palette_with(dark, Some(pick), false);
                let ink = contrast(p.on_accent, p.accent);
                assert!(
                    ink >= 4.5,
                    "on_accent/accent for {pick:?} dark={dark} is {ink:.2}:1"
                );
                let fill = contrast(p.accent, p.bg);
                assert!(
                    fill >= 1.9,
                    "accent/bg for {pick:?} dark={dark} is {fill:.2}:1"
                );
            }
        }
    }

    /// High contrast is not a theme: every surface comes from the system set,
    /// and secondary text is not greyed out.
    #[test]
    fn high_contrast_ignores_the_brand_palette() {
        let p = palette_with(true, Some(Color(1.0, 0.0, 0.0, 1.0)), true);
        assert_eq!(p.sub.key(), p.text.key());
        assert_eq!(p.border.key(), p.text.key());
        assert_eq!(p.accent_soft.key(), p.subtle.key());
        assert_eq!(p.danger.key(), p.text.key());
    }

    /// A colour that already works is not nudged: the default blue in the
    /// light palette must come back unchanged, so "跟随系统" on a stock
    /// Windows install looks exactly like the brand blue did.
    #[test]
    fn a_fitting_accent_is_left_alone() {
        let pick = Color(0.145, 0.388, 0.898, 1.0);
        let p = palette_with(false, Some(pick), false);
        assert_eq!(p.accent.key(), pick.key());
    }

    /// Three neutral planes, ordered by luminance: the content background is
    /// darkest, the sidebar sits one step above it, and a card is the lightest.
    /// Without this the page reads as one flat sheet of the same grey.
    #[test]
    fn neutrals_step_from_bg_to_sidebar_to_card() {
        let p = palette(false);
        assert!(luminance(p.bg) < luminance(p.sidebar));
        assert!(luminance(p.sidebar) < luminance(p.card));
        assert!(luminance(p.well) < luminance(p.bg));

        let d = palette(true);
        assert!(luminance(d.bg) < luminance(d.sidebar));
        assert!(luminance(d.sidebar) < luminance(d.card));
        assert!(luminance(d.well) < luminance(d.bg));
    }
}
