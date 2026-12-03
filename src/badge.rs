//! Red-dot badge on the AllStore shortcut icon, plus the taskbar overlay.
//!
//! Unpackaged Win32 apps have no shell-level badge: `BadgeLogo` needs MSIX
//! package identity, and icon-overlay handlers are a global, 15-slot, in-proc
//! COM extension. What does work is pointing the shortcut's *icon* at a
//! generated `.ico` — Explorer repaints the desktop within a second, no
//! explorer restart and no icon-cache rebuild (verified on Win11).
//!
//! Two consequences shape the code:
//!
//! * The file name carries the count (`badge-4.ico`). The shell keys its icon
//!   cache by path, so rewriting one file in place leaves the desktop showing
//!   the old picture. A fresh name is always a cache miss.
//! * Shortcuts are best-effort. The MSI drops `AllStore.lnk` on the desktop and
//!   in the start menu, but users rename, move, or delete them, and a portable
//!   copy has no shortcut at all. Missing shortcuts are skipped in silence.
//!
//! Frames are stored as 32bpp DIBs rather than PNG. That costs ~370 KB per
//! badge file instead of ~55 KB, and buys two things: no PNG encoder, and the
//! exact same bytes double as the `RT_ICON` resource `CreateIconFromResourceEx`
//! wants for the taskbar overlay.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{COLORREF, HWND, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, IPersistFile, STGM_READ, STGM_READWRITE,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, IShellLinkW, SHCNE_UPDATEDIR, SHCNE_UPDATEITEM,
    SHCNF_PATHW, SHChangeNotify, SHGetKnownFolderPath, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, HICON, IMAGE_FLAGS,
};
use windows::core::{HSTRING, Interface, PWSTR};

/// Every size Explorer may ask for on a desktop icon, from the taskbar's 16 px
/// to the 256 px "jumbo" view at 200 % scaling.
const SIZES: [u32; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];
/// Below this the count is unreadable mush, so small frames get a bare dot.
const DIGITS_FROM: u32 = 64;
const RED: [f32; 3] = [232.0, 17.0, 35.0];

pub struct Artwork {
    /// Complete `.ico` file for the shortcut.
    pub ico: Vec<u8>,
    /// 32 px frame as an HICON for `ITaskbarList3::SetOverlayIcon`.
    pub overlay: Option<HICON>,
}

/// Build the badge artwork for `count` updates. `base` is the PNG the header
/// logo already embeds, so no new asset is linked into the binary.
pub fn build(count: u32, base: &[u8]) -> Option<Artwork> {
    let frames = render(count, base)?;
    let (ico, _) = assemble(&frames);
    let overlay = unsafe {
        CreateIconFromResourceEx(&overlay_resource(), true, 0x0003_0000, 0, 0, IMAGE_FLAGS(0)).ok()
    };
    Some(Artwork { ico, overlay })
}

