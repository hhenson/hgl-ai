//! The checked-in release.toml format, owned by [`crate::forge::version_only`]
//! (`docs/design.md` §13, hgl-ai#949) and re-exported here.

#[allow(unused_imports)]
pub use crate::forge::version_only::{
    Bottle, Checksums, Release, Scheme, Source, TapFlow, Target, Trigger, TriggerKind,
    VersionConfig, check_repo, component,
};
