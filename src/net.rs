//! WinHTTP transport. Uses the system TLS store and the Windows/Internet
//! Explorer proxy settings — a static proxy, a PAC script or WPAD — so no
//! third-party TLS stack or manual proxy configuration is needed.
//!
//! The store's download endpoint answers with a 302 to a plain-HTTP CDN host.
//! WinHTTP refuses that downgrade by default, so redirects are handled here
//! explicitly: status codes and Content-Length are checked, and identity
//! headers are never forwarded to a redirect target.
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
use windows::Win32::Globalization::{CP_ACP, WideCharToMultiByte};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Networking::WinInet::InternetGetConnectedState;
use windows::core::{HSTRING, PCSTR, PCWSTR, PWSTR};

use crate::failure::{Failure, FailureKind};
use crate::model::{self, App, BASE, CH, ClassGroup, Detail};

/// Local diagnostic log (never transmitted anywhere). Bounded twice: a size
/// ceiling rotates the file to `allstore.log.1` (one generation kept, so the
/// session that triggered the failure is still inspectable), and
/// `ALLSTORE_LOG_LEVEL=error|warn|info` filters verbosity. Response bodies are
/// never logged.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum LogLevel {
    Error = 0,
    Warn = 1,
    Info = 2,
}

const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Largest buffer requested from one `WinHttpQueryDataAvailable` read. A
/// server-reported size is not trusted: without a ceiling a bogus value makes
/// a single allocation grab gigabytes.
const MAX_READ_CHUNK: u32 = 1024 * 1024;
/// Ceiling for non-streamed responses (JSON APIs, manifests). Bodies beyond
/// this are refused instead of buffered to the memory limit.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

fn log_threshold() -> LogLevel {
    match std::env::var("ALLSTORE_LOG_LEVEL")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "error" => LogLevel::Error,
        "warn" | "warning" => LogLevel::Warn,
        _ => LogLevel::Info,
    }
}

fn log_path() -> String {
    let dir = std::env::var("TEMP").unwrap_or_else(|_| ".".into());
    format!("{}\\allstore.log", dir)
}

/// Rotate when the active log exceeds `max` bytes. Renames to `<path>.1`,
/// replacing any previous generation, instead of deleting the history.
fn rotate_if_needed(path: &str, max: u64) {
    let Ok(md) = std::fs::metadata(path) else {
        return;
    };
    if md.len() <= max {
        return;
    }
    let backup = format!("{}.1", path);
    let _ = std::fs::remove_file(&backup);
    let _ = std::fs::rename(path, &backup);
}

pub fn log_at(level: LogLevel, msg: &str) {
    if level > log_threshold() {
        return;
    }
    let path = log_path();
    rotate_if_needed(&path, LOG_MAX_BYTES);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let tag = match level {
            LogLevel::Info => "INFO ",
            LogLevel::Warn => "WARN ",
            LogLevel::Error => "ERROR",
        };
        let _ = writeln!(f, "{} [{}] {}", ts, tag, msg);
    }
}

pub fn log(msg: &str) {
    log_at(LogLevel::Info, msg);
}

pub fn warn(msg: &str) {
    log_at(LogLevel::Warn, msg);
}

pub fn error(msg: &str) {
    log_at(LogLevel::Error, msg);
}

fn wide(s: &str) -> Vec<u16> {
    // WinHttpAddRequestHeaders takes an explicit character count, so the
    // buffer must NOT contain a trailing NUL.
    s.encode_utf16().collect()
}

/// True when Windows reports a usable connection. `InternetGetConnectedState`
/// answers from the network-list cache without opening a socket, which makes
/// it cheap enough to sample on a timer. A captive portal or a link that is up
/// but cannot route still returns true, so this gates *whether to try* — it
/// never turns a failure into a false "offline" claim.
pub fn online() -> bool {
    let mut flags = windows::Win32::Networking::WinInet::INTERNET_CONNECTION(0);
    unsafe { InternetGetConnectedState(&mut flags, Some(0)).is_ok() }
}

fn hs(s: &str) -> HSTRING {
    HSTRING::from(s)
}

/// Null-terminated UTF-16 buffer. WinHTTP's `PCWSTR` parameters need the
/// terminator that [`wide`] deliberately leaves out (it feeds APIs that take an
/// explicit character count).
fn wstr0(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// How one request should reach the network, derived from the current user's
/// Windows proxy settings.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum SessionProxy {
    /// No proxy; connect straight to the host.
    Direct,
    /// Let WinHTTP run WPAD discovery (having no higher-priority setting).
    Auto,
    /// A fixed proxy: `host:port` or `http=h:p;https=h:p`.
    Fixed {
        proxy: String,
        bypass: Option<String>,
    },
}

/// Snapshot of the Internet Explorer / Windows proxy configuration.
#[derive(Clone, Default)]
struct IeProxy {
    auto_detect: bool,
    pac: Option<String>,
    proxy: Option<String>,
    bypass: Option<String>,
}

/// Re-read the system settings at most this often, so toggling the proxy in
/// Windows Settings takes effect without restarting the app.
const PROXY_TTL: Duration = Duration::from_secs(30);

static IE_PROXY: OnceLock<Mutex<(Option<Instant>, IeProxy)>> = OnceLock::new();

fn ie_proxy() -> IeProxy {
    let cell = IE_PROXY.get_or_init(|| Mutex::new((None, IeProxy::default())));
    let mut guard = match cell.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let (Some(at), cfg) = (&guard.0, &guard.1)
        && at.elapsed() < PROXY_TTL
    {
        return cfg.clone();
    }
    let cfg = read_ie_proxy();
    *guard = (Some(Instant::now()), cfg.clone());
    cfg
}

fn read_ie_proxy() -> IeProxy {
    unsafe {
        let mut raw = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
        if WinHttpGetIEProxyConfigForCurrentUser(&mut raw).is_err() {
            log("WARN read IE proxy config failed");
            return IeProxy::default();
        }
        IeProxy {
            auto_detect: raw.fAutoDetect.as_bool(),
            pac: take_global_string(raw.lpszAutoConfigUrl),
            proxy: take_global_string(raw.lpszProxy),
            bypass: take_global_string(raw.lpszProxyBypass),
        }
    }
}

/// Copy one WinHTTP-allocated string, then free it with `GlobalFree` as the API
/// contract requires. Leaking these buffers would add up over a session.
unsafe fn take_global_string(p: PWSTR) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let text = unsafe { p.to_string() }.ok();
    let _ = unsafe { GlobalFree(Some(HGLOBAL(p.0 as *mut c_void))) };
    text.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// PAC scripts answer with browser-style tokens (`PROXY host:port`,
/// `DIRECT`, `SOCKS host:port`); WinHTTP wants the bare `host:port` list.
/// `None` means "connect directly".
fn normalize_pac_proxy(raw: &str) -> Option<String> {
    let mut parts = Vec::new();
    for token in raw.split(';') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        // `PROXY a:80; DIRECT` means "proxy first, direct only as fallback".
        // WinHTTP cannot encode a fallback list, so honour the proxy part and
        // ignore DIRECT whenever a usable proxy token is present.
        if token.eq_ignore_ascii_case("DIRECT") {
            continue;
        }
        let (kind, addr) = match token.split_once(char::is_whitespace) {
            Some((k, a)) => (k.to_ascii_uppercase(), a.trim()),
            None => ("PROXY".to_string(), token),
        };
        match kind.as_str() {
            // WinHTTP cannot speak SOCKS, so such a token is skipped.
            "PROXY" | "HTTP" | "HTTPS" if !addr.is_empty() => parts.push(addr),
            _ => {}
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(";"))
    }
}

/// Cached PAC decision per URL, with the moment it was resolved.
type PacCache = Mutex<HashMap<String, (Instant, Option<String>)>>;