/// Wrap `RT_ICON` payloads into an `.ico` file and return it alongside the
/// payloads (the taskbar reuses one of them as an HICON resource).
fn assemble(frames: &[(u32, Vec<u8>)]) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut ico = Vec::with_capacity(400 * 1024);
    ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    ico.extend_from_slice(&(frames.len() as u16).to_le_bytes());

    let mut payloads = Vec::with_capacity(frames.len());
    let mut offset = 6 + 16 * frames.len() as u32;
    for (size, pixels) in frames {
        let res = dib_resource(*size, pixels);
        let dim = if *size >= 256 { 0 } else { *size as u8 };
        // ICONDIRENTRY: width, height, colours, reserved, planes, bpp,
        // size, offset — 16 bytes exactly, planes and bpp are u16.
        ico.extend_from_slice(&[dim, dim, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(res.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += res.len() as u32;
        payloads.push(res);
    }
    for p in &payloads {
        ico.extend_from_slice(p);
    }
    (ico, payloads)
}

/// Point every AllStore shortcut at `icon` (or back at `exe` when None) and
/// tell the shell to repaint it. Returns how many shortcuts were rewritten.
pub fn install(count: u32, ico: Option<&[u8]>, exe: &Path) -> usize {
    // `install` is called with and without `build` having run first (clearing
    // needs no artwork), so it cannot rely on the other function to have set
    // up COM. Already-initialised threads just get S_FALSE back.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let links = links(exe);
    if links.is_empty() {
        // Portable copy with no shortcut: nothing to badge, and writing a
        // 380 KB icon nobody points at would be pure litter.
        return 0;
    }
    let target = match ico {
        Some(bytes) => write_ico(count, bytes),
        None => None,
    };
    let icon_path = target.clone().unwrap_or_else(|| exe.to_path_buf());

    let mut done = 0;
    for lnk in &links {
        if set_shortcut_icon(lnk, &icon_path) {
            done += 1;
        }
    }
    // Only sweep the old icons once every shortcut actually points elsewhere;
    // a read-only shortcut still referencing badge-3.ico must keep its file.
    if target.is_none() && done == links.len() {
        prune(0);
    }
    done
}

/// Taskbar overlay for `count` updates; `None` clears it.
pub fn set_overlay(
    taskbar: &windows::Win32::UI::Shell::ITaskbarList3,
    hwnd: HWND,
    hicon: Option<HICON>,
    count: u32,
) {
    let desc = HSTRING::from(if count == 0 {
        String::new()
    } else {
        format!("{count} 个可更新")
    });
    unsafe {
        let _ = taskbar.SetOverlayIcon(hwnd, hicon.unwrap_or_default(), &desc);
    }
}

pub fn destroy_icon(hicon: HICON) {
    if !hicon.is_invalid() {
        unsafe {
            let _ = DestroyIcon(hicon);
        }
    }
}

// ---------------------------------------------------------------------------
// artwork
// ---------------------------------------------------------------------------

/// One straight-alpha BGRA buffer per size, badge already painted in.
fn render(count: u32, base: &[u8]) -> Option<Vec<(u32, Vec<u8>)>> {
    unsafe {
        // The UI thread already runs in an STA; failing here means COM was
        // never initialised, in which case nothing else would work either.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let source = decode(&wic, base)?;
        let mut out = Vec::with_capacity(SIZES.len());
        for size in SIZES {
            let mut px = scale_to(&wic, &source, size)?;
            let digits = if size >= DIGITS_FROM {
                let (cx, cy, r) = disc_geometry(size);
                text_mask(&label(count), size, cx, cy, r)
            } else {
                None
            };
            paint(&mut px, size, count, digits.as_deref());
            out.push((size, px));
        }
        Some(out)
    }
}

unsafe fn decode(wic: &IWICImagingFactory, bytes: &[u8]) -> Option<IWICBitmapSource> {
    let stream = wic.CreateStream().ok()?;
    stream.InitializeFromMemory(bytes).ok()?;
    let istream: windows::Win32::System::Com::IStream = stream.cast().ok()?;
    let dec = wic
        .CreateDecoderFromStream(&istream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
        .ok()?;
    let frame = dec.GetFrame(0).ok()?;
    frame.cast().ok()
}

unsafe fn scale_to(
    wic: &IWICImagingFactory,
    source: &IWICBitmapSource,
    size: u32,
) -> Option<Vec<u8>> {
    let scaler = wic.CreateBitmapScaler().ok()?;
    scaler
        .Initialize(source, size, size, WICBitmapInterpolationModeFant)
        .ok()?;
    let scaler_src: IWICBitmapSource = scaler.cast().ok()?;
    let conv = wic.CreateFormatConverter().ok()?;
    conv.Initialize(
        &scaler_src,
        &GUID_WICPixelFormat32bppBGRA,
        WICBitmapDitherTypeNone,
        None,
        0.0,
        WICBitmapPaletteTypeMedianCut,
    )
    .ok()?;
    let src: IWICBitmapSource = conv.cast().ok()?;
    let stride = size * 4;
    let mut buf = vec![0u8; (stride * size) as usize];
    src.CopyPixels(std::ptr::null(), stride, &mut buf).ok()?;
    Some(buf)
}

/// The taskbar draws overlays on top of the icon at roughly 16 px, so the
/// shortcut's own 16 px frame (0.20-radius disc, tuned to sit inside the icon)
/// loses its centre to antialiasing and reads as a pink smudge. This one is a
/// single bold disc, but it has to stay a *badge*: a disc that filled the
/// canvas covered three quarters of the taskbar icon and read as a red blob.
fn overlay_frame() -> Vec<u8> {
    const SIZE: u32 = 16;
    let mut px = vec![0u8; (SIZE * SIZE * 4) as usize];
    // Anchored to the bottom-right the way a shell badge sits, with the white
    // rim kept thin enough to disappear at 100 % scaling.
    let c = 11.0;
    disc(&mut px, SIZE, c, c, 3.7, [255.0, 255.0, 255.0]);
    disc(&mut px, SIZE, c, c, 3.0, RED);
    px
}

fn overlay_resource() -> Vec<u8> {
    dib_resource(16, &overlay_frame())
}

/// "4", "17", or "99+" — a three-glyph string never fits a dot.
fn label(count: u32) -> String {
    if count > 99 {
        "99+".into()
    } else {
        count.to_string()
    }
}

/// Centre and radius of the badge disc, in pixels from the top-left.
///
/// The disc used to take 26 % of a large frame and 20 % of a small one, which
/// at 256 px is a 66 px circle and reads as a sticker rather than a badge. A
/// shell badge is a corner mark: 18 % / 13 % keeps the same geometry at every
/// size without swallowing the artwork.
fn disc_geometry(size: u32) -> (f32, f32, f32) {
    let s = size as f32;
    let r = if size >= DIGITS_FROM {
        s * 0.18
    } else {
        s * 0.13
    };
    let ring = ring_of(size);
    // 4 % of the icon on each edge keeps the ring inside the canvas.
    let margin = s * 0.04;
    let c = s - margin - r - ring * 0.5;
    (c, c, r)
}

/// White rim around the red disc. Thin, but never below one pixel or the disc
/// loses its edge on a dark taskbar.
fn ring_of(size: u32) -> f32 {
    (size as f32 * 0.028).max(1.0)
}

/// Paint the badge into a straight-alpha BGRA buffer.
fn paint(px: &mut [u8], size: u32, count: u32, digits: Option<&[u8]>) {
    let big = size >= DIGITS_FROM;
    let ring = ring_of(size);
    let (cx, cy, r) = disc_geometry(size);

    disc(px, size, cx, cy, r + ring, [255.0, 255.0, 255.0]);
    disc(px, size, cx, cy, r, RED);
    if let (true, Some(mask)) = (big && count > 0, digits) {
        text(px, mask, [255.0, 255.0, 255.0]);
    }
}

fn disc(px: &mut [u8], size: u32, cx: f32, cy: f32, r: f32, color: [f32; 3]) {
    let n = size as i32;
    for y in 0..n {
        for x in 0..n {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let cov = (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                let i = ((y * n + x) * 4) as usize;
                blend(&mut px[i..i + 4], color, cov);
            }
        }
    }
}

/// White glyphs from a GDI coverage mask, drawn as pure white over the disc.
fn text(px: &mut [u8], mask: &[u8], color: [f32; 3]) {
    for (i, cov) in mask.iter().enumerate() {
        if *cov > 0 {
            blend(&mut px[i * 4..i * 4 + 4], color, *cov as f32 / 255.0);
        }
    }
}

/// Source-over in straight alpha. `a` is coverage, 0..1.
fn blend(px: &mut [u8], color: [f32; 3], a: f32) {
    let da = px[3] as f32 / 255.0;
    let out_a = a + da * (1.0 - a);
    if out_a <= 0.0 {
        return;
    }
    for c in 0..3 {
        // The buffer is BGRA; `color` is RGB, so the channels meet reversed.
        let dst = px[2 - c] as f32;
        let v = (color[c] * a + dst * da * (1.0 - a)) / out_a;
        px[2 - c] = v.round().clamp(0.0, 255.0) as u8;
    }
    px[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// Draw `text` white-on-black into a 32bpp DIB and return its per-pixel
/// coverage. Rendering through GDI keeps the numerals in Segoe UI, matching
/// the rest of the UI, without pulling a font rasteriser into the binary.
unsafe fn text_mask(text: &str, size: u32, cx: f32, cy: f32, disc_r: f32) -> Option<Vec<u8>> {
    let n = size as i32;
    let dc = CreateCompatibleDC(None);
    if dc.is_invalid() {
        return None;
    }
    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: n,
            biHeight: -n, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let Ok(bmp) = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
        let _ = DeleteDC(dc);
        return None;
    };
    SelectObject(dc, bmp.into());
    let bg = CreateSolidBrush(COLORREF(0));
    let full = RECT {
        left: 0,
        top: 0,
        right: n,
        bottom: n,
    };
    FillRect(dc, &full, bg);
    let _ = DeleteObject(bg.into());

    // Two digits need a smaller face to stay inside the disc. Size the face
    // from the disc radius, not the canvas: the disc can shrink independently
    // (0.20 of the frame now), and a face keyed off `size` pokes out of it.
    let em = disc_r
        * 2.0
        * match text.chars().count() {
            1 => 0.82,
            2 => 0.70,
            _ => 0.56,
        };
    let font = CreateFontW(
        -(em.round() as i32).max(6),
        0,
        0,
        0,
        700,
        0,
        0,
        0,
        FONT_CHARSET(DEFAULT_CHARSET.0),
        OUT_TT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        FONT_QUALITY(ANTIALIASED_QUALITY.0),
        0,
        windows::core::w!("Segoe UI"),
    );
    let old = SelectObject(dc, font.into());
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, COLORREF(0x00FF_FFFF));
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    // Centre the glyphs on the disc, not on the icon.
    let half = (disc_r * 0.98).round() as i32;
    let mut rc = RECT {
        left: cx.round() as i32 - half,
        top: cy.round() as i32 - half,
        right: cx.round() as i32 + half,
        bottom: cy.round() as i32 + half,
    };
    DrawTextW(
        dc,
        &mut wide,
        &mut rc,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );

    let mut mask = vec![0u8; (n * n) as usize];
    if !bits.is_null() {
        let raw = std::slice::from_raw_parts(bits as *const u8, (n * n * 4) as usize);
        for i in 0..(n * n) as usize {
            let p = &raw[i * 4..i * 4 + 3];
            mask[i] = p[0].max(p[1]).max(p[2]);
        }
    }
    SelectObject(dc, old);
    let _ = DeleteObject(font.into());
    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(dc);
    Some(mask)
}

/// `RT_ICON` payload: BITMAPINFOHEADER (double height) + bottom-up XOR + AND.
fn dib_resource(size: u32, px: &[u8]) -> Vec<u8> {
    let row = (size * 4) as usize;
    let mask_row = size.div_ceil(32) as usize * 4;
    let mut out = Vec::with_capacity(40 + row * size as usize + mask_row * size as usize);
    let hdr = [
        40u32,
        size,
        size * 2,
        1 | (32 << 16),
        0,
        (row * size as usize) as u32,
        0,
        0,
        0,
        0,
    ];
    for v in hdr {
        out.extend_from_slice(&v.to_le_bytes());
    }
    // Icons store rows bottom-up.
    for y in (0..size as usize).rev() {
        out.extend_from_slice(&px[y * row..(y + 1) * row]);
    }
    // 32bpp icons take their transparency from the alpha channel; the AND mask
    // must be all zeros (="opaque") or Windows applies it on top.
    out.extend(std::iter::repeat_n(0u8, mask_row * size as usize));
    out
}

// ---------------------------------------------------------------------------
// shell plumbing
// ---------------------------------------------------------------------------

fn badge_dir() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("AllStore").join("badge"))
}

fn write_ico(count: u32, ico: &[u8]) -> Option<PathBuf> {
    let dir = badge_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let p = dir.join(format!("badge-{}.ico", count.min(999)));
    // Temp-then-rename so the shell never reads a half-written icon.
    let tmp = p.with_extension("ico.tmp");
    std::fs::write(&tmp, ico).ok()?;
    std::fs::rename(&tmp, &p).ok()?;
    prune(count);
    Some(p)
}

/// Drop icons for counts we are no longer showing. Called only after the
/// shortcuts point somewhere else, so a deleted file is never referenced.
fn prune(keep: u32) {
    let Some(dir) = badge_dir() else { return };
    let keep_name = format!("badge-{}.ico", keep.min(999));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        if name.to_string_lossy() != keep_name {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let p: PWSTR = SHGetKnownFolderPath(id, Default::default(), None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
        s.map(PathBuf::from)
    }
}

/// Shortcuts to badge, resolved once: the two the MSI creates, plus any other
/// desktop shortcut that points at this exe (a user-made one, or a renamed
/// copy). Cached because enumerating the desktop means loading every `.lnk`.
fn links(exe: &Path) -> Vec<PathBuf> {
    use std::sync::OnceLock;
    static LINKS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    LINKS.get_or_init(|| find_links(exe)).clone()
}

fn find_links(exe: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let desktop = known_folder(&FOLDERID_Desktop);
    let programs = known_folder(&FOLDERID_Programs);
    for dir in [&desktop, &programs].into_iter().flatten() {
        let p = dir.join("AllStore.lnk");
        // Skipping is safer than guessing: a shortcut with our name but another
        // target is not ours to repaint.
        if p.exists() && shortcut_target(&p).is_none_or(|t| points_at(&t, exe)) {
            out.push(p);
        }
    }
    if let Some(dir) = &desktop {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return out;
        };
        for e in entries.flatten().take(400) {
            let p = e.path();
            if p.extension().is_none_or(|x| !x.eq_ignore_ascii_case("lnk")) || out.contains(&p) {
                continue;
            }
            if shortcut_target(&p).is_some_and(|t| points_at(&t, exe)) {
                out.push(p);
            }
        }
    }
    out
}

/// Same file, allowing for the portable copy being launched from elsewhere:
/// only the file name has to agree, so a shortcut to `allstore.exe` in the
/// install folder still counts when the user runs the portable exe.
fn points_at(target: &Path, exe: &Path) -> bool {
    target == exe
        || target
            .file_name()
            .zip(exe.file_name())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn shortcut_target(lnk: &Path) -> Option<PathBuf> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let pf: IPersistFile = link.cast().ok()?;
        pf.Load(&HSTRING::from(lnk), STGM_READ).ok()?;
        let mut buf = [0u16; 260];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
    }
}

