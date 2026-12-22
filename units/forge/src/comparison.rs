//! Changed paths from immutable trees, including both sides of a rename.
use super::{ForgejoForge, MAX_JSON, MAX_LIST, Result, http, invalid, not_found, resp, sha_at};
use crate::fact::exact_commit;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const TREE_PAGE: usize = 1000;
const MAX_BOUNDARY: usize = 16;
/// The forge answered, and the answer cannot prove the whole comparison.
fn incomplete(msg: &str) -> crate::Error {
    crate::Error::IncompleteComparison(msg.into())
}

/// An HTTP 200 that is not the answer asked for, such as a proxy's error
/// page or a truncated body. It proves nothing, so the read can be retried.
fn corrupt(msg: &str) -> crate::Error {
    resp("comparison", msg)
}

fn parse_parents(commit: &Value) -> Result<Vec<String>> {
    let arr = commit
        .get("parents")
        .and_then(Value::as_array)
        .ok_or_else(|| incomplete("missing commit parents array"))?;
    arr.iter()
        .map(|p| {
            sha_at(p, "/sha")
                .map(str::to_owned)
                .ok_or_else(|| incomplete("malformed parent commit SHA"))
        })
        .collect()
}

/// Every path that differs between two file listings.
fn diff_trees(
    before: &BTreeMap<String, TreeEntry>,
    after: &BTreeMap<String, TreeEntry>,
) -> Vec<String> {
    let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let mut out = Vec::new();
    for path in paths {
        if before.get(path) != after.get(path) {
            out.push(path.clone());
        }
    }
    out
}

/// One entry of a tree listing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeEntry {
    path: String,
    mode: String,
    sha: String,
    kind: String,
}

impl ForgejoForge {
    /// Commits reachable from `from` and not from `not`: their count, or `None` when either
    /// commit is unknown.
    async fn count_commits(&self, api: &str, from: &str, not: &str) -> Result<Option<usize>> {
        let url = self.url(&format!(
            "{api}/commits?sha={from}&not={not}&limit=1&stat=false&verification=false&files=false"
        ));
        let Some(reply) = self
            .fetch(&url, http::JSON, MAX_JSON, "commit count")
            .await?
        else {
            return Ok(None);
        };
        let count = reply
            .header("x-total-count")
            .and_then(|t| t.trim().parse::<usize>().ok())
            .ok_or_else(|| corrupt("no X-Total-Count"))?;
        // The limit-one page must agree with the count: empty for zero, one commit
        // reachable from `from` otherwise.
        let page = match serde_json::from_str::<Value>(&reply.body) {
            Ok(Value::Array(page)) => page,
            _ => return Err(corrupt("page is not a JSON array")),
        };
        match (count, page.as_slice()) {
            (0, []) => {}
            (n, [c]) if n > 0 && sha_at(c, "/sha").is_some() => {}
            _ => return Err(incomplete("count and page disagree")),
        }
        Ok(Some(count))
    }

    /// Every commit reachable from `head` and not from `base`, as `sha -> parents`.
    async fn range(
        &self,
        api: &str,
        base: &str,
        head: &str,
    ) -> Result<BTreeMap<String, Vec<String>>> {
        let list = self
            .list(
                "comparison commits",
                &format!(
                    "{api}/commits?sha={head}&not={base}&stat=false&verification=false&files=false"
                ),
            )
            .await?;
        let mut out = BTreeMap::new();
        for c in &list {
            let sha = sha_at(c, "/sha")
                .ok_or_else(|| incomplete("invalid commit ID"))?
                .to_owned();
            let parents = parse_parents(c)?;
            if out.insert(sha, parents).is_some() {
                return Err(incomplete("a commit repeats"));
            }
        }
        Ok(out)
    }

    /// The unique best common ancestor of `base` and `head`, or an incomplete comparison.
    async fn merge_base(&self, api: &str, base: &str, head: &str) -> Result<String> {
        let range = self.range(api, base, head).await?;
        if range.is_empty() {
            return Ok(head.to_owned());
        }
        if !range.contains_key(head) {
            return Err(incomplete("the comparison does not reach its head"));
        }
        let boundary: BTreeSet<&String> = range
            .values()
            .flatten()
            .filter(|p| !range.contains_key(*p))
            .collect();
        if boundary.is_empty() {
            return Err(incomplete("no common ancestor"));
        }
        if boundary.len() > MAX_BOUNDARY {
            return Err(incomplete("too many merge base candidates"));
        }
        let mut best = Vec::new();
        for b in &boundary {
            let mut dominated = false;
            for c in &boundary {
                if b != c && self.count_commits(api, b, c).await? == Some(0) {
                    dominated = true;
                    break;
                }
            }
            if !dominated {
                best.push((*b).clone());
            }
        }
        match best.as_slice() {
            [one] => Ok(one.clone()),
            _ => Err(incomplete("no unique merge base")),
        }
    }

