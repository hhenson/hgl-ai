//! GitHub adapter implementing [`Forge`] over the existing [`Gh`] executor (FORGE-2).
//!
//! All GitHub REST paths, GraphQL queries, pagination loops, response schemas, and
//! GitHub web/API URL construction live here.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

use super::http::{self, Flow, Links, Pages, Paging, Reply, continuation_in_scope};
use crate::exec::{self, Gh, LandingWrite, MergeRequest};
use crate::guard::Guard;
use crate::{Error, Result, invalid, redacted_gh_error};

use super::{
    Asked, ChangedPath, CheckRun, Comment, CommitMeta, DiffFileStat, FAILED, FileList, Forge,
    ForgeProvider, IssueRef, LabelAction, LabelHistoryEntry, LandingAttempt, LandingChecks,
    LandingPullSnapshot, LandingTarget, Merge, MergePoll, OpenPrHead, PrFile, PullRequest,
    PullReview, ResolvedRepo, ReviewActivity, ReviewEvent, ReviewState, ReviewThread,
    ReviewThreadComment, RoleCredential, Stop, Submission, TierIssue, TierPullSnapshot,
};

pub mod app;
mod backlog;
mod bump;
pub use bump::release_host;
pub mod git;
mod intake;
mod reads;
pub use reads::{FILE_MAX, gitlink_of, main_head_at, repo_file_of, review_list};
pub mod release_back;
pub mod round;
mod write;

/// GitHub's first comparison page lists at most this many files.
pub const COMPARE_FILE_LIMIT: usize = 300;

/// Body text of GitHub landing-gate approval reviews (provider-internal branch-protection workaround).
pub const APPROVAL_BODY: &str = "Approved by the hgl-ai landing gate.";

const DEFAULT_WEB_BASE: &str = exec::GITHUB_WEB_BASE;
const DEFAULT_API_BASE: &str = exec::GITHUB_API_BASE;
const COMMENT_VERIFY_PAGE_SIZE: usize = 100;

/// The values of `mergeable_state` GitHub defines; any other is a failed read.
const MERGEABLE_STATES: [&str; 8] = [
    "behind",
    "blocked",
    "clean",
    "dirty",
    "draft",
    "has_hooks",
    "unknown",
    "unstable",
];

const THREADS_QUERY: &str = "query ReviewThreads($owner: String!, $name: String!, $endCursor: String) {
  rateLimit { cost remaining resetAt limit }
  repository(owner: $owner, name: $name) { pullRequest(number: NUMBER) {
    reviewThreads(first: 100, after: $endCursor) { pageInfo { hasNextPage endCursor } nodes {
      id
      isResolved
      comments(first: 1) { nodes { author { login __typename } url body originalCommit { oid } commit { oid } } }
    } }
  } }
}";

const CLOSING_ISSUES: &str =
    "query ClosingIssues($owner: String!, $name: String!, $endCursor: String) {
  rateLimit { cost remaining resetAt limit }
  repository(owner: $owner, name: $name) { pullRequest(number: PR_NUMBER) {
    closingIssuesReferences(first: 100, after: $endCursor) {
      pageInfo { hasNextPage endCursor }
      nodes { number repository { nameWithOwner } }
    }
  } }
}";

/// The most every page of one check listing may read together.
const CHECKS_MAX: usize = 8 << 20;

/// Characters of a GitHub error message shown in a merge diagnostic line.
const SHOWN: usize = 200;

fn resp(what: &str, msg: &str) -> Error {
    Error::Response {
        what: what.into(),
        msg: msg.into(),
    }
}

fn decode<T: DeserializeOwned>(what: &str, value: &Value) -> Result<T> {
    T::deserialize(value).map_err(|e| Error::Response {
        what: what.into(),
        msg: e.to_string(),
    })
}

/// Web URL of an issue on GitHub.
pub(crate) fn issue_url(resolved: &ResolvedRepo, number: u64) -> String {
    format!(
        "{}/{}/issues/{number}",
        resolved.web_base.trim_end_matches('/'),
        resolved.full_name()
    )
}

/// Web URL of a pull request on GitHub.
pub(crate) fn pr_url(resolved: &ResolvedRepo, number: u64) -> String {
    format!(
        "{}/{}/pull/{number}",
        resolved.web_base.trim_end_matches('/'),
        resolved.full_name()
    )
}

pub(crate) fn is_default_api_base(api_base: &str) -> bool {
    api_base
        .trim_end_matches('/')
        .eq_ignore_ascii_case(DEFAULT_API_BASE)
}

/// Derive a legacy GitHub [`ResolvedRepo`] from `[github]` owner/clone_url until `#847` lands.
pub(crate) fn legacy_resolved_repo(owner: &str, repo: &str, clone_url: &str) -> ResolvedRepo {
    let web_base =
        derive_web_base(clone_url, owner, repo).unwrap_or_else(|| DEFAULT_WEB_BASE.into());
    let api_base = if web_base.eq_ignore_ascii_case(DEFAULT_WEB_BASE) {
        DEFAULT_API_BASE.to_owned()
    } else {
        format!("{}/api/v3", web_base.trim_end_matches('/'))
    };
    let mut resolved = ResolvedRepo::new(
        repo,
        ForgeProvider::Github,
        owner,
        web_base,
        api_base,
        clone_url,
    );
    resolved.profile_id = "legacy".into();
    resolved.legacy_github = true;
    resolved
}

fn derive_web_base(clone_url: &str, owner: &str, repo: &str) -> Option<String> {
    exec::origin_of(clone_url)?;
    let trimmed = clone_url.trim_end_matches('/');
    let suffix_git = format!("/{owner}/{repo}.git");
    let suffix_plain = format!("/{owner}/{repo}");
    let base = trimmed
        .strip_suffix(&suffix_git)
        .or_else(|| trimmed.strip_suffix(&suffix_plain))?;
    exec::origin_of(base)?;
    Some(base.trim_end_matches('/').to_owned())
}

impl PullRequest {
    /// A pull request read, parsed (hgl-ai#123, the fencing design's section 5): built only
    /// when every field a verdict uses is present and well formed. `state` is `open` or
    /// `closed`, `merged` a boolean (only when closed), `head.sha` 40 hex, `head.ref` and
    /// `base.ref` nonempty, `merge_commit_sha` null or 40 hex. Anything else is a failed
    /// read, never a value with an empty field.
    pub fn from_rest(v: &Value) -> Result<PullRequest> {
        parse_pr(v)
    }
}

/// Parse GitHub REST `pulls/N` JSON into a [`PullRequest`].
pub fn parse_pr(v: &Value) -> Result<PullRequest> {
    let s = |path: &[&str]| {
        let mut x = v;
        for p in path {
            x = x.get(p)?;
        }
        x.as_str().map(String::from)
    };
    let bad = |what: &str| resp("pull request", what);
    let state = s(&["state"]).ok_or_else(|| bad("no state"))?;
    if state != "open" && state != "closed" {
        return Err(bad(&format!(
            "state {:?}, neither open nor closed",
            state.chars().take(20).collect::<String>()
        )));
    }
    let merged = v
        .get("merged")
        .and_then(Value::as_bool)
        .ok_or_else(|| bad("no merged"))?;
    if merged && state != "closed" {
        return Err(bad("merged but not closed"));
    }
    let head = s(&["head", "sha"])
        .filter(|h| hgl_ai_proto::check_head(h).is_ok())
        .ok_or_else(|| bad("no head.sha of 40 hex"))?;
    let nonempty = |path: &[&str], what: &str| {
        s(path)
            .filter(|x| !x.is_empty())
            .ok_or_else(|| bad(&format!("no {what}")))
    };
    let branch = nonempty(&["head", "ref"], "head.ref")?;
    let base = nonempty(&["base", "ref"], "base.ref")?;
    // Present, and null or 40 hex: an absent member is a failed read, not "no merge
    // commit" (r5's finding 3 on #252).
    let merge_commit = match v.get("merge_commit_sha") {
        Some(Value::Null) => None,
        Some(Value::String(m)) if hgl_ai_proto::check_head(m).is_ok() => Some(m.clone()),
        None => return Err(bad("no merge_commit_sha")),
        Some(_) => return Err(bad("merge_commit_sha neither null nor 40 hex")),
    };
    // The fields the gate decides on, never defaulted (r5's finding 4 on #252): `draft`
    // a boolean, `mergeable` a boolean or null (not computed yet), `mergeable_state` one
    // of GitHub's values (`unknown` is the pending one).
    let draft = v
        .get("draft")
        .and_then(Value::as_bool)
        .ok_or_else(|| bad("no draft boolean"))?;
    let mergeable = match v.get("mergeable") {
        Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        None => return Err(bad("no mergeable")),
        Some(_) => return Err(bad("mergeable neither null nor a boolean")),
    };
    let mergeable_state = s(&["mergeable_state"])
        .filter(|m| MERGEABLE_STATES.contains(&m.as_str()))
        .ok_or_else(|| bad("no mergeable_state GitHub defines"))?
        .to_ascii_uppercase();
    Ok(PullRequest {
        number: v
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad("no number"))?,
        state,
        merged,
        mergeable_state,
        mergeable,
        head,
        branch,
        head_repo: s(&["head", "repo", "full_name"]),
        base,
        draft,
        title: s(&["title"]).unwrap_or_default(),
        body: s(&["body"]).unwrap_or_default(),
        merge_commit,
        url: s(&["html_url"]).unwrap_or_default(),
        review_tier: super::label_tier(v),
        held: super::types::pull_held(v)?,
        merged_at: s(&["merged_at"]).as_deref().and_then(super::parse_time),
    })
}

/// The fields of GitHub REST `pulls/N` a task lookup uses, each present and well formed.
/// `head.repo` is `null` when the source repository is gone: no source, not a bad read.
fn parse_pull_source(v: &Value) -> Result<super::PullSource> {
    let bad = |what: &str| resp("pull request", what);
    let at = |path: &[&str]| {
        let mut x = v;
        for p in path {
            x = x.get(p)?;
        }
        x.as_str().map(String::from)
    };
    let state = at(&["state"])
        .filter(|s| s == "open" || s == "closed")
        .ok_or_else(|| bad("no state of open or closed"))?;
    let head = at(&["head", "sha"])
        .filter(|h| hgl_ai_proto::check_head(h).is_ok())
        .ok_or_else(|| bad("no head.sha of 40 hex"))?;
    let branch = at(&["head", "ref"])
        .filter(|b| !b.is_empty())
        .ok_or_else(|| bad("no head.ref"))?;
    Ok(super::PullSource {
        number: v
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad("no number"))?,
        state,
        branch,
        head,
        head_repo: at(&["head", "repo", "full_name"]),
    })
}

fn parse_commit_status_entry(s: &Value) -> Result<CheckRun> {
    let id = s
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| resp("commit status", "missing status id"))?;
    let state = s
        .get("state")
        .and_then(Value::as_str)
        .ok_or_else(|| resp("commit status", "missing status state"))?;
    let name = s
        .get("context")
        .and_then(Value::as_str)
        .ok_or_else(|| resp("commit status", "missing status context"))?;
    let (status, conclusion) = match state {
        "success" => ("completed", Some("success")),
        "failure" | "error" => ("completed", Some(state)),
        _ => ("pending", None),
    };
    Ok(CheckRun {
        id,
        name: name.to_owned(),
        status: status.into(),
        conclusion: conclusion.map(String::from),
        commit_status: true,
    })
}

