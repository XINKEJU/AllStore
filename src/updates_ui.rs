//! The "software updates" page: layout, interaction and a hardened downloader
//! shared by normal installs and updates.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::HSTRING;

use crate::app::{
    AppState, BTN_H, CATALOG_MAX_AGE, FocusHit, GAP, HIT_ALL, HIT_CHECK, HIT_IGNORED_ALL,
    HIT_IGNORED_LIST, HIT_IGNORED_RESTORE, HIT_ROW, HIT_ROW_IGNORE, HIT_ROW_UPDATE, Mode, NAV_W,
    PAD, Payload, ROW_H, STATUS_H, TOP_H, WM_APP_UPDATE_DONE, WM_APP_UPDATE_PROGRESS, draw_button,
    in_rect, post,
};
use crate::downloads::{DlState, Progress, fmt_size};
use crate::failure::{Failure, FailureKind};
use crate::gfx;
use crate::installed::{self, Installed, Inventory};
use crate::net;
use crate::update::{self, UpdateItem};

fn sanitize(name: &str) -> String {
    let out: String = name
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut out = out.trim().trim_end_matches(['.', ' ']).to_string();
    if out.is_empty() {
        return "update".to_string();
    }
    let upper = out.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or("");
    const RESERVED: [&str; 8] = ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "LPT1", "LPT2"];
    if RESERVED.contains(&stem) {
        out.insert(0, '_');
    }
    let mut short = String::new();
    for (i, c) in out.chars().enumerate() {
        if i >= 120 {
            break;
        }
        short.push(c);
    }
    short
}

/// Recognised installer/archive extension of a bare file name.
fn known_ext(name: &str) -> Option<String> {
    let (_, ext) = name.rsplit_once('.')?;
    let ext = ext.to_ascii_lowercase();
    match ext.as_str() {
        "exe" | "msi" | "zip" | "7z" | "rar" | "apk" => Some(format!(".{}", ext)),
        _ => None,
    }
}

/// Percent-decode a query string (with `+` as space) without pulling in a
/// URL crate: the only caller is filename recovery from signed CDN links.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push((hi * 16 + lo) as u8);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Recover a package name from a signed CDN query string. GitHub release
/// assets redirect to `release-assets.githubusercontent.com/<guid>?rscd=
/// attachment%3B+filename%3Dnpp.8.9.9.1.Installer.x64.msi...`: the path loses
/// the extension, the file name survives percent-encoded in the query.
fn filename_from_query(query: &str) -> Option<String> {
    let decoded = percent_decode(query);
    let lower = decoded.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(pos) = lower[from..].find("filename=") {
        let start = from + pos + "filename=".len();
        let rest = &decoded[start..];
        let quoted = rest.starts_with('"');
        let body = if quoted { &rest[1..] } else { rest };
        let end = if quoted {
            body.find('"').unwrap_or(body.len())
        } else {
            body.find(['&', ';', '"', '\'', ' ']).unwrap_or(body.len())
        };
        let name = body[..end].trim();
        if known_ext(name).is_some() {
            return Some(name.to_string());
        }
        from = start;
    }
    None
}

/// Use the extension of the file the CDN actually serves. Writing every
/// package as `.exe` breaks `.msi`/`.zip` installers.
fn extension_of(url: &str) -> String {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let path = path.split('#').next().unwrap_or(path);
    let file_name = path.rsplit('/').next().unwrap_or("");
    if let Some(ext) = known_ext(file_name) {
        return ext;
    }
    if let Some(name) = filename_from_query(query)
        && let Some(ext) = known_ext(&name)
    {
        return ext;
    }
    ".exe".to_string()
}

fn unique_path(dir: &str, stem: &str, ext: &str) -> String {
    let mut candidate = format!("{}\\{}{}", dir, stem, ext);
    let mut n = 2;
    while std::path::Path::new(&candidate).exists() {
        candidate = format!("{}\\{} ({}){}", dir, stem, n, ext);
        n += 1;
        if n > 999 {
            break;
        }
    }
    candidate
}

/// Partial downloads live beside finished packages in the app's own
/// `files\downloads` folder, never in the user's Downloads: a cancelled or
/// killed transfer used to leave multi-MB `.part` files there forever, and the
/// rename onto the final name now stays on one volume.
pub(crate) fn temp_dir() -> std::path::PathBuf {
    crate::persist::downloads_dir().unwrap_or_else(|| {
        let fallback = std::env::temp_dir().join("AllStore");
        let _ = std::fs::create_dir_all(&fallback);
        fallback
    })
}

fn tmp_dir_string() -> String {
    temp_dir().to_string_lossy().to_string()
}

/// Stable, content-derived key for a partial download. The same app+URL maps
/// to the same file across restarts, so an interrupted transfer can resume.
/// FNV-1a 64-bit: dependency-free and deterministic.
/// How many rows in a check result were not in the previous list. Used to
/// keep a repeated background check from announcing the same updates again.
pub(crate) fn new_update_count(previous: &[String], items: &[UpdateItem]) -> usize {
    items
        .iter()
        .filter(|i| !previous.iter().any(|id| id == &i.soft_id))
        .count()
}

pub(crate) fn part_key(name: &str, url: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in name.as_bytes().iter().chain(url.as_bytes()) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

pub(crate) fn part_path(name: &str, url: &str) -> std::path::PathBuf {
    temp_dir().join(format!(".{}.part", part_key(name, url)))
}

/// Bytes already on disk for a task, used both to seed the progress bar and
/// to decide whether any resumable work exists after a restart.
pub(crate) fn partial_bytes(name: &str, url: &str) -> u64 {
    std::fs::metadata(part_path(name, url))
        .map(|m| m.len())
        .unwrap_or(0)
}

/// Remove orphaned partials. Kept for up to 7 days so a persisted task can
/// resume even after a long gap; only stale, unreferenced files are removed.
/// `live` holds the keys of tasks the app is currently tracking.
pub(crate) fn cleanup_temp(live: &[String]) {
    let Ok(entries) = std::fs::read_dir(temp_dir()) else {
        return;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        // A partial referenced by a live task is never deleted.
        if live.iter().any(|k| name.contains(k)) {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(now);
        if now.saturating_sub(modified) > 7 * 24 * 3600 {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Headroom kept free on top of the package size. Windows itself, the page
/// file and other apps need room while a multi-hundred-MB installer lands.
const MAX_PACKAGE: u64 = 8 * 1024 * 1024 * 1024;
const DISK_HEADROOM: u64 = 64 * 1024 * 1024;

/// Bytes available to this user on the volume that holds `dir`. `None` when
/// the path does not exist (yet) or the query fails, in which case the
/// download proceeds and a real write error reports the problem.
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

/// Uppercased drive prefix (`C:`), used to tell a same-volume rename (free)
/// from a cross-volume copy (which needs room at the destination).
fn volume_of(path: &str) -> Option<String> {
    let mut chars = path.chars();
    let letter = chars.next()?.to_ascii_uppercase();
    if chars.next()? == ':' {
        Some(format!("{}:", letter))
    } else {
        None
    }
}

/// rename() fails across volumes; copy is the portable fallback.
fn persist(tmp: &str, path: &str) -> Result<(), String> {
    match std::fs::rename(tmp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(tmp, path).map_err(|e| format!("无法保存安装包：{}", e))?;
            let _ = std::fs::remove_file(tmp);
            Ok(())
        }
    }
}

/// Reject HTML error pages / gateway interstitials that would otherwise be
/// saved as a plausible-looking `.exe`.
fn looks_like_package(file: &mut File, ext: &str) -> bool {
    let mut buf = [0u8; 1024];
    let Ok(n) = file.read(&mut buf) else {
        return false;
    };
    let head = &buf[..n];
    if head.len() < 4 {
        return false;
    }
    match ext {
        ".exe" => head[0] == b'M' && head[1] == b'Z' && pe_signature_ok(head),
        ".msi" => head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]),
        ".zip" | ".apk" => head.starts_with(b"PK"),
        ".7z" => head.starts_with(b"7z"),
        _ => true,
    }
}

/// Identify a package by its magic bytes alone. Used when a signed CDN URL
/// dropped the file name from the path as well: the bytes, not the URL,
/// decide how the file is saved and which installer launcher is used.
fn sniff_package_ext(file: &mut File) -> Option<&'static str> {
    use std::io::{Read, Seek, SeekFrom};
    let _ = file.seek(SeekFrom::Start(0));
    let mut buf = [0u8; 1024];
    let n = file.read(&mut buf).ok()?;
    let head = &buf[..n];
    if head.len() < 4 {
        return None;
    }
    if head[0] == b'M' && head[1] == b'Z' && pe_signature_ok(head) {
        Some(".exe")
    } else if head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
        Some(".msi")
    } else if head.starts_with(b"PK") {
        Some(".zip")
    } else if head.starts_with(&[0x37, 0x7A, 0xBC, 0xAF]) {
        Some(".7z")
    } else {
        None
    }
}

