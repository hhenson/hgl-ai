//! Forgejo provider implementing [`Forge`] over Forgejo's REST API with a role token
//! (FORGE-2, slice 3a: the read entries).
//!
//! This is a provider, not an adapter of GitHub's calls: it answers each entry by its own
//! means and owns its paging and limits. Every list is complete or an error: a page that
//! fails, a missing or inconsistent `X-Total-Count`, an item count that differs from it, a
//! repeated item, or a continuation outside the configured API base refuses the read.
//!
//! Where Forgejo's API has no direct answer:
//! - Comparisons (`compare_files`, `compare_changes`) are computed from the merge base (the
//!   unique best common ancestor, found from `commits?sha=HEAD&not=BASE`) and two complete
//!   recursive tree listings. Renames appear as a removal and an addition; line counts are
//!   not part of the answer.
//! - Review threads are the conversations of the pull request's code comments (one per file
//!   and line). Their resolution is the provider's own record in the hub (FORGE-5,
//!   [`findings`]), opened when a thread is first seen and closed only by
//!   `resolve_review_thread`; without the hub every thread is reported unresolved.
//! - Closing issues are those Forgejo itself closes on merge: the last close or reopen
//!   action it recorded from the pull request on each referenced issue's timeline.
//! - Line counts (`pull_diff_stats`) are answered only for the pull request's own diff
//!   (the requested comparison has its merge base; architect ruling A on #832). Forgejo's
//!   per-file counts there are histogram counts, so Git's default counts are established
//!   file by file (`default_counts`, r5 5948) or the comparison is incomplete.
//!
//! Writes (slice 3b) are in `forgejo/write.rs`; landing (slice 3c: the merge made and staged
//! by the lander, `main` moved at the exact base and head) in `forgejo/land.rs`. The Git
//! data writes Forgejo's API lacks (a merge into a branch, a gitlink commit) return
//! [`Error::Unsupported`] with the entry's name, as does `poll_merge`: a landing here is
//! finished when `merge_at_head` answers, never accepted for later.

pub mod adaptor;
mod bump;
pub mod findings;
mod fleet;
mod land;
mod merge_event;
mod numstat;
pub use fleet::ForgejoFleet;
mod reads;
pub mod release_back;
mod write;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock};

use base64::Engine as _;
use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::Value;
use sha1::Digest as _;

use crate::exec;
use crate::{Error, Result, invalid};

use super::http::{self, Reply, Request, Transport};
use super::version_only::{Node as TreeNode, VersionReader};
use super::{
    ChangedPath, CheckRun, Comment, CommitMeta, DiffFileStat, FilePatch, Forge, IssueRef,
    LabelAction, LabelHistoryEntry, LandingAttempt, LandingChecks, LandingPullSnapshot,
    LandingTarget, LineCountBound, MergePoll, OpenPrHead, PrFile, PullRequest, PullReview,
    ResolvedRepo, ReviewActivity, ReviewDismissal, ReviewEvent, ReviewState, ReviewThread,
    ReviewThreadComment, RoleCredential, Submission, TierDiff, TierDiffFile, TierIssue,
    TierPullSnapshot,
};
use crate::guard::Guard;

/// Forgejo's default work-in-progress prefix: a pull request so titled is a draft. Writes add
/// it; [`parse_pr`] takes it off again.
const DRAFT_PREFIX: &str = "WIP: ";
/// Items asked for per page (Forgejo's default `MAX_RESPONSE_ITEMS`).
const PAGE_LIMIT: usize = 50;
/// Entries asked for per tree page.
const TREE_PAGE: usize = 1000;
/// Largest JSON reply read for one page or object.
const MAX_JSON: usize = 8 << 20;
/// Largest total of one paged list.
const MAX_LIST: usize = 64 << 20;
/// Largest pull request diff read.
const MAX_DIFF: usize = 64 << 20;
/// Most boundary commits examined when finding a merge base.
const MAX_BOUNDARY: usize = 16;
/// Most issues a pull request may reference before its closing set is refused.
const MAX_REFERENCES: usize = 64;
/// Bounds for counting default Git lines from blobs (r5 5948): changed files, and total and
/// per-file blob bytes.
const MAX_STATS_FILES: usize = 100;
const MAX_STATS_BYTES: usize = 16 << 20;
const MAX_BLOB: usize = 4 << 20;

fn resp(what: &str, msg: &str) -> Error {
    Error::Response {
        what: what.into(),
        msg: msg.into(),
    }
}

fn not_found(what: &str) -> Error {
    resp(what, "HTTP 404 not found")
}

/// A read's status: `Ok(true)` for 200, `Ok(false)` for 404, an error for any other.
fn read_status(what: &str, reply: &Reply) -> Result<bool> {
    match reply.status {
        200 => Ok(true),
        404 => Ok(false),
        401 | 403 => Err(Error::Auth(format!(
            "the forge refused the read credential for {what} (HTTP {})",
            reply.status
        ))),
        429 => Err(Error::RateLimited(format!("forge {what}"))),
        status => Err(resp(what, &format!("HTTP {status}"))),
    }
}

fn incomplete(msg: &str) -> Error {
    Error::IncompleteComparison(msg.into())
}

/// Format untrusted file paths for an `IncompleteComparison` refusal (PC-4: bounded,
/// single-line, and redacted).
fn format_unknown_paths(files: &[TierDiffFile], indices: &[usize]) -> String {
    use hgl_ai_proto::redact::single_line;
    const MAX_SHOWN: usize = 5;
    const MAX_PATH_LEN: usize = 80;
    let shown: Vec<String> = indices
        .iter()
        .take(MAX_SHOWN)
        .map(|&i| single_line(&files[i].path, MAX_PATH_LEN))
        .collect();
    if indices.len() > MAX_SHOWN {
        format!("{}, +{} more", shown.join(", "), indices.len() - MAX_SHOWN)
    } else {
        shown.join(", ")
    }
}

/// `name` as Git writes a path that needs quoting (`quote_c_style`): in double quotes, with
/// `"`, `\` and control characters escaped, and bytes past ASCII as octal escapes when
/// `octal` (`core.quotePath`, Git's default) or kept as they are. `None` when Git writes
/// it plain.
fn git_quoted(name: &str, octal: bool) -> Option<String> {
    let needs = |c: char| {
        matches!(c, '"' | '\\' | '\u{7f}') || (c as u32) < 0x20 || (octal && !c.is_ascii())
    };
    if !name.chars().any(needs) {
        return None;
    }
    let mut out = String::from("\"");
    for c in name.chars() {
        match c {
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{b}' => out.push_str("\\v"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if needs(c) => {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    out.push_str(&format!("\\{b:03o}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    Some(out)
}

/// The ways a diff header can name `prefix` + `path`: plain, or quoted as Git quotes it with
/// `core.quotePath` on or off.
fn header_names(prefix: &str, path: &str) -> Vec<String> {
    let name = format!("{prefix}{path}");
    let mut names = vec![name.clone()];
    for octal in [true, false] {
        if let Some(q) = git_quoted(&name, octal)
            && !names.contains(&q)
        {
            names.push(q);
        }
    }
    names
}

/// The old and new line counts a hunk header (`@@ -a,b +c,d @@ ...`) declares.
fn hunk_counts(header: &str) -> Option<(u64, u64)> {
    let mut fields = header.split(' ');
    if fields.next()? != "@@" {
        return None;
    }
    let count = |field: &str, sign: char| -> Option<u64> {
        let range = field.strip_prefix(sign)?;
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        start.parse::<u64>().ok()?;
        count.parse().ok()
    };
    let old = count(fields.next()?, '-')?;
    let new = count(fields.next()?, '+')?;
    (fields.next()? == "@@").then_some((old, new))
}

/// The added and removed lines of a section's hunks, each hunk holding exactly the lines its
/// header declares; `None` when a hunk is cut short, runs long or holds a line no hunk has.
fn hunk_lines(hunks: &[&str]) -> Option<(u64, u64)> {
    let (mut added, mut removed) = (0, 0);
    let mut i = 0;
    while i < hunks.len() {
        let (old, new) = hunk_counts(hunks[i])?;
        let (mut seen_old, mut seen_new) = (0, 0);
        i += 1;
        while i < hunks.len() && !hunks[i].starts_with("@@ ") {
            match hunks[i].as_bytes().first() {
                Some(b' ') => {
                    seen_old += 1;
                    seen_new += 1;
                }
                Some(b'-') => {
                    seen_old += 1;
                    removed += 1;
                }
                Some(b'+') => {
                    seen_new += 1;
                    added += 1;
                }
                Some(b'\\') => {} // No newline at end of file.
                _ => return None,
            }
            i += 1;
        }
        if (seen_old, seen_new) != (old, new) {
            return None;
        }
    }
    Some((added, removed))
}

/// A pull request's diff split by file: each `diff --git` section matched to one listed
/// file by its paths, plain or quoted as Git quotes them, its hunks (from the first `@@`
/// line) its patch. Every hunk must hold the lines its header declares, and a text file's
/// added and removed lines must be the counts the files endpoint gave for it, which come
/// from the same (histogram) diff as the patch; the pull request's totals are Git's default
/// diff and need not agree with them (see `numstat`). A section without hunks that marks a
/// binary file has no counts to compare. A diff that does not end with a line feed, a
/// section or a listed file without its match, or text before the first section, is an
/// incomplete comparison.
fn split_patches(diff: &str, files: Vec<DiffFileStat>) -> Result<Vec<FilePatch>> {
    // Git ends every line of a patch with LF (a source without a final newline gets a
    // marker line of its own): a diff ending otherwise was cut inside its last line.
    if !diff.is_empty() && !diff.ends_with('\n') {
        return Err(incomplete("the diff ends inside a line"));
    }
    let mut sections: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut current: Option<&str> = None;
    for line in diff.split('\n') {
        if line.starts_with("diff --git ") {
            if sections.insert(line, Vec::new()).is_some() {
                return Err(incomplete("a file repeats in the diff"));
            }
            current = Some(line);
        } else if let Some(header) = current {
            sections.get_mut(header).expect("section").push(line);
        } else if !line.is_empty() {
            return Err(incomplete("text before the first file of the diff"));
        }
    }
    let mut out = Vec::with_capacity(files.len());
    for f in files {
        let old = f.previous_path.as_deref().unwrap_or(&f.path);
        let header = header_names("a/", old)
            .iter()
            .flat_map(|a| {
                header_names("b/", &f.path)
                    .into_iter()
                    .map(move |b| format!("diff --git {a} {b}"))
            })
            .find(|h| sections.contains_key(h.as_str()))
            .ok_or_else(|| incomplete("a changed file has no section in the diff"))?;
        let mut lines = sections.remove(header.as_str()).expect("found");
        while lines.last() == Some(&"") {
            lines.pop();
        }
        let first = lines.iter().position(|l| l.starts_with("@@ "));
        let hunks = first.map(|i| &lines[i..]);
        let binary = first.is_none()
            && lines
                .iter()
                .any(|l| l.starts_with("Binary files ") || *l == "GIT binary patch");
        let (additions, deletions) = match hunks {
            Some(h) => hunk_lines(h)
                .ok_or_else(|| incomplete("a hunk does not hold the lines it declares"))?,
            None => (0, 0),
        };
        if !binary && (additions, deletions) != (f.additions, f.deletions) {
            return Err(incomplete(
                "a file's patch does not hold the lines the forge counts for it",
            ));
        }
        out.push(FilePatch {
            additions,
            deletions,
            patch: hunks.map(|h| h.join("\n")),
            path: f.path,
            previous_path: f.previous_path,
        });
    }
    if !sections.is_empty() {
        return Err(incomplete(
            "the diff has a file the pull request does not list",
        ));
    }
    Ok(out)
}

fn sha_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .filter(|s| hgl_ai_proto::check_head(s).is_ok())
}

/// Where Forgejo keeps a pull request's head.
fn pull_ref(number: u64) -> String {
    format!("refs/pull/{number}/head")
}

fn check_sha(what: &str, sha: &str) -> Result<()> {
    hgl_ai_proto::check_head(sha).map_err(|_| invalid(format!("invalid commit for {what}")))
}

fn str_at(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn labels_of(what: &str, v: &Value) -> Result<Vec<String>> {
    let list = match v.get("labels") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => return Err(resp(what, "malformed labels")),
    };
    list.iter()
        .map(|l| {
            l.get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| resp(what, "label without a name"))
        })
        .collect()
}

fn full_name_of(what: &str, v: &Value) -> Result<String> {
    let full = v
        .as_str()
        .ok_or_else(|| resp(what, "no repository full_name"))?;
    match full.split_once('/') {
        Some((owner, name))
            if hgl_ai_proto::build::check_repo(owner).is_ok()
                && hgl_ai_proto::build::check_repo(name).is_ok() =>
        {
            Ok(full.to_owned())
        }
        _ => Err(resp(what, "invalid repository full_name")),
    }
}

