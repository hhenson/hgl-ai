//! Changed paths from immutable trees, including both sides of a rename.
use super::{
    ForgejoForge, ListError, MAX_JSON, MAX_LIST, Result, http, invalid, not_found, resp, sha_at,
};
use crate::fact::exact_commit;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const TREE_PAGE: usize = 1000;
const DEFAULT_MAX_BOUNDARY: usize = 64;

/// `[forge.comparison]` of the host file. Read again before each Ready comparison:
/// a change needs no restart, and a value that is not valid leaves the last good
/// ones in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// Most merge base candidates in `base..head`.
    pub max_boundary: usize,
    /// Most pages per listing or commit replies on the first-parent walk.
    pub max_pages: usize,
    /// Most bytes read in one HTTP reply of a comparison.
    pub max_page_bytes: usize,
    /// Most bytes read across a listing or the first-parent walk.
    pub max_bytes: usize,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            max_boundary: DEFAULT_MAX_BOUNDARY,
            max_pages: http::MAX_PAGES,
            max_page_bytes: MAX_JSON,
            max_bytes: MAX_LIST,
        }
    }
}

impl Figures {
    pub(crate) fn valid(self) -> Result<Self> {
        if self.max_boundary == 0
            || self.max_pages == 0
            || self.max_page_bytes == 0
            || self.max_bytes == 0
        {
            return Err(invalid("a figure of [forge.comparison] is 0"));
        }
        Ok(self)
    }
}

impl std::fmt::Display for Figures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            max_boundary,
            max_pages,
            max_page_bytes,
            max_bytes,
        } = self;
        write!(
            f,
            "max_boundary {max_boundary}, max_pages {max_pages}, \
             max_page_bytes {max_page_bytes}, max_bytes {max_bytes}"
        )
    }
}

/// The forge answered, and the answer cannot prove the whole comparison.
fn incomplete(msg: impl Into<String>) -> crate::Error {
    crate::Error::IncompleteComparison(msg.into())
}

