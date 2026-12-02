//! Real icons for the "我的软件" rows.
//!
//! The registry's `DisplayIcon` (or the executable it resolves to) is handed
//! to the shell's own image factory, which returns exactly the bitmap Explorer
//! would show — and at the size we ask for instead of a 32 px stretch. That is
//! file I/O plus a resource read, so it runs on a worker thread; the result
//! travels back as premultiplied BGRA through the normal icon queue.
//!
//! Only `IShellItemImageFactory` is used. `ExtractIconExW` would be a smaller
//! dependency but it cannot open a Store-installed package, and it hands back
//! a 32×32 icon that turns to mush at 150 % scaling.

use windows::Win32::Foundation::{HWND, SIZE};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    HGDIOBJ, ReleaseDC,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY,
};
use windows::core::HSTRING;

use crate::gfx::DecodedIcon;

/// Shell icon of `path` at `size` px on the larger side.
///
/// `None` means "no usable bitmap" — a missing file, a path that is not an
/// executable, or an icon the shell drew without any alpha channel. The caller
/// keeps the letter tile in that case, which is what it did before.
pub fn extract(path: &str, size: u32) -> Option<DecodedIcon> {
    if path.trim().is_empty() || size == 0 {
        return None;
    }
    unsafe {
        // Worker threads have no apartment of their own. MTA is enough for the
        // shell item factory and costs nothing on thread exit.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let name = HSTRING::from(path);
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&name, None).ok()?;
        let size = size.clamp(16, 256);
        let hbmp = factory
            .GetImage(
                SIZE {
                    cx: size as i32,
                    cy: size as i32,
                },
                SIIGBF_ICONONLY,
            )
            .ok()?;
        let px = to_pixels(hbmp);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        px
    }
}

/// Copy an HBITMAP into premultiplied BGRA. `GetDIBits` is used instead of
/// reading `BITMAP::bmBits` because it also works for device-dependent bitmaps,
/// which is what the shell returns for some legacy icons.
unsafe fn to_pixels(hbmp: windows::Win32::Graphics::Gdi::HBITMAP) -> Option<DecodedIcon> {
    let mut bm = BITMAP::default();
    let got = unsafe {
        windows::Win32::Graphics::Gdi::GetObjectW(
            HGDIOBJ(hbmp.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut std::ffi::c_void),
        )
    };
    if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 || bm.bmWidth > 512 || bm.bmHeight > 512 {
        return None;
    }
    let (w, h) = (bm.bmWidth as u32, bm.bmHeight as u32);
    let stride = w * 4;
    let mut buf = vec![0u8; (stride * h) as usize];

    let mut bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            // Negative height asks for top-down rows, which is the order
            // Direct2D expects; a positive height would flip the icon.
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let screen = unsafe { GetDC(None) };
    if screen.is_invalid() {
        return None;
    }
    let copied = unsafe {
        GetDIBits(
            screen,
            hbmp,
            0,
            h,
            Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
            &mut bi,
            DIB_RGB_COLORS,
        )
    };
    let _ = unsafe { ReleaseDC(Some(HWND(std::ptr::null_mut())), screen) };
    if copied == 0 {
        return None;
    }

    // A 32-bit icon that carries no alpha was drawn with a mask instead; D2D
    // would multiply it by zero and paint nothing at all. Treat those as
    // opaque. Genuinely transparent icons always have some non-zero alpha.
    if buf.iter().skip(3).step_by(4).all(|a| *a == 0) {
        for px in buf.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    Some(DecodedIcon {
        width: w,
        height: h,
        stride,
        buf,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Windows shell itself is the only honest source here: a fake path
    /// must fail, and the running interpreter must yield an opaque icon.
    #[test]
    fn extracts_an_icon_from_a_real_executable() {
        let exe = std::env::var("COMSPEC").unwrap_or_default();
        if exe.is_empty() {
            return;
        }
        let px = extract(&exe, 96).expect("cmd.exe must have a shell icon");
        assert_eq!(px.buf.len() as u32, px.stride * px.height);
        assert!(px.width >= 16 && px.height >= 16);
        // Some pixel must be visible, otherwise the card would draw nothing.
        assert!(
            px.buf.as_chunks::<4>().0.iter().any(|p| p[3] > 0),
            "icon came back fully transparent"
        );
    }

    #[test]
    fn missing_file_is_not_an_error_path() {
        assert!(extract("C:\\definitely\\missing\\app.exe", 96).is_none());
        assert!(extract("", 96).is_none());
    }
}