/// Parse Forgejo's `pulls/N` into a [`PullRequest`], failing on any field a verdict uses
/// that is absent or malformed (as GitHub's parser does). Forgejo reports conflicts only as
/// `mergeable`; the state is `DRAFT`, `DIRTY` (not mergeable) or `CLEAN`.
pub fn parse_pr(v: &Value) -> Result<PullRequest> {
    let bad = |what: &str| resp("pull request", what);
    let state = str_at(v, "/state").ok_or_else(|| bad("no state"))?;
    if state != "open" && state != "closed" {
        return Err(bad("state neither open nor closed"));
    }
    let merged = v
        .get("merged")
        .and_then(Value::as_bool)
        .ok_or_else(|| bad("no merged"))?;
    if merged && state != "closed" {
        return Err(bad("merged but not closed"));
    }
    let head = sha_at(v, "/head/sha")
        .ok_or_else(|| bad("no head.sha of 40 hex"))?
        .to_owned();
    let nonempty = |pointer: &str, what: &str| {
        str_at(v, pointer)
            .filter(|x| !x.is_empty())
            .ok_or_else(|| bad(&format!("no {what}")))
    };
    let branch = nonempty("/head/ref", "head.ref")?;
    let base = nonempty("/base/ref", "base.ref")?;
    let merge_commit = match v.get("merge_commit_sha") {
        Some(Value::Null) => None,
        Some(Value::String(m)) if hgl_ai_proto::check_head(m).is_ok() => Some(m.clone()),
        None => return Err(bad("no merge_commit_sha")),
        Some(_) => return Err(bad("merge_commit_sha neither null nor 40 hex")),
    };
    let draft = v
        .get("draft")
        .and_then(Value::as_bool)
        .ok_or_else(|| bad("no draft boolean"))?;
    // Forgejo reports `mergeable: false` on closed and merged pull requests, so it means
    // conflicts only while open; elsewhere, and while null, it is not known (architect's
    // ruling on #832, Q4).
    let mergeable = match v.get("mergeable") {
        Some(Value::Bool(b)) if state == "open" => Some(*b),
        Some(Value::Bool(_) | Value::Null) => None,
        _ => return Err(bad("mergeable neither null nor a boolean")),
    };
    // A draft's title is the one it was given, as on GitHub, without the prefix marking it.
    let title = str_at(v, "/title").unwrap_or_default();
    let title = match title.strip_prefix(DRAFT_PREFIX) {
        Some(given) if draft => given.to_owned(),
        _ => title,
    };
    let mergeable_state = match (draft, mergeable) {
        (true, _) => "DRAFT",
        (false, Some(true)) => "CLEAN",
        (false, Some(false)) => "DIRTY",
        (false, None) => "UNKNOWN",
    };
    let head_repo = match v.pointer("/head/repo") {
        None | Some(Value::Null) => None,
        Some(repo) => Some(full_name_of(
            "pull request",
            repo.get("full_name").unwrap_or(&Value::Null),
        )?),
    };
    Ok(PullRequest {
        number: v
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad("no number"))?,
        state,
        merged,
        mergeable_state: mergeable_state.into(),
        mergeable,
        head,
        branch,
        head_repo,
        base,
        draft,
        title,
        body: str_at(v, "/body").unwrap_or_default(),
        merge_commit,
        url: str_at(v, "/html_url").unwrap_or_default(),
        review_tier: super::label_tier(v),
        held: super::types::pull_held(v)?,
        merged_at: str_at(v, "/merged_at")
            .as_deref()
            .and_then(super::parse_time),
    })
}

fn parse_parents(what: &str, commit: &Value) -> Result<Vec<String>> {
    let arr = commit
        .get("parents")
        .and_then(Value::as_array)
        .ok_or_else(|| resp(what, "missing commit parents array"))?;
    arr.iter()
        .map(|p| {
            sha_at(p, "/sha")
                .map(str::to_owned)
                .ok_or_else(|| resp(what, "malformed parent commit SHA"))
        })
        .collect()
}

/// Forgejo's file status in the vocabulary of the port (`removed`, `modified`, ...).
fn file_status(status: &str) -> String {
    match status {
        "deleted" | "removed" => "removed",
        "changed" | "modified" => "modified",
        other => other,
    }
    .to_owned()
}

fn parse_review(v: &Value) -> Result<PullReview> {
    let id = v
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id != 0)
        .ok_or_else(|| resp("review", "no review id"))?;
    let decision = match v.get("state").and_then(Value::as_str) {
        Some("APPROVED") => ReviewState::Approved,
        Some("REQUEST_CHANGES") => ReviewState::ChangesRequested,
        _ => ReviewState::Other,
    };
    let dismissed = v.get("dismissed").and_then(Value::as_bool) == Some(true);
    Ok(PullReview {
        id,
        // Forgejo 15 retains the pending draft's creation time in submitted_at.
        // Only the review event on this PR's timeline establishes publication.
        published_at: None,
        updated_at: str_at(v, "/updated_at")
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|at| at.timestamp()),
        author: str_at(v, "/user/login").unwrap_or_default(),
        state: if dismissed {
            ReviewState::Dismissed
        } else {
            decision
        },
        dismissal: dismissed.then_some(ReviewDismissal {
            decision,
            first_at: None,
        }),
        commit: str_at(v, "/commit_id"),
        body: str_at(v, "/body").unwrap_or_default(),
    })
}

fn bind_publications(reviews: &mut [PullReview], events: &[Value]) {
    // The caller has selected this PR's owner decisions. The administrator
    // who posted a dismissal need not be the author of the affected reviews.
    let owner_ids: BTreeSet<_> = reviews.iter().map(|r| r.id).collect();
    let mut publications = BTreeMap::new();
    let mut dismissals = BTreeMap::new();
    let mut owner_dismissals = BTreeSet::new();
    for event in events {
        if event["type"] == "dismiss_review" {
            let Some(id) = event["review_id"].as_u64().filter(|id| *id != 0) else {
                return;
            };
            if !owner_ids.contains(&id) {
                continue;
            }
            let at = event["created_at"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|t| t.timestamp());
            owner_dismissals.insert(at);
            // Option::min retains uncertainty if any timestamp is missing.
            dismissals
                .entry(id)
                .and_modify(|first: &mut Option<i64>| *first = (*first).min(at))
                .or_insert(at);
        }
        if event["type"] == "review"
            && let Some(id) = event["review_id"].as_u64()
        {
            // A second event for the same review makes the binding ambiguous.
            publications
                .entry(id)
                .and_modify(|e| *e = None)
                .or_insert(Some(event));
        }
    }
    for review in reviews.iter_mut() {
        if let Some(Some(event)) = publications.get(&review.id)
            && event
                .pointer("/user/login")
                .and_then(Value::as_str)
                .is_some_and(|login| login.eq_ignore_ascii_case(&review.author))
        {
            review.published_at = str_at(event, "/created_at");
        }
    }
    for review in reviews {
        let start = review.publication_second();
        let direct = dismissals.get(&review.id).copied();
        // A deleted rejection also loses its timeline entry. The next
        // surviving review cannot date a silent dismissal.
        // priors:true can dismiss all this owner's active decisions, even
        // newer ones. Neither the flag nor a later restoration is recorded.
        // Keep every event, including repeats on an older ID.
        let bulk = start.and_then(|at| {
            if owner_dismissals.contains(&None) {
                Some(None)
            } else {
                owner_dismissals.range(Some(at)..).next().copied()
            }
        });
        // An undated event wins over every dated candidate.
        if let Some(first_at) = [direct, bulk].into_iter().flatten().min() {
            if first_at.is_none() {
                // Even a receipt observation cannot order an undated event.
                review.published_at = None;
            }
            review.dismissal = Some(ReviewDismissal {
                decision: review.original_decision(),
                first_at,
            });
        }
    }
}

/// Every issue a text could reference in any form Forgejo parses (`#N`, `!N`,
/// `owner/repo#N`, a link to an issue or pull request): a superset of Forgejo's own
/// references, so no reference Forgejo recorded is missed. Forgejo's record decides which
/// of them close (see [`ForgejoForge::closing`]).
static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+))?[#!]([0-9]+)").unwrap());
static LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"/([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)/(?:issues|pulls)/([0-9]+)").unwrap()
});

fn reference_candidates(full_repo: &str, text: &str, out: &mut BTreeSet<IssueRef>) {
    let mut add = |owner: Option<&str>, name: Option<&str>, number: &str| {
        let Ok(number) = number.parse::<u64>() else {
            return;
        };
        let repo = match (owner, name) {
            (Some(o), Some(n))
                if hgl_ai_proto::build::check_repo(o).is_ok()
                    && hgl_ai_proto::build::check_repo(n).is_ok() =>
            {
                format!("{o}/{n}")
            }
            _ => full_repo.to_owned(),
        };
        if number != 0 {
            out.insert(IssueRef::new(repo, number));
        }
    };
    for c in REFERENCE.captures_iter(text) {
        // `owner/repo#N` and, in case the prefix is not a repository, `#N` in this one.
        add(
            c.get(1).map(|m| m.as_str()),
            c.get(2).map(|m| m.as_str()),
            &c[3],
        );
        add(None, None, &c[3]);
    }
    for c in LINK.captures_iter(text) {
        add(Some(&c[1]), Some(&c[2]), &c[3]);
    }
}

/// The last cross-reference action recorded on an issue's timeline by pull request
/// `full_repo#number`: `Some(true)` closes, `Some(false)` reopens, `None` neither.
fn recorded_action(events: &[Value], full_repo: &str, number: u64) -> Result<Option<bool>> {
    let mut last: Option<(u64, bool)> = None;
    for e in events {
        let closes = match e.get("ref_action").and_then(Value::as_str) {
            Some("closes") => true,
            Some("reopens") => false,
            _ => continue,
        };
        // An actionable reference must name its source; one that cannot be identified may
        // be this pull request's, so it refuses the read (r5 5877).
        let unidentified = || resp("issue timeline", "a closing reference without its source");
        let by = e
            .get("ref_issue")
            .filter(|v| v.is_object())
            .ok_or_else(unidentified)?;
        let source_repo = full_name_of(
            "issue timeline",
            by.pointer("/repository/full_name").unwrap_or(&Value::Null),
        )
        .map_err(|_| unidentified())?;
        let source_number = by
            .get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n != 0)
            .ok_or_else(unidentified)?;
        if !source_repo.eq_ignore_ascii_case(full_repo) || source_number != number {
            continue;
        }
        let id = e
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| resp("issue timeline", "reference without an id"))?;
        if last.is_none_or(|(prev, _)| id > prev) {
            last = Some((id, closes));
        }
    }
    Ok(last.map(|(_, closes)| closes))
}