fn first_parent_refusal(reason: &str, label: &str, candidates: &[&str]) -> crate::Error {
    incomplete(format!(
        "{reason}. Merge the current base branch into your branch and send Ready again. {label}: {}",
        candidates.join(", "),
    ))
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
    async fn count_commits(
        &self,
        api: &str,
        from: &str,
        not: &str,
        max_page_bytes: usize,
    ) -> Result<Option<usize>> {
        let url = self.url(&format!(
            "{api}/commits?sha={from}&not={not}&limit=1&stat=false&verification=false&files=false"
        ));
        let Some(reply) = self
            .fetch(&url, http::JSON, max_page_bytes, "commit count")
            .await
            .map_err(|err| match err {
                crate::Error::ResponseTooLarge => incomplete(format!(
                    "commit count reply exceeds [forge.comparison] max_page_bytes ({max_page_bytes})"
                )),
                other => other,
            })?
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

    /// Whether `ancestor` is reachable from `descendant`, or an incomplete comparison if
    /// either commit is unknown on the forge.
    async fn is_ancestor(
        &self,
        api: &str,
        ancestor: &str,
        descendant: &str,
        max_page_bytes: usize,
    ) -> Result<bool> {
        match self
            .count_commits(api, ancestor, descendant, max_page_bytes)
            .await?
        {
            Some(0) => Ok(true),
            Some(_) => Ok(false),
            None => Err(incomplete("merge base candidate is unknown")),
        }
    }

    /// Every commit reachable from `head` and not from `base`, in the forge's order
    /// (newest first), as `(sha, parents)`.
    async fn range(
        &self,
        api: &str,
        base: &str,
        head: &str,
        limits: Figures,
    ) -> Result<Vec<(String, Vec<String>)>> {
        let list = self
            .list_bounded(
                "comparison commits",
                &format!(
                    "{api}/commits?sha={head}&not={base}&stat=false&verification=false&files=false"
                ),
                limits.max_pages,
                limits.max_page_bytes,
                limits.max_bytes,
            )
            .await
            .map_err(|err| match err {
                ListError::PageTooLarge => incomplete(format!(
                    "comparison commits page exceeds [forge.comparison] max_page_bytes ({})",
                    limits.max_page_bytes,
                )),
                ListError::ListTooLarge(bytes) => incomplete(format!(
                    "comparison commits is {bytes} bytes, exceeding [forge.comparison] max_bytes ({})",
                    limits.max_bytes,
                )),
                ListError::Other(err) => err,
            })?
            .ok_or_else(|| not_found("comparison commits"))?;
        let mut seen = BTreeSet::new();
        let mut out = Vec::with_capacity(list.len());
        for c in &list {
            let sha = sha_at(c, "/sha")
                .ok_or_else(|| incomplete("invalid commit ID"))?
                .to_owned();
            let parents = parse_parents(c)?;
            if !seen.insert(sha.clone()) {
                return Err(incomplete("a commit repeats"));
            }
            out.push((sha, parents));
        }
        Ok(out)
    }

    /// The unique best common ancestor, or the newest best one on the base first-parent line.
    async fn merge_base(
        &self,
        api: &str,
        base: &str,
        head: &str,
        limits: Figures,
    ) -> Result<String> {
        let range = self.range(api, base, head, limits).await?;
        if range.is_empty() {
            return Ok(head.to_owned());
        }
        let in_range: BTreeSet<&str> = range.iter().map(|(sha, _)| sha.as_str()).collect();
        if !in_range.contains(head) {
            return Err(incomplete("the comparison does not reach its head"));
        }
        // Keep the forge's newest-first commit order, and within each commit put merged-in
        // parents ahead of the first parent so the newest merge of `base` is tried first.
        let mut seen = BTreeSet::new();
        let mut boundary = Vec::new();
        for (_, parents) in &range {
            for p in parents.iter().rev() {
                if !in_range.contains(p.as_str()) && seen.insert(p.as_str()) {
                    boundary.push(p.as_str());
                }
            }
        }
        if boundary.is_empty() {
            return Err(incomplete("no common ancestor"));
        }
        if boundary.len() > limits.max_boundary {
            return Err(incomplete(format!(
                "{} merge base candidates exceed [forge.comparison] max_boundary ({})",
                boundary.len(),
                limits.max_boundary,
            )));
        }
        // A finite poset has a unique maximal element iff it has a greatest element that
        // every other candidate is an ancestor of. Find the only candidate that can be
        // greatest in one pass, then prove every remaining candidate is its ancestor.
        let mut best = 0usize;
        let mut proven = vec![false; boundary.len()];
        proven[0] = true;
        for (i, &candidate) in boundary.iter().enumerate().skip(1) {
            if self
                .is_ancestor(api, candidate, boundary[best], limits.max_page_bytes)
                .await?
            {
                proven[i] = true;
            } else {
                best = i;
                proven.fill(false);
                proven[i] = true;
            }
        }
        for (&candidate, &ok) in boundary.iter().zip(&proven) {
            if !ok
                && !self
                    .is_ancestor(api, candidate, boundary[best], limits.max_page_bytes)
                    .await?
            {
                return self
                    .first_parent_merge_base(api, base, &boundary, limits)
                    .await;
            }
        }
        Ok(boundary[best].to_owned())
    }

    async fn first_parent_merge_base(
        &self,
        api: &str,
        base: &str,
        boundary: &[&str],
        limits: Figures,
    ) -> Result<String> {
        // Follow parent links from the fixed base SHA so commit dates cannot affect the choice.
        let mut commit = base.to_owned();
        let mut seen = BTreeSet::new();
        let mut bytes = 0usize;
        for pages in 0..=limits.max_pages {
            if boundary.contains(&commit.as_str()) {
                let mut dominated = false;
                for &other in boundary {
                    if other != commit.as_str()
                        && self
                            .is_ancestor(api, &commit, other, limits.max_page_bytes)
                            .await?
                    {
                        dominated = true;
                        break;
                    }
                }
                if !dominated {
                    return Ok(commit);
                }
                // Older first parents are also ancestors of this candidate.
                break;
            }
            if pages == limits.max_pages {
                return Err(first_parent_refusal(
                    &format!(
                        "first-parent walk exceeds [forge.comparison] max_pages ({})",
                        limits.max_pages,
                    ),
                    "boundary candidates",
                    boundary,
                ));
            }
            if !seen.insert(commit.clone()) {
                return Err(corrupt("a commit repeats on the first-parent line"));
            }
            let url = self.url(&format!(
                "{api}/git/commits/{commit}?stat=false&verification=false&files=false"
            ));
            let reply = self
                .fetch(&url, http::JSON, limits.max_page_bytes, "comparison commit")
                .await
                .map_err(|err| match err {
                    crate::Error::ResponseTooLarge => first_parent_refusal(
                        &format!(
                            "first-parent commit reply exceeds [forge.comparison] max_page_bytes ({})",
                            limits.max_page_bytes,
                        ),
                        "boundary candidates",
                        boundary,
                    ),
                    other => other,
                })?
                .ok_or_else(|| corrupt("a first-parent commit is missing"))?;
            bytes = bytes.saturating_add(reply.body.len());
            if bytes > limits.max_bytes {
                return Err(first_parent_refusal(
                    &format!(
                        "first-parent walk exceeds [forge.comparison] max_bytes ({})",
                        limits.max_bytes,
                    ),
                    "boundary candidates",
                    boundary,
                ));
            }
            let row: Value =
                serde_json::from_str(&reply.body).map_err(|_| corrupt("invalid commit JSON"))?;
            if sha_at(&row, "/sha") != Some(commit.as_str()) {
                return Err(corrupt("commit reply names a different commit"));
            }
            let parents = parse_parents(&row)
                .map_err(|_| corrupt("malformed first-parent commit parents"))?;
            let Some(parent) = parents.into_iter().next() else {
                break;
            };
            commit = parent;
        }
        // Keep only maximal candidates. Once a candidate is dominated, any
        // ancestor it dominated is also dominated by the surviving candidate.
        let mut best = Vec::new();
        'candidate: for &candidate in boundary {
            let mut i = 0;
            while i < best.len() {
                let other: &str = best[i];
                if self
                    .is_ancestor(api, candidate, other, limits.max_page_bytes)
                    .await?
                {
                    continue 'candidate;
                }
                if self
                    .is_ancestor(api, other, candidate, limits.max_page_bytes)
                    .await?
                {
                    best.swap_remove(i);
                } else {
                    i += 1;
                }
            }
            best.push(candidate);
        }
        best.sort_unstable();

        Err(first_parent_refusal(
            "no unique merge base and no best candidate on the base branch's first-parent history",
            "best candidates",
            &best,
        ))
    }

    /// A complete tree listing at `sha` (recursive or the root only). `Ok(None)` when absent.
    async fn tree(
        &self,
        api: &str,
        sha: &str,
        recursive: bool,
        limits: Figures,
    ) -> Result<Option<Vec<TreeEntry>>> {
        let what = "tree";
        let mut entries = Vec::new();
        let mut paths = BTreeSet::new();
        let mut total: Option<usize> = None;
        let mut bytes = 0usize;
        for page in 1..=limits.max_pages {
            let url = self.url(&format!(
                "{api}/git/trees/{sha}?per_page={TREE_PAGE}&page={page}{}",
                if recursive { "&recursive=true" } else { "" }
            ));
            let Some(reply) = self
                .fetch(&url, http::JSON, limits.max_page_bytes, what)
                .await
                .map_err(|err| match err {
                    crate::Error::ResponseTooLarge => incomplete(format!(
                        "tree page exceeds [forge.comparison] max_page_bytes ({})",
                        limits.max_page_bytes,
                    )),
                    other => other,
                })?
            else {
                if page == 1 {
                    return Ok(None);
                }
                return Err(corrupt("a tree page is missing"));
            };
            bytes = bytes.saturating_add(reply.body.len());
            if bytes > limits.max_bytes {
                return Err(incomplete(format!(
                    "tree listing is {bytes} bytes, exceeding [forge.comparison] max_bytes ({})",
                    limits.max_bytes,
                )));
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
        Err(incomplete(format!(
            "tree listing exceeds [forge.comparison] max_pages ({}; {} of {} entries read)",
            limits.max_pages,
            entries.len(),
            total.unwrap_or(0),
        )))
    }

    /// Path to node of every non-tree entry under `sha`.
    async fn files_at(
        &self,
        api: &str,
        sha: &str,
        limits: Figures,
    ) -> Result<BTreeMap<String, TreeEntry>> {
        let entries = self
            .tree(api, sha, true, limits)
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
        limits: Figures,
    ) -> Result<Vec<String>> {
        if !exact_commit(base) || !exact_commit(head) {
            return Err(invalid("invalid comparison commits"));
        }
        let api = self.repo_api(repo)?;
        let merge_base = self.merge_base(&api, base, head, limits).await?;
        if merge_base == head {
            return Ok(Vec::new());
        }
        let before = self.files_at(&api, &merge_base, limits).await?;
        let after = self.files_at(&api, head, limits).await?;
        Ok(diff_trees(&before, &after))
    }
}
#[cfg(test)]
mod tests;
