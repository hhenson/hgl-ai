//! Generate the exact version edits and check them again when classifying the PR.
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use serde::Deserialize;
use serde_json::{Value, json};
use toml_edit::{ImDocument, Item};

use super::config::{Scheme, Source, component};
use super::{Release, file_contents, get};
use crate::{Result, exec::Gh, invalid, release};

impl Source {
    pub(super) fn rewrite(&self, text: &str, old: &str, new: &str) -> Result<String> {
        let bad = || invalid("version source differs from the planned version or format");
        if self.read(text)? != old {
            return Err(bad());
        }
        if matches!(self, Self::File { .. }) {
            return Ok(text.replacen(old, new, 1));
        }
        let doc = ImDocument::parse(text).map_err(|_| bad())?;
        let mut ranges = Vec::new();
        let mut add = |item: &Item| -> Result<()> {
            let span = item.span().ok_or_else(bad)?;
            let literal = &text[span.clone()];
            // Edit just the digits inside the original quotes. Reject unusual escaped
            // strings instead of reserializing and changing unrelated formatting.
            if item.as_str() != Some(old)
                || !(literal
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    == Some(old)
                    || literal.strip_prefix('"').and_then(|s| s.strip_suffix('"')) == Some(old))
            {
                return Err(bad());
            }
            ranges.push(span.start + 1..span.end - 1);
            Ok(())
        };
        match self {
            Self::CargoLock { packages, .. } => {
                let entries = doc
                    .get("package")
                    .and_then(Item::as_array_of_tables)
                    .ok_or_else(bad)?;
                for entry in entries {
                    if !entry.contains_key("source")
                        && entry
                            .get("name")
                            .and_then(Item::as_str)
                            .is_some_and(|n| packages.iter().any(|p| p == n))
                    {
                        add(entry.get("version").ok_or_else(bad)?)?;
                    }
                }
                if ranges.len() != packages.len() {
                    return Err(bad());
                }
            }
            Self::File { .. } => unreachable!(),
            other => {
                let key = match other {
                    Self::TomlKey { key, .. } => key,
                    _ => "workspace.package.version",
                };
                let item = key
                    .split('.')
                    .try_fold(doc.as_item(), |item, key| item.get(key))
                    .ok_or_else(bad)?;
                add(item)?;
            }
        }
        let mut result = text.to_owned();
        for span in ranges.into_iter().rev() {
            result.replace_range(span, new);
        }
        Ok(result)
    }
}

/// One entry of a recursive tree listing: its mode, object ID and kind (`blob`, `tree`, `commit`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct Node {
    pub(crate) mode: String,
    pub(crate) sha: String,
    #[serde(rename = "type")]
    pub(crate) kind: String,
}

/// The two reads the version-only check needs, answered by a forge provider: the complete
/// recursive tree at a commit (path to node) and one file's text at a commit.
pub(crate) trait VersionReader: Sync {
    fn tree(&self, at: &str) -> impl Future<Output = Result<BTreeMap<String, Node>>> + Send;
    fn file(&self, at: &str, path: &str) -> impl Future<Output = Result<String>> + Send;
}

struct GhReader<'a, G> {
    gh: &'a G,
    api: &'a str,
}

impl<G: Gh> VersionReader for GhReader<'_, G> {
    async fn tree(&self, at: &str) -> Result<BTreeMap<String, Node>> {
        tree(self.gh, self.api, at).await
    }

    async fn file(&self, at: &str, path: &str) -> Result<String> {
        file_contents(self.gh, self.api, at, path).await
    }
}

async fn tree<G: Gh>(gh: &G, api: &str, at: &str) -> Result<BTreeMap<String, Node>> {
    #[derive(Deserialize)]
    struct Tree {
        truncated: bool,
        tree: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        path: String,
        #[serde(flatten)]
        node: Node,
    }
    let tree: Tree = get(gh, &format!("{api}/git/trees/{at}?recursive=1"), 12 << 20).await?;
    if tree.truncated {
        return Err(invalid("cannot verify an incomplete release tree"));
    }
    Ok(tree.tree.into_iter().map(|e| (e.path, e.node)).collect())
}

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

/// Only qualify an owner-created PR from the reserved branch with the exact generated
/// tree delta against current main. A mode change, extra blob, or changed decoration fails.
#[cfg(test)]
pub(crate) async fn version_only<G: Gh>(
    gh: &G,
    full: &str,
    repo: &str,
    base: &str,
    head: &str,
    branch: &str,
) -> Result<bool> {
    version_only_at(gh, &format!("repos/{full}"), repo, base, head, branch).await
}

/// Same as [`version_only`], targeting the resolved repository API prefix `api`.
pub(crate) async fn version_only_at<G: Gh>(
    gh: &G,
    api: &str,
    repo: &str,
    base: &str,
    head: &str,
    branch: &str,
) -> Result<bool> {
    version_only_with(&GhReader { gh, api }, repo, base, head, branch).await
}

/// Same as [`version_only_at`], reading trees and files through `reader`.
pub(crate) async fn version_only_with<R: VersionReader>(
    reader: &R,
    repo: &str,
    base: &str,
    head: &str,
    branch: &str,
) -> Result<bool> {
    let Some((name, next)) = branch
        .strip_prefix("release-bump/")
        .and_then(|b| b.split_once('/'))
    else {
        return Ok(false);
    };
    let Some((next, parent)) = next.split_once('/') else {
        return Ok(false);
    };
    if parent != base || !component(name) || !component(next) {
        return Ok(false);
    }
    let config = release::Config::parse(repo, &reader.file(base, "release.toml").await?)?;
    let release::Entry::Sources(release) = config.select(repo, Some(name))? else {
        return Ok(false);
    };
    let first = &release.version.sources[0];
    let current = first.read(&reader.file(base, first.path()).await?)?;
    if !increasing(release.version.scheme, &current, next) {
        return Ok(false);
    }
    let before = reader.tree(base).await?;
    let after = reader.tree(head).await?;
    if before.keys().ne(after.keys()) {
        return Ok(false);
    }
    let mut changed = BTreeSet::new();
    for (path, node) in &before {
        let other = &after[path];
        if node.kind != other.kind || node.mode != other.mode {
            return Ok(false);
        }
        if node.kind != "tree" && other.sha != node.sha {
            if node.kind != "blob" || !matches!(node.mode.as_str(), "100644" | "100755") {
                return Ok(false);
            }
            changed.insert(path.as_str());
        }
    }
    if changed != release.version.sources.iter().map(Source::path).collect() {
        return Ok(false);
    }
    for source in &release.version.sources {
        let old = reader.file(base, source.path()).await?;
        let new = reader.file(head, source.path()).await?;
        if source.rewrite(&old, &current, next)? != new {
            return Ok(false);
        }
    }
    Ok(true)
}

fn increasing(scheme: Scheme, old: &str, new: &str) -> bool {
    match scheme {
        Scheme::Calendar => super::version::calendar(old)
            .zip(super::version::calendar(new))
            .is_some_and(|(a, b)| a < b),
        Scheme::Semver => super::version::stable(old)
            .zip(super::version::stable(new))
            .is_some_and(|(a, b)| a < b),
    }
}
