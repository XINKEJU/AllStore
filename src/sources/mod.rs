//! Catalog sources: one trait, one registry.
//!
//! Adding a source means implementing [`Source`] in a submodule and adding it
//! to [`registry`]; `source.rs` stays a registry/merger rather than growing a
//! new branch for every feed.

pub mod custom;
pub mod github;
pub mod lenovo;
pub mod shelves;
pub mod tencent;

use crate::source::{CustomSource, FetchOutcome, Settings};

/// Everything a source needs to fetch its catalog.
pub struct FetchContext<'a> {
    pub token: &'a str,
}

pub trait Source: Send + Sync {
    fn id(&self) -> &str;
    fn fetch(&self, ctx: &FetchContext<'_>) -> Result<FetchOutcome, String>;
    /// Two-phase shelf source (Store / Chocolatey / Scoop): rows come from a
    /// local cache that warms itself in the background, so an empty result on
    /// a cold cache is expected and must not be reported as a source failure.
    /// Capabilities are declared here so no merger branch needs to compare
    /// source ids.
    fn is_shelf(&self) -> bool {
        false
    }
}

pub struct LenovoSource;
impl Source for LenovoSource {
    fn id(&self) -> &str {
        crate::source::LENOVO
    }
    fn fetch(&self, ctx: &FetchContext<'_>) -> Result<FetchOutcome, String> {
        lenovo::fetch(ctx.token).map(|v| FetchOutcome::Fresh(v, None, None))
    }
}

pub struct TencentSource;
impl Source for TencentSource {
    fn id(&self) -> &str {
        crate::source::TENCENT
    }
    fn fetch(&self, _ctx: &FetchContext<'_>) -> Result<FetchOutcome, String> {
        tencent::fetch_cond()
    }
}

pub struct GithubSource;
impl Source for GithubSource {
    fn id(&self) -> &str {
        github::GITHUB
    }
    fn fetch(&self, _ctx: &FetchContext<'_>) -> Result<FetchOutcome, String> {
        github::fetch().map(|v| FetchOutcome::Fresh(v, None, None))
    }
}

pub struct CustomFeedSource {
    pub spec: CustomSource,
}
impl Source for CustomFeedSource {
    fn id(&self) -> &str {
        &self.spec.name
    }
    fn fetch(&self, _ctx: &FetchContext<'_>) -> Result<FetchOutcome, String> {
        custom::fetch_cond(&self.spec)
    }
}

/// Ordered registry of built-in and user-defined sources.
pub fn registry(settings: &Settings) -> Vec<Box<dyn Source>> {
    let mut out: Vec<Box<dyn Source>> = vec![
        Box::new(LenovoSource),
        Box::new(TencentSource),
        Box::new(GithubSource),
        Box::new(shelves::StoreSource),
        Box::new(shelves::ChocoSource),
        Box::new(shelves::ScoopSource),
    ];
    for c in &settings.custom {
        out.push(Box::new(CustomFeedSource { spec: c.clone() }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::App;

    #[test]
    fn every_builtin_source_is_registered_once_with_a_unique_id() {
        let s = Settings::default();
        let r = registry(&s);
        assert_eq!(r.len(), 6);
        let mut ids: Vec<&str> = r.iter().map(|x| x.id()).collect();
        let total = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), total);
    }

    #[test]
    fn only_the_three_shelves_declare_the_shelf_capability() {
        let r = registry(&Settings::default());
        let shelves: Vec<&str> = r.iter().filter(|s| s.is_shelf()).map(|s| s.id()).collect();
        assert_eq!(
            shelves,
            vec![
                crate::source::STORE,
                crate::source::CHOCO,
                crate::source::SCOOP
            ]
        );
        for s in &r {
            if !shelves.contains(&s.id()) {
                assert!(!s.is_shelf(), "{} must not claim shelf capability", s.id());
            }
        }
    }

    #[test]
    fn custom_sources_are_appended_to_the_registry() {
        let mut s = Settings::default();
        s.custom.push(CustomSource {
            name: "我的源".into(),
            url: "https://example.com/apps.json".into(),
        });
        let r = registry(&s);
        assert_eq!(r.len(), 7);
        assert_eq!(r[6].id(), "我的源");
    }

    #[test]
    fn app_rows_carry_their_source_name() {
        let a = App {
            id: "L1".into(),
            name: "示例".into(),
            source: Some(crate::source::LENOVO.into()),
            ..Default::default()
        };
        assert_eq!(a.origin(), "联想");
    }
}