/// Parse and validate every page of `commits/SHA/status`.
///
/// Requires a numeric `total_count` on every page and checks completeness against
/// distinct provider record IDs before reducing by context name, so overlapping pages
/// repeating the same ID cannot satisfy `total_count` while distinct reruns of the
/// same context are preserved.
fn parse_commit_statuses_pages(pages: &[Value]) -> Result<Vec<CheckRun>> {
    if pages.is_empty() {
        return Err(resp("commit status", "missing status page"));
    }
    let mut seen_ids: BTreeMap<u64, CheckRun> = BTreeMap::new();
    let mut by: BTreeMap<String, CheckRun> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut expected_total: Option<u64> = None;
    for page in pages {
        let count = page
            .get("total_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| resp("commit status", "missing or malformed total_count"))?;
        if expected_total
            .replace(count)
            .is_some_and(|prev| prev != count)
        {
            return Err(resp("commit status", "inconsistent total_count"));
        }
        let statuses = page
            .get("statuses")
            .and_then(Value::as_array)
            .ok_or_else(|| resp("commit status", "missing statuses array"))?;
        for entry in statuses {
            let run = parse_commit_status_entry(entry)?;
            if let Some(prev) = seen_ids.get(&run.id) {
                if *prev != run {
                    return Err(resp("commit status", "conflicting duplicate status id"));
                }
                continue;
            }
            seen_ids.insert(run.id, run.clone());
            match by.get(&run.name) {
                None => {
                    order.push(run.name.clone());
                    by.insert(run.name.clone(), run);
                }
                Some(existing) if existing.id < run.id => {
                    by.insert(run.name.clone(), run);
                }
                Some(_) => {}
            }
        }
    }
    let total = expected_total.ok_or_else(|| resp("commit status", "missing total_count"))?;
    let distinct = seen_ids.len() as u64;
    if distinct < total {
        return Err(resp("commit status", "incomplete status count"));
    }
    if distinct > total {
        return Err(resp("commit status", "contradictory status total_count"));
    }
    Ok(order
        .into_iter()
        .filter_map(|name| by.remove(&name))
        .collect())
}

/// The commit statuses of `commits/SHA/status` (the latest per context), as checks named
/// by their context: `pending` is not completed, `failure` and `error` failed.
pub fn commit_statuses(v: &Value) -> Vec<CheckRun> {
    v.get("statuses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|s| {
            let state = s.get("state").and_then(Value::as_str).unwrap_or("");
            let (status, conclusion) = match state {
                "success" => ("completed", Some("success")),
                "failure" | "error" => ("completed", Some(state)),
                _ => ("pending", None),
            };
            CheckRun {
                id: s.get("id").and_then(Value::as_u64).unwrap_or(0),
                name: s
                    .get("context")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                status: status.into(),
                conclusion: conclusion.map(String::from),
                commit_status: true,
            }
        })
        .collect()
}

/// Parse and validate every page of `commits/SHA/check-runs?filter=all`.
///
/// Requires a numeric `total_count` on every page and checks completeness against
/// distinct provider record IDs before reducing by check name, preserving distinct
/// reruns of the same named check while rejecting overlapping duplicate IDs and
/// contradictory `total_count` values.
fn parse_latest_checks_pages(pages: &[Value]) -> Result<Vec<CheckRun>> {
    if pages.is_empty() {
        return Err(resp("check runs", "missing check-runs page"));
    }
    let mut seen_ids: BTreeMap<u64, CheckRun> = BTreeMap::new();
    let mut by: BTreeMap<String, CheckRun> = BTreeMap::new();
    let mut expected_total: Option<u64> = None;
    for page in pages {
        let count = page
            .get("total_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| resp("check runs", "missing or malformed total_count"))?;
        if expected_total
            .replace(count)
            .is_some_and(|prev| prev != count)
        {
            return Err(resp("check runs", "inconsistent total_count"));
        }
        let runs = page
            .get("check_runs")
            .and_then(Value::as_array)
            .ok_or_else(|| resp("check runs", "missing check_runs array"))?;
        for c in runs {
            let id = c
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| resp("check runs", "missing check run id"))?;
            let name = c
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| resp("check runs", "missing check run name"))?;
            let status = c
                .get("status")
                .and_then(Value::as_str)
                .ok_or_else(|| resp("check runs", "missing check run status"))?;
            let conclusion = match c.get("conclusion") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err(resp("check runs", "malformed check run conclusion")),
            };
            let run = CheckRun {
                id,
                name: name.to_owned(),
                status: status.to_owned(),
                conclusion,
                commit_status: false,
            };
            if let Some(prev) = seen_ids.get(&run.id) {
                if *prev != run {
                    return Err(resp("check runs", "conflicting duplicate check run id"));
                }
                continue;
            }
            seen_ids.insert(run.id, run.clone());
            if by.get(&run.name).is_none_or(|o| o.id < run.id) {
                by.insert(run.name.clone(), run);
            }
        }
    }
    let total = expected_total.ok_or_else(|| resp("check runs", "missing total_count"))?;
    let distinct = seen_ids.len() as u64;
    if distinct < total {
        return Err(resp("check runs", "incomplete check_runs count"));
    }
    if distinct > total {
        return Err(resp("check runs", "contradictory check_runs total_count"));
    }
    Ok(by.into_values().collect())
}

/// The latest run of each check from the pages of `commits/SHA/check-runs?filter=all`.
pub fn latest_checks(pages: &[Value]) -> Vec<CheckRun> {
    let mut by: BTreeMap<String, CheckRun> = BTreeMap::new();
    for page in pages {
        for c in page
            .get("check_runs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let run = CheckRun {
                id: c.get("id").and_then(Value::as_u64).unwrap_or(0),
                name: c
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                status: c
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                conclusion: c
                    .get("conclusion")
                    .and_then(Value::as_str)
                    .map(String::from),
                commit_status: false,
            };
            if by.get(&run.name).is_none_or(|o| o.id < run.id) {
                by.insert(run.name.clone(), run);
            }
        }
    }
    by.into_values().collect()
}

/// A comparison's files, parsed (the fencing design's section 5): a `files` array, every
/// entry with a nonempty `filename`. Anything else is a failed read, never evidence that
/// nothing changed (r5's finding 10 on hgl-ai#241: no list read as an empty, whole one).
pub fn compare_files(v: &Value) -> Result<FileList> {
    let bad = |what: &str| resp("comparison", what);
    let list = v
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("no files list"))?;
    let mut files = Vec::with_capacity(list.len());
    for f in list {
        let name = f
            .get("filename")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .ok_or_else(|| bad("a file with no filename"))?;
        files.push(name.to_string());
        match f.get("previous_filename") {
            Some(Value::String(old)) if !old.is_empty() => files.push(old.clone()),
            None | Some(Value::Null)
                if !matches!(
                    f.get("status").and_then(Value::as_str),
                    Some("renamed" | "copied")
                ) => {}
            _ => {
                return Err(Error::IncompleteComparison(
                    "comparison lacks a valid previous filename".into(),
                ));
            }
        }
    }
    let whole = list.len() < COMPARE_FILE_LIMIT;
    files.sort();
    files.dedup();
    Ok(FileList { files, whole })
}

/// Parse GitHub REST `pulls/N/files` into [`PrFile`]s.
pub fn pr_files(list: &[Value]) -> Vec<PrFile> {
    list.iter()
        .map(|f| PrFile {
            name: f
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            status: f
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
        .collect()
}

/// Parse and validate paginated `pulls/N/files` responses.
fn parse_pr_files_pages(pages: &[Value]) -> Result<Vec<PrFile>> {
    if pages.is_empty() {
        return Err(resp("pull request files", "missing page"));
    }
    let mut out = Vec::new();
    for page in pages {
        let items = page
            .as_array()
            .ok_or_else(|| resp("pull request files", "page is not a JSON array"))?;
        for item in items {
            let name = item
                .get("filename")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .ok_or_else(|| resp("pull request files", "missing filename"))?;
            let status = match item.get("status") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                Some(_) => return Err(resp("pull request files", "malformed file status")),
            };
            out.push(PrFile {
                name: name.to_owned(),
                status: status.to_owned(),
            });
        }
    }
    Ok(out)
}

/// A direct merge at the reviewed commit, subject to repository rules.
pub fn merge_body(head: &str) -> Value {
    serde_json::json!({
        "sha": head,
        "merge_method": "merge",
        "merge_action": "direct_merge",
    })
}

/// Parse and validate paginated GraphQL `reviewThreads` responses into [`ReviewThread`]s.
pub(crate) fn parse_review_threads_for(
    pages: &[Value],
    web_base: &str,
    full_repo: &str,
    number: u64,
) -> Result<Vec<ReviewThread>> {
    if pages.is_empty() {
        return Err(resp("review threads", "missing GraphQL page"));
    }
    let base = web_base.trim_end_matches('/');
    let pr_url = if base.is_empty() {
        None
    } else {
        Some(format!("{base}/{full_repo}/pull/{number}"))
    };
    let mut out = Vec::new();
    for (idx, page) in pages.iter().enumerate() {
        let container = page
            .pointer("/data/repository/pullRequest/reviewThreads")
            .filter(|v| v.is_object())
            .ok_or_else(|| resp("review threads", "missing reviewThreads object"))?;
        let page_info = container
            .get("pageInfo")
            .filter(|v| v.is_object())
            .ok_or_else(|| resp("review threads", "missing reviewThreads.pageInfo"))?;
        let has_next = page_info
            .get("hasNextPage")
            .and_then(Value::as_bool)
            .ok_or_else(|| resp("review threads", "malformed pageInfo.hasNextPage"))?;
        if has_next && idx + 1 == pages.len() {
            return Err(resp(
                "review threads",
                "incomplete review threads pagination",
            ));
        }
        let nodes = container
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| resp("review threads", "missing reviewThreads.nodes array"))?;
        for thread in nodes {
            if !thread.is_object() {
                return Err(resp("review threads", "malformed review thread node"));
            }
            let id = thread
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| resp("review threads", "missing or empty review thread id"))?
                .to_owned();
            let resolved = thread
                .get("isResolved")
                .and_then(Value::as_bool)
                .ok_or_else(|| resp("review threads", "missing review thread isResolved"))?;
            let first_comment = match thread.get("comments") {
                None | Some(Value::Null) => None,
                Some(comments) => {
                    let comment_nodes = comments
                        .get("nodes")
                        .and_then(Value::as_array)
                        .ok_or_else(|| resp("review threads", "missing thread comments.nodes"))?;
                    match comment_nodes.first() {
                        None => None,
                        Some(comment) if !comment.is_object() => {
                            return Err(resp("review threads", "malformed thread comment node"));
                        }
                        Some(comment) => {
                            let author_is_bot = comment
                                .pointer("/author/__typename")
                                .and_then(Value::as_str)
                                == Some("Bot");
                            let author = comment
                                .pointer("/author/login")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let body = comment["body"].as_str().unwrap_or_default().to_owned();
                            let commit = comment
                                .pointer("/originalCommit/oid")
                                .or_else(|| comment.pointer("/commit/oid"))
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let discussion_url = pr_url.as_deref().and_then(|pr_url| {
                                comment["url"]
                                    .as_str()
                                    .and_then(|url| url.rsplit_once("#discussion_r"))
                                    .and_then(|(_, id)| id.parse::<u64>().ok())
                                    .map(|id| format!("{pr_url}#discussion_r{id}"))
                            });
                            Some(ReviewThreadComment {
                                author,
                                author_is_bot,
                                body,
                                commit,
                                discussion_url,
                            })
                        }
                    }
                }
            };
            out.push(ReviewThread {
                id,
                resolved,
                first_comment,
                seen: None,
            });
        }
    }
    Ok(out)
}

#[cfg(any(test, feature = "test-util"))]
pub fn parse_review_threads(
    pages: &[Value],
    full_repo: &str,
    number: u64,
) -> Result<Vec<ReviewThread>> {
    parse_review_threads_for(pages, DEFAULT_WEB_BASE, full_repo, number)
}

