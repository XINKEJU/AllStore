//! Authenticode: what does Windows think of this file's signature, and who
//! signed it?
//!
//! Used for exactly one decision: a package whose published digest has gone
//! stale. Chocolatey scripts that point at a vendor's "latest" endpoint are
//! pinned to the bytes of one particular build, and the vendor republishes
//! that address every few weeks — so the digest can never match again, and
//! refusing the file forever is not "safe", it is just broken.
//!
//! A signature that chains to a trusted root and names the publisher the feed
//! already claims is a stronger statement than a digest a package author
//! copied months ago. Anything short of that keeps the old behaviour: reject.
//!
//! The check runs offline (`WTD_CACHE_ONLY_URL_RETRIEVAL`): the chain is still
//! verified all the way to a trusted root and the digest inside the signature
//! is still compared with the file, without letting a stalled CRL/OCSP fetch
//! freeze a finished download. Revocation is checked for the whole chain, but
//! only from locally cached lists: if revocation status cannot be confirmed
//! the signature is rejected (fail closed), which for a fallback that only
//! runs after a digest drift is the safe default.

use std::path::Path;

use windows::Win32::Foundation::HWND;
use windows::Win32::Security::Cryptography::{CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOKE_WHOLECHAIN, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvCertFromChain,
    WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows::core::PCWSTR;

/// Corporate suffixes carry no identity ("Google LLC" and "Google LLC." are the
/// same company); dropping them is what lets a feed's author string line up
/// with the subject Windows reports for the certificate.
const SUFFIXES: [&str; 13] = [
    "inc",
    "llc",
    "ltd",
    "corp",
    "corporation",
    "gmbh",
    "co",
    "company",
    "limited",
    "pte",
    "plc",
    "sa",
    "ag",
];

/// Filler words (legal/corporate suffixes and generic industry or location
/// terms) that appear in half the world's certificate subjects. An overlap on
/// one of these alone proves nothing, so it never counts as a match.
const GENERIC: [&str; 30] = [
    "software",
    "technologies",
    "technology",
    "systems",
    "system",
    "studio",
    "studios",
    "media",
    "labs",
    "group",
    "team",
    "international",
    "digital",
    "apps",
    "tools",
    "project",
    "network",
    "solutions",
    "global",
    "services",
    "cloud",
    "mobile",
    "online",
    "tech",
    "china",
    "beijing",
    "shenzhen",
    "shanghai",
    "guangzhou",
    "hangzhou",
];

/// Who signed the file, if Windows trusts the signature.
///
/// `Err` carries a sentence meant for the user — it is shown verbatim when a
/// drifted package is refused.
pub fn signer(path: &Path) -> Result<String, String> {
    let file = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(file.as_ptr()),
        hFile: windows::Win32::Foundation::HANDLE::default(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_WHOLECHAIN,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe {
        WinVerifyTrust(
            HWND::default(),
            &mut action,
            &mut data as *mut WINTRUST_DATA as *mut core::ffi::c_void,
        )
    };
    let subject = if status == 0 {
        subject_of(&data)
    } else {
        Err(explain(status))
    };
    // The provider keeps a state block alive until it is explicitly closed,
    // whether the verdict was yes or no.
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe {
        let _ = WinVerifyTrust(
            HWND::default(),
            &mut action,
            &mut data as *mut WINTRUST_DATA as *mut core::ffi::c_void,
        );
    }
    subject
}

/// Read the signer's subject out of the state block the provider just filled.
/// Only valid between VERIFY and CLOSE.
fn subject_of(data: &WINTRUST_DATA) -> Result<String, String> {
    unsafe {
        let prov = WTHelperProvDataFromStateData(data.hWVTStateData);
        if prov.is_null() {
            return Err("签名有效，但读取签名者失败".into());
        }
        let sgnr = WTHelperGetProvSignerFromChain(prov, 0, false, 0);
        if sgnr.is_null() {
            return Err("签名有效，但读取签名者失败".into());
        }
        let cert = WTHelperGetProvCertFromChain(sgnr, 0);
        if cert.is_null() || (*cert).pCert.is_null() {
            return Err("签名有效，但读取签名者失败".into());
        }
        let ctx = (*cert).pCert;
        let want = CertGetNameStringW(ctx, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, None);
        if want <= 1 {
            return Err("签名有效，但证书没有可读的名称".into());
        }
        let mut buf = vec![0u16; want as usize];
        let got = CertGetNameStringW(ctx, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, Some(&mut buf));
        if got <= 1 {
            return Err("签名有效，但证书没有可读的名称".into());
        }
        Ok(String::from_utf16_lossy(&buf[..got as usize - 1]))
    }
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// WinVerifyTrust returns an HRESULT-shaped code; these are the ones a
/// software download actually hits.
fn explain(status: i32) -> String {
    let code = status as u32;
    let what = match code {
        0x800B_0100 => "文件没有数字签名",
        0x800B_0110 => "签名无效（证书已被替换或篡改）",
        0x800B_0109 => "签名证书的根不受信任",
        0x800B_0101 => "签名证书已过期",
        0x800B_010C | 0x8009_2012 => "无法确认签名证书的吊销状态",
        0x800B_0111 => "签名证书被明确设为不受信任",
        0x8009_6010 => "签名与文件内容不符（文件已被修改）",
        _ => "签名无法通过 Windows 的校验",
    };
    format!("{what}（0x{code:08X}）")
}

/// Does the name on the certificate belong to the publisher the feed named?
///
/// Deliberately conservative: an overlap on a generic word ("Software",
/// "Systems") does not count, so "Some Software Inc" never vouches for
/// "Other Software Ltd".
pub fn names_overlap(signer: &str, publisher: &str) -> bool {
    let a = tokens(signer);
    let b = tokens(publisher);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    // Match a whole company-name phrase, not arbitrary substrings inside one
    // token ("cloud" must not vouch for "Cloudflare"). The shorter phrase has
    // to occur in order, so extra words on the certificate are harmless.
    let (needle, haystack) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 1 && !SUFFIXES.contains(w) && !GENERIC.contains(w))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_certificate_subject_may_spell_the_suffix_out() {
        assert!(names_overlap("Google LLC", "Google LLC."));
        assert!(names_overlap("Mozilla Corporation", "Mozilla"));
        assert!(names_overlap(
            "Shenzhen Tencent Computer Systems Company Limited",
            "Tencent"
        ));
    }

    #[test]
    fn generic_words_alone_never_vouch_for_another_publisher() {
        assert!(!names_overlap("Acme Software Inc", "Other Software Ltd"));
        assert!(!names_overlap("Some Media Group", "Big Media Group"));
        // Location and industry filler must not turn two unrelated companies
        // into a match ("Shenzhen X Technology" vs "Shenzhen Y Technology").
        assert!(!names_overlap(
            "Shenzhen Cloud Technology Ltd",
            "Shenzhen Cloud Tech"
        ));
        assert!(!names_overlap(
            "Shenzhen Alpha Technology Ltd",
            "Shenzhen Beta Technology Ltd"
        ));
        assert!(names_overlap(
            "Shenzhen Tencent Computer Systems Company Limited",
            "Tencent Cloud"
        ));
    }

    #[test]
    fn an_unrelated_signer_is_refused() {
        assert!(!names_overlap("Igor Pavlov", "7zip"));
        assert!(!names_overlap("Cloudflare Inc.", "cloud"));
        assert!(!names_overlap("Contoso Limited", "Other Software"));
        assert!(!names_overlap("", "Google LLC."));
        assert!(!names_overlap("Google LLC", "  "));
    }
}
