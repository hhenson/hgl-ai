//! GitHub adapter implementing [`Forge`] over the existing [`Gh`] executor (FORGE-2).
//!
//! All GitHub REST paths, GraphQL queries, pagination loops, response schemas, and
//! GitHub web URLs live here.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

use crate::bot::Comment;
use crate::exec::{self, Gh, LandingWrite, MergeRequest};
use crate::merge::{Asked, FAILED, Merge, Stop, Submission};
use crate::{Error, Result, invalid, redacted_gh_error};

use super::{
    ApprovalOutcome, ChangedFile, ChangedFiles, CheckRun, CommitMeta, FileList, Forge, IssueRef,
    LabelAction, LabelHistoryEntry, LandingPullSnapshot, LandingTarget, MergePoll, OpenPrHead,
    PrFile, PullRequest, PullReview, ReviewState, ReviewThread, ReviewThreadComment, TierIssue,
    TierPullSnapshot,
};

/// GitHub's first comparison page lists at most this many files.
pub const COMPARE_FILE_LIMIT: usize = 300;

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
        merge_commit,
        url: s(&["html_url"]).unwrap_or_default(),
        review_tier: crate::review_record::label_tier(v),
        merged_at: s(&["merged_at"])
            .as_deref()
            .and_then(crate::table::parse_time),
    })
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
    }
    let whole = files.len() < COMPARE_FILE_LIMIT;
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

/// A direct merge at the reviewed commit, subject to repository rules.
pub fn merge_body(head: &str) -> Value {
    serde_json::json!({
        "sha": head,
        "merge_method": "merge",
        "merge_action": "direct_merge",
    })
}

/// Parse paginated GraphQL `reviewThreads` responses into [`ReviewThread`]s.
pub(crate) fn parse_review_threads(
    pages: &[Value],
    full_repo: &str,
    number: u64,
) -> Vec<ReviewThread> {
    let pr_url = format!("https://github.com/{full_repo}/pull/{number}");
    let mut out = Vec::new();
    for thread in pages
        .iter()
        .filter_map(|p| p.pointer("/data/repository/pullRequest/reviewThreads/nodes"))
        .filter_map(Value::as_array)
        .flatten()
    {
        let Some(resolved) = thread["isResolved"].as_bool() else {
            continue;
        };
        let first_comment = thread.pointer("/comments/nodes/0").map(|comment| {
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
            let discussion_url = comment["url"]
                .as_str()
                .and_then(|url| url.rsplit_once("#discussion_r"))
                .and_then(|(_, id)| id.parse::<u64>().ok())
                .map(|id| format!("{pr_url}#discussion_r{id}"));
            ReviewThreadComment {
                author,
                author_is_bot,
                body,
                commit,
                discussion_url,
            }
        });
        out.push(ReviewThread {
            resolved,
            first_comment,
        });
    }
    out
}

