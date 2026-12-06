//! Release-back's forge port now lives in the forge group (§13 step 2, hgl-ai#948): the
//! traits, types, routing port and providers are `forge::release_back`,
//! `forge::github::release_back` and `forge::forgejo::release_back`. This module re-exports
//! them so release-back's flow and callers keep the same paths, and names no provider.

pub use crate::forge::forgejo::release_back::ForgejoProvider;
pub use crate::forge::github::release_back::GithubProvider;
pub use crate::forge::release_back::{
    BoxFuture, ConfiguredProviders, IssueRef, LocalGitProvider, MergeCommitHint, MergedPullRequest,
    PortRole, ProfileRoutingPort, ReleaseForgePort, providers_from_settings,
};
// These four serve release-back's tests (cfg(test) only in this crate; `basic_git_auth`
// also serves `forge/forgejo/land.rs`).
#[allow(unused_imports)]
pub(crate) use crate::forge::release_back::{
    basic_git_auth, extract_author_seats, extract_closed_issues, extract_pr_number, read_token_file,
};