/// Parse commit `parents` strictly: must be an array where every entry has a valid 40-hex SHA.
fn parse_commit_parents(commit: &Value, what: &str) -> Result<Vec<String>> {
    let arr = commit
        .get("parents")
        .and_then(Value::as_array)
        .ok_or_else(|| resp(what, "missing commit parents array"))?;
    let mut parents = Vec::with_capacity(arr.len());
    for parent in arr {
        let sha = parent
            .get("sha")
            .and_then(Value::as_str)
            .filter(|sha| hgl_ai_proto::check_head(sha).is_ok())
            .ok_or_else(|| resp(what, "malformed parent commit SHA"))?;
        parents.push(sha.to_owned());
    }
    Ok(parents)
}

/// Read a private role credential file without echoing its path or contents on failure.
pub fn read_role_token(path: &std::path::Path) -> Result<String> {
    let err = || Error::Auth("could not read forge role credential".into());
    let raw = super::private_text::read(path).ok_or_else(err)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(err());
    }
    Ok(trimmed.to_owned())
}

/// Executor view that attaches a repository's private role token to every non-privileged call.
struct ScopedGh<'a, G> {
    gh: &'a G,
    token: Option<&'a str>,
}

impl<G: Gh> Gh for ScopedGh<'_, G> {
    async fn update_branch_if(
        &self,
        update: &exec::BranchUpdate<'_>,
        guards: &[crate::guard::Guard<'_>],
    ) -> Result<exec::BranchUpdated> {
        let scoped = exec::BranchUpdate {
            token: update.token.or(self.token),
            ..*update
        };
        self.gh.update_branch_if(&scoped, guards).await
    }

    fn git_read_token(&self) -> Option<&str> {
        self.token.or_else(|| self.gh.git_read_token())
    }

    fn token_host(&self) -> Option<&str> {
        if self.token.is_some() {
            None
        } else {
            self.gh.token_host()
        }
    }

    async fn landing_write(
        &self,
        request: &MergeRequest,
        write: LandingWrite,
    ) -> Result<exec::Output> {
        self.gh.landing_write(request, write).await
    }

    async fn read_bounded_page(
        &self,
        path: &str,
        include_headers: bool,
        max: usize,
    ) -> Result<String> {
        self.gh
            .read_bounded_page_with_token(path, include_headers, max, self.token)
            .await
    }

    async fn read_bounded_page_with_token(
        &self,
        path: &str,
        include_headers: bool,
        max: usize,
        token: Option<&str>,
    ) -> Result<String> {
        self.gh
            .read_bounded_page_with_token(path, include_headers, max, token.or(self.token))
            .await
    }

    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<exec::Output> {
        self.gh.exec_with_token(args, stdin, self.token).await
    }

    async fn exec_with_token(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
        token: Option<&str>,
    ) -> Result<exec::Output> {
        self.gh
            .exec_with_token(args, stdin, token.or(self.token))
            .await
    }

    async fn graphql_read_with_token(
        &self,
        endpoint: &exec::GraphqlEndpoint,
        query: &str,
        vars: &[(&str, String)],
        token: Option<&str>,
    ) -> Result<exec::Output> {
        self.gh
            .graphql_read_with_token(endpoint, query, vars, token.or(self.token))
            .await
    }
}

/// The GitHub provider's fleet-wide reads (FORGE-2, 2b): one batched GraphQL query per
/// round across the configured repositories, under the coordinator's reserve.
pub struct GithubFleet<'a, G> {
    gh: &'a G,
    /// The settings with only the GitHub-served repositories.
    settings: crate::Settings,
    /// The role token the subset's repositories share, if one is configured.
    read_token: Option<String>,
}

impl<'a, G> GithubFleet<'a, G> {
    /// The reader for `settings.repos`, all served under `credential`.
    pub fn new(gh: &'a G, settings: crate::Settings, credential: &RoleCredential) -> Result<Self> {
        let read_token = match &credential.token_file {
            Some(path) => Some(read_role_token(path)?),
            None => None,
        };
        Ok(Self {
            gh,
            settings,
            read_token,
        })
    }

    /// The executor under the subset's principal.
    fn scoped(&self) -> ScopedGh<'_, G> {
        ScopedGh {
            gh: self.gh,
            token: self.read_token.as_deref(),
        }
    }
}

impl<G: Gh> super::FleetReads for GithubFleet<'_, G> {
    async fn open_pull_requests(&self) -> Result<super::Round> {
        let batch = round::read_batch(&self.scoped(), &self.settings).await?;
        round::parse_round(&batch, &self.settings.repos)
    }

    async fn backlog(&self, now: DateTime<Utc>) -> Result<super::backlog::Reading> {
        backlog::read(&self.scoped(), &self.settings, now).await
    }

    async fn changed_since(&self, from: DateTime<Utc>) -> Result<super::intake::Reading> {
        intake::read(&self.scoped(), &self.settings, from).await
    }

    async fn check_access(&self) -> Result<()> {
        exec::check_auth(&self.scoped()).await
    }

    async fn read_resume_at(&self) -> Option<DateTime<Utc>> {
        round::graphql_reset(&self.scoped()).await
    }
}

struct TierPrCount {
    base_sha: String,
    head_sha: String,
    changed_files: usize,
}

/// GitHub adapter over any [`Gh`] executor (real CLI, `ReadOnly`, `Checked`, or scripted `FakeGh`).
pub struct GithubForge<'a, G> {
    gh: &'a G,
    resolved: ResolvedRepo,
    credential: RoleCredential,
    read_token: Option<String>,
    /// The read allowance kept back from paginated GraphQL reads.
    reserve: Option<u64>,
    /// Task branch prefix for write-time closing-keyword warnings.
    branch_prefix: Option<String>,
    /// Last observed PR file count per `(repo, number)` from `tier_pull`, used internally by
    /// `pull_diff_stats` to enforce GitHub's 300-file completeness rule without extra round-trips.
    tier_pr_counts: Mutex<BTreeMap<(String, u64), TierPrCount>>,
}

impl<'a, G> GithubForge<'a, G> {
    /// Construct from a resolved working repository and private role credential (`#847` contract).
    pub fn from_resolved(
        gh: &'a G,
        resolved: ResolvedRepo,
        credential: RoleCredential,
    ) -> Result<Self> {
        if !resolved.web_base.is_empty() && exec::origin_of(&resolved.web_base).is_none() {
            return Err(invalid("invalid resolved forge web_base"));
        }
        if exec::origin_of(&resolved.api_base).is_none() {
            return Err(invalid("invalid resolved forge api_base"));
        }
        let read_token = match &credential.token_file {
            Some(path) => Some(read_role_token(path)?),
            None => None,
        };
        let mut normalized = ResolvedRepo::new(
            resolved.repo,
            resolved.provider,
            resolved.owner,
            resolved.web_base,
            resolved.api_base,
            resolved.clone_url,
        );
        normalized.profile_id = resolved.profile_id;
        normalized.legacy_github = resolved.legacy_github;
        Ok(Self {
            gh,
            resolved: normalized,
            credential,
            read_token,
            reserve: None,
            branch_prefix: None,
            tier_pr_counts: Mutex::new(BTreeMap::new()),
        })
    }

    /// Keep `floor` of the read allowance back from paginated reads.
    pub fn with_reserve(mut self, floor: u64) -> Self {
        self.reserve = Some(floor);
        self
    }

    /// Configure the task branch prefix used in write-time closing-keyword warnings.
    pub fn with_branch_prefix(mut self, prefix: &str) -> Self {
        self.branch_prefix = Some(prefix.to_owned());
        self
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn new(gh: &'a G, owner: &str) -> Self {
        let clone_url = format!("{DEFAULT_WEB_BASE}/{owner}/repo.git");
        Self {
            gh,
            resolved: legacy_resolved_repo(owner, "repo", &clone_url),
            credential: RoleCredential::default(),
            read_token: None,
            reserve: None,
            branch_prefix: None,
            tier_pr_counts: Mutex::new(BTreeMap::new()),
        }
    }

    fn scoped_gh(&self) -> ScopedGh<'_, G> {
        ScopedGh {
            gh: self.gh,
            token: self.read_token.as_deref(),
        }
    }

    pub fn resolved(&self) -> &ResolvedRepo {
        &self.resolved
    }

    fn owner(&self) -> &str {
        &self.resolved.owner
    }

    fn web_base(&self) -> &str {
        self.resolved.web_base.trim_end_matches('/')
    }

    fn api_base(&self) -> &str {
        self.resolved.api_base.trim_end_matches('/')
    }

    fn full(&self, repo: &str) -> String {
        format!("{}/{repo}", self.resolved.owner)
    }

    fn endpoint(&self, relative: &str) -> String {
        if self.resolved.is_default_github_api() {
            relative.to_owned()
        } else {
            format!("{}/{}", self.api_base(), relative.trim_start_matches('/'))
        }
    }

    fn graphql_endpoint(&self) -> Result<exec::GraphqlEndpoint> {
        exec::GraphqlEndpoint::for_resolved(&self.resolved)
    }

    fn merge_request_of(&self, target: &LandingTarget) -> Result<MergeRequest> {
        let mut resolved = self.resolved.clone();
        if !target.repo.is_empty() {
            resolved.repo = target.repo.clone();
        }
        if !target.owner.is_empty() {
            resolved.owner = target.owner.clone();
        }
        MergeRequest::with_resolved(&resolved, target.number, &target.head, &self.credential)
    }
}

fn comment_pagination(
    reply: &Reply,
    api_base: &str,
    page: NonZeroU32,
) -> Option<(bool, Option<u32>)> {
    let page = page.get();
    if !http::has_pagination_links(reply) {
        return (page == 1).then_some((false, None));
    }
    let linked_page = |relation| -> Result<Option<u32>> {
        let Some(target) = http::pagination_link_checked(reply, api_base, relation)? else {
            return Ok(None);
        };
        let url = reqwest::Url::parse(&target)
            .map_err(|_| invalid("invalid GitHub comment pagination URL"))?;
        let mut values = url
            .query_pairs()
            .filter_map(|(key, value)| (key == "page").then_some(value));
        let number = values
            .next()
            .map_or(Ok(NonZeroU32::MIN), |value| value.parse())
            .map_err(|_| invalid("invalid GitHub comment pagination page"))?;
        if values.next().is_some() {
            return Err(invalid("ambiguous GitHub comment pagination page"));
        }
        Ok(Some(number.get()))
    };
    let first = linked_page("first").ok()?;
    let previous = linked_page("prev").ok()?;
    let next = linked_page("next").ok()?;
    let last = linked_page("last").ok()?;
    if first.is_some_and(|first| first != 1) || previous.is_some_and(|prev| prev != page - 1) {
        return None;
    }
    if let Some(next) = next {
        return (Some(next) == page.checked_add(1) && last.is_none_or(|last| last >= next))
            .then_some((true, last));
    }
    // A terminal page in a paginated response has a previous page. If a last
    // link is present, it must agree that we have reached it.
    (page > 1 && previous.is_some() && last.is_none_or(|last| last == page))
        .then_some((false, last))
}