/// A real executable carries `e_lfanew` at 0x3C pointing at a `PE\0\0`
/// signature. An HTML page that happens to start with "MZ" fails this check.
fn pe_signature_ok(head: &[u8]) -> bool {
    if head.len() < 0x40 {
        return false;
    }
    let off = u32::from_le_bytes([head[0x3C], head[0x3D], head[0x3E], head[0x3F]]) as usize;
    if off + 4 > head.len() {
        // The DOS stub is longer than the sampled window; "MZ" is the best we
        // can do without seeking, and it is already a strong signal.
        return true;
    }
    &head[off..off + 4] == b"PE\0\0"
}

/// A finished download. `note` is set when the source's digest did not match
/// and the file was accepted on its signature instead — the caller shows it,
/// because a green "已下载" with no explanation would claim the digest matched.
pub(crate) struct Delivered {
    pub path: String,
    pub note: Option<String>,
    /// What was actually proven about the landed file: a verified signature,
    /// a matched digest, or nothing beyond the link.
    pub trust: crate::trust::Trust,
}

/// Stream a package to Downloads into a temporary `.part` file, then rename
/// it only after the size, status code and file signature all check out.
#[cfg(test)]
pub(crate) fn download_package(name: &str, url: &str, h: usize) -> Result<String, String> {
    download_package_ex(name, url, h, None, None, false, None, None, None)
        .map(|d| d.path)
        .map_err(|e| e.message)
}

/// Task-aware, resumable variant. `resume` asks the server for bytes `[N..]`
/// using the stable `.part` file's current length as N. If the server honours
/// the Range (206) the partial body is appended; if it ignores the Range (200)
/// the file is truncated and rewritten from byte 0. `Content-Length`/Range is
/// reported before the first byte so the bar always has a whole-file
/// denominator — typical 1-3 MB installers no longer show an empty bar.
#[allow(clippy::too_many_arguments)]
pub(crate) fn download_package_ex(
    name: &str,
    url: &str,
    h: usize,
    task_id: Option<u64>,
    cancel: Option<Arc<AtomicBool>>,
    resume: bool,
    expected_hash: Option<&str>,
    publisher: Option<&str>,
    part_key: Option<&str>,
) -> Result<Delivered, Failure> {
    let dir = crate::source::load_settings().download_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| Failure::local(format!("无法创建下载目录：{}", e)))?;
    let key = part_key.unwrap_or(url);
    let tmp = part_path(name, key).to_string_lossy().to_string();
    // A nearly full disk fails in the middle of a large installer, after the
    // user has waited. Refuse to start when even the staging area cannot hold
    // the package plus headroom.
    if let Some(free) = free_space(&tmp_dir_string())
        && free < DISK_HEADROOM
    {
        return Err(Failure::local(format!(
            "磁盘空间不足：临时目录只剩 {}，请清理后重试",
            fmt_size(free)
        )));
    }
    // Existing bytes are the resume offset. A brand-new download starts at 0.
    let existing = if resume { partial_bytes(name, key) } else { 0 };
    let effective_existing = Cell::new(existing);

    // OpenOptions lets us append on resume and seek/truncate when a server
    // ignores Range. `File::create` would silently discard the partial.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .read(true)
        .create(true)
        .truncate(existing == 0)
        .open(&tmp)
        .map_err(|e| Failure::local(format!("无法创建文件：{}", e)))?;
    if existing > 0 {
        use std::io::Seek;
        let _ = file.seek(std::io::SeekFrom::End(0));
    }

    crate::net::log(&format!(
        "DL start name={} resume={} existing={} tmp={}",
        name, resume, existing, tmp
    ));
    let mut total = 0usize;
    let mut write_error: Option<String> = None;
    // Both the header (`meta`) and body (`sink`) callbacks touch progress, so
    // share it through a RefCell rather than two competing &mut borrows.
    let progress = std::cell::RefCell::new(Progress::new(task_id, h, name));
    if existing > 0 {
        progress.borrow_mut().set_done(existing);
    }
    // Set by the header callback, consumed before the first body byte: if the
    // server returned 200 for a Range request it must be overwritten from 0.
    let need_reset = Cell::new(false);
    let total_hint = Cell::new(0u64);
    let started = Cell::new(false);
    // Filled by the header callback once the real package size is known. The
    // body is then refused before the disk fills up, instead of failing on a
    // raw "os error 112" halfway through.
    let space_error: RefCell<Option<String>> = RefCell::new(None);

    let fetch = {
        let mut meta = |size: u64, partial: bool| {
            if size > MAX_PACKAGE {
                *space_error.borrow_mut() = Some(format!(
                    "安装包大小 {} 超过 {} 安全上限，已停止下载",
                    fmt_size(size),
                    fmt_size(MAX_PACKAGE)
                ));
                return;
            }
            total_hint.set(size);
            if existing > 0 && !partial {
                need_reset.set(true);
            }
            if size > 0 {
                progress.borrow_mut().set_total(size);
                let need = size.saturating_sub(existing).saturating_add(DISK_HEADROOM);
                if let Some(free) = free_space(&tmp_dir_string())
                    && free < need
                {
                    *space_error.borrow_mut() = Some(format!(
                        "磁盘空间不足：下载需要 {}，当前可用 {}，请清理后继续",
                        fmt_size(need),
                        fmt_size(free)
                    ));
                }
            }
        };
        let mut sink = |chunk: &[u8]| -> bool {
            if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                return false;
            }
            if write_error.is_some() || space_error.borrow().is_some() {
                return false;
            }
            // A 200 response to a Range request means the server sent the
            // whole file again. Clear the old bytes before writing anything.
            if !started.replace(true) && need_reset.get() {
                use std::io::Seek;
                if let Err(e) = file
                    .set_len(0)
                    .and_then(|_| file.seek(std::io::SeekFrom::Start(0)))
                {
                    write_error = Some(e.to_string());
                    return false;
                }
                total = 0;
                effective_existing.set(0);
                progress.borrow_mut().set_done(0);
            }
            if total == 0 {
                crate::net::log(&format!("DL first chunk {} B", chunk.len()));
            }
            if effective_existing
                .get()
                .saturating_add(total as u64)
                .saturating_add(chunk.len() as u64)
                > MAX_PACKAGE
            {
                *space_error.borrow_mut() = Some(format!(
                    "安装包超过 {} 安全上限，已停止下载",
                    fmt_size(MAX_PACKAGE)
                ));
                return false;
            }
            if let Err(e) = file.write_all(chunk) {
                write_error = Some(e.to_string());
                return false;
            }
            total += chunk.len();
            let mut pg = progress.borrow_mut();
            if pg.total() == 0 && total_hint.get() > 0 {
                pg.set_total(total_hint.get());
            }
            pg.written(chunk.len());
            pg.add(chunk.len());
            drop(pg);
            true
        };
        net::fetch_binary_stream_resume(url, existing, &mut sink, &mut meta)
    };
    let _ = file.flush();
    drop(file);

    let (outcome, keep_partial) = match space_error.into_inner() {
        Some(msg) => (Err(Failure::invalid_package(msg)), true),
        None => match finalize(
            &fetch,
            total,
            write_error,
            &tmp,
            &dir,
            name,
            expected_hash,
            publisher,
        ) {
            Ok(d) => (Ok(d), false),
            Err(f) => (Err(Failure::new(f.kind, f.message)), f.keep_partial),
        },
    };
    // Keep the partial on a cancellation, transport error or a full disk so the
    // next "继续" can resume from these bytes. Discard it only when the bytes
    // themselves are invalid (signature/size mismatch), which would make every
    // later resume fail on the same corrupt tail. `finalize` says which is
    // which instead of the caller guessing from message text.
    if outcome.is_err() && !keep_partial {
        let _ = std::fs::remove_file(&tmp);
    }
    outcome
}