/// PAC evaluation can take hundreds of milliseconds on a corporate network.
/// Results are cached per URL for a minute; the URL set is small (a download
/// plus its redirect targets), so a plain map with a size cap is enough.
fn pac_proxy(url: &str, pac: &str) -> Option<String> {
    static CACHE: OnceLock<PacCache> = OnceLock::new();
    let cell = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(cache) = cell.lock()
        && let Some((at, v)) = cache.get(url)
        && at.elapsed() < Duration::from_secs(60)
    {
        return v.clone();
    }
    let resolved = resolve_pac(url, pac);
    if let Ok(mut cache) = cell.lock() {
        if cache.len() >= 128 {
            cache.clear();
        }
        cache.insert(url.to_string(), (Instant::now(), resolved.clone()));
    }
    resolved
}

fn resolve_pac(url: &str, pac: &str) -> Option<String> {
    unsafe {
        let mut handles = Handles::new();
        let session = handles
            .add(WinHttpOpen(
                &hs("AllStore/1.0"),
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ))
            .ok()?;
        let pac_w = wstr0(pac);
        let url_w = wstr0(url);
        let mut opts = WINHTTP_AUTOPROXY_OPTIONS {
            dwFlags: WINHTTP_AUTOPROXY_CONFIG_URL,
            lpszAutoConfigUrl: PCWSTR(pac_w.as_ptr()),
            fAutoLogonIfChallenged: true.into(),
            ..Default::default()
        };
        let mut info = WINHTTP_PROXY_INFO::default();
        if WinHttpGetProxyForUrl(session, PCWSTR(url_w.as_ptr()), &mut opts, &mut info).is_err() {
            log("WARN PAC resolve failed, using direct connection");
            return None;
        }
        let raw = take_global_string(info.lpszProxy);
        let _ = take_global_string(info.lpszProxyBypass);
        raw.and_then(|r| normalize_pac_proxy(&r))
    }
}

fn session_proxy(url: &str) -> SessionProxy {
    let cfg = ie_proxy();
    // A manually configured proxy wins over auto-detection, exactly like
    // WinINet's precedence rules.
    if let Some(proxy) = cfg.proxy {
        return SessionProxy::Fixed {
            proxy,
            bypass: cfg.bypass,
        };
    }
    if let Some(pac) = cfg.pac {
        return match pac_proxy(url, &pac) {
            Some(proxy) => SessionProxy::Fixed {
                proxy,
                bypass: None,
            },
            None => SessionProxy::Direct,
        };
    }
    if cfg.auto_detect {
        SessionProxy::Auto
    } else {
        SessionProxy::Direct
    }
}

#[derive(Clone)]
struct UrlParts {
    host: String,
    path: String,
    port: u16,
    secure: bool,
}

fn split_url(url: &str) -> Result<UrlParts, String> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("不支持的链接协议：{}", &url[..url.len().min(48)]));
    };
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let default_port = if secure { 443 } else { 80 };
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let Some(end) = inner.find(']') else {
            return Err("链接中的 IPv6 地址格式错误".into());
        };
        let h = inner[..end].to_string();
        let p = inner[end + 1..]
            .strip_prefix(':')
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(default_port);
        (h, p)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(default_port)),
            None => (authority.to_string(), default_port),
        }
    };
    if host.is_empty() {
        return Err("链接缺少主机名".into());
    }
    // CDN object names occasionally contain spaces; WinHTTP wants them encoded.
    let path = path.replace(' ', "%20");
    Ok(UrlParts {
        host,
        path,
        port,
        secure,
    })
}

/// WinHTTP decodes response headers with the system ANSI codepage (`CP_ACP`).
/// Some CDNs write raw UTF-8 bytes into `Location` without percent encoding —
/// e.g. `联想` is `E8 81 94 E6 83 B3`, which WinHTTP on a zh-CN machine turns
/// into `鑱旀兂`. Sending that Unicode string back as a URL re-encodes it as
/// UTF-8 and the CDN answers 404 ("下载地址已失效"). Recover the original
/// bytes via `CP_ACP` and percent-encode them instead.
fn repair_header_location(raw: &str) -> String {
    if raw.is_ascii() {
        return raw.to_string();
    }
    let mut wide: Vec<u16> = raw.encode_utf16().collect();
    wide.push(0);
    let len = unsafe { WideCharToMultiByte(CP_ACP, 0, &wide, None, PCSTR::null(), None) };
    if len <= 1 {
        return raw.to_string();
    }
    let mut bytes = vec![0u8; len as usize];
    let n = unsafe { WideCharToMultiByte(CP_ACP, 0, &wide, Some(&mut bytes), PCSTR::null(), None) };
    if n <= 1 {
        return raw.to_string();
    }
    bytes.truncate((n - 1) as usize); // drop the NUL terminator
    // Only rewrite when the recovered bytes are valid UTF-8; genuine Unicode
    // characters in a Location header encode back to GBK and fail this check.
    if std::str::from_utf8(&bytes).is_err() || !bytes.iter().any(|b| *b >= 0x80) {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + 16);
    for b in bytes {
        if b.is_ascii() {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// Turn a Location header into an absolute URL, including protocol-relative,
/// root-relative and path-relative forms.
fn resolve_location(base: &str, loc: &str) -> String {
    let loc = repair_header_location(loc.trim());
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return loc;
    }
    let Some(scheme_end) = base.find("://").map(|i| i + 3) else {
        return loc;
    };
    let authority_end = base[scheme_end..]
        .find('/')
        .map(|i| scheme_end + i)
        .unwrap_or(base.len());
    let origin = &base[..authority_end];
    if let Some(rest) = loc.strip_prefix("//") {
        return format!("{}{}", &base[..scheme_end], rest);
    }
    if loc.starts_with('/') {
        return format!("{}{}", origin, loc);
    }
    let path = &base[authority_end..];
    let dir = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    format!("{}{}/{}", origin, dir, loc)
}

/// Close every request-scoped WinHTTP handle even when an early `?` returns.
///
/// Sessions are not owned here: they are shared between requests and kept in
/// the session pool, so an attempt only closes its own connect/request handles.
struct Handles {
    handles: Vec<*mut c_void>,
}

impl Handles {
    fn new() -> Self {
        Self {
            handles: Vec::with_capacity(3),
        }
    }
    fn add(&mut self, h: *mut c_void) -> Result<*mut c_void, Failure> {
        if h.is_null() {
            return Err(Failure::local("网络组件初始化失败，请重启软件"));
        }
        self.handles.push(h);
        Ok(h)
    }
}

impl Drop for Handles {
    fn drop(&mut self) {
        unsafe {
            for &h in self.handles.iter().rev() {
                WinHttpCloseHandle(h).ok();
            }
        }
    }
}

fn query_status(request: *mut c_void) -> u32 {
    unsafe {
        let mut code = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let mut index = 0u32;
        let ok = WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut code as *mut u32 as *mut c_void),
            &mut size,
            &mut index,
        )
        .is_ok();
        if ok { code } else { 0 }
    }
}

fn query_header(request: *mut c_void, info: u32) -> Option<String> {
    unsafe {
        let mut size = 0u32;
        let mut index = 0u32;
        // The first call is expected to report ERROR_INSUFFICIENT_BUFFER and
        // fill in the required byte count.
        let _ = WinHttpQueryHeaders(request, info, PCWSTR::null(), None, &mut size, &mut index);
        if size == 0 || size > 64 * 1024 {
            return None;
        }
        let mut buf = vec![0u16; (size as usize / 2) + 1];
        let mut index = 0u32;
        let ok = WinHttpQueryHeaders(
            request,
            info,
            PCWSTR::null(),
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut size,
            &mut index,
        )
        .is_ok();
        if !ok {
            return None;
        }
        let n = (size as usize / 2).min(buf.len());
        let s = String::from_utf16_lossy(&buf[..n]);
        let s = s.trim_end_matches('\0').trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }
}