impl<G: Gh> GithubForge<'_, G> {
    pub(super) async fn comment_user(&self) -> Result<Value> {
        self.get("user").await
    }

    pub(super) async fn comment_page_since(
        &self,
        repo: &str,
        number: u64,
        since: DateTime<Utc>,
        position: Option<super::CommentPosition>,
        read: super::CommentRead,
    ) -> Result<super::IssueCommentBatch> {
        use super::{CommentPosition, CommentProgress, CommentRead};

        let (page, after_id, min_count) = match position {
            Some(CommentPosition::Offset {
                page,
                after_id,
                min_count,
            }) => (page, after_id, min_count),
            _ => (NonZeroU32::MIN, 0, 0),
        };
        let verify = matches!(read, CommentRead::VerifyResend);
        let limit = if verify {
            // Sizes 100, 99, 98, ... make offset pages overlap. The previous
            // last ID must appear again to prove that deletions did not leave a gap.
            COMMENT_VERIFY_PAGE_SIZE
                .checked_sub((page.get() - 1) as usize)
                .filter(|&size| size > 0)
                .ok_or_else(|| invalid("GitHub comment verification exceeded its offset range"))?
        } else {
            super::COMMENT_SCAN_PAGE_SIZE
        };
        let since = since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let path = format!(
            "repos/{}/issues/{number}/comments?per_page={limit}&since={since}&page={page}",
            self.full(repo),
        );
        let (body, pagination) = if verify {
            // Obtain pagination metadata in the same bounded read as the comments.
            let raw = self
                .gh
                .read_bounded_page_with_token(
                    &self.endpoint(&path),
                    true,
                    4 << 20,
                    self.read_token.as_deref(),
                )
                .await?;
            let status = http::split_included(&raw)
                .0
                .and_then(|head| head.lines().next())
                .and_then(|line| line.split_whitespace().nth(1));
            let reply = Reply::from_included(&raw);
            let pagination = if status == Some("200") {
                comment_pagination(&reply, self.api_base(), page)
            } else {
                None
            };
            (reply.body, pagination)
        } else {
            (self.read_bounded(&path, 4 << 20).await?, None)
        };
        super::issue_comment_batch(&body, |ids| {
            let continuous = if verify && page.get() > 1 {
                ids.binary_search(&after_id).is_ok()
            } else {
                ids.first().is_none_or(|id| *id > after_id)
            };
            if !continuous || !ids.windows(2).all(|ids| ids[0] < ids[1]) || ids.len() > limit {
                return CommentProgress::Incomplete;
            }
            let mut min_count = min_count;
            if verify {
                let Some((has_next, last)) = pagination else {
                    return CommentProgress::Incomplete;
                };
                if has_next {
                    // Link page numbers describe offsets at this read's page size.
                    let promised = last.map_or(u64::from(page.get()), |last| u64::from(last - 1));
                    min_count = min_count.max(promised * limit as u64 + 1);
                } else if ids.len() < limit || last.is_some() {
                    let covered = u64::from(page.get() - 1) * limit as u64 + ids.len() as u64;
                    return if covered >= min_count {
                        CommentProgress::End
                    } else {
                        CommentProgress::Incomplete
                    };
                }
                // A full page without an explicit last link needs one more overlapping read.
            } else if ids.len() < limit {
                return CommentProgress::End;
            }
            match (page.checked_add(1), ids.last()) {
                (Some(page), Some(&last_id)) if ids.len() == limit && last_id > after_id => {
                    CommentProgress::More(CommentPosition::Offset {
                        page,
                        after_id: last_id,
                        min_count,
                    })
                }
                _ => CommentProgress::Incomplete,
            }
        })
    }

    async fn get(&self, relative: &str) -> Result<Value> {
        let scoped = self.scoped_gh();
        exec::get(&scoped, &self.endpoint(relative)).await
    }

    async fn get_with_status(&self, relative: &str) -> Result<Value> {
        exec::get_with_status(&self.scoped_gh(), &self.endpoint(relative)).await
    }

    async fn get_pages(&self, relative: &str) -> Result<Vec<Value>> {
        let scoped = self.scoped_gh();
        let api_base = self.api_base();
        let over_cap = || resp(relative, &format!("more than {} pages", exec::MAX_PAGES));
        let in_scope = |n: &str| {
            if continuation_in_scope(api_base, n) {
                return Ok(());
            }
            Err(resp(
                relative,
                &format!(
                    "the next page is outside the configured API base ({}); not followed",
                    n.chars().take(80).collect::<String>()
                ),
            ))
        };
        let mut pages = Pages::new(
            self.endpoint(relative),
            Paging {
                what: relative,
                links: Links::Guarded(&in_scope),
                max_pages: exec::MAX_PAGES,
                max_total: usize::MAX,
                over_cap: Some(&over_cap),
            },
        );
        let mut values = Vec::new();
        while let Some(p) = pages.next_url()? {
            let t = exec::text(&scoped, vec!["api".into(), "--include".into(), p]).await?;
            let reply = Reply::from_included(&t);
            pages.receive(&reply)?;
            let decoded = exec::parse_stream(relative, &reply.body)?;
            if decoded.is_empty() {
                return Err(resp(relative, "empty response page"));
            }
            values.extend(decoded);
            pages.advance(&reply, Flow::Follow)?;
        }
        Ok(values)
    }

    pub async fn issue_comments_raw(&self, repo: &str, number: u64) -> Result<Vec<Value>> {
        let path = format!(
            "repos/{}/issues/{number}/comments?per_page=100",
            self.full(repo)
        );
        Ok(exec::flatten(self.get_pages(&path).await?))
    }

    pub async fn pull_reviews_raw(&self, repo: &str, number: u64) -> Result<Vec<Value>> {
        let path = format!(
            "repos/{}/pulls/{number}/reviews?per_page=100",
            self.full(repo)
        );
        Ok(exec::flatten(self.get_pages(&path).await?))
    }

    async fn read_bounded(&self, relative: &str, max: usize) -> Result<String> {
        self.gh
            .read_bounded_page_with_token(
                &self.endpoint(relative),
                false,
                max,
                self.read_token.as_deref(),
            )
            .await
    }

    async fn read_bounded_pages(&self, relative: &str, max: usize) -> Result<String> {
        let api_base = self.api_base();
        let in_scope = |n: &str| {
            if continuation_in_scope(api_base, n) {
                Ok(())
            } else {
                Err(invalid("invalid next page for bounded GitHub response"))
            }
        };
        let transport = exec::GhTransport::with_token(self.gh, self.read_token.as_deref());
        exec::read_bounded_pages(&transport, self.endpoint(relative), max, &in_scope).await
    }

    pub(super) async fn intake_list(&self, repo: &str, suffix: &str) -> Result<Vec<Value>> {
        let path = format!("repos/{}/issues{suffix}", self.full(repo));
        let pages: Vec<Vec<Value>> = self.bounded_pages(&path).await?;
        Ok(pages.into_iter().flatten().collect())
    }

    /// Every page of a bounded paginated read, each as returned.
    async fn bounded_value_pages(&self, relative: &str, max: usize) -> Result<Vec<Value>> {
        let body = self.read_bounded_pages(relative, max).await?;
        exec::parse_stream(relative, &body)
    }

    async fn bounded_pages<T: DeserializeOwned>(&self, relative: &str) -> Result<Vec<T>> {
        let body = self.read_bounded_pages(relative, 32 * 1024 * 1024).await?;
        serde_json::Deserializer::from_str(&body)
            .into_iter()
            .collect::<std::result::Result<_, _>>()
            .map_err(|_| resp("stack history", "malformed GitHub page"))
    }
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

#[derive(Deserialize)]
struct CommitRef {
    sha: String,
}

#[derive(Deserialize)]
struct OpenPrNode {
    number: u64,
    head: CommitRef,
}

#[derive(Deserialize)]
struct CommitComparison {
    ahead_by: u64,
    commits: Vec<CommitRef>,
}

#[derive(Deserialize)]
struct RestRepository {
    #[serde(alias = "nameWithOwner")]
    full_name: String,
}

#[derive(Deserialize)]
struct LinkedIssueNode {
    number: u64,
    repository: RestRepository,
}

#[derive(Deserialize)]
struct RestHead {
    sha: String,
    #[serde(rename = "ref")]
    branch: String,
    repo: Option<RestRepository>,
}

#[derive(Deserialize)]
struct RestBase {
    sha: String,
    #[serde(rename = "ref")]
    branch: String,
    repo: RestRepository,
}

#[derive(Deserialize)]
struct RestPull {
    head: RestHead,
    base: RestBase,
    changed_files: usize,
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct RestChangedFile {
    filename: String,
    previous_filename: Option<String>,
    status: String,
    additions: u64,
    deletions: u64,
}

#[derive(Deserialize)]
struct RestComparison {
    files: Vec<RestChangedFile>,
}

#[derive(Deserialize)]
struct RestIssue {
    number: u64,
    labels: Vec<Label>,
    pull_request: Option<Value>,
    repository_url: String,
}

#[derive(Deserialize)]
struct LabelActor {
    login: String,
}

#[derive(Deserialize)]
struct LabelEvent {
    id: u64,
    created_at: DateTime<Utc>,
    actor: Option<LabelActor>,
}

fn issue_repo_from_url_for<'a>(api_base: &str, url: &'a str) -> Result<&'a str> {
    let prefix = format!("{}/repos/", api_base.trim_end_matches('/'));
    if let Some(repo) = url.strip_prefix(&prefix)
        && let Some((owner, name)) = repo.split_once('/')
        && hgl_ai_proto::build::check_repo(owner).is_ok()
        && hgl_ai_proto::build::check_repo(name).is_ok()
    {
        return Ok(repo);
    }
    Err(invalid("invalid GitHub issue repository"))
}

fn parse_linked_issues(nodes: &Value) -> Result<Vec<IssueRef>> {
    Ok(decode::<Vec<LinkedIssueNode>>("linked issues", nodes)?
        .into_iter()
        .map(|issue| IssueRef::new(issue.repository.full_name, issue.number))
        .collect())
}

fn parse_review_state(state: Option<&str>) -> ReviewState {
    match state {
        Some("APPROVED") => ReviewState::Approved,
        Some("CHANGES_REQUESTED") => ReviewState::ChangesRequested,
        Some("DISMISSED") => ReviewState::Dismissed,
        _ => ReviewState::Other,
    }
}