/// Every path that differs between two file listings, with its status.
fn diff_trees(
    before: &BTreeMap<String, TreeEntry>,
    after: &BTreeMap<String, TreeEntry>,
) -> Vec<ChangedPath> {
    let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let mut out = Vec::new();
    for path in paths {
        let status = match (before.get(path), after.get(path)) {
            (Some(a), Some(b)) if a.sha != b.sha || a.kind != b.kind => "modified",
            (Some(a), Some(b)) if a.mode != b.mode => "changed",
            (Some(_), Some(_)) => continue,
            (None, Some(_)) => "added",
            (Some(_), None) => "removed",
            (None, None) => continue,
        };
        out.push(ChangedPath {
            path: path.clone(),
            previous_path: None,
            status: status.into(),
        });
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

/// Git's object ID of a tree from its complete, non-recursive listing.
fn git_tree_id(entries: &[TreeEntry]) -> Result<String> {
    let bad = || resp("tree", "malformed tree entry");
    let mut items = Vec::with_capacity(entries.len());
    for e in entries {
        let mode = match e.mode.as_str() {
            "040000" | "40000" => "40000",
            m @ ("100644" | "100755" | "120000" | "160000") => m,
            _ => return Err(bad()),
        };
        if e.path.is_empty() || e.path.contains(['/', '\0']) {
            return Err(bad());
        }
        let id = hex::decode(&e.sha).map_err(|_| bad())?;
        let mut key = e.path.as_bytes().to_vec();
        if mode == "40000" {
            key.push(b'/');
        }
        items.push((key, mode, e.path.as_str(), id));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    let mut content = Vec::new();
    for (_, mode, name, id) in items {
        content.extend_from_slice(mode.as_bytes());
        content.push(b' ');
        content.extend_from_slice(name.as_bytes());
        content.push(0);
        content.extend_from_slice(&id);
    }
    let mut hasher = sha1::Sha1::new();
    hasher.update(format!("tree {}\0", content.len()).as_bytes());
    hasher.update(&content);
    Ok(hex::encode(hasher.finalize()))
}

/// One code conversation: its comments in ID order, keyed by the first.
struct Conversation {
    id: u64,
    path: String,
    /// The line: positive on the new side, negative on the old.
    signed: i64,
    first: Value,
    comments: Vec<Value>,
    /// This provider's login, read when a comment of the pull request carries a reply
    /// marker: only its comments can be the provider's reply by a marker (hgl-ai#1017).
    writer: Option<String>,
    /// A comment carries a reply marker and the login could not be read: no marker is
    /// trusted, and no reply is posted while a claim is pending.
    writer_unread: bool,
    /// Comments of the same file outside this conversation whose last paragraph is a
    /// reply marker: a claim's reply kept there cannot be verified as this thread's.
    elsewhere: Arc<Footers>,
}

/// The comments of one file whose last paragraph is a reply marker, by that marker, each
/// with the conversation it is in: indexed once per file and shared by its conversations.
type Footers = BTreeMap<String, Vec<(u64, Value)>>;

/// Where [`ForgejoForge::code_comments`] keeps the commit of a comment's enclosing review.
const REVIEW_COMMIT: &str = "hgl_ai_review_commit";

/// The comments after `g`'s starter in the other conversations on its file, by ID.
fn later_elsewhere<'a>(
    all: &'a [Conversation],
    g: &'a Conversation,
) -> impl Iterator<Item = (u64, &'a Value)> + 'a {
    all.iter()
        .filter(move |h| h.id != g.id && h.path == g.path)
        .flat_map(|h| &h.comments)
        .filter_map(move |m| {
            m.get("id")
                .and_then(Value::as_u64)
                .filter(|id| *id > g.id)
                .map(|id| (id, m))
        })
}

/// Whether comment `m`'s enclosing review was made on commit `head`.
fn reviewed_at(m: &Value, head: &str) -> bool {
    str_at(m, &format!("/{REVIEW_COMMIT}")).is_some_and(|c| c.eq_ignore_ascii_case(head))
}

/// The text and marker of a comment whose last paragraph is a reply marker.
fn reply_footer(m: &Value) -> Option<(String, String)> {
    let body = str_at(m, "/body")?;
    let (said, last) = body.rsplit_once("\n\n")?;
    (last.starts_with(findings::REPLY_MARKER) && last.ends_with(" -->"))
        .then(|| (said.to_owned(), last.to_owned()))
}

#[derive(PartialEq, Eq)]
enum Check {
    Reply,
    Indeterminate,
    Other,
}

/// How a pending claim's reply stands on the pull request.
pub(super) enum Claimed<'a> {
    /// No comment is the claim's reply, nor may be.
    None,
    /// The claim's reply, verified.
    Reply(&'a Value),
    /// A comment has the claim's text and marker and cannot be verified as its reply (its
    /// review is on another commit, or another or no login made it, or it is kept outside
    /// the thread): the claim is kept and nothing is posted over it.
    Unverified,
}

impl Conversation {
    /// A conversation at this one's file and line starting with `first`.
    fn start(&self, first: Value) -> Self {
        Self {
            id: first.get("id").and_then(Value::as_u64).unwrap_or(0),
            path: self.path.clone(),
            signed: self.signed,
            first: first.clone(),
            comments: vec![first],
            writer: self.writer.clone(),
            writer_unread: self.writer_unread,
            elsewhere: Arc::default(),
        }
    }

    /// What `m` (carrying the claim's marker as its footer) is to `record`'s claim `p`. Its
    /// text must be the one the claim's digest binds, read from this conversation as it
    /// stood before it; otherwise it is another comment (edited or quoted). With that text,
    /// it is the claim's reply when its review was made on the claim's head and the claim's
    /// login (an older claim: this provider's) made it; otherwise its authorship is
    /// indeterminate (hgl-ai#1017).
    fn check(&self, m: &Value, record: &findings::FindingRecord, p: &findings::Pending) -> Check {
        let (Some(id), Some((said, _))) = (m.get("id").and_then(Value::as_u64), reply_footer(m))
        else {
            return Check::Other;
        };
        let text = match &p.text {
            Some(posted) => {
                str_at(m, "/body").is_some_and(|b| *posted == findings::reply_digest(&b))
            }
            None => self.rederives(id, &said, record, p),
        };
        if !text {
            return Check::Other;
        }
        let head = reviewed_at(m, &p.head);
        let login = p
            .login
            .as_deref()
            .or(self.writer.as_deref())
            .zip(str_at(m, "/user/login"))
            .is_some_and(|(w, l)| w.eq_ignore_ascii_case(&l));
        if head && login {
            Check::Reply
        } else {
            Check::Indeterminate
        }
    }

    /// An older claim (no posted-text digest): whether `said`, comment `id`'s text before its
    /// marker, re-derives the claim's digest from this conversation as it stood before it.
    fn rederives(
        &self,
        id: u64,
        said: &str,
        record: &findings::FindingRecord,
        p: &findings::Pending,
    ) -> bool {
        let mut own: BTreeSet<u64> = record.replies.iter().copied().collect();
        own.insert(id);
        let read = findings::Read {
            version: self.version(&own, id),
            publication: record.publication.as_ref().map(|q| {
                (
                    q.attempt.clone(),
                    self.has_disposition(q.disposition.as_ref()),
                )
            }),
            receipt: None,
        };
        p.reply == findings::reply_digest(said)
            || read.encode().is_ok_and(|seen| {
                p.reply == findings::reply_digest(&format!("resolution\n{seen}\n{said}"))
            })
    }

    /// Where the reply of `record`'s pending claim stands.
    fn claimed(&self, record: Option<&findings::FindingRecord>) -> Claimed<'_> {
        let Some((record, p)) = record.and_then(|r| r.pending.as_ref().map(|p| (r, p))) else {
            return Claimed::None;
        };
        let marker = findings::reply_marker(record, &p.head, &p.reply);
        let carries = |m: &Value| {
            reply_footer(m).is_some_and(|(_, last)| last == marker)
                && m.get("id")
                    .and_then(Value::as_u64)
                    .is_some_and(|id| !record.replies.contains(&id))
        };
        let mut unverified = self
            .elsewhere
            .get(&marker)
            .into_iter()
            .flatten()
            .filter(|(at, m)| *at != self.id && carries(m))
            .any(|(_, m)| self.check(m, record, p) != Check::Other);
        for m in self.comments.iter().skip(1).filter(|m| carries(m)) {
            match self.check(m, record, p) {
                Check::Reply => return Claimed::Reply(m),
                Check::Indeterminate => unverified = true,
                Check::Other => {}
            }
        }
        if unverified {
            Claimed::Unverified
        } else {
            Claimed::None
        }
    }

    /// The first comment after `covered`, and its author when every comment after `covered`
    /// is by one identity (one login and one seat named on the first line); `None` otherwise.
    fn opened_after(&self, covered: u64, own: &BTreeSet<u64>) -> (&Value, Option<String>) {
        let later: Vec<&Value> = self
            .comments
            .iter()
            .filter(|c| {
                c.get("id")
                    .and_then(Value::as_u64)
                    .is_some_and(|id| id > covered && !own.contains(&id))
            })
            .collect();
        let Some(first) = later.first() else {
            return (&self.first, None);
        };
        let identity = |c: &Value| {
            let login = str_at(c, "/user/login").map(|l| l.to_ascii_lowercase());
            let seat = str_at(c, "/body").and_then(|b| {
                let line = b.lines().next().unwrap_or_default().to_owned();
                let open = line.find('(')?;
                let rest = &line[open + 1..];
                let end = rest.find([',', ')'])?;
                Some(rest[..end].trim().to_owned())
            });
            (login, seat)
        };
        let one = identity(first);
        let shared = one.0.is_some() && later.iter().all(|c| identity(c) == one);
        (
            first,
            if shared {
                one.0.clone().and(str_at(first, "/user/login"))
            } else {
                None
            },
        )
    }

    /// This provider's own replies in the conversation: those the record lists, and its
    /// pending claim's reply once verified (posted, not settled).
    fn own_replies(&self, record: Option<&findings::FindingRecord>) -> BTreeSet<u64> {
        let Some(record) = record else {
            return BTreeSet::new();
        };
        let mut own: BTreeSet<_> = record.replies.iter().copied().collect();
        if let Claimed::Reply(m) = self.claimed(Some(record)) {
            own.extend(m.get("id").and_then(Value::as_u64));
        }
        own
    }

    /// The newest comment's ID that is not one of `own` (this provider's replies).
    fn newest_other(&self, own: &BTreeSet<u64>) -> u64 {
        self.comments
            .iter()
            .filter_map(|c| c.get("id").and_then(Value::as_u64))
            .filter(|id| !own.contains(id))
            .max()
            .unwrap_or(self.id)
    }

    /// Comments are in ID order. Hash the covered prefix independently of
    /// subsequent appends so edits to earlier questions cannot pass as new ones.
    fn version(&self, own: &BTreeSet<u64>, through: u64) -> String {
        use sha2::Digest as _;
        let mut hash = sha2::Sha256::new();
        for comment in &self.comments {
            let id = comment["id"].as_u64().expect("validated comment id");
            if id <= through && !own.contains(&id) {
                let fields = (
                    id,
                    &comment["user"]["login"],
                    &comment["body"],
                    &comment["updated_at"],
                    &comment["original_commit_id"],
                );
                hash.update(serde_json::to_vec(&fields).expect("JSON comment fields"));
            }
        }
        hex::encode(&hash.finalize()[..16])
    }

    fn has_disposition(&self, disposition: Option<&findings::Disposition>) -> bool {
        disposition.is_none_or(|d| {
            self.comments.iter().any(|c| {
                c["id"].as_u64() == Some(d.id)
                    && c["body"]
                        .as_str()
                        .is_some_and(|body| findings::reply_digest(body) == d.digest)
            })
        })
    }

    fn read(
        &self,
        record: Option<&findings::FindingRecord>,
        own: &BTreeSet<u64>,
    ) -> findings::Read {
        findings::Read {
            version: self.version(own, u64::MAX),
            publication: record.and_then(|r| r.publication.as_ref()).map(|p| {
                (
                    p.attempt.clone(),
                    self.has_disposition(p.disposition.as_ref()),
                )
            }),
            receipt: None,
        }
    }
}

/// Join each comment `owner` names to its thread (or the thread that thread's own starter
/// joins); the other comments of a conversation an owned reply opened follow that reply.
fn regroup(groups: Vec<Conversation>, owner: &BTreeMap<u64, u64>) -> Vec<Conversation> {
    if owner.is_empty() {
        return groups;
    }
    let id_of = |m: &Value| m.get("id").and_then(Value::as_u64);
    let target = |id: u64| {
        let mut to = owner[&id];
        for _ in 0..owner.len() {
            match owner.get(&to) {
                Some(&up) if up != to => to = up,
                _ => break,
            }
        }
        to
    };
    let mut joining: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    let mut kept = Vec::with_capacity(groups.len());
    for mut h in groups {
        let follow = owner.contains_key(&h.id).then(|| target(h.id));
        let mut stay = Vec::new();
        for m in std::mem::take(&mut h.comments) {
            match id_of(&m)
                .filter(|id| owner.contains_key(id))
                .map(target)
                .or(follow)
            {
                Some(to) => joining.entry(to).or_default().push(m),
                None => stay.push(m),
            }
        }
        if follow.is_none() {
            h.comments = stay;
            kept.push(h);
        }
    }
    for c in &mut kept {
        if let Some(mut more) = joining.remove(&c.id) {
            c.comments.append(&mut more);
            c.comments.sort_by_key(|m| id_of(m));
        }
    }
    kept
}

/// Forgejo provider over a [`Transport`] (real HTTP or scripted).
pub struct ForgejoForge<'a> {
    transport: Arc<dyn Transport>,
    resolved: ResolvedRepo,
    token: Option<String>,
    /// FORGE-5's finding records; without them every thread reads unresolved and none
    /// can be resolved.
    findings: Option<&'a dyn findings::FindingStore>,
    open_on_read: bool,
    /// Unix seconds now, by this host's clock (scripted in tests): the age of a reply claim.
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// The lander's credential file, read when a landing needs it (FORGE-4).
    landing_token_file: Option<std::path::PathBuf>,
    /// The second host's copy of the repository, where landings are staged (FORGE-15).
    landing_mirror: Option<String>,
    /// Where the controller is told the second host failed a landing (FORGE-15).
    landing_alert: Option<crate::forge::AlertRoute>,
    pub(super) landing_journal: Option<&'a dyn super::LandingJournal>,
    /// Configured task branch prefix for closing-keyword checks and PR write warnings.
    branch_prefix: Option<String>,
}

/// Unix seconds by this host's clock.
fn system_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl<'a> ForgejoForge<'a> {
    /// Construct from a resolved working repository and private role credential, over HTTP.
    pub fn from_resolved(resolved: ResolvedRepo, credential: RoleCredential) -> Result<Self> {
        Self::with_transport(Arc::new(http::Http::new()?), resolved, credential)
    }

    /// Construct over `transport` (scripted in tests).
    pub fn with_transport(
        transport: Arc<dyn Transport>,
        resolved: ResolvedRepo,
        credential: RoleCredential,
    ) -> Result<Self> {
        if exec::origin_of(&resolved.web_base).is_none() {
            return Err(invalid("invalid resolved forge web_base"));
        }
        if exec::origin_of(&resolved.api_base).is_none() {
            return Err(invalid("invalid resolved forge api_base"));
        }
        if hgl_ai_proto::build::check_repo(&resolved.owner).is_err() {
            return Err(invalid("invalid resolved forge owner"));
        }
        let token = match &credential.token_file {
            Some(path) => Some(super::github::read_role_token(path)?),
            None => None,
        };
        Ok(Self {
            transport,
            resolved,
            token,
            findings: None,
            open_on_read: true,
            clock: Arc::new(system_now),
            landing_token_file: credential.landing_token_file.clone(),
            landing_mirror: None,
            landing_alert: None,
            landing_journal: None,
            branch_prefix: None,
        })
    }

    /// Configure the task branch prefix used in landing guards and write-time PR warnings.
    pub fn with_branch_prefix(mut self, prefix: &str) -> Self {
        self.branch_prefix = Some(prefix.to_owned());
        self
    }

    /// Keep FORGE-5's finding records in `store` (the hub).
    pub fn with_findings(mut self, store: &'a dyn findings::FindingStore) -> Self {
        self.findings = Some(store);
        self
    }

    /// Inspect findings without creating records (authorization and read-only checks).
    /// An authorized reply or closure can still open its own record.
    pub fn with_existing_findings(mut self, store: &'a dyn findings::FindingStore) -> Self {
        self.open_on_read = false;
        self.with_findings(store)
    }

    /// Whether FORGE-5's records are kept (in the hub).
    #[cfg(any(all(test, feature = "integration-tests"), feature = "test-util"))]
    pub fn keeps_findings(&self) -> bool {
        self.findings.is_some()
    }

    /// Read the time from `clock` (unix seconds) instead of this host's clock.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    pub(crate) fn now(&self) -> i64 {
        (self.clock)()
    }

    pub fn resolved(&self) -> &ResolvedRepo {
        &self.resolved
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

    /// `repos/OWNER/REPO` for `repo` under the resolved owner, validated.
    fn repo_api(&self, repo: &str) -> Result<String> {
        hgl_ai_proto::build::check_repo(repo).map_err(|_| invalid("invalid repository name"))?;
        Ok(format!("repos/{}", self.full(repo)))
    }

    /// `repos/OWNER/REPO` for an issue's repository, validated.
    fn issue_api(issue: &IssueRef) -> Result<String> {
        match issue.full_repo.split_once('/') {
            Some((owner, name))
                if hgl_ai_proto::build::check_repo(owner).is_ok()
                    && hgl_ai_proto::build::check_repo(name).is_ok() =>
            {
                Ok(format!("repos/{owner}/{name}"))
            }
            _ => Err(invalid("invalid issue repository")),
        }
    }

    fn url(&self, relative: &str) -> String {
        format!("{}/{}", self.api_base(), relative.trim_start_matches('/'))
    }

    /// The `Authorization` header's value for a read.
    fn read_authorization(&self) -> Result<String> {
        let token = self
            .token
            .as_deref()
            .ok_or_else(|| Error::Auth("no forge read credential for this repository".into()))?;
        Ok(format!("token {token}"))
    }

    /// One authenticated read. `Ok(None)` is HTTP 404; any status but 200 and 404 is an
    /// error (a partial 206 included). Errors carry no reply body.
    async fn fetch(
        &self,
        url: &str,
        accept: &str,
        max: usize,
        what: &str,
    ) -> Result<Option<Reply>> {
        let authorization = self.read_authorization()?;
        let reply = self
            .transport
            .send(Request::get(url, accept, Some(&authorization), max))
            .await?;
        Ok(read_status(what, &reply)?.then_some(reply))
    }

    async fn get_opt(&self, what: &str, relative: &str, max: usize) -> Result<Option<Value>> {
        match self
            .fetch(&self.url(relative), http::JSON, max, what)
            .await?
        {
            None => Ok(None),
            Some(reply) => serde_json::from_str(&reply.body)
                .map(Some)
                .map_err(|_| resp(what, "invalid JSON")),
        }
    }

    async fn get(&self, what: &str, relative: &str, max: usize) -> Result<Value> {
        self.get_opt(what, relative, max)
            .await?
            .ok_or_else(|| not_found(what))
    }

    pub(super) async fn comment_user(&self) -> Result<Value> {
        let reply = self.send(http::Method::Get, "user", None).await?;
        if reply.status != 200 {
            return Err(write::refused("comment writer", reply.status));
        }
        serde_json::from_str(&reply.body).map_err(|_| resp("comment writer", "invalid JSON"))
    }

    pub(super) async fn comment_window(
        &self,
        repo: &str,
        number: u64,
        from: DateTime<Utc>,
        observed_at: DateTime<Utc>,
    ) -> Result<super::IssueCommentBatch> {
        use super::{CommentPosition, CommentProgress};
        use chrono::{SecondsFormat, TimeDelta};

        // The issue-comment endpoint honors time bounds but can ignore offsets.
        let end = observed_at + TimeDelta::seconds(1);
        let until = (from + TimeDelta::days(1)).min(end);
        if until <= from {
            return Err(invalid("invalid issue comment window"));
        }
        let since = from.to_rfc3339_opts(SecondsFormat::Secs, true);
        let before = until.to_rfc3339_opts(SecondsFormat::Secs, true);
        let api = self.repo_api(repo)?;
        let url = self.url(&format!(
            "{api}/issues/{number}/comments?since={since}&before={before}"
        ));
        let reply = self
            .fetch(&url, http::JSON, MAX_JSON, "recent issue comments")
            .await?
            .ok_or_else(|| not_found("recent issue comments"))?;
        let total = reply
            .header("x-total-count")
            .and_then(|n| n.trim().parse().ok());
        let mut batch = super::issue_comment_batch(&reply.body, |ids| {
            if total != Some(ids.len())
                || !matches!(http::next_link(&reply), Ok(None))
                || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
            {
                CommentProgress::Incomplete
            } else if until < end {
                // Overlap a second so an exact timestamp boundary cannot hide a comment.
                CommentProgress::More(CommentPosition::Since(until - TimeDelta::seconds(1)))
            } else {
                CommentProgress::End
            }
        })?;
        if batch.comments.iter().any(|comment| {
            ![&comment.created_at, &comment.updated_at]
                .into_iter()
                .filter_map(|at| DateTime::parse_from_rfc3339(at).ok())
                .any(|at| from <= at && at <= until)
        }) {
            batch.progress = CommentProgress::Incomplete;
        }
        Ok(batch)
    }

    pub(super) async fn intake_issues(&self, repo: &str) -> Result<Vec<Value>> {
        let api = self.repo_api(repo)?;
        self.list(
            "idle intake issues",
            &format!("{api}/issues?state=open&type=issues"),
        )
        .await
    }

    pub(super) async fn intake_dependencies(&self, repo: &str, number: u64) -> Result<Vec<Value>> {
        // Forgejo serves IssueListWithoutPagination here: no total or Link header.
        let api = self.repo_api(repo)?;
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        let mut bytes = 0;
        for page in 1..=http::MAX_PAGES {
            let path = format!("{api}/issues/{number}/dependencies?limit={PAGE_LIMIT}&page={page}");
            let Some(reply) = self
                .fetch(&self.url(&path), http::JSON, MAX_JSON, "issue dependencies")
                .await?
            else {
                return Err(not_found("issue dependencies"));
            };
            bytes += reply.body.len();
            if bytes > MAX_LIST {
                return Err(resp("issue dependencies", "list exceeds size limit"));
            }
            let batch: Vec<Value> = serde_json::from_str(&reply.body)
                .map_err(|_| resp("issue dependencies", "invalid list"))?;
            if batch.is_empty() {
                return Ok(rows);
            }
            for row in batch {
                let id = row["id"]
                    .as_u64()
                    .ok_or_else(|| resp("issue dependencies", "missing id"))?;
                if !seen.insert(id) {
                    return Err(resp("issue dependencies", "repeated id"));
                }
                rows.push(row);
            }
        }
        Err(resp("issue dependencies", "too many pages"))
    }

    /// A complete paged list: every page read, `X-Total-Count` present and consistent, the
    /// item count equal to it, no item ID repeated, and every continuation inside the API base.
    async fn list(&self, what: &str, relative: &str) -> Result<Vec<Value>> {
        self.list_opt(what, relative)
            .await?
            .ok_or_else(|| not_found(what))
    }

    /// As [`Self::list`]; `Ok(None)` when the first page is HTTP 404.
    async fn list_opt(&self, what: &str, relative: &str) -> Result<Option<Vec<Value>>> {
        let sep = if relative.contains('?') { '&' } else { '?' };
        let first = self.url(&format!("{relative}{sep}limit={PAGE_LIMIT}"));
        let authorization = self.read_authorization()?;
        let mut items = Vec::new();
        let mut ids = BTreeSet::new();
        let mut total: Option<usize> = None;
        let mut pages = http::Pages::new(
            first,
            http::Paging {
                what,
                links: http::Links::Scoped(self.api_base()),
                max_pages: http::MAX_PAGES,
                max_total: MAX_LIST,
                over_cap: None,
            },
        );
        while let Some(url) = pages.next_url()? {
            let reply = self
                .transport
                .send(Request::get(
                    &url,
                    http::JSON,
                    Some(&authorization),
                    MAX_JSON,
                ))
                .await?;
            if !read_status(what, &reply)? {
                pages.absent()?;
                return Ok(None);
            }
            pages.receive(&reply)?;
            let count = reply
                .header("x-total-count")
                .and_then(|t| t.trim().parse::<usize>().ok())
                .ok_or_else(|| resp(what, "no X-Total-Count; the list cannot be shown complete"))?;
            if total.replace(count).is_some_and(|prev| prev != count) {
                return Err(resp(what, "X-Total-Count changed between pages"));
            }
            let page = match serde_json::from_str::<Value>(&reply.body) {
                Ok(Value::Array(page)) => page,
                // An empty list some endpoints (an issue's timeline) give as `null`.
                Ok(Value::Null) if count == 0 => Vec::new(),
                _ => return Err(resp(what, "page is not a JSON array")),
            };
            if page.is_empty() && items.len() < count {
                return Err(resp(what, "empty page before the list was complete"));
            }
            for item in page {
                if let Some(id) = item.get("id").and_then(Value::as_u64)
                    && !ids.insert(id)
                {
                    return Err(resp(what, "an item repeats across pages"));
                }
                items.push(item);
            }
            if items.len() > count {
                return Err(resp(what, "more items than X-Total-Count"));
            }
            pages.advance(&reply, http::Flow::Follow)?;
        }
        if Some(items.len()) != total {
            return Err(resp(
                what,
                "incomplete list (fewer items than X-Total-Count)",
            ));
        }
        Ok(Some(items))
    }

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
            .ok_or_else(|| resp("commit count", "no X-Total-Count"))?;
        // The limit-one page must agree with the count: empty for zero, one commit
        // reachable from `from` otherwise.
        let page = match serde_json::from_str::<Value>(&reply.body) {
            Ok(Value::Array(page)) => page,
            _ => return Err(resp("commit count", "page is not a JSON array")),
        };
        match (count, page.as_slice()) {
            (0, []) => {}
            (n, [c]) if n > 0 && sha_at(c, "/sha").is_some() => {}
            _ => return Err(resp("commit count", "count and page disagree")),
        }
        Ok(Some(count))
    }

    /// Every commit reachable from `head` and not from `base`, as `(sha, message)`.
    async fn range_commit_messages(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<(String, String)>> {
        check_sha("comparison", base)?;
        check_sha("comparison", head)?;
        let api = self.repo_api(repo)?;
        let list = self
            .list(
                "comparison commits",
                &format!(
                    "{api}/commits?sha={head}&not={base}&stat=false&verification=false&files=false"
                ),
            )
            .await?;
        let mut out = Vec::with_capacity(list.len());
        for c in &list {
            let sha = sha_at(c, "/sha")
                .ok_or_else(|| resp("comparison commits", "invalid commit ID"))?
                .to_owned();
            let message = c
                .pointer("/commit/message")
                .and_then(Value::as_str)
                .ok_or_else(|| resp("comparison commits", "missing commit message"))?
                .to_owned();
            out.push((sha, message));
        }
        Ok(out)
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
                .ok_or_else(|| resp("comparison commits", "invalid commit ID"))?
                .to_owned();
            let parents = parse_parents("comparison commits", c)?;
            if out.insert(sha, parents).is_some() {
                return Err(resp("comparison commits", "a commit repeats"));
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
        for page in 1..=http::MAX_PAGES {
            let url = self.url(&format!(
                "{api}/git/trees/{sha}?per_page={TREE_PAGE}&page={page}{}",
                if recursive { "&recursive=true" } else { "" }
            ));
            let Some(reply) = self.fetch(&url, http::JSON, MAX_JSON, what).await? else {
                if page == 1 {
                    return Ok(None);
                }
                return Err(incomplete("a tree page is missing"));
            };
            let v: Value =
                serde_json::from_str(&reply.body).map_err(|_| resp(what, "invalid JSON"))?;
            let count = v
                .get("total_count")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .ok_or_else(|| resp(what, "no total_count"))?;
            if total.replace(count).is_some_and(|prev| prev != count) {
                return Err(incomplete("tree total_count changed between pages"));
            }
            if v.get("page").and_then(Value::as_u64) != Some(page as u64) {
                return Err(resp(what, "tree page number differs from the one asked"));
            }
            // Every page names the commit or tree asked for (r5 5877).
            if v.get("sha").and_then(Value::as_str) != Some(sha) {
                return Err(resp(what, "tree page names a different object"));
            }
            let list = match v.get("tree") {
                Some(Value::Array(list)) => list.as_slice(),
                Some(Value::Null) if count == 0 => &[],
                _ => return Err(resp(what, "missing tree array")),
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
                        .ok_or_else(|| resp(what, "malformed tree entry"))
                };
                let entry = TreeEntry {
                    path: field("path")?,
                    mode: field("mode")?,
                    sha: field("sha")?,
                    kind: field("type")?,
                };
                if hgl_ai_proto::check_head(&entry.sha).is_err() {
                    return Err(resp(what, "malformed tree entry"));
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
                return Err(resp("tree", "a path repeats"));
            }
        }
        Ok(out)
    }

    /// The changed files between the merge base of `base` and `head`, and `head`.
    async fn changes(&self, repo: &str, base: &str, head: &str) -> Result<Vec<ChangedPath>> {
        check_sha("comparison", base)?;
        check_sha("comparison", head)?;
        let api = self.repo_api(repo)?;
        let merge_base = self.merge_base(&api, base, head).await?;
        if merge_base == head {
            return Ok(Vec::new());
        }
        let before = self.files_at(&api, &merge_base).await?;
        let after = self.files_at(&api, head).await?;
        Ok(diff_trees(&before, &after))
    }

    async fn pr_value(&self, repo: &str, number: u64, max: usize) -> Result<Value> {
        let api = self.repo_api(repo)?;
        self.get("pull request", &format!("{api}/pulls/{number}"), max)
            .await
    }

    /// The issues pull request `number` closes when merged, as Forgejo itself resolves them:
    /// for each issue its title, description, comments or code comments could reference,
    /// the last close or reopen action Forgejo recorded from this pull request on that
    /// issue's timeline (Forgejo has already applied its permission rule there). More
    /// candidates than [`MAX_REFERENCES`] cannot be shown complete: `entry` is refused.
    async fn closing(&self, repo: &str, number: u64, entry: &str) -> Result<Vec<IssueRef>> {
        let what = "linked issues";
        let api = self.repo_api(repo)?;
        let full = self.full(repo).to_ascii_lowercase();
        let pr = self.pr_value(repo, number, MAX_JSON).await?;
        if pr.get("number").and_then(Value::as_u64) != Some(number) {
            return Err(resp(what, "read a different pull request"));
        }
        let text = |v: &Value, k: &str| match v.get(k) {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(Value::Null) => Ok(String::new()),
            _ => Err(resp(what, "a referencing text is missing")),
        };
        let mut texts = vec![text(&pr, "title")?, text(&pr, "body")?];
        for c in self
            .list("issue comments", &format!("{api}/issues/{number}/comments"))
            .await?
        {
            texts.push(text(&c, "body")?);
        }
        for c in self.code_comments(&api, number).await? {
            texts.push(text(&c, "body")?);
        }
        let mut candidates = BTreeSet::new();
        for t in &texts {
            reference_candidates(&full, t, &mut candidates);
        }
        candidates.remove(&IssueRef::new(full.clone(), number));
        if candidates.len() > MAX_REFERENCES {
            return Err(Error::Unsupported(entry.into()));
        }
        let mut out = Vec::new();
        for issue in candidates {
            let issue_api = Self::issue_api(&issue)?;
            let Some(events) = self
                .list_opt(
                    "issue timeline",
                    &format!("{issue_api}/issues/{}/timeline", issue.number),
                )
                .await?
            else {
                continue;
            };
            if recorded_action(&events, &full, number)? == Some(true) {
                out.push(issue);
            }
        }
        Ok(out)
    }

    /// Every code comment of pull request `number`, complete: each review's comments
    /// read and counted, and no comment ID repeated within or across reviews.
    async fn code_comments(&self, api: &str, number: u64) -> Result<Vec<Value>> {
        let what = "review threads";
        let reviews = self
            .list(what, &format!("{api}/pulls/{number}/reviews"))
            .await?;
        let mut ids = BTreeSet::new();
        let mut out = Vec::new();
        for review in &reviews {
            let id = review
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| resp(what, "review without an id"))?;
            let count = review
                .get("comments_count")
                .and_then(Value::as_u64)
                .ok_or_else(|| resp(what, "review without comments_count"))?;
            if count == 0 {
                continue;
            }
            let comments = match self
                .get(
                    what,
                    &format!("{api}/pulls/{number}/reviews/{id}/comments"),
                    MAX_JSON,
                )
                .await?
            {
                Value::Array(list) => list,
                _ => return Err(resp(what, "missing review comments array")),
            };
            if comments.len() as u64 != count {
                return Err(resp(what, "review comments differ from comments_count"));
            }
            // The commit the enclosing review was made on (hgl-ai#1017): a comment's own
            // `commit_id` is the line's blame, not the head the reply was posted at.
            let commit = sha_at(review, "/commit_id").map(str::to_ascii_lowercase);
            for mut c in comments {
                if let Some(o) = c.as_object_mut() {
                    o.insert(
                        REVIEW_COMMIT.into(),
                        commit.clone().map_or(Value::Null, Value::from),
                    );
                }
                let cid = c
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| resp(what, "review comment without an id"))?;
                if !ids.insert(cid) {
                    return Err(resp(what, "a review comment repeats"));
                }
                out.push(c);
            }
        }
        Ok(out)
    }

    /// The pull request's head, base and merge base, each a 40-hex commit.
    fn pr_commits(what: &str, pr: &Value) -> Result<[String; 3]> {
        let get = |p: &str| {
            sha_at(pr, p)
                .map(str::to_owned)
                .ok_or_else(|| resp(what, "no head, base or merge base of 40 hex"))
        };
        Ok([get("/head/sha")?, get("/base/sha")?, get("/merge_base")?])
    }

    /// The complete changed files of pull request `number`, bound to one head, base and
    /// merge base read before and after the pages, every filename once, and their number
    /// equal to the pull request's `changed_files`. With `counts`, the line counts must
    /// also sum to the pull request's `additions` and `deletions`.
    async fn pr_file_list(
        &self,
        repo: &str,
        number: u64,
        counts: bool,
    ) -> Result<([String; 3], Vec<DiffFileStat>, Option<(u64, u64)>)> {
        let what = "pull request files";
        let api = self.repo_api(repo)?;
        let before = self.pr_value(repo, number, MAX_JSON).await?;
        let commits = Self::pr_commits(what, &before)?;
        let list = self
            .list(what, &format!("{api}/pulls/{number}/files"))
            .await?;
        let mut names = BTreeSet::new();
        let mut files = Vec::with_capacity(list.len());
        for f in &list {
            let path = str_at(f, "/filename")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| resp(what, "missing filename"))?;
            if !names.insert(path.clone()) {
                return Err(resp(what, "a filename repeats"));
            }
            let status = str_at(f, "/status").ok_or_else(|| resp(what, "missing status"))?;
            let previous_path = match f.get("previous_filename") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.is_empty() => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err(resp(what, "malformed previous_filename")),
            };
            let lines = |k: &str| match f.get(k) {
                Some(v) => v.as_u64().ok_or_else(|| resp(what, "malformed line count")),
                None if !counts => Ok(0),
                None => Err(resp(what, "missing line count")),
            };
            files.push(DiffFileStat {
                path,
                previous_path,
                status: file_status(&status),
                additions: lines("additions")?,
                deletions: lines("deletions")?,
            });
        }
        let after = self.pr_value(repo, number, MAX_JSON).await?;
        if Self::pr_commits(what, &after)? != commits {
            return Err(resp(
                what,
                "the pull request moved while its files were read",
            ));
        }
        let total = |k: &str| after.get(k).and_then(Value::as_u64);
        if total("changed_files") != Some(files.len() as u64) {
            return Err(resp(
                what,
                "file count differs from the pull request's changed_files",
            ));
        }
        // The pull request's totals are Git's default diff; its per-file counts are not
        // (histogram), so they are checked file by file in `default_counts`.
        let totals = total("additions").zip(total("deletions"));
        if counts && totals.is_none() {
            return Err(resp(what, "no additions and deletions totals"));
        }
        Ok((commits, files, totals))
    }

    /// Git's default `diff --numstat` counts (or proven lower bounds when `!require_exact`)
    /// for the files of a pull request diff from `merge_base` to `head` (r5 5948,
    /// `hgl-ai#1990`). Forgejo's per-file counts are Git's histogram counts and its Git does
    /// not apply `.gitattributes`, so its counts and totals decide nothing per file. Each
    /// file is decided here:
    /// - its `diff` attribute from both trees' `.gitattributes` (they must agree;
    ///   [`numstat::Attributes`]): binary counts nothing, text is counted;
    /// - with no attribute, added and removed files keep Forgejo's counts (no algorithm
    ///   changes them, and its binary test is Git's), and so does a file it counts as
    ///   unchanged; a submodule pointer counts one line a side;
    /// - any other file is counted from its two blobs as Git's default diff counts it
    ///   ([`numstat::git_line_counts_bound`]).
    ///
    /// When no attribute applies, Forgejo's totals are Git's default totals: one file whose
    /// count cannot be shown exact takes their remainder, and exact counts must add up to
    /// them. With `require_exact`, any remaining uncounted file or budget exceeded is an
    /// incomplete comparison; without it (for review-tier classification), those files keep
    /// their proven [`LineCountBound::AtLeast`] lower bounds and `total_changes` carries
    /// Git's default totals when no attribute applies.
    async fn count_files(
        &self,
        api: &str,
        merge_base: &str,
        head: &str,
        files: Vec<DiffFileStat>,
        totals: (u64, u64),
        require_exact: bool,
    ) -> Result<TierDiff> {
        use numstat::DiffAttr;
        let what = "pull request files";
        if files.len() > MAX_STATS_FILES {
            if require_exact {
                return Err(incomplete("too many changed files to count their lines"));
            }
            return Ok(TierDiff {
                files: files
                    .into_iter()
                    .map(|f| TierDiffFile {
                        path: f.path,
                        previous_path: f.previous_path,
                        status: f.status,
                        counts: LineCountBound::AtLeast(0),
                    })
                    .collect(),
                total_changes: None,
            });
        }
        let before = self.files_at(api, merge_base).await?;
        let after = self.files_at(api, head).await?;
        let mut budget = MAX_STATS_BYTES;
        let dirs: BTreeSet<String> = files
            .iter()
            .flat_map(|f| {
                f.paths()
                    .flat_map(numstat::attribute_dirs)
                    .collect::<Vec<_>>()
            })
            .collect();
        let attrs_before = self
            .attributes(api, &before, &dirs, &mut budget, require_exact)
            .await?;
        let attrs_after = self
            .attributes(api, &after, &dirs, &mut budget, require_exact)
            .await?;
        let mut attributed = false;
        let mut unknown: Vec<usize> = Vec::new();
        let mut out: Vec<TierDiffFile> = Vec::with_capacity(files.len());
        for (i, f) in files.into_iter().enumerate() {
            let old_path = f.previous_path.clone().unwrap_or_else(|| f.path.clone());
            let old = before.get(&old_path).filter(|_| f.status != "added");
            let new = after.get(&f.path).filter(|_| f.status != "removed");
            match (old, new) {
                (None, None) => {
                    return Err(resp(what, "a changed file is not in the compared trees"));
                }
                (None, Some(_)) if f.status != "added" => {
                    return Err(resp(what, "a changed file is missing from the merge base"));
                }
                (Some(_), None) if f.status != "removed" => {
                    return Err(resp(what, "a changed file is missing from the head"));
                }
                _ => {}
            }
            let attr = match (attrs_before.diff(&old_path), attrs_after.diff(&f.path)) {
                (a, b) if a == b && a != DiffAttr::Unknown => a,
                _ if require_exact => {
                    return Err(incomplete(
                        "a changed file's diff attribute cannot be reproduced",
                    ));
                }
                _ => {
                    attributed = true;
                    unknown.push(i);
                    out.push(TierDiffFile {
                        path: f.path,
                        previous_path: f.previous_path,
                        status: f.status,
                        counts: LineCountBound::AtLeast(0),
                    });
                    continue;
                }
            };
            attributed |= attr != DiffAttr::Unspecified;
            // A submodule pointer counts one line on its side. In a type change between a
            // blob and a submodule, Git counts the blob's lines on its side as well, unless
            // the blob is binary, which makes the whole entry binary (r16 6011).
            let is_link = |e: Option<&TreeEntry>| e.is_some_and(|e| e.kind == "commit");
            let counts = if is_link(old) || is_link(new) {
                let mut blob_lines = 0;
                let mut binary = false;
                let mut over_budget = false;
                if let Some(b) = [old, new]
                    .into_iter()
                    .flatten()
                    .find(|e| e.kind != "commit")
                {
                    if b.kind != "blob" {
                        return Err(resp(what, "a changed file is not a blob"));
                    }
                    if attr == DiffAttr::Binary {
                        binary = true;
                    } else if let Some(bytes) =
                        self.try_budgeted_blob(api, &b.sha, &mut budget).await?
                    {
                        if attr == DiffAttr::Unspecified && numstat::is_binary(&bytes) {
                            binary = true;
                        } else {
                            blob_lines = numstat::line_count(&bytes);
                        }
                    } else if require_exact {
                        return Err(incomplete("a changed file is over the byte budget"));
                    } else {
                        over_budget = true;
                    }
                }
                if over_budget {
                    unknown.push(i);
                    LineCountBound::AtLeast(0)
                } else if binary {
                    LineCountBound::Exact {
                        additions: 0,
                        deletions: 0,
                    }
                } else {
                    let side = |e: Option<&TreeEntry>| match e {
                        Some(e) if e.kind == "commit" => 1,
                        Some(_) => blob_lines,
                        None => 0,
                    };
                    LineCountBound::Exact {
                        additions: side(new),
                        deletions: side(old),
                    }
                }
            } else {
                if [old, new].into_iter().flatten().any(|e| e.kind != "blob") {
                    return Err(resp(what, "a changed file is not a blob"));
                }
                let algorithm_free =
                    old.is_none() || new.is_none() || (f.additions, f.deletions) == (0, 0);
                if attr == DiffAttr::Binary {
                    LineCountBound::Exact {
                        additions: 0,
                        deletions: 0,
                    }
                } else if attr == DiffAttr::Unspecified && algorithm_free {
                    LineCountBound::Exact {
                        additions: f.additions,
                        deletions: f.deletions,
                    }
                } else {
                    let read = |e: Option<&TreeEntry>| e.map(|e| e.sha.clone());
                    let (old_sha, new_sha) = (read(old), read(new));
                    let mut text = Vec::with_capacity(2);
                    let mut over_budget = false;
                    for sha in [&old_sha, &new_sha] {
                        match sha {
                            Some(sha) => {
                                match self.try_budgeted_blob(api, sha, &mut budget).await? {
                                    Some(bytes) => text.push(bytes),
                                    None if require_exact => {
                                        return Err(incomplete(
                                            "a changed file is over the byte budget",
                                        ));
                                    }
                                    None => {
                                        over_budget = true;
                                        break;
                                    }
                                }
                            }
                            None => text.push(Vec::new()),
                        }
                    }
                    if over_budget {
                        unknown.push(i);
                        LineCountBound::AtLeast(0)
                    } else if attr == DiffAttr::Unspecified
                        && (numstat::is_binary(&text[0]) || numstat::is_binary(&text[1]))
                    {
                        LineCountBound::Exact {
                            additions: 0,
                            deletions: 0,
                        }
                    } else {
                        let bound = numstat::git_line_counts_bound(
                            &text[0],
                            &text[1],
                            numstat::MAX_DIFF_STEPS,
                        );
                        if matches!(bound, LineCountBound::AtLeast(_)) {
                            unknown.push(i);
                        }
                        bound
                    }
                }
            };
            out.push(TierDiffFile {
                path: f.path,
                previous_path: f.previous_path,
                status: f.status,
                counts,
            });
            if require_exact && unknown.len() > 1 {
                let names = format_unknown_paths(&out, &unknown);
                return Err(incomplete(&format!(
                    "Git's default line counts cannot be established for more than one file ({names})"
                )));
            }
        }
        let (mut adds, mut dels, mut min_unknown) = (0u64, 0u64, 0u64);
        for f in &out {
            match f.counts {
                LineCountBound::Exact {
                    additions,
                    deletions,
                } => {
                    adds = adds.saturating_add(additions);
                    dels = dels.saturating_add(deletions);
                }
                LineCountBound::AtLeast(min) => {
                    min_unknown = min_unknown.saturating_add(min);
                }
            }
        }
        match unknown.as_slice() {
            [] => {
                if !attributed && (adds, dels) != totals {
                    return Err(incomplete(
                        "per-file counts do not add up to the pull request's totals",
                    ));
                }
            }
            // Forgejo's totals are Git's default only where no attribute applies.
            [i] if !attributed => {
                let (Some(a), Some(d)) = (totals.0.checked_sub(adds), totals.1.checked_sub(dels))
                else {
                    return Err(incomplete(
                        "per-file counts exceed the pull request's totals",
                    ));
                };
                if a.saturating_add(d) < out[*i].counts.min_changes() {
                    return Err(incomplete(
                        "per-file counts do not add up to the pull request's totals",
                    ));
                }
                out[*i].counts = LineCountBound::Exact {
                    additions: a,
                    deletions: d,
                };
            }
            [_] if require_exact => {
                return Err(incomplete(
                    "a file's default line counts cannot be established where attributes apply",
                ));
            }
            _ => {
                if !attributed {
                    let (Some(rem_a), Some(rem_d)) =
                        (totals.0.checked_sub(adds), totals.1.checked_sub(dels))
                    else {
                        return Err(incomplete(
                            "per-file counts exceed the pull request's totals",
                        ));
                    };
                    if rem_a.saturating_add(rem_d) < min_unknown {
                        return Err(incomplete(
                            "per-file counts exceed the pull request's totals",
                        ));
                    }
                }
                if require_exact {
                    let names = format_unknown_paths(&out, &unknown);
                    return Err(incomplete(&format!(
                        "Git's default line counts cannot be established for more than one file ({names})"
                    )));
                }
            }
        }
        Ok(TierDiff {
            files: out,
            total_changes: (!attributed).then(|| totals.0.saturating_add(totals.1)),
        })
    }

    /// The `.gitattributes` of `dirs` in one tree; one that is not a regular file (or over
    /// the byte budget when `!require_exact`) is kept as unknown.
    async fn attributes(
        &self,
        api: &str,
        tree: &BTreeMap<String, TreeEntry>,
        dirs: &BTreeSet<String>,
        budget: &mut usize,
        require_exact: bool,
    ) -> Result<numstat::Attributes> {
        let mut attrs = numstat::Attributes::default();
        for dir in dirs {
            let Some(e) = tree.get(&format!("{dir}.gitattributes")) else {
                continue;
            };
            if e.kind == "blob" && matches!(e.mode.as_str(), "100644" | "100755") {
                match self.try_budgeted_blob(api, &e.sha, budget).await? {
                    Some(bytes) => attrs.add(dir, Some(&bytes)),
                    None if require_exact => {
                        return Err(incomplete("a changed file is over the byte budget"));
                    }
                    None => attrs.add(dir, None),
                }
            } else {
                attrs.add(dir, None);
            }
        }
        Ok(attrs)
    }

    /// One blob's bytes, its identity and size checked, within `max` bytes; `Ok(None)` when
    /// the blob exceeds `max` bytes.
    async fn try_blob(&self, api: &str, sha: &str, max: usize) -> Result<Option<Vec<u8>>> {
        let what = "blob";
        let v = match self
            .get(
                what,
                &format!("{api}/git/blobs/{sha}"),
                max.saturating_mul(2) + 4096,
            )
            .await
        {
            Ok(v) => v,
            Err(Error::ResponseTooLarge) => return Ok(None),
            Err(e) => return Err(e),
        };
        if v.get("sha").and_then(Value::as_str) != Some(sha)
            || v.get("encoding").and_then(Value::as_str) != Some("base64")
        {
            return Err(resp(what, "reply names a different blob or encoding"));
        }
        let size = v
            .get("size")
            .and_then(Value::as_u64)
            .ok_or_else(|| resp(what, "no size"))?;
        if size > max as u64 {
            return Ok(None);
        }
        let encoded: Vec<u8> = v
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| resp(what, "no content"))?
            .bytes()
            .filter(|b| !matches!(b, b'\r' | b'\n'))
            .collect();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| resp(what, "invalid content"))?;
        if bytes.len() as u64 != size {
            return Err(resp(what, "content differs from its size"));
        }
        Ok(Some(bytes))
    }

    /// A blob read within, and charged to, the remaining byte budget; `Ok(None)` when the
    /// blob exceeds `MAX_BLOB` or the remaining budget.
    async fn try_budgeted_blob(
        &self,
        api: &str,
        sha: &str,
        budget: &mut usize,
    ) -> Result<Option<Vec<u8>>> {
        let Some(bytes) = self.try_blob(api, sha, (*budget).min(MAX_BLOB)).await? else {
            return Ok(None);
        };
        let Some(left) = budget.checked_sub(bytes.len()) else {
            return Ok(None);
        };
        *budget = left;
        Ok(Some(bytes))
    }

    /// Verified pull request diff inputs at exact `head` when `base` and `head` share the
    /// pull request's merge base (architect ruling A on #832).
    async fn pr_diff_inputs(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<(String, String, Vec<DiffFileStat>, (u64, u64))> {
        check_sha("comparison", base)?;
        check_sha("comparison", head)?;
        let api = self.repo_api(repo)?;
        // The requested comparison is checked against the pull request before any
        // statistics are read (r5 5948).
        let pr = self.pr_value(repo, number, MAX_JSON).await?;
        let [at, _, from] = Self::pr_commits("comparison", &pr)?;
        if at != head {
            return Err(resp(
                "comparison",
                "the pull request is not at the requested head",
            ));
        }
        let merge_base = self.merge_base(&api, base, head).await?;
        if from != merge_base {
            return Err(incomplete(
                "Forgejo has no line counts for a comparison other than the pull request's own",
            ));
        }
        let ([at, _, from], files, totals) = self.pr_file_list(repo, number, true).await?;
        if at != head || from != merge_base {
            return Err(resp("comparison", "the pull request moved"));
        }
        let totals = totals.ok_or_else(|| resp("comparison", "no line count totals"))?;
        Ok((api, merge_base, files, totals))
    }

    async fn branch_head(&self, repo: &str, max: usize) -> Result<Option<String>> {
        let api = self.repo_api(repo)?;
        let Some(branch) = self
            .get_opt("main branch", &format!("{api}/branches/main"), max)
            .await?
        else {
            return Ok(None);
        };
        sha_at(&branch, "/commit/id")
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| resp("main branch", "no commit.id of 40 hex"))
    }

    /// Every code conversation of pull request `number`, complete or an error: the code
    /// comments grouped by file and signed line, each keyed by its first comment, then this
    /// provider's own replies joined to the thread they answer whatever line they are at.
    ///
    /// Forgejo's API names no comment a reply (a review comment has no parent link), and it
    /// may keep this provider's reply at another line than its starter's (hgl-ai#1017: reply
    /// 81466 at line 1139 for starter 77938 at 1307). The thread's record is the link, on
    /// the same file: a comment it lists among its replies, or its pending claim's reply
    /// once verified ([`Conversation::claimed`]). A reply that opened a conversation at its
    /// own line brings the comments that followed it there. A comment with a record of its
    /// own (a thread's starter) keeps its conversation when it comes to share a line, unless
    /// it is a reply whose ownership is verified.
    async fn conversations(&self, repo: &str, number: u64) -> Result<Vec<Conversation>> {
        let mut groups = self.line_conversations(repo, number).await?;
        let marked = groups
            .iter()
            .flat_map(|g| &g.comments)
            .any(|m| str_at(m, "/body").is_some_and(|b| b.contains(findings::REPLY_MARKER)));
        if marked {
            let writer = self.read_account().await.ok();
            for g in &mut groups {
                g.writer_unread = writer.is_none();
                g.writer.clone_from(&writer);
            }
        }
        let Some(store) = self.findings else {
            return Ok(groups);
        };
        let id_of = |m: &Value| m.get("id").and_then(Value::as_u64);
        let mut records: BTreeMap<u64, Option<findings::FindingRecord>> = BTreeMap::new();
        // A later comment at a line with a record of its own was a thread's starter: it and
        // the comments after it keep a conversation of their own.
        let mut split = Vec::with_capacity(groups.len());
        for mut g in groups {
            let mut rest = std::mem::take(&mut g.comments).into_iter();
            let mut cur = g.start(rest.next().expect("a conversation has a comment"));
            for m in rest {
                // Even one ending in a reply marker: it joins a thread only once its
                // ownership is verified below.
                let starter = match id_of(&m) {
                    Some(id) => {
                        let key = self.thread_key(repo, number, id);
                        let record = findings::read(store, &key).await?.map(|(r, _)| r);
                        let known = record.is_some();
                        records.insert(id, record);
                        known
                    }
                    _ => false,
                };
                if starter {
                    let next = cur.start(m);
                    split.push(std::mem::replace(&mut cur, next));
                } else {
                    cur.comments.push(m);
                }
            }
            split.push(cur);
        }
        // Records of the threads whose file holds a later comment elsewhere.
        for g in &split {
            let later = split
                .iter()
                .filter(|h| h.id != g.id && h.path == g.path)
                .flat_map(|h| &h.comments)
                .any(|m| id_of(m).is_some_and(|id| id > g.id));
            if later && !records.contains_key(&g.id) {
                let key = self.thread_key(repo, number, g.id);
                let record = findings::read(store, &key).await?.map(|(r, _)| r);
                records.insert(g.id, record);
            }
        }
        let record_of = |id: u64| records.get(&id).and_then(Option::as_ref);
        // First the replies a record lists, then a pending claim's reply verified against
        // its thread as joined so far.
        let mut owner: BTreeMap<u64, u64> = BTreeMap::new();
        for g in &split {
            let Some(record) = record_of(g.id) else {
                continue;
            };
            for (id, _) in later_elsewhere(&split, g) {
                if record.replies.contains(&id) {
                    owner.entry(id).or_insert(g.id);
                }
            }
        }
        let mut convs = regroup(split, &owner);
        let mut claimed: BTreeMap<u64, u64> = BTreeMap::new();
        for g in &convs {
            let Some((record, p)) =
                record_of(g.id).and_then(|r| r.pending.as_ref().map(|p| (r, p)))
            else {
                continue;
            };
            let marker = findings::reply_marker(record, &p.head, &p.reply);
            for (id, m) in later_elsewhere(&convs, g) {
                if !record.replies.contains(&id)
                    && reply_footer(m).is_some_and(|(_, last)| last == marker)
                    && g.check(m, record, p) == Check::Reply
                {
                    claimed.entry(id).or_insert(g.id);
                }
            }
        }
        if !claimed.is_empty() {
            convs = regroup(convs, &claimed);
        }
        // What a claim sees outside its thread: one index per file, shared.
        let mut files: BTreeMap<String, Footers> = BTreeMap::new();
        for c in &convs {
            for m in &c.comments {
                if let Some((_, marker)) = reply_footer(m) {
                    let file = files.entry(c.path.clone()).or_default();
                    file.entry(marker).or_default().push((c.id, m.clone()));
                }
            }
        }
        let files: BTreeMap<String, Arc<Footers>> =
            files.into_iter().map(|(p, f)| (p, Arc::new(f))).collect();
        for c in &mut convs {
            if let Some(f) = files.get(&c.path) {
                c.elsewhere = Arc::clone(f);
            }
        }
        Ok(convs)
    }

    /// The code comments grouped by file and signed line, each keyed by its first comment.
    async fn line_conversations(&self, repo: &str, number: u64) -> Result<Vec<Conversation>> {
        let api = self.repo_api(repo)?;
        // (path, signed line) -> comments of that conversation.
        let mut conversations: BTreeMap<(String, i64), Vec<Value>> = BTreeMap::new();
        for c in self.code_comments(&api, number).await? {
            let path = str_at(&c, "/path")
                .filter(|p| !p.is_empty())
                .ok_or_else(|| resp("review threads", "review comment without a path"))?;
            let line = |k: &str| {
                c.get(k)
                    .and_then(Value::as_u64)
                    .ok_or_else(|| resp("review threads", "review comment without a line"))
            };
            let (new, old) = (line("position")?, line("original_position")?);
            let signed = if new > 0 { new as i64 } else { -(old as i64) };
            conversations.entry((path, signed)).or_default().push(c);
        }
        let mut out = Vec::with_capacity(conversations.len());
        for ((path, signed), mut comments) in conversations {
            comments.sort_by_key(|c| c.get("id").and_then(Value::as_u64));
            let first = comments
                .first()
                .cloned()
                .expect("a conversation has a comment");
            let id = first.get("id").and_then(Value::as_u64).unwrap_or(0);
            out.push(Conversation {
                id,
                path,
                signed,
                first,
                comments,
                writer: None,
                writer_unread: false,
                elsewhere: Arc::default(),
            });
        }
        Ok(out)
    }

    fn thread_key(&self, repo: &str, number: u64, thread: u64) -> findings::ThreadKey {
        findings::ThreadKey {
            forge: self.api_base().to_owned(),
            repo: self.full(repo),
            pr: number,
            thread,
        }
    }

    /// The thread's record as seen now (opened when the thread is first seen, if this role
    /// may write one), if any. A thread is resolved when the record covers every comment it
    /// holds now; a later comment opens it again.
    async fn thread_record(
        &self,
        repo: &str,
        number: u64,
        c: &Conversation,
    ) -> Result<Option<findings::FindingRecord>> {
        let Some(store) = self.findings else {
            return Ok(None);
        };
        let key = self.thread_key(repo, number, c.id);
        if self.open_on_read {
            findings::seen(store, &key).await
        } else {
            Ok(findings::read(store, &key).await?.map(|(r, _)| r))
        }
    }

    /// The commit `sha`, or `None` when absent; a reply naming another commit is an error.
    async fn commit(&self, repo: &str, sha: &str) -> Result<Option<Value>> {
        self.commit_within(repo, sha, MAX_JSON).await
    }

    /// As [`Self::commit`], the reply bounded at `max` bytes.
    async fn commit_within(&self, repo: &str, sha: &str, max: usize) -> Result<Option<Value>> {
        check_sha("commit", sha)?;
        let api = self.repo_api(repo)?;
        let commit = self
            .get_opt(
                "commit",
                &format!("{api}/git/commits/{sha}?stat=false&verification=false&files=false"),
                max,
            )
            .await?;
        if let Some(c) = &commit
            && sha_at(c, "/sha") != Some(sha)
        {
            return Err(resp("git/commits", "reply names a different commit"));
        }
        Ok(commit)
    }
}