type Sink<'a> = Option<&'a mut dyn FnMut(&[u8]) -> bool>;
/// Called once as soon as the final 2xx headers arrive, before the body
/// streams. Args: (total_size_of_the_whole_file, is_partial_206). For a 200
/// this is just Content-Length; for a 206 it is `Range.start + Content-Length`
/// so a progress bar keeps the *whole* file as its denominator.
type MetaSink<'a> = Option<&'a mut dyn FnMut(u64, bool)>;

struct OneResp {
    status: u32,
    location: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    content_length: Option<u64>,
    bytes: Vec<u8>,
    /// Bytes read from this response body (a 206 body = remaining range).
    total: u64,
    /// Size of the complete file (206: range start + length; else length).
    whole_total: u64,
}

/// Parse `bytes START-END/TOTAL` from a Content-Range header. Returns
/// (start, total) or None for an unrangeable/malformed response.
pub fn parse_content_range(v: &str) -> Option<(u64, u64)> {
    let v = v.trim();
    let body = v.strip_prefix("bytes ")?;
    let (span, total) = body.rsplit_once('/')?;
    let total: u64 = total.parse().ok()?;
    let (start, end) = span.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    if start > end || end >= total {
        return None;
    }
    Some((start, total))
}

/// WinHTTP reports transport trouble as an HRESULT, which reads as
/// `0x80072EE7` in a download row. Map the codes a user can actually hit onto
/// plain Chinese. The failure kind is always transient here; callers decide
/// whether to retry or to try another source.
fn transport_err(e: &windows::core::Error) -> Failure {
    Failure::transient(friendly_transport_code(e.code().0 as u32))
}

/// Same wording as [`transport_err`], callable from a saved error string that
/// only kept the HRESULT.
pub(crate) fn friendly_transport_code(code: u32) -> String {
    let what = match code {
        0x80072EE7 | 0x800C0005 => "无法解析下载服务器域名",
        0x80072EFD => "无法连接下载服务器",
        0x80072EE2 => "连接下载服务器超时",
        0x80072EFE => "下载连接被中断",
        0x80072F8F | 0x80072F7D => "与下载服务器建立安全连接失败",
        0x80072EE6 => "下载地址格式无效",
        _ => "下载网络错误",
    };
    format!("{}（0x{:08X}）", what, code)
}

/// Status codes that mean "the proxy itself is the problem" rather than the
/// origin server: authentication required, or the proxy could not reach
/// upstream. Such a response is retried once over a direct connection.
fn proxy_rejected(status: u32) -> bool {
    matches!(status, 407 | 502 | 504)
}

/// Keep a NUL-terminated copy of `s` alive in `strings` and return a pointer
/// to it. WinHTTP does not copy strings handed to session options, so the
/// owning [`SharedSession`] must hold them until its handle is closed.
fn keep_wide(strings: &mut Vec<Vec<u16>>, s: &str) -> *const u16 {
    let buf = wstr0(s);
    let ptr = buf.as_ptr();
    strings.push(buf);
    ptr
}

/// Install the session proxy. `Auto` is expressed through `WinHttpOpen`, which
/// is the only place `WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY` is accepted.
unsafe fn apply_proxy(session: *mut c_void, route: &SessionProxy, strings: &mut Vec<Vec<u16>>) {
    let info = match route {
        SessionProxy::Direct | SessionProxy::Auto => WINHTTP_PROXY_INFO {
            dwAccessType: WINHTTP_ACCESS_TYPE_NO_PROXY,
            ..Default::default()
        },
        SessionProxy::Fixed { proxy, bypass } => {
            let p = keep_wide(strings, proxy) as *mut u16;
            let b = bypass.as_deref().map(|v| keep_wide(strings, v) as *mut u16);
            WINHTTP_PROXY_INFO {
                dwAccessType: WINHTTP_ACCESS_TYPE_NAMED_PROXY,
                lpszProxy: PWSTR(p),
                lpszProxyBypass: b.map(PWSTR).unwrap_or_default(),
            }
        }
    };
    // WinHttpSetOption wants the raw structure bytes, not a Rust reference.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            &info as *const WINHTTP_PROXY_INFO as *const u8,
            std::mem::size_of::<WINHTTP_PROXY_INFO>(),
        )
    };
    if WinHttpSetOption(
        Some(session as *const c_void),
        WINHTTP_OPTION_PROXY,
        Some(bytes),
    )
    .is_err()
    {
        log("WARN apply proxy setting failed");
    }
}

/// Upper bound on cached sessions. Each distinct proxy route gets one entry;
/// the least recently used one is dropped when the table is full. Active
/// requests keep an `Arc`, so an evicted session is closed only after they
/// finish.
const SESSION_POOL_MAX: usize = 8;

/// WPAD sessions are rebuilt after this long so a proxy that changed while the
/// app stayed open is picked up again. Fixed and direct routes are keyed by
/// their exact settings, so a config change already selects another entry.
const AUTO_SESSION_TTL: Duration = Duration::from_secs(120);

/// A WinHTTP session shared by every request that uses the same proxy route.
///
/// WinHTTP pools connections per session, so reusing a session lets repeated
/// calls to one host keep the TCP/TLS connection and its TLS session ticket
/// instead of paying for a fresh handshake each time. WinHTTP handles are
/// documented as thread-safe, which makes sharing one session across worker
/// threads sound.
struct SharedSession {
    handle: *mut c_void,
    /// Proxy strings the session option points at; WinHTTP does not copy those
    /// strings, so they must stay alive until the handle is closed.
    _strings: Vec<Vec<u16>>,
}

// SAFETY: WinHTTP handles are thread-safe and may be used concurrently.
unsafe impl Send for SharedSession {}
unsafe impl Sync for SharedSession {}

impl Drop for SharedSession {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.handle);
        }
    }
}

struct PoolEntry {
    route: SessionProxy,
    session: Arc<SharedSession>,
    created: Instant,
    used: Instant,
}

type SessionPool = Mutex<Vec<PoolEntry>>;

fn session_pool() -> &'static SessionPool {
    static POOL: OnceLock<SessionPool> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Vec::new()))
}

fn open_session(route: &SessionProxy) -> Result<SharedSession, Failure> {
    unsafe {
        let access = match route {
            SessionProxy::Auto => WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            _ => WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
        };
        let handle = WinHttpOpen(
            &hs("AllStore/1.0"),
            access,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if handle.is_null() {
            return Err(Failure::local("网络组件初始化失败，请重启软件"));
        }
        let mut strings = Vec::new();
        if !matches!(route, SessionProxy::Auto) {
            apply_proxy(handle, route, &mut strings);
        }
        Ok(SharedSession {
            handle,
            _strings: strings,
        })
    }
}

/// A session for `route`, opening one on first use. A poisoned pool only
/// costs caching: the caller still gets a working, unshared session.
fn session_for(route: &SessionProxy) -> Result<Arc<SharedSession>, Failure> {
    let now = Instant::now();
    if let Ok(mut pool) = session_pool().lock()
        && let Some(pos) = pool.iter().position(|e| &e.route == route)
    {
        let expired =
            matches!(route, SessionProxy::Auto) && pool[pos].created.elapsed() >= AUTO_SESSION_TTL;
        if !expired {
            pool[pos].used = now;
            return Ok(pool[pos].session.clone());
        }
        pool.remove(pos);
    }
    let fresh = Arc::new(open_session(route)?);
    if let Ok(mut pool) = session_pool().lock() {
        // Another thread may have opened the same route while this one was
        // creating its session; converge on the pooled one so the route keeps
        // a single connection pool.
        if let Some(existing) = pool
            .iter()
            .find(|e| &e.route == route)
            .map(|e| e.session.clone())
        {
            return Ok(existing);
        }
        if pool.len() >= SESSION_POOL_MAX
            && let Some(pos) = pool
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.used)
                .map(|(i, _)| i)
        {
            pool.remove(pos);
        }
        pool.push(PoolEntry {
            route: route.clone(),
            session: fresh.clone(),
            created: now,
            used: now,
        });
    }
    Ok(fresh)
}

