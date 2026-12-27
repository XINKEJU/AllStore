//! Two-phase shelf sources (Microsoft Store, Chocolatey, Scoop).
//!
//! These read the verified local shelf cache immediately; their background
//! refresh lands later through `app::merge_shelf`, so they never block a cold
//! start on a package-manager network call.

use crate::source::FetchOutcome;
use crate::sources::{FetchContext, Source};

macro_rules! shelf_source {
    ($name:ident, $id:expr, $cached:path) => {
        pub struct $name;
        impl Source for $name {
            fn id(&self) -> &str {
                $id
            }
            fn is_shelf(&self) -> bool {
                true
            }
            fn fetch(&self, _ctx: &FetchContext<'_>) -> Result<FetchOutcome, String> {
                Ok(FetchOutcome::Fresh($cached(), None, None))
            }
        }
    };
}

shelf_source!(StoreSource, crate::source::STORE, crate::store::cached);
shelf_source!(ChocoSource, crate::source::CHOCO, crate::choco::cached);
shelf_source!(ScoopSource, crate::source::SCOOP, crate::scoop::cached);