    /// A complete tree listing at `sha` (recursive or the root only). `Ok(None)` when absent.
    async fn tree(&self, api: &str, sha: &str, recursive: bool) -> Result<Option<Vec<TreeEntry>>> {
        let what = "tree";
        let mut entries = Vec::new();
        let mut paths = BTreeSet::new();
        let mut total: Option<usize> = None;
        let mut bytes = 0usize;
        for page in 1..=http::MAX_PAGES {
            let url = self.url(&format!(
                "{api}/git/trees/{sha}?per_page={TREE_PAGE}&page={page}{}",
                if recursive { "&recursive=true" } else { "" }
            ));
            let Some(reply) = self.fetch(&url, http::JSON, MAX_JSON, what).await? else {
                if page == 1 {
                    return Ok(None);
                }
                return Err(corrupt("a tree page is missing"));
            };
            bytes = bytes.saturating_add(reply.body.len());
            if bytes > MAX_LIST {
                return Err(crate::Error::ResponseTooLarge);
            }
            let v: Value =
                serde_json::from_str(&reply.body).map_err(|_| corrupt("invalid JSON"))?;
            let count = v
                .get("total_count")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .ok_or_else(|| corrupt("no total_count"))?;
            if total.replace(count).is_some_and(|prev| prev != count) {
                return Err(incomplete("tree total_count changed between pages"));
            }
            if v.get("page").and_then(Value::as_u64) != Some(page as u64) {
                return Err(corrupt("tree page number differs from the one asked"));
            }
            // Every page names the commit or tree asked for (r5 5877).
            if v.get("sha").and_then(Value::as_str) != Some(sha) {
                return Err(corrupt("tree page names a different object"));
            }
            let list = match v.get("tree") {
                Some(Value::Array(list)) => list.as_slice(),
                Some(Value::Null) if count == 0 => &[],
                _ => return Err(corrupt("missing tree array")),
            };
            if list.is_empty() && entries.len() < count {
                return Err(incomplete(
                    "empty tree page before the listing was complete",
                ));
            }
            for e in list {
                let field = |k: &str| {
                    e.get(k)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| incomplete("malformed tree entry"))
                };
                let entry = TreeEntry {
                    path: field("path")?,
                    mode: field("mode")?,
                    sha: field("sha")?,
                    kind: field("type")?,
                };
                if !exact_commit(&entry.sha)
                    || !matches!(
                        (entry.kind.as_str(), entry.mode.as_str()),
                        ("tree", "040000" | "40000")
                            | ("blob", "100644" | "100755" | "120000")
                            | ("commit", "160000")
                    )
                {
                    return Err(incomplete("malformed tree entry"));
                }
                // A path seen twice (a page repeated or shifted) is not a complete listing.
                if !paths.insert(entry.path.clone()) {
                    return Err(incomplete("a tree path repeats"));
                }
                entries.push(entry);
            }
            if entries.len() > count {
                return Err(incomplete("more tree entries than total_count"));
            }
            // Forgejo compares this page's size with the whole tree, so
            // even the last page of a multi-page listing can be truncated.
            if let Some(flag) = v.get("truncated")
                && (!flag.is_boolean() || (flag == true && list.len() == count))
            {
                return Err(incomplete("inconsistent tree truncation"));
            }
            if entries.len() == count {
                return Ok(Some(entries));
            }
        }
        Err(incomplete("tree listing has too many pages"))
    }

    /// Path to node of every non-tree entry under `sha`.
    async fn files_at(&self, api: &str, sha: &str) -> Result<BTreeMap<String, TreeEntry>> {
        let entries = self
            .tree(api, sha, true)
            .await?
            .ok_or_else(|| not_found("tree"))?;
        let mut out = BTreeMap::new();
        for e in entries {
            if e.kind == "tree" {
                continue;
            }
            if out.insert(e.path.clone(), e).is_some() {
                return Err(incomplete("a path repeats"));
            }
        }
        Ok(out)
    }

    /// The changed files between the merge base of `base` and `head`, and `head`.
    pub(crate) async fn compare_files(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<String>> {
        if !exact_commit(base) || !exact_commit(head) {
            return Err(invalid("invalid comparison commits"));
        }
        let api = self.repo_api(repo)?;
        let merge_base = self.merge_base(&api, base, head).await?;
        if merge_base == head {
            return Ok(Vec::new());
        }
        let before = self.files_at(&api, &merge_base).await?;
        let after = self.files_at(&api, head).await?;
        Ok(diff_trees(&before, &after))
    }
}
#[cfg(test)]
mod tests;