/// WinHTTP timeouts (resolve, connect, send, receive) in milliseconds.
/// Control-plane calls — token, catalog, link probes — must fail fast on a
/// stalled route so one dead host cannot hold the whole first paint. Only a
/// streaming installer download keeps the generous receive window.
fn timeouts_for(streaming: bool) -> [i32; 4] {
    if streaming {
        [10_000, 15_000, 15_000, 60_000]
    } else {
        [5_000, 8_000, 8_000, 20_000]
    }
}

/// One attempt over an explicit route. `wrote` is flipped as soon as body
/// bytes reach the sink, which makes a retry unsafe (it would duplicate data).
/// The argument list mirrors [`one`] plus the route and that flag; splitting it
/// into a struct would only add indirection.
#[allow(clippy::too_many_arguments)]
fn one_attempt(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    carry: &[(&str, String)],
    body: Option<&[u8]>,
    sink: &mut Sink<'_>,
    meta: &mut MetaSink<'_>,
    route: &SessionProxy,
    wrote: &mut bool,
) -> Result<OneResp, Failure> {
    unsafe {
        let u = split_url(url).map_err(Failure::link_dead)?;
        // Declaration order matters: request-scoped handles in `handles` drop
        // before `session` releases the shared WinHTTP session.
        let session = session_for(route)?;
        let mut handles = Handles::new();
        let connect = handles.add(WinHttpConnect(session.handle, &hs(&u.host), u.port, 0))?;
        let flags = if u.secure {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let request = handles.add(WinHttpOpenRequest(
            connect,
            &hs(method),
            &hs(&u.path),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        ))?;

        // We follow redirects ourselves so HTTPS -> HTTP CDN hops are allowed
        // and identity headers never leak to a third-party host.
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        let _ = WinHttpSetOption(
            Some(request as *const c_void),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&policy.to_ne_bytes()),
        );
        let t = timeouts_for(sink.is_some());
        let _ = WinHttpSetTimeouts(request, t[0], t[1], t[2], t[3]);

        let mut hdr = String::new();
        for (k, v) in headers.iter().chain(carry.iter()) {
            hdr.push_str(k);
            hdr.push_str(": ");
            hdr.push_str(v);
            hdr.push_str("\r\n");
        }
        if !hdr.is_empty() {
            let w = wide(&hdr);
            if WinHttpAddRequestHeaders(request, &w, WINHTTP_ADDREQ_FLAG_ADD).is_err() {
                log("WARN add headers failed");
            }
        }

        let (ptr, len) = match body {
            Some(b) => (Some(b.as_ptr() as *const c_void), b.len() as u32),
            None => (None, 0),
        };
        WinHttpSendRequest(request, None, ptr, len, len, 0).map_err(|e| transport_err(&e))?;
        WinHttpReceiveResponse(request, std::ptr::null_mut()).map_err(|e| transport_err(&e))?;

        let status = query_status(request);
        let content_length = query_header(request, WINHTTP_QUERY_CONTENT_LENGTH)
            .and_then(|s| s.trim().parse::<u64>().ok());
        if (300..400).contains(&status) {
            return Ok(OneResp {
                status,
                location: query_header(request, WINHTTP_QUERY_LOCATION),
                etag: query_header(request, WINHTTP_QUERY_ETAG),
                last_modified: query_header(request, WINHTTP_QUERY_LAST_MODIFIED),
                content_length,
                bytes: Vec::new(),
                total: 0,
                whole_total: 0,
            });
        }
        let success = (200..300).contains(&status);
        // 206 Partial Content: the body is only the remaining range. The
        // complete file size comes from Content-Range (start + length), which
        // is what the progress bar must use as its denominator.
        let partial = status == 206;
        let whole_total = if partial {
            query_header(request, WINHTTP_QUERY_CONTENT_RANGE)
                .and_then(|s| parse_content_range(&s).map(|(_, total)| total))
                .or(content_length)
        } else {
            content_length
        };
        if success
            && let Some(total) = whole_total
            && let Some(f) = meta.as_mut()
        {
            f(total, partial);
        }

        let mut bytes = Vec::new();
        let mut total = 0u64;
        loop {
            let mut available = 0u32;
            WinHttpQueryDataAvailable(request, &mut available)
                .map_err(|e| Failure::transient(format!("查询响应数据失败：{}", e)))?;
            if available == 0 {
                break;
            }
            let want = available.min(MAX_READ_CHUNK);
            let mut buf = vec![0u8; want as usize];
            let mut read = 0u32;
            WinHttpReadData(request, buf.as_mut_ptr() as *mut c_void, want, &mut read)
                .map_err(|e| transport_err(&e))?;
            buf.truncate(read as usize);
            if buf.is_empty() {
                break;
            }
            total += buf.len() as u64;
            if success && let Some(f) = sink.as_mut() {
                // From here on the caller owns bytes, so a retry would append
                // a second copy of the file.
                *wrote = true;
                if !f(&buf) {
                    return Err(Failure::cancelled("下载被中止"));
                }
                continue;
            }
            // Error bodies are only kept for diagnostics.
            if !success && bytes.len() >= 4096 {
                continue;
            }
            if bytes.len().saturating_add(buf.len()) > MAX_RESPONSE_BYTES {
                return Err(Failure::invalid_package(format!(
                    "响应内容超过 {} 安全上限，已停止读取",
                    MAX_RESPONSE_BYTES / (1024 * 1024)
                )));
            }
            bytes.extend_from_slice(&buf);
        }
        if partial {
            let requested = carry
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("Range"))
                .and_then(|(_, v)| v.trim().strip_prefix("bytes="))
                .and_then(|v| v.strip_suffix('-'))
                .and_then(|v| v.parse::<u64>().ok());
            let valid = query_header(request, WINHTTP_QUERY_CONTENT_RANGE)
                .and_then(|s| parse_content_range(&s))
                .is_some_and(|(start, total)| {
                    requested.is_none_or(|from| start == from)
                        && content_length.is_some_and(|len| start.saturating_add(len) == total)
                        && whole_total == Some(total)
                });
            if !valid {
                return Err(Failure::invalid_package(
                    "服务器返回的续传范围无效，已停止本次下载",
                ));
            }
        }
        Ok(OneResp {
            status,
            location: None,
            etag: query_header(request, WINHTTP_QUERY_ETAG),
            last_modified: query_header(request, WINHTTP_QUERY_LAST_MODIFIED),
            content_length,
            bytes,
            total,
            whole_total: whole_total.unwrap_or(total),
        })
    }
}

/// A single HTTP round trip. Redirect bodies are discarded; only a final 2xx
/// response is streamed into `sink`.
///
/// The request goes through whatever proxy the user configured in Windows. A
/// broken or misdetected proxy is the most common reason for "this app has no
/// internet" on a corporate network, so one direct retry is made when the
/// proxy fails before any body bytes were delivered.
fn one(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    // Headers safe to forward on *every* redirect hop (currently Range).
    // `headers` above are identity headers and stay on hop 0 only.
    carry: &[(&str, String)],
    body: Option<&[u8]>,
    sink: &mut Sink<'_>,
    meta: &mut MetaSink<'_>,
) -> Result<OneResp, Failure> {
    let route = session_proxy(url);
    if route == SessionProxy::Direct {
        let mut wrote = false;
        return one_attempt(
            method, url, headers, carry, body, sink, meta, &route, &mut wrote,
        );
    }
    let mut wrote = false;
    let first = one_attempt(
        method, url, headers, carry, body, sink, meta, &route, &mut wrote,
    );
    let retryable = match &first {
        Ok(r) => proxy_rejected(r.status),
        // A transport failure after body bytes arrived is the origin's fault.
        Err(_) => !wrote,
    };
    if !retryable {
        return first;
    }
    let host = split_url(url).map(|u| u.host).unwrap_or_default();
    match &first {
        Ok(r) => log(&format!("PROXY HTTP {} {} -> retry direct", r.status, host)),
        Err(e) => log(&format!("PROXY failed {} ({}) -> retry direct", host, e)),
    }
    let mut wrote = false;
    match one_attempt(
        method,
        url,
        headers,
        carry,
        body,
        sink,
        meta,
        &SessionProxy::Direct,
        &mut wrote,
    ) {
        Ok(r) => Ok(r),
        // Keep the proxy-side error: "代理需要身份验证" tells the user far
        // more than the timeout a dead direct route produces.
        Err(_) => first,
    }
}