/// The version-only check's reads, answered by this provider for one repository.
struct Versions<'a> {
    forge: &'a ForgejoForge<'a>,
    api: String,
}

impl VersionReader for Versions<'_> {
    async fn tree(&self, at: &str) -> Result<BTreeMap<String, TreeNode>> {
        check_sha("release tree", at)?;
        let entries = self
            .forge
            .tree(&self.api, at, true)
            .await?
            .ok_or_else(|| not_found("release tree"))?;
        let mut out = BTreeMap::new();
        for e in entries {
            let node = TreeNode {
                mode: e.mode,
                sha: e.sha,
                kind: e.kind,
            };
            if out.insert(e.path, node).is_some() {
                return Err(invalid("a release tree path repeats"));
            }
        }
        Ok(out)
    }

    async fn file(&self, at: &str, path: &str) -> Result<String> {
        check_sha("release file", at)?;
        let failed = || invalid("invalid forge version file response");
        if path.is_empty()
            || path.starts_with('/')
            || path.contains(['?', '#', '%', '\\'])
            || path
                .split('/')
                .any(|s| s.is_empty() || s == "." || s == "..")
        {
            return Err(failed());
        }
        let file = self
            .forge
            .get(
                "release file",
                &format!("{}/contents/{path}?ref={at}", self.api),
                2 << 20,
            )
            .await?;
        if file.get("type").and_then(Value::as_str) != Some("file")
            || file.get("encoding").and_then(Value::as_str) != Some("base64")
        {
            return Err(failed());
        }
        let encoded: Vec<u8> = file
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(failed)?
            .bytes()
            .filter(|b| !matches!(b, b'\r' | b'\n'))
            .collect();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| failed())?;
        String::from_utf8(decoded).map_err(|_| failed())
    }
}

