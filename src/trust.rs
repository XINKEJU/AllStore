//! Trust level shown on cards, detail pages and download rows.
//!
//! Matching a published digest proves the bytes match the manifest, not that
//! the publisher is trustworthy. Authenticode verification proves the signer;
//! a bare link proves neither. The UI must keep those three cases visibly
//! distinct instead of calling everything "已校验".

use serde::{Deserialize, Serialize};

use crate::model::App;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trust {
    /// Windows verified an Authenticode signature for the claimed publisher
    /// (or the package is a Microsoft Store MSIX, signed end to end).
    Signed,
    /// A published SHA-256 was compared with the file on disk and matched.
    Hash,
    /// Only a download address is known; no digest or signature was checked.
    Link,
}

impl Trust {
    /// Full label for the detail hero badge.
    pub fn label(self) -> &'static str {
        match self {
            Trust::Signed => "数字签名已验证",
            Trust::Hash => "SHA-256 已校验",
            Trust::Link => "仅直链 · 未校验",
        }
    }

    /// Compact label for dense rows.
    pub fn short(self) -> &'static str {
        match self {
            Trust::Signed => "签名已验证",
            Trust::Hash => "哈希已校验",
            Trust::Link => "未校验",
        }
    }
}

/// Trust level advertised by a catalog row before anything is downloaded.
pub fn of_app(app: &App) -> Trust {
    if app.is_store_row() {
        // Store rows are Microsoft-signed MSIX packages; the signer is the
        // platform itself, so there is nothing weaker to claim.
        Trust::Signed
    } else if app.hash.as_deref().is_some_and(|h| h.trim().len() >= 32) {
        Trust::Hash
    } else {
        Trust::Link
    }
}

/// Outcome of an actual post-download check.
///
/// `expected_hash` present + `signer_accepted` true means the digest drifted
/// and Windows vouched for the signer instead; without a signer only the
/// digest was compared.
pub fn of_delivery(expected_hash: Option<&str>, signer_accepted: bool) -> Trust {
    match (expected_hash.is_some(), signer_accepted) {
        (_, true) => Trust::Signed,
        (true, false) => Trust::Hash,
        (false, false) => Trust::Link,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(dl: &str, hash: Option<&str>) -> App {
        App {
            name: "示例".into(),
            dl_a: Some(dl.into()),
            hash: hash.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn catalog_rows_map_to_three_distinct_levels() {
        assert_eq!(of_app(&app("store:9WZDNCRFJ3TJ", None)), Trust::Signed);
        assert_eq!(
            of_app(&app(
                "https://example.com/a.exe",
                Some("a".repeat(64).as_str())
            )),
            Trust::Hash
        );
        assert_eq!(of_app(&app("https://example.com/a.exe", None)), Trust::Link);
    }

    #[test]
    fn short_hashes_do_not_count_as_verified() {
        assert_eq!(
            of_app(&app("https://example.com/a.exe", Some("abc"))),
            Trust::Link
        );
    }

    #[test]
    fn delivery_prefers_signature_over_digest() {
        assert_eq!(of_delivery(Some("h"), true), Trust::Signed);
        assert_eq!(of_delivery(Some("h"), false), Trust::Hash);
        assert_eq!(of_delivery(None, false), Trust::Link);
        assert_eq!(of_delivery(None, true), Trust::Signed);
    }

    #[test]
    fn round_trips_through_json_for_task_snapshots() {
        let json = serde_json::to_string(&Trust::Hash).unwrap();
        assert_eq!(serde_json::from_str::<Trust>(&json).unwrap(), Trust::Hash);
    }
}