/// Turn a failed HTTP attempt into a line a user can act on. CDN error bodies
/// are JSON blobs (`{"errorcode":-46628,...}`) that mean nothing in a list row,
/// so they are dropped in favour of a short explanation.
pub(crate) fn friendly_http_error(status: u32, body: &[u8]) -> String {
    let base = match status {
        404 | 410 => "下载地址已失效，请重新获取".to_string(),
        403 => "下载被拒绝，该地址可能需要登录或限制地区".to_string(),
        407 => "系统代理需要身份验证，请检查 Windows 代理设置".to_string(),
        429 => "请求太频繁，请稍后重试".to_string(),
        500..=599 => "下载服务器暂时不可用，请稍后重试".to_string(),
        400..=499 => "下载请求被拒绝，请稍后重试".to_string(),
        _ => "下载失败，请稍后重试".to_string(),
    };
    // A plain-text body occasionally carries the real reason ("file not
    // found"); JSON or HTML noise is dropped instead of flooding the row.
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    let noisy = text.starts_with('{') || text.starts_with('<') || text.starts_with("<!DOCTYPE");
    if text.is_empty() || noisy || text.chars().count() > 60 {
        base
    } else {
        format!("{}：{}", base, text)
    }
}

/// Classify a failed HTTP status for the retry/failover decisions: a busy or
/// broken server is worth retrying, a gone object is worth another source, and
/// a proxy demanding credentials is a local configuration problem.
fn http_failure(status: u32, body: &[u8]) -> Failure {
    let kind = match status {
        407 => FailureKind::Local,
        429 | 500..=599 => FailureKind::Transient,
        _ => FailureKind::LinkDead,
    };
    Failure::new(kind, friendly_http_error(status, body))
}

pub struct HttpResponse {
    pub bytes: Vec<u8>,
    pub final_url: String,
    pub content_length: Option<u64>,
    /// HTTP status of the final response ( notably 304 for conditional GET ).
    pub status: u32,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// True when the server honoured a Range request with 206.
    pub resumed: bool,
    /// Size of the complete file (206: range start + length, 200: length).
    pub whole_total: u64,
}

/// Perform a request, following up to six redirects manually.
fn request(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    // Safe-to-forward headers (Range) present on *every* hop, including the
    // final CDN after a redirect. Identity headers above stay on hop 0.
    carry: &[(&str, String)],
    body: Option<&[u8]>,
    mut sink: Sink<'_>,
    mut meta: MetaSink<'_>,
) -> Result<HttpResponse, Failure> {
    let streaming = sink.is_some();
    let mut current = url.to_string();
    let mut cur_method = method.to_string();
    let mut cur_body = body;
    let empty: [(&str, String); 0] = [];

    for hop in 0..6 {
        let send_headers: &[(&str, String)] = if hop == 0 { headers } else { &empty };
        let r = one(
            &cur_method,
            &current,
            send_headers,
            carry,
            cur_body,
            &mut sink,
            &mut meta,
        )?;
        log(&format!(
            "HTTP {} {} hop={} status={} len={}",
            cur_method,
            split_url(&current).map(|u| u.host).unwrap_or_default(),
            hop,
            r.status,
            r.total
        ));
        if r.status == 304 {
            return Ok(HttpResponse {
                bytes: Vec::new(),
                final_url: current,
                content_length: None,
                status: 304,
                etag: r.etag,
                last_modified: r.last_modified,
                resumed: false,
                whole_total: 0,
            });
        }
        if (300..400).contains(&r.status) {
            let Some(loc) = r.location else {
                return Err(Failure::link_dead(format!(
                    "服务器返回 HTTP {} 但没有重定向地址",
                    r.status
                )));
            };
            current = resolve_location(&current, &loc);
            // 301/302/303 turn POST into GET and drop the request body.
            if cur_method != "GET" && cur_method != "HEAD" {
                cur_method = "GET".into();
                cur_body = None;
            }
            continue;
        }
        if !(200..300).contains(&r.status) {
            return Err(http_failure(r.status, &r.bytes));
        }
        if streaming {
            if let Some(expected) = r.content_length
                && expected > 0
                && r.total != expected
            {
                return Err(Failure::transient(format!(
                    "下载不完整：应为 {} 字节，实际 {} 字节",
                    expected, r.total
                )));
            }
            if r.total == 0 {
                return Err(Failure::transient("下载内容为空（服务器未返回安装包）"));
            }
        }
        return Ok(HttpResponse {
            bytes: r.bytes,
            final_url: current,
            content_length: r.content_length,
            status: r.status,
            etag: r.etag,
            last_modified: r.last_modified,
            resumed: r.status == 206,
            whole_total: r.whole_total,
        });
    }
    Err(Failure::link_dead("重定向次数过多，已放弃下载"))
}

/// JSON/API request: body is returned, no streaming sink.
fn http(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    request(method, url, headers, &[], body, None, None)
        .map(|r| r.bytes)
        .map_err(|e| e.message)
}

fn identity_headers(token: &str) -> Vec<(&'static str, String)> {
    vec![
        ("token", token.to_string()),
        ("vt", "0".into()),
        ("productCode", "2".into()),
        ("clientType", "1".into()),
        ("h5version", CH.into()),
        ("cpuVendor", String::new()),
        ("h5need", "1111111111111111".into()),
        ("Referer", "https://pc.lenovomm.cn/".into()),
        ("Origin", "https://pc.lenovomm.cn".into()),
        (
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/124.0.0.0 Safari/537.36".into(),
        ),
    ]
}

/// Register a fresh client token. The minimal legal device profile is enough —
/// no serial number, UUID or MAC is collected or transmitted.
pub fn register() -> Result<String, String> {
    let body = format!(
        r#"{{"ch":"{}","mac":"","mt":"","os":"win11","osBit":"64","sn":"","uuid":"","cpuVendor":"","cpuIdentifier":"","osVersion":"10.0.26300"}}"#,
        CH
    );
    let url = format!("{}/appbase/token/register", BASE);
    let resp = http(
        "POST",
        &url,
        &[("Content-Type", "application/json".into())],
        Some(body.as_bytes()),
    )?;
    let p = model::payload(&resp).map_err(|e| {
        log(&format!("FAIL register payload {}", e));
        e
    })?;
    let token = p
        .data
        .as_str()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            log(&format!("FAIL register status={}", p.status));
            "初始化失败，请检查网络后重试".to_string()
        })?;
    log(&format!("TOKEN ok len={} status={}", token.len(), p.status));
    Ok(token)
}

fn get(token: &str, path: &str) -> Result<serde_json::Value, String> {
    let url = format!("{}{}", BASE, path);
    let resp = http("GET", &url, &identity_headers(token), None)?;
    let p = model::payload(&resp).map_err(|e| {
        log(&format!("FAIL get payload {} bytes={}", e, resp.len()));
        e
    })?;
    log(&format!(
        "GET {} status={} dataLen={}",
        path.split('?').next().unwrap_or(path),
        p.status,
        p.data.to_string().len()
    ));
    if p.status != 0 {
        log(&format!(
            "GET {} service status={}",
            path.split('?').next().unwrap_or(path),
            p.status
        ));
        return Err("服务暂时不可用，请稍后重试".into());
    }
    Ok(p.data)
}

pub fn classes(token: &str) -> Result<Vec<ClassGroup>, String> {
    let v = get(token, "/appstorecontents/class/all_classes_list")?;
    let out = model::parse_classes(&v);
    log(&format!("CLASSES groups={}", out.len()));
    Ok(out)
}