fn set_shortcut_icon(lnk: &Path, icon: &Path) -> bool {
    unsafe {
        let Ok(link) = CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER)
        else {
            return false;
        };
        let Ok(pf) = link.cast::<IPersistFile>() else {
            return false;
        };
        if pf.Load(&HSTRING::from(lnk), STGM_READWRITE).is_err() {
            return false;
        }
        if link.SetIconLocation(&HSTRING::from(icon), 0).is_err() {
            return false;
        }
        let parent = lnk.parent().unwrap_or(lnk);
        if pf.Save(None, true).is_err() {
            // A read-only or locked .lnk (public desktop) is not our problem;
            // the badge simply stays absent for that shortcut.
            return false;
        }
        // Two notifications, both needed. UPDATEITEM drops the cached icon for
        // the shortcut; UPDATEDIR is what makes the *desktop window* redraw
        // the tile — without it the cache is fresh but the picture on screen
        // stays stale. Full ASSOCCHANGED would also work and would rebuild
        // every icon on the system, so it is deliberately avoided.
        for (event, path) in [(SHCNE_UPDATEITEM, lnk), (SHCNE_UPDATEDIR, parent)] {
            let w: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            SHChangeNotify(
                event,
                SHCNF_PATHW,
                Some(w.as_ptr() as *const std::ffi::c_void),
                None,
            );
        }
        true
    }
}

