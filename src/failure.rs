//! Typed failure classification for downloads and package verification.
//!
//! Errors still carry a Chinese sentence for the user, but decisions — retry
//! the same address, fail over to another source, keep or discard the `.part`
//! file, poison a broken mirror pair — read [`Failure::kind`] instead of
//! searching that sentence for keywords. A wording change can no longer change
//! download behaviour.

use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FailureKind {
    /// The user paused or cancelled the transfer; nothing is broken.
    Cancelled,
    /// Network hiccup or temporary server error: retry the same address.
    Transient,
    /// The link is gone or refuses this client: try another source once.
    LinkDead,
    /// Local disk, permission or proxy configuration problem.
    Local,
    /// The bytes fail digest or signature checks: deterministic, never retry.
    Integrity,
    /// The server answered 2xx but the body is not a usable package or range.
    InvalidPackage,
}

#[derive(Clone, Debug)]
pub(crate) struct Failure {
    pub kind: FailureKind,
    pub message: String,
}

impl Failure {
    pub(crate) fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub(crate) fn cancelled(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Cancelled, message)
    }

    pub(crate) fn transient(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Transient, message)
    }

    pub(crate) fn link_dead(message: impl Into<String>) -> Self {
        Self::new(FailureKind::LinkDead, message)
    }

    pub(crate) fn local(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Local, message)
    }

    pub(crate) fn integrity(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Integrity, message)
    }

    pub(crate) fn invalid_package(message: impl Into<String>) -> Self {
        Self::new(FailureKind::InvalidPackage, message)
    }

    /// Retrying the same URL may succeed.
    pub(crate) fn retry_same_url(&self) -> bool {
        self.kind == FailureKind::Transient
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<Failure> for String {
    fn from(value: Failure) -> Self {
        value.message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_decisions_come_from_the_kind_not_the_wording() {
        assert!(Failure::transient("anything").retry_same_url());
        assert!(!Failure::link_dead("超时").retry_same_url());
        for kind in [
            FailureKind::Cancelled,
            FailureKind::LinkDead,
            FailureKind::Local,
            FailureKind::Integrity,
            FailureKind::InvalidPackage,
        ] {
            let f = Failure::new(kind, "超时 下载失败 HTTP 404");
            assert!(!f.retry_same_url(), "{kind:?} must not retry");
        }
    }

    #[test]
    fn converts_to_the_display_string() {
        let f = Failure::integrity("SHA256 不一致");
        assert_eq!(f.to_string(), "SHA256 不一致");
        assert_eq!(String::from(f), "SHA256 不一致");
    }
}