pub fn class_apps(token: &str, code: &str, class_id: &str, limit: u32) -> Result<Vec<App>, String> {
    class_apps_page(token, code, class_id, limit, 0).map(|(apps, _)| apps)
}

/// One page of a category, plus the category's advertised total (`count`).
/// The API caps `limit` around 300 and ignores larger values, so callers that
/// need the whole category must walk `skip` until `count` is reached.
pub fn class_apps_page(
    token: &str,
    code: &str,
    class_id: &str,
    limit: u32,
    skip: u32,
) -> Result<(Vec<App>, u32), String> {
    let path = format!(
        "/appstorecontents/class/class_apps_list?code={}&id={}&skip={}&limit={}&refresh=true",
        code, class_id, skip, limit
    );
    let v = get(token, &path)?;
    let count = v
        .get("count")
        .and_then(|c| c.as_u64())
        .map(|c| c.min(u32::MAX as u64) as u32)
        .unwrap_or(0);
    let out = model::parse_apps(&v);
    log(&format!(
        "APPS class={} id={} skip={} total={} rows={}",
        code,
        class_id,
        skip,
        count,
        out.len()
    ));
    Ok((out, count))
}

pub fn search(token: &str, keyword: &str) -> Result<Vec<App>, String> {
    let path = format!(
        "/searchcontent/search/v4.0/search_apps?softName={}&skip=0&limit=36",
        model::urlencode(keyword)
    );
    let v = get(token, &path)?;
    let out = model::parse_apps(&v);
    log(&format!("SEARCH count={}", out.len()));
    Ok(out)
}

pub fn details(token: &str, id: &str) -> Result<Detail, String> {
    let path = format!(
        "/appstorecontents/app/details_new?softid={}&bizInfo=%7B%7D",
        model::urlencode(id)
    );
    let data = get(token, &path)?;
    serde_json::from_value::<Detail>(data).map_err(|e| e.to_string())
}

/// Raw status of one probe, following redirects. A non-2xx is a *result*, not
/// an error here: the caller decides which codes really mean "file is gone".
/// Range requests abort after the first chunk so a server that ignores
/// `Range: bytes=0-0` cannot turn a liveness check into a full download.
fn probe_status(method: &str, url: &str, ranged: bool) -> Option<u32> {
    let range: Vec<(&str, String)> = if ranged {
        vec![("Range", "bytes=0-0".into())]
    } else {
        Vec::new()
    };
    let carry: &[(&str, String)] = &range;
    let mut current = url.to_string();
    for _ in 0..6 {
        let mut stop = |_chunk: &[u8]| -> bool { false };
        let mut sink: Sink<'_> = Some(&mut stop);
        let mut meta: MetaSink<'_> = None;
        let r = match one(method, &current, &[], carry, None, &mut sink, &mut meta) {
            Ok(r) => r,
            // Body bytes arrived before the sink aborted — the object exists.
            Err(e) if e.kind == FailureKind::Cancelled => return Some(200),
            Err(_) => return None,
        };
        if (300..400).contains(&r.status) {
            current = resolve_location(&current, &r.location?);
            continue;
        }
        return Some(r.status);
    }
    None
}

/// Only 404/410 are proof that an installer is gone. CDNs answer HEAD with
/// 403/405/429/5xx (or nothing at all) for perfectly good objects; treating
/// those as death silently removes working apps from every category page.
/// A ranged GET is the fallback: if it also says 404/410 the link is dead,
/// otherwise keep the card and let the downloader report any real failure.
fn alive_from_statuses(head: Option<u32>, ranged_get: Option<u32>) -> bool {
    match head {
        Some(200..=299) => true,
        Some(404 | 410) => false,
        _ => !matches!(ranged_get, Some(404 | 410)),
    }
}

/// HEAD-probe a download link. Used to hide entries whose CDN object is gone:
/// the Tencent list API keeps advertising files it has already deleted.
pub fn url_alive(url: &str) -> bool {
    let head = probe_status("HEAD", url, false);
    let get = match head {
        Some(200..=299) | Some(404 | 410) => None,
        _ => probe_status("GET", url, true),
    };
    alive_from_statuses(head, get)
}

/// Fetch a small binary resource (app icon).
pub fn fetch_binary(url: &str) -> Result<Vec<u8>, String> {
    http("GET", url, &[], None)
}

/// Fetch and parse a small JSON document from any host (used by the extra
/// software sources, which do not belong to the Lenovo token API).
pub fn fetch_json(url: &str) -> Result<serde_json::Value, String> {
    let body = fetch_binary(url)?;
    serde_json::from_slice(&body).map_err(|e| format!("JSON：{}", e))
}

/// Fetch a small binary resource, refusing to buffer past `limit`. A package
/// manifest is a few kilobytes; a body that keeps growing (a CDN serving the
/// installer instead of the package, a huge embedded payload) must be cut off
/// instead of filling memory to the brim.
pub fn fetch_binary_limited(url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::new();
    let mut over = false;
    let result = fetch_binary_stream(
        url,
        &mut |chunk: &[u8]| {
            if out.len() as u64 + chunk.len() as u64 > limit {
                over = true;
                return false;
            }
            out.extend_from_slice(chunk);
            true
        },
        &mut |_, _| {},
    );
    if over {
        return Err(format!("返回内容超过 {} 上限", limit));
    }
    result.map_err(|e| e.message)?;
    Ok(out)
}

/// GET with caller-chosen headers, keeping the final URL. GitHub's
/// `releases/latest` answers with a redirect whose path *is* the tag, so the
/// resolved address matters as much as the body.
pub fn get_with(url: &str, headers: &[(&str, String)]) -> Result<HttpResponse, String> {
    request("GET", url, headers, &[], None, None, None).map_err(|e| e.message)
}

/// Same, parsed as JSON (GitHub's API rejects requests with no User-Agent).
pub fn get_json_with(url: &str, headers: &[(&str, String)]) -> Result<serde_json::Value, String> {
    let body = get_with(url, headers)?.bytes;
    serde_json::from_slice(&body).map_err(|e| format!("JSON：{}", e))
}

/// Result of a conditional GET: `NotModified` means the cached rows are still
/// current and the caller must not rewrite them.
pub enum Conditional<T> {
    Fresh(T, Option<String>, Option<String>),
    NotModified,
}

/// Same as `get_with`, but reports HTTP 304 as `Conditional::NotModified`
/// instead of an error and returns the response's ETag / Last-Modified.
pub fn get_conditional(
    url: &str,
    headers: &[(&str, String)],
) -> Result<Conditional<Vec<u8>>, String> {
    let r = get_with(url, headers)?;
    if r.status == 304 {
        return Ok(Conditional::NotModified);
    }
    Ok(Conditional::Fresh(r.bytes, r.etag, r.last_modified))
}

pub fn fetch_json_conditional(
    url: &str,
    headers: &[(&str, String)],
) -> Result<Conditional<serde_json::Value>, String> {
    match get_conditional(url, headers)? {
        Conditional::Fresh(bytes, etag, lm) => {
            let v = serde_json::from_slice(&bytes).map_err(|e| format!("JSON：{e}"))?;
            Ok(Conditional::Fresh(v, etag, lm))
        }
        Conditional::NotModified => Ok(Conditional::NotModified),
    }
}

/// Metadata returned after a streamed package download. The final URL lets the
/// caller pick a truthful file extension instead of blindly writing `.exe`.
pub struct Fetch {
    pub final_url: String,
    /// Bytes delivered by *this* response (a 206 body = remaining range).
    pub size: u64,
    /// Size of the complete file across all ranges.
    pub total: u64,
    /// True when the server honoured `Range` with 206 Partial Content.
    pub resumed: bool,
}

/// Stream an installer to `sink`, reporting the whole-file size as soon as the
/// final response headers arrive so the UI can draw a real percentage from
/// byte 0. `meta` receives (whole_file_size, is_partial_206). Returning `false`
/// from the sink aborts the transfer.
pub fn fetch_binary_stream(
    url: &str,
    sink: &mut dyn FnMut(&[u8]) -> bool,
    meta: &mut dyn FnMut(u64, bool),
) -> Result<Fetch, Failure> {
    fetch_binary_stream_resume(url, 0, sink, meta)
}