/// Verification failure with the decision on the staged `.part` attached, so
/// `.part` retention is decided where the failure is classified rather than
/// by matching Chinese substrings of the message later.
struct FinalizeError {
    kind: FailureKind,
    message: String,
    keep_partial: bool,
}

impl FinalizeError {
    fn keep(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            keep_partial: true,
        }
    }
    fn discard(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            keep_partial: false,
        }
    }
}

/// Compare the bytes on disk with the digest advertised by the source.
///
/// A mismatch is usually final: another host would ship other bytes, and a
/// truncated or corrupted transfer must never be handed to the installer.
/// There is one exception — a package that points at a vendor's "latest"
/// address records the digest of the build that existed when it was published.
/// The vendor republishes that address, the digest can never match again, and
/// blocking the row forever is not caution but a bug. For those, the file is
/// accepted when Windows can verify an Authenticode signature whose signer is
/// the publisher the feed already named. Anything less is still refused, and
/// the returned note says which of the two happened.
pub(crate) fn verify_hash(
    tmp: &str,
    want: &str,
    name: &str,
    publisher: Option<&str>,
) -> Result<Option<String>, Failure> {
    let actual = crate::hash::sha256_file(std::path::Path::new(tmp)).map_err(Failure::local)?;
    if actual.eq_ignore_ascii_case(want) {
        return Ok(None);
    }
    net::log(&format!(
        "DL hash mismatch name={} want={} got={}",
        name, want, actual
    ));
    let Some(claim) = publisher.filter(|p| !p.trim().is_empty()) else {
        return Err(Failure::integrity(format!(
            "{} 的安装包校验失败（SHA256 不一致），文件已丢弃，请重新下载",
            name
        )));
    };
    match crate::signature::signer(std::path::Path::new(tmp)) {
        Ok(signer) if crate::signature::names_overlap(&signer, claim) => {
            net::log(&format!(
                "DL hash drift accepted name={} signer={} claim={}",
                name, signer, claim
            ));
            Ok(Some(signer))
        }
        // A signature that belongs to someone else is worse than no signature:
        // it proves the bytes are not the vendor's current build.
        Ok(signer) => Err(Failure::integrity(format!(
            "{} 的安装包校验失败（SHA256 不一致），发布者「{}」与来源标注的「{}」不符，文件已丢弃",
            name, signer, claim
        ))),
        Err(why) => Err(Failure::integrity(format!(
            "{} 的安装包校验失败（SHA256 不一致，{}），文件已丢弃，请重新下载",
            name, why
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize(
    fetch: &Result<net::Fetch, Failure>,
    total: usize,
    write_error: Option<String>,
    tmp: &str,
    dir: &str,
    name: &str,
    expected_hash: Option<&str>,
    publisher: Option<&str>,
) -> Result<Delivered, FinalizeError> {
    if let Some(e) = write_error {
        return Err(FinalizeError::keep(
            FailureKind::Local,
            format!("写盘失败：{}", e),
        ));
    }
    let meta = fetch
        .as_ref()
        .map_err(|e| FinalizeError::keep(e.kind, e.message.clone()))?;
    if total == 0 {
        return Err(FinalizeError::discard(
            FailureKind::InvalidPackage,
            "下载内容为空（服务器未返回安装包）",
        ));
    }
    if meta.size > 0 && meta.size != total as u64 {
        // Truncated transfer: the bytes already on disk can still be resumed.
        return Err(FinalizeError::keep(
            FailureKind::Transient,
            format!("下载不完整：应为 {} 字节，实际 {} 字节", meta.size, total),
        ));
    }
    let mut ext = extension_of(&meta.final_url);
    let mut probe = File::open(tmp)
        .map_err(|e| FinalizeError::keep(FailureKind::Local, format!("无法校验安装包：{}", e)))?;
    if !looks_like_package(&mut probe, &ext) {
        // The URL can hide the real file type (signed CDN redirects) or a
        // feed can mislabel a package. Magic bytes are decisive; an HTML
        // error page matches none of them and is still rejected.
        match sniff_package_ext(&mut probe) {
            Some(actual) if !(ext == ".apk" && actual == ".zip") => {
                net::log(&format!(
                    "DL ext sniffed name={} url_ext={} actual={}",
                    name, ext, actual
                ));
                ext = actual.to_string();
            }
            Some(_) => {}
            None => {
                return Err(FinalizeError::discard(
                    FailureKind::InvalidPackage,
                    "下载内容不是有效的安装包（可能被网络拦截）",
                ));
            }
        }
    }
    drop(probe);
    // The download only proves the *stream* was complete; check what actually
    // landed on disk before handing the path to the installer.
    let on_disk = std::fs::metadata(tmp).map(|m| m.len()).unwrap_or(0);
    if on_disk == 0 || (meta.total > 0 && on_disk != meta.total) {
        return Err(FinalizeError::keep(
            FailureKind::Transient,
            format!(
                "安装包不完整：应为 {} 字节，已写入 {} 字节",
                meta.total, on_disk
            ),
        ));
    }
    // The source may publish a digest (Scoop manifests, custom JSON feeds,
    // GitHub release assets). Comparing it here catches a truncated transfer
    // that happens to have the right length, a CDN serving a different build
    // and a corrupted resume. The partial is discarded on mismatch.
    let mut note = None;
    if let Some(want) = expected_hash {
        note = verify_hash(tmp, want, name, publisher)
            .map_err(|e| FinalizeError::discard(e.kind, e.message))?;
    }
    // A rename is free, but a Downloads folder on another volume needs a full
    // second copy of the package.
    if volume_of(dir) != volume_of(tmp)
        && let Some(free) = free_space(dir)
        && free < on_disk
    {
        return Err(FinalizeError::keep(
            FailureKind::Local,
            format!(
                "下载目录空间不足：需要 {}，当前可用 {}",
                fmt_size(on_disk),
                fmt_size(free)
            ),
        ));
    }
    let path = unique_path(dir, &sanitize(name), &ext);
    persist(tmp, &path).map_err(|e| FinalizeError::keep(FailureKind::Local, e))?;
    net::log(&format!(
        "DOWNLOAD ok name={} bytes={} whole={} resumed={} ext={} host={}",
        name,
        total,
        meta.total,
        meta.resumed,
        ext,
        meta.final_url.split('/').nth(2).unwrap_or("?")
    ));
    let trust = crate::trust::of_delivery(expected_hash, note.is_some());
    Ok(Delivered { path, note, trust })
}

/// Re-check a finished file immediately before it is executed. Restored
/// tasks and files left in Downloads can change after their download passed.
pub(crate) fn validate_package_file(path: &str) -> Result<(), String> {
    let mut probe = File::open(path).map_err(|e| format!("无法校验安装包：{}", e))?;
    let ext = extension_of(path);
    if !looks_like_package(&mut probe, &ext) {
        return Err("安装包内容已变化或格式无效，拒绝执行".into());
    }
    Ok(())
}

/// Write bytes the app already holds into the download folder.
///
/// Some Chocolatey packages carry the installer inside the package instead of
/// linking to it, so there is nothing to stream. The checks a streamed
/// download goes through still apply: the file must look like a real package
/// and must match the published digest when there is one.
pub(crate) fn save_local_package(
    name: &str,
    bytes: &[u8],
    ext: &str,
    expected_hash: Option<&str>,
) -> Result<String, Failure> {
    let dir = crate::source::load_settings().download_dir();
    write_package(&dir, name, bytes, ext, expected_hash)
}

pub(crate) fn write_package(
    dir: &str,
    name: &str,
    bytes: &[u8],
    ext: &str,
    expected_hash: Option<&str>,
) -> Result<String, Failure> {
    if bytes.is_empty() {
        return Err(Failure::invalid_package(format!("{} 的安装包为空", name)));
    }
    std::fs::create_dir_all(dir).map_err(|e| Failure::local(format!("无法创建下载目录：{}", e)))?;
    let tmp = part_path(name, "choco:embedded")
        .to_string_lossy()
        .to_string();
    std::fs::write(&tmp, bytes).map_err(|e| Failure::local(format!("无法写入临时文件：{}", e)))?;
    let mut probe =
        File::open(&tmp).map_err(|e| Failure::local(format!("无法校验安装包：{}", e)))?;
    if !looks_like_package(&mut probe, ext) {
        drop(probe);
        let _ = std::fs::remove_file(&tmp);
        return Err(Failure::invalid_package("包内文件不是有效的安装程序"));
    }
    drop(probe);
    // Bytes unpacked from the package itself describe themselves, so there is
    // no "latest address" to drift here: a mismatch stays fatal.
    if let Some(want) = expected_hash
        && let Err(e) = verify_hash(&tmp, want, name, None).map(|_| ())
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let path = unique_path(dir, &sanitize(name), ext);
    persist(&tmp, &path).map_err(Failure::local)?;
    net::log(&format!(
        "DOWNLOAD ok name={} bytes={} ext={} host=choco(embedded)",
        name,
        bytes.len(),
        ext
    ));
    Ok(path)
}

impl AppState {
    pub(crate) fn show_updates(&mut self) {
        // Entering the page from the sidebar always shows the actionable list;
        // the ignored list is only one click away from its button.
        self.ignored_view = false;
        self.scroll = 0;
        // Without a cached catalog there is nothing to re-match locally.
        if self.update_catalog.is_empty() || self.update_checked_at == 0 {
            self.start_update_check();
            return;
        }
        // The user may have just run an installer. Re-read the uninstall keys
        // off-thread so opening this page never waits on the registry; the
        // cached snapshot paints immediately and the result arrives shortly.
        self.background_local_scan();
        let stale = update::now().saturating_sub(self.update_checked_at) > CATALOG_MAX_AGE;
        if stale && !self.update_checking {
            self.start_update_check();
            return;
        }
        let age = crate::catcache::age_text(self.update_checked_at);
        self.status = format!(
            "软件更新  ·  {} 个可更新  ·  本机 {} 款已装  ·  目录 {}",
            self.updates.len(),
            self.inventory.apps().len(),
            age
        );
        self.invalidate();
    }

    /// Fast local-only refresh: no catalog request, no data leaves the machine.
    /// The single registry walk also refreshes the store's "installed" badges.
    /// Returns true when the visible update list actually changed.
    pub(crate) fn refresh_updates_local(&mut self) -> bool {
        crate::appx::scan();
        self.set_local_snapshot(installed::scan())
    }

    /// The installer launched from the downloads page has exited. Rescanning
    /// now sees the newly written uninstall keys, so the app disappears from
    /// the update list instead of being offered again.
    pub(crate) fn on_install_done(&mut self) {
        let changed = self.refresh_updates_local();
        self.status = if changed {
            "安装完成  ·  已刷新本机已安装软件".to_string()
        } else {
            "安装程序已退出  ·  已刷新本机已安装软件".to_string()
        };
        crate::toast::notify(
            if changed {
                "安装完成"
            } else {
                "安装程序已退出"
            },
            "已刷新本机已安装软件与更新列表",
        );
        // Plenty of installers hand the work to a helper and exit at once, so
        // the registry still holds the old version for a while (the Tencent
        // and Lenovo wizards both do this). Re-read it a bit later instead of
        // trusting the first look, which is how a finished upgrade stayed on
        // the update list until the next launch.
        self.followup_scans.clear();
        self.followup_scans
            .push_back(Instant::now() + Duration::from_secs(15));
        self.followup_scans
            .push_back(Instant::now() + Duration::from_secs(75));
        // Release the writer slot and, when something is waiting, start it
        // right away. This may replace the status above with "正在启动 …".
        self.finish_installs();
        self.invalidate();
    }

    pub(crate) fn set_local_snapshot(&mut self, snap: Vec<Installed>) -> bool {
        let probe = self.frame_probe;
        let t0 = Instant::now();
        self.invalidate_detail_layout();
        self.inventory = Inventory::with_store(snap, crate::appx::cached());
        // Card rows read a cached installed-state lookup; re-match it against
        // the fresh snapshot so "已安装 / 更新" badges flip without a repaint
        // having to walk the registry list per card.
        self.refresh_card_local();
        let build = t0.elapsed();
        self.last_local_scan = Instant::now();
        if self.update_catalog.is_empty() {
            // Nothing to compare against. Showing counts from a cache that can
            // no longer be verified is exactly how a list of already-finished
            // updates survives; drop it and let the next check rebuild it.
            let had = !self.updates.is_empty();
            self.updates.clear();
            self.update_checked_at = 0;
            if had {
                self.save_update_cache();
            }
            return had;
        }
        let items = update::rescan_with(&self.update_catalog, self.inventory.apps(), &self.ignored);
        if probe {
            net::log(&format!(
                "SNAPSHOT inventory={:.2}ms compare={:.2}ms rows={}",
                build.as_secs_f32() * 1000.0,
                t0.elapsed().as_secs_f32() * 1000.0 - build.as_secs_f32() * 1000.0,
                items.len()
            ));
        }
        let changed = items.len() != self.updates.len()
            || items.iter().zip(self.updates.iter()).any(|(a, b)| {
                a.soft_id != b.soft_id || a.current != b.current || a.latest != b.latest
            });
        self.updates = items;
        if changed {
            self.save_update_cache();
        }
        changed
    }

    pub(crate) fn start_update_check(&mut self) {
        self.begin_update_check(true);
    }

    /// Checks kicked off by the background watchdog keep the status line the
    /// user is reading; only the result (and only on the updates page) shows.
    pub(crate) fn start_update_check_quiet(&mut self) {
        self.begin_update_check(false);
    }

    fn begin_update_check(&mut self, announce: bool) {
        if self.update_checking {
            return;
        }
        if self.token.is_empty() {
            if announce {
                self.status = "仍在初始化，请稍候再检查更新".into();
                self.invalidate();
            }
            return;
        }
        self.update_checking = true;
        self.update_check_quiet = !announce;
        self.last_check_attempt = Instant::now();
        self.update_progress = (0, 1);
        if announce {
            self.status = "正在检查软件更新（只在本机比对，不上传任何数据）…".into();
            self.invalidate();
        }
        let h = self.hwnd_usize();
        let token = self.token.clone();
        let ignored = self.ignored.clone();
        std::thread::spawn(move || {
            let mut report = |done: usize, total: usize| {
                post(
                    h,
                    WM_APP_UPDATE_PROGRESS,
                    Payload::UpdateProgress(done, total),
                );
            };
            let result = update::check(&token, &mut report).map(|mut r| {
                r.items.retain(|i| !ignored.contains(&i.soft_id));
                r
            });
            post(h, WM_APP_UPDATE_DONE, Payload::UpdateDone(result));
        });
    }

    pub(crate) fn on_update_progress(&mut self, done: usize, total: usize) {
        self.update_progress = (done, total);
        if !self.update_check_quiet {
            self.status = format!("正在检查软件更新… {}/{}", done, total);
            self.invalidate();
        }
    }

    pub(crate) fn on_update_done(&mut self, result: Result<update::CheckResult, String>) {
        self.update_checking = false;
        let quiet = std::mem::replace(&mut self.update_check_quiet, false);
        let was_updates_page = self.mode == Mode::Updates;
        match result {
            Ok(r) => {
                let previous: Vec<String> =
                    self.updates.iter().map(|u| u.soft_id.clone()).collect();
                let fresh = new_update_count(&previous, &r.items);
                self.update_catalog = r.catalog;
                self.updates = r.items;
                self.inventory = Inventory::with_store(r.local, crate::appx::cached());
                self.last_local_scan = Instant::now();
                self.update_checked_at = update::now();
                self.save_update_cache();
                self.queue_icons();
                if !quiet || was_updates_page {
                    let n = self.updates.len();
                    self.status = if n == 0 {
                        "检查完成  ·  本机软件均为最新".to_string()
                    } else {
                        format!("检查完成  ·  发现 {} 个可更新应用", n)
                    };
                    // A quiet background check only announces genuinely new
                    // rows; the six-hour watchdog used to toast the same list
                    // again and again while an update stayed unhandled.
                    let announced = if quiet { fresh } else { n };
                    if announced > 0 {
                        let body = if announced == n {
                            format!("发现 {n} 个可更新应用，可在更新中心查看")
                        } else {
                            format!("新增 {announced} 个可更新应用，可在更新中心查看")
                        };
                        crate::toast::notify("软件更新检查完成", &body);
                    }
                }
            }
            Err(e) => {
                if !quiet || was_updates_page {
                    self.status = format!("更新检查失败：{}", e);
                    crate::toast::notify("更新检查失败", &e);
                }
            }
        }
        self.invalidate();
    }

    fn save_update_cache(&self) {
        update::save_cache(&update::Cache {
            checked_at: self.update_checked_at,
            items: self.updates.clone(),
            ignored: self.ignored.clone(),
            ignored_items: self.ignored_items.clone(),
            catalog: self.update_catalog.clone(),
        });
    }

    /// The third header button. Always visible (even at zero ignored apps) so
    /// the place to restore an ignored update is discoverable.
    pub(crate) fn ignored_rect(&self) -> D2D_RECT_F {
        Self::ignored_button_rect(self.width as f32)
    }

    pub(crate) fn ignored_button_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - 400.0, TOP_H + 16.0, w - 290.0, TOP_H + 16.0 + BTN_H)
    }

    pub(crate) fn check_rect(&self) -> D2D_RECT_F {
        Self::check_button_rect(self.width as f32)
    }

    pub(crate) fn check_button_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - 280.0, TOP_H + 16.0, w - 166.0, TOP_H + 16.0 + BTN_H)
    }

    pub(crate) fn all_rect(&self) -> D2D_RECT_F {
        Self::all_button_rect(self.width as f32)
    }

    pub(crate) fn all_button_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - 156.0, TOP_H + 16.0, w - PAD, TOP_H + 16.0 + BTN_H)
    }

    /// Rows for the ignored list. Older caches only stored ids: names are
    /// recovered from the cached catalog, with an id fallback so nothing is
    /// ever invisible or un-restorable.
    pub(crate) fn ignored_entries(&self) -> Vec<UpdateItem> {
        self.ignored
            .iter()
            .map(|id| {
                if let Some(x) = self.ignored_items.iter().find(|x| &x.soft_id == id) {
                    return x.clone();
                }
                if let Some(a) = self.update_catalog.iter().find(|a| &a.id == id) {
                    return UpdateItem {
                        soft_id: a.id.clone(),
                        name: a.name.clone(),
                        current: String::new(),
                        latest: a.version.clone().unwrap_or_default(),
                        size: a.size.clone(),
                        logo: a.logo_url().map(str::to_string),
                        url: a.download_url(),
                        hash: a.hash.clone(),
                    };
                }
                UpdateItem {
                    soft_id: id.clone(),
                    name: format!("应用 {}", id),
                    current: String::new(),
                    latest: String::new(),
                    size: None,
                    logo: None,
                    url: String::new(),
                    hash: None,
                }
            })
            .collect()
    }

    fn restore_ignored(&mut self, i: usize) {
        let Some(entry) = update::unignore(&mut self.ignored, &mut self.ignored_items, i) else {
            return;
        };
        // Local-only re-scan: if a newer version is still available the row
        // comes back into the update list immediately.
        self.refresh_updates_local();
        self.save_update_cache();
        self.status = format!("已恢复 {} 的更新提醒", entry.name);
        self.invalidate();
    }

    fn restore_all(&mut self) {
        let n = self.ignored.len();
        if n == 0 {
            return;
        }
        self.ignored.clear();
        self.ignored_items.clear();
        self.ignored_view = false;
        self.scroll = 0;
        self.refresh_updates_local();
        self.save_update_cache();
        self.status = format!("已恢复全部 {} 项更新提醒", n);
        self.invalidate();
    }

    fn toggle_ignored_view(&mut self) {
        self.ignored_view = !self.ignored_view;
        self.scroll = 0;
        self.status = if self.ignored_view {
            format!(
                "已忽略 {} 项  ·  点「恢复」重新接收更新提醒",
                self.ignored.len()
            )
        } else {
            format!("软件更新  ·  {} 个可更新", self.updates.len())
        };
        self.invalidate();
    }

    pub(crate) fn row_rect(&self, i: usize) -> Option<D2D_RECT_F> {
        let w = self.width as f32;
        let h = self.height as f32;
        let x0 = NAV_W + PAD;
        let x1 = w - PAD;
        if x1 <= x0 {
            return None;
        }
        let top = TOP_H + 84.0 + i as f32 * (ROW_H + GAP) - self.scroll_px();
        if top + ROW_H < TOP_H + 70.0 || top > h - STATUS_H {
            return None;
        }
        Some(gfx::rect(x0, top, x1, top + ROW_H))
    }

    pub(crate) fn row_buttons(r: D2D_RECT_F) -> (D2D_RECT_F, D2D_RECT_F) {
        (
            gfx::rect(
                r.right - 94.0,
                r.top + 26.0,
                r.right - 16.0,
                r.top + 26.0 + BTN_H,
            ),
            gfx::rect(
                r.right - 176.0,
                r.top + 26.0,
                r.right - 104.0,
                r.top + 26.0 + BTN_H,
            ),
        )
    }

    pub(crate) fn update_max_scroll(&self) -> i32 {
        let visible = (self.height as f32 - TOP_H - STATUS_H - 100.0).max(0.0);
        let rows = if self.ignored_view {
            self.ignored.len()
        } else {
            self.updates.len()
        };
        let content = rows as f32 * (ROW_H + GAP);
        (content - visible).max(0.0) as i32
    }

    pub(crate) fn render_updates(&mut self, w: f32, _h: f32) {
        let p = self.gfx.pal;
        let viewing_ignored = self.ignored_view;
        let rows: Vec<UpdateItem> = if viewing_ignored {
            self.ignored_entries()
        } else {
            self.updates.clone()
        };
        self.gfx.text(
            if viewing_ignored {
                "已忽略的更新"
            } else {
                "软件更新"
            },
            gfx::rect(NAV_W + PAD, TOP_H + 12.0, w - 420.0, TOP_H + 44.0),
            19,
            true,
            p.text,
        );
        // Three header buttons leave a narrow caption band on an 830 DIP
        // window; use short wording there instead of ellipsis clipping.
        let narrow = w < 1000.0;
        let sub = if viewing_ignored {
            if narrow {
                format!("{} 项已忽略  ·  点「恢复」重新提醒", rows.len())
            } else {
                format!("{} 项已忽略  ·  恢复后将重新出现在更新列表", rows.len())
            }
        } else if self.update_checking {
            if narrow {
                format!(
                    "正在检查… {}/{}",
                    self.update_progress.0, self.update_progress.1
                )
            } else {
                format!(
                    "正在检查… {}/{}（只在本机比对）",
                    self.update_progress.0, self.update_progress.1
                )
            }
        } else if self.update_checked_at == 0 {
            if narrow {
                "点击「检查更新」扫描本机".to_string()
            } else {
                "尚未检查  ·  点击「检查更新」扫描本机已安装软件".to_string()
            }
        } else {
            let ago = update::now().saturating_sub(self.update_checked_at);
            let when = if ago < 60 {
                "刚刚".to_string()
            } else if ago < 3600 {
                format!("{} 分钟前", ago / 60)
            } else {
                format!("{} 小时前", ago / 3600)
            };
            if narrow {
                format!("{} 个可更新  ·  {}检查", self.updates.len(), when)
            } else {
                format!(
                    "{} 个可更新  ·  上次检查 {}  ·  只在本机比对",
                    self.updates.len(),
                    when
                )
            }
        };
        self.gfx.text(
            &sub,
            gfx::rect(
                NAV_W + PAD,
                TOP_H + 44.0,
                (w - 420.0).max(NAV_W + PAD + 120.0),
                TOP_H + 68.0,
            ),
            11,
            false,
            p.sub,
        );

        let ignored_label = if viewing_ignored {
            "返回更新".to_string()
        } else {
            format!("已忽略 {}", self.ignored.len())
        };
        let gr = self.ignored_rect();
        draw_button(
            &mut self.gfx,
            p,
            gr,
            &ignored_label,
            false,
            self.hover == Some((HIT_IGNORED_LIST, 0)),
            false,
        );
        let cr = self.check_rect();
        draw_button(
            &mut self.gfx,
            p,
            cr,
            if self.update_checking {
                "检查中…"
            } else {
                "检查更新"
            },
            true,
            self.hover == Some((HIT_CHECK, 0)),
            self.update_checking,
        );
        let ar = self.all_rect();
        draw_button(
            &mut self.gfx,
            p,
            ar,
            if viewing_ignored {
                "全部恢复"
            } else {
                "全部更新"
            },
            false,
            self.hover
                == Some((
                    if viewing_ignored {
                        HIT_IGNORED_ALL
                    } else {
                        HIT_ALL
                    },
                    0,
                )),
            if viewing_ignored {
                self.ignored.is_empty()
            } else {
                self.updates.is_empty() || self.update_checking
            },
        );

        if rows.is_empty() && (!self.update_checking || viewing_ignored) {
            let card = gfx::rect(NAV_W + PAD, TOP_H + 108.0, w - PAD, TOP_H + 224.0);
            self.gfx.vgradient(
                card,
                16.0,
                if viewing_ignored {
                    p.accent_soft.mix(p.accent, 0.12)
                } else {
                    p.accent_soft.mix(p.success, 0.12)
                },
                p.accent_soft.mix(p.card, 0.20),
            );
            self.gfx.outline(
                card,
                16.0,
                if viewing_ignored {
                    p.accent.with_alpha(0.18)
                } else {
                    p.success.with_alpha(0.22)
                },
                0.9,
            );
            self.gfx.text(
                if viewing_ignored {
                    "没有被忽略的应用"
                } else {
                    "未发现可更新应用"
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
            let empty_note = if viewing_ignored {
                "点「忽略」跳过的软件会列在这里，随时可以恢复更新提醒".to_string()
            } else if self.update_checked_at == 0 {
                "检查更新会比对商店目录与本机已安装软件，全程在本地完成".to_string()
            } else {
                let ago = update::now().saturating_sub(self.update_checked_at);
                let when = if ago < 60 {
                    "刚刚".to_string()
                } else if ago < 3600 {
                    format!("{} 分钟前", ago / 60)
                } else {
                    format!("{} 小时前", ago / 3600)
                };
                format!("{}检查完成 · 本机软件均为最新 · 全程在本机完成", when)
            };
            self.gfx.text(
                &empty_note,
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
            return;
        }

        self.gfx.push_clip(gfx::rect(
            NAV_W,
            TOP_H + 72.0,
            w,
            self.height as f32 - STATUS_H,
        ));
        for (i, u) in rows.iter().enumerate() {
            let Some(r) = self.row_rect(i) else {
                continue;
            };
            let row_hover = self.hover.is_some_and(|(k, n)| {
                n == i
                    && ((viewing_ignored && k == HIT_IGNORED_RESTORE)
                        || (!viewing_ignored
                            && matches!(k, HIT_ROW | HIT_ROW_UPDATE | HIT_ROW_IGNORE)))
            });
            self.gfx
                .round(r, 12.0, if row_hover { p.hover } else { p.card });
            self.gfx
                .outline(r, 12.0, p.border, if row_hover { 1.2 } else { 0.8 });
            let icon = gfx::rect(r.left + 16.0, r.top + 16.0, r.left + 68.0, r.top + 68.0);
            let key = u.logo.as_deref().unwrap_or("");
            if !self.gfx.bitmap(key, icon) {
                let (tile, ink) = crate::app::monogram_colors(&p, &u.name);
                self.gfx.round(icon, 12.0, tile);
                let ch: String = u.name.chars().take(1).collect();
                self.gfx.center_text(&ch, icon, 22, true, ink);
            }
            let (upd, ign) = Self::row_buttons(r);
            let text_right = if viewing_ignored {
                upd.left - 12.0
            } else {
                ign.left - 12.0
            };
            self.gfx.text(
                &u.name,
                gfx::rect(r.left + 84.0, r.top + 12.0, text_right, r.top + 40.0),
                14,
                true,
                p.text,
            );
            let mut version_line = if viewing_ignored {
                if u.latest.is_empty() {
                    "已忽略更新提示  ·  点「恢复」重新接收提醒".to_string()
                } else {
                    format!("商店版本 {}  ·  已忽略更新提示", u.latest)
                }
            } else {
                format!("当前 {}   →   新版 {}", u.current, u.latest)
            };
            // Show the real reason on the row itself. Previously the user only
            // saw "重试" and had to hunt through the download centre to learn
            // it was a 404 or a full disk.
            if !viewing_ignored
                && let Some(err) = self
                    .task_for(&u.name)
                    .and_then(|t| t.error.as_deref())
                    .filter(|e| !e.is_empty())
            {
                version_line.push_str(&format!("  ·  失败：{}", err));
            }
            self.gfx.text(
                &version_line,
                gfx::rect(r.left + 84.0, r.top + 42.0, text_right, r.top + 68.0),
                12,
                false,
                p.sub,
            );
            if viewing_ignored {
                draw_button(
                    &mut self.gfx,
                    p,
                    upd,
                    "恢复",
                    true,
                    self.hover == Some((HIT_IGNORED_RESTORE, i)),
                    false,
                );
            } else {
                // Reflect the shared task state (same task list as the cards
                // and download centre) so a finished update offers "安装".
                let task = self.task_for(&u.name);
                let busy = task.is_some_and(|t| t.installing);
                let (action, prominent) = if busy {
                    ("安装中…", false)
                } else {
                    match task.map(|t| t.state) {
                        Some(DlState::Downloading | DlState::Queued) => ("暂停", false),
                        Some(DlState::Paused) => ("继续", true),
                        Some(DlState::Done) => ("安装", true),
                        Some(DlState::Failed | DlState::Canceled) => ("重试", true),
                        None => ("更新", true),
                    }
                };
                draw_button(
                    &mut self.gfx,
                    p,
                    ign,
                    "忽略",
                    false,
                    self.hover == Some((HIT_ROW_IGNORE, i)),
                    false,
                );
                draw_button(
                    &mut self.gfx,
                    p,
                    upd,
                    action,
                    prominent,
                    self.hover == Some((HIT_ROW_UPDATE, i)),
                    busy,
                );
            }
        }
        self.gfx.pop_clip();
    }

    fn start_update_download(&mut self, i: usize) {
        let Some(u) = self.updates.get(i).cloned() else {
            return;
        };
        let id = self.new_download(&u.name, &u.url, u.logo.clone(), u.hash.clone(), None, false);
        self.start_task(id);
    }

    /// The update row's primary button mirrors the store card: it cancels an
    /// active job, retries a failed one, installs a finished package, or starts
    /// a fresh download when nothing is pending for this app yet.
    fn row_primary_action(&mut self, i: usize) {
        let Some(u) = self.updates.get(i).cloned() else {
            return;
        };
        let existing = self.task_for(&u.name).map(|t| (t.id, t.state));
        match existing {
            Some((id, DlState::Downloading | DlState::Queued)) => self.pause_task(id),
            Some((id, DlState::Paused)) => self.resume_task(id),
            Some((id, DlState::Failed | DlState::Canceled)) => self.retry_task(id),
            Some((id, DlState::Done)) => self.install_task(id),
            None => self.start_update_download(i),
        }
    }

    fn update_all(&mut self) {
        let items: Vec<(String, String, Option<String>, Option<String>)> = self
            .updates
            .iter()
            .map(|u| {
                (
                    u.name.clone(),
                    u.url.clone(),
                    u.logo.clone(),
                    u.hash.clone(),
                )
            })
            .collect();
        if items.is_empty() {
            return;
        }
        let mut ids: Vec<u64> = Vec::new();
        for (name, url, logo, hash) in items {
            let id = self.new_download(&name, &url, logo, hash, None, false);
            if ids.contains(&id) {
                continue;
            }
            ids.push(id);
        }
        let n = ids.len();
        // Every package becomes a normal queued task, so the shared scheduler
        // runs them (up to three at a time) with the same pause / retry /
        // resume behaviour as a single download.
        for id in &ids {
            self.start_task(*id);
        }
        self.status = format!(
            "已加入下载队列：{} 个更新包  ·  最多 {} 个并行",
            n,
            crate::downloads::max_concurrent()
        );
        self.invalidate();
    }

    fn ignore_update(&mut self, i: usize) {
        if i >= self.updates.len() {
            return;
        }
        let u = self.updates.remove(i);
        if !self.ignored.contains(&u.soft_id) {
            self.ignored.push(u.soft_id.clone());
        }
        self.ignored_items.retain(|x| x.soft_id != u.soft_id);
        self.ignored_items.push(u.clone());
        self.save_update_cache();
        self.status = format!(
            "已忽略 {} 的更新提示  ·  可在「已忽略 {}」中恢复",
            u.name,
            self.ignored.len()
        );
        self.invalidate();
    }
}

/// Hit targets for the updates page, consumed by the shared hit-test in app.rs.
pub(crate) fn focus_targets(st: &AppState) -> Vec<FocusHit> {
    let mut out = Vec::with_capacity(4 + st.updates.len() * 3);
    out.push(FocusHit::new(st.ignored_rect(), HIT_IGNORED_LIST, 0));
    out.push(FocusHit::new(st.check_rect(), HIT_CHECK, 0));
    out.push(FocusHit::new(
        st.all_rect(),
        if st.ignored_view {
            HIT_IGNORED_ALL
        } else {
            HIT_ALL
        },
        0,
    ));
    let rows = if st.ignored_view {
        st.ignored.len()
    } else {
        st.updates.len()
    };
    for i in 0..rows {
        let Some(r) = st.row_rect(i) else {
            continue;
        };
        let (upd, ign) = AppState::row_buttons(r);
        if st.ignored_view {
            out.push(FocusHit::new(upd, HIT_IGNORED_RESTORE, i));
            continue;
        }
        out.push(FocusHit::new(upd, HIT_ROW_UPDATE, i));
        out.push(FocusHit::new(ign, HIT_ROW_IGNORE, i));
        out.push(FocusHit::new(r, HIT_ROW, i));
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
    match kind {
        HIT_CHECK => st.start_update_check(),
        HIT_ALL => st.update_all(),
        HIT_IGNORED_LIST => st.toggle_ignored_view(),
        HIT_IGNORED_ALL => st.restore_all(),
        HIT_IGNORED_RESTORE => st.restore_ignored(i),
        HIT_ROW_UPDATE => st.row_primary_action(i),
        HIT_ROW_IGNORE => st.ignore_update(i),
        HIT_ROW => {
            if let Some(u) = st.updates.get(i) {
                let kw = u.name.clone();
                st.search = kw.encode_utf16().collect();
                st.mode = Mode::Browse;
                st.active_nav = 0;
                st.scroll = 0;
                st.do_search();
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_check_counts_only_new_rows() {
        let item = |id: &str| UpdateItem {
            soft_id: id.into(),
            name: id.into(),
            current: "1.0".into(),
            latest: "2.0".into(),
            size: None,
            logo: None,
            url: String::new(),
            hash: None,
        };
        let old = vec!["a".to_string(), "b".to_string()];
        assert_eq!(new_update_count(&old, &[item("a"), item("b")]), 0);
        assert_eq!(new_update_count(&old, &[item("b"), item("c")]), 1);
        assert_eq!(new_update_count(&[], &[item("a"), item("b")]), 2);
    }

    #[test]
    fn extension_comes_from_the_final_url() {
        assert_eq!(extension_of("http://cdn/x/Setup%20v1.2.exe"), ".exe");
        assert_eq!(extension_of("http://cdn/x/app.msi?token=abc"), ".msi");
        assert_eq!(extension_of("http://cdn/x/a.zip"), ".zip");
        assert_eq!(extension_of("http://cdn/x/download?softid=1"), ".exe");
    }

    /// GitHub release downloads redirect to a signed URL whose path is a
    /// GUID with no extension; the real filename only survives in the query.
    /// Reading the path alone labelled a Notepad++ MSI as `.exe`, and the
    /// PE check then rejected the perfectly valid package.
    #[test]
    fn signed_cdn_query_still_names_the_package() {
        let gh = "https://release-assets.githubusercontent.com/github-production-release-asset/33014811/57f0db65-a376?sp=r&rscd=attachment%3B+filename%3Dnpp.8.9.9.1.Installer.x64.msi&sig=abc";
        assert_eq!(extension_of(gh), ".msi");
        assert_eq!(
            extension_of(
                "https://cdn/x/download?response-content-disposition=attachment%3B%20filename%3D%22app%201.2.zip%22"
            ),
            ".zip"
        );
        assert_eq!(
            extension_of("https://cdn/x/download?filename=setup.EXE&x=1"),
            ".exe"
        );
        // A `filename=` without a package extension falls back to the default.
        assert_eq!(
            extension_of("https://cdn/x/download?filename=readme&softid=1"),
            ".exe"
        );
    }

    #[test]
    fn sniff_package_ext_reads_magic_bytes() {
        let cases: [(&[u8], Option<&str>); 5] = [
            (
                &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1],
                Some(".msi"),
            ),
            (b"PK\x03\x04rest", Some(".zip")),
            (&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C], Some(".7z")),
            (b"<!DOCTYPE html>", None),
            (&[0x4D, 0x5A, 0, 0], None), // "MZ" without a PE header
        ];
        for (i, (bytes, want)) in cases.iter().enumerate() {
            let path = std::env::temp_dir().join(format!(
                "allstore-sniff-{}-{}.bin",
                std::process::id(),
                i
            ));
            std::fs::write(&path, bytes).unwrap();
            let mut f = File::open(&path).unwrap();
            assert_eq!(sniff_package_ext(&mut f), *want, "case {i}");
            let _ = std::fs::remove_file(&path);
        }
        // A real DOS/PE head is identified as an executable.
        let path =
            std::env::temp_dir().join(format!("allstore-sniff-{}-pe.bin", std::process::id()));
        let mut exe = vec![0u8; 0x200];
        exe[..2].copy_from_slice(b"MZ");
        exe[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        exe[0x80..0x84].copy_from_slice(b"PE\0\0");
        std::fs::write(&path, &exe).unwrap();
        let mut f = File::open(&path).unwrap();
        assert_eq!(sniff_package_ext(&mut f), Some(".exe"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pe_signature_rejects_renamed_html() {
        let mut page = vec![0u8; 0x200];
        page[..2].copy_from_slice(b"MZ"); // an HTML page cannot fake the PE stub
        assert!(!pe_signature_ok(&page));

        let mut exe = vec![0u8; 0x200];
        exe[..2].copy_from_slice(b"MZ");
        exe[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        exe[0x80..0x84].copy_from_slice(b"PE\0\0");
        assert!(pe_signature_ok(&exe));

        // A DOS stub longer than the sampled window cannot be checked further.
        let mut long_stub = vec![0u8; 0x40];
        long_stub[..2].copy_from_slice(b"MZ");
        long_stub[0x3C..0x40].copy_from_slice(&0x4000u32.to_le_bytes());
        assert!(pe_signature_ok(&long_stub));
        assert!(!pe_signature_ok(b"M"));
    }

    #[test]
    fn volume_prefixes_decide_whether_a_copy_is_needed() {
        assert_eq!(volume_of(r"C:\Users\x\Downloads"), Some("C:".into()));
        assert_eq!(volume_of(r"d:\Downloads"), Some("D:".into()));
        assert_eq!(volume_of(r"\\?\C:\Temp"), None);
    }

    /// Regression for "the progress bar has no denominator": Content-Length
    /// must be known before the first body chunk, even across the 302 hop.
    #[test]
    #[ignore = "requires live network"]
    fn live_headers_report_size_before_the_body() {
        use std::cell::Cell;
        let url = format!("{}/dlservice/download?softid=L118939", crate::model::BASE);
        let hint = Cell::new(0u64);
        let mut chunks = 0usize;
        let mut size_at_first_chunk = 0u64;
        let mut meta = |n: u64, _partial: bool| hint.set(n);
        let mut sink = |buf: &[u8]| -> bool {
            if chunks == 0 {
                size_at_first_chunk = hint.get();
            }
            chunks += 1;
            !buf.is_empty()
        };
        let r = net::fetch_binary_stream(&url, &mut sink, &mut meta)
            .expect("streaming download must succeed");
        println!(
            "content-length={} at_first_chunk={} chunks={} final={}",
            hint.get(),
            size_at_first_chunk,
            chunks,
            r.final_url
        );
        assert!(hint.get() > 0, "server must report Content-Length");
        assert_eq!(
            size_at_first_chunk,
            hint.get(),
            "size must arrive before the first byte"
        );
        assert!(chunks > 1, "body must stream in multiple chunks");
        assert_eq!(r.size, hint.get());
    }

    /// Full round trip: 302 -> plain-HTTP CDN -> temp file -> signature check
    /// -> rename into Downloads. Run with `cargo test -- --ignored`.
    /// The ~1 MB self-test file is removed at the end.
    #[test]
    #[ignore = "requires live network and writes a temporary file to Downloads"]
    fn live_download_writes_a_real_installer() {
        let url = format!("{}/dlservice/download?softid=L118939", crate::model::BASE);
        let path = download_package("AllStore-download-self-test", &url, 0)
            .expect("installer download must succeed");
        let len = std::fs::metadata(&path).expect("file must exist").len();
        let mut f = File::open(&path).unwrap();
        let mut head = [0u8; 2];
        f.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"MZ", "downloaded file is not a PE executable");
        drop(f);
        println!("downloaded {} bytes -> {}", len, path);
        assert!(len > 10_000, "installer is suspiciously small");
        std::fs::remove_file(&path).unwrap();
        let leftover = std::fs::read_dir(std::env::var("USERPROFILE").unwrap() + "\\Downloads")
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .contains("download-self-test")
            });
        assert!(!leftover, "no .part/temp file should remain");
    }

    /// The whole point of 0.9.0: a partial file on disk must be continued,
    /// not restarted. Seeds 300 KB of a real 1.19 MB installer, resumes it and
    /// compares the result byte-for-byte with a clean download of the same URL.
    #[test]
    #[ignore = "requires live network and writes temporary files"]
    fn live_resume_continues_from_partial_bytes() {
        let url = "https://webcdn.m.qq.com/spcmgr/download/znabc-5.23-1203.exe";
        let name = "AllStore-resume-self-test";
        let part = part_path(name, url);
        let _ = std::fs::remove_file(&part);
        let cut = 300_000u64;
        {
            let mut f = File::create(&part).expect("cannot seed a partial file");
            let mut written = 0u64;
            let mut sink = |buf: &[u8]| -> bool {
                let take = ((cut - written) as usize).min(buf.len());
                f.write_all(&buf[..take]).expect("seed write failed");
                written += take as u64;
                written < cut // stop the transfer once the seed is big enough
            };
            let mut meta = |_n: u64, _p: bool| {};
            let _ = net::fetch_binary_stream(url, &mut sink, &mut meta);
        }
        assert_eq!(partial_bytes(name, url), cut, "seed partial is wrong size");

        let resumed = download_package_ex(name, url, 0, None, None, true, None, None, None)
            .expect("resume must complete the package");
        let clean = download_package("AllStore-resume-self-test-clean", url, 0)
            .expect("clean download must succeed");

        let a = std::fs::read(&resumed.path).unwrap();
        let b = std::fs::read(&clean).unwrap();
        println!("resumed={} bytes clean={} bytes", a.len(), b.len());
        assert_eq!(a.len(), b.len(), "resumed file size differs");
        assert_eq!(&a[..2], b"MZ", "resumed file lost its PE signature");
        assert_eq!(a, b, "resumed bytes differ from a clean download");
        assert_eq!(partial_bytes(name, url), 0, ".part must be gone");

        std::fs::remove_file(&resumed.path).unwrap();
        std::fs::remove_file(&clean).unwrap();
    }

    #[test]
    fn digest_verification_accepts_match_and_rejects_tampering() {
        let path = std::env::temp_dir().join(format!(
            "allstore-verify-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, b"MZ installer bytes").unwrap();
        let good = crate::hash::sha256_file(&path).unwrap();
        assert!(verify_hash(&path.to_string_lossy(), &good, "工具", None).is_ok());
        assert!(
            verify_hash(
                &path.to_string_lossy(),
                &good.to_ascii_uppercase(),
                "工具",
                None
            )
            .is_ok()
        );

        std::fs::write(&path, b"MZ tampered bytes!!").unwrap();
        let err = verify_hash(&path.to_string_lossy(), &good, "工具", None).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert!(
            err.message.contains("SHA256"),
            "unexpected error: {}",
            err.message
        );
        assert_eq!(err.kind, FailureKind::Integrity);
        assert!(!err.retry_same_url());
        assert!(!crate::downloads::link_retryable(
            false,
            "https://cdn/x.exe",
            err.kind
        ));
    }

    /// Real vendor payload, deliberately wrong source digest: a valid Google
    /// signature must save it, while a false publisher claim must not.
    #[test]
    #[ignore = "requires live network and downloads the Chrome MSI"]
    fn live_chocolatey_drift_requires_the_right_signer() {
        use crate::choco::Install;
        let Install::Link { url, .. } = crate::choco::resolve("choco:googlechrome").unwrap() else {
            panic!("Chrome is expected to be a linked package");
        };
        let bytes = net::fetch_binary_limited(&url, 256 * 1024 * 1024).unwrap();
        let path =
            std::env::temp_dir().join(format!("allstore-chrome-drift-{}.msi", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let wrong = "00".repeat(32);
        let note = verify_hash(
            &path.to_string_lossy(),
            &wrong,
            "Google Chrome",
            Some("Google LLC."),
        )
        .expect("Google's valid signature must cover a stale source digest")
        .expect("signer-vouched delivery must carry a note");
        assert!(note.contains("Google"), "unexpected signer: {note}");
        let err = verify_hash(
            &path.to_string_lossy(),
            &wrong,
            "Google Chrome",
            Some("Contoso Software"),
        )
        .unwrap_err();
        assert!(
            err.message.contains("发布者"),
            "unexpected refusal: {}",
            err.message
        );
        assert_eq!(err.kind, FailureKind::Integrity);
        std::fs::remove_file(path).unwrap();
    }
}