fn parse_pull_review(v: &Value) -> PullReview {
    PullReview {
        dismissal: None,
        updated_at: v
            .get("submitted_at")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|at| at.timestamp()),
        published_at: v
            .get("submitted_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        id: v.get("id").and_then(Value::as_u64).unwrap_or(0),
        author: v
            .pointer("/user/login")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        state: parse_review_state(v.get("state").and_then(Value::as_str)),
        commit: v
            .get("commit_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        body: v
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

fn merge_status(v: &Value) -> String {
    v.get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn merge_detail<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get("details")
        .and_then(|d| d.get(k))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn merge_request_id(v: &Value) -> Option<&str> {
    merge_detail(v, "uuid")
        .filter(|id| id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn safe_merge_status(v: &Value) -> &'static str {
    match merge_status(v).as_str() {
        "pending" => "pending",
        "failed" => "failed",
        _ => "unknown status",
    }
}

pub fn merge_failure_reason(v: &Value) -> String {
    let code = ["reason_code", "code", "error_code", "reason"]
        .into_iter()
        .find_map(|key| match &v["details"][key] {
            Value::String(s) if !s.trim().is_empty() => {
                Some(hgl_ai_proto::redact::single_line(s.trim(), 48))
            }
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
    let message = merge_detail(v, "message")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut why = FAILED.to_owned();
    if let Some(code) = code {
        why.push_str(&format!(" [{code}]"));
    }
    if let Some(message) = message {
        why.push_str(": ");
        why.push_str(&hgl_ai_proto::redact::single_line(
            message,
            SHOWN - why.len(),
        ));
    }
    why
}

fn terminal_merge(v: &Value, uuid: Option<&str>, polled: bool) -> Option<Merge> {
    let pending = |why: String| Merge::Pending {
        uuid: uuid.map(String::from),
        why,
        stop: None,
    };
    match merge_status(v).as_str() {
        "merged" => Some(Merge::Merged {
            uuid: uuid.map(String::from),
        }),
        "failed" => {
            let why = merge_failure_reason(v);
            Some(match uuid {
                Some(u) => Merge::Failed {
                    uuid: u.to_string(),
                    why,
                    polled,
                },
                None => pending(format!("{why}, with no id to tie it to the request")),
            })
        }
        "enqueued" => Some(pending(
            "added to a merge queue, not merged directly; it may still merge".into(),
        )),
        _ => None,
    }
}

fn landing_refusal(out: &exec::Output, message: &str) -> Result<Merge> {
    if exec::is_rate_limit_text(&out.stderr) || exec::is_rate_limit_text(&out.stdout) {
        return Err(Error::RateLimited("controller landing request".into()));
    }
    if exec::is_auth_text(&out.stderr) || exec::is_auth_text(&out.stdout) {
        return Err(Error::Auth(
            "merge needs the merge token (see docs/install-profiles.md#auto-land-owner-setup)"
                .into(),
        ));
    }
    Ok(Merge::Refused {
        why: message.into(),
        stop: None,
    })
}

fn stop_of(e: &Error) -> Option<Stop> {
    match e {
        Error::Auth(_) => Some(Stop::Auth("landing credentials refused".into())),
        Error::RateLimited(_) => Some(Stop::RateLimited("landing request".into())),
        Error::Unsupported(op) => Some(Stop::Unsupported(op.clone())),
        _ => None,
    }
}

impl<G: Gh> Forge for GithubForge<'_, G> {
    fn git_read_token(&self) -> Option<&str> {
        self.read_token
            .as_deref()
            .or_else(|| self.gh.git_read_token())
    }

    fn commit_url(&self, repo: &str, head: &str) -> String {
        if self.web_base().is_empty() {
            String::new()
        } else {
            format!("{}/{}/commit/{head}", self.web_base(), self.full(repo))
        }
    }

    fn check_url(&self, repo: &str, head: &str, check: &CheckRun) -> String {
        if self.web_base().is_empty() {
            String::new()
        } else if check.commit_status || check.id == 0 {
            self.commit_url(repo, head)
        } else {
            format!("{}/{}/runs/{}", self.web_base(), self.full(repo), check.id)
        }
    }

    fn pr_files_url(&self, repo: &str, number: u64) -> String {
        if self.web_base().is_empty() {
            String::new()
        } else {
            format!(
                "{}/{}/pull/{number}/files",
                self.web_base(),
                self.full(repo)
            )
        }
    }

    async fn fetch_pr(&self, repo: &str, number: u64) -> Result<PullRequest> {
        let pr = parse_pr(
            &self
                .get_with_status(&format!("repos/{}/pulls/{number}", self.full(repo)))
                .await?,
        )?;
        if pr.number != number {
            return Err(resp(
                "pull request",
                &format!("read #{number}, got #{}", pr.number),
            ));
        }
        Ok(pr)
    }

    /// Without `mergeable_state` and the other merge fields: a forge behind a GitHub-shaped
    /// API (Forgejo, through the fleet's `gh` stand-in) does not send them (hgl-ai#1215).
    async fn pull_source(&self, repo: &str, number: u64) -> Result<super::PullSource> {
        let source = parse_pull_source(
            &self
                .get(&format!("repos/{}/pulls/{number}", self.full(repo)))
                .await?,
        )?;
        if source.number != number {
            return Err(resp(
                "pull request",
                &format!("read #{number}, got #{}", source.number),
            ));
        }
        Ok(source)
    }

    /// Without GitHub's merge-state fields, so a forge behind a GitHub-shaped API answers it.
    async fn land_pull(&self, repo: &str, number: u64) -> Result<super::LandPull> {
        let path = format!("repos/{}/pulls/{number}", self.full(repo));
        let text = self.read_bounded(&path, 1 << 20).await?;
        let raw: Value =
            serde_json::from_str(&text).map_err(|_| invalid("invalid pull request response"))?;
        let pr = super::parse_land_pull(&raw)?;
        if pr.number != number {
            return Err(invalid("a pull request read answered for another number"));
        }
        Ok(pr)
    }

    async fn pull_times(&self, repo: &str, number: u64) -> Result<super::PullTimes> {
        let path = format!("repos/{}/pulls/{number}", self.full(repo));
        super::pull_times::parse(&self.get(&path).await?, number)
    }

    async fn main_head(&self, repo: &str) -> Result<String> {
        let v = self
            .get_with_status(&format!("repos/{}/git/ref/heads/main", self.full(repo)))
            .await?;
        v.pointer("/object/sha")
            .and_then(Value::as_str)
            .filter(|sha| hgl_ai_proto::check_head(sha).is_ok())
            .map(String::from)
            .ok_or_else(|| resp("git/ref/heads/main", "no object.sha of 40 hex"))
    }

    async fn main_head_if_present(&self, repo: &str) -> Result<Option<String>> {
        match self.main_head(repo).await {
            Ok(sha) => Ok(Some(sha)),
            Err(e) if exec::is_not_found(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn landing_main_head(&self, repo: &str) -> Result<String> {
        let reference = self
            .read_bounded(
                &format!("repos/{}/git/ref/heads/main", self.full(repo)),
                64 * 1024,
            )
            .await?;
        let reference: Value =
            serde_json::from_str(&reference).map_err(|_| invalid("unreadable main reference"))?;
        reference
            .pointer("/object/sha")
            .and_then(Value::as_str)
            .filter(|sha| hgl_ai_proto::check_head(sha).is_ok())
            .map(str::to_owned)
            .ok_or_else(|| invalid("unreadable main reference"))
    }

    async fn commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        let commit = self
            .get(&format!("repos/{}/git/commits/{sha}", self.full(repo)))
            .await?;
        parse_commit_parents(&commit, "git/commits")
    }

    async fn commit_meta(&self, repo: &str, sha: &str) -> Result<Option<CommitMeta>> {
        let path = format!("repos/{}/git/commits/{sha}", self.full(repo));
        let raw = match self.read_bounded(&path, 256 * 1024).await {
            Err(Error::BoundedReadNotFound) => return Ok(None),
            other => other?,
        };
        let commit: Value =
            serde_json::from_str(&raw).map_err(|_| invalid("unreadable branch update commit"))?;
        let parents = parse_commit_parents(&commit, "git/commits")?;
        Ok(Some(CommitMeta {
            sha: commit["sha"].as_str().unwrap_or_default().to_owned(),
            tree: commit["tree"]["sha"].as_str().map(str::to_owned),
            parents,
        }))
    }

    async fn commits_behind(&self, repo: &str, head: &str, base: &str) -> Result<u64> {
        let v = self
            .get(&format!(
                "repos/{}/compare/{head}...{base}",
                self.full(repo)
            ))
            .await?;
        v.get("ahead_by")
            .and_then(Value::as_u64)
            .ok_or_else(|| resp("compare", "no ahead_by"))
    }

    async fn compare_files(&self, repo: &str, base: &str, head: &str) -> Result<Vec<String>> {
        let parsed = compare_files(
            &self
                .get(&format!(
                    "repos/{}/compare/{base}...{head}",
                    self.full(repo)
                ))
                .await?,
        )?;
        if !parsed.whole {
            return Err(Error::IncompleteComparison(
                "comparison reached GitHub's 300-file limit".into(),
            ));
        }
        Ok(parsed.files)
    }

    async fn compare_changes(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<ChangedPath>> {
        let url = format!(
            "repos/{}/compare/{base}...{head}?per_page=1",
            self.full(repo)
        );
        let raw = match self.read_bounded(&url, 1024 * 1024).await {
            Err(Error::ResponseTooLarge) => {
                return Err(Error::IncompleteComparison(
                    "comparison exceeded response size limit".into(),
                ));
            }
            other => other?,
        };
        let comparison: Value =
            serde_json::from_str(&raw).map_err(|_| resp("comparison", "invalid JSON"))?;
        let list = comparison
            .get("files")
            .and_then(Value::as_array)
            .ok_or_else(|| resp("comparison", "no files list"))?;
        if list.len() >= COMPARE_FILE_LIMIT {
            return Err(Error::IncompleteComparison(
                "comparison reached GitHub's 300-file limit".into(),
            ));
        }
        let mut files = Vec::with_capacity(list.len());
        for f in list {
            if !f.is_object() {
                return Err(resp("comparison", "malformed file entry"));
            }
            let path = f
                .get("filename")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| resp("comparison", "missing or empty filename"))?
                .to_owned();
            let previous_path = match f.get("previous_filename") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err(resp("comparison", "malformed previous_filename")),
            };
            let status = f
                .get("status")
                .and_then(Value::as_str)
                .ok_or_else(|| resp("comparison", "missing or malformed status"))?
                .to_owned();
            files.push(ChangedPath {
                path,
                previous_path,
                status,
            });
        }
        Ok(files)
    }

    /// GitHub's comparison with its patches: complete when the pull request's own base is
    /// `base` and the files are its `changed_files`, or, against a newer `base`, below the
    /// comparison's 300-file limit. Whether each patch is whole is the reader's check.
    async fn pull_patches(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<Vec<super::FilePatch>> {
        #[derive(Deserialize)]
        struct Comparison {
            files: Vec<File>,
        }
        #[derive(Deserialize)]
        struct File {
            filename: String,
            previous_filename: Option<String>,
            patch: Option<String>,
            additions: u64,
            deletions: u64,
        }
        const MAX: usize = 512 * 1024;
        let full = self.full(repo);
        let pull = self
            .read_bounded(&format!("repos/{full}/pulls/{number}"), MAX)
            .await?;
        let pull: Value =
            serde_json::from_str(&pull).map_err(|_| resp("pull request", "invalid JSON"))?;
        let at = |p: &str| pull.pointer(p).and_then(Value::as_str);
        if !at("/head/sha").is_some_and(|h| h.eq_ignore_ascii_case(head)) {
            return Err(resp(
                "comparison",
                "the pull request is not at the requested head",
            ));
        }
        let changed = pull
            .get("changed_files")
            .and_then(Value::as_u64)
            .ok_or_else(|| resp("pull request", "no changed_files"))?;
        let own_base = at("/base/sha").is_some_and(|b| b.eq_ignore_ascii_case(base));
        let compare = format!("repos/{full}/compare/{base}...{head}?per_page=1");
        let Comparison { files } = serde_json::from_str(&self.read_bounded(&compare, MAX).await?)
            .map_err(|_| resp("comparison", "invalid JSON"))?;
        let whole = if own_base {
            files.len() as u64 == changed
        } else {
            files.len() < COMPARE_FILE_LIMIT
        };
        if !whole {
            return Err(Error::IncompleteComparison(
                "the comparison does not list every changed file".into(),
            ));
        }
        Ok(files
            .into_iter()
            .map(|f| super::FilePatch {
                path: f.filename,
                previous_path: f.previous_filename,
                patch: f.patch,
                additions: f.additions,
                deletions: f.deletions,
            })
            .collect())
    }

    async fn pull_diff_stats(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<Vec<DiffFileStat>> {
        let compare = format!(
            "repos/{}/compare/{base}...{head}?per_page=1",
            self.full(repo)
        );
        let RestComparison { files } = decode("comparison", &self.get(&compare).await?)?;
        let expected_files = self
            .tier_pr_counts
            .lock()
            .expect("tier_pr_counts poisoned")
            .get(&(repo.to_owned(), number))
            .filter(|c| c.base_sha == base && c.head_sha == head)
            .map(|c| c.changed_files);
        if files.len() >= COMPARE_FILE_LIMIT
            && expected_files.is_none_or(|expected| files.len() != expected)
        {
            return Err(Error::TierComparisonLimit);
        }
        if let Some(expected) = expected_files
            && files.len() != expected
        {
            return Err(invalid(format!(
                "{repo} #{number} has an incomplete comparison at {head} ({} of {expected} files)",
                files.len(),
            )));
        }
        Ok(files
            .into_iter()
            .map(|f| DiffFileStat {
                path: f.filename,
                previous_path: f.previous_filename,
                status: f.status,
                additions: f.additions,
                deletions: f.deletions,
            })
            .collect())
    }

    async fn pr_files(&self, repo: &str, number: u64) -> Result<Vec<PrFile>> {
        let pages = self
            .get_pages(&format!(
                "repos/{}/pulls/{number}/files?per_page=100",
                self.full(repo)
            ))
            .await?;
        parse_pr_files_pages(&pages)
    }

    async fn pr_diff(&self, repo: &str, number: u64) -> Result<String> {
        let scoped = self.scoped_gh();
        exec::get_raw(
            &scoped,
            &self.endpoint(&format!("repos/{}/pulls/{number}", self.full(repo))),
            "application/vnd.github.v3.diff",
        )
        .await
    }

    async fn open_pr_heads(&self, repo: &str) -> Result<Vec<OpenPrHead>> {
        let path = format!("repos/{}/pulls?state=open&per_page=100", self.full(repo));
        let pages = self.bounded_pages::<Vec<OpenPrNode>>(&path).await?;
        if pages.is_empty() {
            return Err(resp("open PRs", "missing page"));
        }
        let mut out = Vec::new();
        for pr in pages.into_iter().flatten() {
            if pr.number == 0 {
                return Err(resp("open PRs", "invalid number"));
            }
            out.push(OpenPrHead {
                number: pr.number,
                head: pr.head.sha,
            });
        }
        Ok(out)
    }

    async fn unlanded_commits(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<BTreeSet<String>> {
        let path = format!(
            "repos/{}/compare/{base}...{head}?per_page=100",
            self.full(repo)
        );
        let mut commits = BTreeSet::new();
        let mut total = None;
        for page in self.bounded_pages::<CommitComparison>(&path).await? {
            if total
                .replace(page.ahead_by)
                .is_some_and(|previous| previous != page.ahead_by)
            {
                return Err(resp("compare", "inconsistent commit counts"));
            }
            for commit in page.commits {
                hgl_ai_proto::check_head(&commit.sha)
                    .map_err(|_| resp("compare", "invalid commit ID"))?;
                commits.insert(commit.sha);
            }
        }
        if total != Some(commits.len() as u64) || (!commits.is_empty() && !commits.contains(head)) {
            return Err(resp("compare", "incomplete commit history"));
        }
        Ok(commits)
    }

    async fn is_ancestor(&self, repo: &str, ancestor: &str, descendant: &str) -> Result<bool> {
        let compare = match self
            .get(&format!(
                "repos/{}/compare/{ancestor}...{descendant}?per_page=1",
                self.full(repo)
            ))
            .await
        {
            Ok(v) => v,
            Err(e) if exec::is_not_found(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        match compare["status"].as_str() {
            Some("ahead" | "identical") => Ok(true),
            Some("behind" | "diverged") => Ok(false),
            _ => Err(resp("review base comparison", "unknown ancestry")),
        }
    }

    async fn review_threads(&self, repo: &str, number: u64) -> Result<Vec<ReviewThread>> {
        let scoped = self.scoped_gh();
        let vars = [
            ("owner", self.owner().to_owned()),
            ("name", repo.to_owned()),
        ];
        let query = THREADS_QUERY.replace("NUMBER", &number.to_string());
        let endpoint = self.graphql_endpoint()?;
        let pages = exec::graphql_at(&scoped, &endpoint, &query, &vars, true).await?;
        parse_review_threads_for(&pages, self.web_base(), &self.full(repo), number)
    }

    async fn commit_checks(&self, repo: &str, head: &str) -> Result<Vec<CheckRun>> {
        let r = self.full(repo);
        let safe_error = |e| match e {
            Error::Command { .. }
            | Error::Response { .. }
            | Error::Auth(_)
            | Error::RateLimited(_) => redacted_gh_error("could not read hosted checks")(e),
            other => other,
        };
        let pages = self
            .bounded_value_pages(
                &format!("repos/{r}/commits/{head}/check-runs?per_page=100&filter=all"),
                CHECKS_MAX,
            )
            .await
            .map_err(safe_error)?;
        // Checks at `head` are checks of `head`: every run and status page must name it; one
        // naming another commit, or none, is refused.
        if pages.iter().any(|page| {
            page["check_runs"].as_array().is_some_and(|runs| {
                runs.iter().any(|run| {
                    !run["head_sha"]
                        .as_str()
                        .is_some_and(|sha| sha.eq_ignore_ascii_case(head))
                })
            })
        }) {
            return Err(resp("check runs", "a check run of another commit"));
        }
        let mut checks = parse_latest_checks_pages(&pages).map_err(safe_error)?;
        let status_pages = self
            .bounded_value_pages(
                &format!("repos/{r}/commits/{head}/status?per_page=100"),
                CHECKS_MAX,
            )
            .await
            .map_err(safe_error)?;
        // A page that reports statuses must name `head`; any page naming another commit is
        // refused. An empty page without a SHA contributes nothing to attribute.
        if status_pages.iter().any(|page| match page["sha"].as_str() {
            Some(sha) => !sha.eq_ignore_ascii_case(head),
            None => page["statuses"].as_array().is_none_or(|s| !s.is_empty()),
        }) {
            return Err(resp("commit status", "a status page of another commit"));
        }
        checks.extend(parse_commit_statuses_pages(&status_pages).map_err(safe_error)?);
        Ok(checks)
    }

    async fn closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        let scoped = self.scoped_gh();
        let args = [
            ("owner", self.owner().to_owned()),
            ("name", repo.to_owned()),
        ];
        let query = CLOSING_ISSUES.replace("PR_NUMBER", &number.to_string());
        let endpoint = self.graphql_endpoint()?;
        let pages = exec::graphql_at(&scoped, &endpoint, &query, &args, true).await?;
        if pages.is_empty() {
            return Err(resp("linked issues", "missing GraphQL page"));
        }
        let mut out = Vec::new();
        for (idx, page) in pages.iter().enumerate() {
            let linked = page
                .pointer("/data/repository/pullRequest/closingIssuesReferences")
                .filter(|v| v.is_object())
                .ok_or_else(|| resp("linked issues", "missing closingIssuesReferences object"))?;
            let has_next = linked
                .pointer("/pageInfo/hasNextPage")
                .and_then(Value::as_bool)
                .ok_or_else(|| resp("linked issues", "missing closingIssuesReferences.pageInfo"))?;
            if has_next && idx + 1 == pages.len() {
                return Err(resp(
                    "linked issues",
                    "incomplete closing issues pagination",
                ));
            }
            let issues = linked.get("nodes").unwrap_or(&Value::Null);
            out.extend(parse_linked_issues(issues)?);
        }
        Ok(out)
    }

    async fn verified_closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        let scoped = self.scoped_gh();
        let args = [
            ("owner", self.owner().to_owned()),
            ("name", repo.to_owned()),
        ];
        let query = CLOSING_ISSUES.replace("PR_NUMBER", &number.to_string());
        let endpoint = self.graphql_endpoint()?;
        let pages = exec::graphql_at(&scoped, &endpoint, &query, &args, true)
            .await
            .map_err(redacted_gh_error(
                "reading closing issues for the owner gate",
            ))?;
        if pages.is_empty() {
            return Err(invalid("missing closing issues for the owner gate"));
        }
        let mut out = Vec::new();
        for (idx, page) in pages.iter().enumerate() {
            let linked = page
                .pointer("/data/repository/pullRequest/closingIssuesReferences")
                .filter(|v| v.is_object())
                .ok_or_else(|| invalid("missing closing issues for the owner gate"))?;
            let has_next = linked
                .pointer("/pageInfo/hasNextPage")
                .and_then(Value::as_bool)
                .ok_or_else(|| invalid("unreadable closing-issue pagination for the owner gate"))?;
            if has_next && idx + 1 == pages.len() {
                return Err(invalid(
                    "incomplete closing-issue pagination for the owner gate",
                ));
            }
            out.extend(
                parse_linked_issues(linked.get("nodes").unwrap_or(&Value::Null)).map_err(
                    redacted_gh_error("reading closing issues for the owner gate"),
                )?,
            );
        }
        Ok(out)
    }

    async fn issue_labels(&self, issue: &IssueRef) -> Result<Option<Vec<String>>> {
        let path = format!(
            "repos/{}/issues/{}/labels?per_page=100",
            issue.full_repo, issue.number
        );
        let text = match self.read_bounded_pages(&path, 1024 * 1024).await {
            Err(Error::BoundedReadNotFound) => return Ok(None),
            other => other?,
        };
        let pages = exec::parse_stream("issue labels", &text)?;
        if pages.is_empty() {
            return Err(invalid("missing issue labels page"));
        }
        let mut labels = Vec::new();
        for page in pages {
            let found = serde_json::from_value::<Vec<Label>>(page)
                .map_err(|_| invalid("unreadable issue labels"))?;
            labels.extend(found.into_iter().map(|label| label.name));
        }
        Ok(Some(labels))
    }

    async fn tier_issue(&self, issue: &IssueRef) -> Result<Option<TierIssue>> {
        let path = format!("repos/{}/issues/{}", issue.full_repo, issue.number);
        let value = match self.get(&path).await {
            Ok(v) => v,
            Err(e) if exec::is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let parsed: RestIssue = decode(&path, &value)?;
        let returned_repo =
            issue_repo_from_url_for(self.api_base(), &parsed.repository_url)?.to_owned();
        Ok(Some(TierIssue {
            full_repo: returned_repo,
            number: parsed.number,
            labels: parsed.labels.into_iter().map(|l| l.name).collect(),
            is_pull_request: parsed.pull_request.is_some(),
        }))
    }

    async fn label_history(
        &self,
        issue: &IssueRef,
        target_label: &str,
    ) -> Result<Vec<LabelHistoryEntry>> {
        let endpoint = format!(
            "repos/{}/issues/{}/events?per_page=100",
            issue.full_repo, issue.number
        );
        let pages = self
            .get_pages(&endpoint)
            .await
            .map_err(super::landing_read_error)?;
        if pages.is_empty() {
            return Err(invalid("missing GitHub issue events page"));
        }
        let mut entries = Vec::new();
        for page in pages {
            let events = page
                .as_array()
                .ok_or_else(|| invalid("invalid GitHub issue events page"))?;
            for value in events {
                let event = value
                    .get("event")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("invalid GitHub issue event"))?;
                let action = match event {
                    "labeled" => LabelAction::Added,
                    "unlabeled" => LabelAction::Removed,
                    _ => continue,
                };
                let label = value
                    .pointer("/label/name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("GitHub label event has no label name"))?;
                if !label.eq_ignore_ascii_case(target_label) {
                    continue;
                }
                let change: LabelEvent = LabelEvent::deserialize(value)
                    .map_err(|_| invalid("invalid GitHub risk-high event"))?;
                entries.push(LabelHistoryEntry {
                    id: change.id,
                    action,
                    label: label.to_owned(),
                    actor: change.actor.map(|a| a.login),
                    at: change.created_at,
                });
            }
        }
        Ok(entries)
    }

    async fn tier_pull(&self, repo: &str, number: u64) -> Result<TierPullSnapshot> {
        let path = format!("repos/{}/pulls/{number}", self.full(repo));
        let raw = self.get(&path).await?;
        let pr: RestPull = decode(&path, &raw)?;
        self.tier_pr_counts
            .lock()
            .expect("tier_pr_counts poisoned")
            .insert(
                (repo.to_owned(), number),
                TierPrCount {
                    base_sha: pr.base.sha.clone(),
                    head_sha: pr.head.sha.clone(),
                    changed_files: pr.changed_files,
                },
            );
        Ok(TierPullSnapshot {
            head_sha: pr.head.sha,
            head_branch: pr.head.branch,
            head_repo: pr.head.repo.map(|r| r.full_name),
            base_sha: pr.base.sha,
            base_branch: pr.base.branch,
            base_repo: pr.base.repo.full_name,
            changed_files: pr.changed_files,
            labels: pr.labels.into_iter().map(|l| l.name).collect(),
            author: raw["user"]["login"].as_str().map(str::to_owned),
            number: raw["number"].as_u64(),
            open: raw["state"].as_str().map(|s| s == "open"),
            draft: raw["draft"].as_bool(),
            landing_pr: parse_pr(&raw).ok(),
        })
    }

    async fn is_version_only_bump(
        &self,
        repo: &str,
        base: &str,
        head: &str,
        branch: &str,
    ) -> Result<bool> {
        let api = self.endpoint(&format!("repos/{}", self.full(repo)));
        let scoped = self.scoped_gh();
        super::version_only::version_only_at(&scoped, &api, repo, base, head, branch).await
    }

    async fn is_closed_issue(&self, repo: &str, number: u64) -> Result<bool> {
        let issue = self
            .get(&format!("repos/{}/issues/{number}", self.full(repo)))
            .await?;
        Ok(issue.get("state").and_then(Value::as_str) == Some("closed")
            && issue.get("pull_request").is_none())
    }

    async fn issue_comments(&self, repo: &str, number: u64) -> Result<Vec<Comment>> {
        let pages = self
            .get_pages(&format!(
                "repos/{}/issues/{number}/comments?per_page=100",
                self.full(repo)
            ))
            .await?;
        if pages.is_empty() || !pages.iter().all(Value::is_array) {
            return Err(resp("issue comments", "malformed issue comments page"));
        }
        let list = exec::flatten(pages);
        Ok(list.iter().map(Comment::from_rest).collect())
    }

    /// The review record's reads as they were before the port: the same calls, and the same
    /// refusal for a page that does not read.
    async fn review_activity(
        &self,
        repo: &str,
        number: u64,
        reviews: bool,
    ) -> Result<ReviewActivity> {
        let full = self.full(repo);
        let comments = format!("repos/{full}/issues/{number}/comments?per_page=100");
        let review_path = format!("repos/{full}/pulls/{number}/reviews?per_page=100");
        let (comments, reviews) = tokio::try_join!(
            reads::review_list(self.gh, &comments, "PR comments"),
            async {
                if reviews {
                    reads::review_list(self.gh, &review_path, "PR reviews").await
                } else {
                    Ok(Vec::new())
                }
            },
        )?;
        let text = |v: &Value, p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_owned);
        Ok(ReviewActivity {
            comments: comments.iter().map(Comment::from_rest).collect(),
            reviews: reviews
                .iter()
                .map(|r| ReviewEvent {
                    author: text(r, "/user/login").unwrap_or_default(),
                    commit: text(r, "/commit_id"),
                    submitted_at: text(r, "/submitted_at"),
                })
                .collect(),
        })
    }

    async fn post_comment(&self, repo: &str, number: u64, body: &str) -> Result<()> {
        let path = format!("repos/{}/issues/{number}/comments", self.full(repo));
        self.write_json("POST", &path, &serde_json::json!({"body": body}))
            .await?;
        Ok(())
    }

    async fn update_branch(&self, repo: &str, number: u64, expected_head: &str) -> Result<()> {
        let scoped = self.scoped_gh();
        let path = self.endpoint(&format!(
            "repos/{}/pulls/{number}/update-branch",
            self.full(repo)
        ));
        exec::write(
            &scoped,
            "PUT",
            &path,
            &[("expected_head_sha", expected_head)],
        )
        .await?;
        Ok(())
    }

    async fn owner_reviews(
        &self,
        target: &LandingTarget,
        _with_publication_times: bool,
    ) -> Result<Vec<PullReview>> {
        let reviews = self.read_owner_reviews(target).await?;
        // Filter out GitHub's own landing-gate approval reviews so callers only observe
        // genuine owner sign-offs and `ChangesRequested` blocks.
        Ok(reviews
            .into_iter()
            .filter(|r| r.body != APPROVAL_BODY)
            .collect())
    }

    async fn landing_pull(&self, target: &LandingTarget) -> Result<LandingPullSnapshot> {
        let relative = format!("repos/{}/pulls/{}", target.full, target.number);
        let current = self.read_bounded(&relative, 512 * 1024).await?;
        let pr: Value =
            serde_json::from_str(&current).map_err(|_| invalid("unreadable landing target"))?;
        Ok(LandingPullSnapshot {
            held: super::types::pull_held(&pr)?,
            number: pr["number"].as_u64().unwrap_or(0),
            open: pr["state"] == "open",
            draft: pr["draft"] != false,
            base: pr["base"]["ref"].as_str().unwrap_or_default().to_owned(),
            head: pr["head"]["sha"].as_str().unwrap_or_default().to_owned(),
        })
    }

    async fn landing_merge_ready(
        &self,
        repo: &str,
        pr: &PullRequest,
        main: &str,
        head: &str,
    ) -> Result<bool> {
        let Some(test_merge) = pr.merge_commit.as_deref() else {
            return Ok(false);
        };
        hgl_ai_proto::check_head(test_merge)?;
        let Some(commit) = self.commit_meta(repo, test_merge).await? else {
            return Ok(false);
        };
        if !commit
            .parents
            .iter()
            .all(|p| hgl_ai_proto::check_head(p).is_ok())
        {
            return Ok(false);
        }
        Ok(matches!(
            commit.parents.as_slice(),
            [base, topic] if base == main && topic == head
        ))
    }

    async fn merge_at_head<C: LandingChecks>(
        &self,
        target: &LandingTarget,
        main: &str,
        guard: Guard<'_>,
        checks: &C,
    ) -> Result<(Submission, LandingAttempt)> {
        let held = || {
            Submission::new(Asked::Done(Merge::Refused {
                why: super::LANDING_HOLD.into(),
                stop: None,
            }))
        };
        let approval_id = match self.owner_review_for_landing(target).await? {
            GithubOwnerReview::ChangesRequested => {
                return Ok((
                    Submission::new(Asked::Done(Merge::Refused {
                        why: "owner has requested changes on this pull request".into(),
                        stop: None,
                    })),
                    LandingAttempt::default(),
                ));
            }
            GithubOwnerReview::Approved(id) => id,
            GithubOwnerReview::Needed => {
                if self.confirm_target(target, main, guard, None).await?.held {
                    return Ok((held(), LandingAttempt::default()));
                }
                match self.approve_landing_raw(target).await? {
                    GithubApprovalOutcome::Refused { why } => {
                        return Ok((
                            Submission::new(Asked::Done(Merge::Refused { why, stop: None })),
                            LandingAttempt::default(),
                        ));
                    }
                    GithubApprovalOutcome::Approved(review) => {
                        if !review_approved(&review, target) {
                            return Err(invalid(
                                "forge did not confirm the owner's approval at the requested head",
                            ));
                        }
                        if review.id == 0 {
                            return Err(invalid("missing landing approval ID"));
                        }
                        Some(review.id)
                    }
                }
            }
        };
        if let Some(why) = checks.check_stack().await? {
            if let Some(id) = approval_id {
                self.dismiss_stale_guarded(target, guard, id).await?;
            }
            return Ok((
                Submission::new(Asked::Done(Merge::Refused { why, stop: None })),
                LandingAttempt::default(),
            ));
        }
        let attempt = LandingAttempt(approval_id.map(|id| id.to_string()));
        if self
            .confirm_target(target, main, guard, approval_id)
            .await?
            .held
        {
            return Ok((held(), attempt));
        }
        if let Some(why) = checks.check_automatic().await? {
            return Ok((
                Submission::new(Asked::Done(Merge::Refused { why, stop: None })),
                attempt,
            ));
        }
        checks.check_review().await?;
        checks.before_dispatch(None).await?;
        let asked = self.submit_merge_raw(target).await?;
        Ok((asked, attempt))
    }

    async fn finish_landing(
        &self,
        target: &LandingTarget,
        guard: Guard<'_>,
        attempt: LandingAttempt,
        result: &Merge,
    ) -> Result<()> {
        if !matches!(result, Merge::Merged { .. })
            && let Some(id) = attempt.0.as_deref().and_then(|s| s.parse::<u64>().ok())
        {
            self.read_target(target, guard, Some(id)).await?;
        }
        Ok(())
    }

    async fn poll_merge(&self, repo: &str, number: u64, request_id: &str) -> Result<MergePoll> {
        let poll = format!(
            "repos/{}/pulls/{number}/merge-async/{request_id}",
            self.full(repo)
        );
        let v = match self.get(&poll).await {
            Ok(v) => v,
            Err(e)
                if crate::guard::not_github(&e)
                    || matches!(e, Error::Auth(_) | Error::RateLimited(_)) =>
            {
                return Err(e);
            }
            Err(e) => {
                let detail = exec::http_status(&e.to_string())
                    .map(|c| format!("status unreadable (HTTP {c})"))
                    .unwrap_or_else(|| "status unreadable".into());
                return Ok(MergePoll::Retryable { detail });
            }
        };
        Ok(match terminal_merge(&v, Some(request_id), true) {
            Some(done) => MergePoll::Done(done),
            None => MergePoll::InProgress {
                status: safe_merge_status(&v).into(),
            },
        })
    }

    async fn open_pull_evidence(&self, repo: &str) -> Result<Vec<super::OpenPullEvidence>> {
        let endpoint = self.graphql_endpoint()?;
        round::train_pulls(
            &self.scoped_gh(),
            &endpoint,
            self.owner(),
            repo,
            self.reserve,
        )
        .await
    }

    async fn head_commit(&self, repo: &str, sha: &str) -> Result<Option<super::HeadCommit>> {
        let endpoint = self.graphql_endpoint()?;
        round::commit_evidence(&self.scoped_gh(), &endpoint, self.owner(), repo, sha).await
    }

    async fn issue(&self, repo: &str, number: u64) -> Result<Option<super::IssueSummary>> {
        reads::issue(self, repo, number).await
    }

    async fn branch_pulls(
        &self,
        repo: &str,
        branch: &str,
        which: super::BranchPulls,
    ) -> Result<Vec<super::BranchPull>> {
        reads::branch_pulls(self, repo, branch, which).await
    }

    async fn open_pulls(&self, repo: &str) -> Result<Vec<super::OpenPull>> {
        reads::open_pulls(self, repo).await
    }

    async fn comment_records(&self, repo: &str, number: u64) -> Result<Vec<super::CommentRecord>> {
        reads::comment_records(self, repo, number).await
    }

    async fn pull_identity(&self, repo: &str, number: u64) -> Result<super::PullIdentity> {
        reads::pull_identity(self, repo, number).await
    }

    async fn merged_pulls_holding(&self, repo: &str, sha: &str) -> Result<Vec<super::MergedPull>> {
        reads::merged_pulls_holding(self, repo, sha).await
    }

    async fn gitlink(&self, repo: &str, path: &str, rev: &str) -> Result<Option<String>> {
        reads::gitlink(self, repo, path, rev).await
    }

    async fn paths_at(&self, repo: &str, rev: &str) -> Result<Vec<String>> {
        hgl_ai_proto::check_head(rev)?;
        let api = self.endpoint(&format!("repos/{}", self.full(repo)));
        let tree = super::version_only::tree(&self.scoped_gh(), &api, rev).await?;
        let files = tree.into_iter().filter(|(_, node)| node.kind != "tree");
        Ok(files.map(|(path, _)| path).collect())
    }

    async fn file_at(&self, repo: &str, path: &str, rev: &str) -> Result<Option<super::RepoFile>> {
        reads::file_at(self, repo, path, rev).await
    }

    /// The reads the landed configuration made before the port (#926), bounds unchanged.
    async fn config_main_head(&self, repo: &str) -> Result<String> {
        let path = format!("repos/{}/git/ref/heads/main", self.full(repo));
        let response = self.read_bounded(&path, super::CONFIG_MAIN_MAX).await?;
        let reference: Value = serde_json::from_str(&response)
            .map_err(|_| invalid("invalid GitHub main reference response"))?;
        reference["object"]["sha"]
            .as_str()
            .filter(|sha| hgl_ai_proto::check_head(sha).is_ok())
            .map(str::to_owned)
            .ok_or_else(|| invalid("GitHub main reference has no valid commit"))
    }

    async fn config_commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        let path = format!("repos/{}/git/commits/{sha}", self.full(repo));
        let response = self.read_bounded(&path, super::CONFIG_COMMIT_MAX).await?;
        let commit: Value = serde_json::from_str(&response)
            .map_err(|_| invalid("invalid GitHub merge commit response"))?;
        parse_commit_parents(&commit, "git/commits")
    }

    async fn moved_past(&self, repo: &str, merge: &str, tip: &str) -> Result<bool> {
        reads::moved_past(self, repo, merge, tip).await
    }

    async fn inline_comments(&self, repo: &str, number: u64) -> Result<Vec<super::InlineComment>> {
        reads::inline_comments(self, repo, number).await
    }
}

#[cfg_attr(any(test, feature = "test-util"), derive(Debug, PartialEq))]
pub enum GithubOwnerReview {
    Needed,
    ChangesRequested,
    Approved(Option<u64>),
}

enum GithubApprovalOutcome {
    Approved(PullReview),
    Refused { why: String },
}

fn review_by_owner(review: &PullReview, target: &LandingTarget) -> bool {
    review.author.eq_ignore_ascii_case(&target.owner)
}

fn review_approved(review: &PullReview, target: &LandingTarget) -> bool {
    review.state == ReviewState::Approved
        && review.commit.as_deref() == Some(target.head.as_str())
        && review_by_owner(review, target)
}

impl<G: Gh> GithubForge<'_, G> {
    /// Decisive owner reviews on `target`, newest first (including gate approvals).
    async fn read_owner_reviews(&self, target: &LandingTarget) -> Result<Vec<PullReview>> {
        let relative = format!(
            "repos/{}/pulls/{}/reviews?per_page=100",
            target.full, target.number
        );
        let text = self.read_bounded_pages(&relative, 8 * 1024 * 1024).await?;
        let pages = exec::parse_stream("approval reviews", &text)?;
        if pages.is_empty() || !pages.iter().all(Value::is_array) {
            return Err(invalid("unreadable approval reviews"));
        }
        Ok(exec::flatten(pages)
            .into_iter()
            .rev()
            .map(|r| parse_pull_review(&r))
            .filter(|r| {
                r.author.eq_ignore_ascii_case(&target.owner)
                    && matches!(
                        r.state,
                        ReviewState::Approved
                            | ReviewState::Dismissed
                            | ReviewState::ChangesRequested
                    )
            })
            .collect())
    }

    pub async fn owner_review_for_landing(
        &self,
        target: &LandingTarget,
    ) -> Result<GithubOwnerReview> {
        let latest = self.read_owner_reviews(target).await?.into_iter().next();
        Ok(match latest.as_ref() {
            Some(r) if r.state == ReviewState::ChangesRequested => {
                GithubOwnerReview::ChangesRequested
            }
            Some(r) if review_approved(r, target) => {
                GithubOwnerReview::Approved((r.id > 0 && r.body == APPROVAL_BODY).then_some(r.id))
            }
            _ => GithubOwnerReview::Needed,
        })
    }

    async fn read_review_raw(&self, target: &LandingTarget, review_id: u64) -> Result<PullReview> {
        let relative = format!(
            "repos/{}/pulls/{}/reviews/{review_id}",
            target.full, target.number
        );
        let review = self.read_bounded(&relative, 256 * 1024).await?;
        let r: Value =
            serde_json::from_str(&review).map_err(|_| invalid("unreadable stale approval"))?;
        Ok(parse_pull_review(&r))
    }

    async fn approve_landing_raw(&self, target: &LandingTarget) -> Result<GithubApprovalOutcome> {
        let request = self.merge_request_of(target)?;
        let out = self
            .gh
            .landing_write(&request, LandingWrite::Approve)
            .await?;
        if !out.ok {
            let refused = landing_refusal(&out, "GitHub refused the landing approval")?;
            let Merge::Refused { why, .. } = refused else {
                unreachable!("landing_refusal returns Merge::Refused");
            };
            return Ok(GithubApprovalOutcome::Refused { why });
        }
        let review: Value = serde_json::from_str(&out.stdout)
            .map_err(|_| invalid("unreadable landing approval"))?;
        Ok(GithubApprovalOutcome::Approved(parse_pull_review(&review)))
    }

    async fn dismiss_landing_approval_raw(
        &self,
        target: &LandingTarget,
        review_id: u64,
    ) -> Result<Option<PullReview>> {
        let request = self.merge_request_of(target)?;
        let out = self
            .gh
            .landing_write(&request, LandingWrite::Dismiss(review_id))
            .await?;
        if !out.ok {
            return Ok(None);
        }
        Ok(serde_json::from_str::<Value>(&out.stdout)
            .ok()
            .map(|r| parse_pull_review(&r)))
    }

    async fn dismiss_stale(
        &self,
        target: &LandingTarget,
        guard: Guard<'_>,
        id: u64,
        check_hold_before_reads: bool,
    ) -> Result<()> {
        if check_hold_before_reads {
            guard.check("reading the landing target").await?;
        }
        let r = self.read_review_raw(target, id).await?;
        if r.id != id
            || !review_by_owner(&r, target)
            || r.commit.as_deref() != Some(target.head.as_str())
            || r.body != APPROVAL_BODY
        {
            return Err(invalid("could not confirm stale landing approval"));
        }
        if r.state == ReviewState::Dismissed {
            return Ok(());
        }
        if !review_approved(&r, target) {
            return Err(invalid("unexpected stale landing approval state"));
        }
        guard
            .confirm_lock("dismissing stale landing approval")
            .await?;
        if check_hold_before_reads {
            guard.check("writing the gated landing").await?;
        }
        let dismissed = |r: &PullReview| {
            r.id == id
                && review_by_owner(r, target)
                && r.commit.as_deref() == Some(target.head.as_str())
                && r.state == ReviewState::Dismissed
        };
        if let Some(review) = self.dismiss_landing_approval_raw(target, id).await?
            && dismissed(&review)
        {
            return Ok(());
        }
        if check_hold_before_reads {
            guard.check("reading the landing target").await?;
        }
        let readback = self.read_review_raw(target, id).await?;
        if !dismissed(&readback) {
            return Err(invalid(
                "could not confirm dismissal of stale landing approval",
            ));
        }
        Ok(())
    }

    async fn dismiss_stale_guarded(
        &self,
        target: &LandingTarget,
        guard: Guard<'_>,
        id: u64,
    ) -> Result<()> {
        self.dismiss_stale(target, guard, id, true).await
    }

    async fn read_target(
        &self,
        target: &LandingTarget,
        guard: Guard<'_>,
        approval_id: Option<u64>,
    ) -> Result<LandingPullSnapshot> {
        let pr = self.landing_pull(target).await?;
        if pr.number == target.number
            && hgl_ai_proto::check_head(&pr.head).is_ok()
            && pr.head != target.head
            && let Some(id) = approval_id
        {
            self.dismiss_stale(target, guard, id, false).await?;
        }
        Ok(pr)
    }

    async fn confirm_target(
        &self,
        target: &LandingTarget,
        main: &str,
        guard: Guard<'_>,
        approval_id: Option<u64>,
    ) -> Result<LandingPullSnapshot> {
        guard.check_hold("confirming the landing target").await?;
        let pr = self.read_target(target, guard, approval_id).await?;
        if pr.number != target.number
            || !pr.open
            || pr.draft
            || pr.base != "main"
            || pr.head != target.head
        {
            return Err(invalid("pull request or main changed after the gate"));
        }
        if self.landing_main_head(&target.repo).await? != main {
            return Err(invalid("pull request or main changed after the gate"));
        }
        guard
            .confirm_lock("approving or merging the gated head")
            .await?;
        Ok(pr)
    }

    pub async fn submit_merge_raw(&self, target: &LandingTarget) -> Result<Submission> {
        let request = self.merge_request_of(target)?;
        let head = target.head.as_str();
        let done = |m| {
            Ok(Submission {
                asked: Asked::Done(m),
                failure: None,
            })
        };
        let out = match self.gh.landing_write(&request, LandingWrite::Merge).await {
            Ok(out) => out,
            Err(e) if crate::guard::not_github(&e) || matches!(e, Error::Auth(_)) => return Err(e),
            Err(e) => {
                return done(Merge::NoAnswer {
                    why: "controller merge request got no answer".into(),
                    stop: stop_of(&e),
                });
            }
        };
        let answer: Option<Value> = serde_json::from_str(out.stdout.trim()).ok();
        let code = (!out.ok).then(|| exec::http_status(&out.stderr)).flatten();
        let answered_4xx = code.is_some_and(|c| (400..500).contains(&c));
        let v = match answer {
            Some(v) if out.ok => v,
            Some(v) if code == Some(409) && merge_detail(&v, "uuid").is_some() => {
                let sha = merge_detail(&v, "expected_head_sha").unwrap_or("");
                let method = merge_detail(&v, "merge_method").unwrap_or("");
                if sha != head
                    || method != "merge"
                    || merge_detail(&v, "merge_action") != Some("direct_merge")
                    || v["details"].get("bypass_rules").is_some_and(|v| v != false)
                {
                    return done(Merge::Refused {
                        why: "another merge request is pending with different landing options"
                            .into(),
                        stop: None,
                    });
                }
                let Some(id) = merge_request_id(&v).map(String::from) else {
                    return done(Merge::Pending {
                        uuid: None,
                        why: "already pending with no details.uuid suitable for polling".into(),
                        stop: None,
                    });
                };
                return Ok(Submission {
                    asked: Asked::Accepted {
                        uuid: id,
                        last: "pending (already requested)".into(),
                    },
                    failure: None,
                });
            }
            _ if !out.ok => {
                let why = code
                    .map(|c| format!("controller merge request: HTTP {c}"))
                    .unwrap_or_else(|| "controller merge request failed".into());
                let stop = match landing_refusal(&out, &why) {
                    Err(e) => stop_of(&e),
                    _ if code == Some(429) => Some(Stop::RateLimited(why.clone())),
                    _ => None,
                };
                return done(if answered_4xx {
                    Merge::Refused { why, stop }
                } else {
                    Merge::NoAnswer { why, stop }
                });
            }
            _ => {
                return done(Merge::Pending {
                    uuid: None,
                    why: "accepted, the answer is not JSON".into(),
                    stop: None,
                });
            }
        };
        let id = merge_request_id(&v).map(String::from);
        if out.ok && merge_status(&v).is_empty() {
            return done(Merge::Pending {
                uuid: id,
                why: "accepted with no status".into(),
                stop: None,
            });
        }
        if merge_status(&v) == "failed" {
            let why = merge_failure_reason(&v);
            let asked = match id {
                Some(uuid) => Asked::Accepted {
                    uuid,
                    last: why.clone(),
                },
                None => Asked::Done(Merge::Pending {
                    uuid: None,
                    why: format!("{why}, with no id to tie it to the request"),
                    stop: None,
                }),
            };
            return Ok(Submission {
                asked,
                failure: Some(why),
            });
        }
        if let Some(end) = terminal_merge(&v, id.as_deref(), false) {
            return done(end);
        }
        let Some(id) = id else {
            return done(Merge::Pending {
                uuid: None,
                why: "accepted with no details.uuid suitable for polling".into(),
                stop: None,
            });
        };
        Ok(Submission {
            asked: Asked::Accepted {
                uuid: id,
                last: safe_merge_status(&v).into(),
            },
            failure: None,
        })
    }
}