/// Bounded read of `repos/{full}/git/ref/heads/main`.
pub async fn current_main<G: Gh>(gh: &G, full: &str) -> Result<String> {
    let reference = gh
        .read_bounded(
            &format!("repos/{full}/git/ref/heads/main"),
            false,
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

/// GitHub adapter over any [`Gh`] executor (real CLI, `ReadOnly`, `Checked`, or scripted `FakeGh`).
pub struct GithubForge<'a, G> {
    gh: &'a G,
    owner: String,
}

impl<'a, G> GithubForge<'a, G> {
    pub fn new(gh: &'a G, owner: &str) -> Self {
        Self {
            gh,
            owner: owner.to_owned(),
        }
    }

    fn full(&self, repo: &str) -> String {
        format!("{}/{repo}", self.owner)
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

async fn bounded_pages<T: DeserializeOwned>(gh: &impl Gh, path: &str) -> Result<Vec<T>> {
    let body = gh.read_bounded(path, true, 32 * 1024 * 1024).await?;
    serde_json::Deserializer::from_str(&body)
        .into_iter()
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| resp("stack history", "malformed GitHub page"))
}

fn issue_repo_from_url(url: &str) -> Result<&str> {
    if let Some(repo) = url.strip_prefix("https://api.github.com/repos/")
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

fn merge_request_of(target: &LandingTarget) -> Result<MergeRequest> {
    MergeRequest::new(&target.full, target.number, &target.head)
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

pub(crate) fn merge_failure_reason(v: &Value) -> String {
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
        _ => None,
    }
}

impl<G: Gh> Forge for GithubForge<'_, G> {
    fn git_read_token(&self) -> Option<&str> {
        self.gh.git_read_token()
    }

    fn commit_url(&self, repo: &str, head: &str) -> String {
        format!("https://github.com/{}/commit/{head}", self.full(repo))
    }

    fn check_url(&self, repo: &str, head: &str, check: &CheckRun) -> String {
        if check.commit_status || check.id == 0 {
            self.commit_url(repo, head)
        } else {
            format!("https://github.com/{}/runs/{}", self.full(repo), check.id)
        }
    }

    fn pr_files_url(&self, repo: &str, number: u64) -> String {
        format!("https://github.com/{}/pull/{number}/files", self.full(repo))
    }

    async fn fetch_pr(&self, repo: &str, number: u64) -> Result<PullRequest> {
        let pr = parse_pr(
            &exec::get(
                self.gh,
                &format!("repos/{}/pulls/{number}", self.full(repo)),
            )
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

    async fn main_head(&self, repo: &str) -> Result<String> {
        let v = exec::get(
            self.gh,
            &format!("repos/{}/git/ref/heads/main", self.full(repo)),
        )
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
        current_main(self.gh, &self.full(repo)).await
    }

    async fn commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        let commit = exec::get(
            self.gh,
            &format!("repos/{}/git/commits/{sha}", self.full(repo)),
        )
        .await?;
        Ok(commit["parents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|parent| parent["sha"].as_str().map(String::from))
            .collect())
    }

    async fn commit_meta(&self, repo: &str, sha: &str) -> Result<Option<CommitMeta>> {
        let path = format!("repos/{}/git/commits/{sha}", self.full(repo));
        let raw = match self.gh.read_bounded(&path, false, 256 * 1024).await {
            Err(Error::BoundedReadNotFound) => return Ok(None),
            other => other?,
        };
        let commit: Value =
            serde_json::from_str(&raw).map_err(|_| invalid("unreadable branch update commit"))?;
        let parents = commit["parents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|parent| parent["sha"].as_str().map(String::from))
            .collect();
        Ok(Some(CommitMeta {
            sha: commit["sha"].as_str().unwrap_or_default().to_owned(),
            tree: commit["tree"]["sha"].as_str().map(str::to_owned),
            parents,
        }))
    }

    async fn commits_behind(&self, repo: &str, head: &str, base: &str) -> Result<u64> {
        let v = exec::get(
            self.gh,
            &format!("repos/{}/compare/{head}...{base}", self.full(repo)),
        )
        .await?;
        v.get("ahead_by")
            .and_then(Value::as_u64)
            .ok_or_else(|| resp("compare", "no ahead_by"))
    }

    async fn compare_files(&self, repo: &str, base: &str, head: &str) -> Result<FileList> {
        compare_files(
            &exec::get(
                self.gh,
                &format!("repos/{}/compare/{base}...{head}", self.full(repo)),
            )
            .await?,
        )
    }

    async fn compare_changes(&self, repo: &str, base: &str, head: &str) -> Result<ChangedFiles> {
        let url = format!(
            "repos/{}/compare/{base}...{head}?per_page=1",
            self.full(repo)
        );
        let raw = match self.gh.read_bounded(&url, false, 1024 * 1024).await {
            Err(Error::ResponseTooLarge) => {
                return Ok(ChangedFiles {
                    files: Vec::new(),
                    complete: false,
                });
            }
            other => other?,
        };
        let comparison: Value =
            serde_json::from_str(&raw).map_err(|_| resp("comparison", "invalid JSON"))?;
        let list = comparison["files"]
            .as_array()
            .ok_or_else(|| resp("comparison", "no files list"))?;
        let complete = list.len() < COMPARE_FILE_LIMIT;
        let files = list
            .iter()
            .map(|f| ChangedFile {
                path: f["filename"].as_str().unwrap_or_default().to_owned(),
                previous_path: f["previous_filename"].as_str().map(str::to_owned),
                status: f["status"].as_str().unwrap_or_default().to_owned(),
                additions: f["additions"].as_u64().unwrap_or(0),
                deletions: f["deletions"].as_u64().unwrap_or(0),
            })
            .collect();
        Ok(ChangedFiles { files, complete })
    }

    async fn compare_diff_stats(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<ChangedFile>> {
        let compare = format!(
            "repos/{}/compare/{base}...{head}?per_page=1",
            self.full(repo)
        );
        let RestComparison { files } = decode("comparison", &exec::get(self.gh, &compare).await?)?;
        Ok(files
            .into_iter()
            .map(|f| ChangedFile {
                path: f.filename,
                previous_path: f.previous_filename,
                status: f.status,
                additions: f.additions,
                deletions: f.deletions,
            })
            .collect())
    }

    async fn pr_files(&self, repo: &str, number: u64) -> Result<Vec<PrFile>> {
        Ok(pr_files(
            &exec::get_list(
                self.gh,
                &format!(
                    "repos/{}/pulls/{number}/files?per_page=100",
                    self.full(repo)
                ),
            )
            .await?,
        ))
    }

    async fn pr_diff(&self, repo: &str, number: u64) -> Result<String> {
        exec::get_raw(
            self.gh,
            &format!("repos/{}/pulls/{number}", self.full(repo)),
            "application/vnd.github.v3.diff",
        )
        .await
    }

    async fn open_pr_heads(&self, repo: &str) -> Result<Vec<OpenPrHead>> {
        let path = format!("repos/{}/pulls?state=open&per_page=100", self.full(repo));
        let pages = bounded_pages::<Vec<OpenPrNode>>(self.gh, &path).await?;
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
        for page in bounded_pages::<CommitComparison>(self.gh, &path).await? {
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
        let compare = match exec::get(
            self.gh,
            &format!(
                "repos/{}/compare/{ancestor}...{descendant}?per_page=1",
                self.full(repo)
            ),
        )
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
        let vars = [("owner", self.owner.clone()), ("name", repo.to_owned())];
        let query = THREADS_QUERY.replace("NUMBER", &number.to_string());
        let pages = exec::graphql(self.gh, &query, &vars, true).await?;
        Ok(parse_review_threads(&pages, &self.full(repo), number))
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
        let pages = exec::get_pages(
            self.gh,
            &format!("repos/{r}/commits/{head}/check-runs?per_page=100&filter=all"),
        )
        .await
        .map_err(safe_error)?;
        let mut checks = latest_checks(&pages);
        let status = exec::get(
            self.gh,
            &format!("repos/{r}/commits/{head}/status?per_page=100"),
        )
        .await
        .map_err(safe_error)?;
        checks.extend(commit_statuses(&status));
        Ok(checks)
    }

    async fn closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        let args = [("owner", self.owner.clone()), ("name", repo.to_owned())];
        let query = CLOSING_ISSUES.replace("PR_NUMBER", &number.to_string());
        let pages = exec::graphql(self.gh, &query, &args, true).await?;
        let mut out = Vec::new();
        for page in pages {
            let issues = page
                .pointer("/data/repository/pullRequest/closingIssuesReferences/nodes")
                .unwrap_or(&Value::Null);
            out.extend(parse_linked_issues(issues)?);
        }
        Ok(out)
    }

    async fn verified_closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        let args = [("owner", self.owner.clone()), ("name", repo.to_owned())];
        let query = CLOSING_ISSUES.replace("PR_NUMBER", &number.to_string());
        let pages =
            exec::graphql(self.gh, &query, &args, true)
                .await
                .map_err(redacted_gh_error(
                    "reading closing issues for the owner gate",
                ))?;
        let mut out = Vec::new();
        for page in pages {
            let linked = page
                .pointer("/data/repository/pullRequest/closingIssuesReferences")
                .ok_or_else(|| invalid("missing closing issues for the owner gate"))?;
            if linked
                .pointer("/pageInfo/hasNextPage")
                .and_then(Value::as_bool)
                .is_none()
            {
                return Err(invalid(
                    "unreadable closing-issue pagination for the owner gate",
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
        let text = match self.gh.read_bounded(&path, true, 1024 * 1024).await {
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
        let value = match exec::get(self.gh, &path).await {
            Ok(v) => v,
            Err(e) if exec::is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let parsed: RestIssue = decode(&path, &value)?;
        let returned_repo = issue_repo_from_url(&parsed.repository_url)?.to_owned();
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
        let pages = exec::get_pages(self.gh, &endpoint)
            .await
            .map_err(crate::tier::landing_read_error)?;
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
        let raw = exec::get(self.gh, &path).await?;
        let pr: RestPull = decode(&path, &raw)?;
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
        crate::bump::version_only(self.gh, &self.full(repo), repo, base, head, branch).await
    }

    async fn is_closed_issue(&self, repo: &str, number: u64) -> Result<bool> {
        let issue = exec::get(
            self.gh,
            &format!("repos/{}/issues/{number}", self.full(repo)),
        )
        .await?;
        Ok(issue.get("state").and_then(Value::as_str) == Some("closed")
            && issue.get("pull_request").is_none())
    }

    async fn issue_comments(&self, repo: &str, number: u64) -> Result<Vec<Comment>> {
        let list = exec::get_list(
            self.gh,
            &format!(
                "repos/{}/issues/{number}/comments?per_page=100",
                self.full(repo)
            ),
        )
        .await?;
        Ok(list.iter().map(Comment::from_rest).collect())
    }

    async fn post_comment(&self, repo: &str, number: u64, body: &str) -> Result<()> {
        let path = format!("repos/{}/issues/{number}/comments", self.full(repo));
        exec::write(self.gh, "POST", &path, &[("body", body)]).await?;
        Ok(())
    }

    async fn update_branch(&self, repo: &str, number: u64, expected_head: &str) -> Result<()> {
        let path = format!("repos/{}/pulls/{number}/update-branch", self.full(repo));
        exec::write(
            self.gh,
            "PUT",
            &path,
            &[("expected_head_sha", expected_head)],
        )
        .await?;
        Ok(())
    }

    async fn latest_owner_review(&self, target: &LandingTarget) -> Result<Option<PullReview>> {
        let request = merge_request_of(target)?;
        let text = self
            .gh
            .read_bounded(
                &format!("{}/reviews?per_page=100", request.pull),
                true,
                8 * 1024 * 1024,
            )
            .await?;
        let pages = exec::parse_stream("approval reviews", &text)?;
        if pages.is_empty() || !pages.iter().all(Value::is_array) {
            return Err(invalid("unreadable approval reviews"));
        }
        Ok(exec::flatten(pages)
            .into_iter()
            .rev()
            .map(|r| parse_pull_review(&r))
            .find(|r| {
                r.author.eq_ignore_ascii_case(&target.owner)
                    && matches!(
                        r.state,
                        ReviewState::Approved
                            | ReviewState::Dismissed
                            | ReviewState::ChangesRequested
                    )
            }))
    }

    async fn landing_pull(&self, target: &LandingTarget) -> Result<LandingPullSnapshot> {
        let request = merge_request_of(target)?;
        let current = self
            .gh
            .read_bounded(&request.pull, false, 512 * 1024)
            .await?;
        let pr: Value =
            serde_json::from_str(&current).map_err(|_| invalid("unreadable landing target"))?;
        Ok(LandingPullSnapshot {
            number: pr["number"].as_u64().unwrap_or(0),
            open: pr["state"] == "open",
            draft: pr["draft"] != false,
            base: pr["base"]["ref"].as_str().unwrap_or_default().to_owned(),
            head: pr["head"]["sha"].as_str().unwrap_or_default().to_owned(),
        })
    }

    async fn read_review(&self, target: &LandingTarget, review_id: u64) -> Result<PullReview> {
        let request = merge_request_of(target)?;
        let path = format!("{}/reviews/{review_id}", request.pull);
        let review = self.gh.read_bounded(&path, false, 256 * 1024).await?;
        let r: Value =
            serde_json::from_str(&review).map_err(|_| invalid("unreadable stale approval"))?;
        Ok(parse_pull_review(&r))
    }

    async fn approve_landing(&self, target: &LandingTarget) -> Result<ApprovalOutcome> {
        let request = merge_request_of(target)?;
        let out = self
            .gh
            .landing_write(&request, LandingWrite::Approve)
            .await?;
        if !out.ok {
            let refused = landing_refusal(&out, "GitHub refused the landing approval")?;
            let Merge::Refused { why, .. } = refused else {
                unreachable!("landing_refusal returns Merge::Refused");
            };
            return Ok(ApprovalOutcome::Refused { why });
        }
        let review: Value = serde_json::from_str(&out.stdout)
            .map_err(|_| invalid("unreadable landing approval"))?;
        Ok(ApprovalOutcome::Approved(parse_pull_review(&review)))
    }

    async fn dismiss_landing_approval(
        &self,
        target: &LandingTarget,
        review_id: u64,
    ) -> Result<Option<PullReview>> {
        let request = merge_request_of(target)?;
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

    async fn submit_merge(&self, target: &LandingTarget) -> Result<Submission> {
        let request = merge_request_of(target)?;
        let head = target.head.as_str();
        let done = |m| {
            Ok(Submission {
                asked: Asked::Done(m),
                failure: None,
            })
        };
        let out = match self.gh.landing_write(&request, LandingWrite::Merge).await {
            Ok(out) => out,
            // Stopped by the check before the call: not sent.
            // Or the guard's hub read failed: not sent either.
            Err(e) if crate::guard::not_github(&e) || matches!(e, Error::Auth(_)) => return Err(e),
            // `gh` did not start, or gave no answer in time: the request may have left.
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
            // HTTP 409: a merge request is already pending; its uuid and options are the body.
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
                // Ours, pending: polled for its result, never decided from this body.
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
                    // EOF, a timeout, 5xx, no status or an unclear one: the request may be in.
                    Merge::NoAnswer { why, stop }
                });
            }
            // Accepted (a success) without an answer to read: GitHub may be merging it.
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
        // A success that says `failed` with an id: the request was accepted as that id, and
        // only a poll of it says it failed (row 6; row 2 is a 4xx only: r5's finding 8 on #257).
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

    async fn poll_merge(&self, repo: &str, number: u64, request_id: &str) -> Result<MergePoll> {
        let poll = format!(
            "repos/{}/pulls/{number}/merge-async/{request_id}",
            self.full(repo)
        );
        let v = exec::get(self.gh, &poll).await?;
        Ok(match terminal_merge(&v, Some(request_id), true) {
            Some(done) => MergePoll::Done(done),
            None => MergePoll::InProgress {
                status: safe_merge_status(&v).into(),
            },
        })
    }
}
