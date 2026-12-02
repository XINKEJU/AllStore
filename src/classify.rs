//! Category vocabulary shared by the package-feed sources.
//!
//! Every row has to land on one of the sidebar's pages, and the label has to be
//! spelled exactly like the sidebar spells it — a mismatch silently empties a
//! category page. The keyword list is the same one the offline Scoop converter
//! uses, so a product lands on the same page whichever feed names it.

const RULES: &[(&str, &[&str])] = &[
    (
        "编程软件",
        &[
            "development",
            "developer",
            "compiler",
            "programming",
            "git",
            "python",
            "nodejs",
            "sdk",
            "ide",
            "build",
            "java",
            "runtime",
            "dotnet",
            "powershell",
            "terminal",
            "docker",
        ],
    ),
    (
        "安全防护",
        &[
            "security",
            "antivirus",
            "privacy",
            "password",
            "firewall",
            "vpn",
            "malware",
            "encryption",
        ],
    ),
    (
        "解压刻录",
        &[
            "compression",
            "archive",
            "zip",
            "7zip",
            "rar",
            "burn",
            "iso",
        ],
    ),
    (
        "图片图形",
        &[
            "image",
            "graphics",
            "photo",
            "design",
            "drawing",
            "screenshot",
            "icon",
            "paint",
        ],
    ),
    (
        "剪辑工具",
        &["video", "media", "encoder", "ffmpeg", "streaming", "codec"],
    ),
    ("音乐软件", &["music", "audio", "podcast", "sound"]),
    ("浏览器", &["browser", "web", "chrome", "firefox", "edge"]),
    (
        "下载工具",
        &["download", "torrent", "ftp", "netdisk", "wget", "curl"],
    ),
    ("游戏", &["game", "gaming", "emulator", "steam"]),
    (
        "办公教育",
        &[
            "office",
            "education",
            "pdf",
            "note",
            "productivity",
            "language",
            "reader",
            "acrobat",
            "libreoffice",
        ],
    ),
    (
        "系统工具",
        &[
            "system",
            "utility",
            "admin",
            "shell",
            "driver",
            "monitor",
            "cleaner",
            "backup",
            "uninstall",
            "update",
            "file",
            "disk",
            "registry",
        ],
    ),
];

/// Where a row goes when no keyword matches. Most feeds carry utilities.
pub(crate) const DEFAULT: &str = "系统工具";

/// First rule whose keywords appear in `text`, in the sidebar's vocabulary.
pub(crate) fn category(text: &str) -> &'static str {
    let hay = text.to_ascii_lowercase();
    for (label, words) in RULES {
        if words.iter().any(|w| hay.contains(w)) {
            return label;
        }
    }
    DEFAULT
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app resolves a category to a sidebar row by matching these strings
    /// against `aliases` with `==`; a label that is not listed there lands in
    /// 其他应用 and its page quietly loses every row from the feed.
    #[test]
    fn labels_are_spelled_like_the_sidebar() {
        let known: Vec<&str> = crate::app::CATEGORIES
            .iter()
            .flat_map(|c| c.aliases.iter().copied())
            .collect();
        for (label, _) in RULES {
            assert!(known.contains(label), "{label} is not a sidebar category");
        }
        assert!(known.contains(&DEFAULT));
    }

    #[test]
    fn keywords_win_in_rule_order() {
        assert_eq!(category("git version control"), "编程软件");
        assert_eq!(category("A fast web browser"), "浏览器");
        assert_eq!(category("unknown widget"), DEFAULT);
    }
}