impl Forge for ForgejoForge<'_> {
    fn git_read_token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    fn commit_url(&self, repo: &str, head: &str) -> String {
        format!("{}/{}/commit/{head}", self.web_base(), self.full(repo))
    }

    fn check_url(&self, repo: &str, head: &str, _check: &CheckRun) -> String {
        self.commit_url(repo, head)
    }

    fn pr_files_url(&self, repo: &str, number: u64) -> String {
        format!(
            "{}/{}/pulls/{number}/files",
            self.web_base(),
            self.full(repo)
        )
    }

    async fn fetch_pr(&self, repo: &str, number: u64) -> Result<PullRequest> {
        let pr = parse_pr(&self.pr_value(repo, number, MAX_JSON).await?)?;
        if pr.number != number {
            return Err(resp(
                "pull request",
                &format!("read #{number}, got #{}", pr.number),
            ));
        }
        Ok(pr)
    }

    async fn pull_times(&self, repo: &str, number: u64) -> Result<crate::forge::PullTimes> {
        crate::forge::pull_times::parse(&self.pr_value(repo, number, MAX_JSON).await?, number)
    }

    async fn main_head(&self, repo: &str) -> Result<String> {
        self.branch_head(repo, MAX_JSON)
            .await?
            .ok_or_else(|| not_found("main branch"))
    }

    async fn main_head_if_present(&self, repo: &str) -> Result<Option<String>> {
        self.branch_head(repo, MAX_JSON).await
    }

    async fn landing_main_head(&self, repo: &str) -> Result<String> {
        self.branch_head(repo, 64 * 1024)
            .await?
            .ok_or_else(|| invalid("unreadable main reference"))
    }

    async fn commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        let commit = self
            .commit(repo, sha)
            .await?
            .ok_or_else(|| not_found("commit"))?;
        parse_parents("git/commits", &commit)
    }

    async fn commit_meta(&self, repo: &str, sha: &str) -> Result<Option<CommitMeta>> {
        let Some(commit) = self.commit(repo, sha).await? else {
            return Ok(None);
        };
        let parents = parse_parents("git/commits", &commit)?;
        let found = sha_at(&commit, "/sha")
            .ok_or_else(|| resp("git/commits", "no sha of 40 hex"))?
            .to_owned();
        // Forgejo's commit object names the commit, not its tree, as `tree.sha`: hash the
        // complete root listing instead.
        let api = self.repo_api(repo)?;
        let root = self
            .tree(&api, &found, false)
            .await?
            .ok_or_else(|| resp("git/commits", "commit without a tree"))?;
        Ok(Some(CommitMeta {
            sha: found,
            tree: Some(git_tree_id(&root)?),
            parents,
        }))
    }

    async fn commits_behind(&self, repo: &str, head: &str, base: &str) -> Result<u64> {
        check_sha("comparison", head)?;
        check_sha("comparison", base)?;
        let api = self.repo_api(repo)?;
        self.count_commits(&api, base, head)
            .await?
            .map(|n| n as u64)
            .ok_or_else(|| not_found("comparison"))
    }

    async fn compare_files(&self, repo: &str, base: &str, head: &str) -> Result<Vec<String>> {
        let paths: BTreeSet<String> = self
            .changes(repo, base, head)
            .await?
            .into_iter()
            .map(|f| f.path)
            .collect();
        Ok(paths.into_iter().collect())
    }

    async fn compare_changes(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<ChangedPath>> {
        self.changes(repo, base, head).await
    }

    /// Git's line counts exist on Forgejo only in a pull request's own diff: answered from
    /// pull request `number` at exactly `head` when `base` and `head` have its merge base
    /// (the same comparison), with its counts checked against its totals; otherwise the
    /// comparison is incomplete (architect ruling A on #832; tier then fails closed).
    async fn pull_diff_stats(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<Vec<DiffFileStat>> {
        let (api, merge_base, files, totals) =
            self.pr_diff_inputs(repo, number, base, head).await?;
        let diff = self
            .count_files(&api, &merge_base, head, files, totals, true)
            .await?;
        diff.files
            .into_iter()
            .map(|f| match f.counts {
                LineCountBound::Exact {
                    additions,
                    deletions,
                } => Ok(DiffFileStat {
                    path: f.path,
                    previous_path: f.previous_path,
                    status: f.status,
                    additions,
                    deletions,
                }),
                LineCountBound::AtLeast(_) => Err(incomplete(
                    "Git's default line counts could not be established",
                )),
            })
            .collect()
    }

    /// Review-tier diff on Forgejo: verified file list with exact per-file Git default
    /// counts where established and proven lower bounds otherwise (`hgl-ai#1990`).
    async fn pull_tier_diff(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<TierDiff> {
        let (api, merge_base, files, totals) =
            self.pr_diff_inputs(repo, number, base, head).await?;
        self.count_files(&api, &merge_base, head, files, totals, false)
            .await
    }

    /// Forgejo has patches only in a pull request's own diff: answered from pull request
    /// `number` at exactly `head` when `base` and `head` have its merge base (the same
    /// comparison), each file's section matched to its listed file; otherwise the
    /// comparison is incomplete.
    async fn pull_patches(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<Vec<FilePatch>> {
        let what = "pull request patches";
        check_sha(what, base)?;
        check_sha(what, head)?;
        let api = self.repo_api(repo)?;
        // With each file's counts, which its patch must hold (`split_patches`).
        let ([at, _, from], files, _) = self.pr_file_list(repo, number, true).await?;
        if !at.eq_ignore_ascii_case(head) {
            return Err(resp(what, "the pull request is not at the requested head"));
        }
        if self.merge_base(&api, base, head).await? != from {
            return Err(incomplete(
                "Forgejo has patches only for the pull request's own comparison",
            ));
        }
        let diff = self.pr_diff(repo, number).await?;
        let after = self.pr_value(repo, number, MAX_JSON).await?;
        let [now, _, merge_base] = Self::pr_commits(what, &after)?;
        if now != at || merge_base != from {
            return Err(resp(what, "the pull request moved while its diff was read"));
        }
        split_patches(&diff, files)
    }

    async fn pr_files(&self, repo: &str, number: u64) -> Result<Vec<PrFile>> {
        let (_, files, _) = self.pr_file_list(repo, number, false).await?;
        Ok(files
            .into_iter()
            .map(|f| PrFile {
                name: f.path,
                status: f.status,
            })
            .collect())
    }

    async fn pr_diff(&self, repo: &str, number: u64) -> Result<String> {
        let api = self.repo_api(repo)?;
        let url = self.url(&format!("{api}/pulls/{number}.diff"));
        self.fetch(&url, http::TEXT, MAX_DIFF, "pull request diff")
            .await?
            .map(|r| r.body)
            .ok_or_else(|| not_found("pull request diff"))
    }

    async fn open_pr_heads(&self, repo: &str) -> Result<Vec<OpenPrHead>> {
        let api = self.repo_api(repo)?;
        let list = self
            .list("open PRs", &format!("{api}/pulls?state=open"))
            .await?;
        list.iter()
            .map(|pr| {
                let number = pr
                    .get("number")
                    .and_then(Value::as_u64)
                    .filter(|n| *n != 0)
                    .ok_or_else(|| resp("open PRs", "invalid number"))?;
                let head = sha_at(pr, "/head/sha")
                    .ok_or_else(|| resp("open PRs", "invalid head"))?
                    .to_owned();
                Ok(OpenPrHead { number, head })
            })
            .collect()
    }

    async fn unlanded_commits(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<BTreeSet<String>> {
        check_sha("comparison", base)?;
        check_sha("comparison", head)?;
        let api = self.repo_api(repo)?;
        let commits: BTreeSet<String> = self.range(&api, base, head).await?.into_keys().collect();
        if !commits.is_empty() && !commits.contains(head) {
            return Err(resp("compare", "incomplete commit history"));
        }
        Ok(commits)
    }

    async fn is_ancestor(&self, repo: &str, ancestor: &str, descendant: &str) -> Result<bool> {
        check_sha("ancestry", ancestor)?;
        check_sha("ancestry", descendant)?;
        let api = self.repo_api(repo)?;
        Ok(self.count_commits(&api, ancestor, descendant).await? == Some(0))
    }

    async fn review_threads(&self, repo: &str, number: u64) -> Result<Vec<ReviewThread>> {
        use findings::Coverage;

        let conversations = self.conversations(repo, number).await?;
        let pr_url = format!(
            "{}/{}/pulls/{number}/files",
            self.web_base(),
            self.full(repo)
        );
        let mut out = Vec::with_capacity(conversations.len());
        let mut current_head = None;
        for c in &conversations {
            // FORGE-5: the provider's record, never the forge's `resolver`.
            let record = self.thread_record(repo, number, c).await?;
            let own = &c.own_replies(record.as_ref());
            let newest = c.newest_other(own);
            // A publication can affect the opener even when it cannot cover
            // the newest comment. Read the live head once for this PR.
            if current_head.is_none() && record.as_ref().is_some_and(|r| r.publication.is_some()) {
                current_head = Some(self.head_now(repo, number).await?);
            }
            let coverage = record.as_ref().map_or(Coverage::Open { after: None }, |r| {
                r.coverage_at(newest, current_head.as_deref(), c, own)
            });
            let (first, author) = match coverage {
                Coverage::Open { after: Some(id) } => c.opened_after(id, own),
                _ => (&c.first, str_at(&c.first, "/user/login")),
            };
            out.push(ReviewThread {
                // The starter names the thread. The read binds all outstanding content.
                id: c.id.to_string(),
                seen: Some(c.read(record.as_ref(), own).encode()?),
                resolved: matches!(coverage, Coverage::Resolved),
                first_comment: Some(ReviewThreadComment {
                    author,
                    author_is_bot: false,
                    body: str_at(first, "/body").unwrap_or_default(),
                    commit: sha_at(first, "/original_commit_id")
                        .or_else(|| sha_at(first, "/commit_id"))
                        .map(str::to_owned),
                    discussion_url: Some(format!("{pr_url}#issuecomment-{}", c.id)),
                }),
            });
        }
        Ok(out)
    }

    /// The latest status of each context at `head`, from Forgejo's combined status (it
    /// has no check runs; its Actions report statuses). The number of contexts is the
    /// `X-Total-Count` header: the body's `total_count` is only the page's length (Forgejo
    /// `ToCombinedStatus`). A commit with no status answers `{}` without the header. Every
    /// page with statuses must name `head` (#871), each context appears once, and the pages
    /// must reach the header's count.
    async fn commit_checks(&self, repo: &str, head: &str) -> Result<Vec<CheckRun>> {
        check_sha("commit statuses", head)?;
        let api = self.repo_api(repo)?;
        let what = "commit statuses";
        let mut runs: Vec<CheckRun> = Vec::new();
        let mut contexts = BTreeSet::new();
        let mut total: Option<usize> = None;
        for page in 1..=http::MAX_PAGES {
            let url = self.url(&format!(
                "{api}/commits/{head}/status?limit={PAGE_LIMIT}&page={page}"
            ));
            let reply = self
                .fetch(&url, http::JSON, MAX_JSON, what)
                .await?
                .ok_or_else(|| not_found(what))?;
            let v: Value =
                serde_json::from_str(&reply.body).map_err(|_| resp(what, "invalid JSON"))?;
            let statuses = match v.get("statuses") {
                Some(Value::Array(list)) => list.as_slice(),
                Some(Value::Null) | None => &[],
                _ => return Err(resp(what, "malformed statuses")),
            };
            let header = match reply.header("x-total-count") {
                None => None,
                Some(t) => Some(
                    t.trim()
                        .parse::<usize>()
                        .map_err(|_| resp(what, "malformed X-Total-Count"))?,
                ),
            };
            if statuses.is_empty() {
                // No status at all: `{}` with no header (or a header of 0), and a body whose
                // own count agrees. A page that counts statuses it does not carry is refused,
                // never read as no checks (r6).
                let body_count = match v.get("total_count") {
                    None | Some(Value::Null) => 0,
                    Some(n) => n
                        .as_u64()
                        .ok_or_else(|| resp(what, "malformed total_count"))?,
                };
                if page == 1 && header.unwrap_or(0) == 0 && body_count == 0 {
                    return Ok(runs);
                }
                return Err(resp(what, "empty page before the statuses were complete"));
            }
            let count = header.ok_or_else(|| {
                resp(
                    what,
                    "no X-Total-Count; the statuses cannot be shown complete",
                )
            })?;
            if total.replace(count).is_some_and(|prev| prev != count) {
                return Err(resp(what, "X-Total-Count changed between pages"));
            }
            if sha_at(&v, "/sha") != Some(head) {
                return Err(resp(what, "a status page names another commit or none"));
            }
            for s in statuses {
                let id = s
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| resp("commit status", "missing status id"))?;
                let state = s
                    .get("status")
                    .or_else(|| s.get("state"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| resp("commit status", "missing status state"))?;
                let name = str_at(s, "/context")
                    .ok_or_else(|| resp("commit status", "missing status context"))?;
                if !contexts.insert(name.clone()) {
                    return Err(resp(what, "a context repeats"));
                }
                let (status, conclusion) = match state {
                    "success" => ("completed", Some("success")),
                    "failure" | "error" => ("completed", Some(state)),
                    _ => ("pending", None),
                };
                runs.push(CheckRun {
                    id,
                    name,
                    status: status.into(),
                    conclusion: conclusion.map(String::from),
                    commit_status: true,
                });
            }
            if runs.len() > count {
                return Err(resp(what, "more statuses than X-Total-Count"));
            }
            if runs.len() == count {
                return Ok(runs);
            }
        }
        Err(resp(what, "too many pages"))
    }

    async fn closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        self.closing(repo, number, "closing_issues").await
    }

    async fn verified_closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        self.closing(repo, number, "verified_closing_issues")
            .await
            .map_err(crate::redacted_gh_error(
                "reading closing issues for the owner gate",
            ))
    }

    /// One read is every label: unlike a list, Forgejo does not page this endpoint
    /// (`ListIssueLabels`, v15.0.12: no page or limit, no count or `Link`; hgl-ai#1839).
    async fn issue_labels(&self, issue: &IssueRef) -> Result<Option<Vec<String>>> {
        let api = Self::issue_api(issue)?;
        let what = "issue labels";
        let Some(v) = self
            .get_opt(
                what,
                &format!("{api}/issues/{}/labels", issue.number),
                1 << 20,
            )
            .await?
        else {
            return Ok(None);
        };
        let list = v
            .as_array()
            .ok_or_else(|| invalid("unreadable issue labels"))?;
        list.iter()
            .map(|l| {
                l.get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("unreadable issue labels"))
            })
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }

    async fn tier_issue(&self, issue: &IssueRef) -> Result<Option<TierIssue>> {
        let api = Self::issue_api(issue)?;
        let what = "issue";
        let Some(v) = self
            .get_opt(what, &format!("{api}/issues/{}", issue.number), MAX_JSON)
            .await?
        else {
            return Ok(None);
        };
        let full_repo = full_name_of(
            what,
            v.pointer("/repository/full_name").unwrap_or(&Value::Null),
        )?;
        Ok(Some(TierIssue {
            full_repo,
            number: v
                .get("number")
                .and_then(Value::as_u64)
                .ok_or_else(|| resp(what, "no number"))?,
            labels: labels_of(what, &v)?,
            is_pull_request: !matches!(v.get("pull_request"), None | Some(Value::Null)),
        }))
    }

    async fn label_history(
        &self,
        issue: &IssueRef,
        target_label: &str,
    ) -> Result<Vec<LabelHistoryEntry>> {
        let api = Self::issue_api(issue)?;
        let events = self
            .list(
                "issue timeline",
                &format!("{api}/issues/{}/timeline", issue.number),
            )
            .await
            .map_err(super::landing_read_error)?;
        let mut out = Vec::new();
        for e in &events {
            if e.get("type").and_then(Value::as_str) != Some("label") {
                continue;
            }
            let label = e
                .pointer("/label/name")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("forge label event has no label name"))?;
            if !label.eq_ignore_ascii_case(target_label) {
                continue;
            }
            let action = match e.get("body").and_then(Value::as_str) {
                Some("1") => LabelAction::Added,
                Some("") => LabelAction::Removed,
                _ => return Err(invalid("invalid forge label event")),
            };
            let id = e
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid("invalid forge label event"))?;
            let at = e
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc))
                .ok_or_else(|| invalid("invalid forge label event"))?;
            out.push(LabelHistoryEntry {
                id,
                action,
                label: label.to_owned(),
                actor: str_at(e, "/user/login"),
                at,
            });
        }
        Ok(out)
    }

    async fn tier_pull(&self, repo: &str, number: u64) -> Result<TierPullSnapshot> {
        let what = "pull request";
        let raw = self.pr_value(repo, number, MAX_JSON).await?;
        let need = |pointer: &str| {
            str_at(&raw, pointer)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| resp(what, "missing tier field"))
        };
        let head_repo = match raw.pointer("/head/repo") {
            None | Some(Value::Null) => None,
            Some(r) => Some(full_name_of(
                what,
                r.get("full_name").unwrap_or(&Value::Null),
            )?),
        };
        Ok(TierPullSnapshot {
            head_sha: need("/head/sha")?,
            head_branch: need("/head/ref")?,
            head_repo,
            base_sha: need("/base/sha")?,
            base_branch: need("/base/ref")?,
            base_repo: full_name_of(
                what,
                raw.pointer("/base/repo/full_name").unwrap_or(&Value::Null),
            )?,
            changed_files: raw
                .get("changed_files")
                .and_then(Value::as_u64)
                .ok_or_else(|| resp(what, "no changed_files"))? as usize,
            labels: labels_of(what, &raw)?,
            author: str_at(&raw, "/user/login"),
            number: raw.get("number").and_then(Value::as_u64),
            open: raw
                .get("state")
                .and_then(Value::as_str)
                .map(|s| s == "open"),
            draft: raw.get("draft").and_then(Value::as_bool),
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
        let reader = Versions {
            forge: self,
            api: self.repo_api(repo)?,
        };
        super::version_only::version_only_with(&reader, repo, base, head, branch).await
    }

    async fn is_closed_issue(&self, repo: &str, number: u64) -> Result<bool> {
        let api = self.repo_api(repo)?;
        let issue = self
            .get("issue", &format!("{api}/issues/{number}"), MAX_JSON)
            .await?;
        Ok(issue.get("state").and_then(Value::as_str) == Some("closed")
            && matches!(issue.get("pull_request"), None | Some(Value::Null)))
    }

    async fn issue_comments(&self, repo: &str, number: u64) -> Result<Vec<Comment>> {
        let api = self.repo_api(repo)?;
        let list = self
            .list("issue comments", &format!("{api}/issues/{number}/comments"))
            .await?;
        Ok(list.iter().map(Comment::from_rest).collect())
    }

    async fn review_activity(
        &self,
        repo: &str,
        number: u64,
        reviews: bool,
    ) -> Result<ReviewActivity> {
        let comments = self.issue_comments(repo, number).await?;
        let reviews = if reviews {
            let api = self.repo_api(repo)?;
            self.list(
                "pull request reviews",
                &format!("{api}/pulls/{number}/reviews"),
            )
            .await?
            .iter()
            .map(|r| ReviewEvent {
                author: str_at(r, "/user/login").unwrap_or_default(),
                commit: str_at(r, "/commit_id"),
                submitted_at: str_at(r, "/submitted_at"),
            })
            .collect()
        } else {
            Vec::new()
        };
        Ok(ReviewActivity { comments, reviews })
    }

    async fn post_comment(&self, repo: &str, number: u64, body: &str) -> Result<()> {
        self.post_comment_or_fail(repo, number, body)
            .await
            .map(|_| ())
    }

    async fn update_branch(&self, repo: &str, number: u64, expected_head: &str) -> Result<()> {
        self.update_at_head(repo, number, expected_head).await
    }

    async fn owner_reviews(
        &self,
        target: &LandingTarget,
        with_publication_times: bool,
    ) -> Result<Vec<PullReview>> {
        let api = self.repo_api(&target.repo)?;
        let list = self
            .list(
                "approval reviews",
                &format!("{api}/pulls/{}/reviews", target.number),
            )
            .await
            .map_err(|e| match e {
                Error::Response { .. } => invalid("unreadable approval reviews"),
                e => e,
            })?;
        let mut reviews = list.iter().map(parse_review).collect::<Result<Vec<_>>>()?;
        reviews.sort_by_key(|r| r.id);
        reviews.reverse();
        reviews.retain(|r| {
            r.author.eq_ignore_ascii_case(&target.owner)
                && matches!(
                    r.state,
                    ReviewState::Approved | ReviewState::Dismissed | ReviewState::ChangesRequested
                )
        });
        // An unavailable timeline leaves historical approval unproven. It
        // must not hide the current decision or prevent turn completion.
        if with_publication_times
            && reviews.iter().any(|r| {
                r.original_decision() == ReviewState::Approved
                    && r.commit.as_deref() == Some(&target.head)
            })
            && let Ok(events) = self
                .list(
                    "review timeline",
                    &format!("{api}/issues/{}/timeline", target.number),
                )
                .await
        {
            bind_publications(&mut reviews, &events);
        }
        Ok(reviews)
    }

    async fn landing_pull(&self, target: &LandingTarget) -> Result<LandingPullSnapshot> {
        let pr = self
            .pr_value(&target.repo, target.number, 512 * 1024)
            .await
            .map_err(|e| match e {
                Error::Response { .. } => invalid("unreadable landing target"),
                e => e,
            })?;
        Ok(LandingPullSnapshot {
            held: super::types::pull_held(&pr)?,
            number: pr["number"].as_u64().unwrap_or(0),
            open: pr["state"] == "open",
            draft: pr["draft"] != false,
            base: pr["base"]["ref"].as_str().unwrap_or_default().to_owned(),
            head: pr["head"]["sha"].as_str().unwrap_or_default().to_owned(),
        })
    }

    /// Forgejo computes conflicts itself, against its recorded base: ready only when the
    /// live pull request `pr.number` is open, not a draft, at `head`, on `main`, mergeable,
    /// and its mergeability was computed for `main`'s current commit (r5 5948).
    async fn landing_merge_ready(
        &self,
        repo: &str,
        pr: &PullRequest,
        main: &str,
        head: &str,
    ) -> Result<bool> {
        check_sha("landing", main)?;
        check_sha("landing", head)?;
        let raw = self.pr_value(repo, pr.number, 512 * 1024).await?;
        let live = parse_pr(&raw)?;
        if live.number != pr.number {
            return Err(resp("pull request", "read a different pull request"));
        }
        let at_base = sha_at(&raw, "/base/sha") == Some(main);
        Ok(pr.head == head
            && live.head == head
            && live.state == "open"
            && !live.draft
            && live.base == "main"
            && live.mergeable == Some(true)
            && at_base
            && self.landing_main_head(repo).await? == main)
    }

    async fn merge_at_head<C: LandingChecks>(
        &self,
        target: &LandingTarget,
        main: &str,
        guard: Guard<'_>,
        checks: &C,
    ) -> Result<(Submission, LandingAttempt)> {
        self.land_at_head(target, main, guard, checks).await
    }

    /// A landing here is never accepted for later: there is nothing to poll.
    async fn poll_merge(&self, _repo: &str, _number: u64, _request_id: &str) -> Result<MergePoll> {
        Err(Error::Unsupported("poll_merge".into()))
    }

    async fn resume_landing(&self, target: &LandingTarget, guard: Guard<'_>) -> Result<bool> {
        self.resume(target, guard).await
    }

    async fn open_pull_evidence(&self, repo: &str) -> Result<Vec<crate::forge::OpenPullEvidence>> {
        self.read_open_pull_evidence(repo).await
    }

    async fn head_commit(&self, repo: &str, sha: &str) -> Result<Option<crate::forge::HeadCommit>> {
        self.read_head_commit(repo, sha).await
    }

    async fn issue(&self, repo: &str, number: u64) -> Result<Option<crate::forge::IssueSummary>> {
        self.read_issue(repo, number).await
    }

    async fn branch_pulls(
        &self,
        repo: &str,
        branch: &str,
        which: crate::forge::BranchPulls,
    ) -> Result<Vec<crate::forge::BranchPull>> {
        self.read_branch_pulls(repo, branch, which).await
    }

    async fn open_pulls(&self, repo: &str) -> Result<Vec<crate::forge::OpenPull>> {
        self.read_open_pulls(repo).await
    }

    async fn comment_records(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Vec<crate::forge::CommentRecord>> {
        self.read_comment_records(repo, number).await
    }

    async fn pull_identity(&self, repo: &str, number: u64) -> Result<crate::forge::PullIdentity> {
        self.read_pull_identity(repo, number).await
    }

    async fn land_pull(&self, repo: &str, number: u64) -> Result<crate::forge::LandPull> {
        let raw = self.pr_value(repo, number, MAX_JSON).await?;
        let pr = crate::forge::parse_land_pull(&raw)?;
        if pr.number != number {
            return Err(invalid("a pull request read answered for another number"));
        }
        Ok(pr)
    }

    async fn merged_pulls_holding(
        &self,
        repo: &str,
        sha: &str,
    ) -> Result<Vec<crate::forge::MergedPull>> {
        self.read_merged_pulls_holding(repo, sha).await
    }

    async fn gitlink(&self, repo: &str, path: &str, rev: &str) -> Result<Option<String>> {
        self.read_gitlink(repo, path, rev).await
    }

    async fn paths_at(&self, repo: &str, rev: &str) -> Result<Vec<String>> {
        check_sha("tree", rev)?;
        let files = self.files_at(&self.repo_api(repo)?, rev).await?;
        Ok(files.into_keys().collect())
    }

    async fn file_at(
        &self,
        repo: &str,
        path: &str,
        rev: &str,
    ) -> Result<Option<crate::forge::RepoFile>> {
        self.read_file(repo, path, rev).await
    }

    async fn config_main_head(&self, repo: &str) -> Result<String> {
        self.landing_main_head(repo).await
    }

    async fn config_commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        let commit = self
            .commit_within(repo, sha, crate::forge::CONFIG_COMMIT_MAX)
            .await?
            .ok_or_else(|| invalid("commit not found (HTTP 404)"))?;
        parse_parents("git/commits", &commit)
    }

    async fn moved_past(&self, repo: &str, merge: &str, tip: &str) -> Result<bool> {
        // The commits `tip` has that `merge` lacks.
        Ok(self.commits_behind(repo, merge, tip).await? > 0)
    }

    async fn landing_commit_messages(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Option<Vec<(String, String)>>> {
        self.range_commit_messages(repo, base, head).await.map(Some)
    }

    async fn inline_comments(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Vec<crate::forge::InlineComment>> {
        self.read_inline_comments(repo, number).await
    }
}

#[cfg(test)]
mod tests;