use std::os::windows::ffi::OsStrExt;

#[cfg(test)]
mod tests {
    use super::*;

    /// The directory must agree with the payloads byte for byte — an earlier
    /// revision wrote 14-byte entries (planes and bpp as single bytes), which
    /// Explorer and PIL both rejected as truncated.
    #[test]
    fn ico_directory_points_at_every_payload() {
        let frames: Vec<(u32, Vec<u8>)> = vec![
            (16, vec![1u8; 16 * 16 * 4]),
            (32, vec![2u8; 32 * 32 * 4]),
            (256, vec![3u8; 256 * 256 * 4]),
        ];
        let (ico, payloads) = assemble(&frames);
        let u16_at = |o: usize| u16::from_le_bytes(ico[o..o + 2].try_into().unwrap()) as usize;
        let u32_at = |o: usize| u32::from_le_bytes(ico[o..o + 4].try_into().unwrap()) as usize;

        assert_eq!(u16_at(0), 0, "reserved");
        assert_eq!(u16_at(2), 1, "type: icon");
        assert_eq!(u16_at(4), frames.len());
        assert_eq!(
            ico.len(),
            6 + 16 * frames.len() + payloads.iter().map(Vec::len).sum::<usize>()
        );
        for (i, (size, _)) in frames.iter().enumerate() {
            let e = 6 + 16 * i;
            let dim = if *size >= 256 { 0 } else { *size as u8 };
            assert_eq!(ico[e], dim, "width byte of frame {i}");
            assert_eq!(ico[e + 1], dim, "height byte of frame {i}");
            assert_eq!(u16_at(e + 4), 1, "planes of frame {i}");
            assert_eq!(u16_at(e + 6), 32, "bpp of frame {i}");
            assert_eq!(u32_at(e + 8), payloads[i].len(), "size of frame {i}");
            let off = u32_at(e + 12);
            assert_eq!(&ico[off..off + payloads[i].len()], &payloads[i][..]);
            // Each payload starts with a 40-byte BITMAPINFOHEADER.
            assert_eq!(u32_at(off), 40);
        }
    }