/// Same as `fetch_binary_stream` but asks the server for bytes `[from..]`.
/// A `Range` header is attached to *every* redirect hop so it survives the
/// store's 302-to-CDN dance. Servers that ignore it reply 200 with the full
/// body; `Fetch.resumed` is then false and the caller must overwrite from 0.
pub fn fetch_binary_stream_resume(
    url: &str,
    from: u64,
    sink: &mut dyn FnMut(&[u8]) -> bool,
    meta: &mut dyn FnMut(u64, bool),
) -> Result<Fetch, Failure> {
    let carry: Vec<(&str, String)> = if from > 0 {
        vec![("Range", format!("bytes={}-", from))]
    } else {
        Vec::new()
    };
    let r = request("GET", url, &[], &carry, None, Some(sink), Some(meta))?;
    Ok(Fetch {
        final_url: r.final_url,
        size: r.content_length.unwrap_or(r.whole_total),
        total: r.whole_total,
        resumed: r.resumed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_location_recovers_unencoded_utf8_from_acp_header() {
        use windows::Win32::Globalization::{MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar};

        // What the CDN actually sends in `Location`: raw UTF-8 for "联想".
        let raw_utf8 = b"\xe8\x81\x94\xe6\x83\xb3";
        // WinHTTP decodes headers with CP_ACP, producing "鑱旀兂" on zh-CN.
        let wide_len = unsafe {
            MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), raw_utf8, None)
        };
        let mut wide = vec![0u16; wide_len as usize];
        let n = unsafe {
            MultiByteToWideChar(
                CP_ACP,
                MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0),
                raw_utf8,
                Some(&mut wide),
            )
        };
        assert_eq!(n as usize, wide.len());
        let mangled = String::from_utf16_lossy(&wide);
        assert_ne!(mangled, "联想");

        let loc = format!("http://cdn.example.com/ima-2.7.1_{mangled}5550.exe");
        assert_eq!(
            resolve_location("https://pc-store.lenovomm.cn/dlservice/download", &loc),
            "http://cdn.example.com/ima-2.7.1_%E8%81%94%E6%83%B35550.exe"
        );
        // Already-encoded and plain ASCII locations stay untouched.
        assert_eq!(
            resolve_location(
                "https://pc-store.lenovomm.cn/dlservice/download",
                "http://cdn.example.com/ima-2.7.1_%E8%81%94%E6%83%B35550.exe"
            ),
            "http://cdn.example.com/ima-2.7.1_%E8%81%94%E6%83%B35550.exe"
        );
    }

    #[test]
    fn resolves_redirect_locations() {
        let base = "https://pc-store.lenovomm.cn/dlservice/download?softid=L1";
        assert_eq!(
            resolve_location(base, "http://cdn.example.com/a/b.exe"),
            "http://cdn.example.com/a/b.exe"
        );
        assert_eq!(
            resolve_location(base, "//cdn.example.com/a.exe"),
            "https://cdn.example.com/a.exe"
        );
        assert_eq!(
            resolve_location(base, "/pkg/a.exe"),
            "https://pc-store.lenovomm.cn/pkg/a.exe"
        );
        assert_eq!(
            resolve_location(base, "a.exe"),
            "https://pc-store.lenovomm.cn/dlservice/a.exe"
        );
    }

    #[test]
    fn http_errors_read_like_advice_not_cdn_json() {
        // A dead Tencent CDN answers with a JSON blob; the row must not show it.
        let body = br#"{"errorcode":-46628,"errormsg":"file not found"}"#;
        let msg = friendly_http_error(404, body);
        assert_eq!(msg, "下载地址已失效，请重新获取");
        assert!(
            !msg.contains("HTTP"),
            "status codes belong in the log, not the row: {}",
            msg
        );
        assert!(
            !msg.contains("errorcode"),
            "raw JSON must not leak: {}",
            msg
        );

        // Plain-text bodies are short and useful enough to keep.
        assert_eq!(
            friendly_http_error(500, b"upstream timeout"),
            "下载服务器暂时不可用，请稍后重试：upstream timeout"
        );
        // HTML error pages are noise.
        assert_eq!(
            friendly_http_error(403, b"<html><body>denied</body></html>"),
            "下载被拒绝，该地址可能需要登录或限制地区"
        );
        assert_eq!(friendly_http_error(410, b""), "下载地址已失效，请重新获取");
    }

    #[test]
    fn http_failures_are_classified_by_status_not_wording() {
        // Gone / refused objects deserve another source, not three retries.
        assert_eq!(http_failure(404, b"").kind, FailureKind::LinkDead);
        assert_eq!(http_failure(410, b"").kind, FailureKind::LinkDead);
        assert_eq!(http_failure(403, b"").kind, FailureKind::LinkDead);
        assert!(!http_failure(404, b"").retry_same_url());
        // Busy server: retry the same address first.
        assert_eq!(http_failure(500, b"").kind, FailureKind::Transient);
        assert_eq!(http_failure(429, b"").kind, FailureKind::Transient);
        assert!(http_failure(503, b"").retry_same_url());
        // Proxy authentication is a local Windows setting, not a dead link.
        assert_eq!(http_failure(407, b"").kind, FailureKind::Local);
    }

    #[test]
    fn parses_content_range_for_resume() {
        assert_eq!(
            parse_content_range("bytes 1048576-2097151/4194304"),
            Some((1048576, 4194304))
        );
        assert_eq!(parse_content_range("bytes 0-99/100"), Some((0, 100)));
        // An unknown total (`*`) cannot give the progress bar a denominator.
        assert_eq!(parse_content_range("bytes 0-99/*"), None);
        assert_eq!(parse_content_range("garbage"), None);
        assert_eq!(parse_content_range("bytes /100"), None);
    }

    #[test]
    fn normalizes_pac_proxy_tokens() {
        // Chrome-style PAC output -> the bare list WinHTTP accepts.
        assert_eq!(
            normalize_pac_proxy("PROXY proxy.corp:8080"),
            Some("proxy.corp:8080".into())
        );
        assert_eq!(
            normalize_pac_proxy(" PROXY a.corp:80 ; PROXY b.corp:80 "),
            Some("a.corp:80;b.corp:80".into())
        );
        assert_eq!(
            normalize_pac_proxy("HTTPS secure.corp:443"),
            Some("secure.corp:443".into())
        );
        // A bare host:port (some scripts omit the scheme keyword).
        assert_eq!(
            normalize_pac_proxy("proxy.corp:3128"),
            Some("proxy.corp:3128".into())
        );
        // `DIRECT` is only a fallback: a proxy listed before it still wins.
        assert_eq!(
            normalize_pac_proxy("PROXY proxy.corp:8080; DIRECT"),
            Some("proxy.corp:8080".into())
        );
        // "DIRECT" alone and schemes WinHTTP cannot speak mean "no proxy".
        assert_eq!(normalize_pac_proxy("DIRECT"), None);
        assert_eq!(normalize_pac_proxy("SOCKS socks.corp:1080"), None);
        assert_eq!(
            normalize_pac_proxy("DIRECT; PROXY proxy.corp:3128"),
            Some("proxy.corp:3128".into())
        );
        assert_eq!(normalize_pac_proxy(""), None);
    }

    #[test]
    fn proxy_failures_are_worth_a_direct_retry() {
        assert!(proxy_rejected(407));
        assert!(proxy_rejected(502));
        assert!(proxy_rejected(504));
        // A dead CDN object is not a proxy problem.
        assert!(!proxy_rejected(404));
        assert!(!proxy_rejected(200));
    }

    #[test]
    fn splits_urls_with_query_and_ipv6() {
        let u = split_url("https://host.cn:8443/dlservice/download?softid=L1#frag").unwrap();
        assert_eq!(u.host, "host.cn");
        assert_eq!(u.port, 8443);
        assert_eq!(u.path, "/dlservice/download?softid=L1");
        assert!(u.secure);
        let v = split_url("http://[::1]:8080/x y.exe").unwrap();
        assert_eq!(v.host, "::1");
        assert_eq!(v.port, 8080);
        assert_eq!(v.path, "/x%20y.exe");
        assert!(split_url("ftp://host/x").is_err());
    }

    /// Live checks against the real store. Run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "requires live network"]
    fn live_download_endpoint_redirects_to_cdn() {
        let url = format!("{}/dlservice/download?softid=L120416", BASE);
        let mut sink: Sink<'_> = None;
        let mut meta: MetaSink<'_> = None;
        let r = one("GET", &url, &[], &[], None, &mut sink, &mut meta).expect("request failed");
        assert_eq!(r.status, 302, "expected redirect, got {}", r.status);
        let loc = r.location.expect("missing Location header");
        assert!(loc.starts_with("http://"), "unexpected Location: {}", loc);
        assert!(loc.contains(".exe"), "unexpected Location: {}", loc);
    }

    #[test]
    #[ignore = "requires live network"]
    fn live_tencent_stream_delivers_bytes() {
        let url =
            "https://webcdn.m.qq.com/spcmgr/download/28160-110820-XYLinkClient-3.3.30.9093.exe";
        let mut got = 0usize;
        let mut total = 0u64;
        let r = fetch_binary_stream_resume(
            url,
            0,
            &mut |chunk: &[u8]| -> bool {
                got += chunk.len();
                got < 512 * 1024 // stop after half a megabyte
            },
            &mut |n: u64, _partial: bool| total = n,
        );
        println!(
            "stream result={:?} bytes={} total={}",
            r.is_ok(),
            got,
            total
        );
        assert!(got > 100_000, "no bytes arrived");
    }

    #[test]
    #[ignore = "requires live network"]
    fn live_print_lenovo_classes() {
        let token = register().expect("register");
        let groups = classes(&token).expect("classes");
        for g in &groups {
            for c in &g.list {
                println!("CLASS code={} id={} name={}", g.code, c.id, c.name);
            }
        }
    }

    #[test]
    #[ignore = "requires live network"]
    fn live_download_follows_redirect_and_returns_pe() {
        let url = format!("{}/dlservice/download?softid=L120416", BASE);
        let mut head = Vec::new();
        let result = request(
            "GET",
            &url,
            &[],
            &[],
            None,
            Some(&mut |chunk: &[u8]| -> bool {
                if head.is_empty() {
                    head.extend_from_slice(&chunk[..chunk.len().min(2)]);
                }
                false // abort after the first chunk; we only need the signature
            }),
            None,
        );
        assert!(result.is_err(), "sink abort should surface as an error");
        assert_eq!(&head, b"MZ", "first bytes are not a PE executable");
    }

    #[test]
    fn only_explicit_not_found_kills_a_link() {
        assert!(alive_from_statuses(Some(200), None));
        assert!(alive_from_statuses(Some(206), None));
        assert!(!alive_from_statuses(Some(404), None));
        assert!(!alive_from_statuses(Some(410), None));
        // HEAD rejected but GET works — the common CDN case.
        assert!(alive_from_statuses(Some(403), Some(200)));
        assert!(alive_from_statuses(Some(405), Some(206)));
        // A 5xx is a temporary outage, not a deleted object.
        assert!(alive_from_statuses(Some(429), Some(500)));
        assert!(alive_from_statuses(Some(500), Some(503)));
        // Transport failure on HEAD must not hide a reachable file.
        assert!(alive_from_statuses(None, Some(200)));
        assert!(!alive_from_statuses(None, Some(404)));
        // Both probes inconclusive: keep the row, let download report it.
        assert!(alive_from_statuses(Some(405), None));
        assert!(alive_from_statuses(None, None));
    }

    #[test]
    #[ignore = "requires live network"]
    fn live_ranged_probe_aborts_cleanly_on_a_real_cdn() {
        // The sink aborts on the first chunk; that must still be reported as
        // a live object rather than a transport error.
        let status = probe_status(
            "GET",
            "https://download.videolan.org/videolan/vlc/3.0.23/win64/vlc-3.0.23-win64.exe",
            true,
        );
        assert!(
            matches!(status, Some(200..=299)),
            "probe returned {status:?}"
        );
    }

    #[test]
    fn control_plane_timeouts_are_shorter_than_download_timeouts() {
        let api = timeouts_for(false);
        let dl = timeouts_for(true);
        assert_eq!(api.len(), 4);
        assert!(api[1] <= 8_000, "connect must fail fast on a stalled route");
        assert!(api[3] <= 20_000, "receive must not hang first paint");
        assert!(
            dl[3] > api[3],
            "installer downloads need a long receive window"
        );
        assert!(dl.iter().zip(api).all(|(d, a)| *d >= a));
    }

    #[test]
    fn oversized_log_rotates_and_keeps_the_previous_generation() {
        let dir = std::env::temp_dir().join(format!(
            "allstore-log-{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("allstore.log");
        let p = path.to_string_lossy().to_string();
        std::fs::write(&path, b"aaaaaaaaaa").unwrap();
        rotate_if_needed(&p, 5);
        assert!(!path.exists(), "oversized log must move aside");
        let old = std::fs::read_to_string(format!("{}.1", p)).unwrap();
        assert_eq!(old, "aaaaaaaaaa");
        // A small active log is left alone.
        std::fs::write(&path, b"bb").unwrap();
        rotate_if_needed(&p, 5);
        assert!(path.exists());
        assert_eq!(
            std::fs::read_to_string(format!("{}.1", p)).unwrap(),
            "aaaaaaaaaa",
            "second rotation keeps only the latest previous generation once exceeded"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn content_range_must_be_well_formed_and_bounded() {
        assert_eq!(parse_content_range("bytes 0-9/10"), Some((0, 10)));
        for bad in [
            "bytes 5-2/10",
            "bytes 8-10/10",
            "bytes 0-9/8",
            "bytes */10",
            "items 0-9/10",
        ] {
            assert_eq!(parse_content_range(bad), None, "must reject {bad}");
        }
    }

    /// Sessions are shared per proxy route, and evicting one from the table
    /// must not close a handle that an in-flight request still holds.
    #[test]
    fn session_pool_reuses_routes_and_keeps_inflight_handles_open() {
        let a = session_for(&SessionProxy::Direct).expect("direct session opens");
        let b = session_for(&SessionProxy::Direct).expect("direct session opens");
        assert!(Arc::ptr_eq(&a, &b), "the same route must reuse one session");
        let direct = SessionProxy::Fixed {
            proxy: "127.0.0.1:40000".into(),
            bypass: None,
        };
        let c = session_for(&direct).expect("fixed session opens");
        assert!(
            !Arc::ptr_eq(&a, &c),
            "a different proxy route gets its own session"
        );
        drop(c);

        // A route nobody else holds, then enough new routes to push it out.
        let victim_route = SessionProxy::Fixed {
            proxy: "127.0.0.1:40001".into(),
            bypass: None,
        };
        let held = session_for(&victim_route).expect("victim session opens");
        let mut keep = Vec::new();
        for i in 0..SESSION_POOL_MAX {
            let route = SessionProxy::Fixed {
                proxy: format!("127.0.0.1:{}", 41_000 + i),
                bypass: None,
            };
            keep.push(session_for(&route).expect("new route opens"));
        }
        let in_pool = session_pool()
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.route == victim_route);
        assert!(
            !in_pool,
            "the oldest route is evicted once the table is full"
        );
        assert!(
            session_pool().lock().unwrap().len() <= SESSION_POOL_MAX,
            "the pool must stay bounded"
        );
        assert_eq!(
            Arc::strong_count(&held),
            1,
            "an evicted session lives on while its request still holds it"
        );
        assert!(
            !held.handle.is_null(),
            "eviction must not close an in-flight session handle"
        );
    }
}
