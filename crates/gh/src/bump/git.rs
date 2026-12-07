//! Authenticated Git pushes for release tags and conditional branch updates now live in
//! [`crate::forge::github::git`] (`docs/design.md` §13, hgl-ai#949) and are re-exported here.

#[allow(unused_imports)]
pub(crate) use crate::forge::github::git::{push_owner_tag, resolved_git_url, update_branch_if};
