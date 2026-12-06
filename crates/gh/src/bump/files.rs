//! Generate the exact version edits and check them again when classifying the PR.
//! The read-only version-only verification lives in [`crate::forge::version_only`]
//! (`docs/design.md` §13, hgl-ai#949) and is re-exported here.

use serde_json::{Value, json};

use super::Release;
#[cfg(test)]
pub(crate) use crate::forge::version_only::version_only;
#[allow(unused_imports)]
pub(crate) use crate::forge::version_only::{
    Node, VersionReader, version_only_at, version_only_with,
};
use crate::forge::version_only::{file_contents, tree};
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

pub(super) async fn edits<G: Gh>(
    gh: &G,
    api: &str,
    release: &Release,
    base: &str,
    old: &str,
    new: &str,
) -> Result<Vec<Value>> {
    let original = tree(gh, api, base).await?;
    let mut edits = Vec::new();
    for source in &release.version.sources {
        let path = source.path();
        let mode = original
            .get(path)
            .filter(|n| n.kind == "blob" && matches!(n.mode.as_str(), "100644" | "100755"))
            .ok_or_else(|| invalid("release version source must be a regular file"))?;
        let content = source.rewrite(&file_contents(gh, api, base, path).await?, old, new)?;
        edits.push(json!({"path":path, "type":"blob", "mode":mode.mode, "content":content}));
    }
    Ok(edits)
}