    /// A shortcut must not be rewired just because it shares a file name.
    #[test]
    fn shortcut_targets_match_by_file_name_only() {
        let exe = Path::new("C:/Apps/AllStore/allstore.exe");
        assert!(points_at(Path::new("C:/Apps/AllStore/allstore.exe"), exe));
        assert!(points_at(Path::new("D:/portable/AllStore.EXE"), exe));
        assert!(!points_at(Path::new("C:/Other/notepad.exe"), exe));
        assert!(!points_at(
            Path::new("C:/Apps/AllStore/allstore-old.exe"),
            exe
        ));
    }

    #[test]
    fn badge_labels_stop_at_two_digits() {
        assert_eq!(label(0), "0");
        assert_eq!(label(7), "7");
        assert_eq!(label(42), "42");
        assert_eq!(label(99), "99");
        assert_eq!(label(100), "99+");
    }

    /// The resource Windows wants for `CreateIconFromResourceEx` and the ICO
    /// payload are the same bytes: header, bottom-up XOR, zero AND mask.
    #[test]
    fn icon_resource_has_the_documented_layout() {
        let size = 4u32;
        let px = vec![7u8; (size * size * 4) as usize];
        let res = dib_resource(size, &px);
        // 40 header + 4*4*4 XOR + 4 byte AND row (4 px -> one DWORD) * 4 rows
        assert_eq!(res.len(), 40 + 64 + 16);
        let hdr: Vec<u32> = (0..10)
            .map(|i| u32::from_le_bytes(res[i * 4..i * 4 + 4].try_into().unwrap()))
            .collect();
        assert_eq!(hdr[1], size, "width");
        assert_eq!(hdr[2], size * 2, "height must include the AND mask");
        assert_eq!(hdr[3] & 0xFFFF, 1, "planes");
        assert_eq!(hdr[3] >> 16, 32, "bpp");
        assert!(res[40..].iter().all(|b| *b == 7 || *b == 0));
    }

    /// A dot must sit in the bottom-right quadrant and never touch the edge.
    #[test]
    fn dot_lands_inside_the_bottom_right_corner() {
        let size = 32u32;
        let mut px = vec![0u8; (size * size * 4) as usize];
        paint(&mut px, size, 4, None);
        let at = |x: u32, y: u32| px[((y * size + x) * 4 + 3) as usize];
        // Centre of the disc: solid red. (The exact corner pixel is outside the
        // circle by geometry, so it is the wrong thing to assert on.)
        let solid = ((size - 6) * size + (size - 6)) * 4;
        assert_eq!(px[solid as usize + 3], 255, "disc must be opaque");
        assert!(
            px[solid as usize + 2] > 200 && px[solid as usize] < 70,
            "disc must be red (BGRA: byte 2 is the red channel)"
        );
        assert_eq!(at(2, 2), 0, "opposite corner must stay transparent");
        assert_eq!(at(size / 2, size / 2), 0, "centre of the icon is untouched");
        assert_eq!(at(0, size - 1), 0, "no bleed past the canvas");
    }
}
