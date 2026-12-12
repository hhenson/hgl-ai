//! Check the tap formula file mode.
//! The read-only version-only verification lives in [`crate::forge::version_only`]
//! (`docs/design.md` §13, hgl-ai#949) and is re-exported here.

use crate::forge::version_only::tree;
#[cfg(test)]
pub(crate) use crate::forge::version_only::version_only;
#[allow(unused_imports)]
pub(crate) use crate::forge::version_only::{
    Node, VersionReader, version_only_at, version_only_with,
};
use crate::{Result, exec::Gh, invalid};

pub(super) async fn regular_formula<G: Gh>(gh: &G, api: &str, at: &str, path: &str) -> Result<()> {
    if !tree(gh, api, at)
        .await?
        .get(path)
        .is_some_and(|node| node.kind == "blob" && node.mode == "100644")
    {
        return Err(invalid("tap formula must be a regular non-executable file"));
    }
    Ok(())
}
